/* Shadowmoon Zip · Rust 后端 v0.3
 *
 * 核心买点都在这一层：
 *   1. 文件名编码修复 —— 老工具打的 zip 文件名是 GBK，Windows 上必然乱码；
 *      这里读原始字节，自动判定 UTF-8 / GBK，解压写盘也用修复后的名字。
 *   2. 智能解压 —— 识别「单层包裹目录」，可剥掉后直接摊平。
 *   3. 安全预检 —— 标记可执行/脚本文件、伪装双扩展名、路径穿越、zip 炸弹。
 *
 * 所有落盘路径统一过 safe_join（防 zip-slip）。
 */

use encoding_rs::{Encoding, GBK};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs,
    io::{BufWriter, Read, Write},
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tauri::{AppHandle, Emitter, State, Window};
use walkdir::WalkDir;

/* ================= 窗口控制 ================= */

#[tauri::command]
fn win_minimize(window: Window) -> Result<(), String> {
    window.minimize().map_err(|e| e.to_string())
}

#[tauri::command]
fn win_toggle_maximize(window: Window) -> Result<bool, String> {
    let maximized = window.is_maximized().map_err(|e| e.to_string())?;
    if maximized {
        window.unmaximize().map_err(|e| e.to_string())?;
        Ok(false)
    } else {
        window.maximize().map_err(|e| e.to_string())?;
        Ok(true)
    }
}

#[tauri::command]
fn win_close(window: Window) -> Result<(), String> {
    window.close().map_err(|e| e.to_string())
}

/* ================= 共享偏好 ================= */

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(default)]
struct Prefs {
    theme: String,
    locale: String,
}

impl Default for Prefs {
    fn default() -> Self {
        Self { theme: "dark".into(), locale: "zh".into() }
    }
}

fn prefs_path() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
    PathBuf::from(base).join("Shadowmoon").join("prefs.json")
}

#[tauri::command]
fn prefs_get() -> Option<Prefs> {
    let text = fs::read_to_string(prefs_path()).ok()?;
    serde_json::from_str::<Prefs>(text.trim_start_matches('\u{feff}')).ok()
}

#[tauri::command]
fn prefs_set(prefs: Prefs) -> Result<(), String> {
    let normalized = Prefs {
        theme: match prefs.theme.as_str() {
            "light" | "system" => prefs.theme.clone(),
            _ => "dark".into(),
        },
        locale: if prefs.locale == "en" { "en".into() } else { "zh".into() },
    };
    let path = prefs_path();
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let text = serde_json::to_string_pretty(&normalized).map_err(|e| e.to_string())?;
    fs::write(path, text).map_err(|e| e.to_string())
}

/* ================= 长任务：进度与取消 ================= */

const EVT_PROGRESS: &str = "zip:progress";

#[derive(Default)]
struct ZipCtl {
    cancel: Arc<AtomicBool>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Progress {
    phase: String,
    done: u64,
    total: u64,
    name: String,
}

struct Tick<'a> {
    app: Option<&'a AppHandle>,
    phase: &'static str,
    total: u64,
    done: u64,
    last: Instant,
}

impl<'a> Tick<'a> {
    fn new(app: &'a AppHandle, phase: &'static str, total: u64) -> Self {
        let t = Tick { app: Some(app), phase, total, done: 0, last: Instant::now() - Duration::from_secs(5) };
        t.emit("");
        t
    }

    #[allow(dead_code)]
    fn quiet(phase: &'static str, total: u64) -> Tick<'static> {
        Tick { app: None, phase, total, done: 0, last: Instant::now() }
    }

    fn emit(&self, name: &str) {
        let Some(app) = self.app else { return };
        let _ = app.emit(
            EVT_PROGRESS,
            Progress {
                phase: self.phase.to_string(),
                done: self.done,
                total: self.total,
                name: name.to_string(),
            },
        );
    }

    fn tick(&mut self, name: &str) {
        self.done += 1;
        if self.last.elapsed() >= Duration::from_millis(70) || self.done >= self.total {
            self.last = Instant::now();
            self.emit(name);
        }
    }

    fn touch(&mut self, name: &str) {
        if self.last.elapsed() >= Duration::from_millis(120) {
            self.last = Instant::now();
            self.emit(name);
        }
    }
}

#[tauri::command]
fn zip_cancel(ctl: State<ZipCtl>) {
    ctl.cancel.store(true, Ordering::SeqCst);
}

/* ================= 压缩包识别 ================= */

#[derive(Debug, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum ArchiveKind {
    Zip,
    TarGz,
    Tar,
    Gz,
}

impl ArchiveKind {
    fn from_path(path: &Path) -> Option<Self> {
        let name = path.file_name()?.to_str()?.to_ascii_lowercase();
        if name.ends_with(".zip") {
            Some(Self::Zip)
        } else if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
            Some(Self::TarGz)
        } else if name.ends_with(".tar") {
            Some(Self::Tar)
        } else if name.ends_with(".gz") {
            Some(Self::Gz)
        } else {
            None
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Self::Zip => "zip",
            Self::TarGz => "tar.gz",
            Self::Tar => "tar",
            Self::Gz => "gz",
        }
    }
}

/* ================= 文件名编码修复 ================= */

#[derive(Clone, Copy, PartialEq, Eq)]
enum EncMode {
    Auto,
    Utf8,
    Gbk,
}

impl EncMode {
    fn from_arg(s: Option<String>) -> Self {
        match s.as_deref() {
            Some("utf8") | Some("utf-8") => Self::Utf8,
            Some("gbk") => Self::Gbk,
            _ => Self::Auto,
        }
    }
}

