#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use jhdesk_core::file_transfer::{
    IncomingFileTransfer, OutgoingFileTransfer, FILE_FLAG_LAST_CHUNK,
};
use jhdesk_core::protocol::{
    ControlMessage, DirEntryInfo, FileChunkFrame, FileControlMessage,
};
use tokio::sync::{watch, Mutex as AsyncMutex, Notify};

use crate::rtc::DesktopRtcClient;
use crate::ClientError;

const INITIAL_UPLOAD_CREDITS: u32 = 0;
const DOWNLOAD_CREDIT_BATCH: u32 = 1;
const MAX_EARLY_DOWNLOAD_CHUNKS: usize = 16;

pub type TransportFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Transport abstraction for control metadata and binary file chunks.
pub trait FileTransport: Send + Sync {
    fn send_control<'a>(
        &'a self,
        msg: &'a ControlMessage,
    ) -> TransportFuture<'a, Result<(), ClientError>>;

    fn send_file_chunk<'a>(
        &'a self,
        frame: &'a FileChunkFrame,
    ) -> TransportFuture<'a, Result<(), ClientError>>;
}

impl FileTransport for DesktopRtcClient {
    fn send_control<'a>(
        &'a self,
        msg: &'a ControlMessage,
    ) -> TransportFuture<'a, Result<(), ClientError>> {
        Box::pin(DesktopRtcClient::send_control(self, msg))
    }

    fn send_file_chunk<'a>(
        &'a self,
        frame: &'a FileChunkFrame,
    ) -> TransportFuture<'a, Result<(), ClientError>> {
        Box::pin(DesktopRtcClient::send_file_chunk(self, frame))
    }
}

impl FileTransport for Arc<DesktopRtcClient> {
    fn send_control<'a>(
        &'a self,
        msg: &'a ControlMessage,
    ) -> TransportFuture<'a, Result<(), ClientError>> {
        Box::pin(DesktopRtcClient::send_control(self.as_ref(), msg))
    }

    fn send_file_chunk<'a>(
        &'a self,
        frame: &'a FileChunkFrame,
    ) -> TransportFuture<'a, Result<(), ClientError>> {
        Box::pin(DesktopRtcClient::send_file_chunk(self.as_ref(), frame))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferDirection {
    Upload,
    Download,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferState {
    Pending,
    Active,
    Completed,
    Cancelled,
    Failed(String),
}

impl TransferState {
    fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled | Self::Failed(_))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferProgress {
    pub transfer_id: u64,
    pub filename: String,
    pub direction: TransferDirection,
    pub bytes_done: u64,
    pub total_bytes: u64,
    pub state: TransferState,
    pub local_path: Option<PathBuf>,
}

/// Returns the default local download directory (`~/Downloads/jhdesk`).
pub fn default_receive_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    let home = std::env::var_os("USERPROFILE");
    #[cfg(not(target_os = "windows"))]
    let home = std::env::var_os("HOME");

    match home {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir).join("Downloads").join("jhdesk"),
        _ => std::env::temp_dir().join("jhdesk-downloads"),
    }
}

enum UploadSlot {
    Pending {
        cancelled: Arc<AtomicBool>,
        cancel_tx: watch::Sender<bool>,
    },
    Active {
        transfer: Arc<AsyncMutex<Option<OutgoingFileTransfer>>>,
        pending_credits: Arc<AtomicU32>,
        credit_notify: Arc<Notify>,
        cancelled: Arc<AtomicBool>,
        cancel_tx: watch::Sender<bool>,
    },
}

enum DownloadSlot {
    Pending {
        cancelled: Arc<AtomicBool>,
        early_chunks: Vec<FileChunkFrame>,
    },
    Active {
        transfer: Arc<AsyncMutex<Option<IncomingFileTransfer>>>,
        cancelled: Arc<AtomicBool>,
    },
}

#[derive(Default)]
struct FileManagerState {
    current_dir: Option<String>,
    entries: Vec<DirEntryInfo>,
    progress: BTreeMap<u64, TransferProgress>,
    pending_downloads: BTreeSet<u64>,
    cancelled_ids: BTreeSet<u64>,
    uploads: BTreeMap<u64, UploadSlot>,
    downloads: BTreeMap<u64, DownloadSlot>,
}

struct FileManagerInner {
    transport: Arc<dyn FileTransport>,
    receive_dir: PathBuf,
    next_transfer_id: AtomicU64,
    state: StdMutex<FileManagerState>,
}

/// Manages remote directory browsing, credit-paced 32 KiB uploads, SHA-256-verified downloads,
/// cancellation, `.part` cleanup, and disconnect teardown.
pub struct DesktopFileManager {
    inner: Arc<FileManagerInner>,
}

