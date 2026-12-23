import "./styles.css";
import {
  clearCredentials,
  detectDeviceName,
  detectPlatform,
  extractPairCodeFromSearch,
  fetchHealth,
  IOS_PWA_PAIRING_GUIDE_KO,
  isIosSafariNonStandalone,
  isStandaloneDisplayMode,
  loadCredentials,
  pairDevice,
  saveCredentials,
  stripPairParamFromUrl,
  type StoredCredentials,
} from "./auth";
import { ClipboardController } from "./clipboard";
import { FileTransferClient, type TransferProgress } from "./files";
import {
  domCodeToKeyCode,
  type ControlMessage,
  type DisplayInfo,
  type FitMode,
  type KeyCode,
} from "./protocol";
import {
  JhdeskRtcClient,
  type ConnectionState,
  type PreferredCodec,
  type VideoLiveStats,
} from "./rtc";
import { ShortcutBarController, type ModifierKey } from "./shortcut_bar";
import { TouchController, type TouchPoint, type ViewportRect } from "./touch";

const FIT_ORDER: readonly FitMode[] = ["Fit", "Actual", "Fill"];
const FIT_LABELS: Record<FitMode, string> = {
  Fit: "화면 맞춤",
  Actual: "1:1",
  Fill: "채우기",
};

interface AppState {
  credentials: StoredCredentials | null;
  hostName: string;
  tlsTrusted: boolean | null;
  connectionState: ConnectionState;
  connectionDetail: string;
  stats: VideoLiveStats | null;
  displays: DisplayInfo[];
  activeDisplayId: number;
  fitMode: FitMode;
  preferredCodec: PreferredCodec;
  fileDrawerOpen: boolean;
  clipboardModal: { mode: "send" | "view"; text: string; title: string } | null;
}

const originKey = window.location.origin;
let pendingPairCode = extractPairCodeFromSearch(window.location.search);
if (pendingPairCode) {
  stripPairParamFromUrl();
}

const appState: AppState = {
  credentials: loadCredentials(originKey),
  hostName: "jhdesk",
  tlsTrusted: null,
  connectionState: "idle",
  connectionDetail: "",
  stats: null,
  displays: [],
  activeDisplayId: 0,
  fitMode: "Fit",
  preferredCodec: "h264",
  fileDrawerOpen: false,
  clipboardModal: null,
};

let rtcClient: JhdeskRtcClient | null = null;
let shortcutBar: ShortcutBarController | null = null;
let touchController: TouchController | null = null;
let clipboardController: ClipboardController | null = null;
let fileClient: FileTransferClient | null = null;
let toastTimer: number | null = null;

const root = document.getElementById("app");
if (!root) {
  throw new Error("Missing #app mount point");
}
const appRoot: HTMLElement = root;

function registerServiceWorker(): void {
  if ("serviceWorker" in navigator) {
    window.addEventListener("load", () => {
      navigator.serviceWorker.register("/sw.js").catch(() => {
        // Ignore service worker registration errors on unsupported environments.
      });
    });
  }
}

function showToast(message: string): void {
  const existing = document.getElementById("jhdesk-toast");
  if (!existing) return;
  existing.textContent = message;
  existing.classList.remove("hidden");
  if (toastTimer !== null) {
    window.clearTimeout(toastTimer);
  }
  toastTimer = window.setTimeout(() => {
    existing.classList.add("hidden");
  }, 2600);
}

function el<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  className?: string,
  text?: string,
): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

function render(): void {
  appRoot.replaceChildren();
  if (!appState.credentials) {
    stopSessionControllers();
    renderPairingView();
  } else {
    renderSessionView(appState.credentials);
    if (!rtcClient) {
      startSession(appState.credentials);
    }
  }
}

