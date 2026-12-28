#!/usr/bin/env python3
"""Add the DegenView sync reverse proxy inside the existing blog server block."""
from pathlib import Path
import re
import shutil
import time

CONF = Path("/www/server/panel/vhost/nginx/me.born.nyc.mn.conf")
LOCATION = """
    # DEGENVIEW-SYNC-BEGIN
    location ^~ /degenview-sync/ {
        client_max_body_size 64m;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_buffering off;
        proxy_read_timeout 120s;
        proxy_send_timeout 120s;
        proxy_pass http://127.0.0.1:18600/;
    }
    # DEGENVIEW-SYNC-END
"""

text = CONF.read_text(encoding="utf-8")
if "DEGENVIEW-SYNC-BEGIN" in text:
    text = re.sub(r"\n    # DEGENVIEW-SYNC-BEGIN.*?# DEGENVIEW-SYNC-END\n", "\n", text, flags=re.S)
if "location ^~ /degenview-sync/" in text:
    raise SystemExit("a degenview-sync location already exists without our marker; refusing to patch")
backup = CONF.with_name(CONF.name + f".bak-{time.strftime('%Y%m%d-%H%M%S')}")
shutil.copy2(CONF, backup)
needle = "    #PHP-INFO-START"
if needle not in text:
    raise SystemExit("PHP-INFO-START marker not found")
text = text.replace(needle, LOCATION + "\n" + needle, 1)
CONF.write_text(text, encoding="utf-8")
print(f"patched {CONF}; backup={backup}")