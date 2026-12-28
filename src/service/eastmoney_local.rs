//! Sector-board candles the Eastmoney desktop client has already downloaded to this computer,
//! read into DegenView's own `candle-archive.sqlite`.
//!
//! The client saves board data under `C:\eastmoney\dfcf\data\BANKUAI\`:
//! `DayData_BK_V43.dat` (daily) and `Min5Data_BK_V43.dat` (5-minute). The format is private to the
//! client: a 48-byte header, one 516-byte directory entry per market (16-byte code, declared bar
//! count, block-number list ending in -1) and fixed 16 KB blocks of 400 40-byte records. Each
//! record is `YYYYMMDD`, `HHMMSS` (bar end, zero for days), four floats `open, close, high, low`,
//! an `i32` volume in lots (stored ×100 here to match Eastmoney's archive) and a float turnover.
//!
//! A board is synced as its whole daily history, its 5-minute history and the 15-, 30- and
//! 60-minute bars folded from the 5-minute bars on each session's contiguous five-minute run. The
//! same file is read once for all requested boards; a size + modification-time fingerprint keeps
//! the background fill from reparsing files that have not changed.

use crate::service::wiring;
use degenview_market::ports::archive::{CandleArchive, Coverage, Series};
use degenview_market_core::{DataSource, Kline, Timeframe};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::UNIX_EPOCH;

const HEADER_BYTES: usize = 48;
const ENTRY_BYTES: usize = 516;
const ENTRY_CODE_BYTES: usize = 16;
const ENTRY_COUNT_OFFSET: usize = 24;
const ENTRY_BLOCKS_OFFSET: usize = 28;
const ENTRY_BLOCK_CAPACITY: usize = (ENTRY_BYTES - ENTRY_BLOCKS_OFFSET) / 4;
const RECORD_BYTES: usize = 40;
const RECORDS_PER_BLOCK: usize = 400;
const CHINA_OFFSET_MS: i64 = 8 * 60 * 60 * 1000;
const DAY_MS: i64 = 86_400_000;
const MINUTE_MS: i64 = 60_000;
const FIVE_MINUTES_MS: i64 = 5 * MINUTE_MS;

/// The header kinds the client writes for the two files read here.
const KIND_DAY: i32 = 3;
const KIND_MIN5: i32 = 4;

/// The environment variable that points at the client's `data` folder instead of the default.
/// Useful for tests and for an installation outside `C:\eastmoney\dfcf`.
pub const DATA_DIR_ENV: &str = "DEGENVIEW_EASTMONEY_DATA";

/// What one sector board brought in from the client files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardSync {
    pub symbol: String,
    pub daily: usize,
    pub minute_5m: usize,
    pub minute_15m: usize,
    pub minute_30m: usize,
    pub minute_1h: usize,
}

impl BoardSync {
    /// Whether any candle at all was stored for this board.
    pub fn has_data(&self) -> bool {
        self.daily > 0 || self.minute_5m > 0
    }
}

/// Why a sync could not run or could not finish.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncProblem {
    /// No Eastmoney client data folder/files were found on this computer.
    ClientDataNotFound,
    /// A client data file could not be read or did not look like the expected file.
    Read(String),
    /// The candles could not be written into DegenView's archive.
    Archive(String),
}

/// What one [`sync_boards`] call did.
#[derive(Clone, Debug, Default)]
pub struct SyncReport {
    /// Boards whose candles were written, in the order they were asked for.
    pub boards: Vec<BoardSync>,
    /// Boards that are not in the client files on this computer.
    pub missing: Vec<String>,
    #[allow(dead_code)]
    pub error: Option<SyncProblem>,
}

/// What one [`sync_all`] call read out of every market file the client keeps locally.
#[derive(Clone, Debug, Default)]
pub struct FullSyncReport {
    /// Shanghai + Shenzhen symbols whose daily candles were written.
    pub stock_daily_symbols: usize,
    /// Total daily candles written for those symbols.
    pub stock_daily_candles: usize,
    /// Stock minute series written (5/15/30/60/120-minute), counted per symbol and timeframe.
    pub stock_minute_series: usize,
    /// Total stock minute candles written across those series.
    pub stock_minute_candles: usize,
    /// Eastmoney sector boards whose daily candles were written.
    pub board_symbols: usize,
    pub board_daily_candles: usize,
    pub board_1m_candles: usize,
    pub board_5m_candles: usize,
    pub board_folded_candles: usize,
    /// Client files that were absent or could not be read; a partial read still syncs the rest.
    pub skipped_files: Vec<String>,
    pub error: Option<SyncProblem>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DatKind {
    Day,
    Min1,
    Min5,
    Min15,
    Min30,
    Min60,
    Min120,
}

impl DatKind {
    #[cfg(test)]
    const fn header_kind(self) -> i32 {
        match self {
            Self::Day | Self::Min60 | Self::Min120 => KIND_DAY,
            Self::Min1 | Self::Min5 | Self::Min15 | Self::Min30 => KIND_MIN5,
        }
    }

    /// Length of one bar for a minute file; `None` for a daily file.
    const fn minutes(self) -> Option<i64> {
        match self {
            Self::Day => None,
            Self::Min1 => Some(1),
            Self::Min5 => Some(5),
            Self::Min15 => Some(15),
            Self::Min30 => Some(30),
            Self::Min60 => Some(60),
            Self::Min120 => Some(120),
        }
    }

