export const PROTOCOL_VERSION = 1 as const;
export const FILE_FRAME_MAGIC = "JHF" as const;
export const FILE_FRAME_HEADER_LEN = 24;
export const MAX_FILE_CHUNK_BYTES = 65_536;
export const UPLOAD_CHUNK_BYTES = 32_768;
export const FILE_FLAG_LAST_CHUNK = 0x01;
export const MAX_CLIPBOARD_BYTES = 10 * 1024 * 1024;

export type KeyCode =
  | "KeyA"
  | "KeyB"
  | "KeyC"
  | "KeyD"
  | "KeyE"
  | "KeyF"
  | "KeyG"
  | "KeyH"
  | "KeyI"
  | "KeyJ"
  | "KeyK"
  | "KeyL"
  | "KeyM"
  | "KeyN"
  | "KeyO"
  | "KeyP"
  | "KeyQ"
  | "KeyR"
  | "KeyS"
  | "KeyT"
  | "KeyU"
  | "KeyV"
  | "KeyW"
  | "KeyX"
  | "KeyY"
  | "KeyZ"
  | "Digit0"
  | "Digit1"
  | "Digit2"
  | "Digit3"
  | "Digit4"
  | "Digit5"
  | "Digit6"
  | "Digit7"
  | "Digit8"
  | "Digit9"
  | "F1"
  | "F2"
  | "F3"
  | "F4"
  | "F5"
  | "F6"
  | "F7"
  | "F8"
  | "F9"
  | "F10"
  | "F11"
  | "F12"
  | "ArrowUp"
  | "ArrowDown"
  | "ArrowLeft"
  | "ArrowRight"
  | "ControlLeft"
  | "ControlRight"
  | "AltLeft"
  | "AltRight"
  | "MetaLeft"
  | "MetaRight"
  | "ShiftLeft"
  | "ShiftRight"
  | "CapsLock"
  | "Space"
  | "Escape"
  | "Tab"
  | "Enter"
  | "Backspace"
  | "Delete"
  | "Insert"
  | "Home"
  | "End"
  | "PageUp"
  | "PageDown"
  | "Minus"
  | "Equal"
  | "BracketLeft"
  | "BracketRight"
  | "Backslash"
  | "Semicolon"
  | "Quote"
  | "Backquote"
  | "Comma"
  | "Period"
  | "Slash"
  | "Hangul"
  | "Hanja"
  | "Pause";

const KEY_CODE_SET: ReadonlySet<string> = new Set<KeyCode>([
  "KeyA",
  "KeyB",
  "KeyC",
  "KeyD",
  "KeyE",
  "KeyF",
  "KeyG",
  "KeyH",
  "KeyI",
  "KeyJ",
  "KeyK",
  "KeyL",
  "KeyM",
  "KeyN",
  "KeyO",
  "KeyP",
  "KeyQ",
  "KeyR",
  "KeyS",
  "KeyT",
  "KeyU",
  "KeyV",
  "KeyW",
  "KeyX",
  "KeyY",
  "KeyZ",
  "Digit0",
  "Digit1",
  "Digit2",
  "Digit3",
  "Digit4",
  "Digit5",
  "Digit6",
  "Digit7",
  "Digit8",
  "Digit9",
  "F1",
  "F2",
  "F3",
  "F4",
  "F5",
  "F6",
  "F7",
  "F8",
  "F9",
  "F10",
  "F11",
  "F12",
  "ArrowUp",
  "ArrowDown",
  "ArrowLeft",
  "ArrowRight",
  "ControlLeft",
  "ControlRight",
  "AltLeft",
  "AltRight",
  "MetaLeft",
  "MetaRight",
  "ShiftLeft",
  "ShiftRight",
  "CapsLock",
  "Space",
  "Escape",
  "Tab",
  "Enter",
  "Backspace",
  "Delete",
  "Insert",
  "Home",
  "End",
  "PageUp",
  "PageDown",
  "Minus",
  "Equal",
  "BracketLeft",
  "BracketRight",
  "Backslash",
  "Semicolon",
  "Quote",
  "Backquote",
  "Comma",
  "Period",
  "Slash",
  "Hangul",
  "Hanja",
  "Pause",
]);

