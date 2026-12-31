"""Offline tests for gates/k8s-rolling-update invariants.py (python3 -m unittest discover -s gates/k8s-rolling-update/tests)."""
import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import invariants  # noqa: E402


PLAYLIST = """#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:10
#EXT-X-MEDIA-SEQUENCE:0
#EXTINF:10.0,
hls1/main/0.ts?runtimeTicks=0&actualSegmentLengthTicks=100000000
#EXTINF:10.0,
hls1/main/1.ts?runtimeTicks=100000000&actualSegmentLengthTicks=100000000
"""


class InvariantTests(unittest.TestCase):
    def test_parse_playlist_reads_sequence_discontinuity_and_uris(self):
        text = PLAYLIST.replace("#EXTINF:10.0,\nhls1/main/1.ts", "#EXT-X-DISCONTINUITY\n#EXTINF:10.0,\nhls1/main/1.ts")
        parsed = invariants.parse_playlist(text)
        self.assertEqual(parsed.media_sequence, 0)
        self.assertEqual(parsed.indices, [0, 1])
        self.assertEqual(parsed.discontinuity_before, [False, True])
        self.assertIn("hls1/main/0.ts", parsed.uris[0])

    def test_parse_playlist_rejects_non_numeric_uri(self):
        with self.assertRaises(ValueError):
            invariants.parse_playlist("#EXTM3U\nsegment.ts\n")

    def test_contiguous_progression_passes(self):
        self.assertEqual(invariants.validate_progression([0, 1, 2, 3, 4, 5]), [])
        self.assertEqual(invariants.validate_progression([17]), [])

    def test_duplicate_segment_fails(self):
        problems = invariants.validate_progression([0, 1, 1, 2])
        self.assertEqual(problems, ["duplicate segment 1"])

    def test_gap_segment_fails_and_names_missing(self):
        problems = invariants.validate_progression([0, 1, 3, 4])
        self.assertEqual(problems, ["gap after 1: missing 2 before 3"])
        problems = invariants.validate_progression([0, 4])
        self.assertEqual(problems, ["gap after 0: missing 1, 2, 3 before 4"])

    def test_backwards_segment_fails(self):
        problems = invariants.validate_progression([2, 1])
        self.assertEqual(problems, ["segment went backwards: 2 -> 1"])

    def test_playlist_growth_allows_tail_repeat_and_rejects_rewind(self):
        previous = invariants.parse_playlist(PLAYLIST)
        same = invariants.parse_playlist(PLAYLIST)
        self.assertEqual(invariants.validate_playlist_growth(previous, same), [])
        rewound = invariants.parse_playlist(PLAYLIST.replace("#EXT-X-MEDIA-SEQUENCE:0", "#EXT-X-MEDIA-SEQUENCE:0").replace("hls1/main/1.ts", "hls1/main/0.ts"))
        self.assertTrue(invariants.validate_playlist_growth(previous, rewound))

    def test_new_indices_returns_only_unseen_segments_in_order(self):
        parsed = invariants.parse_playlist(PLAYLIST)
        self.assertEqual([i for i, _ in invariants.new_indices(None, parsed)], [0, 1])
        self.assertEqual(invariants.new_indices(0, parsed)[0][0], 1)
        self.assertEqual(invariants.new_indices(1, parsed), [])

    def test_validate_log_reads_jsonl_and_reports_invariant(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "client.jsonl"
            path.write_text("\n".join(json.dumps({"index": i, "bytes": 100}) for i in [0, 1, 2]) + "\n")
            observed, problems = invariants.validate_log(str(path))
            self.assertEqual(observed, [0, 1, 2])
            self.assertEqual(problems, [])
            path.write_text("\n".join(json.dumps({"index": i}) for i in [0, 2]) + "\n")
            observed, problems = invariants.validate_log(str(path))
            self.assertEqual(observed, [0, 2])
            self.assertTrue(problems)
            self.assertEqual(invariants.summary(observed)["verdict"], "failed")

    def test_summary_empty_log_fails(self):
        result = invariants.summary([])
        self.assertEqual(result["verdict"], "failed")
        self.assertEqual(result["problems"], ["no segments were observed"])


if __name__ == "__main__":
    unittest.main()
