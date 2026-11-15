/* Shadowmoon Zip · Rust 后端
 * 窗口控制、共享偏好、压缩包解析与解压（zip / tar.gz / tgz / tar / gz）。
 * 所有解压都做路径安全检查（防 zip-slip：条目名不允许跳出目标目录）。
 */

use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    time::Instant,
};
use tauri::Window;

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

/* ================= 压缩包解析与解压 ================= */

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
struct ArchiveEntry {
    name: String,
    size: u64,
    is_dir: bool,
}

#[derive(Debug, Serialize)]
struct ArchiveInfo {
    kind: String,
    entries: Vec<ArchiveEntry>,
    total_uncompressed: u64,
    truncated: bool,
}

const PREVIEW_MAX: usize = 400;

/// 预览：列出压缩包内容（最多 PREVIEW_MAX 条）与解压后总大小。
#[tauri::command]
fn archive_info(path: String) -> Result<ArchiveInfo, String> {
    let p = PathBuf::from(&path);
    if !p.is_file() {
        return Err("文件不存在".into());
    }
    let kind = ArchiveKind::from_path(&p).ok_or_else(|| "不是支持的压缩格式".to_string())?;

    let (mut entries, total, truncated) = match kind {
        ArchiveKind::Zip => list_zip(&p)?,
        ArchiveKind::TarGz => list_tar(&p, true)?,
        ArchiveKind::Tar => list_tar(&p, false)?,
        ArchiveKind::Gz => list_gz(&p)?,
    };

    // 目录在前、名字稳定排序，方便肉眼扫
    entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
    Ok(ArchiveInfo {
        kind: kind.label().into(),
        entries,
        total_uncompressed: total,
        truncated,
    })
}

fn list_zip(p: &Path) -> Result<(Vec<ArchiveEntry>, u64, bool), String> {
    let file = fs::File::open(p).map_err(|e| format!("无法打开：{e}"))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("读取失败：{e}"))?;
    let mut out = Vec::new();
    let mut total = 0u64;
    let mut truncated = false;
    for i in 0..zip.len() {
        let e = zip.by_index(i).map_err(|e| format!("读取失败：{e}"))?;
        total += e.size();
        if out.len() >= PREVIEW_MAX {
            truncated = true;
            continue;
        }
        let name = e.name().trim_end_matches('/').to_string();
        let is_dir = e.is_dir();
        out.push(ArchiveEntry {
            name: if is_dir { format!("{name}/") } else { name },
            size: e.size(),
            is_dir,
        });
    }
    Ok((out, total, truncated))
}

fn list_tar(p: &Path, gz: bool) -> Result<(Vec<ArchiveEntry>, u64, bool), String> {
    let file = fs::File::open(p).map_err(|e| format!("无法打开：{e}"))?;
    let mut entries = Vec::new();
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
        let name = e.path().map_err(|e| format!("读取失败：{e}"))?.to_string_lossy().trim_end_matches('/').to_string();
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
    Ok((entries, total, truncated))
}

fn list_gz(p: &Path) -> Result<(Vec<ArchiveEntry>, u64, bool), String> {
    // 单文件 gzip：解压后的大小读 gzip 尾部的 ISIZE（原样 32 位）
    let file = fs::File::open(p).map_err(|e| format!("无法打开：{e}"))?;
    let mut zip_size = 0u64;
    let mut reader = file;
    let mut buf = [0u8; 8192];
    loop {
        let n = reader.read(&mut buf).map_err(|e| format!("读取失败：{e}"))?;
        if n == 0 {
            break;
        }
        zip_size += n as u64;
    }
    let total = if zip_size >= 4 {
        fs::read(p)
            .ok()
            .and_then(|b| {
                let tail = &b[b.len() - 4..];
                Some(u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]) as u64)
            })
            .filter(|s| *s > 0)
            .unwrap_or(0)
    } else {
        0
    };
    let inner = p
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".into());
    Ok((
        vec![ArchiveEntry {
            name: inner,
            size: total,
            is_dir: false,
        }],
        total,
        false,
    ))
}

/* ---------------- 解压 ---------------- */

