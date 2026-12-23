import { verifyStoredToken } from "./auth";
import {
  decodeControl,
  encodeControl,
  encodeInput,
  type ControlMessage,
  type InputEvent,
  type SignalClientMessage,
  type SignalServerMessage,
} from "./protocol";

export type ConnectionState =
  | "idle"
  | "connecting"
  | "connected"
  | "reconnecting"
  | "auth_error"
  | "closed";

export type PreferredCodec = "h264" | "hevc";

export interface VideoLiveStats {
  rttMs: number;
  fps: number;
  bitrateKbps: number;
  packetLossPct: number;
  codec: string;
}

export interface BackoffOptions {
  baseMs?: number;
  maxMs?: number;
  factor?: number;
}

export class ReconnectBackoff {
  private readonly baseMs: number;
  private readonly maxMs: number;
  private readonly factor: number;
  private attempt = 0;

  constructor(options: BackoffOptions = {}) {
    this.baseMs = options.baseMs ?? 500;
    this.maxMs = options.maxMs ?? 30_000;
    this.factor = options.factor ?? 2;
  }

  nextDelayMs(): number {
    const delay = Math.min(this.maxMs, this.baseMs * Math.pow(this.factor, this.attempt));
    this.attempt += 1;
    return Math.round(delay);
  }

  reset(): void {
    this.attempt = 0;
  }
}

export function buildSignalWsUrl(
  token: string,
  loc: { protocol: string; host: string } = window.location,
): string {
  const wsProto = loc.protocol === "https:" ? "wss:" : "ws:";
  return `${wsProto}//${loc.host}/api/v1/signal/ws?token=${encodeURIComponent(token)}`;
}

export interface RtcClientCallbacks {
  onStateChange: (state: ConnectionState, detail?: string) => void;
  onControlOpen?: () => void;
  onVideoStream: (stream: MediaStream) => void;
  onControlMessage: (msg: ControlMessage) => void;
  onFileBinary: (data: ArrayBuffer) => void;
  onStats: (stats: VideoLiveStats) => void;
  onBeforeDisconnect?: () => void;
}

export interface RtcClientOptions {
  token: string;
  clientName: string;
  preferredCodec?: PreferredCodec;
  callbacks: RtcClientCallbacks;
}

const FILE_BUFFER_HIGH_WATER = 256 * 1024;
const FILE_BUFFER_LOW_WATER = 128 * 1024;
const STATS_INTERVAL_MS = 1500;

export class JhdeskRtcClient {
  private readonly token: string;
  private readonly clientName: string;
  private preferredCodec: PreferredCodec;
  private readonly callbacks: RtcClientCallbacks;
  private readonly backoff = new ReconnectBackoff();

  private ws: WebSocket | null = null;
  private pc: RTCPeerConnection | null = null;
  private inputDc: RTCDataChannel | null = null;
  private controlDc: RTCDataChannel | null = null;
  private filesDc: RTCDataChannel | null = null;

  private pendingRemoteCandidates: RTCIceCandidateInit[] = [];
  private manualClose = false;
  private authRevoked = false;
  private reconnectTimer: number | null = null;
  private statsTimer: number | null = null;
  private prevBytesReceived = 0;
  private prevStatsTimestamp = 0;

  constructor(options: RtcClientOptions) {
    this.token = options.token;
    this.clientName = options.clientName;
    this.preferredCodec = options.preferredCodec ?? "h264";
    this.callbacks = options.callbacks;
  }

  start(): void {
    this.manualClose = false;
    this.authRevoked = false;
    this.clearReconnectTimer();
    void this.connectOnce(false);
  }

  reconnectNow(): void {
    if (this.authRevoked) {
      return;
    }
    this.manualClose = false;
    this.clearReconnectTimer();
    this.backoff.reset();
    this.teardownPeer(false);
    void this.connectOnce(true);
  }

  setPreferredCodec(codec: PreferredCodec): void {
    if (this.preferredCodec === codec) {
      return;
    }
    this.preferredCodec = codec;
    if (this.pc) {
      this.reconnectNow();
    }
  }

  disconnect(): void {
    this.manualClose = true;
    this.clearReconnectTimer();
    this.sendReleaseAllBestEffort();
    this.callbacks.onBeforeDisconnect?.();
    this.teardownPeer(true);
    this.callbacks.onStateChange("closed");
  }

  sendInput(event: InputEvent): void {
    if (!this.inputDc || this.inputDc.readyState !== "open") {
      return;
    }
    try {
      this.inputDc.send(encodeInput(event));
    } catch {
      // Ignore transient DataChannel send errors during teardown.
    }
  }

