# jhdesk Plan 1: Core, macOS Host & Mobile PWA Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Scope Note (Plan 1 of 2):** The approved spec covers two cleanly separable deliverables:
- **Plan 1 (this document):** Shared Rust core (`jhdesk-core`), macOS Apple Silicon host (`jhdesk-host`), and bundled Mobile PWA (`web-client`). Produces a complete, working, testable macOS remote desktop accessible immediately from iOS Safari, Android Chrome, and desktop browsers over Tailscale HTTPS.
- **Plan 2 (follow-up):** Native Rust desktop client (`jhdesk-client`) for Windows x64 and macOS Apple Silicon (OS keyboard hooking, GPU H.264/HEVC decoding, multi-host manager, key-mapping UI, drag-and-drop files, auto clipboard sync) consuming `jhdesk-core` and `jhdesk-host` unchanged.

**Goal:** Build and verify `jhdesk-core`, the macOS 14+ Apple Silicon `jhdesk-host` app, and the bundled `web-client` PWA delivering low-latency H.264/HEVC WebRTC streaming, input injection, pairing auth, clipboard sync, file exchange, multi-monitor switching, and sleep/wake recovery over Tailscale HTTPS.

**Architecture:** A Rust Cargo workspace (`crates/jhdesk-core`, `crates/jhdesk-host`) plus a TypeScript Vite PWA (`web-client`) embedded into `jhdesk-host`. All clients share a single `axum`+`rustls` HTTPS signaling endpoint and a single WebRTC transport (hardware-encoded H.264/HEVC RTP video + three isolated SCTP DataChannels: `input`, `control`, `files`), so Plan 2's native desktop client plugs into the exact same host protocol with zero host rewrite.

**Tech Stack:** Rust 1.93+ (`tokio`, `axum`, `rustls`, `webrtc`, `serde`, `sha2`, `rand`, `arboard`, `tray-icon`, `muda`, `rust-embed`, `screencapturekit`, `core-graphics`, `objc2`), TypeScript + Vite + Vitest (`web-client`), Tailscale CLI (`tailscale status --json`, `tailscale cert`).

**Spec:** `docs/superpowers/specs/2026-12-22-jhdesk-design.md`

---

## Global Constraints

- Primary host OS: **macOS 14 (Sonoma)+, Apple Silicon (`arm64`)**; single modern `ScreenCaptureKit` + `VideoToolbox` + `SMAppService` pipeline (no macOS 12–13 `CGDisplayStream` fallback).
- Host execution model: **Logged-in user session `.app`** (`SMAppService` login item); no root `LaunchDaemon` or remote login/lock-screen password unlock.
- Physical monitor always connected to host: no private `CGVirtualDisplay` subsystem.
- Mobile PWA targets: **iOS 16+ Safari** and **latest Android Chrome**; requires Tailscale MagicDNS + HTTPS (`tailscale cert` for `*.ts.net`); **1 PWA icon per host** (same-origin) with in-PWA 6-digit pairing to handle iOS Safari↔PWA storage isolation.
- Video codec: **H.264 default** for universal compatibility, optional **HEVC/H.265** negotiation; prioritize crisp text & low input latency over motion blur.
- Clipboard: bidirectional UTF-8 plain text, **10 MiB (`10 * 1024 * 1024` bytes) max size**, hash + origin loop prevention.
- File exchange: bidirectional over isolated flow-controlled channel (never starves video/input), **SHA-256** integrity check, path-traversal protection, default receive directory `~/Downloads/jhdesk`.
- Rust coding policy (mandatory on every Rust task):
  - `cargo check --all-targets` and `cargo clippy --all-targets -- -D warnings` must pass with **0 warnings** (no blanket `#[allow(...)]`).
  - **Zero `unwrap()`** (no disguised `expect()` or `panic!()` in production code). Explicit `?` / `match` error handling.
  - **No unnecessary `clone()`**.
  - **Zero `unsafe` outside the pre-approved FFI registry below**; every `unsafe` boundary requires user approval of the registry before writing code.
  - Run `cargo test` after every Rust change and report pass/fail/ignored counts.

## Unsafe FFI Pre-Approval Registry (Required by Rust Policy Rule 6)

> **User approval of this plan also serves as explicit pre-approval for the narrow `unsafe` FFI wrappers below.** All business logic, protocol, auth, WebRTC, and UI code remains 100% `unsafe`-free (`#![forbid(unsafe_code)]` on `jhdesk-core` and all non-FFI modules in `jhdesk-host`).

| Module Path | Apple Framework API | Why Required | Why Safe Rust Crate Is Insufficient | Safety Invariants Enforced |
|---|---|---|---|---|
| `crates/jhdesk-host/src/macos/videotoolbox.rs` | `VTCompressionSessionCreate`, `VTCompressionSessionEncodeFrame`, `CMSampleBufferGetDataBuffer` | Zero-copy hardware H.264/HEVC encoding on Apple Silicon with real-time bitrate/FPS/keyframe control | No maintained zero-unsafe Rust crate exposes real-time `VTCompressionSession` dynamic bitrate + per-frame force-keyframe + Annex-B extraction | Opaque session pointer owned by RAII struct (`Drop` calls `VTCompressionSessionInvalidate` + `CFRelease`); callback context pinned via `Arc` raw pointer balanced on drop; all `CF*` pointers null-checked before deref; slices bounded by `CMBlockBufferGetDataLength` |
| `crates/jhdesk-host/src/macos/power.rs` | `IOPMAssertionCreateWithName`, `IOPMAssertionRelease`, `IOPMAssertionDeclareUserActivity`, `CGPreflightScreenCaptureAccess`, `AXIsProcessTrusted` | Prevent idle system sleep on AC (`PreventUserIdleSystemSleep`), wake display on connect, check Screen Recording & Accessibility TCC permissions | No maintained safe crate wraps IOKit user-activity display wake + `AXIsProcessTrusted` together | RAII `PowerAssertion` calls `IOPMAssertionRelease` exactly once on drop; `CFString` constants created via safe `core-foundation` wrappers; return codes checked against `kIOReturnSuccess` |
| `crates/jhdesk-host/src/macos/login_item.rs` | `SMAppService.mainApp` (`registerAndReturnError:`, `unregisterAndReturnError:`, `status`) | Register/unregister `jhdesk-host` as a macOS 14+ login item without legacy LaunchAgent plist hacks | `objc2` message sends to `SMAppService` require `unsafe` Objective-C FFI | Invoked on valid `SMAppService` class pointer only; `NSError` out-pointer checked and converted to `Result<(), HostError>` |
| `crates/jhdesk-host/src/macos/display_observer.rs` | `CGDisplayRegisterReconfigurationCallback`, `CGDisplayRemoveReconfigurationCallback` | Detect monitor sleep/wake/unplug/resolution changes immediately so capture restarts cleanly | CoreGraphics C callback registration has no safe Rust wrapper | Callback only sends a non-blocking notification onto a `tokio::sync::mpsc::UnboundedSender` via leaked/owned `Arc` cleaned up in `Drop` via `CGDisplayRemoveReconfigurationCallback` |

