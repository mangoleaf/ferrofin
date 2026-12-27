# Benchmarks — three-run results

Measured on **2026-12-27** from commit **`1ba06b35c`** (the `v1.6.3` tag, `release/v1.6.3`), against **Jellyfin 12.4.0** (pinned by digest in
`gates/bench/testdata/jellyfin-image.txt`), using three complete repetitions: the benchmark of one full gates
session and two benchmark sessions, all of one image. The root [README](../README.md#results) summarises them,
and the release's page, [`docs/results/v1.6.3/README.md`](results/v1.6.3/README.md), graphs every comparable cell
and lists the withheld ones; this detailed report keeps flagged raw measurements as
**diagnostics, not performance claims**. The [methodology](../gates/bench/README.md) defines the measurements
and checks.

Every run passed the start-of-run idle check (96.9 %, 96.3 % and 92.9 %). During measurement the server cores
saw 10–13 % p95 interference; the ranges below include it.

Everything between the two rules is the unedited output of `gates/bench/report.py` for the three runs.

---

## Ferrofin vs Jellyfin — 3 run(s), commit 1ba06b35c, 2026-12-27
Host AMD Ryzen 9 9950X3D 16-Core Processor · server on cpus 8-15 · 8g limit · test data 3001 movies, 250 series, 7490 episodes, 50 hdr · windows 120 s · unloaded 1 screens/s · loaded 5 screens/s · stress 25 screens/s
Cells are the median across runs; where the runs disagreed, the range they spanned follows in brackets. `⚠[n]` means the server did different work than Jellyfin 12.4.0 (status / record count / missing fields), so the number is not comparable: it is kept for the work list, not for publication, and note `n` says why. `X.Y× faster` compares the cell with Jellyfin 12.4.0 on the same row. It is shown on flagged cells too — the note says the two servers did not do identical work, so read it as an indication rather than a like-for-like result.

### Latency — unloaded (1 screens/s)

| screen | Jellyfin 12.4.0 p50 / p95 / p99 ms (err) | Ferrofin p50 / p95 / p99 ms (err) |
|---|---|---|
| home | 47 (46–48) / 54 (51–54) / 56 (52–58) (0.00%) | 9 (8–9) / 17 (14–18) / 20 (19–21) (0.00%) — 5.2× faster |
| movies | 40 (39–40) / 47 (45–48) / 52 (52–57) (0.00%) | 10 (10–11) / 11 (11–12) / 13 (11–13) (0.00%) — 4.0× faster |
| detail | 36 (35–36) / 38 / 40 (39–43) (0.00%) | 5 (5–6) / 9 (8–13) / 14 (9–16) (0.00%) — 7.2× faster |
| series | 25 (24–25) / 95 (28–159) / 161 (29–289) (0.00%) | 5 (5–7) / 6 (6–7) / 6 (6–7) (0.00%) — 5.0× faster |
| search | 70 (70–71) / 98 (95–103) / 100 (97–104) (0.00%) | 30 (29–31) / 36 (31–40) / 38 (31–46) (0.00%) — 2.3× faster |
| playback | 31 (31–33) / 34 (34–35) / 35 (35–36) (0.00%) | 4 / 4 / 4 (4–5) (0.00%) — 7.8× faster |

| endpoint | Jellyfin 12.4.0 p50 / p95 / p99 ms (err) | Ferrofin p50 / p95 / p99 ms (err) |
|---|---|---|
| home:image | 4.82 (4.79–4.88) / 7.08 (6.75–7.65) / 8.03 (8.03–8.60) (0.00%) | 0.39 (0.37–0.40) / 0.54 (0.52–0.59) / 0.80 (0.78–0.84) (0.00%) — 12.4× faster |
| home:latest-movies | 11.6 (11.5–11.9) / 15.2 (14.8–15.9) / 19.4 (17.3–20.4) (0.00%) | 1.57 (1.50–1.60) / 2.14 (2.10–3.60) / 8.94 (4.19–11.8) (0.00%) — 7.4× faster |
| home:latest-music | 7.45 (7.12–7.46) / 10.1 (9.96–10.8) / 11.5 (10.7–11.6) (0.00%) | 0.97 (0.91–0.97) / 1.46 (1.42–1.57) / 1.79 (1.54–1.91) (0.00%) — 7.7× faster |
| home:latest-shows | 22.3 (22.3–23.1) / 26.2 (25.6–27.3) / 28.2 (28.1–29.0) (0.00%) | 2.30 (2.19–2.37) / 3.01 (2.83–3.30) / 3.12 (3.08–4.22) (0.00%) — 9.7× faster |
| home:nextup | 26.4 (25.5–26.6) / 30.4 (28.9–30.5) / 34.0 (32.0–35.5) (0.00%) | 6.04 (5.95–6.06) / 6.56 (6.52–7.35) / 8.10 (8.06–11.3) (0.00%) — 4.4× faster |
| home:resume-audio | 19.7 (19.0–19.9) / 22.8 (22.3–23.4) / 26.6 (25.7–27.4) (0.00%) | 1.32 (1.29–1.32) / 1.58 (1.50–1.67) / 1.83 (1.75–9.42) (0.00%) — 14.9× faster |
| home:resume-book | 19.5 (19.0–19.5) / 23.1 (22.9–23.2) / 27.8 (25.2–28.1) (0.00%) | 0.77 (0.75–0.78) / 0.99 (0.94–1.05) / 1.36 (1.29–1.40) (0.00%) — 25.3× faster |
| home:resume-video | 21.5 (20.9–21.6) / 25.0 (24.6–25.7) / 29.5 (27.1–30.0) (0.00%) | 2.22 (2.17–2.23) / 2.60 (2.56–2.79) / 9.94 (2.74–10.3) (0.00%) — 9.7× faster |
| home:views | 21.0 (20.2–21.2) / 24.8 (24.2–27.7) / 28.4 (26.7–34.3) (0.00%) | 1.57 (1.56–1.65) / 3.47 (2.04–3.69) / 11.6 (6.99–12.1) (0.00%) — 13.4× faster |
| movies:image | 5.66 (5.63–5.88) / 7.80 (7.45–8.11) / 8.67 (8.29–14.4) (0.00%) | 0.46 (0.41–0.50) / 0.69 (0.63–1.89) / 0.85 (0.74–2.13) (0.00%) — 12.3× faster |
| movies:items | 26.1 (25.9–27.0) / 30.5 (29.4–31.1) / 37.2 (36.9–41.5) (0.00%) | 7.57 (7.53–7.66) / 8.37 (8.16–8.65) / 8.60 (8.19–9.45) (0.00%) — 3.4× faster |
| detail:image | 4.91 (4.87–4.92) / 8.06 (6.67–8.15) / 8.87 (7.46–8.97) (0.00%) | 0.37 (0.37–0.53) / 0.51 (0.51–2.09) / 3.11 (1.11–11.6) (0.00%) — 13.3× faster |
| detail:item | 11.9 (11.7–12.0) / 14.4 (14.2–14.7) / 14.7 (14.5–15.1) (0.00%) | 1.44 (1.43–1.45) / 1.70 (1.66–2.32) / 2.19 (1.68–2.68) (0.00%) — 8.3× faster |
| detail:local-trailers | 7.98 (7.97–8.30) / 9.78 (9.12–10.6) / 10.5 (9.93–11.1) (0.00%) | 0.87 (0.86–0.89) / 1.05 (1.01–1.12) / 1.13 (1.02–1.22) (0.00%) — 9.2× faster |
| detail:similar | 22.4 (22.3–23.2) / 25.0 (25.0–25.2) / 25.3 (25.1–26.8) (0.00%) | 3.24 (3.10–3.25) / 3.65 (3.59–3.68) / 3.72 (3.69–4.07) (0.00%) — 6.9× faster |
| detail:special-features | 8.00 (7.95–8.26) / 9.77 (9.09–10.6) / 10.5 (9.93–11.0) (0.00%) | 0.89 (0.88–0.89) / 1.02 (1.00–1.12) / 1.09 (1.04–1.18) (0.00%) — 9.0× faster |
| series:episodes | 5.92 (5.80–6.30) / 7.54 (7.19–7.73) / 7.72 (7.63–8.64) (0.00%) | 1.02 (1.00–1.04) / 1.17 (1.15–1.18) / 1.19 (1.15–1.23) (0.00%) — 5.8× faster |
| series:image | 3.51 (3.49–3.55) / 3.86 (3.77–3.91) / 4.07 (3.87–4.28) (0.00%) | 0.34 (0.33–1.71) / 0.39 (0.37–2.03) / 0.39 (0.37–2.04) (0.00%) — 10.3× faster |
| series:item | 11.0 (10.7–11.1) / 13.5 (13.1–13.7) / 13.6 (13.2–13.7) (0.00%) | 1.57 (1.52–1.62) / 1.85 (1.84–1.91) / 1.88 (1.86–1.95) (0.00%) — 7.0× faster |
| series:seasons | 8.14 (7.91–8.20) / 10.2 (9.35–146) / 10.9 (10.1–277) (0.00%) | 1.32 (1.29–1.32) / 1.48 (1.46–1.55) / 1.53 (1.49–1.62) (0.00%) — 6.2× faster |
| series:similar | 14.2 (14.1–14.5) / 84.0 (16.2–84.2) / 149 (16.4–150) (0.00%) | 2.97 (2.97–3.05) / 3.23 (3.15–3.45) / 3.24 (3.19–3.45) (0.00%) — 4.8× faster |
| search:artists | 11.1 (11.0–11.4) / 21.4 (21.2–25.3) / 30.1 (29.9–37.2) (0.00%) | 1.01 (1.01–1.09) / 1.43 (1.17–2.79) / 1.59 (1.23–4.29) (0.00%) — 11.0× faster |
| search:image | 5.59 (5.34–5.60) / 8.97 (8.63–9.53) / 10.8 (10.2–14.7) (0.00%) | 0.46 (0.42–0.60) / 0.93 (0.70–2.13) / 2.03 (1.02–2.24) (0.00%) — 12.2× faster |
| search:items | 54.5 (54.0–55.2) / 82.1 (75.6–82.8) / 85.3 (81.0–87.6) (0.00%) | 25.1 (24.9–25.2) / 29.0 (26.9–32.4) / 29.1 (27.3–38.8) (0.00%) — 2.2× faster |
| search:persons | 17.6 (17.4–17.8) / 19.1 (18.9–23.5) / 19.2 (19.0–26.2) (0.00%) | 1.88 (1.82–1.94) / 2.23 (2.10–3.09) / 2.29 (2.20–3.99) (0.00%) — 9.4× faster |
| search:programs | 15.2 (15.0–15.4) / 17.4 (16.5–20.5) / 18.1 (16.6–24.0) (0.00%) | 0.99 (0.92–1.02) / 1.24 (1.16–2.15) / 1.26 (1.26–3.09) (0.00%) — 15.4× faster |
| search:videos | 33.6 (33.3–34.0) / 36.5 (35.6–39.6) / 36.8 (36.0–42.9) (0.00%) | 9.54 (9.53–9.79) / 10.4 (9.94–13.9) / 10.4 (9.95–17.5) (0.00%) — 3.5× faster |
| playback:intros | 4.96 (4.93–5.12) / 5.99 (5.40–6.79) / 6.90 (5.47–7.01) (0.00%) | 0.37 (0.36–0.40) / 0.49 (0.45–0.62) / 0.50 (0.46–0.68) (0.00%) — 13.4× faster |
| playback:playbackinfo | 8.95 (8.89–9.34) / 11.9 (11.6–12.2) / 13.5 (11.8–14.1) (0.00%) | 1.44 (1.43–1.50) / 1.71 (1.54–1.75) / 1.78 (1.54–1.88) (0.00%) — 6.2× faster |
| playback:playing | 9.35 (9.32–9.74) / 11.6 (11.3–11.6) / 11.7 (11.6–12.3) (0.00%) | 0.70 (0.70–0.72) / 0.83 (0.80–0.94) / 0.86 (0.82–0.97) (0.00%) — 13.4× faster |
| playback:segments | 4.99 (4.98–5.14) / 6.20 (5.36–7.23) / 7.06 (5.41–7.28) (0.00%) | 0.42 (0.42–0.46) / 0.51 (0.50–0.55) / 0.52 (0.52–0.55) (0.00%) — 11.9× faster |
| playback:stopped | 6.94 (6.91–7.08) / 7.69 (7.41–7.95) / 8.07 (7.44–8.45) (0.00%) | 0.47 (0.45–0.47) / 0.56 (0.53–0.61) / 0.57 (0.54–0.62) (0.00%) — 14.8× faster |
| image | 4.93 (4.91–4.98) / 7.74 (7.12–7.92) / 9.01 (8.90–11.6) (0.00%) | 0.39 (0.38–0.43) / 0.65 (0.60–1.91) / 1.90 (0.91–2.25) (0.00%) — 12.6× faster |

### Image response bytes — unloaded (diagnostic)

| Run | Server | Bytes |
|---|---|---|
| 1 | Jellyfin 12.4.0 | 8218263 |
| 1 | Ferrofin | 7569837 |
| 2 | Jellyfin 12.4.0 | 8218263 |
| 2 | Ferrofin | 7641757 |
| 3 | Jellyfin 12.4.0 | 8140406 |
| 3 | Ferrofin | 7641757 |

### Latency — loaded (5 screens/s)

| screen | Jellyfin 12.4.0 p50 / p95 / p99 ms (err) | Ferrofin p50 / p95 / p99 ms (err) |
|---|---|---|
| home | 45 / 50 (49–51) / 54 (53–55) (0.00%) | 8 (8–9) / 10 (9–11) / 13 (0.00%) — 5.6× faster |
| movies | 36 (36–37) / 40 (40–42) / 42 (41–43) (0.00%) | 10 / 11 (10–12) / 11 (11–14) (0.00%) — 3.6× faster |
| detail | 33 (33–34) / 36 / 39 (38–41) (0.00%) | 5 (5–6) / 6 (6–7) / 7 (6–12) (0.00%) — 6.6× faster |
| series | 25 / 28 (27–28) / 28 (27–29) (0.00%) | 5 (5–6) / 6 (6–7) / 7 (7–8) (0.00%) — 5.0× faster |
| search | 58 (57–58) / 69 (64–75) / 80 (78–82) (0.00%) | 29 (29–30) / 37 (35–38) / 43 (42–43) (0.00%) — 2.0× faster |
| playback | 30 / 34 (33–39) / 46 (45–47) (0.00%) | 3 / 4 / 6 (6–7) (0.00%) — 10.0× faster |

| endpoint | Jellyfin 12.4.0 p50 / p95 / p99 ms (err) | Ferrofin p50 / p95 / p99 ms (err) |
|---|---|---|
| home:image | 4.75 (4.74–4.80) / 6.60 (6.47–6.61) / 7.23 (7.22–7.46) (0.00%) | 0.38 (0.37–0.39) / 0.54 (0.50–0.55) / 0.66 (0.62–0.73) (0.00%) — 12.5× faster |
| home:latest-movies | 11.4 (11.2–11.7) / 14.5 (13.9–14.5) / 15.1 (14.2–15.1) (0.00%) | 1.58 (1.55–1.61) / 2.08 (2.08–2.26) / 2.36 (2.35–2.51) (0.00%) — 7.2× faster |
| home:latest-music | 7.20 (7.14–7.40) / 10.6 (10.0–10.9) / 11.9 (10.8–12.4) (0.00%) | 0.93 (0.90–0.94) / 1.45 (1.44–1.61) / 1.70 (1.59–1.94) (0.00%) — 7.7× faster |
| home:latest-shows | 22.1 (22.1–22.3) / 27.5 (26.8–27.6) / 29.3 (28.0–29.5) (0.00%) | 2.18 (2.11–2.21) / 2.75 (2.70–2.92) / 3.09 (2.89–3.60) (0.00%) — 10.1× faster |
| home:nextup | 25.7 (25.6–26.1) / 28.7 (28.3–29.6) / 29.9 (29.7–30.9) (0.00%) | 5.97 (5.93–6.05) / 6.48 (6.38–7.05) / 7.71 (7.01–8.17) (0.00%) — 4.3× faster |
| home:resume-audio | 19.1 (19.0–19.6) / 22.8 (22.2–23.2) / 24.4 (24.3–24.9) (0.00%) | 1.34 (1.31–1.34) / 1.63 (1.57–1.96) / 1.82 (1.73–2.23) (0.00%) — 14.3× faster |
| home:resume-book | 19.1 (19.0–19.5) / 22.8 (22.3–23.6) / 24.5 (24.2–25.0) (0.00%) | 0.76 / 1.05 (0.99–1.24) / 1.31 (1.23–1.55) (0.00%) — 25.1× faster |
| home:resume-video | 21.3 (20.9–21.5) / 24.6 (24.3–25.4) / 26.2 (25.5–26.4) (0.00%) | 2.21 (2.19–2.26) / 2.56 (2.53–3.06) / 2.94 (2.82–3.49) (0.00%) — 9.6× faster |
| home:views | 20.4 (19.9–20.5) / 23.5 (23.4–24.3) / 25.1 (24.6–25.3) (0.00%) | 1.56 (1.52–1.60) / 2.16 (2.13–2.30) / 2.48 (2.27–2.65) (0.00%) — 13.1× faster |
| movies:image | 4.86 (4.83–4.90) / 6.65 (6.51–6.66) / 7.29 (7.11–7.85) (0.00%) | 0.44 (0.43–0.45) / 0.62 (0.60–0.64) / 0.69 (0.68–0.84) (0.00%) — 11.0× faster |
| movies:items | 25.3 (24.9–25.6) / 28.1 (28.0–29.1) / 29.1 (28.9–30.1) (0.00%) | 7.44 (7.35–7.45) / 7.98 (7.94–8.91) / 8.13 (8.10–10.3) (0.00%) — 3.4× faster |
| detail:image | 4.66 (4.65–4.68) / 6.37 (6.28–6.77) / 7.14 (7.12–8.17) (0.00%) | 0.37 (0.37–0.41) / 0.51 (0.49–1.78) / 0.75 (0.56–3.25) (0.00%) — 12.6× faster |
| detail:item | 11.3 (11.2–11.4) / 13.7 (13.2–13.9) / 14.5 (14.1–14.7) (0.00%) | 1.33 (1.32–1.35) / 1.70 (1.60–2.07) / 2.04 (1.82–2.40) (0.00%) — 8.5× faster |
| detail:local-trailers | 7.34 (7.31–7.37) / 9.58 (9.50–9.83) / 10.2 (10.1–10.8) (0.00%) | 0.85 (0.85–0.86) / 0.99 (0.95–1.36) / 1.13 (1.01–1.76) (0.00%) — 8.6× faster |
| detail:similar | 21.8 (21.6–22.0) / 23.8 (23.7–24.8) / 25.2 (24.4–27.0) (0.00%) | 3.12 (3.08–3.16) / 3.57 (3.49–3.69) / 3.84 (3.67–4.56) (0.00%) — 7.0× faster |
| detail:special-features | 7.32 (7.27–7.42) / 9.56 (9.55–9.86) / 10.0 (9.67–10.2) (0.00%) | 0.86 (0.85–0.86) / 1.00 (0.94–1.38) / 1.16 (1.00–1.54) (0.00%) — 8.5× faster |
| series:episodes | 5.98 (5.96–6.18) / 7.18 (6.93–7.86) / 7.76 (7.31–8.50) (0.00%) | 0.96 (0.95–0.97) / 1.15 (1.14–1.17) / 1.28 (1.24–1.31) (0.00%) — 6.2× faster |
| series:image | 3.61 (3.61–3.66) / 4.88 (4.49–5.30) / 5.47 (5.21–5.47) (0.00%) | 0.37 (0.36–1.62) / 0.45 (0.45–1.98) / 1.22 (0.50–2.11) (0.00%) — 9.8× faster |
| series:item | 10.8 (10.7–11.0) / 13.1 (11.4–13.6) / 13.6 (11.8–14.6) (0.00%) | 1.36 (1.34–1.39) / 1.57 (1.50–2.03) / 1.68 (1.57–2.34) (0.00%) — 7.9× faster |
| series:seasons | 7.92 (7.89–8.11) / 9.88 (8.53–10.1) / 10.5 (9.80–10.6) (0.00%) | 1.27 (1.24–1.30) / 1.44 (1.41–1.74) / 1.72 (1.56–2.27) (0.00%) — 6.2× faster |
| series:similar | 14.0 (13.9–14.3) / 16.0 (15.7–16.1) / 16.4 (16.1–16.6) (0.00%) | 2.82 (2.78–2.86) / 3.10 (3.09–3.37) / 3.22 (3.19–4.39) (0.00%) — 5.0× faster |
| search:artists | 10.9 (10.8–11.0) / 13.1 (12.4–13.5) / 14.3 (12.7–14.9) (0.00%) | 0.95 (0.95–0.97) / 1.40 (1.33–1.45) / 1.68 (1.62–2.05) (0.00%) — 11.5× faster |
| search:image | 4.97 (4.96–4.99) / 6.94 (6.50–6.96) / 7.47 (7.39–7.78) (0.00%) | 0.47 (0.46–0.51) / 0.73 (0.64–1.75) / 1.26 (0.85–1.94) (0.00%) — 10.6× faster |
| search:items | 43.8 (43.2–44.4) / 52.8 (50.1–54.3) / 64.1 (62.9–64.7) (0.00%) | 24.7 (24.6–25.4) / 30.7 (27.7–34.1) / 36.8 (36.1–36.9) (0.00%) — 1.8× faster |
| search:persons | 17.4 (17.2–17.4) / 19.9 (18.9–19.9) / 20.6 (19.7–24.6) (0.00%) | 1.84 (1.79–1.84) / 2.11 (2.11–2.46) / 2.46 (2.23–2.71) (0.00%) — 9.5× faster |
| search:programs | 14.6 (14.6–14.8) / 17.1 (16.8–17.8) / 17.7 (17.0–21.6) (0.00%) | 0.87 (0.84–0.87) / 1.34 (1.08–1.36) / 1.50 (1.38–1.59) (0.00%) — 16.8× faster |
| search:videos | 33.1 (33.0–33.2) / 35.3 (34.6–36.5) / 37.2 (35.3–38.1) (0.00%) | 9.55 (9.35–9.84) / 10.7 (10.6–11.1) / 12.0 (10.9–12.7) (0.00%) — 3.5× faster |
| playback:intros | 4.93 (4.92–4.98) / 6.50 (6.48–6.91) / 6.85 (6.85–7.41) (0.00%) | 0.33 (0.32–0.34) / 0.42 (0.41–0.48) / 0.47 (0.45–0.66) (0.00%) — 14.9× faster |
| playback:playbackinfo | 8.09 (7.95–8.28) / 9.15 (8.99–9.58) / 10.7 (9.92–10.7) (0.00%) | 1.24 (1.24–1.25) / 1.41 (1.35–1.49) / 1.47 (1.36–1.98) (0.00%) — 6.5× faster |
| playback:playing | 8.79 (8.68–9.00) / 11.0 (10.5–11.1) / 17.4 (15.5–20.3) (0.00%) | 0.63 (0.61–0.65) / 0.85 (0.75–0.93) / 2.90 (2.87–3.09) (0.00%) — 14.0× faster |
| playback:segments | 4.98 (4.95–5.02) / 6.53 (6.21–6.94) / 6.78 (6.53–7.41) (0.00%) | 0.37 (0.36–0.38) / 0.45 (0.44–0.50) / 0.56 (0.50–0.59) (0.00%) — 13.5× faster |
| playback:stopped | 6.74 (6.68–6.76) / 8.41 (7.23–8.96) / 15.8 (12.4–23.1) (0.00%) | 0.43 (0.42–0.48) / 0.58 (0.53–0.59) / 0.73 (0.65–0.75) (0.00%) — 15.7× faster |
| image | 4.76 (4.74–4.77) / 6.61 (6.45–6.69) / 7.26 (7.19–7.77) (0.00%) | 0.38 (0.38–0.41) / 0.62 (0.59–1.65) / 0.88 (0.68–1.94) (0.00%) — 12.5× faster |

### Image response bytes — loaded (diagnostic)

| Run | Server | Bytes |
|---|---|---|
| 1 | Jellyfin 12.4.0 | 40864970 |
| 1 | Ferrofin | 37989683 |
| 2 | Jellyfin 12.4.0 | 40864970 |
| 2 | Ferrofin | 37917763 |
| 3 | Jellyfin 12.4.0 | 40942827 |
| 3 | Ferrofin | 37917763 |

### Latency — stress (25 screens/s)

| screen | Jellyfin 12.4.0 p50 / p95 / p99 ms (err) | Ferrofin p50 / p95 / p99 ms (err) |
|---|---|---|
| home | 45 (45–46) / 50 (50–52) / 54 (54–61) (0.00%) | 8 / 9 / 12 (0.00%) — 5.6× faster |
| movies | 37 (37–38) / 42 (42–45) / 46 (45–53) (0.00%) | 9 / 10 / 12 (12–14) (0.00%) — 4.1× faster |
| detail | 33 / 36 (36–38) / 41 (39–45) (0.00%) | 4 / 5 / 8 (6–9) (0.00%) — 8.2× faster |
| series | 26 / 30 (29–31) / 32 (32–37) (0.00%) | 4 / 5 / 6 (5–6) (0.00%) — 6.5× faster |
| search | 58 / 69 (69–78) / 85 (85–94) (0.00%) | 28 / 39 (34–40) / 45 (44–45) (0.00%) — 2.1× faster |
| playback | 32 / 37 (36–39) / 53 (51–54) (0.00%) | 2 / 3 / 8 (8–9) (0.00%) — 16.0× faster |

| endpoint | Jellyfin 12.4.0 p50 / p95 / p99 ms (err) | Ferrofin p50 / p95 / p99 ms (err) |
|---|---|---|
| home:image | 4.87 (4.87–4.96) / 7.00 (6.74–7.09) / 8.17 (7.77–8.19) (0.00%) | 0.34 (0.34–0.36) / 0.48 (0.47–0.50) / 0.58 (0.57–0.60) (0.00%) — 14.3× faster |
| home:latest-movies | 10.4 (10.4–10.7) / 13.5 (13.4–13.8) / 15.8 (14.7–16.7) (0.00%) | 1.38 (1.34–1.42) / 2.10 (2.05–2.12) / 2.64 (2.61–2.69) (0.00%) — 7.5× faster |
| home:latest-music | 7.43 (7.36–7.45) / 10.2 (9.86–10.3) / 11.8 (11.4–12.6) (0.00%) | 0.89 (0.88–0.90) / 1.46 (1.41–1.49) / 2.04 (1.73–2.25) (0.00%) — 8.3× faster |
| home:latest-shows | 22.3 (22.2–22.5) / 26.0 (25.7–27.1) / 29.3 (28.4–31.1) (0.00%) | 2.13 (2.10–2.16) / 2.91 (2.86–2.91) / 3.54 (3.50–3.66) (0.00%) — 10.5× faster |
| home:nextup | 25.0 (24.8–25.2) / 28.6 (27.7–29.1) / 32.4 (29.9–33.0) (0.00%) | 5.77 (5.74–5.80) / 6.56 (6.53–6.60) / 7.46 (7.27–7.78) (0.00%) — 4.3× faster |
| home:resume-audio | 18.0 (17.9–18.5) / 21.6 (21.5–22.6) / 23.3 (23.1–25.8) (0.00%) | 1.13 (1.12–1.16) / 1.59 (1.57–1.60) / 2.05 (2.02–2.07) (0.00%) — 15.9× faster |
| home:resume-book | 18.0 (17.9–18.5) / 21.8 (21.6–22.6) / 23.6 (23.4–24.9) (0.00%) | 0.53 (0.53–0.58) / 0.91 (0.90–0.94) / 1.22 (1.19–1.27) (0.00%) — 34.0× faster |
| home:resume-video | 19.9 (19.9–20.6) / 23.7 (23.4–24.6) / 25.9 (25.2–27.6) (0.00%) | 2.04 (2.00–2.07) / 2.62 (2.58–2.64) / 3.15 (3.15–3.34) (0.00%) — 9.8× faster |
| home:views | 19.2 (19.0–19.6) / 22.6 (22.5–23.5) / 25.8 (23.9–27.0) (0.00%) | 1.38 (1.34–1.42) / 2.13 (2.04–2.19) / 2.72 (2.69–2.79) (0.00%) — 13.9× faster |
| movies:image | 4.82 (4.80–4.90) / 6.74 (6.55–6.87) / 7.95 (7.18–8.42) (0.00%) | 0.37 (0.36–0.39) / 0.57 (0.56–0.59) / 0.68 (0.67–0.74) (0.00%) — 13.0× faster |
| movies:items | 26.0 (25.8–26.2) / 30.0 (29.8–31.4) / 31.7 (31.2–36.4) (0.00%) | 6.73 (6.68–6.95) / 7.72 (7.61–7.94) / 8.81 (8.27–9.08) (0.00%) — 3.9× faster |
| detail:image | 4.77 (4.75–4.81) / 6.73 (6.58–6.73) / 8.08 (7.83–8.12) (0.00%) | 0.32 (0.31–0.33) / 0.46 (0.45–0.47) / 0.57 (0.57–0.61) (0.00%) — 14.9× faster |
| detail:item | 10.4 (10.4–10.6) / 13.0 (12.8–13.5) / 15.1 (14.5–17.2) (0.00%) | 1.04 (1.00–1.12) / 1.72 (1.70–1.78) / 2.45 (2.34–2.47) (0.00%) — 10.0× faster |
| detail:local-trailers | 6.31 (6.23–6.36) / 8.75 (8.36–9.37) / 10.2 (9.21–12.7) (0.00%) | 0.58 (0.55–0.62) / 0.88 (0.87–0.95) / 1.06 (1.06–1.22) (0.00%) — 10.9× faster |
| detail:similar | 21.3 (21.1–21.4) / 24.2 (23.6–24.8) / 27.2 (26.4–29.7) (0.00%) | 2.87 (2.79–2.92) / 3.38 (3.27–3.47) / 3.68 (3.60–3.93) (0.00%) — 7.4× faster |
| detail:special-features | 6.29 (6.22–6.33) / 8.75 (8.36–9.10) / 10.2 (10.2–13.1) (0.00%) | 0.58 (0.56–0.63) / 0.90 (0.87–0.95) / 1.11 (1.11–1.14) (0.00%) — 10.8× faster |
| series:episodes | 6.15 (6.14–6.19) / 7.47 (7.40–7.78) / 8.90 (7.91–9.06) (0.00%) | 0.89 (0.88–0.94) / 1.14 (1.08–1.22) / 1.26 (1.21–1.35) (0.00%) — 6.9× faster |
| series:image | 3.63 (3.63–3.64) / 4.97 (4.92–5.11) / 5.62 (5.57–5.71) (0.00%) | 0.31 (0.31–0.33) / 0.41 (0.41–0.43) / 0.50 (0.49–0.53) (0.00%) — 11.7× faster |
| series:item | 11.9 (11.8–12.3) / 14.9 (14.5–15.7) / 16.6 (16.5–19.0) (0.00%) | 1.04 (1.02–1.12) / 1.37 (1.33–1.53) / 1.56 (1.44–1.78) (0.00%) — 11.4× faster |
| series:seasons | 8.84 (8.66–9.16) / 11.5 (11.4–11.9) / 13.3 (13.0–15.1) (0.00%) | 0.92 (0.90–1.02) / 1.31 (1.25–1.44) / 1.53 (1.35–1.57) (0.00%) — 9.6× faster |
| series:similar | 15.3 (15.1–15.7) / 18.0 (18.0–19.2) / 20.3 (19.5–23.6) (0.00%) | 2.44 (2.41–2.59) / 2.89 (2.80–3.06) / 3.12 (3.00–3.48) (0.00%) — 6.3× faster |
| search:artists | 10.1 (10.0–10.2) / 12.6 (12.3–12.6) / 14.2 (13.6–14.9) (0.00%) | 0.73 (0.70–0.79) / 1.64 (1.52–1.74) / 2.62 (2.54–2.79) (0.00%) — 13.8× faster |
| search:image | 5.16 (5.14–5.19) / 7.72 (7.56–7.87) / 9.26 (9.10–9.67) (0.00%) | 0.44 (0.43–0.46) / 0.65 (0.62–0.66) / 0.77 (0.69–0.85) (0.00%) — 11.7× faster |
| search:items | 43.4 (43.2–43.6) / 54.1 (53.5–59.7) / 67.7 (67.5–69.2) (0.00%) | 24.4 (24.3–24.6) / 33.3 (29.9–34.0) / 38.2 (37.2–38.8) (0.00%) — 1.8× faster |
| search:persons | 16.9 (16.8–17.2) / 19.4 (19.4–20.3) / 21.2 (20.5–22.0) (0.00%) | 1.67 (1.65–1.72) / 2.19 (2.14–2.42) / 2.92 (2.66–2.96) (0.00%) — 10.1× faster |
| search:programs | 14.2 (14.1–14.4) / 16.5 (16.4–16.9) / 17.9 (17.6–18.5) (0.00%) | 0.64 (0.62–0.69) / 1.49 (1.41–1.51) / 2.00 (1.96–2.52) (0.00%) — 22.2× faster |
| search:videos | 33.0 (32.6–33.0) / 35.9 (35.8–37.0) / 38.7 (37.6–41.9) (0.00%) | 9.36 (9.23–9.45) / 10.4 (10.3–10.5) / 11.9 (11.2–12.5) (0.00%) — 3.5× faster |
| playback:intros | 6.19 (6.08–6.24) / 8.95 (8.68–9.14) / 9.88 (9.83–9.94) (0.00%) | 0.23 / 0.31 (0.30–0.33) / 0.39 (0.36–0.44) (0.00%) — 26.9× faster |
| playback:playbackinfo | 8.06 (7.98–8.12) / 11.1 (11.0–11.5) / 12.4 (12.3–12.4) (0.00%) | 0.74 (0.72–0.74) / 0.96 (0.95–1.00) / 1.14 (1.12–1.23) (0.00%) — 10.9× faster |
| playback:playing | 9.19 (9.18–9.23) / 12.0 (11.9–12.8) / 25.2 (24.7–25.9) (0.00%) | 0.55 (0.54–0.56) / 0.72 (0.70–0.75) / 6.12 (6.04–6.18) (0.00%) — 16.7× faster |
| playback:segments | 6.26 (6.15–6.28) / 8.90 (8.84–9.34) / 10.2 (9.82–10.3) (0.00%) | 0.28 (0.27–0.28) / 0.35 (0.35–0.37) / 0.48 (0.46–0.48) (0.00%) — 22.4× faster |
| playback:stopped | 6.80 (6.77–6.81) / 8.93 (8.35–9.80) / 18.8 (10.5–19.7) (0.00%) | 0.40 (0.39–0.41) / 0.54 (0.49–0.55) / 0.60 (0.60–0.63) (0.00%) — 17.0× faster |
| image | 4.84 (4.84–4.92) / 7.03 (6.78–7.06) / 8.26 (7.92–8.40) (0.00%) | 0.34 (0.33–0.35) / 0.55 (0.55–0.57) / 0.68 (0.65–0.68) (0.00%) — 14.2× faster |

### Image response bytes — stress (diagnostic)

| Run | Server | Bytes |
|---|---|---|
| 1 | Jellyfin 12.4.0 | 204402707 |
| 1 | Ferrofin | 189660735 |
| 2 | Jellyfin 12.4.0 | 204402707 |
| 2 | Ferrofin | 189588815 |
| 3 | Jellyfin 12.4.0 | 204324850 |
| 3 | Ferrofin | 189588815 |

### Shape coverage

| Run | Server | Slots | Requests | Distinct requests | Duration (s) | Distinct picks | Evidence |
|---|---|---|---|---|---|---|---|
| 1 | Jellyfin 12.4.0 | 600 | 8732 | 2926 | 31.465445038000002 | detail:item: 120; movies:items: 31; playback:playbackinfo: 60; search:items: 40; series:item: 59 | available |
| 1 | Ferrofin | 600 | 8732 | 2914 | 12.179824296000001 | detail:item: 120; movies:items: 31; playback:playbackinfo: 60; search:items: 40; series:item: 59 | available |
| 2 | Jellyfin 12.4.0 | 600 | 8732 | 2926 | 31.250344166999998 | detail:item: 120; movies:items: 31; playback:playbackinfo: 60; search:items: 40; series:item: 59 | available |
| 2 | Ferrofin | 600 | 8732 | 2914 | 12.339155754 | detail:item: 120; movies:items: 31; playback:playbackinfo: 60; search:items: 40; series:item: 59 | available |
| 3 | Jellyfin 12.4.0 | 600 | 8732 | 2926 | 31.423607318 | detail:item: 120; movies:items: 31; playback:playbackinfo: 60; search:items: 40; series:item: 59 | available |
| 3 | Ferrofin | 600 | 8732 | 2914 | 12.122513516000001 | detail:item: 120; movies:items: 31; playback:playbackinfo: 60; search:items: 40; series:item: 59 | available |

### CPU and sample coverage — invocation and idle windows

CPU seconds use cumulative counters at the reported bracketing samples; load includes setup/teardown and harness overhead, and steady is post-load idle. Missing historical counters remain unavailable.

Average cores busy is CPU-seconds divided by observed wall seconds; 1.0 means one core fully occupied. Capacity busy divides that by the allocated logical CPU count. CPU milliseconds per completed screen divides total window CPU by completed mixed-screen iterations, including failed screens; it is not per-endpoint attribution. Lower values mean less CPU work only when completed work and validation agree. Each row retains its individual run; flagged workloads cannot support CPU savings claims. See the latency/work flags for differences in executed work.

#### CPU consumption (CPU-seconds)

| Window / metric | Jellyfin 12.4.0 | Ferrofin |
|---|---|---|
| unloaded · run 1 | 15.486 | 1.993 |
| loaded · run 1 | 68.077 | 9.505 |
| stress · run 1 | 332.713 | 43.293 |
| steady · run 1 | 0.047 | 0.006 |
| unloaded · run 2 | 15.670 | 1.993 |
| loaded · run 2 | 68.485 | 9.391 |
| stress · run 2 | 339.641 | 44.558 |
| steady · run 2 | 0.049 | 0.006 |
| unloaded · run 3 | 15.474 | 1.952 |
| loaded · run 3 | 68.801 | 9.341 |
| stress · run 3 | 332.478 | 43.563 |
| steady · run 3 | 0.048 | 0.006 |

#### Average CPU cores busy

| Window / metric | Jellyfin 12.4.0 | Ferrofin |
|---|---|---|
| unloaded · run 1 | 0.129 | 0.017 |
| loaded · run 1 | 0.565 | 0.079 |
| stress · run 1 | 2.761 | 0.359 |
| steady · run 1 | 0.001 | 0.000 |
| unloaded · run 2 | 0.130 | 0.017 |
| loaded · run 2 | 0.569 | 0.078 |
| stress · run 2 | 2.819 | 0.370 |
| steady · run 2 | 0.001 | 0.000 |
| unloaded · run 3 | 0.128 | 0.016 |
| loaded · run 3 | 0.571 | 0.078 |
| stress · run 3 | 2.759 | 0.362 |
| steady · run 3 | 0.001 | 0.000 |

#### Allocated CPU capacity busy (%)

| Window / metric | Jellyfin 12.4.0 | Ferrofin |
|---|---|---|
| unloaded · run 1 | 1.61% | 0.21% |
| loaded · run 1 | 7.07% | 0.99% |
| stress · run 1 | 34.51% | 4.49% |
| steady · run 1 | 0.01% | 0.00% |
| unloaded · run 2 | 1.63% | 0.21% |
| loaded · run 2 | 7.11% | 0.97% |
| stress · run 2 | 35.23% | 4.63% |
| steady · run 2 | 0.01% | 0.00% |
| unloaded · run 3 | 1.61% | 0.20% |
| loaded · run 3 | 7.14% | 0.97% |
| stress · run 3 | 34.49% | 4.52% |
| steady · run 3 | 0.01% | 0.00% |

#### CPU milliseconds per completed screen

| Window / metric | Jellyfin 12.4.0 | Ferrofin |
|---|---|---|
| unloaded · run 1 | 127.982 | 16.608 |
| loaded · run 1 | 113.462 | 15.816 |
| stress · run 1 | 110.867 | 14.426 |
| unloaded · run 2 | 129.503 | 16.472 |
| loaded · run 2 | 114.142 | 15.651 |
| stress · run 2 | 113.176 | 14.853 |
| unloaded · run 3 | 128.947 | 16.133 |
| loaded · run 3 | 114.478 | 15.569 |
| stress · run 3 | 110.826 | 14.521 |

#### CPU per screen comparison (validated workloads only)

| Window / metric | Jellyfin 12.4.0 | Ferrofin |
|---|---|---|
| unloaded · run 1 · vs Jellyfin 12.4.0 | reference | 87.0% less CPU per screen |
| loaded · run 1 · vs Jellyfin 12.4.0 | reference | 86.1% less CPU per screen |
| stress · run 1 · vs Jellyfin 12.4.0 | reference | 87.0% less CPU per screen |
| unloaded · run 2 · vs Jellyfin 12.4.0 | reference | 87.3% less CPU per screen |
| loaded · run 2 · vs Jellyfin 12.4.0 | reference | 86.3% less CPU per screen |
| stress · run 2 · vs Jellyfin 12.4.0 | reference | 86.9% less CPU per screen |
| unloaded · run 3 · vs Jellyfin 12.4.0 | reference | 87.5% less CPU per screen |
| loaded · run 3 · vs Jellyfin 12.4.0 | reference | 86.4% less CPU per screen |
| stress · run 3 · vs Jellyfin 12.4.0 | reference | 86.9% less CPU per screen |

#### CPU sample coverage

| Window / metric | Jellyfin 12.4.0 | Ferrofin |
|---|---|---|
| unloaded · run 1 · Observed duration (s) | 120.500 | 120.500 |
| unloaded · run 1 · Samples | 1206 | 1206 |
| unloaded · run 1 · Largest gap (ms) | 100.454 | 100.272 |
| unloaded · run 1 · Observed start (UTC) | 2026-12-27T18:18:34.501+00:00 | 2026-12-27T18:31:55.389+00:00 |
| unloaded · run 1 · Observed end (UTC) | 2026-12-27T18:20:35.001+00:00 | 2026-12-27T18:33:55.889+00:00 |
| unloaded · run 1 · CPU evidence | available | available |
| loaded · run 1 · Observed duration (s) | 120.400 | 120.500 |
| loaded · run 1 · Samples | 1205 | 1206 |
| loaded · run 1 · Largest gap (ms) | 100.290 | 101.557 |
| loaded · run 1 · Observed start (UTC) | 2026-12-27T18:21:37.301+00:00 | 2026-12-27T18:34:57.589+00:00 |
| loaded · run 1 · Observed end (UTC) | 2026-12-27T18:23:37.701+00:00 | 2026-12-27T18:36:58.089+00:00 |
| loaded · run 1 · CPU evidence | available | available |
| stress · run 1 · Observed duration (s) | 120.500 | 120.500 |
| stress · run 1 · Samples | 1206 | 1206 |
| stress · run 1 · Largest gap (ms) | 101.551 | 100.371 |
| stress · run 1 · Observed start (UTC) | 2026-12-27T18:24:40.101+00:00 | 2026-12-27T18:37:59.789+00:00 |
| stress · run 1 · Observed end (UTC) | 2026-12-27T18:26:40.601+00:00 | 2026-12-27T18:40:00.289+00:00 |
| stress · run 1 · CPU evidence | available | available |
| steady · run 1 · Observed duration (s) | 60.200 | 60.200 |
| steady · run 1 · Samples | 603 | 603 |
| steady · run 1 · Largest gap (ms) | 100.245 | 100.245 |
| steady · run 1 · Observed start (UTC) | 2026-12-27T18:27:11.401+00:00 | 2026-12-27T18:40:30.789+00:00 |
| steady · run 1 · Observed end (UTC) | 2026-12-27T18:28:11.601+00:00 | 2026-12-27T18:41:30.989+00:00 |
| steady · run 1 · CPU evidence | available | available |
| unloaded · run 2 · Observed duration (s) | 120.500 | 120.500 |
| unloaded · run 2 · Samples | 1206 | 1206 |
| unloaded · run 2 · Largest gap (ms) | 100.334 | 100.598 |
| unloaded · run 2 · Observed start (UTC) | 2026-12-27T20:32:56.957+00:00 | 2026-12-27T20:46:18.175+00:00 |
| unloaded · run 2 · Observed end (UTC) | 2026-12-27T20:34:57.457+00:00 | 2026-12-27T20:48:18.675+00:00 |
| unloaded · run 2 · CPU evidence | available | available |
| loaded · run 2 · Observed duration (s) | 120.400 | 120.500 |
| loaded · run 2 · Samples | 1205 | 1206 |
| loaded · run 2 · Largest gap (ms) | 100.288 | 100.236 |
| loaded · run 2 · Observed start (UTC) | 2026-12-27T20:35:59.757+00:00 | 2026-12-27T20:49:20.274+00:00 |
| loaded · run 2 · Observed end (UTC) | 2026-12-27T20:38:00.157+00:00 | 2026-12-27T20:51:20.775+00:00 |
| loaded · run 2 · CPU evidence | available | available |
| stress · run 2 · Observed duration (s) | 120.500 | 120.400 |
| stress · run 2 · Samples | 1206 | 1205 |
| stress · run 2 · Largest gap (ms) | 100.454 | 100.422 |
| stress · run 2 · Observed start (UTC) | 2026-12-27T20:39:02.557+00:00 | 2026-12-27T20:52:22.475+00:00 |
| stress · run 2 · Observed end (UTC) | 2026-12-27T20:41:03.057+00:00 | 2026-12-27T20:54:22.875+00:00 |
| stress · run 2 · CPU evidence | available | available |
| steady · run 2 · Observed duration (s) | 60.200 | 60.100 |
| steady · run 2 · Samples | 603 | 602 |
| steady · run 2 · Largest gap (ms) | 100.382 | 102.214 |
| steady · run 2 · Observed start (UTC) | 2026-12-27T20:41:33.757+00:00 | 2026-12-27T20:54:53.475+00:00 |
| steady · run 2 · Observed end (UTC) | 2026-12-27T20:42:33.957+00:00 | 2026-12-27T20:55:53.575+00:00 |
| steady · run 2 · CPU evidence | available | available |
| unloaded · run 3 · Observed duration (s) | 120.500 | 120.400 |
| unloaded · run 3 · Samples | 1206 | 1205 |
| unloaded · run 3 · Largest gap (ms) | 100.482 | 100.258 |
| unloaded · run 3 · Observed start (UTC) | 2026-12-27T21:02:59.481+00:00 | 2026-12-27T21:16:20.947+00:00 |
| unloaded · run 3 · Observed end (UTC) | 2026-12-27T21:04:59.981+00:00 | 2026-12-27T21:18:21.347+00:00 |
| unloaded · run 3 · CPU evidence | available | available |
| loaded · run 3 · Observed duration (s) | 120.500 | 120.500 |
| loaded · run 3 · Samples | 1206 | 1206 |
| loaded · run 3 · Largest gap (ms) | 100.553 | 100.409 |
| loaded · run 3 · Observed start (UTC) | 2026-12-27T21:06:02.281+00:00 | 2026-12-27T21:19:23.047+00:00 |
| loaded · run 3 · Observed end (UTC) | 2026-12-27T21:08:02.781+00:00 | 2026-12-27T21:21:23.547+00:00 |
| loaded · run 3 · CPU evidence | available | available |
| stress · run 3 · Observed duration (s) | 120.500 | 120.400 |
| stress · run 3 · Samples | 1206 | 1205 |
| stress · run 3 · Largest gap (ms) | 101.412 | 100.670 |
| stress · run 3 · Observed start (UTC) | 2026-12-27T21:09:05.181+00:00 | 2026-12-27T21:22:25.247+00:00 |
| stress · run 3 · Observed end (UTC) | 2026-12-27T21:11:05.681+00:00 | 2026-12-27T21:24:25.647+00:00 |
| stress · run 3 · CPU evidence | available | available |
| steady · run 3 · Observed duration (s) | 60.200 | 60.100 |
| steady · run 3 · Samples | 603 | 602 |
| steady · run 3 · Largest gap (ms) | 100.308 | 102.252 |
| steady · run 3 · Observed start (UTC) | 2026-12-27T21:11:36.381+00:00 | 2026-12-27T21:24:56.247+00:00 |
| steady · run 3 · Observed end (UTC) | 2026-12-27T21:12:36.581+00:00 | 2026-12-27T21:25:56.347+00:00 |
| steady · run 3 · CPU evidence | available | available |

### Phase outcomes

| Run | Server | Phase | Status | Duration (s) | Start (UTC) | End (UTC) | Reason |
|---|---|---|---|---|---|---|---|
| 1 | Jellyfin 12.4.0 | startup | completed | 8.334 | 2026-12-27T18:15:04.396+00:00 | 2026-12-27T18:15:12.731+00:00 | — |
| 1 | Jellyfin 12.4.0 | startup-drain | completed | 30.193 | 2026-12-27T18:15:12.766+00:00 | 2026-12-27T18:15:42.959+00:00 | — |
| 1 | Jellyfin 12.4.0 | cleanup | completed | 0.508 | 2026-12-27T18:29:01.033+00:00 | 2026-12-27T18:29:01.541+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-setup | completed | 1.658 | 2026-12-27T18:15:43.008+00:00 | 2026-12-27T18:15:44.667+00:00 | — |
| 1 | Jellyfin 12.4.0 | counts | completed | 2.352 | 2026-12-27T18:15:44.707+00:00 | 2026-12-27T18:15:47.059+00:00 | — |
| 1 | Jellyfin 12.4.0 | shape | completed | 33.503 | 2026-12-27T18:15:47.501+00:00 | 2026-12-27T18:16:21.004+00:00 | — |
| 1 | Jellyfin 12.4.0 | coldstart | completed | 69.910 | 2026-12-27T18:16:21.754+00:00 | 2026-12-27T18:17:31.664+00:00 | — |
| 1 | Jellyfin 12.4.0 | ttfs | completed | 48.293 | 2026-12-27T18:28:12.343+00:00 | 2026-12-27T18:29:00.636+00:00 | — |
| 1 | Jellyfin 12.4.0 | unloaded | completed | 120.343 | 2026-12-27T18:18:34.521+00:00 | 2026-12-27T18:20:34.864+00:00 | — |
| 1 | Jellyfin 12.4.0 | warmup-unloaded | completed | 30.365 | 2026-12-27T18:18:03.201+00:00 | 2026-12-27T18:18:33.566+00:00 | — |
| 1 | Jellyfin 12.4.0 | drain-unloaded | completed | 30.197 | 2026-12-27T18:17:32.580+00:00 | 2026-12-27T18:18:02.777+00:00 | — |
| 1 | Jellyfin 12.4.0 | sampler | completed | 639.488 | 2026-12-27T18:17:32.441+00:00 | 2026-12-27T18:28:11.929+00:00 | — |
| 1 | Jellyfin 12.4.0 | steady | completed | 60.039 | 2026-12-27T18:27:11.424+00:00 | 2026-12-27T18:28:11.463+00:00 | — |
| 1 | Jellyfin 12.4.0 | drain-steady | completed | 30.204 | 2026-12-27T18:26:41.177+00:00 | 2026-12-27T18:27:11.381+00:00 | — |
| 1 | Jellyfin 12.4.0 | loaded | completed | 120.291 | 2026-12-27T18:21:37.354+00:00 | 2026-12-27T18:23:37.645+00:00 | — |
| 1 | Jellyfin 12.4.0 | warmup-loaded | completed | 30.339 | 2026-12-27T18:21:06.071+00:00 | 2026-12-27T18:21:36.410+00:00 | — |
| 1 | Jellyfin 12.4.0 | drain-loaded | completed | 30.190 | 2026-12-27T18:20:35.491+00:00 | 2026-12-27T18:21:05.681+00:00 | — |
| 1 | Jellyfin 12.4.0 | stress | completed | 120.370 | 2026-12-27T18:24:40.156+00:00 | 2026-12-27T18:26:40.526+00:00 | — |
| 1 | Jellyfin 12.4.0 | warmup-stress | completed | 30.296 | 2026-12-27T18:24:08.889+00:00 | 2026-12-27T18:24:39.185+00:00 | — |
| 1 | Jellyfin 12.4.0 | drain-stress | completed | 30.207 | 2026-12-27T18:23:38.286+00:00 | 2026-12-27T18:24:08.493+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-shape-before | completed | 0.361 | 2026-12-27T18:15:47.099+00:00 | 2026-12-27T18:15:47.461+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-shape-after | completed | 0.322 | 2026-12-27T18:16:21.042+00:00 | 2026-12-27T18:16:21.363+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-coldstart-before | completed | 0.314 | 2026-12-27T18:16:21.400+00:00 | 2026-12-27T18:16:21.714+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-coldstart-after | completed | 0.696 | 2026-12-27T18:17:31.705+00:00 | 2026-12-27T18:17:32.401+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-warmup-unloaded-before | completed | 0.348 | 2026-12-27T18:18:02.815+00:00 | 2026-12-27T18:18:03.163+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-warmup-unloaded-after | completed | 0.317 | 2026-12-27T18:18:33.603+00:00 | 2026-12-27T18:18:33.920+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-unloaded-before | completed | 0.318 | 2026-12-27T18:18:33.957+00:00 | 2026-12-27T18:18:34.275+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-unloaded-after | completed | 0.310 | 2026-12-27T18:20:35.143+00:00 | 2026-12-27T18:20:35.453+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-warmup-loaded-before | completed | 0.310 | 2026-12-27T18:21:05.723+00:00 | 2026-12-27T18:21:06.033+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-warmup-loaded-after | completed | 0.313 | 2026-12-27T18:21:36.449+00:00 | 2026-12-27T18:21:36.763+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-loaded-before | completed | 0.306 | 2026-12-27T18:21:36.800+00:00 | 2026-12-27T18:21:37.106+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-loaded-after | completed | 0.315 | 2026-12-27T18:23:37.931+00:00 | 2026-12-27T18:23:38.246+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-warmup-stress-before | completed | 0.321 | 2026-12-27T18:24:08.531+00:00 | 2026-12-27T18:24:08.852+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-warmup-stress-after | completed | 0.328 | 2026-12-27T18:24:39.225+00:00 | 2026-12-27T18:24:39.553+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-stress-before | completed | 0.316 | 2026-12-27T18:24:39.591+00:00 | 2026-12-27T18:24:39.907+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-stress-after | completed | 0.331 | 2026-12-27T18:26:40.808+00:00 | 2026-12-27T18:26:41.139+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-ttfs-before | completed | 0.336 | 2026-12-27T18:28:11.968+00:00 | 2026-12-27T18:28:12.304+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-ttfs-after | completed | 0.316 | 2026-12-27T18:29:00.678+00:00 | 2026-12-27T18:29:00.994+00:00 | — |
| 1 | Ferrofin | startup | completed | 11.619 | 2026-12-27T18:29:02.525+00:00 | 2026-12-27T18:29:14.144+00:00 | — |
| 1 | Ferrofin | startup-drain | completed | 30.183 | 2026-12-27T18:29:14.179+00:00 | 2026-12-27T18:29:44.362+00:00 | — |
| 1 | Ferrofin | cleanup | completed | 0.415 | 2026-12-27T18:42:19.896+00:00 | 2026-12-27T18:42:20.311+00:00 | — |
| 1 | Ferrofin | isolation-setup | completed | 0.309 | 2026-12-27T18:29:44.409+00:00 | 2026-12-27T18:29:44.718+00:00 | — |
| 1 | Ferrofin | counts | completed | 0.599 | 2026-12-27T18:29:44.755+00:00 | 2026-12-27T18:29:45.354+00:00 | — |
| 1 | Ferrofin | shape | completed | 14.168 | 2026-12-27T18:29:45.582+00:00 | 2026-12-27T18:29:59.749+00:00 | — |
| 1 | Ferrofin | coldstart | completed | 53.531 | 2026-12-27T18:30:00.169+00:00 | 2026-12-27T18:30:53.700+00:00 | — |
| 1 | Ferrofin | ttfs | completed | 48.071 | 2026-12-27T18:41:31.590+00:00 | 2026-12-27T18:42:19.661+00:00 | — |
| 1 | Ferrofin | unloaded | completed | 120.320 | 2026-12-27T18:31:55.454+00:00 | 2026-12-27T18:33:55.774+00:00 | — |
| 1 | Ferrofin | warmup-unloaded | completed | 30.304 | 2026-12-27T18:31:24.502+00:00 | 2026-12-27T18:31:54.806+00:00 | — |
| 1 | Ferrofin | drain-unloaded | completed | 30.203 | 2026-12-27T18:30:54.068+00:00 | 2026-12-27T18:31:24.271+00:00 | — |
| 1 | Ferrofin | sampler | completed | 637.425 | 2026-12-27T18:30:53.930+00:00 | 2026-12-27T18:41:31.355+00:00 | — |
| 1 | Ferrofin | steady | completed | 60.035 | 2026-12-27T18:40:30.863+00:00 | 2026-12-27T18:41:30.898+00:00 | — |
| 1 | Ferrofin | drain-steady | completed | 30.186 | 2026-12-27T18:40:00.636+00:00 | 2026-12-27T18:40:30.822+00:00 | — |
| 1 | Ferrofin | loaded | completed | 120.331 | 2026-12-27T18:34:57.618+00:00 | 2026-12-27T18:36:57.949+00:00 | — |
| 1 | Ferrofin | warmup-loaded | completed | 30.295 | 2026-12-27T18:34:26.685+00:00 | 2026-12-27T18:34:56.980+00:00 | — |
| 1 | Ferrofin | drain-loaded | completed | 30.197 | 2026-12-27T18:33:56.256+00:00 | 2026-12-27T18:34:26.453+00:00 | — |
| 1 | Ferrofin | stress | completed | 120.315 | 2026-12-27T18:37:59.846+00:00 | 2026-12-27T18:40:00.161+00:00 | — |
| 1 | Ferrofin | warmup-stress | completed | 30.291 | 2026-12-27T18:37:28.905+00:00 | 2026-12-27T18:37:59.196+00:00 | — |
| 1 | Ferrofin | drain-stress | completed | 30.211 | 2026-12-27T18:36:58.461+00:00 | 2026-12-27T18:37:28.672+00:00 | — |
| 1 | Ferrofin | isolation-shape-before | completed | 0.156 | 2026-12-27T18:29:45.392+00:00 | 2026-12-27T18:29:45.547+00:00 | — |
| 1 | Ferrofin | isolation-shape-after | completed | 0.154 | 2026-12-27T18:29:59.789+00:00 | 2026-12-27T18:29:59.943+00:00 | — |
| 1 | Ferrofin | isolation-coldstart-before | completed | 0.153 | 2026-12-27T18:29:59.980+00:00 | 2026-12-27T18:30:00.132+00:00 | — |
| 1 | Ferrofin | isolation-coldstart-after | completed | 0.156 | 2026-12-27T18:30:53.738+00:00 | 2026-12-27T18:30:53.894+00:00 | — |
| 1 | Ferrofin | isolation-warmup-unloaded-before | completed | 0.158 | 2026-12-27T18:31:24.308+00:00 | 2026-12-27T18:31:24.466+00:00 | — |
| 1 | Ferrofin | isolation-warmup-unloaded-after | completed | 0.159 | 2026-12-27T18:31:54.847+00:00 | 2026-12-27T18:31:55.006+00:00 | — |
| 1 | Ferrofin | isolation-unloaded-before | completed | 0.160 | 2026-12-27T18:31:55.044+00:00 | 2026-12-27T18:31:55.204+00:00 | — |
| 1 | Ferrofin | isolation-unloaded-after | completed | 0.162 | 2026-12-27T18:33:56.057+00:00 | 2026-12-27T18:33:56.218+00:00 | — |
| 1 | Ferrofin | isolation-warmup-loaded-before | completed | 0.156 | 2026-12-27T18:34:26.492+00:00 | 2026-12-27T18:34:26.648+00:00 | — |
| 1 | Ferrofin | isolation-warmup-loaded-after | completed | 0.157 | 2026-12-27T18:34:57.020+00:00 | 2026-12-27T18:34:57.177+00:00 | — |
| 1 | Ferrofin | isolation-loaded-before | completed | 0.156 | 2026-12-27T18:34:57.217+00:00 | 2026-12-27T18:34:57.373+00:00 | — |
| 1 | Ferrofin | isolation-loaded-after | completed | 0.177 | 2026-12-27T18:36:58.240+00:00 | 2026-12-27T18:36:58.417+00:00 | — |
| 1 | Ferrofin | isolation-warmup-stress-before | completed | 0.156 | 2026-12-27T18:37:28.711+00:00 | 2026-12-27T18:37:28.867+00:00 | — |
| 1 | Ferrofin | isolation-warmup-stress-after | completed | 0.159 | 2026-12-27T18:37:59.235+00:00 | 2026-12-27T18:37:59.393+00:00 | — |
| 1 | Ferrofin | isolation-stress-before | completed | 0.160 | 2026-12-27T18:37:59.434+00:00 | 2026-12-27T18:37:59.594+00:00 | — |
| 1 | Ferrofin | isolation-stress-after | completed | 0.156 | 2026-12-27T18:40:00.440+00:00 | 2026-12-27T18:40:00.596+00:00 | — |
| 1 | Ferrofin | isolation-ttfs-before | completed | 0.157 | 2026-12-27T18:41:31.395+00:00 | 2026-12-27T18:41:31.551+00:00 | — |
| 1 | Ferrofin | isolation-ttfs-after | completed | 0.156 | 2026-12-27T18:42:19.699+00:00 | 2026-12-27T18:42:19.854+00:00 | — |
| 2 | Jellyfin 12.4.0 | startup | completed | 8.259 | 2026-12-27T20:29:27.819+00:00 | 2026-12-27T20:29:36.078+00:00 | — |
| 2 | Jellyfin 12.4.0 | startup-drain | completed | 30.198 | 2026-12-27T20:29:36.113+00:00 | 2026-12-27T20:30:06.310+00:00 | — |
| 2 | Jellyfin 12.4.0 | cleanup | completed | 0.382 | 2026-12-27T20:43:23.855+00:00 | 2026-12-27T20:43:24.237+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-setup | completed | 1.628 | 2026-12-27T20:30:06.355+00:00 | 2026-12-27T20:30:07.983+00:00 | — |
| 2 | Jellyfin 12.4.0 | counts | completed | 2.293 | 2026-12-27T20:30:08.020+00:00 | 2026-12-27T20:30:10.313+00:00 | — |
| 2 | Jellyfin 12.4.0 | shape | completed | 33.305 | 2026-12-27T20:30:10.736+00:00 | 2026-12-27T20:30:44.041+00:00 | — |
| 2 | Jellyfin 12.4.0 | coldstart | completed | 69.470 | 2026-12-27T20:30:44.771+00:00 | 2026-12-27T20:31:54.241+00:00 | — |
| 2 | Jellyfin 12.4.0 | ttfs | completed | 48.763 | 2026-12-27T20:42:34.708+00:00 | 2026-12-27T20:43:23.472+00:00 | — |
| 2 | Jellyfin 12.4.0 | unloaded | completed | 120.348 | 2026-12-27T20:32:57.026+00:00 | 2026-12-27T20:34:57.374+00:00 | — |
| 2 | Jellyfin 12.4.0 | warmup-unloaded | completed | 30.298 | 2026-12-27T20:32:25.767+00:00 | 2026-12-27T20:32:56.065+00:00 | — |
| 2 | Jellyfin 12.4.0 | drain-unloaded | completed | 30.204 | 2026-12-27T20:31:55.136+00:00 | 2026-12-27T20:32:25.340+00:00 | — |
| 2 | Jellyfin 12.4.0 | sampler | completed | 639.300 | 2026-12-27T20:31:54.998+00:00 | 2026-12-27T20:42:34.298+00:00 | — |
| 2 | Jellyfin 12.4.0 | steady | completed | 60.041 | 2026-12-27T20:41:33.798+00:00 | 2026-12-27T20:42:33.839+00:00 | — |
| 2 | Jellyfin 12.4.0 | drain-steady | completed | 30.192 | 2026-12-27T20:41:03.566+00:00 | 2026-12-27T20:41:33.759+00:00 | — |
| 2 | Jellyfin 12.4.0 | loaded | completed | 120.309 | 2026-12-27T20:35:59.778+00:00 | 2026-12-27T20:38:00.088+00:00 | — |
| 2 | Jellyfin 12.4.0 | warmup-loaded | completed | 30.275 | 2026-12-27T20:35:28.572+00:00 | 2026-12-27T20:35:58.847+00:00 | — |
| 2 | Jellyfin 12.4.0 | drain-loaded | completed | 30.194 | 2026-12-27T20:34:57.996+00:00 | 2026-12-27T20:35:28.190+00:00 | — |
| 2 | Jellyfin 12.4.0 | stress | completed | 120.343 | 2026-12-27T20:39:02.585+00:00 | 2026-12-27T20:41:02.928+00:00 | — |
| 2 | Jellyfin 12.4.0 | warmup-stress | completed | 30.333 | 2026-12-27T20:38:31.294+00:00 | 2026-12-27T20:39:01.627+00:00 | — |
| 2 | Jellyfin 12.4.0 | drain-stress | completed | 30.194 | 2026-12-27T20:38:00.712+00:00 | 2026-12-27T20:38:30.906+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-shape-before | completed | 0.350 | 2026-12-27T20:30:10.349+00:00 | 2026-12-27T20:30:10.699+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-shape-after | completed | 0.310 | 2026-12-27T20:30:44.079+00:00 | 2026-12-27T20:30:44.389+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-coldstart-before | completed | 0.308 | 2026-12-27T20:30:44.426+00:00 | 2026-12-27T20:30:44.734+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-coldstart-after | completed | 0.681 | 2026-12-27T20:31:54.281+00:00 | 2026-12-27T20:31:54.961+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-warmup-unloaded-before | completed | 0.349 | 2026-12-27T20:32:25.379+00:00 | 2026-12-27T20:32:25.728+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-warmup-unloaded-after | completed | 0.328 | 2026-12-27T20:32:56.103+00:00 | 2026-12-27T20:32:56.431+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-unloaded-before | completed | 0.313 | 2026-12-27T20:32:56.467+00:00 | 2026-12-27T20:32:56.780+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-unloaded-after | completed | 0.307 | 2026-12-27T20:34:57.653+00:00 | 2026-12-27T20:34:57.960+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-warmup-loaded-before | completed | 0.307 | 2026-12-27T20:35:28.230+00:00 | 2026-12-27T20:35:28.537+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-warmup-loaded-after | completed | 0.305 | 2026-12-27T20:35:58.881+00:00 | 2026-12-27T20:35:59.186+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-loaded-before | completed | 0.308 | 2026-12-27T20:35:59.224+00:00 | 2026-12-27T20:35:59.532+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-loaded-after | completed | 0.307 | 2026-12-27T20:38:00.369+00:00 | 2026-12-27T20:38:00.676+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-warmup-stress-before | completed | 0.311 | 2026-12-27T20:38:30.946+00:00 | 2026-12-27T20:38:31.257+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-warmup-stress-after | completed | 0.314 | 2026-12-27T20:39:01.661+00:00 | 2026-12-27T20:39:01.975+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-stress-before | completed | 0.322 | 2026-12-27T20:39:02.015+00:00 | 2026-12-27T20:39:02.337+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-stress-after | completed | 0.313 | 2026-12-27T20:41:03.214+00:00 | 2026-12-27T20:41:03.527+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-ttfs-before | completed | 0.331 | 2026-12-27T20:42:34.337+00:00 | 2026-12-27T20:42:34.668+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-ttfs-after | completed | 0.309 | 2026-12-27T20:43:23.510+00:00 | 2026-12-27T20:43:23.819+00:00 | — |
| 2 | Ferrofin | startup | completed | 11.432 | 2026-12-27T20:43:25.176+00:00 | 2026-12-27T20:43:36.609+00:00 | — |
| 2 | Ferrofin | startup-drain | completed | 30.197 | 2026-12-27T20:43:36.642+00:00 | 2026-12-27T20:44:06.840+00:00 | — |
| 2 | Ferrofin | cleanup | completed | 0.395 | 2026-12-27T20:56:42.528+00:00 | 2026-12-27T20:56:42.922+00:00 | — |
| 2 | Ferrofin | isolation-setup | completed | 0.317 | 2026-12-27T20:44:06.888+00:00 | 2026-12-27T20:44:07.205+00:00 | — |
| 2 | Ferrofin | counts | completed | 0.630 | 2026-12-27T20:44:07.247+00:00 | 2026-12-27T20:44:07.877+00:00 | — |
| 2 | Ferrofin | shape | completed | 14.360 | 2026-12-27T20:44:08.115+00:00 | 2026-12-27T20:44:22.475+00:00 | — |
| 2 | Ferrofin | coldstart | completed | 53.592 | 2026-12-27T20:44:22.889+00:00 | 2026-12-27T20:45:16.481+00:00 | — |
| 2 | Ferrofin | ttfs | completed | 48.068 | 2026-12-27T20:55:54.223+00:00 | 2026-12-27T20:56:42.291+00:00 | — |
| 2 | Ferrofin | unloaded | completed | 120.333 | 2026-12-27T20:46:18.202+00:00 | 2026-12-27T20:48:18.536+00:00 | — |
| 2 | Ferrofin | warmup-unloaded | completed | 30.290 | 2026-12-27T20:45:47.276+00:00 | 2026-12-27T20:46:17.566+00:00 | — |
| 2 | Ferrofin | drain-unloaded | completed | 30.196 | 2026-12-27T20:45:16.854+00:00 | 2026-12-27T20:45:47.049+00:00 | — |
| 2 | Ferrofin | sampler | completed | 637.277 | 2026-12-27T20:45:16.716+00:00 | 2026-12-27T20:55:53.993+00:00 | — |
| 2 | Ferrofin | steady | completed | 60.039 | 2026-12-27T20:54:53.493+00:00 | 2026-12-27T20:55:53.532+00:00 | — |
| 2 | Ferrofin | drain-steady | completed | 30.189 | 2026-12-27T20:54:23.262+00:00 | 2026-12-27T20:54:53.450+00:00 | — |
| 2 | Ferrofin | loaded | completed | 120.302 | 2026-12-27T20:49:20.372+00:00 | 2026-12-27T20:51:20.674+00:00 | — |
| 2 | Ferrofin | warmup-loaded | completed | 30.312 | 2026-12-27T20:48:49.433+00:00 | 2026-12-27T20:49:19.745+00:00 | — |
| 2 | Ferrofin | drain-loaded | completed | 30.189 | 2026-12-27T20:48:19.009+00:00 | 2026-12-27T20:48:49.198+00:00 | — |
| 2 | Ferrofin | stress | completed | 120.293 | 2026-12-27T20:52:22.491+00:00 | 2026-12-27T20:54:22.784+00:00 | — |
| 2 | Ferrofin | warmup-stress | completed | 30.300 | 2026-12-27T20:51:51.563+00:00 | 2026-12-27T20:52:21.863+00:00 | — |
| 2 | Ferrofin | drain-stress | completed | 30.180 | 2026-12-27T20:51:21.152+00:00 | 2026-12-27T20:51:51.332+00:00 | — |
| 2 | Ferrofin | isolation-shape-before | completed | 0.158 | 2026-12-27T20:44:07.917+00:00 | 2026-12-27T20:44:08.075+00:00 | — |
| 2 | Ferrofin | isolation-shape-after | completed | 0.153 | 2026-12-27T20:44:22.510+00:00 | 2026-12-27T20:44:22.663+00:00 | — |
| 2 | Ferrofin | isolation-coldstart-before | completed | 0.154 | 2026-12-27T20:44:22.700+00:00 | 2026-12-27T20:44:22.854+00:00 | — |
| 2 | Ferrofin | isolation-coldstart-after | completed | 0.159 | 2026-12-27T20:45:16.517+00:00 | 2026-12-27T20:45:16.677+00:00 | — |
| 2 | Ferrofin | isolation-warmup-unloaded-before | completed | 0.154 | 2026-12-27T20:45:47.087+00:00 | 2026-12-27T20:45:47.241+00:00 | — |
| 2 | Ferrofin | isolation-warmup-unloaded-after | completed | 0.160 | 2026-12-27T20:46:17.606+00:00 | 2026-12-27T20:46:17.766+00:00 | — |
| 2 | Ferrofin | isolation-unloaded-before | completed | 0.153 | 2026-12-27T20:46:17.804+00:00 | 2026-12-27T20:46:17.957+00:00 | — |
| 2 | Ferrofin | isolation-unloaded-after | completed | 0.156 | 2026-12-27T20:48:18.816+00:00 | 2026-12-27T20:48:18.972+00:00 | — |
| 2 | Ferrofin | isolation-warmup-loaded-before | completed | 0.163 | 2026-12-27T20:48:49.234+00:00 | 2026-12-27T20:48:49.397+00:00 | — |
| 2 | Ferrofin | isolation-warmup-loaded-after | completed | 0.158 | 2026-12-27T20:49:19.781+00:00 | 2026-12-27T20:49:19.939+00:00 | — |
| 2 | Ferrofin | isolation-loaded-before | completed | 0.151 | 2026-12-27T20:49:19.977+00:00 | 2026-12-27T20:49:20.128+00:00 | — |
| 2 | Ferrofin | isolation-loaded-after | completed | 0.157 | 2026-12-27T20:51:20.957+00:00 | 2026-12-27T20:51:21.114+00:00 | — |
| 2 | Ferrofin | isolation-warmup-stress-before | completed | 0.162 | 2026-12-27T20:51:51.368+00:00 | 2026-12-27T20:51:51.530+00:00 | — |
| 2 | Ferrofin | isolation-warmup-stress-after | completed | 0.158 | 2026-12-27T20:52:21.899+00:00 | 2026-12-27T20:52:22.057+00:00 | — |
| 2 | Ferrofin | isolation-stress-before | completed | 0.153 | 2026-12-27T20:52:22.095+00:00 | 2026-12-27T20:52:22.248+00:00 | — |
| 2 | Ferrofin | isolation-stress-after | completed | 0.162 | 2026-12-27T20:54:23.064+00:00 | 2026-12-27T20:54:23.226+00:00 | — |
| 2 | Ferrofin | isolation-ttfs-before | completed | 0.158 | 2026-12-27T20:55:54.030+00:00 | 2026-12-27T20:55:54.188+00:00 | — |
| 2 | Ferrofin | isolation-ttfs-after | completed | 0.157 | 2026-12-27T20:56:42.332+00:00 | 2026-12-27T20:56:42.489+00:00 | — |
| 3 | Jellyfin 12.4.0 | startup | completed | 8.273 | 2026-12-27T20:59:29.895+00:00 | 2026-12-27T20:59:38.168+00:00 | — |
| 3 | Jellyfin 12.4.0 | startup-drain | completed | 30.208 | 2026-12-27T20:59:38.204+00:00 | 2026-12-27T21:00:08.413+00:00 | — |
| 3 | Jellyfin 12.4.0 | cleanup | completed | 0.409 | 2026-12-27T21:13:26.981+00:00 | 2026-12-27T21:13:27.390+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-setup | completed | 1.672 | 2026-12-27T21:00:08.457+00:00 | 2026-12-27T21:00:10.129+00:00 | — |
| 3 | Jellyfin 12.4.0 | counts | completed | 2.340 | 2026-12-27T21:00:10.170+00:00 | 2026-12-27T21:00:12.510+00:00 | — |
| 3 | Jellyfin 12.4.0 | shape | completed | 33.481 | 2026-12-27T21:00:12.946+00:00 | 2026-12-27T21:00:46.426+00:00 | — |
| 3 | Jellyfin 12.4.0 | coldstart | completed | 69.580 | 2026-12-27T21:00:47.163+00:00 | 2026-12-27T21:01:56.743+00:00 | — |
| 3 | Jellyfin 12.4.0 | ttfs | completed | 49.258 | 2026-12-27T21:12:37.332+00:00 | 2026-12-27T21:13:26.591+00:00 | — |
| 3 | Jellyfin 12.4.0 | unloaded | completed | 120.301 | 2026-12-27T21:02:59.563+00:00 | 2026-12-27T21:04:59.865+00:00 | — |
| 3 | Jellyfin 12.4.0 | warmup-unloaded | completed | 30.304 | 2026-12-27T21:02:28.269+00:00 | 2026-12-27T21:02:58.573+00:00 | — |
| 3 | Jellyfin 12.4.0 | drain-unloaded | completed | 30.185 | 2026-12-27T21:01:57.660+00:00 | 2026-12-27T21:02:27.846+00:00 | — |
| 3 | Jellyfin 12.4.0 | sampler | completed | 639.410 | 2026-12-27T21:01:57.524+00:00 | 2026-12-27T21:12:36.934+00:00 | — |
| 3 | Jellyfin 12.4.0 | steady | completed | 60.037 | 2026-12-27T21:11:36.437+00:00 | 2026-12-27T21:12:36.474+00:00 | — |
| 3 | Jellyfin 12.4.0 | drain-steady | completed | 30.201 | 2026-12-27T21:11:06.194+00:00 | 2026-12-27T21:11:36.395+00:00 | — |
| 3 | Jellyfin 12.4.0 | loaded | completed | 120.347 | 2026-12-27T21:06:02.344+00:00 | 2026-12-27T21:08:02.692+00:00 | — |
| 3 | Jellyfin 12.4.0 | warmup-loaded | completed | 30.304 | 2026-12-27T21:05:31.099+00:00 | 2026-12-27T21:06:01.404+00:00 | — |
| 3 | Jellyfin 12.4.0 | drain-loaded | completed | 30.199 | 2026-12-27T21:05:00.493+00:00 | 2026-12-27T21:05:30.692+00:00 | — |
| 3 | Jellyfin 12.4.0 | stress | completed | 120.321 | 2026-12-27T21:09:05.237+00:00 | 2026-12-27T21:11:05.558+00:00 | — |
| 3 | Jellyfin 12.4.0 | warmup-stress | completed | 30.336 | 2026-12-27T21:08:33.957+00:00 | 2026-12-27T21:09:04.293+00:00 | — |
| 3 | Jellyfin 12.4.0 | drain-stress | completed | 30.231 | 2026-12-27T21:08:03.332+00:00 | 2026-12-27T21:08:33.563+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-shape-before | completed | 0.360 | 2026-12-27T21:00:12.548+00:00 | 2026-12-27T21:00:12.907+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-shape-after | completed | 0.309 | 2026-12-27T21:00:46.465+00:00 | 2026-12-27T21:00:46.774+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-coldstart-before | completed | 0.312 | 2026-12-27T21:00:46.811+00:00 | 2026-12-27T21:00:47.123+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-coldstart-after | completed | 0.710 | 2026-12-27T21:01:56.777+00:00 | 2026-12-27T21:01:57.488+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-warmup-unloaded-before | completed | 0.348 | 2026-12-27T21:02:27.884+00:00 | 2026-12-27T21:02:28.232+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-warmup-unloaded-after | completed | 0.336 | 2026-12-27T21:02:58.612+00:00 | 2026-12-27T21:02:58.948+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-unloaded-before | completed | 0.329 | 2026-12-27T21:02:58.987+00:00 | 2026-12-27T21:02:59.316+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-unloaded-after | completed | 0.310 | 2026-12-27T21:05:00.146+00:00 | 2026-12-27T21:05:00.457+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-warmup-loaded-before | completed | 0.323 | 2026-12-27T21:05:30.733+00:00 | 2026-12-27T21:05:31.057+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-warmup-loaded-after | completed | 0.311 | 2026-12-27T21:06:01.444+00:00 | 2026-12-27T21:06:01.755+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-loaded-before | completed | 0.306 | 2026-12-27T21:06:01.792+00:00 | 2026-12-27T21:06:02.098+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-loaded-after | completed | 0.319 | 2026-12-27T21:08:02.975+00:00 | 2026-12-27T21:08:03.294+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-warmup-stress-before | completed | 0.321 | 2026-12-27T21:08:33.598+00:00 | 2026-12-27T21:08:33.919+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-warmup-stress-after | completed | 0.314 | 2026-12-27T21:09:04.331+00:00 | 2026-12-27T21:09:04.645+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-stress-before | completed | 0.306 | 2026-12-27T21:09:04.685+00:00 | 2026-12-27T21:09:04.990+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-stress-after | completed | 0.317 | 2026-12-27T21:11:05.839+00:00 | 2026-12-27T21:11:06.156+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-ttfs-before | completed | 0.322 | 2026-12-27T21:12:36.972+00:00 | 2026-12-27T21:12:37.294+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-ttfs-after | completed | 0.314 | 2026-12-27T21:13:26.629+00:00 | 2026-12-27T21:13:26.943+00:00 | — |
| 3 | Ferrofin | startup | completed | 11.493 | 2026-12-27T21:13:28.327+00:00 | 2026-12-27T21:13:39.820+00:00 | — |
| 3 | Ferrofin | startup-drain | completed | 30.177 | 2026-12-27T21:13:39.853+00:00 | 2026-12-27T21:14:10.030+00:00 | — |
| 3 | Ferrofin | cleanup | completed | 0.431 | 2026-12-27T21:26:45.285+00:00 | 2026-12-27T21:26:45.716+00:00 | — |
| 3 | Ferrofin | isolation-setup | completed | 0.298 | 2026-12-27T21:14:10.076+00:00 | 2026-12-27T21:14:10.375+00:00 | — |
| 3 | Ferrofin | counts | completed | 0.571 | 2026-12-27T21:14:10.409+00:00 | 2026-12-27T21:14:10.980+00:00 | — |
| 3 | Ferrofin | shape | completed | 14.150 | 2026-12-27T21:14:11.210+00:00 | 2026-12-27T21:14:25.360+00:00 | — |
| 3 | Ferrofin | coldstart | completed | 53.485 | 2026-12-27T21:14:25.774+00:00 | 2026-12-27T21:15:19.258+00:00 | — |
| 3 | Ferrofin | ttfs | completed | 48.067 | 2026-12-27T21:25:56.988+00:00 | 2026-12-27T21:26:45.055+00:00 | — |
| 3 | Ferrofin | unloaded | completed | 120.296 | 2026-12-27T21:16:21.004+00:00 | 2026-12-27T21:18:21.300+00:00 | — |
| 3 | Ferrofin | warmup-unloaded | completed | 30.329 | 2026-12-27T21:15:50.045+00:00 | 2026-12-27T21:16:20.374+00:00 | — |
| 3 | Ferrofin | drain-unloaded | completed | 30.192 | 2026-12-27T21:15:19.627+00:00 | 2026-12-27T21:15:49.818+00:00 | — |
| 3 | Ferrofin | sampler | completed | 637.266 | 2026-12-27T21:15:19.491+00:00 | 2026-12-27T21:25:56.757+00:00 | — |
| 3 | Ferrofin | steady | completed | 60.035 | 2026-12-27T21:24:56.262+00:00 | 2026-12-27T21:25:56.297+00:00 | — |
| 3 | Ferrofin | drain-steady | completed | 30.181 | 2026-12-27T21:24:26.041+00:00 | 2026-12-27T21:24:56.222+00:00 | — |
| 3 | Ferrofin | loaded | completed | 120.332 | 2026-12-27T21:19:23.104+00:00 | 2026-12-27T21:21:23.436+00:00 | — |
| 3 | Ferrofin | warmup-loaded | completed | 30.277 | 2026-12-27T21:18:52.199+00:00 | 2026-12-27T21:19:22.477+00:00 | — |
| 3 | Ferrofin | drain-loaded | completed | 30.185 | 2026-12-27T21:18:21.771+00:00 | 2026-12-27T21:18:51.956+00:00 | — |
| 3 | Ferrofin | stress | completed | 120.299 | 2026-12-27T21:22:25.263+00:00 | 2026-12-27T21:24:25.562+00:00 | — |
| 3 | Ferrofin | warmup-stress | completed | 30.300 | 2026-12-27T21:21:54.345+00:00 | 2026-12-27T21:22:24.645+00:00 | — |
| 3 | Ferrofin | drain-stress | completed | 30.189 | 2026-12-27T21:21:23.916+00:00 | 2026-12-27T21:21:54.106+00:00 | — |
| 3 | Ferrofin | isolation-shape-before | completed | 0.162 | 2026-12-27T21:14:11.015+00:00 | 2026-12-27T21:14:11.177+00:00 | — |
| 3 | Ferrofin | isolation-shape-after | completed | 0.153 | 2026-12-27T21:14:25.397+00:00 | 2026-12-27T21:14:25.549+00:00 | — |
| 3 | Ferrofin | isolation-coldstart-before | completed | 0.150 | 2026-12-27T21:14:25.585+00:00 | 2026-12-27T21:14:25.736+00:00 | — |
| 3 | Ferrofin | isolation-coldstart-after | completed | 0.157 | 2026-12-27T21:15:19.296+00:00 | 2026-12-27T21:15:19.452+00:00 | — |
| 3 | Ferrofin | isolation-warmup-unloaded-before | completed | 0.156 | 2026-12-27T21:15:49.854+00:00 | 2026-12-27T21:15:50.010+00:00 | — |
| 3 | Ferrofin | isolation-warmup-unloaded-after | completed | 0.158 | 2026-12-27T21:16:20.411+00:00 | 2026-12-27T21:16:20.569+00:00 | — |
| 3 | Ferrofin | isolation-unloaded-before | completed | 0.153 | 2026-12-27T21:16:20.603+00:00 | 2026-12-27T21:16:20.756+00:00 | — |
| 3 | Ferrofin | isolation-unloaded-after | completed | 0.158 | 2026-12-27T21:18:21.576+00:00 | 2026-12-27T21:18:21.734+00:00 | — |
| 3 | Ferrofin | isolation-warmup-loaded-before | completed | 0.170 | 2026-12-27T21:18:51.994+00:00 | 2026-12-27T21:18:52.164+00:00 | — |
| 3 | Ferrofin | isolation-warmup-loaded-after | completed | 0.155 | 2026-12-27T21:19:22.512+00:00 | 2026-12-27T21:19:22.667+00:00 | — |
| 3 | Ferrofin | isolation-loaded-before | completed | 0.153 | 2026-12-27T21:19:22.704+00:00 | 2026-12-27T21:19:22.857+00:00 | — |
| 3 | Ferrofin | isolation-loaded-after | completed | 0.161 | 2026-12-27T21:21:23.718+00:00 | 2026-12-27T21:21:23.878+00:00 | — |
| 3 | Ferrofin | isolation-warmup-stress-before | completed | 0.163 | 2026-12-27T21:21:54.144+00:00 | 2026-12-27T21:21:54.307+00:00 | — |
| 3 | Ferrofin | isolation-warmup-stress-after | completed | 0.150 | 2026-12-27T21:22:24.683+00:00 | 2026-12-27T21:22:24.833+00:00 | — |
| 3 | Ferrofin | isolation-stress-before | completed | 0.151 | 2026-12-27T21:22:24.871+00:00 | 2026-12-27T21:22:25.022+00:00 | — |
| 3 | Ferrofin | isolation-stress-after | completed | 0.163 | 2026-12-27T21:24:25.840+00:00 | 2026-12-27T21:24:26.003+00:00 | — |
| 3 | Ferrofin | isolation-ttfs-before | completed | 0.159 | 2026-12-27T21:25:56.794+00:00 | 2026-12-27T21:25:56.953+00:00 | — |
| 3 | Ferrofin | isolation-ttfs-after | completed | 0.155 | 2026-12-27T21:26:45.092+00:00 | 2026-12-27T21:26:45.247+00:00 | — |

### Time to first screen

| | Jellyfin 12.4.0 | Ferrofin |
|---|---|---|
| cold start (restart → authenticated views; host caches retained) | 3381 ms (3347 ms–3382 ms) | 261 ms (255 ms–261 ms) — 13.0× faster |
| HLS first segment (forced transcode) | 430 ms (429 ms–431 ms) | 177 ms (177 ms–178 ms) — 2.4× faster |
| direct-play TTFB (1 MiB range) | 4.04 ms (3.87 ms–4.08 ms) | 0.63 ms (0.61 ms–0.63 ms) — 6.4× faster |

### Memory (anon, cache excluded, 100 ms samples)

| | Jellyfin 12.4.0 | Ferrofin |
|---|---|---|
| peak under load | 517 MiB (456 MiB–531 MiB) | 147 MiB (146 MiB–165 MiB) — 3.5× lighter |
| steady idle | 337 MiB (294 MiB–361 MiB) | 98.5 MiB (97.9 MiB–117 MiB) — 3.4× lighter |
| interference on the server's cores, p95 | 10% (10%–13%) | 12% (11%–13%) |
| interference, max single sample | 48% (43%–90%) | 49% (47%–51%) |
| max swap | 0.00 MiB | 0.00 MiB |

### Response shape vs Jellyfin 12.4.0 (supporting evidence, not the parity number)

**ferrofin**: 0 divergence(s) across 33 compared requests

---

## Reproduce the reports

Raw evidence stays outside the repository, under the gates' output root (`$FERROFIN_GATES_DIR/runs/`).
The README's numbers come from the same three runs, through `docs/results/v1.6.3/summary.json`.
Role credentials must not be published.

```sh
python3 gates/bench/report.py \
  "$FERROFIN_GATES_DIR"/runs/detached-1ba06b35c5c7-20261227-1120/bench \
  "$FERROFIN_GATES_DIR"/runs/detached-1ba06b35c5c7-20261227-1429/bench \
  "$FERROFIN_GATES_DIR"/runs/detached-1ba06b35c5c7-20261227-1459/bench
```