  sendControl(msg: ControlMessage): boolean {
    if (!this.controlDc || this.controlDc.readyState !== "open") {
      return false;
    }
    try {
      this.controlDc.send(encodeControl(msg));
      return true;
    } catch {
      return false;
    }
  }

  sendFileBinary(frame: Uint8Array): void {
    if (!this.filesDc || this.filesDc.readyState !== "open") {
      throw new Error("파일 채널이 연결되어 있지 않습니다.");
    }
    const copy = new Uint8Array(frame.byteLength);
    copy.set(frame);
    this.filesDc.send(copy.buffer);
  }

  async waitForFilesBufferLow(): Promise<void> {
    const dc = this.filesDc;
    if (!dc || dc.readyState !== "open") {
      return;
    }
    if (dc.bufferedAmount <= FILE_BUFFER_HIGH_WATER) {
      return;
    }
    dc.bufferedAmountLowThreshold = FILE_BUFFER_LOW_WATER;
    await new Promise<void>((resolve) => {
      let settled = false;
      const done = () => {
        if (settled) return;
        settled = true;
        dc.removeEventListener("bufferedamountlow", done);
        window.clearTimeout(timer);
        resolve();
      };
      const timer = window.setTimeout(done, 50);
      dc.addEventListener("bufferedamountlow", done);
    });
  }

  private async connectOnce(isRetry: boolean): Promise<void> {
    if (this.manualClose || this.authRevoked) {
      return;
    }
    this.teardownPeer(false);
    this.callbacks.onStateChange(isRetry ? "reconnecting" : "connecting");

    const ws = new WebSocket(buildSignalWsUrl(this.token));
    this.ws = ws;
    let opened = false;

    ws.addEventListener("open", () => {
      opened = true;
      void this.negotiatePeer(ws);
    });

    ws.addEventListener("message", (event) => {
      if (typeof event.data !== "string") {
        return;
      }
      void this.handleSignalMessage(event.data);
    });

    ws.addEventListener("close", () => {
      if (this.ws !== ws) {
        return;
      }
      if (this.manualClose || this.authRevoked) {
        return;
      }
      if (!opened) {
        void this.checkAuthAndScheduleReconnect();
      } else {
        this.scheduleReconnect("신호 연결이 끊어졌습니다.");
      }
    });

    ws.addEventListener("error", () => {
      // Close event handles reconnection flow.
    });
  }

  private async negotiatePeer(ws: WebSocket): Promise<void> {
    if (this.ws !== ws || this.manualClose || this.authRevoked) {
      return;
    }

    const pc = new RTCPeerConnection({ iceServers: [] });
    this.pc = pc;
    this.pendingRemoteCandidates = [];

    const transceiver = pc.addTransceiver("video", { direction: "recvonly" });
    preferCodecInTransceiver(transceiver, this.preferredCodec);

    const inputDc = pc.createDataChannel("input", { ordered: true });
    const controlDc = pc.createDataChannel("control", { ordered: true });
    const filesDc = pc.createDataChannel("files", { ordered: true });
    filesDc.binaryType = "arraybuffer";

    this.inputDc = inputDc;
    this.controlDc = controlDc;
    this.filesDc = filesDc;

    controlDc.addEventListener("open", () => {
      if (this.controlDc !== controlDc) return;
      this.sendControl({
        type: "Hello",
        client_name: this.clientName,
        preferred_codec: this.preferredCodec,
      });
      this.callbacks.onControlOpen?.();
    });

    controlDc.addEventListener("message", (event) => {
      if (typeof event.data !== "string") return;
      try {
        const msg = decodeControl(event.data);
        this.callbacks.onControlMessage(msg);
      } catch {
        // Ignore malformed control payload without dropping session.
      }
    });

    filesDc.addEventListener("message", (event) => {
      if (event.data instanceof ArrayBuffer) {
        this.callbacks.onFileBinary(event.data);
      }
    });

    pc.addEventListener("track", (event) => {
      if (event.track.kind !== "video") return;
      const stream = event.streams[0] ?? new MediaStream([event.track]);
      this.callbacks.onVideoStream(stream);
    });

    pc.addEventListener("icecandidate", (event) => {
      if (!event.candidate || this.ws !== ws || ws.readyState !== WebSocket.OPEN) {
        return;
      }
      const msg: SignalClientMessage = {
        type: "ice",
        candidate: JSON.stringify(event.candidate.toJSON()),
      };
      ws.send(JSON.stringify(msg));
    });

    pc.addEventListener("connectionstatechange", () => {
      if (this.pc !== pc || this.manualClose || this.authRevoked) {
        return;
      }
      if (pc.connectionState === "connected") {
        this.backoff.reset();
        this.callbacks.onStateChange("connected");
        this.startStatsLoop(pc);
      } else if (pc.connectionState === "disconnected") {
        this.sendReleaseAllBestEffort();
        this.callbacks.onStateChange("reconnecting", "연결이 불안정합니다.");
      } else if (pc.connectionState === "failed" || pc.connectionState === "closed") {
        this.sendReleaseAllBestEffort();
        this.callbacks.onBeforeDisconnect?.();
        this.scheduleReconnect("WebRTC 연결이 종료되었습니다.");
      }
    });

    try {
      const offer = await pc.createOffer();
      if (this.pc !== pc || ws.readyState !== WebSocket.OPEN) return;
      await pc.setLocalDescription(offer);
      if (!offer.sdp) {
        throw new Error("SDP offer 생성에 실패했습니다.");
      }
      const msg: SignalClientMessage = { type: "offer", sdp: offer.sdp };
      ws.send(JSON.stringify(msg));
    } catch (err) {
      const detail = err instanceof Error ? err.message : String(err);
      this.scheduleReconnect(detail);
    }
  }

