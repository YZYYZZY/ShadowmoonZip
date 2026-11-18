/* Shadowmoon Zip · Rust 后端 v0.2
 * 窗口控制、共享偏好、压缩包解析 / 解压 / 打包 / 校验 / 条目预览。
 * 所有解压都做路径安全检查（防 zip-slip：条目名不允许跳出目标目录）。
 */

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

/* ================= 共享偏好：主题 / 语言 ================= */

/// 与 Hub / Store / Translater 共用同一份偏好文件：%LOCALAPPDATA%/Shadowmoon/prefs.json
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(default)]
struct Prefs {
    theme: String,
    locale: String,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            theme: "dark".into(),
            locale: "zh".into(),
        }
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

/* ================= 长任务控制：进度与取消 ================= */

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

/// 进度上报器：按时间节流，避免大包里每一条都过 IPC。
struct Tick<'a> {
    app: Option<&'a AppHandle>,
    phase: &'static str,
    total: u64,
    done: u64,
    last: Instant,
}

impl<'a> Tick<'a> {
    fn new(app: &'a AppHandle, phase: &'static str, total: u64) -> Self {
        let t = Tick {
            app: Some(app),
            phase,
            total,
            done: 0,
            last: Instant::now() - Duration::from_secs(5),
        };
        t.emit("");
        t
    }

    /// 不上报进度（测试或后台静默调用）。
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

    /// 跳过一条（不计入完成数），仅用于让界面知道当前处理到哪一条。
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

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ArchiveEntry {
    name: String,
    size: u64,
    is_dir: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ArchiveInfo {
    kind: String,
    entries: Vec<ArchiveEntry>,
    entry_count: u64,
    total_uncompressed: u64,
    compressed_size: u64,
    truncated: bool,
}

struct Listing {
    entries: Vec<ArchiveEntry>,
    count: u64,
    total: u64,
    truncated: bool,
}

const PREVIEW_MAX: usize = 500;

fn listing(p: &Path, kind: ArchiveKind) -> Result<Listing, String> {
    match kind {
        ArchiveKind::Zip => list_zip(p),
        ArchiveKind::TarGz => list_tar(p, true),
        ArchiveKind::Tar => list_tar(p, false),
        ArchiveKind::Gz => list_gz(p),
    }
}

/// 预览：列出压缩包内容（最多 PREVIEW_MAX 条）与解压后总大小。
#[tauri::command]
fn archive_info(path: String) -> Result<ArchiveInfo, String> {
    let p = PathBuf::from(&path);
    if !p.is_file() {
        return Err("文件不存在".into());
    }
    let kind = ArchiveKind::from_path(&p).ok_or_else(|| "不是支持的压缩格式".to_string())?;
    let mut l = listing(&p, kind)?;

    // 目录在前、名字稳定排序，方便肉眼扫
    l.entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));

    let compressed_size = fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
    Ok(ArchiveInfo {
        kind: kind.label().into(),
        entries: l.entries,
        entry_count: l.count,
        total_uncompressed: l.total,
        compressed_size,
        truncated: l.truncated,
    })
}

fn list_zip(p: &Path) -> Result<Listing, String> {
    let file = fs::File::open(p).map_err(|e| format!("无法打开：{e}"))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("读取失败：{e}"))?;
    let mut entries = Vec::new();
    let mut total = 0u64;
    let mut truncated = false;
    for i in 0..zip.len() {
        let e = zip.by_index(i).map_err(|e| format!("读取失败：{e}"))?;
        total += e.size();
        if entries.len() >= PREVIEW_MAX {
            truncated = true;
            continue;
        }
        let is_dir = e.is_dir();
        let name = e.name().trim_end_matches('/').to_string();
        entries.push(ArchiveEntry {
            name: if is_dir { format!("{name}/") } else { name },
            size: e.size(),
            is_dir,
        });
    }
    Ok(Listing { entries, count: zip.len() as u64, total, truncated })
}

