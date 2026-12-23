use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use jhdesk_core::clipboard::{ClipboardGuard, ClipboardOrigin, MAX_CLIPBOARD_BYTES};
use jhdesk_core::file_transfer::{
    list_directory_safe, sanitize_receive_path, IncomingFileTransfer, OutgoingFileTransfer,
    DEFAULT_OUTGOING_CHUNK_BYTES, FILE_FLAG_LAST_CHUNK,
};
use jhdesk_core::protocol::{FileChunkFrame, FILE_FRAME_HEADER_LEN, MAX_FILE_CHUNK_BYTES};
use jhdesk_core::CoreError;
use sha2::{Digest, Sha256};

static NEXT_DIR_ID: AtomicU64 = AtomicU64::new(0);

struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new(prefix: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let id = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("jhdesk-files-test-{prefix}-{pid}-{id}"));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn part_files_in(dir: &Path) -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
    let mut parts = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("part") {
            parts.push(path);
        }
    }
    Ok(parts)
}

#[test]
fn clipboard_guard_prevents_remote_echo_and_enforces_10mib_limit(
) -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(MAX_CLIPBOARD_BYTES, 10 * 1024 * 1024);

    let mut guard = ClipboardGuard::new();
    assert_eq!(guard.last_origin(), None);

    // 1. accept_remote("hello") -> Ok(true), subsequent local poll does not echo back.
    assert_eq!(guard.accept_remote("hello"), Ok(true));
    assert_eq!(guard.last_origin(), Some(ClipboardOrigin::Remote));
    assert_eq!(guard.should_send_local("hello"), Ok(None));
    assert_eq!(guard.accept_remote("hello"), Ok(false));

    // 2. New local change returns SHA-256 hex once and suppresses repeats / remote echoes.
    let expected_world_hash = sha256_hex(b"world");
    assert_eq!(
        guard.should_send_local("world"),
        Ok(Some(expected_world_hash))
    );
    assert_eq!(guard.last_origin(), Some(ClipboardOrigin::Local));
    assert_eq!(guard.should_send_local("world"), Ok(None));
    assert_eq!(guard.accept_remote("world"), Ok(false));

    // 3. Oversized payload (10 MiB + 1 byte) fails without mutating previous hash state.
    let oversized = "a".repeat(MAX_CLIPBOARD_BYTES + 1);
    assert_eq!(
        guard.should_send_local(&oversized),
        Err(CoreError::PayloadTooLarge)
    );
    assert_eq!(
        guard.accept_remote(&oversized),
        Err(CoreError::PayloadTooLarge)
    );
    assert_eq!(guard.should_send_local("world"), Ok(None));

    // 4. Multi-byte UTF-8 boundary: exact byte limit succeeds, +1 char exceeding limit fails.
    let exact_bytes = "b".repeat(MAX_CLIPBOARD_BYTES);
    assert_eq!(guard.accept_remote(&exact_bytes), Ok(true));
    assert_eq!(guard.should_send_local(&exact_bytes), Ok(None));

    // Each Korean syllable is 3 UTF-8 bytes; 3_495_253 * 3 = 10_485_759 (1 byte under 10 MiB).
    let hangul_under = "한".repeat(MAX_CLIPBOARD_BYTES / 3);
    assert_eq!(hangul_under.len(), MAX_CLIPBOARD_BYTES - 1);
    assert_eq!(
        guard.should_send_local(&hangul_under),
        Ok(Some(sha256_hex(hangul_under.as_bytes())))
    );
    let hangul_over = format!("{hangul_under}가");
    assert_eq!(hangul_over.len(), MAX_CLIPBOARD_BYTES + 2);
    assert_eq!(
        guard.should_send_local(&hangul_over),
        Err(CoreError::PayloadTooLarge)
    );

    Ok(())
}