    const fn length(self) -> Timeframe {
        match self {
            Self::Day => Timeframe::DAY_1,
            Self::Min1 => Timeframe::MINUTE_1,
            Self::Min5 => Timeframe::MINUTE_5,
            Self::Min15 => Timeframe::MINUTE_15,
            Self::Min30 => Timeframe::MINUTE_30,
            Self::Min60 => Timeframe::HOUR_1,
            Self::Min120 => Timeframe::HOUR_2,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    path: PathBuf,
    len: u64,
    modified_nanos: u128,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Fingerprint {
    day: Option<FileStamp>,
    min5: Option<FileStamp>,
}

#[derive(Default)]
struct Cache {
    fingerprint: Option<Fingerprint>,
    /// `Some` for a board found in the files, `None` for one that was not.
    statuses: HashMap<String, Option<BoardSync>>,
}

static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(|| Mutex::new(Cache::default()));

/// The setting key holding a manually chosen client data folder (empty = find automatically).
pub const DATA_DIR_SETTING: &str = "eastmoney.data_dir";

/// The folder the person chose in the watchlist menu; checked before automatic discovery.
static CONFIGURED_DIR: LazyLock<Mutex<Option<PathBuf>>> = LazyLock::new(|| Mutex::new(None));

/// Sets the manually chosen Eastmoney data folder (`None` restores automatic discovery).
pub fn set_configured_dir(dir: Option<PathBuf>) {
    let mut configured = CONFIGURED_DIR
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *configured = dir;
}

/// The manually chosen Eastmoney folder, if any.
pub fn configured_dir() -> Option<PathBuf> {
    CONFIGURED_DIR
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// Resolves a folder or executable path the person typed: accepts the client's `data` folder, its
/// install folder (holding `data`), an executable inside it, or the `eastmoney` folder above the
/// versioned install folders.
pub fn resolve_data_dir(path: &Path) -> Option<PathBuf> {
    let text = path.to_string_lossy();
    let trimmed = text.trim().trim_matches('"');
    if trimmed.is_empty() {
        return None;
    }
    let cleaned = PathBuf::from(trimmed);
    if let Some(found) = data_dir_from_install(&cleaned)
        .or_else(|| data_dir_at(cleaned.clone()))
    {
        return Some(found);
    }
    let is_named_folder = cleaned
        .file_name()
        .is_some_and(|name| is_eastmoney_folder_name(&name.to_string_lossy()));
    if is_named_folder {
        return find_data_dir_under(&cleaned, 3);
    }
    None
}

/// The Eastmoney client's `data` folder, if this computer has one.
///
/// Looks at the folder saved from the watchlist menu, `DEGENVIEW_EASTMONEY_DATA`, then finds the
/// client wherever it is installed on this computer: its App Paths / uninstall entries in the
/// registry, the running `mainfree.exe` process, the usual `eastmoney\<version>\data` folders on
/// every drive, and folders named after Eastmoney under program and user directories. A folder
/// counts when it holds one of the market files this module reads.
pub fn client_data_dir() -> Option<PathBuf> {
    if let Some(configured) = configured_dir() {
        if let Some(found) = resolve_data_dir(&configured) {
            return Some(found);
        }
    }
    if let Some(configured) = std::env::var_os(DATA_DIR_ENV) {
        if let Some(found) = resolve_data_dir(Path::new(&configured)) {
            return Some(found);
        }
    }
    #[cfg(windows)]
    if let Some(found) = installed_data_dir() {
        return Some(found);
    }
    scan_common_locations()
}

/// `path` itself or its `data` child, when either looks like the client's data folder.
fn data_dir_at(path: PathBuf) -> Option<PathBuf> {
    if is_client_data_dir(&path) {
        return Some(path);
    }
    let nested = path.join("data");
    if is_client_data_dir(&nested) {
        return Some(nested);
    }
    None
}

/// The data folder belonging to an install directory or an executable inside it.
fn data_dir_from_install(path: &Path) -> Option<PathBuf> {
    let is_executable = path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"));
    let dir = if is_executable || path.is_file() {
        path.parent()?
    } else {
        path
    };
    for candidate in [dir.join("data"), dir.to_path_buf()] {
        if is_client_data_dir(&candidate) {
            return Some(candidate);
        }
    }
    // Some layouts keep the executable in a `bin` folder beside `data`.
    let parent = dir.parent()?;
    for candidate in [parent.join("data"), parent.to_path_buf()] {
        if is_client_data_dir(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(windows)]
fn installed_data_dir() -> Option<PathBuf> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

    const APP_PATHS: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\mainfree.exe";
    const APP_PATHS_WOW: &str =
        r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\App Paths\mainfree.exe";

    let mut paths = Vec::new();
    let mut push = |root, key: &str, value: Option<&str>| {
        if let Some(path) = registry_text(root, key, value).as_deref().and_then(registry_path) {
            paths.push(path);
        }
    };
    push(HKEY_LOCAL_MACHINE, APP_PATHS, None);
    push(HKEY_LOCAL_MACHINE, APP_PATHS_WOW, None);
    for (root, key) in [
        (
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\Eastmoney",
        ),
        (
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\Eastmoney",
        ),
        (
            HKEY_CURRENT_USER,
            r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Eastmoney",
        ),
    ] {
        for value in ["DisplayIcon", "UninstallString", "InstallLocation"] {
            push(root, key, Some(value));
        }
    }
    for path in &paths {
        if let Some(found) = data_dir_from_install(path) {
            return Some(found);
        }
    }
    running_client_data_dir()
}

/// Reads a string value from the registry; `None` reads the key's default value.
#[cfg(windows)]
fn registry_text(
    root: windows_sys::Win32::System::Registry::HKEY,
    key: &str,
    value: Option<&str>,
) -> Option<String> {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{RRF_RT_REG_SZ, RegGetValueW};

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }
    let key = wide(key);
    let value = value.map(wide);
    let value_ptr = value.as_ref().map_or(std::ptr::null(), |value| value.as_ptr());
    let mut size = 0_u32;
    // SAFETY: both strings are NUL-terminated; a null data pointer asks only for the byte size.
    let status = unsafe {
        RegGetValueW(
            root,
            key.as_ptr(),
            value_ptr,
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        )
    };
    if status != ERROR_SUCCESS || size == 0 {
        return None;
    }
    let mut buffer = vec![0_u16; (size as usize).div_ceil(2)];
    let mut size = (buffer.len() * 2) as u32;
    // SAFETY: `buffer` has the byte size the first call asked for.
    let status = unsafe {
        RegGetValueW(
            root,
            key.as_ptr(),
            value_ptr,
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let length = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..length]))
}

/// An executable or folder from a registry value, without quotes, arguments or `,0` icon suffix.
#[cfg(windows)]
fn registry_path(value: &str) -> Option<PathBuf> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let raw = if let Some(rest) = value.strip_prefix('"') {
        rest.split('"').next().unwrap_or(rest)
    } else {
        value.split(',').next().unwrap_or(value).trim()
    };
    (!raw.is_empty()).then(|| PathBuf::from(raw))
}

/// The data folder beside the running Eastmoney client (`mainfree.exe`), when it is open.
#[cfg(windows)]
fn running_client_data_dir() -> Option<PathBuf> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };

    // SAFETY: the snapshot handle is checked and closed; entry is initialized with its size and
    // only read/written by the ToolHelp calls that expect it.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot.is_null() || snapshot == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut found = None;
        if Process32FirstW(snapshot, &mut entry) != 0 {
            loop {
                let name = wide_text(&entry.szExeFile);
                if name.eq_ignore_ascii_case("mainfree.exe") {
                    let process = OpenProcess(
                        PROCESS_QUERY_LIMITED_INFORMATION,
                        0,
                        entry.th32ProcessID,
                    );
                    if !process.is_null() {
                        let mut buffer = vec![0_u16; 32_768];
                        let mut length = buffer.len() as u32;
                        if QueryFullProcessImageNameW(process, 0, buffer.as_mut_ptr(), &mut length)
                            != 0
                        {
                            let path = PathBuf::from(String::from_utf16_lossy(
                                &buffer[..length as usize],
                            ));
                            found = data_dir_from_install(&path);
                        }
                        CloseHandle(process);
                    }
                }
                if found.is_some() || Process32NextW(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snapshot);
        found
    }
}

#[cfg(windows)]
fn wide_text(text: &[u16]) -> String {
    let length = text.iter().position(|&unit| unit == 0).unwrap_or(text.len());
    String::from_utf16_lossy(&text[..length])
}

/// The usual install folders (`<drive>\eastmoney`, program folders, user app folders) and any
/// Eastmoney-named folder one or two levels down a drive or program folder.
fn scan_common_locations() -> Option<PathBuf> {
    let mut roots = Vec::new();
    #[cfg(windows)]
    {
        for letter in b'C'..=b'Z' {
            let drive = PathBuf::from(format!("{}:\\", letter as char));
            if !drive.is_dir() {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&drive) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                if is_eastmoney_folder_name(&entry.file_name().to_string_lossy()) {
                    roots.push(path);
                    continue;
                }
                // A custom program folder may hold the Eastmoney directory (`Program Files\东财`,
                // `软件\eastmoney`), so look at its immediate children's names too.
                let Ok(children) = std::fs::read_dir(&path) else {
                    continue;
                };
                for child in children.flatten() {
                    let child_path = child.path();
                    if child_path.is_dir()
                        && is_eastmoney_folder_name(&child.file_name().to_string_lossy())
                    {
                        roots.push(child_path);
                    }
                }
            }
        }
        for variable in ["LOCALAPPDATA", "APPDATA"] {
            if let Some(base) = std::env::var_os(variable) {
                let base = PathBuf::from(base);
                for relative in [
                    "eastmoney",
                    "Eastmoney",
                    "东方财富",
                    r"Programs\eastmoney",
                    r"Programs\Eastmoney",
                    r"Programs\东方财富",
                ] {
                    roots.push(base.join(relative));
                }
            }
        }
    }
    #[cfg(not(windows))]
    if let Some(base) = std::env::var_os("HOME") {
        roots.push(PathBuf::from(base).join("eastmoney"));
    }
    roots
        .into_iter()
        .find_map(|root| find_data_dir_under(&root, 3))
}

fn is_eastmoney_folder_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("eastmoney") || name.contains("东方财富") || name.contains("东财")
}

/// The client data folder at `root` or within `depth` folder levels below it.
fn find_data_dir_under(root: &Path, depth: usize) -> Option<PathBuf> {
    if !root.is_dir() {
        return None;
    }
    if let Some(found) = data_dir_at(root.to_path_buf()) {
        return Some(found);
    }
    if depth == 0 {
        return None;
    }
    let entries = std::fs::read_dir(root).ok()?;
    let mut children: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    children.sort();
    children
        .into_iter()
        .find_map(|child| find_data_dir_under(&child, depth - 1))
}

/// Whether `dir` looks like the Eastmoney client's `data` folder: it holds at least one of the
/// market files this module reads.
fn is_client_data_dir(dir: &Path) -> bool {
    data_file_in(dir, "BANKUAI", "DayData_BK").is_some()
        || data_file_in(dir, "BANKUAI", "Min1Data_BK").is_some()
        || data_file_in(dir, "BANKUAI", "Min5Data_BK").is_some()
        || data_file_in(dir, "SHANGHAI", "DayData_SH").is_some()
        || data_file_in(dir, "SHANGHAI", "Min5Data_SH").is_some()
        || data_file_in(dir, "SHENZHEN", "DayData_SZ").is_some()
        || data_file_in(dir, "SHENZHEN", "Min5Data_SZ").is_some()
}

/// Syncs `symbols` from the client data folder on this computer. Only Eastmoney sector boards
/// (`BKxxxx`) are considered; other symbols are ignored.
///
/// `force` reads the files and writes the archive even when the file fingerprint and the requested
/// set have not changed. The background fill calls with `false`, so unchanged files cost one
/// metadata check; the manual refresh button calls with `true`.
pub fn sync_boards(symbols: &[String], force: bool) -> SyncReport {
    let Some(dir) = client_data_dir() else {
        return SyncReport {
            error: Some(SyncProblem::ClientDataNotFound),
            ..SyncReport::default()
        };
    };
    sync_boards_in(&dir, symbols, force)
}

/// Reads every market file the Eastmoney desktop client downloaded locally into DegenView's
/// archive, regardless of whether the market is in a watchlist:
///
/// * all Shanghai daily symbols from `SHANGHAI/DayData_SH_V43.dat` (`code.SH`);
/// * all Shenzhen daily symbols from `SHENZHEN/DayData_SZ_V43.dat` (`code.SZ`);
/// * all sector boards from `BANKUAI/DayData_BK_V43.dat` (`BKxxxx`), together with the 5-minute
///   and folded 15/30/60-minute candles for whichever boards are in `Min5Data_BK_V43.dat`.
///
/// A missing or unreadable file is reported in [`FullSyncReport::skipped_files`] and does not stop
/// the other files. An archive write failure stops the run and is returned as `error`.
pub fn sync_all() -> FullSyncReport {
    let Some(dir) = client_data_dir() else {
        return FullSyncReport {
            error: Some(SyncProblem::ClientDataNotFound),
            ..FullSyncReport::default()
        };
    };
    sync_all_in(&dir)
}

/// Same as [`sync_all`], but reads the client-style files from `dir` (for example the local mirror
/// of the files synced from the VPS).
pub fn sync_all_from(dir: &Path) -> FullSyncReport {
    sync_all_in(dir)
}

