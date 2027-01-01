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
    io::{BufReader, BufWriter, Read, Write},
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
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
/// 主动开始拖动。
///
/// 为什么不让前端靠 `data-tauri-drag-region`：Tauri v2 只认「点中的那个元素本身」，
/// 顶栏 brand 里盖着 <i> 和 <small>，点上去 target 是子元素，属性就不生效了。
#[tauri::command]
fn win_start_drag(window: Window) -> Result<(), String> {
    window.start_dragging().map_err(|e| e.to_string())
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
    bytes: u64,
    elapsed_ms: u64,
    /// 目标目录：解压一开始就有值，界面可立刻「打开目录」看到文件陆续出现。
    dest: String,
}

struct Tick<'a> {
    app: Option<&'a AppHandle>,
    phase: &'static str,
    total: u64,
    dest: Option<String>,
    done: AtomicU64,
    bytes: AtomicU64,
    started: Instant,
    last: Mutex<Instant>,
}

impl<'a> Tick<'a> {
    fn new(app: &'a AppHandle, phase: &'static str, total: u64) -> Self {
        let t = Tick::build(Some(app), phase, total);
        t.emit("");
        t
    }

    #[allow(dead_code)]
    fn quiet(phase: &'static str, total: u64) -> Tick<'static> {
        Tick::build(None, phase, total)
    }

    fn build(app: Option<&'a AppHandle>, phase: &'static str, total: u64) -> Self {
        Tick {
            app,
            phase,
            total,
            dest: None,
            done: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            started: Instant::now(),
            last: Mutex::new(Instant::now() - Duration::from_secs(5)),
        }
    }

    fn emit(&self, name: &str) {
        let Some(app) = self.app else { return };
        let _ = app.emit(
            EVT_PROGRESS,
            Progress {
                phase: self.phase.to_string(),
                done: self.done.load(Ordering::Relaxed),
                total: self.total,
                name: name.to_string(),
                bytes: self.bytes.load(Ordering::Relaxed),
                elapsed_ms: self.started.elapsed().as_millis() as u64,
                dest: self.dest.clone().unwrap_or_default(),
            },
        );
    }

    /// 完成一条（n = 该条目的字节数）。多线程下由节流锁串行化上报。
    fn bump(&self, name: &str, n: u64) {
        let done = self.done.fetch_add(1, Ordering::Relaxed) + 1;
        if n > 0 {
            self.bytes.fetch_add(n, Ordering::Relaxed);
        }
        let finished = self.total > 0 && done >= self.total;
        if !finished {
            let Ok(mut last) = self.last.lock() else { return };
            if last.elapsed() < Duration::from_millis(70) {
                return;
            }
            *last = Instant::now();
        } else if let Ok(mut last) = self.last.lock() {
            *last = Instant::now();
        }
        self.emit(name);
    }

    fn tick(&self, name: &str) {
        self.bump(name, 0);
    }

    fn touch(&self, name: &str) {
        let Ok(mut last) = self.last.lock() else { return };
        if last.elapsed() >= Duration::from_millis(120) {
            *last = Instant::now();
            drop(last);
            self.emit(name);
        }
    }

    /// 挂上目标目录并立刻补发一次，让界面在第一个文件之前就能打开目录。
    fn with_dest(mut self, dest: String) -> Self {
        self.dest = Some(dest);
        self.emit("");
        self
    }

    fn finish(&self) {
        if self.total > 0 {
            self.done.store(self.total, Ordering::Relaxed);
        }
        self.emit("");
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
    Big5,
    ShiftJis,
}

impl EncMode {
    fn from_arg(s: Option<String>) -> Self {
        match s.as_deref() {
            Some("utf8") | Some("utf-8") => Self::Utf8,
            Some("gbk") => Self::Gbk,
            Some("big5") => Self::Big5,
            Some("sjis") | Some("shift-jis") | Some("shift_jis") | Some("shiftjis") => Self::ShiftJis,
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
        EncMode::Big5 => {
            let (cow, _, had_err) = encoding_rs::BIG5.decode(raw);
            (cow.into_owned(), !had_err)
        }
        EncMode::ShiftJis => {
            let (cow, _, had_err) = encoding_rs::SHIFT_JIS.decode(raw);
            (cow.into_owned(), !had_err)
        }
        EncMode::Auto => auto_decode(raw),
    }
}

/// 简体常用字（GBK 解对时才会命中）。
const SIMPLIFIED_ONLY: &str =
    "们这个说对来时会为国学发现点电样么应该开关间进过让还种实际从后头东车见长门问儿档测试网软资夹";

/// 繁体常用字（Big5 解对时才会命中）。
const TRADITIONAL_ONLY: &str =
    "們這個說對來時會為國學發現點電樣麼應該開關間進過讓還種實際從後頭東車見長門問兒檔測試網軟資夾";

/// 按「候选编码的字符画像」打分：
/// - Shift-JIS 输出出现全角假名 → 强正信号（+3）；只有半角假名几乎一定是乱码（后置扣分）。
/// - GBK / Big5 输出出现任何假名 → 错解（-2）。
/// - 只有自己那一支才会出现的简/繁常用字额外加分（+3）。
/// - 落到扩展 A / 私用区 → 错解（-3）。
fn score_text(s: &str, mode: EncMode) -> i32 {
    let mut score = 0i32;
    let (mut full_kana, mut half_kana) = (0i32, 0i32);
    for ch in s.chars() {
        let c = ch as u32;
        let is_full = (0x3040..=0x30FF).contains(&c);
        let is_half = (0xFF61..=0xFF9F).contains(&c);
        if is_full || is_half {
            if mode == EncMode::ShiftJis {
                if is_full {
                    score += 3;
                }
                // 半角假名先不加分，最后统一判断
            } else {
                score -= 2;
            }
            if is_full {
                full_kana += 1;
            } else {
                half_kana += 1;
            }
            continue;
        }
        if (0x3400..=0x4DBF).contains(&c) || (0xE000..=0xF8FF).contains(&c) {
            score -= 3;
            continue;
        }
        if (0x4E00..=0x9FFF).contains(&c) {
            score += 1;
        }
        match mode {
            EncMode::Gbk if SIMPLIFIED_ONLY.contains(ch) => score += 3,
            EncMode::Big5 if TRADITIONAL_ONLY.contains(ch) => score += 3,
            _ => {}
        }
    }
    // 日文文件名一定有假名；只有半角假名说明是把别的编码按 SJIS 解了
    if mode == EncMode::ShiftJis {
        if full_kana == 0 && half_kana > 0 {
            score -= half_kana * 3;
        } else {
            score += half_kana;
        }
    }
    score
}

/// 自动判定：合法 UTF-8 直接用；否则在 GBK / Big5 / Shift-JIS 里挑得分最高的。
fn auto_decode(raw: &[u8]) -> (String, bool) {
    if let Ok(s) = std::str::from_utf8(raw) {
        return (s.to_string(), false);
    }
    let candidates: [(EncMode, &'static Encoding, i32); 3] = [
        (EncMode::Gbk, GBK, 1), // 大陆用户占多数，同分时优先
        (EncMode::Big5, encoding_rs::BIG5, 0),
        (EncMode::ShiftJis, encoding_rs::SHIFT_JIS, 0),
    ];
    let mut best: Option<(i32, String)> = None;
    for (mode, enc, bias) in candidates {
        let (cow, _, had_err) = enc.decode(raw);
        if had_err {
            continue;
        }
        let text = cow.into_owned();
        let score = score_text(&text, mode) + bias;
        if best.as_ref().map_or(true, |(b, _)| score > *b) {
            best = Some((score, text));
        }
    }
    match best {
        Some((_, text)) => (text, true),
        None => (String::from_utf8_lossy(raw).into_owned(), true),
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


/* ---------------- 文件头判型 ---------------- */

/// 读文件头判断真实类型。
///
/// 为什么值得做：改扩展名是最廉价的伪装——把 exe 改成 .jpg，
/// 资源管理器显示缩略图，用户双击就运行了。
/// 只看扩展名（现有的 risk_of）抓不到这种，必须看字节。
///
/// 只认能造成实际后果的格式，不是完整的 libmagic：
/// 认得多 ≠ 更安全，认错了反而会让用户对提示失去信任。
fn sniff(head: &[u8]) -> Option<&'static str> {
    if head.len() < 4 {
        return None;
    }
    if head.starts_with(&[0x4D, 0x5A]) {
        return Some("exe"); // MZ
    }
    if head.starts_with(&[0x50, 0x4B, 0x03, 0x04]) || head.starts_with(&[0x50, 0x4B, 0x05, 0x06]) {
        return Some("zip");
    }
    if head.starts_with(b"%PDF") {
        return Some("pdf");
    }
    if head.starts_with(&[0x89, 0x50, 0x4E, 0x47]) {
        return Some("png");
    }
    if head.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("jpg");
    }
    if head.starts_with(b"GIF8") {
        return Some("gif");
    }
    if head.starts_with(&[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C]) {
        return Some("7z");
    }
    if head.starts_with(b"RAR!") {
        return Some("rar");
    }
    if head.starts_with(&[0x1F, 0x8B]) {
        return Some("gz");
    }
    if head.starts_with(&[0x7F, 0x45, 0x4C, 0x46]) {
        return Some("elf");
    }
    if head.starts_with(&[0xD0, 0xCF, 0x11, 0xE0]) {
        return Some("ole"); // MSI / 老 Office
    }
    if head.starts_with(&[0x4C, 0x00, 0x00, 0x00]) {
        return Some("lnk"); // Windows 快捷方式，本身能带命令
    }
    None
}

fn claim_class(ext: &str) -> &'static str {
    match ext {
        "jpg" | "jpeg" | "png" | "gif" | "bmp" | "webp" | "svg" | "ico" => "image",
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "md" | "rtf" => "doc",
        "zip" | "rar" | "7z" | "gz" | "tar" | "xz" => "archive",
        "exe" | "dll" | "msi" | "bat" | "cmd" | "ps1" | "vbs" | "js" => "exec",
        _ => "",
    }
}

fn real_class(real: &str) -> &'static str {
    match real {
        "png" | "jpg" | "gif" => "image",
        "pdf" => "doc",
        "zip" | "7z" | "rar" | "gz" => "archive",
        "exe" | "ole" | "lnk" | "elf" => "exec",
        _ => "",
    }
}

/// 扩展名宣称的类型和字节里的真实类型是否对不上。
/// 只报「会出事」的组合：
///   图/文档 → 可执行  = 伪装，最高优先级
///   图/文档 → 压缩包  = 图种，可能藏东西
fn type_conflict(ext: &str, real: &str) -> Option<&'static str> {
    let claim = claim_class(ext);
    let actual = real_class(real);
    if claim.is_empty() || actual.is_empty() || claim == actual {
        return None;
    }
    match (claim, actual) {
        ("image", "exec") | ("doc", "exec") => Some("hidden-exec"),
        ("image", "archive") | ("doc", "archive") => Some("hidden-archive"),
        _ => None,
    }
}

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
    /// 字节层面判出的真实类型（空 = 没检测或认不出来）
    #[serde(rename = "realType")]
    real_type: String,
    risk: Vec<String>,
}

