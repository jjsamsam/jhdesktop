import type { InputEvent, KeyCode } from "./protocol";

export const STICKY_MODIFIERS = [
  "MetaLeft",
  "AltLeft",
  "ControlLeft",
  "ShiftLeft",
] as const;

export type ModifierKey = (typeof STICKY_MODIFIERS)[number];

export interface LifecycleEventTarget {
  addEventListener(type: string, listener: () => void): void;
  removeEventListener(type: string, listener: () => void): void;
}

export interface VisibilityDocumentTarget extends LifecycleEventTarget {
  readonly hidden: boolean;
}

export function registerReleaseLifecycleListeners(
  win: LifecycleEventTarget,
  doc: VisibilityDocumentTarget,
  getShortcutBar: () => ShortcutBarController | null,
): () => void {
  const onVisibilityChange = () => {
    getShortcutBar()?.handleVisibilityChange(doc.hidden);
  };
  const onRelease = () => {
    getShortcutBar()?.releaseAll();
  };
  doc.addEventListener("visibilitychange", onVisibilityChange);
  win.addEventListener("pagehide", onRelease);
  win.addEventListener("blur", onRelease);
  return () => {
    doc.removeEventListener("visibilitychange", onVisibilityChange);
    win.removeEventListener("pagehide", onRelease);
    win.removeEventListener("blur", onRelease);
  };
}

const MODIFIER_SET: ReadonlySet<string> = new Set<string>(STICKY_MODIFIERS);

export class ShortcutBarController {
  private readonly emit: (event: InputEvent) => void;
  private readonly activeModifiers = new Set<ModifierKey>();
  private expanded = true;
  private readonly listeners = new Set<() => void>();

  constructor(emit: (event: InputEvent) => void) {
    this.emit = emit;
  }

  subscribe(listener: () => void): () => void {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  isExpanded(): boolean {
    return this.expanded;
  }

  toggleExpanded(): void {
    this.expanded = !this.expanded;
    this.notify();
  }

  getActiveModifiers(): ReadonlySet<ModifierKey> {
    return this.activeModifiers;
  }

  toggleModifier(mod: ModifierKey): void {
    if (this.activeModifiers.has(mod)) {
      this.activeModifiers.delete(mod);
      this.emit({ type: "Key", code: mod, pressed: false });
    } else {
      this.activeModifiers.add(mod);
      this.emit({ type: "Key", code: mod, pressed: true });
    }
    this.notify();
  }

  tapKey(code: KeyCode): void {
    if (MODIFIER_SET.has(code)) {
      this.toggleModifier(code as ModifierKey);
      return;
    }

    this.emit({ type: "Key", code, pressed: true });
    this.emit({ type: "Key", code, pressed: false });

    if (this.activeModifiers.size > 0) {
      for (const mod of STICKY_MODIFIERS) {
        if (this.activeModifiers.delete(mod)) {
          this.emit({ type: "Key", code: mod, pressed: false });
        }
      }
      this.notify();
    }
  }

  handleVisibilityChange(hidden: boolean): void {
    if (hidden) {
      this.releaseAll();
    }
  }

  handleDisconnect(): void {
    this.releaseAll();
  }

  releaseAll(): void {
    const hadModifiers = this.activeModifiers.size > 0;
    this.activeModifiers.clear();
    this.emit({ type: "ReleaseAll" });
    if (hadModifiers) {
      this.notify();
    }
  }

  private notify(): void {
    for (const listener of this.listeners) {
      listener();
    }
  }
}