fn list_tar(p: &Path, gz: bool) -> Result<Listing, String> {
    let file = fs::File::open(p).map_err(|e| format!("无法打开：{e}"))?;
    let mut entries = Vec::new();
    let mut count = 0u64;
    let mut total = 0u64;
    let mut truncated = false;

    let reader: Box<dyn Read> = if gz {
        Box::new(flate2::read::GzDecoder::new(file))
    } else {
        Box::new(file)
    };
    let mut archive = tar::Archive::new(reader);
    for e in archive.entries().map_err(|e| format!("读取失败：{e}"))? {
        let e = e.map_err(|e| format!("读取失败：{e}"))?;
        let size = e.size();
        let is_dir = e.header().entry_type().is_dir();
        let name = e
            .path()
            .map_err(|e| format!("读取失败：{e}"))?
            .to_string_lossy()
            .trim_end_matches('/')
            .to_string();
        count += 1;
        total += size;
        if entries.len() >= PREVIEW_MAX {
            truncated = true;
            continue;
        }
        entries.push(ArchiveEntry {
            name: if is_dir { format!("{name}/") } else { name },
            size,
            is_dir,
        });
    }
    Ok(Listing { entries, count, total, truncated })
}

fn list_gz(p: &Path) -> Result<Listing, String> {
    // 单文件 gzip：解压后的大小读 gzip 尾部的 ISIZE（原样 32 位）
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
    Ok(Listing {
        entries: vec![ArchiveEntry { name: inner, size: total, is_dir: false }],
        count: 1,
        total,
        truncated: false,
    })
}

/* ---------------- 路径安全 ---------------- */

/// 压缩包同目录下的默认目标：去掉压缩后缀的同名文件夹。
fn default_dest(p: &Path) -> PathBuf {
    let name = p
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "extracted".into());
    p.parent().unwrap_or(Path::new(".")).join(name)
}

/// 条目名安全检查 + 拼接：拒绝绝对路径、盘符、`..`，结果必须仍在 root 内。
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
    // 盘符（C:）与 UNC 设备（\\.\）在 Windows 上也按不安全处理
    if name.contains(':') || name.starts_with("\\\\") {
        return Err(format!("压缩包路径不安全：{name}"));
    }
    let joined = root.join(rel);
    if !joined.starts_with(root) {
        return Err(format!("压缩包路径不安全：{name}"));
    }
    Ok(joined)
}

/// 目标文件夹已存在时生成 <名字> (2)、<名字> (3)……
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
    elapsed_ms: u64,
}

/// 解压上下文：目标根、冲突策略、仅解压集合、取消标记、进度上报。
struct Ctx<'a> {
    root: &'a Path,
    skip: bool,
    only: Option<&'a HashSet<String>>,
    cancel: &'a AtomicBool,
    tick: Tick<'a>,
    files: u64,
    bytes: u64,
    skipped: u64,
}

