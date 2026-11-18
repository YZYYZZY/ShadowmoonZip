/* 界面偏好与最近记录：localStorage 持久化（桌面端同样有效） */

export type EncMode = "auto" | "utf8" | "gbk" | "big5" | "sjis";
export type ConflictMode = "auto" | "overwrite" | "skip";

export interface UiPrefs {
  enc: EncMode;
  conflict: ConflictMode;
  flatten: boolean;
  level: number;
}

export interface RecentItem {
  path: string;
  name: string;
  at: number;
}

const UI_KEY = "shadowmoon.zip.ui";
const RECENT_KEY = "shadowmoon.zip.recent";
const RECENT_MAX = 8;

const DEFAULTS: UiPrefs = { enc: "auto", conflict: "auto", flatten: true, level: 6 };

export function loadUi(): UiPrefs {
  try {
    const raw = localStorage.getItem(UI_KEY);
    if (!raw) return { ...DEFAULTS };
    const parsed = JSON.parse(raw) as Partial<UiPrefs>;
    return {
      enc:
        parsed.enc === "utf8" || parsed.enc === "gbk" || parsed.enc === "big5" || parsed.enc === "sjis"
          ? parsed.enc
          : "auto",
      conflict:
        parsed.conflict === "overwrite" || parsed.conflict === "skip" ? parsed.conflict : "auto",
      flatten: parsed.flatten !== false,
      level: typeof parsed.level === "number" && parsed.level >= 1 && parsed.level <= 9 ? parsed.level : 6,
    };
  } catch {
    return { ...DEFAULTS };
  }
}

export function saveUi(patch: Partial<UiPrefs>): void {
  try {
    localStorage.setItem(UI_KEY, JSON.stringify({ ...loadUi(), ...patch }));
  } catch {
    /* 隐私模式等场景静默失败 */
  }
}

export function loadRecent(): RecentItem[] {
  try {
    const raw = localStorage.getItem(RECENT_KEY);
    if (!raw) return [];
    const list = JSON.parse(raw) as RecentItem[];
    return Array.isArray(list) ? list.filter((i) => i && typeof i.path === "string").slice(0, RECENT_MAX) : [];
  } catch {
    return [];
  }
}

/** 追加一条最近记录（同路径去重、最新的在最前）。 */
export function pushRecent(path: string, name: string): RecentItem[] {
  const list = loadRecent().filter((i) => i.path !== path);
  const next = [{ path, name, at: Date.now() }, ...list].slice(0, RECENT_MAX);
  try {
    localStorage.setItem(RECENT_KEY, JSON.stringify(next));
  } catch {
    /* 忽略 */
  }
  return next;
}

export function clearRecent(): RecentItem[] {
  try {
    localStorage.removeItem(RECENT_KEY);
  } catch {
    /* 忽略 */
  }
  return [];
}
