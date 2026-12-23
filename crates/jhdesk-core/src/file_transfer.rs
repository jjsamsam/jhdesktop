use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use rand::rngs::OsRng;
use rand::RngCore;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::protocol::{DirEntryInfo, FileChunkFrame, MAX_FILE_CHUNK_BYTES};
use crate::CoreError;

pub const FILE_FLAG_LAST_CHUNK: u8 = 0x01;
pub const DEFAULT_OUTGOING_CHUNK_BYTES: usize = 32_768;

const PART_NONCE_BYTES: usize = 8;

pub fn sanitize_receive_path(base_dir: &Path, relative_name: &str) -> Result<PathBuf, CoreError> {
    let normal_name = validate_receive_filename(relative_name)?;
    let canonical_base = fs::canonicalize(base_dir).map_err(|err| CoreError::Io(err.to_string()))?;
    if !canonical_base.is_dir() {
        return Err(CoreError::PathRejected);
    }

    let candidate = canonical_base.join(normal_name);
    ensure_target_safe(&candidate, &canonical_base)?;
    Ok(candidate)
}

pub fn list_directory_safe(
    root_dir: &Path,
    requested: Option<&str>,
) -> Result<(String, Vec<DirEntryInfo>), CoreError> {
    let canonical_root = fs::canonicalize(root_dir).map_err(|err| CoreError::Io(err.to_string()))?;
    if !canonical_root.is_dir() {
        return Err(CoreError::PathRejected);
    }

    let target_dir = resolve_list_target(&canonical_root, requested)?;
    let mut entries = Vec::new();
    for entry_result in fs::read_dir(&target_dir).map_err(|err| CoreError::Io(err.to_string()))? {
        let entry = entry_result.map_err(|err| CoreError::Io(err.to_string()))?;
        let entry_path = entry.path();
        let sym_meta = match fs::symlink_metadata(&entry_path) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        let meta = if sym_meta.file_type().is_symlink() {
            let Ok(resolved) = fs::canonicalize(&entry_path) else {
                continue;
            };
            if !resolved.starts_with(&canonical_root) {
                continue;
            }
            match fs::metadata(&resolved) {
                Ok(target_meta) => target_meta,
                Err(_) => continue,
            }
        } else {
            sym_meta
        };

        let is_dir = meta.is_dir();
        let size_bytes = if is_dir { 0 } else { meta.len() };
        let modified_unix = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());

        entries.push(DirEntryInfo {
            name: entry.file_name().to_string_lossy().into_owned(),
            is_dir,
            size_bytes,
            modified_unix,
        });
    }

    entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
    Ok((target_dir.to_string_lossy().into_owned(), entries))
}

pub struct IncomingFileTransfer {
    final_path: PathBuf,
    part_path: PathBuf,
    file: Option<File>,
    transfer_id: u64,
    total_bytes: u64,
    expected_sha256: [u8; 32],
    bytes_written: u64,
    next_seq: u64,
    hasher: Sha256,
    finished: bool,
}

impl IncomingFileTransfer {
    pub fn start(
        base_dir: &Path,
        transfer_id: u64,
        filename: &str,
        total_bytes: u64,
        expected_sha256_hex: String,
    ) -> Result<Self, CoreError> {
        let _ = validate_receive_filename(filename)?;
        let expected_sha256 = decode_sha256_hex(&expected_sha256_hex)?;

        fs::create_dir_all(base_dir).map_err(|err| CoreError::Io(err.to_string()))?;
        let final_path = sanitize_receive_path(base_dir, filename)?;
        let parent_dir = final_path.parent().ok_or(CoreError::PathRejected)?;

        let part_path = parent_dir.join(format!(
            ".{transfer_id}-{}.part",
            random_hex::<PART_NONCE_BYTES>()
        ));
        let file = open_new_part_file(&part_path).map_err(|err| CoreError::Io(err.to_string()))?;

        Ok(Self {
            final_path,
            part_path,
            file: Some(file),
            transfer_id,
            total_bytes,
            expected_sha256,
            bytes_written: 0,
            next_seq: 0,
            hasher: Sha256::new(),
            finished: false,
        })
    }

