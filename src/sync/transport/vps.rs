//! Sync transport backed by the private DegenView server on the Oracle VPS.
//!
//! It speaks the same command/event language as the CloudKit bridge, so the existing sync core,
//! outbox and merge rules stay unchanged. Network work happens on its own thread.

use super::{
    AccountStatus, ErrorKind, EventSink, RawRecord, SendFailure, SentDeleted, SentSaved,
    StagedChange, StagedOp, SyncTransport, TransportCommand, TransportEvent, TransportFactory,
    ZoneEvent,
};
use crate::model::encoding::{base64_decode, base64_encode};
use crate::service::vps_sync;
use serde_json::{Value, json};
use std::sync::mpsc::{Sender, channel};

pub struct VpsSyncFactory;

impl VpsSyncFactory {
    pub fn new() -> Self {
        Self
    }
}

impl Default for VpsSyncFactory {
    fn default() -> Self {
        Self::new()
    }
}

impl TransportFactory for VpsSyncFactory {
    fn environment(&self) -> Result<String, String> {
        Ok("VPS".into())
    }

    fn create(&self, events: EventSink) -> Box<dyn SyncTransport + Send> {
        Box::new(VpsTransport::new(events))
    }

    fn is_vps(&self) -> bool {
        true
    }
}

pub struct VpsTransport {
    tx: Sender<TransportCommand>,
}

impl VpsTransport {
    fn new(events: EventSink) -> Self {
        let (tx, rx) = channel();
        let _ = std::thread::Builder::new()
            .name("degenview-vps-sync".into())
            .spawn(move || worker(rx, events));
        Self { tx }
    }
}

impl SyncTransport for VpsTransport {
    fn send(&mut self, command: TransportCommand) {
        let _ = self.tx.send(command);
    }
}

#[derive(Default)]
struct State {
    cursor: u64,
    staged: Vec<StagedChange>,
}

fn worker(rx: std::sync::mpsc::Receiver<TransportCommand>, events: EventSink) {
    let mut state = State::default();
    while let Ok(command) = rx.recv() {
        match command {
            TransportCommand::Start { engine_state, .. } => {
                state.cursor = engine_state
                    .as_deref()
                    .and_then(|bytes| bytes.try_into().ok())
                    .map(u64::from_le_bytes)
                    .unwrap_or(0);
                state.staged.clear();
                events(TransportEvent::Ready);
            }
            TransportCommand::AccountCheck => {
                if vps_sync::session().is_logged_in() {
                    if let Some(user_hash) = vps_sync::session().user_hash() {
                        events(TransportEvent::Account(AccountStatus::Available { user_hash }));
                    } else {
                        events(TransportEvent::Account(AccountStatus::NoAccount));
                    }
                } else {
                    events(TransportEvent::Account(AccountStatus::NoAccount));
                }
            }
            TransportCommand::EnsureZone => {}
            TransportCommand::Stage {
                account_hash,
                changes,
            } => {
                if vps_sync::session().user_hash().as_deref() != Some(account_hash.as_str()) {
                    continue;
                }
                for change in changes {
                    state.staged.retain(|existing| existing.name != change.name);
                    state.staged.push(change);
                }
            }
            TransportCommand::Send => send(&mut state, &events),
            TransportCommand::Fetch { id } => fetch(&mut state, id, &events),
            TransportCommand::DeleteZone => delete_zone(&events),
            TransportCommand::Stop => {
                // The transport thread is kept for the next Start; only staged, unsent work goes.
                state.staged.clear();
            }
        }
    }
}

fn session_token() -> Option<String> {
    vps_sync::session().token().filter(|token| !token.is_empty())
}

fn status_error_kind(status: u16) -> ErrorKind {
    match status {
        401 | 403 => ErrorKind::Permission,
        413 => ErrorKind::TooLarge,
        429 => ErrorKind::RateLimited,
        _ => ErrorKind::Unknown,
    }
}