impl DesktopFileManager {
    pub fn new(transport: Arc<dyn FileTransport>, receive_dir: PathBuf) -> Self {
        Self {
            inner: Arc::new(FileManagerInner {
                transport,
                receive_dir,
                next_transfer_id: AtomicU64::new(1),
                state: StdMutex::new(FileManagerState::default()),
            }),
        }
    }

    pub fn receive_dir(&self) -> &PathBuf {
        &self.inner.receive_dir
    }

    pub fn current_dir(&self) -> Option<String> {
        let guard = match self.inner.state.lock() {
            Ok(g) => g,
            Err(_) => return None,
        };
        guard.current_dir.clone()
    }

    pub fn entries(&self) -> Vec<DirEntryInfo> {
        let guard = match self.inner.state.lock() {
            Ok(g) => g,
            Err(_) => return Vec::new(),
        };
        guard.entries.clone()
    }

    pub fn progress_snapshot(&self) -> Vec<TransferProgress> {
        let guard = match self.inner.state.lock() {
            Ok(g) => g,
            Err(_) => return Vec::new(),
        };
        guard.progress.values().cloned().collect()
    }

    pub async fn request_dir(&self, path: Option<String>) -> Result<(), ClientError> {
        self.inner
            .transport
            .send_control(&ControlMessage::FileControl(FileControlMessage::ListDir {
                path,
            }))
            .await
    }

