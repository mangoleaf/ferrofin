#!/usr/bin/env python3
"""The parity harness: send requests to Jellyfin and Ferrofin, compare, match the ledger, report.

    diff.py run --oracle-url U --ferrofin-url U --ids IDS.json --requests FILE.jsonl --out DIR
                [--normalise FILE] [--ledger FILE] [--request-timeout S] [--deadline EPOCH]
                [--reset-command CMD] [--ties DATABASE]
        send every read to both servers, then each write on a fresh database copy (CMD resets both
        servers; the runner passes gates/parity/reset.sh) followed by its read-backs; compare the
        normalised bodies on values, JSON types and nulls, classify each difference as ledgered or
        new, and write DIR/results.json and DIR/report.html. Exit 0 when nothing is new, 1 on a new
        difference or a run failure (the cap passed, a reset failed), 2 when an input is invalid.
    diff.py check [--requests FILE] [--ledger FILE] [--normalise FILE] [--ids IDS.json]
        validate the input files, and with --ids that every request template resolves (the runner
        does this before it boots anything)
    diff.py login --url U --ids IDS.json
        print an access token for the corpus's browse user
    diff.py send --url U --ids IDS.json --requests FILE
        send every request of a set to one server, in order, and stop at one it does not answer as
        expected (the edits `run.sh --databases` makes to the corpus)
    diff.py failure --out DIR --reason TEXT [--cap-exceeded]
        write the report of a run that could not complete (a server did not boot, the cap passed)
    diff.py result --out DIR
        write DIR/result.json again from DIR/results.json (a run from before result.json existed)

`run` and `failure` also write DIR/result.json, the run's overview in the envelope every gate shares
(gates/result.py): each request's outcome counted, overall and by API area.

A run that completes always produces a report. Python and the standard library only.

Request file: JSON lines, one object per request: `id` (unique, without `/`), `method` (GET, or a
write: POST, DELETE), `path` (a template, `{name}` is read from the corpus's ids.json, `{views.movies}`
reaches into an object), `query` (object), `body` (a write's JSON body, an object or an array;
templates in its strings are filled too), `source` (where jellyfin-web issues it), `oracle_trap` (why
the oracle is known to stall or fail on it), `expect_status` (the status the oracle answers, default
200: two servers that agree on an error are not a pass unless the request says an error is expected),
`pages` (true: the list is asked page by page at its `limit` to the end, and compared as one list),
and on a write `readbacks`: the GETs (`id`, `path`, `query`, `source`, `oracle_trap`, `expect_status`,
and `settle`, a field a background refresh fills, asked again until it is there) sent after it and
compared like any read, reported as `<write id>/<read-back id>`, and `setup`: writes (fields as a
request's) sent on the fresh copy before it, to build the state it acts on (a favourite
for an unfavourite to clear), compared too and reported as `<write id>/<step id>`. A read-back's
`{write.Id}` is read from what each server answered to the write, so each server is asked about
the thing it created.

Normalisation file (normalise.toml) and ledger (ledger.toml) are described in gates/parity/README.md.
"""

import argparse
import concurrent.futures
import contextlib
import dataclasses
import fnmatch
import functools
import hashlib
import html
import http.client
import importlib.util
import itertools
import json
import os
import re
import shlex
import signal
import sqlite3
import subprocess
import sys
import threading
import time
import unicodedata
import tomllib
import urllib.parse
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import NamedTuple

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
VERIFIED_SOURCE = "crates/ferrofin-api/src/handlers.rs"
#: The Rust file that holds `DIACRITICS`, the letters a search term is stripped of (`get_clean_value`).
DIACRITICS_SOURCE = "crates/ferrofin-util/src/string_extensions.rs"
#: The per-request timeout defaults to 30 s and may be set from 10 to 120 s (run.sh holds the same range).
REQUEST_TIMEOUT_DEFAULT_S = 30
REQUEST_TIMEOUT_RANGE_S = (10, 120)
#: Each difference is one of these. `order`: an array holds the same items in another order, reported once
#: at the array, its items then compared by identity (Comparison.reordered).
KINDS = ("status", "value", "type", "null", "missing", "extra", "length", "order")
#: The fields that identify an array's object items, first match wins: one present and unique on both sides.
ITEM_KEYS = ("Id", "ItemId", "Key")
RULE_KINDS = ("opaque", "opaque-keys", "own-id", "unordered")
#: The methods the harness sends; a write runs on a fresh database copy, after every read.
WRITES = ("POST", "DELETE")
METHODS = ("GET", "HEAD", *WRITES)
PLACEHOLDER = re.compile(r"\{([A-Za-z_][\w.]*)([+-]\d+)?\}")
#: Templates under these prefixes are read from an answer on the same server: `{write.Id}` (in a
#: read-back) from the write's, `{setup.<step>.Id}` (in a later step, the write or a read-back) from a setup step's.
CAPTURES = ("write.", "setup.")


class ParityError(Exception):
    """An input file or argument is invalid; the run cannot start."""


class CaptureMissing(ParityError):
    """A read-back names a field of the write's answer that this server's answer does not have."""


class ResetError(Exception):
    """Resetting the servers to a fresh database copy failed; `timed_out` when the cap stopped it."""

    def __init__(self, message, timed_out=False):
        super().__init__(message)
        self.timed_out = timed_out


# ── requests ────────────────────────────────────────────────────────────────
@dataclass(frozen=True)
class Request:
    id: str
    method: str
    path: str
    query: dict
    body: object
    source: str
    oracle_trap: str
    expect_status: int
    readbacks: tuple = ()    # a write's read-backs (Requests whose id is `<write>/<read-back>`)
    of: str = ""             # a read-back's or setup step's write
    setup: tuple = ()        # requests sent on the fresh copy before this write (ids `<write>/<step>`)
    file: str = ""           # the request file it came from (the report's time by request file)
    settle: str = ""         # a read-back's field a background refresh fills: asked again until it is there
    pages: bool = False      # a list asked page by page at its `limit` to the end, compared as one list

    @property
    def is_write(self):
        return self.method in WRITES


#: `capture` for templates outside a write test: `{write.…}` and `{setup.…}` are errors there.
NO_CAPTURE = None


class Available(frozenset):
    """`capture` for checking templates before anything is sent: the answers (`write`, `setup.<step>`)
    that will exist when the request is sent; any field of those resolves."""


def scalar(value):
    return not isinstance(value, bool) and isinstance(value, (str, int))


def capture_key(name):
    """`("setup.pl", "Id")` for `setup.pl.Id`, `("write", "A.B")` for `write.A.B`."""
    root, _, rest = name.partition(".")
    if root == "setup":
        step, _, rest = rest.partition(".")
        return f"setup.{step}", rest
    return root, rest


def walk(value, field):
    """`field` ("A.0.B": object keys and list indices) read from a JSON value; KeyError when absent."""
    for part in field.split(".") if field else ():
        if isinstance(value, dict) and part in value:
            value = value[part]
        elif isinstance(value, list) and part.isdigit() and int(part) < len(value):
            value = value[int(part)]
        else:
            raise KeyError(part)
    return value


def has_field(value, field):
    """Whether `field` (as `walk` reads it) is in a JSON value, not null and not an empty list."""
    try:
        found = walk(value, field)
    except KeyError:
        return False
    return found is not None and found != []


def lookup(ids, name, capture=NO_CAPTURE):
    """`name` ("user", "views.movies") read from the ids file, or `write.Id` / `setup.<step>.Id` read from
    an answer this server gave earlier in the same write test (`capture`: those answers' JSON by key); a
    string or integer."""
    if name.startswith(CAPTURES):
        if capture is NO_CAPTURE:
            raise ParityError(f"`{{{name}}}` reads an earlier answer: it is allowed only in a write's setup steps and read-backs")
        key, field = capture_key(name)
        if isinstance(capture, Available):
            if key not in capture:
                raise ParityError(f"`{{{name}}}` names no step sent before it")
            return "x"
        whose = "the write's answer" if key == "write" else f"setup step `{key.split('.', 1)[1]}`'s answer"
        try:
            value = walk(capture[key], field)
        except (KeyError, TypeError):
            raise CaptureMissing(f"{whose} has no `{name}`") from None
        if not scalar(value):
            raise CaptureMissing(f"{whose} has no `{name}` (it is not a string or an integer)")
        return str(value)
    try:
        value = walk(ids, name)
    except KeyError:
        raise ParityError(f"the ids file has no `{name}`") from None
    if not scalar(value):
        raise ParityError(f"`{name}` in the ids file is not a string or an integer")
    return str(value)


def fill(text, ids, capture=NO_CAPTURE):
    """`text` with each `{name}` filled; `{name-1}` (or `+2`) offsets an integer value (the last page's index)."""
    def one(found):
        value = lookup(ids, found.group(1), capture)
        if not found.group(2):
            return value
        if not value.lstrip("-").isdigit():
            raise ParityError(f"`{found.group(1)}` is not an integer: it cannot be offset")
        return str(int(value) + int(found.group(2)))
    return PLACEHOLDER.sub(one, text)


SETUP_FIELDS = {"id", "method", "path", "query", "body", "source", "oracle_trap", "expect_status"}
REQUEST_FIELDS = SETUP_FIELDS | {"readbacks", "setup", "pages"}
READBACK_FIELDS = {"id", "path", "query", "source", "oracle_trap", "expect_status", "settle"}


def parse_request(row, where, of=None, kind=""):
    """One request object as a Request; with `of`, a `kind` ("read-back" or "setup") of that write."""
    if not isinstance(row, dict):
        raise ParityError(f"{where} is a JSON object" if of else f"{where}: a request is a JSON object")
    unknown = set(row) - {"read-back": READBACK_FIELDS, "setup": SETUP_FIELDS}.get(kind, REQUEST_FIELDS)
    if unknown:
        raise ParityError(f"{where}: unknown field(s) {', '.join(sorted(unknown))}")
    for key in ("id", "path") if kind == "read-back" else ("id", "method", "path"):
        if not isinstance(row.get(key), str) or not row[key]:
            raise ParityError(f"{where}: `{key}` is a non-empty string")
    if "/" in row["id"]:
        raise ParityError(f"{where}: `id` has no `/` in it (a read-back or setup step is reported as `<write id>/<its id>`)")
    method = "GET" if kind == "read-back" else row["method"]
    if method not in METHODS:
        raise ParityError(f"{where}: `{method}` is not a method the harness sends ({', '.join(METHODS)})")
    if kind == "setup" and method not in WRITES and row.get("body") is not None:
        raise ParityError(f"{where}: a setup step has no body unless it is a write")
    if not row["path"].startswith("/"):
        raise ParityError(f"{where}: `path` starts with a slash")
    query = row.get("query") or {}
    pairs = isinstance(query, list) and all(isinstance(pair, list) and len(pair) == 2 and isinstance(pair[0], str) for pair in query)
    if not isinstance(query, dict) and not pairs:
        raise ParityError(f"{where}: `query` is an object or a list of [name, value] pairs (a parameter sent more than once)")
    body = row.get("body")
    if body is not None and method == "GET":
        raise ParityError(f"{where}: a GET carries no body")
    if body is not None and not isinstance(body, (dict, list)):
        raise ParityError(f"{where}: `body` is a JSON object, an array or null")
    settle = row.get("settle", "")
    if not isinstance(settle, str):
        raise ParityError(f"{where}: `settle` is the field path a background refresh fills")
    expect = row.get("expect_status", 200)
    if isinstance(expect, bool) or not isinstance(expect, int) or not 100 <= expect <= 599:
        raise ParityError(f"{where}: `expect_status` is an HTTP status code")
    pages = row.get("pages", False)
    if pages and (pages is not True or method != "GET" or not isinstance(query, dict) or "startIndex" in query
                  or isinstance(query.get("limit"), bool) or not isinstance(query.get("limit"), int) or query["limit"] < 1):
        raise ParityError(f"{where}: `pages` is true on a GET with a `limit` (the page size) and no `startIndex`")
    children, seen = {}, set()
    for field, child_kind, plural in (("setup", "setup", "setup steps"), ("readbacks", "read-back", "read-backs")):
        rows = row.get(field, [])
        if rows and method not in WRITES:
            raise ParityError(f"{where}: only a write has {plural}")
        if not isinstance(rows, list):
            raise ParityError(f"{where}: `{field}` is a list")
        children[field] = []
        for child_row in rows:
            child = parse_request(child_row, f"{where}: {child_kind}", of=row["id"], kind=child_kind)
            if child.id in seen:
                raise ParityError(f"{where}: id `{child.id.split('/', 1)[1]}` is used twice among its setup steps and read-backs")
            seen.add(child.id)
            children[field].append(child)
    return Request(f"{of}/{row['id']}" if of else row["id"], method, row["path"], query, body,
                   row.get("source", ""), row.get("oracle_trap", ""), expect, tuple(children["readbacks"]), of or "",
                   tuple(children["setup"]), settle=settle, pages=pages)