impl Ctx<'_> {
    fn live(&self) -> Result<(), String> {
        if self.cancel.load(Ordering::SeqCst) {
            Err("已取消".into())
        } else {
            Ok(())
        }
    }

    fn wanted(&self, name: &str) -> bool {
        match self.only {
            Some(set) => set.contains(name.trim_end_matches('/')),
            None => true,
        }
    }

    /// 写一个文件；冲突策略为「跳过」且目标已存在时计入 skipped。
    fn write_file(&mut self, name: &str, size: u64, reader: &mut dyn Read) -> Result<(), String> {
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
        Ok(())
    }

    fn mkdir(&self, name: &str) -> Result<(), String> {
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
    only: Option<Vec<String>>,
) -> Result<ExtractReport, String> {
    let p = PathBuf::from(&path);
    if !p.is_file() {
        return Err("文件不存在".into());
    }
    let kind = ArchiveKind::from_path(&p).ok_or_else(|| "不是支持的压缩格式".to_string())?;
    let policy = conflict.unwrap_or_else(|| "auto".into());
    ctl.cancel.store(false, Ordering::SeqCst);

    // 目标根：用户指定的目录原样使用；默认目录按策略决定是否加序号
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

    let wanted: Option<HashSet<String>> = only
        .filter(|v| !v.is_empty())
        .map(|v| v.into_iter().map(|s| s.trim_end_matches('/').to_string()).collect());
    let total = match &wanted {
        Some(set) => set.len() as u64,
        None => listing(&p, kind)?.count.max(1),
    };

    let start = Instant::now();
    let mut ctx = Ctx {
        root: &root,
        skip: policy == "skip",
        only: wanted.as_ref(),
        cancel: &ctl.cancel,
        tick: Tick::new(&app, "extract", total),
        files: 0,
        bytes: 0,
        skipped: 0,
    };

    match kind {
        ArchiveKind::Zip => extract_zip(&p, &mut ctx)?,
        ArchiveKind::TarGz => extract_tar(&p, &mut ctx, true)?,
        ArchiveKind::Tar => extract_tar(&p, &mut ctx, false)?,
        ArchiveKind::Gz => extract_gz(&p, &mut ctx)?,
    }

    // 让界面拿到最终 100%
    ctx.tick.done = total;
    ctx.tick.emit("");

    Ok(ExtractReport {
        dest: root.to_string_lossy().to_string(),
        files: ctx.files,
        bytes: ctx.bytes,
        skipped: ctx.skipped,
        elapsed_ms: start.elapsed().as_millis() as u64,
    })
}

fn extract_zip(p: &Path, ctx: &mut Ctx) -> Result<(), String> {
    let file = fs::File::open(p).map_err(|e| format!("无法打开：{e}"))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("读取失败：{e}"))?;
    for i in 0..zip.len() {
        ctx.live()?;
        let mut e = zip.by_index(i).map_err(|e| format!("读取失败：{e}"))?;
        let name = e.name().to_string();
        if !ctx.wanted(&name) {
            ctx.tick.touch(&name);
            continue;
        }
        if e.is_dir() {
            ctx.mkdir(&name)?;
        } else {
            let size = e.size();
            ctx.write_file(&name, size, &mut e)?;
        }
        ctx.tick.tick(&name);
    }
    Ok(())
}

fn extract_tar(p: &Path, ctx: &mut Ctx, gz: bool) -> Result<(), String> {
    let file = fs::File::open(p).map_err(|e| format!("无法打开：{e}"))?;
    let reader: Box<dyn Read> = if gz {
        Box::new(flate2::read::GzDecoder::new(file))
    } else {
        Box::new(file)
    };
    let mut archive = tar::Archive::new(reader);
    archive.set_preserve_permissions(false);
    for e in archive.entries().map_err(|e| format!("读取失败：{e}"))? {
        ctx.live()?;
        let mut e = e.map_err(|e| format!("读取失败：{e}"))?;
        let name = e
            .path()
            .map_err(|e| format!("读取失败：{e}"))?
            .to_string_lossy()
            .to_string();
        if !ctx.wanted(&name) {
            ctx.tick.touch(&name);
            continue;
        }
        if e.header().entry_type().is_dir() {
            ctx.mkdir(&name)?;
        } else {
            let size = e.size();
            ctx.write_file(&name, size, &mut e)?;
        }
        ctx.tick.tick(&name);
    }
    Ok(())
}

fn extract_gz(p: &Path, ctx: &mut Ctx) -> Result<(), String> {
    let inner = p
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".into());
    if !ctx.wanted(&inner) {
        ctx.tick.tick(&inner);
        return Ok(());
    }
    let file = fs::File::open(p).map_err(|e| format!("无法打开：{e}"))?;
    let mut reader = flate2::read::GzDecoder::new(file);
    let out_path = safe_join(ctx.root, &inner)?;
    if ctx.skip && out_path.exists() {
        ctx.skipped += 1;
        ctx.tick.tick(&inner);
        return Ok(());
    }
    let mut out = fs::File::create(&out_path).map_err(|e| format!("写入失败：{e}"))?;
    let bytes = std::io::copy(&mut reader, &mut out).map_err(|e| format!("写入失败：{e}"))?;
    ctx.files += 1;
    ctx.bytes += bytes;
    ctx.tick.tick(&inner);
    Ok(())
}