    pub async fn enqueue_upload(&self, local_path: PathBuf) -> Result<u64, ClientError> {
        let filename = local_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                ClientError::FileTransfer("upload path has no valid filename".to_owned())
            })?;

        let transfer_id = self.next_id();
        let cancelled = Arc::new(AtomicBool::new(false));
        let (cancel_tx, cancel_rx) = watch::channel(false);

        {
            let mut guard = self.lock_state()?;
            guard.uploads.insert(
                transfer_id,
                UploadSlot::Pending {
                    cancelled: Arc::clone(&cancelled),
                    cancel_tx: cancel_tx.clone(),
                },
            );
            guard.progress.insert(
                transfer_id,
                TransferProgress {
                    transfer_id,
                    filename: filename.clone(),
                    direction: TransferDirection::Upload,
                    bytes_done: 0,
                    total_bytes: 0,
                    state: TransferState::Pending,
                    local_path: Some(local_path.clone()),
                },
            );
        }

        let open_res = tokio::task::spawn_blocking(move || {
            OutgoingFileTransfer::open(&local_path, transfer_id, INITIAL_UPLOAD_CREDITS)
        })
        .await;

        let transfer = match open_res {
            Ok(Ok(t)) => t,
            Ok(Err(err)) => {
                self.fail_upload_before_start(transfer_id, err.to_string());
                return Err(ClientError::Core(err));
            }
            Err(err) => {
                let reason = format!("upload open task failed: {err}");
                self.fail_upload_before_start(transfer_id, reason.clone());
                return Err(ClientError::FileTransfer(reason));
            }
        };

        let total_bytes = transfer.total_bytes();
        let sha256_hex = transfer.sha256_hex().to_owned();
        let transfer_arc = Arc::new(AsyncMutex::new(Some(transfer)));
        let pending_credits = Arc::new(AtomicU32::new(0));
        let credit_notify = Arc::new(Notify::new());

        let aborted_before_send = {
            let mut guard = self.lock_state()?;
            let is_cancelled =
                guard.cancelled_ids.contains(&transfer_id) || cancelled.load(Ordering::Acquire);
            let still_same_pending = matches!(
                guard.uploads.get(&transfer_id),
                Some(UploadSlot::Pending { cancelled: current, .. })
                    if Arc::ptr_eq(current, &cancelled)
            );
            if is_cancelled || !still_same_pending {
                if still_same_pending {
                    guard.uploads.remove(&transfer_id);
                }
                true
            } else {
                guard.uploads.insert(
                    transfer_id,
                    UploadSlot::Active {
                        transfer: Arc::clone(&transfer_arc),
                        pending_credits: Arc::clone(&pending_credits),
                        credit_notify: Arc::clone(&credit_notify),
                        cancelled: Arc::clone(&cancelled),
                        cancel_tx,
                    },
                );
                if let Some(progress) = guard.progress.get_mut(&transfer_id) {
                    progress.total_bytes = total_bytes;
                    progress.state = TransferState::Active;
                }
                false
            }
        };

        if aborted_before_send {
            drop_outgoing_arc(transfer_arc).await;
            return Ok(transfer_id);
        }

        let start_msg = ControlMessage::FileControl(FileControlMessage::UploadStart {
            transfer_id,
            filename,
            total_bytes,
            sha256_hex,
        });
        if let Err(err) = self.inner.transport.send_control(&start_msg).await {
            if let Ok(mut guard) = self.inner.state.lock() {
                guard.uploads.remove(&transfer_id);
                if let Some(progress) = guard.progress.get_mut(&transfer_id) {
                    if !progress.state.is_terminal() {
                        progress.state = TransferState::Failed(err.to_string());
                    }
                }
            }
            drop_outgoing_arc(transfer_arc).await;
            return Err(err);
        }

        let inner = Arc::clone(&self.inner);
        tokio::spawn(async move {
            pump_outgoing_upload(
                inner,
                transfer_id,
                transfer_arc,
                pending_credits,
                credit_notify,
                cancelled,
                cancel_rx,
            )
            .await;
        });

        Ok(transfer_id)
    }

    pub async fn request_download(&self, remote_path: String) -> Result<u64, ClientError> {
        if remote_path.trim().is_empty() {
            return Err(ClientError::FileTransfer(
                "remote download path must not be empty".to_owned(),
            ));
        }

        let transfer_id = self.next_id();
        let display_name = extract_remote_filename(&remote_path);

        {
            let mut guard = self.lock_state()?;
            guard.pending_downloads.insert(transfer_id);
            guard.progress.insert(
                transfer_id,
                TransferProgress {
                    transfer_id,
                    filename: display_name,
                    direction: TransferDirection::Download,
                    bytes_done: 0,
                    total_bytes: 0,
                    state: TransferState::Pending,
                    local_path: None,
                },
            );
        }

        let req_msg = ControlMessage::FileControl(FileControlMessage::DownloadRequest {
            transfer_id,
            path: remote_path,
        });
        if let Err(err) = self.inner.transport.send_control(&req_msg).await {
            if let Ok(mut guard) = self.inner.state.lock() {
                guard.pending_downloads.remove(&transfer_id);
                if let Some(progress) = guard.progress.get_mut(&transfer_id) {
                    if !progress.state.is_terminal() {
                        progress.state = TransferState::Failed(err.to_string());
                    }
                }
            }
            return Err(err);
        }

        Ok(transfer_id)
    }

    pub async fn cancel(&self, transfer_id: u64) {
        let should_notify_peer = self.cancel_local(transfer_id).await;
        if should_notify_peer {
            let _ = self
                .inner
                .transport
                .send_control(&ControlMessage::FileControl(
                    FileControlMessage::TransferCancel { transfer_id },
                ))
                .await;
        }
    }

    pub async fn handle_file_control(&self, msg: FileControlMessage) {
        match msg {
            FileControlMessage::DirEntries { path, entries } => {
                if let Ok(mut guard) = self.inner.state.lock() {
                    guard.current_dir = Some(path);
                    guard.entries = entries;
                }
            }
            FileControlMessage::DownloadStart {
                transfer_id,
                filename,
                total_bytes,
                sha256_hex,
            } => {
                self.handle_download_start(transfer_id, filename, total_bytes, sha256_hex)
                    .await;
            }
            FileControlMessage::WindowCredit {
                transfer_id,
                credits,
            } => {
                if credits == 0 {
                    return;
                }
                let credit_target = {
                    let guard = match self.inner.state.lock() {
                        Ok(g) => g,
                        Err(_) => return,
                    };
                    if guard.cancelled_ids.contains(&transfer_id) {
                        None
                    } else {
                        match guard.uploads.get(&transfer_id) {
                            Some(UploadSlot::Active {
                                pending_credits,
                                credit_notify,
                                cancelled,
                                ..
                            }) if !cancelled.load(Ordering::Acquire) => {
                                Some((Arc::clone(pending_credits), Arc::clone(credit_notify)))
                            }
                            _ => None,
                        }
                    }
                };
                if let Some((pending_credits, notify)) = credit_target {
                    let _ = pending_credits.fetch_update(
                        Ordering::AcqRel,
                        Ordering::Acquire,
                        |current| Some(current.saturating_add(credits)),
                    );
                    notify.notify_one();
                }
            }
            FileControlMessage::TransferCancel { transfer_id } => {
                let _ = self.cancel_local(transfer_id).await;
            }
            FileControlMessage::TransferComplete { transfer_id } => {
                let active_upload = {
                    let mut guard = match self.inner.state.lock() {
                        Ok(g) => g,
                        Err(_) => return,
                    };
                    let active = match guard.uploads.get(&transfer_id) {
                        Some(UploadSlot::Active { .. }) => guard.uploads.remove(&transfer_id),
                        _ => None,
                    };
                    if active.is_some() {
                        if let Some(progress) = guard.progress.get_mut(&transfer_id) {
                            if progress.direction == TransferDirection::Upload
                                && !progress.state.is_terminal()
                            {
                                progress.bytes_done = progress.total_bytes;
                                progress.state = TransferState::Completed;
                            }
                        }
                    }
                    active
                };
                if let Some(UploadSlot::Active {
                    transfer,
                    cancelled,
                    cancel_tx,
                    ..
                }) = active_upload
                {
                    cancelled.store(true, Ordering::Release);
                    let _ = cancel_tx.send(true);
                    drop_outgoing_arc(transfer).await;
                }
            }
            FileControlMessage::TransferError {
                transfer_id,
                reason,
            } => {
                self.fail_transfer_from_remote(transfer_id, reason).await;
            }
            FileControlMessage::ListDir { .. }
            | FileControlMessage::UploadStart { .. }
            | FileControlMessage::DownloadRequest { .. } => {}
        }
    }

    pub async fn handle_file_chunk(&self, frame: FileChunkFrame) {
        let transfer_id = frame.transfer_id;

        enum ChunkTarget {
            Buffered,
            EarlyOverflow(Arc<AtomicBool>),
            Active(
                Arc<AsyncMutex<Option<IncomingFileTransfer>>>,
                Arc<AtomicBool>,
                FileChunkFrame,
            ),
            Ignore,
        }

        let target = {
            let mut guard = match self.inner.state.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            if guard.cancelled_ids.contains(&transfer_id) {
                ChunkTarget::Ignore
            } else {
                match guard.downloads.get_mut(&transfer_id) {
                    Some(DownloadSlot::Pending {
                        cancelled,
                        early_chunks,
                    }) if !cancelled.load(Ordering::Acquire) => {
                        if early_chunks.len() >= MAX_EARLY_DOWNLOAD_CHUNKS {
                            ChunkTarget::EarlyOverflow(Arc::clone(cancelled))
                        } else {
                            early_chunks.push(frame);
                            ChunkTarget::Buffered
                        }
                    }
                    Some(DownloadSlot::Active {
                        transfer,
                        cancelled,
                    }) if !cancelled.load(Ordering::Acquire) => {
                        ChunkTarget::Active(Arc::clone(transfer), Arc::clone(cancelled), frame)
                    }
                    _ => ChunkTarget::Ignore,
                }
            }
        };

        let (transfer_arc, cancelled, frame) = match target {
            ChunkTarget::Buffered | ChunkTarget::Ignore => return,
            ChunkTarget::EarlyOverflow(cancelled) => {
                cancelled.store(true, Ordering::Release);
                self.fail_pending_download(
                    transfer_id,
                    &cancelled,
                    format!(
                        "download exceeded early chunk buffer limit ({MAX_EARLY_DOWNLOAD_CHUNKS})"
                    ),
                )
                .await;
                return;
            }
            ChunkTarget::Active(transfer, cancelled, frame) => (transfer, cancelled, frame),
        };

        let transfer_guard = transfer_arc.lock_owned().await;
        let _ = self
            .process_active_download_chunk(transfer_id, transfer_guard, &cancelled, frame)
            .await;
    }

    /// Writes a single chunk for an active download, returning `Ok(None)` if the transfer finished
    /// or stopped (failed/cancelled) and no further buffered chunks should be processed.
    async fn process_active_download_chunk(
        &self,
        transfer_id: u64,
        mut transfer_guard: tokio::sync::OwnedMutexGuard<Option<IncomingFileTransfer>>,
        cancelled: &Arc<AtomicBool>,
        frame: FileChunkFrame,
    ) -> Option<tokio::sync::OwnedMutexGuard<Option<IncomingFileTransfer>>> {
        if cancelled.load(Ordering::Acquire) || transfer_guard.is_none() {
            return None;
        }

        let is_last = (frame.flags & FILE_FLAG_LAST_CHUNK) != 0;
        let seq = frame.seq;
        let payload = frame.payload;
        let write_res = tokio::task::spawn_blocking(move || {
            let outcome = transfer_guard
                .as_mut()
                .map(|transfer| transfer.write_chunk(seq, &payload));
            (transfer_guard, outcome)
        })
        .await;

        let (mut transfer_guard, outcome_opt) = match write_res {
            Ok(pair) => pair,
            Err(err) => {
                self.fail_active_download(
                    transfer_id,
                    cancelled,
                    None,
                    format!("download write task failed: {err}"),
                )
                .await;
                return None;
            }
        };

        let outcome = outcome_opt?;

        let bytes_written = match outcome {
            Ok(bytes) => bytes,
            Err(err) => {
                let maybe_transfer = transfer_guard.take();
                drop(transfer_guard);
                self.fail_active_download(
                    transfer_id,
                    cancelled,
                    maybe_transfer,
                    err.to_string(),
                )
                .await;
                return None;
            }
        };

        if let Ok(mut guard) = self.inner.state.lock() {
            if !guard.cancelled_ids.contains(&transfer_id) {
                if let Some(progress) = guard.progress.get_mut(&transfer_id) {
                    if !progress.state.is_terminal() {
                        progress.bytes_done = bytes_written;
                    }
                }
            }
        }

        if is_last {
            let still_active = {
                let mut guard = match self.inner.state.lock() {
                    Ok(g) => g,
                    Err(_) => return None,
                };
                if guard.cancelled_ids.contains(&transfer_id) || cancelled.load(Ordering::Acquire) {
                    guard.downloads.remove(&transfer_id);
                    false
                } else {
                    matches!(
                        guard.downloads.remove(&transfer_id),
                        Some(DownloadSlot::Active { cancelled: current, .. })
                            if Arc::ptr_eq(&current, cancelled)
                    )
                }
            };

            let transfer = transfer_guard.take()?;
            drop(transfer_guard);

            if !still_active {
                cancel_incoming_blocking(transfer, "cancelled_before_finish").await;
                return None;
            }

            let finish_res = tokio::task::spawn_blocking(move || transfer.finish()).await;
            match finish_res {
                Ok(Ok(final_path)) => {
                    if let Ok(mut guard) = self.inner.state.lock() {
                        if !guard.cancelled_ids.contains(&transfer_id) {
                            if let Some(progress) = guard.progress.get_mut(&transfer_id) {
                                if !progress.state.is_terminal() {
                                    progress.state = TransferState::Completed;
                                    progress.local_path = Some(final_path);
                                }
                            }
                        }
                    }
                }
                Ok(Err(err)) => {
                    self.mark_download_failed(transfer_id, err.to_string());
                }
                Err(err) => {
                    self.mark_download_failed(
                        transfer_id,
                        format!("download finish task failed: {err}"),
                    );
                }
            }
            return None;
        }

        if !cancelled.load(Ordering::Acquire) {
            let _ = self
                .inner
                .transport
                .send_control(&ControlMessage::FileControl(
                    FileControlMessage::WindowCredit {
                        transfer_id,
                        credits: DOWNLOAD_CREDIT_BATCH,
                    },
                ))
                .await;
        }
        Some(transfer_guard)
    }

    /// Cancels all pending and active transfers and deletes any in-flight `.part` files.
    pub async fn on_disconnect(&self) {
        let (uploads, downloads) = {
            let mut guard = match self.inner.state.lock() {
                Ok(g) => g,
                Err(_) => return,
            };

            for id in std::mem::take(&mut guard.pending_downloads) {
                guard.cancelled_ids.insert(id);
            }
            let uploads: Vec<UploadSlot> = std::mem::take(&mut guard.uploads)
                .into_iter()
                .map(|(id, slot)| {
                    guard.cancelled_ids.insert(id);
                    slot
                })
                .collect();
            let downloads: Vec<DownloadSlot> = std::mem::take(&mut guard.downloads)
                .into_iter()
                .map(|(id, slot)| {
                    guard.cancelled_ids.insert(id);
                    slot
                })
                .collect();

            for progress in guard.progress.values_mut() {
                if !progress.state.is_terminal() {
                    progress.state = TransferState::Cancelled;
                }
            }
            (uploads, downloads)
        };

        for slot in uploads {
            match slot {
                UploadSlot::Pending {
                    cancelled,
                    cancel_tx,
                } => {
                    cancelled.store(true, Ordering::Release);
                    let _ = cancel_tx.send(true);
                }
                UploadSlot::Active {
                    transfer,
                    cancelled,
                    cancel_tx,
                    ..
                } => {
                    cancelled.store(true, Ordering::Release);
                    let _ = cancel_tx.send(true);
                    drop_outgoing_arc(transfer).await;
                }
            }
        }

        for slot in downloads {
            match slot {
                DownloadSlot::Pending { cancelled, .. } => {
                    cancelled.store(true, Ordering::Release);
                }
                DownloadSlot::Active {
                    transfer,
                    cancelled,
                } => {
                    cancelled.store(true, Ordering::Release);
                    cancel_incoming_arc(transfer, "disconnect").await;
                }
            }
        }
    }

    fn next_id(&self) -> u64 {
        self.inner.next_transfer_id.fetch_add(1, Ordering::Relaxed)
    }

    fn lock_state(&self) -> Result<std::sync::MutexGuard<'_, FileManagerState>, ClientError> {
        self.inner
            .state
            .lock()
            .map_err(|_| ClientError::FileTransfer("file manager lock poisoned".to_owned()))
    }

    fn fail_upload_before_start(&self, transfer_id: u64, reason: String) {
        if let Ok(mut guard) = self.inner.state.lock() {
            guard.uploads.remove(&transfer_id);
            if let Some(progress) = guard.progress.get_mut(&transfer_id) {
                if !progress.state.is_terminal() {
                    progress.state = TransferState::Failed(reason);
                }
            }
        }
    }

    async fn handle_download_start(
        &self,
        transfer_id: u64,
        filename: String,
        total_bytes: u64,
        sha256_hex: String,
    ) {
        let cancelled = Arc::new(AtomicBool::new(false));
        let reserved = {
            let mut guard = match self.inner.state.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            if guard.cancelled_ids.contains(&transfer_id)
                || !guard.pending_downloads.remove(&transfer_id)
            {
                false
            } else {
                guard.downloads.insert(
                    transfer_id,
                    DownloadSlot::Pending {
                        cancelled: Arc::clone(&cancelled),
                        early_chunks: Vec::new(),
                    },
                );
                if let Some(progress) = guard.progress.get_mut(&transfer_id) {
                    progress.filename = filename.clone();
                    progress.total_bytes = total_bytes;
                    progress.state = TransferState::Active;
                }
                true
            }
        };

        if !reserved {
            return;
        }

        let receive_dir = self.inner.receive_dir.clone();
        let started = tokio::task::spawn_blocking(move || {
            IncomingFileTransfer::start(
                &receive_dir,
                transfer_id,
                &filename,
                total_bytes,
                sha256_hex,
            )
        })
        .await;

        let transfer = match started {
            Ok(Ok(t)) => t,
            Ok(Err(err)) => {
                self.fail_pending_download(transfer_id, &cancelled, err.to_string())
                    .await;
                return;
            }
            Err(err) => {
                self.fail_pending_download(
                    transfer_id,
                    &cancelled,
                    format!("download start task failed: {err}"),
                )
                .await;
                return;
            }
        };

        let install_outcome = match self.inner.state.lock() {
            Ok(mut guard) => {
                let same_pending = matches!(
                    guard.downloads.get(&transfer_id),
                    Some(DownloadSlot::Pending { cancelled: current, .. })
                        if Arc::ptr_eq(current, &cancelled)
                );
                if guard.cancelled_ids.contains(&transfer_id)
                    || cancelled.load(Ordering::Acquire)
                    || !same_pending
                {
                    if same_pending {
                        guard.downloads.remove(&transfer_id);
                    }
                    Err(transfer)
                } else {
                    let early_chunks = match guard.downloads.remove(&transfer_id) {
                        Some(DownloadSlot::Pending { early_chunks, .. }) => early_chunks,
                        _ => Vec::new(),
                    };
                    let transfer_arc = Arc::new(AsyncMutex::new(Some(transfer)));
                    // Acquire the fresh AsyncMutex before dropping the state lock so any chunk
                    // arriving right after Active is installed queues strictly behind early_chunks.
                    let locked_guard = if early_chunks.is_empty() {
                        None
                    } else {
                        Arc::clone(&transfer_arc).try_lock_owned().ok()
                    };
                    guard.downloads.insert(
                        transfer_id,
                        DownloadSlot::Active {
                            transfer: transfer_arc,
                            cancelled: Arc::clone(&cancelled),
                        },
                    );
                    Ok((early_chunks, locked_guard))
                }
            }
            Err(_) => Err(transfer),
        };

        let (early_chunks, mut transfer_guard_opt) = match install_outcome {
            Ok(pair) => pair,
            Err(transfer) => {
                cancel_incoming_blocking(transfer, "cancelled_during_start").await;
                return;
            }
        };

        if !early_chunks.is_empty() {
            for frame in early_chunks {
                let Some(guard) = transfer_guard_opt.take() else {
                    break;
                };
                transfer_guard_opt = self
                    .process_active_download_chunk(transfer_id, guard, &cancelled, frame)
                    .await;
            }
        }
    }

    async fn fail_pending_download(
        &self,
        transfer_id: u64,
        cancelled: &Arc<AtomicBool>,
        reason: String,
    ) {
        let should_notify = {
            let mut guard = match self.inner.state.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            let same_pending = matches!(
                guard.downloads.get(&transfer_id),
                Some(DownloadSlot::Pending { cancelled: current, .. })
                    if Arc::ptr_eq(current, cancelled)
            );
            if same_pending {
                guard.downloads.remove(&transfer_id);
            }
            if guard.cancelled_ids.insert(transfer_id) {
                if let Some(progress) = guard.progress.get_mut(&transfer_id) {
                    if !progress.state.is_terminal() {
                        progress.state = TransferState::Failed(reason);
                    }
                }
                true
            } else {
                false
            }
        };

        if should_notify {
            let _ = self
                .inner
                .transport
                .send_control(&ControlMessage::FileControl(
                    FileControlMessage::TransferCancel { transfer_id },
                ))
                .await;
        }
    }

    async fn fail_active_download(
        &self,
        transfer_id: u64,
        cancelled: &Arc<AtomicBool>,
        transfer: Option<IncomingFileTransfer>,
        reason: String,
    ) {
        cancelled.store(true, Ordering::Release);
        let should_notify = {
            let mut guard = match self.inner.state.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            guard.downloads.remove(&transfer_id);
            let newly_cancelled = guard.cancelled_ids.insert(transfer_id);
            if let Some(progress) = guard.progress.get_mut(&transfer_id) {
                if !progress.state.is_terminal() {
                    progress.state = TransferState::Failed(reason);
                }
            }
            newly_cancelled
        };

        if let Some(t) = transfer {
            cancel_incoming_blocking(t, "write_error").await;
        }

        if should_notify {
            let _ = self
                .inner
                .transport
                .send_control(&ControlMessage::FileControl(
                    FileControlMessage::TransferCancel { transfer_id },
                ))
                .await;
        }
    }

    fn mark_download_failed(&self, transfer_id: u64, reason: String) {
        if let Ok(mut guard) = self.inner.state.lock() {
            guard.cancelled_ids.insert(transfer_id);
            if let Some(progress) = guard.progress.get_mut(&transfer_id) {
                if !progress.state.is_terminal() {
                    progress.state = TransferState::Failed(reason);
                }
            }
        }
    }

    async fn cancel_local(&self, transfer_id: u64) -> bool {
        let (was_active, upload_slot, download_slot) = {
            let mut guard = match self.inner.state.lock() {
                Ok(g) => g,
                Err(_) => return false,
            };
            let was_pending_dl = guard.pending_downloads.remove(&transfer_id);
            let upload_slot = guard.uploads.remove(&transfer_id);
            let download_slot = guard.downloads.remove(&transfer_id);
            let was_active = was_pending_dl || upload_slot.is_some() || download_slot.is_some();
            guard.cancelled_ids.insert(transfer_id);

            if let Some(progress) = guard.progress.get_mut(&transfer_id) {
                if !progress.state.is_terminal() {
                    progress.state = TransferState::Cancelled;
                }
            }
            (was_active, upload_slot, download_slot)
        };

        if let Some(slot) = upload_slot {
            match slot {
                UploadSlot::Pending {
                    cancelled,
                    cancel_tx,
                } => {
                    cancelled.store(true, Ordering::Release);
                    let _ = cancel_tx.send(true);
                }
                UploadSlot::Active {
                    transfer,
                    cancelled,
                    cancel_tx,
                    ..
                } => {
                    cancelled.store(true, Ordering::Release);
                    let _ = cancel_tx.send(true);
                    drop_outgoing_arc(transfer).await;
                }
            }
        }

        if let Some(slot) = download_slot {
            match slot {
                DownloadSlot::Pending { cancelled, .. } => {
                    cancelled.store(true, Ordering::Release);
                }
                DownloadSlot::Active {
                    transfer,
                    cancelled,
                } => {
                    cancelled.store(true, Ordering::Release);
                    cancel_incoming_arc(transfer, "transfer_cancel").await;
                }
            }
        }

        was_active
    }

    async fn fail_transfer_from_remote(&self, transfer_id: u64, reason: String) {
        let (upload_slot, download_slot) = {
            let mut guard = match self.inner.state.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            guard.pending_downloads.remove(&transfer_id);
            let upload_slot = guard.uploads.remove(&transfer_id);
            let download_slot = guard.downloads.remove(&transfer_id);
            guard.cancelled_ids.insert(transfer_id);
            if let Some(progress) = guard.progress.get_mut(&transfer_id) {
                if !progress.state.is_terminal() {
                    progress.state = TransferState::Failed(reason);
                }
            }
            (upload_slot, download_slot)
        };

        if let Some(slot) = upload_slot {
            match slot {
                UploadSlot::Pending {
                    cancelled,
                    cancel_tx,
                } => {
                    cancelled.store(true, Ordering::Release);
                    let _ = cancel_tx.send(true);
                }
                UploadSlot::Active {
                    transfer,
                    cancelled,
                    cancel_tx,
                    ..
                } => {
                    cancelled.store(true, Ordering::Release);
                    let _ = cancel_tx.send(true);
                    drop_outgoing_arc(transfer).await;
                }
            }
        }

        if let Some(slot) = download_slot {
            match slot {
                DownloadSlot::Pending { cancelled, .. } => {
                    cancelled.store(true, Ordering::Release);
                }
                DownloadSlot::Active {
                    transfer,
                    cancelled,
                } => {
                    cancelled.store(true, Ordering::Release);
                    cancel_incoming_arc(transfer, "remote_error").await;
                }
            }
        }
    }
}