/// 解一个条目名的原始字节。返回（显示名, 是否经 GBK 修复）。
///
/// 判定规则：ASCII 直接可用；能按 UTF-8 解就用 UTF-8（现代工具都会置 UTF-8 标志）；
/// 解不了说明是老编码（中文场景基本是 GBK），按 GBK 重新解码。
fn decode_name(raw: &[u8], mode: EncMode) -> (String, bool) {
    if raw.is_ascii() {
        return (String::from_utf8_lossy(raw).into_owned(), false);
    }
    match mode {
        EncMode::Utf8 => (String::from_utf8_lossy(raw).into_owned(), false),
        EncMode::Gbk => {
            let (cow, _, had_err) = GBK.decode(raw);
            (cow.into_owned(), !had_err)
        }
        EncMode::Auto => {
            if let Ok(s) = std::str::from_utf8(raw) {
                return (s.to_string(), false);
            }
            let (cow, _, _) = GBK.decode(raw);
            (cow.into_owned(), true)
        }
    }
}

fn decode_with(enc: &'static Encoding, raw: &[u8]) -> String {
    let (cow, _, _) = enc.decode(raw);
    cow.into_owned()
}

/* ================= 安全预检 ================= */

const EXE_EXT: &[&str] = &["exe", "dll", "scr", "com", "pif", "cpl", "msi", "sys", "drv", "ocx", "jar"];
const SCRIPT_EXT: &[&str] = &["bat", "cmd", "ps1", "vbs", "vbe", "js", "jse", "wsf", "wsh", "hta", "reg", "lnk"];
const DECOY_EXT: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "bmp", "webp", "mp3", "mp4", "avi", "mkv", "pdf", "doc", "docx", "xls",
    "xlsx", "ppt", "pptx", "txt", "csv", "zip", "rar", "7z",
];

fn ext_of(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    lower.rsplit('.').next().unwrap_or("").to_string()
}

fn risk_of(name: &str, is_dir: bool) -> Vec<String> {
    if is_dir {
        return Vec::new();
    }
    let mut out = Vec::new();
    let ext = ext_of(name);
    if EXE_EXT.contains(&ext.as_str()) {
        out.push("exe".into());
    }
    if SCRIPT_EXT.contains(&ext.as_str()) {
        out.push("script".into());
    }
    // 伪装：图片/文档后缀后面又跟一个可执行后缀，例如 照片.jpg.exe
    let parts: Vec<String> = name.to_ascii_lowercase().split('.').map(|s| s.to_string()).collect();
    if parts.len() >= 3 {
        let second_last = &parts[parts.len() - 2];
        if DECOY_EXT.contains(&second_last.as_str())
            && (EXE_EXT.contains(&ext.as_str()) || SCRIPT_EXT.contains(&ext.as_str()))
        {
            out.push("spoof".into());
        }
    }
    out
}

/// 条目名本身是否危险（绝对路径 / 盘符 / `..` / UNC）。
fn unsafe_name(name: &str) -> bool {
    let rel = Path::new(name);
    if rel.is_absolute() || name.contains(':') || name.starts_with("\\\\") {
        return true;
    }
    rel.components().any(|c| matches!(c, Component::ParentDir))
}

/* ================= 扫描：列表 + 风险 + 包裹目录 ================= */

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    index: usize,
    name: String,
    raw: String,
    size: u64,
    is_dir: bool,
    legacy: bool,
    risk: Vec<String>,
}

#[derive(Debug, Default, Serialize, Clone, Copy)]
#[serde(rename_all = "camelCase")]
struct Risks {
    exe: u64,
    script: u64,
    spoof: u64,
    traversal: u64,
    total: u64,
    bomb: bool,
}

struct Scan {
    entries: Vec<Entry>,
    count: u64,
    total: u64,
    truncated: bool,
    risks: Risks,
    legacy: u64,
}

const PREVIEW_MAX: usize = 500;

fn scan_archive(p: &Path, kind: ArchiveKind, mode: EncMode, limit: usize) -> Result<Scan, String> {
    match kind {
        ArchiveKind::Zip => scan_zip(p, mode, limit),
        ArchiveKind::TarGz => scan_tar(p, mode, limit, true),
        ArchiveKind::Tar => scan_tar(p, mode, limit, false),
        ArchiveKind::Gz => scan_gz(p),
    }
}

fn empty_scan() -> Scan {
    Scan { entries: Vec::new(), count: 0, total: 0, truncated: false, risks: Risks::default(), legacy: 0 }
}

/// 记录一条目的风险与统计（条目被截断也照常计数）。
fn note(scan: &mut Scan, entry: &Entry) {
    scan.count += 1;
    scan.total += entry.size;
    if entry.legacy {
        scan.legacy += 1;
    }
    for r in &entry.risk {
        match r.as_str() {
            "exe" => scan.risks.exe += 1,
            "script" => scan.risks.script += 1,
            "spoof" => scan.risks.spoof += 1,
            "traversal" => scan.risks.traversal += 1,
            _ => {}
        }
    }
    scan.risks.total = scan.risks.exe + scan.risks.script + scan.risks.spoof + scan.risks.traversal;
}

fn build_entry(index: usize, raw: &[u8], mode: EncMode, size: u64, is_dir: bool) -> Entry {
    let (decoded, legacy) = decode_name(raw, mode);
    let clean = decoded.trim_end_matches('/').to_string();
    let mut risk = risk_of(&clean, is_dir);
    if unsafe_name(&clean) {
        risk.push("traversal".into());
    }
    Entry {
        index,
        name: if is_dir { format!("{clean}/") } else { clean },
        // 乱码时给出原始字节的对照显示，方便用户判断是否该切编码
        raw: if legacy { decode_with(encoding_rs::WINDOWS_1252, raw) } else { String::new() },
        size,
        is_dir,
        legacy,
        risk,
    }
}