  private async handleSignalMessage(raw: string): Promise<void> {
    let parsed: SignalServerMessage;
    try {
      parsed = JSON.parse(raw) as SignalServerMessage;
    } catch {
      return;
    }

    if (parsed.type === "error") {
      if (parsed.message.toLowerCase().includes("revoked")) {
        this.authRevoked = true;
        this.clearReconnectTimer();
        this.teardownPeer(true);
        this.callbacks.onStateChange("auth_error", "기기 인증이 해제되었습니다. 다시 페어링하세요.");
        return;
      }
      this.callbacks.onStateChange("reconnecting", parsed.message);
      return;
    }

    const pc = this.pc;
    if (!pc) return;

    if (parsed.type === "answer") {
      try {
        await pc.setRemoteDescription({ type: "answer", sdp: parsed.sdp });
        const queued = this.pendingRemoteCandidates.splice(0, this.pendingRemoteCandidates.length);
        for (const cand of queued) {
          await pc.addIceCandidate(cand);
        }
      } catch (err) {
        const detail = err instanceof Error ? err.message : String(err);
        this.scheduleReconnect(detail);
      }
      return;
    }

    if (parsed.type === "ice") {
      const init = parseIceCandidate(parsed.candidate);
      if (!init) return;
      if (!pc.remoteDescription) {
        this.pendingRemoteCandidates.push(init);
        return;
      }
      try {
        await pc.addIceCandidate(init);
      } catch {
        // Ignore stale or incompatible candidate.
      }
    }
  }

  private async checkAuthAndScheduleReconnect(): Promise<void> {
    const valid = await verifyStoredToken(this.token);
    if (this.manualClose) return;
    if (!valid) {
      this.authRevoked = true;
      this.clearReconnectTimer();
      this.teardownPeer(true);
      this.callbacks.onStateChange("auth_error", "인증 토큰이 만료되거나 해제되었습니다.");
      return;
    }
    this.scheduleReconnect("호스트에 연결할 수 없어 재시도합니다.");
  }

  private scheduleReconnect(detail: string): void {
    if (this.manualClose || this.authRevoked || this.reconnectTimer !== null) {
      return;
    }
    this.teardownPeer(false);
    const delayMs = this.backoff.nextDelayMs();
    this.callbacks.onStateChange("reconnecting", `${detail} (${Math.round(delayMs / 1000)}초 후 재연결)`);
    this.reconnectTimer = window.setTimeout(() => {
      this.reconnectTimer = null;
      void this.connectOnce(true);
    }, delayMs);
  }

  private startStatsLoop(pc: RTCPeerConnection): void {
    this.stopStatsLoop();
    this.prevBytesReceived = 0;
    this.prevStatsTimestamp = 0;

    this.statsTimer = window.setInterval(() => {
      if (this.pc !== pc) {
        this.stopStatsLoop();
        return;
      }
      void this.pollStats(pc);
    }, STATS_INTERVAL_MS);
  }