function renderPairingView(): void {
  const screen = el("div", "pair-screen");
  const card = el("div", "pair-card");

  const header = el("div", "pair-header");
  header.append(el("h1", "brand-title", "jhdesk"));
  const badge = el("span", "tls-badge");
  badge.id = "pair-tls-badge";
  header.append(badge);
  card.append(header);

  const subtitle = el("p", "pair-subtitle");
  subtitle.id = "pair-subtitle";
  card.append(subtitle);
  syncPairingHeaderUi();

  if (
    isIosSafariNonStandalone(
      navigator.userAgent,
      navigator.maxTouchPoints ?? 0,
      isStandaloneDisplayMode(),
    )
  ) {
    const guide = el("div", "ios-guide-banner", IOS_PWA_PAIRING_GUIDE_KO);
    card.append(guide);
  }

  const form = el("form");
  const codeField = el("div", "form-field");
  const codeLabel = el("label", undefined, "6자리 페어링 코드");
  codeLabel.htmlFor = "pair-code";
  const codeInput = el("input", "pair-code-input");
  codeInput.id = "pair-code";
  codeInput.type = "text";
  codeInput.inputMode = "numeric";
  codeInput.autocomplete = "one-time-code";
  codeInput.maxLength = 6;
  codeInput.placeholder = "000000";
  codeInput.value = pendingPairCode;
  codeInput.addEventListener("input", () => {
    codeInput.value = codeInput.value.replace(/\D/g, "").slice(0, 6);
  });
  codeField.append(codeLabel, codeInput);

  const nameField = el("div", "form-field");
  const nameLabel = el("label", undefined, "기기 이름");
  nameLabel.htmlFor = "device-name";
  const nameInput = el("input");
  nameInput.id = "device-name";
  nameInput.type = "text";
  nameInput.maxLength = 128;
  nameInput.value = detectDeviceName();
  nameField.append(nameLabel, nameInput);

  const submitBtn = el("button", "primary-btn", "페어링");
  submitBtn.type = "submit";
  const errorBox = el("div", "pair-error");

  form.append(codeField, nameField, submitBtn, errorBox);
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    errorBox.textContent = "";
    submitBtn.disabled = true;
    try {
      const resp = await pairDevice(codeInput.value, nameInput.value, detectPlatform());
      const creds: StoredCredentials = {
        deviceId: resp.device_id,
        token: resp.token,
        hostName: resp.host_name,
      };
      saveCredentials(originKey, creds);
      pendingPairCode = "";
      appState.credentials = creds;
      appState.hostName = resp.host_name;
      render();
    } catch (err) {
      errorBox.textContent = err instanceof Error ? err.message : String(err);
      submitBtn.disabled = false;
    }
  });

  card.append(form);
  screen.append(card);
  appRoot.append(screen);
}

function syncPairingHeaderUi(): void {
  const badge = document.getElementById("pair-tls-badge");
  if (badge) {
    badge.className = "tls-badge";
    if (appState.tlsTrusted === true) {
      badge.classList.add("trusted");
      badge.textContent = "Tailscale HTTPS";
    } else if (appState.tlsTrusted === false) {
      badge.classList.add("untrusted");
      badge.textContent = "자체 서명 인증서";
    } else {
      badge.textContent = "연결 확인 중";
    }
  }
  const subtitle = document.getElementById("pair-subtitle");
  if (subtitle) {
    subtitle.textContent = `${appState.hostName}에 연결하려면 6자리 페어링 코드를 입력하세요.`;
  }
}

function stopSessionControllers(): void {
  if (rtcClient) {
    rtcClient.disconnect();
    rtcClient = null;
  }
  fileClient?.clearAllOnDisconnect();
  fileClient = null;
  clipboardController = null;
  touchController = null;
  shortcutBar = null;
}

function startSession(creds: StoredCredentials): void {
  const sendInput = (ev: Parameters<JhdeskRtcClient["sendInput"]>[0]) => rtcClient?.sendInput(ev);
  const sendControl = (msg: ControlMessage): boolean => rtcClient?.sendControl(msg) ?? false;

  shortcutBar = new ShortcutBarController(sendInput);
  shortcutBar.subscribe(syncShortcutBarUi);

  clipboardController = new ClipboardController({
    sendControl,
    onRemoteUpdate: () => {
      showToast("원격 클립보드가 업데이트되었습니다.");
    },
  });

  fileClient = new FileTransferClient({
    sendControl,
    sendBinary: (frame) => {
      if (!rtcClient) {
        throw new Error("연결되어 있지 않습니다.");
      }
      rtcClient.sendFileBinary(frame);
    },
    waitForBufferLow: async () => {
      await rtcClient?.waitForFilesBufferLow();
    },
    onDownloadReady: triggerBrowserDownload,
  });
  fileClient.subscribe(syncFileDrawerUi);

  touchController = new TouchController({
    mode: "trackpad",
    emit: sendInput,
    onTransformChange: (transform) => {
      const target = document.getElementById("video-transform");
      if (target) {
        target.style.transform = `translate(${transform.offsetX}px, ${transform.offsetY}px) scale(${transform.scale})`;
      }
      syncTouchModeUi();
    },
    getVideoInfo: () => {
      const video = document.getElementById("remote-video") as HTMLVideoElement | null;
      return {
        videoWidth: video?.videoWidth ?? 0,
        videoHeight: video?.videoHeight ?? 0,
        fitMode: appState.fitMode,
      };
    },
  });

  rtcClient = new JhdeskRtcClient({
    token: creds.token,
    clientName: detectDeviceName(),
    preferredCodec: appState.preferredCodec,
    callbacks: {
      onStateChange: (state, detail) => {
        appState.connectionState = state;
        appState.connectionDetail = detail ?? "";
        if (state === "auth_error") {
          clearCredentials(originKey);
          appState.credentials = null;
          stopSessionControllers();
          render();
          showToast(detail ?? "다시 페어링이 필요합니다.");
          return;
        }
        if (state === "reconnecting") {
          shortcutBar?.handleDisconnect();
        }
        syncStatusBarUi();
      },
      onControlOpen: () => {
        fileClient?.requestDir(null);
      },
      onVideoStream: (stream) => {
        const video = document.getElementById("remote-video") as HTMLVideoElement | null;
        if (video && video.srcObject !== stream) {
          video.srcObject = stream;
          void video.play().catch(() => {
            // Autoplay fallback handled by muted+playsinline.
          });
        }
      },
      onControlMessage: (msg) => handleServerControl(msg),
      onFileBinary: (data) => {
        void fileClient?.handleBinaryFrame(data);
      },
      onStats: (stats) => {
        appState.stats = stats;
        syncStatusBarUi();
      },
      onBeforeDisconnect: () => {
        shortcutBar?.handleDisconnect();
        fileClient?.clearAllOnDisconnect();
      },
    },
  });

  rtcClient.start();
  syncShortcutBarUi();
  syncTouchModeUi();
  syncStatusBarUi();
}

