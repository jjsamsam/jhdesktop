import { describe, expect, test, vi } from "vitest";
import {
  clearCredentials,
  extractPairCodeFromSearch,
  IOS_PWA_PAIRING_GUIDE_KO,
  isIosSafariNonStandalone,
  loadCredentials,
  saveCredentials,
  type StorageLike,
} from "../auth";
import { ClipboardController } from "../clipboard";
import { FileTransferClient, type FileTransferTransport } from "../files";
import {
  decodeControl,
  decodeFileChunkFrame,
  encodeControl,
  encodeFileChunkFrame,
  FILE_FLAG_LAST_CHUNK,
  FILE_FRAME_HEADER_LEN,
  MAX_CLIPBOARD_BYTES,
  MAX_FILE_CHUNK_BYTES,
  PROTOCOL_VERSION,
  sha256Hex,
  UPLOAD_CHUNK_BYTES,
  type ControlMessage,
  type InputEvent,
} from "../protocol";
import { buildSignalWsUrl, ReconnectBackoff } from "../rtc";
import {
  registerReleaseLifecycleListeners,
  ShortcutBarController,
  type LifecycleEventTarget,
  type VisibilityDocumentTarget,
} from "../shortcut_bar";
import { mapViewportPointToNormalized, TouchController } from "../touch";

function createMemoryStorage(): StorageLike {
  const map = new Map<string, string>();
  return {
    getItem: (key) => map.get(key) ?? null,
    setItem: (key, value) => {
      map.set(key, value);
    },
    removeItem: (key) => {
      map.delete(key);
    },
  };
}

describe("protocol codec parity with jhdesk-core", () => {
  test("FileChunkFrame binary codec matches jhdesk-core 24-byte header layout", () => {
    expect(FILE_FRAME_HEADER_LEN).toBe(24);
    expect(MAX_FILE_CHUNK_BYTES).toBe(65_536);
    expect(UPLOAD_CHUNK_BYTES).toBe(32_768);

    const payload = new Uint8Array(MAX_FILE_CHUNK_BYTES);
    for (let i = 0; i < payload.length; i += 1) {
      payload[i] = i % 251;
    }

    const encoded = encodeFileChunkFrame({
      transferId: 0x0102_0304_0506_0708n,
      seq: 0x1112_1314_1516_1718n,
      flags: FILE_FLAG_LAST_CHUNK,
      payload,
    });

    expect(encoded.byteLength).toBe(24 + MAX_FILE_CHUNK_BYTES);
    expect(String.fromCharCode(encoded[0]!, encoded[1]!, encoded[2]!)).toBe("JHF");
    expect(encoded[3]).toBe(0x01);
    expect(Array.from(encoded.slice(4, 12))).toEqual([1, 2, 3, 4, 5, 6, 7, 8]);
    expect(Array.from(encoded.slice(12, 20))).toEqual([0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18]);
    expect(Array.from(encoded.slice(20, 24))).toEqual([0x00, 0x01, 0x00, 0x00]);

    const decoded = decodeFileChunkFrame(encoded);
    expect(decoded.transferId).toBe(0x0102_0304_0506_0708n);
    expect(decoded.seq).toBe(0x1112_1314_1516_1718n);
    expect(decoded.flags).toBe(FILE_FLAG_LAST_CHUNK);
    expect(decoded.payload).toEqual(payload);

    // Empty payload
    const empty = encodeFileChunkFrame({
      transferId: 7,
      seq: 0,
      flags: FILE_FLAG_LAST_CHUNK,
      payload: new Uint8Array(),
    });
    expect(empty.byteLength).toBe(24);
    expect(decodeFileChunkFrame(empty).payload.byteLength).toBe(0);

    // Validation failures
    expect(() => decodeFileChunkFrame(new Uint8Array(23))).toThrow();
    const badMagic = encoded.slice(0, 24);
    badMagic[0] = 0x42;
    expect(() => decodeFileChunkFrame(badMagic)).toThrow();
    expect(() =>
      encodeFileChunkFrame({
        transferId: 1,
        seq: 0,
        flags: 0,
        payload: new Uint8Array(MAX_FILE_CHUNK_BYTES + 1),
      }),
    ).toThrow();
    const oversizedHeader = new Uint8Array(24);
    oversizedHeader.set([0x4a, 0x48, 0x46, 0x00]);
    new DataView(oversizedHeader.buffer).setUint32(20, MAX_FILE_CHUNK_BYTES + 1, false);
    expect(() => decodeFileChunkFrame(oversizedHeader)).toThrow();
    const lengthMismatch = new Uint8Array(24 + 9);
    lengthMismatch.set([0x4a, 0x48, 0x46, 0x00]);
    new DataView(lengthMismatch.buffer).setUint32(20, 10, false);
    expect(() => decodeFileChunkFrame(lengthMismatch)).toThrow();
  });

  test("ControlMessage envelope encodes v=1 and flattened serde tags", () => {
    const upload: ControlMessage = {
      type: "FileControl",
      action: "UploadStart",
      transfer_id: 42,
      filename: "photo.png",
      total_bytes: 1234,
      sha256_hex: "abcdef",
    };
    const rawUpload = JSON.parse(encodeControl(upload)) as Record<string, unknown>;
    expect(rawUpload).toEqual({
      v: PROTOCOL_VERSION,
      type: "FileControl",
      action: "UploadStart",
      transfer_id: 42,
      filename: "photo.png",
      total_bytes: 1234,
      sha256_hex: "abcdef",
    });
    expect(decodeControl(JSON.stringify(rawUpload))).toEqual(upload);

    const clip: ControlMessage = {
      type: "Clipboard",
      text: "안녕하세요",
      sha256_hex: "deadbeef",
    };
    expect(decodeControl(encodeControl(clip))).toEqual(clip);

    const keyframe: ControlMessage = { type: "RequestKeyframe" };
    expect(JSON.parse(encodeControl(keyframe))).toEqual({ v: 1, type: "RequestKeyframe" });
    expect(decodeControl(encodeControl(keyframe))).toEqual(keyframe);

    expect(() => decodeControl('{"v":2,"type":"RequestKeyframe"}')).toThrow();
    expect(() => decodeControl('{"type":"RequestKeyframe"}')).toThrow();
  });
});