#[test]
fn sanitize_receive_path_rejects_traversal_absolute_nul_and_symlink_escape(
) -> Result<(), Box<dyn std::error::Error>> {
    let base = TestDir::new("sanitize-base")?;
    let outside = TestDir::new("sanitize-outside")?;
    let canonical_base = fs::canonicalize(base.path())?;

    let accepted = sanitize_receive_path(base.path(), "report.pdf")?;
    assert_eq!(accepted, canonical_base.join("report.pdf"));

    for bad in [
        "../../.zshrc",
        "../escape.txt",
        "/etc/passwd",
        "subdir/report.pdf",
        "subdir\\report.pdf",
        "..\\escape.txt",
        "foo\0bar.txt",
        "",
        ".",
        "..",
    ] {
        assert_eq!(
            sanitize_receive_path(base.path(), bad),
            Err(CoreError::PathRejected),
            "expected rejection for {bad:?}"
        );
    }

    // Existing directory inside base_dir must also be rejected.
    fs::create_dir(base.path().join("existing-dir"))?;
    assert_eq!(
        sanitize_receive_path(base.path(), "existing-dir"),
        Err(CoreError::PathRejected)
    );

    #[cfg(unix)]
    {
        let secret_file = outside.path().join("secret.txt");
        fs::write(&secret_file, b"secret")?;
        std::os::unix::fs::symlink(&secret_file, base.path().join("escape-link.txt"))?;
        assert_eq!(
            sanitize_receive_path(base.path(), "escape-link.txt"),
            Err(CoreError::PathRejected)
        );

        let dangling_outside = outside.path().join("missing-secret.txt");
        std::os::unix::fs::symlink(&dangling_outside, base.path().join("dangling-link.txt"))?;
        assert_eq!(
            sanitize_receive_path(base.path(), "dangling-link.txt"),
            Err(CoreError::PathRejected)
        );
    }

    Ok(())
}

#[test]
fn list_directory_safe_lists_inside_root_and_rejects_escapes(
) -> Result<(), Box<dyn std::error::Error>> {
    let root = TestDir::new("list-root")?;
    let outside = TestDir::new("list-outside")?;
    let canonical_root = fs::canonicalize(root.path())?;

    let subdir = root.path().join("docs");
    fs::create_dir(&subdir)?;
    fs::write(root.path().join("alpha.txt"), b"hello")?;
    fs::write(subdir.join("nested.bin"), b"0123456789")?;
    fs::write(outside.path().join("secret.txt"), b"nope")?;

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.path(), root.path().join("escape-dir"))?;
        std::os::unix::fs::symlink(
            outside.path().join("secret.txt"),
            root.path().join("escape-file"),
        )?;
        std::os::unix::fs::symlink(
            outside.path().join("does-not-exist"),
            root.path().join("dangling-escape"),
        )?;
    }

    let (listed_path, entries) = list_directory_safe(root.path(), None)?;
    assert_eq!(listed_path, canonical_root.to_string_lossy());
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].name, "docs");
    assert!(entries[0].is_dir);
    assert_eq!(entries[1].name, "alpha.txt");
    assert!(!entries[1].is_dir);
    assert_eq!(entries[1].size_bytes, 5);

    // Round-trip returned canonical path and relative subdirectory path.
    let (round_trip_path, round_trip_entries) = list_directory_safe(root.path(), Some(&listed_path))?;
    assert_eq!(round_trip_path, listed_path);
    assert_eq!(round_trip_entries.len(), 2);

    let (sub_path, sub_entries) = list_directory_safe(root.path(), Some("docs"))?;
    assert_eq!(sub_path, canonical_root.join("docs").to_string_lossy());
    assert_eq!(sub_entries.len(), 1);
    assert_eq!(sub_entries[0].name, "nested.bin");
    assert_eq!(sub_entries[0].size_bytes, 10);

    let outside_str = outside.path().to_string_lossy().into_owned();
    for bad in [
        "..",
        "../..",
        "docs/../..",
        "../../nonexistent-escape",
        outside_str.as_str(),
        "/etc",
        "alpha.txt",
        "docs\0name",
        "docs\\nested",
        #[cfg(unix)]
        "escape-dir",
        #[cfg(unix)]
        "escape-file",
        #[cfg(unix)]
        "escape-dir/missing",
        #[cfg(unix)]
        "dangling-escape",
        #[cfg(unix)]
        "dangling-escape/sub",
    ] {
        assert_eq!(
            list_directory_safe(root.path(), Some(bad)),
            Err(CoreError::PathRejected),
            "expected rejection for {bad:?}"
        );
    }

    Ok(())
}