export type MouseButton = "Left" | "Right" | "Middle";

export interface DisplayInfo {
  id: number;
  name: string;
  width: number;
  height: number;
  origin_x: number;
  origin_y: number;
  scale_factor: number;
  is_primary: boolean;
}

export interface DirEntryInfo {
  name: string;
  is_dir: boolean;
  size_bytes: number;
  modified_unix: number;
}

export interface ClipboardMessage {
  text: string;
  sha256_hex: string;
}

export type FileControlMessage =
  | { action: "ListDir"; path: string | null }
  | { action: "DirEntries"; path: string; entries: DirEntryInfo[] }
  | {
      action: "UploadStart";
      transfer_id: number;
      filename: string;
      total_bytes: number;
      sha256_hex: string;
    }
  | { action: "DownloadRequest"; transfer_id: number; path: string }
  | {
      action: "DownloadStart";
      transfer_id: number;
      filename: string;
      total_bytes: number;
      sha256_hex: string;
    }
  | { action: "WindowCredit"; transfer_id: number; credits: number }
  | { action: "TransferCancel"; transfer_id: number }
  | { action: "TransferComplete"; transfer_id: number }
  | { action: "TransferError"; transfer_id: number; reason: string };

export type FitMode = "Fit" | "Fill" | "Actual";

export interface QualityStats {
  bitrate_kbps: number;
  fps: number;
  rtt_ms: number;
  packet_loss_pct: number;
  codec: string;
}

export type ControlMessage =
  | { type: "Hello"; client_name: string; preferred_codec: string | null }
  | { type: "DisplayList"; displays: DisplayInfo[]; active_display_id: number }
  | { type: "SelectDisplay"; display_id: number }
  | { type: "SetFitMode"; mode: FitMode }
  | { type: "RequestKeyframe" }
  | ({ type: "QualityStats" } & QualityStats)
  | ({ type: "Clipboard" } & ClipboardMessage)
  | ({ type: "FileControl" } & FileControlMessage)
  | { type: "ErrorNotice"; code: string; message: string };

export type InputEvent =
  | { type: "Key"; code: KeyCode; pressed: boolean }
  | { type: "MouseMoveAbs"; x: number; y: number }
  | { type: "MouseMoveRel"; dx: number; dy: number }
  | { type: "MouseButton"; button: MouseButton; pressed: boolean }
  | { type: "Scroll"; dx: number; dy: number }
  | { type: "ReleaseAll" };

export type SignalClientMessage =
  | { type: "offer"; sdp: string }
  | { type: "ice"; candidate: string };

export type SignalServerMessage =
  | { type: "answer"; sdp: string }
  | { type: "ice"; candidate: string }
  | { type: "error"; message: string };

export interface FileChunkFrameInput {
  transferId: bigint | number;
  seq: bigint | number;
  flags: number;
  payload: Uint8Array;
}

export interface FileChunkFrame {
  transferId: bigint;
  seq: bigint;
  flags: number;
  payload: Uint8Array;
}

const MAGIC_0 = 0x4a; // 'J'
const MAGIC_1 = 0x48; // 'H'
const MAGIC_2 = 0x46; // 'F'

const textEncoder = new TextEncoder();

export function encodeControl(msg: ControlMessage): string {
  return JSON.stringify({
    v: PROTOCOL_VERSION,
    ...msg,
  });
}