def request_lines(paths):
    """`(file name, where, line)` for every line of each request set in `paths` (one or a list, in order):
    a request file, or every `*.jsonl` file of a directory in name order (a request set split into files)."""
    for path in [paths] if isinstance(paths, (str, Path)) else paths:
        path = Path(path)
        for file in sorted(path.glob("*.jsonl")) if path.is_dir() else [path]:
            for number, line in enumerate(file.read_text().splitlines(), 1):
                yield f"{file.parent.name}/{file.name}", f"{file}:{number}", line


def load_requests(path, ids=None):
    """The requests in `path` (a file or a directory of them, or a list of those sent as one set); with
    `ids`, every template must also resolve against it (`{write.…}` and `{setup.…}` are only known once
    those are answered)."""
    requests, seen = [], set()
    for file, where, line in request_lines(path):
        if not line.strip():
            continue
        try:
            row = json.loads(line)
        except json.JSONDecodeError as err:
            raise ParityError(f"{where}: not JSON ({err})") from err
        request = parse_request(row, where)
        request = dataclasses.replace(request, file=file, setup=tuple(dataclasses.replace(s, file=file) for s in request.setup),
                                      readbacks=tuple(dataclasses.replace(r, file=file) for r in request.readbacks))
        if request.id in seen:
            raise ParityError(f"{where}: request id `{request.id}` is used twice")
        seen.add(request.id)
        requests.append(request)
    if not requests:
        raise ParityError(f"{', '.join(map(str, [path] if isinstance(path, (str, Path)) else path))}: no requests")
    for request in requests if ids is not None else ():
        for step, available in scopes(request):
            target(step, ids, available)
            body_of(step, ids, available)
    return requests


def scopes(request):
    """`(request, Available)` for a request and each of its setup steps and read-backs, in the order they
    are sent: what each may read with `{setup.…}` and `{write.…}`."""
    if not request.is_write:
        yield request, NO_CAPTURE
        return
    seen = []
    for step in request.setup:
        yield step, Available(seen)
        seen.append("setup." + step.id.split("/", 1)[1])
    yield request, Available(seen)
    for readback in request.readbacks:
        yield readback, Available([*seen, "write"])


def every_id(requests):
    """The ids of the requests, their setup steps and read-backs, as results report them."""
    return [r.id for request in requests for r in (request, *request.setup, *request.readbacks)]


# ── names discovered from the oracle ────────────────────────────────────────
def load_discover(path):
    """`{name: Request-like spec}` from a discovery file: names the corpus does not record (a person, an
    artist), read from the oracle once it is up and filled into `{found.<name>}` templates."""
    data = tomllib.loads(Path(path).read_text())
    unknown = set(data) - {"version", "found"}
    if unknown:
        raise ParityError(f"{path}: unknown key(s) {', '.join(sorted(unknown))}")
    spec = {}
    for name, row in data.get("found", {}).items():
        where = f"{path}: found.{name}"
        if not isinstance(row, dict) or set(row) - {"path", "query", "pick"}:
            raise ParityError(f"{where}: unknown key(s); a name has `path`, `query` and `pick`")
        if not isinstance(row.get("path"), str) or not row["path"].startswith("/"):
            raise ParityError(f"{where}: `path` starts with a slash")
        if not isinstance(row.get("query", {}), dict):
            raise ParityError(f"{where}: `query` is a table")
        if not isinstance(row.get("pick"), str) or not row["pick"]:
            raise ParityError(f"{where}: `pick` is the field of the answer that holds the name (`Items.0.Name`)")
        spec[name] = (Request(f"found-{name}", "GET", row["path"], row.get("query", {}), None, "", "", 200), row["pick"])
    return spec


def used_names(requests):
    """The `{found.<name>}` names the requests (with their setup steps and read-backs) use."""
    names = set()
    for request in requests:
        for one in (request, *request.setup, *request.readbacks):
            text = json.dumps([one.path, one.query, one.body])
            names |= {name.split(".", 1)[1] for name, _ in PLACEHOLDER.findall(text) if name.startswith("found.")}
    return names


def placeholder_ids(ids, spec):
    """The ids with a stand-in for every discovered name, to check templates before anything boots."""
    return {**ids, "found": {name: "x" for name in spec}}


def discover(base, token, spec, ids, timeout, send=None):
    """`{name: value}` read from the oracle for each discovered name; ParityError when one is missing."""
    send = send or fetch
    found = {}
    for name, (request, pick) in spec.items():
        reply = send(base, "GET", target(request, ids), auth_header(token), timeout)
        value, why = None, f"it answered {reply.status or reply.error}"
        if reply.status == 200:
            try:
                value = walk(json.loads(reply.body), pick)
            except (ValueError, KeyError, TypeError):
                why = f"its answer has no `{pick}`"
        if not scalar(value):
            raise ParityError(f"cannot discover `{name}` from the oracle ({request.path}): {why}")
        found[name] = str(value)
    return found


def query_value(value, ids, capture=NO_CAPTURE):
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, list):
        return ",".join(query_value(item, ids, capture) for item in value)
    return fill(str(value), ids, capture)


def target(request, ids, capture=NO_CAPTURE):
    """The request line's path and query, templates filled from `ids` (and a read-back's `{write.…}`
    from `capture`, the JSON this server answered to the write)."""
    path = urllib.parse.quote(fill(request.path, ids, capture), safe="/%")
    if request.query:
        items = request.query.items() if isinstance(request.query, dict) else request.query
        pairs = [(key, query_value(value, ids, capture)) for key, value in items]
        path += "?" + urllib.parse.urlencode(pairs, quote_via=urllib.parse.quote, safe=",")
    return path


def filled(value, ids, capture=NO_CAPTURE):
    if isinstance(value, str):
        return fill(value, ids, capture)
    if isinstance(value, list):
        return [filled(item, ids, capture) for item in value]
    if isinstance(value, dict):
        return {key: filled(item, ids, capture) for key, item in value.items()}
    return value


def body_of(request, ids, capture=NO_CAPTURE):
    """A write's JSON body, its templates filled, as bytes; None for a request without one."""
    return None if request.body is None else json.dumps(filled(request.body, ids, capture)).encode()


# ── talking to a server ─────────────────────────────────────────────────────
@dataclass
class Response:
    status: "int | None"      # None: no answer
    body: bytes
    seconds: float
    error: str = ""           # "timeout" or "connection: …" when status is None
    content_type: str = ""

    def brief(self):
        return {"status": self.status, "seconds": round(self.seconds, 3), "error": self.error}


def fetch(base, method, path, headers, timeout, now=time.monotonic, body=None):
    """One request, bounded to `timeout` seconds in total. The request runs in a worker the caller
    stops waiting for at the deadline, so a server that trickles its answer, in the headers or the
    body, is cut off like one that stays silent (a socket timeout alone applies to each read)."""
    parts = urllib.parse.urlsplit(base)
    start = now()
    connection = http.client.HTTPConnection(parts.hostname, parts.port, timeout=timeout)
    box = []

    def work():
        try:
            connection.request(method, path, body=body, headers=headers)
            reply = connection.getresponse()
            box.append(Response(reply.status, reply.read(), now() - start, content_type=reply.headers.get("Content-Type", "")))
        except TimeoutError:   # socket.timeout is TimeoutError
            box.append(Response(None, b"", now() - start, "timeout"))
        except Exception as err:   # fetch always returns a Response: an unusable request line is a connection failure
            box.append(Response(None, b"", now() - start, f"connection: {err}"))

    worker = threading.Thread(target=work, daemon=True)
    worker.start()
    worker.join(timeout)
    if worker.is_alive():
        with contextlib.suppress(OSError):
            connection.close()   # frees the abandoned worker's socket
        return Response(None, b"", now() - start, "timeout")
    connection.close()
    return box[0]


def auth_header(token="", device="parity"):
    value = f'MediaBrowser Client="parity", Device="parity", DeviceId="{device}", Version="1"'
    return {"Authorization": value + (f', Token="{token}"' if token else "")}


def login(base, ids, timeout):
    """An access token for the corpus's browse user (`user_name`, `password`)."""
    body = json.dumps({"Username": lookup(ids, "user_name"), "Pw": lookup(ids, "password")})
    reply = fetch(base, "POST", "/Users/AuthenticateByName", {**auth_header(), "Content-Type": "application/json"}, timeout, body=body)
    if reply.status is None:
        raise ParityError(f"{base}: cannot sign in ({reply.error})")
    if reply.status != 200:
        raise ParityError(f"{base}: signing in answered {reply.status}")
    try:
        answer = json.loads(reply.body)
    except ValueError as err:
        raise ParityError(f"{base}: cannot sign in (the answer is not JSON)") from err
    token = answer.get("AccessToken") if isinstance(answer, dict) else None
    if not token:
        raise ParityError(f"{base}: signing in returned no access token")
    return token


# ── normalisation and comparison ────────────────────────────────────────────
@dataclass(frozen=True)
class Rule:
    paths: tuple
    kind: str
    reason: str
    by: str = ""
    requests: tuple = ()     # request ids or globs the rule is limited to; empty: every request


def load_rules(path):
    data = tomllib.loads(Path(path).read_text())
    unknown = set(data) - {"version", "rule"}
    if unknown:
        raise ParityError(f"{path}: unknown key(s) {', '.join(sorted(unknown))}")
    rules, claimed = [], {}
    for number, row in enumerate(data.get("rule", []), 1):
        where = f"{path}: rule {number}"
        unknown = set(row) - {"paths", "kind", "reason", "by", "requests"}
        if unknown:
            raise ParityError(f"{where}: unknown key(s) {', '.join(sorted(unknown))}")
        paths = row.get("paths")
        if not isinstance(paths, list) or not paths or not all(isinstance(p, str) and p for p in paths):
            raise ParityError(f"{where}: `paths` lists the exact field paths it applies to")
        if any("*" in p or "?" in p for p in paths):
            raise ParityError(f"{where}: a path names exact fields; there are no wildcards")
        if row.get("kind") not in RULE_KINDS:
            raise ParityError(f"{where}: `kind` is one of {', '.join(RULE_KINDS)}")
        if not isinstance(row.get("reason"), str) or not row["reason"].strip():
            raise ParityError(f"{where}: `reason` says why the rule exists")
        if row["kind"] == "unordered" and (not isinstance(row.get("by"), str) or not row["by"]):
            raise ParityError(f"{where}: an unordered rule names the field its elements are keyed by (`by`)")
        if row["kind"] == "own-id" and (not isinstance(row.get("by"), str) or not row["by"]):
            raise ParityError(f"{where}: an own-id rule names the field that holds the object's own id (`by`)")
        scope = row.get("requests", None)
        if scope is not None and (not isinstance(scope, list) or not scope or not all(isinstance(g, str) and g for g in scope)):
            raise ParityError(f"{where}: `requests` lists request ids or globs the rule is limited to")
        if "$" in paths and not scope:
            raise ParityError(f"{where}: `$` (the whole body) is normalised only for the requests the rule names")
        for p in paths:
            # A path belongs to one rule for every request, or to rules each limited to some requests
            # (check_rule_scopes makes sure no request has two of those).
            for earlier, limited in claimed.get(p, ()):
                if not limited or not scope:
                    raise ParityError(f"{where}: `{p}` is already a path of rule {earlier}"
                                      + ("" if limited else " for every request"))
            claimed.setdefault(p, []).append((number, bool(scope)))
        rules.append(Rule(tuple(paths), row["kind"], row["reason"].strip(), row.get("by", ""), tuple(scope or ())))
    return rules


