#!/usr/bin/env python3
"""What a network between Ferrofin and its PostgreSQL costs: a full library scan, and the progress reports
of a film played meanwhile, with a known delay added to every packet the database sends.

    network.py IMAGE [--testdata DIR] [--out DIR] [--delays 0,0.3,1] [--repeats 1]
               [--progress-every 1] [--scan-timeout 7200] [--round-trips 1000]

scan.py's scan of an empty data dir, first on SQLite and then on a fresh PostgreSQL at each delay, and once
more without a delay at the end, so that the report can say how far two equal scans lie apart. The two
containers share the server's cores and talk over docker's own network.

delay      --delays is in ms EACH WAY. `tc netem` holds back what the database's container sends for twice
           that, which a request and its answer cannot tell from the delay on both ways. A helper container in
           the database's network namespace sets it (NET_ADMIN there; the host's interfaces are never touched);
           the first one makes the host's kernel load its `sch_netem` module. The helper's image is built
           here at the first use (alpine with `tc`, which needs the internet) and stays.
proof      --round-trips times `SELECT 1` from a container of its own, before the scan, after it and once the
           delay is taken away: with the delay the fastest may not be faster than was asked for, without it the
           median may not be slower. The report prints the measured median beside every figure.
progress   one player sends POST /Sessions/Playing/Progress every --progress-every seconds, from the first
           film the scan has added until the scan ends. The server answers a report once it has saved it, through
           the one writer the scan uses too. Each is timed from when it was due, so waiting behind the
           previous one counts.

Writes OUT/network.json (after every scan) and OUT/report.md. --testdata defaults to
$FERROFIN_GATES_DIR/fixtures/bench-testdata and --out to $FERROFIN_GATES_DIR/runs/bench-network-<date>-<time>.
The cores, the memory limit and the other tunables are scan.py's. stdlib only.
"""

import argparse
import contextlib
import csv
import http.client
import json
import os
import signal
import statistics
import subprocess
import sys
import threading
import time

import endpoints
import scan
from gate import gates_dir

seed = scan.seed
ROOT = os.path.dirname(os.path.dirname(scan.BENCH))
DATABASE, PROBE, SHAPER = "bench-database", "bench-probe", "bench-tc"
with open(os.path.join(scan.BENCH, "testdata", "postgres-image.txt")) as pin:
    POSTGRES_IMAGE = pin.read().strip()
TC_IMAGE = "ferrofin-bench-tc"
TC_DOCKERFILE = """FROM alpine:3.22@sha256:49340b346798875b5592e5d420241f2f9cfba5f47e62ebb1446a1b34734e898f
RUN apk add --no-cache iproute2-tc
"""
#: gates/postgres.sh starts the database; it prints who to connect as.
START_DATABASE = """set -euo pipefail; cd "$1"; shift; source gates/postgres.sh
postgres_start "$@" || { echo "$FAIL_REASON" >&2; exit 1; }
echo "$POSTGRES_USER $POSTGRES_DB $POSTGRES_PASSWORD" """


def round_trips(host, login, count):
    """`count` round trips of `SELECT 1` in ms, sorted, from a container beside Ferrofin's. pgbench reads the clock
    once for an answer that is there at once, so single times without a delay can read 0; a delayed one cannot."""
    user, name, password = login
    log = scan.docker("run", "--rm", "--name", PROBE, "--cpuset-cpus", scan.SERVER_CPUS, "-e", f"PGPASSWORD={password}", POSTGRES_IMAGE,
                      "bash", "-c", "cd /tmp && echo 'SELECT 1;' > one.sql && pgbench -n -f one.sql -t \"$1\" -l -h \"$2\" -U \"$3\" \"$4\" >&2 "
                      "&& cat pgbench_log.*", "probe", str(count), host, user, name, timeout=scan.READY_TIMEOUT_S)
    trips = sorted(int(line.split()[2]) / 1000 for line in log.splitlines())  # pgbench's third field: the time in µs
    if len(trips) != count:
        raise RuntimeError(f"pgbench timed {len(trips)} of {count} round trips")
    return trips


