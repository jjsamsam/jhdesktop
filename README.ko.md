# jhdesk

[English](README.md) | **한국어**

개인용 맥(macOS)에 아이폰(iOS), 안드로이드(Android), Windows PC, 또는 다른 Mac에서 **Tailscale** 사설망을 통해 빠르고 안정적으로 원격 접속하기 위한 Rust 기반 원격 데스크톱 프로젝트입니다.

## 주요 기능

- **macOS 호스트 (`jhdesk-host`)**: Apple Silicon(macOS 14+) 하드웨어 가속 캡처/인코딩(`ScreenCaptureKit` + `VideoToolbox` H.264/HEVC), `CGEvent` 입력 주입, 양방향 클립보드 연동, 양방향 파일 교환, 멀티 모니터 전환, 네트워크 적응형 화질·프레임 조절, 절전 방지 및 디스플레이 깨우기, 메뉴바(트레이) 페어링 UI
- **네이티브 데스크톱 클라이언트 (`jhdesk-client`)**: Windows 10/11(x64) · macOS(Apple Silicon)용 Rust 네이티브 앱 (`eframe`/`egui` + `wgpu` GPU 렌더링, `VideoToolbox` / `Media Foundation` / `OpenH264` 디코딩, `WH_KEYBOARD_LL` / `CGEventTap` OS 키보드 가로채기, Mac↔Windows 키 매핑 프리셋·개별 재매핑·한/영 전환 매핑, 다중 호스트 관리, Keychain/Credential Manager 자격 증명 저장, 드래그앤드롭 파일 전송, 자동 클립보드 연동)
- **모바일 웹 클라이언트 (`web-client`, PWA)**: 별도 앱 설치나 유료 Apple 개발자 계정 없이 `jhdesk-host`가 직접 서빙하는 HTTPS PWA (가상 트랙패드 모드 / 직접 터치 + 핀치 줌, 접이식 단축키 바 + 토글 수식키, 클립보드 버튼, 원격 파일 탐색·업로드/다운로드)
- **보안**: Tailscale WireGuard 터널 위에서 앱 계층 TLS/DTLS 암호화, 6자리 일회용 페어링 코드(5분 만료·5회 실패 잠금), 기기별 해지 가능한 토큰 인증, LAN/IP 직접 접속 시 SHA-256 인증서 지문 고정

---

## 사전 준비 사항

### 1. 공통 (개발/빌드 도구)
- **Rust** (`cargo`, `rustc` 1.93+)
- **Node.js & npm** (모바일 PWA `web-client` 빌드 시 필요 — 이미 빌드된 에셋이 `crates/jhdesk-host/assets/`에 포함되어 있어 수정하지 않으면 생략 가능)
- **Tailscale** (접속받는 맥과 접속하는 모든 기기에 설치 및 동일 tailnet 로그인)