/* ================= 打包（压缩为 zip） ================= */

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

/// 实际写入 zip：返回（文件数、目录数、源字节数）。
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
            zw.start_file(it.name.as_str(), file_opts)
                .map_err(|e| format!("写入失败：{e}"))?;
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

/// 把若干文件/文件夹打包成一个 zip。文件夹保留自身名字作为根目录。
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
                } else if ft.is_file() {
                    if seen.insert(name.clone()) {
                        plan.push(Item { path: entry.path().to_path_buf(), name, is_dir: false });
                    }
                }
            }
        } else if sp.is_file() {
            if seen.insert(base.clone()) {
                plan.push(Item { path: sp.clone(), name: base, is_dir: false });
            }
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

/// 逐条读出内容（触发 CRC 校验），损坏时返回已检查的条目数。
#[tauri::command]
fn test_archive(app: AppHandle, ctl: State<ZipCtl>, path: String) -> Result<TestReport, String> {
    let p = PathBuf::from(&path);
    if !p.is_file() {
        return Err("文件不存在".into());
    }
    let kind = ArchiveKind::from_path(&p).ok_or_else(|| "不是支持的压缩格式".to_string())?;
    ctl.cancel.store(false, Ordering::SeqCst);
    let start = Instant::now();
    let total = listing(&p, kind)?.count.max(1);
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
                    let name = e.name().to_string();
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

/* ================= 条目内容预览 ================= */

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Peek {
    name: String,
    size: u64,
    shown: u64,
    truncated: bool,
    binary: bool,
    text: String,
}

fn looks_binary(buf: &[u8]) -> bool {
    let head = &buf[..buf.len().min(4096)];
    if head.is_empty() {
        return false;
    }
    let nul = head.iter().filter(|b| **b == 0).count();
    nul * 100 / head.len() > 2
}

#[tauri::command]
fn peek_entry(path: String, entry: String, max_bytes: Option<u64>) -> Result<Peek, String> {
    let p = PathBuf::from(&path);
    if !p.is_file() {
        return Err("文件不存在".into());
    }
    let kind = ArchiveKind::from_path(&p).ok_or_else(|| "不是支持的压缩格式".to_string())?;
    let cap = max_bytes.unwrap_or(64 * 1024).clamp(1024, 1024 * 1024);
    let target = entry.trim_end_matches('/').to_string();
    let mut buf = Vec::new();
    let mut size = 0u64;

    match kind {
        ArchiveKind::Zip => {
            let file = fs::File::open(&p).map_err(|e| format!("无法打开：{e}"))?;
            let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("读取失败：{e}"))?;
            let e = zip
                .by_name(&target)
                .map_err(|_| format!("压缩包内没有 {entry}"))?;
            size = e.size();
            e.take(cap).read_to_end(&mut buf).map_err(|e| format!("读取失败：{e}"))?;
        }
        ArchiveKind::Tar | ArchiveKind::TarGz => {
            let file = fs::File::open(&p).map_err(|e| format!("无法打开：{e}"))?;
            let reader: Box<dyn Read> = if kind == ArchiveKind::TarGz {
                Box::new(flate2::read::GzDecoder::new(file))
            } else {
                Box::new(file)
            };
            let mut archive = tar::Archive::new(reader);
            let mut found = false;
            for e in archive.entries().map_err(|e| format!("读取失败：{e}"))? {
                let mut e = e.map_err(|e| format!("读取失败：{e}"))?;
                let name = e.path().map_err(|e| format!("读取失败：{e}"))?.to_string_lossy().trim_end_matches('/').to_string();
                if name == target {
                    size = e.size();
                    (&mut e).take(cap).read_to_end(&mut buf).map_err(|e| format!("读取失败：{e}"))?;
                    found = true;
                    break;
                }
            }
            if !found {
                return Err(format!("压缩包内没有 {entry}"));
            }
        }
        ArchiveKind::Gz => {
            let file = fs::File::open(&p).map_err(|e| format!("无法打开：{e}"))?;
            let mut dec = flate2::read::GzDecoder::new(file);
            let n = (&mut dec).take(cap).read_to_end(&mut buf).map_err(|e| format!("读取失败：{e}"))?;
            size = n as u64;
        }
    }

    let binary = looks_binary(&buf);
    let shown = buf.len() as u64;
    let text = if binary {
        String::new()
    } else {
        String::from_utf8_lossy(&buf).to_string()
    };
    Ok(Peek {
        name: target,
        size: size.max(shown),
        shown,
        truncated: size > shown,
        binary,
        text,
    })
}

/* ================= 路径元信息（压缩页用） ================= */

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
        std::process::Command::new("explorer")
            .arg(&path)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    } else {
        Err("未找到".into())
    }
}

