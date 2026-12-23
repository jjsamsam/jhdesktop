#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jhdesk_client::clipboard::{DesktopClipboardBackend, DesktopClipboardSync};
use jhdesk_client::files::{
    DesktopFileManager, FileTransport, TransferDirection, TransferState, TransportFuture,
};
use jhdesk_client::rtc::{ClientConnectionEvent, DesktopRtcClient, VideoCodec};
use jhdesk_client::store::{SavedHost, UngrabChord};
use jhdesk_client::ClientError;
use jhdesk_core::auth::AuthManager;
use jhdesk_core::clipboard::MAX_CLIPBOARD_BYTES;
use jhdesk_core::file_transfer::{DEFAULT_OUTGOING_CHUNK_BYTES, FILE_FLAG_LAST_CHUNK};
use jhdesk_core::keymap::{KeyMapConfig, KeyMapPreset, KoreanToggleTarget};
use jhdesk_core::protocol::{
    ClipboardMessage, ControlMessage, DirEntryInfo, DisplayInfo, FileChunkFrame,
    FileControlMessage, FitMode, InputEvent,
};
use jhdesk_core::CoreError;
use jhdesk_host::capture::SyntheticCaptureSource;
use jhdesk_host::clipboard_sync::{ClipboardBackend, ClipboardSync};
use jhdesk_host::encoder::{PassthroughTestEncoder, VideoCodec as HostVideoCodec};
use jhdesk_host::input::{GuardedInputDispatcher, InputSink};
use jhdesk_host::network::{load_or_provision_tls, TailscaleIdentity};
use jhdesk_host::rtc::{NoopPowerHook, RtcHostDeps, RtcSessionConfig, RtcSessionManager};
use jhdesk_host::server::{bind_tcp_listener, run_https_server_with_listener, ServerState};
use jhdesk_host::HostError;
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, Mutex, Notify, RwLock};
use tokio::time::timeout;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

static NEXT_DIR_ID: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let id = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let path = std::env::temp_dir().join(format!(
            "jhdesk-client-clip-files-{prefix}-{}-{id}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn deterministic_bytes(len: usize, mul: usize, add: usize) -> Vec<u8> {
    (0..len)
        .map(|i| ((i.wrapping_mul(mul).wrapping_add(add)) % 251) as u8)
        .collect()
}

fn list_part_files(dir: &Path) -> Result<Vec<PathBuf>, std::io::Error> {
    let mut parts = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().and_then(|s| s.to_str()) == Some("part") {
            parts.push(path);
        }
    }
    Ok(parts)
}

#[derive(Default)]
struct MockDesktopClipboard {
    current: Option<String>,
    writes: Vec<String>,
    fail_next_set: bool,
}

impl DesktopClipboardBackend for MockDesktopClipboard {
    fn get_text(&mut self) -> Result<Option<String>, ClientError> {
        Ok(self.current.clone())
    }

    fn set_text(&mut self, text: &str) -> Result<(), ClientError> {
        if self.fail_next_set {
            self.fail_next_set = false;
            return Err(ClientError::Clipboard("simulated write failure".to_owned()));
        }
        self.current = Some(text.to_owned());
        self.writes.push(text.to_owned());
        Ok(())
    }
}

#[derive(Default)]
struct MockTransportState {
    controls: Vec<ControlMessage>,
    chunks: Vec<FileChunkFrame>,
}

struct MockTransport {
    state: StdMutex<MockTransportState>,
    control_notify: Notify,
    chunk_notify: Notify,
}

impl MockTransport {
    fn new() -> Self {
        Self {
            state: StdMutex::new(MockTransportState::default()),
            control_notify: Notify::new(),
            chunk_notify: Notify::new(),
        }
    }

    fn controls(&self) -> Result<Vec<ControlMessage>, ClientError> {
        self.state
            .lock()
            .map(|guard| guard.controls.clone())
            .map_err(|_| ClientError::FileTransfer("mock lock poisoned".to_owned()))
    }

    fn chunks(&self) -> Result<Vec<FileChunkFrame>, ClientError> {
        self.state
            .lock()
            .map(|guard| guard.chunks.clone())
            .map_err(|_| ClientError::FileTransfer("mock lock poisoned".to_owned()))
    }

    async fn wait_for_chunks(&self, expected: usize) -> TestResult {
        timeout(Duration::from_secs(5), async {
            loop {
                let notified = self.chunk_notify.notified();
                if self.chunks()?.len() >= expected {
                    return Ok::<(), ClientError>(());
                }
                notified.await;
            }
        })
        .await??;
        Ok(())
    }

    async fn wait_for_control<F>(&self, predicate: F) -> TestResult
    where
        F: Fn(&ControlMessage) -> bool,
    {
        timeout(Duration::from_secs(5), async {
            loop {
                let notified = self.control_notify.notified();
                if self.controls()?.iter().any(&predicate) {
                    return Ok::<(), ClientError>(());
                }
                notified.await;
            }
        })
        .await??;
        Ok(())
    }
}

