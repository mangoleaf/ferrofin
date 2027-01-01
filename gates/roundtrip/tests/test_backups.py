"""backups.py: what it says of a data/backups the export got wrong, and its two servers' parts against the stub."""

from contextlib import redirect_stdout
import io
from pathlib import Path
import shutil
import sys
import tempfile
import threading
import unittest

sys.path.append(str(Path(__file__).resolve().parent.parent))
sys.path.append(str(Path(__file__).resolve().parent))
import backups  # noqa: E402
from fake_server import Stub, copy, server  # noqa: E402


class Backups(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp)
        self.data, self.out = copy(self.tmp / "copy"), self.tmp / "out"

    def run_mode(self, mode, stub=None):
        """(status, printed lines) of `backups.py <mode>`, asking `stub`."""
        args = [mode, "--data-dir", str(self.data), "--out", str(self.out)]
        if stub:
            httpd = server(stub)
            threading.Thread(target=httpd.serve_forever, daemon=True).start()
            self.addCleanup(httpd.server_close)
            self.addCleanup(httpd.shutdown)
            args += ["--base-url", f"http://127.0.0.1:{httpd.server_port}"]
        said = io.StringIO()
        with redirect_stdout(said):
            status = backups.main(args)
        return status, said.getvalue().splitlines()

    def stub(self, **kwargs):
        return Stub(backups=backups.folder(self.data), **kwargs)

    def test_ferrofins_backup_stays_and_jellyfins_is_exported_and_listed(self):
        self.assertEqual(self.run_mode("create", self.stub()), (0, []))
        self.assertEqual(backups.names(self.data), ["ferrofin-backup-1.zip", backups.JELLYFIN])
        # an export that copied both
        shutil.copytree(self.data, self.out)
        status, said = self.run_mode("exported")
        self.assertEqual((status, len(said)), (1, 1))
        self.assertIn("the export's data/backups holds ['ferrofin-backup-1.zip', ", said[0])
        # one that left Ferrofin's out
        (backups.folder(self.out) / "ferrofin-backup-1.zip").unlink()
        self.assertEqual(self.run_mode("exported"), (0, []))
        self.data = self.out
        self.assertEqual(self.run_mode("listed", self.stub()), (0, []))

    def test_an_export_without_jellyfins_or_with_a_damaged_one_fails(self):
        self.assertEqual(self.run_mode("listed", self.stub()),
                         (1, [f"backups: it lists the backups [], without {backups.JELLYFIN}"]))
        self.run_mode("create", self.stub())
        self.assertEqual(self.run_mode("exported"),
                         (1, [f"backups: the export's data/backups holds [], not only {backups.JELLYFIN}"]))
        backups.folder(self.out).mkdir(parents=True)
        (backups.folder(self.out) / backups.JELLYFIN).write_bytes(b"PK")
        self.assertEqual(self.run_mode("exported"), (1, [f"backups: the export's {backups.JELLYFIN} is not the source's"]))

    def test_an_export_that_took_a_backup_from_its_source_fails(self):
        self.run_mode("create", self.stub())
        shutil.copytree(self.data, self.out)
        for directory in (self.data, self.out):
            (backups.folder(directory) / "ferrofin-backup-1.zip").unlink()
        self.assertEqual(self.run_mode("exported"),
                         (1, [f"backups: the export changed its source's data/backups, which holds ['{backups.JELLYFIN}']"]))

    def test_a_refused_backup_and_one_that_wrote_nothing_fail(self):
        status, said = self.run_mode("create", self.stub(fail="/Backup"))
        self.assertEqual((status, len(said)), (1, 1))
        self.assertIn("POST /Backup/Create 500 ", said[0])
        self.assertEqual(self.run_mode("create", self.stub(drop="/Backup")),
                         (1, ["backups: Ferrofin's backup added 0 file(s) to data/backups, not one: []"]))
        self.assertEqual(self.run_mode("listed", self.stub(fail="/Backup")), (1, ["backups: GET /Backup 500"]))


if __name__ == "__main__":
    unittest.main()