## Review Focus

1. **Stuck keys on disconnect or focus loss**: If the WebRTC session drops or the client loses focus while `Ctrl`/`Shift`/`Cmd` or a mouse button is held, the host must deterministically release every held key/button (`Task 3`, `Task 8`).
2. **File path traversal & mid-transfer cancellation**: Receiving a filename like `../../.zshrc`, `/etc/passwd`, NUL-containing names, or symlink escapes must be rejected before opening any file, and canceling/disconnecting mid-transfer must delete the partial `.part` file (`Task 4`).
3. **Pairing brute-force, expiry, and device revocation**: A 6-digit pairing code must expire after 5 minutes, lock out after 5 failed attempts, and revoking a paired device must immediately reject its bearer token on both HTTP and WebSocket signaling (`Task 2`, `Task 5`).
4. **Display unplug / sleep / resolution change mid-stream**: Losing the active display or changing resolution must trigger a clean capture restart, fall back to the primary display if the active display disappeared, broadcast an updated `DisplayList`, and force a keyframe without crashing (`Task 6`).
5. **Clipboard echo storm & oversized payload**: Payloads exceeding 10 MiB must fail cleanly without closing the session, and receiving a clipboard update from the peer must NOT trigger an outgoing echo back to the peer (`Task 4`).

---

## File Structure

```text
jhdesk/
├── Cargo.toml                                     # Rust workspace manifest
├── .gitignore
├── crates/
│   ├── jhdesk-core/
│   │   ├── Cargo.toml                             # #![forbid(unsafe_code)]
│   │   └── src/
│   │       ├── lib.rs                             # Public exports & CoreError
│   │       ├── protocol.rs                        # Versioned JSON control/input/clipboard/file-meta + binary FileChunkFrame
│   │       ├── auth.rs                            # 6-digit pairing (TTL/rate-limit), device tokens, revocable store
│   │       ├── keymap.rs                          # OS-agnostic KeyCode, presets (WindowsHabit, PhysicalPosition), 한/영 mapping
│   │       ├── input_guard.rs                     # StuckKeyGuard tracking pressed keys & mouse buttons
│   │       ├── clipboard.rs                       # ClipboardGuard (10 MiB cap, SHA-256 + origin loop prevention)
│   │       └── file_transfer.rs                   # Safe path sanitizer, 64 KiB chunking, credit flow control, SHA-256, atomic commit
│   └── jhdesk-host/
│       ├── Cargo.toml
│       ├── assets/                                # Bundled PWA static assets (placeholder in Task 5, Vite output in Task 9)
│       └── src/
│           ├── main.rs                            # Entrypoint, CLI flags (--headless-test), app lifecycle
│           ├── config.rs                          # App Support paths, host settings persistence
│           ├── network.rs                         # Tailscale status parser & tailscale cert manager + self-signed fallback
│           ├── server.rs                          # axum + rustls HTTPS server, pairing API, WS signaling, embedded PWA assets
│           ├── quality.rs                         # AdaptiveQualityController (bitrate/FPS ladder, text sharpness priority, IDR triggers)
│           ├── capture.rs                         # ScreenCaptureKit multi-display capture & CaptureSource trait (mockable for tests)
│           ├── encoder.rs                         # VideoEncoder trait + VideoToolbox wrapper + synthetic test encoder
│           ├── input.rs                           # CGEvent injector + InputSink trait + natural scroll + StuckKeyGuard hook
│           ├── clipboard_sync.rs                  # arboard watcher + ClipboardGuard bridge
│           ├── rtc.rs                             # webrtc-rs peer session: H.264/HEVC RTP track + input/control/files DataChannels
│           ├── tray.rs                            # tray-icon + muda menu bar UI (pairing code/QR, permissions, devices, toggles)
│           └── macos/
│               ├── mod.rs                         # Isolated FFI boundary module
│               ├── videotoolbox.rs                # Pre-approved unsafe VTCompressionSession wrapper
│               ├── power.rs                       # Pre-approved unsafe IOKit sleep/wake + TCC permission checks
│               ├── login_item.rs                  # Pre-approved unsafe SMAppService wrapper
│               └── display_observer.rs            # Pre-approved unsafe CGDisplay reconfiguration observer
└── web-client/
    ├── package.json                               # Vite + TypeScript + Vitest
    ├── tsconfig.json
    ├── vite.config.ts
    ├── public/
    │   └── manifest.json                          # Standalone PWA manifest
    ├── index.html
    └── src/
        ├── main.ts                                # App bootstrap, state wiring
        ├── protocol.ts                            # TypeScript types + binary FileChunkFrame codec (parity with jhdesk-core)
        ├── auth.ts                                # In-PWA 6-digit pairing, QR URL handoff, localStorage device token
        ├── rtc.ts                                 # WebSocket signaling + RTCPeerConnection + exponential-backoff reconnect
        ├── touch.ts                               # Virtual Trackpad & Direct Touch (pinch-zoom/pan) state machine
        ├── shortcut_bar.ts                        # Collapsible toolbar + sticky modifiers (Cmd/Opt/Ctrl/Shift/한영/Esc/Tab)
        ├── clipboard.ts                           # Explicit Paste-to-Remote / Pull-Remote-Clipboard handlers
        ├── files.ts                               # Upload/download drawer, 64 KiB chunked streaming, progress & cancel
        └── styles.css                             # Mobile-first standalone viewport CSS
```

---

## Tasks

### Task 1: Repository Setup, Workspace Bootstrap & Shared Protocol (`jhdesk-core::protocol`)

**Files:**
- Create: `.gitignore`
- Create: `Cargo.toml`
- Create: `crates/jhdesk-core/Cargo.toml`
- Create: `crates/jhdesk-core/src/lib.rs`
- Create: `crates/jhdesk-core/src/protocol.rs`
- Test: `crates/jhdesk-core/tests/protocol_tests.rs`