#[derive(Debug, Serialize)]
struct ExtractReport {
    dest: String,
    files: u64,
    bytes: u64,
    elapsed_ms: u64,
}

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
        if let std::path::Component::ParentDir = comp {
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

#[tauri::command]
fn extract_archive(path: String, dest: Option<String>) -> Result<ExtractReport, String> {
    let p = PathBuf::from(&path);
    if !p.is_file() {
        return Err("文件不存在".into());
    }
    let kind = ArchiveKind::from_path(&p).ok_or_else(|| "不是支持的压缩格式".to_string())?;
    let root = match dest {
        Some(d) if !d.trim().is_empty() => {
            let d = PathBuf::from(d);
            fs::create_dir_all(&d).map_err(|e| format!("创建目录失败：{e}"))?;
            d.canonicalize().map_err(|e| format!("目录不可用：{e}"))?
        }
        _ => {
            let d = default_dest(&p);
            fs::create_dir_all(&d).map_err(|e| format!("创建目录失败：{e}"))?;
            // 同名文件夹可能已存在：追加序号
            let d = unique_dir(&d);
            d.canonicalize().map_err(|e| format!("目录不可用：{e}"))?
        }
    };

    let start = Instant::now();
    let (files, bytes) = match kind {
        ArchiveKind::Zip => extract_zip(&p, &root)?,
        ArchiveKind::TarGz => extract_tar(&p, &root, true)?,
        ArchiveKind::Tar => extract_tar(&p, &root, false)?,
        ArchiveKind::Gz => extract_gz(&p, &root)?,
    };

    Ok(ExtractReport {
        dest: root.to_string_lossy().to_string(),
        files,
        bytes,
        elapsed_ms: start.elapsed().as_millis() as u64,
    })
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

fn extract_zip(p: &Path, root: &Path) -> Result<(u64, u64), String> {
    let file = fs::File::open(p).map_err(|e| format!("无法打开：{e}"))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("读取失败：{e}"))?;
    let mut files = 0u64;
    let mut bytes = 0u64;
    for i in 0..zip.len() {
        let mut e = zip.by_index(i).map_err(|e| format!("读取失败：{e}"))?;
        let out_path = safe_join(root, e.name())?;
        if e.is_dir() {
            fs::create_dir_all(&out_path).map_err(|e| format!("创建目录失败：{e}"))?;
        } else {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
            }
            let mut out = fs::File::create(&out_path).map_err(|e| format!("写入失败：{e}"))?;
            let size = e.size();
            std::io::copy(&mut e, &mut out).map_err(|e| format!("写入失败：{e}"))?;
            files += 1;
            bytes += size;
        }
    }
    Ok((files, bytes))
}

fn extract_tar(p: &Path, root: &Path, gz: bool) -> Result<(u64, u64), String> {
    let file = fs::File::open(p).map_err(|e| format!("无法打开：{e}"))?;
    let reader: Box<dyn Read> = if gz {
        Box::new(flate2::read::GzDecoder::new(file))
    } else {
        Box::new(file)
    };
    let mut archive = tar::Archive::new(reader);
    // 关闭 tar 自带的 loose 模式，手动用 safe_join 校验
    archive.set_preserve_permissions(false);
    let mut files = 0u64;
    let mut bytes = 0u64;
    for e in archive.entries().map_err(|e| format!("读取失败：{e}"))? {
        let mut e = e.map_err(|e| format!("读取失败：{e}"))?;
        let name = e.path().map_err(|e| format!("读取失败：{e}"))?.to_string_lossy().to_string();
        let out_path = safe_join(root, &name)?;
        if e.header().entry_type().is_dir() {
            fs::create_dir_all(&out_path).map_err(|e| format!("创建目录失败：{e}"))?;
        } else {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
            }
            let mut out = fs::File::create(&out_path).map_err(|e| format!("写入失败：{e}"))?;
            let size = e.size();
            std::io::copy(&mut e, &mut out).map_err(|e| format!("写入失败：{e}"))?;
            files += 1;
            bytes += size;
        }
    }
    Ok((files, bytes))
}

fn extract_gz(p: &Path, root: &Path) -> Result<(u64, u64), String> {
    let inner = p
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".into());
    let out_path = safe_join(root, &inner)?;
    let file = fs::File::open(p).map_err(|e| format!("无法打开：{e}"))?;
    let mut reader = flate2::read::GzDecoder::new(file);
    let mut out = fs::File::create(&out_path).map_err(|e| format!("写入失败：{e}"))?;
    let bytes = std::io::copy(&mut reader, &mut out).map_err(|e| format!("写入失败：{e}"))?;
    Ok((1, bytes))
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

/* ================= 入口 ================= */

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_window_state::Builder::default().build())
        .invoke_handler(tauri::generate_handler![
            win_minimize,
            win_toggle_maximize,
            win_close,
            prefs_get,
            prefs_set,
            archive_info,
            extract_archive,
            open_path
        ])
        .run(tauri::generate_context!())
        .expect("error while running Shadowmoon Zip");
}