def check_delayed(trips, delay):
    """The median of `trips`; raises unless they show the delay of `delay` ms each way."""
    if trips[0] < 2 * delay:
        raise RuntimeError(f"a round trip took {trips[0]:.3f} ms: the {delay:g} ms each way are not there")
    return statistics.median(trips)


def check_undelayed(trips, delay):
    """The median of `trips`; raises unless they show that the delay of `delay` ms each way is gone."""
    if statistics.median(trips) >= 2 * delay:
        raise RuntimeError(f"a round trip still takes {statistics.median(trips):.3f} ms after the {delay:g} ms each way were taken away")
    return statistics.median(trips)


def netem(verb, *args):
    scan.docker("run", "--rm", "--name", SHAPER, "--network", f"container:{DATABASE}", "--cap-add", "NET_ADMIN", TC_IMAGE,
                "tc", "qdisc", verb, "dev", "eth0", "root", *args)


@contextlib.contextmanager
def database(d):
    """A fresh PostgreSQL with its files in `d`: its address and login. It goes with its network, delay and all."""
    os.makedirs(os.path.join(d, "postgres"))
    host = os.path.join(d, "database-host")
    try:
        login = subprocess.run(
            ["bash", "-c", START_DATABASE, "start", ROOT, DATABASE, host, "--user", f"{os.getuid()}:{os.getgid()}", "--cpuset-cpus", scan.SERVER_CPUS,
             "--memory", scan.MEMORY, "--memory-swap", scan.MEMORY, "-v", f"{d}/postgres:/var/lib/postgresql/data", POSTGRES_IMAGE,
             "-c", "huge_pages=off"],  # as run.sh: huge pages are in no cgroup counter
            env=dict(os.environ, READY_TIMEOUT_S=str(scan.READY_TIMEOUT_S), HTTP_TIMEOUT_S=str(scan.HTTP_TIMEOUT_S)),
            check=True, stdout=subprocess.PIPE, text=True).stdout.split()
        with open(host) as f:
            yield f.read().strip(), login
    finally:
        with open(os.path.join(d, "database.log"), "w") as log, contextlib.suppress(subprocess.TimeoutExpired):
            subprocess.run(["docker", "logs", DATABASE], stdout=log, stderr=subprocess.STDOUT, timeout=scan.CLEANUP_TIMEOUT_S)
        # A helper is only there when it was cut off; the database is not when it never started.
        for name in (PROBE, SHAPER, DATABASE):
            with contextlib.suppress(subprocess.TimeoutExpired):
                subprocess.run(["docker", "rm", "-fv", name], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=scan.CLEANUP_TIMEOUT_S)


@contextlib.contextmanager
def playing(api, user, every, found):
    """One player's progress reports while the body runs. `found["ms"]` gets each one's time from when it was
    due; one that failed is in there with the time until it did, and counted in `found["failed"]`. `found["span"]`
    is when the body began and ended."""
    player = seed.Api(scan.URL, timeout=scan.HTTP_TIMEOUT_S, attempts=1)
    player.token = api.token
    stop, crashed = threading.Event(), []

    def play():
        try:
            # Position 0 is saved like any other; past 5 % these short clips would count as watched.
            report = {"PlaySessionId": "bench-network", "PositionTicks": 0, "CanSeek": True, "PlayMethod": "DirectPlay"}
            while "ItemId" not in report:
                try:
                    for film in player.get("/Items", userId=user, recursive="true", includeItemTypes="Movie", limit=1)["Items"]:
                        player.post("/Sessions/Playing", report | {"ItemId": film["Id"]})
                        report["ItemId"] = film["Id"]
                        crashed.clear()
                except (OSError, http.client.HTTPException) as error:
                    crashed[:] = [error]  # raised below unless a later try starts the film
                if "ItemId" not in report and stop.wait(every):
                    return
            due = time.monotonic()
            while not stop.wait(max(0.0, due - time.monotonic())):
                try:
                    player.post("/Sessions/Playing/Progress", report)
                except (OSError, http.client.HTTPException):
                    found["failed"] += 1
                found["ms"].append((time.monotonic() - due) * 1000)
                due += every
        except Exception as error:  # raised below, in the thread that waits for the scan
            crashed.append(error)

    thread = threading.Thread(target=play)
    thread.start()
    began = time.time()
    try:
        yield
        found["span"] = began, time.time()
    finally:
        stop.set()
        thread.join()
    if crashed:
        raise crashed[-1]
    if not found["ms"]:
        raise RuntimeError("the scan ended before a film could be played")


