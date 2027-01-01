# Releasing Ferrofin

Ferrofin ships three artifacts from this repo: the **server image**
(`ghcr.io/mangoleaf/ferrofin`), the **Helm chart** (`oci://ghcr.io/mangoleaf/ferrofin/charts/ferrofin`)
and **binary tarballs** (plus a `.deb` and an x86_64 AppImage) attached to the GitHub Release. Image and chart are versioned
**independently**. This is the operational checklist.

**GitHub is the source of truth.** Public releases are cut by the `Release` workflow in
`.github/workflows/release.yml`. The maintainer's homelab GitLab (`.gitlab-ci.yml`) runs
an internal copy of the same pipeline; its tags are never pushed to GitHub.

## The versioning model

**The git tag is the single source of truth for the version.** CI never edits
version files: the release version is injected at build time — into the image
via `SERVICE_VERSION` and into the chart via `helm package --version/--app-version`
— so the committed `Cargo.toml`/`Chart.yaml` versions stay as dev placeholders.
Never bump them for a release, and never push a hand-made tag: the workflow derives
the next version from Conventional Commits since the last tag and pushes the tag
itself (override its choice with the `force_version` input when needed).

## Tag scheme

| Tag | Triggers | Notes |
|---|---|---|
| `vX.Y.Z` | image `:vX.Y.Z` + `:latest`, GitHub Release (a draft until its notes are written) with binaries, chart `X.Y.Z` | Final release |
| `vX.Y.Z-rc.N` | image `:vX.Y.Z-rc.N` and binaries only | Pre-release; never moves `:latest`, no Release, no chart |
| `chart-vA.B.C` | chart `A.B.C` only | Chart-only fix (templates/values), no app change |

Each image tag is one multi-platform image: `linux/amd64` and `linux/arm64`.

SemVer: **breaking → major, feature → minor, fix → patch.** Release tags are annotated.
Note that `scripts/version.sh` never bumps to the next *major* on its own while the
major is `0`; use `force_version` for that.

## Cutting an app release `vX.Y.Z`

Pick the branch to release from:
- **Feature releases** (a new minor or major) are cut from the current `release/vX.Y.Z` branch.
  Only one exists at a time.
- **Patch releases** of the version already out (`vX.Y.Z+1`, bug fixes only) can be cut
  directly from `main`, which carries the released line.

Either way, the steps are the same; "the release branch" below means the branch you release
from.

1. **Ensure the branch is green** — the `CI` workflow (lint, tests, per-crate coverage gate,
   the `dependencies` supply-chain check, the `chart` lint) must have succeeded on the commit
   you are releasing; the workflow refuses otherwise, and re-runs `cargo deny check advisories`
   before it tags, so an advisory published, or a version yanked, since that CI run against a
   crate the workspace builds blocks the release too. `main` and `release/vX.Y.Z` get CI on
   every push, and the workflow reads that push run. The release PR (release branch → `main`)
   shows the same run's checks and runs no CI of its own.

   **libjpeg-turbo is checked by hand.** No advisory database covers the C library every build
   links (`scripts/libjpeg-turbo.sh` pins its release): its fixes, security fixes included, are
   announced in its change log only. Compare the pin with the newest release
   (`gh api repos/libjpeg-turbo/libjpeg-turbo/releases/latest --jq .tag_name`; the workflow's
   `release-advisories` job prints a warning when they differ). When a newer one is out, read
   its `ChangeLog.md` down to the pinned version: an entry that fixes compression,
   decompression or the TurboJPEG API (a CVE, an overrun, a hardening) moves the pin before
   the release, as the script's header describes; anything else can wait for the next one.

   **So is the AppImage runtime**, the small program at the head of the AppImage
   (`scripts/appimage.sh` pins its release). Compare the pin with the newest dated release: the same
   job prints a warning when they differ, and by hand it is
   `gh api 'repos/AppImage/type2-runtime/releases?per_page=100' --jq '.[].tag_name'` (its
   `releases/latest` answers `continuous`, which is rebuilt in place and never pinned). When a newer
   one is out, read what changed in it and in the libfuse and squashfuse it links; a security fix
   that reaches an AppImage of ours moves the pin before the release, as the script's header
   describes. `docs/SUPPLY_CHAIN.md` says which known advisories do not reach one.

   **And its ffmpeg**, Jellyfin's portable build of jellyfin-ffmpeg (the same script pins its release).
   The image and the `.deb` take the newest jellyfin-ffmpeg from Jellyfin's apt repository on their own;
   the AppImage keeps its pin. When the same job warns that a newer release of the same major version is
   out (by hand, `gh release list -R jellyfin/jellyfin-ffmpeg --exclude-pre-releases`), move the pin
   before the release, as the script's header describes.
