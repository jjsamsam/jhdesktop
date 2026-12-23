# jhdesk Plan 2: Native Desktop Client (`jhdesk-client`) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build and verify `jhdesk-client`, a native Rust desktop remote client for Windows 10/11 (`x86_64`) and macOS 14+ (`arm64`) connecting to `jhdesk-host` over Tailscale (`*.ts.net` or `100.x.y.z`/LAN IP with TLS fingerprint pinning), delivering low-latency hardware-decoded H.264/HEVC video, OS-level keyboard capture with configurable Mac↔Windows key mapping, automatic clipboard sync, drag-and-drop bidirectional file transfer, and multi-host management.

**Architecture:** Adds `crates/jhdesk-client` to the existing Cargo workspace, reusing `jhdesk-core` (protocol, `KeyMapConfig`, `StuckKeyGuard`, `ClipboardGuard`, `IncomingFileTransfer`/`OutgoingFileTransfer`) and connecting to `jhdesk-host`'s existing HTTPS/WebSocket signaling and WebRTC media+DataChannel stack unchanged. Renders decoded NV12/BGRA frames on GPU via `eframe`/`egui` + `wgpu` with an isolated `src/platform/` FFI layer for OS keyboard hooks and hardware video decoding, plus a GitHub Actions matrix CI verifying both `macos-14` (`arm64`) and `windows-latest` (`x86_64-pc-windows-msvc`).

**Tech Stack:** Rust 1.93+ (`eframe`, `egui`, `wgpu`, `tokio`, `reqwest`/`rustls`/`webpki-roots`, `tokio-tungstenite`, `webrtc`, `keyring`, `arboard`, `openh264`, `rfd`, macOS `VideoToolbox`/`CoreGraphics`, Windows `windows` crate `WH_KEYBOARD_LL` + `Media Foundation`), GitHub Actions CI.

**Spec:** `docs/superpowers/specs/2026-12-22-jhdesk-design.md`

---

## Global Constraints

- Client targets: **Windows 10 / 11 64-bit (`x86_64`)** and **macOS 14+ Apple Silicon (`arm64`)**.
- Connectivity: Supports `*.ts.net` Tailscale MagicDNS HTTPS (standard WebPKI validation) AND direct `100.x.y.z` / local LAN IP connections via **pinned lowercase SHA-256 leaf DER certificate fingerprint** (strictly rejecting mismatched certificates).
- Authentication: 1-time 6-digit pairing via `POST /api/v1/pair`, device bearer token persisted in OS credential store (**macOS Keychain** / **Windows Credential Manager** via `keyring`), one-click reconnect thereafter.
- Key mapping & OS keyboard capture:
  - Intercepts OS shortcuts (`Win`, `Alt+Tab`, `Ctrl+W`, `Ctrl+T` on Windows; `Cmd+Tab`, `Cmd+Q`, `Cmd+W` on macOS) while focused & captured.
  - Configurable escape/ungrab chord (default `Ctrl+Alt+Pause` on Windows, `Ctrl+Option+Escape` on macOS) + top hover bar ungrab button so user is never trapped.
  - Per-host `KeyMapConfig` (`WindowsHabit`: `Ctrl→Cmd, Alt→Option, Win→Ctrl`; `PhysicalPosition`: `Win→Cmd, Alt→Option, Ctrl→Ctrl`; custom modifier overrides; `한/영` toggle mapping; natural scroll toggle).
  - Emits `InputEvent::ReleaseAll` on ungrab, window focus loss, or disconnect (zero stuck keys).
- Video decoding: **H.264 default**, optional **HEVC/H.265** negotiation; hardware decode on macOS (`VideoToolbox`) and Windows (`Media Foundation`) with `openh264` software fallback for headless/CI verification; crisp HiDPI rendering (`Fit` / `1:1 Native` / `Fill`).
- Clipboard: automatic bidirectional UTF-8 sync on local copy / focus gain, **10 MiB** cap, SHA-256 loop prevention.
- File exchange: drag-and-drop onto remote window + bidirectional file browser/panel, **32 KiB** outgoing chunks (`DEFAULT_OUTGOING_CHUNK_BYTES`), **SHA-256** verification, cancel + `.part` cleanup, default receive dir `~/Downloads/jhdesk`.
- Rust coding policy (mandatory on every Rust task):
  - `cargo check --workspace --all-targets` and `cargo clippy --workspace --all-targets -- -D warnings` pass with **0 warnings** (no blanket `#[allow(...)]`).
  - **Zero `unwrap()`** (no disguised `expect()` or `panic!()`). Explicit `?` / `match` error handling.
  - **No unnecessary `clone()`**.
  - `#![forbid(unsafe_code)]` on all non-platform modules; **zero `unsafe` outside the 4 pre-approved FFI files in `crates/jhdesk-client/src/platform/` below**.
  - Run `cargo test --workspace` after every change and report exact pass/fail/ignored counts.