def rules_for(rules, request_id):
    """The rules that apply to the request `request_id`, in file order."""
    return [rule for rule in rules
            if not rule.requests or any(fnmatch.fnmatchcase(request_id, glob) for glob in rule.requests)]


def check_rule_scopes(rules, request_ids):
    """No request may have one path in two rules (two rules limited to requests can share a path, but
    never on the same request: which one applied would depend on the order)."""
    for request_id in request_ids:
        owner = {}
        for number, rule in enumerate(rules, 1):
            if rule not in rules_for([rule], request_id):
                continue
            for p in rule.paths:
                if p in owner:
                    raise ParityError(f"`{p}` of request `{request_id}` is a path of rules {owner[p]} and {number} "
                                      "of the normalisation file")
                owner[p] = number


def json_type(value):
    if value is None:
        return "null"
    if isinstance(value, bool):
        return "boolean"
    if isinstance(value, (int, float)):
        return "number"
    if isinstance(value, str):
        return "string"
    return "array" if isinstance(value, list) else "object"


def brief(value):
    """A value as the report shows it: scalars whole, containers by size."""
    if isinstance(value, list):
        return f"array({len(value)})"
    if isinstance(value, dict):
        return f"object({len(value)})"
    return json.dumps(value, ensure_ascii=False)


@dataclass(frozen=True)
class Difference:
    path: str          # generalised: Items[].Name
    at: str            # where in this response: Items[3].Name
    kind: str
    oracle: str
    ferrofin: str

    def as_dict(self):
        return {"path": self.path, "at": self.at, "kind": self.kind, "oracle": self.oracle, "ferrofin": self.ferrofin}


def same_id(value):
    """An id with dashes and case set aside: `0123-ABCD` is the item `0123abcd` is."""
    return str(value).replace("-", "").lower()


def root(path):
    """A rule's path as the comparison walks it: `$`, the whole body, is the empty path of its root."""
    return "" if path == "$" else path


#: What Ferrofin sorts a row (`bi`) by for each `sortBy`, for the user `:user` (`push_order_expression` in
#: crates/ferrofin-core/src/translate_query.rs). `IsPlayed`, `IsUnplayed` and `IsFavoriteOrLiked` are read from the
#: row's UserData alone; any other key sorts by the sort name there.
ITEM_VALUE = ('(SELECT MIN(iv."CleanValue") FROM "ItemValuesMap" m JOIN "ItemValues" iv ON iv."ItemValueId" = m."ItemValueId" '
              'WHERE m."ItemId" = bi."Id" AND iv."Type" = %d)')
SORT_KEYS = {
    **{key: f'"{column}"' for key, column in {
        "SortName": "SortName", "Name": "CleanName", "ItemName": "Name", "Album": "Album", "DateCreated": "DateCreated",
        "DateLastContentAdded": "DateLastMediaAdded", "StartDate": "StartDate", "ProductionYear": "ProductionYear", "Runtime": "RunTimeTicks",
        "CommunityRating": "CommunityRating", "CriticRating": "CriticRating", "VideoBitRate": "TotalBitrate", "IsFolder": "IsFolder",
        "ParentIndexNumber": "ParentIndexNumber", "IndexNumber": "IndexNumber", "OfficialRating": "InheritedParentalRatingValue",
        "SeriesSortName": "SeriesName"}.items()},
    "PremiereDate": """COALESCE("PremiereDate", CASE WHEN "ProductionYear" IS NOT NULL THEN printf('%04d-01-01 00:00:00', "ProductionYear") END)""",
    "Artist": ITEM_VALUE % 0, "AlbumArtist": ITEM_VALUE % 1, "Studio": ITEM_VALUE % 3,
    "DatePlayed": """(SELECT MAX(u."LastPlayedDate") FROM "UserData" u WHERE u."UserId" = :user
                      AND u."ItemId" IN (SELECT bi."Id" UNION ALL SELECT alt."Id" FROM "BaseItems" alt WHERE alt."PrimaryVersionId" = bi."Id"))""",
    "PlayCount": """(SELECT u."PlayCount" FROM "UserData" u WHERE u."UserId" = :user AND u."ItemId" = bi."Id" ORDER BY u."CustomDataKey" LIMIT 1)""",
    "SeriesDatePlayed": """(WITH plays AS MATERIALIZED (SELECT ep."SeriesPresentationUniqueKey" AS series, MAX(u."LastPlayedDate") AS played
                            FROM "UserData" u JOIN "BaseItems" ep ON ep."Id" = u."ItemId" WHERE u."Played" = 1 AND u."UserId" = :user GROUP BY 1)
                            SELECT played FROM plays WHERE series = bi."PresentationUniqueKey")"""}
SORT_USER_DATA = {"DatePlayed": "LastPlayedDate", "PlayCount": "PlayCount", "IsFavoriteOrLiked": "IsFavorite", "IsPlayed": "Played", "IsUnplayed": "Played"}
#: The routes whose rows come in that order. A list in no other answer, and no list inside a row, is lined up:
#: people, genres, studios and artists end their order with a name or an id that no other row has.
SORTED_LISTS = re.compile(r"(/Users/[^/]+)?/Items(/Latest|/Resume)?|/UserItems/Resume|/Search/Hints")


@functools.cache
def diacritics():
    table = (ROOT / DIACRITICS_SOURCE).read_text().partition("static DIACRITICS")[2].partition("];")[0]
    return {int(letter, 16): base for letter, base in re.findall(r"\('\\u\{([0-9A-F]+)\}', \"([^\"]*)\"\)", table)}


def clean_name(text):
    """The form a name is searched in (`get_clean_value`): no accents, no punctuation, lower case."""
    bare = "".join(c.lower() for c in text.translate(diacritics()))
    return " ".join("".join(c if unicodedata.category(c)[0] in "LN" and c <= "\uffff" else " " for c in bare).split())


class Ties:
    """Rows of a list that are equal in every sort key of the request (`--ties`): their order is each
    database's own choice, so they are compared as a group. The keys are read from the SQLite `database`
    both servers started from, since an answer does not show them all."""

    def __init__(self, database, user):
        with contextlib.closing(sqlite3.connect(f"file:{urllib.parse.quote(str(database))}?mode=ro", uri=True)) as db:
            # the database writes an id in upper case with dashes; ids.json has neither
            stored = {same_id(id): id for (id,) in db.execute('SELECT "Id" FROM "Users"')}.get(same_id(user))
            if stored is None:
                raise ParityError(f"{database}: it holds no user {user}")
            self.items = {same_id(row[0]): dict(zip(SORT_KEYS, row[1:]))
                          for row in db.execute(f'SELECT "Id", {", ".join(SORT_KEYS.values())} FROM "BaseItems" bi', {"user": stored})}

    def key(self, row, sort, term):
        """What `row` is sorted by, as `append_order_by` puts the request's keys together. `term` is the cleaned
        search term, None without a search; one of symbols alone is empty, and every name starts with it."""
        item, data = self.items.get(same_id(row["Id"])), row.get("UserData") or {}
        if item is None:
            return (row["Id"],)   # made by a write of this run: it ties with none
        # the user's data as the database had it and as the answer has it: a write may have changed it since
        key = [(item.get(by, item["SortName"]), data.get(SORT_USER_DATA[by])) if by in SORT_USER_DATA else item.get(by, item["SortName"]) for by in sort]
        if sort[:1] == ["SortName"]:
            key.insert(1, item["ItemName"])
        if term is not None:   # how well the name matches leads, and no sort name ends it
            name = item["Name"]
            return (3 if name is None else 0 if name == term else 1 if name.startswith(term + " ") else 2 if name.startswith(term) else 3, *key)
        return tuple(key if {"SortName", "Name"} & set(sort) else [*key, item["SortName"]])

    def of(self, target, whole):
        """A function that lines up the two servers' rows for `target`: `(a, b)` with b's rows in a's order
        wherever they tie. It changes nothing when the two are not in one order, or when a group holds other
        rows, so the comparison reports that. A group the page cuts may hold other rows of the same tie on
        each side: the rows both show are compared. `whole` says the list is complete (no page cuts it).
        None: the route has an order of its own, so nothing ties."""
        url, query = urllib.parse.urlsplit(target), {}
        if not SORTED_LISTS.fullmatch(url.path):
            return None
        for name, value in urllib.parse.parse_qsl(url.query):
            query.setdefault(name.lower(), []).append(value)
        sort = [by for by in ",".join(query.get("sortby", [])).split(",") if by and by != "Default"]
        term = query.get("searchterm", [""])[0]
        term = clean_name(term) if term.strip() else None
        if url.path == "/Search/Hints":   # by the match's score, then by sort name
            sort, term = [], None
        elif url.path.endswith("/Latest"):
            sort = ["DateCreated", "SortName", "ProductionYear"]
        elif url.path.endswith("/Resume"):
            sort = ["DatePlayed"]
        elif "SeriesDatePlayed" in sort and term is None:   # it replaces every other key
            sort = ["SeriesDatePlayed"]
        first, limit = (int(value) if value.isdecimal() else 0 for value in (query.get(name, ["0"])[0] for name in ("startindex", "limit")))

        def line_up(a, b):
            if not all(isinstance(row, dict) and isinstance(row.get("Id"), str) for row in a + b):
                return a, b
            keys = [self.key(row, sort, term) for row in a]
            if keys != [self.key(row, sort, term) for row in b]:
                return a, b
            lined_a, lined_b, start = [], [], 0
            for _, group in itertools.groupby(keys):
                end = start + len(list(group))
                x, y = a[start:end], b[start:end]
                ours, theirs = ({same_id(row["Id"]): row for row in side} for side in (x, y))
                if not whole and (start == 0 and first or end == len(a) == limit) and len(ours) == len(theirs) == len(y):
                    x = [row for id, row in ours.items() if id in theirs]
                elif sorted(same_id(row["Id"]) for row in x) != sorted(same_id(row["Id"]) for row in y):
                    return a, b
                lined_a += x
                lined_b += [theirs[same_id(row["Id"])] for row in x]
                start = end
            return lined_a, lined_b
        return line_up


