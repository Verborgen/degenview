#!/usr/bin/env python3
"""DegenView private sync server.

Runs behind nginx at /degenview-sync/. Uses only the Python standard library.

Data layout (DEGENVIEW_SYNC_DATA, default /srv/degenview-sync):
  sync.sqlite3          accounts, sessions, sync records, file manifest
  files/<user_id>/...   uploaded K-line source files
  uploads/*.part        resumable upload scratch files
  setup_code            one-time code required to create the first account
"""

from __future__ import annotations

import base64
import hashlib
import hmac
import json
import os
import re
import secrets
import shutil
import sqlite3
import struct
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlparse

HOST = os.environ.get("DEGENVIEW_SYNC_HOST", "127.0.0.1")
PORT = int(os.environ.get("DEGENVIEW_SYNC_PORT", "18600"))
DATA_DIR = Path(os.environ.get("DEGENVIEW_SYNC_DATA", "/srv/degenview-sync"))
DB_PATH = DATA_DIR / "sync.sqlite3"
FILES_DIR = DATA_DIR / "files"
UPLOADS_DIR = DATA_DIR / "uploads"
SETUP_CODE_PATH = DATA_DIR / "setup_code"
MAX_JSON_BODY = 64 * 1024 * 1024
MAX_CHUNK_BODY = 16 * 1024 * 1024
NAME_RE = re.compile(r"^[a-z_]+\.[A-Za-z0-9._-]{1,240}$")
FILE_PATH_RE = re.compile(r"^[A-Za-z0-9_.-]+(/[A-Za-z0-9_.-]+)*$")

DB_LOCK = threading.RLock()


def now_ms() -> int:
    return int(time.time() * 1000)


def b64e(data: bytes) -> str:
    return base64.b64encode(data).decode("ascii")


def b64d(text: str | None) -> bytes | None:
    if text is None:
        return None
    if not isinstance(text, str):
        raise ValueError("base64 value must be a string")
    return base64.b64decode(text, validate=True)


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def connect() -> sqlite3.Connection:
    conn = sqlite3.connect(DB_PATH, timeout=30, isolation_level=None)
    conn.row_factory = sqlite3.Row
    conn.execute("PRAGMA foreign_keys = ON")
    conn.execute("PRAGMA journal_mode = WAL")
    conn.execute("PRAGMA synchronous = NORMAL")
    return conn


def hash_password(password: str) -> str:
    salt = secrets.token_bytes(16)
    n, r, p = 16384, 8, 1
    digest = hashlib.scrypt(password.encode("utf-8"), salt=salt, n=n, r=r, p=p, dklen=32)
    return f"scrypt${n}${r}${p}${b64e(salt)}${b64e(digest)}"


def verify_password(password: str, stored: str) -> bool:
    try:
        scheme, n, r, p, salt_b64, digest_b64 = stored.split("$")
        if scheme != "scrypt":
            return False
        salt = base64.b64decode(salt_b64)
        expected = base64.b64decode(digest_b64)
        actual = hashlib.scrypt(
            password.encode("utf-8"),
            salt=salt,
            n=int(n),
            r=int(r),
            p=int(p),
            dklen=len(expected),
        )
        return hmac.compare_digest(actual, expected)
    except Exception:
        return False


def user_hash_for(username: str) -> str:
    return hashlib.sha256(f"degenview-vps-v1|{username.casefold()}".encode("utf-8")).hexdigest()