impl FileTransport for MockTransport {
    fn send_control<'a>(
        &'a self,
        msg: &'a ControlMessage,
    ) -> TransportFuture<'a, Result<(), ClientError>> {
        let res = self
            .state
            .lock()
            .map(|mut guard| guard.controls.push(msg.clone()))
            .map_err(|_| ClientError::FileTransfer("mock lock poisoned".to_owned()));
        self.control_notify.notify_waiters();
        Box::pin(async move { res })
    }

    fn send_file_chunk<'a>(
        &'a self,
        frame: &'a FileChunkFrame,
    ) -> TransportFuture<'a, Result<(), ClientError>> {
        let res = self
            .state
            .lock()
            .map(|mut guard| guard.chunks.push(frame.clone()))
            .map_err(|_| ClientError::FileTransfer("mock lock poisoned".to_owned()));
        self.chunk_notify.notify_waiters();
        Box::pin(async move { res })
    }
}

#[test]
fn desktop_clipboard_sync_prevents_remote_echo_and_enforces_10mib_cap() -> TestResult {
    let mut sync = DesktopClipboardSync::new(MockDesktopClipboard::default());

    // Empty clipboard emits nothing.
    assert_eq!(sync.poll_local()?, None);

    // Local copy is emitted once with matching SHA-256, then suppressed on re-poll.
    sync.backend_mut().current = Some("local-text-한글".to_owned());
    let local_msg = sync
        .poll_local()?
        .ok_or("expected local clipboard message")?;
    assert_eq!(local_msg.text, "local-text-한글");
    assert_eq!(local_msg.sha256_hex, sha256_hex(b"local-text-\xed\x95\x9c\xea\xb8\x80"));
    assert_eq!(sync.poll_local()?, None);

    // Remote echo of our own local text is ignored without rewriting OS clipboard.
    assert!(!sync.apply_remote(&local_msg)?);
    assert!(sync.backend_mut().writes.is_empty());

    // Bad SHA-256 is rejected without modifying clipboard or guard state.
    let bad_hash_msg = ClipboardMessage {
        text: "remote-bad".to_owned(),
        sha256_hex: sha256_hex(b"different"),
    };
    assert!(matches!(
        sync.apply_remote(&bad_hash_msg),
        Err(ClientError::Clipboard(_))
    ));
    assert!(sync.backend_mut().writes.is_empty());

    // Failed backend write rolls back guard so retry succeeds cleanly.
    let remote_msg = ClipboardMessage {
        text: "remote-value".to_owned(),
        sha256_hex: sha256_hex(b"remote-value"),
    };
    sync.backend_mut().fail_next_set = true;
    assert!(matches!(
        sync.apply_remote(&remote_msg),
        Err(ClientError::Clipboard(_))
    ));
    assert!(sync.apply_remote(&remote_msg)?);
    assert_eq!(sync.backend_mut().writes, vec!["remote-value".to_owned()]);
    assert_eq!(sync.backend_mut().current.as_deref(), Some("remote-value"));

    // Polling immediately after remote apply must suppress echo loop.
    assert_eq!(sync.poll_local()?, None);

    // Re-applying identical remote payload is a no-op.
    assert!(!sync.apply_remote(&remote_msg)?);
    assert_eq!(sync.backend_mut().writes.len(), 1);

    // Exact 10 MiB cap succeeds; 10 MiB + 1 byte is rejected on both directions.
    let exact_cap = "a".repeat(MAX_CLIPBOARD_BYTES);
    let exact_msg = ClipboardMessage {
        sha256_hex: sha256_hex(exact_cap.as_bytes()),
        text: exact_cap,
    };
    assert!(sync.apply_remote(&exact_msg)?);
    assert_eq!(sync.poll_local()?, None);

    let oversize = "b".repeat(MAX_CLIPBOARD_BYTES + 1);
    let oversize_msg = ClipboardMessage {
        sha256_hex: sha256_hex(oversize.as_bytes()),
        text: oversize.clone(),
    };
    assert_eq!(
        sync.apply_remote(&oversize_msg),
        Err(ClientError::Core(CoreError::PayloadTooLarge))
    );
    sync.backend_mut().current = Some(oversize);
    assert_eq!(
        sync.poll_local(),
        Err(ClientError::Core(CoreError::PayloadTooLarge))
    );

    Ok(())
}