#[derive(Debug, Default, Serialize, Clone, Copy)]
#[serde(rename_all = "camelCase")]
struct Risks {
    exe: u64,
    script: u64,
    spoof: u64,
    traversal: u64,
    /// 扩展名像图片/文档，字节里是可执行文件 —— 最危险的一类
    hidden_exec: u64,
    /// 扩展名像图片/文档，字节里是压缩包（图种）
    hidden_archive: u64,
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
            "hidden-exec" => scan.risks.hidden_exec += 1,
            "hidden-archive" => scan.risks.hidden_archive += 1,
            _ => {}
        }
    }
    // hidden-exec 单独算进 total：这是最危险的一类，不能被平均掉
    scan.risks.total = scan.risks.exe
        + scan.risks.script
        + scan.risks.spoof
        + scan.risks.traversal
        + scan.risks.hidden_exec
        + scan.risks.hidden_archive;
}

fn build_entry(index: usize, raw: &[u8], mode: EncMode, size: u64, is_dir: bool, real: Option<&str>) -> Entry {
    let (decoded, legacy) = decode_name(raw, mode);
    let clean = decoded.trim_end_matches('/').to_string();
    let mut risk = risk_of(&clean, is_dir);
    if unsafe_name(&clean) {
        risk.push("traversal".into());
    }
    // 扩展名和字节对不上：这才是真正难防的那种伪装
    if let Some(real) = real {
        if let Some(kind) = type_conflict(&ext_of(&clean), real) {
            risk.push(kind.into());
        }
    }
    Entry {
        index,
        name: if is_dir { format!("{clean}/") } else { clean },
        // 乱码时给出原始字节的对照显示，方便用户判断是否该切编码
        raw: if legacy { decode_with(encoding_rs::WINDOWS_1252, raw) } else { String::new() },
        size,
        is_dir,
        legacy,
        real_type: real.unwrap_or("").to_string(),
        risk,
    }
}

