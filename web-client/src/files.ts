import {
  decodeFileChunkFrame,
  encodeFileChunkFrame,
  FILE_FLAG_LAST_CHUNK,
  sha256Hex,
  UPLOAD_CHUNK_BYTES,
  type ControlMessage,
  type DirEntryInfo,
  type FileControlMessage,
} from "./protocol";

const INITIAL_UPLOAD_CREDITS = 8;

export interface TransferProgress {
  transferId: number;
  direction: "upload" | "download";
  filename: string;
  bytesTransferred: number;
  totalBytes: number;
  state: "active" | "completed" | "cancelled" | "error";
  error?: string;
}

export interface FileTransferTransport {
  sendControl(msg: ControlMessage): boolean;
  sendBinary(frame: Uint8Array): Promise<void> | void;
  waitForBufferLow(): Promise<void>;
  onDownloadReady(filename: string, bytes: Uint8Array): void;
}

interface ActiveUpload {
  transferId: number;
  credits: number;
  cancelled: boolean;
  errorReason: string | null;
  creditResolvers: Array<() => void>;
  resolveDone: () => void;
  rejectDone: (err: Error) => void;
}

interface ActiveDownload {
  transferId: number;
  filename: string;
  totalBytes: number;
  expectedSha256: string;
  expectedSeq: bigint;
  bytesReceived: number;
  chunks: Uint8Array[];
  cancelled: boolean;
}

export class FileTransferClient {
  private readonly transport: FileTransferTransport;
  private nextTransferId = 1;
  private currentDir = "";
  private entries: DirEntryInfo[] = [];

  private readonly uploads = new Map<number, ActiveUpload>();
  private readonly downloads = new Map<number, ActiveDownload>();
  private readonly pendingDownloads = new Set<number>();
  private readonly cancelledDownloads = new Set<number>();
  private readonly progressById = new Map<number, TransferProgress>();
  private readonly listeners = new Set<() => void>();

  constructor(transport: FileTransferTransport) {
    this.transport = transport;
  }