#[tokio::test]
async fn desktop_file_manager_uploads_32kib_chunks_downloads_with_sha256_and_cleans_part_on_cancel(
) -> TestResult {
    let dir = TempDir::new("unit")?;
    let recv_dir = dir.path.join("recv");
    fs::create_dir_all(&recv_dir)?;

    let transport = Arc::new(MockTransport::new());
    let transport_dyn: Arc<dyn FileTransport> = transport.clone();
    let manager = DesktopFileManager::new(transport_dyn, recv_dir.clone());

    // 1. Directory listing.
    manager.request_dir(Some("/shared".to_owned())).await?;
    transport
        .wait_for_control(|msg| {
            matches!(
                msg,
                ControlMessage::FileControl(FileControlMessage::ListDir {
                    path: Some(p)
                }) if p == "/shared"
            )
        })
        .await?;
    let sample_entries = vec![DirEntryInfo {
        name: "notes.txt".to_owned(),
        is_dir: false,
        size_bytes: 123,
        modified_unix: 1_700_000_000,
    }];
    manager
        .handle_file_control(FileControlMessage::DirEntries {
            path: "/shared".to_owned(),
            entries: sample_entries.clone(),
        })
        .await;
    assert_eq!(manager.current_dir().as_deref(), Some("/shared"));
    assert_eq!(manager.entries(), sample_entries);

    // 2. Upload 100 KiB file in 32 KiB chunks paced by WindowCredit.
    let upload_data = deterministic_bytes(100 * 1024, 37, 5);
    let upload_sha = sha256_hex(&upload_data);
    let upload_path = dir.path.join("upload.bin");
    fs::write(&upload_path, &upload_data)?;

    let upload_id = manager.enqueue_upload(upload_path).await?;
    transport
        .wait_for_control(|msg| {
            matches!(
                msg,
                ControlMessage::FileControl(FileControlMessage::UploadStart {
                    transfer_id,
                    filename,
                    total_bytes,
                    sha256_hex,
                }) if *transfer_id == upload_id
                    && filename == "upload.bin"
                    && *total_bytes == upload_data.len() as u64
                    && sha256_hex == &upload_sha
            )
        })
        .await?;

    // Uploads start with 0 credits and wait for the host's initial WindowCredit.
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(transport.chunks()?.len(), 0);

    manager
        .handle_file_control(FileControlMessage::WindowCredit {
            transfer_id: upload_id,
            credits: 1,
        })
        .await;
    transport.wait_for_chunks(1).await?;
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(transport.chunks()?.len(), 1);

    let mut reassembled = Vec::new();
    for expected_idx in 1..4usize {
        manager
            .handle_file_control(FileControlMessage::WindowCredit {
                transfer_id: upload_id,
                credits: 1,
            })
            .await;
        transport.wait_for_chunks(expected_idx + 1).await?;
    }

    let sent_chunks = transport.chunks()?;
    assert_eq!(sent_chunks.len(), 4);
    for (idx, chunk) in sent_chunks.iter().enumerate() {
        assert_eq!(chunk.transfer_id, upload_id);
        assert_eq!(chunk.seq, idx as u64);
        assert!(chunk.payload.len() <= DEFAULT_OUTGOING_CHUNK_BYTES);
        let expect_last = idx == 3;
        assert_eq!((chunk.flags & FILE_FLAG_LAST_CHUNK) != 0, expect_last);
        reassembled.extend_from_slice(&chunk.payload);
    }
    assert_eq!(reassembled, upload_data);
    assert_eq!(sha256_hex(&reassembled), upload_sha);

    // Upload remains Active until host sends TransferComplete.
    let pre_complete = manager
        .progress_snapshot()
        .into_iter()
        .find(|p| p.transfer_id == upload_id)
        .ok_or("missing upload progress")?;
    assert_eq!(pre_complete.direction, TransferDirection::Upload);
    assert_eq!(pre_complete.state, TransferState::Active);

    manager
        .handle_file_control(FileControlMessage::TransferComplete {
            transfer_id: upload_id,
        })
        .await;
    let post_complete = manager
        .progress_snapshot()
        .into_iter()
        .find(|p| p.transfer_id == upload_id)
        .ok_or("missing completed upload progress")?;
    assert_eq!(post_complete.state, TransferState::Completed);
    assert_eq!(post_complete.bytes_done, upload_data.len() as u64);

    // 3. Download 100 KiB file with WindowCredit flow control and SHA-256 verification.
    let dl_data = deterministic_bytes(100 * 1024, 91, 13);
    let dl_sha = sha256_hex(&dl_data);
    let dl_id = manager.request_download("dir/good.bin".to_owned()).await?;
    assert_ne!(dl_id, upload_id);
    transport
        .wait_for_control(|msg| {
            matches!(
                msg,
                ControlMessage::FileControl(FileControlMessage::DownloadRequest {
                    transfer_id,
                    path,
                }) if *transfer_id == dl_id && path == "dir/good.bin"
            )
        })
        .await?;

    manager
        .handle_file_control(FileControlMessage::DownloadStart {
            transfer_id: dl_id,
            filename: "good.bin".to_owned(),
            total_bytes: dl_data.len() as u64,
            sha256_hex: dl_sha.clone(),
        })
        .await;
    assert_eq!(list_part_files(&recv_dir)?.len(), 1);

    let dl_slices: Vec<&[u8]> = dl_data.chunks(DEFAULT_OUTGOING_CHUNK_BYTES).collect();
    for (seq, slice) in dl_slices.iter().enumerate() {
        let is_last = seq + 1 == dl_slices.len();
        manager
            .handle_file_chunk(FileChunkFrame {
                transfer_id: dl_id,
                seq: seq as u64,
                flags: if is_last { FILE_FLAG_LAST_CHUNK } else { 0 },
                payload: (*slice).to_vec(),
            })
            .await;
    }

    let credit_count = transport
        .controls()?
        .iter()
        .filter(|msg| {
            matches!(
                msg,
                ControlMessage::FileControl(FileControlMessage::WindowCredit {
                    transfer_id,
                    credits: 1,
                }) if *transfer_id == dl_id
            )
        })
        .count();
    assert_eq!(credit_count, dl_slices.len() - 1);
    assert!(list_part_files(&recv_dir)?.is_empty());

    let dl_progress = manager
        .progress_snapshot()
        .into_iter()
        .find(|p| p.transfer_id == dl_id)
        .ok_or("missing download progress")?;
    assert_eq!(dl_progress.state, TransferState::Completed);
    assert_eq!(dl_progress.bytes_done, dl_data.len() as u64);
    assert_eq!(
        dl_progress.local_path,
        Some(fs::canonicalize(&recv_dir)?.join("good.bin"))
    );
    assert_eq!(sha256_hex(&fs::read(recv_dir.join("good.bin"))?), dl_sha);

    // 4. Download SHA-256 mismatch fails and cleans up `.part`.
    let bad_dl_id = manager.request_download("dir/corrupt.bin".to_owned()).await?;
    manager
        .handle_file_control(FileControlMessage::DownloadStart {
            transfer_id: bad_dl_id,
            filename: "corrupt.bin".to_owned(),
            total_bytes: 16,
            sha256_hex: sha256_hex(&[0xaa; 16]),
        })
        .await;
    manager
        .handle_file_chunk(FileChunkFrame {
            transfer_id: bad_dl_id,
            seq: 0,
            flags: FILE_FLAG_LAST_CHUNK,
            payload: vec![0xbb; 16],
        })
        .await;
    assert!(list_part_files(&recv_dir)?.is_empty());
    assert!(!recv_dir.join("corrupt.bin").exists());
    let bad_progress = manager
        .progress_snapshot()
        .into_iter()
        .find(|p| p.transfer_id == bad_dl_id)
        .ok_or("missing bad download progress")?;
    assert!(matches!(bad_progress.state, TransferState::Failed(_)));

    // 5. Cancel active download removes `.part` and ignores late chunks.
    let cancel_dl_id = manager.request_download("dir/cancel.bin".to_owned()).await?;
    manager
        .handle_file_control(FileControlMessage::DownloadStart {
            transfer_id: cancel_dl_id,
            filename: "cancel.bin".to_owned(),
            total_bytes: 64,
            sha256_hex: sha256_hex(&[1u8; 64]),
        })
        .await;
    manager
        .handle_file_chunk(FileChunkFrame {
            transfer_id: cancel_dl_id,
            seq: 0,
            flags: 0,
            payload: vec![1u8; 32],
        })
        .await;
    assert_eq!(list_part_files(&recv_dir)?.len(), 1);
    manager.cancel(cancel_dl_id).await;
    assert!(list_part_files(&recv_dir)?.is_empty());
    transport
        .wait_for_control(|msg| {
            matches!(
                msg,
                ControlMessage::FileControl(FileControlMessage::TransferCancel { transfer_id })
                    if *transfer_id == cancel_dl_id
            )
        })
        .await?;
    manager
        .handle_file_chunk(FileChunkFrame {
            transfer_id: cancel_dl_id,
            seq: 1,
            flags: FILE_FLAG_LAST_CHUNK,
            payload: vec![1u8; 32],
        })
        .await;
    assert!(list_part_files(&recv_dir)?.is_empty());
    assert!(!recv_dir.join("cancel.bin").exists());

    // 6. Cancel PENDING download before DownloadStart must NEVER resurrect on late DownloadStart.
    let pending_cancel_id = manager.request_download("dir/late.bin".to_owned()).await?;
    manager.cancel(pending_cancel_id).await;
    transport
        .wait_for_control(|msg| {
            matches!(
                msg,
                ControlMessage::FileControl(FileControlMessage::TransferCancel { transfer_id })
                    if *transfer_id == pending_cancel_id
            )
        })
        .await?;
    manager
        .handle_file_control(FileControlMessage::DownloadStart {
            transfer_id: pending_cancel_id,
            filename: "late.bin".to_owned(),
            total_bytes: 32,
            sha256_hex: sha256_hex(&[2u8; 32]),
        })
        .await;
    manager
        .handle_file_chunk(FileChunkFrame {
            transfer_id: pending_cancel_id,
            seq: 0,
            flags: FILE_FLAG_LAST_CHUNK,
            payload: vec![2u8; 32],
        })
        .await;
    assert!(list_part_files(&recv_dir)?.is_empty());
    assert!(!recv_dir.join("late.bin").exists());
    let pending_cancel_progress = manager
        .progress_snapshot()
        .into_iter()
        .find(|p| p.transfer_id == pending_cancel_id)
        .ok_or("missing cancelled pending download progress")?;
    assert_eq!(pending_cancel_progress.state, TransferState::Cancelled);

    // 7. Cancel active upload stops pump and ignores late WindowCredit/TransferComplete.
    let cancel_up_id = manager.enqueue_upload(dir.path.join("upload.bin")).await?;
    let chunks_before_cancel = transport.chunks()?.len();
    manager.cancel(cancel_up_id).await;
    tokio::time::sleep(Duration::from_millis(70)).await;
    assert_eq!(transport.chunks()?.len(), chunks_before_cancel);
    manager
        .handle_file_control(FileControlMessage::WindowCredit {
            transfer_id: cancel_up_id,
            credits: 4,
        })
        .await;
    manager
        .handle_file_control(FileControlMessage::TransferComplete {
            transfer_id: cancel_up_id,
        })
        .await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(transport.chunks()?.len(), chunks_before_cancel);
    let cancel_up_progress = manager
        .progress_snapshot()
        .into_iter()
        .find(|p| p.transfer_id == cancel_up_id)
        .ok_or("missing cancelled upload progress")?;
    assert_eq!(cancel_up_progress.state, TransferState::Cancelled);

    // 8. on_disconnect cancels all in-flight transfers and deletes `.part` files.
    let disc_dl_id = manager.request_download("dir/disc.bin".to_owned()).await?;
    manager
        .handle_file_control(FileControlMessage::DownloadStart {
            transfer_id: disc_dl_id,
            filename: "disc.bin".to_owned(),
            total_bytes: 128,
            sha256_hex: sha256_hex(&[3u8; 128]),
        })
        .await;
    assert_eq!(list_part_files(&recv_dir)?.len(), 1);
    let disc_up_id = manager.enqueue_upload(dir.path.join("upload.bin")).await?;
    manager.on_disconnect().await;
    assert!(list_part_files(&recv_dir)?.is_empty());
    let snap = manager.progress_snapshot();
    for id in [disc_dl_id, disc_up_id] {
        let entry = snap
            .iter()
            .find(|p| p.transfer_id == id)
            .ok_or("missing disconnected transfer progress")?;
        assert_eq!(entry.state, TransferState::Cancelled);
    }

    Ok(())
}

