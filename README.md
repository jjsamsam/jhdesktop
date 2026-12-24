# jhdesk

**English** | [한국어](README.ko.md)

A personal, Rust-first remote desktop system for fast and reliable remote access to your own macOS machine from iPhone (iOS), Android, Windows PC, or another Mac over **Tailscale**.

## Features

- **macOS Host (`jhdesk-host`)**: Hardware-accelerated capture and encoding on Apple Silicon (macOS 14+, `ScreenCaptureKit` + `VideoToolbox` H.264/HEVC), `CGEvent` input injection, bidirectional clipboard sync, bidirectional file exchange, multi-monitor switching, adaptive bitrate/FPS tuning, idle sleep prevention & display wake, and a native menu-bar tray UI.
- **Native Desktop Client (`jhdesk-client`)**: Rust native app for Windows 10/11 (x64) and macOS (Apple Silicon) powered by `eframe`/`egui` + `wgpu` GPU rendering, `VideoToolbox` / `Media Foundation` / `OpenH264` decoding, OS-level keyboard interception (`WH_KEYBOARD_LL` / `CGEventTap`), configurable Mac↔Windows modifier & Korean/English (`한/영`) key mapping, multi-host management, OS credential storage (Keychain / Windows Credential Manager), drag-and-drop file transfer, and automatic clipboard sync.
- **Mobile Web Client (`web-client`, PWA)**: HTTPS Progressive Web App served directly by `jhdesk-host`—works on iOS Safari and Android Chrome with no App Store or paid Apple Developer account required. Includes Virtual Trackpad mode, Direct Touch + pinch-zoom mode, a collapsible shortcut bar with sticky modifiers, explicit clipboard paste/pull actions, and remote file browsing/upload/download.
- **Security**: App-layer TLS/DTLS encryption on top of Tailscale WireGuard, one-time 6-digit pairing codes (5-minute TTL, 5-attempt lockout), per-device revocable bearer tokens, and constant-time SHA-256 TLS certificate fingerprint pinning for direct IP / LAN connections.

---

## Prerequisites

### 1. Common Tools
- **Rust** (`cargo`, `rustc` 1.93+)
- **Node.js & npm** (only needed if modifying `web-client`; pre-built PWA assets are already embedded in `crates/jhdesk-host/assets/`)
- **Tailscale** installed and signed into the same tailnet on both the host Mac and client devices