class Comparison:
    """Compares two bodies, applying the rules; `used` collects the rules that matched a field. `line_up`
    (Ties.of) puts the rows of a top-level list that tie in one order first."""

    def __init__(self, rules, line_up=None):
        self.line_up = line_up
        self.by_path = {root(p): rule for rule in rules for p in rule.paths}
        self.used = set()
        self.differences = []

    def add(self, path, at, kind, oracle, ferrofin):
        self.differences.append(Difference(path or "$", at or "$", kind, brief(oracle), brief(ferrofin)))

    def walk(self, a, b, path, at):
        rule = self.by_path.get(path)
        if rule and rule.kind == "opaque":
            self.used.add(rule)
            if (a is None) != (b is None):
                self.add(path, at, "null", a, b)
            elif json_type(a) != json_type(b):
                self.add(path, at, "type", a, b)
            return
        if json_type(a) != json_type(b):
            self.add(path, at, "null" if a is None or b is None else "type", a, b)
        elif rule and rule.kind == "opaque-keys" and isinstance(a, dict):
            self.opaque_keys(a, b, path, at, rule)
        elif isinstance(a, dict):
            for key in sorted(set(a) | set(b)):
                child = f"{path}.{key}" if path else key
                where = f"{at}.{key}" if at else key
                if key not in b:
                    self.add(child, where, "missing", a[key], None)
                elif key not in a:
                    self.add(child, where, "extra", None, b[key])
                elif not self.own_id(a, b, key, child):
                    self.walk(a[key], b[key], child, where)
        elif isinstance(a, list):
            self.arrays(a, b, path, at, rule)
        elif a != b:
            self.add(path, at, "value", a, b)

    def own_id(self, a, b, key, path):
        """Whether an own-id rule accepts the field: the oracle's value is the id its object names in the
        rule's `by`, and Ferrofin's is another string."""
        rule = self.by_path.get(path)
        if not (rule and rule.kind == "own-id" and a.get(rule.by) and isinstance(b[key], str)
                and same_id(a[key]) == same_id(a[rule.by]) != same_id(b[key])):
            return False
        self.used.add(rule)
        return True

    def opaque_keys(self, a, b, path, at, rule):
        """Objects whose keys are opaque (an image tag): the keys may differ, the number of entries
        and the values may not. Values are paired in their own sorted order, so the keys never decide."""
        self.used.add(rule)
        if len(a) != len(b):
            self.add(path, at, "length", a, b)
        by_value = lambda items: sorted(items, key=lambda item: json.dumps(item[1], sort_keys=True))
        for (key, x), (_, y) in zip(by_value(a.items()), by_value(b.items())):
            self.walk(x, y, f"{path}.{{key}}", f"{at}.{key}")

    def arrays(self, a, b, path, at, rule):
        if self.line_up and path in ("", "Items", "SearchHints"):   # the answer's own list, never one inside a row
            a, b = self.line_up(a, b)
        if rule and rule.kind == "unordered":
            self.used.add(rule)
            key = rule.by
            if not all(isinstance(x, dict) and key in x for x in a + b):
                self.add(path, at, "type", a, b)
                return
            a, b = sorted(a, key=lambda x: str(x[key])), sorted(b, key=lambda x: str(x[key]))
        elif (pairs := self.reordered(a, b, f"{path}[]")) is not None:
            self.add(path, at, "order", *pairs[0])
            for index, (x, y) in enumerate(pairs[1]):
                self.walk(x, y, f"{path}[]", f"{at}[{index}]")
            return
        if len(a) != len(b):
            self.add(path, at, "length", a, b)
        for index, (x, y) in enumerate(zip(a, b)):
            child, where = f"{path}[]", f"{at}[{index}]"
            if self.other_items(x, y, child):
                # two different items in the same place: the order or the selection differs, and that is
                # the difference; comparing one item's fields with another's would only repeat it
                self.add(f"{child}.Id", f"{where}.Id", "value", x["Id"], y["Id"])
            else:
                self.walk(x, y, child, where)

    def reordered(self, a, b, path):
        """When two arrays hold the same items in another order: `((oracle, ferrofin), pairs)`, the two
        sides' items at the first position where the orders part, and each item paired with its own, in the
        oracle's order; else None. Objects are the same item by the first of ITEM_KEYS that every item on both
        sides has and no rule makes opaque (dashes and case set aside); if that key repeats on a side, they
        compare by position (the next key is not tried). Scalars are the same by value. Arrays a rule names
        are left to it (`unordered` pairs by its own `by`), and a rule on the items keeps position."""
        if len(a) != len(b) or len(a) < 2 or path in self.by_path:
            return None
        if all(isinstance(x, dict) for x in a + b):
            field = next((f for f in ITEM_KEYS if all(f in x for x in a + b)
                          and not ((r := self.by_path.get(f"{path}.{f}")) and r.kind == "opaque")), None)
            if field is None:
                return None
            identity = lambda x: same_id(x[field])
        elif not any(isinstance(x, (dict, list)) for x in a + b):
            identity = lambda x: json.dumps(x, sort_keys=True)
        else:
            return None
        ka, kb = [identity(x) for x in a], [identity(y) for y in b]
        if ka == kb or sorted(ka) != sorted(kb):
            return None
        if len(set(ka)) != len(ka) and isinstance(a[0], dict):   # a repeated key would pair the wrong items
            return None
        by_key = {}
        for k, y in zip(kb, b):
            by_key.setdefault(k, []).append(y)
        at = next(i for i, (x, y) in enumerate(zip(ka, kb)) if x != y)
        shown = lambda keys: f"[{at}] {keys[at]} of {len(keys)}"
        return (shown(ka), shown(kb)), [(x, by_key[k].pop(0)) for k, x in zip(ka, a)]

    def other_items(self, x, y, path):
        """Whether two array elements are different items: objects whose ids differ, also once dashes and
        case are set aside (a format difference is reported at the id, the fields still compared), where no
        rule applies to the element or makes its id opaque."""
        if not (isinstance(x, dict) and isinstance(y, dict) and "Id" in x and "Id" in y) or path in self.by_path:
            return False
        if same_id(x["Id"]) == same_id(y["Id"]):
            return False
        rule = self.by_path.get(f"{path}.Id")
        return not (rule and rule.kind == "opaque")


def compare_bodies(oracle_body, ferrofin_body, rules, used, line_up=None):
    comparison = Comparison(rules, line_up)
    comparison.walk(oracle_body, ferrofin_body, "", "")
    used |= comparison.used
    return comparison.differences


#: How much of a differing body results.json keeps: a video stream is compared whole, never stored whole.
STORED_BODY_BYTES = 256 * 1024


def stored(body):
    """A body as results.json keeps it: whole when small, else its start, its size and its digest."""
    if len(body) <= STORED_BODY_BYTES:
        return body.decode("utf-8", "replace")
    head = body[:STORED_BODY_BYTES].decode("utf-8", "replace")
    return f"{head}\n… {len(body)} bytes in all, sha256 {hashlib.sha256(body).hexdigest()}"


def decode(response):
    """The JSON of a response, or (None, reason) when it has none."""
    if not response.body:
        return None, "empty"
    try:
        return json.loads(response.body), ""
    except ValueError:
        return None, "not JSON"


# ── the ledger ──────────────────────────────────────────────────────────────
@dataclass(frozen=True)
class Entry:
    request: str
    path: str
    kinds: tuple
    verified: str
    issue: int
    reason: str

    def link(self):
        return f"VERIFIED {self.verified}" if self.verified else f"issue gl-{self.issue}"


def verified_rows(source=None):
    """`{"GET /Shows/NextUp", …}`: the rows of the parity record (`handlers::VERIFIED`)."""
    text = Path(source or ROOT / VERIFIED_SOURCE).read_text()
    if "pub const VERIFIED:" not in text:
        raise ParityError(f"{source or VERIFIED_SOURCE} has no `pub const VERIFIED:`")
    block = text.split("pub const VERIFIED:", 1)[1].split("\n];", 1)[0]
    return {f"{method.upper()} {path}" for method, path in re.findall(r'method:\s*"(\w+)",\s*path:\s*"([^"]+)"', block)}


def load_ledger(path, source=None):
    data = tomllib.loads(Path(path).read_text())
    unknown = set(data) - {"version", "entry"}
    if unknown:
        raise ParityError(f"{path}: unknown key(s) {', '.join(sorted(unknown))}")
    rows = None
    entries = []
    for number, row in enumerate(data.get("entry", []), 1):
        where = f"{path}: entry {number}"
        unknown = set(row) - {"request", "path", "kind", "verified", "issue", "reason"}
        if unknown:
            raise ParityError(f"{where}: unknown key(s) {', '.join(sorted(unknown))}")
        for key in ("request", "path", "reason"):
            if not isinstance(row.get(key), str) or not row[key].strip():
                raise ParityError(f"{where}: `{key}` is required")
        if ("verified" in row) == ("issue" in row):
            raise ParityError(f"{where}: needs exactly one link, `verified = \"<METHOD> <path>\"` or `issue = <iid>`")
        kinds = row.get("kind")
        kinds = [kinds] if isinstance(kinds, str) else kinds
        if not isinstance(kinds, list) or not kinds or set(kinds) - set(KINDS):
            raise ParityError(f"{where}: `kind` is required: one or more of {', '.join(KINDS)}")
        verified, issue = row.get("verified", ""), row.get("issue", 0)
        if "verified" in row and (not isinstance(verified, str) or not verified.strip()):
            raise ParityError(f"{where}: `verified` is \"<METHOD> <path>\"")
        if verified:
            rows = verified_rows(source) if rows is None else rows
            method, _, route = verified.partition(" ")
            if f"{method.upper()} {route}" not in rows:
                raise ParityError(f"{where}: `{verified}` is not a row of the parity record (handlers::VERIFIED)")
        elif isinstance(issue, bool) or not isinstance(issue, int) or issue <= 0:
            raise ParityError(f"{where}: `issue` is a GitLab issue number")
        entries.append(Entry(row["request"], row["path"], tuple(kinds), verified, issue, row["reason"].strip()))
    return entries


#: A 32-hex path segment: an image tag used as a key. `findings` groups them as one.
HEX_KEY = re.compile(r"(?<=\.)[0-9a-f]{32}(?=\.|$)")


def tag_path(path):
    """A field path with its image-tag keys as `<tag>`, as filed.toml, the ledger and `findings` write them."""
    return HEX_KEY.sub("<tag>", path)


# ── filed differences (filed.toml) ──────────────────────────────────────────
@dataclass(frozen=True)
class FiledEntry:
    request: str
    path: str
    kinds: tuple
    issue: int


def load_filed(path):
    """The differences already filed as GitLab issues: still new (they gate until fixed or ledgered), but
    the report and new-differences.json name the issue, and `findings` does not offer them again."""
    data = tomllib.loads(Path(path).read_text())
    unknown = set(data) - {"version", "filed"}
    if unknown:
        raise ParityError(f"{path}: unknown key(s) {', '.join(sorted(unknown))}")
    entries = []
    for number, row in enumerate(data.get("filed", []), 1):
        where = f"{path}: filed {number}"
        unknown = set(row) - {"request", "path", "kind", "issue"}
        if unknown:
            raise ParityError(f"{where}: unknown key(s) {', '.join(sorted(unknown))}")
        for key in ("request", "path"):
            if not isinstance(row.get(key), str) or not row[key].strip():
                raise ParityError(f"{where}: `{key}` is required")
        kinds = row.get("kind")
        kinds = [kinds] if isinstance(kinds, str) else kinds
        if not isinstance(kinds, list) or not kinds or set(kinds) - set(KINDS):
            raise ParityError(f"{where}: `kind` is required: one or more of {', '.join(KINDS)}")
        issue = row.get("issue")
        if isinstance(issue, bool) or not isinstance(issue, int) or issue <= 0:
            raise ParityError(f"{where}: `issue` is a GitLab issue number")
        entries.append(FiledEntry(row["request"], row["path"], tuple(kinds), issue))
    return entries


def filed_issue(entries, request_id, difference):
    """The issue a difference was filed as, or None. Paths are matched with their image-tag keys as
    `<tag>` (how `findings` prints them), so one entry covers a blurhash map's every tag."""
    path = tag_path(difference.path)
    for entry in entries:
        if fnmatch.fnmatchcase(request_id, entry.request) and tag_path(entry.path) == path and difference.kind in entry.kinds:
            return entry.issue
    return None


def unused_filed(entries, results):
    """The filed entries no difference of the run matched: fixed, or no longer sent."""
    unused = []
    for entry in entries:
        if not any(filed_issue([entry], r["id"], Difference(d["path"], d["at"], d["kind"], d["oracle"], d["ferrofin"]))
                   for r in results for d in r["differences"] if not d["ledger"]):
            unused.append({"request": entry.request, "path": entry.path, "issue": entry.issue})
    return unused