## Unsafe FFI Pre-Approval Registry (Required by Rust Policy Rule 6)

> **User approval of Plan 2 serves as explicit pre-approval for the 4 isolated `unsafe` FFI wrapper modules below.** Every other module in `crates/jhdesk-client` enforces `#![forbid(unsafe_code)]`.

| Module Path | OS Framework API | Why Required | Why Safe Rust Crate Is Insufficient | Safety Invariants Enforced |
|---|---|---|---|---|
| `crates/jhdesk-client/src/platform/macos_decoder.rs` | `CMVideoFormatDescriptionCreateFromH264ParameterSets`, `CMVideoFormatDescriptionCreateFromHEVCParameterSets`, `VTDecompressionSessionCreate`, `VTDecompressionSessionDecodeFrame`, `VTDecompressionSessionInvalidate`, `CMSampleBufferCreateReady`, `CVPixelBufferLockBaseAddress`, `CFRelease` | Low-latency hardware H.264/HEVC decoding on Apple Silicon Macs | No maintained zero-unsafe Rust crate wraps real-time `VTDecompressionSession` with Annex-B SPS/PPS/VPS reconfiguration | RAII `VtDecoderSession` calls `VTDecompressionSessionWaitForAsynchronousFrames` + `VTDecompressionSessionInvalidate` + `CFRelease` BEFORE freeing pinned `Arc` callback context; null-checks every CF/CM/CV pointer; bounds-checks plane sizes; wraps C callback in `catch_unwind`; uses `&raw const` for CF statics |
| `crates/jhdesk-client/src/platform/macos_hook.rs` | `CGEventTapCreate`, `CFMachPortCreateRunLoopSource`, `CFRunLoopAddSource`, `CFRunLoopRun`, `CFRunLoopStop`, `CGEventTapEnable`, `CFRelease` | Intercept `Cmd+Tab`, `Cmd+Q`, `Cmd+W` while remote session window is focused & grabbed on macOS | CoreGraphics event tap C callback registration has no safe Rust wrapper | Dedicated background run-loop thread stops `CFRunLoop` and invalidates/releases `CFMachPort` BEFORE freeing callback context pointer; callback wrapped in `catch_unwind` and checks atomic `grabbed` flag without blocking; fails cleanly with `Host/ClientError` when Accessibility permission is missing |
| `crates/jhdesk-client/src/platform/windows_hook.rs` | `SetWindowsHookExW(WH_KEYBOARD_LL)`, `CallNextHookEx`, `UnhookWindowsHookEx`, `GetForegroundWindow`, `GetMessageW`/`PostThreadMessageW(WM_QUIT)` | Intercept `Win`, `Alt+Tab`, `Ctrl+W`, `Ctrl+T`, and `Right Alt(한/영)` at OS level on Windows 10/11 x64 | Windows low-level keyboard hook requires a C-ABI `HOOKPROC` and Win32 message loop on Windows | Dedicated Win32 message-loop thread installs and removes `HHOOK` on the same thread via `WM_QUIT` + `UnhookWindowsHookEx` before thread exit; callback validates `nCode >= 0` & non-null `KBDLLHOOKSTRUCT`, never panics (`catch_unwind`), only suppresses keys when `GetForegroundWindow()` matches registered target `HWND` and atomic `grabbed == true` |
| `crates/jhdesk-client/src/platform/windows_decoder.rs` | `MFStartup`, `MFShutdown`, `CoCreateInstance` (`CLSID_CMSH264DecoderMFT` / HEVC MFT), `IMFTransform` (`ProcessInput`/`ProcessOutput`), `IMFSample`/`IMFMediaBuffer` | Hardware-accelerated H.264/HEVC decode on Windows 10/11 x64 | `windows` crate COM/Media Foundation calls are `unsafe` | RAII `MfGuard` pairs `MFStartup`/`MFShutdown` cleanly; COM interfaces held via `windows::core::Interface` smart pointers (automatic `Release`); buffer locks wrapped in RAII `Unlock` guard; all `HRESULT`s mapped to `Result<_, ClientError>`; falls back cleanly to `OpenH264Decoder` if HEVC/HW MFT is unavailable |

## Review Focus