fn sync_all_in(dir: &Path) -> FullSyncReport {
    let archive = wiring::archive::shared();
    let now = crate::clock::now_ms();
    let mut report = FullSyncReport::default();
    let mut read_errors = Vec::new();
    let mut found_any = false;

    // Stock markets: daily plus 5/15/30/60/120-minute files for every Shanghai and Shenzhen
    // symbol the client downloaded, whether or not it is in a watchlist.
    for (subdir, market, suffix) in [
        ("SHANGHAI", "SH", ".SH"),
        ("SHENZHEN", "SZ", ".SZ"),
    ] {
        for (base, kind) in [
            ("DayData", DatKind::Day),
            ("Min5Data", DatKind::Min5),
            ("Min15Data", DatKind::Min15),
            ("Min30Data", DatKind::Min30),
            ("Min60Data", DatKind::Min60),
            ("Min120Data", DatKind::Min120),
        ] {
            let prefix = format!("{base}_{market}");
            let Some(path) = data_file_in(dir, subdir, &prefix) else {
                report
                    .skipped_files
                    .push(format!("{subdir}/{prefix}_V43.dat"));
                continue;
            };
            found_any = true;
            let Some(dat) =
                open_or_skip(&path, dir, kind, &mut report.skipped_files, &mut read_errors)
            else {
                continue;
            };
            for (code, bars) in dat.all_bars(kind) {
                let Some(symbol) = stock_symbol(&code, suffix) else {
                    continue;
                };
                if kind == DatKind::Day {
                    if let Err(error) = store_daily(archive.as_ref(), &symbol, &bars, now) {
                        return FullSyncReport {
                            error: Some(SyncProblem::Archive(error)),
                            ..report
                        };
                    }
                    report.stock_daily_symbols += 1;
                    report.stock_daily_candles += bars.len();
                } else {
                    if let Err(error) = archive.store(&series(&symbol, kind.length()), &bars, None)
                    {
                        return FullSyncReport {
                            error: Some(SyncProblem::Archive(error.to_string())),
                            ..report
                        };
                    }
                    report.stock_minute_series += 1;
                    report.stock_minute_candles += bars.len();
                }
            }
        }
    }

    // Sector boards: every board the client downloaded, with its 1-minute, 5-minute and daily
    // candles; the 15/30/60-minute bars stay folded from the 5-minute series.
    for (prefix, kind) in [
        ("DayData_BK", DatKind::Day),
        ("Min1Data_BK", DatKind::Min1),
        ("Min5Data_BK", DatKind::Min5),
    ] {
        let Some(path) = data_file_in(dir, "BANKUAI", prefix) else {
            report
                .skipped_files
                .push(format!("BANKUAI/{prefix}_V43.dat"));
            continue;
        };
        found_any = true;
        let Some(dat) = open_or_skip(&path, dir, kind, &mut report.skipped_files, &mut read_errors)
        else {
            continue;
        };
        for (code, bars) in dat.all_bars(kind) {
            if !DataSource::Eastmoney.is_eastmoney_board(&code) {
                continue;
            }
            match kind {
                DatKind::Day => {
                    if let Err(error) = store_daily(archive.as_ref(), &code, &bars, now) {
                        return FullSyncReport {
                            error: Some(SyncProblem::Archive(error)),
                            ..report
                        };
                    }
                    report.board_symbols += 1;
                    report.board_daily_candles += bars.len();
                }
                DatKind::Min1 => {
                    if let Err(error) =
                        archive.store(&series(&code, Timeframe::MINUTE_1), &bars, None)
                    {
                        return FullSyncReport {
                            error: Some(SyncProblem::Archive(error.to_string())),
                            ..report
                        };
                    }
                    report.board_1m_candles += bars.len();
                }
                DatKind::Min5 => match store_minutes(archive.as_ref(), &code, &bars) {
                    Ok((five_minute, folded)) => {
                        report.board_5m_candles += five_minute;
                        report.board_folded_candles += folded;
                    }
                    Err(error) => {
                        return FullSyncReport {
                            error: Some(SyncProblem::Archive(error)),
                            ..report
                        };
                    }
                },
                _ => {}
            }
        }
    }

    if !found_any {
        report.error = Some(SyncProblem::ClientDataNotFound);
    } else if report.stock_daily_symbols == 0
        && report.stock_minute_series == 0
        && report.board_symbols == 0
        && report.board_1m_candles == 0
        && report.board_5m_candles == 0
        && !read_errors.is_empty()
    {
        report.error = Some(SyncProblem::Read(read_errors.join("; ")));
    }
    report
}

fn open_or_skip(
    path: &Path,
    dir: &Path,
    kind: DatKind,
    skipped: &mut Vec<String>,
    read_errors: &mut Vec<String>,
) -> Option<ClientDat> {
    match ClientDat::open(path, kind) {
        Ok(dat) => Some(dat),
        Err(error) => {
            skipped.push(file_label(path, dir));
            read_errors.push(error);
            None
        }
    }
}

/// A six-digit Shanghai or Shenzhen code with its market suffix; any other code in a directory
/// entry is ignored.
fn stock_symbol(code: &str, suffix: &str) -> Option<String> {
    if code.len() == 6 && code.bytes().all(|byte| byte.is_ascii_digit()) {
        Some(format!("{code}{suffix}"))
    } else {
        None
    }
}

fn file_label(path: &Path, dir: &Path) -> String {
    path.strip_prefix(dir)
        .map(|relative| relative.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| path.display().to_string())
}

fn store_daily(
    archive: &dyn CandleArchive,
    symbol: &str,
    bars: &[Kline],
    now: i64,
) -> Result<(), String> {
    if bars.is_empty() {
        return Ok(());
    }
    let coverage = Coverage {
        start_ms: bars[0].open_time,
        end_ms: now.max(bars[bars.len() - 1].close_time),
    };
    archive
        .store(&series(symbol, Timeframe::DAY_1), bars, Some(coverage))
        .map_err(|error| error.to_string())
}

/// Stores the 5-minute bars and the 15/30/60-minute bars folded from them; returns the number of
/// stored 5-minute bars and the total number of stored folded bars.
fn store_minutes(
    archive: &dyn CandleArchive,
    symbol: &str,
    minutes: &[Kline],
) -> Result<(usize, usize), String> {
    archive
        .store(&series(symbol, Timeframe::MINUTE_5), minutes, None)
        .map_err(|error| error.to_string())?;
    let mut folded_total = 0;
    for (group, length) in [
        (3, Timeframe::MINUTE_15),
        (6, Timeframe::MINUTE_30),
        (12, Timeframe::HOUR_1),
    ] {
        let folded = fold_five_minute(minutes, group);
        if folded.is_empty() {
            continue;
        }
        archive
            .store(&series(symbol, length), &folded, None)
            .map_err(|error| error.to_string())?;
        folded_total += folded.len();
    }
    Ok((minutes.len(), folded_total))
}

