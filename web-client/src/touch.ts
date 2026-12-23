import type { FitMode, InputEvent } from "./protocol";

export type TouchMode = "trackpad" | "direct";

export interface TouchPoint {
  id: number;
  clientX: number;
  clientY: number;
}

export interface ViewportRect {
  left: number;
  top: number;
  width: number;
  height: number;
}

export interface ViewportTransform {
  scale: number;
  offsetX: number;
  offsetY: number;
}

export interface MapPointOptions {
  clientX: number;
  clientY: number;
  rectLeft: number;
  rectTop: number;
  rectWidth: number;
  rectHeight: number;
  transform: ViewportTransform;
  videoWidth?: number;
  videoHeight?: number;
  fitMode?: FitMode;
}

export interface TouchControllerOptions {
  mode?: TouchMode;
  trackpadSensitivity?: number;
  scrollSensitivity?: number;
  minScale?: number;
  maxScale?: number;
  emit: (event: InputEvent) => void;
  onTransformChange?: (transform: ViewportTransform) => void;
  getVideoInfo?: () => { videoWidth: number; videoHeight: number; fitMode: FitMode };
}

const TAP_SLOP_PX = 8;
const TWO_FINGER_TAP_SLOP_PX = 10;
const SINGLE_TAP_MAX_MS = 250;
const TWO_FINGER_TAP_MAX_MS = 300;
const DOUBLE_TAP_WINDOW_MS = 320;
const DOUBLE_TAP_RADIUS_PX = 36;

export function mapViewportPointToNormalized(opts: MapPointOptions): { x: number; y: number } {
  const safeScale = opts.transform.scale > 0 ? opts.transform.scale : 1;
  const safeWidth = opts.rectWidth > 0 ? opts.rectWidth : 1;
  const safeHeight = opts.rectHeight > 0 ? opts.rectHeight : 1;

  const localX = (opts.clientX - opts.rectLeft - opts.transform.offsetX) / safeScale;
  const localY = (opts.clientY - opts.rectTop - opts.transform.offsetY) / safeScale;

  const vw = opts.videoWidth ?? 0;
  const vh = opts.videoHeight ?? 0;
  const fitMode = opts.fitMode ?? "Fit";

  if (vw > 0 && vh > 0) {
    let contentWidth = safeWidth;
    let contentHeight = safeHeight;
    if (fitMode === "Fit") {
      const ratio = Math.min(safeWidth / vw, safeHeight / vh);
      contentWidth = vw * ratio;
      contentHeight = vh * ratio;
    } else if (fitMode === "Fill") {
      const ratio = Math.max(safeWidth / vw, safeHeight / vh);
      contentWidth = vw * ratio;
      contentHeight = vh * ratio;
    } else if (fitMode === "Actual") {
      contentWidth = vw;
      contentHeight = vh;
    }
    const contentX = (safeWidth - contentWidth) / 2;
    const contentY = (safeHeight - contentHeight) / 2;
    return {
      x: clamp01((localX - contentX) / (contentWidth > 0 ? contentWidth : 1)),
      y: clamp01((localY - contentY) / (contentHeight > 0 ? contentHeight : 1)),
    };
  }

  return {
    x: clamp01(localX / safeWidth),
    y: clamp01(localY / safeHeight),
  };
}

function clamp01(v: number): number {
  if (!Number.isFinite(v)) {
    return 0;
  }
  return Math.max(0, Math.min(1, v));
}

function clamp(v: number, min: number, max: number): number {
  return Math.max(min, Math.min(max, v));
}

function distance(a: TouchPoint, b: TouchPoint): number {
  return Math.hypot(b.clientX - a.clientX, b.clientY - a.clientY);
}

function midpoint(a: TouchPoint, b: TouchPoint): { x: number; y: number } {
  return { x: (a.clientX + b.clientX) / 2, y: (a.clientY + b.clientY) / 2 };
}

export class TouchController {
  private mode: TouchMode;
  private readonly trackpadSensitivity: number;
  private readonly scrollSensitivity: number;
  private readonly minScale: number;
  private readonly maxScale: number;
  private readonly emit: (event: InputEvent) => void;
  private readonly onTransformChange?: (transform: ViewportTransform) => void;
  private readonly getVideoInfo?: () => { videoWidth: number; videoHeight: number; fitMode: FitMode };

  private transform: ViewportTransform = { scale: 1, offsetX: 0, offsetY: 0 };

  private activeCountMax = 0;
  private gestureStartTime = 0;
  private primaryStart = { x: 0, y: 0 };
  private primaryLast = { x: 0, y: 0 };
  private maxTravel = 0;
  private secondStart = { x: 0, y: 0 };
  private secondLast = { x: 0, y: 0 };

  private lastSingleTap: { timestampMs: number; x: number; y: number } | null = null;
  private potentialDoubleTapDrag = false;
  private doubleTapDragging = false;

  private pinchPrevDistance = 0;
  private pinchPrevMid = { x: 0, y: 0 };

  private directPanning = false;
  private directLastPan = { x: 0, y: 0 };