  subscribe(listener: () => void): () => void {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  getCurrentDir(): string {
    return this.currentDir;
  }

  getEntries(): readonly DirEntryInfo[] {
    return this.entries;
  }

  getTransfers(): TransferProgress[] {
    return Array.from(this.progressById.values()).sort((a, b) => b.transferId - a.transferId);
  }

  requestDir(path: string | null = null): void {
    this.transport.sendControl({
      type: "FileControl",
      action: "ListDir",
      path,
    });
  }

  async uploadFile(rawFilename: string, bytes: Uint8Array): Promise<number> {
    const filename = stripPathPrefix(rawFilename);
    if (!filename) {
      throw new Error("유효하지 않은 파일 이름입니다.");
    }

    const transferId = this.allocateTransferId();
    const digest = await sha256Hex(bytes);

    let resolveDone!: () => void;
    let rejectDone!: (err: Error) => void;
    const donePromise = new Promise<void>((resolve, reject) => {
      resolveDone = resolve;
      rejectDone = reject;
    });
    // Prevent unhandled rejections if the upload loop aborts before awaiting donePromise.
    donePromise.catch(() => {});

    const upload: ActiveUpload = {
      transferId,
      credits: INITIAL_UPLOAD_CREDITS,
      cancelled: false,
      errorReason: null,
      creditResolvers: [],
      resolveDone,
      rejectDone,
    };
    this.uploads.set(transferId, upload);
    this.setProgress({
      transferId,
      direction: "upload",
      filename,
      bytesTransferred: 0,
      totalBytes: bytes.byteLength,
      state: "active",
    });

    const started = this.transport.sendControl({
      type: "FileControl",
      action: "UploadStart",
      transfer_id: transferId,
      filename,
      total_bytes: bytes.byteLength,
      sha256_hex: digest,
    });
    if (!started) {
      this.uploads.delete(transferId);
      const reason = "연결이 아직 열리지 않았습니다.";
      this.setProgress({
        transferId,
        direction: "upload",
        filename,
        bytesTransferred: 0,
        totalBytes: bytes.byteLength,
        state: "error",
        error: reason,
      });
      throw new Error(reason);
    }

    try {
      if (bytes.byteLength === 0) {
        await this.awaitUploadCredit(upload);
        await this.transport.waitForBufferLow();
        if (upload.cancelled) {
          throw new Error(upload.errorReason ?? "전송이 취소되었습니다.");
        }
        const frame = encodeFileChunkFrame({
          transferId,
          seq: 0,
          flags: FILE_FLAG_LAST_CHUNK,
          payload: new Uint8Array(),
        });
        await this.transport.sendBinary(frame);
      } else {
        let offset = 0;
        let seq = 0n;
        while (offset < bytes.byteLength) {
          await this.awaitUploadCredit(upload);
          await this.transport.waitForBufferLow();
          if (upload.cancelled) {
            throw new Error(upload.errorReason ?? "전송이 취소되었습니다.");
          }
          const end = Math.min(offset + UPLOAD_CHUNK_BYTES, bytes.byteLength);
          const isLast = end >= bytes.byteLength;
          const chunk = bytes.subarray(offset, end);
          const frame = encodeFileChunkFrame({
            transferId,
            seq,
            flags: isLast ? FILE_FLAG_LAST_CHUNK : 0,
            payload: chunk,
          });
          await this.transport.sendBinary(frame);
          offset = end;
          seq += 1n;
          this.updateProgressBytes(transferId, offset);
        }
      }

      await donePromise;
      return transferId;
    } catch (err) {
      if (this.uploads.has(transferId)) {
        this.uploads.delete(transferId);
        const message = err instanceof Error ? err.message : String(err);
        const existing = this.progressById.get(transferId);
        if (existing && existing.state === "active") {
          this.setProgress({ ...existing, state: upload.cancelled ? "cancelled" : "error", error: message });
        }
      }
      throw err;
    }
  }

  requestDownload(path: string, fallbackName?: string): number {
    const transferId = this.allocateTransferId();
    const displayName = fallbackName ?? (stripPathPrefix(path) || "download");
    const sent = this.transport.sendControl({
      type: "FileControl",
      action: "DownloadRequest",
      transfer_id: transferId,
      path,
    });
    if (!sent) {
      this.setProgress({
        transferId,
        direction: "download",
        filename: displayName,
        bytesTransferred: 0,
        totalBytes: 0,
        state: "error",
        error: "연결이 아직 열리지 않았습니다.",
      });
      return transferId;
    }
    this.pendingDownloads.add(transferId);
    this.setProgress({
      transferId,
      direction: "download",
      filename: displayName,
      bytesTransferred: 0,
      totalBytes: 0,
      state: "active",
    });
    return transferId;
  }

  cancelTransfer(transferId: number): void {
    this.transport.sendControl({
      type: "FileControl",
      action: "TransferCancel",
      transfer_id: transferId,
    });

    const upload = this.uploads.get(transferId);
    if (upload) {
      upload.cancelled = true;
      this.wakeUploadWaiters(upload);
      this.uploads.delete(transferId);
      upload.rejectDone(new Error("전송이 취소되었습니다."));
    }

    if (this.pendingDownloads.delete(transferId)) {
      this.cancelledDownloads.add(transferId);
    }

    const download = this.downloads.get(transferId);
    if (download) {
      download.cancelled = true;
      this.downloads.delete(transferId);
    }

    const existing = this.progressById.get(transferId);
    if (existing) {
      this.setProgress({ ...existing, state: "cancelled" });
    }
  }

  handleControl(msg: FileControlMessage): void {
    switch (msg.action) {
      case "DirEntries":
        this.currentDir = msg.path;
        this.entries = msg.entries;
        this.notify();
        return;
      case "WindowCredit": {
        const upload = this.uploads.get(msg.transfer_id);
        if (upload) {
          upload.credits += msg.credits;
          this.wakeUploadWaiters(upload);
        }
        return;
      }
      case "DownloadStart": {
        this.pendingDownloads.delete(msg.transfer_id);
        if (
          this.cancelledDownloads.delete(msg.transfer_id) ||
          this.progressById.get(msg.transfer_id)?.state === "cancelled"
        ) {
          this.transport.sendControl({
            type: "FileControl",
            action: "TransferCancel",
            transfer_id: msg.transfer_id,
          });
          return;
        }
        this.downloads.set(msg.transfer_id, {
          transferId: msg.transfer_id,
          filename: msg.filename,
          totalBytes: msg.total_bytes,
          expectedSha256: msg.sha256_hex.toLowerCase(),
          expectedSeq: 0n,
          bytesReceived: 0,
          chunks: [],
          cancelled: false,
        });
        this.setProgress({
          transferId: msg.transfer_id,
          direction: "download",
          filename: msg.filename,
          bytesTransferred: 0,
          totalBytes: msg.total_bytes,
          state: "active",
        });
        return;
      }
      case "TransferComplete": {
        const upload = this.uploads.get(msg.transfer_id);
        if (upload) {
          this.uploads.delete(msg.transfer_id);
          const existing = this.progressById.get(msg.transfer_id);
          if (existing) {
            this.setProgress({
              ...existing,
              bytesTransferred: existing.totalBytes,
              state: "completed",
            });
          }
          upload.resolveDone();
        }
        return;
      }
      case "TransferError": {
        const upload = this.uploads.get(msg.transfer_id);
        if (upload) {
          upload.cancelled = true;
          upload.errorReason = msg.reason;
          this.wakeUploadWaiters(upload);
          this.uploads.delete(msg.transfer_id);
          upload.rejectDone(new Error(msg.reason));
        }
        this.pendingDownloads.delete(msg.transfer_id);
        this.cancelledDownloads.delete(msg.transfer_id);
        const download = this.downloads.get(msg.transfer_id);
        if (download) {
          download.cancelled = true;
          this.downloads.delete(msg.transfer_id);
        }
        const existing = this.progressById.get(msg.transfer_id);
        if (existing) {
          this.setProgress({ ...existing, state: "error", error: msg.reason });
        }
        return;
      }
      default:
        return;
    }
  }

  async handleBinaryFrame(raw: Uint8Array | ArrayBuffer): Promise<void> {
    let frame;
    try {
      frame = decodeFileChunkFrame(raw);
    } catch {
      return;
    }

    const transferId = Number(frame.transferId);
    const dl = this.downloads.get(transferId);
    if (!dl || dl.cancelled) {
      return;
    }

    if (frame.seq !== dl.expectedSeq) {
      this.failDownload(transferId, "청크 순서 오류가 발생했습니다.");
      return;
    }

    const nextSize = dl.bytesReceived + frame.payload.byteLength;
    if (nextSize > dl.totalBytes) {
      this.failDownload(transferId, "수신 크기가 예상 파일 크기를 초과했습니다.");
      return;
    }

    dl.chunks.push(frame.payload);
    dl.bytesReceived = nextSize;
    dl.expectedSeq += 1n;
    this.updateProgressBytes(transferId, dl.bytesReceived);

    const isLast = (frame.flags & FILE_FLAG_LAST_CHUNK) !== 0;
    if (!isLast) {
      this.transport.sendControl({
        type: "FileControl",
        action: "WindowCredit",
        transfer_id: transferId,
        credits: 1,
      });
      return;
    }

    this.downloads.delete(transferId);
    if (dl.bytesReceived !== dl.totalBytes) {
      this.markDownloadError(transferId, "수신 파일 크기가 일치하지 않습니다.");
      return;
    }

    const merged = concatChunks(dl.chunks, dl.totalBytes);
    const actualHash = await sha256Hex(merged);
    if (dl.cancelled || this.progressById.get(transferId)?.state === "cancelled") {
      return;
    }
    if (actualHash !== dl.expectedSha256) {
      this.markDownloadError(transferId, "SHA-256 무결성 검증 실패");
      return;
    }

    const existing = this.progressById.get(transferId);
    if (existing) {
      this.setProgress({
        ...existing,
        bytesTransferred: dl.totalBytes,
        state: "completed",
      });
    }
    this.transport.onDownloadReady(dl.filename, merged);
  }

  clearAllOnDisconnect(): void {
    for (const upload of this.uploads.values()) {
      upload.cancelled = true;
      this.wakeUploadWaiters(upload);
      upload.rejectDone(new Error("연결이 종료되었습니다."));
    }
    this.uploads.clear();
    for (const download of this.downloads.values()) {
      download.cancelled = true;
    }
    this.downloads.clear();
    this.pendingDownloads.clear();
    this.cancelledDownloads.clear();
    for (const [id, progress] of this.progressById.entries()) {
      if (progress.state === "active") {
        this.progressById.set(id, { ...progress, state: "cancelled" });
      }
    }
    this.notify();
  }

  private allocateTransferId(): number {
    const id = this.nextTransferId;
    this.nextTransferId += 1;
    return id;
  }

  private async awaitUploadCredit(upload: ActiveUpload): Promise<void> {
    while (upload.credits <= 0 && !upload.cancelled) {
      await new Promise<void>((resolve) => {
        upload.creditResolvers.push(resolve);
      });
    }
    if (!upload.cancelled && upload.credits > 0) {
      upload.credits -= 1;
    }
  }

  private wakeUploadWaiters(upload: ActiveUpload): void {
    const waiters = upload.creditResolvers.splice(0, upload.creditResolvers.length);
    for (const resolve of waiters) {
      resolve();
    }
  }

  private failDownload(transferId: number, reason: string): void {
    this.downloads.delete(transferId);
    this.transport.sendControl({
      type: "FileControl",
      action: "TransferCancel",
      transfer_id: transferId,
    });
    this.markDownloadError(transferId, reason);
  }

  private markDownloadError(transferId: number, reason: string): void {
    const existing = this.progressById.get(transferId);
    if (existing) {
      this.setProgress({ ...existing, state: "error", error: reason });
    }
  }

  private updateProgressBytes(transferId: number, bytesTransferred: number): void {
    const existing = this.progressById.get(transferId);
    if (existing) {
      this.progressById.set(transferId, { ...existing, bytesTransferred });
      this.notify();
    }
  }

  private setProgress(progress: TransferProgress): void {
    this.progressById.set(progress.transferId, progress);
    this.notify();
  }

  private notify(): void {
    for (const listener of this.listeners) {
      listener();
    }
  }
}

function stripPathPrefix(raw: string): string {
  const parts = raw.split(/[\\/]/);
  const name = parts[parts.length - 1] ?? "";
  if (!name || name === "." || name === ".." || name.includes("\0")) {
    return "";
  }
  return name;
}

function concatChunks(chunks: Uint8Array[], totalBytes: number): Uint8Array {
  const out = new Uint8Array(totalBytes);
  let offset = 0;
  for (const chunk of chunks) {
    out.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return out;
}