1. **Pinned TLS certificate mismatch / MITM on direct IP (`100.x.y.z` / LAN)**: Connecting to a host whose leaf DER SHA-256 fingerprint differs from the saved fingerprint must fail closed with `ClientError::CertificateMismatch` and NEVER silently accept or overwrite the pin (`Task 2`).
2. **Keyboard hook trap / stuck modifiers on focus loss or ungrab**: Pressing the configured ungrab chord (or losing window focus via `Alt+Tab`/OS alert) must immediately deactivate capture, pass subsequent keys to the local OS, and emit `InputEvent::ReleaseAll` so zero modifiers remain stuck on either local or remote OS (`Task 4`).
3. **Malformed/corrupted H.264/HEVC RTP stream or mid-stream resolution change**: Receiving truncated/invalid Annex-B NALs or new SPS/PPS mid-session must never crash the decoder; it must request a fresh keyframe (`ControlMessage::RequestKeyframe`) and recover cleanly on the next IDR (`Task 3`).
4. **Revoked device token on reconnect**: If the host revokes this desktop client (HTTP `401` on `/api/v1/signal/ws` or `"device revoked"` WS frame), the client must stop infinite reconnect loops, clear the invalid credential from the store, and prompt re-pairing (`Task 2`, `Task 6`).
5. **ABA cancel-and-reuse of `transfer_id` in host `rtc.rs` & client drag-and-drop cancel**: Closing Plan 1's parked ABA finding (`Pending` slot identity token in `crates/jhdesk-host/src/rtc.rs`) plus verifying desktop client upload/download cancel cleans up `.part` files and never resurrects cancelled transfers (`Task 1`, `Task 5`).

---

## File Structure

```text
jhdesk/
├── .github/workflows/ci.yml                        # macOS arm64 + Windows x64 + web-client CI
├── Cargo.toml                                      # Add crates/jhdesk-client to workspace.members
└── crates/
    ├── jhdesk-host/src/rtc.rs                      # Close parked ABA Pending-slot token (Task 1)
    └── jhdesk-client/
        ├── Cargo.toml
        └── src/
            ├── lib.rs                              # ClientError & module exports
            ├── main.rs                             # Native desktop app entrypoint (eframe + wgpu)
            ├── store.rs                            # Multi-host SavedHost store + CredentialStore (keyring)
            ├── tls.rs                              # Dual WebPKI (*.ts.net) + pinned SHA-256 cert verifier
            ├── signaling.rs                        # HTTPS /api/v1/{health,pair} & WS /api/v1/signal/ws client
            ├── rtc.rs                              # webrtc-rs client session: H.264/HEVC RTP depacketizer + 3 DataChannels
            ├── video.rs                            # DecodedFrame, VideoDecoder trait, Annex-B parser, OpenH264Decoder
            ├── input.rs                            # KeyboardCaptureController, ungrab chord, OS VK <-> KeyCode, pointer mapping
            ├── clipboard.rs                        # Automatic desktop clipboard sync (arboard + ClipboardGuard)
            ├── files.rs                            # Desktop bidirectional file manager (drag-and-drop + remote browser)
            ├── renderer.rs                         # wgpu NV12/BGRA GPU texture uploader & WGSL shader + Fit/1:1/Fill math
            ├── ui.rs                               # Pure ClientUiState + egui views (host list, pairing, hover bar, keymap editor, files)
            └── platform/
                ├── mod.rs                          # Platform abstraction & safe re-exports
                ├── macos_decoder.rs                # Pre-approved unsafe VideoToolbox VTDecompressionSession
                ├── macos_hook.rs                   # Pre-approved unsafe CGEventTap keyboard hook
                ├── windows_decoder.rs              # Pre-approved unsafe Media Foundation H.264/HEVC decoder
                └── windows_hook.rs                 # Pre-approved unsafe WH_KEYBOARD_LL keyboard hook
```

---

## Tasks

### Task 1: Client Crate Bootstrap, Multi-Host Store, Keychain Credentials & Host ABA Fix (`jhdesk-client::store`, `jhdesk-host::rtc`)

**Files:**
- Modify: `Cargo.toml` (add `"crates/jhdesk-client"` to `workspace.members`)
- Modify: `crates/jhdesk-host/src/rtc.rs` (add per-attempt `u64` / `Arc::ptr_eq` token to `IncomingTransferSlot::Pending` and `OutgoingTransferSlot::Pending`)
- Create: `crates/jhdesk-client/Cargo.toml`
- Create: `crates/jhdesk-client/src/lib.rs`
- Create: `crates/jhdesk-client/src/store.rs`
- Test: `crates/jhdesk-client/tests/store_tests.rs`