function handleServerControl(msg: ControlMessage): void {
  switch (msg.type) {
    case "Hello":
      appState.hostName = msg.client_name;
      syncStatusBarUi();
      return;
    case "DisplayList":
      appState.displays = msg.displays;
      appState.activeDisplayId = msg.active_display_id;
      syncDisplaySelectUi();
      return;
    case "Clipboard":
      clipboardController?.onRemoteClipboard({
        text: msg.text,
        sha256_hex: msg.sha256_hex,
      });
      return;
    case "FileControl":
      fileClient?.handleControl(msg);
      return;
    case "ErrorNotice":
      showToast(`${msg.code}: ${msg.message}`);
      return;
    default:
      return;
  }
}

function renderSessionView(creds: StoredCredentials): void {
  appState.hostName = creds.hostName || appState.hostName;
  const screen = el("div", "session-screen");

  // Video stage
  const stage = el("div", "canvas-stage");
  stage.id = "canvas-stage";
  const transformWrap = el("div", "video-transform");
  transformWrap.id = "video-transform";
  const video = el("video", "remote-video");
  video.id = "remote-video";
  video.autoplay = true;
  video.playsInline = true;
  video.muted = true;
  transformWrap.append(video);
  stage.append(transformWrap);
  wireStageTouchEvents(stage);
  screen.append(stage);

  // Hidden OS keyboard relay input
  const osInput = el("input", "os-keyboard-input");
  osInput.id = "os-keyboard-input";
  osInput.type = "text";
  osInput.autocapitalize = "off";
  osInput.setAttribute("autocorrect", "off");
  osInput.spellcheck = false;
  wireOsKeyboardInput(osInput);
  screen.append(osInput);

  // Top status bar
  const statusBar = el("div", "status-bar");
  const statusPill = el("div", "status-pill");
  const dot = el("span", "status-dot");
  dot.id = "status-dot";
  const label = el("span", "status-label", appState.hostName);
  label.id = "status-label";
  const stats = el("span", "status-stats");
  stats.id = "status-stats";
  statusPill.append(dot, label, stats);

  const statusActions = el("div", "status-actions");
  const fitBtn = el("button", "chip-btn", FIT_LABELS[appState.fitMode]);
  fitBtn.id = "fit-toggle-top";
  fitBtn.addEventListener("click", cycleFitMode);

  const reconnectBtn = el("button", "chip-btn", "재연결");
  reconnectBtn.addEventListener("click", () => {
    rtcClient?.reconnectNow();
    rtcClient?.sendControl({ type: "RequestKeyframe" });
  });
  statusActions.append(fitBtn, reconnectBtn);
  statusBar.append(statusPill, statusActions);
  screen.append(statusBar);

  // Toast
  const toast = el("div", "toast hidden");
  toast.id = "jhdesk-toast";
  screen.append(toast);

  // Bottom collapsible Shortcut Bar
  const bar = el("div", "shortcut-bar");
  const handle = el("button", "shortcut-handle", "도구 모음 ▾");
  handle.id = "shortcut-handle";
  handle.addEventListener("click", () => {
    shortcutBar?.toggleExpanded();
  });

  const panel = el("div", "shortcut-panel");
  panel.id = "shortcut-panel";

  // Row 1: sticky modifiers + special keys
  const rowKeys = el("div", "shortcut-row");
  const modifiers: Array<{ code: ModifierKey; label: string }> = [
    { code: "MetaLeft", label: "Cmd" },
    { code: "AltLeft", label: "Opt" },
    { code: "ControlLeft", label: "Ctrl" },
    { code: "ShiftLeft", label: "Shift" },
  ];
  for (const mod of modifiers) {
    const btn = el("button", "key-btn", mod.label);
    btn.dataset.modifier = mod.code;
    btn.addEventListener("click", () => shortcutBar?.toggleModifier(mod.code));
    rowKeys.append(btn);
  }

  const specialKeys: Array<{ code: KeyCode; label: string }> = [
    { code: "Escape", label: "Esc" },
    { code: "Tab", label: "Tab" },
    { code: "Hangul", label: "한/영" },
    { code: "ArrowLeft", label: "←" },
    { code: "ArrowDown", label: "↓" },
    { code: "ArrowUp", label: "↑" },
    { code: "ArrowRight", label: "→" },
    { code: "Enter", label: "↵" },
    { code: "Backspace", label: "⌫" },
  ];
  for (const key of specialKeys) {
    const btn = el("button", "key-btn", key.label);
    btn.addEventListener("click", () => shortcutBar?.tapKey(key.code));
    rowKeys.append(btn);
  }

  // Row 2: mobile actions, clipboard, mode, monitor, files, codec, disconnect
  const rowTools = el("div", "shortcut-row");

  const kbBtn = el("button", "key-btn", "키보드");
  kbBtn.addEventListener("click", () => {
    osInput.focus();
  });
  rowTools.append(kbBtn);

  const modeBtn = el("button", "key-btn", "트랙패드");
  modeBtn.id = "touch-mode-btn";
  modeBtn.addEventListener("click", () => {
    if (!touchController) return;
    const next = touchController.getMode() === "trackpad" ? "direct" : "trackpad";
    touchController.setMode(next);
    syncTouchModeUi();
    showToast(next === "trackpad" ? "가상 트랙패드 모드" : "직접 터치 모드 (핀치 줌/이동)");
  });
  rowTools.append(modeBtn);

  const zoomResetBtn = el("button", "key-btn hidden", "줌 초기화");
  zoomResetBtn.id = "zoom-reset-btn";
  zoomResetBtn.addEventListener("click", () => touchController?.resetTransform());
  rowTools.append(zoomResetBtn);

  const pasteBtn = el("button", "key-btn", "원격에 붙여넣기");
  pasteBtn.addEventListener("click", async () => {
    if (!clipboardController) return;
    const res = await clipboardController.pasteToRemote();
    if (res.needsManualInput) {
      openClipboardModal("send", "", "원격에 붙여넣기");
    }
    showToast(res.message);
  });
  rowTools.append(pasteBtn);

  const pullBtn = el("button", "key-btn", "원격 클립보드 가져오기");
  pullBtn.addEventListener("click", async () => {
    if (!clipboardController) return;
    const res = await clipboardController.pullRemoteToLocal();
    if (res.needsManualInput && res.text) {
      openClipboardModal("view", res.text, "원격 클립보드");
    }
    showToast(res.message);
  });
  rowTools.append(pullBtn);

  const fileBtn = el("button", "key-btn", "파일");
  fileBtn.addEventListener("click", () => {
    appState.fileDrawerOpen = true;
    syncFileDrawerUi();
    fileClient?.requestDir(fileClient.getCurrentDir() || null);
  });
  rowTools.append(fileBtn);

  const displaySelect = el("select", "toolbar-select");
  displaySelect.id = "display-select";
  displaySelect.addEventListener("change", () => {
    const id = Number(displaySelect.value);
    if (Number.isFinite(id)) {
      appState.activeDisplayId = id;
      rtcClient?.sendControl({ type: "SelectDisplay", display_id: id });
    }
  });
  rowTools.append(displaySelect);

  const fitBtn2 = el("button", "key-btn", FIT_LABELS[appState.fitMode]);
  fitBtn2.id = "fit-toggle-bar";
  fitBtn2.addEventListener("click", cycleFitMode);
  rowTools.append(fitBtn2);

  const codecSelect = el("select", "toolbar-select");
  codecSelect.ariaLabel = "코덱";
  const optH264 = el("option", undefined, "H.264");
  optH264.value = "h264";
  const optHevc = el("option", undefined, "HEVC");
  optHevc.value = "hevc";
  codecSelect.append(optH264, optHevc);
  codecSelect.value = appState.preferredCodec;
  codecSelect.addEventListener("change", () => {
    const next: PreferredCodec = codecSelect.value === "hevc" ? "hevc" : "h264";
    appState.preferredCodec = next;
    rtcClient?.setPreferredCodec(next);
  });
  rowTools.append(codecSelect);

  const logoutBtn = el("button", "key-btn danger", "연결 해제");
  logoutBtn.addEventListener("click", () => {
    clearCredentials(originKey);
    appState.credentials = null;
    appState.displays = [];
    appState.fileDrawerOpen = false;
    stopSessionControllers();
    render();
  });
  rowTools.append(logoutBtn);

  panel.append(rowKeys, rowTools);
  bar.append(handle, panel);
  screen.append(bar);

  // File Drawer
  const drawerBackdrop = el("div", "drawer-backdrop hidden");
  drawerBackdrop.id = "file-drawer-backdrop";
  drawerBackdrop.addEventListener("click", (event) => {
    if (event.target === drawerBackdrop) {
      appState.fileDrawerOpen = false;
      syncFileDrawerUi();
    }
  });

  const drawer = el("div", "file-drawer");
  const drawerHeader = el("div", "drawer-header");
  drawerHeader.append(el("h2", "drawer-title", "파일 전송"));
  const closeDrawerBtn = el("button", "chip-btn", "닫기");
  closeDrawerBtn.addEventListener("click", () => {
    appState.fileDrawerOpen = false;
    syncFileDrawerUi();
  });
  drawerHeader.append(closeDrawerBtn);

  const drawerActions = el("div", "drawer-actions");
  const fileInput = el("input", "hidden");
  fileInput.type = "file";
  fileInput.multiple = true;
  fileInput.addEventListener("change", async () => {
    const files = fileInput.files;
    if (!files || !fileClient) return;
    for (const file of Array.from(files)) {
      const buf = new Uint8Array(await file.arrayBuffer());
      void fileClient.uploadFile(file.name, buf).catch((err) => {
        showToast(`업로드 실패: ${err instanceof Error ? err.message : String(err)}`);
      });
    }
    fileInput.value = "";
  });
  const uploadBtn = el("button", "chip-btn active", "파일 업로드");
  uploadBtn.addEventListener("click", () => fileInput.click());
  const upDirBtn = el("button", "chip-btn", "상위 폴더");
  upDirBtn.addEventListener("click", () => {
    const cur = fileClient?.getCurrentDir() ?? "";
    if (!cur) return;
    const trimmed = cur.replace(/\/+$/, "");
    const parent = trimmed.slice(0, trimmed.lastIndexOf("/")) || null;
    fileClient?.requestDir(parent);
  });
  const refreshBtn = el("button", "chip-btn", "새로고침");
  refreshBtn.addEventListener("click", () => {
    fileClient?.requestDir(fileClient.getCurrentDir() || null);
  });
  drawerActions.append(fileInput, uploadBtn, upDirBtn, refreshBtn);

  const pathBar = el("div", "file-path-bar", "/");
  pathBar.id = "file-path-bar";

  const entriesSection = el("div", "file-section grow");
  entriesSection.append(el("div", "section-heading", "원격 파일"));
  const entriesList = el("div", "file-section");
  entriesList.id = "file-entries-list";
  entriesSection.append(entriesList);

  const transfersSection = el("div", "file-section");
  transfersSection.append(el("div", "section-heading", "전송 목록"));
  const transfersList = el("div", "file-section");
  transfersList.id = "file-transfers-list";
  transfersSection.append(transfersList);

  drawer.append(drawerHeader, drawerActions, pathBar, entriesSection, transfersSection);
  drawerBackdrop.append(drawer);
  screen.append(drawerBackdrop);

  // Clipboard manual fallback modal
  const modalBackdrop = el("div", "modal-backdrop hidden");
  modalBackdrop.id = "clipboard-modal-backdrop";
  const modalCard = el("div", "modal-card");
  const modalTitle = el("h3", "drawer-title", "클립보드");
  modalTitle.id = "clipboard-modal-title";
  const modalTextarea = el("textarea");
  modalTextarea.id = "clipboard-modal-text";
  const modalButtons = el("div", "modal-buttons");
  const modalCancel = el("button", "chip-btn", "닫기");
  modalCancel.addEventListener("click", () => {
    appState.clipboardModal = null;
    syncClipboardModalUi();
  });
  const modalSend = el("button", "chip-btn active", "전송");
  modalSend.id = "clipboard-modal-send";
  modalSend.addEventListener("click", async () => {
    if (!clipboardController) return;
    const res = await clipboardController.sendTextToRemote(modalTextarea.value);
    showToast(res.message);
    if (res.ok) {
      appState.clipboardModal = null;
      syncClipboardModalUi();
    }
  });
  modalButtons.append(modalCancel, modalSend);
  modalCard.append(modalTitle, modalTextarea, modalButtons);
  modalBackdrop.append(modalCard);
  screen.append(modalBackdrop);

  appRoot.append(screen);
  syncFitModeUi();
  syncDisplaySelectUi();
  syncFileDrawerUi();
  syncClipboardModalUi();
}