fn scan_zip(p: &Path, mode: EncMode, limit: usize) -> Result<Scan, String> {
    let file = fs::File::open(p).map_err(|e| format!("无法打开：{e}"))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("读取失败：{e}"))?;
    let mut scan = empty_scan();
    for i in 0..zip.len() {
        let e = zip.by_index(i).map_err(|e| format!("读取失败：{e}"))?;
        let entry = build_entry(i, e.name_raw(), mode, e.size(), e.is_dir());
        let keep = scan.entries.len() < limit;
        if !keep {
            scan.truncated = true;
        }
        note(&mut scan, &entry);
        if keep {
            scan.entries.push(entry);
        }
    }
    Ok(scan)
}

fn scan_tar(p: &Path, mode: EncMode, limit: usize, gz: bool) -> Result<Scan, String> {
    let file = fs::File::open(p).map_err(|e| format!("无法打开：{e}"))?;
    let reader: Box<dyn Read> = if gz {
        Box::new(flate2::read::GzDecoder::new(file))
    } else {
        Box::new(file)
    };
    let mut archive = tar::Archive::new(reader);
    let mut scan = empty_scan();
    let mut idx = 0usize;
    for e in archive.entries().map_err(|e| format!("读取失败：{e}"))? {
        let e = e.map_err(|e| format!("读取失败：{e}"))?;
        let entry = build_entry(idx, e.path_bytes().as_ref(), mode, e.size(), e.header().entry_type().is_dir());
        let keep = scan.entries.len() < limit;
        if !keep {
            scan.truncated = true;
        }
        note(&mut scan, &entry);
        if keep {
            scan.entries.push(entry);
        }
        idx += 1;
    }
    Ok(scan)
}

fn scan_gz(p: &Path) -> Result<Scan, String> {
    let total = fs::read(p)
        .ok()
        .filter(|b| b.len() >= 4)
        .map(|b| {
            let tail = &b[b.len() - 4..];
            u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]) as u64
        })
        .unwrap_or(0);
    let inner = p
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".into());
    let entry = Entry {
        index: 0,
        name: inner.clone(),
        raw: String::new(),
        size: total,
        is_dir: false,
        legacy: false,
        risk: risk_of(&inner, false),
    };
    let mut scan = empty_scan();
    note(&mut scan, &entry);
    scan.entries.push(entry);
    Ok(scan)
}

/// 单层包裹目录：所有文件都在同一个顶层目录下，且根级没有文件。
fn wrapper_of(entries: &[Entry]) -> Option<String> {
    let mut top: Option<String> = None;
    let mut files = 0u64;
    for e in entries {
        if e.is_dir {
            continue;
        }
        let name = e.name.trim_end_matches('/');
        if !name.contains('/') {
            return None;
        }
        let first = name.split('/').next()?.to_string();
        if first.is_empty() {
            return None;
        }
        match &top {
            None => top = Some(first),
            Some(t) if *t == first => {}
            _ => return None,
        }
        files += 1;
    }
    if files == 0 {
        None
    } else {
        top
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ArchiveInfo {
    kind: String,
    entries: Vec<Entry>,
    entry_count: u64,
    total_uncompressed: u64,
    compressed_size: u64,
    truncated: bool,
    wrapper: Option<String>,
    legacy_names: u64,
    risks: Risks,
}

#[tauri::command]
fn archive_info(path: String, encoding: Option<String>) -> Result<ArchiveInfo, String> {
    let p = PathBuf::from(&path);
    if !p.is_file() {
        return Err("文件不存在".into());
    }
    let kind = ArchiveKind::from_path(&p).ok_or_else(|| "不是支持的压缩格式".to_string())?;
    let mode = EncMode::from_arg(encoding);
    let mut scan = scan_archive(&p, kind, mode, PREVIEW_MAX)?;

    let compressed = fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
    scan.risks.bomb = scan.total > 1_073_741_824 && compressed > 0 && scan.total / compressed.max(1) > 100;

    // 目录在前、名字稳定排序；包裹目录要在排序前判定（顺序无关，这里排序后同样成立）
    scan.entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
    let wrapper = wrapper_of(&scan.entries);

    Ok(ArchiveInfo {
        kind: kind.label().into(),
        entries: scan.entries,
        entry_count: scan.count,
        total_uncompressed: scan.total,
        compressed_size: compressed,
        truncated: scan.truncated,
        wrapper,
        legacy_names: scan.legacy,
        risks: scan.risks,
    })
}

/* ================= 路径工具 ================= */

fn default_dest(p: &Path) -> PathBuf {
    let name = p
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "extracted".into());
    p.parent().unwrap_or(Path::new(".")).join(name)
}

fn safe_join(root: &Path, name: &str) -> Result<PathBuf, String> {
    let rel = Path::new(name);
    if rel.is_absolute() {
        return Err(format!("压缩包路径不安全：{name}"));
    }
    for comp in rel.components() {
        if let Component::ParentDir = comp {
            return Err(format!("压缩包路径不安全：{name}"));
        }
    }
    if name.contains(':') || name.starts_with("\\\\") {
        return Err(format!("压缩包路径不安全：{name}"));
    }
    let joined = root.join(rel);
    if !joined.starts_with(root) {
        return Err(format!("压缩包路径不安全：{name}"));
    }
    Ok(joined)
}

fn unique_dir(d: &Path) -> PathBuf {
    if !d.exists() {
        return d.to_path_buf();
    }
    let base = d.to_string_lossy().to_string();
    for i in 2..1000 {
        let candidate = PathBuf::from(format!("{base} ({i})"));
        if !candidate.exists() {
            return candidate;
        }
    }
    d.to_path_buf()
}

/* ================= 解压 ================= */

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExtractReport {
    dest: String,
    files: u64,
    bytes: u64,
    skipped: u64,
    fixed_names: u64,
    elapsed_ms: u64,
}

struct Ctx<'a> {
    root: &'a Path,
    skip: bool,
    only: Option<&'a HashSet<usize>>,
    flatten: Option<&'a str>,
    cancel: &'a AtomicBool,
    tick: Tick<'a>,
    files: u64,
    bytes: u64,
    skipped: u64,
    fixed: u64,
}