def normalised(body, rules):
    """`(body as the comparison saw it, the paths of the rules that changed it)`: an opaque value is
    `<opaque>`, an opaque-keys object's keys are `<key N>` in the order of their values, an unordered
    array is sorted by its key. The bodies new-differences.json carries for filing."""
    by_path = {root(p): rule for rule in rules for p in rule.paths}
    applied = set()

    def walk(value, path):
        rule = by_path.get(path)
        if rule and rule.kind == "opaque":
            applied.add(path or "$")
            return value if value is None else "<opaque>"
        if isinstance(value, dict):
            if rule and rule.kind == "opaque-keys":
                applied.add(path or "$")
                ordered = sorted(value.values(), key=lambda item: json.dumps(item, sort_keys=True))
                return {f"<key {n}>": walk(item, f"{path}.{{key}}") for n, item in enumerate(ordered, 1)}
            return {key: walk(item, f"{path}.{key}" if path else key) for key, item in value.items()}
        if isinstance(value, list):
            if rule and rule.kind == "unordered" and all(isinstance(x, dict) and rule.by in x for x in value):
                applied.add(path or "$")
                value = sorted(value, key=lambda x: str(x[rule.by]))
            return [walk(item, f"{path}[]") for item in value]
        return value

    shown = walk(body, "")
    return shown, sorted(applied)


def matching_entry(entries, request_id, difference):
    """The ledger entry that accepts a difference, or None. Image-tag keys match as `<tag>`, as in filed.toml."""
    path = tag_path(difference.path)
    for entry in entries:
        if (fnmatch.fnmatchcase(request_id, entry.request) and tag_path(entry.path) == path
                and difference.kind in entry.kinds):
            return entry
    return None


# ── one request, both servers ───────────────────────────────────────────────
#: What a server's own harness token is replaced by in its answers (a playlist's `ApiKey=`).
TOKEN_MARK = b"<token>"


def masked(response, token):
    """The response with the harness's own token for that server replaced by TOKEN_MARK: each server
    puts the token its session holds into the URLs it writes, which can never agree and must not be stored."""
    if not re.fullmatch(r"[0-9a-f]{32}", token or "") or token.encode() not in response.body:   # both servers' tokens are GUIDs ("N")
        return response
    return dataclasses.replace(response, body=response.body.replace(token.encode(), TOKEN_MARK))


def rows_once(body):
    """What is wrong with a list read to its end: a row that came twice, or one of its total that never came."""
    ids = [row.get("Id") for row in body["Items"]]
    if len(ids) == len(set(ids)) == body.get("TotalRecordCount"):
        return "every row once"
    return f"{len(ids)} rows, {len(set(ids))} different ones, of {body.get('TotalRecordCount')}"


def examine(request, oracle, ferrofin, rules, used, databases=False, line_up=None):
    """`(state, differences)` for one request. State is `match`, `differences` or `oracle failed`."""
    unexpected = oracle.status != request.expect_status
    trapped = unexpected and request.oracle_trap
    if trapped and not databases:   # a trap is Jellyfin's: between two databases it excuses only the same failure on both
        return "oracle failed", []
    differences = []
    answer = lambda r: str(r.status) if r.status is not None else r.error
    if oracle.status != ferrofin.status:
        differences.append(Difference("$status", "$status", "status", answer(oracle), answer(ferrofin)))
    elif oracle.status is None:
        differences.append(Difference("$status", "$status", "status", oracle.error, ferrofin.error))
    else:
        if databases and oracle.content_type != ferrofin.content_type:   # what is left to compare of a body that never agrees
            differences.append(Difference("$content-type", "$content-type", "value", oracle.content_type, ferrofin.content_type))
        (a, why_a), (b, why_b) = decode(oracle), decode(ferrofin)
        whole = next((rule for rule in rules if "$" in rule.paths and rule.kind == "opaque"), None)
        if why_a or why_b:
            if whole and why_a == why_b == "not JSON":
                used.add(whole)   # bytes that can never agree (an encoder's output): both answered a body
            elif (why_a, oracle.body) != (why_b, ferrofin.body):
                differences.append(Difference("$", "$", "value", why_a or "body", why_b or "body"))
        else:
            differences += compare_bodies(a, b, rules, used, line_up)
            if request.pages and oracle.status == 200 and all(isinstance(body, dict) and isinstance(body.get("Items"), list) for body in (a, b)):
                counts = rows_once(a), rows_once(b)
                if counts != ("every row once",) * 2:
                    differences.append(Difference("Items", "Items", "length", *counts))
        if unexpected and not trapped:   # both answered the same error: that is not parity, it is a request that does not work
            differences.append(Difference("$status", "$status", "status", f"{oracle.status} (expected {request.expect_status})",
                                          f"{ferrofin.status}"))
    return ("differences" if differences else "oracle failed" if trapped else "match"), differences


class Outcome(NamedTuple):
    """What run_requests did: the results, the rules used, whether the cap stopped it, why it failed."""
    results: list
    used: set
    cap_exceeded: bool
    failure: str
    timing: dict   # per phase: {"reads": {requests, seconds, concurrency}, "writes": {requests, seconds, resets_s}}


ROLES = ("oracle", "ferrofin")
#: What the report calls the two, unless run.json names them (`sides`: the two databases of `--databases`).
SIDES = ("Jellyfin", "Ferrofin")
#: Reads in flight per server at once (PARITY_CONCURRENCY): default 4, 1 to 8 (run.sh holds the same range).
CONCURRENCY_DEFAULT = 4
CONCURRENCY_RANGE = (1, 8)
#: Between the polls of a read-back that waits for a background refresh (gates/isolation.sh's POLL_S, 1 s).
SETTLE_POLL_S = 1


def run_requests(requests, ids, oracle_url, ferrofin_url, tokens, rules, entries, request_timeout, deadline,
                 now=time.monotonic, wall=time.time, send=fetch, reset=None, concurrency=1, filed=(), sleep=time.sleep, ties=None):
    """Send every read to both servers, `concurrency` pairs at a time (so each server has at most that many
    in flight), then each write one at a time, each on a fresh database copy (`reset(timeout)` gives both
    servers one and returns new tokens), after its setup steps and followed by its read-backs, until
    `deadline` (epoch seconds, None for none). Writes never run beside reads: every read is answered first."""
    low, high = CONCURRENCY_RANGE
    if not low <= concurrency <= high:
        raise ParityError(f"the read concurrency is {low} to {high}")
    reads = [r for r in requests if not r.is_write]
    writes = [r for r in requests if r.is_write]
    if writes and reset is None:
        raise ParityError("a write needs a fresh database copy on both servers: give the run a reset (--reset-command)")
    planned = len(every_id(requests))
    urls, tokens = dict(zip(ROLES, (oracle_url, ferrofin_url))), dict(tokens)
    used, results = set(), []

    def budget():
        """`(seconds this call may take, whether the cap is already spent)`: the request timeout, held to the time left."""
        remaining = None if deadline is None else deadline - wall()
        if remaining is not None and remaining <= 0:
            return 0, True
        return (request_timeout if remaining is None else min(request_timeout, remaining)), False

    def exchange(request, paths, bodies=None, unsent=None):
        """Both servers' answers, or None when the cap cut the pair short. A side in `unsent` is not
        asked: its answer is the given stand-in (a step an earlier answer gave nothing to ask about)."""
        replies = []
        for role in ROLES:   # each call gets what is left, not the pair's first share
            if unsent and role in unsent:
                replies.append(unsent[role])
                continue
            timeout, spent = budget()
            if spent:
                return None
            headers = auth_header(tokens[role])
            body = (bodies or {}).get(role)
            if body is not None:
                headers["Content-Type"] = "application/json"
            reply = send(urls[role], request.method, paths[role], headers, timeout, now, body=body)
            if timeout < request_timeout and reply.error == "timeout":
                return None   # cut short by the cap, not slow: the request does not count against Ferrofin
            replies.append(reply)
        return replies

    def settled(request, paths, replies):
        """The read-back's answers once each server's has its `settle` field: a server that answered
        without it (its refresh still queued) is asked again every SETTLE_POLL_S, within the request
        timeout; the last answer stands when the field never comes. None when the cap cut it short."""
        replies = list(replies)
        for index, role in enumerate(ROLES):
            give_up = now() + request_timeout   # each server settles in a window of its own
            while replies[index].status == 200 and not has_field(decode(replies[index])[0], request.settle) and now() < give_up:
                sleep(SETTLE_POLL_S)
                timeout, spent = budget()
                if spent:
                    return None
                reply = send(urls[role], request.method, paths[role], auth_header(tokens[role]), timeout, now)
                if timeout < request_timeout and reply.error == "timeout":
                    return None   # cut short by the cap, as in exchange()
                replies[index] = reply
        return replies

    def record(request, paths, a, b, state=None, keep=True, **extra):
        differences = []
        # Each server's own token only: a field that carries it is still compared (both sides read <token>),
        # and a field only one server answers is still a missing or extra difference.
        a, b = masked(a, tokens["oracle"]), masked(b, tokens["ferrofin"])
        if state is None:
            state, differences = examine(request, a, b, rules_for(rules, request.id), used, ties is not None,
                                         ties and ties.of(paths["oracle"], request.pages))
        rows = []
        for difference in differences:
            entry = matching_entry(entries, request.id, difference)
            rows.append({**difference.as_dict(), "ledger": entry.link() if entry else None,
                         "ledger_reason": entry.reason if entry else None,
                         "ledger_entry": entries.index(entry) if entry else None,
                         "filed": None if entry else filed_issue(filed, request.id, difference)})
        if state == "differences" and all(row["ledger"] for row in rows):
            state = "ledgered"
        result = {"id": request.id, "method": request.method, "target": paths["oracle"], "source": request.source,
                  "state": state, "oracle": a.brief(), "ferrofin": b.brief(), "differences": rows,
                  "bodies": {"oracle": stored(a.body), "ferrofin": stored(b.body)} if state == "differences" else None, **extra}
        if paths["ferrofin"] != paths["oracle"]:
            result["ferrofin_target"] = paths["ferrofin"]
        if request.of:
            result["of"] = request.of
        if request.file:
            result["file"] = request.file
        if state == "oracle failed" and request.oracle_trap:
            result["oracle_trap"] = request.oracle_trap
        if keep:
            results.append(result)
        return result

    def past_deadline():
        return deadline is not None and wall() >= deadline

    timing = {"reads": {"requests": 0, "seconds": 0.0, "concurrency": concurrency},
              "writes": {"requests": 0, "seconds": 0.0, "resets_s": 0.0}}
    phase = {"name": "reads", "started": now()}

    def finish(cap_exceeded=False, failure=""):
        timing[phase["name"]]["seconds"] = round(now() - phase["started"], 3)
        timing["reads"]["requests"] = sum(1 for r in results if r["method"] in ("GET", "HEAD") and "of" not in r)
        timing["writes"]["requests"] = len(results) - timing["reads"]["requests"]
        timing["writes"]["resets_s"] = round(sum(r.get("reset_s", 0.0) for r in results), 3)
        return Outcome(results, used, cap_exceeded, failure, timing)

    def whole_list(request):
        """Both servers' answers to a list asked page by page: each server's pages put together as one
        answer, so a row that repeats or goes missing between two pages shows. A page that is no list of
        items ends it: that page is the answer."""
        whole, start, total = None, 0, 1
        while start < total:
            path = target(dataclasses.replace(request, query={**request.query, "startIndex": start}), ids)
            replies = exchange(request, {"oracle": path, "ferrofin": path})
            if replies is None:
                return None
            pages = [decode(reply)[0] for reply in replies]
            if not all(reply.status == 200 and isinstance(page, dict) and isinstance(page.get("Items"), list)
                       for reply, page in zip(replies, pages)):
                return replies
            whole = whole or [{**page, "Items": []} for page in pages]
            for answer, page in zip(whole, pages):
                answer["Items"] += page["Items"]
            start += request.query["limit"]
            total = max(page.get("TotalRecordCount") or 0 for page in pages)
        return [dataclasses.replace(reply, body=json.dumps(answer).encode()) for reply, answer in zip(replies, whole)]

    def read(request):
        """One read sent to both servers: its result, or None when the cap cut it short."""
        path = target(request, ids)
        replies = whole_list(request) if request.pages else exchange(request, {"oracle": path, "ferrofin": path})
        return None if replies is None else record(request, {"oracle": path, "ferrofin": path}, *replies, keep=False)

    if concurrency == 1:
        for request in reads:
            result = read(request)
            if result is None:
                return finish(cap_exceeded=True)
            results.append(result)
            if past_deadline():
                return finish(cap_exceeded=len(results) < planned)
    elif reads:
        # Each worker sends one read to the oracle, then to Ferrofin: neither server has more than
        # `concurrency` in flight. Results keep the request file's order.
        with concurrent.futures.ThreadPoolExecutor(max_workers=concurrency) as pool:
            done = list(pool.map(read, reads))
        results.extend(result for result in done if result is not None)
        if None in done or (past_deadline() and len(results) < planned):
            return finish(cap_exceeded=True)

    timing["reads"]["seconds"] = round(now() - phase["started"], 3)
    phase.update(name="writes", started=now())
    for write in writes:
        remaining = None if deadline is None else deadline - wall()
        if remaining is not None and remaining <= 0:
            return finish(cap_exceeded=True)
        started = now()
        try:
            tokens = dict(reset(remaining))
        except ResetError as err:
            if err.timed_out and remaining is not None:
                return finish(cap_exceeded=True)
            return finish(failure=f"resetting the servers before `{write.id}` failed: {err}")
        reset_s = round(now() - started, 3)
        # Each server's answers so far in this write test, for the `{setup.…}` and `{write.…}` templates.
        captures = {role: {} for role in ROLES}
        steps = [(step, "setup." + step.id.split("/", 1)[1]) for step in write.setup] + [(write, "write")]
        steps += [(readback, None) for readback in write.readbacks]
        skipped = None   # why the rest of the test is not sent: the oracle failed a step the rest builds on
        for request, key in steps:
            extra = {"reset_s": reset_s} if request is write else {}
            if skipped:
                stand_in = Response(None, b"", 0.0, f"not sent: {skipped}")
                record(request, {"oracle": request.path, "ferrofin": request.path}, stand_in, stand_in, state="oracle failed", **extra)
                continue
            paths, bodies, unsent = {}, {}, {}
            for role in ROLES:
                try:
                    paths[role] = target(request, ids, captures[role])
                    bodies[role] = body_of(request, ids, captures[role])
                except CaptureMissing as err:   # what an earlier answer on this server lacked: this server is not asked
                    paths[role], bodies[role] = request.path, None
                    unsent[role] = Response(None, b"", 0.0, f"not sent: {err}")
            replies = exchange(request, paths, bodies, unsent=unsent)
            if replies is not None and request.settle:
                replies = settled(request, paths, replies)
            if replies is None:
                return finish(cap_exceeded=True)
            # A trap excuses an oracle that stalled or failed, never a server that was not asked at all.
            result = record(dataclasses.replace(request, oracle_trap="") if unsent else request, paths, *replies, **extra)
            if key:
                for role, reply in zip(ROLES, replies):
                    captures[role][key] = decode(reply)[0]
                if result["state"] == "oracle failed":
                    skipped = "a setup step failed on the oracle" if key != "write" else "the write failed on the oracle"
        if past_deadline():
            return finish(cap_exceeded=len(results) < planned)
    return finish()