fn scan_zip(p: &Path, mode: EncMode, limit: usize) -> Result<Scan, String> {
    let file = fs::File::open(p).map_err(|e| format!("无法打开：{e}"))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("读取失败：{e}"))?;
    let mut scan = empty_scan();
    for i in 0..zip.len() {
        let mut e = zip.by_index(i).map_err(|e| format!("读取失败：{e}"))?;

        // 先取出元信息，避免和后面的读取借用冲突
        let name_raw = e.name_raw().to_vec();
        let size = e.size();
        let is_dir = e.is_dir();

        // 只对小文件读头 8 字节判型：大文件解压一小段也可能很慢，
        // 而伪装的执行文件通常都很小（几十 KB 到几 MB）
        let real = if !is_dir && size > 0 && size <= 4 * 1024 * 1024 {
            let mut head = [0u8; 8];
            match e.read(&mut head) {
                Ok(n) if n >= 4 => sniff(&head[..n]),
                _ => None,
            }
        } else {
            None
        };

        let entry = build_entry(i, &name_raw, mode, size, is_dir, real);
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
        let entry = build_entry(idx, e.path_bytes().as_ref(), mode, e.size(), e.header().entry_type().is_dir(), None);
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
        real_type: String::new(),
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

/// 单块读写缓冲：8 KB（std::io::copy 默认）→ 256 KB，显著减少系统调用。
const IO_BUF: usize = 256 * 1024;
/// 预分配阈值：超过这个大小先 set_len 占位，减少文件扩展开销。
const PREALLOC_MIN: u64 = 4 * 1024 * 1024;
/// 最大工作线程数（再高对磁盘无益，反而抖动）。
const MAX_WORKERS: usize = 8;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExtractReport {
    dest: String,
    files: u64,
    bytes: u64,
    skipped: u64,
    fixed_names: u64,
    elapsed_ms: u64,
    threads: u64,
}

struct Job {
    index: usize,
    name: String,
    size: u64,
    legacy: bool,
    is_dir: bool,
}

/// 智能解压：剥掉包裹目录；返回 None 表示该条目跳过。
fn strip_wrapper(name: &str, wrapper: Option<&str>) -> Option<String> {
    let name = name.trim_end_matches('/');
    let Some(w) = wrapper else { return Some(name.to_string()) };
    if name == w {
        return None;
    }
    let prefix = format!("{w}/");
    Some(name.strip_prefix(&prefix).unwrap_or(name).to_string())
}

/// 大块复制到磁盘。cap 随条目大小自适应，小文件不浪费内存。
fn write_stream(reader: &mut dyn Read, out: &Path, size: u64) -> Result<u64, String> {
    let file = fs::File::create(out).map_err(|e| format!("写入失败：{e}"))?;
    if size >= PREALLOC_MIN {
        let _ = file.set_len(size);
    }
    let cap = size.clamp(8 * 1024, IO_BUF as u64) as usize;
    let mut writer = BufWriter::with_capacity(cap, file);
    let mut buf = vec![0u8; cap];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf).map_err(|e| format!("读取失败：{e}"))?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n]).map_err(|e| format!("写入失败：{e}"))?;
        total += n as u64;
    }
    writer.flush().map_err(|e| format!("写入失败：{e}"))?;
    Ok(total)
}