def init_db() -> None:
    DATA_DIR.mkdir(parents=True, exist_ok=True)
    FILES_DIR.mkdir(parents=True, exist_ok=True)
    UPLOADS_DIR.mkdir(parents=True, exist_ok=True)
    with DB_LOCK:
        conn = connect()
        try:
            conn.executescript(
                """
                CREATE TABLE IF NOT EXISTS users (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    username TEXT NOT NULL UNIQUE COLLATE NOCASE,
                    password_hash TEXT NOT NULL,
                    user_hash TEXT NOT NULL UNIQUE,
                    created_at INTEGER NOT NULL
                );
                CREATE TABLE IF NOT EXISTS sessions (
                    token_hash TEXT PRIMARY KEY,
                    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                    created_at INTEGER NOT NULL,
                    last_seen INTEGER NOT NULL
                );
                CREATE TABLE IF NOT EXISTS user_meta (
                    user_id INTEGER PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
                    next_tag INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE IF NOT EXISTS records (
                    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                    name TEXT NOT NULL,
                    schema_version INTEGER NOT NULL,
                    revision INTEGER NOT NULL,
                    entity_type TEXT NOT NULL,
                    origin_device TEXT NOT NULL,
                    modified_ms INTEGER NOT NULL,
                    payload BLOB NOT NULL,
                    system_fields BLOB NOT NULL,
                    tag INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    PRIMARY KEY (user_id, name)
                );
                CREATE TABLE IF NOT EXISTS change_log (
                    seq INTEGER PRIMARY KEY AUTOINCREMENT,
                    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                    name TEXT,
                    op TEXT NOT NULL,
                    writer TEXT NOT NULL,
                    tag INTEGER
                );
                CREATE INDEX IF NOT EXISTS idx_change_log_user_seq
                    ON change_log(user_id, seq);
                CREATE TABLE IF NOT EXISTS files (
                    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                    path TEXT NOT NULL,
                    size INTEGER NOT NULL,
                    sha256 TEXT NOT NULL,
                    mtime_ms INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    PRIMARY KEY (user_id, path)
                );
                CREATE TABLE IF NOT EXISTS uploads (
                    upload_id TEXT PRIMARY KEY,
                    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                    path TEXT NOT NULL,
                    size INTEGER NOT NULL,
                    sha256 TEXT NOT NULL,
                    mtime_ms INTEGER NOT NULL,
                    received INTEGER NOT NULL DEFAULT 0,
                    created_at INTEGER NOT NULL
                );
                """
            )
            conn.commit()
            users = conn.execute("SELECT COUNT(*) AS n FROM users").fetchone()["n"]
        finally:
            conn.close()
    if users == 0 and not SETUP_CODE_PATH.exists():
        alphabet = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789"
        code = "".join(secrets.choice(alphabet) for _ in range(10))
        SETUP_CODE_PATH.write_text(code + "\n", encoding="utf-8")
        os.chmod(SETUP_CODE_PATH, 0o600)


def read_setup_code() -> str:
    try:
        return SETUP_CODE_PATH.read_text(encoding="utf-8").strip()
    except OSError:
        return ""


class ApiError(Exception):
    def __init__(self, status: int, code: str, message: str):
        super().__init__(message)
        self.status = status
        self.code = code
        self.message = message


def auth_user(conn: sqlite3.Connection, header: str | None) -> sqlite3.Row:
    if not header or not header.startswith("Bearer "):
        raise ApiError(401, "unauthorized", "missing bearer token")
    token = header[7:].strip()
    if not token:
        raise ApiError(401, "unauthorized", "missing bearer token")
    token_hash = sha256_hex(token.encode("utf-8"))
    row = conn.execute(
        """
        SELECT u.id, u.username, u.user_hash, s.token_hash
        FROM sessions s JOIN users u ON u.id = s.user_id
        WHERE s.token_hash = ?
        """,
        (token_hash,),
    ).fetchone()
    if row is None:
        raise ApiError(401, "unauthorized", "invalid or expired token")
    conn.execute("UPDATE sessions SET last_seen = ? WHERE token_hash = ?", (now_ms(), token_hash))
    return row


def create_session(conn: sqlite3.Connection, user_id: int) -> str:
    token = secrets.token_urlsafe(32)
    ts = now_ms()
    conn.execute(
        "INSERT INTO sessions(token_hash, user_id, created_at, last_seen) VALUES (?, ?, ?, ?)",
        (sha256_hex(token.encode("utf-8")), user_id, ts, ts),
    )
    return token


def record_to_json(row: sqlite3.Row) -> dict:
    return {
        "name": row["name"],
        "schema_version": row["schema_version"],
        "revision": row["revision"],
        "origin_device": row["origin_device"],
        "modified_ms": row["modified_ms"],
        "payload": b64e(row["payload"]),
        "system_fields": b64e(row["system_fields"]),
    }