def verdict_of(results, cap_exceeded, failure=""):
    if failure:
        return "run failed", failure
    if cap_exceeded:
        return "run failed", "cap exceeded: the run passed its time limit before every request was sent"
    if results and all(r["state"] == "oracle failed" for r in results):
        return "run failed", "no request was compared: the oracle failed on every one"
    new = sum(1 for r in results for d in r["differences"] if not d["ledger"])
    if new:
        return "new differences", f"{new} new difference(s) in {sum(1 for r in results if r['state'] == 'differences')} request(s)"
    return "pass", "no new differences"


def exit_code(verdict):
    return 0 if verdict == "pass" else 1


# ── the report ──────────────────────────────────────────────────────────────
CSS = """
:root{color-scheme:light dark;--bg:#fff;--fg:#1c1f24;--mut:#5b6470;--line:#d6dae0;--bad:#b3261e;--ok:#1a7f37;--warn:#9a6700;--card:#f6f8fa}
@media (prefers-color-scheme:dark){:root{--bg:#14171c;--fg:#e6e9ee;--mut:#9aa4b2;--line:#2c323b;--bad:#ff8a80;--ok:#56d364;--warn:#e3b341;--card:#1b2027}}
body{background:var(--bg);color:var(--fg);font:15px/1.5 system-ui,sans-serif;margin:0}main{max-width:70rem;margin:0 auto;padding:1.5rem 1rem 4rem}
h1{font-size:1.5rem;margin:0 0 .25rem}h2{font-size:1.15rem;margin:2rem 0 .5rem}code,pre{font:13px/1.45 ui-monospace,monospace}
pre{background:var(--card);border:1px solid var(--line);padding:.6rem;overflow:auto;max-height:28rem}
table{border-collapse:collapse;width:100%;margin:.5rem 0}th,td{border-bottom:1px solid var(--line);padding:.35rem .5rem;text-align:left;vertical-align:top;overflow-wrap:anywhere}
.v{display:inline-block;padding:.15rem .6rem;border-radius:.3rem;font-weight:600;border:1px solid currentColor}.pass{color:var(--ok)}.bad{color:var(--bad)}.warn{color:var(--warn)}
.mut{color:var(--mut)}details{margin:.4rem 0}summary{cursor:pointer}
@media (max-width:40rem){table,thead,tbody,tr,th,td{display:block}thead{display:none}tr{border-bottom:1px solid var(--line);padding:.4rem 0}}
"""


def esc(value):
    return html.escape(str(value))


def table(headers, rows):
    head = "".join(f"<th>{esc(h)}</th>" for h in headers)
    body = "".join("<tr>" + "".join(f"<td>{cell}</td>" for cell in row) + "</tr>" for row in rows)
    return f"<table><thead><tr>{head}</tr></thead><tbody>{body}</tbody></table>"


def difference_rows(result, only_new):
    for d in result["differences"]:
        if bool(d["ledger"]) != only_new:
            yield [f"<code>{esc(result['id'])}</code>", f"<code>{esc(d['at'])}</code>", esc(d["kind"]),
                   f"<code>{esc(d['oracle'])}</code>", f"<code>{esc(d['ferrofin'])}</code>",
                   esc(f"gl-{d['filed']}") if d.get("filed") else "<span class='mut'>not yet</span>"]


def render(summary):
    """`summary` (see write_results) as one self-contained HTML page."""
    results, run = summary["requests"], summary.get("run", {})
    verdict, reason = summary["verdict"], summary["reason"]
    css = "pass" if verdict == "pass" else "bad"
    sides = run.get("sides", SIDES)
    out = [f"<h1>Parity run {esc(run.get('name', ''))}</h1>",
           f"<p><span class='v {css}'>{esc(verdict.upper())}</span> {esc(reason)}</p>"]
    facts = [("Oracle", run.get("oracle", {}).get("image", "")), ("Ferrofin", run.get("ferrofin", {}).get("image", "")),
             ("Requests sent", f"{len(results)} of {summary['planned']}"),
             ("Boot", " / ".join(f"{name} {run[side]['boot_s']} s" for name, side in zip(sides, ROLES)
                                 if run.get(side, {}).get("boot_s") is not None)),
             ("Elapsed", f"{summary['elapsed_s']:.1f} s of the {summary['cap_s']} s cap, boot included" if summary.get("cap_s") else f"{summary['elapsed_s']:.1f} s"),
             ("Request timeout", f"{summary['request_timeout_s']} s" if summary.get("request_timeout_s") else ""),
             ("Reads", reads_fact(summary.get("timing"))), ("Writes", writes_fact(summary.get("timing"))),
             ("Resets before writes", resets_fact(results))]
    out.append(table(["", ""], [[esc(k), esc(v)] for k, v in facts if v != ""]))
    new = sorted((r for r in results if r["state"] == "differences"), key=lambda r: r["target"].split("?")[0])
    out.append(f"<h2>New differences ({sum(1 for r in new for d in r['differences'] if not d['ledger'])})</h2>")
    if new:
        out.append(table(["Request", "Where", "Kind", *sides, "Filed as"],
                         [row for r in new for row in difference_rows(r, True)]))
        for r in new:
            out.append(f"<details open><summary><code>{esc(r['method'])} {esc(r['target'])}</code> "
                       f"({sides[0]} {esc(r['oracle']['status'] or r['oracle']['error'])}, "
                       f"{sides[1]} {esc(r['ferrofin']['status'] or r['ferrofin']['error'])})</summary>")
            for name, side in zip(sides, ROLES):
                out.append(f"<p class='mut'>{name} response</p><pre>{esc(pretty(r['bodies'][side]))}</pre>")
            out.append("</details>")
    else:
        out.append("<p class='mut'>None.</p>")
    ledgered = {}
    for r in results:
        for d in r["differences"]:
            if d["ledger"]:
                ledgered.setdefault(d["ledger"], []).append((r["id"], d))
    out.append(f"<h2>Matched by the ledger ({sum(len(v) for v in ledgered.values())})</h2>")
    for link, rows in sorted(ledgered.items()):
        out.append(f"<h3>{esc(link)}</h3>" + table(["Request", "Where", "Kind", *sides],
                   [[f"<code>{esc(i)}</code>", f"<code>{esc(d['at'])}</code>", esc(d["kind"]), f"<code>{esc(d['oracle'])}</code>",
                     f"<code>{esc(d['ferrofin'])}</code>"] for i, d in rows]))
    if not ledgered:
        out.append("<p class='mut'>None.</p>")
    failed = [r for r in results if r["state"] == "oracle failed"]
    out.append(f"<h2>Oracle failures ({len(failed)})</h2>")
    out.append(table(["Request", f"{sides[0]} answered", "Why the oracle is excused", f"{sides[1]} answered"],
                     [[f"<code>{esc(r['id'])}</code>", esc(r['oracle']['error'] or r['oracle']['status']), esc(r.get("oracle_trap", "")),
                       esc(r['ferrofin']['error'] or r['ferrofin']['status'])] for r in failed]) if failed else "<p class='mut'>None.</p>")
    out.append("<h2>Normalisation rules that matched nothing</h2>")
    unused = summary["unused_rules"]
    out.append("<ul>" + "".join(f"<li><code>{esc(', '.join(u['paths']))}</code> <span class='mut'>{esc(u['reason'])}</span></li>"
                                 for u in unused) + "</ul>" if unused else "<p class='mut'>None.</p>")
    stale = summary["unused_ledger"]
    out.append("<h2>Ledger entries that matched nothing</h2>")
    out.append("<ul>" + "".join(f"<li><code>{esc(u['request'])} {esc(u['path'])}</code> <span class='mut'>{esc(u['link'])}</span></li>"
                                 for u in stale) + "</ul>" if stale else "<p class='mut'>None.</p>")
    files = time_by_file(results)
    if files:
        out.append("<h2>By request file</h2><p class='mut'>Each request file is a group of its own. Server time is the two servers' "
                   "answer times added up; reads overlap PARITY_CONCURRENCY at a time, so it is more than the time the reads took.</p>")
        out.append(table(["File", "Requests", "Identical", "Ledgered", "New differences", "Oracle failed", *(f"{name} s" for name in sides), "Resets s"],
                         [[f"<code>{esc(name)}</code>", str(row["requests"])]
                          + [str(row["states"].get(state, 0)) for state in ("match", "ledgered", "differences", "oracle failed")]
                          + [f"{row['oracle_s']:.1f}", f"{row['ferrofin_s']:.1f}", f"{row['resets_s']:.1f}"] for name, row in files.items()]))
    writes = [r for r in results if "reset_s" in r]
    if writes:   # each write on its fresh copy, with what its read-backs found
        out.append(f"<h2>Writes ({len(writes)})</h2>")
        out.append(table(["Write", "Reset", "Answer", "Setup steps and read-backs"],
                         [[f"<code>{esc(w['method'])} {esc(w['id'])}</code>", f"{w['reset_s']:.1f} s", esc(w["state"]),
                           "<br>".join(f"<code>{esc(r['id'])}</code> {esc(r['state'])}" for r in results if r.get("of") == w["id"]) or "none"]
                          for w in writes]))
    stale_filed = summary.get("unused_filed", [])
    if stale_filed:   # fixed, or no longer sent: the entry can leave filed.toml
        out.append("<h2>Filed differences that matched nothing</h2><ul>" + "".join(
            f"<li><code>{esc(u['request'])} {esc(u['path'])}</code> <span class='mut'>gl-{esc(u['issue'])}</span></li>" for u in stale_filed) + "</ul>")
    clean = [r for r in results if r["state"] == "match"]
    out.append(f"<h2>Identical ({len(clean)})</h2>")
    out.append(table(["Request", *(f"{name} ms" for name in sides)],
                     [[f"<code>{esc(r['id'])}</code>", f"{r['oracle']['seconds'] * 1000:.0f}", f"{r['ferrofin']['seconds'] * 1000:.0f}"]
                      for r in clean]) if clean else "<p class='mut'>None.</p>")
    return ("<!doctype html><html lang='en'><head><meta charset='utf-8'><meta name='viewport' content='width=device-width,initial-scale=1'>"
            f"<title>Parity run {esc(run.get('name', ''))}</title><style>{CSS}</style></head><body><main>{''.join(out)}</main></body></html>")