def interference(csv_path, t0, t1):
    """The mean share of the server's cores that others used in [t0, t1] (mem_sample.py)."""
    with open(csv_path) as f:
        return statistics.fmean(float(r["interference"]) for r in csv.DictReader(f) if t0 <= float(r["t"]) <= t1)


def measure(image, testdata, d, summary, delay, opts):
    """One scan with its files in `d`; `delay` in ms each way, None for SQLite."""
    found = {"ms": [], "failed": 0}

    def during(api, user):
        if delay is not None and os.path.exists(os.path.join(d, "scan", "config", "ferrofin.db")):
            raise RuntimeError("the server runs on SQLite, not on PostgreSQL")
        return playing(api, user, opts.progress_every, found)

    scan_options = {"timeout": opts.scan_timeout, "during": during}
    result = {"delay_ms": delay}
    if delay is None:
        result |= scan.measure_scan(image, testdata, d, summary, **scan_options)
    else:
        with database(d) as (host, login):
            if delay:
                netem("add", "netem", "delay", f"{round(2000 * delay)}us")
            result["round_trip_ms"] = check_delayed(round_trips(host, login, opts.round_trips), delay)
            settings = zip(("BACKEND", "HOST", "USER", "NAME", "PASSWORD"), ("postgres", host, *login))
            result |= scan.measure_scan(image, testdata, d, summary, database=DATABASE,
                                        options=[o for key, value in settings for o in ("-e", f"FERROFIN_DATABASE_{key}={value}")], **scan_options)
            result["round_trip_after_ms"] = check_delayed(round_trips(host, login, opts.round_trips), delay)
            if delay:
                netem("del")
                result["round_trip_undelayed_ms"] = check_undelayed(round_trips(host, login, opts.round_trips), delay)
    result["interference"] = interference(os.path.join(d, "scan", "mem.csv"), *found["span"])
    result["progress"] = {"reports": len(found["ms"]), "failed": found["failed"], "max": max(found["ms"]),
                          **{f"p{q}": endpoints.percentile(found["ms"], q) for q in endpoints.PERCENTILES}}
    return result


def render(doc):
    """report.md: a row per scan, in the order they ran."""
    plain = [r["wall_s"] for r in doc["scans"] if r["delay_ms"] == 0]
    rows = ["| Database | Added each way | Round trip, before / after the scan | Full scan | Against no delay | Peak memory | Progress report p50 / p95 / p99 / max | Reports (failed) | Others on the cores |",
            "|" + "---|" * 9]
    for r in doc["scans"]:
        sqlite, p = r["delay_ms"] is None, r["progress"]
        rows.append("| " + " | ".join([
            "SQLite" if sqlite else "PostgreSQL",
            "—" if sqlite else f"{r['delay_ms']:g} ms",
            "—" if sqlite else f"{r['round_trip_ms']:.3f} / {r['round_trip_after_ms']:.3f} ms",
            f"{r['wall_s']:.1f} s",
            f"{r['wall_s'] / statistics.mean(plain):.2f}×" if plain else "—",
            f"{r['peak_anon_mib']:.0f} MiB",
            " / ".join(f"{p[k]:.1f}" for k in ("p50", "p95", "p99", "max")) + " ms",
            f"{p['reports']} ({p['failed']})",
            f"{r['interference']:.0%}"]) + " |")
    count = lambda n: "once" if n == 1 else f"{n} times"
    apart = (f"The {len(plain)} scans on PostgreSQL without a delay took {min(plain):.1f} s to {max(plain):.1f} s, "
             f"{100 * (max(plain) / min(plain) - 1):.1f} % apart: a smaller difference between two rows says nothing."
             if len(plain) > 1 else "")
    return "\n".join([
        f"## A library scan over a network — {doc['image']} ({doc['image_id']})\n",
        f"{doc['items']} items, {doc['postgres_image']}, both servers on cpus {doc['server_cpus']} with a {doc['memory_limit']} limit each, {doc['date']}.\n",
        *rows, "",
        f"SQLite and every delay were scanned {count(doc['repeats'])}, no delay once more at the end. {apart}", "",
        f"The round trip is the median of {doc['round_trips']} `SELECT 1`. Memory is the scan's largest anon, on PostgreSQL Ferrofin's and the "
        f"database's together, shared_buffers included. One film's progress reports were sent every {doc['progress_every_s']:g} s, each timed from when it was due."]) + "\n"


