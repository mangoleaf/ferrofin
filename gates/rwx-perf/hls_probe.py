#!/usr/bin/env python3
"""Measure transcode TTFF and seek latency against running Ferrofin server(s).

Stdlib only (same request shape as gates/bench/ttfs.py). Used by
gates/rwx-perf/run.sh after it boots three Ferrofin servers on one PostgreSQL
with the cache on the RWX share.

    hls_probe.py URLS_CSV IDS_JSON OUT_JSON [REPS=20]

IDS_JSON: {"token": "...", "user": "<id>", "stream": "<1080p item id>",
"stream_4k": "<4K HEVC item id, optional>", "media_source": "<optional id>"}.
URLS_CSV is one or more base URLs (the three pods); requests rotate across them.
"""

from __future__ import annotations

import http.client
import json
import os
import re
import statistics
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

DEVICE = "rwx-perf"
PROFILE = {
    "Name": "rwx-perf",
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


def p95(values):
    numbers = sorted(float(v) for v in values if v is not None)
    if not numbers:
        return None
    import math

    rank = math.ceil(0.95 * len(numbers))
    return numbers[max(0, min(len(numbers) - 1, rank - 1))]


def segment_lines(playlist):
    return [line.strip() for line in playlist.splitlines() if line.strip() and not line.startswith("#")]


def absolute_on(base, url):
    """Resolve `url` on `base`'s origin even when the server returned an absolute URL.

    A server may answer TranscodingUrl as an absolute URL naming its own pod;
    urljoin(base, absolute) would ignore `base`, collapsing host rotation to
    that one origin. Rewriting scheme/netloc keeps the probe on the intended pod.
    """
    parts = urllib.parse.urlsplit(url)
    if parts.scheme and parts.netloc:
        origin = urllib.parse.urlsplit(base)
        return urllib.parse.urlunsplit((origin.scheme, origin.netloc, parts.path, parts.query, parts.fragment))
    return urllib.parse.urljoin(base.rstrip("/") + "/", url)


def far_seek_uri(line, far_index):
    """Rewrite a playlist segment URI to request a far-ahead segment."""
    parts = urllib.parse.urlsplit(line)
    path = re.sub(r"/(\d+)(\.[A-Za-z0-9]+)$", rf"/{far_index}\2", parts.path)
    query = urllib.parse.parse_qsl(parts.query, keep_blank_values=True)
    updated = []
    for key, value in query:
        if key.lower() == "runtimeticks":
            try:
                per = 0
                for k, v in query:
                    if k.lower() == "actualsegmentlengthticks":
                        per = int(v)
                if per <= 0:
                    per = 100_000_000  # ten seconds at 10 MHz ticks
                value = str(far_index * per)
            except ValueError:
                pass
        updated.append((key, value))
    return urllib.parse.urlunsplit((parts.scheme, parts.netloc, path, urllib.parse.urlencode(updated), parts.fragment))


class Probe:
    def __init__(self, urls, ids, timeout_s=120.0):
        self.urls = urls
        self.ids = ids
        self.timeout_s = timeout_s
        self.rr = 0

    def next_url(self):
        url = self.urls[self.rr % len(self.urls)].rstrip("/")
        self.rr += 1
        return url

    def request(self, method, path, body=None, extra=None, timeout_s=None):
        token = self.ids["token"]
        headers = {
            "Authorization": f'MediaBrowser Client="rwx-perf", Device="rwx-perf", DeviceId="{DEVICE}", Version="1", Token="{token}"'
        }
        headers.update(extra or {})
        data = json.dumps(body).encode() if body is not None else None
        if data is not None:
            headers["Content-Type"] = "application/json"
        url = path if path.startswith("http") else self.next_url() + path
        req = urllib.request.Request(url, data=data, method=method, headers=headers)
        return urllib.request.urlopen(req, timeout=timeout_s or self.timeout_s)

    def start_transcode(self, item, ps):
        body = {"DeviceProfile": PROFILE, "PlaySessionId": ps}
        source = self.ids.get("media_source")
        query = {
            "UserId": self.ids["user"],
            "StartTimeTicks": 0,
            "IsPlayback": "true",
            "AutoOpenLiveStream": "true",
            "MaxStreamingBitrate": 2_000_000,
            "SubtitleStreamIndex": -1,
        }
        if source:
            query["MediaSourceId"] = source
        path = f"/Items/{item}/PlaybackInfo?" + urllib.parse.urlencode(query)
        with self.request("POST", path, body) as response:
            info = json.load(response)
        media = info["MediaSources"][0]
        url = media.get("TranscodingUrl")
        if not url:
            raise ValueError("server did not offer the requested transcode")
        return url, info.get("PlaySessionId", ps)

    def cleanup(self, session):
        try:
            self.request(
                "DELETE",
                f"/Videos/ActiveEncodings?deviceId={DEVICE}&playSessionId={urllib.parse.quote(session)}",
                timeout_s=float(os.environ.get("CLEANUP_TIMEOUT_S", "30")),
            ).close()
        except (OSError, http.client.HTTPException, urllib.error.URLError):
            pass

    def measure_ttff(self, item, reps):
        values = []
        errors = []
        for i in range(reps):
            ps = f"rwx{i}{int(time.time() * 1000)}"
            session = ps
            try:
                turl, session = self.start_transcode(item, ps)
                # The budget starts at the first playlist request (design 10.2).
                t0 = time.perf_counter()
                base_for_turl = self.next_url()
                turl_on = absolute_on(base_for_turl, turl)
                with self.request("GET", turl_on) as response:
                    master = response.read().decode()
                variant = segment_lines(master)[0]
                vurl = urllib.parse.urljoin(turl_on, variant)
                with self.request("GET", vurl) as response:
                    playlist = response.read().decode()
                seg = segment_lines(playlist)[0]
                surl = urllib.parse.urljoin(vurl, seg)
                with self.request("GET", surl) as response:
                    body = response.read()
                elapsed_ms = (time.perf_counter() - t0) * 1000.0
                if not body:
                    raise ValueError("empty first segment")
                values.append(elapsed_ms)
            except (OSError, http.client.HTTPException, StopIteration, KeyError, IndexError, ValueError, urllib.error.URLError) as error:
                errors.append(f"{type(error).__name__}: {error}")
            finally:
                self.cleanup(session)
        return {"p95_ms": p95(values), "median_ms": statistics.median(values) if values else None, "n": len(values), "errors": errors}

    def measure_seek(self, item, reps, far_index=9):
        values = []
        errors = []
        for i in range(reps):
            ps = f"rwxs{i}{int(time.time() * 1000)}"
            session = ps
            try:
                turl, session = self.start_transcode(item, ps)
                base_for_turl = self.next_url()
                turl_on = absolute_on(base_for_turl, turl)
                with self.request("GET", turl_on) as response:
                    master = response.read().decode()
                variant = segment_lines(master)[0]
                vurl = urllib.parse.urljoin(turl_on, variant)
                with self.request("GET", vurl) as response:
                    playlist = response.read().decode()
                first = segment_lines(playlist)[0]
                far = far_seek_uri(first, far_index)
                t0 = time.perf_counter()
                with self.request("GET", urllib.parse.urljoin(vurl, far)) as response:
                    body = response.read()
                elapsed_ms = (time.perf_counter() - t0) * 1000.0
                if not body:
                    raise ValueError("empty seek segment")
                values.append(elapsed_ms)
            except (OSError, http.client.HTTPException, StopIteration, KeyError, IndexError, ValueError, urllib.error.URLError) as error:
                errors.append(f"{type(error).__name__}: {error}")
            finally:
                self.cleanup(session)
        return {"p95_ms": p95(values), "median_ms": statistics.median(values) if values else None, "n": len(values), "errors": errors}


def main(argv):
    if len(argv) < 4:
        print(__doc__, file=sys.stderr)
        return 2
    urls = [url for url in argv[1].split(",") if url]
    with open(argv[2], encoding="utf-8") as handle:
        ids = json.load(handle)
    out = argv[3]
    reps = int(argv[4]) if len(argv) > 4 else 20
    timeout_s = float(os.environ.get("STREAM_HTTP_TIMEOUT_S", "120"))
    probe = Probe(urls, ids, timeout_s)
    result = {"reps": reps, "urls": len(urls), "hls": {}}
    ttff = probe.measure_ttff(ids["stream"], reps)
    result["hls"]["ttff_1080p_p95_ms"] = ttff["p95_ms"]
    result["hls"]["ttff_1080p_median_ms"] = ttff["median_ms"]
    result["hls"]["ttff_1080p_n"] = ttff["n"]
    result["hls"]["ttff_1080p_errors"] = ttff["errors"]
    if ids.get("stream_4k"):
        ttff_4k = probe.measure_ttff(ids["stream_4k"], reps)
        result["hls"]["ttff_4k_hevc_p95_ms"] = ttff_4k["p95_ms"]
        result["hls"]["ttff_4k_hevc_median_ms"] = ttff_4k["median_ms"]
        result["hls"]["ttff_4k_hevc_n"] = ttff_4k["n"]
        result["hls"]["ttff_4k_hevc_errors"] = ttff_4k["errors"]
    seek = probe.measure_seek(ids["stream"], reps)
    result["hls"]["seek_p95_ms"] = seek["p95_ms"]
    result["hls"]["seek_median_ms"] = seek["median_ms"]
    result["hls"]["seek_n"] = seek["n"]
    result["hls"]["seek_errors"] = seek["errors"]
    with open(out + ".tmp", "w", encoding="utf-8") as handle:
        json.dump(result, handle, indent=2)
    os.replace(out + ".tmp", out)
    print(f"rwx-perf hls probe: ttff1080={ttff['p95_ms']} seek={seek['p95_ms']} -> {out}")
    ok = ttff["n"] > 0 and seek["n"] > 0
    if ids.get("stream_4k"):
        ok = ok and result["hls"]["ttff_4k_hevc_n"] > 0
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