#[tokio::test]
async fn early_transfer_complete_ignores_pending_upload_and_stops_active_pump() -> TestResult {
    let dir = TempDir::new("early-complete")?;
    let recv_dir = dir.path.join("recv");
    fs::create_dir_all(&recv_dir)?;

    let upload_data = deterministic_bytes(100 * 1024, 17, 3);
    let upload_path = dir.path.join("early.bin");
    fs::write(&upload_path, &upload_data)?;

    let transport = Arc::new(MockTransport::new());
    let manager = DesktopFileManager::new(
        Arc::clone(&transport) as Arc<dyn FileTransport>,
        recv_dir,
    );

    // Poll enqueue_upload once so transfer_id 1 is deterministically in UploadSlot::Pending
    // paused at spawn_blocking(OutgoingFileTransfer::open).
    let mut up_fut = Box::pin(manager.enqueue_upload(upload_path.clone()));
    assert!(matches!(futures_util::poll!(&mut up_fut), std::task::Poll::Pending));
    let pending_before = manager
        .progress_snapshot()
        .into_iter()
        .find(|p| p.transfer_id == 1)
        .ok_or("missing pending upload progress")?;
    assert_eq!(pending_before.state, TransferState::Pending);

    // Spurious early TransferComplete must NOT remove or complete a Pending upload.
    manager
        .handle_file_control(FileControlMessage::TransferComplete { transfer_id: 1 })
        .await;
    let pending_after = manager
        .progress_snapshot()
        .into_iter()
        .find(|p| p.transfer_id == 1)
        .ok_or("missing pending upload progress after early TransferComplete")?;
    assert_eq!(pending_after.state, TransferState::Pending);

    // Completing enqueue_upload transitions transfer 1 to Active (not Completed).
    let upload_id_1 = up_fut.await?;
    assert_eq!(upload_id_1, 1);
    let active_after = manager
        .progress_snapshot()
        .into_iter()
        .find(|p| p.transfer_id == upload_id_1)
        .ok_or("missing active upload progress")?;
    assert_eq!(active_after.state, TransferState::Active);

    // TransferComplete while pump is waiting on initial WindowCredit marks Completed and stops pump cleanly.
    manager
        .handle_file_control(FileControlMessage::TransferComplete {
            transfer_id: upload_id_1,
        })
        .await;
    let done_1 = manager
        .progress_snapshot()
        .into_iter()
        .find(|p| p.transfer_id == upload_id_1)
        .ok_or("missing completed upload 1 progress")?;
    assert_eq!(done_1.state, TransferState::Completed);
    assert_eq!(done_1.bytes_done, upload_data.len() as u64);

    tokio::time::sleep(Duration::from_millis(40)).await;
    manager
        .handle_file_control(FileControlMessage::WindowCredit {
            transfer_id: upload_id_1,
            credits: 4,
        })
        .await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(transport.chunks()?.is_empty());

    // TransferComplete while pump is waiting on WindowCredit exits cleanly with no extra chunks.
    let upload_id_2 = manager.enqueue_upload(upload_path).await?;
    manager
        .handle_file_control(FileControlMessage::WindowCredit {
            transfer_id: upload_id_2,
            credits: 1,
        })
        .await;
    transport.wait_for_chunks(1).await?;
    manager
        .handle_file_control(FileControlMessage::TransferComplete {
            transfer_id: upload_id_2,
        })
        .await;
    let done_2 = manager
        .progress_snapshot()
        .into_iter()
        .find(|p| p.transfer_id == upload_id_2)
        .ok_or("missing completed upload 2 progress")?;
    assert_eq!(done_2.state, TransferState::Completed);
    assert_eq!(done_2.bytes_done, upload_data.len() as u64);

    manager
        .handle_file_control(FileControlMessage::WindowCredit {
            transfer_id: upload_id_2,
            credits: 4,
        })
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(transport.chunks()?.len(), 1);

    Ok(())
}