**Interfaces:**
- Consumes: None (foundation task).
- Produces:
  - `PROTOCOL_VERSION: u16 = 1`
  - `MAX_FILE_CHUNK_BYTES: usize = 65_536` (64 KiB)
  - `FILE_FRAME_HEADER_LEN: usize = 24`
  - `enum CoreError` (`InvalidFrame`, `UnsupportedVersion(u16)`, `PayloadTooLarge`, `AuthFailed`, `PathRejected`, `Io(String)`, etc.)
  - `enum KeyCode` (OS-agnostic physical/logical keys covering letters, digits, function keys, arrows, `ControlLeft/Right`, `AltLeft/Right`, `MetaLeft/Right`, `ShiftLeft/Right`, `CapsLock`, `Space`, `Escape`, `Tab`, `Enter`, `Backspace`, `Hangul`, etc.)
  - `enum MouseButton { Left, Right, Middle }`
  - `struct DisplayInfo { id: u32, name: String, width: u32, height: u32, scale_factor: f32, is_primary: bool }`
  - `struct DirEntryInfo { name: String, is_dir: bool, size_bytes: u64, modified_unix: u64 }`
  - `enum FileControlMessage` (`ListDir { path: Option<String> }`, `DirEntries { path: String, entries: Vec<DirEntryInfo> }`, `UploadStart { transfer_id: u64, filename: String, total_bytes: u64, sha256_hex: String }`, `DownloadRequest { transfer_id: u64, path: String }`, `DownloadStart { transfer_id: u64, filename: String, total_bytes: u64, sha256_hex: String }`, `WindowCredit { transfer_id: u64, credits: u32 }`, `TransferCancel { transfer_id: u64 }`, `TransferComplete { transfer_id: u64 }`, `TransferError { transfer_id: u64, reason: String }`)
  - `enum ControlMessage` (`Hello`, `DisplayList`, `SelectDisplay`, `SetFitMode`, `RequestKeyframe`, `QualityStats`, `Clipboard(ClipboardMessage)`, `FileControl(FileControlMessage)`, `ErrorNotice`)
  - `enum InputEvent` (`Key { code: KeyCode, pressed: bool }`, `MouseMoveAbs { x: f32, y: f32 }`, `MouseMoveRel { dx: f32, dy: f32 }`, `MouseButton { button: MouseButton, pressed: bool }`, `Scroll { dx: f32, dy: f32 }`, `ReleaseAll`)
  - `struct FileChunkFrame { transfer_id: u64, seq: u64, flags: u8, payload: Vec<u8> }`
  - `FileChunkFrame::encode(&self) -> Result<Vec<u8>, CoreError>`
  - `FileChunkFrame::decode(bytes: &[u8]) -> Result<Self, CoreError>`
  - `encode_control(msg: &ControlMessage) -> Result<String, CoreError>`
  - `decode_control(raw: &str) -> Result<ControlMessage, CoreError>`

- [ ] **Step 1: Initialize git repo and commit the approved spec**

Run:
```bash
git init
git add -- docs/superpowers/specs/2026-12-22-jhdesk-design.md
git commit -m "docs: add approved jhdesk design spec" -- docs/superpowers/specs/2026-12-22-jhdesk-design.md
```
Expected: Clean initial commit containing only the approved design spec.

- [ ] **Step 2: Create workspace manifests and `.gitignore`**

Create `.gitignore` (ignoring `target/`, `web-client/node_modules/`, `web-client/dist/`, `.DS_Store`), root `Cargo.toml` (workspace members `["crates/jhdesk-core", "crates/jhdesk-host"]`, workspace lints with `unsafe_code = "forbid"`, `clippy::unwrap_used = "deny"`, `clippy::expect_used = "deny"`, `clippy::panic = "deny"`), and `crates/jhdesk-core/Cargo.toml` (`serde`, `serde_json`, `sha2`, `rand`, `thiserror`, `subtle`, `hex`).

- [ ] **Step 3: Write failing tests for protocol JSON framing and binary `FileChunkFrame`**

In `crates/jhdesk-core/tests/protocol_tests.rs`:
```rust
#[test]
fn control_message_roundtrip_preserves_version_and_displays() { ... }

#[test]
fn decode_control_rejects_unsupported_protocol_version() {
    // {"v": 99, "type": "RequestKeyframe"} -> Err(CoreError::UnsupportedVersion(99))
}

#[test]
fn file_chunk_frame_roundtrip_and_rejects_truncated_or_oversized() {
    // 1. Valid 64 KiB payload encodes to 24 + 65536 bytes and decodes identically
    // 2. Truncated header (< 24 bytes) -> Err(CoreError::InvalidFrame)
    // 3. Declared length > 65_536 -> Err(CoreError::PayloadTooLarge)
    // 4. Declared length != actual remaining bytes -> Err(CoreError::InvalidFrame)
}
```

- [ ] **Step 4: Run test to verify it fails**

Run: `cargo test -p jhdesk-core --test protocol_tests`
Expected: FAIL (types/functions not yet implemented).

- [ ] **Step 5: Implement `CoreError` and `protocol.rs`**

Implement `crates/jhdesk-core/src/lib.rs` (`#![forbid(unsafe_code)]`) and `crates/jhdesk-core/src/protocol.rs` using tagged JSON (`#[serde(tag = "type")]` wrapped with `v: u16`) and big-endian 24-byte `FileChunkFrame` header (`magic: [u8; 3] = *b"JHF"`, `flags: u8`, `transfer_id: u64`, `seq: u64`, `len: u32`).

- [ ] **Step 6: Verify tests, check, and clippy**

Run: `cargo test -p jhdesk-core && cargo check --all-targets -p jhdesk-core && cargo clippy --all-targets -p jhdesk-core -- -D warnings`
Expected: All tests PASS, 0 errors, 0 warnings.

- [ ] **Step 7: Commit**

```bash
git add .gitignore Cargo.toml crates/jhdesk-core
git commit -m "feat(core): bootstrap workspace and shared wire protocol"
```

---

### Task 2: Pairing Codes, Device Credentials & Revocable Auth Store (`jhdesk-core::auth`)

**Files:**
- Create: `crates/jhdesk-core/src/auth.rs`
- Modify: `crates/jhdesk-core/src/lib.rs`
- Test: `crates/jhdesk-core/tests/auth_tests.rs`