    pub fn transfer_id(&self) -> u64 {
        self.transfer_id
    }

    pub fn part_path(&self) -> &Path {
        &self.part_path
    }

    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    pub fn write_chunk(&mut self, seq: u64, data: &[u8]) -> Result<u64, CoreError> {
        if self.finished {
            return Err(CoreError::InvalidFrame);
        }
        if data.len() > MAX_FILE_CHUNK_BYTES {
            return Err(CoreError::PayloadTooLarge);
        }
        if seq != self.next_seq {
            return Err(CoreError::InvalidFrame);
        }
        if data.is_empty() && (self.total_bytes > 0 || self.next_seq > 0) {
            return Err(CoreError::InvalidFrame);
        }

        let chunk_len = u64::try_from(data.len()).map_err(|_| CoreError::PayloadTooLarge)?;
        let new_total = self
            .bytes_written
            .checked_add(chunk_len)
            .ok_or(CoreError::PayloadTooLarge)?;
        if new_total > self.total_bytes {
            return Err(CoreError::PayloadTooLarge);
        }

        let file = self.file.as_mut().ok_or(CoreError::InvalidFrame)?;
        file.write_all(data)
            .map_err(|err| CoreError::Io(err.to_string()))?;

        self.hasher.update(data);
        self.bytes_written = new_total;
        self.next_seq = self
            .next_seq
            .checked_add(1)
            .ok_or(CoreError::InvalidFrame)?;
        Ok(self.bytes_written)
    }

    pub fn finish(mut self) -> Result<PathBuf, CoreError> {
        if self.finished {
            return Err(CoreError::InvalidFrame);
        }
        if self.bytes_written != self.total_bytes {
            self.cleanup_part_best_effort();
            return Err(CoreError::InvalidFrame);
        }

        let Some(file) = self.file.take() else {
            self.cleanup_part_best_effort();
            return Err(CoreError::InvalidFrame);
        };
        if let Err(err) = file.sync_all() {
            drop(file);
            self.cleanup_part_best_effort();
            return Err(CoreError::Io(err.to_string()));
        }
        drop(file);

        let actual: [u8; 32] = self.hasher.finalize_reset().into();
        if !bool::from(actual.ct_eq(&self.expected_sha256)) {
            self.cleanup_part_best_effort();
            return Err(CoreError::Io("sha256 mismatch".to_owned()));
        }

        let target_check = match self.final_path.parent() {
            Some(parent_dir) => ensure_target_safe(&self.final_path, parent_dir),
            None => Err(CoreError::PathRejected),
        };
        if let Err(err) = target_check {
            self.cleanup_part_best_effort();
            return Err(err);
        }

        if let Err(err) = fs::rename(&self.part_path, &self.final_path) {
            self.cleanup_part_best_effort();
            return Err(CoreError::Io(err.to_string()));
        }

        self.finished = true;
        Ok(std::mem::take(&mut self.final_path))
    }

    pub fn cancel(mut self) -> Result<(), CoreError> {
        drop(self.file.take());
        self.finished = true;
        match fs::remove_file(&self.part_path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(CoreError::Io(err.to_string())),
        }
    }

    fn cleanup_part_best_effort(&mut self) {
        drop(self.file.take());
        self.finished = true;
        let _ = fs::remove_file(&self.part_path);
    }
}

impl Drop for IncomingFileTransfer {
    fn drop(&mut self) {
        if !self.finished {
            drop(self.file.take());
            let _ = fs::remove_file(&self.part_path);
        }
    }
}

pub struct OutgoingFileTransfer {
    file: File,
    transfer_id: u64,
    total_bytes: u64,
    sha256_hex: String,
    chunk_size: usize,
    credits: u32,
    next_seq: u64,
    bytes_read: u64,
    done: bool,
}

impl OutgoingFileTransfer {
    pub fn open(path: &Path, transfer_id: u64, initial_credits: u32) -> Result<Self, CoreError> {
        Self::open_with_chunk_size(
            path,
            transfer_id,
            initial_credits,
            DEFAULT_OUTGOING_CHUNK_BYTES,
        )
    }

