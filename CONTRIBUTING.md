# Contributing to Ferrofin

Thanks for your interest in Ferrofin — a from-scratch Rust implementation of the
Jellyfin server API. This guide covers how to build, test, and submit changes.

Ferrofin is **GPL-3.0-only** (it is a derivative of Jellyfin's GPL-3.0 server crates).
By contributing you agree your work is licensed under the same terms.

## Development setup

Rust workspace, edition 2024, toolchain pinned to **1.100.1** (stable — see
`rust-toolchain.toml`, which rustup honors automatically). The build also needs a C
compiler, **cmake**, **curl**, and on x86-64 **nasm**, for libjpeg-turbo:
`scripts/libjpeg-turbo.sh` downloads the official release it pins, checks its SHA-256 and builds
it into `scripts/libjpeg-turbo.sh.out/`, with its SIMD code or not at all, and
`.cargo/config.toml` points `turbojpeg-sys` at the result. Run it once per checkout, and again
when its pinned version moves (`cargo clean` leaves it alone); until then a build stops at
`turbojpeg-sys` with "Cannot canonicalize TURBOJPEG_LIB_DIR", under a line showing that
directory's path.

```bash
scripts/libjpeg-turbo.sh
cargo build --workspace
cargo run -p ferrofin-server -- --data-dir ./data --bind 127.0.0.1 --port 8096
```

On a fresh database the server seeds an admin user with no password (Jellyfin's default),
which the setup wizard at `/web` sets; `FERROFIN_ADMIN_PASSWORD` seeds one instead.
ffmpeg/ffprobe are auto-discovered on `$PATH`; without them only transcoding is disabled.

## Quality gates (CI enforces all of these)

```bash
cargo fmt --all --check
cargo clippy --all-targets --all-features -- -D warnings
cargo nextest run --workspace          # + cargo test --workspace --doc for doctests
scripts/postgres-suite.py --workspace  # the same tests on PostgreSQL; needs a server (below)
cargo deny --locked check              # advisories, licenses, bans, sources (deny.toml)
cargo deny --manifest-path examples/wasm-hello/Cargo.toml --locked check   # the same for the WASM guest
cargo machete apps crates              # declared but unused dependencies
scripts/check-workspace-deps.py        # every dependency through [workspace.dependencies]
cargo vet --locked                     # every crate audited or exempted (gates/supply-chain/)
scripts/third-party-notices.sh         # the license notices every artifact ships (about.toml; needs cargo-about)
```

Every `pub` item needs a `///` doc and pedantic clippy must pass (warnings are
errors in CI). Under `src/`, a module with children is a self-named `foo.rs`
beside `foo/`, never `foo/mod.rs` (clippy's `mod_module_files`). New code needs
tests: Ferrofin ports Jellyfin behavior faithfully, so where upstream ships
xUnit `[Theory]/[InlineData]` cases, transliterate them into `rstest` `#[case]`
tests — the C# expected values are the oracle.

**The parity record is part of done.** A change to a handler or a core path either
adds or updates the parity row it touches, after comparing that code against the
upstream Jellyfin C# at `UPSTREAM_TAG`, or says in the PR why the behaviour it touches
is unchanged. The row is the operation's `handlers::VERIFIED` row, or the
`handlers::VERIFIED_SUBSYSTEMS` row of a shared subsystem the change sits in (query
translation, DTO fields, user data, access filtering, images, paging and sort), which
operation rows reference through `refs`. A re-checked row leaves
`VERIFIED_AGAINST_EARLIER_PIN` (or `VERIFIED_SUBSYSTEMS_AGAINST_EARLIER_PIN`). Live
parity runs and benchmark shape checks are supporting evidence; they never add a row.

**Dependencies.** Declare a dependency once, in the root `[workspace.dependencies]`, and
reference it as `dep.workspace = true`; `scripts/check-workspace-deps.py` refuses an inline
version, and cargo-deny a workspace entry nothing uses. When `cargo deny` reports an
advisory, even one published after your change, upgrade the crate if a fixed version exists
(`cargo update -p <crate> --precise <version>`, or a manifest bump for a new major; for a
release younger than 7 days, see **Dependency cooldown** below). An advisory with no fix, or
one that does not reach Ferrofin's use of the crate, goes into `deny.toml`'s
`[advisories] ignore` with its reason, and leaves it once the crate is fixed.
The release workflow's `cargo audit bin` on the built binaries (`scripts/audit-bin.py`) applies
the same `[advisories]` rules and ignores, so an ignore entry names the advisory by its `id`.
A version yanked from crates.io fails `cargo deny` too: `cargo update -p <crate>` moves off
it, or a manifest bump when no compatible release is left. The WASM guest
(`examples/wasm-hello/`) has its own manifest and `Cargo.lock`, outside the workspace: fix a
finding there with `cargo update --manifest-path examples/wasm-hello/Cargo.toml -p <crate>`
or a bump in its `Cargo.toml`.
A new license is a compatibility decision against GPL-3.0-only, not a fix.

**Third-party notices.** Every artifact (the image, the `.deb`, the release archives, the AppImage) ships
`THIRD-PARTY-NOTICES.txt`, the license texts and copyright notices of the third-party code in the
binary, which `scripts/third-party-notices.sh` generates from `Cargo.lock` with cargo-about (at
the version `ci.yml` pins: `cargo install --locked --features cli cargo-about@<version>`). CI's
`dependencies` job runs it. `about.toml` holds the accepted licenses, `deny.toml`'s allow list in
the same order (a license added there is added here too), and clarifications: the crates whose
license file cargo-about cannot read, and the `-sys` crates that compile a vendored C library, so
that library's own license file is in the notices. When the script fails after a bump, a clarified
file changed: read the new one, and when its terms are unchanged, update its checksum (`sha256sum`
of the file). A clarification for a crate that left the graph fails it too: delete it. A new crate
that compiles C code into the binary needs a clarification adding that library's license file.
The template, `about.hbs`, also holds the notices of code cargo-about cannot see, written by hand:
libjpeg-turbo's, the `blurhash` crate's (a dev-dependency, whose encoder `blur_hash.rs` ports into
`ferrofin-drawing`), and those of the JavaScript editor files the JavaScript Injector settings page
vendors. `contrib/debian/copyright` lists the last two too. A refresh that brings other releases of
the editor files rewrites both files, and
`the_third_party_notices_name_the_vendored_editor_releases` fails until it does.
The image and the AppImage also carry jellyfin-web, whose build (`Dockerfile`, `ci/web.Dockerfile`)
adds its `LICENSE` and the address of its source, `SOURCE.txt`, to the directory they serve.
The AppImage also carries the notices of the AppImage runtime and the libraries linked into it, in
`contrib/appimage/RUNTIME-NOTICES.txt`, written by hand. Moving the runtime's pin in
`scripts/appimage.sh` updates it too, as that script's header says. The notices of its ffmpeg are in
`contrib/appimage/FFMPEG-NOTICES.txt`, which `scripts/ffmpeg-notices.sh` writes: run it when that pin moves.
`scripts/tests/appimage.bats` fails while either file names another release than the script pins.

**Dependency cooldown.** `.cargo/config.toml` holds Cargo's dependency cooldown:
`cargo update`, and resolving a newly added dependency, never pick a crate version published
less than 7 days ago, in the workspace and in the WASM guest, so a compromised release has a
week to be found and yanked first. `--locked` builds and `cargo install` are unaffected. A
version that young is refused when named with `--precise` and passed over otherwise, so an
advisory's fix, or the release that replaces a yanked one, is often out of reach. Take it on
purpose with the override on that one command:
`CARGO_RESOLVER_INCOMPATIBLE_PUBLISH_AGE=allow cargo update -p <crate> --precise <version>`
(add `--manifest-path examples/wasm-hello/Cargo.toml` for the WASM guest). Never set the
override on a full `cargo update`: it lifts the hold for every crate. Until that release is 7
days old, a plain update that includes the crate (a full `cargo update`, or `-p <crate>`)
moves it back to the newest older release and undoes the fix. For a direct dependency, also
raise its requirement to that version (in the root `[workspace.dependencies]`, or the guest's
own `Cargo.toml`), so such an update fails with `version … is too new` instead. That error
stops every full `cargo update` while any requirement names a release younger than the
window: update other crates with `-p` until it is 7 days old. A version taken with the
override still needs its cargo-vet audit or exemption (below).

**Audits (cargo-vet).** `cargo vet --locked` blocks merging (it is part of GitHub's required
`lint` check, and GitLab's `vet` job): every crate in `Cargo.lock` needs an audit or an
exemption in `gates/supply-chain/`. Normal and build dependencies need `safe-to-deploy`, dev-only
ones `safe-to-run` (cargo-vet's defaults). Run `cargo vet` from the repository root: the store's
path (`[workspace.metadata.vet]` in the root `Cargo.toml`) is relative, so from a crate directory it
fails with "store not found at gates/supply-chain". Audits are imported from the organisations
`gates/supply-chain/config.toml` names, or are Ferrofin's own in
`gates/supply-chain/audits.toml`. When your change adds a crate, moves one to a version nothing
covers, or makes a dev-only crate a normal dependency (it then needs `safe-to-deploy`), `cargo vet`
names it:

1. Run `cargo vet` without `--locked`. It fetches the imports again. When one of them now
   covers the version, commit the updated `gates/supply-chain/imports.lock`, after `cargo vet prune`
   has dropped any exemption the import replaces.
2. Otherwise audit it. A full audit reads `cargo vet inspect <crate> <version>` and is
   recorded with `cargo vet certify <crate> <version>`, which writes it to
   `gates/supply-chain/audits.toml`; `cargo vet prune` then drops the exemption it replaces. A delta
   audit reads `cargo vet diff <crate> <old> <new>` and is recorded with
   `cargo vet certify <crate> <old> <new>`. It builds on whatever covers `<old>`: when that
   is an exemption, the exemption stays as the delta's base (`prune` keeps it, and deleting it
   by hand turns the check red) until a full audit replaces it.
3. The workaround, when the version has no audit and the change cannot wait for one (a bump of
   a crate that is already exempted, an urgent security bump, an upstream that has not shipped
   a fix): exempt exactly that version, with notes naming the date, why, and what lifts it,
   then run `cargo vet prune`, which drops the exemption of the version it replaces. The PR's
   review checks it. Use `--criteria safe-to-run` for a dev-only crate.
   ```bash
   cargo vet add-exemption <crate> <version> --criteria safe-to-deploy \
     --notes "2026-11-20: <why it has no audit>; lifted by <the audit or release that replaces it>"
   ```
   `--locked` also refuses `gates/supply-chain/` files that are not in cargo-vet's own format: after
   a hand edit, run `cargo vet fmt`.

Never run `cargo vet regenerate exemptions` to make a change pass: it exempts whatever is
new. The exemptions without notes are the starting set, the crates no import covered when
Ferrofin adopted cargo-vet (2026-11); that list only shrinks. An advisory with no fixed
release stays a `deny.toml` ignore (above): it needs no vet entry unless the version changes
too. The vendored `vendor/icu_collator` (a `[patch.crates-io]` copy, `PATCHED.md`) is
audited as crates.io `icu_collator` at its version (`audit-as-crates-io` in
`gates/supply-chain/config.toml`): an audit or exemption covers the upstream code, and the patch
is Ferrofin's own code, reviewed in its PR.

**Coverage gate — ≥80% line coverage, per crate:**

```bash
crate=ferrofin-core   # the crate to gate
others=$(basename -a crates/*/ | grep -v "^$crate\$" | paste -sd'|')
cargo llvm-cov nextest -p "$crate" --fail-under-lines 80 --summary-only \
  --ignore-filename-regex "(crates/($others)|apps)/|crates/ferrofin-api/src/test_support\.rs"
```

This is CI's form: both pipelines run it per crate from `scripts/coverage-gate.sh`,
split into three parallel shards. `-p` alone still instruments the
crate's workspace dependencies, so a crate whose tests link another crate (e.g.
`ferrofin-wasm`'s scan tests link `ferrofin-core`) would count that crate's uncovered
source in its total; the regex leaves only the crate's own files. It also drops
`ferrofin-api`'s `src/test_support.rs`, the test doubles that crate compiles in for its
tests: scaffolding, not code under test, so it never counts toward the 80%.

For `ferrofin-db` CI adds a second run, of its PostgreSQL tests against a server, and
gates the two together. To do the same here, start one and name it in
`FERROFIN_TEST_DATABASE_URL`; `scripts/coverage-gate.sh rest` then measures it as CI does,
with the other crates of that shard.

CI also runs what `cargo nextest run --workspace` runs on PostgreSQL. To do the same for
one crate (`--workspace` takes all, and a test's name narrows it down):

```bash
docker run -d --name ferrofin-pg --memory 1g -p 127.0.0.1:15432:5432 \
  -e POSTGRES_PASSWORD=test postgres:17-alpine -c max_connections=300 -c fsync=off
FERROFIN_TEST_DATABASE_URL=postgres://postgres:test@127.0.0.1:15432/postgres \
  scripts/postgres-suite.py -p ferrofin-core
```

With the variable set, `test_db()`, `file_db()` and the tests' servers open PostgreSQL, so
set it for one command and do not export it: a plain `cargo nextest run` would fail in the
tests of SQLite. The script ignores the result of those, which `ci/postgres-sqlite-only.txt`
names, and fails for any other test that fails. Only a test of SQLite itself that the variable
still moves to PostgreSQL (a query plan, a start-up repair that PostgreSQL skips) goes on that
list, with its reason.

A test that cannot run without a server lives in a test binary named `postgres*` or in a
module named `postgres`: by that name the script counts them, and the coverage run picks
`ferrofin-db`'s. In an ordinary run it passes without testing anything.

SQL that is put together at run time is checked when a test runs it on SQLite. A debug build
panics when one of the server's has no PostgreSQL text ("no PostgreSQL text for …"). With
`FERROFIN_STATEMENT_LOG` naming a directory it also logs each statement there, and CI has
PostgreSQL prepare all of them with the types they bound and read.
`crates/ferrofin-db/tests/postgres_texts/run_time.rs` says how to do that here.

Gate each crate on its own; don't pass multiple `-p` flags to one run (that
checks the merged total and lets a weak crate hide behind a strong one).

The gate reads coverage data with the toolchain's own `llvm-profdata` and `llvm-cov`,
from the `llvm-tools-preview` component that `rust-toolchain.toml` (and `mise.toml`,
if you use mise) installs with the pinned Rust. If you set `LLVM_PROFDATA` or
`LLVM_COV`, point them at the toolchain's copies
(`$(rustc --print sysroot)/lib/rustlib/<host-triple>/bin/`): Rust's LLVM major
version moves with the toolchain, and a system `llvm-profdata` of another major
version fails with "raw profile version mismatch".

**Performance is measured per release, not per PR.** Body-diff correctness is not a
latency signal: a large slowdown can land "green." So every release is benchmarked
before it is tagged, and a regression blocks that release (see [`RELEASE.md`](RELEASE.md)).
A PR does not need a before/after. If it touches `ferrofin-core`, `ferrofin-db`,
`ferrofin-api`, or the query/repository/DTO paths, say so in the description so the
release run can be read against it.

The benchmark suite lives in [`gates/bench/`](gates/bench/README.md): rebuild `ferrofin:bench`, run
`gates/bench/run.sh`, and compare with `python3 gates/bench/report.py --serve`.
`gates/bench/run.sh --servers ferrofin --only loaded` on two builds is the cheap form when
chasing a regression. It is deliberately **not** a CI gate. Budget for the setup if you
run it: it needs `docker`, `k6`, `jq`, `taskset`, `curl` and `python3` (plus `ffmpeg`
with libx264/libx265, `ffprobe` and Python `Pillow` for the test data), the two Jellyfin
images must be pulled, the test data is generated locally and gitignored
(`gates/bench/testdata/build.sh`, ~20 min and ~17 GB), and a full run needs a quiet machine for
about forty minutes. `gates/bench/README.md` has the complete recipe.

> Green tests are necessary, not sufficient. When you touch a data, auth, or
> stateful path, **run the binary and exercise it over real HTTP** — several
> bugs here passed their tests and were only caught by hitting the server.

## Migrations and one-shot repairs

The Helm chart's default is a rolling update, so **a migration or a one-shot `FerrofinMeta`
repair runs while the previous version can still be writing the same database**, until the
new pod is ready ([what that means for operators](charts/ferrofin/README.md#upgrades-and-the-database)).
Nothing serializes the two: Ferrofin takes no lock across processes and sqlx's SQLite
migration lock is a no-op. Only SQLite's own file locks apply. Write for that:

- **A statement sees only the rows that exist when it runs.** The previous version can save
  a row in the old shape a moment later, and a one-shot never comes back for it. Keep the new
  code able to read the old shape, or normalise it on the next save, instead of assuming the
  data is converted. `MediaSegmentManager`'s `legacy_ids` keeps serving and clearing what `0037`
  moved, and scan saves keep doing what `sync_child_parent_names` did once.
- **The previous version's queries keep running against your schema.** Prefer additive changes.
  A dropped or renamed column, or a rebuilt table, fails what the old binary still asks for
  until its pod goes.
- **Keep write transactions short.** The other version waits for the write lock through its busy
  timeout (30 seconds, unless the operator set `db_busy_timeout_secs`), then its request fails.
- **Every write transaction takes the lock first** (`db.writer().begin_write()`; a test refuses
  `begin()` on the writer). A deferred one that reads before it writes fails at once with
  `SQLITE_BUSY_SNAPSHOT` if the previous version commits in between, whatever the busy timeout, and
  fails the boot.
- **Never answer this with a refusal or a process-long lock.** With `maxUnavailable: 0` the old
  pod stays until the new one is ready, so a new pod that waits for the old one to leave never
  starts. Boot-time safety checks need a fallback that cannot wedge a rollout, plus a warning.
- **A repair works on both databases**, or the pull request says why its data cannot exist on
  PostgreSQL. In `adoption_repairs.rs` that is `once` for one that runs on both, and
  `once_on_sqlite` for one that only leaves its marker on PostgreSQL. When one of those fails or
  stops short, it ends the start or clears `converted` in `state.rs`: `database copy` takes a
  database only once a start of the same release has got through them all.
- **A repair added after v1.7.0 runs on both databases**: PostgreSQL restores a backup that any
  release from v1.7.0 on made on SQLite, so rows from before the repair get there.
- **Say so in the pull request's [upgrade note](#upgrade-notes)** when a migration or repair is
  heavy, or when rows written during the overlap stay wrong, so Kubernetes users know to
  [stop the old pod first](docs/UPGRADING.md#kubernetes-stop-the-old-pod-first-for-heavy-migrations).

Nothing tests two versions running against one database at the same time, so a review is the
only check on this.

### Both databases: every schema change is two files

SQLite migrations are in `crates/ferrofin-db/migrations/`, PostgreSQL ones in
`migrations-postgres/` beside it. The PostgreSQL chain starts with `0064_baseline.sql`, which
creates what the SQLite chain up to `0064` leaves. From there on:

- **A migration has a file of the same number in both** (`tests/migration_versions.rs`). Where
  one database needs no change, its file is a comment that says why. A PostgreSQL file without
  SQL is also listed in the test with its reason. Where the SQLite file calls a Rust function
  (`ferrofin_sort_name`, …) or a Rust step follows it, do that work in Rust from
  `postgres::schema::migrate`.
- **Both leave the same schema.** `tests/postgres_schema.rs` compares them, and has lists for the
  differences below. On PostgreSQL:
  - a column has the type of the Rust field that reads it: `i64` is `BIGINT`, `i32` `INTEGER`,
    `bool` `BOOLEAN`, `f64` `DOUBLE PRECISION`, `Vec<u8>` `BYTEA`, and everything else, GUIDs and
    dates included, `TEXT COLLATE "C"`. The comparison cannot see a wrong integer type; reading a
    row does (`tests/postgres_entities.rs`);
  - an index column is `NULLS FIRST`, or `DESC NULLS LAST`, and a foreign key is `DEFERRABLE`;
  - the index on an item's path is an SP-GiST index, which has no order: a btree takes no path
    of more than about 2,700 bytes;
  - a table whose rows are read in `rowid` order gets a `"FerrofinSeq"` column;
  - a value that SQLite computes with a Rust function while it reads is stored in a column of its
    own, which every writer fills: `"CleanTitle"` and `"CleanGenres"` of the guide
    (`src/live_tv_clean.rs`);
  - no name is longer than 63 bytes: a longer index name is shortened.
- **A row that a migration inserts is also listed in `postgres::schema::SEEDED_ROWS`.** A database
  with any other row in it does not count as new.
- **A released file of either is never edited, comments included** (`tests/migration_immutability.rs`
  pins both and says how to add a line).
- **On PostgreSQL, a statement that waits for a table's lock stops every later query on that
  table, reads too.** So it gives up after a few seconds, its migration is rolled back, and the
  boot tries again (`postgres/schema.rs` has the numbers). A migration keeps the locks it
  already has while it waits for the next one, so change one table per migration where you can.
  No file may start with `-- no-transaction`, so `CREATE INDEX CONCURRENTLY` is out.
- **Run the tests on PostgreSQL too** (`scripts/postgres-suite.py`, above): those that need a
  server pass without testing anything when there is none.

## Commits: Conventional Commits + sign-off

Commit messages follow [Conventional Commits](https://www.conventionalcommits.org)
— this drives the version bump (`scripts/version.sh`) and the release notes (`cliff.toml`).
There is no changelog file to edit: the notes are written from the commits and merged PRs
when a release is cut. Examples:

```
feat(sessions): remote-control bus-registered sockets
fix(router): merge repeated query params so array params don't 400
```

Types: `feat`, `fix`, `perf`, `refactor`, `docs`, `test`, `ci`, `build`, `chore`.
A breaking change adds `!` (`feat!:`) or a `BREAKING CHANGE:` footer.

Sign off every commit (Developer Certificate of Origin):

```bash
git commit -s
```

## Submitting changes

1. Pick the branch by what the change is:
   - **A bug fix for the version already released** (the latest `vX.Y.Z` tag): branch off
     and target `main`. `main` carries the released line and can ship patch releases
     (`vX.Y.Z+1`); its fixes are merged into the open release branch.
   - **A feature, or a fix to a feature that is not released yet:** branch off and target
     the current `release/vX.Y.Z` branch. Only one exists at a time; it becomes the next
     feature release.
2. Keep the change scoped; run the quality gates locally before pushing.
3. Open a pull request against that branch. CI runs fmt/clippy/tests + the coverage gate.
4. If you add or rename an HTTP route, keep the contract-superset test green
   (`crates/ferrofin-api/tests/contract_superset.rs`) — the registered route table
   must remain a superset of the vendored Jellyfin OpenAPI spec.
5. Write the pull request's upgrade note (below).

### Upgrade notes

A pull request does not edit `docs/UPGRADING.md`. It says in its description, on the
**Upgrade note** line of the template, what an operator has to do, or plan for, when they
upgrade to a release that contains it, in a line or two:

- a manual step, such as stopping the old pod first for a heavy migration or repair;
- something that stops working until they act, such as a script that now gets `403`;
- a one-time cost to plan for, such as every client downloading its artwork again.

Otherwise it writes `none`. A change that only behaves differently, with nothing to do, is
`none`: the release notes cover it. When a release is cut, its section of `docs/UPGRADING.md`
is written from these notes.

## Reporting bugs and security issues

Functional bugs: open an issue. Security vulnerabilities: **do not** open a public
issue — follow [SECURITY.md](SECURITY.md).