fn parse_raw(value: &Value) -> Option<RawRecord> {
    Some(RawRecord {
        name: value.get("name")?.as_str()?.to_owned(),
        schema_version: u32::try_from(value.get("schema_version")?.as_u64()?).ok()?,
        revision: value.get("revision")?.as_u64()?,
        origin_device: value
            .get("origin_device")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        modified_ms: value.get("modified_ms").and_then(Value::as_i64).unwrap_or(0),
        payload: base64_decode(value.get("payload")?.as_str()?)?,
        system_fields: base64_decode(
            value
                .get("system_fields")
                .and_then(Value::as_str)
                .unwrap_or(""),
        )?,
    })
}

fn send(state: &mut State, events: &EventSink) {
    let staged = std::mem::take(&mut state.staged);
    if staged.is_empty() {
        events(TransportEvent::Sent {
            saved: Vec::new(),
            deleted: Vec::new(),
            failed: Vec::new(),
        });
        return;
    }
    let Some(token) = session_token() else {
        events(TransportEvent::SendFailed {
            kind: ErrorKind::AccountUnavailable,
            message: "请先登录同步账号".into(),
        });
        return;
    };
    let mut changes = Vec::with_capacity(staged.len());
    for change in &staged {
        match &change.op {
            StagedOp::Delete => changes.push(json!({
                "seq": change.outbox_seq,
                "record_name": change.name.render(),
                "op": "delete",
            })),
            StagedOp::Save {
                record,
                system_fields,
            } => changes.push(json!({
                "seq": change.outbox_seq,
                "record_name": record.name.render(),
                "op": "save",
                "entity_type": record.name.kind.prefix(),
                "schema_version": record.schema_version,
                "revision": record.revision,
                "origin_device": record.origin_device,
                "modified_ms": record.modified_ms,
                "payload": base64_encode(&record.payload),
                "system_fields": system_fields.as_ref().map(|bytes| base64_encode(bytes)),
            })),
        }
    }
    let body = json!({
        "client_id": vps_sync::client_id(),
        "changes": changes,
    });
    let (status, text) = match vps_sync::api_json(
        "POST",
        "/api/sync/send",
        Some(&token),
        Some(&body),
        120,
    ) {
        Ok(answer) => answer,
        Err(message) => {
            events(TransportEvent::SendFailed {
                kind: ErrorKind::Network,
                message,
            });
            return;
        }
    };
    if vps_sync::handle_unauthorized(status) {
        events(TransportEvent::SendFailed {
            kind: ErrorKind::Permission,
            message: "登录已失效，请重新登录".into(),
        });
        return;
    }
    if status != 200 {
        let message = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|value| {
                value
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| format!("sync server returned HTTP {status}"));
        events(TransportEvent::SendFailed {
            kind: status_error_kind(status),
            message,
        });
        return;
    }
    let value: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(error) => {
            events(TransportEvent::SendFailed {
                kind: ErrorKind::Unknown,
                message: format!("invalid send response: {error}"),
            });
            return;
        }
    };
    let mut saved = Vec::new();
    let mut deleted = Vec::new();
    let mut failed = Vec::new();
    if let Some(rows) = value.get("saved").and_then(Value::as_array) {
        for row in rows {
            let Some(seq) = row.get("seq").and_then(Value::as_i64) else {
                continue;
            };
            let Some(name) = row.get("name").and_then(Value::as_str) else {
                continue;
            };
            let fields = row
                .get("system_fields")
                .and_then(Value::as_str)
                .and_then(base64_decode)
                .unwrap_or_default();
            saved.push(SentSaved {
                outbox_seq: seq,
                name: name.to_owned(),
                system_fields: fields,
            });
        }
    }
    if let Some(rows) = value.get("deleted").and_then(Value::as_array) {
        for row in rows {
            let Some(seq) = row.get("seq").and_then(Value::as_i64) else {
                continue;
            };
            let Some(name) = row.get("name").and_then(Value::as_str) else {
                continue;
            };
            deleted.push(SentDeleted {
                outbox_seq: seq,
                name: name.to_owned(),
            });
        }
    }
    if let Some(rows) = value.get("failed").and_then(Value::as_array) {
        for row in rows {
            let Some(seq) = row.get("seq").and_then(Value::as_i64) else {
                continue;
            };
            let Some(name) = row.get("name").and_then(Value::as_str) else {
                continue;
            };
            let kind = match row.get("kind").and_then(Value::as_str).unwrap_or("") {
                "server_record_changed" => ErrorKind::ServerRecordChanged,
                "unknown_item" => ErrorKind::UnknownItem,
                "too_large" => ErrorKind::TooLarge,
                "rate_limited" => ErrorKind::RateLimited,
                _ => ErrorKind::Unknown,
            };
            let server_record = row.get("server_record").and_then(parse_raw);
            failed.push(SendFailure {
                outbox_seq: seq,
                name: name.to_owned(),
                kind,
                retry_after_s: None,
                message: row
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("同步失败")
                    .to_owned(),
                server_record,
            });
        }
    }
    events(TransportEvent::Sent {
        saved,
        deleted,
        failed,
    });
}