  private async pollStats(pc: RTCPeerConnection): Promise<void> {
    try {
      const report = await pc.getStats();
      let fps = 0;
      let bytesReceived = 0;
      let packetsReceived = 0;
      let packetsLost = 0;
      let rttMs = 0;
      let codecId = "";
      let timestamp = 0;
      const codecs = new Map<string, string>();

      report.forEach((stat) => {
        if (stat.type === "codec" && typeof stat.mimeType === "string") {
          codecs.set(stat.id, stat.mimeType.replace(/^video\//i, "").toLowerCase());
        } else if (stat.type === "inbound-rtp" && stat.kind === "video") {
          fps = typeof stat.framesPerSecond === "number" ? stat.framesPerSecond : 0;
          bytesReceived = typeof stat.bytesReceived === "number" ? stat.bytesReceived : 0;
          packetsReceived = typeof stat.packetsReceived === "number" ? stat.packetsReceived : 0;
          packetsLost = typeof stat.packetsLost === "number" ? stat.packetsLost : 0;
          codecId = typeof stat.codecId === "string" ? stat.codecId : "";
          timestamp = typeof stat.timestamp === "number" ? stat.timestamp : 0;
        } else if (
          stat.type === "candidate-pair" &&
          stat.state === "succeeded" &&
          typeof stat.currentRoundTripTime === "number"
        ) {
          rttMs = stat.currentRoundTripTime * 1000;
        }
      });

      let bitrateKbps = 0;
      if (this.prevStatsTimestamp > 0 && timestamp > this.prevStatsTimestamp) {
        const dtSec = (timestamp - this.prevStatsTimestamp) / 1000;
        if (dtSec > 0 && bytesReceived >= this.prevBytesReceived) {
          bitrateKbps = ((bytesReceived - this.prevBytesReceived) * 8) / dtSec / 1000;
        }
      }
      this.prevBytesReceived = bytesReceived;
      this.prevStatsTimestamp = timestamp;

      const totalPackets = packetsReceived + Math.max(packetsLost, 0);
      const packetLossPct = totalPackets > 0 ? (Math.max(packetsLost, 0) / totalPackets) * 100 : 0;
      const codec = codecs.get(codecId) ?? this.preferredCodec;

      this.callbacks.onStats({ rttMs, fps, bitrateKbps, packetLossPct, codec });
    } catch {
      // Ignore stats polling errors.
    }
  }

  private sendReleaseAllBestEffort(): void {
    this.sendInput({ type: "ReleaseAll" });
  }

  private clearReconnectTimer(): void {
    if (this.reconnectTimer !== null) {
      window.clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
  }

  private stopStatsLoop(): void {
    if (this.statsTimer !== null) {
      window.clearInterval(this.statsTimer);
      this.statsTimer = null;
    }
  }

  private teardownPeer(clearCallbacks: boolean): void {
    this.stopStatsLoop();
    this.pendingRemoteCandidates = [];

    if (this.inputDc) {
      try {
        this.inputDc.close();
      } catch {
        // Ignore.
      }
      this.inputDc = null;
    }
    if (this.controlDc) {
      try {
        this.controlDc.close();
      } catch {
        // Ignore.
      }
      this.controlDc = null;
    }
    if (this.filesDc) {
      try {
        this.filesDc.close();
      } catch {
        // Ignore.
      }
      this.filesDc = null;
    }
    if (this.pc) {
      try {
        this.pc.close();
      } catch {
        // Ignore.
      }
      this.pc = null;
    }
    if (this.ws) {
      const ws = this.ws;
      this.ws = null;
      if (clearCallbacks || ws.readyState === WebSocket.OPEN || ws.readyState === WebSocket.CONNECTING) {
        try {
          ws.close();
        } catch {
          // Ignore.
        }
      }
    }
  }
}

function preferCodecInTransceiver(transceiver: RTCRtpTransceiver, preferred: PreferredCodec): void {
  if (
    typeof transceiver.setCodecPreferences !== "function" ||
    typeof RTCRtpReceiver === "undefined" ||
    typeof RTCRtpReceiver.getCapabilities !== "function"
  ) {
    return;
  }
  const caps = RTCRtpReceiver.getCapabilities("video");
  if (!caps || caps.codecs.length === 0) {
    return;
  }
  const targetMime = preferred === "hevc" ? "video/h265" : "video/h264";
  const altMime = preferred === "hevc" ? "video/hevc" : "video/h264";

  const preferredCodecs = caps.codecs.filter((c) => {
    const mime = c.mimeType.toLowerCase();
    return mime === targetMime || mime === altMime;
  });
  if (preferredCodecs.length === 0) {
    return;
  }
  const others = caps.codecs.filter((c) => !preferredCodecs.includes(c));
  try {
    transceiver.setCodecPreferences([...preferredCodecs, ...others]);
  } catch {
    // Fall back silently to browser default codec ordering.
  }
}

function parseIceCandidate(raw: string): RTCIceCandidateInit | null {
  const trimmed = raw.trim();
  if (!trimmed) {
    return null;
  }
  try {
    return JSON.parse(trimmed) as RTCIceCandidateInit;
  } catch {
    if (trimmed.startsWith("candidate:")) {
      return { candidate: trimmed };
    }
    return null;
  }
}