#[tokio::test]
async fn early_download_chunks_buffer_while_pending_and_flush_in_order() -> TestResult {
    let dir = TempDir::new("early-dl-chunks")?;
    let recv_dir = dir.path.join("recv");
    fs::create_dir_all(&recv_dir)?;

    let payload_0 = deterministic_bytes(DEFAULT_OUTGOING_CHUNK_BYTES, 13, 1);
    let payload_1 = deterministic_bytes(512, 29, 7);
    let mut full = Vec::with_capacity(payload_0.len() + payload_1.len());
    full.extend_from_slice(&payload_0);
    full.extend_from_slice(&payload_1);
    let full_sha = sha256_hex(&full);

    let transport = Arc::new(MockTransport::new());
    let manager = DesktopFileManager::new(
        Arc::clone(&transport) as Arc<dyn FileTransport>,
        recv_dir.clone(),
    );

    let dl_id = manager.request_download("dir/early.bin".to_owned()).await?;
    // Poll DownloadStart once so DownloadSlot::Pending is installed while spawn_blocking runs.
    let mut start_fut = Box::pin(manager.handle_file_control(FileControlMessage::DownloadStart {
        transfer_id: dl_id,
        filename: "early.bin".to_owned(),
        total_bytes: full.len() as u64,
        sha256_hex: full_sha.clone(),
    }));
    assert!(matches!(futures_util::poll!(&mut start_fut), std::task::Poll::Pending));

    // Deliver chunk 0 and final chunk 1 on "files" before DownloadSlot::Active is installed.
    manager
        .handle_file_chunk(FileChunkFrame {
            transfer_id: dl_id,
            seq: 0,
            flags: 0,
            payload: payload_0,
        })
        .await;
    manager
        .handle_file_chunk(FileChunkFrame {
            transfer_id: dl_id,
            seq: 1,
            flags: FILE_FLAG_LAST_CHUNK,
            payload: payload_1,
        })
        .await;

    // Completing DownloadStart flushes buffered chunks in order and commits the verified file.
    start_fut.await;
    let progress = manager
        .progress_snapshot()
        .into_iter()
        .find(|p| p.transfer_id == dl_id)
        .ok_or("missing early download progress")?;
    assert_eq!(progress.state, TransferState::Completed);
    assert_eq!(progress.bytes_done, full.len() as u64);
    let written = fs::read(recv_dir.join("early.bin"))?;
    assert_eq!(sha256_hex(&written), full_sha);
    assert!(list_part_files(&recv_dir)?.is_empty());

    let credit_count = transport
        .controls()?
        .iter()
        .filter(|msg| {
            matches!(
                msg,
                ControlMessage::FileControl(FileControlMessage::WindowCredit {
                    transfer_id,
                    credits: 1,
                }) if *transfer_id == dl_id
            )
        })
        .count();
    assert_eq!(credit_count, 1);

    // Cancelling while Pending discards buffered early chunks cleanly without creating files.
    let cancel_id = manager
        .request_download("dir/early-cancel.bin".to_owned())
        .await?;
    let mut cancel_start_fut =
        Box::pin(manager.handle_file_control(FileControlMessage::DownloadStart {
            transfer_id: cancel_id,
            filename: "early-cancel.bin".to_owned(),
            total_bytes: 32,
            sha256_hex: sha256_hex(&[9u8; 32]),
        }));
    assert!(matches!(
        futures_util::poll!(&mut cancel_start_fut),
        std::task::Poll::Pending
    ));
    manager
        .handle_file_chunk(FileChunkFrame {
            transfer_id: cancel_id,
            seq: 0,
            flags: FILE_FLAG_LAST_CHUNK,
            payload: vec![9u8; 32],
        })
        .await;
    manager.cancel(cancel_id).await;
    cancel_start_fut.await;
    assert!(!recv_dir.join("early-cancel.bin").exists());
    assert!(list_part_files(&recv_dir)?.is_empty());

    Ok(())
}