  constructor(options: TouchControllerOptions) {
    this.mode = options.mode ?? "trackpad";
    this.trackpadSensitivity = options.trackpadSensitivity ?? 1.6;
    this.scrollSensitivity = options.scrollSensitivity ?? 1.25;
    this.minScale = options.minScale ?? 1;
    this.maxScale = options.maxScale ?? 4;
    this.emit = options.emit;
    this.onTransformChange = options.onTransformChange;
    this.getVideoInfo = options.getVideoInfo;
  }

  getMode(): TouchMode {
    return this.mode;
  }

  setMode(mode: TouchMode): void {
    if (this.mode === mode) {
      return;
    }
    this.releaseDragIfHeld();
    this.resetGestureState();
    this.mode = mode;
    if (mode === "trackpad") {
      this.resetTransform();
    }
  }

  getTransform(): ViewportTransform {
    return { ...this.transform };
  }

  resetTransform(): void {
    this.transform = { scale: 1, offsetX: 0, offsetY: 0 };
    this.onTransformChange?.(this.getTransform());
  }

  onTouchStart(touches: readonly TouchPoint[], timestampMs: number, rect: ViewportRect): void {
    void rect;
    if (touches.length === 1) {
      const p = touches[0]!;
      this.activeCountMax = 1;
      this.gestureStartTime = timestampMs;
      this.primaryStart = { x: p.clientX, y: p.clientY };
      this.primaryLast = { x: p.clientX, y: p.clientY };
      this.maxTravel = 0;
      this.directPanning = false;
      this.directLastPan = { x: p.clientX, y: p.clientY };

      if (this.mode === "trackpad" && this.lastSingleTap) {
        const dt = timestampMs - this.lastSingleTap.timestampMs;
        const dist = Math.hypot(
          p.clientX - this.lastSingleTap.x,
          p.clientY - this.lastSingleTap.y,
        );
        this.potentialDoubleTapDrag = dt <= DOUBLE_TAP_WINDOW_MS && dist <= DOUBLE_TAP_RADIUS_PX;
      } else {
        this.potentialDoubleTapDrag = false;
      }
      return;
    }

    if (touches.length >= 2) {
      const a = touches[0]!;
      const b = touches[1]!;
      this.releaseDragIfHeld();
      this.potentialDoubleTapDrag = false;
      this.directPanning = false;

      if (this.activeCountMax < 2) {
        this.gestureStartTime = timestampMs;
        this.maxTravel = 0;
      }
      this.activeCountMax = Math.max(this.activeCountMax, 2);
      this.primaryStart = { x: a.clientX, y: a.clientY };
      this.primaryLast = { x: a.clientX, y: a.clientY };
      this.secondStart = { x: b.clientX, y: b.clientY };
      this.secondLast = { x: b.clientX, y: b.clientY };
      this.pinchPrevDistance = Math.max(distance(a, b), 1);
      this.pinchPrevMid = midpoint(a, b);
    }
  }

  onTouchMove(touches: readonly TouchPoint[], _timestampMs: number, rect: ViewportRect): void {
    if (this.activeCountMax === 1 && touches.length === 1) {
      const p = touches[0]!;
      const dx = p.clientX - this.primaryLast.x;
      const dy = p.clientY - this.primaryLast.y;
      const travel = Math.hypot(p.clientX - this.primaryStart.x, p.clientY - this.primaryStart.y);
      this.maxTravel = Math.max(this.maxTravel, travel);
      this.primaryLast = { x: p.clientX, y: p.clientY };

      if (this.mode === "trackpad") {
        if (this.potentialDoubleTapDrag && !this.doubleTapDragging && this.maxTravel > TAP_SLOP_PX) {
          this.doubleTapDragging = true;
          this.emit({ type: "MouseButton", button: "Left", pressed: true });
        }
        if (this.maxTravel > TAP_SLOP_PX || this.doubleTapDragging) {
          this.emit({
            type: "MouseMoveRel",
            dx: dx * this.trackpadSensitivity,
            dy: dy * this.trackpadSensitivity,
          });
        }
      } else if (this.transform.scale > 1 && this.maxTravel > TAP_SLOP_PX) {
        this.directPanning = true;
        const panDx = p.clientX - this.directLastPan.x;
        const panDy = p.clientY - this.directLastPan.y;
        this.directLastPan = { x: p.clientX, y: p.clientY };
        this.applyClampedTransform(
          this.transform.scale,
          this.transform.offsetX + panDx,
          this.transform.offsetY + panDy,
          rect,
        );
      } else {
        this.directLastPan = { x: p.clientX, y: p.clientY };
      }
      return;
    }

    if (touches.length >= 2) {
      const a = touches[0]!;
      const b = touches[1]!;
      const mid = midpoint(a, b);
      const prevMid = {
        x: (this.primaryLast.x + this.secondLast.x) / 2,
        y: (this.primaryLast.y + this.secondLast.y) / 2,
      };
      const travelA = Math.hypot(a.clientX - this.primaryStart.x, a.clientY - this.primaryStart.y);
      const travelB = Math.hypot(b.clientX - this.secondStart.x, b.clientY - this.secondStart.y);
      this.maxTravel = Math.max(this.maxTravel, travelA, travelB);

      if (this.mode === "trackpad") {
        const scrollDx = (mid.x - prevMid.x) * this.scrollSensitivity;
        const scrollDy = (mid.y - prevMid.y) * this.scrollSensitivity;
        if (Math.abs(scrollDx) > 0 || Math.abs(scrollDy) > 0) {
          this.emit({ type: "Scroll", dx: scrollDx, dy: scrollDy });
        }
      } else {
        const nextDist = Math.max(distance(a, b), 1);
        const ratio = this.pinchPrevDistance > 0 ? nextDist / this.pinchPrevDistance : 1;
        const nextScale = clamp(this.transform.scale * ratio, this.minScale, this.maxScale);

        const anchorLocalX =
          (this.pinchPrevMid.x - rect.left - this.transform.offsetX) / this.transform.scale;
        const anchorLocalY =
          (this.pinchPrevMid.y - rect.top - this.transform.offsetY) / this.transform.scale;

        const nextOffsetX = mid.x - rect.left - anchorLocalX * nextScale;
        const nextOffsetY = mid.y - rect.top - anchorLocalY * nextScale;
        this.applyClampedTransform(nextScale, nextOffsetX, nextOffsetY, rect);
        this.pinchPrevDistance = nextDist;
        this.pinchPrevMid = mid;
      }

      this.primaryLast = { x: a.clientX, y: a.clientY };
      this.secondLast = { x: b.clientX, y: b.clientY };
    }
  }