impl Ctx<'_> {
    fn live(&self) -> Result<(), String> {
        if self.cancel.load(Ordering::SeqCst) {
            Err("已取消".into())
        } else {
            Ok(())
        }
    }

    fn wanted(&self, index: usize) -> bool {
        match self.only {
            Some(set) => set.contains(&index),
            None => true,
        }
    }

    /// 按「智能解压」剥掉包裹目录；返回 None 表示该条目跳过。
    fn map_name(&self, name: &str) -> Option<String> {
        let name = name.trim_end_matches('/');
        let Some(w) = self.flatten else { return Some(name.to_string()) };
        if name == w {
            return None;
        }
        let prefix = format!("{w}/");
        Some(name.strip_prefix(&prefix).unwrap_or(name).to_string())
    }

    fn write_file(&mut self, name: &str, size: u64, legacy: bool, reader: &mut dyn Read) -> Result<(), String> {
        let out_path = safe_join(self.root, name)?;
        if self.skip && out_path.exists() {
            self.skipped += 1;
            return Ok(());
        }
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
        }
        let mut out = fs::File::create(&out_path).map_err(|e| format!("写入失败：{e}"))?;
        std::io::copy(reader, &mut out).map_err(|e| format!("写入失败：{e}"))?;
        self.files += 1;
        self.bytes += size;
        if legacy {
            self.fixed += 1;
        }
        Ok(())
    }

    fn mkdir(&self, name: &str) -> Result<(), String> {
        if name.is_empty() {
            return Ok(());
        }
        let dir = safe_join(self.root, name)?;
        fs::create_dir_all(&dir).map_err(|e| format!("创建目录失败：{e}"))
    }
}

#[tauri::command]
fn extract_archive(
    app: AppHandle,
    ctl: State<ZipCtl>,
    path: String,
    dest: Option<String>,
    conflict: Option<String>,
    only: Option<Vec<usize>>,
    flatten: Option<bool>,
    encoding: Option<String>,
) -> Result<ExtractReport, String> {
    let p = PathBuf::from(&path);
    if !p.is_file() {
        return Err("文件不存在".into());
    }
    let kind = ArchiveKind::from_path(&p).ok_or_else(|| "不是支持的压缩格式".to_string())?;
    let policy = conflict.unwrap_or_else(|| "auto".into());
    let mode = EncMode::from_arg(encoding);
    ctl.cancel.store(false, Ordering::SeqCst);

    // 全量扫描（不截断）：名字、包裹目录、总条目数都要准
    let scan = scan_archive(&p, kind, mode, usize::MAX)?;
    let wrapper = wrapper_of(&scan.entries);
    let use_flatten = flatten.unwrap_or(false) && wrapper.is_some();

    let root = match dest {
        Some(d) if !d.trim().is_empty() => {
            let d = PathBuf::from(d);
            fs::create_dir_all(&d).map_err(|e| format!("创建目录失败：{e}"))?;
            d.canonicalize().map_err(|e| format!("目录不可用：{e}"))?
        }
        _ => {
            let d = default_dest(&p);
            let d = if policy == "overwrite" { d } else { unique_dir(&d) };
            fs::create_dir_all(&d).map_err(|e| format!("创建目录失败：{e}"))?;
            d.canonicalize().map_err(|e| format!("目录不可用：{e}"))?
        }
    };

    let only_set: Option<HashSet<usize>> = only
        .filter(|v| !v.is_empty())
        .map(|v| v.into_iter().collect());
    let total = match &only_set {
        Some(set) => set.len() as u64,
        None => scan.count.max(1),
    };

    let start = Instant::now();
    let mut ctx = Ctx {
        root: &root,
        skip: policy == "skip",
        only: only_set.as_ref(),
        flatten: if use_flatten { wrapper.as_deref() } else { None },
        cancel: &ctl.cancel,
        tick: Tick::new(&app, "extract", total),
        files: 0,
        bytes: 0,
        skipped: 0,
        fixed: 0,
    };

    match kind {
        ArchiveKind::Zip => extract_zip(&p, &scan, &mut ctx)?,
        ArchiveKind::TarGz => extract_tar(&p, &scan, &mut ctx, true)?,
        ArchiveKind::Tar => extract_tar(&p, &scan, &mut ctx, false)?,
        ArchiveKind::Gz => extract_gz(&p, &scan, &mut ctx)?,
    }

    ctx.tick.done = total;
    ctx.tick.emit("");

    Ok(ExtractReport {
        dest: root.to_string_lossy().to_string(),
        files: ctx.files,
        bytes: ctx.bytes,
        skipped: ctx.skipped,
        fixed_names: ctx.fixed,
        elapsed_ms: start.elapsed().as_millis() as u64,
    })
}

fn extract_zip(p: &Path, scan: &Scan, ctx: &mut Ctx) -> Result<(), String> {
    let file = fs::File::open(p).map_err(|e| format!("无法打开：{e}"))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("读取失败：{e}"))?;
    for e in &scan.entries {
        ctx.live()?;
        if !ctx.wanted(e.index) {
            ctx.tick.touch(&e.name);
            continue;
        }
        let Some(name) = ctx.map_name(&e.name) else {
            ctx.tick.touch(&e.name);
            continue;
        };
        if e.is_dir {
            ctx.mkdir(&name)?;
        } else {
            let mut zf = zip.by_index(e.index).map_err(|err| format!("读取失败：{err}"))?;
            ctx.write_file(&name, e.size, e.legacy, &mut zf)?;
        }
        ctx.tick.tick(&name);
    }
    Ok(())
}