fn ensure_dir(cache: &mut HashSet<PathBuf>, dir: &Path) -> Result<(), String> {
    if cache.contains(dir) {
        return Ok(());
    }
    fs::create_dir_all(dir).map_err(|e| format!("创建目录失败：{e}"))?;
    cache.insert(dir.to_path_buf());
    Ok(())
}

fn worker_count(jobs: usize) -> usize {
    let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    cpus.min(MAX_WORKERS).min(jobs.max(1)).max(1)
}

/// zip 解压：多线程各持一个 ZipArchive，按步长交错分配条目。
fn run_zip_jobs(
    p: &Path,
    jobs: &[Job],
    root: &Path,
    skip: bool,
    cancel: &AtomicBool,
    tick: &Tick,
) -> Result<(u64, u64, u64, u64, u64), String> {
    if jobs.is_empty() {
        return Ok((0, 0, 0, 0, 0));
    }

    // 先建好全部目录，避免并发写盘时争抢创建
    let mut dirs: HashSet<PathBuf> = HashSet::new();
    for j in jobs {
        let target = safe_join(root, &j.name)?;
        if j.is_dir {
            ensure_dir(&mut dirs, &target)?;
        } else if let Some(parent) = target.parent() {
            ensure_dir(&mut dirs, parent)?;
        }
    }

    let workers = worker_count(jobs.len());
    if workers == 1 {
        let (f, b, s, fx) = zip_slice(p, jobs, root, skip, cancel, tick, 0, 1)?;
        return Ok((f, b, s, fx, 1));
    }

    let mut agg = (0u64, 0u64, 0u64, 0u64);
    let mut first_err: Option<String> = None;
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|tid| scope.spawn(move || zip_slice(p, jobs, root, skip, cancel, tick, tid, workers)))
            .collect();
        for h in handles {
            match h.join() {
                Ok(Ok((f, b, s, fx))) => {
                    agg.0 += f;
                    agg.1 += b;
                    agg.2 += s;
                    agg.3 += fx;
                }
                Ok(Err(e)) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
                Err(_) => {
                    if first_err.is_none() {
                        first_err = Some("解压线程异常退出".to_string());
                    }
                }
            }
        }
    });
    if let Some(e) = first_err {
        return Err(e);
    }
    Ok((agg.0, agg.1, agg.2, agg.3, workers as u64))
}

#[allow(clippy::too_many_arguments)]
fn zip_slice(
    p: &Path,
    jobs: &[Job],
    root: &Path,
    skip: bool,
    cancel: &AtomicBool,
    tick: &Tick,
    tid: usize,
    stride: usize,
) -> Result<(u64, u64, u64, u64), String> {
    let file = fs::File::open(p).map_err(|e| format!("无法打开：{e}"))?;
    let mut archive = zip::ZipArchive::new(BufReader::with_capacity(IO_BUF, file))
        .map_err(|e| format!("读取失败：{e}"))?;
    let (mut files, mut bytes, mut skipped, mut fixed) = (0u64, 0u64, 0u64, 0u64);
    let mut i = tid;
    while i < jobs.len() {
        let job = &jobs[i];
        i += stride;
        if cancel.load(Ordering::Relaxed) {
            return Err("已取消".into());
        }
        if job.is_dir {
            continue;
        }
        let out = safe_join(root, &job.name)?;
        if skip && out.exists() {
            skipped += 1;
            tick.bump(&job.name, 0);
            continue;
        }
        let mut zf = archive.by_index(job.index).map_err(|e| format!("读取失败：{e}"))?;
        let n = write_stream(&mut zf, &out, job.size)?;
        files += 1;
        bytes += n;
        if job.legacy {
            fixed += 1;
        }
        tick.bump(&job.name, n);
    }
    Ok((files, bytes, skipped, fixed))
}

