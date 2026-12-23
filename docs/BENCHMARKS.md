# Benchmarks — three-run results

Measured on **2026-12-22** and **2026-12-23** from commit **`b5537d736`** (the `v1.6.1` tag, `release/v1.6.1`), against **Jellyfin 12.4.0** (pinned by digest in
`gates/bench/testdata/jellyfin-image.txt`), using three complete repetitions: the benchmark of one full gates
session and two benchmark sessions, all of one image. The root [README](../README.md#results) summarises them,
and the release's page, [`docs/results/v1.6.1/README.md`](results/v1.6.1/README.md), graphs every comparable cell
and lists the withheld ones; this detailed report keeps flagged raw measurements as
**diagnostics, not performance claims**. The [methodology](../gates/bench/README.md) defines the measurements
and checks.

Every run passed the start-of-run idle check (98.5 %, 93.4 % and 98.4 %). During measurement the server cores
saw 7–9 % p95 interference; the ranges below include it.

Everything between the two rules is the unedited output of `gates/bench/report.py` for the three runs.

---

## Ferrofin vs Jellyfin — 3 run(s), commit b5537d736, 2026-12-23
Host AMD Ryzen 9 9950X3D 16-Core Processor · server on cpus 8-15 · 8g limit · test data 3001 movies, 250 series, 7490 episodes, 50 hdr · windows 120 s · unloaded 1 screens/s · loaded 5 screens/s · stress 25 screens/s
Cells are the median across runs; where the runs disagreed, the range they spanned follows in brackets. `⚠[n]` means the server did different work than Jellyfin 12.4.0 (status / record count / missing fields), so the number is not comparable: it is kept for the work list, not for publication, and note `n` says why. `X.Y× faster` compares the cell with Jellyfin 12.4.0 on the same row. It is shown on flagged cells too — the note says the two servers did not do identical work, so read it as an indication rather than a like-for-like result.

### Latency — unloaded (1 screens/s)

| screen | Jellyfin 12.4.0 p50 / p95 / p99 ms (err) | Ferrofin p50 / p95 / p99 ms (err) |
|---|---|---|
| home | 46 (46–47) / 52 (50–56) / 54 (52–58) (0.00%) | 9 / 15 (13–16) / 17 (16–19) (0.00%) — 5.1× faster |
| movies | 40 (39–40) / 44 (43–48) / 51 (49–52) (0.00%) | 10 / 11 (11–12) / 12 (12–13) (0.00%) — 4.0× faster |
| detail | 34 (34–36) / 37 (37–38) / 40 (37–42) (0.00%) | 5 / 6 / 12 (9–13) (0.00%) — 6.8× faster |
| series | 25 (24–25) / 93 (93–163) / 159 (157–295) (0.00%) | 5 / 6 / 6 (0.00%) — 5.0× faster |
| search | 69 (68–72) / 91 (90–91) / 93 (91–96) (0.00%) | 30 / 33 (31–35) / 35 (31–36) (0.00%) — 2.3× faster |
| playback | 31 (31–32) / 34 / 35 (34–35) (0.00%) | 4 / 4 / 4 (0.00%) — 7.8× faster |

| endpoint | Jellyfin 12.4.0 p50 / p95 / p99 ms (err) | Ferrofin p50 / p95 / p99 ms (err) |
|---|---|---|
| home:image | 4.85 (4.77–4.86) / 6.80 (6.60–7.04) / 7.29 (7.27–8.17) (0.00%) | 0.38 (0.37–0.38) / 0.51 (0.49–0.51) / 0.80 (0.60–0.86) (0.00%) — 12.8× faster |
| home:latest-movies | 11.4 (11.1–11.9) / 14.5 (14.0–16.2) / 18.4 (14.8–20.6) (0.00%) | 1.60 (1.58–1.66) / 2.16 (2.02–2.35) / 4.34 (2.23–7.22) (0.00%) — 7.1× faster |
| home:latest-music | 7.18 (7.06–7.25) / 10.8 (10.5–10.9) / 13.4 (11.0–14.9) (0.00%) | 0.86 (0.85–0.89) / 1.44 (1.11–1.44) / 1.54 (1.20–1.67) (0.00%) — 8.3× faster |
| home:latest-shows | 21.8 (21.7–22.1) / 27.1 (25.5–27.3) / 29.5 (27.9–33.5) (0.00%) | 2.15 (2.06–2.16) / 2.66 (2.49–2.99) / 2.87 (2.81–3.18) (0.00%) — 10.1× faster |
| home:nextup | 26.0 (25.1–26.3) / 28.7 (28.4–31.8) / 32.3 (29.6–34.9) (0.00%) | 6.10 (6.09–6.12) / 7.08 (6.79–7.36) / 10.2 (9.15–12.4) (0.00%) — 4.3× faster |
| home:resume-audio | 19.3 (18.8–19.9) / 22.5 (22.4–25.9) / 26.0 (23.1–28.5) (0.00%) | 1.39 (1.37–1.39) / 1.73 (1.50–1.82) / 2.25 (1.64–3.18) (0.00%) — 13.9× faster |
| home:resume-book | 19.6 (18.7–19.7) / 22.4 (22.4–24.7) / 26.5 (22.6–28.2) (0.00%) | 0.80 (0.78–0.81) / 1.20 (0.99–1.32) / 2.71 (1.41–3.28) (0.00%) — 24.5× faster |
| home:resume-video | 21.8 (20.5–22.0) / 24.6 (24.1–27.2) / 28.4 (25.0–30.6) (0.00%) | 2.25 (2.24–2.30) / 2.92 (2.51–3.67) / 7.76 (6.63–9.33) (0.00%) — 9.7× faster |
| home:views | 21.0 (19.9–21.0) / 22.8 (22.7–23.4) / 27.3 (24.0–27.7) (0.00%) | 1.61 (1.60–1.72) / 4.42 (2.00–4.72) / 8.68 (6.43–10.8) (0.00%) — 13.0× faster |
| movies:image | 5.83 (5.77–5.87) / 7.62 (7.17–8.80) / 13.4 (8.11–14.3) (0.00%) | 0.43 (0.42–0.43) / 0.62 (0.59–0.63) / 0.65 (0.63–0.71) (0.00%) — 13.6× faster |
| movies:items | 25.8 (25.5–25.9) / 28.8 (28.5–30.5) / 36.3 (35.9–37.3) (0.00%) | 7.85 (7.77–7.99) / 8.33 (8.11–8.47) / 8.36 (8.28–9.10) (0.00%) — 3.3× faster |
| detail:image | 4.85 (4.80–4.96) / 7.27 (7.22–7.64) / 8.37 (7.72–8.59) (0.00%) | 0.36 (0.36–0.38) / 0.50 (0.48–0.51) / 1.69 (1.14–1.76) (0.00%) — 13.5× faster |
| detail:item | 11.9 (11.9–12.0) / 13.8 (13.3–14.0) / 14.5 (13.5–15.0) (0.00%) | 1.42 (1.42–1.45) / 1.65 (1.63–2.04) / 2.30 (1.75–2.68) (0.00%) — 8.4× faster |
| detail:local-trailers | 8.04 (7.98–8.04) / 9.06 (8.90–9.09) / 9.63 (9.24–9.70) (0.00%) | 0.91 (0.87–0.94) / 1.01 (1.01–1.34) / 1.06 (1.02–1.76) (0.00%) — 8.8× faster |
| detail:similar | 22.2 (22.1–22.3) / 25.0 (23.4–25.4) / 25.8 (24.6–30.3) (0.00%) | 3.22 (3.17–3.37) / 3.57 (3.54–3.75) / 3.76 (3.67–3.76) (0.00%) — 6.9× faster |
| detail:special-features | 8.05 (7.99–8.06) / 9.07 (8.96–9.08) / 9.63 (9.17–9.76) (0.00%) | 0.93 (0.89–0.94) / 1.05 (1.03–1.08) / 1.24 (1.15–1.70) (0.00%) — 8.7× faster |
| series:episodes | 5.84 (5.80–5.90) / 7.28 (6.48–7.75) / 8.05 (6.75–8.45) (0.00%) | 1.06 (1.03–1.07) / 1.24 (1.16–1.25) / 1.28 (1.18–1.37) (0.00%) — 5.5× faster |
| series:image | 3.59 (3.53–3.75) / 4.83 (3.84–5.10) / 4.94 (4.07–5.48) (0.00%) | 0.35 (0.35–0.36) / 0.39 (0.38–0.41) / 0.39 (0.38–0.42) (0.00%) — 10.3× faster |
| series:item | 10.9 (10.8–11.6) / 79.2 (12.3–79.6) / 145 (12.8–145) (0.00%) | 1.57 (1.57–1.63) / 1.88 (1.79–2.05) / 1.94 (1.81–2.10) (0.00%) — 6.9× faster |
| series:seasons | 8.05 (7.95–8.46) / 8.31 (8.08–77.4) / 8.36 (8.08–143) (0.00%) | 1.37 (1.37–1.42) / 1.60 (1.57–1.68) / 1.62 (1.59–1.78) (0.00%) — 5.9× faster |
| series:similar | 14.2 (14.1–14.5) / 15.8 (14.9–151) / 16.3 (15.1–283) (0.00%) | 3.00 (2.96–3.01) / 3.28 (3.27–3.31) / 3.40 (3.28–3.44) (0.00%) — 4.7× faster |
| search:artists | 11.1 (11.0–11.3) / 21.5 (20.6–22.3) / 30.5 (27.5–31.0) (0.00%) | 1.04 (1.00–1.11) / 1.51 (1.23–1.60) / 1.61 (1.29–1.87) (0.00%) — 10.7× faster |
| search:image | 5.66 (5.43–5.91) / 8.14 (7.80–8.86) / 10.1 (9.42–14.4) (0.00%) | 0.43 (0.43–0.47) / 0.70 (0.64–2.15) / 0.88 (0.66–2.26) (0.00%) — 13.2× faster |
| search:items | 53.8 (52.6–55.4) / 73.7 (73.1–74.0) / 78.0 (76.3–78.5) (0.00%) | 25.7 (25.0–25.9) / 27.3 (26.4–28.0) / 27.3 (26.5–29.0) (0.00%) — 2.1× faster |
| search:persons | 17.7 (17.1–17.8) / 19.0 (18.1–21.3) / 19.3 (18.3–22.9) (0.00%) | 1.86 (1.76–1.97) / 2.17 (2.09–2.19) / 2.21 (2.13–2.36) (0.00%) — 9.5× faster |
| search:programs | 14.9 (14.9–15.3) / 16.5 (16.5–19.7) / 16.9 (16.8–22.2) (0.00%) | 0.97 (0.95–1.03) / 1.30 (1.29–1.32) / 1.34 (1.29–1.48) (0.00%) — 15.4× faster |
| search:videos | 33.1 (32.7–33.5) / 35.0 (34.4–37.2) / 35.2 (34.6–39.3) (0.00%) | 10.1 (9.99–10.2) / 10.8 (10.6–10.8) / 11.0 (10.6–11.0) (0.00%) — 3.3× faster |
| playback:intros | 4.96 (4.93–4.96) / 5.27 (5.06–6.63) / 5.39 (5.11–6.68) (0.00%) | 0.33 (0.32–0.34) / 0.49 (0.46–0.56) / 0.56 (0.53–0.59) (0.00%) — 15.0× faster |
| playback:playbackinfo | 8.82 (8.66–9.11) / 11.3 (10.5–11.6) / 11.9 (11.6–12.3) (0.00%) | 1.43 (1.40–1.44) / 1.56 (1.52–1.69) / 1.57 (1.53–1.81) (0.00%) — 6.2× faster |
| playback:playing | 9.32 (9.20–9.34) / 11.7 (11.1–11.9) / 12.1 (11.3–13.2) (0.00%) | 0.61 (0.60–0.63) / 0.70 (0.68–0.73) / 0.72 (0.69–0.77) (0.00%) — 15.3× faster |
| playback:segments | 4.95 (4.90–4.99) / 5.27 (5.00–6.57) / 5.37 (5.02–6.61) (0.00%) | 0.38 (0.37–0.40) / 0.48 / 0.49 (0.48–0.57) (0.00%) — 13.0× faster |
| playback:stopped | 6.88 (6.81–6.92) / 7.59 (7.08–7.77) / 7.70 (7.15–8.18) (0.00%) | 0.44 (0.42–0.47) / 0.52 (0.52–0.55) / 0.54 (0.53–0.55) (0.00%) — 15.6× faster |
| image | 4.92 (4.89–4.94) / 7.16 (7.00–7.19) / 9.78 (8.42–9.91) (0.00%) | 0.38 / 0.60 (0.58–0.61) / 0.80 (0.75–2.18) (0.00%) — 12.9× faster |

### Image response bytes — unloaded (diagnostic)

| Run | Server | Bytes |
|---|---|---|
| 1 | Jellyfin 12.4.0 | 8218263 |
| 1 | Ferrofin | 7641757 |
| 2 | Jellyfin 12.4.0 | 8140406 |
| 2 | Ferrofin | 7569837 |
| 3 | Jellyfin 12.4.0 | 8140406 |
| 3 | Ferrofin | 7641757 |

### Latency — loaded (5 screens/s)

| screen | Jellyfin 12.4.0 p50 / p95 / p99 ms (err) | Ferrofin p50 / p95 / p99 ms (err) |
|---|---|---|
| home | 45 / 49 / 51 (51–54) (0.00%) | 8 (8–9) / 9 (9–11) / 13 (13–14) (0.00%) — 5.6× faster |
| movies | 36 / 40 (39–40) / 42 (41–42) (0.00%) | 10 / 10 (10–11) / 11 (11–13) (0.00%) — 3.6× faster |
| detail | 32 / 35 (34–35) / 38 (35–42) (0.00%) | 5 / 5 (5–6) / 8 (6–9) (0.00%) — 6.4× faster |
| series | 24 (24–25) / 26 (25–26) / 27 (26–27) (0.00%) | 5 / 5 (5–6) / 7 (6–8) (0.00%) — 4.8× faster |
| search | 56 / 63 (63–66) / 79 (0.00%) | 29 / 35 (33–35) / 44 (43–45) (0.00%) — 1.9× faster |
| playback | 29 / 33 (33–34) / 57 (42–58) (0.00%) | 3 / 4 / 6 (0.00%) — 9.7× faster |

| endpoint | Jellyfin 12.4.0 p50 / p95 / p99 ms (err) | Ferrofin p50 / p95 / p99 ms (err) |
|---|---|---|
| home:image | 4.73 (4.69–4.74) / 6.42 (6.42–6.43) / 6.88 (6.74–7.07) (0.00%) | 0.37 (0.37–0.38) / 0.49 (0.48–0.50) / 0.59 (0.58–0.76) (0.00%) — 12.8× faster |
| home:latest-movies | 11.3 (11.2–11.4) / 14.3 (14.3–14.4) / 15.2 (15.0–15.3) (0.00%) | 1.56 (1.51–1.58) / 1.93 (1.90–2.01) / 2.18 (2.08–2.33) (0.00%) — 7.2× faster |
| home:latest-music | 7.16 (7.12–7.16) / 9.87 (9.72–10.2) / 12.3 (11.2–12.9) (0.00%) | 0.87 (0.84–0.88) / 1.33 (1.18–1.53) / 1.72 (1.45–1.78) (0.00%) — 8.2× faster |
| home:latest-shows | 21.8 (21.6–21.9) / 25.4 (25.1–26.1) / 27.6 (27.2–27.8) (0.00%) | 2.11 (2.04–2.14) / 2.68 (2.45–2.72) / 2.91 (2.61–3.01) (0.00%) — 10.3× faster |
| home:nextup | 25.5 (25.2–25.5) / 28.1 (27.4–28.3) / 29.9 (29.7–32.3) (0.00%) | 6.07 (5.98–6.12) / 6.51 (6.33–6.56) / 7.23 (6.56–8.09) (0.00%) — 4.2× faster |
| home:resume-audio | 19.0 (18.7–19.2) / 22.6 (21.8–22.8) / 24.4 (23.5–24.5) (0.00%) | 1.32 (1.29–1.33) / 1.53 (1.50–1.58) / 1.71 (1.67–1.85) (0.00%) — 14.4× faster |
| home:resume-book | 19.0 (18.8–19.3) / 22.8 (22.3–23.3) / 23.8 (23.2–24.5) (0.00%) | 0.76 (0.72–0.76) / 1.07 (0.96–1.11) / 1.29 (1.23–1.35) (0.00%) — 25.0× faster |
| home:resume-video | 21.1 (20.9–21.3) / 24.8 (24.1–24.9) / 26.3 (25.2–26.3) (0.00%) | 2.21 (2.16–2.21) / 2.55 (2.48–2.62) / 2.74 (2.73–2.93) (0.00%) — 9.5× faster |
| home:views | 20.0 (19.9–20.2) / 23.1 (22.8–23.3) / 24.6 (24.5–24.6) (0.00%) | 1.56 (1.49–1.56) / 1.97 (1.94–2.04) / 2.44 (2.28–2.79) (0.00%) — 12.8× faster |
| movies:image | 4.84 (4.82–4.87) / 6.44 (6.40–6.47) / 6.98 (6.97–7.32) (0.00%) | 0.45 (0.44–0.46) / 0.59 (0.59–0.61) / 0.66 (0.64–0.69) (0.00%) — 10.8× faster |
| movies:items | 24.6 (24.5–24.8) / 27.8 (27.6–28.2) / 29.4 (28.9–29.8) (0.00%) | 7.45 (7.45–7.50) / 8.02 (8.01–8.23) / 8.21 (8.20–8.57) (0.00%) — 3.3× faster |
| detail:image | 4.61 (4.58–4.61) / 6.41 (6.20–6.55) / 7.40 (7.38–7.55) (0.00%) | 0.36 (0.35–0.37) / 0.48 (0.48–0.51) / 0.61 (0.56–0.64) (0.00%) — 12.8× faster |
| detail:item | 11.1 (11.0–11.2) / 13.0 (13.0–13.6) / 13.6 (13.6–20.1) (0.00%) | 1.30 (1.30–1.31) / 1.72 (1.57–1.79) / 2.35 (1.76–2.36) (0.00%) — 8.5× faster |
| detail:local-trailers | 7.11 (7.05–7.29) / 9.20 (8.47–9.32) / 9.44 (9.22–9.60) (0.00%) | 0.84 (0.82–0.84) / 0.97 (0.92–0.97) / 1.19 (1.01–1.22) (0.00%) — 8.5× faster |
| detail:similar | 21.0 (21.0–21.2) / 23.1 (22.8–23.4) / 24.4 (23.6–30.4) (0.00%) | 3.07 (3.03–3.13) / 3.47 (3.40–3.58) / 3.55 (3.50–3.69) (0.00%) — 6.8× faster |
| detail:special-features | 7.12 (7.05–7.29) / 9.22 (8.48–9.45) / 9.45 (9.29–10.8) (0.00%) | 0.84 (0.83–0.85) / 0.98 (0.94–0.98) / 1.02 (0.96–1.19) (0.00%) — 8.5× faster |
| series:episodes | 5.83 (5.83–6.00) / 6.77 (6.52–7.58) / 7.81 (7.03–7.86) (0.00%) | 0.95 (0.91–0.95) / 1.20 (1.11–1.26) / 1.28 (1.20–1.36) (0.00%) — 6.1× faster |
| series:image | 3.55 (3.50–3.65) / 4.06 (3.88–5.07) / 4.57 (4.14–5.23) (0.00%) | 0.35 (0.34–0.36) / 0.42 (0.40–0.44) / 0.45 (0.42–0.49) (0.00%) — 10.1× faster |
| series:item | 10.6 (10.4–10.6) / 12.4 (11.4–12.6) / 13.0 (12.8–13.1) (0.00%) | 1.35 (1.33–1.38) / 1.53 (1.52–1.54) / 1.71 (1.64–1.85) (0.00%) — 7.9× faster |
| series:seasons | 7.85 (7.73–7.97) / 9.54 (8.73–9.57) / 9.71 (9.11–9.86) (0.00%) | 1.26 (1.25–1.29) / 1.46 (1.40–1.47) / 1.66 (1.52–1.66) (0.00%) — 6.2× faster |
| series:similar | 13.8 (13.6–13.9) / 15.5 (14.5–16.0) / 16.0 (15.7–16.3) (0.00%) | 2.76 (2.74–2.77) / 3.02 (2.99–3.02) / 3.12 (3.04–3.24) (0.00%) — 5.0× faster |
| search:artists | 10.8 (10.7–11.0) / 12.7 (12.2–12.9) / 13.0 (12.7–13.3) (0.00%) | 0.99 (0.93–1.01) / 1.43 (1.16–1.85) / 2.14 (1.67–2.37) (0.00%) — 10.9× faster |
| search:image | 4.92 (4.87–4.95) / 6.57 (6.25–6.74) / 7.10 (6.94–7.74) (0.00%) | 0.46 (0.46–0.49) / 0.63 (0.61–0.64) / 0.72 (0.66–0.75) (0.00%) — 10.7× faster |
| search:items | 42.7 (42.4–42.7) / 49.6 (49.3–50.0) / 62.4 (62.2–63.8) (0.00%) | 25.0 (24.8–25.1) / 28.2 (26.8–30.1) / 37.2 (36.9–37.7) (0.00%) — 1.7× faster |
| search:persons | 17.1 (17.1–17.6) / 18.9 (18.8–19.1) / 19.9 (19.6–19.9) (0.00%) | 1.84 (1.81–1.85) / 2.18 (2.10–2.31) / 2.73 (2.60–3.02) (0.00%) — 9.3× faster |
| search:programs | 14.7 (14.6–14.8) / 16.7 (16.2–17.0) / 17.2 (17.2–17.3) (0.00%) | 0.93 (0.87–0.94) / 1.54 (1.42–1.87) / 2.05 (1.80–2.50) (0.00%) — 15.8× faster |
| search:videos | 32.6 (32.5–33.0) / 34.6 (34.1–34.8) / 35.1 (35.0–37.1) (0.00%) | 9.79 (9.66–9.95) / 10.3 (10.2–10.9) / 10.8 (10.6–12.2) (0.00%) — 3.3× faster |
| playback:intros | 4.89 (4.86–4.89) / 6.49 (5.16–6.53) / 6.74 (5.21–6.76) (0.00%) | 0.32 (0.32–0.33) / 0.41 (0.39–0.41) / 0.46 (0.46–0.54) (0.00%) — 15.3× faster |
| playback:playbackinfo | 7.79 (7.79–7.88) / 8.98 (8.70–10.1) / 10.3 (9.50–10.5) (0.00%) | 1.19 (1.18–1.24) / 1.37 (1.30–1.40) / 1.43 (1.31–1.66) (0.00%) — 6.5× faster |
| playback:playing | 8.72 (8.59–8.80) / 10.3 (10.2–10.4) / 13.3 (12.6–19.2) (0.00%) | 0.60 (0.58–0.61) / 0.70 (0.68–0.75) / 2.91 (2.90–2.93) (0.00%) — 14.5× faster |
| playback:segments | 4.91 (4.85–4.92) / 6.47 (5.27–6.55) / 6.86 (5.57–7.20) (0.00%) | 0.36 / 0.43 (0.41–0.45) / 0.49 (0.48–0.54) (0.00%) — 13.6× faster |
| playback:stopped | 6.65 (6.64–6.70) / 8.07 (7.67–8.19) / 20.6 (20.4–33.4) (0.00%) | 0.43 (0.42–0.45) / 0.51 (0.47–0.54) / 0.55 (0.51–0.64) (0.00%) — 15.5× faster |
| image | 4.71 (4.68–4.73) / 6.45 (6.33–6.51) / 7.07 (7.05–7.12) (0.00%) | 0.37 (0.37–0.38) / 0.58 (0.57–0.60) / 0.66 (0.63–0.67) (0.00%) — 12.7× faster |

### Image response bytes — loaded (diagnostic)

| Run | Server | Bytes |
|---|---|---|
| 1 | Jellyfin 12.4.0 | 40942827 |
| 1 | Ferrofin | 37917763 |
| 2 | Jellyfin 12.4.0 | 40942827 |
| 2 | Ferrofin | 37989683 |
| 3 | Jellyfin 12.4.0 | 40942827 |
| 3 | Ferrofin | 37989683 |

### Latency — stress (25 screens/s)

| screen | Jellyfin 12.4.0 p50 / p95 / p99 ms (err) | Ferrofin p50 / p95 / p99 ms (err) |
|---|---|---|
| home | 44 (44–45) / 48 (48–49) / 53 (51–53) (0.00%) | 8 / 9 / 12 (10–12) (0.00%) — 5.5× faster |
| movies | 36 (36–37) / 41 (40–41) / 44 (43–44) (0.00%) | 9 / 10 / 11 (11–13) (0.00%) — 4.0× faster |
| detail | 32 / 34 / 36 (35–36) (0.00%) | 4 / 5 / 6 (5–7) (0.00%) — 8.0× faster |
| series | 25 / 28 / 30 (29–30) (0.00%) | 4 / 5 / 5 (5–7) (0.00%) — 6.2× faster |
| search | 57 (56–58) / 65 (65–68) / 85 (83–86) (0.00%) | 29 (28–29) / 35 / 44 (44–46) (0.00%) — 2.0× faster |
| playback | 31 (31–32) / 35 / 54 (52–59) (0.00%) | 2 / 3 / 8 (0.00%) — 15.5× faster |

| endpoint | Jellyfin 12.4.0 p50 / p95 / p99 ms (err) | Ferrofin p50 / p95 / p99 ms (err) |
|---|---|---|
| home:image | 4.82 (4.78–4.88) / 6.57 (6.50–6.58) / 7.21 (7.08–7.29) (0.00%) | 0.34 (0.32–0.35) / 0.46 (0.44–0.48) / 0.56 (0.53–0.58) (0.00%) — 14.2× faster |
| home:latest-movies | 10.3 (10.2–10.4) / 12.9 (12.9–13.0) / 14.2 (13.7–14.3) (0.00%) | 1.31 (1.24–1.36) / 1.97 (1.83–2.00) / 2.49 (2.31–2.53) (0.00%) — 7.9× faster |
| home:latest-music | 7.24 (7.20–7.33) / 9.51 (9.49–9.54) / 10.5 (10.4–11.6) (0.00%) | 0.83 (0.81–0.86) / 1.29 (1.23–1.32) / 1.65 (1.58–1.88) (0.00%) — 8.7× faster |
| home:latest-shows | 21.9 (21.7–22.0) / 24.8 (24.5–24.9) / 26.6 (26.4–26.9) (0.00%) | 2.08 (2.02–2.13) / 2.71 (2.64–2.75) / 3.44 (3.04–3.60) (0.00%) — 10.5× faster |
| home:nextup | 24.5 (24.3–24.5) / 27.1 (26.9–27.2) / 28.7 (28.4–28.7) (0.00%) | 5.83 (5.66–5.89) / 6.34 (6.19–6.44) / 6.91 (6.83–7.01) (0.00%) — 4.2× faster |
| home:resume-audio | 17.7 (17.6–18.2) / 21.1 (20.8–21.4) / 22.8 (22.5–23.2) (0.00%) | 1.10 (1.06–1.13) / 1.50 (1.48–1.52) / 1.94 (1.86–2.04) (0.00%) — 16.1× faster |
| home:resume-book | 17.7 (17.6–18.2) / 20.9 (20.8–21.4) / 22.6 (22.2–23.1) (0.00%) | 0.50 (0.48–0.53) / 0.81 (0.80–0.84) / 1.10 (1.08–1.17) (0.00%) — 35.4× faster |
| home:resume-video | 19.7 (19.6–20.2) / 22.8 (22.8–23.2) / 24.6 (24.1–24.7) (0.00%) | 1.98 (1.91–2.03) / 2.42 (2.40–2.52) / 2.94 (2.93–3.01) (0.00%) — 9.9× faster |
| home:views | 18.8 (18.7–19.0) / 21.6 / 23.3 (22.9–23.3) (0.00%) | 1.30 (1.24–1.35) / 1.96 (1.93–2.04) / 2.45 (2.30–2.52) (0.00%) — 14.5× faster |
| movies:image | 4.73 (4.69–4.76) / 6.45 (6.31–6.47) / 6.93 (6.87–7.01) (0.00%) | 0.36 (0.34–0.38) / 0.51 (0.48–0.56) / 0.60 (0.58–0.68) (0.00%) — 13.1× faster |
| movies:items | 25.2 (25.1–25.5) / 28.8 (28.7–29.1) / 30.4 (29.6–31.0) (0.00%) | 6.83 (6.66–6.92) / 7.51 (7.30–7.67) / 7.93 (7.91–8.23) (0.00%) — 3.7× faster |
| detail:image | 4.68 (4.64–4.72) / 6.45 (6.41–6.56) / 7.57 (7.44–7.59) (0.00%) | 0.31 (0.29–0.32) / 0.43 (0.40–0.45) / 0.53 (0.47–0.58) (0.00%) — 15.1× faster |
| detail:item | 10.3 (10.2–10.3) / 12.4 (12.2–12.5) / 13.2 (13.1–13.6) (0.00%) | 0.97 (0.94–1.04) / 1.50 (1.41–1.55) / 2.11 (2.07–2.12) (0.00%) — 10.6× faster |
| detail:local-trailers | 6.16 (6.15–6.17) / 7.87 (7.85–7.97) / 8.89 (8.82–9.04) (0.00%) | 0.54 (0.51–0.56) / 0.74 (0.71–0.83) / 0.97 (0.92–1.03) (0.00%) — 11.4× faster |
| detail:similar | 20.6 (20.5–20.8) / 22.7 (22.6–22.9) / 23.4 (23.3–23.8) (0.00%) | 2.76 (2.64–2.90) / 3.20 (3.07–3.38) / 3.51 (3.29–3.55) (0.00%) — 7.5× faster |
| detail:special-features | 6.15 (6.15–6.17) / 7.89 (7.86–7.90) / 8.84 (8.79–9.01) (0.00%) | 0.54 (0.52–0.57) / 0.71 (0.70–0.83) / 0.91 (0.89–0.98) (0.00%) — 11.4× faster |
| series:episodes | 6.00 (6.00–6.06) / 7.03 (6.99–7.19) / 7.68 (7.44–7.98) (0.00%) | 0.87 (0.84–0.91) / 1.12 (1.05–1.16) / 1.24 (1.17–1.32) (0.00%) — 6.9× faster |
| series:image | 3.54 / 4.90 (4.76–4.99) / 5.44 (5.43–5.46) (0.00%) | 0.30 (0.28–0.32) / 0.38 (0.35–0.45) / 0.48 (0.38–0.51) (0.00%) — 11.8× faster |
| series:item | 11.4 (11.1–11.4) / 13.7 (13.6–13.8) / 15.4 (15.2–15.6) (0.00%) | 1.00 (0.95–1.11) / 1.36 (1.21–1.40) / 1.55 (1.42–1.64) (0.00%) — 11.4× faster |
| series:seasons | 8.29 (8.17–8.46) / 10.4 (10.4–10.7) / 11.6 (11.6–11.9) (0.00%) | 0.89 (0.83–0.98) / 1.25 (1.12–1.35) / 1.54 (1.38–1.61) (0.00%) — 9.3× faster |
| series:similar | 14.9 (14.7–15.0) / 17.0 (17.0–17.2) / 18.4 (17.9–18.8) (0.00%) | 2.38 (2.26–2.56) / 2.85 (2.64–2.97) / 3.16 (2.75–3.34) (0.00%) — 6.3× faster |
| search:artists | 9.95 (9.81–9.96) / 11.8 (11.8–11.9) / 12.6 (12.4–12.8) (0.00%) | 0.70 (0.67–0.72) / 1.41 (1.36–1.49) / 2.17 (1.79–2.52) (0.00%) — 14.2× faster |
| search:image | 5.13 (5.09–5.15) / 7.31 (7.26–7.45) / 8.65 (8.55–8.81) (0.00%) | 0.43 (0.41–0.44) / 0.63 (0.59–0.65) / 0.71 (0.69–0.81) (0.00%) — 11.9× faster |
| search:items | 42.5 (42.3–43.2) / 50.6 (49.9–55.2) / 67.1 (65.9–68.6) (0.00%) | 24.8 (24.4–24.9) / 31.5 (30.3–31.7) / 38.1 (37.5–38.5) (0.00%) — 1.7× faster |
| search:persons | 16.6 (16.4–16.6) / 18.6 (18.5–18.8) / 19.6 (19.4–20.1) (0.00%) | 1.62 (1.58–1.64) / 2.02 (1.95–2.07) / 2.68 (2.66–2.75) (0.00%) — 10.2× faster |
| search:programs | 13.9 (13.8–14.0) / 16.0 (15.7–16.1) / 16.7 (16.3–17.3) (0.00%) | 0.63 (0.59–0.64) / 1.37 (1.21–1.39) / 1.95 (1.73–2.13) (0.00%) — 22.1× faster |
| search:videos | 32.1 (31.8–32.3) / 34.3 (33.9–34.4) / 34.9 (34.6–35.8) (0.00%) | 9.59 (9.39–9.63) / 10.4 (10.2–10.4) / 10.9 (10.8–11.2) (0.00%) — 3.3× faster |
| playback:intros | 6.13 (6.02–6.15) / 8.53 (8.40–8.78) / 10.2 (9.28–10.3) (0.00%) | 0.23 (0.23–0.24) / 0.31 (0.30–0.31) / 0.37 (0.36–0.38) (0.00%) — 26.7× faster |
| playback:playbackinfo | 8.10 (7.96–8.10) / 11.1 (10.8–11.2) / 12.3 (12.2–12.5) (0.00%) | 0.73 (0.73–0.74) / 0.91 (0.87–0.92) / 1.07 (1.01–1.09) (0.00%) — 11.1× faster |
| playback:playing | 9.08 (8.98–9.13) / 11.8 (11.3–11.9) / 26.5 (26.0–31.0) (0.00%) | 0.54 (0.54–0.55) / 0.67 (0.66–0.68) / 6.09 (5.97–6.16) (0.00%) — 16.8× faster |
| playback:segments | 6.19 (6.05–6.19) / 8.87 (8.47–8.92) / 9.77 (9.67–9.96) (0.00%) | 0.27 (0.27–0.28) / 0.35 (0.35–0.36) / 0.41 (0.00%) — 22.9× faster |
| playback:stopped | 6.69 (6.67–6.76) / 8.39 (8.32–8.61) / 19.3 (16.1–19.7) (0.00%) | 0.39 (0.38–0.39) / 0.50 (0.50–0.51) / 0.61 (0.61–0.71) (0.00%) — 17.2× faster |
| image | 4.78 (4.75–4.83) / 6.59 (6.55–6.64) / 7.55 (7.43–7.59) (0.00%) | 0.33 (0.32–0.35) / 0.53 (0.51–0.56) / 0.63 (0.60–0.67) (0.00%) — 14.5× faster |

### Image response bytes — stress (diagnostic)

| Run | Server | Bytes |
|---|---|---|
| 1 | Jellyfin 12.4.0 | 204402707 |
| 1 | Ferrofin | 189588815 |
| 2 | Jellyfin 12.4.0 | 204324850 |
| 2 | Ferrofin | 189588815 |
| 3 | Jellyfin 12.4.0 | 204402707 |
| 3 | Ferrofin | 189660735 |

### Shape coverage

| Run | Server | Slots | Requests | Distinct requests | Duration (s) | Distinct picks | Evidence |
|---|---|---|---|---|---|---|---|
| 1 | Jellyfin 12.4.0 | 600 | 8732 | 2926 | 30.467910099 | detail:item: 120; movies:items: 31; playback:playbackinfo: 60; search:items: 40; series:item: 59 | available |
| 1 | Ferrofin | 600 | 8732 | 2914 | 12.031584751 | detail:item: 120; movies:items: 31; playback:playbackinfo: 60; search:items: 40; series:item: 59 | available |
| 2 | Jellyfin 12.4.0 | 600 | 8732 | 2926 | 30.752677562000002 | detail:item: 120; movies:items: 31; playback:playbackinfo: 60; search:items: 40; series:item: 59 | available |
| 2 | Ferrofin | 600 | 8732 | 2914 | 12.183929282 | detail:item: 120; movies:items: 31; playback:playbackinfo: 60; search:items: 40; series:item: 59 | available |
| 3 | Jellyfin 12.4.0 | 600 | 8732 | 2926 | 31.111600577 | detail:item: 120; movies:items: 31; playback:playbackinfo: 60; search:items: 40; series:item: 59 | available |
| 3 | Ferrofin | 600 | 8732 | 2914 | 12.089021886000001 | detail:item: 120; movies:items: 31; playback:playbackinfo: 60; search:items: 40; series:item: 59 | available |

### CPU and sample coverage — invocation and idle windows

CPU seconds use cumulative counters at the reported bracketing samples; load includes setup/teardown and harness overhead, and steady is post-load idle. Missing historical counters remain unavailable.

Average cores busy is CPU-seconds divided by observed wall seconds; 1.0 means one core fully occupied. Capacity busy divides that by the allocated logical CPU count. CPU milliseconds per completed screen divides total window CPU by completed mixed-screen iterations, including failed screens; it is not per-endpoint attribution. Lower values mean less CPU work only when completed work and validation agree. Each row retains its individual run; flagged workloads cannot support CPU savings claims. See the latency/work flags for differences in executed work.

#### CPU consumption (CPU-seconds)

| Window / metric | Jellyfin 12.4.0 | Ferrofin |
|---|---|---|
| unloaded · run 1 | 15.487 | 1.955 |
| loaded · run 1 | 67.821 | 9.227 |
| stress · run 1 | 330.099 | 42.221 |
| steady · run 1 | 0.046 | 0.006 |
| unloaded · run 2 | 15.180 | 1.953 |
| loaded · run 2 | 67.315 | 9.376 |
| stress · run 2 | 326.192 | 44.219 |
| steady · run 2 | 0.054 | 0.006 |
| unloaded · run 3 | 15.453 | 1.971 |
| loaded · run 3 | 67.384 | 9.451 |
| stress · run 3 | 328.446 | 43.378 |
| steady · run 3 | 0.047 | 0.006 |

#### Average CPU cores busy

| Window / metric | Jellyfin 12.4.0 | Ferrofin |
|---|---|---|
| unloaded · run 1 | 0.129 | 0.016 |
| loaded · run 1 | 0.563 | 0.077 |
| stress · run 1 | 2.739 | 0.351 |
| steady · run 1 | 0.001 | 0.000 |
| unloaded · run 2 | 0.126 | 0.016 |
| loaded · run 2 | 0.559 | 0.078 |
| stress · run 2 | 2.709 | 0.367 |
| steady · run 2 | 0.001 | 0.000 |
| unloaded · run 3 | 0.128 | 0.016 |
| loaded · run 3 | 0.560 | 0.079 |
| stress · run 3 | 2.726 | 0.360 |
| steady · run 3 | 0.001 | 0.000 |

#### Allocated CPU capacity busy (%)

| Window / metric | Jellyfin 12.4.0 | Ferrofin |
|---|---|---|
| unloaded · run 1 | 1.61% | 0.20% |
| loaded · run 1 | 7.04% | 0.96% |
| stress · run 1 | 34.24% | 4.38% |
| steady · run 1 | 0.01% | 0.00% |
| unloaded · run 2 | 1.57% | 0.20% |
| loaded · run 2 | 6.98% | 0.97% |
| stress · run 2 | 33.87% | 4.59% |
| steady · run 2 | 0.01% | 0.00% |
| unloaded · run 3 | 1.60% | 0.20% |
| loaded · run 3 | 7.00% | 0.98% |
| stress · run 3 | 34.07% | 4.50% |
| steady · run 3 | 0.01% | 0.00% |

#### CPU milliseconds per completed screen

| Window / metric | Jellyfin 12.4.0 | Ferrofin |
|---|---|---|
| unloaded · run 1 | 127.994 | 16.160 |
| loaded · run 1 | 112.847 | 15.378 |
| stress · run 1 | 109.996 | 14.074 |
| unloaded · run 2 | 126.497 | 16.278 |
| loaded · run 2 | 112.005 | 15.601 |
| stress · run 2 | 108.731 | 14.740 |
| unloaded · run 3 | 128.772 | 16.290 |
| loaded · run 3 | 112.120 | 15.726 |
| stress · run 3 | 109.446 | 14.455 |

#### CPU per screen comparison (validated workloads only)

| Window / metric | Jellyfin 12.4.0 | Ferrofin |
|---|---|---|
| unloaded · run 1 · vs Jellyfin 12.4.0 | reference | 87.4% less CPU per screen |
| loaded · run 1 · vs Jellyfin 12.4.0 | reference | 86.4% less CPU per screen |
| stress · run 1 · vs Jellyfin 12.4.0 | reference | 87.2% less CPU per screen |
| unloaded · run 2 · vs Jellyfin 12.4.0 | reference | 87.1% less CPU per screen |
| loaded · run 2 · vs Jellyfin 12.4.0 | reference | 86.1% less CPU per screen |
| stress · run 2 · vs Jellyfin 12.4.0 | reference | 86.4% less CPU per screen |
| unloaded · run 3 · vs Jellyfin 12.4.0 | reference | 87.3% less CPU per screen |
| loaded · run 3 · vs Jellyfin 12.4.0 | reference | 86.0% less CPU per screen |
| stress · run 3 · vs Jellyfin 12.4.0 | reference | 86.8% less CPU per screen |

#### CPU sample coverage

| Window / metric | Jellyfin 12.4.0 | Ferrofin |
|---|---|---|
| unloaded · run 1 · Observed duration (s) | 120.500 | 120.500 |
| unloaded · run 1 · Samples | 1206 | 1206 |
| unloaded · run 1 · Largest gap (ms) | 100.237 | 100.272 |
| unloaded · run 1 · Observed start (UTC) | 2026-12-23T04:24:15.487+00:00 | 2026-12-23T04:37:35.823+00:00 |
| unloaded · run 1 · Observed end (UTC) | 2026-12-23T04:26:15.987+00:00 | 2026-12-23T04:39:36.323+00:00 |
| unloaded · run 1 · CPU evidence | available | available |
| loaded · run 1 · Observed duration (s) | 120.500 | 120.500 |
| loaded · run 1 · Samples | 1206 | 1206 |
| loaded · run 1 · Largest gap (ms) | 101.968 | 100.263 |
| loaded · run 1 · Observed start (UTC) | 2026-12-23T04:27:18.187+00:00 | 2026-12-23T04:40:37.923+00:00 |
| loaded · run 1 · Observed end (UTC) | 2026-12-23T04:29:18.687+00:00 | 2026-12-23T04:42:38.423+00:00 |
| loaded · run 1 · CPU evidence | available | available |
| stress · run 1 · Observed duration (s) | 120.500 | 120.400 |
| stress · run 1 · Samples | 1206 | 1205 |
| stress · run 1 · Largest gap (ms) | 102.048 | 100.378 |
| stress · run 1 · Observed start (UTC) | 2026-12-23T04:30:20.987+00:00 | 2026-12-23T04:43:40.023+00:00 |
| stress · run 1 · Observed end (UTC) | 2026-12-23T04:32:21.487+00:00 | 2026-12-23T04:45:40.423+00:00 |
| stress · run 1 · CPU evidence | available | available |
| steady · run 1 · Observed duration (s) | 60.200 | 60.200 |
| steady · run 1 · Samples | 603 | 603 |
| steady · run 1 · Largest gap (ms) | 100.319 | 100.211 |
| steady · run 1 · Observed start (UTC) | 2026-12-23T04:32:52.187+00:00 | 2026-12-23T04:46:11.022+00:00 |
| steady · run 1 · Observed end (UTC) | 2026-12-23T04:33:52.387+00:00 | 2026-12-23T04:47:11.223+00:00 |
| steady · run 1 · CPU evidence | available | available |
| unloaded · run 2 · Observed duration (s) | 120.500 | 120.500 |
| unloaded · run 2 · Samples | 1206 | 1206 |
| unloaded · run 2 · Largest gap (ms) | 100.251 | 100.287 |
| unloaded · run 2 · Observed start (UTC) | 2026-12-23T04:51:41.433+00:00 | 2026-12-23T05:05:01.968+00:00 |
| unloaded · run 2 · Observed end (UTC) | 2026-12-23T04:53:41.933+00:00 | 2026-12-23T05:07:02.468+00:00 |
| unloaded · run 2 · CPU evidence | available | available |
| loaded · run 2 · Observed duration (s) | 120.500 | 120.500 |
| loaded · run 2 · Samples | 1206 | 1206 |
| loaded · run 2 · Largest gap (ms) | 100.268 | 100.317 |
| loaded · run 2 · Observed start (UTC) | 2026-12-23T04:54:44.133+00:00 | 2026-12-23T05:08:04.068+00:00 |
| loaded · run 2 · Observed end (UTC) | 2026-12-23T04:56:44.633+00:00 | 2026-12-23T05:10:04.568+00:00 |
| loaded · run 2 · CPU evidence | available | available |
| stress · run 2 · Observed duration (s) | 120.400 | 120.500 |
| stress · run 2 · Samples | 1205 | 1206 |
| stress · run 2 · Largest gap (ms) | 100.289 | 101.037 |
| stress · run 2 · Observed start (UTC) | 2026-12-23T04:57:46.933+00:00 | 2026-12-23T05:11:06.168+00:00 |
| stress · run 2 · Observed end (UTC) | 2026-12-23T04:59:47.333+00:00 | 2026-12-23T05:13:06.668+00:00 |
| stress · run 2 · CPU evidence | available | available |
| steady · run 2 · Observed duration (s) | 60.200 | 60.100 |
| steady · run 2 · Samples | 603 | 602 |
| steady · run 2 · Largest gap (ms) | 100.209 | 100.385 |
| steady · run 2 · Observed start (UTC) | 2026-12-23T05:00:18.033+00:00 | 2026-12-23T05:13:37.268+00:00 |
| steady · run 2 · Observed end (UTC) | 2026-12-23T05:01:18.233+00:00 | 2026-12-23T05:14:37.368+00:00 |
| steady · run 2 · CPU evidence | available | available |
| unloaded · run 3 · Observed duration (s) | 120.400 | 120.400 |
| unloaded · run 3 · Samples | 1205 | 1205 |
| unloaded · run 3 · Largest gap (ms) | 100.513 | 100.232 |
| unloaded · run 3 · Observed start (UTC) | 2026-12-23T05:19:08.402+00:00 | 2026-12-23T05:32:29.273+00:00 |
| unloaded · run 3 · Observed end (UTC) | 2026-12-23T05:21:08.802+00:00 | 2026-12-23T05:34:29.673+00:00 |
| unloaded · run 3 · CPU evidence | available | available |
| loaded · run 3 · Observed duration (s) | 120.400 | 120.400 |
| loaded · run 3 · Samples | 1205 | 1205 |
| loaded · run 3 · Largest gap (ms) | 100.365 | 101.556 |
| loaded · run 3 · Observed start (UTC) | 2026-12-23T05:22:11.202+00:00 | 2026-12-23T05:35:31.373+00:00 |
| loaded · run 3 · Observed end (UTC) | 2026-12-23T05:24:11.602+00:00 | 2026-12-23T05:37:31.773+00:00 |
| loaded · run 3 · CPU evidence | available | available |
| stress · run 3 · Observed duration (s) | 120.500 | 120.400 |
| stress · run 3 · Samples | 1206 | 1205 |
| stress · run 3 · Largest gap (ms) | 101.356 | 100.290 |
| stress · run 3 · Observed start (UTC) | 2026-12-23T05:25:13.902+00:00 | 2026-12-23T05:38:33.473+00:00 |
| stress · run 3 · Observed end (UTC) | 2026-12-23T05:27:14.402+00:00 | 2026-12-23T05:40:33.873+00:00 |
| stress · run 3 · CPU evidence | available | available |
| steady · run 3 · Observed duration (s) | 60.200 | 60.200 |
| steady · run 3 · Samples | 603 | 603 |
| steady · run 3 · Largest gap (ms) | 102.254 | 100.255 |
| steady · run 3 · Observed start (UTC) | 2026-12-23T05:27:45.102+00:00 | 2026-12-23T05:41:04.473+00:00 |
| steady · run 3 · Observed end (UTC) | 2026-12-23T05:28:45.302+00:00 | 2026-12-23T05:42:04.673+00:00 |
| steady · run 3 · CPU evidence | available | available |

### Phase outcomes

| Run | Server | Phase | Status | Duration (s) | Start (UTC) | End (UTC) | Reason |
|---|---|---|---|---|---|---|---|
| 1 | Jellyfin 12.4.0 | startup | completed | 8.280 | 2026-12-23T04:20:47.390+00:00 | 2026-12-23T04:20:55.670+00:00 | — |
| 1 | Jellyfin 12.4.0 | startup-drain | completed | 30.192 | 2026-12-23T04:20:55.703+00:00 | 2026-12-23T04:21:25.895+00:00 | — |
| 1 | Jellyfin 12.4.0 | cleanup | completed | 0.420 | 2026-12-23T04:34:42.245+00:00 | 2026-12-23T04:34:42.665+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-setup | completed | 1.602 | 2026-12-23T04:21:25.942+00:00 | 2026-12-23T04:21:27.544+00:00 | — |
| 1 | Jellyfin 12.4.0 | counts | completed | 2.220 | 2026-12-23T04:21:27.581+00:00 | 2026-12-23T04:21:29.801+00:00 | — |
| 1 | Jellyfin 12.4.0 | shape | completed | 32.460 | 2026-12-23T04:21:30.214+00:00 | 2026-12-23T04:22:02.674+00:00 | — |
| 1 | Jellyfin 12.4.0 | coldstart | completed | 69.399 | 2026-12-23T04:22:03.384+00:00 | 2026-12-23T04:23:12.782+00:00 | — |
| 1 | Jellyfin 12.4.0 | ttfs | completed | 48.754 | 2026-12-23T04:33:53.112+00:00 | 2026-12-23T04:34:41.866+00:00 | — |
| 1 | Jellyfin 12.4.0 | unloaded | completed | 120.337 | 2026-12-23T04:24:15.537+00:00 | 2026-12-23T04:26:15.874+00:00 | — |
| 1 | Jellyfin 12.4.0 | warmup-unloaded | completed | 30.339 | 2026-12-23T04:23:44.271+00:00 | 2026-12-23T04:24:14.610+00:00 | — |
| 1 | Jellyfin 12.4.0 | drain-unloaded | completed | 30.188 | 2026-12-23T04:23:13.666+00:00 | 2026-12-23T04:23:43.854+00:00 | — |
| 1 | Jellyfin 12.4.0 | sampler | completed | 639.185 | 2026-12-23T04:23:13.529+00:00 | 2026-12-23T04:33:52.714+00:00 | — |
| 1 | Jellyfin 12.4.0 | steady | completed | 60.036 | 2026-12-23T04:32:52.221+00:00 | 2026-12-23T04:33:52.257+00:00 | — |
| 1 | Jellyfin 12.4.0 | drain-steady | completed | 30.189 | 2026-12-23T04:32:21.993+00:00 | 2026-12-23T04:32:52.182+00:00 | — |
| 1 | Jellyfin 12.4.0 | loaded | completed | 120.334 | 2026-12-23T04:27:18.272+00:00 | 2026-12-23T04:29:18.606+00:00 | — |
| 1 | Jellyfin 12.4.0 | warmup-loaded | completed | 30.295 | 2026-12-23T04:26:47.058+00:00 | 2026-12-23T04:27:17.354+00:00 | — |
| 1 | Jellyfin 12.4.0 | drain-loaded | completed | 30.184 | 2026-12-23T04:26:16.498+00:00 | 2026-12-23T04:26:46.682+00:00 | — |
| 1 | Jellyfin 12.4.0 | stress | completed | 120.351 | 2026-12-23T04:30:21.030+00:00 | 2026-12-23T04:32:21.381+00:00 | — |
| 1 | Jellyfin 12.4.0 | warmup-stress | completed | 30.305 | 2026-12-23T04:29:49.799+00:00 | 2026-12-23T04:30:20.104+00:00 | — |
| 1 | Jellyfin 12.4.0 | drain-stress | completed | 30.192 | 2026-12-23T04:29:19.229+00:00 | 2026-12-23T04:29:49.420+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-shape-before | completed | 0.343 | 2026-12-23T04:21:29.836+00:00 | 2026-12-23T04:21:30.179+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-shape-after | completed | 0.300 | 2026-12-23T04:22:02.708+00:00 | 2026-12-23T04:22:03.009+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-coldstart-before | completed | 0.304 | 2026-12-23T04:22:03.047+00:00 | 2026-12-23T04:22:03.350+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-coldstart-after | completed | 0.673 | 2026-12-23T04:23:12.818+00:00 | 2026-12-23T04:23:13.491+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-warmup-unloaded-before | completed | 0.342 | 2026-12-23T04:23:43.892+00:00 | 2026-12-23T04:23:44.233+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-warmup-unloaded-after | completed | 0.304 | 2026-12-23T04:24:14.649+00:00 | 2026-12-23T04:24:14.953+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-unloaded-before | completed | 0.303 | 2026-12-23T04:24:14.992+00:00 | 2026-12-23T04:24:15.295+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-unloaded-after | completed | 0.310 | 2026-12-23T04:26:16.150+00:00 | 2026-12-23T04:26:16.460+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-warmup-loaded-before | completed | 0.302 | 2026-12-23T04:26:46.719+00:00 | 2026-12-23T04:26:47.021+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-warmup-loaded-after | completed | 0.300 | 2026-12-23T04:27:17.392+00:00 | 2026-12-23T04:27:17.692+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-loaded-before | completed | 0.299 | 2026-12-23T04:27:17.728+00:00 | 2026-12-23T04:27:18.027+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-loaded-after | completed | 0.310 | 2026-12-23T04:29:18.883+00:00 | 2026-12-23T04:29:19.192+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-warmup-stress-before | completed | 0.304 | 2026-12-23T04:29:49.458+00:00 | 2026-12-23T04:29:49.762+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-warmup-stress-after | completed | 0.307 | 2026-12-23T04:30:20.139+00:00 | 2026-12-23T04:30:20.446+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-stress-before | completed | 0.304 | 2026-12-23T04:30:20.482+00:00 | 2026-12-23T04:30:20.786+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-stress-after | completed | 0.300 | 2026-12-23T04:32:21.659+00:00 | 2026-12-23T04:32:21.959+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-ttfs-before | completed | 0.323 | 2026-12-23T04:33:52.753+00:00 | 2026-12-23T04:33:53.076+00:00 | — |
| 1 | Jellyfin 12.4.0 | isolation-ttfs-after | completed | 0.307 | 2026-12-23T04:34:41.902+00:00 | 2026-12-23T04:34:42.208+00:00 | — |
| 1 | Ferrofin | startup | completed | 11.433 | 2026-12-23T04:34:43.563+00:00 | 2026-12-23T04:34:54.995+00:00 | — |
| 1 | Ferrofin | startup-drain | completed | 30.177 | 2026-12-23T04:34:55.031+00:00 | 2026-12-23T04:35:25.209+00:00 | — |
| 1 | Ferrofin | cleanup | completed | 0.448 | 2026-12-23T04:48:00.030+00:00 | 2026-12-23T04:48:00.478+00:00 | — |
| 1 | Ferrofin | isolation-setup | completed | 0.290 | 2026-12-23T04:35:25.254+00:00 | 2026-12-23T04:35:25.545+00:00 | — |
| 1 | Ferrofin | counts | completed | 0.572 | 2026-12-23T04:35:25.580+00:00 | 2026-12-23T04:35:26.152+00:00 | — |
| 1 | Ferrofin | shape | completed | 14.029 | 2026-12-23T04:35:26.374+00:00 | 2026-12-23T04:35:40.403+00:00 | — |
| 1 | Ferrofin | coldstart | completed | 53.424 | 2026-12-23T04:35:40.818+00:00 | 2026-12-23T04:36:34.242+00:00 | — |
| 1 | Ferrofin | ttfs | completed | 48.029 | 2026-12-23T04:47:11.777+00:00 | 2026-12-23T04:47:59.806+00:00 | — |
| 1 | Ferrofin | unloaded | completed | 120.290 | 2026-12-23T04:37:35.922+00:00 | 2026-12-23T04:39:36.212+00:00 | — |
| 1 | Ferrofin | warmup-unloaded | completed | 30.289 | 2026-12-23T04:37:05.011+00:00 | 2026-12-23T04:37:35.299+00:00 | — |
| 1 | Ferrofin | drain-unloaded | completed | 30.177 | 2026-12-23T04:36:34.602+00:00 | 2026-12-23T04:37:04.779+00:00 | — |
| 1 | Ferrofin | sampler | completed | 637.082 | 2026-12-23T04:36:34.467+00:00 | 2026-12-23T04:47:11.549+00:00 | — |
| 1 | Ferrofin | steady | completed | 60.037 | 2026-12-23T04:46:11.044+00:00 | 2026-12-23T04:47:11.082+00:00 | — |
| 1 | Ferrofin | drain-steady | completed | 30.175 | 2026-12-23T04:45:40.832+00:00 | 2026-12-23T04:46:11.006+00:00 | — |
| 1 | Ferrofin | loaded | completed | 120.297 | 2026-12-23T04:40:38.022+00:00 | 2026-12-23T04:42:38.319+00:00 | — |
| 1 | Ferrofin | warmup-loaded | completed | 30.314 | 2026-12-23T04:40:07.089+00:00 | 2026-12-23T04:40:37.403+00:00 | — |
| 1 | Ferrofin | drain-loaded | completed | 30.181 | 2026-12-23T04:39:36.681+00:00 | 2026-12-23T04:40:06.862+00:00 | — |
| 1 | Ferrofin | stress | completed | 120.280 | 2026-12-23T04:43:40.082+00:00 | 2026-12-23T04:45:40.362+00:00 | — |
| 1 | Ferrofin | warmup-stress | completed | 30.278 | 2026-12-23T04:43:09.187+00:00 | 2026-12-23T04:43:39.465+00:00 | — |
| 1 | Ferrofin | drain-stress | completed | 30.176 | 2026-12-23T04:42:38.785+00:00 | 2026-12-23T04:43:08.962+00:00 | — |
| 1 | Ferrofin | isolation-shape-before | completed | 0.153 | 2026-12-23T04:35:26.187+00:00 | 2026-12-23T04:35:26.340+00:00 | — |
| 1 | Ferrofin | isolation-shape-after | completed | 0.155 | 2026-12-23T04:35:40.440+00:00 | 2026-12-23T04:35:40.595+00:00 | — |
| 1 | Ferrofin | isolation-coldstart-before | completed | 0.150 | 2026-12-23T04:35:40.631+00:00 | 2026-12-23T04:35:40.781+00:00 | — |
| 1 | Ferrofin | isolation-coldstart-after | completed | 0.153 | 2026-12-23T04:36:34.278+00:00 | 2026-12-23T04:36:34.431+00:00 | — |
| 1 | Ferrofin | isolation-warmup-unloaded-before | completed | 0.154 | 2026-12-23T04:37:04.818+00:00 | 2026-12-23T04:37:04.972+00:00 | — |
| 1 | Ferrofin | isolation-warmup-unloaded-after | completed | 0.152 | 2026-12-23T04:37:35.337+00:00 | 2026-12-23T04:37:35.489+00:00 | — |
| 1 | Ferrofin | isolation-unloaded-before | completed | 0.152 | 2026-12-23T04:37:35.524+00:00 | 2026-12-23T04:37:35.675+00:00 | — |
| 1 | Ferrofin | isolation-unloaded-after | completed | 0.153 | 2026-12-23T04:39:36.494+00:00 | 2026-12-23T04:39:36.647+00:00 | — |
| 1 | Ferrofin | isolation-warmup-loaded-before | completed | 0.154 | 2026-12-23T04:40:06.899+00:00 | 2026-12-23T04:40:07.053+00:00 | — |
| 1 | Ferrofin | isolation-warmup-loaded-after | completed | 0.152 | 2026-12-23T04:40:37.441+00:00 | 2026-12-23T04:40:37.593+00:00 | — |
| 1 | Ferrofin | isolation-loaded-before | completed | 0.150 | 2026-12-23T04:40:37.629+00:00 | 2026-12-23T04:40:37.778+00:00 | — |
| 1 | Ferrofin | isolation-loaded-after | completed | 0.154 | 2026-12-23T04:42:38.598+00:00 | 2026-12-23T04:42:38.751+00:00 | — |
| 1 | Ferrofin | isolation-warmup-stress-before | completed | 0.155 | 2026-12-23T04:43:08.998+00:00 | 2026-12-23T04:43:09.153+00:00 | — |
| 1 | Ferrofin | isolation-warmup-stress-after | completed | 0.151 | 2026-12-23T04:43:39.499+00:00 | 2026-12-23T04:43:39.650+00:00 | — |
| 1 | Ferrofin | isolation-stress-before | completed | 0.152 | 2026-12-23T04:43:39.687+00:00 | 2026-12-23T04:43:39.839+00:00 | — |
| 1 | Ferrofin | isolation-stress-after | completed | 0.152 | 2026-12-23T04:45:40.642+00:00 | 2026-12-23T04:45:40.794+00:00 | — |
| 1 | Ferrofin | isolation-ttfs-before | completed | 0.153 | 2026-12-23T04:47:11.590+00:00 | 2026-12-23T04:47:11.743+00:00 | — |
| 1 | Ferrofin | isolation-ttfs-after | completed | 0.150 | 2026-12-23T04:47:59.843+00:00 | 2026-12-23T04:47:59.993+00:00 | — |
| 2 | Jellyfin 12.4.0 | startup | completed | 8.342 | 2026-12-23T04:48:13.140+00:00 | 2026-12-23T04:48:21.482+00:00 | — |
| 2 | Jellyfin 12.4.0 | startup-drain | completed | 30.200 | 2026-12-23T04:48:21.517+00:00 | 2026-12-23T04:48:51.717+00:00 | — |
| 2 | Jellyfin 12.4.0 | cleanup | completed | 0.416 | 2026-12-23T05:02:08.147+00:00 | 2026-12-23T05:02:08.563+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-setup | completed | 1.593 | 2026-12-23T04:48:51.763+00:00 | 2026-12-23T04:48:53.355+00:00 | — |
| 2 | Jellyfin 12.4.0 | counts | completed | 2.208 | 2026-12-23T04:48:53.392+00:00 | 2026-12-23T04:48:55.601+00:00 | — |
| 2 | Jellyfin 12.4.0 | shape | completed | 32.725 | 2026-12-23T04:48:56.014+00:00 | 2026-12-23T04:49:28.739+00:00 | — |
| 2 | Jellyfin 12.4.0 | coldstart | completed | 69.273 | 2026-12-23T04:49:29.440+00:00 | 2026-12-23T04:50:38.713+00:00 | — |
| 2 | Jellyfin 12.4.0 | ttfs | completed | 48.754 | 2026-12-23T05:01:19.011+00:00 | 2026-12-23T05:02:07.765+00:00 | — |
| 2 | Jellyfin 12.4.0 | unloaded | completed | 120.305 | 2026-12-23T04:51:41.492+00:00 | 2026-12-23T04:53:41.798+00:00 | — |
| 2 | Jellyfin 12.4.0 | warmup-unloaded | completed | 30.356 | 2026-12-23T04:51:10.220+00:00 | 2026-12-23T04:51:40.575+00:00 | — |
| 2 | Jellyfin 12.4.0 | drain-unloaded | completed | 30.185 | 2026-12-23T04:50:39.612+00:00 | 2026-12-23T04:51:09.797+00:00 | — |
| 2 | Jellyfin 12.4.0 | sampler | completed | 639.133 | 2026-12-23T04:50:39.477+00:00 | 2026-12-23T05:01:18.610+00:00 | — |
| 2 | Jellyfin 12.4.0 | steady | completed | 60.038 | 2026-12-23T05:00:18.116+00:00 | 2026-12-23T05:01:18.154+00:00 | — |
| 2 | Jellyfin 12.4.0 | drain-steady | completed | 30.185 | 2026-12-23T04:59:47.894+00:00 | 2026-12-23T05:00:18.079+00:00 | — |
| 2 | Jellyfin 12.4.0 | loaded | completed | 120.338 | 2026-12-23T04:54:44.231+00:00 | 2026-12-23T04:56:44.569+00:00 | — |
| 2 | Jellyfin 12.4.0 | warmup-loaded | completed | 30.312 | 2026-12-23T04:54:12.995+00:00 | 2026-12-23T04:54:43.308+00:00 | — |
| 2 | Jellyfin 12.4.0 | drain-loaded | completed | 30.198 | 2026-12-23T04:53:42.423+00:00 | 2026-12-23T04:54:12.621+00:00 | — |
| 2 | Jellyfin 12.4.0 | stress | completed | 120.293 | 2026-12-23T04:57:46.983+00:00 | 2026-12-23T04:59:47.277+00:00 | — |
| 2 | Jellyfin 12.4.0 | warmup-stress | completed | 30.285 | 2026-12-23T04:57:15.766+00:00 | 2026-12-23T04:57:46.051+00:00 | — |
| 2 | Jellyfin 12.4.0 | drain-stress | completed | 30.201 | 2026-12-23T04:56:45.187+00:00 | 2026-12-23T04:57:15.389+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-shape-before | completed | 0.347 | 2026-12-23T04:48:55.633+00:00 | 2026-12-23T04:48:55.979+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-shape-after | completed | 0.293 | 2026-12-23T04:49:28.778+00:00 | 2026-12-23T04:49:29.070+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-coldstart-before | completed | 0.301 | 2026-12-23T04:49:29.105+00:00 | 2026-12-23T04:49:29.406+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-coldstart-after | completed | 0.688 | 2026-12-23T04:50:38.752+00:00 | 2026-12-23T04:50:39.440+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-warmup-unloaded-before | completed | 0.347 | 2026-12-23T04:51:09.834+00:00 | 2026-12-23T04:51:10.181+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-warmup-unloaded-after | completed | 0.300 | 2026-12-23T04:51:40.611+00:00 | 2026-12-23T04:51:40.910+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-unloaded-before | completed | 0.300 | 2026-12-23T04:51:40.946+00:00 | 2026-12-23T04:51:41.246+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-unloaded-after | completed | 0.306 | 2026-12-23T04:53:42.080+00:00 | 2026-12-23T04:53:42.386+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-warmup-loaded-before | completed | 0.300 | 2026-12-23T04:54:12.658+00:00 | 2026-12-23T04:54:12.958+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-warmup-loaded-after | completed | 0.306 | 2026-12-23T04:54:43.344+00:00 | 2026-12-23T04:54:43.650+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-loaded-before | completed | 0.304 | 2026-12-23T04:54:43.685+00:00 | 2026-12-23T04:54:43.988+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-loaded-after | completed | 0.302 | 2026-12-23T04:56:44.848+00:00 | 2026-12-23T04:56:45.151+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-warmup-stress-before | completed | 0.302 | 2026-12-23T04:57:15.426+00:00 | 2026-12-23T04:57:15.728+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-warmup-stress-after | completed | 0.307 | 2026-12-23T04:57:46.088+00:00 | 2026-12-23T04:57:46.396+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-stress-before | completed | 0.304 | 2026-12-23T04:57:46.434+00:00 | 2026-12-23T04:57:46.738+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-stress-after | completed | 0.303 | 2026-12-23T04:59:47.556+00:00 | 2026-12-23T04:59:47.859+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-ttfs-before | completed | 0.323 | 2026-12-23T05:01:18.650+00:00 | 2026-12-23T05:01:18.973+00:00 | — |
| 2 | Jellyfin 12.4.0 | isolation-ttfs-after | completed | 0.306 | 2026-12-23T05:02:07.802+00:00 | 2026-12-23T05:02:08.108+00:00 | — |
| 2 | Ferrofin | startup | completed | 11.444 | 2026-12-23T05:02:09.503+00:00 | 2026-12-23T05:02:20.947+00:00 | — |
| 2 | Ferrofin | startup-drain | completed | 30.190 | 2026-12-23T05:02:20.986+00:00 | 2026-12-23T05:02:51.177+00:00 | — |
| 2 | Ferrofin | cleanup | completed | 0.434 | 2026-12-23T05:15:26.273+00:00 | 2026-12-23T05:15:26.707+00:00 | — |
| 2 | Ferrofin | isolation-setup | completed | 0.303 | 2026-12-23T05:02:51.224+00:00 | 2026-12-23T05:02:51.527+00:00 | — |
| 2 | Ferrofin | counts | completed | 0.589 | 2026-12-23T05:02:51.566+00:00 | 2026-12-23T05:02:52.155+00:00 | — |
| 2 | Ferrofin | shape | completed | 14.165 | 2026-12-23T05:02:52.392+00:00 | 2026-12-23T05:03:06.556+00:00 | — |
| 2 | Ferrofin | coldstart | completed | 53.416 | 2026-12-23T05:03:06.970+00:00 | 2026-12-23T05:04:00.387+00:00 | — |
| 2 | Ferrofin | ttfs | completed | 48.043 | 2026-12-23T05:14:38.002+00:00 | 2026-12-23T05:15:26.045+00:00 | — |
| 2 | Ferrofin | unloaded | completed | 120.318 | 2026-12-23T05:05:02.065+00:00 | 2026-12-23T05:07:02.383+00:00 | — |
| 2 | Ferrofin | warmup-unloaded | completed | 30.293 | 2026-12-23T05:04:31.151+00:00 | 2026-12-23T05:05:01.443+00:00 | — |
| 2 | Ferrofin | drain-unloaded | completed | 30.177 | 2026-12-23T05:04:00.747+00:00 | 2026-12-23T05:04:30.924+00:00 | — |
| 2 | Ferrofin | sampler | completed | 637.150 | 2026-12-23T05:04:00.611+00:00 | 2026-12-23T05:14:37.761+00:00 | — |
| 2 | Ferrofin | steady | completed | 60.035 | 2026-12-23T05:13:37.269+00:00 | 2026-12-23T05:14:37.304+00:00 | — |
| 2 | Ferrofin | drain-steady | completed | 30.196 | 2026-12-23T05:13:07.034+00:00 | 2026-12-23T05:13:37.230+00:00 | — |
| 2 | Ferrofin | loaded | completed | 120.289 | 2026-12-23T05:08:04.167+00:00 | 2026-12-23T05:10:04.456+00:00 | — |
| 2 | Ferrofin | warmup-loaded | completed | 30.294 | 2026-12-23T05:07:33.261+00:00 | 2026-12-23T05:08:03.555+00:00 | — |
| 2 | Ferrofin | drain-loaded | completed | 30.182 | 2026-12-23T05:07:02.851+00:00 | 2026-12-23T05:07:33.033+00:00 | — |
| 2 | Ferrofin | stress | completed | 120.299 | 2026-12-23T05:11:06.256+00:00 | 2026-12-23T05:13:06.555+00:00 | — |
| 2 | Ferrofin | warmup-stress | completed | 30.290 | 2026-12-23T05:10:35.329+00:00 | 2026-12-23T05:11:05.619+00:00 | — |
| 2 | Ferrofin | drain-stress | completed | 30.177 | 2026-12-23T05:10:04.919+00:00 | 2026-12-23T05:10:35.096+00:00 | — |
| 2 | Ferrofin | isolation-shape-before | completed | 0.167 | 2026-12-23T05:02:52.189+00:00 | 2026-12-23T05:02:52.355+00:00 | — |
| 2 | Ferrofin | isolation-shape-after | completed | 0.158 | 2026-12-23T05:03:06.592+00:00 | 2026-12-23T05:03:06.750+00:00 | — |
| 2 | Ferrofin | isolation-coldstart-before | completed | 0.151 | 2026-12-23T05:03:06.785+00:00 | 2026-12-23T05:03:06.936+00:00 | — |
| 2 | Ferrofin | isolation-coldstart-after | completed | 0.153 | 2026-12-23T05:04:00.424+00:00 | 2026-12-23T05:04:00.577+00:00 | — |
| 2 | Ferrofin | isolation-warmup-unloaded-before | completed | 0.151 | 2026-12-23T05:04:30.963+00:00 | 2026-12-23T05:04:31.114+00:00 | — |
| 2 | Ferrofin | isolation-warmup-unloaded-after | completed | 0.154 | 2026-12-23T05:05:01.480+00:00 | 2026-12-23T05:05:01.634+00:00 | — |
| 2 | Ferrofin | isolation-unloaded-before | completed | 0.153 | 2026-12-23T05:05:01.668+00:00 | 2026-12-23T05:05:01.820+00:00 | — |
| 2 | Ferrofin | isolation-unloaded-after | completed | 0.154 | 2026-12-23T05:07:02.662+00:00 | 2026-12-23T05:07:02.817+00:00 | — |
| 2 | Ferrofin | isolation-warmup-loaded-before | completed | 0.154 | 2026-12-23T05:07:33.070+00:00 | 2026-12-23T05:07:33.224+00:00 | — |
| 2 | Ferrofin | isolation-warmup-loaded-after | completed | 0.152 | 2026-12-23T05:08:03.593+00:00 | 2026-12-23T05:08:03.744+00:00 | — |
| 2 | Ferrofin | isolation-loaded-before | completed | 0.149 | 2026-12-23T05:08:03.778+00:00 | 2026-12-23T05:08:03.927+00:00 | — |
| 2 | Ferrofin | isolation-loaded-after | completed | 0.152 | 2026-12-23T05:10:04.733+00:00 | 2026-12-23T05:10:04.885+00:00 | — |
| 2 | Ferrofin | isolation-warmup-stress-before | completed | 0.156 | 2026-12-23T05:10:35.135+00:00 | 2026-12-23T05:10:35.291+00:00 | — |
| 2 | Ferrofin | isolation-warmup-stress-after | completed | 0.157 | 2026-12-23T05:11:05.658+00:00 | 2026-12-23T05:11:05.815+00:00 | — |
| 2 | Ferrofin | isolation-stress-before | completed | 0.154 | 2026-12-23T05:11:05.853+00:00 | 2026-12-23T05:11:06.008+00:00 | — |
| 2 | Ferrofin | isolation-stress-after | completed | 0.161 | 2026-12-23T05:13:06.838+00:00 | 2026-12-23T05:13:06.999+00:00 | — |
| 2 | Ferrofin | isolation-ttfs-before | completed | 0.163 | 2026-12-23T05:14:37.802+00:00 | 2026-12-23T05:14:37.965+00:00 | — |
| 2 | Ferrofin | isolation-ttfs-after | completed | 0.154 | 2026-12-23T05:15:26.081+00:00 | 2026-12-23T05:15:26.236+00:00 | — |
| 3 | Jellyfin 12.4.0 | startup | completed | 8.344 | 2026-12-23T05:15:39.296+00:00 | 2026-12-23T05:15:47.640+00:00 | — |
| 3 | Jellyfin 12.4.0 | startup-drain | completed | 30.197 | 2026-12-23T05:15:47.678+00:00 | 2026-12-23T05:16:17.875+00:00 | — |
| 3 | Jellyfin 12.4.0 | cleanup | completed | 0.423 | 2026-12-23T05:29:35.198+00:00 | 2026-12-23T05:29:35.621+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-setup | completed | 1.645 | 2026-12-23T05:16:17.922+00:00 | 2026-12-23T05:16:19.568+00:00 | — |
| 3 | Jellyfin 12.4.0 | counts | completed | 2.280 | 2026-12-23T05:16:19.605+00:00 | 2026-12-23T05:16:21.885+00:00 | — |
| 3 | Jellyfin 12.4.0 | shape | completed | 33.104 | 2026-12-23T05:16:22.311+00:00 | 2026-12-23T05:16:55.415+00:00 | — |
| 3 | Jellyfin 12.4.0 | coldstart | completed | 69.556 | 2026-12-23T05:16:56.138+00:00 | 2026-12-23T05:18:05.694+00:00 | — |
| 3 | Jellyfin 12.4.0 | ttfs | completed | 48.766 | 2026-12-23T05:28:46.039+00:00 | 2026-12-23T05:29:34.805+00:00 | — |
| 3 | Jellyfin 12.4.0 | unloaded | completed | 120.291 | 2026-12-23T05:19:08.454+00:00 | 2026-12-23T05:21:08.745+00:00 | — |
| 3 | Jellyfin 12.4.0 | warmup-unloaded | completed | 30.276 | 2026-12-23T05:18:37.226+00:00 | 2026-12-23T05:19:07.502+00:00 | — |
| 3 | Jellyfin 12.4.0 | drain-unloaded | completed | 30.202 | 2026-12-23T05:18:06.581+00:00 | 2026-12-23T05:18:36.783+00:00 | — |
| 3 | Jellyfin 12.4.0 | sampler | completed | 639.186 | 2026-12-23T05:18:06.447+00:00 | 2026-12-23T05:28:45.633+00:00 | — |
| 3 | Jellyfin 12.4.0 | steady | completed | 60.037 | 2026-12-23T05:27:45.138+00:00 | 2026-12-23T05:28:45.175+00:00 | — |
| 3 | Jellyfin 12.4.0 | drain-steady | completed | 30.182 | 2026-12-23T05:27:14.917+00:00 | 2026-12-23T05:27:45.099+00:00 | — |
| 3 | Jellyfin 12.4.0 | loaded | completed | 120.344 | 2026-12-23T05:22:11.205+00:00 | 2026-12-23T05:24:11.549+00:00 | — |
| 3 | Jellyfin 12.4.0 | warmup-loaded | completed | 30.360 | 2026-12-23T05:21:39.930+00:00 | 2026-12-23T05:22:10.291+00:00 | — |
| 3 | Jellyfin 12.4.0 | drain-loaded | completed | 30.187 | 2026-12-23T05:21:09.369+00:00 | 2026-12-23T05:21:39.556+00:00 | — |
| 3 | Jellyfin 12.4.0 | stress | completed | 120.328 | 2026-12-23T05:25:13.957+00:00 | 2026-12-23T05:27:14.286+00:00 | — |
| 3 | Jellyfin 12.4.0 | warmup-stress | completed | 30.277 | 2026-12-23T05:24:42.750+00:00 | 2026-12-23T05:25:13.027+00:00 | — |
| 3 | Jellyfin 12.4.0 | drain-stress | completed | 30.194 | 2026-12-23T05:24:12.168+00:00 | 2026-12-23T05:24:42.362+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-shape-before | completed | 0.359 | 2026-12-23T05:16:21.917+00:00 | 2026-12-23T05:16:22.276+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-shape-after | completed | 0.304 | 2026-12-23T05:16:55.452+00:00 | 2026-12-23T05:16:55.755+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-coldstart-before | completed | 0.306 | 2026-12-23T05:16:55.792+00:00 | 2026-12-23T05:16:56.098+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-coldstart-after | completed | 0.683 | 2026-12-23T05:18:05.730+00:00 | 2026-12-23T05:18:06.413+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-warmup-unloaded-before | completed | 0.362 | 2026-12-23T05:18:36.824+00:00 | 2026-12-23T05:18:37.186+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-warmup-unloaded-after | completed | 0.309 | 2026-12-23T05:19:07.539+00:00 | 2026-12-23T05:19:07.848+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-unloaded-before | completed | 0.322 | 2026-12-23T05:19:07.883+00:00 | 2026-12-23T05:19:08.205+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-unloaded-after | completed | 0.307 | 2026-12-23T05:21:09.025+00:00 | 2026-12-23T05:21:09.332+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-warmup-loaded-before | completed | 0.302 | 2026-12-23T05:21:39.592+00:00 | 2026-12-23T05:21:39.894+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-warmup-loaded-after | completed | 0.298 | 2026-12-23T05:22:10.326+00:00 | 2026-12-23T05:22:10.624+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-loaded-before | completed | 0.303 | 2026-12-23T05:22:10.659+00:00 | 2026-12-23T05:22:10.961+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-loaded-after | completed | 0.304 | 2026-12-23T05:24:11.827+00:00 | 2026-12-23T05:24:12.131+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-warmup-stress-before | completed | 0.314 | 2026-12-23T05:24:42.400+00:00 | 2026-12-23T05:24:42.714+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-warmup-stress-after | completed | 0.313 | 2026-12-23T05:25:13.066+00:00 | 2026-12-23T05:25:13.378+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-stress-before | completed | 0.299 | 2026-12-23T05:25:13.415+00:00 | 2026-12-23T05:25:13.713+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-stress-after | completed | 0.317 | 2026-12-23T05:27:14.561+00:00 | 2026-12-23T05:27:14.878+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-ttfs-before | completed | 0.328 | 2026-12-23T05:28:45.672+00:00 | 2026-12-23T05:28:46.000+00:00 | — |
| 3 | Jellyfin 12.4.0 | isolation-ttfs-after | completed | 0.317 | 2026-12-23T05:29:34.844+00:00 | 2026-12-23T05:29:35.160+00:00 | — |
| 3 | Ferrofin | startup | completed | 11.512 | 2026-12-23T05:29:36.584+00:00 | 2026-12-23T05:29:48.096+00:00 | — |
| 3 | Ferrofin | startup-drain | completed | 30.175 | 2026-12-23T05:29:48.133+00:00 | 2026-12-23T05:30:18.308+00:00 | — |
| 3 | Ferrofin | cleanup | completed | 0.422 | 2026-12-23T05:42:53.514+00:00 | 2026-12-23T05:42:53.936+00:00 | — |
| 3 | Ferrofin | isolation-setup | completed | 0.297 | 2026-12-23T05:30:18.357+00:00 | 2026-12-23T05:30:18.653+00:00 | — |
| 3 | Ferrofin | counts | completed | 0.590 | 2026-12-23T05:30:18.692+00:00 | 2026-12-23T05:30:19.281+00:00 | — |
| 3 | Ferrofin | shape | completed | 14.053 | 2026-12-23T05:30:19.505+00:00 | 2026-12-23T05:30:33.558+00:00 | — |
| 3 | Ferrofin | coldstart | completed | 53.610 | 2026-12-23T05:30:33.979+00:00 | 2026-12-23T05:31:27.589+00:00 | — |
| 3 | Ferrofin | ttfs | completed | 48.051 | 2026-12-23T05:42:05.238+00:00 | 2026-12-23T05:42:53.288+00:00 | — |
| 3 | Ferrofin | unloaded | completed | 120.313 | 2026-12-23T05:32:29.314+00:00 | 2026-12-23T05:34:29.627+00:00 | — |
| 3 | Ferrofin | warmup-unloaded | completed | 30.323 | 2026-12-23T05:31:58.356+00:00 | 2026-12-23T05:32:28.679+00:00 | — |
| 3 | Ferrofin | drain-unloaded | completed | 30.182 | 2026-12-23T05:31:27.952+00:00 | 2026-12-23T05:31:58.134+00:00 | — |
| 3 | Ferrofin | sampler | completed | 637.183 | 2026-12-23T05:31:27.817+00:00 | 2026-12-23T05:42:05.000+00:00 | — |
| 3 | Ferrofin | steady | completed | 60.034 | 2026-12-23T05:41:04.507+00:00 | 2026-12-23T05:42:04.541+00:00 | — |
| 3 | Ferrofin | drain-steady | completed | 30.176 | 2026-12-23T05:40:34.293+00:00 | 2026-12-23T05:41:04.469+00:00 | — |
| 3 | Ferrofin | loaded | completed | 120.320 | 2026-12-23T05:35:31.394+00:00 | 2026-12-23T05:37:31.715+00:00 | — |
| 3 | Ferrofin | warmup-loaded | completed | 30.286 | 2026-12-23T05:35:00.494+00:00 | 2026-12-23T05:35:30.780+00:00 | — |
| 3 | Ferrofin | drain-loaded | completed | 30.180 | 2026-12-23T05:34:30.094+00:00 | 2026-12-23T05:35:00.274+00:00 | — |
| 3 | Ferrofin | stress | completed | 120.308 | 2026-12-23T05:38:33.511+00:00 | 2026-12-23T05:40:33.819+00:00 | — |
| 3 | Ferrofin | warmup-stress | completed | 30.286 | 2026-12-23T05:38:02.598+00:00 | 2026-12-23T05:38:32.883+00:00 | — |
| 3 | Ferrofin | drain-stress | completed | 30.183 | 2026-12-23T05:37:32.187+00:00 | 2026-12-23T05:38:02.371+00:00 | — |
| 3 | Ferrofin | isolation-shape-before | completed | 0.151 | 2026-12-23T05:30:19.317+00:00 | 2026-12-23T05:30:19.468+00:00 | — |
| 3 | Ferrofin | isolation-shape-after | completed | 0.153 | 2026-12-23T05:30:33.599+00:00 | 2026-12-23T05:30:33.752+00:00 | — |
| 3 | Ferrofin | isolation-coldstart-before | completed | 0.155 | 2026-12-23T05:30:33.787+00:00 | 2026-12-23T05:30:33.942+00:00 | — |
| 3 | Ferrofin | isolation-coldstart-after | completed | 0.156 | 2026-12-23T05:31:27.626+00:00 | 2026-12-23T05:31:27.782+00:00 | — |
| 3 | Ferrofin | isolation-warmup-unloaded-before | completed | 0.151 | 2026-12-23T05:31:58.170+00:00 | 2026-12-23T05:31:58.321+00:00 | — |
| 3 | Ferrofin | isolation-warmup-unloaded-after | completed | 0.161 | 2026-12-23T05:32:28.717+00:00 | 2026-12-23T05:32:28.878+00:00 | — |
| 3 | Ferrofin | isolation-unloaded-before | completed | 0.152 | 2026-12-23T05:32:28.917+00:00 | 2026-12-23T05:32:29.070+00:00 | — |
| 3 | Ferrofin | isolation-unloaded-after | completed | 0.152 | 2026-12-23T05:34:29.907+00:00 | 2026-12-23T05:34:30.060+00:00 | — |
| 3 | Ferrofin | isolation-warmup-loaded-before | completed | 0.153 | 2026-12-23T05:35:00.309+00:00 | 2026-12-23T05:35:00.462+00:00 | — |
| 3 | Ferrofin | isolation-warmup-loaded-after | completed | 0.152 | 2026-12-23T05:35:30.815+00:00 | 2026-12-23T05:35:30.967+00:00 | — |
| 3 | Ferrofin | isolation-loaded-before | completed | 0.153 | 2026-12-23T05:35:30.999+00:00 | 2026-12-23T05:35:31.152+00:00 | — |
| 3 | Ferrofin | isolation-loaded-after | completed | 0.154 | 2026-12-23T05:37:31.994+00:00 | 2026-12-23T05:37:32.148+00:00 | — |
| 3 | Ferrofin | isolation-warmup-stress-before | completed | 0.153 | 2026-12-23T05:38:02.408+00:00 | 2026-12-23T05:38:02.561+00:00 | — |
| 3 | Ferrofin | isolation-warmup-stress-after | completed | 0.154 | 2026-12-23T05:38:32.920+00:00 | 2026-12-23T05:38:33.074+00:00 | — |
| 3 | Ferrofin | isolation-stress-before | completed | 0.157 | 2026-12-23T05:38:33.111+00:00 | 2026-12-23T05:38:33.268+00:00 | — |
| 3 | Ferrofin | isolation-stress-after | completed | 0.156 | 2026-12-23T05:40:34.101+00:00 | 2026-12-23T05:40:34.257+00:00 | — |
| 3 | Ferrofin | isolation-ttfs-before | completed | 0.164 | 2026-12-23T05:42:05.038+00:00 | 2026-12-23T05:42:05.202+00:00 | — |
| 3 | Ferrofin | isolation-ttfs-after | completed | 0.153 | 2026-12-23T05:42:53.324+00:00 | 2026-12-23T05:42:53.478+00:00 | — |

### Time to first screen

| | Jellyfin 12.4.0 | Ferrofin |
|---|---|---|
| cold start (restart → authenticated views; host caches retained) | 3326 ms (3317 ms–3349 ms) | 252 ms (243 ms–254 ms) — 13.2× faster |
| HLS first segment (forced transcode) | 430 ms (428 ms–430 ms) | 173 ms (173 ms–176 ms) — 2.5× faster |
| direct-play TTFB (1 MiB range) | 4.12 ms (4.03 ms–4.38 ms) | 0.61 ms (0.61 ms–0.68 ms) — 6.8× faster |

### Memory (anon, cache excluded, 100 ms samples)

| | Jellyfin 12.4.0 | Ferrofin |
|---|---|---|
| peak under load | 461 MiB (447 MiB–474 MiB) | 141 MiB (140 MiB–141 MiB) — 3.3× lighter |
| steady idle | 279 MiB (275 MiB–290 MiB) | 97.4 MiB (96.0 MiB–97.6 MiB) — 2.9× lighter |
| interference on the server's cores, p95 | 8% (8%–9%) | 9% (7%–9%) |
| interference, max single sample | 26% (24%–31%) | 29% (26%–41%) |
| max swap | 0.00 MiB | 0.00 MiB |

### Response shape vs Jellyfin 12.4.0 (supporting evidence, not the parity number)

**ferrofin**: 0 divergence(s) across 33 compared requests

---

## Reproduce the reports

Raw evidence stays outside the repository, under the gates' output root (`$FERROFIN_GATES_DIR/runs/`).
The README's numbers come from the same three runs, through `docs/results/v1.6.1/summary.json`.
Role credentials must not be published.

```sh
python3 gates/bench/report.py \
  "$FERROFIN_GATES_DIR"/runs/detached-b5537d736c06-20261222-2126/bench \
  "$FERROFIN_GATES_DIR"/runs/detached-b5537d736c06-20261222-2248/bench \
  "$FERROFIN_GATES_DIR"/runs/detached-b5537d736c06-20261222-2315/bench
```