fn fetch(state: &mut State, id: u64, events: &EventSink) {
    let Some(token) = session_token() else {
        events(TransportEvent::FetchFailed {
            id,
            kind: ErrorKind::AccountUnavailable,
            message: "请先登录同步账号".into(),
        });
        return;
    };
    let body = json!({
        "cursor": state.cursor,
        "client_id": vps_sync::client_id(),
    });
    let (status, text) = match vps_sync::api_json(
        "POST",
        "/api/sync/fetch",
        Some(&token),
        Some(&body),
        120,
    ) {
        Ok(answer) => answer,
        Err(message) => {
            events(TransportEvent::FetchFailed {
                id,
                kind: ErrorKind::Network,
                message,
            });
            return;
        }
    };
    if vps_sync::handle_unauthorized(status) {
        events(TransportEvent::FetchFailed {
            id,
            kind: ErrorKind::Permission,
            message: "登录已失效，请重新登录".into(),
        });
        return;
    }
    if status != 200 {
        let message = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|value| {
                value
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| format!("sync server returned HTTP {status}"));
        events(TransportEvent::FetchFailed {
            id,
            kind: status_error_kind(status),
            message,
        });
        return;
    }
    let value: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(error) => {
            events(TransportEvent::FetchFailed {
                id,
                kind: ErrorKind::Unknown,
                message: format!("invalid fetch response: {error}"),
            });
            return;
        }
    };
    if let Some(cursor) = value.get("cursor").and_then(Value::as_u64) {
        state.cursor = cursor;
    }
    if value.get("zone_deleted").and_then(Value::as_bool).unwrap_or(false) {
        events(TransportEvent::Zone(ZoneEvent::Deleted));
    }
    let mut records = Vec::new();
    if let Some(rows) = value.get("records").and_then(Value::as_array) {
        for row in rows {
            match parse_raw(row) {
                Some(record) => records.push(record),
                None => {
                    events(TransportEvent::FetchFailed {
                        id,
                        kind: ErrorKind::Unknown,
                        message: "服务器返回了无法解析的记录".into(),
                    });
                    return;
                }
            }
        }
    }
    let deletions = value
        .get("deletions")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if !records.is_empty() || !deletions.is_empty() {
        events(TransportEvent::Fetched {
            records,
            deletions,
        });
    }
    events(TransportEvent::State(state.cursor.to_le_bytes().to_vec()));
    events(TransportEvent::FetchComplete { id });
}

fn delete_zone(events: &EventSink) {
    let Some(token) = session_token() else {
        events(TransportEvent::Error {
            kind: ErrorKind::AccountUnavailable,
            message: "请先登录同步账号".into(),
        });
        return;
    };
    let body = json!({ "client_id": vps_sync::client_id() });
    match vps_sync::api_json(
        "POST",
        "/api/sync/delete_all",
        Some(&token),
        Some(&body),
        60,
    ) {
        Ok((200, _)) => events(TransportEvent::ZoneDeleted),
        Ok((status, text)) => {
            vps_sync::handle_unauthorized(status);
            events(TransportEvent::Error {
                kind: status_error_kind(status),
                message: format!("delete failed: HTTP {status} {text}"),
            });
        }
        Err(message) => events(TransportEvent::Error {
            kind: ErrorKind::Network,
            message,
        }),
    }
}