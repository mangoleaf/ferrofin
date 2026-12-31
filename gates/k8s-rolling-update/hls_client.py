#!/usr/bin/env python3
"""Poll a Ferrofin HLS playback through a rollout and fetch every new segment.

Uses the same PlaybackInfo -> master -> variant -> segment flow as
gates/bench/ttfs.py. Writes one JSON line per fetched segment to --out
(shared with invariants.py) and, on SIGTERM/--max-seconds, writes --summary
with the contiguous-progression verdict.

    hls_client.py BASE_URL TOKEN ITEM_ID OUT_JSONL SUMMARY_JSON [--max-seconds S]

TOKEN is the access token; the process is given it on the command line by the
gate's own local run, or via FERROFIN_TOKEN (preferred, so it is not in ps).
"""

from __future__ import annotations

import http.client
import json
import os
import signal
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

import invariants

DEVICE = "rolling-gate"
PROFILE = {
    "Name": "rolling-gate",
    "MaxStreamingBitrate": 2_000_000,
    "MaxStaticBitrate": 100_000_000,
    "DirectPlayProfiles": [{"Container": "webm", "Type": "Video", "VideoCodec": "vp9", "AudioCodec": "opus"}],
    "TranscodingProfiles": [
        {
            "Container": "ts",
            "Type": "Video",
            "AudioCodec": "aac",
            "VideoCodec": "h264",
            "Context": "Streaming",
            "Protocol": "hls",
            "MaxAudioChannels": "2",
            "MinSegments": 1,
            "BreakOnNonKeyFrames": True,
        }
    ],
    "CodecProfiles": [],
    "ResponseProfiles": [],
    "SubtitleProfiles": [],
}

STOP = False


def _stop(_signum, _frame):
    global STOP
    STOP = True


def main(argv):
    if len(argv) < 6:
        print(__doc__, file=sys.stderr)
        return 2
    base = argv[1].rstrip("/")
    token = os.environ.get("FERROFIN_TOKEN", argv[2])
    item = argv[3]
    out_path = argv[4]
    summary_path = argv[5]
    max_seconds = float(argv[6]) if len(argv) > 6 else float(os.environ.get("ROLLING_CLIENT_SECONDS", "240"))
    signal.signal(signal.SIGTERM, _stop)
    signal.signal(signal.SIGINT, _stop)
    headers = {
        "Authorization": f'MediaBrowser Client="rolling-gate", Device="rolling-gate", DeviceId="{DEVICE}", Version="1", Token="{token}"'
    }

    def request(method, path, body=None, timeout_s=120.0):
        data = json.dumps(body).encode() if body is not None else None
        req_headers = dict(headers)
        if data is not None:
            req_headers["Content-Type"] = "application/json"
        url = path if path.startswith("http") else base + path
        request_obj = urllib.request.Request(url, data=data, method=method, headers=req_headers)
        return urllib.request.urlopen(request_obj, timeout=timeout_s)

    ps = f"rolling{int(time.time() * 1000)}"
    session = ps
    observed: list[int] = []
    problems: list[str] = []
    started = time.monotonic()
    try:
        with request("POST", f"/Items/{item}/PlaybackInfo?IsPlayback=true&AutoOpenLiveStream=true&MaxStreamingBitrate=2000000", {"DeviceProfile": PROFILE, "PlaySessionId": ps}) as response:
            info = json.load(response)
        transcode_url = info["MediaSources"][0].get("TranscodingUrl")
        if not transcode_url:
            raise ValueError("server did not offer the requested transcode")
        session = info.get("PlaySessionId", ps)
        with request("GET", urllib.parse.urljoin(base, transcode_url)) as response:
            master = response.read().decode()
        variant_uri = next(line.strip() for line in master.splitlines() if line.strip() and not line.startswith("#"))
        variant_url = urllib.parse.urljoin(urllib.parse.urljoin(base, transcode_url), variant_uri)
        previous_last = None
        previous_playlist = None
        with open(out_path, "w", encoding="utf-8") as log:
            while not STOP and time.monotonic() - started < max_seconds:
                try:
                    with request("GET", variant_url, timeout_s=30.0) as response:
                        playlist = invariants.parse_playlist(response.read().decode())
                except urllib.error.HTTPError as error:
                    if error.code in (404, 425, 503):
                        time.sleep(0.25)
                        continue
                    raise
                except (OSError, http.client.HTTPException, ValueError) as error:
                    problems.append(f"playlist read failed: {type(error).__name__}: {error}")
                    time.sleep(0.25)
                    continue
                problems.extend(invariants.validate_playlist_growth(previous_playlist, playlist))
                previous_playlist = playlist
                for index, uri in invariants.new_indices(previous_last, playlist):
                    try:
                        seg_url = urllib.parse.urljoin(variant_url, uri)
                        with request("GET", seg_url, timeout_s=60.0) as response:
                            body = response.read()
                        if not body:
                            problems.append(f"segment {index} body was empty")
                        elapsed = time.monotonic() - started
                        record = {"index": index, "bytes": len(body), "t": round(elapsed, 3)}
                        log.write(json.dumps(record) + "\n")
                        log.flush()
                        observed.append(index)
                        previous_last = index if previous_last is None else max(previous_last, index)
                    except (OSError, http.client.HTTPException, urllib.error.URLError) as error:
                        problems.append(f"segment {index} fetch failed: {type(error).__name__}: {error}")
                time.sleep(0.25)
    except (OSError, http.client.HTTPException, KeyError, IndexError, StopIteration, ValueError, urllib.error.URLError) as error:
        problems.append(f"setup failed: {type(error).__name__}: {error}")
    finally:
        try:
            request("DELETE", f"/Videos/ActiveEncodings?deviceId={DEVICE}&playSessionId={urllib.parse.quote(session)}", timeout_s=30.0).close()
        except (OSError, http.client.HTTPException, urllib.error.URLError):
            pass
    result = invariants.summary(observed)
    result["problems"] = problems + result["problems"]
    result["verdict"] = "passed" if observed and not result["problems"] else "failed"
    with open(summary_path + ".tmp", "w", encoding="utf-8") as handle:
        json.dump(result, handle, indent=2)
        handle.write("\n")
    os.replace(summary_path + ".tmp", summary_path)
    return 0 if result["verdict"] == "passed" else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