async fn pump_outgoing_upload(
    inner: Arc<FileManagerInner>,
    transfer_id: u64,
    transfer_arc: Arc<AsyncMutex<Option<OutgoingFileTransfer>>>,
    pending_credits: Arc<AtomicU32>,
    credit_notify: Arc<Notify>,
    cancelled: Arc<AtomicBool>,
    mut cancel_rx: watch::Receiver<bool>,
) {
    loop {
        if cancelled.load(Ordering::Acquire) || *cancel_rx.borrow() {
            break;
        }

        let extra_credits = pending_credits.swap(0, Ordering::AcqRel);
        let mut guard = Arc::clone(&transfer_arc).lock_owned().await;
        let step_res = tokio::task::spawn_blocking(move || {
            let outcome = match guard.as_mut() {
                Some(transfer) => {
                    if extra_credits > 0 {
                        transfer.add_credits(extra_credits);
                    }
                    let res = transfer.next_chunk();
                    let is_done = transfer.is_done();
                    (res, is_done)
                }
                None => (Ok(None), true),
            };
            (guard, outcome)
        })
        .await;

        let (_guard, (chunk_res, is_done)) = match step_res {
            Ok(pair) => pair,
            Err(err) => {
                fail_upload_runtime(&inner, transfer_id, &cancelled, format!("upload read failed: {err}")).await;
                break;
            }
        };

        match chunk_res {
            Ok(Some(frame)) => {
                if cancelled.load(Ordering::Acquire) || *cancel_rx.borrow() {
                    break;
                }
                let payload_len = u64::try_from(frame.payload.len()).unwrap_or(u64::MAX);
                let is_last = (frame.flags & FILE_FLAG_LAST_CHUNK) != 0;
                if let Err(err) = inner.transport.send_file_chunk(&frame).await {
                    if !cancelled.load(Ordering::Acquire) {
                        fail_upload_runtime(&inner, transfer_id, &cancelled, err.to_string()).await;
                    }
                    break;
                }
                if let Ok(mut state) = inner.state.lock() {
                    if let Some(progress) = state.progress.get_mut(&transfer_id) {
                        if !progress.state.is_terminal() {
                            progress.bytes_done = progress.bytes_done.saturating_add(payload_len);
                        }
                    }
                }
                if is_last || is_done {
                    break;
                }
            }
            Ok(None) => {
                if is_done {
                    break;
                }
                tokio::select! {
                    _ = credit_notify.notified() => {}
                    changed = cancel_rx.changed() => {
                        if changed.is_err() || *cancel_rx.borrow() {
                            break;
                        }
                    }
                }
            }
            Err(err) => {
                fail_upload_runtime(&inner, transfer_id, &cancelled, err.to_string()).await;
                break;
            }
        }
    }

    drop_outgoing_arc(transfer_arc).await;
}