2. **Freeze and measure the release branch.** PRs are not benchmarked individually, so this
   is the only performance gate.

   **Overview.** For a feature release, before the freeze, refresh the release PR's description
   (release branch → `main`; a patch release from `main` has no such PR) with a high-level overview of everything since the previous release: what changed by
   area, the scale, and the upgrade notes. The `github-release-overview` skill collects the
   commits and PRs and drafts it.

   **Upgrade notes.** Before the freeze, every release, patch releases included, gets its
   `## X.Y.Z` section in [`docs/UPGRADING.md`](docs/UPGRADING.md), written from the **Upgrade
   note** lines of the pull requests it contains: what an operator must do or plan for, grouped
   by who has to act or when, a line or two each, or "Nothing to do." when no pull request has
   one. It lands through a pull request into the branch you release from. The
   `github-release-overview` skill drafts it, for a patch release too, which has no overview.

   **Plugin contract.** Before the freeze, compare `crates/ferrofin-wasm/wit/ferrofin-plugin.wit`
   with the copy of its version in `crates/ferrofin-wasm/wit/<version>/`:
   - no copy: this release is the first to ship that version. Copy the file there without its
     "not released yet" line (dropped from both), and add it to `released_contracts_are_frozen`
     in `crates/ferrofin-wasm/tests/validator.rs`;
   - a difference: it may only add host functions or optional exports, since the released part
     never changes. Copy the file again and update its hash in that test.

   **Freeze.** From here until the tag exists, nothing merges into the release branch. If its
   head moves anyway, start again from step 1: the workflow tags the head at the time it
   runs.

   **Benchmark gate.** Compare the release commit against the previous Ferrofin release with
   the interleaved A/B gate in [`gates/bench/gate.py`](gates/bench/gate.py). The gate measures Ferrofin
   only; Jellyfin is not part of it.

   `vPREV`, here and below, is **the latest release of the minor line before the release** (owner
   decision 2026-10-29): v1.4.1 and v1.4.2 compare against the newest `v1.3.*` (v1.3.2), v1.5.0
   against the newest `v1.4.*`, and a `vX.0.0` against the newest release of major X-1, never against
   an earlier release of their own minor line. Every command below that takes it refuses any other
   image before it starts and names the right one ([`gates/bench/baseline.py`](gates/bench/baseline.py),
   from the checkout's tags: fetch them first). It knows the release from the `release/vX.Y.Z` branch;
   for a patch cut from `main`, or a checkout of the release commit that is detached, add
   `--release vX.Y.Z` to each `gate.py` command (`gates/run --release`, `make run-gates RELEASE=`):
   without either, a command takes it for work in progress and checks nothing.

   ```bash
   export FERROFIN_GATES_DIR=/srv/gates                    # the gates' output root: the corpus and every session (gates/lib.sh)
   docker build -t ferrofin:vX.Y.Z-rc .                    # the frozen release commit
   docker pull ghcr.io/mangoleaf/ferrofin:vPREV            # the previous release
   python3 gates/bench/gate.py ab ghcr.io/mangoleaf/ferrofin:vPREV ferrofin:vX.Y.Z-rc
   python3 gates/bench/gate.py scan ghcr.io/mangoleaf/ferrofin:vPREV ferrofin:vX.Y.Z-rc
   ```

   - **What it runs.** Six runs in the order previous, candidate, previous, candidate,
     previous, candidate (three adjacent pairs). Each is
     `gates/bench/run.sh --servers ferrofin --only shape,unloaded,loaded`. The driver retags
     `ferrofin:bench` before each run, checks that the run measured the intended image, and
     restores the tag at the end. A failed run stops the session. It is never retried: start
     a new session.
   - **Oracle pin.** A release is measured against the Jellyfin release its branch pins:
     `UPSTREAM_TAG`, the Jellyfin oracle, pinned by digest in
     `gates/bench/testdata/jellyfin-image.txt`. The pin is the latest Jellyfin release when the
     release branch is cut, and the branch keeps it to its release; the next release branch
     moves to the newest release (owner decision 2026-10-25). Before the first run the session
     reads the pin and refuses to start only when it cannot read it. It also looks up the latest
     Jellyfin release (network access to GitHub): a newer one, or a lookup that failed, is
     noted, never refused. The note is recorded with the oracle in `gate.json`,
     `verdict.json` and the report ("measured against Jellyfin v12.2, the release this branch
     pins; v12.3 is out").
   - **Wall time.** Not yet measured on the shared host. The fixed waits alone add up to
     8 minutes per run: four 30 s settles (after startup and before each window and the
     steady phase), two 30 s warm-ups with 120 s windows, and the 60 s steady window. Six
     runs therefore take at least 48 minutes, before boot and the shape pass. Each run also
     needs the server and client cores 90 % idle (`run.sh` refuses otherwise), so plan for a
     quiet hour. TODO: replace this estimate with the
     measured time of the first gate session (`time python3 gates/bench/gate.py ab …`).
   - **Output.** `$FERROFIN_GATES_DIR/runs/bench-gate-ab-<date>-<time>/` holds `verdict.json`, `report.md` and a
     self-contained `report.html` that opens from disk. Each candidate run's own `report.html`
     also lists the gated cells' verdicts, and `python3 gates/bench/report.py --serve 8097 "$FERROFIN_GATES_DIR/runs"`
     shows the session's runs on its Benchmark tab as `bench-gate-ab-<date>-<time>/01-a` … `06-b`.
     `gate.py ab` exits `1` when the gate blocks.
   - **Scan and migration.** `gate.py scan` runs the same six-run order with
     `gates/bench/scan.py` in place of `run.sh`: a full library scan of the bench corpus on an
     empty data dir, and the adoption boot of a fresh copy of its Jellyfin 10.11.8 database,
     each timed with its peak anon memory (`gates/bench/README.md`, "Scan and migration"). It
     needs the same idle cores and the same test data (at least 10,000 items), and reads and
     records the oracle pin the same way, although it never boots Jellyfin. A self-A/B
     of v1.3.2 took 20 minutes from start to report on the shared host. Output goes to
     `$FERROFIN_GATES_DIR/runs/bench-gate-scan-<date>-<time>/` with the same session files (`verdict.json`,
     `report.md`, `report.html`), and it exits `1` when it blocks. The report also splits each
     run's migration wall time into the migration chain, its largest migration and the rest of
     the boot, and each run's `scan.json` times every migration and boot step, so a stall can be
     told from a slower chain. Its runs hold `scan.json` and no `run.json`, so `report.py --serve` does not
     list them: open the session's `report.html` from disk.

   **Thresholds.** A cell regressed when the median of the candidate's runs exceeds the
   median of the previous release's runs by more than **both** thresholds of its row **and**
   the candidate was slower in at least 2 of the 3 pairs. *Improved* is the mirror image,
   and anything else is *within noise*. The table lives in [`gates/bench/gate.toml`](gates/bench/gate.toml),
   which the harness reads; the values below are copied from it:

   | Row | Measures | Relative | Absolute |
   |---|---|---:|---:|
   | `screens` | screen p50 | 15 % | 2 ms |
   | `endpoints` | endpoint p50 (the screens' endpoints, and each endpoint of the per-endpoint pass; the mean for one whose work is drawn at random) | 15 % | 0.5 ms |
   | `memory` | peak (under load) and steady idle anon memory; scan and migration peak anon | 25 % | 40 MiB |
   | `scan` | library-scan and adoption-migration wall time | 15 % | 1 s |
   | `ramp` | throughput ceiling (higher is better; *Throughput ceiling* below) | 15 % | 5 screens/s |
   | `soak` | one-hour anon-memory slope (not a median rule: see *Memory soak*) | limit 20 MiB/h | |

   A `[cells."…"]` entry in `gate.toml` overrides its row for a single cell. Change the table
   only by a reviewed commit, after re-measuring the noise floor with
   `python3 gates/bench/gate.py aa <image>` (six runs of one image; `gate.py scan-aa <image>` for
   the scan session's four cells), and keep this table in step with it. The `ramp` row has no
   A/A: its values are re-derived after the first two ramps (see *Throughput ceiling*).

   **What blocks.** A gated cell that *regressed*, or one that is *not comparable* because a
   side's evidence is flagged, a side has missing values, or the candidate's responses
   differ from the previous release's. Either blocks the release until it is fixed or the
   maintainer accepts it. Gated cells are the screen and endpoint p50s at the unloaded and
   loaded levels, plus peak and steady memory, all four cells of the scan session, the
   throughput ceiling of the ramp session below, which blocks whenever it is run, and the
   soak's `soak/slope` when the soak was run, and the per-endpoint pass's `gates/bench/screens.js`
   shapes and edge-case GETs (below). The stress level and the screens' endpoint cells whose
   medians are both under 1 ms are reported but never block, and so is every other endpoint of
   the per-endpoint pass.

   **Throughput ceiling.** Measure it in the same window as the gate. It is a separate
   session (output in `$FERROFIN_GATES_DIR/runs/bench-gate-ramp-<date>-<time>/`, with the same oracle-pin
   record and the same rule that a failed run stops the session):
   `python3 gates/bench/gate.py ramp ghcr.io/mangoleaf/ferrofin:vPREV ferrofin:vX.Y.Z-rc`
   ([`gates/bench/README.md`](gates/bench/README.md#throughput-ceiling-the-saturation-ramp)). Each run is
   `gates/bench/run.sh --servers ferrofin --only ramp`, which steps the loaded mix up from 25
   screens/s and reports the last rate whose worst-screen p95 stayed within 100 ms with no
   failed request and no dropped load-client iteration. The ceiling is judged by the `ramp`
   row on the same rule as the other cells, with higher being better: it regressed when the
   candidate's median ceiling is below the previous release's by more than 15 % **and** 5
   screens/s, in at least 2 of the 3 pairs. A ramp that ended on the load client, or found
   no passing step, cannot be judged and blocks like a regression. The one exception is a
   previous-release ramp that passed a step and then stopped on the load client at a rate its
   pair's candidate passed on the way to the cap: the same client cores held that rate for the
   candidate, so the pair is judged and can only find the candidate not worse (assuming both
   releases make the client send the same requests per screen, which the A/B session's shape
   pass checks).
   The thresholds are starting values, to be re-derived after the first two ramps.

   **Memory soak.** Anon memory that creeps up over hours is invisible in a two-minute window,
   so measure it separately, in the same window as the gate:
   `python3 gates/bench/gate.py soak ghcr.io/mangoleaf/ferrofin:vPREV ferrofin:vX.Y.Z-rc`
   ([`gates/bench/README.md`](gates/bench/README.md#memory-soak)). It runs the previous release and then the
   candidate back to back, one hour each at the loaded rate (`run.sh --only soak`), and fits a
   least-squares line through the anon samples after the first 10 minutes. The candidate
   *regressed* when its slope exceeds **20 MiB/h** (`[soak]` in
   [`gates/bench/gate.toml`](gates/bench/gate.toml)) and the previous release's does not; *improved* is
   the mirror image; anything else, including both over the limit, is *within noise*. A soak
   that left no slope cannot be judged, and a regressed one blocks, both like any other gated
   cell. It takes about two hours of a quiet host (two soaks of an hour each, plus startup
   and the settle and steady phases), so book it with the rest of the gate. The limit and the
   10 minutes are starting values, to be re-derived after two soaks.

   **Per-endpoint latency.** Every GET of the parity request catalogue, one endpoint at a time
   (`gates/bench/README.md`, "Per-endpoint latency"), in the same window as the gate:
   `python3 gates/bench/gate.py endpoints ghcr.io/mangoleaf/ferrofin:vPREV ferrofin:vX.Y.Z-rc`.
   Three interleaved pairs of `gates/bench/run.sh --servers ferrofin --only endpoints`; after one
   shared warm-up each endpoint gets 200 sequential requests or 10 s, whichever comes first.
   Each endpoint's p50 is judged by the `endpoints` row on the same rule as the other cells; an
   endpoint whose work is drawn at random (`RANDOM_DRAW` in `gates/bench/endpoints.py`) is judged on
   its mean instead, and the report marks it.
   Only the `gates/bench/screens.js` shapes and the parity edge-case GETs block: a regressed one, or
   one that cannot be judged because its answers differ between runs. Every other endpoint is
   reported; file a regression there as an issue. The oracle-pin record and the rule that a
   failed run stops the session are the same as the A/B's. Output goes to
   `$FERROFIN_GATES_DIR/runs/bench-gate-endpoints-<date>-<time>/`. **Wall time:** one
   Ferrofin run measured on the shared host took 77 minutes (a 50 s warm-up, then 4,551 s
   measuring, after the scan every Ferrofin boot does), so the six runs take about eight hours.
   Nearly all of it is the 1,836 parameter combinations of `gates/parity/requests/sweep/combos.jsonl`
   (4,302 s); the other 241 endpoints, the gated ones among them, took about 4 minutes.
   `ENDPOINT_SETS=gates/parity/requests/sweep/contract.jsonl,gates/parity/requests/sweep/screens.jsonl,gates/parity/requests/edge`
   leaves the combinations out. Whether the release session does that is still open: the
   owner decides.

   **PostgreSQL.** Every release that ships PostgreSQL also measures Ferrofin on it, on the candidate and in
   the same window as the gate:
   `FERROFIN_BENCH_IMAGE=ferrofin:vX.Y.Z-rc gates/bench/run.sh --servers ferrofin,ferrofin-postgres`
   ([`gates/bench/README.md`](gates/bench/README.md#ferrofin-on-postgresql)). The first such release makes one
   run: its numbers are recorded only (step 5) and block nothing. Every later release makes three runs, judged
   as SQLite's are. `gates/bench/gate.py` cannot judge `ferrofin-postgres` yet: it has to learn that before the
   second such release.

   **Run the publication inputs.** Every release publishes its results in the root README
   (step 6) from local runs of the release candidate's image, all of one commit: one full gates
   session, `make run-gates IMAGE=<candidate>` without `PREVIOUS=` (its adoption and parity gates give the README's
   adoption status and parity overview, and its benchmark is the first Jellyfin comparison), then
   two more `make run-bench IMAGE=<candidate>` sessions for the second and third comparison. They
   are publication inputs only: their numbers never decide a release, and parity is not a gate
   here. Keep the three session folders for step 6. Build `<candidate>` and run every one of these
   sessions, and the A/B gate, from a checkout of the frozen head: a result records the commit
   its harness checkout was at, not the image's, and step 6 publishes only results that
   record the tag's commit.
   On a branch whose `UPSTREAM_TAG` moved since the corpus was last prepared, prepare it for
   the new oracle first: `docker pull "$(cat gates/bench/testdata/jellyfin-image.txt)"`, move
   `$FERROFIN_GATES_DIR/fixtures/bench-testdata/jellyfin/` aside, and run
   `gates/bench/testdata/build.sh "$FERROFIN_GATES_DIR/fixtures/bench-testdata" --prepare-jellyfin`;
   until then every run with Jellyfin refuses to start ("Jellyfin preparation does not match").

   **Validate adoption.** The evidence is a green run of the `Adoption` workflow
   (`.github/workflows/adoption.yml`) on the frozen release commit. It builds the image from
   that commit and runs the full adoption validation in
   [`gates/adoption/README.md`](gates/adoption/README.md): `gates/adoption/run.sh` (eighteen paths, including the
   fresh-install 12.2, 12.3 and 12.4 rows and a 12.4 first run adopted into other directories) **and** the synthetic preservation matrix (fourteen paths; the
   seedless fresh-install rows are validated by `run.sh` alone), then the round-trip gate
   ([`gates/roundtrip/README.md`](gates/roundtrip/README.md)) over every route of `gates/roundtrip/routes.sh` on
   the same fixtures and image; a failing route (a missing fixture fails its route, never skips it) fails the
   workflow and blocks the release as an adoption failure does. Every push to `release/**` starts it; for a patch
   release from `main`, start it with **Actions → Adoption → Run workflow** on `main`. Keep
   the run's link for step 5. A manual run of the same commands is for debugging only and
   does not replace the CI run. An adoption failure is never waived; fix it, which means
   starting again from step 1. Dropping a Jellyfin
   version instead is also a code change: the adoption gate in
   `crates/ferrofin-db/src/database.rs` must refuse it, and versions that share a
   migration set go together.
3. **Actions → Release → Run workflow** on the branch you are releasing from. Leave `force_version` empty
   to accept the derived version, or set it to `vX.Y.Z`. The job pushes the annotated tag;
   it does **not** commit to the branch. A release branch merges back into `main` with a merge
   commit (never squash or rebase), so the release tag stays reachable from `main`.
4. The tag push re-triggers the workflow: `docker-image-arch` → `docker-image` → `helm-chart`,
   and beside it `binaries` → `appimage` → `audit-binaries` → `github-release` (which also waits for
   `docker-image`). `appimage` waits for `docker-image-arch` too: it takes the web client out of the
   amd64 image. `docker-image-arch` has one leg per platform, `linux/amd64` and
   `linux/arm64`, each on a runner of that architecture: a leg builds the image, audits its
   binary, pushes it by digest with no tag, and boots what it pushed (the amd64 leg also runs
   the upgrade check). `docker-image` then puts the tags on the two digests, after a dry run
   has shown that each tag would name both platforms. When a leg fails, `docker-image` is
   skipped: no image tag is published, `:latest` does not move, and neither chart nor Release
   follows. The other leg's untagged image stays in the registry, where nothing refers to it.
   If `docker-image` stops at "a platform's digest is missing" after only the failed leg was
   re-run, re-run all jobs.
   `scripts/audit-bin.py` runs `cargo audit bin`, under `deny.toml`'s advisory rules, on each
   platform's image binary before that image is pushed and on every archive and package before
   the Release is created. A vulnerability, a notice or yanked crate `deny.toml` denies, or a
   binary without its cargo-auditable record fails that check: in `docker-image-arch` that
   platform's image is not pushed and no tag, chart or Release follows; in `audit-binaries` only
   the Release is withheld, since the image and chart do not wait for it. Fix it as for a
   `cargo deny` advisory
   (CONTRIBUTING.md, "Dependencies") and release the next patch version: the tag stays. When
   it failed only because cargo-audit could not check for yanked crates, nothing was found
   wrong with the binaries: re-run the failed job, and if it fails the same way, read the
   cargo-audit lines in its log.
   Watch it finish, then verify (below). `github-release` creates the GitHub Release as a
   **draft** with git-cliff placeholder notes, so nobody sees them. It stays a draft, and
   `releases/latest` (what `docs/INSTALL.md` reads) keeps pointing at the previous release,
   until the notes are written and the Release is published: the `github-release-notes`
   skill collects every commit and merged PR since the previous final tag, drafts notes by
   area with each PR linked, and on approval edits the Release and publishes it. Do this
   after the verification below and before announcing the release.
   When `appimage`, which packs the x86_64 tarball's binary, the image's web client and jellyfin-ffmpeg,
   then starts the result and encodes a second of video with it, fails, the Release is created all the
   same, without an AppImage, and the placeholder notes start with a line saying so. To add it while
   the Release is still a draft, delete the draft first (`gh release delete vX.Y.Z`, which keeps the
   tag; copy its notes if they are already written), then re-run the failed job: `github-release` runs
   again after it and creates a new draft. Otherwise release without it, and keep that line in the real
   notes.
5. **Record the results** after the tag, so the record never moves the frozen head: attach
   the benchmark gate's `report.md` files (A/B, scan, endpoints, PostgreSQL and, when it was run, ramp) to the release
   PR (release branch → `main`), or to the GitHub Release for a patch release from `main`, and
   update the adoption test record in `gates/adoption/README.md` with the link to the green
   `Adoption` run from step 2.
   After a patch release from `main`, merge `main` into the open release branch so the fix
   is carried forward.
6. **Publish the results**, also after the tag ([`gates/README.md`](gates/README.md#publishing-the-results)).
   Choose the release's local results from step 2 (nothing is picked for you) and run

   ```bash
   make publish-results VERSION=vX.Y.Z SESSION=$FERROFIN_GATES_DIR/runs/<full session> \
     BENCH="$FERROFIN_GATES_DIR/runs/<full session>/bench $FERROFIN_GATES_DIR/runs/<bench session 2>/bench $FERROFIN_GATES_DIR/runs/<bench session 3>/bench" \
     AB=$FERROFIN_GATES_DIR/runs/bench-gate-ab-<date>-<time>
   ```

   `AB` is step 2's A/B gate session (its verdict cells give the release page's graph against the previous
   release). It writes `docs/results/vX.Y.Z/summary.json`, the graphs and the release's page
   (`README.md`) beside it and the README's Results block, and refuses runs of different commits, images, hosts or fixtures. Regenerate
   `docs/BENCHMARKS.md` from the same three runs: `python3 gates/bench/report.py <run> <run> <run>`
   prints the tables, which replace everything between the file's two rules; update the date,
   commit and run notes above the first rule to match. Commit all of it to the release PR
   (release branch → `main`), or to `main` for a patch release. CI's `benchmark-report` job fails
   when the block or the graphs differ from what the committed summary files give, so never edit
   them by hand.

   `publish.py summarise` refuses results whose recorded commit is not the one the tag names,
   and needs the tag in the local checkout (`git fetch github --tags`). When the release was
   re-cut after step 2's publication inputs ran, run them again on the tag's commit before
   publishing. Labelling the old commit's results with `MEASURED_BEFORE_TAG=1` is a last resort
   the owner agrees to.

The workflow needs the repository secret `RELEASE_TOKEN`: a fine-grained personal
access token for this repository with **Contents: read and write**. Tags pushed with the
default `GITHUB_TOKEN` do not trigger workflows, so without it the tag push publishes
nothing.

## Cutting a release candidate `vX.Y.Z-rc.N`

Run the workflow with `force_version = vX.Y.Z-rc.N`. Only the image and binaries are
built (no `:latest`, no Release, no chart). Bump `N` for each respin — never re-point an
existing rc tag.

## Cutting a chart-only release `chart-vA.B.C`

For template/values fixes with no app change:

1. `helm lint charts/ferrofin`, `bats charts/tests` and render-test with a real values file.
2. Run the workflow with `force_version = chart-vA.B.C`. CI publishes the chart only, at
   version `A.B.C`, leaving the app version untouched.

## Verifying a release

```bash
docker buildx imagetools inspect ghcr.io/mangoleaf/ferrofin:vX.Y.Z   # linux/amd64 and linux/arm64
docker pull ghcr.io/mangoleaf/ferrofin:vX.Y.Z
docker run --rm ghcr.io/mangoleaf/ferrofin:vX.Y.Z --version  # prints ferrofin-server vX.Y.Z
docker run --rm -p 8096:8096 ghcr.io/mangoleaf/ferrofin:vX.Y.Z &
curl -s localhost:8096/System/Info/Public | jq .Version      # the server answers; prints the Jellyfin version, not vX.Y.Z
helm pull oci://ghcr.io/mangoleaf/ferrofin/charts/ferrofin --version X.Y.Z
gh release list --limit 3 --json tagName,isDraft           # vX.Y.Z is a draft until published
gh release view vX.Y.Z --json assets -q '.assets[].name'    # tarballs, .deb, AppImage and its sources + checksums
gh release download vX.Y.Z -p '*.AppImage*' && sha256sum -c ./*.AppImage.sha256
chmod +x ./*.AppImage && ./*.AppImage --version             # prints ferrofin-server vX.Y.Z
```

`/System/Info/Public` reports the Jellyfin release Ferrofin emulates (`JELLYFIN_API_VERSION` in
`crates/ferrofin-api/src/openapi.rs`) as its `Version`, because clients gate on it; the image's
release is what `--version` prints.

The Release is a draft until its notes are written and it is published (step 4 above).
The GitLab mirror creates no Release: the GitHub Release is the only one.

## Not yet automated (do manually / add later)

- Image + chart signing (cosign) and SBOM generation.
- Artifact Hub listing for the chart.
- `release-x.y` maintenance branches — introduce only when a user pinned to an
  old minor needs a backported patch.
