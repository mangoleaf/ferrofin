"""Offline tests for gates/rwx-perf/hls_probe.py URL handling."""
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import hls_probe  # noqa: E402


class HlsProbeTests(unittest.TestCase):
    def test_absolute_transcoding_url_is_rewritten_to_the_intended_pod(self):
        resolved = hls_probe.absolute_on(
            "http://pod-b:8096",
            "http://pod-a:8096/Videos/x/master.m3u8?api_key=secret",
        )
        self.assertEqual(
            resolved,
            "http://pod-b:8096/Videos/x/master.m3u8?api_key=secret",
        )
        # Relative URLs keep resolving on the chosen base.
        self.assertEqual(
            hls_probe.absolute_on("http://pod-c:8096", "/Videos/x/master.m3u8"),
            "http://pod-c:8096/Videos/x/master.m3u8",
        )

    def test_far_seek_rewrites_index_and_runtime_ticks(self):
        rewritten = hls_probe.far_seek_uri(
            "hls1/main/0.ts?runtimeTicks=0&actualSegmentLengthTicks=100000000",
            9,
        )
        self.assertIn("/9.ts", rewritten)
        self.assertIn("runtimeTicks=900000000", rewritten)


if __name__ == "__main__":
    unittest.main()