**Interfaces:**
- Consumes: `CoreError` from Task 1.
- Produces:
  - `PAIRING_CODE_TTL_SECS: u64 = 300` (5 minutes)
  - `PAIRING_MAX_ATTEMPTS: u8 = 5`
  - `struct PairingChallenge { code: String, expires_at_unix: u64 }`
  - `struct PairedDevice { device_id: String, name: String, platform: String, token_hash_hex: String, paired_at_unix: u64 }`
  - `struct AuthManager`
  - `AuthManager::new(store_path: PathBuf) -> Result<Self, CoreError>`
  - `AuthManager::create_pairing_challenge(&mut self, now_unix: u64) -> PairingChallenge`
  - `AuthManager::format_qr_url(fqdn: &str, port: u16, code: &str) -> String` (`https://<fqdn>:<port>/?pair=<code>`)
  - `AuthManager::complete_pairing(&mut self, code: &str, device_name: &str, platform: &str, now_unix: u64) -> Result<(PairedDevice, String), CoreError>` (returns `(record, raw_bearer_token)`)
  - `AuthManager::verify_token(&self, raw_token: &str) -> Option<&PairedDevice>` (constant-time comparison via `subtle::ConstantTimeEq` over SHA-256 hash)
  - `AuthManager::list_devices(&self) -> &[PairedDevice]`
  - `AuthManager::revoke_device(&mut self, device_id: &str) -> Result<bool, CoreError>`