fn sync_boards_in(dir: &Path, symbols: &[String], force: bool) -> SyncReport {
    let mut seen = HashSet::new();
    let symbols: Vec<String> = symbols
        .iter()
        .filter(|symbol| DataSource::Eastmoney.is_eastmoney_board(symbol))
        .filter(|symbol| seen.insert((*symbol).clone()))
        .cloned()
        .collect();
    if symbols.is_empty() {
        return SyncReport::default();
    }

    let day_path = data_file_in(dir, "BANKUAI", "DayData_BK");
    let min_path = data_file_in(dir, "BANKUAI", "Min5Data_BK");
    if day_path.is_none() && min_path.is_none() {
        return SyncReport {
            error: Some(SyncProblem::ClientDataNotFound),
            ..SyncReport::default()
        };
    }
    let fingerprint = Fingerprint {
        day: day_path.as_deref().and_then(file_stamp),
        min5: min_path.as_deref().and_then(file_stamp),
    };

    if !force {
        let cache = CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if cache.fingerprint.as_ref() == Some(&fingerprint)
            && symbols
                .iter()
                .all(|symbol| cache.statuses.contains_key(symbol))
        {
            return report_from_statuses(&symbols, &cache.statuses);
        }
    }

    let Some(day_path) = day_path else {
        return SyncReport {
            error: Some(SyncProblem::ClientDataNotFound),
            ..SyncReport::default()
        };
    };
    let day = match ClientDat::open(&day_path, DatKind::Day) {
        Ok(dat) => dat,
        Err(error) => {
            return SyncReport {
                error: Some(SyncProblem::Read(error)),
                ..SyncReport::default()
            };
        }
    };
    // Minute data is optional: a board can be downloaded for days only.
    let min5 = match min_path {
        Some(path) => match ClientDat::open(&path, DatKind::Min5) {
            Ok(dat) => Some(dat),
            Err(error) => {
                return SyncReport {
                    error: Some(SyncProblem::Read(error)),
                    ..SyncReport::default()
                };
            }
        },
        None => None,
    };

    let archive = wiring::archive::shared();
    let now = crate::clock::now_ms();
    let mut boards = Vec::new();
    let mut missing = Vec::new();
    for symbol in &symbols {
        let daily = day.bars(symbol, DatKind::Day).unwrap_or_default();
        let minutes = min5
            .as_ref()
            .and_then(|dat| dat.bars(symbol, DatKind::Min5))
            .unwrap_or_default();
        if daily.is_empty() && minutes.is_empty() {
            missing.push(symbol.clone());
            continue;
        }
        let mut result = BoardSync {
            symbol: symbol.clone(),
            daily: daily.len(),
            minute_5m: minutes.len(),
            minute_15m: 0,
            minute_30m: 0,
            minute_1h: 0,
        };
        if !daily.is_empty() {
            let coverage = Coverage {
                start_ms: daily[0].open_time,
                end_ms: now.max(daily[daily.len() - 1].close_time),
            };
            if let Err(error) = archive.store(
                &series(symbol, Timeframe::DAY_1),
                &daily,
                Some(coverage),
            ) {
                return SyncReport {
                    boards,
                    missing,
                    error: Some(SyncProblem::Archive(error.to_string())),
                };
            }
        }
        if !minutes.is_empty() {
            if let Err(error) =
                archive.store(&series(symbol, Timeframe::MINUTE_5), &minutes, None)
            {
                return SyncReport {
                    boards,
                    missing,
                    error: Some(SyncProblem::Archive(error.to_string())),
                };
            }
            for (group, length) in [
                (3, Timeframe::MINUTE_15),
                (6, Timeframe::MINUTE_30),
                (12, Timeframe::HOUR_1),
            ] {
                let folded = fold_five_minute(&minutes, group);
                if folded.is_empty() {
                    continue;
                }
                if let Err(error) = archive.store(&series(symbol, length), &folded, None) {
                    return SyncReport {
                        boards,
                        missing,
                        error: Some(SyncProblem::Archive(error.to_string())),
                    };
                }
                match length {
                    Timeframe::MINUTE_15 => result.minute_15m = folded.len(),
                    Timeframe::MINUTE_30 => result.minute_30m = folded.len(),
                    Timeframe::HOUR_1 => result.minute_1h = folded.len(),
                    _ => {}
                }
            }
        }
        boards.push(result);
    }

    let report = SyncReport {
        boards,
        missing,
        error: None,
    };
    {
        let mut cache = CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if cache.fingerprint.as_ref() != Some(&fingerprint) {
            cache.statuses.clear();
            cache.fingerprint = Some(fingerprint);
        }
        for board in &report.boards {
            cache
                .statuses
                .insert(board.symbol.clone(), Some(board.clone()));
        }
        for symbol in &report.missing {
            cache.statuses.insert(symbol.clone(), None);
        }
    }
    report
}

fn report_from_statuses(
    symbols: &[String],
    statuses: &HashMap<String, Option<BoardSync>>,
) -> SyncReport {
    let mut report = SyncReport::default();
    for symbol in symbols {
        match statuses.get(symbol) {
            Some(Some(board)) if board.has_data() => report.boards.push(board.clone()),
            _ => report.missing.push(symbol.clone()),
        }
    }
    report
}

fn series(symbol: &str, length: Timeframe) -> Series {
    Series {
        source: DataSource::Eastmoney,
        symbol: symbol.to_owned(),
        length,
    }
}

/// The client's file for `prefix` under `dir/subdir`, preferring the V43 name and falling back to
/// any versioned file with the same prefix.
fn data_file_in(dir: &Path, subdir: &str, prefix: &str) -> Option<PathBuf> {
    let folder = dir.join(subdir);
    let preferred = folder.join(format!("{prefix}_V43.dat"));
    if preferred.is_file() {
        return Some(preferred);
    }
    let entries = std::fs::read_dir(&folder).ok()?;
    let mut names: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        name.starts_with(prefix) && name.to_ascii_lowercase().ends_with(".dat")
                    })
        })
        .collect();
    names.sort();
    names.pop()
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified_nanos = metadata
        .modified()
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos());
    Some(FileStamp {
        path: path.to_path_buf(),
        len: metadata.len(),
        modified_nanos,
    })
}

/// One client `.dat` file held in memory.
struct ClientDat {
    bytes: Vec<u8>,
    kind: DatKind,
    entries: usize,
    blocks: usize,
    data_start: usize,
}

impl ClientDat {
    fn open(path: &Path, kind: DatKind) -> Result<Self, String> {
        let bytes = std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
        let header = parse_header(&bytes).map_err(|error| format!("{}: {error}", path.display()))?;
        Ok(Self {
            bytes,
            kind,
            entries: header.entries,
            blocks: header.blocks,
            data_start: header.data_start,
        })
    }

    /// The bars for `code`, oldest first, or `None` when the code is not in this file.
    fn bars(&self, code: &str, kind: DatKind) -> Option<Vec<Kline>> {
        if kind != self.kind || self.entries == 0 || self.blocks == 0 {
            return None;
        }
        let entry = self.find_entry(code)?;
        Some(self.decode(&entry, kind))
    }

    /// Every code in this file with its bars, in directory order.
    fn all_bars(&self, kind: DatKind) -> Vec<(String, Vec<Kline>)> {
        if kind != self.kind || self.entries == 0 || self.blocks == 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        for index in 0..self.entries {
            let Some((code, entry)) = self.entry_at(index) else {
                continue;
            };
            let bars = self.decode(&entry, kind);
            if !bars.is_empty() {
                out.push((code, bars));
            }
        }
        out
    }

