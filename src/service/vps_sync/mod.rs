//! Account sign-in and HTTP access for the private DegenView sync server.
//!
//! The server lives at `https://me.born.nyc.mn/degenview-sync/`. The token is kept in Windows
//! Credential Manager (macOS Keychain / Linux Secret Service use the same platform layer), never
//! in the SQLite database that sync itself carries between machines.

use crate::service::keychain::webhook_secrets::{Scope, is_disabled, platform};
use serde_json::{Value, json};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub mod kline;

pub const BASE_URL: &str = "https://me.born.nyc.mn/degenview-sync";

const SCOPE: Scope = Scope {
    service: "es.nico.degenview.vps",
    shared_group: false,
};
const KEY_TOKEN: &str = "token";
const KEY_USERNAME: &str = "username";
const KEY_USER_HASH: &str = "user-hash";
const KEY_CLIENT_ID: &str = "client-id";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub username: String,
    pub user_hash: String,
    pub token: String,
}

#[derive(Default)]
pub struct VpsSession {
    token: Mutex<Option<String>>,
    username: Mutex<Option<String>>,
    user_hash: Mutex<Option<String>>,
}

impl VpsSession {
    fn load() -> Self {
        let session = Self::default();
        if let Some(token) = secret_read(KEY_TOKEN) {
            *session.token.lock().unwrap() = Some(token);
            *session.username.lock().unwrap() = secret_read(KEY_USERNAME);
            *session.user_hash.lock().unwrap() = secret_read(KEY_USER_HASH);
            if session.username.lock().unwrap().is_none() {
                // A token without its cached identity is not usable until signed in again.
                *session.token.lock().unwrap() = None;
            }
        }
        session
    }

    pub fn token(&self) -> Option<String> {
        self.token.lock().unwrap().clone()
    }

    pub fn user_hash(&self) -> Option<String> {
        self.user_hash.lock().unwrap().clone()
    }

    pub fn username(&self) -> Option<String> {
        self.username.lock().unwrap().clone()
    }

    pub fn is_logged_in(&self) -> bool {
        self.token().is_some() && self.user_hash().is_some()
    }

    fn store(&self, info: &SessionInfo) -> Result<(), String> {
        secret_write(KEY_TOKEN, &info.token)?;
        secret_write(KEY_USERNAME, &info.username)?;
        secret_write(KEY_USER_HASH, &info.user_hash)?;
        *self.token.lock().unwrap() = Some(info.token.clone());
        *self.username.lock().unwrap() = Some(info.username.clone());
        *self.user_hash.lock().unwrap() = Some(info.user_hash.clone());
        Ok(())
    }

    pub fn clear(&self) {
        let _ = secret_delete(KEY_TOKEN);
        let _ = secret_delete(KEY_USERNAME);
        let _ = secret_delete(KEY_USER_HASH);
        *self.token.lock().unwrap() = None;
        *self.username.lock().unwrap() = None;
        *self.user_hash.lock().unwrap() = None;
    }

    /// Drop the saved sign-in after the server rejected its token.
    pub fn expire_token(&self) {
        let _ = secret_delete(KEY_TOKEN);
        let _ = secret_delete(KEY_USER_HASH);
        *self.token.lock().unwrap() = None;
        *self.user_hash.lock().unwrap() = None;
    }
}

static SESSION: OnceLock<VpsSession> = OnceLock::new();
static MEMORY_SECRETS: OnceLock<Mutex<std::collections::HashMap<String, String>>> = OnceLock::new();

fn memory_secrets() -> &'static Mutex<std::collections::HashMap<String, String>> {
    MEMORY_SECRETS.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

fn secret_read(account: &str) -> Option<String> {
    if is_disabled() {
        return memory_secrets().lock().ok()?.get(account).cloned();
    }
    platform::read(SCOPE, account)
}

fn secret_write(account: &str, value: &str) -> Result<(), String> {
    if is_disabled() {
        memory_secrets()
            .lock()
            .map_err(|_| "secret store unavailable".to_string())?
            .insert(account.to_owned(), value.to_owned());
        return Ok(());
    }
    platform::write(SCOPE, account, value).map_err(|error| error.0)
}

fn secret_delete(account: &str) -> Result<(), String> {
    if is_disabled() {
        if let Ok(mut map) = memory_secrets().lock() {
            map.remove(account);
        }
        return Ok(());
    }
    platform::delete(SCOPE, account).map_err(|error| error.0)
}

pub fn session() -> &'static VpsSession {
    SESSION.get_or_init(VpsSession::load)
}

pub fn is_logged_in() -> bool {
    session().is_logged_in()
}

pub fn username() -> Option<String> {
    session().username()
}

