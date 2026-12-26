#!/usr/bin/env python3
"""Build and validate small synthetic Jellyfin adoption fixtures.

All media and accounts are invented. Jellyfin creates the source state through its
API; each supported release supplies its own expected responses before adoption.
A few states no API produces (non-US ratings, conflicting user data, a dangling parent
chain, legacy LinkedChildren entries) are written into the stopped 10.11.8 fixture and
inherited by every later one, except that the 12.0 lineage (12.0, 12.1-from-12,
12.2-from-12, 12.2-from-121, 12.3-from-122, 12.4-from-123) starts without the dangling
chain, which Jellyfin 12.0 cannot migrate (NO_ORPHAN_CLEANUP); for those, the oracle
release's own result (preservation.ORACLE) is the expectation on every path. A fixture in LAYOUTS
is written by Jellyfin in another directory layout than its image's /config (Debian's).
"""

import argparse
from contextlib import closing, contextmanager
import json
import hashlib
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import sys

from metadata import CheckError
from synthetic_fixture import (Api, SEEDED_ONLY, USERS, drop_dangling_chain, require_populated, seed,
                               seed_database, wait_for_live_members)
from synthetic_media import generate


VERSIONS = (
    ("jellyfin-10.11.8", "10.11.8", None),
    ("jellyfin-10.11.9", "10.11.9", "jellyfin-10.11.8"),
    ("jellyfin-10.11.10", "10.11.10", "jellyfin-10.11.8"),
    ("jellyfin-10.11.11", "10.11.11", "jellyfin-10.11.8"),
    ("jellyfin-12.0", "12.0", "jellyfin-10.11.8"),
    ("jellyfin-12.1-from-10", "12.1", "jellyfin-10.11.8"),
    ("jellyfin-12.1-from-12", "12.1", "jellyfin-12.0"),
    ("jellyfin-12.2-from-10", "12.2", "jellyfin-10.11.8"),
    ("jellyfin-12.2-from-12", "12.2", "jellyfin-12.0"),
    ("jellyfin-12.2-from-121", "12.2", "jellyfin-12.1-from-12"),
    ("jellyfin-12.2-fresh", "12.2", None),
    ("jellyfin-12.3-from-122", "12.3", "jellyfin-12.2-from-121"),
    ("jellyfin-12.3-from-10", "12.3", "jellyfin-10.11.8"),
    ("jellyfin-12.3-fresh", "12.3", None),
    ("jellyfin-12.4-from-123", "12.4", "jellyfin-12.3-from-122"),
    ("jellyfin-12.4-from-10", "12.4", "jellyfin-10.11.8"),
    ("jellyfin-12.4-fresh", "12.4", None),
    ("jellyfin-12.4-debian", "12.4", None),
)
# Releases whose own migration cannot start on the seeded dangling chain; their copy
# drops it first, and every fixture built from them inherits that (drop_dangling_chain).
NO_ORPHAN_CLEANUP = {"12.0"}
# Fixtures that are a release's own first run (parent None, version 12.x), seeded only through
# that release's API. A first-run install has none of the aged states seed_database injects, so
# these carry no seeds: they are validated live by gates/adoption/run.sh (its FIXTURE_TABLE), which
# proves the fresh-install EF id set and schema adopt, not by the seed-driven preservation
# matrix (run_matrix), which has nothing to compare and skips them.
FRESH_INSTALL = {"jellyfin-12.2-fresh", "jellyfin-12.3-fresh", "jellyfin-12.4-fresh", "jellyfin-12.4-debian"}
# Where a Debian package keeps Jellyfin's program data, configuration, cache and logs, apart (the
# image keeps the first two in /config).
DEBIAN = {"data": "/var/lib/jellyfin", "config": "/etc/jellyfin", "cache": "/var/cache/jellyfin",
          "log": "/var/log/jellyfin"}
