//! Sign-in-backed watchlist sync.
//!
//! Eastmoney's web watchlist is fetched with the cookies from a dedicated, persistent Edge profile
//! that DegenView opens for the user. The user signs in once in the browser window; the worker
//! notices the session cookies, calls Eastmoney's own watchlist API, and hands the list back to the
//! app. No code is pasted and no password ever passes through DegenView.

use crate::model::watchlist::text::market_item;
use crate::model::watchlist::WatchlistInstrument;
use crate::service::net::http::{self, Retry};
use crate::service::notify::Notify;
use crate::service::work_queue::{self, Pending};
use degenview_market_core::DataSource;
use ring::aead;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::{Duration, Instant};

/// The name of the list synced from the user's Eastmoney account.
pub const EASTMONEY_LIST_NAME: &str = "东方财富自选";

const APPKEY: &str = "0662e432f7122819ba29471b48f248e9";
const GROUPS_URL: &str =
    "https://myfavor.eastmoney.com/v4/webouter/ggdefstkindexinfos?appkey=0662e432f7122819ba29471b48f248e9&g=1";
const STOCKS_URL: &str = "https://myfavor.eastmoney.com/v4/webouter/gstkinfos?appkey=0662e432f7122819ba29471b48f248e9&g=";
const INDUSTRY_URL: &str = "https://datacenter-web.eastmoney.com/api/data/v1/get";
const LOGIN_URL: &str = "https://quote.eastmoney.com/zixuan/";
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0";
const WAIT: Duration = Duration::from_secs(10 * 60);
const POLL: Duration = Duration::from_millis(900);

/// One industry-board section of a synced watchlist.
#[derive(Clone, Debug, PartialEq)]
pub struct EastmoneySection {
    pub name: String,
    pub items: Vec<WatchlistInstrument>,
}

/// The stocks read from the account, in watchlist order, plus the same stocks grouped by their
/// Eastmoney industry board.
#[derive(Clone, Debug, PartialEq)]
pub struct EastmoneySync {
    pub items: Vec<WatchlistInstrument>,
    pub sections: Vec<EastmoneySection>,
    pub groups: usize,
}

#[derive(Clone, Debug, thiserror::Error)]
pub enum SyncError {
    #[error("no edge")]
    BrowserMissing,
    #[error("browser did not start: {0}")]
    BrowserLaunch(String),
    #[error("not signed in")]
    NotSignedIn,
    #[error("cookies: {0}")]
    Cookies(String),
    #[error("network: {0}")]
    Network(String),
    #[error("response: {0}")]
    Response(String),
    #[error("empty")]
    Empty,
}

/// Opens the Eastmoney sign-in window and waits on a worker for a signed-in session. The browser
/// profile is persistent, so after the first sign-in later syncs reuse the saved session.
pub fn start_eastmoney(notify: Option<Notify>) -> Pending<Result<EastmoneySync, SyncError>> {
    work_queue::WATCHLIST_SYNC.start(notify, || sync_eastmoney())
}

fn sync_eastmoney() -> Result<EastmoneySync, SyncError> {
    let profile = browser_profile()?;
    // A previous sign-in keeps the dedicated browser profile logged in. Reuse that session
    // directly so later syncs do not need a browser window at all; fall back to the sign-in window
    // when the saved session has expired.
    if let Ok(cookie) = read_eastmoney_cookie_header(&profile)
        && !cookie.is_empty()
    {
        match fetch_eastmoney(&cookie) {
            Ok(sync) => return Ok(sync),
            Err(SyncError::NotSignedIn | SyncError::Empty) => {}
            Err(error) => return Err(error),
        }
    }
    std::fs::create_dir_all(&profile)
        .map_err(|error| SyncError::BrowserLaunch(error.to_string()))?;
    let edge = edge_path().ok_or(SyncError::BrowserMissing)?;
    let mut child = launch_edge(&edge, &profile)?;
    let child_id = child.id();
    let deadline = Instant::now() + WAIT;
    let mut window_seen = false;
    let mut child_gone_since: Option<Instant> = None;
    loop {
        if Instant::now() >= deadline {
            kill_browser_tree(&mut child);
            return Err(SyncError::NotSignedIn);
        }
        // Edge keeps the cookie database exclusively locked while its window is open. Wait for
        // the user to finish signing in and close the window, clean up Edge's remaining background
        // processes, then read the now-unlocked profile and sync automatically.
        if has_visible_window(child_id) {
            window_seen = true;
        } else if window_seen {
            kill_browser_tree(&mut child);
            std::thread::sleep(Duration::from_millis(350));
            if let Ok(cookie) = read_eastmoney_cookie_header(&profile)
                && !cookie.is_empty()
            {
                return fetch_eastmoney(&cookie);
            }
            return Err(SyncError::NotSignedIn);
        }
        match child.try_wait() {
            Ok(Some(_)) => {
                let seen = *child_gone_since.get_or_insert_with(Instant::now);
                if seen.elapsed() > Duration::from_secs(4) {
                    if let Ok(cookie) = read_eastmoney_cookie_header(&profile)
                        && !cookie.is_empty()
                    {
                        return fetch_eastmoney(&cookie);
                    }
                    return Err(SyncError::NotSignedIn);
                }
            }
            _ => child_gone_since = None,
        }
        std::thread::sleep(POLL);
    }
}

