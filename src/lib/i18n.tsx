import { useCallback, useEffect, useRef, useState, useSyncExternalStore } from "react";
import {
  BACKEND_EN,
  COMMON_EN,
  getPrefs,
  localeTag,
  setLocale,
  setTheme,
  subscribe,
  translate,
  translateDynamic,
  type Dict,
  type ThemeMode,
  type Vars,
} from "../../../../packages/i18n/prefs";

/** Zip 专属文案：key 为中文原文，value 为英文。 */
const ZIP_EN: Dict = {
  // 拖放区
  "拖入即解压": "Drop to extract",
  "把压缩包拖进窗口，或点击选择文件": "Drop archives into the window, or click to browse",
  "支持 zip / tar.gz / tgz / tar / gz": "Supports zip / tar.gz / tgz / tar / gz",
  "选择压缩包": "Choose archives",
  "预览模式：拖放解析需要桌面外壳": "Preview mode: drop parsing needs the desktop shell",

  // 列表与状态
  "{n} 个压缩包 · 共 {size}": "{n} archives · {size} total",
  "待解压": "Ready",
  "解压中…": "Extracting…",
  "已解压": "Extracted",
  "解压失败": "Failed",
  "全部解压": "Extract all",
  "解压": "Extract",
  "移除": "Remove",
  "打开目录": "Open folder",
  "清空列表": "Clear list",

  // 预览
  "内容预览": "Contents",
  "共 {n} 项 · {size}": "{n} items · {size}",
  "空压缩包": "Empty archive",
  "文件夹": "Folder",
  "文件": "File",

  // 目标目录
  "解压位置": "Destination",
  "默认：压缩包旁边的同名文件夹": "Default: a same-name folder next to the archive",
  "固定目录：{path}": "Fixed folder: {path}",
  "选择解压目录": "Choose destination",
  "恢复默认": "Reset to default",

  // 结果反馈
  "解压完成：{n} 个文件 · {size}": "Extracted {n} files · {size}",
  "解压失败：{msg}": "Extraction failed: {msg}",
  "已移除 {name}": "Removed {name}",
  "没有可解压的压缩包": "Nothing to extract",

  // 顶栏与模式
  "压缩": "Compress",
  "打包成 zip": "Pack into zip",
  "压缩包": "Archives",

  // 队列与进度
  "继续添加压缩包": "Add more archives",
  "压缩比 {n}%": "ratio {n}%",
  "{n} 项 · {size}": "{n} items · {size}",
  "{n} 项 · 共 {size}": "{n} items · {size} total",
  "取消": "Cancel",
  "压缩中…": "Compressing…",

  // 预览增强
  "搜索条目": "Search entries",
  "已选 {n} 项": "{n} selected",
  "全选": "Select all",
  "解压所选": "Extract selected",
  "没有匹配的条目": "No matching entries",
  "查看内容": "Preview content",
  "仅列出前 500 项": "Only the first 500 entries are listed",
  "校验": "Verify",
  "校验中…": "Verifying…",
  "校验完整性": "Verify integrity",
  "校验通过：{n} 项 · {size}": "Verified {n} entries · {size}",
  "校验失败：{msg}": "Verification failed: {msg}",
  "预览失败：{msg}": "Preview failed: {msg}",
  "二进制文件，无法以文本预览": "Binary file, cannot preview as text",
  "（空文件）": "(empty file)",
  "已截断：仅显示前 {size}": "Truncated: showing first {size}",
  "关闭": "Close",

  // 冲突策略
  "冲突策略": "Conflict policy",
  "自动改名": "Rename",
  "覆盖": "Overwrite",
  "跳过": "Skip",
  "（跳过 {n} 个已存在文件）": " ({n} existing files skipped)",

  // 压缩页
  "把文件或文件夹拖进窗口": "Drop files or folders into the window",
  "任意内容都能打包成一个 zip": "Anything can be packed into a single zip",
  "选择要压缩的文件": "Choose files to compress",
  "选择要压缩的文件夹": "Choose folders to compress",
  "选择文件": "Choose files",
  "选择文件夹": "Choose folder",
  "继续添加文件或文件夹": "Add more files or folders",
  "添加文件": "Add files",
  "添加文件夹": "Add folder",
  "压缩设置": "Compression settings",
  "保存为": "Save as",
  "未选择": "Not chosen",
  "压缩级别": "Level",
  "更快": "Faster",
  "更小": "Smaller",
  "合计": "Total",
  "{n} 个文件 · {size}": "{n} files · {size}",
  "文件 · {size}": "File · {size}",
  "开始压缩": "Compress",
  "没有可压缩的内容": "Nothing to compress",
  "请先选择保存位置": "Choose a destination first",
  "压缩完成：{n} 个文件 · {size}": "Compressed {n} files · {size}",
  "压缩失败：{msg}": "Compression failed: {msg}",
  "预览模式：打包需要桌面外壳": "Preview mode: packing needs the desktop shell",
  "完成": "Done",
  "原大小": "Original",
  "压缩后": "Compressed",
  "体积比": "Ratio",
  "耗时": "Time",
  "在资源管理器中显示": "Show in Explorer",

  // v0.3 买点：编码修复 / 智能解压 / 安全预检
  "支持 zip / tar.gz / tgz / tar / gz · 自动修复中文乱码":
    "zip / tar.gz / tgz / tar / gz · fixes garbled CJK names",
  "文件名编码": "Name encoding",
  "自动": "Auto",
  "已修复 {n} 个乱码文件名": "Fixed {n} garbled filenames",
  "已修复 {n} 个乱码名": "{n} names repaired",
  "强制按 GBK 解码": "forced GBK",
  "智能解压：去掉外层目录 {name}/": "Smart extract: drop wrapper {name}/",
  "安全预检": "Safety check",
  "检测到 {n} 个风险项": "{n} risky items",
  "{n} 个风险项": "{n} risky",
  "疑似压缩炸弹": "Possible zip bomb",
  "实为可执行": "Actually an .exe",
  "实为压缩包": "Actually an archive",
  "真实类型": "Real type",
  "扩展名是图片或文档，字节里却是可执行文件——打开就运行": "Extension says image/doc, bytes say executable",
  "扩展名是图片或文档，字节里却是压缩包（图种）": "Extension says image/doc, bytes say archive",
  "可执行": "Executable",
  "脚本": "Script",
  "伪装": "Disguised",
  "越界": "Path escape",
  "仅解压安全项（{n}）": "Extract safe items ({n})",
  "解压并打开": "Extract & open",
  "修复 {n} 个文件名": "fixed {n} names",
  "跳过 {n} 个已存在文件": "skipped {n} existing",
  "二进制或过大的文件，无法预览": "Binary or oversized file — cannot preview",
  "查看示例": "Load sample",
  "{n} 线程并行": "{n} threads",
  "把压缩包拖进窗口": "Drop archives here",
  "最近": "Recent",
  "打开文件": "Open file",
  "手动指定": "manual",
  "自动识别": "auto-detected",
  "打开目录（解压中也可打开）": "Open folder (available while extracting)",
  "移除所选": "Remove",
  "清除": "Clear",
};