# Fixtures Jellyfin writes in another layout than its image's, {fixture: layout}: a first run whose
# stored absolute paths name that layout's directories. On the host the fixture directory is still
# the program data, with the configuration in config/ and the logs in log/ (mounted apart), so every
# reader of <fixture>/data/jellyfin.db is unchanged. synthetic-ready.json records the layout, and
# gates/adoption/run.sh adopts such a fixture into Ferrofin's own directories, as a package
# migration does, so the boot repair has those paths to point at the copies.
LAYOUTS = {"jellyfin-12.4-debian": DEBIAN}
# The release every round trip returns to (gates/roundtrip), and the fixtures first_start gives a first
# start of that release on a throwaway copy: every older fixture no fixture of that release is built from
# (the build log of one built from it, 12.4-from-10 on 10.11.8, is that first start already).
RETURN_RELEASE = "12.4"
FIRST_STARTS = tuple(name for name, version, _ in VERSIONS if version != RETURN_RELEASE and name not in
                     {parent for _, release, parent in VERSIONS if release == RETURN_RELEASE})


def carries_chain(name):
    """Whether fixture `name` was built without passing through a NO_ORPHAN_CLEANUP release."""
    parents = {fixture: (version, parent) for fixture, version, parent in VERSIONS}
    while name:
        version, name = parents[name]
        if version in NO_ORPHAN_CLEANUP:
            return False
    return True


def recipe():
    directory = Path(__file__).parent
    return hashlib.sha256(b"".join((directory / name).read_bytes() for name in (
        "synthetic.py", "synthetic_media.py", "synthetic_fixture.py", "preservation.py", "user_accounts.py",
        # seed() scans and waits through its Api.scan
        "metadata.py"))).hexdigest()


def save(path, data):
    with open(path, "w") as output:
        os.fchmod(output.fileno(), 0o600)
        json.dump(data, output, indent=2, sort_keys=True)


def mounts(config, cache, layout=None):
    """The docker arguments that give Jellyfin `config` as its program data and `cache` as its
    cache: at the image's /config and /cache, or at `layout`'s directories (LAYOUTS), with the
    configuration and logs in config/ and log/ of `config`."""
    if not layout:
        return ["-v", f"{config}:/config", "-v", f"{cache}:/cache"]
    for folder in ("config", "log"):
        # Made here: docker would make a missing mount source itself, owned by root.
        (config / folder).mkdir(exist_ok=True)
    return ["-v", f"{config}:{layout['data']}", "-v", f"{config / 'config'}:{layout['config']}",
            "-v", f"{cache}:{layout['cache']}", "-v", f"{config / 'log'}:{layout['log']}",
            "-e", f"JELLYFIN_DATA_DIR={layout['data']}", "-e", f"JELLYFIN_CONFIG_DIR={layout['config']}",
            "-e", f"JELLYFIN_CACHE_DIR={layout['cache']}", "-e", f"XDG_CACHE_HOME={layout['cache']}",
            "-e", f"JELLYFIN_LOG_DIR={layout['log']}"]


def require_layout(db, layout):
    """Fail the build unless Jellyfin stored its paths in `layout`: the root folder under its
    program data and every profile image under its configuration directory. A Jellyfin that kept
    its image's /config would leave a fixture with no move to test."""
    with closing(sqlite3.connect(Path(db).resolve().as_uri() + "?mode=ro", uri=True)) as conn:
        roots = [path for (path,) in conn.execute(
            'SELECT "Path" FROM "BaseItems" WHERE "Type" = \'MediaBrowser.Controller.Entities.AggregateFolder\'')]
        profiles = [path for (path,) in conn.execute('SELECT "Path" FROM "ImageInfos"')]
    if roots != [layout["data"] + "/root"]:
        raise CheckError(f"the fixture's root folder is {roots}, not under {layout['data']}: its layout was not used")
    if not profiles or any(not path.startswith(layout["config"] + "/users/") for path in profiles):
        raise CheckError(f"the fixture's profile images are not all under {layout['config']}: its layout was not used")