    pub fn open_with_chunk_size(
        path: &Path,
        transfer_id: u64,
        initial_credits: u32,
        chunk_size: usize,
    ) -> Result<Self, CoreError> {
        if chunk_size == 0 {
            return Err(CoreError::InvalidFrame);
        }
        if chunk_size > MAX_FILE_CHUNK_BYTES {
            return Err(CoreError::PayloadTooLarge);
        }

        let mut file = File::open(path).map_err(|err| CoreError::Io(err.to_string()))?;
        let meta = file
            .metadata()
            .map_err(|err| CoreError::Io(err.to_string()))?;
        if !meta.is_file() {
            return Err(CoreError::PathRejected);
        }

        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; MAX_FILE_CHUNK_BYTES];
        let mut total_bytes: u64 = 0;
        loop {
            let n = file
                .read(&mut buf)
                .map_err(|err| CoreError::Io(err.to_string()))?;
            if n == 0 {
                break;
            }
            let slice = buf.get(..n).ok_or(CoreError::InvalidFrame)?;
            hasher.update(slice);
            let n_u64 = u64::try_from(n).map_err(|_| CoreError::PayloadTooLarge)?;
            total_bytes = total_bytes
                .checked_add(n_u64)
                .ok_or(CoreError::PayloadTooLarge)?;
        }

        file.seek(SeekFrom::Start(0))
            .map_err(|err| CoreError::Io(err.to_string()))?;
        let sha256_hex = hex::encode(hasher.finalize());

        Ok(Self {
            file,
            transfer_id,
            total_bytes,
            sha256_hex,
            chunk_size,
            credits: initial_credits,
            next_seq: 0,
            bytes_read: 0,
            done: false,
        })
    }

    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    pub fn sha256_hex(&self) -> &str {
        &self.sha256_hex
    }

    pub fn credits(&self) -> u32 {
        self.credits
    }

    pub fn is_done(&self) -> bool {
        self.done
    }

    pub fn add_credits(&mut self, credits: u32) {
        self.credits = self.credits.saturating_add(credits);
    }

    pub fn next_chunk(&mut self) -> Result<Option<FileChunkFrame>, CoreError> {
        if self.done || self.credits == 0 {
            return Ok(None);
        }

        if self.total_bytes == 0 {
            let seq = self.next_seq;
            self.next_seq = self
                .next_seq
                .checked_add(1)
                .ok_or(CoreError::InvalidFrame)?;
            self.credits -= 1;
            self.done = true;
            return Ok(Some(FileChunkFrame {
                transfer_id: self.transfer_id,
                seq,
                flags: FILE_FLAG_LAST_CHUNK,
                payload: Vec::new(),
            }));
        }

        let remaining = self.total_bytes.saturating_sub(self.bytes_read);
        let max_chunk_u64 =
            u64::try_from(self.chunk_size).map_err(|_| CoreError::PayloadTooLarge)?;
        let to_read = usize::try_from(remaining.min(max_chunk_u64))
            .map_err(|_| CoreError::PayloadTooLarge)?;

        let mut payload = vec![0u8; to_read];
        let mut filled = 0usize;
        while filled < to_read {
            let dest = payload.get_mut(filled..).ok_or(CoreError::InvalidFrame)?;
            let n = self
                .file
                .read(dest)
                .map_err(|err| CoreError::Io(err.to_string()))?;
            if n == 0 {
                return Err(CoreError::Io("file truncated during transfer".to_owned()));
            }
            filled += n;
        }

        let filled_u64 = u64::try_from(filled).map_err(|_| CoreError::PayloadTooLarge)?;
        self.bytes_read = self
            .bytes_read
            .checked_add(filled_u64)
            .ok_or(CoreError::PayloadTooLarge)?;
        let is_last = self.bytes_read >= self.total_bytes;
        let seq = self.next_seq;
        self.next_seq = self
            .next_seq
            .checked_add(1)
            .ok_or(CoreError::InvalidFrame)?;
        self.credits -= 1;
        if is_last {
            self.done = true;
        }

        Ok(Some(FileChunkFrame {
            transfer_id: self.transfer_id,
            seq,
            flags: if is_last { FILE_FLAG_LAST_CHUNK } else { 0 },
            payload,
        }))
    }
}

