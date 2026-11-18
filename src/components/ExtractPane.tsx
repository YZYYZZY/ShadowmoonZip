import { useCallback, useEffect, useMemo, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { open as openFileDialog } from "@tauri-apps/plugin-dialog";
import { useI18n } from "../lib/i18n";
import { useDragDrop } from "../lib/useDragDrop";
import { baseName, fmtSize, isShell, progressPct, ratioPct } from "../lib/format";
import {
  ArchiveIcon,
  BoxIcon,
  DirIcon,
  EyeIcon,
  FileIcon,
  FolderOpenIcon,
  ShieldIcon,
  StopIcon,
  TrashIcon,
} from "./icons";
import PeekModal, { type PeekData } from "./PeekModal";

type Notify = (kind: "ok" | "bad", text: string) => void;
type Conflict = "auto" | "overwrite" | "skip";

interface ArchiveEntry {
  name: string;
  size: number;
  isDir: boolean;
}

interface ArchiveInfo {
  kind: string;
  entries: ArchiveEntry[];
  entryCount: number;
  totalUncompressed: number;
  compressedSize: number;
  truncated: boolean;
}

interface ExtractReport {
  dest: string;
  files: number;
  bytes: number;
  skipped: number;
  elapsedMs: number;
}

interface TestReport {
  entries: number;
  bytes: number;
  ok: boolean;
  error: string | null;
  elapsedMs: number;
}

interface Progress {
  phase: string;
  done: number;
  total: number;
  name: string;
}

type Status = "ready" | "busy" | "done" | "fail";

interface Item {
  id: number;
  path: string;
  name: string;
  status: Status;
  info?: ArchiveInfo;
  report?: ExtractReport;
  error?: string;
}

const EVT = "zip:progress";
let nextId = 1;

export default function ExtractPane({ notify }: { notify: Notify }) {
  const { t, td } = useI18n();

  const [items, setItems] = useState<Item[]>([]);
  const [fixedDest, setFixedDest] = useState<string | null>(null);
  const [conflict, setConflict] = useState<Conflict>("auto");
  const [selectedId, setSelectedId] = useState<number | null>(null);
  const [mark, setMark] = useState<Set<string>>(new Set());
  const [query, setQuery] = useState("");
  const [progress, setProgress] = useState<Progress | null>(null);
  const [testing, setTesting] = useState(false);
  const [peek, setPeek] = useState<PeekData | null>(null);

  /* ---- 进度事件 ---- */
  useEffect(() => {
    if (!isShell()) return;
    let off: (() => void) | undefined;
    listen<Progress>(EVT, (e) => {
      if (e.payload.phase === "extract") setProgress(e.payload);
    })
      .then((fn) => {
        off = fn;
      })
      .catch(() => undefined);
    return () => off?.();
  }, []);

  /* ---- 加入压缩包 ---- */
  const addPaths = useCallback((paths: string[]) => {
    const fresh = paths.map((path) => ({
      id: nextId++,
      path,
      name: baseName(path),
      status: "ready" as Status,
    }));
    if (fresh.length === 0) return;
    setItems((prev) => {
      const seen = new Set(prev.map((i) => i.path));
      return [...prev, ...fresh.filter((f) => !seen.has(f.path))];
    });
    for (const f of fresh) {
      invoke<ArchiveInfo>("archive_info", { path: f.path })
        .then((info) => {
          setItems((prev) => prev.map((i) => (i.id === f.id ? { ...i, info } : i)));
        })
        .catch((e) => {
          setItems((prev) =>
            prev.map((i) => (i.id === f.id ? { ...i, status: "fail", error: String(e) } : i))
          );
        });
    }
  }, []);

  const dragOver = useDragDrop(addPaths);

  const browse = useCallback(async () => {
    if (!isShell()) {
      notify("bad", t("预览模式：拖放解析需要桌面外壳"));
      return;
    }
    try {
      const picked = await openFileDialog({
        multiple: true,
        filters: [{ name: t("压缩包"), extensions: ["zip", "gz", "tgz", "tar"] }],
        title: t("选择压缩包"),
      });
      if (!picked) return;
      addPaths(Array.isArray(picked) ? picked : [picked]);
    } catch {
      /* 用户取消 */
    }
  }, [addPaths, notify, t]);

  /* ---- 解压 ---- */
  const extractOne = useCallback(
    async (item: Item, only?: string[]) => {
      if (item.status === "busy" || !isShell()) return;
      setProgress({ phase: "extract", done: 0, total: 0, name: "" });
      setItems((prev) =>
        prev.map((i) => (i.id === item.id ? { ...i, status: "busy", error: undefined } : i))
      );
      try {
        const report = await invoke<ExtractReport>("extract_archive", {
          path: item.path,
          dest: fixedDest,
          conflict,
          only: only && only.length > 0 ? only : null,
        });
        setItems((prev) =>
          prev.map((i) => (i.id === item.id ? { ...i, status: "done", report, error: undefined } : i))
        );
        const skipped = report.skipped > 0 ? t("（跳过 {n} 个已存在文件）", { n: report.skipped }) : "";
        notify(
          "ok",
          t("解压完成：{n} 个文件 · {size}", { n: report.files, size: fmtSize(report.bytes) }) + skipped
        );
        if (only && only.length > 0) setMark(new Set());
      } catch (e) {
        const msg = td(String(e));
        setItems((prev) => prev.map((i) => (i.id === item.id ? { ...i, status: "fail", error: msg } : i)));
        notify("bad", t("解压失败：{msg}", { msg }));
      } finally {
        setProgress(null);
      }
    },
    [conflict, fixedDest, notify, t, td]
  );

  const extractAll = useCallback(async () => {
    const ready = items.filter((i) => i.status !== "busy" && i.status !== "done");
    if (ready.length === 0) {
      notify("bad", t("没有可解压的压缩包"));
      return;
    }
    for (const i of ready) {
      // eslint-disable-next-line no-await-in-loop
      await extractOne(i);
    }
  }, [items, extractOne, notify, t]);

  const cancelJob = useCallback(async () => {
    if (!isShell()) return;
    try {
      await invoke("zip_cancel");
    } catch {
      /* 忽略 */
    }
  }, []);

  const removeItem = useCallback((id: number) => {
    setItems((prev) => prev.filter((i) => i.id !== id));
    setSelectedId((cur) => (cur === id ? null : cur));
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

  const openFolder = useCallback(
    async (path: string) => {
      if (!isShell()) return;
      try {
        await invoke("open_path", { path });
      } catch (e) {
        notify("bad", t("打开失败：{msg}", { msg: td(String(e)) }));
      }
    },
    [notify, t, td]
  );

  const runTest = useCallback(async () => {
    const item = items.find((i) => i.id === selectedId);
    if (!item || !isShell()) return;
    setTesting(true);
    try {
      const r = await invoke<TestReport>("test_archive", { path: item.path });
      if (r.ok) {
        notify("ok", t("校验通过：{n} 项 · {size}", { n: r.entries, size: fmtSize(r.bytes) }));
      } else {
        notify("bad", t("校验失败：{msg}", { msg: td(r.error ?? "") }));
      }
    } catch (e) {
      notify("bad", t("校验失败：{msg}", { msg: td(String(e)) }));
    } finally {
      setTesting(false);
    }
  }, [items, notify, selectedId, t, td]);

  const peekEntry = useCallback(
    async (item: Item, entry: string) => {
      if (!isShell()) return;
      try {
        const data = await invoke<PeekData>("peek_entry", { path: item.path, entry, maxBytes: 65536 });
        setPeek(data);
      } catch (e) {
        notify("bad", t("预览失败：{msg}", { msg: td(String(e)) }));
      }
    },
    [notify, t, td]
  );

  const selected = useMemo(() => items.find((i) => i.id === selectedId) ?? null, [items, selectedId]);

  useEffect(() => {
    setMark(new Set());
    setQuery("");
  }, [selectedId]);

  const visibleEntries = useMemo(() => {
    if (!selected?.info) return [];
    const q = query.trim().toLowerCase();
    if (!q) return selected.info.entries;
    return selected.info.entries.filter((e) => e.name.toLowerCase().includes(q));
  }, [selected, query]);

  const toggleMark = useCallback((name: string) => {
    setMark((prev) => {
      const next = new Set(prev);
      if (next.has(name)) next.delete(name);
      else next.add(name);
      return next;
    });
  }, []);

  const markAllVisible = useCallback(
    (on: boolean) => {
      setMark((prev) => {
        const next = new Set(prev);
        for (const e of visibleEntries) {
          if (e.isDir) continue;
          if (on) next.add(e.name);
          else next.delete(e.name);
        }
        return next;
      });
    },
    [visibleEntries]
  );

  const stats = useMemo(() => {
    const total = items.reduce((s, i) => s + (i.info?.totalUncompressed ?? 0), 0);
    return { count: items.length, total };
  }, [items]);

  const busy = items.some((i) => i.status === "busy");
  const pct = progress ? progressPct(progress.done, progress.total) : 0;

  const statusLabel = (i: Item) => {
    if (i.status === "busy") return t("解压中…");
    if (i.status === "done") return t("已解压");
    if (i.status === "fail") return t("解压失败");
    return t("待解压");
  };

  return (
    <>
      <div className={`main${selected ? " with-preview" : ""}`}>
        <div className="queue">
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
              <BoxIcon /> {t("继续添加压缩包")}
            </button>
          )}

          <div className="items">
            {items.map((i) => {
              const isBusy = i.status === "busy";
              const itemPct = isBusy ? pct : 0;
              return (
                <div
                  key={i.id}
                  className={`item${selected?.id === i.id ? " on" : ""}${i.status === "fail" ? " bad" : ""}`}
                  onClick={() => setSelectedId(selected?.id === i.id ? null : i.id)}
                  role="button"
                  tabIndex={0}
                  onKeyDown={(e) => {
                    if (e.key === "Enter") setSelectedId(selected?.id === i.id ? null : i.id);
                  }}
                >
                  <div className="item-ico"><ArchiveIcon /></div>
                  <div className="item-body">
                    <div className="item-name" title={i.path}>{i.name}</div>
                    <div className="item-meta mono">
                      {i.info ? (
                        <>
                          <span className="kind">{i.info.kind}</span>
                          {" · "}
                          {t("共 {n} 项 · {size}", { n: i.info.entryCount, size: fmtSize(i.info.totalUncompressed) })}
                          {i.info.compressedSize > 0 && i.info.totalUncompressed > 0 && (
                            <> · {t("压缩比 {n}%", { n: ratioPct(i.info.compressedSize, i.info.totalUncompressed) })}</>
                          )}
                        </>
                      ) : (
                        i.path
                      )}
                    </div>
                    {i.status === "fail" && i.error && <div className="item-err">{i.error}</div>}
                    {i.status === "done" && i.report && (
                      <div className="item-dest mono" title={i.report.dest}>{i.report.dest}</div>
                    )}
                    {isBusy && (
                      <div className={`bar${progress?.total ? "" : " indet"}`}>
                        <i style={progress?.total ? { width: `${itemPct}%` } : undefined} />
                      </div>
                    )}
                    {isBusy && progress?.name && (
                      <div className="item-now mono" title={progress.name}>
                        {progress.done}/{progress.total || "?"} · {progress.name}
                      </div>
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
                    {isBusy ? (
                      <button
                        className="icon-btn"
                        title={t("取消")}
                        aria-label={t("取消")}
                        onClick={(e) => {
                          e.stopPropagation();
                          void cancelJob();
                        }}
                      >
                        <StopIcon />
                      </button>
                    ) : (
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
                      disabled={isBusy || i.status === "fail"}
                      onClick={(e) => {
                        e.stopPropagation();
                        void extractOne(i);
                      }}
                    >
                      {isBusy ? t("解压中…") : t("解压")}
                    </button>
                  )}
                </div>
              );
            })}
          </div>
        </div>

        {/* ============ 内容预览 ============ */}
        {selected && (
          <aside className="preview">
            <div className="preview-head">
              <span className="title">{t("内容预览")}</span>
              <button
                className="icon-btn tiny"
                onClick={() => void runTest()}
                disabled={testing || !selected.info}
                title={t("校验完整性")}
              >
                <ShieldIcon /> {testing ? t("校验中…") : t("校验")}
              </button>
            </div>
            <div className="preview-name" title={selected.path}>{selected.name}</div>

            <div className="preview-tools">
              <input
                className="search"
                value={query}
                placeholder={t("搜索条目")}
                onChange={(e) => setQuery(e.target.value)}
              />
              <div className="mark-row">
                <span className="mono n">{t("已选 {n} 项", { n: mark.size })}</span>
                <button className="link" onClick={() => markAllVisible(true)}>{t("全选")}</button>
                <button className="link" onClick={() => markAllVisible(false)}>{t("清空")}</button>
                <button
                  className="btn primary sm"
                  disabled={mark.size === 0 || busy}
                  onClick={() => void extractOne(selected, [...mark])}
                >
                  {t("解压所选")}
                </button>
              </div>
            </div>

            <div className="preview-list">
              {!selected.info && <div className="empty">{t("读取中…")}</div>}
              {selected.info && selected.info.entries.length === 0 && (
                <div className="empty">{t("空压缩包")}</div>
              )}
              {selected.info && selected.info.entries.length > 0 && visibleEntries.length === 0 && (
                <div className="empty">{t("没有匹配的条目")}</div>
              )}
              {visibleEntries.map((e) => {
                const checked = mark.has(e.name);
                return (
                  <div
                    key={e.name}
                    className={`pe${checked ? " on" : ""}`}
                    onClick={() => {
                      if (!e.isDir) toggleMark(e.name);
                    }}
                    role="button"
                    tabIndex={0}
                    onKeyDown={(ev) => {
                      if ((ev.key === "Enter" || ev.key === " ") && !e.isDir) toggleMark(e.name);
                    }}
                  >
                    <span className={`box${checked ? " on" : ""}${e.isDir ? " off" : ""}`}>
                      {checked ? "✓" : ""}
                    </span>
                    <span className="pe-ico">{e.isDir ? <DirIcon /> : <FileIcon />}</span>
                    <span className="pe-name" title={e.name}>{e.name}</span>
                    {!e.isDir && (
                      <button
                        className="pe-eye"
                        title={t("查看内容")}
                        aria-label={t("查看内容")}
                        onClick={(ev) => {
                          ev.stopPropagation();
                          void peekEntry(selected, e.name);
                        }}
                      >
                        <EyeIcon />
                      </button>
                    )}
                    <span className="pe-size mono">{e.isDir ? t("文件夹") : fmtSize(e.size)}</span>
                  </div>
                );
              })}
              {selected.info?.truncated && <div className="truncated mono">{t("仅列出前 500 项")}</div>}
            </div>
          </aside>
        )}
      </div>

      {/* ============ 状态栏 ============ */}
      <footer className="statusbar">
        <span className="mono">{t("{n} 个压缩包 · 共 {size}", { n: stats.count, size: fmtSize(stats.total) })}</span>
        <div className="spacer" />
        <div className="seg" title={t("冲突策略")}>
          {(["auto", "overwrite", "skip"] as Conflict[]).map((c) => (
            <button key={c} className={conflict === c ? "on" : ""} onClick={() => setConflict(c)}>
              {c === "auto" ? t("自动改名") : c === "overwrite" ? t("覆盖") : t("跳过")}
            </button>
          ))}
        </div>
        <button className="toggle" onClick={() => void chooseDest()} title={t("选择解压目录")}>
          <i />
          {fixedDest ? t("固定目录：{path}", { path: baseName(fixedDest) }) : t("默认：压缩包旁边的同名文件夹")}
        </button>
        {fixedDest && (
          <button className="toggle" onClick={() => setFixedDest(null)}>{t("恢复默认")}</button>
        )}
        {items.length > 0 && !busy && (
          <button className="toggle" onClick={() => setItems([])}>{t("清空列表")}</button>
        )}
        <button
          className="btn primary sm"
          disabled={items.length === 0 || busy}
          onClick={() => void extractAll()}
        >
          {t("全部解压")}
        </button>
      </footer>

      {peek && <PeekModal data={peek} onClose={() => setPeek(null)} />}
    </>
  );
}