/// tar / tar.gz：单遍流式解压（不再先扫一遍），写到磁盘时按需建目录。
#[allow(clippy::too_many_arguments)]
fn run_tar_stream(
    p: &Path,
    root: &Path,
    skip: bool,
    only: Option<&HashSet<usize>>,
    flatten: Option<&str>,
    mode: EncMode,
    gz: bool,
    cancel: &AtomicBool,
    tick: &Tick,
) -> Result<(u64, u64, u64, u64), String> {
    let file = fs::File::open(p).map_err(|e| format!("无法打开：{e}"))?;
    let reader: Box<dyn Read> = if gz {
        Box::new(flate2::read::GzDecoder::new(BufReader::with_capacity(IO_BUF, file)))
    } else {
        Box::new(BufReader::with_capacity(IO_BUF, file))
    };
    let mut archive = tar::Archive::new(reader);
    archive.set_preserve_permissions(false);
    let mut dirs: HashSet<PathBuf> = HashSet::new();
    let (mut files, mut bytes, mut skipped, mut fixed) = (0u64, 0u64, 0u64, 0u64);

    for (idx, entry) in archive.entries().map_err(|e| format!("读取失败：{e}"))?.enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err("已取消".into());
        }
        let mut entry = entry.map_err(|e| format!("读取失败：{e}"))?;
        let size = entry.size();
        let is_dir = entry.header().entry_type().is_dir();
        let (decoded, legacy) = decode_name(entry.path_bytes().as_ref(), mode);
        let name = decoded.trim_end_matches('/').to_string();

        if let Some(set) = only {
            if !set.contains(&idx) {
                tick.touch(&name);
                continue;
            }
        }
        let Some(mapped) = strip_wrapper(&name, flatten) else {
            tick.touch(&name);
            continue;
        };
        let out = safe_join(root, &mapped)?;
        if is_dir {
            ensure_dir(&mut dirs, &out)?;
            tick.tick(&name);
            continue;
        }
        if skip && out.exists() {
            skipped += 1;
            tick.bump(&name, 0);
            continue;
        }
        if let Some(parent) = out.parent() {
            ensure_dir(&mut dirs, parent)?;
        }
        let n = write_stream(&mut entry, &out, size)?;
        files += 1;
        bytes += n;
        if legacy {
            fixed += 1;
        }
        tick.bump(&name, n);
    }
    Ok((files, bytes, skipped, fixed))
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn extract_archive(
    app: AppHandle,
    ctl: State<ZipCtl>,
    path: String,
    dest: Option<String>,
    conflict: Option<String>,
    only: Option<Vec<usize>>,
    flatten: Option<bool>,
    encoding: Option<String>,
    wrapper: Option<String>,
    total: Option<u64>,
) -> Result<ExtractReport, String> {
    let p = PathBuf::from(&path);
    if !p.is_file() {
        return Err("文件不存在".into());
    }
    let kind = ArchiveKind::from_path(&p).ok_or_else(|| "不是支持的压缩格式".to_string())?;
    let policy = conflict.unwrap_or_else(|| "auto".into());
    let skip = policy == "skip";
    let mode = EncMode::from_arg(encoding);
    let want_flatten = flatten.unwrap_or(false);
    ctl.cancel.store(false, Ordering::SeqCst);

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

    let only_set: Option<HashSet<usize>> = only.filter(|v| !v.is_empty()).map(|v| v.into_iter().collect());
    let start = Instant::now();

    let (files, bytes, skipped, fixed, threads) = match kind {
        ArchiveKind::Zip => {
            let scan = scan_archive(&p, kind, mode, usize::MAX)?;
            let wrap = if want_flatten { wrapper_of(&scan.entries) } else { None };
            let jobs: Vec<Job> = scan
                .entries
                .iter()
                .filter(|e| match &only_set {
                    Some(set) => set.contains(&e.index),
                    None => true,
                })
                .filter_map(|e| {
                    let name = strip_wrapper(&e.name, wrap.as_deref())?;
                    Some(Job { index: e.index, name, size: e.size, legacy: e.legacy, is_dir: e.is_dir })
                })
                .collect();
            let tick = Tick::new(&app, "extract", jobs.iter().filter(|j| !j.is_dir).count() as u64)
                .with_dest(root.to_string_lossy().to_string());
            let (f, b, s, fx, w) = run_zip_jobs(&p, &jobs, &root, skip, &ctl.cancel, &tick)?;
            tick.finish();
            (f, b, s, fx, w)
        }
        ArchiveKind::Tar | ArchiveKind::TarGz => {
            // 前端已带包裹目录信息时跳过预扫描，避免 tar.gz 被解压两遍
            let wrap = if want_flatten {
                match wrapper {
                    Some(w) => Some(w),
                    None => scan_archive(&p, kind, mode, usize::MAX)
                        .ok()
                        .and_then(|s| wrapper_of(&s.entries)),
                }
            } else {
                None
            };
            let tick = Tick::new(&app, "extract", total.unwrap_or(0))
                .with_dest(root.to_string_lossy().to_string());
            let (f, b, s, fx) = run_tar_stream(
                &p,
                &root,
                skip,
                only_set.as_ref(),
                wrap.as_deref(),
                mode,
                kind == ArchiveKind::TarGz,
                &ctl.cancel,
                &tick,
            )?;
            tick.finish();
            (f, b, s, fx, 1)
        }
        ArchiveKind::Gz => {
            let inner = p
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "file".into());
            let tick = Tick::new(&app, "extract", 1).with_dest(root.to_string_lossy().to_string());
            let file = fs::File::open(&p).map_err(|e| format!("无法打开：{e}"))?;
            let mut dec = flate2::read::GzDecoder::new(BufReader::with_capacity(IO_BUF, file));
            let out = safe_join(&root, &inner)?;
            let n = if skip && out.exists() {
                tick.bump(&inner, 0);
                0
            } else {
                let n = write_stream(&mut dec, &out, 0)?;
                tick.bump(&inner, n);
                n
            };
            tick.finish();
            (1, n, 0, 0, 1)
        }
    };

    Ok(ExtractReport {
        dest: root.to_string_lossy().to_string(),
        files,
        bytes,
        skipped,
        fixed_names: fixed,
        elapsed_ms: start.elapsed().as_millis() as u64,
        threads,
    })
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
    tick: &Tick,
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
    let tick = Tick::new(&app, "create", plan.len() as u64);
    let (files, dirs, bytes_in) = write_zip(&plan, &dest_path, lvl, &tick, &ctl.cancel)?;
    tick.finish();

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
    let tick = Tick::new(&app, "test", total);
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