function wireStageTouchEvents(stage: HTMLElement): void {
  const toPoints = (list: TouchList): TouchPoint[] => {
    const out: TouchPoint[] = [];
    for (let i = 0; i < list.length; i += 1) {
      const t = list.item(i);
      if (t) out.push({ id: t.identifier, clientX: t.clientX, clientY: t.clientY });
    }
    return out;
  };
  const getRect = (): ViewportRect => {
    const r = stage.getBoundingClientRect();
    return { left: r.left, top: r.top, width: r.width, height: r.height };
  };

  stage.addEventListener(
    "touchstart",
    (e) => {
      e.preventDefault();
      touchController?.onTouchStart(toPoints(e.touches), e.timeStamp, getRect());
    },
    { passive: false },
  );
  stage.addEventListener(
    "touchmove",
    (e) => {
      e.preventDefault();
      touchController?.onTouchMove(toPoints(e.touches), e.timeStamp, getRect());
    },
    { passive: false },
  );
  stage.addEventListener(
    "touchend",
    (e) => {
      e.preventDefault();
      touchController?.onTouchEnd(
        toPoints(e.touches),
        toPoints(e.changedTouches),
        e.timeStamp,
        getRect(),
      );
    },
    { passive: false },
  );
  stage.addEventListener(
    "touchcancel",
    () => {
      touchController?.onTouchCancel();
    },
    { passive: false },
  );
}