fn extract_tar(p: &Path, scan: &Scan, ctx: &mut Ctx, gz: bool) -> Result<(), String> {
    let file = fs::File::open(p).map_err(|e| format!("无法打开：{e}"))?;
    let reader: Box<dyn Read> = if gz {
        Box::new(flate2::read::GzDecoder::new(file))
    } else {
        Box::new(file)
    };
    let mut archive = tar::Archive::new(reader);
    archive.set_preserve_permissions(false);
    let mut idx = 0usize;
    for e in archive.entries().map_err(|e| format!("读取失败：{e}"))? {
        ctx.live()?;
        let mut e = e.map_err(|e| format!("读取失败：{e}"))?;
        let cur = idx;
        idx += 1;
        let meta = match scan.entries.get(cur) {
            Some(m) => m,
            None => continue,
        };
        let (src_name, is_dir, size, legacy, index) = (meta.name.clone(), meta.is_dir, meta.size, meta.legacy, meta.index);
        if !ctx.wanted(index) {
            ctx.tick.touch(&src_name);
            continue;
        }
        let Some(name) = ctx.map_name(&src_name) else {
            ctx.tick.touch(&src_name);
            continue;
        };
        if is_dir {
            ctx.mkdir(&name)?;
        } else {
            ctx.write_file(&name, size, legacy, &mut e)?;
        }
        ctx.tick.tick(&name);
    }
    Ok(())
}

fn extract_gz(p: &Path, scan: &Scan, ctx: &mut Ctx) -> Result<(), String> {
    let Some(meta) = scan.entries.first() else { return Ok(()) };
    if !ctx.wanted(meta.index) {
        return Ok(());
    }
    let name = meta.name.clone();
    let file = fs::File::open(p).map_err(|e| format!("无法打开：{e}"))?;
    let mut reader = flate2::read::GzDecoder::new(file);
    let out_path = safe_join(ctx.root, &name)?;
    if ctx.skip && out_path.exists() {
        ctx.skipped += 1;
        ctx.tick.tick(&name);
        return Ok(());
    }
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
    }
    let mut out = fs::File::create(&out_path).map_err(|e| format!("写入失败：{e}"))?;
    let bytes = std::io::copy(&mut reader, &mut out).map_err(|e| format!("写入失败：{e}"))?;
    ctx.files += 1;
    ctx.bytes += bytes;
    ctx.tick.tick(&name);
    Ok(())
}

/* ================= 打包 ================= */

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CreateReport {
    dest: String,
    files: u64,
    dirs: u64,
    bytes_in: u64,
    bytes_out: u64,
    elapsed_ms: u64,
}

struct Item {
    path: PathBuf,
    name: String,
    is_dir: bool,
}

fn write_zip(
    plan: &[Item],
    dest: &Path,
    level: i64,
    tick: &mut Tick,
    cancel: &AtomicBool,
) -> Result<(u64, u64, u64), String> {
    let method = if level == 0 {
        zip::CompressionMethod::Stored
    } else {
        zip::CompressionMethod::Deflated
    };
    let file_opts = zip::write::SimpleFileOptions::default()
        .compression_method(method)
        .compression_level(Some(level))
        .unix_permissions(0o644);
    let dir_opts = zip::write::SimpleFileOptions::default().unix_permissions(0o755);

    let out = fs::File::create(dest).map_err(|e| format!("无法创建压缩包：{e}"))?;
    let mut zw = zip::ZipWriter::new(BufWriter::new(out));
    let mut files = 0u64;
    let mut dirs = 0u64;
    let mut bytes_in = 0u64;

    for it in plan {
        if cancel.load(Ordering::SeqCst) {
            drop(zw);
            let _ = fs::remove_file(dest);
            return Err("已取消".into());
        }
        if it.is_dir {
            let name = format!("{}/", it.name.trim_end_matches('/'));
            zw.add_directory(name, dir_opts).map_err(|e| format!("写入失败：{e}"))?;
            dirs += 1;
        } else {
            zw.start_file(it.name.as_str(), file_opts).map_err(|e| format!("写入失败：{e}"))?;
            let mut src = fs::File::open(&it.path).map_err(|e| format!("无法读取 {}：{e}", it.name))?;
            std::io::copy(&mut src, &mut zw).map_err(|e| format!("写入失败：{e}"))?;
            bytes_in += fs::metadata(&it.path).map(|m| m.len()).unwrap_or(0);
            files += 1;
        }
        tick.tick(&it.name);
    }

    let mut inner = zw.finish().map_err(|e| format!("写入失败：{e}"))?;
    inner.flush().map_err(|e| format!("写入失败：{e}"))?;
    drop(inner);
    Ok((files, dirs, bytes_in))
}

