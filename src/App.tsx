import { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { PreferenceControls, useI18n } from "./lib/i18n";
import { isShell } from "./lib/format";
import { ArchiveIcon, BoxIcon, CloseIcon, MaxIcon, MinIcon } from "./components/icons";
import ExtractPane from "./components/ExtractPane";
import CompressPane from "./components/CompressPane";

type Mode = "extract" | "compress";
export type ToastAction = { label: string; run: () => void };
export type Notify = (kind: "ok" | "bad", text: string, action?: ToastAction) => void;
type Toast = { kind: "ok" | "bad"; text: string; action?: ToastAction } | null;

export default function App() {
  const { t, td } = useI18n();
  const [mode, setMode] = useState<Mode>("extract");
  const [toast, setToast] = useState<Toast>(null);

  useEffect(() => {
    if (!toast) return;
    // 带操作按钮的提示留久一点，给用户点击时间
    const id = window.setTimeout(() => setToast(null), toast.action ? 6000 : 2800);
    return () => window.clearTimeout(id);
  }, [toast]);

  const notify: Notify = useCallback(
    (kind, text, action) => setToast({ kind, text, action }),
    []
  );

  const winAction = useCallback(
    async (action: "minimize" | "maximize" | "close") => {
      if (!isShell()) return;
      try {
        if (action === "minimize") await invoke("win_minimize");
        else if (action === "close") await invoke("win_close");
        else await invoke("win_toggle_maximize");
      } catch (e) {
        setToast({ kind: "bad", text: t("窗口操作失败：{msg}", { msg: td(String(e)) }) });
      }
    },
    [t, td]
  );

  return (
    <div className="app">
      <header className="topbar"
        onMouseDown={(e) => {
          if (e.button !== 0) return;
          const el = e.target as HTMLElement;
          if (el.closest("button, input, a, select, .pref-group")) return;
          void import("@tauri-apps/api/core")
            .then(({ invoke }) => invoke("win_start_drag"))
            .catch(() => {});
        }}
        >
        <div className="brand"><i />SHADOWMOON <small>ZIP</small></div>
        <nav className="tabs">
          <button className={mode === "extract" ? "on" : ""} onClick={() => setMode("extract")}>
            <BoxIcon size={12} />
            {t("解压")}
          </button>
          <button className={mode === "compress" ? "on" : ""} onClick={() => setMode("compress")}>
            <ArchiveIcon size={12} />
            {t("压缩")}
          </button>
        </nav>
        <div className="spacer" data-tauri-drag-region />
        <span className="tag">{mode === "extract" ? t("拖入即解压") : t("打包成 zip")}</span>
        <PreferenceControls />
        <div className="win-controls">
          <button className="wc" aria-label={t("最小化")} onClick={() => void winAction("minimize")}><MinIcon /></button>
          <button className="wc" aria-label={t("最大化")} onClick={() => void winAction("maximize")}><MaxIcon /></button>
          <button className="wc close" aria-label={t("关闭")} onClick={() => void winAction("close")}><CloseIcon /></button>
        </div>
      </header>

      {mode === "extract" ? <ExtractPane notify={notify} /> : <CompressPane notify={notify} />}

      {toast && (
        <div className="toast-wrap">
          <div className={`toast${toast.kind === "bad" ? " bad" : ""}`}>
            <b>{toast.kind === "bad" ? t("失败") : t("完成")}</b>
            <span className="toast-text">{toast.text}</span>
            {toast.action && (
              <button
                className="toast-act"
                onClick={() => {
                  toast.action?.run();
                  setToast(null);
                }}
              >
                {toast.action.label}
              </button>
            )}
            <button className="toast-x" aria-label={t("关闭")} onClick={() => setToast(null)}>
              <CloseIcon size={10} />
            </button>
          </div>
        </div>
      )}
    </div>
  );
}