function wireOsKeyboardInput(input: HTMLInputElement): void {
  input.addEventListener("keydown", (event) => {
    const code = domCodeToKeyCode(event.code);
    if (code) {
      event.preventDefault();
      shortcutBar?.tapKey(code);
    }
  });
  input.addEventListener("input", () => {
    const value = input.value;
    if (!value) return;
    for (const ch of value) {
      const mapped = charToKeyCode(ch);
      if (mapped) {
        const needShift =
          mapped.shift && !shortcutBar?.getActiveModifiers().has("ShiftLeft");
        if (needShift) {
          rtcClient?.sendInput({ type: "Key", code: "ShiftLeft", pressed: true });
        }
        shortcutBar?.tapKey(mapped.code);
        if (needShift) {
          rtcClient?.sendInput({ type: "Key", code: "ShiftLeft", pressed: false });
        }
      }
    }
    input.value = "";
  });
}

function charToKeyCode(ch: string): { code: KeyCode; shift: boolean } | null {
  if (ch >= "a" && ch <= "z") {
    return { code: `Key${ch.toUpperCase()}` as KeyCode, shift: false };
  }
  if (ch >= "A" && ch <= "Z") {
    return { code: `Key${ch}` as KeyCode, shift: true };
  }
  if (ch >= "0" && ch <= "9") {
    return { code: `Digit${ch}` as KeyCode, shift: false };
  }
  if (ch === " ") return { code: "Space", shift: false };
  if (ch === "-") return { code: "Minus", shift: false };
  if (ch === "=") return { code: "Equal", shift: false };
  if (ch === ",") return { code: "Comma", shift: false };
  if (ch === ".") return { code: "Period", shift: false };
  if (ch === "/") return { code: "Slash", shift: false };
  if (ch === ";") return { code: "Semicolon", shift: false };
  if (ch === "'") return { code: "Quote", shift: false };
  return null;
}