**Interfaces:**
- Consumes: `KeyMapConfig`, `FitMode`, `KeyCode`, `CoreError` from `jhdesk-core`.
- Produces:
  - `enum ClientError` (`Config`, `Credential`, `Tls`, `CertificateMismatch { expected: String, actual: String }`, `AuthRevoked`, `Signaling`, `WebRtc`, `Decoder`, `Input`, `Clipboard`, `FileTransfer`, `Io`)
  - `struct UngrabChord { pub modifiers: Vec<KeyCode>, pub key: KeyCode }` (OS-aware default: `Ctrl+Alt+Pause` on Windows, `Ctrl+Alt+Escape` on macOS)
  - `struct SavedHost { pub host_id: String, pub name: String, pub address: String, pub port: u16, pub tls_fingerprint_sha256: Option<String>, pub keymap: KeyMapConfig, pub natural_scroll: bool, pub fit_mode: FitMode, pub ungrab_chord: UngrabChord, pub receive_dir: Option<PathBuf> }`
  - `struct HostStore` (`load_or_default(path)`, `list()`, `get(host_id)`, `upsert(host)`, `remove(host_id)`, atomic `0o600` JSON save)
  - `trait CredentialStore: Send + Sync` (`get_token(host_id)`, `set_token(host_id, token)`, `delete_token(host_id)`) + `KeyringCredentialStore` (`keyring` crate) + `MemoryCredentialStore`