    fn find_entry(&self, code: &str) -> Option<DatEntry> {
        for index in 0..self.entries {
            let Some((found, entry)) = self.entry_at(index) else {
                continue;
            };
            if found == code {
                return Some(entry);
            }
        }
        None
    }

    fn entry_at(&self, index: usize) -> Option<(String, DatEntry)> {
        let offset = HEADER_BYTES.checked_add(index.checked_mul(ENTRY_BYTES)?)?;
        let raw = self.bytes.get(offset..offset + ENTRY_BYTES)?;
        let end = raw[..ENTRY_CODE_BYTES]
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(ENTRY_CODE_BYTES);
        let code = std::str::from_utf8(&raw[..end]).ok()?.to_owned();
        let declared = i32_at(&self.bytes, offset + ENTRY_COUNT_OFFSET)?;
        if declared < 0 {
            return None;
        }
        let mut blocks = Vec::new();
        for slot in 0..ENTRY_BLOCK_CAPACITY {
            let block = i32_at(&self.bytes, offset + ENTRY_BLOCKS_OFFSET + slot * 4)?;
            if block == -1 {
                break;
            }
            if block < 0 || block as usize >= self.blocks {
                return None;
            }
            blocks.push(block as usize);
        }
        Some((
            code,
            DatEntry {
                declared: declared as usize,
                blocks,
            },
        ))
    }

    fn decode(&self, entry: &DatEntry, kind: DatKind) -> Vec<Kline> {
        let block_bytes = RECORDS_PER_BLOCK * RECORD_BYTES;
        let mut bars = Vec::with_capacity(entry.declared.min(100_000));
        'blocks: for &block in &entry.blocks {
            let Some(block_start) = block
                .checked_mul(block_bytes)
                .and_then(|offset| self.data_start.checked_add(offset))
            else {
                break;
            };
            for record in 0..RECORDS_PER_BLOCK {
                let offset = block_start + record * RECORD_BYTES;
                let (Some(date), Some(time)) = (
                    i32_at(&self.bytes, offset),
                    i32_at(&self.bytes, offset + 4),
                ) else {
                    break 'blocks;
                };
                if date <= 0 {
                    continue;
                }
                let (
                    Some(open),
                    Some(close),
                    Some(high),
                    Some(low),
                    Some(volume),
                ) = (
                    f32_at(&self.bytes, offset + 8),
                    f32_at(&self.bytes, offset + 12),
                    f32_at(&self.bytes, offset + 16),
                    f32_at(&self.bytes, offset + 20),
                    i32_at(&self.bytes, offset + 24),
                )
                else {
                    break 'blocks;
                };
                let Some((open_time, close_time)) = bar_times(date, time, kind) else {
                    continue;
                };
                let open = f64::from(open);
                let close = f64::from(close);
                let high = f64::from(high);
                let low = f64::from(low);
                if !open.is_finite()
                    || !close.is_finite()
                    || !high.is_finite()
                    || !low.is_finite()
                    || open <= 0.0
                    || close <= 0.0
                    || high <= 0.0
                    || low <= 0.0
                    || high < low
                {
                    continue;
                }
                bars.push(Kline {
                    open_time,
                    close_time,
                    open,
                    high,
                    low,
                    close,
                    volume: f64::from(volume.max(0)) * 100.0,
                });
                if entry.declared > 0 && bars.len() >= entry.declared {
                    break 'blocks;
                }
            }
        }
        bars.sort_by_key(|bar| bar.open_time);
        bars.dedup_by_key(|bar| bar.open_time);
        bars
    }
}

struct DatEntry {
    declared: usize,
    blocks: Vec<usize>,
}

struct Header {
    entries: usize,
    blocks: usize,
    data_start: usize,
}

fn parse_header(bytes: &[u8]) -> Result<Header, String> {
    if bytes.len() < HEADER_BYTES {
        return Err("file is shorter than its header".to_owned());
    }
    // The client writes 3 for day-style files and 4 for most minute files, but the minute periods
    // do not follow that split (15/30-minute files use 4 while 60/120-minute files use 3). The
    // record layout is the same either way; the caller knows which period it asked for.
    let actual_kind = i32_at(bytes, 4).ok_or_else(|| "missing header kind".to_owned())?;
    if actual_kind != KIND_DAY && actual_kind != KIND_MIN5 {
        return Err(format!("unexpected file kind {actual_kind}"));
    }
    let entries = positive_i32(bytes, 8, "code count")?;
    let blocks = positive_i32(bytes, 12, "block count")?;
    let records_per_block = positive_i32(bytes, 16, "records per block")?;
    if records_per_block != RECORDS_PER_BLOCK {
        return Err(format!(
            "unsupported records per block {records_per_block} (expected {RECORDS_PER_BLOCK})"
        ));
    }
    let data_bytes = blocks
        .checked_mul(RECORDS_PER_BLOCK)
        .and_then(|count| count.checked_mul(RECORD_BYTES))
        .ok_or_else(|| "data size overflows".to_owned())?;
    let data_start = bytes
        .len()
        .checked_sub(data_bytes)
        .ok_or_else(|| "file is shorter than its declared blocks".to_owned())?;
    let directory_end = entries
        .checked_mul(ENTRY_BYTES)
        .and_then(|size| size.checked_add(HEADER_BYTES))
        .ok_or_else(|| "directory size overflows".to_owned())?;
    if directory_end > data_start {
        return Err("directory overlaps the data blocks".to_owned());
    }
    Ok(Header {
        entries,
        blocks,
        data_start,
    })
}

fn positive_i32(bytes: &[u8], offset: usize, name: &str) -> Result<usize, String> {
    let value = i32_at(bytes, offset).ok_or_else(|| format!("missing {name}"))?;
    if value < 0 {
        return Err(format!("negative {name} {value}"));
    }
    Ok(value as usize)
}