  onTouchEnd(
    remainingTouches: readonly TouchPoint[],
    changedTouches: readonly TouchPoint[],
    timestampMs: number,
    rect: ViewportRect,
  ): void {
    if (remainingTouches.length > 0) {
      return;
    }

    const duration = timestampMs - this.gestureStartTime;
    const endedPoint = changedTouches[0];
    if (endedPoint && this.activeCountMax === 1) {
      const endTravel = Math.max(
        this.maxTravel,
        Math.hypot(endedPoint.clientX - this.primaryStart.x, endedPoint.clientY - this.primaryStart.y),
      );
      if (this.doubleTapDragging) {
        this.releaseDragIfHeld();
        this.lastSingleTap = null;
      } else if (endTravel <= TAP_SLOP_PX && duration <= SINGLE_TAP_MAX_MS) {
        if (this.mode === "trackpad") {
          this.emit({ type: "MouseButton", button: "Left", pressed: true });
          this.emit({ type: "MouseButton", button: "Left", pressed: false });
          this.lastSingleTap = {
            timestampMs,
            x: endedPoint.clientX,
            y: endedPoint.clientY,
          };
        } else if (!this.directPanning) {
          const video = this.getVideoInfo?.();
          const mapped = mapViewportPointToNormalized({
            clientX: endedPoint.clientX,
            clientY: endedPoint.clientY,
            rectLeft: rect.left,
            rectTop: rect.top,
            rectWidth: rect.width,
            rectHeight: rect.height,
            transform: this.transform,
            videoWidth: video?.videoWidth,
            videoHeight: video?.videoHeight,
            fitMode: video?.fitMode,
          });
          this.emit({ type: "MouseMoveAbs", x: mapped.x, y: mapped.y });
          this.emit({ type: "MouseButton", button: "Left", pressed: true });
          this.emit({ type: "MouseButton", button: "Left", pressed: false });
        }
      }
    } else if (this.activeCountMax === 2 && this.mode === "trackpad") {
      if (this.maxTravel <= TWO_FINGER_TAP_SLOP_PX && duration <= TWO_FINGER_TAP_MAX_MS) {
        this.emit({ type: "MouseButton", button: "Right", pressed: true });
        this.emit({ type: "MouseButton", button: "Right", pressed: false });
      }
    }

    this.resetGestureState();
  }

  onTouchCancel(): void {
    this.releaseDragIfHeld();
    this.resetGestureState();
  }

  private applyClampedTransform(
    scale: number,
    offsetX: number,
    offsetY: number,
    rect: ViewportRect,
  ): void {
    const minOffsetX = Math.min(0, rect.width - rect.width * scale);
    const minOffsetY = Math.min(0, rect.height - rect.height * scale);
    this.transform = {
      scale,
      offsetX: clamp(offsetX, minOffsetX, 0),
      offsetY: clamp(offsetY, minOffsetY, 0),
    };
    this.onTransformChange?.(this.getTransform());
  }

  private releaseDragIfHeld(): void {
    if (this.doubleTapDragging) {
      this.doubleTapDragging = false;
      this.emit({ type: "MouseButton", button: "Left", pressed: false });
    }
  }

  private resetGestureState(): void {
    this.activeCountMax = 0;
    this.maxTravel = 0;
    this.potentialDoubleTapDrag = false;
    this.directPanning = false;
    this.pinchPrevDistance = 0;
  }
}