- [ ] **Step 1: Write failing tests (including Review Focus #3)**

In `crates/jhdesk-core/tests/auth_tests.rs`:
```rust
#[test]
fn pairing_succeeds_issues_verifiable_token_and_persists_across_reload() { ... }

#[test]
fn pairing_code_expires_after_300_seconds() {
    // now_unix + 301 -> Err(CoreError::AuthFailed)
}

#[test]
fn pairing_locks_out_after_five_failed_attempts() {
    // 5 wrong codes -> 6th attempt with the CORRECT code still returns Err(CoreError::AuthFailed)
}

#[test]
fn revoked_device_token_is_immediately_rejected_and_persisted() { ... }
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p jhdesk-core --test auth_tests`
Expected: FAIL.

- [ ] **Step 3: Implement `crates/jhdesk-core/src/auth.rs`**

Use OS CSPRNG (`rand::rngs::OsRng`) for 6-digit numeric code and 32-byte hex device token. Store only SHA-256 token hashes in JSON via atomic write (`.tmp` + rename) with `0o600` mode on Unix. Single-use pairing challenge clears on success or after `PAIRING_MAX_ATTEMPTS` failures.

- [ ] **Step 4: Run tests, check, and clippy**

Run: `cargo test -p jhdesk-core && cargo check --all-targets -p jhdesk-core && cargo clippy --all-targets -p jhdesk-core -- -D warnings`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/jhdesk-core
git commit -m "feat(core): add 6-digit pairing, device token auth, and revocation store"
```

---

### Task 3: Key Mapping Engine & Stuck-Key Guard (`jhdesk-core::keymap`, `jhdesk-core::input_guard`)

**Files:**
- Create: `crates/jhdesk-core/src/keymap.rs`
- Create: `crates/jhdesk-core/src/input_guard.rs`
- Modify: `crates/jhdesk-core/src/lib.rs`
- Modify: `crates/jhdesk-core/src/protocol.rs` (wire `KeyCode`, `MouseButton`)
- Test: `crates/jhdesk-core/tests/keymap_tests.rs`

**Interfaces:**
- Consumes: `InputEvent`, `KeyCode`, `MouseButton` from Task 1.
- Produces:
  - `enum KeyMapPreset { WindowsHabit, PhysicalPosition }`
  - `enum KoreanToggleTarget { CtrlSpace, CapsLock, DirectHangul }`
  - `struct KeyMapConfig { preset: KeyMapPreset, custom_overrides: BTreeMap<KeyCode, KeyCode>, korean_toggle: KoreanToggleTarget }`
  - `enum MappedAction { Key { code: KeyCode, pressed: bool }, ChordTap(Vec<KeyCode>) }`
  - `KeyMapConfig::map_key(&self, code: KeyCode, pressed: bool) -> MappedAction`
  - `struct StuckKeyGuard`
  - `StuckKeyGuard::record(&mut self, event: &InputEvent)`
  - `StuckKeyGuard::release_all(&mut self) -> Vec<InputEvent>` (emits key-up / mouse-up for every currently pressed key & button in deterministic order, then clears state)

- [ ] **Step 1: Write failing tests (including Review Focus #1)**

In `crates/jhdesk-core/tests/keymap_tests.rs`:
```rust
#[test]
fn windows_habit_preset_maps_ctrl_to_cmd_alt_to_option_win_to_ctrl() {
    // ControlLeft -> MetaLeft, AltLeft -> AltLeft (Option), MetaLeft -> ControlLeft
}

#[test]
fn physical_position_preset_maps_win_to_cmd_alt_to_option_ctrl_to_ctrl() {
    // MetaLeft -> MetaLeft (Cmd), AltLeft -> AltLeft (Option), ControlLeft -> ControlLeft
}

#[test]
fn custom_override_takes_precedence_and_korean_toggle_maps_right_alt() {
    // Custom CapsLock -> ControlLeft overrides preset
    // Right Alt / Hangul with KoreanToggleTarget::CtrlSpace emits ChordTap([ControlLeft, Space]) on press
}

#[test]
fn stuck_key_guard_releases_all_held_modifiers_and_mouse_buttons_on_disconnect() {
    // Press ControlLeft, ShiftLeft, KeyC, MouseButton::Left; release KeyC only;
    // call release_all() -> returns exact release events for ControlLeft, ShiftLeft, MouseButton::Left,
    // and second call returns empty vec.
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p jhdesk-core --test keymap_tests`
Expected: FAIL.

- [ ] **Step 3: Implement `keymap.rs` and `input_guard.rs`**

Keep both purely deterministic using `BTreeMap` / `BTreeSet` (deterministic ordering for tests and release sequences).

- [ ] **Step 4: Run tests, check, and clippy**

Run: `cargo test -p jhdesk-core && cargo check --all-targets -p jhdesk-core && cargo clippy --all-targets -p jhdesk-core -- -D warnings`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/jhdesk-core
git commit -m "feat(core): add Mac-Windows key mapping presets and stuck-key guard"
```

---

### Task 4: Clipboard Loop Guard & Safe Chunked File Transfer Engine (`jhdesk-core::clipboard`, `jhdesk-core::file_transfer`)

**Files:**
- Create: `crates/jhdesk-core/src/clipboard.rs`
- Create: `crates/jhdesk-core/src/file_transfer.rs`
- Modify: `crates/jhdesk-core/src/lib.rs`
- Test: `crates/jhdesk-core/tests/clipboard_and_files_tests.rs`

**Interfaces:**
- Consumes: `CoreError`, `MAX_FILE_CHUNK_BYTES`, `FileChunkFrame` from Task 1.
- Produces:
  - `MAX_CLIPBOARD_BYTES: usize = 10 * 1024 * 1024`
  - `enum ClipboardOrigin { Local, Remote }`
  - `struct ClipboardGuard`
  - `ClipboardGuard::should_send_local(&mut self, text: &str) -> Result<Option<String>, CoreError>` (returns `Some(sha256_hex)` if new local change, `None` if identical to last remote/local hash, `Err(PayloadTooLarge)` if `> 10 MiB`)
  - `ClipboardGuard::accept_remote(&mut self, text: &str) -> Result<bool, CoreError>` (returns `true` if should apply locally and records hash so subsequent local watcher poll does not echo it back)
  - `sanitize_receive_path(base_dir: &Path, relative_name: &str) -> Result<PathBuf, CoreError>`
  - `list_directory_safe(root_dir: &Path, requested: Option<&str>) -> Result<(String, Vec<DirEntryInfo>), CoreError>` (lists files/subdirs strictly canonicalized inside `root_dir`, default user home dir, rejecting traversal escapes)
  - `struct IncomingFileTransfer`
  - `IncomingFileTransfer::start(base_dir: &Path, transfer_id: u64, filename: &str, total_bytes: u64, expected_sha256_hex: String) -> Result<Self, CoreError>`
  - `IncomingFileTransfer::write_chunk(&mut self, seq: u64, data: &[u8]) -> Result<u64, CoreError>` (returns bytes written so far; checks contiguous seq & size cap)
  - `IncomingFileTransfer::finish(self) -> Result<PathBuf, CoreError>` (verifies SHA-256, atomically renames `.part` to final path)
  - `IncomingFileTransfer::cancel(self) -> Result<(), CoreError>` (deletes `.part` file)
  - `struct OutgoingFileTransfer` (reads 64 KiB chunks respecting caller's `credits: u32` window so large transfers never flood SCTP)

- [ ] **Step 1: Write failing tests (including Review Focus #2 and #5)**

In `crates/jhdesk-core/tests/clipboard_and_files_tests.rs`:
```rust
#[test]
fn clipboard_guard_prevents_remote_echo_and_enforces_10mib_limit() {
    // 1. accept_remote("hello") -> Ok(true), followed by should_send_local("hello") -> Ok(None)
    // 2. should_send_local("world") -> Ok(Some(hash)), repeated -> Ok(None)
    // 3. 10 MiB + 1 byte string -> Err(CoreError::PayloadTooLarge)
}

#[test]
fn sanitize_receive_path_rejects_traversal_absolute_nul_and_symlink_escape() {
    // Rejects "../../.zshrc", "/etc/passwd", "foo\0bar.txt", "", "."
    // Rejects symlink inside base_dir pointing outside base_dir
    // Accepts "report.pdf" -> base_dir/report.pdf
}

#[test]
fn incoming_file_transfer_verifies_sha256_commits_atomically_and_cleans_part_on_cancel() {
    // 1. Multi-chunk (>64 KiB) transfer succeeds, matches bytes & SHA-256, no leftover .part
    // 2. Wrong SHA-256 -> Err and deletes .part file
    // 3. cancel() mid-transfer deletes .part file immediately
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p jhdesk-core --test clipboard_and_files_tests`
Expected: FAIL.

- [ ] **Step 3: Implement `clipboard.rs` and `file_transfer.rs`**

Ensure `IncomingFileTransfer` also cleans up the `.part` file in `Drop` if dropped before `finish()` succeeds (guarantees cleanup on abrupt disconnect!).

- [ ] **Step 4: Run tests, check, and clippy**

Run: `cargo test -p jhdesk-core && cargo check --all-targets -p jhdesk-core && cargo clippy --all-targets -p jhdesk-core -- -D warnings`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/jhdesk-core
git commit -m "feat(core): add clipboard loop guard and safe chunked file transfer engine"
```

---

### Task 5: Tailscale Discovery, TLS Certificate Manager & HTTPS Signaling Server (`jhdesk-host::network`, `jhdesk-host::server`)

**Files:**
- Create: `crates/jhdesk-host/Cargo.toml`
- Create: `crates/jhdesk-host/src/config.rs`
- Create: `crates/jhdesk-host/src/network.rs`
- Create: `crates/jhdesk-host/src/server.rs`
- Create: `crates/jhdesk-host/src/lib.rs`
- Test: `crates/jhdesk-host/tests/server_and_network_tests.rs`

**Interfaces:**
- Consumes: `AuthManager` (Task 2), `CoreError` (Task 1).
- Produces:
  - `struct HostConfig { listen_port: u16, receive_dir: PathBuf, prevent_idle_sleep_on_ac: bool, data_dir: PathBuf }`
  - `struct TailscaleIdentity { fqdn: Option<String>, ipv4: Option<String> }`
  - `parse_tailscale_status(json: &str) -> Result<TailscaleIdentity, HostError>`
  - `struct TlsMaterial { cert_pem: Vec<u8>, key_pem: Vec<u8>, sha256_fingerprint: String, is_tailscale_trusted: bool }`
  - `load_or_provision_tls(identity: &TailscaleIdentity, cert_dir: &Path) -> Result<TlsMaterial, HostError>`
  - `trait SignalHandler: Send + Sync { async fn handle_offer(&self, device_id: String, sdp_offer: String) -> Result<String, HostError>; async fn add_ice_candidate(&self, device_id: String, candidate: String) -> Result<(), HostError>; }`
  - `build_router(state: Arc<ServerState>) -> axum::Router`
    - `GET /` & static PWA assets (embedded via `rust-embed` from `web-client/dist`, falling back cleanly in dev/tests)
    - `GET /api/v1/health` (unauthenticated minimal status: host name, TLS trust flag)
    - `POST /api/v1/pair` (`{ code, device_name, platform }` -> `{ device_id, token, host_name }`)
    - `GET /api/v1/devices` (authenticated via `Authorization: Bearer <token>`)
    - `GET /api/v1/signal/ws` (authenticated WebSocket upgrade via bearer token or subprotocol/query token for browser WS)

- [ ] **Step 1: Write failing tests (including Review Focus #3 over HTTP/WS)**

In `crates/jhdesk-host/tests/server_and_network_tests.rs`:
```rust
#[test]
fn parse_tailscale_status_extracts_fqdn_without_trailing_dot_and_ipv4() { ... }

#[tokio::test]
async fn pairing_endpoint_issues_token_and_revoked_token_rejected_on_signal_ws() {
    // 1. POST /api/v1/pair with wrong code -> 401
    // 2. POST /api/v1/pair with valid 6-digit code -> 200 + bearer token
    // 3. GET /api/v1/devices with bearer token -> 200
    // 4. Revoke device via AuthManager -> GET /api/v1/devices and WS upgrade -> 401
}

#[test]
fn fallback_self_signed_tls_generates_valid_ecdsa_cert_and_stable_fingerprint() { ... }
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p jhdesk-host --test server_and_network_tests`
Expected: FAIL.

- [ ] **Step 3: Implement `config.rs`, `network.rs`, `server.rs`, and `lib.rs`**

Add `axum`, `axum-server` (with `tls-rustls`), `rustls`, `rcgen`, `x509-parser`, `rust-embed`, `tokio`, `tracing`, `jhdesk-core` to `crates/jhdesk-host/Cargo.toml`. Create a minimal placeholder `crates/jhdesk-host/assets/index.html` embedded via `#[folder = "assets/"]` so `jhdesk-host` compiles cleanly in Tasks 5–8 before Task 9 builds the full PWA into `crates/jhdesk-host/assets/`. Implement `tailscale cert` invocation (only renewing when missing or `< 14` days until expiry) and clean self-signed ECDSA P-256 fallback. Keep all of `config.rs`, `network.rs`, `server.rs` free of `unsafe`.

- [ ] **Step 4: Run tests, check, and clippy**

Run: `cargo test -p jhdesk-host --test server_and_network_tests && cargo check --all-targets -p jhdesk-host && cargo clippy --all-targets -p jhdesk-host -- -D warnings`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/jhdesk-host
git commit -m "feat(host): add Tailscale TLS manager and axum HTTPS signaling server"
```

---

### Task 6: Adaptive Quality Controller, macOS ScreenCaptureKit Capture & VideoToolbox Hardware Encoder (`jhdesk-host::quality`, `capture`, `encoder`, `macos`)

**Files:**
- Create: `crates/jhdesk-host/src/quality.rs`
- Create: `crates/jhdesk-host/src/capture.rs`
- Create: `crates/jhdesk-host/src/encoder.rs`
- Create: `crates/jhdesk-host/src/macos/mod.rs`
- Create: `crates/jhdesk-host/src/macos/videotoolbox.rs` *(pre-approved unsafe FFI)*
- Create: `crates/jhdesk-host/src/macos/display_observer.rs` *(pre-approved unsafe FFI)*
- Modify: `crates/jhdesk-host/src/lib.rs`
- Test: `crates/jhdesk-host/tests/quality_and_pipeline_tests.rs`

**Interfaces:**
- Consumes: `DisplayInfo` (Task 1).
- Produces:
  - `struct EncoderTarget { bitrate_kbps: u32, max_fps: u32, force_keyframe: bool }`
  - `struct NetworkFeedback { packet_loss_pct: f32, rtt_ms: u32, estimated_kbps: Option<u32> }`
  - `struct AdaptiveQualityController`
  - `AdaptiveQualityController::on_feedback(&mut self, fb: NetworkFeedback, now_ms: u64) -> EncoderTarget`
  - `AdaptiveQualityController::request_keyframe(&mut self)`
  - `enum VideoCodec { H264, Hevc }`
  - `struct EncodedFrame { codec: VideoCodec, is_keyframe: bool, pts_us: i64, annex_b_nals: Vec<u8> }`
  - `trait CaptureSource: Send` (`list_displays()`, `select_display(id: u32)`, `next_frame()`, `handle_reconfiguration() -> Result<DisplayReconfigOutcome, HostError>`)
  - `struct DisplayReconfigOutcome { displays: Vec<DisplayInfo>, active_display_id: u32, needs_keyframe: bool }`
  - `trait VideoEncoder: Send` (`configure(width, height, codec, target)`, `encode_bgra_or_nv12(...) -> Result<Option<EncodedFrame>, HostError>`)

- [ ] **Step 1: Write failing tests (including Review Focus #4)**

In `crates/jhdesk-host/tests/quality_and_pipeline_tests.rs`:
```rust
#[test]
fn adaptive_quality_steps_down_quickly_on_loss_and_recovers_smoothly() {
    // High loss (8%) -> drops bitrate & FPS immediately while keeping text crisp
    // Stable 0% loss over recovery window -> ramps bitrate & FPS back up
    // request_keyframe() sets force_keyframe=true for exactly one target read
}

#[test]
fn display_reconfiguration_falls_back_to_primary_when_active_monitor_unplugged() {
    // Active display id=2 disappears from refreshed list [id=1 (primary)]
    // -> active_display_id becomes 1, needs_keyframe == true, no error/panic
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p jhdesk-host --test quality_and_pipeline_tests`
Expected: FAIL.

- [ ] **Step 3: Implement `quality.rs`, `capture.rs`, `encoder.rs`, and `macos/{videotoolbox,display_observer}.rs`**

Implement `AdaptiveQualityController` with text-clarity bias (prefer keeping native/HiDPI resolution while stepping FPS 60→30→15 and bitrate 12000→6000→2500→1000 kbps under congestion). Wire `screencapturekit` for real macOS 14+ capture + `videotoolbox.rs` for Apple Silicon hardware H.264/HEVC Annex-B output (with documented `// SAFETY:` comments matching the Pre-Approval Registry) and a `SyntheticCaptureSource` / `PassthroughTestEncoder` for deterministic unit/integration tests.

- [ ] **Step 4: Run tests, check, and clippy**

Run: `cargo test -p jhdesk-host && cargo check --all-targets -p jhdesk-host && cargo clippy --all-targets -p jhdesk-host -- -D warnings`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/jhdesk-host
git commit -m "feat(host): add adaptive quality, ScreenCaptureKit capture, and VideoToolbox encoder"
```

---

### Task 7: macOS Input Injection, Clipboard Sync, Power Assertions & Menu Bar App (`jhdesk-host::input`, `clipboard_sync`, `tray`, `macos/{power,login_item}`)

**Files:**
- Create: `crates/jhdesk-host/src/input.rs`
- Create: `crates/jhdesk-host/src/clipboard_sync.rs`
- Create: `crates/jhdesk-host/src/tray.rs`
- Create: `crates/jhdesk-host/src/macos/power.rs` *(pre-approved unsafe FFI)*
- Create: `crates/jhdesk-host/src/macos/login_item.rs` *(pre-approved unsafe FFI)*
- Modify: `crates/jhdesk-host/src/macos/mod.rs`
- Modify: `crates/jhdesk-host/src/lib.rs`
- Test: `crates/jhdesk-host/tests/input_and_clipboard_tests.rs`

**Interfaces:**
- Consumes: `InputEvent`, `KeyCode`, `StuckKeyGuard` (Task 3), `ClipboardGuard` (Task 4), `AuthManager` (Task 2), `HostConfig` (Task 5).
- Produces:
  - `trait InputSink: Send` (`apply(&mut self, event: &InputEvent) -> Result<(), HostError>`)
  - `struct MacOsInputInjector` (maps `KeyCode` to macOS virtual keycodes & injects via `CGEvent`; converts normalized abs coordinates `[0.0..1.0]` onto active `DisplayInfo` bounds; applies natural scroll option)
  - `struct GuardedInputDispatcher<S: InputSink>` (wraps `StuckKeyGuard` + `S`; `dispatch(&mut self, event)` and `on_session_closed(&mut self)` releasing all held keys/buttons)
  - `struct PermissionStatus { screen_recording: bool, accessibility: bool }`
  - `check_macos_permissions() -> PermissionStatus`
  - `struct PowerManager` (`set_idle_sleep_prevention(enabled: bool)`, `wake_display_for_session()`, `acquire_active_session_display_awake()`)
  - `set_login_item_enabled(enabled: bool) -> Result<(), HostError>`
  - `TrayController` (menu bar items: status + Tailscale URL, "페어링 코드 생성 (6자리 + QR)", permission warnings linking to System Settings, paired devices submenu with revoke, "전원 연결 시 시스템 절전 방지" toggle, "로그인 시 자동 시작" toggle, Quit)

- [ ] **Step 1: Write failing tests**

In `crates/jhdesk-host/tests/input_and_clipboard_tests.rs`:
```rust
#[test]
fn guarded_input_dispatcher_releases_held_keys_on_session_close() {
    // Dispatch press(MetaLeft), press(KeyV), press(MouseButton::Left) into mock InputSink
    // Call on_session_closed() -> mock records release(MetaLeft), release(KeyV), release(MouseButton::Left)
}

#[test]
fn macos_abs_coordinate_projection_respects_active_monitor_origin_and_bounds() {
    // Secondary monitor at origin (1920, 0) size (2560, 1440), normalized (0.5, 0.5) -> (3200.0, 720.0)
    // Clamps out-of-range inputs (-0.2, 1.5) cleanly to monitor bounds
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p jhdesk-host --test input_and_clipboard_tests`
Expected: FAIL.

- [ ] **Step 3: Implement `input.rs`, `clipboard_sync.rs`, `tray.rs`, and `macos/{power,login_item}.rs`**

Ensure every `unsafe` block in `power.rs` and `login_item.rs` has a `// SAFETY:` comment citing the exact invariant from the Pre-Approval Registry. Use `arboard` for clipboard reading/writing and `qrcode` crate for rendering the pairing QR code (terminal/image/SVG for menu bar popover).

- [ ] **Step 4: Run tests, check, and clippy**

Run: `cargo test -p jhdesk-host && cargo check --all-targets -p jhdesk-host && cargo clippy --all-targets -p jhdesk-host -- -D warnings`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/jhdesk-host
git commit -m "feat(host): add macOS input injection, clipboard sync, power assertions, and tray UI"
```

---

### Task 8: WebRTC Peer Session & DataChannel Wiring + Host Executable (`jhdesk-host::rtc`, `main.rs`)

**Files:**
- Create: `crates/jhdesk-host/src/rtc.rs`
- Create: `crates/jhdesk-host/src/main.rs`
- Modify: `crates/jhdesk-host/src/lib.rs`
- Test: `crates/jhdesk-host/tests/webrtc_session_tests.rs`

**Interfaces:**
- Consumes: `SignalHandler` (Task 5), `CaptureSource` + `VideoEncoder` + `AdaptiveQualityController` (Task 6), `GuardedInputDispatcher` + `PowerManager` (Task 7), `ClipboardGuard` + `IncomingFileTransfer` + `OutgoingFileTransfer` (Task 4), `ControlMessage` + `InputEvent` + `FileChunkFrame` (Task 1).
- Produces:
  - `struct RtcSessionManager` implementing `SignalHandler`
  - Negotiates H.264 (default) or HEVC RTP video track + 3 SCTP DataChannels:
    - `"input"` (JSON `InputEvent` -> `GuardedInputDispatcher`)
    - `"control"` (JSON `ControlMessage`: `DisplayList`, `SelectDisplay`, `RequestKeyframe`, `Clipboard`, `FileControl`)
    - `"files"` (binary `FileChunkFrame` with explicit buffered-amount threshold `<= 256 KiB` before sending next chunk)
  - On peer disconnect/ICE failed: invokes `GuardedInputDispatcher::on_session_closed()`, cancels any in-flight `IncomingFileTransfer`, releases active-session display-awake assertion.
  - `jhdesk-host` binary (`main.rs`) supporting normal macOS tray mode and `--headless-test` mode for automated verification.

- [ ] **Step 1: Write failing integration test (including Review Focus #1 over real WebRTC)**

In `crates/jhdesk-host/tests/webrtc_session_tests.rs`:
```rust
#[tokio::test]
async fn webrtc_loopback_streams_control_input_clipboard_file_and_releases_stuck_keys_on_drop() {
    // 1. Spin up RtcSessionManager with SyntheticCaptureSource + mock InputSink + tempdir receive_dir
    // 2. Connect a test webrtc-rs peer over offer/answer + ICE
    // 3. Verify DisplayList arrives on "control" channel
    // 4. Send Key press(MetaLeft) on "input" -> mock InputSink receives press
    // 5. Send a 150 KiB (3-chunk) file over "files" + FileControl metadata -> file committed with matching SHA-256
    // 6. Abruptly close client PeerConnection -> assert mock InputSink receives MetaLeft release within 2s
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p jhdesk-host --test webrtc_session_tests`
Expected: FAIL.

- [ ] **Step 3: Implement `rtc.rs` and `main.rs`**

Ensure RTCP PLI packets trigger `AdaptiveQualityController::request_keyframe()`, and file chunk writes check `data_channel.buffered_amount()` to enforce backpressure so video/input latency stays flat during transfers.

- [ ] **Step 4: Run full Rust workspace verification**

Run: `cargo test --workspace && cargo check --workspace --all-targets && cargo clippy --workspace --all-targets -- -D warnings`
Expected: All tests PASS, 0 errors, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/jhdesk-host
git commit -m "feat(host): wire WebRTC media/data channels and host binary"
```

---

### Task 9: Mobile Web Client PWA (`web-client`) & Host Asset Embedding

**Files:**
- Create: `web-client/package.json`
- Create: `web-client/tsconfig.json`
- Create: `web-client/vite.config.ts`
- Create: `web-client/public/manifest.json`
- Create: `web-client/index.html`
- Create: `web-client/src/protocol.ts`
- Create: `web-client/src/auth.ts`
- Create: `web-client/src/rtc.ts`
- Create: `web-client/src/touch.ts`
- Create: `web-client/src/shortcut_bar.ts`
- Create: `web-client/src/clipboard.ts`
- Create: `web-client/src/files.ts`
- Create: `web-client/src/main.ts`
- Create: `web-client/src/styles.css`
- Create: `web-client/src/__tests__/pwa.test.ts`
- Modify: `crates/jhdesk-host/src/server.rs` (verify `rust-embed` serves Vite output from `crates/jhdesk-host/assets/` with SPA fallback & `manifest.json` MIME headers)

**Interfaces:**
- Consumes: `jhdesk-host` HTTPS endpoints (`/api/v1/pair`, `/api/v1/signal/ws`) and WebRTC wire contract (`ControlMessage`, `InputEvent`, 24-byte binary `FileChunkFrame`) from Tasks 1, 5, 8.
- Produces:
  - Standalone installable PWA (`manifest.json` with `display: "standalone"`, iOS `apple-mobile-web-app-capable`)
  - In-PWA 6-digit pairing UI (plus Safari-to-PWA instruction banner if opened in iOS Safari non-standalone mode, ensuring credentials are saved in the PWA's isolated `localStorage`)
  - `TouchController`:
    - `VirtualTrackpad`: 1-finger drag → relative cursor delta, 1-finger tap → left click, 2-finger tap → right click, 2-finger drag → scroll, double-tap-and-hold → drag
    - `DirectTouch`: tap → normalized absolute click, 2-finger pinch/pan → CSS viewport transform with accurate inverse coordinate mapping
  - `ShortcutBarController`: sticky toggleable `Cmd`, `Option`, `Ctrl`, `Shift` (auto-release after next non-modifier key tap or explicit un-toggle; emits `ReleaseAll` on visibilitychange/disconnect), plus `Esc`, `Tab`, arrows, `한/영`, OS keyboard focus input, explicit "원격에 붙여넣기 / 원격 클립보드 가져오기" buttons, file drawer trigger, monitor switcher, Fit/1:1 toggle
  - `FileTransferClient`: upload via `<input type="file">`, download remote file via DataChannel with progress bar, cancel, and WebCrypto SHA-256 verification.

- [ ] **Step 1: Initialize `web-client` with Vite, TypeScript (`strict: true`), and Vitest**

Create `web-client/package.json`, `tsconfig.json`, `vite.config.ts` (configured with `build.outDir = "../crates/jhdesk-host/assets"` and `emptyOutDir: true`), `public/manifest.json`, and `index.html`. Install dev dependencies (`npm install`).

- [ ] **Step 2: Write failing Vitest tests**

In `web-client/src/__tests__/pwa.test.ts`:
```ts
test("FileChunkFrame binary codec matches jhdesk-core 24-byte header layout", () => { ... });
test("VirtualTrackpad emits relative move, 1-finger left click, 2-finger right click, and 2-finger scroll", () => { ... });
test("DirectTouch inverse-maps zoomed/panned coordinates accurately into [0, 1]", () => { ... });
test("ShortcutBar sticky modifier auto-releases after next key tap and releases all on backgrounding", () => { ... });
test("Reconnect backoff caps delay and resets after successful connection", () => { ... });
```

- [ ] **Step 3: Run Vitest to verify failure**

Run: `npm --prefix web-client test -- --run`
Expected: FAIL.

- [ ] **Step 4: Implement all `web-client/src/*.ts` modules and `styles.css`**

Keep strict TypeScript types matching `crates/jhdesk-core/src/protocol.rs` verbatim (`v: 1`, exact `type` discriminants, big-endian `JHF` 24-byte binary header).

- [ ] **Step 5: Run Vitest, TypeScript check, production build, and Rust workspace verification**

Run:
```bash
npm --prefix web-client test -- --run && npm --prefix web-client run build && cargo test --workspace && cargo check --workspace --all-targets && cargo clippy --workspace --all-targets -- -D warnings
```
Expected: All Vitest tests PASS, `web-client/dist` builds cleanly, Rust workspace embeds `web-client/dist`, all Cargo tests PASS with 0 warnings.

- [ ] **Step 6: Commit**

```bash
git add web-client crates/jhdesk-host
git commit -m "feat(web-client): add mobile PWA client and embed in jhdesk-host"
```

---

## End-to-End Verification Checklist (Plan 1 Completion Gate)

Before declaring Plan 1 complete and moving to Plan 2 (`jhdesk-client`):
- [ ] `cargo test --workspace` — report exact pass / fail / ignored counts.
- [ ] `cargo check --workspace --all-targets` — 0 warnings, 0 errors.
- [ ] `cargo clippy --workspace --all-targets -- -D warnings` — 0 warnings.
- [ ] `npm --prefix web-client test -- --run && npm --prefix web-client run build` — all tests pass and production bundle succeeds.
- [ ] Verify `unsafe` only appears in the 4 pre-approved files under `crates/jhdesk-host/src/macos/` and nowhere else (`rg -n "unsafe" crates/`).
- [ ] Manual smoke test on local Apple Silicon Mac + iPhone/Android over Tailscale HTTPS: pair via 6-digit code in installed PWA, move cursor in Virtual Trackpad & Direct Touch modes, press `Cmd+Space` via sticky shortcut bar, copy/paste clipboard both ways, upload & download a file, switch monitors, lock/wake display and confirm automatic recovery.
