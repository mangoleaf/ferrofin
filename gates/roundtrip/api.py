#!/usr/bin/env python3
"""HTTP access to a server running on a round-trip copy, shared by the stages (stdlib only).

Credentials come from the copy's own database at run time (its newest API key) and are never
written anywhere, as for gates/adoption/smoke.sh. The client is gates/adoption/metadata.py's, which
already waits for a library scan the way the adoption gate does; this adds requests with a body.

    api.py scan   --base-url URL --data-dir DIR [--timeout S]   POST /Library/Refresh, wait until it completed
    api.py settle --base-url URL --data-dir DIR [--timeout S]   wait until no scheduled task is running;
                                                               one that starts at a time of day is a reason
    api.py refresh-playlists --base-url URL --data-dir DIR [--timeout S]
                                                               a full metadata refresh of every playlist, waited for
    api.py refresh-libraries --base-url URL --data-dir DIR [--timeout S]
                                                               a full metadata refresh of every library, waited for

Exit status 0 when done, 1 with one line on stdout saying why not.
"""

import argparse
from contextlib import closing
import http.client
import json
import os
from pathlib import Path
import sqlite3
import sys
import time
import urllib.error
import urllib.request

sys.path.append(str(Path(__file__).resolve().parents[1] / "adoption"))
import metadata  # noqa: E402  (gates/adoption/metadata.py: Api, CheckError)

CheckError = metadata.CheckError
#: A playlist's stored type in BaseItems.
PLAYLIST = "MediaBrowser.Controller.Playlists.Playlist"
#: A library's folder row's stored type in BaseItems, and its folders', which its refresh stamps before their children.
LIBRARY = "MediaBrowser.Controller.Entities.CollectionFolder"
FOLDERS = (LIBRARY, "MediaBrowser.Controller.Entities.Folder")
#: How long one request may take, in seconds, before the server counts as not answering it.
REQUEST_SECONDS = 30
#: How often a wait polls the scheduled tasks, or the playlists' or the libraries' refresh, in seconds. The gate's own
#: tests set ROUNDTRIP_POLL_SECONDS short: their fake server is idle at once, and these waits still sleep between polls.
POLL_SECONDS = float(os.environ.get("ROUNDTRIP_POLL_SECONDS") or 2)


def database(data_dir):
    """The copy's jellyfin.db: <data dir>/data/jellyfin.db, the layout Ferrofin and Jellyfin's image share."""
    return Path(data_dir) / "data" / "jellyfin.db"