struct NoopInputSink;

impl InputSink for NoopInputSink {
    fn apply(&mut self, _event: &InputEvent) -> Result<(), HostError> {
        Ok(())
    }

    fn set_active_display(&mut self, _display: DisplayInfo) {}
}

#[derive(Default)]
struct SharedHostClipboardState {
    current: Option<String>,
    writes: VecDeque<String>,
}

struct SharedHostClipboard {
    state: Arc<StdMutex<SharedHostClipboardState>>,
}

impl ClipboardBackend for SharedHostClipboard {
    fn get_text(&mut self) -> Result<Option<String>, HostError> {
        let guard = self
            .state
            .lock()
            .map_err(|_| HostError::Clipboard("host clipboard lock poisoned".to_owned()))?;
        Ok(guard.current.clone())
    }

    fn set_text(&mut self, text: &str) -> Result<(), HostError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| HostError::Clipboard("host clipboard lock poisoned".to_owned()))?;
        guard.current = Some(text.to_owned());
        guard.writes.push_back(text.to_owned());
        Ok(())
    }
}

fn sample_display() -> DisplayInfo {
    DisplayInfo {
        id: 1,
        name: "Primary".to_owned(),
        width: 320,
        height: 240,
        origin_x: 0,
        origin_y: 0,
        scale_factor: 1.0,
        is_primary: true,
    }
}