fn validate_receive_filename(relative_name: &str) -> Result<&str, CoreError> {
    if relative_name.is_empty()
        || relative_name == "."
        || relative_name == ".."
        || relative_name.contains('\0')
        || relative_name.contains('/')
        || relative_name.contains('\\')
    {
        return Err(CoreError::PathRejected);
    }

    let mut components = Path::new(relative_name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(relative_name),
        _ => Err(CoreError::PathRejected),
    }
}

fn ensure_target_safe(candidate: &Path, canonical_base: &Path) -> Result<(), CoreError> {
    let parent = candidate.parent().ok_or(CoreError::PathRejected)?;
    let canonical_parent = fs::canonicalize(parent).map_err(|_| CoreError::PathRejected)?;
    if canonical_parent != canonical_base || !canonical_parent.starts_with(canonical_base) {
        return Err(CoreError::PathRejected);
    }

    match fs::symlink_metadata(candidate) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                let resolved = fs::canonicalize(candidate).map_err(|_| CoreError::PathRejected)?;
                if !resolved.starts_with(canonical_base) {
                    return Err(CoreError::PathRejected);
                }
            } else if meta.is_dir() {
                return Err(CoreError::PathRejected);
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(CoreError::Io(err.to_string())),
    }
}

fn resolve_list_target(canonical_root: &Path, requested: Option<&str>) -> Result<PathBuf, CoreError> {
    let Some(req) = requested else {
        return Ok(canonical_root.to_path_buf());
    };
    if req.is_empty() || req == "." {
        return Ok(canonical_root.to_path_buf());
    }
    if req.contains('\0') || req.contains('\\') {
        return Err(CoreError::PathRejected);
    }

    let req_path = Path::new(req);
    let resolved = if req_path.is_absolute() {
        fs::canonicalize(req_path).map_err(|_| CoreError::PathRejected)?
    } else {
        walk_relative_inside_root(canonical_root, req_path)?
    };

    if !resolved.starts_with(canonical_root) || !resolved.is_dir() {
        return Err(CoreError::PathRejected);
    }
    Ok(resolved)
}

fn walk_relative_inside_root(canonical_root: &Path, req_path: &Path) -> Result<PathBuf, CoreError> {
    let has_parent_dir = req_path
        .components()
        .any(|component| matches!(component, Component::ParentDir));
    let mut current = canonical_root.to_path_buf();

    for component in req_path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                let Some(parent) = current.parent() else {
                    return Err(CoreError::PathRejected);
                };
                if !parent.starts_with(canonical_root) {
                    return Err(CoreError::PathRejected);
                }
                current = parent.to_path_buf();
            }
            Component::Normal(segment) => {
                let next = current.join(segment);
                let sym_meta = match fs::symlink_metadata(&next) {
                    Ok(meta) => meta,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        if has_parent_dir {
                            return Err(CoreError::PathRejected);
                        }
                        return Err(CoreError::Io(err.to_string()));
                    }
                    Err(_) => return Err(CoreError::PathRejected),
                };

                if sym_meta.file_type().is_symlink() {
                    let target = fs::canonicalize(&next).map_err(|_| CoreError::PathRejected)?;
                    if !target.starts_with(canonical_root) {
                        return Err(CoreError::PathRejected);
                    }
                    current = target;
                } else {
                    current = next;
                }
            }
            Component::RootDir | Component::Prefix(_) => return Err(CoreError::PathRejected),
        }
    }

    fs::canonicalize(&current).map_err(|_| CoreError::PathRejected)
}

fn open_new_part_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn decode_sha256_hex(hex_str: &str) -> Result<[u8; 32], CoreError> {
    let mut bytes = [0u8; 32];
    hex::decode_to_slice(hex_str, &mut bytes).map_err(|_| CoreError::InvalidFrame)?;
    Ok(bytes)
}

fn random_hex<const N: usize>() -> String {
    let mut bytes = [0u8; N];
    OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}