@contextmanager
def server(image, config, media, name, port, ferrofin=False, layout=None):
    if ferrofin and layout:
        raise ValueError("a layout is Jellyfin's; Ferrofin boots in its image's /config")
    cache = config.parent / (config.name + "-cache")
    cache.mkdir(exist_ok=True)
    command = ["docker", "run", "-d", "--name", name, "--user", f"{os.getuid()}:{os.getgid()}",
               "-p", f"127.0.0.1:{port}:8096", *mounts(config, cache, layout),
               "-v", f"{media}:/media:ro", "-e", "HTTP_PROXY=http://127.0.0.1:9",
               "-e", "HTTPS_PROXY=http://127.0.0.1:9", "-e", "NO_PROXY=127.0.0.1,localhost"]
    if ferrofin:
        command += ["-e", "FERROFIN_DATA_DIR=/config", "-e", "FERROFIN_CACHE_DIR=/cache", "-e", "FERROFIN_ENABLE_METRICS=true"]
        # As lib.sh adoption_no_daily_tasks: no task that starts at a time of day.
        (config / "config").mkdir(exist_ok=True)
        shutil.copy(Path(__file__).with_name("task_triggers.json"), config / "config")
    subprocess.run(command + [image], check=True, stdout=subprocess.DEVNULL)
    try:
        api = Api(f"http://127.0.0.1:{port}")
        api.ready()
        yield api
    finally:
        subprocess.run(["docker", "stop", "-t", "60", name], check=True, stdout=subprocess.DEVNULL)
        with open(config.parent / (config.name + ".server.log"), "w") as output:
            subprocess.run(["docker", "logs", name], stdout=output, stderr=subprocess.STDOUT, check=True)
        # -v: the anonymous volumes of the image's VOLUMEs no mount covered (a layout's /config).
        subprocess.run(["docker", "rm", "-v", name], check=True, stdout=subprocess.DEVNULL)


def build(root, only, port):
    root.mkdir(parents=True, exist_ok=True)
    if not (root / "media").exists():
        generate(root / "media", "jellyfin/jellyfin:10.11.8")
    for name, version, parent in VERSIONS:
        if only and name != only:
            continue
        config = root / name
        if config.exists():
            ready = config / "synthetic-ready.json"
            if ready.exists() and json.loads(ready.read_text()).get("fixture") == name:
                if json.loads(ready.read_text()).get("recipe") != recipe():
                    raise CheckError("synthetic recipe changed; build in a new fixture directory")
                print(name + " already built", flush=True)
                continue
            if not (config / "synthetic.json").exists():
                raise CheckError("incomplete synthetic fixture exists; inspect it before rebuilding")
        elif parent:
            shutil.copytree(root / parent, config)
        else:
            config.mkdir()
        if version in NO_ORPHAN_CLEANUP and (config / "synthetic.json").exists():
            # Idempotent, so an interrupted build that resumes here drops it again.
            drop_dangling_chain(config / "data/jellyfin.db",
                                json.loads((config / "synthetic.json").read_text())["seeds"])
        layout = LAYOUTS.get(name)
        with server("jellyfin/jellyfin:" + version, config, root / "media", "synthetic-builder", port,
                    layout=layout) as api:
            if (config / "synthetic.json").exists():
                manifest = json.loads((config / "synthetic.json").read_text())
                api = api.login(USERS[0])
                api.idle()
                if parent:
                    api.scan(300, interval=1)
            else:
                manifest = seed(api.base)
                # Only seed_database reads the live members, from 10.11's LinkedChildren JSON;
                # 12.x keeps them in their own table, where this wait would never see them.
                if name not in FRESH_INSTALL:
                    wait_for_live_members(config / "data/jellyfin.db", manifest)
                api = api.login(USERS[0])
            save(config / "synthetic.json", manifest)
            # Added by the preservation checker; a source-version baseline is
            # required so migrations between Jellyfin versions are not guessed.
            from preservation import snapshot, validate
            baseline = snapshot(api, manifest)
            validate(baseline, manifest)
            save(config / "preservation.json", baseline)
        # A first-run install (FRESH_INSTALL) has none of the aged states seed_database injects;
        # it carries no seeds and is validated live by gates/adoption/run.sh, not the preservation
        # matrix, so the whole seed step is skipped for it.
        if name not in FRESH_INSTALL:
            if not parent:
                # States no API produces, written with the server stopped. The 10.11.8
                # baseline above predates them; every later fixture inherits them.
                manifest["seeds"] = seed_database(config / "data/jellyfin.db", manifest)
                save(config / "synthetic.json", manifest)
            # What this release left of the seeds: its own boot and scan act on them first.
            from preservation import RUNS_12_2_ROUTINES, seed_state, validate_oracle, validate_seed_state
            state = seed_state(config / "data/jellyfin.db", manifest["seeds"])
            validate_seed_state(state, manifest["seeds"], version)
            if version in RUNS_12_2_ROUTINES:
                validate_oracle(config / "data/jellyfin.db", manifest, version)
                # The chain's expectation (gone, history on the placeholder) is what real
                # 12.2 and every later release must have done wherever it saw the chain.
                if carries_chain(name) and (state["orphans"] or state["history"] != "placeholder"):
                    raise CheckError(f"Jellyfin {version} left the dangling chain as {state['orphans']}, "
                                     f"history {state['history']}; the run's expectation is wrong")
            save(config / "seeds.json", state)
        require_populated(config / "data/jellyfin.db", SEEDED_ONLY if name in FRESH_INSTALL else ())
        ready = {"fixture": name, "version": version, "recipe": recipe()}
        if layout:
            require_layout(config / "data/jellyfin.db", layout)
            ready["layout"] = layout
        save(config / "synthetic-ready.json", ready)
        print(name + " built and validated", flush=True)