fn i32_at(bytes: &[u8], offset: usize) -> Option<i32> {
    let raw = bytes.get(offset..offset.checked_add(4)?)?;
    Some(i32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
}

fn f32_at(bytes: &[u8], offset: usize) -> Option<f32> {
    let raw = bytes.get(offset..offset.checked_add(4)?)?;
    Some(f32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
}

/// The archive's open and close times for a client record, in UTC milliseconds. The client writes
/// Shanghai wall-clock dates and times; a minute record's time is the bar's end.
fn bar_times(date: i32, time: i32, kind: DatKind) -> Option<(i64, i64)> {
    if date <= 0 {
        return None;
    }
    let year = i64::from(date / 10_000);
    let month = i64::from((date / 100) % 100);
    let day = i64::from(date % 100);
    if !(1980..=2200).contains(&year) || !valid_date(year, month, day) {
        return None;
    }
    let day_start = days_from_civil(year, month, day) * DAY_MS - CHINA_OFFSET_MS;
    match kind.minutes() {
        None => Some((day_start, day_start + DAY_MS - 1)),
        Some(minutes) => {
            let hour = i64::from(time / 10_000);
            let minute = i64::from((time / 100) % 100);
            let second = i64::from(time % 100);
            if !(0..24).contains(&hour) || !(0..60).contains(&minute) || !(0..60).contains(&second) {
                return None;
            }
            let end = day_start + hour * 3_600_000 + minute * MINUTE_MS + second * 1_000;
            let bar_ms = minutes * MINUTE_MS;
            let open_time = end - bar_ms;
            Some((open_time, open_time + bar_ms - 1))
        }
    }
}

fn valid_date(year: i64, month: i64, day: i64) -> bool {
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    (1..=days).contains(&day)
}

/// Days from 1970-01-01 to a civil date (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Folds contiguous 5-minute bars into `group`-bar bars (3 for 15m, 6 for 30m, 12 for 1h). A run
/// breaks at lunch, overnight and any missing bar, so a folded bar never straddles sessions.
fn fold_five_minute(bars: &[Kline], group: usize) -> Vec<Kline> {
    if group == 0 || bars.is_empty() {
        return Vec::new();
    }
    let mut folded = Vec::new();
    let mut run_start = 0;
    while run_start < bars.len() {
        let mut run_end = run_start + 1;
        while run_end < bars.len()
            && bars[run_end].open_time == bars[run_end - 1].open_time + FIVE_MINUTES_MS
        {
            run_end += 1;
        }
        let mut start = run_start;
        while start + group <= run_end {
            let slice = &bars[start..start + group];
            let first = &slice[0];
            let last = &slice[group - 1];
            let mut high = f64::NEG_INFINITY;
            let mut low = f64::INFINITY;
            let mut volume = 0.0;
            for bar in slice {
                high = high.max(bar.high);
                low = low.min(bar.low);
                volume += bar.volume;
            }
            folded.push(Kline {
                open_time: first.open_time,
                close_time: last.close_time,
                open: first.open,
                high,
                low,
                close: last.close,
                volume,
            });
            start += group;
        }
        run_start = run_end;
    }
    folded
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_i32(bytes: &mut [u8], offset: usize, value: i32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn put_f32(bytes: &mut [u8], offset: usize, value: f32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    /// A smallest legal client file with one code and `records` records in one block.
    fn synthetic_dat(
        kind: DatKind,
        code: &str,
        records: &[(i32, i32, f32, f32, f32, f32, i32)],
    ) -> Vec<u8> {
        let entries = 1usize;
        let blocks = 1usize;
        let data_start = HEADER_BYTES + entries * ENTRY_BYTES;
        let mut bytes = vec![0u8; data_start + blocks * RECORDS_PER_BLOCK * RECORD_BYTES];
        put_i32(&mut bytes, 0, 1);
        put_i32(&mut bytes, 4, kind.header_kind());
        put_i32(&mut bytes, 8, entries as i32);
        put_i32(&mut bytes, 12, blocks as i32);
        put_i32(&mut bytes, 16, RECORDS_PER_BLOCK as i32);
        let raw = code.as_bytes();
        bytes[HEADER_BYTES..HEADER_BYTES + raw.len()].copy_from_slice(raw);
        put_i32(&mut bytes, HEADER_BYTES + ENTRY_COUNT_OFFSET, records.len() as i32);
        put_i32(&mut bytes, HEADER_BYTES + ENTRY_BLOCKS_OFFSET, 0);
        put_i32(&mut bytes, HEADER_BYTES + ENTRY_BLOCKS_OFFSET + 4, -1);
        for (index, &(date, time, open, close, high, low, volume)) in records.iter().enumerate() {
            let offset = data_start + index * RECORD_BYTES;
            put_i32(&mut bytes, offset, date);
            put_i32(&mut bytes, offset + 4, time);
            put_f32(&mut bytes, offset + 8, open);
            put_f32(&mut bytes, offset + 12, close);
            put_f32(&mut bytes, offset + 16, high);
            put_f32(&mut bytes, offset + 20, low);
            put_i32(&mut bytes, offset + 24, volume);
        }
        bytes
    }

    #[test]
    fn a_daily_record_reads_its_fields_as_shanghai_midnight() {
        let bytes = synthetic_dat(
            DatKind::Day,
            "BK1222",
            &[(20261224, 0, 3389.0, 3397.0, 3430.0, 3343.0, 9_047_807)],
        );
        let dat = ClientDat::open_bytes(&bytes, DatKind::Day).unwrap();
        let bars = dat.bars("BK1222", DatKind::Day).unwrap();
        assert_eq!(bars.len(), 1);
        let bar = &bars[0];
        assert_eq!(bar.open, 3389.0);
        assert_eq!(bar.close, 3397.0);
        assert_eq!(bar.high, 3430.0);
        assert_eq!(bar.low, 3343.0);
        assert_eq!(bar.volume, 904_780_700.0);
        // 2026-12-24 00:00 in Shanghai is 2026-12-23 16:00 UTC.
        assert_eq!(bar.open_time, days_from_civil(2026, 12, 24) * DAY_MS - CHINA_OFFSET_MS);
        assert_eq!(bar.close_time - bar.open_time, DAY_MS - 1);
        assert!(dat.bars("BK9999", DatKind::Day).is_none());
    }

    #[test]
    fn a_five_minute_record_ends_at_its_time_and_starts_five_minutes_earlier() {
        let bytes = synthetic_dat(
            DatKind::Min5,
            "BK1222",
            &[(20260611, 93500, 3518.0, 3438.0, 3518.0, 3437.0, 1_085_611)],
        );
        let dat = ClientDat::open_bytes(&bytes, DatKind::Min5).unwrap();
        let bars = dat.bars("BK1222", DatKind::Min5).unwrap();
        let bar = &bars[0];
        let midnight = days_from_civil(2026, 6, 11) * DAY_MS - CHINA_OFFSET_MS;
        let expected_open = midnight + 9 * 3_600_000 + 30 * MINUTE_MS;
        assert_eq!(bar.open_time, expected_open);
        assert_eq!(bar.close_time, expected_open + FIVE_MINUTES_MS - 1);
        assert_eq!(bar.open, 3518.0);
        assert_eq!(bar.volume, 108_561_100.0);
    }

    #[test]
    fn folding_stops_at_the_lunch_break_and_keeps_volume_and_extremes() {
        // 24 morning bars followed by 24 afternoon bars, like a real trading day.
        let mut bars = Vec::new();
        let day = days_from_civil(2026, 6, 11) * DAY_MS - CHINA_OFFSET_MS;
        for index in 0..48 {
            let start = if index < 24 {
                day + 9 * 3_600_000 + 30 * MINUTE_MS + index as i64 * FIVE_MINUTES_MS
            } else {
                day + 13 * 3_600_000 + (index as i64 - 24) * FIVE_MINUTES_MS
            };
            let price = 100.0 + index as f64;
            bars.push(Kline {
                open_time: start,
                close_time: start + FIVE_MINUTES_MS - 1,
                open: price,
                high: price + 1.0,
                low: price - 1.0,
                close: price + 0.5,
                volume: 10.0,
            });
        }
        let fifteen = fold_five_minute(&bars, 3);
        let thirty = fold_five_minute(&bars, 6);
        let hour = fold_five_minute(&bars, 12);
        assert_eq!((fifteen.len(), thirty.len(), hour.len()), (16, 8, 4));
        // The first 15m bar covers 09:30-09:45 Shanghai; the last covers 14:45-15:00.
        assert_eq!(fifteen[0].open_time, bars[0].open_time);
        assert_eq!(fifteen[0].close_time, bars[2].close_time);
        assert_eq!(fifteen[15].open_time, bars[45].open_time);
        assert_eq!(fifteen[15].close_time, bars[47].close_time);
        assert_eq!(fifteen[0].open, 100.0);
        assert_eq!(fifteen[0].close, 102.5);
        assert_eq!(fifteen[0].high, 103.0);
        assert_eq!(fifteen[0].low, 99.0);
        assert_eq!(fifteen[0].volume, 30.0);
    }

    #[test]
    fn timestamp_conversion_matches_known_dates() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 1, 1), 10957);
        let (open, close) = bar_times(20100104, 0, DatKind::Day).unwrap();
        assert_eq!(open, 1_262_534_400_000);
        assert_eq!(close - open, DAY_MS - 1);
        assert!(bar_times(0, 0, DatKind::Day).is_none());
        assert!(bar_times(20260230, 0, DatKind::Day).is_none());
        assert!(bar_times(20260611, 130000, DatKind::Min5).is_some());
        // A 120-minute bar stamped 11:30 covers 09:30–11:30 Shanghai.
        let (open, close) = bar_times(20260605, 113000, DatKind::Min120).unwrap();
        assert_eq!(close - open, 120 * MINUTE_MS - 1);
        let day_start = days_from_civil(2026, 6, 5) * DAY_MS - CHINA_OFFSET_MS;
        assert_eq!(open, day_start + 9 * 3_600_000 + 30 * MINUTE_MS);
        // A 1-minute bar stamped 09:31 covers 09:30–09:31.
        let (open, close) = bar_times(20261125, 93100, DatKind::Min1).unwrap();
        let day_start = days_from_civil(2026, 11, 25) * DAY_MS - CHINA_OFFSET_MS;
        assert_eq!(open, day_start + 9 * 3_600_000 + 30 * MINUTE_MS);
        assert_eq!(close, open + MINUTE_MS - 1);
    }

    #[test]
    fn a_board_in_the_real_client_files_syncs_when_asked() {
        let Some(dir) = std::env::var_os("DEGENVIEW_TEST_EASTMONEY_DATA") else {
            return;
        };
        let report = sync_boards_in(Path::new(&dir), &["BK1222".to_owned()], true);
        assert_eq!(report.error, None);
        assert_eq!(report.missing, Vec::<String>::new());
        let board = report.boards.first().expect("BK1222 is in the client files");
        assert!(board.daily > 4_000, "{board:?}");
        assert!(board.minute_5m > 6_000, "{board:?}");
        assert_eq!(board.minute_15m, board.minute_5m / 3);
        assert_eq!(board.minute_30m, board.minute_5m / 6);
        assert_eq!(board.minute_1h, board.minute_5m / 12);
        let archive = wiring::archive::shared();
        let daily = archive
            .candles(&series("BK1222", Timeframe::DAY_1), i64::MIN, i64::MAX, usize::MAX)
            .unwrap();
        assert_eq!(daily.len(), board.daily);
        assert_eq!(daily.last().unwrap().volume, 904_780_700.0);
    }

    #[test]
    fn every_market_in_the_real_client_files_syncs_when_asked() {
        let Some(dir) = std::env::var_os("DEGENVIEW_TEST_EASTMONEY_DATA") else {
            return;
        };
        let report = sync_all_in(Path::new(&dir));
        assert_eq!(report.error, None, "{report:?}");
        assert!(report.stock_daily_symbols >= 190, "{report:?}");
        assert!(report.stock_daily_candles > 400_000, "{report:?}");
        assert!(report.stock_minute_series >= 12, "{report:?}");
        assert!(report.stock_minute_candles > 70_000, "{report:?}");
        assert!(report.board_symbols >= 20, "{report:?}");
        assert!(report.board_1m_candles >= 5_000, "{report:?}");
        assert!(report.board_5m_candles >= 6_000, "{report:?}");
        assert!(report.board_folded_candles > 10_000, "{report:?}");
        let archive = wiring::archive::shared();
        // Symbols that are not in a watchlist come in too, across every requested timeframe.
        for (symbol, length) in [
            ("601857.SH", Timeframe::DAY_1),
            ("000768.SZ", Timeframe::DAY_1),
            ("603237.SH", Timeframe::MINUTE_15),
            ("600415.SH", Timeframe::MINUTE_30),
            ("600403.SH", Timeframe::HOUR_1),
            ("600403.SH", Timeframe::HOUR_2),
            ("300204.SZ", Timeframe::MINUTE_5),
            ("920162.SZ", Timeframe::MINUTE_15),
            ("BK1222", Timeframe::MINUTE_1),
            ("BK1222", Timeframe::MINUTE_5),
            ("BK1222", Timeframe::HOUR_1),
        ] {
            let bars = archive
                .candles(&series(symbol, length), i64::MIN, i64::MAX, usize::MAX)
                .unwrap();
            assert!(!bars.is_empty(), "{symbol} {}", length.label());
        }
    }
}

#[cfg(test)]
impl ClientDat {
    fn open_bytes(bytes: &[u8], kind: DatKind) -> Result<Self, String> {
        let header = parse_header(bytes)?;
        Ok(Self {
            bytes: bytes.to_vec(),
            kind,
            entries: header.entries,
            blocks: header.blocks,
            data_start: header.data_start,
        })
    }
}