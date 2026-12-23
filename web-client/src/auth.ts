export const IOS_PWA_PAIRING_GUIDE_KO =
  "홈 화면에 추가한 뒤 설치된 앱에서 6자리 코드를 입력해 페어링을 완료하세요";

const CREDENTIAL_KEY_PREFIX = "jhdesk:cred:";

export interface StorageLike {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
  removeItem(key: string): void;
}

export interface StoredCredentials {
  deviceId: string;
  token: string;
  hostName: string;
}

export interface HealthResponse {
  status: string;
  host_name: string;
  tls_trusted: boolean;
}

export interface PairResponse {
  device_id: string;
  token: string;
  host_name: string;
}

export function isStandaloneDisplayMode(): boolean {
  if (typeof window === "undefined") {
    return false;
  }
  const mediaMatch =
    typeof window.matchMedia === "function" &&
    window.matchMedia("(display-mode: standalone)").matches;
  const nav = window.navigator as Navigator & { standalone?: boolean };
  return Boolean(mediaMatch || nav.standalone === true);
}

export function isIosSafariNonStandalone(
  userAgent: string,
  maxTouchPoints: number,
  isStandalone: boolean,
): boolean {
  if (isStandalone) {
    return false;
  }
  if (/Android/i.test(userAgent)) {
    return false;
  }
  const isIosDevice =
    /iPhone|iPad|iPod/i.test(userAgent) ||
    (/Macintosh/i.test(userAgent) && maxTouchPoints > 1);
  if (!isIosDevice) {
    return false;
  }
  return /Safari/i.test(userAgent);
}

export function extractPairCodeFromSearch(search: string): string {
  const params = new URLSearchParams(search);
  const raw = params.get("pair") ?? "";
  return raw.replace(/\D/g, "").slice(0, 6);
}

export function stripPairParamFromUrl(): void {
  if (typeof window === "undefined") {
    return;
  }
  const url = new URL(window.location.href);
  if (!url.searchParams.has("pair")) {
    return;
  }
  url.searchParams.delete("pair");
  window.history.replaceState({}, "", url.pathname + url.search + url.hash);
}

function credentialKey(origin: string): string {
  return `${CREDENTIAL_KEY_PREFIX}${origin}`;
}

function defaultStorage(): StorageLike | null {
  if (typeof window === "undefined") {
    return null;
  }
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

export function loadCredentials(
  origin: string,
  storage: StorageLike | null = defaultStorage(),
): StoredCredentials | null {
  if (!storage) {
    return null;
  }
  try {
    const raw = storage.getItem(credentialKey(origin));
    if (!raw) {
      return null;
    }
    const parsed: unknown = JSON.parse(raw);
    if (
      typeof parsed === "object" &&
      parsed !== null &&
      typeof (parsed as StoredCredentials).deviceId === "string" &&
      typeof (parsed as StoredCredentials).token === "string" &&
      typeof (parsed as StoredCredentials).hostName === "string" &&
      (parsed as StoredCredentials).token.length > 0
    ) {
      return parsed as StoredCredentials;
    }
    return null;
  } catch {
    return null;
  }
}

export function saveCredentials(
  origin: string,
  creds: StoredCredentials,
  storage: StorageLike | null = defaultStorage(),
): void {
  if (!storage) {
    return;
  }
  try {
    storage.setItem(credentialKey(origin), JSON.stringify(creds));
  } catch {
    // Ignore storage quota or private-mode errors gracefully.
  }
}

export function clearCredentials(
  origin: string,
  storage: StorageLike | null = defaultStorage(),
): void {
  if (!storage) {
    return;
  }
  try {
    storage.removeItem(credentialKey(origin));
  } catch {
    // Ignore storage removal errors gracefully.
  }
}

export async function fetchHealth(baseUrl = ""): Promise<HealthResponse> {
  const resp = await fetch(`${baseUrl}/api/v1/health`, {
    method: "GET",
    cache: "no-store",
  });
  if (!resp.ok) {
    throw new Error(`호스트 상태 확인 실패 (${resp.status})`);
  }
  return (await resp.json()) as HealthResponse;
}

export async function verifyStoredToken(token: string, baseUrl = ""): Promise<boolean> {
  try {
    const resp = await fetch(`${baseUrl}/api/v1/devices`, {
      method: "GET",
      cache: "no-store",
      headers: { Authorization: `Bearer ${token}` },
    });
    if (resp.status === 401) {
      return false;
    }
    return resp.ok;
  } catch {
    // Network error does not mean token was revoked.
    return true;
  }
}

export async function pairDevice(
  code: string,
  deviceName: string,
  platform: string,
  baseUrl = "",
): Promise<PairResponse> {
  const cleanCode = code.replace(/\D/g, "").slice(0, 6);
  if (cleanCode.length !== 6) {
    throw new Error("6자리 페어링 코드를 입력하세요.");
  }
  const cleanName = deviceName.trim();
  const cleanPlatform = platform.trim() || "Web";
  if (!cleanName) {
    throw new Error("기기 이름을 입력하세요.");
  }

  const resp = await fetch(`${baseUrl}/api/v1/pair`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      code: cleanCode,
      device_name: cleanName,
      platform: cleanPlatform,
    }),
  });

  if (!resp.ok) {
    let message = `페어링 실패 (${resp.status})`;
    try {
      const errBody = (await resp.json()) as { error?: string };
      if (resp.status === 401) {
        message = "코드가 일치하지 않거나 만료/잠금되었습니다.";
      } else if (errBody.error) {
        message = errBody.error;
      }
    } catch {
      // Keep fallback message.
    }
    throw new Error(message);
  }

  return (await resp.json()) as PairResponse;
}

export function detectDeviceName(): string {
  if (typeof navigator === "undefined") {
    return "Web Client";
  }
  const ua = navigator.userAgent;
  if (/iPhone/i.test(ua)) return "iPhone PWA";
  if (/iPad/i.test(ua) || (/Macintosh/i.test(ua) && navigator.maxTouchPoints > 1)) {
    return "iPad PWA";
  }
  if (/Android/i.test(ua)) return "Android Chrome";
  if (/Macintosh/i.test(ua)) return "Mac Browser";
  if (/Windows/i.test(ua)) return "Windows Browser";
  return "Web Client";
}

export function detectPlatform(): string {
  if (typeof navigator === "undefined") {
    return "Web";
  }
  const ua = navigator.userAgent;
  if (/iPhone|iPad|iPod/i.test(ua) || (/Macintosh/i.test(ua) && navigator.maxTouchPoints > 1)) {
    return "iOS";
  }
  if (/Android/i.test(ua)) return "Android";
  if (/Macintosh/i.test(ua)) return "macOS";
  if (/Windows/i.test(ua)) return "Windows";
  return "Web";
}