#[tauri::command]
fn create_archive(
    app: AppHandle,
    ctl: State<ZipCtl>,
    sources: Vec<String>,
    dest: String,
    level: Option<i64>,
) -> Result<CreateReport, String> {
    if sources.is_empty() {
        return Err("没有要压缩的内容".into());
    }
    ctl.cancel.store(false, Ordering::SeqCst);

    let mut plan: Vec<Item> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for s in &sources {
        let sp = PathBuf::from(s);
        if !sp.exists() {
            return Err(format!("源路径不存在：{s}"));
        }
        let base = sp
            .file_name()
            .map(|x| x.to_string_lossy().to_string())
            .ok_or_else(|| "路径无效".to_string())?;
        if sp.is_dir() {
            for entry in WalkDir::new(&sp).follow_links(false) {
                let entry = entry.map_err(|e| format!("读取失败：{e}"))?;
                let rel = match entry.path().strip_prefix(&sp) {
                    Ok(r) => r,
                    Err(_) => continue,
                };
                if rel.as_os_str().is_empty() {
                    if seen.insert(base.clone()) {
                        plan.push(Item { path: sp.clone(), name: base.clone(), is_dir: true });
                    }
                    continue;
                }
                let name = format!("{}/{}", base, rel.to_string_lossy().replace('\\', "/"));
                let ft = entry.file_type();
                if ft.is_dir() {
                    if seen.insert(name.clone()) {
                        plan.push(Item { path: entry.path().to_path_buf(), name, is_dir: true });
                    }
                } else if ft.is_file() && seen.insert(name.clone()) {
                    plan.push(Item { path: entry.path().to_path_buf(), name, is_dir: false });
                }
            }
        } else if sp.is_file() && seen.insert(base.clone()) {
            plan.push(Item { path: sp.clone(), name: base, is_dir: false });
        }
    }

    if plan.is_empty() {
        return Err("没有要压缩的内容".into());
    }

    let dest_path = PathBuf::from(&dest);
    if let Some(dir) = dest_path.parent() {
        if !dir.as_os_str().is_empty() {
            fs::create_dir_all(dir).map_err(|e| format!("创建目录失败：{e}"))?;
        }
    }

    let lvl = level.unwrap_or(6).clamp(0, 9);
    let start = Instant::now();
    let mut tick = Tick::new(&app, "create", plan.len() as u64);
    let (files, dirs, bytes_in) = write_zip(&plan, &dest_path, lvl, &mut tick, &ctl.cancel)?;
    tick.done = plan.len() as u64;
    tick.emit("");

    Ok(CreateReport {
        dest: dest_path.to_string_lossy().to_string(),
        files,
        dirs,
        bytes_in,
        bytes_out: fs::metadata(&dest_path).map(|m| m.len()).unwrap_or(0),
        elapsed_ms: start.elapsed().as_millis() as u64,
    })
}

/* ================= 完整性校验 ================= */

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TestReport {
    entries: u64,
    bytes: u64,
    ok: bool,
    error: Option<String>,
    elapsed_ms: u64,
}

#[tauri::command]
fn test_archive(app: AppHandle, ctl: State<ZipCtl>, path: String) -> Result<TestReport, String> {
    let p = PathBuf::from(&path);
    if !p.is_file() {
        return Err("文件不存在".into());
    }
    let kind = ArchiveKind::from_path(&p).ok_or_else(|| "不是支持的压缩格式".to_string())?;
    ctl.cancel.store(false, Ordering::SeqCst);
    let start = Instant::now();
    let total = scan_archive(&p, kind, EncMode::Auto, usize::MAX)?.count.max(1);
    let mut tick = Tick::new(&app, "test", total);
    let mut entries = 0u64;
    let mut bytes = 0u64;
    let mut buf = vec![0u8; 64 * 1024];

    let mut read_all = |r: &mut dyn Read, entries: &mut u64, bytes: &mut u64| -> Result<(), String> {
        loop {
            let n = r.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            *bytes += n as u64;
        }
        *entries += 1;
        Ok(())
    };

    let result: Result<(), String> = (|| {
        match kind {
            ArchiveKind::Zip => {
                let file = fs::File::open(&p).map_err(|e| format!("无法打开：{e}"))?;
                let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("读取失败：{e}"))?;
                for i in 0..zip.len() {
                    if ctl.cancel.load(Ordering::SeqCst) {
                        return Err("已取消".into());
                    }
                    let mut e = zip.by_index(i).map_err(|e| format!("读取失败：{e}"))?;
                    if e.is_dir() {
                        continue;
                    }
                    let name = String::from_utf8_lossy(e.name_raw()).into_owned();
                    read_all(&mut e, &mut entries, &mut bytes)?;
                    tick.tick(&name);
                }
            }
            ArchiveKind::Tar | ArchiveKind::TarGz => {
                let file = fs::File::open(&p).map_err(|e| format!("无法打开：{e}"))?;
                let reader: Box<dyn Read> = if kind == ArchiveKind::TarGz {
                    Box::new(flate2::read::GzDecoder::new(file))
                } else {
                    Box::new(file)
                };
                let mut archive = tar::Archive::new(reader);
                for e in archive.entries().map_err(|e| format!("读取失败：{e}"))? {
                    if ctl.cancel.load(Ordering::SeqCst) {
                        return Err("已取消".into());
                    }
                    let mut e = e.map_err(|e| format!("读取失败：{e}"))?;
                    if e.header().entry_type().is_dir() {
                        continue;
                    }
                    let name = e
                        .path()
                        .map_err(|e| format!("读取失败：{e}"))?
                        .to_string_lossy()
                        .to_string();
                    read_all(&mut e, &mut entries, &mut bytes)?;
                    tick.tick(&name);
                }
            }
            ArchiveKind::Gz => {
                let file = fs::File::open(&p).map_err(|e| format!("无法打开：{e}"))?;
                let mut dec = flate2::read::GzDecoder::new(file);
                read_all(&mut dec, &mut entries, &mut bytes)?;
                tick.tick("");
            }
        }
        Ok(())
    })();

    let elapsed_ms = start.elapsed().as_millis() as u64;
    Ok(match result {
        Ok(()) => TestReport { entries, bytes, ok: true, error: None, elapsed_ms },
        Err(e) => {
            if e == "已取消" {
                return Err(e);
            }
            TestReport { entries, bytes, ok: false, error: Some(e), elapsed_ms }
        }
    })
}

/* ================= 条目预览（文本 / 图片） ================= */

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Peek {
    name: String,
    size: u64,
    shown: u64,
    truncated: bool,
    kind: String,
    text: String,
    data_url: String,
}

fn looks_binary(buf: &[u8]) -> bool {
    let head = &buf[..buf.len().min(4096)];
    if head.is_empty() {
        return false;
    }
    let nul = head.iter().filter(|b| **b == 0).count();
    nul * 100 / head.len() > 2
}