### 2. Tailscale HTTPS Setup (Required for Mobile PWA)
iOS Safari and Android Chrome require a valid HTTPS Secure Context for WebRTC, Clipboard API, and Home Screen PWA installation.
1. Open the [Tailscale Admin Console](https://login.tailscale.com/admin/dns) → **DNS**.
2. Enable **MagicDNS**.
3. Enable **HTTPS Certificates**.
4. When `tailscale status` is connected on your Mac, `jhdesk-host` automatically runs `tailscale cert` to provision and renew TLS certificates for `*.ts.net`.

### 3. macOS Permissions (Host Mac)
On first launch of `jhdesk-host`, grant the following permissions under **System Settings → Privacy & Security**:
- **Screen Recording**: Required for remote screen capture
- **Accessibility**: Required for remote mouse and keyboard input injection

> **Note (v1 scope):** `jhdesk-host` runs in a logged-in user session with a physical monitor connected. Pre-login / FileVault remote unlock, remote audio streaming, and physical screen blanking (privacy mode) are planned for a later phase.

---

## Building

### Build Mobile PWA (when editing `web-client`)
```bash
npm --prefix web-client install
npm --prefix web-client run build
```
Build output is written directly to `crates/jhdesk-host/assets/` and embedded into the `jhdesk-host` binary.

### Build Host + Client on macOS (Apple Silicon)
```bash
cargo build --release --workspace
```
- Host binary: `target/release/jhdesk-host`
- Client binary: `target/release/jhdesk-client`

### Build Desktop Client on Windows (x64)
```powershell
cargo build --release -p jhdesk-client
```
- Client binary: `target\release\jhdesk-client.exe`

---

## Usage

### 1. Run the macOS Host (`jhdesk-host`)
```bash
cargo run --release -p jhdesk-host
```
A `jhdesk` icon appears in the macOS menu bar.
- Default HTTPS port: `8443` (`https://<your-mac>.<tailnet>.ts.net:8443`)
- Open the menu bar icon and select **Generate Pairing Code (6-digit + QR)** to issue a 5-minute pairing challenge.
- From the menu bar you can also revoke paired devices, toggle **Prevent Idle System Sleep on AC**, toggle **Launch at Login**, and inspect macOS permission status.

**Host CLI options:**
```bash
jhdesk-host \
  --port 8443 \
  --bind 0.0.0.0 \
  --data-dir ~/Library/Application\ Support/jhdesk \
  --browse-root ~
```
- `--headless-test`: Run the HTTPS/WebRTC server without the macOS menu bar GUI using synthetic capture/input (useful for automated or headless testing).

---

### 2. Connect with the Native Desktop Client (`jhdesk-client`)
```bash
cargo run --release -p jhdesk-client
```

1. **Add a Host**:
   - Enter your Mac's Tailscale domain (`<your-mac>.<tailnet>.ts.net`, port `8443`) or a direct IP (`100.x.y.z` / local LAN IP).
   - For direct IP connections using a self-signed certificate, verify and pin the host's SHA-256 certificate fingerprint once.
2. **One-Time Pairing**:
   - Enter the **6-digit pairing code** shown in the host's menu bar.
   - Once paired, the device token is stored in your OS credential store (macOS Keychain / Windows Credential Manager) for one-click reconnection.
3. **OS Keyboard Capture & Mac↔Windows Key Mapping**:
   - Open **Key Mapping** from the auto-hide top hover toolbar to pick a preset or customize individual modifiers:
     - **Windows Habit Mode (`WindowsHabit`)**: `Ctrl → Cmd`, `Alt → Option`, `Win → Ctrl`
     - **Physical Position Mode (`PhysicalPosition`)**: `Win → Cmd`, `Alt → Option`, `Ctrl → Ctrl`
     - **Korean/English (`한/영`) Toggle**: Map Windows `Right Alt (Hangul)` to macOS `Ctrl+Space`, `CapsLock`, or `DirectHangul`.
   - **Ungrab Escape Chord (return keyboard focus to local OS)**:
     - Windows default: `Ctrl + Alt + Pause`
     - macOS default: `Ctrl + Option + Escape`
     - You can also toggle capture from the top hover toolbar; ungrabbing, window focus loss, or disconnecting automatically releases all held keys and buttons.
   - *(On macOS clients, intercepting system shortcuts like `Cmd+Tab`/`Cmd+Q` also requires granting **Accessibility** permission to `jhdesk-client`. Without it, regular typing still works via safe fallback forwarding.)*
4. **Clipboard & File Exchange**:
   - UTF-8 text clipboard (up to 10 MiB) syncs automatically in both directions with echo-loop prevention.
   - **Drag and drop** local files onto the remote canvas to upload them, or open the **Files** drawer in the top toolbar to browse and download files from the remote Mac.
   - Default download directory: `~/Downloads/jhdesk`

**Client CLI inspection flags:**
```bash
jhdesk-client --version
jhdesk-client --check-config
```

---

### 3. Connect from iPhone / Android (Mobile PWA)
1. Enable Tailscale on your phone and open your host's Tailscale HTTPS URL in Safari (iOS) or Chrome (Android):
   ```text
   https://<your-mac>.<tailnet>.ts.net:8443
   ```
   *(Or scan the QR code displayed in the host menu bar.)*
2. **Add to Home Screen**:
   - **iOS Safari**: Tap the Share button → **Add to Home Screen** → **Add**
   - **Android Chrome**: Tap the menu (`⋮`) → **Add to Home screen / Install app**
3. **Complete Pairing Inside the Installed PWA**:
   - On iOS, Home Screen PWA storage is isolated from Safari. Launch the installed **Home Screen icon** and enter the host's 6-digit pairing code once there; future launches connect in a single tap.
4. **Mobile Controls**:
   - **Virtual Trackpad Mode (default)**: 1-finger drag moves cursor, 1-finger tap left-clicks, 2-finger tap right-clicks, 2-finger drag scrolls, double-tap-and-hold drags.
   - **Direct Touch Mode**: Tap directly clicks at coordinates + 2-finger pinch-zoom and pan.
   - **Collapsible Shortcut Bar**: Sticky `Cmd`/`Option`/`Ctrl`/`Shift` toggles, `Esc`, `Tab`, arrows, `한/영`, OS keyboard toggle, **Paste to Remote / Pull Remote Clipboard** buttons, file upload/download drawer, monitor switcher, and display fit (`Fit` / `1:1` / `Fill`).

---

## Data & Config Locations

- **Host (macOS)**:
  - Config, paired devices, and TLS certs: `~/Library/Application Support/jhdesk/` (`config.json`, `devices.json`, `certs/`)
  - Default receive folder: `~/Downloads/jhdesk/`
- **Client (macOS / Windows)**:
  - Saved hosts and key-mapping profiles: run `jhdesk-client --check-config` to print the exact store path
  - Device tokens: OS credential store (macOS Keychain / Windows Credential Manager, service `jhdesk-client`)
  - Default receive folder: `~/Downloads/jhdesk/`

---

## Repository Layout

```text
jhdesk/
├── crates/
│   ├── jhdesk-core/     # Shared protocol, pairing/auth, key mapping, stuck-key guard, clipboard, file transfer (#![forbid(unsafe_code)])
│   ├── jhdesk-host/     # macOS host daemon, Tailscale HTTPS/WebRTC server, menu-bar UI, embedded PWA assets
│   └── jhdesk-client/   # Windows x64 / macOS arm64 native desktop client (egui + wgpu)
├── web-client/          # TypeScript + Vite mobile PWA source
├── docs/superpowers/    # Design spec (specs/) and implementation plans (plans/)
└── .github/workflows/   # macOS arm64, Windows x64, and web-client CI
```

---

## Testing & Verification

```bash
# Rust check & clippy (zero warnings enforced)
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings

# Full Rust workspace test suite
cargo test --workspace

# Mobile PWA typecheck & unit tests
npm --prefix web-client run typecheck
npm --prefix web-client test -- --run
```