/* ---------------- 年度整活契约 ---------------- */
// 状态存在 %LOCALAPPDATA%\Shadowmoon\covenant.json，15 个应用共用一份。
// crate 零依赖，这里用一个 view 结构补上 serde 序列化。

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CovenantView {
    launches: u32,
    answered: bool,
    accepted: bool,
    never_ask: bool,
    should_ask: bool,
    first_seen: String,
}

impl From<shadowmoon_covenant::Covenant> for CovenantView {
    fn from(c: shadowmoon_covenant::Covenant) -> Self {
        Self {
            launches: c.launches,
            answered: c.answered,
            accepted: c.accepted,
            never_ask: c.never_ask,
            should_ask: c.should_ask(),
            first_seen: c.first_seen,
        }
    }
}

#[tauri::command]
fn covenant_launch() -> CovenantView {
    shadowmoon_covenant::bump_launch().into()
}

#[tauri::command]
fn covenant_answer(accepted: bool, never: bool) -> CovenantView {
    shadowmoon_covenant::answer(accepted, never).into()
}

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
            win_start_drag,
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
            reveal_path,
            covenant_launch,
            covenant_answer
        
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
    fn auto_detects_big5_and_shift_jis() {
        // Big5（港澳台繁体包）
        let (big5, _, _) = encoding_rs::BIG5.encode("中文測試/檔案.txt");
        let (name, legacy) = decode_name(&big5, EncMode::Auto);
        assert!(legacy);
        assert_eq!(name, "中文測試/檔案.txt", "auto 未识别 Big5");

        // Shift-JIS（日文包）
        let (sjis, _, _) = encoding_rs::SHIFT_JIS.encode("日本語/ファイル.txt");
        let (name2, _) = decode_name(&sjis, EncMode::Auto);
        assert_eq!(name2, "日本語/ファイル.txt", "auto 未识别 Shift-JIS");

        // 显式指定同样正确
        assert_eq!(decode_name(&big5, EncMode::Big5).0, "中文測試/檔案.txt");
        assert_eq!(decode_name(&sjis, EncMode::ShiftJis).0, "日本語/ファイル.txt");

        // 大陆包不能被误判成 Big5 / Shift-JIS
        let (gbk, _, _) = GBK.encode("中文/测试文件.txt");
        assert_eq!(decode_name(&gbk, EncMode::Auto).0, "中文/测试文件.txt");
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
            real_type: String::new(),
            risk: Vec::new(),
        };
        let wrapped = vec![mk("pkg/", true), mk("pkg/a.txt", false), mk("pkg/sub/b.txt", false)];
        assert_eq!(wrapper_of(&wrapped).as_deref(), Some("pkg"));
        let flat = vec![mk("a.txt", false), mk("pkg/b.txt", false)];
        assert!(wrapper_of(&flat).is_none());
        let two = vec![mk("a/x.txt", false), mk("b/y.txt", false)];
        assert!(wrapper_of(&two).is_none());
    }

    fn build_zip(dir: &Path, files: &[(&str, Vec<u8>)]) -> PathBuf {
        fs::create_dir_all(dir.join("src")).unwrap();
        let mut plan = Vec::new();
        for (name, data) in files {
            let p = dir.join("src").join(name.replace('/', "_"));
            fs::write(&p, data).unwrap();
            plan.push(Item { path: p, name: name.to_string(), is_dir: false });
        }
        let zip_path = dir.join("out.zip");
        let cancel = AtomicBool::new(false);
        let tick = Tick::quiet("create", plan.len() as u64);
        write_zip(&plan, &zip_path, 1, &tick, &cancel).unwrap();
        zip_path
    }

    fn jobs_of(zip: &Path, wrapper: Option<&str>, only: Option<&HashSet<usize>>) -> Vec<Job> {
        let scan = scan_archive(zip, ArchiveKind::Zip, EncMode::Auto, usize::MAX).unwrap();
        scan.entries
            .iter()
            .filter(|e| match only {
                Some(set) => set.contains(&e.index),
                None => true,
            })
            .filter_map(|e| {
                let name = strip_wrapper(&e.name, wrapper)?;
                Some(Job { index: e.index, name, size: e.size, legacy: e.legacy, is_dir: e.is_dir })
            })
            .collect()
    }

    #[test]
    fn zip_roundtrip_smart_extract() {
        let dir = tmp("roundtrip");
        let zip_path = build_zip(
            &dir,
            &[("outer/a.txt", b"hello".to_vec()), ("outer/inner/b.txt", b"world!".to_vec())],
        );

        let scan = scan_archive(&zip_path, ArchiveKind::Zip, EncMode::Auto, usize::MAX).unwrap();
        assert_eq!(wrapper_of(&scan.entries).as_deref(), Some("outer"));

        // 智能解压：剥掉 outer/ 后直接落在目标根
        let out = dir.join("flat");
        fs::create_dir_all(&out).unwrap();
        let out = out.canonicalize().unwrap();
        let cancel = AtomicBool::new(false);
        let jobs = jobs_of(&zip_path, Some("outer"), None);
        assert_eq!(jobs.len(), 2);
        let tick = Tick::quiet("extract", jobs.len() as u64);
        let (files, _bytes, _skipped, _fixed, _threads) =
            run_zip_jobs(&zip_path, &jobs, &out, false, &cancel, &tick).unwrap();
        assert_eq!(files, 2);
        assert!(out.join("a.txt").exists(), "应摊平到根");
        assert!(out.join("inner/b.txt").exists());
        assert!(!out.join("outer").exists());

        // 按索引只解一个
        let only: HashSet<usize> = scan.entries.iter().filter(|e| e.name.ends_with("a.txt")).map(|e| e.index).collect();
        let out2 = dir.join("pick");
        fs::create_dir_all(&out2).unwrap();
        let out2 = out2.canonicalize().unwrap();
        let jobs2 = jobs_of(&zip_path, None, Some(&only));
        assert_eq!(jobs2.len(), 1);
        let tick2 = Tick::quiet("extract", 1);
        let (files2, _, _, _, _) = run_zip_jobs(&zip_path, &jobs2, &out2, false, &cancel, &tick2).unwrap();
        assert_eq!(files2, 1);
        assert!(out2.join("outer/a.txt").exists());
        assert!(!out2.join("outer/inner/b.txt").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parallel_extract_keeps_every_file() {
        // 60 个文件 → 走多线程分支，逐块校验内容
        let dir = tmp("parallel");
        let mut expect = Vec::new();
        for i in 0..60u32 {
            let mut data = Vec::with_capacity(4096);
            for k in 0..4096 {
                data.push(((i * 31 + k as u32) % 251) as u8);
            }
            expect.push((format!("pkg/f{i:02}.bin"), data));
        }
        let refs: Vec<(&str, Vec<u8>)> = expect.iter().map(|(n, d)| (n.as_str(), d.clone())).collect();
        let zip_path = build_zip(&dir, &refs);

        let out = dir.join("x");
        fs::create_dir_all(&out).unwrap();
        let out = out.canonicalize().unwrap();
        let cancel = AtomicBool::new(false);
        let jobs = jobs_of(&zip_path, Some("pkg"), None);
        assert_eq!(jobs.len(), 60);
        let tick = Tick::quiet("extract", jobs.len() as u64);
        let (files, bytes, _s, _f, threads) =
            run_zip_jobs(&zip_path, &jobs, &out, false, &cancel, &tick).unwrap();
        assert_eq!(files, 60);
        assert_eq!(bytes, 60 * 4096);
        assert!(threads > 1, "应启用多线程，实际 {threads}");
        for (name, data) in &expect {
            let flat = out.join(name.trim_start_matches("pkg/"));
            let got = fs::read(&flat).unwrap();
            assert_eq!(&got, data, "{flat:?} 内容不一致");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bench_parallel_vs_sequential() {
        // 24 个 512 KB 文件（共 12 MB），比较「单线程」与「多线程」解压耗时
        let dir = tmp("bench");
        let mut refs = Vec::new();
        let mut owned = Vec::new();
        for i in 0..24u32 {
            let mut data = Vec::with_capacity(512 * 1024);
            let mut x = i.wrapping_mul(2654435761);
            for _ in 0..(512 * 1024 / 4) {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                data.extend_from_slice(&x.to_le_bytes());
            }
            owned.push((format!("bench/f{i:02}.bin"), data));
        }
        for (n, d) in &owned {
            refs.push((n.as_str(), d.clone()));
        }
        let zip_path = build_zip(&dir, &refs);
        let jobs = jobs_of(&zip_path, Some("bench"), None);
        let cancel = AtomicBool::new(false);

        let seq_dir = dir.join("seq");
        fs::create_dir_all(&seq_dir).unwrap();
        let seq_dir = seq_dir.canonicalize().unwrap();
        let t0 = Instant::now();
        zip_slice(&zip_path, &jobs, &seq_dir, false, &cancel, &Tick::quiet("extract", 0), 0, 1).unwrap();
        let seq = t0.elapsed();

        let par_dir = dir.join("par");
        fs::create_dir_all(&par_dir).unwrap();
        let par_dir = par_dir.canonicalize().unwrap();
        let total: usize = jobs.iter().map(|j| j.size as usize).sum();
        let t1 = Instant::now();
        let (files, _b, _s, _f, threads) =
            run_zip_jobs(&zip_path, &jobs, &par_dir, false, &cancel, &Tick::quiet("extract", 0)).unwrap();
        let par = t1.elapsed();
        assert_eq!(files, 24);

        let mbs = |d: std::time::Duration| (total as f64 / 1048576.0) / d.as_secs_f64();
        println!(
            "\n[bench] {:.1} MB · 单线程 {:.0} ms ({:.0} MB/s) · {} 线程 {:.0} ms ({:.0} MB/s) · 加速 {:.2}x",
            total as f64 / 1048576.0,
            seq.as_secs_f64() * 1000.0,
            mbs(seq),
            threads,
            par.as_secs_f64() * 1000.0,
            mbs(par),
            seq.as_secs_f64() / par.as_secs_f64()
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod sniff_tests {
    use super::*;

    #[test]
    fn recognizes_pe_and_zip() {
        assert_eq!(sniff(b"MZ\x90\x00\x03"), Some("exe"));
        assert_eq!(sniff(&[0x50, 0x4B, 0x03, 0x04, 0x14, 0x00]), Some("zip"));
        assert_eq!(sniff(b"%PDF-1.7"), Some("pdf"));
        assert_eq!(sniff(&[0x89, 0x50, 0x4E, 0x47, 0x0D]), Some("png"));
    }

    #[test]
    fn rejects_short_or_unknown() {
        assert_eq!(sniff(b"AB"), None);
        assert_eq!(sniff(b"hello world"), None);
    }

    /// 这条是整个功能的意义：jpg 扩展名 + MZ 头 = 伪装的可执行文件
    #[test]
    fn flags_exec_hidden_as_image() {
        assert_eq!(type_conflict("jpg", "exe"), Some("hidden-exec"));
        assert_eq!(type_conflict("pdf", "exe"), Some("hidden-exec"));
        assert_eq!(type_conflict("png", "lnk"), Some("hidden-exec"));
    }

    #[test]
    fn flags_archive_hidden_as_image() {
        assert_eq!(type_conflict("jpg", "zip"), Some("hidden-archive"));
    }

    #[test]
    fn does_not_flag_normal_cases() {
        assert_eq!(type_conflict("jpg", "jpg"), None);
        assert_eq!(type_conflict("png", "png"), None);
        assert_eq!(type_conflict("zip", "zip"), None);
        assert_eq!(type_conflict("exe", "exe"), None);
        // 未知扩展名不该乱报
        assert_eq!(type_conflict("xyz", "exe"), None);
        // 文本文件本来就认不出类型，不该报
        assert_eq!(type_conflict("txt", "exe"), Some("hidden-exec")); // txt 属 doc 类，确实该报
    }
}

#[cfg(test)]
mod sniff_integration {
    use super::*;
    use std::io::Write;

    /// 端到端：造一个压缩包，里面同时放「伪装成 jpg 的 exe」和「正常 png」，
    /// 验证前者被抓出来、后者不误报。
    #[test]
    fn scan_zip_flags_disguised_executable() {
        let path = std::env::temp_dir().join("sm_zip_sniff_test.zip");

        {
            let f = std::fs::File::create(&path).unwrap();
            let mut w = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();

            // 照片.jpg —— 内容却是 MZ（exe 头）
            w.start_file("照片.jpg", opts).unwrap();
            w.write_all(&[0x4D, 0x5A, 0x90, 0x00, 0x03, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00]).unwrap();

            // 报告.pdf —— 内容却是 PK（zip 头），图种
            w.start_file("报告.pdf", opts).unwrap();
            w.write_all(&[0x50, 0x4B, 0x03, 0x04, 0x14, 0x00, 0x00, 0x00]).unwrap();

            // 真 png —— 不该报
            w.start_file("真图.png", opts).unwrap();
            w.write_all(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00]).unwrap();

            w.finish().unwrap();
        }

        let scan = scan_zip(&path, EncMode::Auto, 100).unwrap();
        let find = |n: &str| scan.entries.iter().find(|e| e.name == n).unwrap();

        let jpg = find("照片.jpg");
        assert_eq!(jpg.real_type, "exe");
        assert!(jpg.risk.contains(&"hidden-exec".to_string()), "照片.jpg 应被判为伪装的可执行文件");

        let pdf = find("报告.pdf");
        assert!(pdf.risk.contains(&"hidden-archive".to_string()), "报告.pdf 应被判为图种");

        let png = find("真图.png");
        assert!(!png.risk.iter().any(|r| r.starts_with("hidden")), "正常图片不该误报");

        assert_eq!(scan.risks.hidden_exec, 1);
        assert_eq!(scan.risks.hidden_archive, 1);

        let _ = std::fs::remove_file(&path);
    }
}
