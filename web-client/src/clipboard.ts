import {
  MAX_CLIPBOARD_BYTES,
  sha256Hex,
  utf8ByteLength,
  type ClipboardMessage,
  type ControlMessage,
} from "./protocol";

export interface ClipboardActionResult {
  ok: boolean;
  message: string;
  suppressed?: boolean;
  needsManualInput?: boolean;
  text?: string;
}

export interface ClipboardControllerOptions {
  sendControl: (msg: ControlMessage) => boolean;
  onRemoteUpdate?: (text: string) => void;
}

export class ClipboardController {
  private readonly sendControl: (msg: ControlMessage) => boolean;
  private readonly onRemoteUpdate?: (text: string) => void;
  private lastRemoteText = "";
  private lastRemoteHash: string | null = null;

  constructor(options: ClipboardControllerOptions) {
    this.sendControl = options.sendControl;
    this.onRemoteUpdate = options.onRemoteUpdate;
  }

  getLastRemoteText(): string {
    return this.lastRemoteText;
  }

  onRemoteClipboard(msg: ClipboardMessage): void {
    this.lastRemoteText = msg.text;
    this.lastRemoteHash = msg.sha256_hex.toLowerCase();
    // Never echo remote clipboard updates back to the peer.
    this.onRemoteUpdate?.(msg.text);
  }

  async sendTextToRemote(text: string): Promise<ClipboardActionResult> {
    const size = utf8ByteLength(text);
    if (size > MAX_CLIPBOARD_BYTES) {
      return {
        ok: false,
        message: "클립보드 텍스트가 10 MiB 제한을 초과했습니다.",
      };
    }

    const hash = await sha256Hex(text);
    if (this.lastRemoteHash !== null && hash === this.lastRemoteHash) {
      return {
        ok: true,
        suppressed: true,
        message: "원격 클립보드와 동일한 내용입니다.",
      };
    }

    const sent = this.sendControl({
      type: "Clipboard",
      text,
      sha256_hex: hash,
    });
    if (!sent) {
      return {
        ok: false,
        message: "연결이 아직 열리지 않았습니다.",
      };
    }
    return {
      ok: true,
      message: "원격 클립보드로 전송했습니다.",
    };
  }

  async pasteToRemote(): Promise<ClipboardActionResult> {
    if (
      typeof navigator === "undefined" ||
      !navigator.clipboard ||
      typeof navigator.clipboard.readText !== "function"
    ) {
      return {
        ok: false,
        needsManualInput: true,
        message: "브라우저에서 클립보드 읽기가 제한되어 직접 입력창을 엽니다.",
      };
    }

    try {
      const text = await navigator.clipboard.readText();
      return await this.sendTextToRemote(text);
    } catch {
      return {
        ok: false,
        needsManualInput: true,
        message: "클립보드 읽기 권한이 없어 직접 입력창을 엽니다.",
      };
    }
  }

  async pullRemoteToLocal(): Promise<ClipboardActionResult> {
    if (!this.lastRemoteText) {
      return {
        ok: false,
        message: "아직 수신된 원격 클립보드 내용이 없습니다.",
      };
    }
    if (
      typeof navigator === "undefined" ||
      !navigator.clipboard ||
      typeof navigator.clipboard.writeText !== "function"
    ) {
      return {
        ok: false,
        needsManualInput: true,
        text: this.lastRemoteText,
        message: "클립보드 자동 복사가 제한되어 텍스트를 표시합니다.",
      };
    }

    try {
      await navigator.clipboard.writeText(this.lastRemoteText);
      return {
        ok: true,
        text: this.lastRemoteText,
        message: "원격 클립보드를 기기에 복사했습니다.",
      };
    } catch {
      return {
        ok: false,
        needsManualInput: true,
        text: this.lastRemoteText,
        message: "클립보드 쓰기 권한이 없어 텍스트를 표시합니다.",
      };
    }
  }
}