/// A stable random-looking id for this installation, used to skip our own echoed writes.
pub fn client_id() -> String {
    if let Some(existing) = secret_read(KEY_CLIENT_ID) {
        if !existing.is_empty() {
            return existing;
        }
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let seed = format!("{}:{}:{}", nanos, std::process::id(), BASE_URL);
    let id = crate::model::encoding::sha256_hex(seed.as_bytes())[..32].to_string();
    let _ = secret_write(KEY_CLIENT_ID, &id);
    id
}

fn agent_for(url: &str, timeout_s: u64) -> ureq::Agent {
    crate::service::net::agent::for_url(url, |config| {
        config
            .http_status_as_error(false)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .timeout_global(Some(Duration::from_secs(timeout_s)))
    })
}

/// One JSON request. `Ok((status, body))` for any HTTP answer; `Err` only when no answer arrived.
pub fn api_json(
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&Value>,
    timeout_s: u64,
) -> Result<(u16, String), String> {
    if !path.starts_with('/') {
        return Err("sync path must start with /".into());
    }
    let url = format!("{BASE_URL}{path}");
    let agent = agent_for(&url, timeout_s);
    let auth = token.map(|token| format!("Bearer {token}"));
    let payload = match body {
        Some(value) => Some(serde_json::to_string(value).map_err(|error| error.to_string())?),
        None => None,
    };
    let response = match method {
        "GET" => {
            let mut request = agent.get(&url);
            if let Some(auth) = &auth {
                request = request.header("Authorization", auth);
            }
            request.call()
        }
        "DELETE" => {
            let mut request = agent.delete(&url);
            if let Some(auth) = &auth {
                request = request.header("Authorization", auth);
            }
            request.call()
        }
        "POST" => {
            let mut request = agent.post(&url);
            if let Some(auth) = &auth {
                request = request.header("Authorization", auth);
            }
            request
                .header("Content-Type", "application/json")
                .send(payload.as_deref().unwrap_or("").as_bytes())
        }
        "PUT" => {
            let mut request = agent.put(&url);
            if let Some(auth) = &auth {
                request = request.header("Authorization", auth);
            }
            request
                .header("Content-Type", "application/json")
                .send(payload.as_deref().unwrap_or("").as_bytes())
        }
        other => return Err(format!("unsupported HTTP method {other}")),
    };
    let mut response = response.map_err(|error| error.to_string())?;
    let status = response.status().as_u16();
    let text = response
        .body_mut()
        .with_config()
        .limit(64 * 1024 * 1024)
        .read_to_string()
        .map_err(|error| error.to_string())?;
    Ok((status, text))
}

fn error_message(status: u16, text: &str) -> String {
    let parsed: Option<Value> = serde_json::from_str(text).ok();
    let code = parsed
        .as_ref()
        .and_then(|value| value.get("error"))
        .and_then(Value::as_str)
        .unwrap_or("");
    match code {
        "invalid_credentials" => "用户名或密码错误".into(),
        "bad_setup_code" => "初始化码不正确".into(),
        "registration_closed" => "服务器已经注册过账号，请直接登录".into(),
        "unauthorized" => "登录已失效，请重新登录".into(),
        "bad_username" => "用户名需要 2-64 个字符，不能有空格".into(),
        "bad_password" => "密码至少需要 8 个字符".into(),
        "too_large" => "要同步的数据太大".into(),
        _ => parsed
            .as_ref()
            .and_then(|value| value.get("message"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| match status {
                401 => "登录已失效，请重新登录".into(),
                _ => format!("服务器返回 HTTP {status}"),
            }),
    }
}

fn parse_session(status: u16, text: &str) -> Result<SessionInfo, String> {
    if status != 200 {
        return Err(error_message(status, text));
    }
    let value: Value = serde_json::from_str(text).map_err(|error| format!("服务器返回内容无效: {error}"))?;
    let token = value
        .get("token")
        .and_then(Value::as_str)
        .ok_or_else(|| "服务器没有返回登录令牌".to_string())?
        .to_owned();
    let username = value
        .get("username")
        .and_then(Value::as_str)
        .ok_or_else(|| "服务器没有返回用户名".to_string())?
        .to_owned();
    let user_hash = value
        .get("user_hash")
        .and_then(Value::as_str)
        .ok_or_else(|| "服务器没有返回账号标识".to_string())?
        .to_owned();
    Ok(SessionInfo {
        username,
        user_hash,
        token,
    })
}

pub fn setup_required() -> Result<bool, String> {
    let (status, text) = api_json("GET", "/api/status", None, None, 15)?;
    if status != 200 {
        return Err(error_message(status, &text));
    }
    let value: Value = serde_json::from_str(&text).map_err(|error| error.to_string())?;
    Ok(value.get("setup_required").and_then(Value::as_bool).unwrap_or(false))
}

pub fn login(username: &str, password: &str) -> Result<SessionInfo, String> {
    let body = json!({ "username": username.trim(), "password": password });
    let (status, text) = api_json("POST", "/api/login", None, Some(&body), 30)?;
    let info = parse_session(status, &text)?;
    session().store(&info)?;
    Ok(info)
}

pub fn register(username: &str, password: &str, setup_code: &str) -> Result<SessionInfo, String> {
    let body = json!({
        "username": username.trim(),
        "password": password,
        "setup_code": setup_code.trim(),
    });
    let (status, text) = api_json("POST", "/api/register", None, Some(&body), 30)?;
    let info = parse_session(status, &text)?;
    session().store(&info)?;
    Ok(info)
}

pub fn logout() {
    if let Some(token) = session().token() {
        let _ = api_json("POST", "/api/logout", Some(&token), None, 10);
    }
    session().clear();
}

/// Forget the token when the server answered 401. Returns true when the call was unauthorized.
pub fn handle_unauthorized(status: u16) -> bool {
    if status == 401 {
        session().expire_token();
        true
    } else {
        false
    }
}

/// Percent-encode one URL query component (RFC 3986 unreserved characters stay as they are).
pub fn url_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// PUT raw bytes (a chunk of a K-line file). Returns `(status, body text)`.
pub fn api_put_raw(path: &str, token: &str, data: &[u8], timeout_s: u64) -> Result<(u16, String), String> {
    let url = format!("{BASE_URL}{path}");
    let agent = agent_for(&url, timeout_s);
    let mut response = agent
        .put(&url)
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/octet-stream")
        .send(data)
        .map_err(|error| error.to_string())?;
    let status = response.status().as_u16();
    let text = response
        .body_mut()
        .with_config()
        .limit(1024 * 1024)
        .read_to_string()
        .map_err(|error| error.to_string())?;
    Ok((status, text))
}

/// Download one file from the sync server into `target` (a temporary file; caller renames it).
/// Returns the HTTP status; for non-200 the file is not written.
pub fn download_file_to(
    path_and_query: &str,
    token: &str,
    target: &std::path::Path,
    timeout_s: u64,
) -> Result<u16, String> {
    let url = format!("{BASE_URL}{path_and_query}");
    let agent = agent_for(&url, timeout_s);
    let mut response = agent
        .get(&url)
        .header("Authorization", format!("Bearer {token}"))
        .call()
        .map_err(|error| error.to_string())?;
    let status = response.status().as_u16();
    if status != 200 {
        return Ok(status);
    }
    let mut file = std::fs::File::create(target).map_err(|error| error.to_string())?;
    let mut reader = response
        .body_mut()
        .with_config()
        .limit(2 * 1024 * 1024 * 1024)
        .reader();
    std::io::copy(&mut reader, &mut file).map_err(|error| error.to_string())?;
    Ok(status)
}

#[derive(Debug, Clone)]
pub struct ManifestFile {
    pub path: String,
    pub size: u64,
    pub sha256: String,
    pub mtime_ms: i64,
    pub updated_at: i64,
}

pub fn file_manifest(token: &str) -> Result<Vec<ManifestFile>, String> {
    let (status, text) = api_json("GET", "/api/files/manifest", Some(token), None, 60)?;
    if handle_unauthorized(status) {
        return Err("登录已失效，请重新登录".into());
    }
    if status != 200 {
        return Err(error_message(status, &text));
    }
    let value: Value = serde_json::from_str(&text).map_err(|error| error.to_string())?;
    Ok(value
        .get("files")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    Some(ManifestFile {
                        path: row.get("path")?.as_str()?.to_owned(),
                        size: row.get("size")?.as_u64()?,
                        sha256: row.get("sha256")?.as_str()?.to_owned(),
                        mtime_ms: row.get("mtime_ms").and_then(Value::as_i64).unwrap_or(0),
                        updated_at: row.get("updated_at").and_then(Value::as_i64).unwrap_or(0),
                    })
                })
                .collect()
        })
        .unwrap_or_default())
}