def main(argv):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("image")
    ap.add_argument("--testdata")
    ap.add_argument("--out")
    ap.add_argument("--delays", default="0,0.3,1", help="ms each way (%(default)s: none, a local network and a distant one); 0 is always measured")
    ap.add_argument("--repeats", type=int, default=1,
                    help="scans on SQLite and per delay (%(default)s: at 1 ms one is expected to take around half an hour, and the second scan without a delay shows the noise)")
    ap.add_argument("--progress-every", type=float, default=1,
                    help="seconds between two progress reports (%(default)s: a player sends one about every 10 s, which leaves a short scan too few for a p99)")
    ap.add_argument("--scan-timeout", type=int, default=7200,
                    help="seconds one scan may take (%(default)s: scan.py's half hour may cut off the scan at 1 ms)")
    ap.add_argument("--round-trips", type=int, default=1000,
                    help="SELECT 1 round trips per proof (%(default)s: a steady median within about two seconds)")
    opts = ap.parse_args(argv)
    delays = sorted({0.0, *map(float, opts.delays.split(","))})
    if min(delays) < 0 or min(opts.repeats, opts.progress_every, opts.scan_timeout, opts.round_trips) <= 0:
        ap.error("a delay must not be negative, and every other number must be positive")
    testdata = os.path.abspath(opts.testdata or gates_dir("fixtures/bench-testdata"))
    out = os.path.abspath(opts.out or gates_dir(f"runs/bench-network-{time.strftime('%Y%m%d-%H%M')}"))
    if os.path.exists(out):
        sys.exit(f"network: {out} exists — a run directory is never reused")
    for image in (opts.image, POSTGRES_IMAGE):
        scan.docker("image", "inspect", image)
    if scan.docker("ps", "-aq", "--filter", "name=^bench-"):
        sys.exit("network: a bench-* container exists (docker rm -f it first)")
    if any(delays):
        subprocess.run(["docker", "build", "-q", "-t", TC_IMAGE, "-"], input=TC_DOCKERFILE, text=True, check=True, timeout=scan.READY_TIMEOUT_S)
    summary, idle = scan.preflight(testdata)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))  # unwind, so every container is removed
    os.makedirs(out)
    doc = {"image": opts.image, "postgres_image": POSTGRES_IMAGE, "items": sum(summary[k] for k, _ in scan.COUNTS), "preflight_idle": idle,
           "server_cpus": scan.SERVER_CPUS, "memory_limit": scan.MEMORY, "repeats": opts.repeats, "progress_every_s": opts.progress_every,
           "round_trips": opts.round_trips, "date": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), "scans": []}
    for i, delay in enumerate([None, *delays] * opts.repeats + [0.0], 1):
        name = f"{i}-sqlite" if delay is None else f"{i}-postgres-{delay:g}ms"
        print(f"network: {name}", flush=True)
        result = measure(opts.image, testdata, os.path.join(out, name), summary, delay, opts)
        doc["image_id"] = result.pop("image_id")
        doc["scans"].append(result)
        with open(os.path.join(out, "network.json"), "w") as f:
            json.dump(doc, f, indent=2)
        with open(os.path.join(out, "report.md"), "w") as f:
            f.write(render(doc))
        trip = "" if delay is None else f"round trip {result['round_trip_ms']:.3f} ms, "
        print(f"network: {name}: {trip}{result['wall_s']:.1f} s, progress reports p99 {result['progress']['p99']:.1f} ms", flush=True)
    print(f"report: {out}/report.md")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv[1:]))
    except (OSError, subprocess.SubprocessError, RuntimeError, KeyError, ValueError) as error:
        sys.exit(f"network: {type(error).__name__}: {error}")