async fn fail_upload_runtime(
    inner: &FileManagerInner,
    transfer_id: u64,
    cancelled: &AtomicBool,
    reason: String,
) {
    cancelled.store(true, Ordering::Release);
    let should_notify = {
        let mut guard = match inner.state.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        guard.uploads.remove(&transfer_id);
        let newly_cancelled = guard.cancelled_ids.insert(transfer_id);
        if let Some(progress) = guard.progress.get_mut(&transfer_id) {
            if !progress.state.is_terminal() {
                progress.state = TransferState::Failed(reason);
            }
        }
        newly_cancelled
    };

    if should_notify {
        let _ = inner
            .transport
            .send_control(&ControlMessage::FileControl(
                FileControlMessage::TransferCancel { transfer_id },
            ))
            .await;
    }
}

async fn cancel_incoming_arc(
    transfer_arc: Arc<AsyncMutex<Option<IncomingFileTransfer>>>,
    context: &'static str,
) {
    let maybe_transfer = transfer_arc.lock().await.take();
    if let Some(transfer) = maybe_transfer {
        cancel_incoming_blocking(transfer, context).await;
    }
}

async fn cancel_incoming_blocking(transfer: IncomingFileTransfer, context: &'static str) {
    match tokio::task::spawn_blocking(move || transfer.cancel()).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            tracing::warn!(error = %err, context, "failed to cancel incoming file transfer");
        }
        Err(err) => {
            tracing::warn!(error = %err, context, "incoming transfer cancel task failed");
        }
    }
}

async fn drop_outgoing_arc(transfer_arc: Arc<AsyncMutex<Option<OutgoingFileTransfer>>>) {
    let maybe_transfer = transfer_arc.lock().await.take();
    if let Some(transfer) = maybe_transfer {
        let _ = tokio::task::spawn_blocking(move || drop(transfer)).await;
    }
}

fn extract_remote_filename(remote_path: &str) -> String {
    remote_path
        .rsplit('/')
        .find(|segment| !segment.is_empty())
        .unwrap_or(remote_path)
        .to_owned()
}
