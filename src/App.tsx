import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { open as openFileDialog } from "@tauri-apps/plugin-dialog";
import { PreferenceControls, useI18n } from "./lib/i18n";

/* ================= 类型 ================= */

interface ArchiveEntry {
  name: string;
  size: number;
  isDir: boolean;
}

interface ArchiveInfo {
  kind: string;
  entries: ArchiveEntry[];
  totalUncompressed: number;
  truncated: boolean;
}

interface ExtractReport {
  dest: string;
  files: number;
  bytes: number;
  elapsedMs: number;
}

interface Item {
  id: number;
  path: string;
  name: string;
  status: "ready" | "busy" | "done" | "fail";
  info?: ArchiveInfo;
  report?: ExtractReport;
  error?: string;
}

type Toast = { kind: "ok" | "bad"; text: string } | null;

/* ================= 工具 ================= */

function isShell(): boolean {
  return typeof window !== "undefined" && !!(window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
}

function baseName(path: string): string {
  const parts = path.replace(/\\/g, "/").split("/");
  return parts[parts.length - 1] || path;
}

function fmtSize(n: number): string {
  if (!n) return "0 B";
  const units = ["B", "KB", "MB", "GB"];
  let v = n;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i++;
  }
  return `${v >= 100 || i === 0 ? Math.round(v) : v.toFixed(1)} ${units[i]}`;
}

const ARCHIVE_FILTERS = [
  { name: "压缩包", extensions: ["zip", "tar.gz", "tgz", "tar", "gz"] },
];

/* ================= 图标 ================= */

function MinIcon() {
  return <svg width="11" height="11" viewBox="0 0 24 24" stroke="currentColor" strokeWidth="1.6"><path d="M4 12h16" /></svg>;
}
function MaxIcon() {
  return <svg width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.6"><rect x="5" y="5" width="14" height="14" rx="1" /></svg>;
}
function CloseIcon() {
  return <svg width="11" height="11" viewBox="0 0 24 24" stroke="currentColor" strokeWidth="1.6"><path d="M5 5l14 14M19 5L5 19" /></svg>;
}
function BoxIcon({ size = 16 }: { size?: number }) {
  return (
    <svg width={size} height={size} viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round">
      <path d="M3 8l9-4.5L21 8v8l-9 4.5L3 16V8Z" />
      <path d="M3 8l9 4.5L21 8M12 12.5V21" />
    </svg>
  );
}
function DirIcon() {
  return (
    <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.6">
      <path d="M3 6a1 1 0 0 1 1-1h5l2 2h9a1 1 0 0 1 1 1v10a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1V6Z" />
    </svg>
  );
}
function FileIcon() {
  return (
    <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.6">
      <path d="M6 3h8l4 4v14H6V3Z" />
      <path d="M14 3v4h4" />
    </svg>
  );
}
function FolderOpenIcon() {
  return (
    <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.6">
      <path d="M3 6a1 1 0 0 1 1-1h5l2 2h9a1 1 0 0 1 1 1v3M3 6v12a1 1 0 0 0 1 1h13l4-7h-16a1 1 0 0 0-1 1" />
    </svg>
  );
}
function TrashIcon() {
  return <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round"><path d="M4 7h16M9 7V4h6v3M6 7l1 13h10l1-13" /></svg>;
}

/* ================= 应用 ================= */

let nextId = 1;

