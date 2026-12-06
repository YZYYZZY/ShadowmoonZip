import { useCallback, useEffect, useMemo, useRef, useState } from "react";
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
import { clearRecent, loadRecent, loadUi, pushRecent, saveUi, type RecentItem } from "../lib/prefs";

type ToastAction = { label: string; run: () => void };
type Notify = (kind: "ok" | "bad", text: string, action?: ToastAction) => void;
type Conflict = "auto" | "overwrite" | "skip";
type Enc = "auto" | "utf8" | "gbk" | "big5" | "sjis";

interface ArchiveEntry {
  index: number;
  name: string;
  raw: string;
  size: number;
  isDir: boolean;
  legacy: boolean;
  risk: string[];
  /** 字节层面判出的真实类型（空 = 未检测） */
  realType?: string;
}

interface Risks {
  exe: number;
  script: number;
  spoof: number;
  traversal: number;
  hiddenExec: number;
  hiddenArchive: number;
  total: number;
  bomb: boolean;
}

interface ArchiveInfo {
  kind: string;
  entries: ArchiveEntry[];
  entryCount: number;
  totalUncompressed: number;
  compressedSize: number;
  truncated: boolean;
  wrapper: string | null;
  legacyNames: number;
  risks: Risks;
}

interface ExtractReport {
  dest: string;
  files: number;
  bytes: number;
  skipped: number;
  fixedNames: number;
  elapsedMs: number;
  threads: number;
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
  bytes: number;
  elapsedMs: number;
  dest: string;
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

/** 浏览器预览用的示例数据：展示乱码修复、包裹目录、安全预检三个买点。 */
function demoInfo(): ArchiveInfo {
  const mk = (index: number, name: string, size: number, isDir = false, legacy = false, raw = "", risk: string[] = []): ArchiveEntry => ({
    index,
    name,
    raw,
    size,
    isDir,
    legacy,
    risk,
  });
  return {
    kind: "zip",
    entryCount: 14,
    totalUncompressed: 48_321_004,
    compressedSize: 12_884_512,
    truncated: false,
    wrapper: "网站模板",
    legacyNames: 4,
    risks: { exe: 2, script: 1, spoof: 1, traversal: 0, hiddenExec: 0, hiddenArchive: 1, total: 5, bomb: false },
    entries: [
      mk(0, "网站模板/", 0, true),
      mk(1, "网站模板/index.html", 18_204),
      mk(2, "网站模板/style.css", 42_910),
      mk(3, "网站模板/js/app.js", 128_640),
      mk(4, "网站模板/图片/首屏.jpg", 2_184_300, false, true, "ÍøÕ¾Ä£°å/Í¼Æ¬/Ê×ÆÁ.jpg"),
      mk(5, "网站模板/图片/图标.png", 48_120, false, true, "ÍøÕ¾Ä£°å/Í¼Æ¬/Í¼±ê.png"),
      mk(6, "网站模板/图片/背景.jpg", 8_412_000, false, true, "ÍøÕ¾Ä£°å/Í¼Æ¬/±³¾°.jpg"),
      mk(7, "网站模板/关于我们.html", 9_880, false, true, "ÍøÕ¾Ä£°å/¹ØÓÚÎÒÃÇ.html"),
      mk(8, "网站模板/fonts/MiSans.woff2", 1_284_000),
      mk(9, "网站模板/文档/使用说明.pdf", 2_048_000),
      mk(10, "网站模板/一键部署.exe", 6_881_000, false, false, "", ["exe"]),
      mk(11, "网站模板/初始化.bat", 2_048, false, false, "", ["script"]),
      mk(12, "网站模板/预览图.jpg.exe", 4_204_000, false, false, "", ["exe", "spoof"]),
      mk(13, "网站模板/README.txt", 1_204),
    ],
  };
}



export default function ExtractPane({ notify }: { notify: Notify }) {
  const { t, td } = useI18n();

  const [items, setItems] = useState<Item[]>([]);
  const [fixedDest, setFixedDest] = useState<string | null>(null);
  const ui = useRef(loadUi()).current;
  const [conflict, setConflict] = useState<Conflict>(ui.conflict);
  const [enc, setEnc] = useState<Enc>(ui.enc);
  const [flatten, setFlatten] = useState(ui.flatten);
  const [recent, setRecent] = useState<RecentItem[]>(() => loadRecent());
  const [selectedId, setSelectedId] = useState<number | null>(null);
  const [mark, setMark] = useState<Set<number>>(new Set());
  const [query, setQuery] = useState("");
  const [progress, setProgress] = useState<Progress | null>(null);
  const [liveDest, setLiveDest] = useState<string | null>(null);
  const [testing, setTesting] = useState(false);
  const [peek, setPeek] = useState<PeekData | null>(null);

  const selected = useMemo(() => items.find((i) => i.id === selectedId) ?? null, [items, selectedId]);
  const selRef = useRef<Item | null>(null);
  selRef.current = selected;

  /* ---- 偏好持久化 ---- */
  useEffect(() => {
    saveUi({ enc, conflict, flatten });
  }, [enc, conflict, flatten]);

  /* ---- 进度事件 ---- */
  useEffect(() => {
    if (!isShell()) return;
    let off: (() => void) | undefined;
    listen<Progress>(EVT, (e) => {
      if (e.payload.phase !== "extract") return;
      setProgress(e.payload);
      if (e.payload.dest) setLiveDest(e.payload.dest);
    })
      .then((fn) => {
        off = fn;
      })
      .catch(() => undefined);
    return () => off?.();
  }, []);

  /* ---- 载入/刷新压缩包信息 ---- */
  const loadInfo = useCallback((item: Item, mode: Enc) => {
    invoke<ArchiveInfo>("archive_info", { path: item.path, encoding: mode })
      .then((info) => {
        setRecent(pushRecent(item.path, item.name));
        setItems((prev) =>
          prev.map((i) =>
            i.id === item.id
              ? { ...i, info, status: i.status === "fail" ? "ready" : i.status, error: undefined }
              : i
          )
        );
      })
      .catch((e) => {
        setItems((prev) => prev.map((i) => (i.id === item.id ? { ...i, status: "fail", error: String(e) } : i)));
      });
  }, []);

  const encRef = useRef<Enc>(enc);
  encRef.current = enc;

  const addPaths = useCallback(
    (paths: string[]) => {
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
      for (const f of fresh) loadInfo(f, encRef.current);
    },
    [loadInfo]
  );

  const dragOver = useDragDrop(addPaths);

  /* ---- 切换编码后重读选中的包 ---- */
  useEffect(() => {
    const cur = selRef.current;
    if (!cur) return;
    setMark(new Set());
    loadInfo(cur, enc);
  }, [enc, loadInfo]);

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
    async (item: Item, only?: number[], openAfter = false) => {
      if (item.status === "busy" || !isShell()) return;
      setProgress({ phase: "extract", done: 0, total: 0, name: "", bytes: 0, elapsedMs: 0, dest: "" });
      setLiveDest(null);
      setItems((prev) => prev.map((i) => (i.id === item.id ? { ...i, status: "busy", error: undefined } : i)));
      try {
        const report = await invoke<ExtractReport>("extract_archive", {
          path: item.path,
          dest: fixedDest,
          conflict,
          only: only && only.length > 0 ? only : null,
          flatten,
          encoding: enc,
          wrapper: item.info?.wrapper ?? null,
          total: item.info?.entryCount ?? null,
        });
        setItems((prev) =>
          prev.map((i) => (i.id === item.id ? { ...i, status: "done", report, error: undefined } : i))
        );
        const bits: string[] = [];
        if (report.fixedNames > 0) bits.push(t("修复 {n} 个文件名", { n: report.fixedNames }));
        if (report.skipped > 0) bits.push(t("跳过 {n} 个已存在文件", { n: report.skipped }));
        if (report.threads > 1) bits.push(t("{n} 线程并行", { n: report.threads }));
        notify(
          "ok",
          t("解压完成：{n} 个文件 · {size}", { n: report.files, size: fmtSize(report.bytes) }) +
            (bits.length > 0 ? ` · ${bits.join(" · ")}` : ""),
          {
            label: t("打开目录"),
            run: () => {
              void invoke("open_path", { path: report.dest }).catch(() => undefined);
            },
          }
        );
        if (only && only.length > 0) setMark(new Set());
        if (openAfter) {
          try {
            await invoke("open_path", { path: report.dest });
          } catch {
            /* 忽略 */
          }
        }
      } catch (e) {
        const msg = td(String(e));
        setItems((prev) => prev.map((i) => (i.id === item.id ? { ...i, status: "fail", error: msg } : i)));
        notify("bad", t("解压失败：{msg}", { msg }));
      } finally {
        setProgress(null);
        setLiveDest(null);
      }
    },
    [conflict, enc, fixedDest, flatten, notify, t, td]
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
    const item = selRef.current;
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
  }, [notify, t, td]);

  const peekEntry = useCallback(
    async (item: Item, index: number) => {
      if (!isShell()) return;
      try {
        const data = await invoke<PeekData>("peek_entry", { path: item.path, index, encoding: enc });
        setPeek(data);
      } catch (e) {
        notify("bad", t("预览失败：{msg}", { msg: td(String(e)) }));
      }
    },
    [enc, notify, t, td]
  );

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

  const toggleMark = useCallback((index: number) => {
    setMark((prev) => {
      const next = new Set(prev);
      if (next.has(index)) next.delete(index);
      else next.add(index);
      return next;
    });
  }, []);

  const markAllVisible = useCallback(
    (on: boolean) => {
      setMark((prev) => {
        const next = new Set(prev);
        for (const e of visibleEntries) {
          if (e.isDir) continue;
          if (on) next.add(e.index);
          else next.delete(e.index);
        }
        return next;
      });
    },
    [visibleEntries]
  );

  /** 无风险的条目索引。 */
  const safeIndices = useMemo(
    () => (selected?.info ? selected.info.entries.filter((e) => !e.isDir && e.risk.length === 0).map((e) => e.index) : []),
    [selected]
  );

  const stats = useMemo(() => {
    const total = items.reduce((s, i) => s + (i.info?.totalUncompressed ?? 0), 0);
    return { count: items.length, total };
  }, [items]);

  const busy = items.some((i) => i.status === "busy");
  const pct = progress ? progressPct(progress.done, progress.total) : 0;
  const risks = selected?.info?.risks;
  const wrapper = selected?.info?.wrapper ?? null;

  const statusLabel = (i: Item) => {
    if (i.status === "busy") return t("解压中…");
    if (i.status === "done") return t("已解压");
    if (i.status === "fail") return t("解压失败");
    return t("待解压");
  };

  const riskChips = (e: ArchiveEntry) =>
    e.risk.map((r) => (
      <span key={r} className={`rb ${r}`}>
        {r === "exe"
          ? t("可执行")
          : r === "script"
          ? t("脚本")
          : r === "spoof"
          ? t("伪装")
          : r === "hidden-exec"
          ? t("实为可执行")
          : r === "hidden-archive"
          ? t("实为压缩包")
          : t("越界")}
      </span>
    ));

  /* ---- 键盘快捷键 ---- */
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      const el = e.target as HTMLElement | null;
      const typing = !!el && (el.tagName === "INPUT" || el.tagName === "TEXTAREA");
      if (e.key === "Escape") {
        if (peek) setPeek(null);
        else if (mark.size > 0) setMark(new Set());
        else setSelectedId(null);
        return;
      }
      if (typing) return;
      const mod = e.ctrlKey || e.metaKey;
      if (mod && e.key.toLowerCase() === "o") {
        e.preventDefault();
        void browse();
        return;
      }
      if (mod && e.key.toLowerCase() === "a" && selected) {
        e.preventDefault();
        markAllVisible(true);
        return;
      }
      if ((e.key === "Delete" || e.key === "Backspace") && selected && selected.status !== "busy") {
        e.preventDefault();
        removeItem(selected.id);
        return;
      }
      if (mod && e.key === "Enter") {
        e.preventDefault();
        const cur = selRef.current;
        if (!cur) return;
        void extractOne(cur, mark.size > 0 ? [...mark] : undefined);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [browse, extractOne, mark, markAllVisible, peek, removeItem, selected]);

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
              <div className="dz-icon"><BoxIcon size={26} /></div>
              <div className="dz-title">{t("把压缩包拖进窗口")}</div>
              <div className="dz-sub">{t("zip / tar.gz / tgz / tar / gz · 自动修复中文乱码")}</div>
              <div className="dz-actions">
                <button className="btn primary sm" onClick={(e) => { e.stopPropagation(); void browse(); }}>
                  {t("选择压缩包")}
                </button>
                {!isShell() && (
                  <button
                    className="btn sm"
                    onClick={(e) => {
                      e.stopPropagation();
                      const info = demoInfo();
                      const id = nextId++;
                      setItems([{ id, path: "C:/Users/ASUS/Downloads/网站模板.zip", name: "网站模板.zip", status: "ready", info }]);
                      setSelectedId(id);
                    }}
                  >
                    {t("查看示例")}
                  </button>
                )}
              </div>
              {!isShell() && <div className="dz-hint">{t("预览模式：拖放解析需要桌面外壳")}</div>}
              <div className="kbd-hint mono">
                <kbd>Ctrl</kbd>+<kbd>O</kbd> {t("打开文件")}
                <span>·</span>
                <kbd>Ctrl</kbd>+<kbd>A</kbd> {t("全选")}
                <span>·</span>
                <kbd>Del</kbd> {t("移除所选")}
              </div>
              {recent.length > 0 && (
                <div className="recent">
                  <div className="recent-head">
                    <span>{t("最近")}</span>
                    <button className="link" onClick={(e) => { e.stopPropagation(); setRecent(clearRecent()); }}>
                      {t("清除")}
                    </button>
                  </div>
                  <div className="recent-list">
                    {recent.map((r) => (
                      <button
                        key={r.path}
                        className="recent-item"
                        title={r.path}
                        onClick={(e) => {
                          e.stopPropagation();
                          addPaths([r.path]);
                        }}
                      >
                        <ArchiveIcon size={11} />
                        <span className="ellipsis">{r.name}</span>
                      </button>
                    ))}
                  </div>
                </div>
              )}
            </div>
          ) : (
            <button className={`dropzone strip${dragOver ? " over" : ""}`} onClick={() => void browse()}>
              <BoxIcon /> {t("继续添加压缩包")}
            </button>
          )}

          <div className="items">
            {items.map((i) => {
              const isBusy = i.status === "busy";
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
                      <div className="prog">
                        <div className={`bar${progress?.total ? "" : " indet"}`}>
                          <i style={progress?.total ? { width: `${pct}%` } : undefined} />
                        </div>
                        <div className="prog-meta mono">
                          <b>{progress?.total ? `${pct}%` : "—"}</b>
                          {progress && progress.bytes > 0 && progress.elapsedMs > 150 && (
                            <span>{fmtSize(progress.bytes / (progress.elapsedMs / 1000))}/s</span>
                          )}
                          <span className="ellipsis" title={progress?.name}>{progress?.name}</span>
                        </div>
                      </div>
                    )}
                    {i.info && (i.info.legacyNames > 0 || i.info.risks.total > 0) && (
                      <div className="item-flags">
                        {i.info.legacyNames > 0 && (
                          <span className="flag gold">{t("已修复 {n} 个乱码名", { n: i.info.legacyNames })}</span>
                        )}
                        {i.info.risks.total > 0 && (
                          <span className="flag bad">{t("{n} 个风险项", { n: i.info.risks.total })}</span>
                        )}
                      </div>
                    )}
                  </div>
                  <span className={`pill ${i.status}`}>{statusLabel(i)}</span>
                  <div className="item-act">
                    {(i.status === "done" && i.report) || (isBusy && liveDest) ? (
                      <button
                        className={`icon-btn${isBusy ? " live" : ""}`}
                        title={isBusy ? t("打开目录（解压中也可打开）") : t("打开目录")}
                        aria-label={t("打开目录")}
                        onClick={(e) => {
                          e.stopPropagation();
                          void openFolder(i.report?.dest ?? liveDest ?? "");
                        }}
                      >
                        <FolderOpenIcon />
                      </button>
                    ) : null}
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

        {/* ============ 预览 / 诊断面板 ============ */}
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

            {/* 编码修复 —— 买点 1 */}
            <div className="diag">
              <div className="diag-row col">
                <span className="diag-label">{t("文件名编码")}</span>
                <div className="seg xs grow">
                  {(["auto", "utf8", "gbk", "big5", "sjis"] as Enc[]).map((m) => (
                    <button key={m} className={enc === m ? "on" : ""} onClick={() => setEnc(m)}>
                      {m === "auto"
                        ? t("自动")
                        : m === "utf8"
                          ? "UTF-8"
                          : m === "gbk"
                            ? "GBK"
                            : m === "big5"
                              ? "Big5"
                              : "SJIS"}
                    </button>
                  ))}
                </div>
              </div>
              {selected.info && selected.info.legacyNames > 0 && (
                <div className="hint gold">
                  {t("已修复 {n} 个乱码文件名", { n: selected.info.legacyNames })}
                  {enc === "auto" ? ` · ${t("自动识别")}` : ` · ${t("手动指定")}`}
                </div>
              )}
            </div>

            {/* 智能解压 —— 买点 2 */}
            {wrapper && (
              <div className="diag">
                <label className="check">
                  <input type="checkbox" checked={flatten} onChange={(e) => setFlatten(e.target.checked)} />
                  <span>{t("智能解压：去掉外层目录 {name}/", { name: wrapper })}</span>
                </label>
              </div>
            )}

            {/* 安全预检 —— 买点 3 */}
            {risks && (risks.total > 0 || risks.bomb) && (
              <div className={`alert${risks.exe + risks.script + risks.spoof > 0 ? " bad" : ""}`}>
                <div className="alert-title">
                  {t("安全预检")} · {risks.bomb ? t("疑似压缩炸弹") : t("检测到 {n} 个风险项", { n: risks.total })}
                </div>
                <div className="alert-chips">
                  {risks.exe > 0 && <span className="rb exe">{t("可执行")} {risks.exe}</span>}
                  {risks.script > 0 && <span className="rb script">{t("脚本")} {risks.script}</span>}
                  {risks.spoof > 0 && <span className="rb spoof">{t("伪装")} {risks.spoof}</span>}
                  {risks.traversal > 0 && <span className="rb traversal">{t("越界")} {risks.traversal}</span>}
                </div>
                <button
                  className="btn sm wide"
                  disabled={busy || safeIndices.length === 0}
                  onClick={() => void extractOne(selected, safeIndices)}
                >
                  {t("仅解压安全项（{n}）", { n: safeIndices.length })}
                </button>
              </div>
            )}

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
                const checked = mark.has(e.index);
                return (
                  <div
                    key={e.index}
                    className={`pe${checked ? " on" : ""}${e.risk.length > 0 ? " risky" : ""}`}
                    onClick={() => {
                      if (!e.isDir) toggleMark(e.index);
                    }}
                    role="button"
                    tabIndex={0}
                    onKeyDown={(ev) => {
                      if ((ev.key === "Enter" || ev.key === " ") && !e.isDir) toggleMark(e.index);
                    }}
                  >
                    <span className={`box${checked ? " on" : ""}${e.isDir ? " off" : ""}`}>{checked ? "✓" : ""}</span>
                    <span className="pe-ico">{e.isDir ? <DirIcon /> : <FileIcon />}</span>
                    <span className="pe-name" title={e.raw ? `${e.name}\n${e.raw}` : e.name}>{e.name}</span>
                    {e.legacy && <span className="rb gbk">GBK</span>}
                    {riskChips(e)}
                    {!e.isDir && (
                      <button
                        className="pe-eye"
                        title={t("查看内容")}
                        aria-label={t("查看内容")}
                        onClick={(ev) => {
                          ev.stopPropagation();
                          void peekEntry(selected, e.index);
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

            <div className="preview-foot">
              <button
                className="btn sm wide"
                disabled={busy || selected.status === "done"}
                onClick={() => void extractOne(selected, undefined, true)}
              >
                <FolderOpenIcon /> {t("解压并打开")}
              </button>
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
