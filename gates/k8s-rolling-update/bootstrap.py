#!/usr/bin/env python3
"""Bootstrap a library and a playable item on the rolling-update gate's server.

Creates an admin session, a movie library over the mounted media, scans it,
waits for one item, and writes {token, user, stream} JSON. Stdlib only.

    bootstrap.py BASE_URL ADMIN_USER ADMIN_PASSWORD LIBRARY_PATH OUT_JSON [TIMEOUT_S]
"""

from __future__ import annotations

import json
import os
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

DEVICE = "rolling-bootstrap"
AUTH = f'MediaBrowser Client="rolling-bootstrap", Device="{DEVICE}", DeviceId="{DEVICE}", Version="1"'


def request(base, method, path, token=None, body=None, timeout_s=30.0):
    headers = {"Authorization": AUTH + (f', Token="{token}"' if token else "")}
    data = json.dumps(body).encode() if body is not None else None
    if data is not None:
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(base + path, data=data, method=method, headers=headers)
    with urllib.request.urlopen(req, timeout=timeout_s) as response:
        payload = response.read()
    return json.loads(payload) if payload else None


def main(argv):
    if len(argv) < 6:
        print(__doc__, file=sys.stderr)
        return 2
    base, username, password, library_path, out = argv[1:6]
    timeout_s = float(argv[6]) if len(argv) > 6 else float(os.environ.get("BOOTSTRAP_TIMEOUT_S", "300"))
    base = base.rstrip("/")
    login = request(base, "POST", "/Users/AuthenticateByName", body={"Username": username, "Pw": password})
    token = login["AccessToken"]
    user = login["User"]["Id"]
    options = {
        "LibraryOptions": {
            "EnableRealtimeMonitor": False,
            "TypeOptions": [{"Type": "Movie", "MetadataFetchers": [], "ImageFetchers": []}],
        }
    }
    query = urllib.parse.urlencode({"name": "RollingMovies", "collectionType": "movies", "paths": library_path, "refreshLibrary": "false"})
    try:
        request(base, "POST", "/Library/VirtualFolders?" + query, token, options)
    except urllib.error.HTTPError:
        pass  # already created by an earlier attempt in this namespace
    folders = request(base, "GET", "/Library/VirtualFolders", token)
    folder = next(item for item in folders if item.get("Name") == "RollingMovies")
    library_id = folder["ItemId"]
    request(base, "POST", f"/Items/{library_id}/Refresh?Recursive=true&MetadataRefreshMode=Default", token, {})
    deadline = time.monotonic() + timeout_s
    item_id = None
    while time.monotonic() < deadline:
        listed = request(base, "GET", "/Items?" + urllib.parse.urlencode({"Recursive": "true", "IncludeItemTypes": "Movie", "Limit": "1", "ParentId": library_id}), token)
        items = (listed or {}).get("Items") or []
        if items:
            item_id = items[0]["Id"]
            break
        time.sleep(1)
    if not item_id:
        print("bootstrap: no movie appeared in the library before the timeout", file=sys.stderr)
        return 1
    fd = os.open(out + ".tmp", os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as handle:
        json.dump({"token": token, "user": user, "stream": item_id}, handle, indent=2)
        handle.write("\n")
    os.chmod(out + ".tmp", 0o600)
    os.replace(out + ".tmp", out)
    print(f"bootstrap: library {library_id}, item {item_id}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