/// 在资源管理器里定位文件（选中该文件）。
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
        // 放在 crate 目录下，避免系统临时目录的权限限制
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
        assert!(safe_join(&root, "a\\b.txt").is_ok());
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
    fn zip_roundtrip_with_filter() {
        let dir = tmp("roundtrip");
        let src = dir.join("src");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("a.txt"), b"hello").unwrap();
        fs::write(src.join("sub").join("b.txt"), b"world!").unwrap();
        fs::write(src.join("empty.bin"), b"").unwrap();

        // 与 create_archive 相同的条目规划：源目录名作为根
        let mut plan = Vec::new();
        for entry in WalkDir::new(&src) {
            let entry = entry.unwrap();
            let rel = entry.path().strip_prefix(&src).unwrap();
            if rel.as_os_str().is_empty() {
                continue;
            }
            let name = format!("src/{}", rel.to_string_lossy().replace('\\', "/"));
            plan.push(Item {
                path: entry.path().to_path_buf(),
                name,
                is_dir: entry.file_type().is_dir(),
            });
        }
        assert_eq!(plan.len(), 4);

        let zip_path = dir.join("out.zip");
        let cancel = AtomicBool::new(false);
        let mut tick = Tick::quiet("create", plan.len() as u64);
        let (files, _dirs, bytes_in) = write_zip(&plan, &zip_path, 6, &mut tick, &cancel).unwrap();
        assert_eq!(files, 3);
        assert!(bytes_in >= 11);

        let f = fs::File::open(&zip_path).unwrap();
        let mut z = zip::ZipArchive::new(f).unwrap();
        let names: Vec<String> = (0..z.len()).map(|i| z.by_index(i).unwrap().name().to_string()).collect();
        assert!(names.iter().any(|n| n == "src/a.txt"), "names = {names:?}");
        assert!(names.iter().any(|n| n == "src/sub/b.txt"), "names = {names:?}");
        drop(z);

        // 只解压 src/a.txt
        let out = dir.join("out");
        fs::create_dir_all(&out).unwrap();
        let out = out.canonicalize().unwrap();
        let only: HashSet<String> = ["src/a.txt".to_string()].into_iter().collect();
        let mut ctx = Ctx {
            root: &out,
            skip: false,
            only: Some(&only),
            cancel: &cancel,
            tick: Tick::quiet("extract", 1),
            files: 0,
            bytes: 0,
            skipped: 0,
        };
        extract_zip(&zip_path, &mut ctx).unwrap();
        assert_eq!(ctx.files, 1);
        assert_eq!(fs::read_to_string(out.join("src/a.txt")).unwrap(), "hello");
        assert!(!out.join("src/sub/b.txt").exists(), "过滤失效：不该解出其它文件");

        // 跳过策略：目标已存在时计入 skipped
        let mut ctx2 = Ctx {
            root: &out,
            skip: true,
            only: Some(&only),
            cancel: &cancel,
            tick: Tick::quiet("extract", 1),
            files: 0,
            bytes: 0,
            skipped: 0,
        };
        extract_zip(&zip_path, &mut ctx2).unwrap();
        assert_eq!(ctx2.skipped, 1);
        assert_eq!(ctx2.files, 0);

        let _ = fs::remove_dir_all(&dir);
    }
}