function cycleFitMode(): void {
  const idx = FIT_ORDER.indexOf(appState.fitMode);
  appState.fitMode = FIT_ORDER[(idx + 1) % FIT_ORDER.length] ?? "Fit";
  rtcClient?.sendControl({ type: "SetFitMode", mode: appState.fitMode });
  syncFitModeUi();
}

function syncFitModeUi(): void {
  const label = FIT_LABELS[appState.fitMode];
  const video = document.getElementById("remote-video");
  if (video) {
    video.classList.toggle("fit-fill", appState.fitMode === "Fill");
    video.classList.toggle("fit-actual", appState.fitMode === "Actual");
  }
  const topBtn = document.getElementById("fit-toggle-top");
  if (topBtn) topBtn.textContent = label;
  const barBtn = document.getElementById("fit-toggle-bar");
  if (barBtn) barBtn.textContent = label;
}

function syncStatusBarUi(): void {
  const dot = document.getElementById("status-dot");
  if (dot) {
    dot.className = "status-dot";
    if (appState.connectionState === "connected") dot.classList.add("connected");
    else if (
      appState.connectionState === "connecting" ||
      appState.connectionState === "reconnecting"
    ) {
      dot.classList.add("reconnecting");
    } else if (appState.connectionState === "auth_error") {
      dot.classList.add("error");
    }
  }
  const label = document.getElementById("status-label");
  if (label) {
    const stateText =
      appState.connectionState === "connected"
        ? appState.hostName
        : appState.connectionState === "reconnecting"
          ? `${appState.hostName} · 재연결 중`
          : appState.connectionState === "connecting"
            ? `${appState.hostName} · 연결 중`
            : appState.hostName;
    label.textContent = stateText;
  }
  const statsEl = document.getElementById("status-stats");
  if (statsEl && appState.stats) {
    const s = appState.stats;
    statsEl.textContent = `${s.codec.toUpperCase()} · ${Math.round(s.fps)}fps · ${Math.round(s.rttMs)}ms`;
  }
}