def time_by_file(results):
    """`{file: {requests, oracle_s, ferrofin_s, resets_s, states}}` in the order the files were first sent;
    `states` counts the results by state (`match`, `differences`, …), so each request set is its own group."""
    files = {}
    for r in results:
        if "file" not in r:
            continue
        row = files.setdefault(r["file"], {"requests": 0, "oracle_s": 0.0, "ferrofin_s": 0.0, "resets_s": 0.0, "states": {}})
        row["requests"] += 1
        row["states"][r["state"]] = row["states"].get(r["state"], 0) + 1
        row["oracle_s"] += r["oracle"]["seconds"]
        row["ferrofin_s"] += r["ferrofin"]["seconds"]
        row["resets_s"] += r.get("reset_s", 0.0)
    return files


def reads_fact(timing):
    reads = (timing or {}).get("reads")
    if not reads or not reads["requests"]:
        return ""
    return f"{reads['requests']} reads in {reads['seconds']:.1f} s, {reads['concurrency']} at a time per server"


def writes_fact(timing):
    writes = (timing or {}).get("writes")
    if not writes or not writes["requests"]:
        return ""
    return f"{writes['requests']} write requests in {writes['seconds']:.1f} s, {writes['resets_s']:.1f} s of it resets"


def resets_fact(results):
    """How many resets the writes took and how long, which the cap counts: "" without writes."""
    times = [r["reset_s"] for r in results if "reset_s" in r]
    if not times:
        return ""
    return f"{len(times)} reset{'' if len(times) == 1 else 's'}, {sum(times):.1f} s in all, longest {max(times):.1f} s"


def pretty(body):
    try:
        return json.dumps(json.loads(body), indent=2, ensure_ascii=False, sort_keys=True)
    except ValueError:
        return body


def write_results(out, summary):
    out = Path(out)
    out.mkdir(parents=True, exist_ok=True)
    (out / "results.json").write_text(json.dumps(summary, indent=1, sort_keys=True))
    (out / "report.html").write_text(render(summary))
    gate_result().write(str(out), result_doc(summary))


# ── result.json (the overview) ──────────────────────────────────────────────
#: A request's outcome in the overview, in the order they are shown.
OUTCOMES = ("identical", "order", "accepted", "filed", "new", "oracle_failed")


def gate_result():
    """gates/result.py, the envelope every gate's result.json is written in, loaded by its path."""
    if "gates_result" not in sys.modules:
        spec = importlib.util.spec_from_file_location("gates_result", HERE.parent / "result.py")
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        sys.modules["gates_result"] = module
    return sys.modules["gates_result"]


def outcome(result):
    """What one request's comparison came to: identical; order (the same answer in another order, which the
    ledger accepts: never counted identical); accepted (every difference is in the ledger); filed (every
    difference the ledger does not accept is filed as an issue); new; or oracle failed (Jellyfin did not
    answer as the request expects, so nothing was compared: never counted identical)."""
    if result["state"] == "ledgered" and all(d["kind"] == "order" for d in result["differences"]):
        return "order"
    if result["state"] in ("match", "ledgered", "oracle failed"):
        return {"match": "identical", "ledgered": "accepted", "oracle failed": "oracle_failed"}[result["state"]]
    unaccepted = [d for d in result["differences"] if not d["ledger"]]
    return "filed" if unaccepted and all(d.get("filed") for d in unaccepted) else "new"


def area(target):
    """The API area a request belongs to: its path's first segment (`/Items`, `/Users`, `/Shows` …)."""
    return "/" + target.split("?", 1)[0].lstrip("/").split("/", 1)[0]


def result_doc(summary, regenerated=False):
    """The run's overview in the result envelope: the verdict, each request's outcome counted overall and
    by API area (busiest first), the new differences and the groups of them not filed yet, the issues
    filed, and the Jellyfin version compared against. A result `regenerated` later (`diff.py result`) records
    no host class: the host it would name is the one regenerating it, not the one that ran the gate."""
    results, run = summary.get("requests") or [], summary.get("run") or {}
    counts = dict.fromkeys(OUTCOMES, 0)
    areas = {}
    for r in results:
        kind = outcome(r)
        counts[kind] += 1
        areas.setdefault(area(r["target"]), dict.fromkeys(OUTCOMES, 0))[kind] += 1
    unaccepted = [d for r in results for d in r["differences"] if not d["ledger"]]
    detail = {"reason": summary.get("reason", ""), "planned": summary.get("planned", 0), "sent": len(results),
              "oracle_version": (run.get("oracle") or {}).get("version"),
              "areas": [{"area": name, "requests": sum(c.values()), **c}
                        for name, c in sorted(areas.items(), key=lambda kv: (-sum(kv[1].values()), kv[0]))],
              "new_differences": len(unaccepted),
              "unfiled_groups": len({(tag_path(d.get("path", "")), d.get("kind")) for d in unaccepted if not d.get("filed")}),
              "filed_issues": sorted({d["filed"] for d in unaccepted if d.get("filed")})}
    stamp = lambda t: datetime.fromtimestamp(t, timezone.utc).isoformat(timespec="seconds") if isinstance(t, (int, float)) else None
    started = run.get("started")
    ferrofin, oracle = run.get("ferrofin") or {}, run.get("oracle") or {}
    source = {"commit": run.get("sha") or None, "image": ferrofin.get("image") or None,
              "image_digest": ferrofin.get("image_id") or None, "oracle": oracle.get("image") or None,
              "host_class": None if regenerated else gate_result().host_class(), "fixture": run.get("ids_sha256") or None}
    ended = started + summary["elapsed_s"] if isinstance(started, (int, float)) and summary.get("elapsed_s") else None
    return gate_result().envelope("parity", summary.get("verdict") or "run failed", counts,
                                  source, stamp(started), stamp(ended), detail)


def new_differences(results, rules):
    """new-differences.json: every request with a difference no ledger entry accepts, with the request,
    the field paths, both bodies as the comparison saw them, the rules that changed them, and the issue a
    difference was filed as (filed.toml), for filing them as issues (`diff.py findings`)."""
    entries = []
    for r in results:
        new = [d for d in r["differences"] if not d["ledger"]]
        if not new:
            continue
        applicable = rules_for(rules, r["id"])
        bodies, applied = {}, set()
        for side in ROLES:
            text = (r.get("bodies") or {}).get(side, "")
            try:
                bodies[side], used = normalised(json.loads(text), applicable)
                applied |= set(used)
            except ValueError:
                bodies[side] = text   # not JSON, or cut short (stored()): as kept
        entries.append({"request": r["id"], "method": r["method"], "target": r["target"],
                        **({"ferrofin_target": r["ferrofin_target"]} if "ferrofin_target" in r else {}),
                        "source": r["source"], "file": r.get("file", ""),
                        "status": {"oracle": r["oracle"]["status"] or r["oracle"]["error"], "ferrofin": r["ferrofin"]["status"] or r["ferrofin"]["error"]},
                        "differences": [{**{key: d[key] for key in ("path", "at", "kind", "oracle", "ferrofin")}, "filed": d.get("filed")} for d in new],
                        "bodies": bodies, "rules_applied": sorted(applied)})
    return {"version": 1, "requests": entries}


#: How much of each body a `findings` section shows (an issue's text stays readable).
FINDINGS_BODY_CHARS = 4000


def findings(new, filed):
    """new-differences.json as Markdown for filing: one section per field path and kind not filed yet
    (the dedupe key of the issue tracker, beside the request pattern), each with the requests that show it
    and the first one's values and bodies, then the `filed` entries that matched nothing. What is filed is
    decided by `filed` (filed.toml's entries) as it is now, not by the mark the run stored, so entries
    written after the run are checked against it without another run."""
    as_results = [{"id": entry["request"], "differences": [{**d, "ledger": None} for d in entry["differences"]]}
                  for entry in new["requests"]]
    groups = {}
    for entry in new["requests"]:
        for d in entry["differences"]:
            if not filed_issue(filed, entry["request"], Difference(d["path"], d["at"], d["kind"], d["oracle"], d["ferrofin"])):
                # an image tag as a key (a blurhash map): one group for every tag, not one per image
                path = tag_path(d["path"])
                groups.setdefault((path, d["kind"]), []).append((entry, d))
    sides = new.get("sides", SIDES)
    requests_of = lambda rows: len({entry["request"] for entry, _ in rows})
    out = [f"# New parity differences: {len(groups)} not filed yet\n"]
    for (path, kind), rows in sorted(groups.items(), key=lambda item: (-requests_of(item[1]), item[0])):
        first, d = rows[0]
        ids = sorted({entry["request"] for entry, _ in rows})
        out.append(f"## `{path}` ({kind}) in {len(ids)} request(s)\n")
        out.append(f"- requests: {', '.join(f'`{i}`' for i in ids[:20])}{' …' if len(ids) > 20 else ''}")
        out.append(f"- first: `{first['method']} {first['target']}` ({first['source']})")
        out.append(f"- at `{d['at']}`: {sides[0]} `{d['oracle']}`, {sides[1]} `{d['ferrofin']}`")
        if first["rules_applied"]:
            out.append(f"- normalisation rules applied: {', '.join(f'`{p}`' for p in first['rules_applied'])}")
        for side, name in zip(ROLES, sides):
            body = first["bodies"][side]
            text = body if isinstance(body, str) else json.dumps(body, indent=1, ensure_ascii=False)
            cut = len(text) > FINDINGS_BODY_CHARS
            note = f" (cut at {FINDINGS_BODY_CHARS} characters; the whole body is in new-differences.json)" if cut else ""
            out.append(f"\n{name} (normalised){note}:\n````json\n{text[:FINDINGS_BODY_CHARS]}\n````")
        out.append("")
    unused = unused_filed(filed, as_results)
    if unused:   # a mistyped entry, or one fixed or no longer sent
        out.append(f"# Filed entries that matched nothing on this run: {len(unused)}\n")
        out.extend(f"- `{u['request']}` `{u['path']}`: gl-{u['issue']}" for u in unused)
        out.append("")
    return "\n".join(out)


