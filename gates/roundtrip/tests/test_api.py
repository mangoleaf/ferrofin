"""api.Server.settle against a stub whose scheduled tasks run for a while: it waits for two idle polls in a row,
and gives up with a reason once its time is out. api.Server.refresh_playlists against the fake server: it waits until
each playlist's DateLastRefreshed moved, and gives up with a reason once its time is out. api.Server.refresh_libraries
the same, each library's folder row then waited for until every library reads Idle. The fake server's copy: a poll
reads it while a write is under way."""

from contextlib import closing
import shutil
import sqlite3
import sys
import tempfile
import threading
import time
import unittest
from unittest import mock
from pathlib import Path

sys.path.append(str(Path(__file__).resolve().parent.parent))
sys.path.append(str(Path(__file__).resolve().parent))
import api  # noqa: E402
from fake_server import REFRESH_SECONDS, SHARED, Stub, copy, server  # noqa: E402


class Tasks:
    """/ScheduledTasks answers: the given states in turn, then the last one for ever."""

    def __init__(self, *states):
        self.states, self.polls, self.triggers = list(states), 0, []

    def answer(self, method, path, query, body, auth=""):
        state = self.states[min(self.polls, len(self.states) - 1)]
        self.polls += 1
        return 200, [{"Key": "RefreshLibrary", "State": "Idle"}, {"Key": "Startup", "State": state, "Triggers": self.triggers}]


class Settle(unittest.TestCase):
    def server(self, tasks):
        tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, tmp)
        httpd = server(tasks)
        threading.Thread(target=httpd.serve_forever, daemon=True).start()
        self.addCleanup(httpd.server_close)
        self.addCleanup(httpd.shutdown)
        return api.Server(f"http://127.0.0.1:{httpd.server_port}", copy(tmp / "copy"))

    def test_waits_for_a_task_that_starts_after_the_first_idle_poll(self):
        tasks = Tasks("Idle", "Running", "Running", "Idle")
        self.server(tasks).settle(timeout=10, interval=0.01)
        self.assertEqual(tasks.polls, 5)   # idle, two running, then idle twice

    def test_one_idle_poll_is_not_enough(self):
        tasks = Tasks("Idle")
        self.server(tasks).settle(timeout=10, interval=0.01)
        self.assertEqual(tasks.polls, 2)

    def test_a_task_that_never_finishes_is_a_reason(self):
        tasks = Tasks("Running")
        with self.assertRaisesRegex(api.CheckError, "a scheduled task was still running after 0 s"):
            self.server(tasks).settle(timeout=0.05, interval=0.01)
        self.assertGreater(tasks.polls, 1)   # it waited, not gave up at the first look

    def test_a_task_that_starts_at_a_time_of_day_is_a_reason(self):
        tasks = Tasks("Idle")
        tasks.triggers = [{"Type": "DailyTrigger", "TimeOfDayTicks": 0}]
        with self.assertRaisesRegex(api.CheckError, "start at a time of day: Startup;"):
            self.server(tasks).settle(timeout=10, interval=0.01)


class Served(unittest.TestCase):
    def server(self, stub, data):
        httpd = server(stub)
        threading.Thread(target=httpd.serve_forever, daemon=True).start()
        self.addCleanup(httpd.server_close)
        self.addCleanup(httpd.shutdown)
        return api.Server(f"http://127.0.0.1:{httpd.server_port}", data)

    def copy(self):
        tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, tmp)
        return copy(tmp / "copy")


class Copy(Served):
    def test_a_poll_reads_the_copy_while_a_write_is_under_way(self):
        # The copy is WAL, as Jellyfin's database is: in rollback mode a commit a busy disk held up past the poll's
        # busy timeout failed the refresh's wait with "database is locked" (gl-2045).
        db = api.database(self.copy())
        with closing(sqlite3.connect(db)) as writer, closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True,
                                                                             timeout=0)) as poll:
            writer.execute("BEGIN EXCLUSIVE")
            writer.execute("UPDATE BaseItems SET DateLastRefreshed = '2026-02-02 00:00:00'")
            self.assertEqual(poll.execute("SELECT count(*) FROM BaseItems WHERE DateLastRefreshed LIKE '2026-02-02%'")
                             .fetchone(), (0,))