pub fn file_begin(
    token: &str,
    path: &str,
    size: u64,
    sha256: &str,
    mtime_ms: i64,
) -> Result<(bool, Option<String>, u64), String> {
    let body = json!({
        "path": path,
        "size": size,
        "sha256": sha256,
        "mtime_ms": mtime_ms,
    });
    let (status, text) = api_json("POST", "/api/files/begin", Some(token), Some(&body), 60)?;
    if handle_unauthorized(status) {
        return Err("登录已失效，请重新登录".into());
    }
    if status != 200 {
        return Err(error_message(status, &text));
    }
    let value: Value = serde_json::from_str(&text).map_err(|error| error.to_string())?;
    let completed = value.get("completed").and_then(Value::as_bool).unwrap_or(false);
    let upload_id = value.get("upload_id").and_then(Value::as_str).map(str::to_owned);
    let chunk_size = value
        .get("chunk_size")
        .and_then(Value::as_u64)
        .unwrap_or(4 * 1024 * 1024);
    Ok((completed, upload_id, chunk_size))
}

pub fn file_complete(token: &str, upload_id: &str) -> Result<(), String> {
    let body = json!({ "upload_id": upload_id });
    let (status, text) = api_json("POST", "/api/files/complete", Some(token), Some(&body), 120)?;
    if handle_unauthorized(status) {
        return Err("登录已失效，请重新登录".into());
    }
    if status != 200 {
        return Err(error_message(status, &text));
    }
    Ok(())
}