describe("TouchController", () => {
  test("VirtualTrackpad emits relative move, 1-finger left click, 2-finger right click, and 2-finger scroll", () => {
    const events: InputEvent[] = [];
    const ctrl = new TouchController({
      mode: "trackpad",
      trackpadSensitivity: 2.0,
      scrollSensitivity: 1.5,
      emit: (event) => events.push(event),
    });
    const rect = { left: 0, top: 0, width: 400, height: 800 };

    // 1-finger drag -> relative cursor move
    ctrl.onTouchStart([{ id: 1, clientX: 100, clientY: 100 }], 0, rect);
    ctrl.onTouchMove([{ id: 1, clientX: 115, clientY: 105 }], 20, rect);
    ctrl.onTouchEnd([], [{ id: 1, clientX: 115, clientY: 105 }], 40, rect);
    expect(events).toEqual([{ type: "MouseMoveRel", dx: 30, dy: 10 }]);

    // 1-finger tap -> left click
    events.length = 0;
    ctrl.onTouchStart([{ id: 2, clientX: 120, clientY: 120 }], 100, rect);
    ctrl.onTouchEnd([], [{ id: 2, clientX: 122, clientY: 121 }], 180, rect);
    expect(events).toEqual([
      { type: "MouseButton", button: "Left", pressed: true },
      { type: "MouseButton", button: "Left", pressed: false },
    ]);

    // Double-tap-and-hold drag -> Left down, moves, Left up
    events.length = 0;
    ctrl.onTouchStart([{ id: 3, clientX: 120, clientY: 120 }], 300, rect);
    ctrl.onTouchMove([{ id: 3, clientX: 140, clientY: 130 }], 360, rect);
    ctrl.onTouchEnd([], [{ id: 3, clientX: 140, clientY: 130 }], 420, rect);
    expect(events).toEqual([
      { type: "MouseButton", button: "Left", pressed: true },
      { type: "MouseMoveRel", dx: 40, dy: 20 },
      { type: "MouseButton", button: "Left", pressed: false },
    ]);

    // 2-finger tap -> right click
    events.length = 0;
    ctrl.onTouchStart(
      [
        { id: 4, clientX: 100, clientY: 200 },
        { id: 5, clientX: 160, clientY: 200 },
      ],
      1000,
      rect,
    );
    ctrl.onTouchEnd(
      [],
      [
        { id: 4, clientX: 102, clientY: 201 },
        { id: 5, clientX: 161, clientY: 201 },
      ],
      1090,
      rect,
    );
    expect(events).toEqual([
      { type: "MouseButton", button: "Right", pressed: true },
      { type: "MouseButton", button: "Right", pressed: false },
    ]);

    // 2-finger drag -> scroll
    events.length = 0;
    ctrl.onTouchStart(
      [
        { id: 6, clientX: 100, clientY: 200 },
        { id: 7, clientX: 160, clientY: 200 },
      ],
      1500,
      rect,
    );
    ctrl.onTouchMove(
      [
        { id: 6, clientX: 100, clientY: 220 },
        { id: 7, clientX: 160, clientY: 220 },
      ],
      1530,
      rect,
    );
    ctrl.onTouchEnd(
      [],
      [
        { id: 6, clientX: 100, clientY: 220 },
        { id: 7, clientX: 160, clientY: 220 },
      ],
      1560,
      rect,
    );
    expect(events).toEqual([{ type: "Scroll", dx: 0, dy: 30 }]);

    // Cancel during double-tap drag releases held left button
    events.length = 0;
    ctrl.onTouchStart([{ id: 8, clientX: 50, clientY: 50 }], 2000, rect);
    ctrl.onTouchEnd([], [{ id: 8, clientX: 50, clientY: 50 }], 2050, rect);
    events.length = 0;
    ctrl.onTouchStart([{ id: 9, clientX: 50, clientY: 50 }], 2150, rect);
    ctrl.onTouchMove([{ id: 9, clientX: 70, clientY: 60 }], 2180, rect);
    ctrl.onTouchCancel();
    expect(events.at(-1)).toEqual({ type: "MouseButton", button: "Left", pressed: false });
  });

  test("DirectTouch inverse-maps zoomed/panned coordinates accurately into [0, 1]", () => {
    // Pure coordinate mapping with zoom + pan + letterbox
    const mapped = mapViewportPointToNormalized({
      clientX: 250,
      clientY: 200,
      rectLeft: 50,
      rectTop: 40,
      rectWidth: 400,
      rectHeight: 200,
      transform: { scale: 2, offsetX: -100, offsetY: -40 },
    });
    // u = (250 - 50 - (-100)) / 2 = 150 -> 150 / 400 = 0.375
    // v = (200 - 40 - (-40)) / 2 = 100 -> 100 / 200 = 0.5
    expect(mapped.x).toBeCloseTo(0.375, 5);
    expect(mapped.y).toBeCloseTo(0.5, 5);

    // Letterboxed Fit mode: 16:9 video in 400x400 square -> content height 225, y offset 87.5
    const fitMapped = mapViewportPointToNormalized({
      clientX: 200,
      clientY: 200,
      rectLeft: 0,
      rectTop: 0,
      rectWidth: 400,
      rectHeight: 400,
      transform: { scale: 1, offsetX: 0, offsetY: 0 },
      videoWidth: 1600,
      videoHeight: 900,
      fitMode: "Fit",
    });
    expect(fitMapped.x).toBeCloseTo(0.5, 5);
    expect(fitMapped.y).toBeCloseTo(0.5, 5);

    // Interactive pinch-to-zoom + pan + tap
    const events: InputEvent[] = [];
    const ctrl = new TouchController({
      mode: "direct",
      emit: (event) => events.push(event),
    });
    const rect = { left: 0, top: 0, width: 400, height: 200 };

    // Pinch centered at (200, 100) doubling finger distance from 100 to 200
    ctrl.onTouchStart(
      [
        { id: 1, clientX: 150, clientY: 100 },
        { id: 2, clientX: 250, clientY: 100 },
      ],
      0,
      rect,
    );
    ctrl.onTouchMove(
      [
        { id: 1, clientX: 100, clientY: 100 },
        { id: 2, clientX: 300, clientY: 100 },
      ],
      40,
      rect,
    );
    ctrl.onTouchEnd([], [], 80, rect);

    const t = ctrl.getTransform();
    expect(t.scale).toBeCloseTo(2, 4);
    expect(t.offsetX).toBeCloseTo(-200, 4);
    expect(t.offsetY).toBeCloseTo(-100, 4);

    // Tap at screen (300, 150): u = (300 - (-200)) / 2 = 250 -> 250/400 = 0.625
    // v = (150 - (-100)) / 2 = 125 -> 125/200 = 0.625
    ctrl.onTouchStart([{ id: 3, clientX: 300, clientY: 150 }], 200, rect);
    ctrl.onTouchEnd([], [{ id: 3, clientX: 300, clientY: 150 }], 260, rect);

    expect(events[0]?.type).toBe("MouseMoveAbs");
    if (events[0]?.type === "MouseMoveAbs") {
      expect(events[0].x).toBeCloseTo(0.625, 4);
      expect(events[0].y).toBeCloseTo(0.625, 4);
    }
    expect(events[1]).toEqual({ type: "MouseButton", button: "Left", pressed: true });
    expect(events[2]).toEqual({ type: "MouseButton", button: "Left", pressed: false });
  });
});

