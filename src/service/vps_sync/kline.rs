//! K-line source files on the VPS: upload from the full Eastmoney client folder and download to
//! other computers, then import the mirror through the existing `eastmoney_local` reader.

use super::{
    api_put_raw, download_file_to, file_begin, file_complete, file_manifest, handle_unauthorized,
    is_logged_in, session, url_encode,
};
use crate::clock::now_ms;
use crate::model::encoding::{hex, sha256_hex};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

const AUTO_INTERVAL_MS: i64 = 5 * 60 * 1000;
const MIRROR_DIR: &str = "kline-sync";
const IMPORT_MARKER: &str = ".imported";

#[derive(Debug, Clone)]
pub struct KlineStatus {
    pub running: bool,
    pub message: String,
}

#[derive(Default)]
struct StatusInner {
    running: bool,
    message: String,
    updated_ms: i64,
}

static STATUS: OnceLock<Mutex<StatusInner>> = OnceLock::new();
static RUNNING: AtomicBool = AtomicBool::new(false);
static LAST_ATTEMPT_MS: AtomicI64 = AtomicI64::new(0);

fn inner() -> &'static Mutex<StatusInner> {
    STATUS.get_or_init(|| Mutex::new(StatusInner::default()))
}

fn set_status(running: bool, message: impl Into<String>) {
    if let Ok(mut state) = inner().lock() {
        state.running = running;
        state.message = message.into();
        state.updated_ms = now_ms();
    }
}

pub fn status() -> KlineStatus {
    let state = inner().lock().unwrap();
    KlineStatus {
        running: state.running,
        message: if state.message.is_empty() {
            "K 线尚未同步".into()
        } else {
            state.message.clone()
        },
    }
}

/// Starts a K-line sync on a background thread. `force` ignores the five-minute automatic window.
pub fn request_sync(force: bool) {
    if !is_logged_in() {
        return;
    }
    let now = now_ms();
    if !force {
        let last = LAST_ATTEMPT_MS.load(Ordering::Relaxed);
        if now - last < AUTO_INTERVAL_MS {
            return;
        }
    }
    if RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    LAST_ATTEMPT_MS.store(now, Ordering::Relaxed);
    set_status(true, "正在同步 K 线…");
    let spawned = std::thread::Builder::new()
        .name("degenview-kline-sync".into())
        .spawn(move || {
            let result = run_sync();
            match result {
                Ok(message) => set_status(false, message),
                Err(message) => {
                    if let Ok(mut state) = inner().lock() {
                        state.running = false;
                        state.message = format!("K 线同步失败：{message}");
                        state.updated_ms = now_ms();
                    }
                }
            }
            RUNNING.store(false, Ordering::SeqCst);
        });
    if spawned.is_err() {
        RUNNING.store(false, Ordering::SeqCst);
        set_status(false, "无法启动 K 线同步线程");
    }
}