### 2. Tailscale HTTPS 설정 (모바일 PWA 접속에 필수)
iOS Safari 및 Android Chrome에서 WebRTC·클립보드·PWA 홈 화면 설치가 동작하려면 유효한 HTTPS가 필요합니다.
1. [Tailscale Admin Console](https://login.tailscale.com/admin/dns) → **DNS** 메뉴로 이동합니다.
2. **MagicDNS**를 활성화합니다.
3. **HTTPS Certificates**를 활성화합니다.
4. 맥에서 `tailscale status`가 정상 연결된 상태이면, `jhdesk-host`가 자동으로 `tailscale cert`를 호출해 `*.ts.net` TLS 인증서를 발급·갱신합니다.

### 3. macOS 권한 허용 (호스트 맥)
`jhdesk-host` 최초 실행 시 macOS **시스템 설정 → 개인정보 보호 및 보안**에서 아래 두 권한을 허용해야 합니다.
- **화면 기록 (Screen Recording)**: 원격 화면 캡처
- **손쉬운 사용 (Accessibility)**: 원격 마우스·키보드 입력 주입

> **참고 (v1 범위):** 로그인된 사용자 세션에서 동작하며 물리 모니터가 연결된 환경을 전제로 합니다. 재부팅 직후(FileVault 잠금 해제 전) 로그인 화면 원격 해제, 원격 오디오 전달, 화면 가리기는 다음 단계 확장 항목입니다.

---

## 빌드 방법

### 모바일 PWA 빌드 (`web-client` 수정 시)
```bash
npm --prefix web-client install
npm --prefix web-client run build
```
빌드 결과물은 자동으로 `crates/jhdesk-host/assets/`에 출력되어 `jhdesk-host` 바이너리에 내장됩니다.

### macOS에서 호스트 + 클라이언트 빌드
```bash
cargo build --release --workspace
```
- 호스트 바이너리: `target/release/jhdesk-host`
- 클라이언트 바이너리: `target/release/jhdesk-client`

### Windows (x64)에서 데스크톱 클라이언트 빌드
```powershell
cargo build --release -p jhdesk-client
```
- 클라이언트 바이너리: `target\release\jhdesk-client.exe`

---

## 사용 방법

### 1. macOS 호스트 실행 (`jhdesk-host`)
```bash
cargo run --release -p jhdesk-host
```
실행하면 macOS 상단 메뉴바에 `jhdesk` 아이콘이 표시됩니다.
- 기본 HTTPS 포트: `8443` (`https://<내-맥>.<tailnet>.ts.net:8443`)
- 메뉴바에서 **페어링 코드 생성 (6자리 + QR)**을 선택하면 5분간 유효한 6자리 코드와 QR이 생성됩니다.
- 메뉴바에서 등록된 기기 해지, **전원 연결 시 시스템 절전 방지**, **로그인 시 자동 시작**, 권한 상태를 관리할 수 있습니다.

**호스트 CLI 옵션:**
```bash
jhdesk-host \
  --port 8443 \
  --bind 0.0.0.0 \
  --data-dir ~/Library/Application\ Support/jhdesk \
  --browse-root ~
```
- `--headless-test`: 메뉴바 GUI 없이 테스트용 합성 캡처/입력으로 서버만 실행

---

### 2. Windows / macOS 네이티브 클라이언트로 접속 (`jhdesk-client`)
```bash
cargo run --release -p jhdesk-client
```

1. **호스트 추가**:
   - Tailscale 도메인(`<내-맥>.<tailnet>.ts.net`, 포트 `8443`) 또는 직접 IP(`100.x.y.z` / 로컬 LAN IP)를 입력합니다.
   - 자체 서명 인증서를 쓰는 직접 IP 접속 시, 최초 1회 호스트 SHA-256 인증서 지문을 확인·고정합니다.
2. **최초 1회 페어링**:
   - 호스트 메뉴바에서 생성한 **6자리 페어링 코드**를 입력합니다.
   - 인증에 성공하면 토큰이 OS 보안 저장소(macOS Keychain / Windows Credential Manager)에 저장되며, 이후에는 클릭 한 번으로 바로 접속합니다.
3. **키보드 가로채기 & Mac↔Windows 키 매핑**:
   - 상단 자동 숨김 호버 툴바에서 **키 매핑 설정**을 열어 아래 프리셋 중 선택하거나 개별 수식키를 직접 바꿀 수 있습니다.
     - **Windows 손버릇 모드 (`WindowsHabit`)**: `Ctrl → Cmd`, `Alt → Option`, `Win → Ctrl`
     - **키보드 위치 모드 (`PhysicalPosition`)**: `Win → Cmd`, `Alt → Option`, `Ctrl → Ctrl`
     - **한/영 전환 키 매핑**: Windows `Right Alt(한/영)` → macOS `Ctrl+Space` / `CapsLock` / `DirectHangul` 선택 가능
   - **키보드 가로채기 탈출 조합키 (로컬 OS로 복귀)**:
     - Windows 기본값: `Ctrl + Alt + Pause`
     - macOS 기본값: `Ctrl + Option + Escape`
     - 상단 호버 바 버튼으로도 언제든 해제할 수 있으며, 해제·창 포커스 이탈·연결 종료 시 눌린 키가 자동으로 모두 풀립니다.
   - *(macOS 클라이언트에서 `Cmd+Tab`/`Cmd+Q` 등 시스템 단축키까지 가로채려면 클라이언트 앱에도 **손쉬운 사용** 권한이 필요합니다. 권한이 없어도 일반 타이핑은 안전 폴백 모드로 동작합니다.)*
4. **클립보드 & 파일 교환**:
   - 텍스트 클립보드(최대 10 MiB)는 양방향 자동 동기화됩니다.
   - 원격 화면 창으로 로컬 파일을 **드래그앤드롭**하면 바로 업로드되며, 상단 툴바의 **파일** 서랍에서 원격 맥 폴더를 탐색해 다운로드할 수 있습니다.
   - 기본 수신 폴더: `~/Downloads/jhdesk`

**클라이언트 CLI 확인 플래그:**
```bash
jhdesk-client --version
jhdesk-client --check-config
```

---

### 3. iPhone / Android 모바일로 접속 (PWA)
1. 폰에서 Tailscale 연결을 켠 뒤 Safari(iOS) 또는 Chrome(Android)으로 호스트의 Tailscale HTTPS 주소를 엽니다.
   ```text
   https://<내-맥>.<tailnet>.ts.net:8443
   ```
   *(또는 호스트 메뉴바가 생성한 QR 코드를 스캔합니다.)*
2. **홈 화면에 추가**:
   - **iOS Safari**: 하단 공유 버튼 → **홈 화면에 추가** → **추가**
   - **Android Chrome**: 우상단 메뉴 → **홈 화면에 추가 / 앱 설치**
3. **홈 화면에 추가된 앱을 실행해 페어링 완료**:
   - iOS는 Safari와 홈 화면 PWA의 저장소가 분리되어 있으므로, **홈 화면 아이콘으로 연 앱 안에서** 호스트의 6자리 페어링 코드를 1회 입력해 등록합니다. 이후부터는 앱을 열면 원탭으로 바로 연결됩니다.
4. **모바일 조작 팁**:
   - **가상 트랙패드 모드 (기본)**: 한 손가락 드래그(커서 이동), 한 손가락 탭(좌클릭), 두 손가락 탭(우클릭), 두 손가락 드래그(스크롤), 더블탭 후 드래그.
   - **직접 터치 모드**: 탭 위치 직접 클릭 + 두 손가락 핀치 줌·팬.
   - **접이식 단축키 바**: 토글형 `Cmd`/`Option`/`Ctrl`/`Shift`, `Esc`, `Tab`, 방향키, `한/영`, OS 키보드 토글, **원격에 붙여넣기 / 원격 클립보드 가져오기**, 파일 업로드·다운로드 서랍, 모니터 전환, 화면 맞춤(`Fit`/`1:1`/`Fill`).

---

## 데이터 저장 위치

- **호스트 (macOS)**:
  - 설정·등록 기기·인증서: `~/Library/Application Support/jhdesk/` (`config.json`, `devices.json`, `certs/`)
  - 기본 파일 수신 폴더: `~/Downloads/jhdesk/`
- **클라이언트 (macOS / Windows)**:
  - 호스트 목록·키 매핑 설정: `jhdesk-client --check-config` 출력 경로 확인
  - 인증 토큰: OS 보안 저장소 (macOS Keychain / Windows Credential Manager, 서비스명 `jhdesk-client`)
  - 기본 파일 수신 폴더: `~/Downloads/jhdesk/`

---

## 프로젝트 구조

```text
jhdesk/
├── crates/
│   ├── jhdesk-core/     # 공통 프로토콜, 페어링/인증, 키 매핑, 키 고정 방지, 클립보드, 파일 전송 (#![forbid(unsafe_code)])
│   ├── jhdesk-host/     # macOS 호스트 데몬, Tailscale HTTPS/WebRTC 서버, 메뉴바 UI, 임베드된 PWA 에셋
│   └── jhdesk-client/   # Windows x64 / macOS arm64 네이티브 데스크톱 클라이언트 (egui + wgpu)
├── web-client/          # TypeScript + Vite 모바일 PWA 소스
├── docs/superpowers/    # 설계 문서(specs/) 및 구현 계획(plans/)
└── .github/workflows/   # macOS arm64, Windows x64, web-client CI
```

---

## 테스트 및 검증

```bash
# Rust 컴파일 및 린트 검사 (경고 0개)
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings

# Rust 전체 테스트
cargo test --workspace

# 모바일 PWA 타입 체크 및 단위 테스트
npm --prefix web-client run typecheck
npm --prefix web-client test -- --run
```
