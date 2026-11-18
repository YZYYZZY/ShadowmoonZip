import { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { PreferenceControls, useI18n } from "./lib/i18n";
import { isShell } from "./lib/format";
import { CloseIcon, MaxIcon, MinIcon } from "./components/icons";
import ExtractPane from "./components/ExtractPane";
import CompressPane from "./components/CompressPane";

type Mode = "extract" | "compress";
type Notify = (kind: "ok" | "bad", text: string) => void;
type Toast = { kind: "ok" | "bad"; text: string } | null;

export default function App() {
  const { t, td } = useI18n();
  const [mode, setMode] = useState<Mode>("extract");
  const [toast, setToast] = useState<Toast>(null);

  useEffect(() => {
    if (!toast) return;
    const id = window.setTimeout(() => setToast(null), 2800);
    return () => window.clearTimeout(id);
  }, [toast]);

  const notify: Notify = useCallback((kind, text) => setToast({ kind, text }), []);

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
      <header className="topbar">
        <div className="brand"><i />SHADOWMOON <small>ZIP</small></div>
        <nav className="tabs">
          <button className={mode === "extract" ? "on" : ""} onClick={() => setMode("extract")}>
            {t("解压")}
          </button>
          <button className={mode === "compress" ? "on" : ""} onClick={() => setMode("compress")}>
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
            <b>{toast.kind === "bad" ? t("失败") : t("提示")}</b>
            {toast.text}
          </div>
        </div>
      )}
    </div>
  );
}
