#!/usr/bin/env python3
"""HLS segment invariants across a rolling update (HA-12, DT-06/13).

The rolling-update gate asserts that a client that keeps polling the variant
playlist and fetching every new segment sees strictly contiguous segment numbers:
no duplicate (two publishers writing one number) and no gap (a lost segment),
whatever pod the requests land on and however the owner is replaced.

Pure helpers, stdlib only, imported by hls_client.py and the offline tests.
"""

from __future__ import annotations

import json
import re
from dataclasses import dataclass

SEGMENT_INDEX = re.compile(r"/(\d+)\.[A-Za-z0-9]+(?:\?|$)")


@dataclass(frozen=True)
class Playlist:
    """The parts of a variant playlist a client cares about."""

    media_sequence: int
    indices: list[int]
    discontinuity_before: list[bool]
    uris: list[str]


def parse_playlist(text: str) -> Playlist:
    """Parse a Ferrofin/Jellyfin variant playlist (`#EXT-X-MEDIA-SEQUENCE` + URIs)."""
    sequence = 0
    indices: list[int] = []
    discontinuity: list[bool] = []
    uris: list[str] = []
    pending_disc = False
    for raw in text.splitlines():
        line = raw.strip()
        if not line:
            continue
        if line.startswith("#EXT-X-MEDIA-SEQUENCE:"):
            try:
                sequence = int(line.split(":", 1)[1].strip())
            except ValueError as error:
                raise ValueError(f"bad EXT-X-MEDIA-SEQUENCE line: {line}") from error
        elif line.startswith("#EXT-X-DISCONTINUITY"):
            pending_disc = True
        elif line.startswith("#"):
            continue
        else:
            match = SEGMENT_INDEX.search(line)
            if not match:
                raise ValueError(f"segment URI has no numeric index: {line}")
            indices.append(int(match.group(1)))
            discontinuity.append(pending_disc)
            uris.append(line)
            pending_disc = False
    return Playlist(sequence, indices, discontinuity, uris)


def validate_progression(observed: list[int]) -> list[str]:
    """Return every violation of strict contiguous progression (empty = good)."""
    problems: list[str] = []
    if not observed:
        return ["no segments were observed"]
    for previous, current in zip(observed, observed[1:]):
        if current == previous:
            problems.append(f"duplicate segment {current}")
        elif current < previous:
            problems.append(f"segment went backwards: {previous} -> {current}")
        elif current > previous + 1:
            missing = ", ".join(str(index) for index in range(previous + 1, current))
            problems.append(f"gap after {previous}: missing {missing} before {current}")
    return problems


def validate_playlist_growth(previous: Playlist | None, current: Playlist) -> list[str]:
    """A playlist reload may keep the tail, but must never drop a served index or go back."""
    if previous is None or not previous.indices:
        return []
    problems = []
    if current.media_sequence < previous.media_sequence:
        problems.append(
            f"media sequence went backwards: {previous.media_sequence} -> {current.media_sequence}"
        )
    if previous.indices[-1] > 0 and current.indices and current.indices[-1] < previous.indices[-1]:
        problems.append(
            f"playlist tail went backwards: {previous.indices[-1]} -> {current.indices[-1]}"
        )
    return problems


def new_indices(previous_last: int | None, playlist: Playlist) -> list[tuple[int, str]]:
    """The `(index, uri)` pairs newly listed since `previous_last` (by number, in order)."""
    return [
        (index, uri)
        for index, uri in zip(playlist.indices, playlist.uris)
        if previous_last is None or index > previous_last
    ]


def validate_log(path: str) -> tuple[list[int], list[str]]:
    """Read a client JSONL log and validate its fetched segment sequence."""
    observed: list[int] = []
    with open(path, encoding="utf-8") as handle:
        for lineno, line in enumerate(handle, 1):
            line = line.strip()
            if not line:
                continue
            try:
                record = json.loads(line)
            except json.JSONDecodeError as error:
                return observed, [f"line {lineno}: invalid JSON ({error})"]
            if "index" in record:
                observed.append(int(record["index"]))
    return observed, validate_progression(observed)


def summary(observed: list[int]) -> dict:
    problems = validate_progression(observed)
    return {
        "segments_observed": len(observed),
        "first_segment": observed[0] if observed else None,
        "last_segment": observed[-1] if observed else None,
        "problems": problems,
        "verdict": "passed" if observed and not problems else "failed",
    }


def main(argv=None) -> int:
    import sys

    args = list(sys.argv[1:] if argv is None else argv)
    if len(args) != 1:
        print("usage: invariants.py CLIENT_LOG_JSONL", file=sys.stderr)
        return 2
    try:
        observed, problems = validate_log(args[0])
    except OSError as error:
        print(f"invariants: {error}", file=sys.stderr)
        return 2
    print(json.dumps(summary(observed), indent=2))
    return 0 if observed and not problems else 1


if __name__ == "__main__":
    raise SystemExit(main())