describe("ShortcutBarController", () => {
  test("ShortcutBar sticky modifier auto-releases after next key tap and releases all on backgrounding", () => {
    const events: InputEvent[] = [];
    const bar = new ShortcutBarController((event) => events.push(event));

    // Toggle Cmd + Shift sticky on
    bar.toggleModifier("MetaLeft");
    bar.toggleModifier("ShiftLeft");
    expect(bar.getActiveModifiers().has("MetaLeft")).toBe(true);
    expect(bar.getActiveModifiers().has("ShiftLeft")).toBe(true);

    // Explicit untoggle of Shift before next key
    bar.toggleModifier("ShiftLeft");
    expect(bar.getActiveModifiers().has("ShiftLeft")).toBe(false);

    // Next non-modifier key tap presses/releases key, then auto-releases Cmd
    bar.tapKey("KeyC");
    expect(events).toEqual([
      { type: "Key", code: "MetaLeft", pressed: true },
      { type: "Key", code: "ShiftLeft", pressed: true },
      { type: "Key", code: "ShiftLeft", pressed: false },
      { type: "Key", code: "KeyC", pressed: true },
      { type: "Key", code: "KeyC", pressed: false },
      { type: "Key", code: "MetaLeft", pressed: false },
    ]);
    expect(bar.getActiveModifiers().size).toBe(0);

    // Hangul key works and backgrounding emits ReleaseAll
    events.length = 0;
    bar.toggleModifier("ControlLeft");
    bar.handleVisibilityChange(true);
    expect(bar.getActiveModifiers().size).toBe(0);
    expect(events).toEqual([
      { type: "Key", code: "ControlLeft", pressed: true },
      { type: "ReleaseAll" },
    ]);

    events.length = 0;
    bar.tapKey("Hangul");
    expect(events).toEqual([
      { type: "Key", code: "Hangul", pressed: true },
      { type: "Key", code: "Hangul", pressed: false },
    ]);

    events.length = 0;
    bar.toggleModifier("AltLeft");
    bar.handleDisconnect();
    expect(bar.getActiveModifiers().size).toBe(0);
    expect(events.at(-1)).toEqual({ type: "ReleaseAll" });
  });

  test("window blur, pagehide, and visibilitychange release held modifiers", () => {
    const createTarget = () => {
      const listeners = new Map<string, Set<() => void>>();
      const target: LifecycleEventTarget & { dispatch: (type: string) => void } = {
        addEventListener(type, listener) {
          let set = listeners.get(type);
          if (!set) {
            set = new Set();
            listeners.set(type, set);
          }
          set.add(listener);
        },
        removeEventListener(type, listener) {
          listeners.get(type)?.delete(listener);
        },
        dispatch(type) {
          for (const listener of listeners.get(type) ?? []) {
            listener();
          }
        },
      };
      return target;
    };

    const win = createTarget();
    const docBase = createTarget();
    let hidden = false;
    const doc: VisibilityDocumentTarget & { dispatch: (type: string) => void } = {
      get hidden() {
        return hidden;
      },
      addEventListener: (t, l) => docBase.addEventListener(t, l),
      removeEventListener: (t, l) => docBase.removeEventListener(t, l),
      dispatch: (t) => docBase.dispatch(t),
    };

    const events: InputEvent[] = [];
    const bar = new ShortcutBarController((event) => events.push(event));
    const detach = registerReleaseLifecycleListeners(win, doc, () => bar);

    // Cmd+Tab / Split View blur releases held modifier immediately
    bar.toggleModifier("MetaLeft");
    win.dispatch("blur");
    expect(bar.getActiveModifiers().size).toBe(0);
    expect(events.at(-1)).toEqual({ type: "ReleaseAll" });

    // pagehide releases held modifier
    bar.toggleModifier("ShiftLeft");
    win.dispatch("pagehide");
    expect(bar.getActiveModifiers().size).toBe(0);
    expect(events.at(-1)).toEqual({ type: "ReleaseAll" });

    // visibilitychange releases only when hidden
    events.length = 0;
    bar.toggleModifier("ControlLeft");
    hidden = false;
    doc.dispatch("visibilitychange");
    expect(bar.getActiveModifiers().has("ControlLeft")).toBe(true);
    hidden = true;
    doc.dispatch("visibilitychange");
    expect(bar.getActiveModifiers().size).toBe(0);
    expect(events.at(-1)).toEqual({ type: "ReleaseAll" });

    detach();
    events.length = 0;
    bar.toggleModifier("AltLeft");
    win.dispatch("blur");
    expect(bar.getActiveModifiers().has("AltLeft")).toBe(true);
    expect(events).toEqual([{ type: "Key", code: "AltLeft", pressed: true }]);
  });
});