fn kill_browser_tree(child: &mut Child) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(windows)]
fn has_visible_window(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::core::BOOL;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsWindowVisible,
    };
    struct Search {
        pid: u32,
        found: bool,
    }
    unsafe extern "system" fn visit(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` is the `Search` pointer passed by `has_visible_window` below.
        let search = unsafe { &mut *(lparam as *mut Search) };
        let mut owner = 0u32;
        // SAFETY: `hwnd` came from EnumWindows.
        unsafe { GetWindowThreadProcessId(hwnd, &mut owner) };
        // SAFETY: as above.
        if owner == search.pid && unsafe { IsWindowVisible(hwnd) } != 0 {
            search.found = true;
            return 0;
        }
        1
    }
    let mut search = Search { pid, found: false };
    // SAFETY: the callback only touches the live `search` pointer.
    unsafe {
        EnumWindows(
            Some(visit),
            &mut search as *mut Search as LPARAM,
        );
    }
    search.found
}

#[cfg(not(windows))]
fn has_visible_window(_pid: u32) -> bool {
    true
}

fn browser_profile() -> Result<PathBuf, SyncError> {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .ok_or_else(|| SyncError::BrowserLaunch("no app data folder".to_owned()))?;
    Ok(base
        .join("es.nico.degenview")
        .join("watchlist-browser")
        .join("eastmoney"))
}

fn edge_path() -> Option<PathBuf> {
    let roots = [
        std::env::var_os("ProgramFiles(x86)"),
        std::env::var_os("ProgramFiles"),
        std::env::var_os("LOCALAPPDATA"),
    ];
    roots.into_iter().flatten().find_map(|root| {
        let path = PathBuf::from(root)
            .join("Microsoft")
            .join("Edge")
            .join("Application")
            .join("msedge.exe");
        path.is_file().then_some(path)
    })
}

fn launch_edge(edge: &Path, profile: &Path) -> Result<Child, SyncError> {
    let mut command = std::process::Command::new(edge);
    command
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-background-mode")
        .arg("--no-service-autorun")
        .arg("--disable-background-networking")
        .arg("--disable-features=msEdgeFirstRunExperience")
        .arg(format!("--app={LOGIN_URL}"))
        .arg("--new-window");
    command
        .spawn()
        .map_err(|error| SyncError::BrowserLaunch(error.to_string()))
}

fn fetch_eastmoney(cookie: &str) -> Result<EastmoneySync, SyncError> {
    let groups_value = get_json(GROUPS_URL, cookie)?;
    if !api_ok(&groups_value) {
        // Eastmoney answers a signed-out browser with state -2, "CUToken 为空".
        return Err(SyncError::NotSignedIn);
    }
    let mut groups: Vec<(String, String)> = groups_value
        .pointer("/data/ginfolist")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let gid = scalar(
                        row.get("gid")
                            .or_else(|| row.get("g"))
                            .or_else(|| row.get("groupid"))?,
                    )?;
                    let name = row
                        .get("gname")
                        .or_else(|| row.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("自选股")
                        .to_owned();
                    Some((gid, name))
                })
                .collect()
        })
        .unwrap_or_default();
    if groups.is_empty() {
        groups.push(("1".to_owned(), "自选股".to_owned()));
    }

    let mut seen = HashSet::new();
    let mut items = Vec::new();
    let mut failed_groups = 0usize;
    let mut unauthorized = false;
    let mut last_error = None;
    for (gid, _) in &groups {
        let url = format!("{STOCKS_URL}{gid}");
        let value = match get_json(&url, cookie) {
            Ok(value) => value,
            Err(error) => {
                failed_groups += 1;
                last_error = Some(error);
                continue;
            }
        };
        if !api_ok(&value) {
            failed_groups += 1;
            if !is_signed_in(&value) {
                unauthorized = true;
            }
            continue;
        }
        let Some(rows) = value
            .pointer("/data/stkinfolist")
            .and_then(Value::as_array)
        else {
            continue;
        };
        for row in rows {
            let Some(security) = row
                .get("security")
                .or_else(|| row.get("Security"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let Some(symbol) = eastmoney_symbol(security) else {
                continue;
            };
            if !seen.insert(symbol.clone()) {
                continue;
            }
            let name = row
                .get("name")
                .or_else(|| row.get("shortName"))
                .or_else(|| row.get("stkname"))
                .or_else(|| row.get("showname"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned);
            let mut item = market_item(DataSource::Eastmoney, &symbol)
                .map_err(|error| SyncError::Response(error))?;
            if let Some(name) = name {
                item.name = name;
            }
            items.push(item);
        }
    }
    if items.is_empty() {
        if unauthorized {
            return Err(SyncError::NotSignedIn);
        }
        return Err(last_error.unwrap_or(SyncError::Empty));
    }
    let sectors = assign_industry_sectors(&mut items);
    let sections = group_sections(&items, &sectors);
    Ok(EastmoneySync {
        items,
        sections,
        groups: groups.len().saturating_sub(failed_groups),
    })
}

/// One stock's Eastmoney industry line, for example `化石能源-石油天然气-石油天然气开采`.
struct IndustryRow {
    name: String,
    sector: String,
}

/// Looks up the industry board for every stock through Eastmoney's data centre (batched by 50)
/// and fills in the proper Chinese name at the same time. A failed batch is skipped, so the sync
/// still imports the stocks under 其他 rather than losing the whole list.
fn assign_industry_sectors(items: &mut [WatchlistInstrument]) -> std::collections::HashMap<String, String> {
    let mut codes = Vec::with_capacity(items.len());
    for item in items.iter() {
        if let Some((code, _)) = item.instrument.symbol.split_once('.')
            && code.len() == 6
            && code.bytes().all(|byte| byte.is_ascii_digit())
            && !codes.contains(&code.to_owned())
        {
            codes.push(code.to_owned());
        }
    }
    let mut rows = std::collections::HashMap::new();
    for batch in codes.chunks(50) {
        let quoted = batch
            .iter()
            .map(|code| format!("%22{code}%22"))
            .collect::<Vec<_>>()
            .join(",");
        let url = format!(
            "{INDUSTRY_URL}?reportName=RPT_F10_BASIC_ORGINFO&columns=SECURITY_CODE,SECURITY_NAME_ABBR,EM2016&filter=(SECURITY_CODE%20in%20({quoted}))&pageSize=500"
        );
        let Ok(value) = industry_json(&url) else {
            continue;
        };
        let Some(rows_value) = value.pointer("/result/data").and_then(Value::as_array) else {
            continue;
        };
        for row in rows_value {
            let Some(code) = row.get("SECURITY_CODE").and_then(Value::as_str) else {
                continue;
            };
            let name = row
                .get("SECURITY_NAME_ABBR")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let industry = row.get("EM2016").and_then(Value::as_str).unwrap_or("");
            let sector = industry
                .split('-')
                .next()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .unwrap_or("其他")
                .to_owned();
            rows.insert(code.to_owned(), IndustryRow { name, sector });
        }
    }
    let mut sectors = std::collections::HashMap::new();
    for item in items.iter_mut() {
        let code = item
            .instrument
            .symbol
            .split_once('.')
            .map(|(code, _)| code)
            .unwrap_or("");
        let Some(row) = rows.get(code) else {
            sectors.insert(code.to_owned(), "其他".to_owned());
            continue;
        };
        if !row.name.is_empty() {
            item.name = row.name.clone();
        }
        sectors.insert(code.to_owned(), row.sector.clone());
    }
    sectors
}

fn industry_json(url: &str) -> Result<Value, SyncError> {
    let text = http::get_text(
        url,
        &[
            ("User-Agent", USER_AGENT),
            ("Accept", "application/json, text/plain, */*"),
            ("Referer", "https://quote.eastmoney.com/"),
        ],
        Retry::Never,
    )
    .map_err(|error| SyncError::Network(error.to_string()))?;
    serde_json::from_str(&text).map_err(|_| SyncError::Response(text.chars().take(120).collect()))
}

fn group_sections(
    items: &[WatchlistInstrument],
    sectors: &std::collections::HashMap<String, String>,
) -> Vec<EastmoneySection> {
    let mut grouped: Vec<EastmoneySection> = Vec::new();
    for item in items {
        let code = item
            .instrument
            .symbol
            .split_once('.')
            .map(|(code, _)| code)
            .unwrap_or("");
        let sector = sectors
            .get(code)
            .cloned()
            .unwrap_or_else(|| "其他".to_owned());
        if let Some(section) = grouped.iter_mut().find(|section| section.name == sector) {
            section.items.push(item.clone());
        } else {
            grouped.push(EastmoneySection {
                name: sector,
                items: vec![item.clone()],
            });
        }
    }
    grouped.sort_by(|left, right| {
        (left.name == "其他")
            .cmp(&(right.name == "其他"))
            .then_with(|| right.items.len().cmp(&left.items.len()))
            .then_with(|| left.name.cmp(&right.name))
    });
    grouped
}

fn api_ok(value: &Value) -> bool {
    value
        .get("state")
        .and_then(|state| {
            state
                .as_i64()
                .or_else(|| state.as_str().and_then(|text| text.parse().ok()))
        })
        .is_some_and(|state| state == 0)
}

/// Eastmoney returns state -2 with "CUToken 为空" when the cookie has no signed-in session.
fn is_signed_in(value: &Value) -> bool {
    let state = value
        .get("state")
        .and_then(|state| {
            state
                .as_i64()
                .or_else(|| state.as_str().and_then(|text| text.parse().ok()))
        });
    if state == Some(-2) {
        return false;
    }
    let message = value.get("message").and_then(Value::as_str).unwrap_or("");
    !message.contains("CUToken")
}

fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// `1$600403` or `0$300133` from Eastmoney's watchlist rows, written the way DegenView's
/// Eastmoney venue expects (`600403.SH`, `300133.SZ`, `920185.BJ`).
fn eastmoney_symbol(security: &str) -> Option<String> {
    // Eastmoney writes a watchlist row as `market$code$internal_id` (the internal id may be
    // absent in some responses), for example `1$601857$23949907970533`.
    let (market, code) = if let Some((market, rest)) = security.split_once('$') {
        (Some(market), rest.split('$').next().unwrap_or(rest))
    } else if let Some((market, code)) = security.rsplit_once('.') {
        (Some(market), code)
    } else {
        (None, security)
    };
    let code = code.trim();
    if code.len() != 6 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let exchange = match market.map(str::trim) {
        Some("1") => "SH",
        Some("0") => {
            if code.starts_with('4') || code.starts_with('8') || code.starts_with('9') {
                "BJ"
            } else {
                "SZ"
            }
        }
        None => {
            if code.starts_with('6') || code.starts_with('5') {
                "SH"
            } else if code.starts_with('4') || code.starts_with('8') || code.starts_with('9') {
                "BJ"
            } else {
                "SZ"
            }
        }
        _ => return None,
    };
    Some(format!("{code}.{exchange}"))
}

fn get_json(url: &str, cookie: &str) -> Result<Value, SyncError> {
    let text = http::get_text(
        url,
        &[
            ("Cookie", cookie),
            ("Referer", LOGIN_URL),
            ("User-Agent", USER_AGENT),
            ("Accept", "application/json, text/plain, */*"),
            ("Origin", "https://quote.eastmoney.com"),
        ],
        Retry::Never,
    )
    .map_err(|error| match error {
        http::Error::Network(message) => SyncError::Network(message),
        other => SyncError::Response(other.to_string()),
    })?;
    serde_json::from_str(&text).map_err(|_| SyncError::Response(text.chars().take(120).collect()))
}

// ---- Browser cookie profile ---------------------------------------------------------------------

/// Reads every Eastmoney cookie out of the dedicated Edge profile's encrypted cookie database.
/// Chromium encrypts cookies with a master key in `Local State` that is itself DPAPI-protected for
/// this Windows user; the cookie payloads are AES-256-GCM with a 12-byte nonce.
fn read_eastmoney_cookie_header(profile: &Path) -> Result<String, SyncError> {
    let cookies_path = profile.join("Default").join("Network").join("Cookies");
    if !cookies_path.is_file() {
        return Err(SyncError::Cookies("cookie database not created yet".to_owned()));
    }
    let master_key = read_master_key(profile)?;
    let scratch = std::env::temp_dir().join(format!(
        "degenview-cookies-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|time| time.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::create_dir_all(&scratch);
    let copy = scratch.join("Cookies");
    copy_shared(&cookies_path, &copy).map_err(|error| SyncError::Cookies(error.to_string()))?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let from = PathBuf::from(format!("{}{suffix}", cookies_path.display()));
        if from.is_file() {
            let _ = copy_shared(&from, &scratch.join(format!("Cookies{suffix}")));
        }
    }
    let connection = rusqlite::Connection::open(&copy)
        .map_err(|error| SyncError::Cookies(error.to_string()))?;
    let mut statement = connection
        .prepare("SELECT host_key, name, value, encrypted_value FROM cookies WHERE host_key LIKE '%eastmoney.com' OR host_key LIKE '%dfcfw.com'")
        .map_err(|error| SyncError::Cookies(error.to_string()))?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Vec<u8>>(3)?,
            ))
        })
        .map_err(|error| SyncError::Cookies(error.to_string()))?;
    let mut pairs = Vec::new();
    for row in rows.flatten() {
        let (host, name, value, encrypted) = row;
        let value = if value.is_empty() {
            decrypt_cookie(&host, &encrypted, &master_key).unwrap_or_default()
        } else {
            value
        };
        if !value.is_empty()
            && !name.is_empty()
            && !value.contains(';')
            && !value.contains('\n')
            && !value.contains('\r')
        {
            pairs.push(format!("{name}={value}"));
        }
    }
    let _ = std::fs::remove_dir_all(&scratch);
    Ok(pairs.join("; "))
}

/// Edge keeps its cookie database open exclusively; Windows lets us read it with a share mode
/// that permits the browser to keep writing while we copy a snapshot.
fn copy_shared(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::io::Read;
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 0x1;
        const FILE_SHARE_WRITE: u32 = 0x2;
        const FILE_SHARE_DELETE: u32 = 0x4;
        let mut input = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(from)?;
        let mut bytes = Vec::new();
        input.read_to_end(&mut bytes)?;
        std::fs::write(to, bytes)
    }
    #[cfg(not(windows))]
    {
        std::fs::copy(from, to).map(|_| ())
    }
}

fn read_master_key(profile: &Path) -> Result<Vec<u8>, SyncError> {
    let local_state = std::fs::read_to_string(profile.join("Local State"))
        .map_err(|error| SyncError::Cookies(error.to_string()))?;
    let value: Value = serde_json::from_str(&local_state)
        .map_err(|error| SyncError::Cookies(error.to_string()))?;
    let encoded = value
        .pointer("/os_crypt/encrypted_key")
        .and_then(Value::as_str)
        .ok_or_else(|| SyncError::Cookies("no encrypted browser key".to_owned()))?;
    let blob = base64_decode(encoded)
        .ok_or_else(|| SyncError::Cookies("bad browser key encoding".to_owned()))?;
    let protected = blob
        .strip_prefix(b"DPAPI")
        .ok_or_else(|| SyncError::Cookies("unexpected browser key".to_owned()))?;
    let key = dpapi_unprotect(protected)?;
    if key.len() != 32 {
        return Err(SyncError::Cookies("unexpected browser key length".to_owned()));
    }
    Ok(key)
}

fn decrypt_cookie(host: &str, encrypted: &[u8], key: &[u8]) -> Option<String> {
    if encrypted.is_empty() {
        return None;
    }
    if !(encrypted.starts_with(b"v10") || encrypted.starts_with(b"v11")) {
        return String::from_utf8(encrypted.to_vec()).ok();
    }
    let payload = &encrypted[3..];
    if payload.len() < 12 + 16 {
        return None;
    }
    let nonce: [u8; 12] = payload[..12].try_into().ok()?;
    let mut in_out = payload[12..].to_vec();
    let unbound = aead::UnboundKey::new(&aead::AES_256_GCM, key).ok()?;
    let key = aead::LessSafeKey::new(unbound);
    let plain_len = key
        .open_in_place(
            aead::Nonce::assume_unique_for_key(nonce),
            aead::Aad::empty(),
            &mut in_out,
        )
        .ok()?
        .len();
    in_out.truncate(plain_len);
    // Chromium 24+ prefixes the plaintext with SHA-256(host_key).
    let digest = Sha256::digest(host.as_bytes());
    if in_out.len() > 32 && in_out[..32] == digest[..] {
        in_out.drain(..32);
    }
    String::from_utf8(in_out).ok()
}

#[cfg(windows)]
fn dpapi_unprotect(protected: &[u8]) -> Result<Vec<u8>, SyncError> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{GetLastError, LocalFree};
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
    };
    let mut input = protected.to_vec();
    let data = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(input.len())
            .map_err(|_| SyncError::Cookies("key too large".to_owned()))?,
        pbData: input.as_mut_ptr(),
    };
    let mut out = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };
    // SAFETY: the input buffer lives through the call and `out` is freed by LocalFree below.
    let ok = unsafe {
        CryptUnprotectData(
            &data,
            null_mut(),
            null(),
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out,
        )
    };
    if ok == 0 {
        // SAFETY: no Win32 call ran between the failure and reading the last error.
        let code = unsafe { GetLastError() };
        return Err(SyncError::Cookies(format!("DPAPI error {code}")));
    }
    let bytes = if out.pbData.is_null() {
        Vec::new()
    } else {
        // SAFETY: DPAPI returned `out.cbData` bytes owned by the caller.
        unsafe {
            let bytes = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
            std::ptr::write_bytes(out.pbData, 0, out.cbData as usize);
            LocalFree(out.pbData as *mut std::ffi::c_void);
            bytes
        }
    };
    Ok(bytes)
}

#[cfg(not(windows))]
fn dpapi_unprotect(_protected: &[u8]) -> Result<Vec<u8>, SyncError> {
    Err(SyncError::Cookies("Windows login storage is required".to_owned()))
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    fn value(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let mut block = Vec::with_capacity(4);
    for byte in text.bytes().filter(|byte| !byte.is_ascii_whitespace()) {
        if byte == b'=' {
            break;
        }
        block.push(value(byte)?);
        if block.len() == 4 {
            out.push((block[0] << 2) | (block[1] >> 4));
            out.push((block[1] << 4) | (block[2] >> 2));
            out.push((block[2] << 6) | block[3]);
            block.clear();
        }
    }
    match block.len() {
        0 => {}
        2 => out.push((block[0] << 2) | (block[1] >> 4)),
        3 => {
            out.push((block[0] << 2) | (block[1] >> 4));
            out.push((block[1] << 4) | (block[2] >> 2));
        }
        _ => return None,
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eastmoney_watchlist_row_ids_become_canonical_symbols() {
        assert_eq!(eastmoney_symbol("1$600403").as_deref(), Some("600403.SH"));
        assert_eq!(eastmoney_symbol("1$601857$23949907970533").as_deref(), Some("601857.SH"));
        assert_eq!(eastmoney_symbol("0$300133$123").as_deref(), Some("300133.SZ"));
        assert_eq!(eastmoney_symbol("0$920185").as_deref(), Some("920185.BJ"));
    }

    #[test]
    fn base64_decodes_the_browser_key_shape() {
        let decoded = base64_decode("RFBBUEkBAAAA").unwrap();
        assert_eq!(&decoded[..5], b"DPAPI");
    }
}