class RefreshPlaylists(Served):
    def test_each_playlist_is_refreshed_in_full_and_waited_for(self):
        data = self.copy()
        stub = Stub(db=api.database(data))
        started = time.monotonic()
        self.server(stub, data).refresh_playlists(api.database(data), timeout=10, interval=0.01)
        self.assertIn(("POST", f"/Items/{SHARED}/Refresh"), stub.calls)
        self.assertGreaterEqual(time.monotonic() - started, REFRESH_SECONDS)   # the queued refresh was waited for

    def test_a_refresh_that_never_lands_is_a_reason(self):
        data = self.copy()
        with self.assertRaisesRegex(api.CheckError, "1 of 1 playlists were not refreshed after 0 s"):
            self.server(Stub(), data).refresh_playlists(api.database(data), timeout=0.05, interval=0.01)

    def test_a_refresh_of_another_mode_is_never_waited_out(self):
        data = self.copy()
        server = self.server(Stub(db=api.database(data)), data)
        original = api.Server.request

        def default_mode(self, path, method="GET", **options):
            return original(self, path.replace("FullRefresh", "Default"), method, **options)

        with mock.patch.object(api.Server, "request", default_mode):
            with self.assertRaisesRegex(api.CheckError, "were not refreshed"):
                server.refresh_playlists(api.database(data), timeout=REFRESH_SECONDS * 3, interval=0.01)

    def test_a_copy_without_playlists_is_a_reason_not_a_pass(self):
        data = self.copy()
        with closing(sqlite3.connect(api.database(data))) as db:
            db.execute("DELETE FROM BaseItems WHERE Type = ?", (api.PLAYLIST,))
            db.commit()
        with self.assertRaisesRegex(api.CheckError, "holds no playlist to refresh"):
            self.server(Stub(), data).refresh_playlists(api.database(data), timeout=1, interval=0.01)


class Busy(Stub):
    """A server whose libraries never stop refreshing."""

    def get(self, path, query):
        status, body = super().get(path, query)
        if path == "/Library/VirtualFolders":
            body = [{**folder, "RefreshStatus": "Active"} for folder in body]
        return status, body


class Shallow(Stub):
    """A server whose library refresh stamps the libraries' folder rows and nothing under them."""

    def refreshed(self, key, library=False):
        super().refreshed(key)


class RefreshLibraries(Served):
    LIBRARIES = ("1" * 32, "2" * 32)

    def test_each_library_is_refreshed_in_full_and_waited_for(self):
        data = self.copy()
        stub = Stub(db=api.database(data))
        started = time.monotonic()
        self.server(stub, data).refresh_libraries(api.database(data), timeout=10, interval=0.01)
        for key in self.LIBRARIES:
            self.assertIn(("POST", f"/Items/{key}/Refresh"), stub.calls)
        # its folder's stamp, then its children: the wait ends only once every library reads Idle again
        self.assertGreaterEqual(time.monotonic() - started, 2 * REFRESH_SECONDS)

    def test_a_refresh_that_never_lands_is_a_reason(self):
        data = self.copy()
        with self.assertRaisesRegex(api.CheckError, "2 of 2 libraries were not refreshed after 0 s"):
            self.server(Stub(), data).refresh_libraries(api.database(data), timeout=0.05, interval=0.01)

    def test_a_library_that_never_stops_refreshing_is_a_reason(self):
        data = self.copy()
        with self.assertRaisesRegex(api.CheckError, "2 of 2 libraries were still refreshing after 1 s"):
            # past the stamps' REFRESH_SECONDS
            self.server(Busy(db=api.database(data)), data).refresh_libraries(api.database(data), timeout=1,
                                                                              interval=0.01)

    def test_a_refresh_that_reaches_no_item_is_a_reason(self):
        data = self.copy()
        with self.assertRaisesRegex(api.CheckError, "the libraries' refresh stamped no item but their folders after 1 s"):
            self.server(Shallow(db=api.database(data)), data).refresh_libraries(api.database(data), timeout=1,
                                                                                interval=0.01)

    def test_no_library_or_one_with_no_folder_row_is_a_reason_not_a_pass(self):
        data = self.copy()
        stub = Stub(db=api.database(data))
        with closing(sqlite3.connect(api.database(data))) as db:
            db.execute("DELETE FROM BaseItems WHERE Type = ?", (api.LIBRARY,))
            db.commit()
        with self.assertRaisesRegex(api.CheckError, "2 of 2 libraries have no folder row in the copy's database"):
            self.server(stub, data).refresh_libraries(api.database(data), timeout=1, interval=0.01)
        stub.libraries = []
        with self.assertRaisesRegex(api.CheckError, "the copy has no library to refresh"):
            self.server(stub, data).refresh_libraries(api.database(data), timeout=1, interval=0.01)
        self.assertNotIn("POST", [method for method, _ in stub.calls])   # nothing refreshed on the way


class Send(unittest.TestCase):
    def test_a_binary_body_is_no_json_but_its_status_counts(self):
        from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

        class Image(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_GET(self):
                body = b"\xff\xd8\xff\xe0 a jpeg"
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, tmp)
        httpd = ThreadingHTTPServer(("127.0.0.1", 0), Image)
        threading.Thread(target=httpd.serve_forever, daemon=True).start()
        self.addCleanup(httpd.server_close)
        self.addCleanup(httpd.shutdown)
        server = api.Server(f"http://127.0.0.1:{httpd.server_port}", copy(tmp / "copy"))
        self.assertEqual(server.send("GET", "/Items/x/Images/Primary/0"), (200, None))


if __name__ == "__main__":
    unittest.main()
