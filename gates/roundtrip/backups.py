#!/usr/bin/env python3
"""The backups in a round trip's data/backups (stdlib only): the export leaves out the ones Ferrofin made, which
Jellyfin cannot restore and which can hold a whole database, and copies the ones Jellyfin made before adoption.

    backups.py create --base-url URL --data-dir DIR    put a backup of Jellyfin's into DIR's data/backups (JELLYFIN),
                                                       then have the Ferrofin at URL make one of its own beside it
    backups.py exported --data-dir DIR --out OUT       the export OUT holds Jellyfin's as it was and no other, and DIR,
                                                       which it was made from, both
    backups.py listed --base-url URL --data-dir DIR    the Jellyfin at URL finds its own (one of Ferrofin's it never
                                                       lists: BackupService.GetManifest cannot read its manifest)

Exit status 0; 1 with one line per reason.
"""

import argparse
import json
from pathlib import Path, PurePosixPath
import sys
import zipfile

import api

#: The backup of Jellyfin's: its name as BackupService.CreateBackupAsync gives one, with every member BackupManifest
#: requires, as a release older than the one under test wrote it.
JELLYFIN = "jellyfin-backup-20260101000000.zip"
MANIFEST = {"ServerVersion": "10.11.8", "BackupEngineVersion": "0.2.0", "DateCreated": "2026-01-01T00:00:00+00:00",
            "DatabaseTables": [], "Options": {"Metadata": False, "Trickplay": False, "Subtitles": False, "Database": True}}


def folder(data_dir):
    return Path(data_dir) / "data" / "backups"


def names(data_dir):
    """What the data directory's data/backups holds, sorted; nothing when there is none."""
    kept = folder(data_dir)
    return sorted(entry.name for entry in kept.iterdir()) if kept.is_dir() else []


def create(server, data_dir):
    """Problem lines: Jellyfin's backup written, then one of Ferrofin's made beside it."""
    folder(data_dir).mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(folder(data_dir) / JELLYFIN, "w") as archive:
        archive.writestr("manifest.json", json.dumps(MANIFEST))
    before = names(data_dir)
    status, _ = server.send("POST", "/Backup/Create", {"Database": True})
    if status != 200:
        return [f"POST /Backup/Create {status} (Ferrofin wants 5 GiB free, and logs the reason)"]
    made = [name for name in names(data_dir) if name not in before]
    return [] if len(made) == 1 else [f"Ferrofin's backup added {len(made)} file(s) to data/backups, not one: {made}"]


def exported(data_dir, out):
    """Problem lines: the export's data/backups against the one it was made from."""
    problems, source, copied = [], names(data_dir), names(out)
    if JELLYFIN not in source or len(source) < 2:
        problems.append(f"the export changed its source's data/backups, which holds {source}")
    if copied != [JELLYFIN]:
        problems.append(f"the export's data/backups holds {copied}, not only {JELLYFIN}")
    elif JELLYFIN in source and (folder(out) / JELLYFIN).read_bytes() != (folder(data_dir) / JELLYFIN).read_bytes():
        problems.append(f"the export's {JELLYFIN} is not the source's")
    return problems


def listed(server):
    """Problem lines: Jellyfin's backup is not in the server's list."""
    status, backups = server.send("GET", "/Backup")
    if status != 200 or not isinstance(backups, list):
        return [f"GET /Backup {status}"]
    found = sorted(PurePosixPath(backup["Path"]).name for backup in backups)
    return [] if JELLYFIN in found else [f"it lists the backups {found}, without {JELLYFIN}"]


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("mode", choices=("create", "exported", "listed"))
    parser.add_argument("--data-dir", required=True)
    parser.add_argument("--base-url")
    parser.add_argument("--out")
    args = parser.parse_args(argv)
    try:
        if args.mode == "exported":
            problems = exported(args.data_dir, args.out)
        else:
            server = api.Server(args.base_url, args.data_dir)
            problems = create(server, args.data_dir) if args.mode == "create" else listed(server)
    except (api.CheckError, OSError, ValueError, KeyError, TypeError) as error:
        problems = [f"{type(error).__name__}: {error}"]
    for problem in problems:
        print(f"backups: {problem}")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