export function decodeControl(raw: string): ControlMessage {
  const parsed: unknown = JSON.parse(raw);
  if (!isRecord(parsed)) {
    throw new Error("Control message must be a JSON object");
  }
  const version = parsed.v;
  if (version !== PROTOCOL_VERSION) {
    throw new Error(`Unsupported protocol version: ${String(version)}`);
  }
  const type = parsed.type;
  if (typeof type !== "string") {
    throw new Error("Control message missing string type");
  }

  switch (type) {
    case "Hello":
      return {
        type,
        client_name: expectString(parsed.client_name, "client_name"),
        preferred_codec:
          parsed.preferred_codec === null || parsed.preferred_codec === undefined
            ? null
            : expectString(parsed.preferred_codec, "preferred_codec"),
      };
    case "DisplayList":
      if (!Array.isArray(parsed.displays)) {
        throw new Error("DisplayList.displays must be an array");
      }
      return {
        type,
        displays: parsed.displays as DisplayInfo[],
        active_display_id: expectNumber(parsed.active_display_id, "active_display_id"),
      };
    case "SelectDisplay":
      return { type, display_id: expectNumber(parsed.display_id, "display_id") };
    case "SetFitMode":
      if (parsed.mode !== "Fit" && parsed.mode !== "Fill" && parsed.mode !== "Actual") {
        throw new Error("Invalid FitMode");
      }
      return { type, mode: parsed.mode };
    case "RequestKeyframe":
      return { type };
    case "QualityStats":
      return {
        type,
        bitrate_kbps: expectNumber(parsed.bitrate_kbps, "bitrate_kbps"),
        fps: expectNumber(parsed.fps, "fps"),
        rtt_ms: expectNumber(parsed.rtt_ms, "rtt_ms"),
        packet_loss_pct: expectNumber(parsed.packet_loss_pct, "packet_loss_pct"),
        codec: expectString(parsed.codec, "codec"),
      };
    case "Clipboard":
      return {
        type,
        text: expectString(parsed.text, "text"),
        sha256_hex: expectString(parsed.sha256_hex, "sha256_hex"),
      };
    case "FileControl":
      return { type, ...decodeFileControlFields(parsed) };
    case "ErrorNotice":
      return {
        type,
        code: expectString(parsed.code, "code"),
        message: expectString(parsed.message, "message"),
      };
    default:
      throw new Error(`Unknown control message type: ${type}`);
  }
}

function decodeFileControlFields(parsed: Record<string, unknown>): FileControlMessage {
  const action = parsed.action;
  if (typeof action !== "string") {
    throw new Error("FileControl message missing string action");
  }
  switch (action) {
    case "ListDir":
      return {
        action,
        path: parsed.path === null || parsed.path === undefined ? null : expectString(parsed.path, "path"),
      };
    case "DirEntries":
      if (!Array.isArray(parsed.entries)) {
        throw new Error("DirEntries.entries must be an array");
      }
      return {
        action,
        path: expectString(parsed.path, "path"),
        entries: parsed.entries as DirEntryInfo[],
      };
    case "UploadStart":
      return {
        action,
        transfer_id: expectNumber(parsed.transfer_id, "transfer_id"),
        filename: expectString(parsed.filename, "filename"),
        total_bytes: expectNumber(parsed.total_bytes, "total_bytes"),
        sha256_hex: expectString(parsed.sha256_hex, "sha256_hex"),
      };
    case "DownloadRequest":
      return {
        action,
        transfer_id: expectNumber(parsed.transfer_id, "transfer_id"),
        path: expectString(parsed.path, "path"),
      };
    case "DownloadStart":
      return {
        action,
        transfer_id: expectNumber(parsed.transfer_id, "transfer_id"),
        filename: expectString(parsed.filename, "filename"),
        total_bytes: expectNumber(parsed.total_bytes, "total_bytes"),
        sha256_hex: expectString(parsed.sha256_hex, "sha256_hex"),
      };
    case "WindowCredit":
      return {
        action,
        transfer_id: expectNumber(parsed.transfer_id, "transfer_id"),
        credits: expectNumber(parsed.credits, "credits"),
      };
    case "TransferCancel":
      return { action, transfer_id: expectNumber(parsed.transfer_id, "transfer_id") };
    case "TransferComplete":
      return { action, transfer_id: expectNumber(parsed.transfer_id, "transfer_id") };
    case "TransferError":
      return {
        action,
        transfer_id: expectNumber(parsed.transfer_id, "transfer_id"),
        reason: expectString(parsed.reason, "reason"),
      };
    default:
      throw new Error(`Unknown FileControl action: ${action}`);
  }
}