fn run_sync() -> Result<String, String> {
    let token = session()
        .token()
        .filter(|token| !token.is_empty())
        .ok_or_else(|| "请先登录同步账号".to_string())?;
    let remote = file_manifest(&token)?;
    let remote_map: HashMap<String, (u64, String)> = remote
        .iter()
        .map(|file| (file.path.clone(), (file.size, file.sha256.clone())))
        .collect();

    let mut uploaded = 0usize;
    let mut note = String::new();
    let source_dir = crate::service::eastmoney_local::client_data_dir();
    let upload_source = source_dir.as_deref().is_some_and(is_upload_source);

    if upload_source {
        let dir = source_dir.as_ref().unwrap();
        set_status(true, "正在上传本机东财 K 线文件…");
        for (rel, path) in walk_dat_files(dir)? {
            let meta = std::fs::metadata(&path).map_err(|error| format!("{}: {error}", path.display()))?;
            if meta.len() == 0 {
                continue;
            }
            let sha = sha256_file(&path)?;
            if remote_map
                .get(&rel)
                .is_some_and(|(size, remote_sha)| *size == meta.len() && remote_sha == &sha)
            {
                continue;
            }
            let mtime_ms = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_millis() as i64)
                .unwrap_or(0);
            set_status(true, format!("正在上传 {rel}（{} MB）…", meta.len() / 1024 / 1024));
            upload_one(&token, &rel, &path, meta.len(), &sha, mtime_ms)?;
            uploaded += 1;
        }
        note = if uploaded > 0 {
            format!("K 线上传完成：上传 {uploaded} 个文件")
        } else {
            format!("K 线已是最新（云端 {} 个文件）", remote.len())
        };
        return Ok(note);
    }

    let mirror = mirror_dir()?;
    std::fs::create_dir_all(&mirror).map_err(|error| format!("{}: {error}", mirror.display()))?;
    let mut downloaded = 0usize;
    set_status(true, "正在检查云端 K 线文件…");
    for file in &remote {
        let target = safe_join(&mirror, &file.path)?;
        let needs = match std::fs::metadata(&target) {
            Ok(meta) if meta.len() == file.size => sha256_file(&target).ok().as_deref() != Some(file.sha256.as_str()),
            _ => true,
        };
        if !needs {
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display()))?;
        }
        set_status(true, format!("正在下载 {}…", file.path));
        let part = target.with_file_name(format!(
            "{}.part",
            target
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("download")
        ));
        let query = format!("/api/files/download?path={}", url_encode(&file.path));
        let status = download_file_to(&query, &token, &part, 300)?;
        if status != 200 {
            let _ = std::fs::remove_file(&part);
            handle_unauthorized(status);
            return Err(format!("下载 {} 失败（HTTP {status}）", file.path));
        }
        let got = sha256_file(&part)?;
        if got != file.sha256 {
            let _ = std::fs::remove_file(&part);
            return Err(format!("{} 校验失败", file.path));
        }
        std::fs::rename(&part, &target).map_err(|error| format!("{}: {error}", target.display()))?;
        downloaded += 1;
    }

    let signature = manifest_signature(&remote);
    let marker = mirror.join(IMPORT_MARKER);
    let already_imported = std::fs::read_to_string(&marker).ok().as_deref() == Some(signature.as_str());
    let mut import_note = String::new();
    if !remote.is_empty() && !already_imported {
        set_status(true, "正在把 K 线导入 DegenView 本地档案…");
        let report = crate::service::eastmoney_local::sync_all_from(&mirror);
        if let Some(error) = report.error {
            return Err(format!("导入 K 线失败：{error:?}"));
        }
        import_note = format!(
            "导入完成：日线 {} 只/{} 根，分钟 {} 组/{} 根，板块 {} 个/{} 根",
            report.stock_daily_symbols,
            report.stock_daily_candles,
            report.stock_minute_series,
            report.stock_minute_candles,
            report.board_symbols,
            report.board_daily_candles
        );
        let _ = std::fs::write(&marker, &signature);
    }

    if note.is_empty() {
        note = if remote.is_empty() {
            "云端还没有 K 线文件".into()
        } else if downloaded > 0 {
            format!("K 线下载完成：更新 {downloaded} 个文件")
        } else {
            "K 线已是最新".into()
        };
    }
    if !import_note.is_empty() {
        note = format!("{note}；{import_note}");
    }
    Ok(note)
}

fn is_upload_source(dir: &Path) -> bool {
    if std::env::var_os("DEGENVIEW_KLINE_UPLOAD").is_some_and(|value| value == "1") {
        return true;
    }
    dir.components().any(|component| {
        component
            .as_os_str()
            .to_str()
            .is_some_and(|name| name.eq_ignore_ascii_case("swc8"))
    })
}

fn mirror_dir() -> Result<PathBuf, String> {
    crate::paths::data_dir()
        .map(|dir| dir.join(MIRROR_DIR))
        .ok_or_else(|| "找不到 DegenView 数据目录".to_string())
}

fn safe_join(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let rel = rel.replace('\\', "/");
    if rel.starts_with('/') || rel.split('/').any(|part| part == ".." || part.is_empty()) {
        return Err(format!("非法文件路径：{rel}"));
    }
    Ok(rel
        .split('/')
        .fold(root.to_path_buf(), |path, part| path.join(part)))
}

fn walk_dat_files(root: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|error| format!("{}: {error}", dir.display()))?;
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file()
                && path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("dat"))
            {
                let rel = path
                    .strip_prefix(root)
                    .map_err(|error| error.to_string())?
                    .components()
                    .map(|component| component.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                out.push((rel, path));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    Ok(hex(&hash.finalize()))
}

fn manifest_signature(files: &[super::ManifestFile]) -> String {
    let mut parts: Vec<String> = files
        .iter()
        .map(|file| format!("{}:{}:{}", file.path, file.size, file.sha256))
        .collect();
    parts.sort();
    sha256_hex(parts.join("\n").as_bytes())
}

fn upload_one(
    token: &str,
    rel: &str,
    path: &Path,
    size: u64,
    sha: &str,
    mtime_ms: i64,
) -> Result<(), String> {
    let (completed, upload_id, chunk_size) = file_begin(token, rel, size, sha, mtime_ms)?;
    if completed {
        return Ok(());
    }
    let upload_id = upload_id.ok_or_else(|| "服务器没有返回上传编号".to_string())?;
    let mut file = File::open(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let chunk_size = (chunk_size as usize).clamp(256 * 1024, 8 * 1024 * 1024);
    let mut buffer = vec![0u8; chunk_size];
    let mut offset: u64 = 0;
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        let query = format!(
            "/api/files/upload?upload_id={}&offset={offset}",
            url_encode(&upload_id)
        );
        let (status, text) = api_put_raw(&query, token, &buffer[..read], 180)?;
        if handle_unauthorized(status) {
            return Err("登录已失效，请重新登录".into());
        }
        if status != 200 {
            return Err(format!("上传 {rel} 失败（HTTP {status}）: {text}"));
        }
        offset += read as u64;
    }
    if offset != size {
        return Err(format!("{rel} 读取大小不一致"));
    }
    file_complete(token, &upload_id)
}