function syncShortcutBarUi(): void {
  const panel = document.getElementById("shortcut-panel");
  const handle = document.getElementById("shortcut-handle");
  if (!shortcutBar || !panel || !handle) return;

  const expanded = shortcutBar.isExpanded();
  panel.classList.toggle("hidden", !expanded);
  handle.textContent = expanded ? "도구 모음 ▾" : "도구 모음 ▴";

  const active = shortcutBar.getActiveModifiers();
  panel.querySelectorAll<HTMLButtonElement>("button[data-modifier]").forEach((btn) => {
    const code = btn.dataset.modifier as ModifierKey | undefined;
    btn.classList.toggle("active", Boolean(code && active.has(code)));
  });
}

function syncTouchModeUi(): void {
  const btn = document.getElementById("touch-mode-btn");
  const resetBtn = document.getElementById("zoom-reset-btn");
  if (!touchController || !btn) return;
  const isDirect = touchController.getMode() === "direct";
  btn.textContent = isDirect ? "직접터치" : "트랙패드";
  btn.classList.toggle("active", isDirect);
  if (resetBtn) {
    const zoomed = isDirect && touchController.getTransform().scale > 1.01;
    resetBtn.classList.toggle("hidden", !zoomed);
  }
}

function syncDisplaySelectUi(): void {
  const select = document.getElementById("display-select") as HTMLSelectElement | null;
  if (!select) return;
  select.replaceChildren();
  if (appState.displays.length === 0) {
    const opt = el("option", undefined, "기본 화면");
    opt.value = "0";
    select.append(opt);
    return;
  }
  for (const d of appState.displays) {
    const opt = el("option", undefined, `${d.name} (${d.width}×${d.height})`);
    opt.value = String(d.id);
    if (d.id === appState.activeDisplayId) {
      opt.selected = true;
    }
    select.append(opt);
  }
}

function syncFileDrawerUi(): void {
  const backdrop = document.getElementById("file-drawer-backdrop");
  if (!backdrop) return;
  backdrop.classList.toggle("hidden", !appState.fileDrawerOpen);
  if (!fileClient) return;

  const pathBar = document.getElementById("file-path-bar");
  if (pathBar) pathBar.textContent = fileClient.getCurrentDir() || "/";

  const entriesList = document.getElementById("file-entries-list");
  if (entriesList) {
    entriesList.replaceChildren();
    const entries = fileClient.getEntries();
    if (entries.length === 0) {
      entriesList.append(el("div", "entry-sub", "표시할 파일이 없습니다."));
    } else {
      for (const entry of entries) {
        const row = el("div", "entry-item");
        const meta = el("div", "entry-meta");
        meta.append(el("div", "entry-name", entry.is_dir ? `[폴더] ${entry.name}` : entry.name));
        meta.append(
          el("div", "entry-sub", entry.is_dir ? "폴더 열기" : formatBytes(entry.size_bytes)),
        );
        const btn = el("button", "chip-btn", entry.is_dir ? "열기" : "받기");
        btn.addEventListener("click", () => {
          if (!fileClient) return;
          const base = fileClient.getCurrentDir().replace(/\/+$/, "");
          const fullPath = base ? `${base}/${entry.name}` : entry.name;
          if (entry.is_dir) {
            fileClient.requestDir(fullPath);
          } else {
            fileClient.requestDownload(fullPath, entry.name);
          }
        });
        row.append(meta, btn);
        entriesList.append(row);
      }
    }
  }

  const transfersList = document.getElementById("file-transfers-list");
  if (transfersList) {
    transfersList.replaceChildren();
    const transfers = fileClient.getTransfers();
    if (transfers.length === 0) {
      transfersList.append(el("div", "entry-sub", "진행 중인 전송이 없습니다."));
    } else {
      for (const t of transfers) {
        transfersList.append(renderTransferRow(t));
      }
    }
  }
}

