#!/usr/bin/env python3
"""Local smoke test for sync-server/server.py (starts a temporary instance)."""
import base64
import hashlib
import json
import os
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

SERVER = Path(__file__).with_name("server.py")
PORT = 18691
BASE = f"http://127.0.0.1:{PORT}"


def call(method, path, body=None, token=None, raw=False, raw_response=False):
    data = None
    headers = {}
    if body is not None:
        if raw:
            data = body
            headers["Content-Type"] = "application/octet-stream"
        else:
            data = json.dumps(body).encode()
            headers["Content-Type"] = "application/json"
    if token:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(BASE + path, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req) as resp:
            payload = resp.read()
            return resp.status, (payload if raw_response else json.loads(payload))
    except urllib.error.HTTPError as exc:
        return exc.code, json.loads(exc.read())


with tempfile.TemporaryDirectory() as tmp:
    env = dict(os.environ, DEGENVIEW_SYNC_DATA=tmp, DEGENVIEW_SYNC_PORT=str(PORT))
    proc = subprocess.Popen([sys.executable, str(SERVER)], env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    try:
        for _ in range(50):
            try:
                if call("GET", "/health")[0] == 200:
                    break
            except Exception:
                time.sleep(0.1)
        else:
            raise RuntimeError("server did not start")
        code = (Path(tmp) / "setup_code").read_text().strip()
        st, res = call("POST", "/api/register", {"username": "tester", "password": "password123", "setup_code": code})
        assert st == 200, (st, res)
        token = res["token"]
        st, res = call("GET", "/api/me", token=token)
        assert st == 200 and res["username"] == "tester", res

        payload = base64.b64encode(b'{"x":1}').decode()
        change = {
            "seq": 1, "record_name": "setting.test", "op": "save", "entity_type": "setting",
            "schema_version": 1, "revision": 1, "origin_device": "dev-a",
            "modified_ms": 123, "payload": payload,
        }
        st, res = call("POST", "/api/sync/send", {"client_id": "a", "changes": [change]}, token)
        assert st == 200 and len(res["saved"]) == 1 and not res["failed"], res
        tag = res["saved"][0]["system_fields"]

        st, res = call("POST", "/api/sync/fetch", {"cursor": 0, "client_id": "b"}, token)
        assert st == 200 and len(res["records"]) == 1 and res["records"][0]["name"] == "setting.test", res
        cursor = res["cursor"]

        # own write is skipped on an incremental fetch
        st, res = call("POST", "/api/sync/fetch", {"cursor": 0, "client_id": "a"}, token)
        assert len(res["records"]) == 1, res
        st, res = call("POST", "/api/sync/send", {"client_id": "a", "changes": [dict(change, seq=2, revision=2)]}, token)
        assert res["failed"] and res["failed"][0]["kind"] == "server_record_changed", res

        # delete and fetch from b
        st, res = call("POST", "/api/sync/send", {"client_id": "a", "changes": [
            {"seq": 3, "record_name": "setting.test", "op": "delete"}
        ]}, token)
        assert st == 200 and res["deleted"], res
        st, res = call("POST", "/api/sync/fetch", {"cursor": cursor, "client_id": "b"}, token)
        assert "setting.test" in res["deletions"], res

        # small file upload
        content = b"hello-kline" * 1000
        digest = hashlib.sha256(content).hexdigest()
        st, res = call("POST", "/api/files/begin", {"path": "SHANGHAI/test.dat", "size": len(content), "sha256": digest, "mtime_ms": 5}, token)
        assert st == 200 and not res["completed"], res
        uid = res["upload_id"]
        st, res = call("PUT", f"/api/files/upload?upload_id={uid}&offset=0", content, token, raw=True)
        assert st == 200 and res["received"] == len(content), res
        st, res = call("POST", "/api/files/complete", {"upload_id": uid}, token)
        assert st == 200 and res["ok"], res
        st, res = call("GET", "/api/files/manifest", token=token)
        assert st == 200 and len(res["files"]) == 1, res
        st, body = call("GET", "/api/files/download?path=SHANGHAI%2Ftest.dat", token=token, raw_response=True)
        assert st == 200 and body == content, (st, len(body) if isinstance(body, bytes) else body)
        print("smoke test ok")
    finally:
        proc.terminate()
        proc.wait(timeout=5)