fn b64(bytes: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((bytes.len() + 2) / 3 * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

fn image_mime(name: &str) -> Option<&'static str> {
    match ext_of(name).as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "bmp" => Some("image/bmp"),
        "webp" => Some("image/webp"),
        "ico" => Some("image/x-icon"),
        _ => None,
    }
}

#[tauri::command]
fn peek_entry(path: String, index: usize, encoding: Option<String>) -> Result<Peek, String> {
    let p = PathBuf::from(&path);
    if !p.is_file() {
        return Err("文件不存在".into());
    }
    let kind = ArchiveKind::from_path(&p).ok_or_else(|| "不是支持的压缩格式".to_string())?;
    let mode = EncMode::from_arg(encoding);
    let scan = scan_archive(&p, kind, mode, usize::MAX)?;
    let meta = scan
        .entries
        .iter()
        .find(|e| e.index == index)
        .ok_or_else(|| "条目不存在".to_string())?;
    if meta.is_dir {
        return Err("这是文件夹".into());
    }
    let is_image = image_mime(&meta.name).is_some();
    let cap: u64 = if is_image { 4 * 1024 * 1024 } else { 64 * 1024 };
    let mut buf = Vec::new();
    let mut size = meta.size;

    match kind {
        ArchiveKind::Zip => {
            let file = fs::File::open(&p).map_err(|e| format!("无法打开：{e}"))?;
            let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("读取失败：{e}"))?;
            let zf = zip.by_index(index).map_err(|e| format!("读取失败：{e}"))?;
            size = zf.size();
            zf.take(cap).read_to_end(&mut buf).map_err(|e| format!("读取失败：{e}"))?;
        }
        ArchiveKind::Tar | ArchiveKind::TarGz => {
            let file = fs::File::open(&p).map_err(|e| format!("无法打开：{e}"))?;
            let reader: Box<dyn Read> = if kind == ArchiveKind::TarGz {
                Box::new(flate2::read::GzDecoder::new(file))
            } else {
                Box::new(file)
            };
            let mut archive = tar::Archive::new(reader);
            let mut idx = 0usize;
            let mut found = false;
            for e in archive.entries().map_err(|e| format!("读取失败：{e}"))? {
                let mut e = e.map_err(|e| format!("读取失败：{e}"))?;
                if idx == index {
                    size = e.size();
                    (&mut e).take(cap).read_to_end(&mut buf).map_err(|e| format!("读取失败：{e}"))?;
                    found = true;
                    break;
                }
                idx += 1;
            }
            if !found {
                return Err("条目不存在".into());
            }
        }
        ArchiveKind::Gz => {
            let file = fs::File::open(&p).map_err(|e| format!("无法打开：{e}"))?;
            let mut dec = flate2::read::GzDecoder::new(file);
            let n = (&mut dec).take(cap).read_to_end(&mut buf).map_err(|e| format!("读取失败：{e}"))?;
            size = n as u64;
        }
    }

    let shown = buf.len() as u64;
    let truncated = size > shown;
    let (peek_kind, text, data_url) = if is_image && !truncated && !buf.is_empty() {
        let mime = image_mime(&meta.name).unwrap_or("application/octet-stream");
        ("image".to_string(), String::new(), format!("data:{mime};base64,{}", b64(&buf)))
    } else if is_image || looks_binary(&buf) {
        ("binary".to_string(), String::new(), String::new())
    } else {
        let text = String::from_utf8_lossy(&buf).trim_start_matches('\u{feff}').to_string();
        ("text".to_string(), text, String::new())
    };

    Ok(Peek {
        name: meta.name.clone(),
        size: size.max(shown),
        shown,
        truncated,
        kind: peek_kind,
        text,
        data_url,
    })
}

/* ================= 路径元信息 ================= */

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PathMeta {
    name: String,
    is_dir: bool,
    size: u64,
    files: u64,
}

#[tauri::command]
fn path_meta(path: String) -> Result<PathMeta, String> {
    let p = PathBuf::from(&path);
    if !p.exists() {
        return Err("路径不存在".into());
    }
    let name = p
        .file_name()
        .map(|x| x.to_string_lossy().to_string())
        .unwrap_or_else(|| path.clone());
    if p.is_file() {
        return Ok(PathMeta {
            name,
            is_dir: false,
            size: fs::metadata(&p).map(|m| m.len()).unwrap_or(0),
            files: 1,
        });
    }
    let mut size = 0u64;
    let mut files = 0u64;
    for entry in WalkDir::new(&p).follow_links(false) {
        let Ok(entry) = entry else { continue };
        if entry.file_type().is_file() {
            files += 1;
            size += entry.metadata().map(|m| m.len()).unwrap_or(0);
        }
    }
    Ok(PathMeta { name, is_dir: true, size, files })
}

#[tauri::command]
fn open_path(path: String) -> Result<(), String> {
    if Path::new(&path).exists() {
        std::process::Command::new("explorer").arg(&path).spawn().map_err(|e| e.to_string())?;
        Ok(())
    } else {
        Err("未找到".into())
    }
}

#[tauri::command]
fn reveal_path(path: String) -> Result<(), String> {
    let p = PathBuf::from(&path);
    if !p.exists() {
        return Err("未找到".into());
    }
    std::process::Command::new("explorer")
        .arg(format!("/select,{}", p.to_string_lossy()))
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

/* ================= 入口 ================= */

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_window_state::Builder::default().build())
        .manage(ZipCtl::default())
        .invoke_handler(tauri::generate_handler![
            win_minimize,
            win_toggle_maximize,
            win_close,
            prefs_get,
            prefs_set,
            zip_cancel,
            archive_info,
            extract_archive,
            create_archive,
            test_archive,
            peek_entry,
            path_meta,
            open_path,
            reveal_path
        ])
        .run(tauri::generate_context!())
        .expect("error while running Shadowmoon Zip");
}