#[test]
fn incoming_file_transfer_verifies_sha256_commits_atomically_and_cleans_part_on_cancel(
) -> Result<(), Box<dyn std::error::Error>> {
    let base = TestDir::new("incoming")?;
    let payload: Vec<u8> = (0..(MAX_FILE_CHUNK_BYTES * 2 + 123))
        .map(|i| u8::try_from(i % 251).unwrap_or(0))
        .collect();
    let expected_hash = sha256_hex(&payload);
    let total_bytes = u64::try_from(payload.len())?;

    // 1. Multi-chunk valid transfer commits atomically with no leftover .part files.
    let mut tx = IncomingFileTransfer::start(
        base.path(),
        1,
        "archive.bin",
        total_bytes,
        expected_hash.clone(),
    )?;
    let mut written = 0u64;
    for (seq, chunk) in payload.chunks(MAX_FILE_CHUNK_BYTES).enumerate() {
        written = tx.write_chunk(u64::try_from(seq)?, chunk)?;
    }
    assert_eq!(written, total_bytes);
    let committed = tx.finish()?;
    assert_eq!(committed, fs::canonicalize(base.path())?.join("archive.bin"));
    assert_eq!(fs::read(&committed)?, payload);
    assert!(part_files_in(base.path())?.is_empty());

    // 2. Wrong SHA-256 returns Err and deletes .part file without writing final file.
    let mut bad_hash_tx =
        IncomingFileTransfer::start(base.path(), 2, "corrupt.bin", 4, sha256_hex(b"good"))?;
    bad_hash_tx.write_chunk(0, b"evil")?;
    assert!(bad_hash_tx.finish().is_err());
    assert!(!base.path().join("corrupt.bin").exists());
    assert!(part_files_in(base.path())?.is_empty());

    // 3. Non-contiguous seq, empty chunks on non-empty transfers, and writes exceeding total_bytes are rejected.
    let mut guard_tx =
        IncomingFileTransfer::start(base.path(), 3, "guard.bin", 4, sha256_hex(b"abcd"))?;
    assert_eq!(guard_tx.write_chunk(1, b"ab"), Err(CoreError::InvalidFrame));
    assert_eq!(guard_tx.write_chunk(0, b""), Err(CoreError::InvalidFrame));
    assert_eq!(guard_tx.write_chunk(0, b"abcde"), Err(CoreError::PayloadTooLarge));
    assert_eq!(guard_tx.write_chunk(0, b"ab"), Ok(2));
    assert_eq!(guard_tx.write_chunk(1, b""), Err(CoreError::InvalidFrame));
    guard_tx.cancel()?;
    assert!(!base.path().join("guard.bin").exists());
    assert!(part_files_in(base.path())?.is_empty());

    // 4. cancel() mid-transfer deletes .part immediately.
    let mut cancel_tx =
        IncomingFileTransfer::start(base.path(), 4, "cancelled.bin", 10, sha256_hex(b"0123456789"))?;
    cancel_tx.write_chunk(0, b"0123")?;
    assert_eq!(part_files_in(base.path())?.len(), 1);
    cancel_tx.cancel()?;
    assert!(!base.path().join("cancelled.bin").exists());
    assert!(part_files_in(base.path())?.is_empty());

    // 5. Dropping mid-transfer deletes .part automatically (disconnect cleanup).
    {
        let mut dropped_tx =
            IncomingFileTransfer::start(base.path(), 5, "dropped.bin", 8, sha256_hex(b"12345678"))?;
        dropped_tx.write_chunk(0, b"1234")?;
        assert_eq!(part_files_in(base.path())?.len(), 1);
    }
    assert!(!base.path().join("dropped.bin").exists());
    assert!(part_files_in(base.path())?.is_empty());

    // 6. Traversal filename rejected before creating any .part file.
    assert_eq!(
        IncomingFileTransfer::start(base.path(), 6, "../../evil", 1, sha256_hex(b"x")).err(),
        Some(CoreError::PathRejected)
    );
    assert!(part_files_in(base.path())?.is_empty());

    // 7. Zero-byte file transfer succeeds cleanly (with optional single empty chunk only).
    let empty_tx = IncomingFileTransfer::start(base.path(), 7, "empty.txt", 0, sha256_hex(b""))?;
    let empty_path = empty_tx.finish()?;
    assert_eq!(fs::read(&empty_path)?, Vec::<u8>::new());
    assert!(part_files_in(base.path())?.is_empty());

    let mut empty_chunk_tx =
        IncomingFileTransfer::start(base.path(), 8, "empty-chunk.txt", 0, sha256_hex(b""))?;
    assert_eq!(empty_chunk_tx.write_chunk(0, b""), Ok(0));
    assert_eq!(
        empty_chunk_tx.write_chunk(1, b""),
        Err(CoreError::InvalidFrame)
    );
    let empty_chunk_path = empty_chunk_tx.finish()?;
    assert_eq!(fs::read(&empty_chunk_path)?, Vec::<u8>::new());
    assert!(part_files_in(base.path())?.is_empty());

    Ok(())
}