def read_run(out):
    """The run's own metadata (run.json), or {} when it is missing or unreadable: a report of a run that
    failed early is the one most likely to find it broken."""
    path = Path(out) / "run.json"
    try:
        run = json.loads(path.read_text())
    except (OSError, ValueError):
        return {}
    return run if isinstance(run, dict) else {}


# ── commands ────────────────────────────────────────────────────────────────
def check_inputs(args, ids=None):
    spec = load_discover(args.discover)
    requests = load_requests(args.requests, None if ids is None else placeholder_ids(ids, spec))
    rules = load_rules(args.normalise)
    check_rule_scopes(rules, every_id(requests))
    entries = load_ledger(args.ledger, args.source)
    load_filed(args.filed)   # an invalid links file is refused before anything boots, like the ledger
    return requests, rules, entries


class ResetCommand:
    """The runner's reset (gates/parity/reset.sh RUN_DIR), run in a session of its own so that the cap, or a
    signal to this process, stops it together with everything it started."""

    def __init__(self, command):
        self.argv = shlex.split(command)
        self.process = None

    def __call__(self, timeout):
        self.process = subprocess.Popen(self.argv, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                        stderr=subprocess.PIPE, text=True, start_new_session=True)
        try:
            _, err = self.process.communicate(timeout=timeout)
        except subprocess.TimeoutExpired:
            self.stop()
            raise ResetError(f"the reset did not finish in the {timeout:.0f} s the cap left", timed_out=True) from None
        code, self.process = self.process.returncode, None
        if code:
            lines = [line for line in err.splitlines() if line.strip()]
            # reset.sh prints, per server that failed, the end of what docker said and then its verdict
            raise ResetError("; ".join(lines[-8:]) if lines else f"the reset command exited {code}")

    def stop(self):
        """Kill the reset in flight, if any, and whatever it started."""
        if self.process is None:
            return
        with contextlib.suppress(ProcessLookupError):
            os.killpg(self.process.pid, signal.SIGKILL)
        # `timeout` puts the docker calls it wraps in process groups of their own, still in this session
        subprocess.run(["pkill", "-KILL", "-s", str(self.process.pid)], check=False)
        self.process.communicate()
        self.process = None


def command_run(args):
    low, high = REQUEST_TIMEOUT_RANGE_S
    if not low <= args.request_timeout <= high:
        raise ParityError(f"--request-timeout is {low} to {high} seconds")
    ids = json.loads(Path(args.ids).read_text())
    requests, rules, entries = check_inputs(args, ids)   # every template resolves before the first request
    low, high = CONCURRENCY_RANGE
    if not low <= args.concurrency <= high:
        raise ParityError(f"--concurrency is {low} to {high}")
    if any(r.is_write for r in requests) and not args.reset_command:
        raise ParityError("the request file has writes: they need --reset-command, which gives both servers a fresh database copy")
    started = time.monotonic()
    urls = dict(zip(ROLES, (args.oracle_url, args.ferrofin_url)))
    tokens = {role: login(url, ids, args.request_timeout) for role, url in urls.items()}
    # Names the corpus does not record are read from the oracle; both servers serve the same library.
    spec = load_discover(args.discover)
    found = discover(args.oracle_url, tokens["oracle"], {name: spec[name] for name in sorted(used_names(requests))}, ids, args.request_timeout)
    ids = {**ids, "found": found}
    resetter = ResetCommand(args.reset_command) if args.reset_command else None
    filed = load_filed(args.filed)

    def reset(timeout):
        resetter(timeout)
        left = None if args.deadline is None else args.deadline - time.time()
        if left is not None and left <= 0:
            raise ResetError("the cap ran out during the reset", timed_out=True)
        try:   # the fresh copy holds no session this run made
            return {role: login(url, ids, args.request_timeout if left is None else min(args.request_timeout, left))
                    for role, url in urls.items()}
        except ParityError as err:
            raise ResetError(f"cannot sign in after the reset: {err}") from err

    def interrupted(signum, _frame):   # a reset in flight runs in its own session: stop it too
        resetter.stop()
        raise SystemExit(128 + signum)

    handlers = {sig: signal.signal(sig, interrupted) for sig in (signal.SIGTERM, signal.SIGHUP, signal.SIGINT)} if resetter else {}
    try:
        outcome = run_requests(requests, ids, args.oracle_url, args.ferrofin_url, tokens, rules, entries,
                               args.request_timeout, args.deadline, reset=reset if resetter else None,
                               concurrency=args.concurrency, filed=filed, ties=Ties(args.ties, ids["user"]) if args.ties else None)
    finally:
        for sig, handler in handlers.items():
            signal.signal(sig, handler)
    results = outcome.results
    verdict, reason = verdict_of(results, outcome.cap_exceeded, outcome.failure)
    matched = {row["ledger_entry"] for r in results for row in r["differences"] if row["ledger"]}
    run = read_run(args.out)
    # the cap counts from the start of the whole run (run.json), boot included
    elapsed = time.time() - run["started"] if "started" in run else time.monotonic() - started
    outcome.timing["files"] = time_by_file(results)
    summary = {"verdict": verdict, "reason": reason, "cap_exceeded": outcome.cap_exceeded, "planned": len(every_id(requests)),
               "requests": results, "elapsed_s": elapsed, "run": run, "resets": sum(1 for r in results if "reset_s" in r),
               "timing": outcome.timing, "found": found,
               "request_timeout_s": args.request_timeout, "cap_s": run.get("cap_s"),
               "unused_rules": [{"paths": list(r.paths), "reason": r.reason} for r in rules if r not in outcome.used],
               "unused_ledger": [{"request": e.request, "path": e.path, "link": e.link()} for index, e in enumerate(entries)
                                 if index not in matched],
               "unused_filed": unused_filed(filed, results)}
    write_results(args.out, summary)
    new = {**new_differences(results, rules), "sides": run.get("sides", SIDES)}
    (Path(args.out) / "new-differences.json").write_text(json.dumps(new, indent=1, ensure_ascii=False))
    print(f"parity: {verdict}: {reason}; report: {Path(args.out) / 'report.html'}")
    return exit_code(verdict)


def command_send(args):
    """Edits the corpus of `--databases` over HTTP (requests/edits.jsonl), before its snapshot is taken."""
    ids = json.loads(Path(args.ids).read_text())
    headers = {**auth_header(login(args.url, ids, REQUEST_TIMEOUT_DEFAULT_S)), "Content-Type": "application/json"}
    for request in load_requests(args.requests, ids):
        reply = fetch(args.url, request.method, target(request, ids), headers, REQUEST_TIMEOUT_DEFAULT_S, body=body_of(request, ids))
        if reply.status != request.expect_status:
            raise ParityError(f"`{request.id}` answered {reply.status or reply.error}, not {request.expect_status}")
    return 0


def command_failure(args):
    run = read_run(args.out)
    summary = {"verdict": "run failed", "reason": args.reason, "cap_exceeded": args.cap_exceeded, "planned": 0,
               "requests": [], "resets": 0, "elapsed_s": time.time() - run["started"] if "started" in run else 0.0, "run": run, "request_timeout_s": None,
               "cap_s": run.get("cap_s"), "unused_rules": [], "unused_ledger": []}
    write_results(args.out, summary)
    (Path(args.out) / "new-differences.json").write_text(json.dumps(new_differences([], []), indent=1))
    print(f"parity: run failed: {args.reason}; report: {Path(args.out) / 'report.html'}")
    return 1


def build_parser():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = parser.add_subparsers(dest="command", required=True)

    def inputs(p):
        p.add_argument("--requests", action="append", default=None,
                       help="a request file or directory; repeat it to send several as one set (default: requests/tracer.jsonl)")
        p.add_argument("--normalise", default=str(HERE / "normalise.toml"))
        p.add_argument("--ledger", default=str(HERE / "ledger.toml"))
        p.add_argument("--source", default=None, help="the Rust file holding handlers::VERIFIED (tests)")
        p.add_argument("--discover", default=str(HERE / "discover.toml"), help="names read from the oracle for {found.*}")
        p.add_argument("--filed", default=str(HERE / "filed.toml"), help="the differences already filed as issues")

    run = sub.add_parser("run")
    inputs(run)
    run.add_argument("--oracle-url", required=True)
    run.add_argument("--ferrofin-url", required=True)
    run.add_argument("--ids", required=True)
    run.add_argument("--out", required=True)
    run.add_argument("--request-timeout", type=int, default=REQUEST_TIMEOUT_DEFAULT_S)
    run.add_argument("--deadline", type=float, default=None, help="epoch seconds at which the run must stop")
    run.add_argument("--concurrency", type=int, default=CONCURRENCY_DEFAULT, help="reads in flight per server, 1 to 8")
    run.add_argument("--reset-command", default=None,
                     help="resets both servers to a fresh database copy before each write (the runner passes gates/parity/reset.sh RUN_DIR)")
    run.add_argument("--ties", default=None, metavar="DATABASE",
                     help="compare rows that tie in every sort key as a group; the keys are read from this SQLite file (--databases)")
    check = sub.add_parser("check")
    inputs(check)
    check.add_argument("--ids", default=None, help="also resolve every request template against this ids.json")
    log = sub.add_parser("login")
    log.add_argument("--url", required=True)
    log.add_argument("--ids", required=True)
    log.add_argument("--timeout", type=int, default=REQUEST_TIMEOUT_DEFAULT_S)
    edit = sub.add_parser("send", help="send every request of a set to one server, in order; each must answer its expected status")
    edit.add_argument("--url", required=True)
    edit.add_argument("--ids", required=True)
    edit.add_argument("--requests", action="append", required=True)
    find = sub.add_parser("findings", help="print a run's new differences not filed yet as Markdown, for filing")
    find.add_argument("--out", required=True, help="the run directory")
    find.add_argument("--filed", default=str(HERE / "filed.toml"),
                      help="the differences filed as issues, as the file is now (not as the run saw it)")
    fail = sub.add_parser("failure")
    fail.add_argument("--out", required=True)
    fail.add_argument("--reason", required=True)
    fail.add_argument("--cap-exceeded", action="store_true")
    again = sub.add_parser("result", help="write DIR/result.json again from DIR/results.json")
    again.add_argument("--out", required=True, help="the run directory")
    return parser


def main(argv):
    args = build_parser().parse_args(argv)
    if hasattr(args, "requests"):
        args.requests = args.requests or [str(HERE / "requests" / "tracer.jsonl")]
    try:
        if args.command == "run":
            return command_run(args)
        if args.command == "check":
            requests, rules, entries = check_inputs(args, json.loads(Path(args.ids).read_text()) if args.ids else None)
            print(f"parity: {len(requests)} request(s), {len(rules)} rule(s), {len(entries)} ledger entr{'y' if len(entries) == 1 else 'ies'}: valid")
            return 0
        if args.command == "findings":
            print(findings(json.loads((Path(args.out) / "new-differences.json").read_text()), load_filed(args.filed)))
            return 0
        if args.command == "login":
            print(login(args.url, json.loads(Path(args.ids).read_text()), args.timeout))
            return 0
        if args.command == "send":
            return command_send(args)
        if args.command == "result":
            summary = json.loads((Path(args.out) / "results.json").read_text())
            print(gate_result().write(args.out, result_doc(summary, regenerated=True)))
            return 0
        return command_failure(args)
    except (ParityError, OSError, ValueError, KeyError, TypeError) as err:
        print(f"parity: {err!r}" if isinstance(err, (KeyError, TypeError)) else f"parity: {err}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