export default function App() {
  const { t, td } = useI18n();

  const [items, setItems] = useState<Item[]>([]);
  const [dragOver, setDragOver] = useState(false);
  const [fixedDest, setFixedDest] = useState<string | null>(null);
  const [selected, setSelected] = useState<Item | null>(null);
  const [toast, setToast] = useState<Toast>(null);
  const listRef = useRef<HTMLDivElement>(null);

  /* ---- toast 自动消失 ---- */
  useEffect(() => {
    if (!toast) return;
    const id = window.setTimeout(() => setToast(null), 2600);
    return () => window.clearTimeout(id);
  }, [toast]);

  /* ---- 拖放事件（仅桌面外壳） ---- */
  useEffect(() => {
    if (!isShell()) return;
    const unlisten = getCurrentWebview().onDragDropEvent((event) => {
      if (event.payload.type === "over") {
        setDragOver(true);
      } else if (event.payload.type === "leave") {
        setDragOver(false);
      } else if (event.payload.type === "drop") {
        setDragOver(false);
        addPaths(event.payload.paths);
      }
    }).catch(() => undefined);
    return () => {
      void unlisten.then((fn) => fn?.()).catch(() => undefined);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  /* ---- 加入压缩包 ---- */
  const addPaths = useCallback(
    (paths: string[]) => {
      const fresh = paths.map((path) => ({
        id: nextId++,
        path,
        name: baseName(path),
        status: "ready" as const,
      }));
      if (fresh.length === 0) return;
      setItems((prev) => {
        const seen = new Set(prev.map((i) => i.path));
        return [...prev, ...fresh.filter((f) => !seen.has(f.path))];
      });
      // 每个新条目异步取预览信息
      for (const f of fresh) {
        invoke<ArchiveInfo>("archive_info", { path: f.path })
          .then((info) => {
            setItems((prev) => prev.map((i) => (i.id === f.id ? { ...i, info, status: "ready" } : i)));
          })
          .catch((e) => {
            setItems((prev) =>
              prev.map((i) => (i.id === f.id ? { ...i, status: "fail", error: String(e) } : i))
            );
          });
      }
    },
    []
  );

  const browse = useCallback(async () => {
    if (!isShell()) {
      setToast({ kind: "bad", text: t("预览模式：拖放解析需要桌面外壳") });
      return;
    }
    try {
      const picked = await openFileDialog({ multiple: true, filters: ARCHIVE_FILTERS, title: t("选择压缩包") });
      if (!picked) return;
      addPaths(Array.isArray(picked) ? picked : [picked]);
    } catch {
      /* 用户取消 */
    }
  }, [addPaths, t]);

  /* ---- 解压 ---- */
  const extractOne = useCallback(
    async (item: Item) => {
      if (item.status === "busy" || !isShell()) return;
      setItems((prev) => prev.map((i) => (i.id === item.id ? { ...i, status: "busy", error: undefined } : i)));
      try {
        const report = await invoke<ExtractReport>("extract_archive", {
          path: item.path,
          dest: fixedDest,
        });
        setItems((prev) => prev.map((i) => (i.id === item.id ? { ...i, status: "done", report } : i)));
        setSelected((sel) => (sel && sel.id === item.id ? { ...sel, status: "done", report } : sel));
        setToast({
          kind: "ok",
          text: t("解压完成：{n} 个文件 · {size}", { n: report.files, size: fmtSize(report.bytes) }),
        });
      } catch (e) {
        const msg = td(String(e));
        setItems((prev) => prev.map((i) => (i.id === item.id ? { ...i, status: "fail", error: msg } : i)));
        setToast({ kind: "bad", text: t("解压失败：{msg}", { msg }) });
      }
    },
    [fixedDest, t, td]
  );

  const extractAll = useCallback(async () => {
    const ready = items.filter((i) => i.status !== "busy");
    if (ready.length === 0) {
      setToast({ kind: "bad", text: t("没有可解压的压缩包") });
      return;
    }
    for (const i of ready) {
      // 顺序执行，避免同一目录竞争
      // eslint-disable-next-line no-await-in-loop
      await extractOne(i);
    }
  }, [items, extractOne, t]);

  const removeItem = useCallback((id: number) => {
    setItems((prev) => prev.filter((i) => i.id !== id));
    setSelected((sel) => (sel && sel.id === id ? null : sel));
  }, []);

  const clearList = useCallback(() => {
    setItems([]);
    setSelected(null);
  }, []);

  const chooseDest = useCallback(async () => {
    if (!isShell()) return;
    try {
      const picked = await openFileDialog({ directory: true, title: t("选择解压目录") });
      if (typeof picked === "string") setFixedDest(picked);
    } catch {
      /* 用户取消 */
    }
  }, [t]);

  const openFolder = useCallback(async (path: string) => {
    if (!isShell()) return;
    try {
      await invoke("open_path", { path });
    } catch (e) {
      setToast({ kind: "bad", text: t("打开失败：{msg}", { msg: td(String(e)) }) });
    }
  }, [t, td]);

  const winAction = useCallback(async (action: "minimize" | "maximize" | "close") => {
    if (!isShell()) return;
    try {
      if (action === "minimize") await invoke("win_minimize");
      else if (action === "close") await invoke("win_close");
      else await invoke("win_toggle_maximize");
    } catch (e) {
      setToast({ kind: "bad", text: t("窗口操作失败：{msg}", { msg: td(String(e)) }) });
    }
  }, [t, td]);

  const stats = useMemo(() => {
    const total = items.reduce((s, i) => s + (i.info?.totalUncompressed ?? 0), 0);
    return { count: items.length, total };
  }, [items]);

  const statusLabel = useCallback(
    (i: Item) => {
      if (i.status === "busy") return t("解压中…");
      if (i.status === "done") return t("已解压");
      if (i.status === "fail") return t("解压失败");
      return t("待解压");
    },
    [t]
  );

  return (
    <div className="app">
      {/* ============ 顶栏 ============ */}
      <header className="topbar">
        <div className="brand"><i />SHADOWMOON <small>ZIP</small></div>
        <div className="spacer" data-tauri-drag-region />
        <span className="tag">{t("拖入即解压")}</span>
        <PreferenceControls />
        <div className="win-controls">
          <button className="wc" aria-label={t("最小化")} onClick={() => void winAction("minimize")}><MinIcon /></button>
          <button className="wc" aria-label={t("最大化")} onClick={() => void winAction("maximize")}><MaxIcon /></button>
          <button className="wc close" aria-label={t("关闭")} onClick={() => void winAction("close")}><CloseIcon /></button>
        </div>
      </header>

      {/* ============ 主体 ============ */}
      <div className={`main${selected ? " with-preview" : ""}`}>
        <div className="queue" ref={listRef}>
          {/* 拖放区：列表为空时占满，否则是一条窄带 */}
          {items.length === 0 ? (
            <div
              className={`dropzone hero${dragOver ? " over" : ""}`}
              onClick={() => void browse()}
              role="button"
              tabIndex={0}
              onKeyDown={(e) => {
                if (e.key === "Enter" || e.key === " ") void browse();
              }}
            >
              <div className="dz-icon"><BoxIcon size={28} /></div>
              <div className="dz-title">{t("把压缩包拖进窗口，或点击选择文件")}</div>
              <div className="dz-sub">{t("支持 zip / tar.gz / tgz / tar / gz")}</div>
              {!isShell() && <div className="dz-hint">{t("预览模式：拖放解析需要桌面外壳")}</div>}
            </div>
          ) : (
            <button className={`dropzone strip${dragOver ? " over" : ""}`} onClick={() => void browse()}>
              <BoxIcon /> {t("把压缩包拖进窗口，或点击选择文件")}
            </button>
          )}

          {/* 队列 */}
          <div className="items">
            {items.map((i) => (
              <div
                key={i.id}
                className={`item${selected?.id === i.id ? " on" : ""}${i.status === "fail" ? " bad" : ""}`}
                onClick={() => setSelected(selected?.id === i.id ? null : i)}
                role="button"
                tabIndex={0}
                onKeyDown={(e) => {
                  if (e.key === "Enter") setSelected(selected?.id === i.id ? null : i);
                }}
              >
                <div className="item-ico">
                  <BoxIcon />
                </div>
                <div className="item-body">
                  <div className="item-name" title={i.path}>{i.name}</div>
                  <div className="item-meta mono">
                    {i.info ? `${i.info.kind} · ` : ""}
                    {i.info ? t("共 {n} 项 · {size}", { n: i.info.entries.length, size: fmtSize(i.info.totalUncompressed) }) : i.path}
                    {i.status === "done" && i.report ? ` · ${fmtSize(i.report.bytes)}` : ""}
                  </div>
                  {i.status === "fail" && i.error && <div className="item-err">{i.error}</div>}
                  {i.status === "done" && i.report && (
                    <div className="item-dest mono" title={i.report.dest}>{i.report.dest}</div>
                  )}
                </div>
                <span className={`pill ${i.status}`}>{statusLabel(i)}</span>
                <div className="item-act">
                  {i.status === "done" && i.report && (
                    <button
                      className="icon-btn"
                      title={t("打开目录")}
                      aria-label={t("打开目录")}
                      onClick={(e) => {
                        e.stopPropagation();
                        void openFolder(i.report!.dest);
                      }}
                    >
                      <FolderOpenIcon />
                    </button>
                  )}
                  {i.status !== "busy" && (
                    <button
                      className="icon-btn"
                      title={t("移除")}
                      aria-label={t("移除")}
                      onClick={(e) => {
                        e.stopPropagation();
                        removeItem(i.id);
                      }}
                    >
                      <TrashIcon />
                    </button>
                  )}
                </div>
                {i.status !== "done" && (
                  <button
                    className="btn primary sm"
                    disabled={i.status === "busy" || i.status === "fail"}
                    onClick={(e) => {
                      e.stopPropagation();
                      void extractOne(i);
                    }}
                  >
                    {i.status === "busy" ? t("解压中…") : t("解压")}
                  </button>
                )}
              </div>
            ))}
          </div>
        </div>

        {/* 内容预览 */}
        {selected && (
          <aside className="preview">
            <div className="preview-head">
              <span className="title">{t("内容预览")}</span>
              <span className="mono n">
                {selected.info
                  ? t("共 {n} 项 · {size}", {
                      n: selected.info.entries.length,
                      size: fmtSize(selected.info.totalUncompressed),
                    })
                  : t("读取中…")}
              </span>
            </div>
            <div className="preview-name" title={selected.path}>{selected.name}</div>
            <div className="preview-list">
              {!selected.info && <div className="empty">{t("读取中…")}</div>}
              {selected.info && selected.info.entries.length === 0 && (
                <div className="empty">{t("空压缩包")}</div>
              )}
              {selected.info?.entries.map((e) => (
                <div key={e.name} className="pe">
                  <span className="pe-ico">{e.isDir ? <DirIcon /> : <FileIcon />}</span>
                  <span className="pe-name" title={e.name}>{e.name}</span>
                  <span className="pe-size mono">{e.isDir ? t("文件夹") : fmtSize(e.size)}</span>
                </div>
              ))}
              {selected.info?.truncated && <div className="truncated mono">…</div>}
            </div>
          </aside>
        )}
      </div>

      {/* ============ 状态栏 ============ */}
      <footer className="statusbar">
        <span className="mono">{t("{n} 个压缩包 · 共 {size}", { n: stats.count, size: fmtSize(stats.total) })}</span>
        <div className="spacer" />
        <button className="toggle" onClick={() => void chooseDest()} title={t("选择解压目录")}>
          <i />
          {fixedDest ? t("固定目录：{path}", { path: baseName(fixedDest) }) : t("默认：压缩包旁边的同名文件夹")}
        </button>
        {fixedDest && (
          <button className="toggle" onClick={() => setFixedDest(null)}>{t("恢复默认")}</button>
        )}
        {items.length > 0 && (
          <button className="toggle" onClick={() => clearList()}>{t("清空列表")}</button>
        )}
        <button
          className="btn primary sm"
          disabled={items.length === 0 || items.every((i) => i.status === "busy")}
          onClick={() => void extractAll()}
        >
          {t("全部解压")}
        </button>
      </footer>

      {/* ============ toast ============ */}
      {toast && (
        <div className="toast-wrap">
          <div className={`toast${toast.kind === "bad" ? " bad" : ""}`}>
            <b>{toast.kind === "bad" ? t("失败") : t("提示")}</b>
            {toast.text}
          </div>
        </div>
      )}
    </div>
  );
}
