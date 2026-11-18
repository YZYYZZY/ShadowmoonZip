import { useCallback, useEffect, useMemo, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { open as openFileDialog, save as saveFileDialog } from "@tauri-apps/plugin-dialog";
import { useI18n } from "../lib/i18n";
import { useDragDrop } from "../lib/useDragDrop";
import { baseName, dirName, fmtSize, isShell, joinPath, progressPct, ratioPct, stripExt } from "../lib/format";
import { ArchiveIcon, DirIcon, FileIcon, FolderOpenIcon, PlusIcon, StopIcon, TrashIcon } from "./icons";
import { loadUi, saveUi } from "../lib/prefs";

type ToastAction = { label: string; run: () => void };
type Notify = (kind: "ok" | "bad", text: string, action?: ToastAction) => void;

interface Source {
  id: number;
  path: string;
  name: string;
  isDir: boolean;
  size: number;
  files: number;
}

interface PathMeta {
  name: string;
  isDir: boolean;
  size: number;
  files: number;
}

interface CreateReport {
  dest: string;
  files: number;
  dirs: number;
  bytesIn: number;
  bytesOut: number;
  elapsedMs: number;
}

interface Progress {
  phase: string;
  done: number;
  total: number;
  name: string;
}

const EVT = "zip:progress";
let nextId = 1;

function suggestZip(s: Source): string {
  const base = s.isDir ? s.name : stripExt(s.name);
  return joinPath(dirName(s.path), `${base}.zip`);
}

export default function CompressPane({ notify }: { notify: Notify }) {
  const { t, td } = useI18n();

  const [sources, setSources] = useState<Source[]>([]);
  const [destZip, setDestZip] = useState<string | null>(null);
  const [touched, setTouched] = useState(false);
  const [level, setLevel] = useState(() => loadUi().level);
  const [creating, setCreating] = useState(false);
  const [progress, setProgress] = useState<Progress | null>(null);
  const [result, setResult] = useState<CreateReport | null>(null);

  useEffect(() => {
    if (!isShell()) return;
    let off: (() => void) | undefined;
    listen<Progress>(EVT, (e) => {
      if (e.payload.phase === "create") setProgress(e.payload);
    })
      .then((fn) => {
        off = fn;
      })
      .catch(() => undefined);
    return () => off?.();
  }, []);

  useEffect(() => {
    if (touched) return;
    setDestZip(sources.length > 0 ? suggestZip(sources[0]) : null);
  }, [sources, touched]);

  useEffect(() => {
    saveUi({ level });
  }, [level]);

  const addPaths = useCallback((paths: string[]) => {
    const fresh = paths.map((path) => ({
      id: nextId++,
      path,
      name: baseName(path),
      isDir: false,
      size: 0,
      files: 0,
    }));
    if (fresh.length === 0) return;
    setResult(null);
    setSources((prev) => {
      const seen = new Set(prev.map((s) => s.path));
      return [...prev, ...fresh.filter((f) => !seen.has(f.path))];
    });
    for (const f of fresh) {
      invoke<PathMeta>("path_meta", { path: f.path })
        .then((m) => {
          setSources((prev) =>
            prev.map((s) => (s.id === f.id ? { ...s, name: m.name, isDir: m.isDir, size: m.size, files: m.files } : s))
          );
        })
        .catch(() => undefined);
    }
  }, []);

  const dragOver = useDragDrop(addPaths);

  const browseFiles = useCallback(async () => {
    if (!isShell()) {
      notify("bad", t("预览模式：拖放解析需要桌面外壳"));
      return;
    }
    try {
      const picked = await openFileDialog({ multiple: true, title: t("选择要压缩的文件") });
      if (!picked) return;
      addPaths(Array.isArray(picked) ? picked : [picked]);
    } catch {
      /* 取消 */
    }
  }, [addPaths, notify, t]);

  const browseFolder = useCallback(async () => {
    if (!isShell()) {
      notify("bad", t("预览模式：拖放解析需要桌面外壳"));
      return;
    }
    try {
      const picked = await openFileDialog({ directory: true, multiple: true, title: t("选择要压缩的文件夹") });
      if (!picked) return;
      addPaths(Array.isArray(picked) ? picked : [picked]);
    } catch {
      /* 取消 */
    }
  }, [addPaths, notify, t]);

  const chooseDest = useCallback(async () => {
    if (!isShell()) return;
    try {
      const picked = await saveFileDialog({
        title: t("保存为"),
        defaultPath: destZip ?? "archive.zip",
        filters: [{ name: "ZIP", extensions: ["zip"] }],
      });
      if (typeof picked === "string") {
        setDestZip(picked);
        setTouched(true);
      }
    } catch {
      /* 取消 */
    }
  }, [destZip, t]);

  const create = useCallback(async () => {
    if (!isShell()) {
      notify("bad", t("预览模式：打包需要桌面外壳"));
      return;
    }
    if (sources.length === 0) {
      notify("bad", t("没有可压缩的内容"));
      return;
    }
    if (!destZip) {
      notify("bad", t("请先选择保存位置"));
      return;
    }
    setCreating(true);
    setProgress({ phase: "create", done: 0, total: 0, name: "" });
    setResult(null);
    try {
      const report = await invoke<CreateReport>("create_archive", {
        sources: sources.map((s) => s.path),
        dest: destZip,
        level,
      });
      setResult(report);
      notify(
        "ok",
        t("压缩完成：{n} 个文件 · {size}", { n: report.files, size: fmtSize(report.bytesOut) }),
        {
          label: t("在资源管理器中显示"),
          run: () => {
            void invoke("reveal_path", { path: report.dest }).catch(() => undefined);
          },
        }
      );
    } catch (e) {
      notify("bad", t("压缩失败：{msg}", { msg: td(String(e)) }));
    } finally {
      setCreating(false);
      setProgress(null);
    }
  }, [destZip, level, notify, sources, t, td]);

  const cancelJob = useCallback(async () => {
    if (!isShell()) return;
    try {
      await invoke("zip_cancel");
    } catch {
      /* 忽略 */
    }
  }, []);

  const openFolder = useCallback(
    async (path: string) => {
      if (!isShell()) return;
      try {
        await invoke("reveal_path", { path });
      } catch (e) {
        notify("bad", t("打开失败：{msg}", { msg: td(String(e)) }));
      }
    },
    [notify, t, td]
  );

  const total = useMemo(
    () => sources.reduce((acc, s) => ({ size: acc.size + s.size, files: acc.files + s.files }), { size: 0, files: 0 }),
    [sources]
  );

  const pct = progress ? progressPct(progress.done, progress.total) : 0;

  return (
    <>
      <div className="main with-side">
        <div className="queue">
          {sources.length === 0 ? (
            <div
              className={`dropzone hero${dragOver ? " over" : ""}`}
              onClick={() => void browseFiles()}
              role="button"
              tabIndex={0}
              onKeyDown={(e) => {
                if (e.key === "Enter" || e.key === " ") void browseFiles();
              }}
            >
              <div className="dz-icon"><ArchiveIcon size={28} /></div>
              <div className="dz-title">{t("把文件或文件夹拖进窗口")}</div>
              <div className="dz-sub">{t("任意内容都能打包成一个 zip")}</div>
              <div className="dz-actions">
                <button className="btn sm" onClick={(e) => { e.stopPropagation(); void browseFiles(); }}>
                  {t("选择文件")}
                </button>
                <button className="btn sm" onClick={(e) => { e.stopPropagation(); void browseFolder(); }}>
                  {t("选择文件夹")}
                </button>
              </div>
              {!isShell() && <div className="dz-hint">{t("预览模式：拖放解析需要桌面外壳")}</div>}
            </div>
          ) : (
            <div className="strip-row">
              <button className={`dropzone strip${dragOver ? " over" : ""}`} onClick={() => void browseFiles()}>
                <PlusIcon /> {t("继续添加文件或文件夹")}
              </button>
              <button className="toggle" onClick={() => void browseFolder()}>
                <DirIcon /> {t("添加文件夹")}
              </button>
            </div>
          )}

          <div className="items">
            {sources.map((s) => (
              <div key={s.id} className="item">
                <div className="item-ico">{s.isDir ? <DirIcon /> : <FileIcon />}</div>
                <div className="item-body">
                  <div className="item-name" title={s.path}>{s.name}</div>
                  <div className="item-meta mono">
                    {s.isDir
                      ? t("{n} 个文件 · {size}", { n: s.files, size: fmtSize(s.size) })
                      : t("文件 · {size}", { size: fmtSize(s.size) })}
                  </div>
                </div>
                <div className="item-act">
                  <button
                    className="icon-btn"
                    title={t("移除")}
                    aria-label={t("移除")}
                    onClick={() => {
                      setSources((prev) => prev.filter((x) => x.id !== s.id));
                      setResult(null);
                    }}
                  >
                    <TrashIcon />
                  </button>
                </div>
              </div>
            ))}
          </div>
        </div>

        {/* ============ 压缩设置 ============ */}
        <aside className="panel">
          <div className="panel-head">{t("压缩设置")}</div>

          <div className="field">
            <span className="label">{t("保存为")}</span>
            <button className="dest" onClick={() => void chooseDest()} title={destZip ?? ""}>
              <span className="mono ellipsis">{destZip ?? t("未选择")}</span>
            </button>
          </div>

          <div className="field">
            <span className="label">
              {t("压缩级别")} <b className="mono">{level}</b>
            </span>
            <input
              className="range"
              type="range"
              min={1}
              max={9}
              step={1}
              value={level}
              onChange={(e) => setLevel(Number(e.target.value))}
            />
            <div className="range-legend mono">
              <span>{t("更快")}</span>
              <span>{t("更小")}</span>
            </div>
          </div>

          <div className="field">
            <span className="label">{t("合计")}</span>
            <div className="sum mono">
              {t("{n} 项 · {size}", { n: sources.length, size: fmtSize(total.size) })}
            </div>
          </div>

          {creating && (
            <div className="field">
              <span className="label">{t("压缩中…")}</span>
              <div className={`bar${progress?.total ? "" : " indet"}`}>
                <i style={progress?.total ? { width: `${pct}%` } : undefined} />
              </div>
              <div className="mono n ellipsis">{progress?.name || ""}</div>
            </div>
          )}

          {result && !creating && (
            <div className="result">
              <div className="result-title">{t("完成")}</div>
              <div className="result-row mono">
                <span>{t("文件")}</span>
                <b>{result.files}</b>
              </div>
              <div className="result-row mono">
                <span>{t("原大小")}</span>
                <b>{fmtSize(result.bytesIn)}</b>
              </div>
              <div className="result-row mono">
                <span>{t("压缩后")}</span>
                <b>{fmtSize(result.bytesOut)}</b>
              </div>
              <div className="result-row mono">
                <span>{t("体积比")}</span>
                <b>{ratioPct(result.bytesOut, result.bytesIn)}%</b>
              </div>
              <div className="result-row mono">
                <span>{t("耗时")}</span>
                <b>{(result.elapsedMs / 1000).toFixed(2)}s</b>
              </div>
              <button className="btn primary sm wide" onClick={() => void openFolder(result.dest)}>
                <FolderOpenIcon /> {t("在资源管理器中显示")}
              </button>
            </div>
          )}
        </aside>
      </div>

      <footer className="statusbar">
        <span className="mono">
          {t("{n} 项 · 共 {size}", { n: sources.length, size: fmtSize(total.size) })}
        </span>
        <div className="spacer" />
        {!creating && (
          <>
            <button className="toggle" onClick={() => void browseFiles()}>
              <FileIcon /> {t("添加文件")}
            </button>
            <button className="toggle" onClick={() => void browseFolder()}>
              <DirIcon /> {t("添加文件夹")}
            </button>
          </>
        )}
        {sources.length > 0 && !creating && (
          <button className="toggle" onClick={() => { setSources([]); setResult(null); setTouched(false); }}>
            {t("清空列表")}
          </button>
        )}
        {creating ? (
          <button className="btn sm stop" onClick={() => void cancelJob()}>
            <StopIcon /> {t("取消")}
          </button>
        ) : (
          <button className="btn primary sm" disabled={sources.length === 0} onClick={() => void create()}>
            {t("开始压缩")}
          </button>
        )}
      </footer>
    </>
  );
}