def validate_rel_path(path: str) -> str:
    path = path.replace("\\", "/").strip()
    if not path or path.startswith("/") or ".." in path.split("/"):
        raise ApiError(400, "bad_path", "invalid file path")
    if len(path) > 240 or not FILE_PATH_RE.match(path):
        raise ApiError(400, "bad_path", "invalid file path")
    return path


def user_files_root(user_id: int) -> Path:
    root = (FILES_DIR / str(user_id)).resolve()
    root.mkdir(parents=True, exist_ok=True)
    return root


def safe_under(root: Path, rel: str) -> Path:
    target = (root / rel).resolve()
    if target != root and root not in target.parents:
        raise ApiError(400, "bad_path", "path escapes storage root")
    return target


def json_bytes(value: object) -> bytes:
    return json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode("utf-8")


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = "DegenViewSync/1"

    def log_message(self, fmt: str, *args) -> None:
        # Keep routine health checks/fetches out of the journal; errors still show in stderr
        # through log_error if the handler crashes.
        if os.environ.get("DEGENVIEW_SYNC_DEBUG") == "1":
            super().log_message(fmt, *args)

    # MARK: plumbing

    def _headers(self, status: int, content_type: str, length: int, extra: dict | None = None) -> None:
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(length))
        self.send_header("Cache-Control", "no-store")
        self.send_header("X-Content-Type-Options", "nosniff")
        if extra:
            for key, value in extra.items():
                self.send_header(key, value)
        self.end_headers()

    def send_json(self, status: int, value: object) -> None:
        body = json_bytes(value)
        self._headers(status, "application/json; charset=utf-8", len(body))
        self.wfile.write(body)

    def read_body(self, limit: int) -> bytes:
        length_text = self.headers.get("Content-Length")
        if length_text is None:
            raise ApiError(411, "length_required", "Content-Length required")
        try:
            length = int(length_text)
        except ValueError:
            raise ApiError(400, "bad_length", "invalid Content-Length")
        if length < 0 or length > limit:
            raise ApiError(413, "too_large", "request body too large")
        return self.rfile.read(length) if length else b""

    def read_json(self, limit: int = MAX_JSON_BODY) -> dict:
        raw = self.read_body(limit)
        if not raw:
            return {}
        try:
            value = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError) as exc:
            raise ApiError(400, "bad_json", f"invalid JSON: {exc}")
        if not isinstance(value, dict):
            raise ApiError(400, "bad_json", "JSON object expected")
        return value

    def dispatch(self, method: str) -> None:
        parsed = urlparse(self.path)
        path = parsed.path.rstrip("/") or "/"
        query = parse_qs(parsed.query)
        try:
            if method == "GET" and path == "/health":
                self.send_json(200, {"ok": True, "version": 1})
                return
            if method == "GET" and path == "/api/status":
                self.handle_status()
                return
            if method == "POST" and path == "/api/register":
                self.handle_register()
                return
            if method == "POST" and path == "/api/login":
                self.handle_login()
                return
            if method == "GET" and path == "/api/me":
                self.handle_me()
                return
            if method == "POST" and path == "/api/logout":
                self.handle_logout()
                return
            if method == "POST" and path == "/api/sync/fetch":
                self.handle_fetch()
                return
            if method == "POST" and path == "/api/sync/send":
                self.handle_send()
                return
            if method == "POST" and path == "/api/sync/delete_all":
                self.handle_delete_all()
                return
            if method == "GET" and path == "/api/files/manifest":
                self.handle_files_manifest()
                return
            if method == "POST" and path == "/api/files/begin":
                self.handle_file_begin()
                return
            if method == "PUT" and path == "/api/files/upload":
                self.handle_file_chunk(query)
                return
            if method == "POST" and path == "/api/files/complete":
                self.handle_file_complete()
                return
            if method == "GET" and path == "/api/files/download":
                self.handle_file_download(query)
                return
            raise ApiError(404, "not_found", "unknown endpoint")
        except ApiError as exc:
            self.send_json(exc.status, {"error": exc.code, "message": exc.message})
        except (BrokenPipeError, ConnectionResetError):
            raise
        except Exception as exc:  # noqa: BLE001 - report unexpected failures as JSON
            print(f"internal error on {method} {path}: {exc!r}", flush=True)
            self.send_json(500, {"error": "internal", "message": "internal server error"})

    def do_GET(self) -> None:
        self.dispatch("GET")

    def do_POST(self) -> None:
        self.dispatch("POST")

    def do_PUT(self) -> None:
        self.dispatch("PUT")

    def do_DELETE(self) -> None:
        self.dispatch("DELETE")

    # MARK: account

    def handle_status(self) -> None:
        with DB_LOCK:
            conn = connect()
            try:
                users = conn.execute("SELECT COUNT(*) AS n FROM users").fetchone()["n"]
            finally:
                conn.close()
        self.send_json(200, {"ok": True, "setup_required": users == 0, "version": 1})

    def handle_register(self) -> None:
        body = self.read_json()
        username = str(body.get("username", "")).strip()
        password = str(body.get("password", ""))
        setup_code = str(body.get("setup_code", "")).strip()
        if not (2 <= len(username) <= 64) or any(ch.isspace() or ord(ch) < 32 for ch in username):
            raise ApiError(400, "bad_username", "username must be 2-64 characters without spaces")
        if len(password) < 8:
            raise ApiError(400, "bad_password", "password must be at least 8 characters")
        with DB_LOCK:
            conn = connect()
            try:
                conn.execute("BEGIN IMMEDIATE")
                count = conn.execute("SELECT COUNT(*) AS n FROM users").fetchone()["n"]
                if count != 0:
                    conn.rollback()
                    raise ApiError(403, "registration_closed", "this server already has an account")
                expected = read_setup_code()
                if not expected or not hmac.compare_digest(setup_code, expected):
                    conn.rollback()
                    raise ApiError(403, "bad_setup_code", "setup code is incorrect")
                ts = now_ms()
                user_hash = user_hash_for(username)
                cur = conn.execute(
                    "INSERT INTO users(username, password_hash, user_hash, created_at) VALUES (?, ?, ?, ?)",
                    (username, hash_password(password), user_hash, ts),
                )
                user_id = int(cur.lastrowid)
                conn.execute("INSERT INTO user_meta(user_id, next_tag) VALUES (?, 0)", (user_id,))
                token = create_session(conn, user_id)
                conn.commit()
            except Exception:
                try:
                    conn.rollback()
                except Exception:
                    pass
                raise
            finally:
                conn.close()
        try:
            SETUP_CODE_PATH.unlink()
        except OSError:
            pass
        self.send_json(200, {"token": token, "username": username, "user_hash": user_hash})

    def handle_login(self) -> None:
        body = self.read_json()
        username = str(body.get("username", "")).strip()
        password = str(body.get("password", ""))
        with DB_LOCK:
            conn = connect()
            try:
                row = conn.execute(
                    "SELECT id, username, password_hash, user_hash FROM users WHERE username = ? COLLATE NOCASE",
                    (username,),
                ).fetchone()
                if row is None or not verify_password(password, row["password_hash"]):
                    raise ApiError(401, "invalid_credentials", "wrong username or password")
                token = create_session(conn, int(row["id"]))
                conn.commit()
                result = {"token": token, "username": row["username"], "user_hash": row["user_hash"]}
            finally:
                conn.close()
        self.send_json(200, result)

    def handle_me(self) -> None:
        with DB_LOCK:
            conn = connect()
            try:
                user = auth_user(conn, self.headers.get("Authorization"))
                conn.commit()
                result = {"username": user["username"], "user_hash": user["user_hash"]}
            finally:
                conn.close()
        self.send_json(200, result)

    def handle_logout(self) -> None:
        with DB_LOCK:
            conn = connect()
            try:
                user = auth_user(conn, self.headers.get("Authorization"))
                conn.execute("DELETE FROM sessions WHERE token_hash = ?", (user["token_hash"],))
                conn.commit()
            finally:
                conn.close()
        self.send_json(200, {"ok": True})

    # MARK: document sync

    def handle_fetch(self) -> None:
        body = self.read_json()
        cursor = body.get("cursor") or 0
        try:
            cursor = int(cursor)
        except (TypeError, ValueError):
            raise ApiError(400, "bad_cursor", "cursor must be an integer")
        if cursor < 0:
            raise ApiError(400, "bad_cursor", "cursor must be >= 0")
        client_id = str(body.get("client_id", ""))[:160]
        with DB_LOCK:
            conn = connect()
            try:
                user = auth_user(conn, self.headers.get("Authorization"))
                user_id = int(user["id"])
                max_seq = conn.execute(
                    "SELECT COALESCE(MAX(seq), 0) AS s FROM change_log WHERE user_id = ?", (user_id,)
                ).fetchone()["s"]
                # A fresh fetch (cursor 0) starts from the beginning of the log.
                effective_cursor = 0 if cursor == 0 else cursor
                changes = conn.execute(
                    "SELECT seq, name, op, writer, tag FROM change_log WHERE user_id = ? AND seq > ? ORDER BY seq",
                    (user_id, effective_cursor),
                ).fetchall()
                names: list[str] = []
                seen: set[str] = set()
                zone_after = 0
                latest_save = 0
                for change in changes:
                    op = change["op"]
                    if op == "zone_deleted":
                        zone_after = max(zone_after, change["seq"])
                        continue
                    if op in ("forgotten",):
                        continue
                    if op == "save":
                        latest_save = max(latest_save, change["seq"])
                    if cursor != 0 and client_id and change["writer"] == client_id:
                        continue
                    name = change["name"]
                    if name and name not in seen:
                        seen.add(name)
                        names.append(name)
                zone_deleted = bool(zone_after and zone_after > latest_save)
                records: list[dict] = []
                deletions: list[str] = []
                for name in names:
                    row = conn.execute(
                        "SELECT * FROM records WHERE user_id = ? AND name = ?", (user_id, name)
                    ).fetchone()
                    if row is not None:
                        records.append(record_to_json(row))
                    else:
                        deletions.append(name)
                conn.commit()
                result = {
                    "cursor": max_seq,
                    "records": records,
                    "deletions": deletions,
                    "zone_deleted": zone_deleted,
                }
            finally:
                conn.close()
        self.send_json(200, result)

    def handle_send(self) -> None:
        body = self.read_json()
        client_id = str(body.get("client_id", ""))[:160]
        changes = body.get("changes")
        if not isinstance(changes, list):
            raise ApiError(400, "bad_changes", "changes must be a list")
        saved: list[dict] = []
        deleted: list[dict] = []
        failed: list[dict] = []
        with DB_LOCK:
            conn = connect()
            try:
                user = auth_user(conn, self.headers.get("Authorization"))
                user_id = int(user["id"])
                conn.execute("BEGIN IMMEDIATE")
                for change in changes:
                    if not isinstance(change, dict):
                        continue
                    seq = change.get("seq")
                    name = change.get("record_name")
                    op = change.get("op")
                    if not isinstance(name, str) or not NAME_RE.match(name) or len(name) > 255:
                        failed.append({
                            "seq": seq,
                            "name": name if isinstance(name, str) else "",
                            "kind": "unknown",
                            "message": "invalid record name",
                        })
                        continue
                    if op == "delete":
                        conn.execute("DELETE FROM records WHERE user_id = ? AND name = ?", (user_id, name))
                        tag = None
                        conn.execute(
                            "INSERT INTO change_log(user_id, name, op, writer, tag) VALUES (?, ?, 'delete', ?, ?)",
                            (user_id, name, client_id, tag),
                        )
                        deleted.append({"seq": seq, "name": name})
                        continue
                    if op != "save":
                        failed.append({"seq": seq, "name": name, "kind": "unknown", "message": "unknown op"})
                        continue
                    try:
                        payload = b64d(change.get("payload"))
                        fields = b64d(change.get("system_fields"))
                        if payload is None:
                            raise ValueError("missing payload")
                        if payload is None or len(payload) > 8 * 1024 * 1024:
                            raise ValueError("payload too large")
                        schema_version = int(change.get("schema_version") or 0)
                        revision = int(change.get("revision") or 0)
                        origin_device = str(change.get("origin_device") or "")
                        modified_ms = int(change.get("modified_ms") or 0)
                        entity_type = str(change.get("entity_type") or name.split(".", 1)[0])
                    except Exception as exc:  # noqa: BLE001
                        failed.append({"seq": seq, "name": name, "kind": "unknown", "message": str(exc)})
                        continue
                    held_tag = None
                    if fields is not None and len(fields) == 8:
                        held_tag = struct.unpack("<Q", fields)[0]
                    current = conn.execute(
                        "SELECT * FROM records WHERE user_id = ? AND name = ?", (user_id, name)
                    ).fetchone()
                    if current is not None and held_tag != current["tag"]:
                        failed.append({
                            "seq": seq,
                            "name": name,
                            "kind": "server_record_changed",
                            "message": "record changed on server",
                            "server_record": record_to_json(current),
                        })
                        continue
                    if current is None and held_tag is not None:
                        failed.append({
                            "seq": seq,
                            "name": name,
                            "kind": "unknown_item",
                            "message": "record no longer exists on server",
                        })
                        continue
                    meta = conn.execute("SELECT next_tag FROM user_meta WHERE user_id = ?", (user_id,)).fetchone()
                    next_tag = (int(meta["next_tag"]) if meta else 0) + 1
                    conn.execute(
                        "INSERT INTO user_meta(user_id, next_tag) VALUES (?, ?) "
                        "ON CONFLICT(user_id) DO UPDATE SET next_tag = excluded.next_tag",
                        (user_id, next_tag),
                    )
                    tag_bytes = struct.pack("<Q", next_tag)
                    ts = now_ms()
                    conn.execute(
                        """
                        INSERT INTO records(user_id, name, schema_version, revision, entity_type,
                                            origin_device, modified_ms, payload, system_fields, tag, updated_at)
                        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                        ON CONFLICT(user_id, name) DO UPDATE SET
                            schema_version = excluded.schema_version,
                            revision = excluded.revision,
                            entity_type = excluded.entity_type,
                            origin_device = excluded.origin_device,
                            modified_ms = excluded.modified_ms,
                            payload = excluded.payload,
                            system_fields = excluded.system_fields,
                            tag = excluded.tag,
                            updated_at = excluded.updated_at
                        """,
                        (user_id, name, schema_version, revision, entity_type, origin_device,
                         modified_ms, payload, tag_bytes, next_tag, ts),
                    )
                    conn.execute(
                        "INSERT INTO change_log(user_id, name, op, writer, tag) VALUES (?, ?, 'save', ?, ?)",
                        (user_id, name, client_id, next_tag),
                    )
                    saved.append({"seq": seq, "name": name, "system_fields": b64e(tag_bytes)})
                conn.commit()
            except Exception:
                try:
                    conn.rollback()
                except Exception:
                    pass
                raise
            finally:
                conn.close()
        self.send_json(200, {"saved": saved, "deleted": deleted, "failed": failed})

    def handle_delete_all(self) -> None:
        body = self.read_json()
        client_id = str(body.get("client_id", ""))[:160]
        with DB_LOCK:
            conn = connect()
            try:
                user = auth_user(conn, self.headers.get("Authorization"))
                user_id = int(user["id"])
                conn.execute("BEGIN IMMEDIATE")
                conn.execute("DELETE FROM records WHERE user_id = ?", (user_id,))
                conn.execute("UPDATE change_log SET op = 'forgotten', name = NULL WHERE user_id = ?", (user_id,))
                conn.execute(
                    "INSERT INTO change_log(user_id, name, op, writer) VALUES (?, NULL, 'zone_deleted', ?)",
                    (user_id, client_id),
                )
                conn.commit()
            finally:
                conn.close()
        self.send_json(200, {"ok": True})

    # MARK: files

    def handle_files_manifest(self) -> None:
        with DB_LOCK:
            conn = connect()
            try:
                user = auth_user(conn, self.headers.get("Authorization"))
                rows = conn.execute(
                    "SELECT path, size, sha256, mtime_ms, updated_at FROM files WHERE user_id = ? ORDER BY path",
                    (int(user["id"]),),
                ).fetchall()
                result = {
                    "files": [
                        {
                            "path": row["path"],
                            "size": row["size"],
                            "sha256": row["sha256"],
                            "mtime_ms": row["mtime_ms"],
                            "updated_at": row["updated_at"],
                        }
                        for row in rows
                    ]
                }
                conn.commit()
            finally:
                conn.close()
        self.send_json(200, result)

    def handle_file_begin(self) -> None:
        body = self.read_json()
        path = validate_rel_path(str(body.get("path", "")))
        try:
            size = int(body.get("size", -1))
            mtime_ms = int(body.get("mtime_ms", 0))
        except (TypeError, ValueError):
            raise ApiError(400, "bad_file_meta", "invalid size or mtime_ms")
        sha = str(body.get("sha256", "")).lower()
        if size < 0 or not re.fullmatch(r"[0-9a-f]{64}", sha):
            raise ApiError(400, "bad_file_meta", "invalid size or sha256")
        with DB_LOCK:
            conn = connect()
            try:
                user = auth_user(conn, self.headers.get("Authorization"))
                user_id = int(user["id"])
                existing = conn.execute(
                    "SELECT size, sha256, mtime_ms FROM files WHERE user_id = ? AND path = ?",
                    (user_id, path),
                ).fetchone()
                if existing is not None and existing["sha256"] == sha and existing["size"] == size:
                    # Already stored; refresh mtime so clients notice no new content needed.
                    conn.execute(
                        "UPDATE files SET mtime_ms = MAX(mtime_ms, ?), updated_at = ? WHERE user_id = ? AND path = ?",
                        (mtime_ms, now_ms(), user_id, path),
                    )
                    conn.commit()
                    self.send_json(200, {"completed": True, "path": path, "size": size, "sha256": sha})
                    return
                # Drop an unfinished upload of the same path for this user.
                old = conn.execute(
                    "SELECT upload_id FROM uploads WHERE user_id = ? AND path = ?", (user_id, path)
                ).fetchall()
                for row in old:
                    try:
                        (UPLOADS_DIR / f"{row['upload_id']}.part").unlink()
                    except OSError:
                        pass
                conn.execute("DELETE FROM uploads WHERE user_id = ? AND path = ?", (user_id, path))
                upload_id = secrets.token_urlsafe(24)
                conn.execute(
                    "INSERT INTO uploads(upload_id, user_id, path, size, sha256, mtime_ms, received, created_at) "
                    "VALUES (?, ?, ?, ?, ?, ?, 0, ?)",
                    (upload_id, user_id, path, size, sha, mtime_ms, now_ms()),
                )
                conn.commit()
            finally:
                conn.close()
        (UPLOADS_DIR / f"{upload_id}.part").write_bytes(b"")
        self.send_json(200, {
            "completed": False,
            "upload_id": upload_id,
            "received": 0,
            "chunk_size": 4 * 1024 * 1024,
        })

    def handle_file_chunk(self, query: dict) -> None:
        upload_id = (query.get("upload_id") or [""])[0]
        try:
            offset = int((query.get("offset") or ["-1"])[0])
        except ValueError:
            raise ApiError(400, "bad_offset", "invalid offset")
        data = self.read_body(MAX_CHUNK_BODY)
        with DB_LOCK:
            conn = connect()
            try:
                user = auth_user(conn, self.headers.get("Authorization"))
                user_id = int(user["id"])
                upload = conn.execute(
                    "SELECT * FROM uploads WHERE upload_id = ? AND user_id = ?", (upload_id, user_id)
                ).fetchone()
                if upload is None:
                    raise ApiError(404, "upload_not_found", "upload session not found")
                if offset != upload["received"]:
                    raise ApiError(409, "bad_offset", f"expected offset {upload['received']}")
                if offset + len(data) > upload["size"]:
                    raise ApiError(400, "too_much_data", "chunk exceeds declared file size")
                part = UPLOADS_DIR / f"{upload_id}.part"
                with open(part, "ab") as handle:
                    handle.write(data)
                received = offset + len(data)
                conn.execute("UPDATE uploads SET received = ? WHERE upload_id = ?", (received, upload_id))
                conn.commit()
            except Exception:
                try:
                    conn.rollback()
                except Exception:
                    pass
                raise
            finally:
                conn.close()
        self.send_json(200, {"received": received, "size": upload["size"]})

    def handle_file_complete(self) -> None:
        body = self.read_json()
        upload_id = str(body.get("upload_id", ""))
        with DB_LOCK:
            conn = connect()
            try:
                user = auth_user(conn, self.headers.get("Authorization"))
                user_id = int(user["id"])
                upload = conn.execute(
                    "SELECT * FROM uploads WHERE upload_id = ? AND user_id = ?", (upload_id, user_id)
                ).fetchone()
                if upload is None:
                    raise ApiError(404, "upload_not_found", "upload session not found")
                part = UPLOADS_DIR / f"{upload_id}.part"
                if not part.exists() or part.stat().st_size != upload["size"]:
                    raise ApiError(400, "incomplete", "file is not fully uploaded")
                digest = hashlib.sha256()
                with open(part, "rb") as handle:
                    for chunk in iter(lambda: handle.read(1024 * 1024), b""):
                        digest.update(chunk)
                if digest.hexdigest() != upload["sha256"]:
                    part.unlink(missing_ok=True)
                    conn.execute("DELETE FROM uploads WHERE upload_id = ?", (upload_id,))
                    conn.commit()
                    raise ApiError(400, "checksum_mismatch", "sha256 did not match")
                root = user_files_root(user_id)
                target = safe_under(root, upload["path"])
                target.parent.mkdir(parents=True, exist_ok=True)
                temp_target = target.with_name(target.name + f".tmp-{upload_id[:8]}")
                shutil.move(str(part), str(temp_target))
                os.replace(temp_target, target)
                ts = now_ms()
                conn.execute(
                    """
                    INSERT INTO files(user_id, path, size, sha256, mtime_ms, updated_at)
                    VALUES (?, ?, ?, ?, ?, ?)
                    ON CONFLICT(user_id, path) DO UPDATE SET
                        size = excluded.size, sha256 = excluded.sha256,
                        mtime_ms = excluded.mtime_ms, updated_at = excluded.updated_at
                    """,
                    (user_id, upload["path"], upload["size"], upload["sha256"], upload["mtime_ms"], ts),
                )
                conn.execute("DELETE FROM uploads WHERE upload_id = ?", (upload_id,))
                conn.commit()
                result = {
                    "ok": True,
                    "path": upload["path"],
                    "size": upload["size"],
                    "sha256": upload["sha256"],
                    "mtime_ms": upload["mtime_ms"],
                }
            except Exception:
                try:
                    conn.rollback()
                except Exception:
                    pass
                raise
            finally:
                conn.close()
        self.send_json(200, result)

    def handle_file_download(self, query: dict) -> None:
        path = validate_rel_path((query.get("path") or [""])[0])
        with DB_LOCK:
            conn = connect()
            try:
                user = auth_user(conn, self.headers.get("Authorization"))
                user_id = int(user["id"])
                row = conn.execute(
                    "SELECT size, sha256, mtime_ms FROM files WHERE user_id = ? AND path = ?",
                    (user_id, path),
                ).fetchone()
                if row is None:
                    raise ApiError(404, "file_not_found", "file not found")
                conn.commit()
            finally:
                conn.close()
        root = user_files_root(user_id)
        target = safe_under(root, path)
        if not target.is_file():
            raise ApiError(404, "file_not_found", "file missing on disk")
        length = target.stat().st_size
        self._headers(
            200,
            "application/octet-stream",
            length,
            {
                "X-File-Sha256": row["sha256"],
                "X-File-Mtime-Ms": str(row["mtime_ms"]),
            },
        )
        with open(target, "rb") as handle:
            shutil.copyfileobj(handle, self.wfile, 1024 * 1024)


def main() -> None:
    init_db()
    server = ThreadingHTTPServer((HOST, PORT), Handler)
    server.daemon_threads = True
    print(f"degenview-sync listening on {HOST}:{PORT}, data={DATA_DIR}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()