export function encodeInput(event: InputEvent): string {
  return JSON.stringify(event);
}

export function encodeFileChunkFrame(frame: FileChunkFrameInput): Uint8Array {
  if (frame.payload.byteLength > MAX_FILE_CHUNK_BYTES) {
    throw new Error(`File chunk payload too large: ${frame.payload.byteLength}`);
  }
  const buf = new Uint8Array(FILE_FRAME_HEADER_LEN + frame.payload.byteLength);
  buf[0] = MAGIC_0;
  buf[1] = MAGIC_1;
  buf[2] = MAGIC_2;
  buf[3] = frame.flags & 0xff;
  const view = new DataView(buf.buffer, buf.byteOffset, buf.byteLength);
  view.setBigUint64(4, toU64BigInt(frame.transferId), false);
  view.setBigUint64(12, toU64BigInt(frame.seq), false);
  view.setUint32(20, frame.payload.byteLength, false);
  buf.set(frame.payload, FILE_FRAME_HEADER_LEN);
  return buf;
}

export function decodeFileChunkFrame(input: Uint8Array | ArrayBuffer): FileChunkFrame {
  const bytes = input instanceof ArrayBuffer ? new Uint8Array(input) : input;
  if (bytes.byteLength < FILE_FRAME_HEADER_LEN) {
    throw new Error(`FileChunkFrame too short: ${bytes.byteLength}`);
  }
  if (bytes[0] !== MAGIC_0 || bytes[1] !== MAGIC_1 || bytes[2] !== MAGIC_2) {
    throw new Error("FileChunkFrame invalid magic header");
  }
  const flags = bytes[3] ?? 0;
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const transferId = view.getBigUint64(4, false);
  const seq = view.getBigUint64(12, false);
  const payloadLen = view.getUint32(20, false);

  if (payloadLen > MAX_FILE_CHUNK_BYTES) {
    throw new Error(`FileChunkFrame payload exceeds limit: ${payloadLen}`);
  }
  const remaining = bytes.byteLength - FILE_FRAME_HEADER_LEN;
  if (remaining !== payloadLen) {
    throw new Error(`FileChunkFrame length mismatch: header=${payloadLen}, actual=${remaining}`);
  }
  return {
    transferId,
    seq,
    flags,
    payload: bytes.slice(FILE_FRAME_HEADER_LEN),
  };
}

export function domCodeToKeyCode(code: string): KeyCode | null {
  if (code === "Lang1" || code === "HangulMode") {
    return "Hangul";
  }
  if (code === "Lang2" || code === "HanjaMode") {
    return "Hanja";
  }
  return KEY_CODE_SET.has(code) ? (code as KeyCode) : null;
}

export async function sha256Hex(data: Uint8Array | string): Promise<string> {
  const raw = typeof data === "string" ? textEncoder.encode(data) : data;
  // Copy into a dedicated ArrayBuffer to satisfy strict DOM BufferSource typing.
  const copy = new Uint8Array(raw.byteLength);
  copy.set(raw);
  const digest = await globalThis.crypto.subtle.digest("SHA-256", copy.buffer);
  const bytes = new Uint8Array(digest);
  let hex = "";
  for (let i = 0; i < bytes.length; i += 1) {
    hex += (bytes[i] ?? 0).toString(16).padStart(2, "0");
  }
  return hex;
}

export function utf8ByteLength(text: string): number {
  return textEncoder.encode(text).byteLength;
}

function toU64BigInt(value: bigint | number): bigint {
  const big = typeof value === "bigint" ? value : BigInt(Math.trunc(value));
  if (big < 0n || big > 0xffff_ffff_ffff_ffffn) {
    throw new Error(`Value out of u64 range: ${big.toString()}`);
  }
  return big;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

function expectString(value: unknown, field: string): string {
  if (typeof value !== "string") {
    throw new Error(`Expected string for ${field}`);
  }
  return value;
}

function expectNumber(value: unknown, field: string): number {
  if (typeof value !== "number" || !Number.isFinite(value)) {
    throw new Error(`Expected finite number for ${field}`);
  }
  return value;
}