class Server(metadata.Api):
    """A server on a copy, as its newest API key (an administrator)."""

    def __init__(self, base, data_dir):
        super().__init__(base, database(data_dir))

    def request(self, path, method="GET", image=False, missing_ok=False):
        """metadata.Api.request (the scan and settle polls), with a connection the server drops a CheckError,
        as in send."""
        try:
            return super().request(path, method, image=image, missing_ok=missing_ok)
        except (OSError, http.client.HTTPException) as error:
            raise CheckError(f"{method} {path.split('?')[0]}: no answer ({type(error).__name__})") from None

    def send(self, method, path, body=None, auth=None, content_type="application/json"):
        """(status, decoded JSON or None: None for a body that is not JSON, an image's say) for one request;
        never raises for an HTTP status.
        auth: the Authorization header to send instead of the API key's. A bytes body is sent as it is,
        with content_type (an image upload); any other body as JSON."""
        data = body if isinstance(body, bytes) else None if body is None else json.dumps(body).encode()
        headers = {"Authorization": auth or self.auth}
        if data is not None:
            headers["Content-Type"] = content_type
        request = urllib.request.Request(self.base + path, data=data, method=method, headers=headers)
        try:
            with urllib.request.urlopen(request, timeout=REQUEST_SECONDS) as response:
                raw = response.read()
                status = response.status
        except urllib.error.HTTPError as error:
            status, raw = error.code, b""
            error.close()
        # URLError and timeouts are OSErrors; a connection the server drops is http.client's own.
        except (OSError, http.client.HTTPException) as error:
            raise CheckError(f"{method} {path.split('?')[0]}: no answer ({type(error).__name__})") from None
        try:
            return status, (json.loads(raw) if raw else None)
        except (json.JSONDecodeError, UnicodeDecodeError):   # binary bytes fail decoding before parsing
            return status, None

    def settle(self, timeout, interval=POLL_SECONDS):
        """Wait until no scheduled task is running (a library scan, a startup task): idle on two polls
        `interval` apart, since a startup task can begin a moment after the server first answers. A task that
        starts at a time of day is a reason (metadata.require_no_daily_tasks): both stages turn theirs off."""
        deadline, idle = time.monotonic() + timeout, 0
        while True:
            tasks = self.request("/ScheduledTasks")
            if not isinstance(tasks, list):
                raise CheckError("the scheduled task list is not a list")
            idle = idle + 1 if all(isinstance(t, dict) and t.get("State") == "Idle" for t in tasks) else 0
            if idle == 2:
                return metadata.require_no_daily_tasks(tasks)
            if time.monotonic() >= deadline:
                raise CheckError(f"a scheduled task was still running after {timeout:.0f} s")
            time.sleep(interval)

    def refresh_playlists(self, db, timeout, interval=POLL_SECONDS):
        """A full metadata refresh of every playlist the copy's database `db` holds, replacing nothing: jellyfin-web's
        "Refresh metadata" without "Replace existing metadata", for the metadata only (no image refresh, which could
        build a playlist collage Ferrofin lacks), waited for: no task shows a queued refresh, so each
        playlist's DateLastRefreshed must change, which a full refresh saves once its providers succeeded
        (MetadataService.RefreshMetadata; a failed one is given up at `timeout`). The refresh runs every metadata
        reader, playlist.xml's included, whatever the file's time. A database with no playlist is a reason: the
        check would otherwise pass having refreshed nothing."""
        def stamps():
            with closing(metadata.connect(db)) as conn:
                return dict(conn.execute('SELECT "Id", "DateLastRefreshed" FROM "BaseItems" WHERE "Type" = ?',
                                         (PLAYLIST,)))
        before = stamps()
        if not before:
            raise CheckError("the copy's database holds no playlist to refresh")
        for key in before:
            self.request(f"/Items/{metadata.item_id(key)}/Refresh?metadataRefreshMode=FullRefresh", method="POST")
        deadline = time.monotonic() + timeout
        while True:
            after = stamps()
            waiting = [key for key, stamp in before.items() if key in after and after[key] == stamp]
            if not waiting:
                return
            if time.monotonic() >= deadline:
                raise CheckError(f"{len(waiting)} of {len(before)} playlists were not refreshed after {timeout:.0f} s")
            time.sleep(interval)

    def refresh_libraries(self, db, timeout, interval=POLL_SECONDS):
        """A full metadata refresh of every library /Library/VirtualFolders lists, replacing nothing, for the metadata
        only, as the playlists' (refresh_playlists): a full refresh saves every item it reaches, probes every file again
        and scores each item's parental rating again (MetadataService.RefreshMetadata, BaseItem.OnMetadataChanged).
        No task shows it, so it is waited for in two steps: each library's folder row in the copy's database `db` has a
        new DateLastRefreshed, which its queued refresh saves before it refreshes the library's children
        (ProviderManager.RefreshItem); then /Library/VirtualFolders reports every library's RefreshStatus Idle on two
        polls in a row (Active while its folders' children are refreshed, Queued while it waits its turn:
        LibraryManager.GetVirtualFolderInfo). A copy with no library, a library with no folder row, or a refresh that
        stamped no item but the folders is a reason: the window would show nothing having refreshed nothing."""
        def libraries():
            found = self.request("/Library/VirtualFolders")
            if not isinstance(found, list) or not all(isinstance(f, dict) for f in found):
                raise CheckError("the library list is not a list")
            return found

        def stamps():
            """{item id: (its type, its DateLastRefreshed)} of every item."""
            with closing(metadata.connect(db)) as conn:
                return {metadata.item_id(key): (kind, stamp) for key, kind, stamp in conn.execute(
                    'SELECT "Id", "Type", "DateLastRefreshed" FROM "BaseItems"')}
        keys = [str(f.get("ItemId") or "") for f in libraries()]
        if not keys:
            raise CheckError("the copy has no library to refresh")
        before = stamps()
        if missing := [key or "?" for key in keys if before.get(key, ("",))[0] != LIBRARY]:
            raise CheckError(f"{len(missing)} of {len(keys)} libraries have no folder row in the copy's database")
        for key in keys:   # Recursive is no parameter of the endpoint: it only mirrors jellyfin-web's request
            self.request(f"/Items/{key}/Refresh?Recursive=true&metadataRefreshMode=FullRefresh&imageRefreshMode=None",
                         method="POST")
        deadline, idle = time.monotonic() + timeout, 0
        while True:
            after = stamps()
            waiting = [key for key in keys if key in after and after[key] == before[key]]
            reached = any(kind not in FOLDERS and key in after and after[key][1] != stamp
                          for key, (kind, stamp) in before.items())
            busy = [f for f in libraries() if f.get("RefreshStatus") != "Idle"]
            idle = idle + 1 if not waiting and reached and not busy else 0
            if idle == 2:
                return
            if time.monotonic() >= deadline:
                if waiting:
                    raise CheckError(f"{len(waiting)} of {len(keys)} libraries were not refreshed after {timeout:.0f} s")
                if not reached:
                    raise CheckError(f"the libraries' refresh stamped no item but their folders after {timeout:.0f} s")
                raise CheckError(f"{len(busy)} of {len(keys)} libraries were still refreshing after {timeout:.0f} s")
            time.sleep(interval)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("mode", choices=("scan", "settle", "refresh-playlists", "refresh-libraries"))
    parser.add_argument("--base-url", required=True)
    parser.add_argument("--data-dir", required=True)
    parser.add_argument("--timeout", type=float, default=600)   # seconds a wait may take; the stages pass SCAN_TIMEOUT
    args = parser.parse_args(argv)
    try:
        server = Server(args.base_url, args.data_dir)
        if args.mode == "scan":
            server.scan(args.timeout)
        elif args.mode == "refresh-playlists":
            server.refresh_playlists(database(args.data_dir), args.timeout)
        elif args.mode == "refresh-libraries":
            server.refresh_libraries(database(args.data_dir), args.timeout)
        else:
            server.settle(args.timeout)
    except CheckError as error:
        print(error)
        return 1
    except (OSError, ValueError, sqlite3.Error) as error:
        print(f"cannot reach the server or read the copy: {type(error).__name__}: {error}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