#[test]
fn outgoing_file_transfer_respects_credits_flags_last_chunk_and_round_trips(
) -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(DEFAULT_OUTGOING_CHUNK_BYTES, 32_768);
    let max_wire_frame = DEFAULT_OUTGOING_CHUNK_BYTES + FILE_FRAME_HEADER_LEN;
    assert_eq!(max_wire_frame, 32_792);

    let dir = TestDir::new("outgoing")?;
    let src_path = dir.path().join("source.bin");
    let recv_dir = dir.path().join("recv");
    fs::create_dir(&recv_dir)?;

    let payload: Vec<u8> = (0..(DEFAULT_OUTGOING_CHUNK_BYTES * 2 + 5))
        .map(|i| u8::try_from((i * 7) % 256).unwrap_or(0))
        .collect();
    fs::write(&src_path, &payload)?;
    let expected_hash = sha256_hex(&payload);
    let expected_len = u64::try_from(payload.len())?;

    let mut outgoing = OutgoingFileTransfer::open(&src_path, 42, 1)?;
    assert_eq!(outgoing.total_bytes(), expected_len);
    assert_eq!(outgoing.sha256_hex(), expected_hash);

    let mut incoming = IncomingFileTransfer::start(
        &recv_dir,
        42,
        "received.bin",
        outgoing.total_bytes(),
        outgoing.sha256_hex().to_owned(),
    )?;

    // Credit 1: yields chunk 0 only (32 KiB), then pauses until more credits arrive.
    let first = outgoing.next_chunk()?.ok_or("expected chunk 0")?;
    assert_eq!(first.transfer_id, 42);
    assert_eq!(first.seq, 0);
    assert_eq!(first.flags, 0);
    assert_eq!(first.payload.len(), DEFAULT_OUTGOING_CHUNK_BYTES);
    assert_eq!(outgoing.next_chunk()?, None);

    let encoded_0 = first.encode()?;
    assert!(encoded_0.len() <= max_wire_frame);
    let decoded_0 = FileChunkFrame::decode(&encoded_0)?;
    incoming.write_chunk(decoded_0.seq, &decoded_0.payload)?;

    // Add 1 credit: yields chunk 1 only (32 KiB).
    outgoing.add_credits(1);
    let second = outgoing.next_chunk()?.ok_or("expected chunk 1")?;
    assert_eq!(second.seq, 1);
    assert_eq!(second.flags, 0);
    assert_eq!(second.payload.len(), DEFAULT_OUTGOING_CHUNK_BYTES);
    assert_eq!(outgoing.next_chunk()?, None);

    let encoded_1 = second.encode()?;
    assert!(encoded_1.len() <= max_wire_frame);
    let decoded_1 = FileChunkFrame::decode(&encoded_1)?;
    incoming.write_chunk(decoded_1.seq, &decoded_1.payload)?;

    // Add extra credits: yields final chunk with FILE_FLAG_LAST_CHUNK, then None.
    outgoing.add_credits(5);
    let third = outgoing.next_chunk()?.ok_or("expected chunk 2")?;
    assert_eq!(third.seq, 2);
    assert_eq!(third.flags, FILE_FLAG_LAST_CHUNK);
    assert_eq!(third.payload.len(), 5);
    assert_eq!(outgoing.next_chunk()?, None);

    let encoded_2 = third.encode()?;
    assert!(encoded_2.len() <= max_wire_frame);
    let decoded_2 = FileChunkFrame::decode(&encoded_2)?;
    incoming.write_chunk(decoded_2.seq, &decoded_2.payload)?;

    let final_path = incoming.finish()?;
    assert_eq!(fs::read(&final_path)?, payload);

    // Exact 32 KiB file produces exactly one chunk marked LAST.
    let exact_path = dir.path().join("exact.bin");
    fs::write(&exact_path, vec![0xAB; DEFAULT_OUTGOING_CHUNK_BYTES])?;
    let mut exact_tx = OutgoingFileTransfer::open(&exact_path, 43, 2)?;
    let only = exact_tx.next_chunk()?.ok_or("expected exact chunk")?;
    assert_eq!(only.seq, 0);
    assert_eq!(only.flags, FILE_FLAG_LAST_CHUNK);
    assert_eq!(only.payload.len(), DEFAULT_OUTGOING_CHUNK_BYTES);
    assert!(only.encode()?.len() <= max_wire_frame);
    assert_eq!(exact_tx.next_chunk()?, None);

    // Explicit open_with_chunk_size supports custom sizes within 1..=MAX_FILE_CHUNK_BYTES.
    let custom_path = dir.path().join("custom.bin");
    fs::write(&custom_path, vec![0xCD; MAX_FILE_CHUNK_BYTES])?;
    assert_eq!(
        OutgoingFileTransfer::open_with_chunk_size(&custom_path, 45, 1, 0).err(),
        Some(CoreError::InvalidFrame)
    );
    assert_eq!(
        OutgoingFileTransfer::open_with_chunk_size(
            &custom_path,
            45,
            1,
            MAX_FILE_CHUNK_BYTES + 1
        )
        .err(),
        Some(CoreError::PayloadTooLarge)
    );
    let mut custom_tx =
        OutgoingFileTransfer::open_with_chunk_size(&custom_path, 45, 1, MAX_FILE_CHUNK_BYTES)?;
    let full = custom_tx.next_chunk()?.ok_or("expected custom chunk")?;
    assert_eq!(full.payload.len(), MAX_FILE_CHUNK_BYTES);
    assert_eq!(full.flags, FILE_FLAG_LAST_CHUNK);
    assert_eq!(custom_tx.next_chunk()?, None);

    // Zero-byte file produces one empty chunk marked LAST.
    let empty_path = dir.path().join("empty.bin");
    fs::write(&empty_path, b"")?;
    let mut empty_tx = OutgoingFileTransfer::open(&empty_path, 44, 1)?;
    assert_eq!(empty_tx.total_bytes(), 0);
    assert_eq!(empty_tx.sha256_hex(), sha256_hex(b""));
    let empty_chunk = empty_tx.next_chunk()?.ok_or("expected empty final chunk")?;
    assert_eq!(empty_chunk.seq, 0);
    assert_eq!(empty_chunk.flags, FILE_FLAG_LAST_CHUNK);
    assert!(empty_chunk.payload.is_empty());
    assert_eq!(empty_tx.next_chunk()?, None);

    Ok(())
}