/* ================= 单元测试 ================= */

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(".test-tmp")
            .join(format!("{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn safe_join_blocks_traversal() {
        let root = tmp("safe");
        let root = root.canonicalize().unwrap();
        assert!(safe_join(&root, "a/b.txt").is_ok());
        assert!(safe_join(&root, "../evil.txt").is_err());
        assert!(safe_join(&root, "a/../../evil.txt").is_err());
        assert!(safe_join(&root, "C:/Windows/x.dll").is_err());
        assert!(safe_join(&root, "\\\\server\\share\\x").is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unique_dir_appends_index() {
        let dir = tmp("unique");
        let target = dir.join("out");
        assert_eq!(unique_dir(&target), target);
        fs::create_dir_all(&target).unwrap();
        assert!(unique_dir(&target).to_string_lossy().ends_with("out (2)"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn decodes_gbk_names() {
        // 「中文/测试.txt」的 GBK 字节
        let gbk: Vec<u8> = vec![0xD6, 0xD0, 0xCE, 0xC4, b'/', 0xB2, 0xE2, 0xCA, 0xD4, b'.', b't', b'x', b't'];
        assert!(std::str::from_utf8(&gbk).is_err(), "用例本身应是非法 UTF-8");
        let (name, legacy) = decode_name(&gbk, EncMode::Auto);
        assert!(legacy);
        assert_eq!(name, "中文/测试.txt");
        let (_, legacy2) = decode_name(&gbk, EncMode::Utf8);
        assert!(!legacy2, "强制 UTF-8 时不做修复");
        let (ascii, legacy3) = decode_name(b"plain.txt", EncMode::Auto);
        assert_eq!(ascii, "plain.txt");
        assert!(!legacy3);
    }

    #[test]
    fn flags_dangerous_entries() {
        assert!(risk_of("run.exe", false).contains(&"exe".to_string()));
        assert!(risk_of("setup.bat", false).contains(&"script".to_string()));
        let spoof = risk_of("photo.jpg.exe", false);
        assert!(spoof.contains(&"spoof".to_string()), "spoof = {spoof:?}");
        assert!(risk_of("readme.txt", false).is_empty());
        assert!(unsafe_name("../etc/passwd"));
        assert!(!unsafe_name("a/b.txt"));
    }

    #[test]
    fn detects_wrapper_dir() {
        let mk = |name: &str, is_dir: bool| Entry {
            index: 0,
            name: name.to_string(),
            raw: String::new(),
            size: 1,
            is_dir,
            legacy: false,
            risk: Vec::new(),
        };
        let wrapped = vec![mk("pkg/", true), mk("pkg/a.txt", false), mk("pkg/sub/b.txt", false)];
        assert_eq!(wrapper_of(&wrapped).as_deref(), Some("pkg"));
        let flat = vec![mk("a.txt", false), mk("pkg/b.txt", false)];
        assert!(wrapper_of(&flat).is_none());
        let two = vec![mk("a/x.txt", false), mk("b/y.txt", false)];
        assert!(wrapper_of(&two).is_none());
    }

    #[test]
    fn zip_roundtrip_smart_extract() {
        let dir = tmp("roundtrip");
        let src = dir.join("outer");
        fs::create_dir_all(src.join("inner")).unwrap();
        fs::write(src.join("a.txt"), b"hello").unwrap();
        fs::write(src.join("inner").join("b.txt"), b"world!").unwrap();

        let mut plan = Vec::new();
        for entry in WalkDir::new(&src) {
            let entry = entry.unwrap();
            let rel = entry.path().strip_prefix(&src).unwrap();
            if rel.as_os_str().is_empty() {
                continue;
            }
            let name = format!("outer/{}", rel.to_string_lossy().replace('\\', "/"));
            plan.push(Item { path: entry.path().to_path_buf(), name, is_dir: entry.file_type().is_dir() });
        }
        let zip_path = dir.join("out.zip");
        let cancel = AtomicBool::new(false);
        let mut tick = Tick::quiet("create", plan.len() as u64);
        write_zip(&plan, &zip_path, 6, &mut tick, &cancel).unwrap();

        let scan = scan_archive(&zip_path, ArchiveKind::Zip, EncMode::Auto, usize::MAX).unwrap();
        assert_eq!(wrapper_of(&scan.entries).as_deref(), Some("outer"));

        // 智能解压：剥掉 outer/ 后直接落在目标根
        let out = dir.join("flat");
        fs::create_dir_all(&out).unwrap();
        let out = out.canonicalize().unwrap();
        let mut ctx = Ctx {
            root: &out,
            skip: false,
            only: None,
            flatten: Some("outer"),
            cancel: &cancel,
            tick: Tick::quiet("extract", 2),
            files: 0,
            bytes: 0,
            skipped: 0,
            fixed: 0,
        };
        extract_zip(&zip_path, &scan, &mut ctx).unwrap();
        assert!(out.join("a.txt").exists(), "应摊平到根");
        assert!(out.join("inner/b.txt").exists());
        assert!(!out.join("outer").exists());

        // 按索引只解一个
        let out2 = dir.join("pick");
        fs::create_dir_all(&out2).unwrap();
        let out2 = out2.canonicalize().unwrap();
        let only: HashSet<usize> = scan
            .entries
            .iter()
            .filter(|e| e.name.ends_with("a.txt"))
            .map(|e| e.index)
            .collect();
        let mut ctx2 = Ctx {
            root: &out2,
            skip: false,
            only: Some(&only),
            flatten: None,
            cancel: &cancel,
            tick: Tick::quiet("extract", 1),
            files: 0,
            bytes: 0,
            skipped: 0,
            fixed: 0,
        };
        extract_zip(&zip_path, &scan, &mut ctx2).unwrap();
        assert_eq!(ctx2.files, 1);
        assert!(out2.join("outer/a.txt").exists());
        assert!(!out2.join("outer/inner/b.txt").exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