fn now_unix() -> Result<u64, Box<dyn std::error::Error + Send + Sync>> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

#[tokio::test]
async fn end_to_end_client_and_host_clipboard_and_bidirectional_file_transfer() -> TestResult {
    let dir = TempDir::new("e2e")?;
    let cert_dir = dir.path.join("certs");
    let host_recv_dir = dir.path.join("host_recv");
    let host_browse_dir = dir.path.join("host_browse");
    let client_recv_dir = dir.path.join("client_recv");
    fs::create_dir_all(&host_recv_dir)?;
    fs::create_dir_all(&host_browse_dir)?;
    fs::create_dir_all(&client_recv_dir)?;

    // Prepare 100 KiB upload file (client -> host) and 300 KiB download file (host -> client).
    let upload_bytes = deterministic_bytes(100 * 1024, 41, 7);
    let upload_sha = sha256_hex(&upload_bytes);
    let upload_src = dir.path.join("client-upload.bin");
    fs::write(&upload_src, &upload_bytes)?;

    let download_bytes = deterministic_bytes(300 * 1024, 73, 19);
    let download_sha = sha256_hex(&download_bytes);
    fs::write(host_browse_dir.join("host-download.bin"), &download_bytes)?;

    let identity = TailscaleIdentity {
        fqdn: None,
        ipv4: Some("127.0.0.1".to_owned()),
    };
    let tls = load_or_provision_tls(&identity, &cert_dir)?;

    let host_clip_state = Arc::new(StdMutex::new(SharedHostClipboardState::default()));
    let capture = Arc::new(Mutex::new(SyntheticCaptureSource::new(
        vec![sample_display()],
        1,
    )?));
    let deps = RtcHostDeps {
        capture,
        encoder: Arc::new(Mutex::new(PassthroughTestEncoder::new())),
        input: Arc::new(Mutex::new(GuardedInputDispatcher::new(NoopInputSink))),
        clipboard: Arc::new(Mutex::new(ClipboardSync::new(SharedHostClipboard {
            state: Arc::clone(&host_clip_state),
        }))),
        power: Arc::new(Mutex::new(NoopPowerHook)),
    };
    let rtc_manager = Arc::new(RtcSessionManager::new(
        RtcSessionConfig {
            host_name: "clip-files-host".to_owned(),
            receive_dir: host_recv_dir.clone(),
            browse_root: host_browse_dir,
            preferred_codec: HostVideoCodec::H264,
            include_loopback: true,
            ice_servers: Vec::new(),
        },
        deps,
    ));

    let auth = AuthManager::new(dir.path.join("devices.json"))?;
    let state = Arc::new(ServerState {
        auth: Arc::new(RwLock::new(auth)),
        signal: rtc_manager,
        host_name: "clip-files-host".to_owned(),
        is_tailscale_trusted: tls.is_tailscale_trusted,
    });

    let std_listener = bind_tcp_listener("127.0.0.1:0".parse()?)?;
    let port = std_listener.local_addr()?.port();
    let tls_for_srv = tls.clone();
    let state_for_srv = Arc::clone(&state);
    let server_task = tokio::spawn(async move {
        let _ = run_https_server_with_listener(std_listener, &tls_for_srv, state_for_srv).await;
    });

    let challenge = state.auth.write().await.create_pairing_challenge(now_unix()?);
    let paired = jhdesk_client::signaling::pair_with_host(
        "127.0.0.1",
        port,
        Some(&tls.sha256_fingerprint),
        &challenge.code,
        "Desktop Client",
        "macOS",
    )
    .await?;

    let host = SavedHost {
        host_id: "host-clip-files".to_owned(),
        name: paired.host_name.clone(),
        address: "127.0.0.1".to_owned(),
        port,
        tls_fingerprint_sha256: Some(tls.sha256_fingerprint),
        keymap: KeyMapConfig {
            preset: KeyMapPreset::WindowsHabit,
            custom_overrides: std::collections::BTreeMap::new(),
            korean_toggle: KoreanToggleTarget::CtrlSpace,
        },
        natural_scroll: false,
        fit_mode: FitMode::Fit,
        ungrab_chord: UngrabChord::default(),
        receive_dir: Some(client_recv_dir.clone()),
    };

    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let rtc = Arc::new(
        DesktopRtcClient::connect(&host, &paired.token, VideoCodec::H264, event_tx).await?,
    );
    let file_mgr = Arc::new(DesktopFileManager::new(
        Arc::clone(&rtc) as Arc<dyn FileTransport>,
        client_recv_dir.clone(),
    ));
    let client_clip = Arc::new(Mutex::new(DesktopClipboardSync::new(
        MockDesktopClipboard::default(),
    )));

    let (connected_tx, connected_rx) = tokio::sync::oneshot::channel::<()>();
    let mut connected_tx = Some(connected_tx);
    let (remote_clip_tx, mut remote_clip_rx) = mpsc::unbounded_channel::<String>();

    let file_mgr_loop = Arc::clone(&file_mgr);
    let client_clip_loop = Arc::clone(&client_clip);
    let event_task = tokio::spawn(async move {
        while let Some(ev) = event_rx.recv().await {
            match ev {
                ClientConnectionEvent::Connected => {
                    if let Some(tx) = connected_tx.take() {
                        let _ = tx.send(());
                    }
                }
                ClientConnectionEvent::Control(ControlMessage::Clipboard(clip_msg)) => {
                    let applied = client_clip_loop.lock().await.apply_remote(&clip_msg);
                    if let Ok(true) = applied {
                        let _ = remote_clip_tx.send(clip_msg.text);
                    }
                }
                ClientConnectionEvent::Control(ControlMessage::FileControl(fc)) => {
                    file_mgr_loop.handle_file_control(fc).await;
                }
                ClientConnectionEvent::FileChunk(frame) => {
                    file_mgr_loop.handle_file_chunk(frame).await;
                }
                ClientConnectionEvent::Disconnected { .. }
                | ClientConnectionEvent::AuthRevoked => {
                    file_mgr_loop.on_disconnect().await;
                    break;
                }
                ClientConnectionEvent::Control(_) | ClientConnectionEvent::VideoFrame(_) => {}
            }
        }
    });

    timeout(Duration::from_secs(10), connected_rx).await??;

    // 1. Bidirectional clipboard sync: client -> host (no echo back).
    let client_text = "hello-from-desktop-한글";
    let outgoing_clip = {
        let mut guard = client_clip.lock().await;
        guard.backend_mut().current = Some(client_text.to_owned());
        guard.poll_local()?.ok_or("expected client clipboard change")?
    };
    rtc.send_control(&ControlMessage::Clipboard(outgoing_clip))
        .await?;

    timeout(Duration::from_secs(5), async {
        loop {
            let received = host_clip_state
                .lock()
                .map(|g| g.current.clone())
                .unwrap_or(None);
            if received.as_deref() == Some(client_text) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await?;

    // Confirm no echo came back to client during host's clipboard poll window.
    let echo = timeout(Duration::from_millis(700), remote_clip_rx.recv()).await;
    assert!(echo.is_err(), "unexpected clipboard echo from host: {echo:?}");

    // Host -> client clipboard sync via host's 500ms poller.
    let host_text = "reply-from-host-sync";
    {
        let mut guard = host_clip_state
            .lock()
            .map_err(|_| "host clipboard lock poisoned")?;
        guard.current = Some(host_text.to_owned());
    }
    let received_from_host = timeout(Duration::from_secs(5), remote_clip_rx.recv())
        .await?
        .ok_or("clipboard channel closed before host update")?;
    assert_eq!(received_from_host, host_text);
    assert_eq!(client_clip.lock().await.poll_local()?, None);

    // 2. Directory listing over real WebRTC control channel.
    file_mgr.request_dir(None).await?;
    timeout(Duration::from_secs(5), async {
        loop {
            if file_mgr
                .entries()
                .iter()
                .any(|e| e.name == "host-download.bin" && e.size_bytes == download_bytes.len() as u64)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await?;

    // 3. 100 KiB upload (client -> host) with SHA-256 verification on disk.
    let upload_id = file_mgr.enqueue_upload(upload_src).await?;
    timeout(Duration::from_secs(10), async {
        loop {
            let done = file_mgr
                .progress_snapshot()
                .into_iter()
                .find(|p| p.transfer_id == upload_id);
            if let Some(p) = done {
                match p.state {
                    TransferState::Completed => break Ok::<(), ClientError>(()),
                    TransferState::Failed(reason) => {
                        break Err(ClientError::FileTransfer(format!(
                            "upload failed: {reason}"
                        )));
                    }
                    _ => {}
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await??;
    let host_uploaded = fs::read(host_recv_dir.join("client-upload.bin"))?;
    assert_eq!(host_uploaded.len(), upload_bytes.len());
    assert_eq!(sha256_hex(&host_uploaded), upload_sha);

    // 4. 300 KiB multi-chunk download (host -> client) with SHA-256 verification on disk.
    let download_id = file_mgr
        .request_download("host-download.bin".to_owned())
        .await?;
    timeout(Duration::from_secs(10), async {
        loop {
            let done = file_mgr
                .progress_snapshot()
                .into_iter()
                .find(|p| p.transfer_id == download_id);
            if let Some(p) = done {
                match p.state {
                    TransferState::Completed => break Ok::<(), ClientError>(()),
                    TransferState::Failed(reason) => {
                        break Err(ClientError::FileTransfer(format!(
                            "download failed: {reason}"
                        )));
                    }
                    _ => {}
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await??;
    let client_downloaded_path = client_recv_dir.join("host-download.bin");
    let client_downloaded = fs::read(&client_downloaded_path)?;
    assert_eq!(client_downloaded.len(), download_bytes.len());
    assert_eq!(sha256_hex(&client_downloaded), download_sha);
    assert!(list_part_files(&client_recv_dir)?.is_empty());

    rtc.disconnect().await?;
    event_task.abort();
    server_task.abort();
    Ok(())
}