def first_start(root, port):
    """Jellyfin RETURN_RELEASE's own first start on a throwaway copy (under work/) of each of FIRST_STARTS,
    its log kept as oracle/first-start-<release>/<fixture>.server.log: the migrations it ran there are the
    ones it must run on the round trip's export of that fixture (gates/roundtrip/routes.sh). A log is kept
    only once the server came up; a failed start leaves its copy and log in work/ and is started again."""
    out = root / "oracle" / f"first-start-{RETURN_RELEASE}"
    out.mkdir(parents=True, exist_ok=True)
    for name in FIRST_STARTS:
        log = out / (name + ".server.log")
        if log.exists():
            continue
        copy = root / "work" / f"first-start-{name}"
        cache = copy.with_name(copy.name + "-cache")
        for left in (copy, cache):   # a failed start's throwaway copy
            if left.exists():
                shutil.rmtree(left)
        shutil.copytree(root / name, copy)
        with server("jellyfin/jellyfin:" + RETURN_RELEASE, copy, root / "media", "synthetic-first-start", port):
            pass
        os.replace(copy.with_name(copy.name + ".server.log"), log)
        shutil.rmtree(copy)
        shutil.rmtree(cache)
        print(f"{log.relative_to(root)}: Jellyfin {RETURN_RELEASE}'s first start on {name}", flush=True)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("build", "first-start", "run", "upgrade"))
    parser.add_argument("--fixtures", type=Path,
                        help="default: FERROFIN_ADOPTION_FIXTURES, else the fixtures build-fixtures.sh builds under FERROFIN_GATES_DIR")
    parser.add_argument("--only", choices=[row[0] for row in VERSIONS])
    parser.add_argument("--port", type=int, default=18120)
    parser.add_argument("--image", default="ferrofin:bench")
    parser.add_argument("--from", dest="starts", action="append", default=[],
                        help="upgrade: an earlier Ferrofin release image to start from (repeatable)")
    args = parser.parse_args(argv)
    os.umask(0o077)
    lib = str(Path(__file__).with_name("lib.sh"))
    if args.fixtures is None and os.environ.get("FERROFIN_ADOPTION_FIXTURES"):  # as run.sh reads it
        args.fixtures = Path(os.environ["FERROFIN_ADOPTION_FIXTURES"])
    if args.fixtures is None:  # the output root's fixtures (gates/lib.sh); the refusal is on stderr
        found = subprocess.run(["bash", "-c", '. "$1"; adoption_fixtures_dir synthetic', "_", lib],
                               stdout=subprocess.PIPE, text=True, check=False)
        if found.returncode:
            return 2
        args.fixtures = Path(found.stdout.strip())
    root = args.fixtures.resolve()
    try:
        # Never on a network share: every fixture is booted, scanned and copied repeatedly.
        subprocess.run(["bash", "-c", '. "$1"; gates_require_local "$2"', "_", lib, str(root)], check=True)
        if args.mode == "build":
            build(root, args.only, args.port)
        elif args.mode == "first-start":
            first_start(root, args.port)
        elif args.mode == "upgrade":
            from upgrade import run
            run(root, args.starts, args.image, args.only, args.port)
        else:
            from preservation import run_matrix
            run_matrix(root, args.image, args.only, args.port)
        return 0
    except (CheckError, OSError, ValueError, KeyError, subprocess.CalledProcessError) as error:
        # This runner handles invented fixtures only. Keep reports bounded and
        # leave detailed server logs beside the disposable copies.
        print(f"synthetic adoption failed: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