function renderTransferRow(t: TransferProgress): HTMLElement {
  const row = el("div", "transfer-item");
  const meta = el("div", "entry-meta");
  const prefix = t.direction === "upload" ? "↑" : "↓";
  meta.append(el("div", "entry-name", `${prefix} ${t.filename}`));
  const pct = t.totalBytes > 0 ? Math.min(100, Math.round((t.bytesTransferred / t.totalBytes) * 100)) : 0;
  const statusText =
    t.state === "active"
      ? `${formatBytes(t.bytesTransferred)} / ${formatBytes(t.totalBytes)} (${pct}%)`
      : t.state === "completed"
        ? "완료"
        : t.state === "cancelled"
          ? "취소됨"
          : `오류: ${t.error ?? "전송 실패"}`;
  meta.append(el("div", "entry-sub", statusText));
  if (t.state === "active") {
    const track = el("div", "progress-track");
    const fill = el("div", "progress-fill");
    fill.style.width = `${pct}%`;
    track.append(fill);
    meta.append(track);
  }
  row.append(meta);
  if (t.state === "active") {
    const cancelBtn = el("button", "chip-btn", "취소");
    cancelBtn.addEventListener("click", () => fileClient?.cancelTransfer(t.transferId));
    row.append(cancelBtn);
  }
  return row;
}

function openClipboardModal(mode: "send" | "view", text: string, title: string): void {
  appState.clipboardModal = { mode, text, title };
  syncClipboardModalUi();
}

function syncClipboardModalUi(): void {
  const backdrop = document.getElementById("clipboard-modal-backdrop");
  const titleEl = document.getElementById("clipboard-modal-title");
  const textEl = document.getElementById("clipboard-modal-text") as HTMLTextAreaElement | null;
  const sendBtn = document.getElementById("clipboard-modal-send");
  if (!backdrop || !titleEl || !textEl || !sendBtn) return;

  if (!appState.clipboardModal) {
    backdrop.classList.add("hidden");
    return;
  }
  backdrop.classList.remove("hidden");
  titleEl.textContent = appState.clipboardModal.title;
  textEl.value = appState.clipboardModal.text;
  textEl.readOnly = appState.clipboardModal.mode === "view";
  sendBtn.classList.toggle("hidden", appState.clipboardModal.mode === "view");
}

function triggerBrowserDownload(filename: string, bytes: Uint8Array): void {
  const copy = new Uint8Array(bytes.byteLength);
  copy.set(bytes);
  const blob = new Blob([copy.buffer]);
  const url = URL.createObjectURL(blob);
  const a = document.createElement("a");
  a.href = url;
  a.download = filename;
  document.body.append(a);
  a.click();
  a.remove();
  window.setTimeout(() => URL.revokeObjectURL(url), 1000);
  showToast(`다운로드 완료: ${filename}`);
}

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

// Global lifecycle guards: release held keys when backgrounded or page hidden.
document.addEventListener("visibilitychange", () => {
  shortcutBar?.handleVisibilityChange(document.hidden);
});
window.addEventListener("pagehide", () => {
  shortcutBar?.releaseAll();
});

// Physical keyboard relay for desktop browsers and Bluetooth keyboards.
window.addEventListener("keydown", (event) => {
  if (!rtcClient || !appState.credentials) return;
  const target = event.target as HTMLElement | null;
  if (
    target &&
    (target.tagName === "INPUT" || target.tagName === "TEXTAREA" || target.tagName === "SELECT")
  ) {
    return;
  }
  const code = domCodeToKeyCode(event.code);
  if (!code) return;
  event.preventDefault();
  rtcClient.sendInput({ type: "Key", code, pressed: true });
});

window.addEventListener("keyup", (event) => {
  if (!rtcClient || !appState.credentials) return;
  const target = event.target as HTMLElement | null;
  if (
    target &&
    (target.tagName === "INPUT" || target.tagName === "TEXTAREA" || target.tagName === "SELECT")
  ) {
    return;
  }
  const code = domCodeToKeyCode(event.code);
  if (!code) return;
  event.preventDefault();
  rtcClient.sendInput({ type: "Key", code, pressed: false });
});

registerServiceWorker();
render();

void fetchHealth()
  .then((health) => {
    appState.hostName = health.host_name;
    appState.tlsTrusted = health.tls_trusted;
    if (!appState.credentials) {
      syncPairingHeaderUi();
    } else {
      syncStatusBarUi();
    }
  })
  .catch(() => {
    // Keep UI usable even if health check is temporarily unreachable.
  });