const EN: Dict = { ...COMMON_EN, ...ZIP_EN };

export function useI18n() {
  const prefs = useSyncExternalStore(subscribe, getPrefs, getPrefs);
  const t = useCallback((zh: string, vars?: Vars) => translate(zh, vars, prefs.locale, EN), [prefs.locale]);
  const td = useCallback((text: string) => translateDynamic(text, prefs.locale, BACKEND_EN), [prefs.locale]);
  return { ...prefs, t, td, tag: localeTag(prefs.locale) };
}

/* ---------------- 偏好控件 ---------------- */

const NEXT_THEME: Record<ThemeMode, ThemeMode> = {
  dark: "light",
  light: "system",
  system: "dark",
};

function MoonIcon() {
  return (
    <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round">
      <path d="M20 14.5A8 8 0 0 1 9.5 4a8 8 0 1 0 10.5 10.5Z" />
    </svg>
  );
}

function SunIcon() {
  return (
    <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round">
      <circle cx="12" cy="12" r="4" />
      <path d="M12 2v2M12 20v2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M2 12h2M20 12h2M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4" />
    </svg>
  );
}

function SystemIcon() {
  return (
    <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round">
      <rect x="3" y="4" width="18" height="13" rx="1" />
      <path d="M8 21h8M12 17v4" />
    </svg>
  );
}

function SlidersIcon() {
  return (
    <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round">
      <path d="M4 7h9M17 7h3M4 17h3M11 17h9" />
      <circle cx="15" cy="7" r="2" />
      <circle cx="9" cy="17" r="2" />
    </svg>
  );
}

/** 外观 / 语言分段选择器，可内联或作为浮层。 */
export function PreferencePanel({ variant = "inline" }: { variant?: "inline" | "popover" }) {
  const { theme, locale, t } = useI18n();
  const themes: ThemeMode[] = ["dark", "light", "system"];
  return (
    <div className={variant === "popover" ? "pref-pop" : "pref-inline"}>
      <div className="pref-section">
        <span className="grow">{t("外观")}</span>
        <div className="pref-seg">
          {themes.map((m) => (
            <button key={m} className={theme === m ? "on" : ""} onClick={() => setTheme(m)}>
              {m === "dark" ? t("黑夜") : m === "light" ? t("白昼") : t("跟随系统")}
            </button>
          ))}
        </div>
      </div>
      <div className="pref-section">
        <span className="grow">{t("语言")}</span>
        <div className="pref-seg">
          <button className={locale === "zh" ? "on" : ""} onClick={() => setLocale("zh")}>中文</button>
          <button className={locale === "en" ? "on" : ""} onClick={() => setLocale("en")}>English</button>
        </div>
      </div>
    </div>
  );
}

/** 顶栏紧凑入口：主题循环切换、语言切换、展开完整选择器。 */
export function PreferenceControls() {
  const { theme, locale, t } = useI18n();
  const [open, setOpen] = useState(false);
  const ref = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!open) return;
    const onDown = (e: MouseEvent) => {
      if (ref.current && !ref.current.contains(e.target as Node)) setOpen(false);
    };
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, [open]);

  const label =
    theme === "dark" ? t("外观：黑夜") : theme === "light" ? t("外观：白昼") : t("外观：跟随系统");

  return (
    <div className="pref-group" ref={ref}>
      <button className="pref-btn" title={label} aria-label={label} onClick={() => setTheme(NEXT_THEME[theme])}>
        {theme === "dark" ? <MoonIcon /> : theme === "light" ? <SunIcon /> : <SystemIcon />}
      </button>
      <button
        className="pref-btn mono"
        title={t("切换语言")}
        aria-label={t("切换语言")}
        onClick={() => setLocale(locale === "zh" ? "en" : "zh")}
      >
        {locale === "zh" ? "中" : "EN"}
      </button>
      <button
        className="pref-btn"
        title={t("外观")}
        aria-label={t("外观")}
        onClick={() => setOpen((v) => !v)}
      >
        <SlidersIcon />
      </button>
      {open && <PreferencePanel variant="popover" />}
    </div>
  );
}