describe("ReconnectBackoff and auth helpers", () => {
  test("Reconnect backoff caps delay and resets after successful connection", () => {
    const backoff = new ReconnectBackoff({ baseMs: 500, maxMs: 4000, factor: 2 });
    expect(backoff.nextDelayMs()).toBe(500);
    expect(backoff.nextDelayMs()).toBe(1000);
    expect(backoff.nextDelayMs()).toBe(2000);
    expect(backoff.nextDelayMs()).toBe(4000);
    expect(backoff.nextDelayMs()).toBe(4000);

    backoff.reset();
    expect(backoff.nextDelayMs()).toBe(500);

    expect(
      buildSignalWsUrl("tok+/=", { protocol: "https:", host: "mac.tail.ts.net:8443" }),
    ).toBe("wss://mac.tail.ts.net:8443/api/v1/signal/ws?token=tok%2B%2F%3D");
  });

  test("detects non-standalone iOS Safari and scopes credentials by origin", () => {
    const iosSafariUa =
      "Mozilla/5.0 (iPhone; CPU iPhone OS 17_4 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.4 Mobile/15E148 Safari/604.1";
    expect(isIosSafariNonStandalone(iosSafariUa, 5, false)).toBe(true);
    expect(isIosSafariNonStandalone(iosSafariUa, 5, true)).toBe(false);
    expect(
      isIosSafariNonStandalone(
        "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 Chrome/124.0 Mobile Safari/537.36",
        5,
        false,
      ),
    ).toBe(false);
    expect(IOS_PWA_PAIRING_GUIDE_KO).toContain("홈 화면에 추가");

    expect(extractPairCodeFromSearch("?pair=482910")).toBe("482910");
    expect(extractPairCodeFromSearch("?pair=abc1234567")).toBe("123456");

    const storage = createMemoryStorage();
    saveCredentials(
      "https://mac-a.ts.net",
      { deviceId: "d1", token: "t1", hostName: "mac-a" },
      storage,
    );
    expect(loadCredentials("https://mac-a.ts.net", storage)).toEqual({
      deviceId: "d1",
      token: "t1",
      hostName: "mac-a",
    });
    expect(loadCredentials("https://mac-b.ts.net", storage)).toBeNull();
    clearCredentials("https://mac-a.ts.net", storage);
    expect(loadCredentials("https://mac-a.ts.net", storage)).toBeNull();
  });
});