- [ ] **Step 1: Write failing tests (including Review Focus #5 ABA test in `rtc.rs` and `store_tests.rs`)**

In `crates/jhdesk-host/src/rtc.rs` (unit test) and `crates/jhdesk-client/tests/store_tests.rs`:
- `pending_slot_aba_cancel_and_reuse_does_not_corrupt_replacement_transfer`
- `host_store_persists_multiple_hosts_keymap_and_pin_atomically`
- `memory_credential_store_saves_reads_and_deletes_tokens_by_host_id`

- [ ] **Step 2: Run tests to verify RED**

Run: `cargo test -p jhdesk-client --test store_tests`
Expected: FAIL.

- [ ] **Step 3: Implement `store.rs`, `lib.rs` (`#![forbid(unsafe_code)]`), and per-attempt `Pending` token check in `crates/jhdesk-host/src/rtc.rs`**

- [ ] **Step 4: Run workspace checks, clippy, and tests**

Run: `cargo check --workspace --all-targets && cargo clippy --workspace --all-targets -- -D warnings && cargo test -p jhdesk-client --test store_tests && cargo test -p jhdesk-host --lib`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add Cargo.toml Cargo.lock crates/jhdesk-host/src/rtc.rs crates/jhdesk-client
git commit -m "feat(client): bootstrap jhdesk-client store/keyring and close host ABA pending-slot race"
```

---

### Task 2: TLS Fingerprint Pinning, Pairing/Signaling Client & WebRTC Session (`jhdesk-client::{tls,signaling,rtc}`)

**Files:**
- Create: `crates/jhdesk-client/src/tls.rs` (`#![forbid(unsafe_code)]`)
- Create: `crates/jhdesk-client/src/signaling.rs` (`#![forbid(unsafe_code)]`)
- Create: `crates/jhdesk-client/src/rtc.rs` (`#![forbid(unsafe_code)]`)
- Modify: `crates/jhdesk-client/src/lib.rs`
- Test: `crates/jhdesk-client/tests/tls_and_rtc_tests.rs`

**Interfaces:**
- Consumes: `ClientError`, `SavedHost` (Task 1); `ControlMessage`, `InputEvent`, `FileChunkFrame`, `encode_control`, `decode_control` (`jhdesk-core`).
- Produces:
  - `build_rustls_client_config(pinned_fingerprint_sha256: Option<&str>) -> Result<Arc<rustls::ClientConfig>, ClientError>` (standard WebPKI via `webpki-roots` when `None`; strict lowercase SHA-256 leaf DER fingerprint pinning via custom `ServerCertVerifier` when `Some`, returning `CertificateMismatch` on mismatch; helper `probe_server_fingerprint(address, port)` for first-time LAN trust confirmation)
  - `struct PairResult { pub device_id: String, pub token: String, pub host_name: String }`
  - `pair_with_host(address, port, tls_pin, code, device_name, platform) -> Result<PairResult, ClientError>`
  - `fetch_host_health(address, port, tls_pin) -> Result<HostHealthInfo, ClientError>`
  - `enum VideoCodec { H264, Hevc }` and `struct EncodedVideoPacket { pub codec: VideoCodec, pub pts_us: i64, pub annex_b: Vec<u8> }`
  - `enum ClientConnectionEvent` (`Connected`, `Disconnected { reason }`, `AuthRevoked`, `VideoFrame(EncodedVideoPacket)`, `Control(ControlMessage)`, `FileChunk(FileChunkFrame)`)
  - `struct DesktopRtcClient` (`connect(host, token, preferred_codec, event_tx)`, `send_input(&InputEvent)`, `send_control(&ControlMessage)`, `send_file_chunk(&FileChunkFrame)`, `request_keyframe()`, `disconnect()`)
  - RTP H.264 (RFC 6184 STAP-A/FU-A/single NAL) and HEVC (RFC 7798 AP/FU/single NAL) depacketizer assembling complete Annex-B access units for Task 3 decoders, plus capped exponential backoff helper (`ReconnectPolicy`, halts immediately on `AuthRevoked`).

- [ ] **Step 1: Write failing tests (including Review Focus #1 and #4)**

In `crates/jhdesk-client/tests/tls_and_rtc_tests.rs`:
- `tls_pin_verifier_accepts_matching_self_signed_cert_and_rejects_mismatch`
- `pair_and_connect_end_to_end_against_real_jhdesk_host_and_halts_on_revoked_token` (spins up real `jhdesk-host` HTTPS + `RtcSessionManager`, pairs via 6-digit code, connects `DesktopRtcClient`, receives `Hello` + `DisplayList`, sends `InputEvent`, verifies revoke -> `AuthRevoked`!)
- `h264_and_hevc_rtp_depacketizer_reassembles_fragmented_nals_into_annex_b`

- [ ] **Step 2: Run tests to verify RED**

Run: `cargo test -p jhdesk-client --test tls_and_rtc_tests`
Expected: FAIL.

- [ ] **Step 3: Implement `tls.rs`, `signaling.rs`, and `rtc.rs`**

Ensure `rustls::crypto::aws_lc_rs::default_provider()` matches `jhdesk-host`. Support `Authorization: Bearer <token>` on `/api/v1/signal/ws`.

- [ ] **Step 4: Run verification**

Run: `cargo check --workspace --all-targets && cargo clippy --workspace --all-targets -- -D warnings && cargo test -p jhdesk-client --test tls_and_rtc_tests`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/jhdesk-client Cargo.lock
git commit -m "feat(client): add pinned TLS verifier, HTTPS pairing, and WebRTC client session"
```

---

### Task 3: Hardware & Software Video Decode Pipeline (`jhdesk-client::video`, `platform/{macos_decoder,windows_decoder}`)

**Files:**
- Create: `crates/jhdesk-client/src/video.rs` (`#![forbid(unsafe_code)]`)
- Create: `crates/jhdesk-client/src/platform/mod.rs`
- Create: `crates/jhdesk-client/src/platform/macos_decoder.rs` *(pre-approved unsafe FFI, `#[cfg(target_os = "macos")]`)*
- Create: `crates/jhdesk-client/src/platform/windows_decoder.rs` *(pre-approved unsafe FFI, `#[cfg(target_os = "windows")]`)*
- Modify: `crates/jhdesk-client/src/lib.rs`
- Test: `crates/jhdesk-client/tests/video_decode_tests.rs`

**Interfaces:**
- Consumes: `EncodedVideoPacket` (Task 2), `ClientError` (Task 1).
- Produces:
  - `enum PixelFormat { Bgra8, Nv12 }`
  - `struct DecodedFrame { pub width: u32, pub height: u32, pub pts_us: i64, pub format: PixelFormat, pub data: Vec<u8>, pub y_stride: u32, pub uv_stride: u32 }`
  - `trait VideoDecoder: Send` (`decode_annex_b(&mut self, codec: VideoCodec, pts_us: i64, annex_b: &[u8]) -> Result<Vec<DecodedFrame>, ClientError>`, `reset(&mut self)`)
  - `split_annex_b_nals(bytes: &[u8]) -> Vec<&[u8]>` (pure safe parser extracting SPS/PPS/VPS/IDR/delta NAL units)
  - `struct OpenH264Decoder` (safe fallback decoder for H.264)
  - `create_platform_decoder() -> Box<dyn VideoDecoder>` (Apple Silicon `VideoToolboxDecoder` on macOS, `MediaFoundationDecoder` with `OpenH264Decoder` fallback on Windows)

- [ ] **Step 1: Write failing tests (including Review Focus #3 and live Apple Silicon encode→decode roundtrip)**

In `crates/jhdesk-client/tests/video_decode_tests.rs`:
- `split_annex_b_nals_parses_3byte_and_4byte_start_codes`
- `corrupted_or_truncated_nals_return_error_without_panicking_and_recover_on_next_idr`
- `#[cfg(target_os = "macos")] videotoolbox_host_encode_roundtrips_through_client_videotoolbox_and_openh264_decoders` (encodes synthetic 320×240 BGRA gradient with `jhdesk-host` VideoToolbox encoder, decodes with both `VideoToolboxDecoder` and `OpenH264Decoder`, verifies dimensions `320x240` and non-zero pixel output across lifecycle drop/recreate cycles)

- [ ] **Step 2: Run tests to verify RED**

Run: `cargo test -p jhdesk-client --test video_decode_tests`
Expected: FAIL.

- [ ] **Step 3: Implement `video.rs` and `platform/{mod,macos_decoder,windows_decoder}.rs`**

Every `unsafe` block in `macos_decoder.rs` and `windows_decoder.rs` must carry a `// SAFETY:` comment citing the exact Pre-Approval Registry invariant.

- [ ] **Step 4: Run verification**

Run: `cargo check --workspace --all-targets && cargo clippy --workspace --all-targets -- -D warnings && cargo test -p jhdesk-client --test video_decode_tests`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/jhdesk-client Cargo.lock
git commit -m "feat(client): add H.264/HEVC video decoder pipeline with VideoToolbox, Media Foundation, and OpenH264"
```

---

### Task 4: OS Keyboard Interception, Key Mapping & Ungrab Escape (`jhdesk-client::input`, `platform/{macos_hook,windows_hook}`)

**Files:**
- Create: `crates/jhdesk-client/src/input.rs` (`#![forbid(unsafe_code)]`)
- Create: `crates/jhdesk-client/src/platform/macos_hook.rs` *(pre-approved unsafe FFI, `#[cfg(target_os = "macos")]`)*
- Create: `crates/jhdesk-client/src/platform/windows_hook.rs` *(pre-approved unsafe FFI, `#[cfg(target_os = "windows")]`)*
- Modify: `crates/jhdesk-client/src/platform/mod.rs`
- Modify: `crates/jhdesk-client/src/lib.rs`
- Test: `crates/jhdesk-client/tests/input_capture_tests.rs`

**Interfaces:**
- Consumes: `KeyCode`, `MouseButton`, `InputEvent`, `KeyMapConfig`, `MappedAction`, `StuckKeyGuard` (`jhdesk-core`); `UngrabChord`, `FitMode` (Task 1).
- Produces:
  - `windows_vk_to_key_code(vk: u32, extended: bool) -> Option<KeyCode>` (pure cross-platform table covering letters, digits, F1–F12, arrows, `VK_LCONTROL/RCONTROL`, `VK_LMENU/RMENU`, `VK_LWIN/RWIN`, `VK_LSHIFT/RSHIFT`, `VK_HANGUL`/`VK_KANA`, `VK_PAUSE`, `VK_CAPITAL`, etc.)
  - `macos_vk_to_key_code(vk: u16) -> Option<KeyCode>`
  - `enum HookDecision { ConsumeAndForward(Vec<InputEvent>), PassToLocalOs, UngrabAndReleaseAll }`
  - `struct KeyboardCaptureController` (`new(keymap, ungrab_chord)`, `set_grabbed(bool)`, `set_focused(bool)`, `is_active()`, `on_local_key(code, pressed) -> HookDecision`, `on_focus_lost() -> Vec<InputEvent>`, `update_keymap(keymap)`)
  - `project_window_pointer_to_normalized(cursor_x, cursor_y, viewport_rect, video_size, fit_mode) -> Option<(f32, f32)>`
  - `trait PlatformKeyboardHook: Send` (`set_active(bool)`, `set_target_window_handle(usize)`) + macOS `CGEventTapHook` + Windows `WindowsKeyboardHook`

- [ ] **Step 1: Write failing tests (including Review Focus #2)**

In `crates/jhdesk-client/tests/input_capture_tests.rs`:
- `windows_habit_mode_intercepts_ctrl_c_alt_tab_and_win_key_when_grabbed`
- `ungrab_chord_releases_capture_and_emits_release_all_with_zero_stuck_keys`
- `focus_loss_deactivates_grab_and_emits_release_all`
- `korean_toggle_auto_repeat_press_does_not_spam_ctrl_space`
- `windows_vk_and_macos_vk_tables_map_all_modifiers_and_hangul`
- `project_window_pointer_maps_fit_actual_and_fill_correctly`

- [ ] **Step 2: Run tests to verify RED**

Run: `cargo test -p jhdesk-client --test input_capture_tests`
Expected: FAIL.

- [ ] **Step 3: Implement `input.rs` and `platform/{macos_hook,windows_hook}.rs`**

Ensure `windows_hook.rs` and `macos_hook.rs` strictly follow Pre-Approval Registry invariants and keep all VK mapping & ungrab logic in `#![forbid(unsafe_code)]` `input.rs` so it is 100% tested on macOS even for Windows VK codes!

- [ ] **Step 4: Run verification**

Run: `cargo check --workspace --all-targets && cargo clippy --workspace --all-targets -- -D warnings && cargo test -p jhdesk-client --test input_capture_tests`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/jhdesk-client Cargo.lock
git commit -m "feat(client): add OS keyboard interception, Mac-Windows key mapping, and ungrab escape"
```

---

### Task 5: Desktop Auto Clipboard Sync & Bidirectional File Transfer Manager (`jhdesk-client::{clipboard,files}`)

**Files:**
- Create: `crates/jhdesk-client/src/clipboard.rs` (`#![forbid(unsafe_code)]`)
- Create: `crates/jhdesk-client/src/files.rs` (`#![forbid(unsafe_code)]`)
- Modify: `crates/jhdesk-client/src/lib.rs`
- Test: `crates/jhdesk-client/tests/clipboard_and_files_tests.rs`

**Interfaces:**
- Consumes: `ClipboardGuard`, `ClipboardMessage`, `IncomingFileTransfer`, `OutgoingFileTransfer`, `FileControlMessage`, `FileChunkFrame`, `DirEntryInfo` (`jhdesk-core`); `DesktopRtcClient` (Task 2).
- Produces:
  - `trait DesktopClipboardBackend: Send` (`get_text`, `set_text`) + `ArboardBackend`
  - `struct DesktopClipboardSync<B: DesktopClipboardBackend>` (`poll_local()`, `apply_remote(&ClipboardMessage)`)
  - `struct TransferProgress { pub transfer_id: u64, pub filename: String, pub direction: TransferDirection, pub bytes_done: u64, pub total_bytes: u64, pub state: TransferState }`
  - `struct DesktopFileManager` (`request_dir(path)`, `enqueue_upload(local_path)`, `request_download(remote_path)`, `cancel(transfer_id)`, `handle_file_control(msg)`, `handle_file_chunk(frame)`, `on_disconnect()`, `progress_snapshot() -> Vec<TransferProgress>`)

- [ ] **Step 1: Write failing tests (including Review Focus #5)**

In `crates/jhdesk-client/tests/clipboard_and_files_tests.rs`:
- `desktop_clipboard_sync_prevents_remote_echo_and_enforces_10mib_cap`
- `desktop_file_manager_uploads_32kib_chunks_downloads_with_sha256_and_cleans_part_on_cancel`
- `end_to_end_client_and_host_clipboard_and_bidirectional_file_transfer` (real loopback against `jhdesk-host`!)

- [ ] **Step 2: Run tests to verify RED**

Run: `cargo test -p jhdesk-client --test clipboard_and_files_tests`
Expected: FAIL.

- [ ] **Step 3: Implement `clipboard.rs` and `files.rs`**

Use `tokio::task::spawn_blocking` for file I/O and monotonic `u64` `transfer_id`s; cancel cleans up `.part` files and ignores late `DownloadStart`/`FileChunkFrame` for cancelled IDs.

- [ ] **Step 4: Run verification**

Run: `cargo check --workspace --all-targets && cargo clippy --workspace --all-targets -- -D warnings && cargo test -p jhdesk-client --test clipboard_and_files_tests`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/jhdesk-client
git commit -m "feat(client): add desktop clipboard sync and bidirectional drag-and-drop file manager"
```

---

### Task 6: GPU Video Renderer (`wgpu`), Native Desktop UI (`eframe`/`egui`) & Executable (`jhdesk-client::{renderer,ui,main}`)

**Files:**
- Create: `crates/jhdesk-client/src/renderer.rs` (`#![forbid(unsafe_code)]`)
- Create: `crates/jhdesk-client/src/ui.rs` (`#![forbid(unsafe_code)]`)
- Create: `crates/jhdesk-client/src/main.rs` (`#![forbid(unsafe_code)]`)
- Modify: `crates/jhdesk-client/src/lib.rs`
- Test: `crates/jhdesk-client/tests/ui_state_tests.rs`

**Interfaces:**
- Consumes: `HostStore`, `CredentialStore`, `SavedHost` (Task 1); `DesktopRtcClient`, `pair_with_host`, `probe_server_fingerprint` (Task 2); `DecodedFrame`, `create_platform_decoder` (Task 3); `KeyboardCaptureController`, `PlatformKeyboardHook`, `project_window_pointer_to_normalized` (Task 4); `DesktopClipboardSync`, `DesktopFileManager` (Task 5).
- Produces:
  - `VideoTextureRenderer`: uploads `DecodedFrame` (`Bgra8` or `Nv12` via WGSL BT.709 YUV→RGB shader) into `wgpu::Texture` registered with `egui_wgpu::Renderer` (zero CPU color conversion!).
  - `ClientUiState` + pure action reducer (`UiAction` -> `UiEffect`):
    - Host manager screen: list saved hosts, add/edit host (`*.ts.net` or IP + TLS fingerprint trust confirmation dialog), 6-digit pairing modal, 1-click connect, delete host.
    - Active remote session view: full-canvas GPU video, auto-hide top hover toolbar (status + RTT/FPS badge, monitor selector, `Fit`/`1:1`/`Fill` toggle, keyboard capture toggle + ungrab hint, key-mapping settings drawer for `WindowsHabit`/`PhysicalPosition`/custom modifier overrides/`한/영`/natural scroll, file transfer drawer with remote directory browser & OS file drag-and-drop overlay, disconnect button).
  - `jhdesk-client` desktop binary (`main.rs`) supporting normal GUI mode and `--version`/`--check-config` CLI smoke flags.

- [ ] **Step 1: Write failing tests**

In `crates/jhdesk-client/tests/ui_state_tests.rs`:
- `ui_state_manages_host_list_pairing_key_mapping_presets_and_monitor_switching`
- `ui_state_handles_auth_revoked_by_clearing_token_and_opening_repair_prompt`
- `ui_state_enqueues_dropped_file_paths_only_when_session_connected`

- [ ] **Step 2: Run tests to verify RED**

Run: `cargo test -p jhdesk-client --test ui_state_tests`
Expected: FAIL.

- [ ] **Step 3: Implement `renderer.rs`, `ui.rs`, and `main.rs`**

Keep all of `renderer.rs`, `ui.rs`, and `main.rs` `#![forbid(unsafe_code)]` with zero `unwrap()`/`expect()`/`panic!()`.

- [ ] **Step 4: Run full workspace verification**

Run: `cargo check --workspace --all-targets && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace`
Expected: All tests PASS, 0 errors, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/jhdesk-client Cargo.lock
git commit -m "feat(client): add wgpu video renderer, egui desktop UI, and jhdesk-client binary"
```

---

### Task 7: Cross-Platform CI (macOS Apple Silicon + Windows x64 + Web PWA)

**Files:**
- Create: `.github/workflows/ci.yml`

**Interfaces:**
- Consumes: Entire monorepo (`jhdesk-core`, `jhdesk-host`, `jhdesk-client`, `web-client`).
- Produces: GitHub Actions workflow verifying:
  - `web-client` job (`ubuntu-latest`): `npm ci`, `npm run typecheck`, `npm test -- --run`, `npm run build`
  - `macos-arm64` job (`macos-14`): builds `web-client`, runs `cargo check --workspace --all-targets`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`
  - `windows-x64` job (`windows-latest`): runs `cargo check -p jhdesk-core -p jhdesk-client --all-targets`, `cargo clippy -p jhdesk-core -p jhdesk-client --all-targets -- -D warnings`, `cargo test -p jhdesk-core -p jhdesk-client`

- [ ] **Step 1: Create `.github/workflows/ci.yml`**

Ensure the Windows job explicitly compiles and tests `jhdesk-client` (including `windows_hook.rs` and `windows_decoder.rs`!) without requiring macOS-only `jhdesk-host` frameworks, while the macOS job compiles and tests the entire workspace (`jhdesk-core`, `jhdesk-host`, `jhdesk-client`).

- [ ] **Step 2: Validate YAML syntax & run local workspace completion checks**

Run:
```bash
python3 -c "import yaml; yaml.safe_load(open('.github/workflows/ci.yml'))" && cargo check --workspace --all-targets && cargo clippy --workspace --all-targets -- -D warnings && npm --prefix web-client run typecheck && npm --prefix web-client test -- --run && cargo test --workspace
```
Expected: Valid YAML, 0 warnings, all Rust & web tests PASS.

- [ ] **Step 3: Commit**

```bash
git add .github/workflows/ci.yml
git commit -m "ci: add macOS arm64, Windows x64, and web-client GitHub Actions workflow"
```

---

## End-to-End Verification Checklist (Plan 2 Completion Gate)

- [ ] `cargo check --workspace --all-targets` — 0 warnings, 0 errors.
- [ ] `cargo clippy --workspace --all-targets -- -D warnings` — 0 warnings.
- [ ] `cargo test --workspace` — report exact pass / fail / ignored counts (including real Rust `jhdesk-client` ↔ `jhdesk-host` WebRTC loopback, VideoToolbox encode→decode roundtrip, clipboard, and bidirectional file transfer tests).
- [ ] `npm --prefix web-client run typecheck && npm --prefix web-client test -- --run && npm --prefix web-client run build` — all pass cleanly.
- [ ] Verify `unsafe` appears ONLY in the 4 pre-approved `jhdesk-host/src/macos/` files and 4 pre-approved `jhdesk-client/src/platform/` files (`grep -rn "unsafe" crates/`).
- [ ] Manual smoke tests after pushing to GitHub: check GitHub Actions `windows-x64` + `macos-arm64` jobs pass green, test `jhdesk-client` on macOS Apple Silicon and Windows x64 against `jhdesk-host` over Tailscale (`Win`/`Alt+Tab`/`Ctrl+C/V` key mapping, `한/영` toggle, ungrab chord, drag-and-drop file exchange, monitor switching).