describe("FileTransferClient and ClipboardController", () => {
  test("uploads at 32 KiB chunks with credits and downloads up to 64 KiB with SHA-256 verification", async () => {
    const sentControl: ControlMessage[] = [];
    const sentBinary: Uint8Array[] = [];
    const downloads: Array<{ filename: string; bytes: Uint8Array }> = [];

    const transport: FileTransferTransport = {
      sendControl: (msg) => {
        sentControl.push(msg);
        return true;
      },
      sendBinary: (frame) => {
        sentBinary.push(frame);
      },
      waitForBufferLow: async () => {},
      onDownloadReady: (filename, bytes) => downloads.push({ filename, bytes }),
    };

    const client = new FileTransferClient(transport);

    // Upload 70 KiB -> chunks: 32 KiB, 32 KiB, 6 KiB
    const uploadBytes = new Uint8Array(70_000);
    for (let i = 0; i < uploadBytes.length; i += 1) {
      uploadBytes[i] = i % 256;
    }
    const uploadPromise = client.uploadFile("folder/demo.bin", uploadBytes);
    await vi.waitFor(() => expect(sentBinary.length).toBe(3));

    const startMsg = sentControl[0];
    expect(startMsg?.type).toBe("FileControl");
    if (startMsg?.type === "FileControl" && startMsg.action === "UploadStart") {
      expect(startMsg.filename).toBe("demo.bin");
      expect(startMsg.total_bytes).toBe(70_000);
      expect(startMsg.sha256_hex).toBe(await sha256Hex(uploadBytes));
      client.handleControl({ action: "TransferComplete", transfer_id: startMsg.transfer_id });
    }
    await uploadPromise;

    const decodedChunks = sentBinary.map((b) => decodeFileChunkFrame(b));
    expect(decodedChunks.map((c) => c.payload.byteLength)).toEqual([32_768, 32_768, 4_464]);
    expect(decodedChunks[2]?.flags).toBe(FILE_FLAG_LAST_CHUNK);

    // Download 65_536 + 100 bytes with SHA-256 verification and WindowCredit feedback
    sentControl.length = 0;
    const dlBytes = new Uint8Array(65_636);
    for (let i = 0; i < dlBytes.length; i += 1) {
      dlBytes[i] = (i * 7) % 256;
    }
    const dlHash = await sha256Hex(dlBytes);
    const dlId = client.requestDownload("remote/test.dat");
    const dlReq = sentControl[0];
    expect(dlReq).toEqual({
      type: "FileControl",
      action: "DownloadRequest",
      transfer_id: dlId,
      path: "remote/test.dat",
    });

    client.handleControl({
      action: "DownloadStart",
      transfer_id: dlId,
      filename: "test.dat",
      total_bytes: dlBytes.byteLength,
      sha256_hex: dlHash,
    });
    await client.handleBinaryFrame(
      encodeFileChunkFrame({
        transferId: dlId,
        seq: 0,
        flags: 0,
        payload: dlBytes.slice(0, 65_536),
      }),
    );
    expect(sentControl.at(-1)).toEqual({
      type: "FileControl",
      action: "WindowCredit",
      transfer_id: dlId,
      credits: 1,
    });

    await client.handleBinaryFrame(
      encodeFileChunkFrame({
        transferId: dlId,
        seq: 1,
        flags: FILE_FLAG_LAST_CHUNK,
        payload: dlBytes.slice(65_536),
      }),
    );
    expect(downloads).toHaveLength(1);
    expect(downloads[0]?.filename).toBe("test.dat");
    expect(downloads[0]?.bytes).toEqual(dlBytes);
  });

  test("ClipboardController enforces 10 MiB limit and prevents echo of remote updates", async () => {
    const sent: ControlMessage[] = [];
    const clip = new ClipboardController({
      sendControl: (msg) => {
        sent.push(msg);
        return true;
      },
    });

    const remoteText = "원격 클립보드 텍스트";
    clip.onRemoteClipboard({
      text: remoteText,
      sha256_hex: await sha256Hex(remoteText),
    });
    expect(clip.getLastRemoteText()).toBe(remoteText);

    // Sending identical text back is suppressed
    const echoResult = await clip.sendTextToRemote(remoteText);
    expect(echoResult.ok).toBe(true);
    expect(sent).toHaveLength(0);

    // New text sends Clipboard control message with SHA-256
    const localResult = await clip.sendTextToRemote("로컬 텍스트");
    expect(localResult.ok).toBe(true);
    expect(sent).toHaveLength(1);
    expect(sent[0]?.type).toBe("Clipboard");

    // > 10 MiB rejected without sending
    const tooBig = "a".repeat(MAX_CLIPBOARD_BYTES + 1);
    const bigResult = await clip.sendTextToRemote(tooBig);
    expect(bigResult.ok).toBe(false);
    expect(sent).toHaveLength(1);
  });

  test("sendControl returning false fails uploads, downloads, and clipboard immediately", async () => {
    const transport: FileTransferTransport = {
      sendControl: () => false,
      sendBinary: () => {
        throw new Error("should not send binary when UploadStart failed");
      },
      waitForBufferLow: async () => {},
      onDownloadReady: () => {},
    };
    const files = new FileTransferClient(transport);
    await expect(files.uploadFile("demo.txt", new Uint8Array([1, 2, 3]))).rejects.toThrow(
      "연결이 아직 열리지 않았습니다.",
    );
    expect(files.getTransfers()[0]?.state).toBe("error");

    const dlId = files.requestDownload("remote/demo.txt");
    expect(files.getTransfers().find((t) => t.transferId === dlId)?.state).toBe("error");

    const clip = new ClipboardController({ sendControl: () => false });
    const clipRes = await clip.sendTextToRemote("hello");
    expect(clipRes).toEqual({
      ok: false,
      message: "연결이 아직 열리지 않았습니다.",
    });
  });

  test("download cancellation before DownloadStart and during sha256 verification prevents resurrection", async () => {
    const sentControl: ControlMessage[] = [];
    const downloads: Array<{ filename: string; bytes: Uint8Array }> = [];
    const transport: FileTransferTransport = {
      sendControl: (msg) => {
        sentControl.push(msg);
        return true;
      },
      sendBinary: () => {},
      waitForBufferLow: async () => {},
      onDownloadReady: (filename, bytes) => downloads.push({ filename, bytes }),
    };

    const client = new FileTransferClient(transport);
    const payload = new Uint8Array([10, 20, 30, 40]);
    const digest = await sha256Hex(payload);

    // Race A: cancel before DownloadStart arrives
    const dl1 = client.requestDownload("a.bin");
    client.cancelTransfer(dl1);
    sentControl.length = 0;

    client.handleControl({
      action: "DownloadStart",
      transfer_id: dl1,
      filename: "a.bin",
      total_bytes: payload.byteLength,
      sha256_hex: digest,
    });
    expect(client.getTransfers().find((t) => t.transferId === dl1)?.state).toBe("cancelled");
    expect(sentControl).toEqual([
      { type: "FileControl", action: "TransferCancel", transfer_id: dl1 },
    ]);

    await client.handleBinaryFrame(
      encodeFileChunkFrame({
        transferId: dl1,
        seq: 0,
        flags: FILE_FLAG_LAST_CHUNK,
        payload,
      }),
    );
    expect(downloads).toHaveLength(0);
    expect(client.getTransfers().find((t) => t.transferId === dl1)?.state).toBe("cancelled");

    // Race B: cancel while awaiting WebCrypto SHA-256 verification
    const dl2 = client.requestDownload("b.bin");
    client.handleControl({
      action: "DownloadStart",
      transfer_id: dl2,
      filename: "b.bin",
      total_bytes: payload.byteLength,
      sha256_hex: digest,
    });

    const origDigest = globalThis.crypto.subtle.digest.bind(globalThis.crypto.subtle);
    let resolveDigest!: (buf: ArrayBuffer) => void;
    const digestSpy = vi
      .spyOn(globalThis.crypto.subtle, "digest")
      .mockImplementation(async (alg, data) => {
        const real = await origDigest(alg, data);
        return await new Promise<ArrayBuffer>((resolve) => {
          resolveDigest = () => resolve(real);
        });
      });

    try {
      const framePromise = client.handleBinaryFrame(
        encodeFileChunkFrame({
          transferId: dl2,
          seq: 0,
          flags: FILE_FLAG_LAST_CHUNK,
          payload,
        }),
      );
      await vi.waitFor(() => expect(resolveDigest).toBeTypeOf("function"));
      client.cancelTransfer(dl2);
      resolveDigest(new ArrayBuffer(0));
      await framePromise;

      expect(downloads).toHaveLength(0);
      expect(client.getTransfers().find((t) => t.transferId === dl2)?.state).toBe("cancelled");
    } finally {
      digestSpy.mockRestore();
    }
  });
});
