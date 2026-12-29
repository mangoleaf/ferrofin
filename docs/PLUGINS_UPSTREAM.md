# Third-party plugin upstream tracking

One row per Jellyfin plugin ported into Ferrofin as a compiled-in extension
(`crates/ferrofin-extensions/`), and for OpenSubtitles, which the server registers as a
subtitle provider (`crates/ferrofin-providers/src/opensubtitles.rs`). This is the single
source of truth for *which upstream revision each port is based on*.

Syncing with upstream: clone the upstream repo, `git log <ported rev>..HEAD`, port each
behavioural change (or classify it as not-applicable / accepted divergence in the notes
below), then bump **Ported rev** and the matching asset pin.

Conventions:
- **Ported rev** — the upstream commit the Ferrofin implementation is faithful to.
  Bump it only after the delta is actually ported (or classified as
  not-applicable/accepted-divergence below).
- Dashboard-asset pins live in `crates/ferrofin-extensions/build.rs`
  (`*_REPO`/`*_REV` consts) and must be kept equal to **Ported rev**. OpenSubtitles' two
  page files have no build step and no `build.rs` pin: they are copied at **Ported rev**
  into `crates/ferrofin-providers/assets/plugins/`, so a bump copies them again.

| Plugin | Upstream repo | Ported rev | Upstream version | Status |
|---|---|---|---|---|
| Intro Skipper | https://github.com/intro-skipper/intro-skipper | `e29a760` | 12.0/prerelease (v12.0.8.0 + 21) | ported |
| File Transformation | https://github.com/IAmParadox27/jellyfin-plugin-file-transformation | `2dd4279` | 3.0.0.0 | ported |
| Merge Versions | https://github.com/danieladov/jellyfin-plugin-mergeversions | `49ae79e` | 12.0.1 | ported |
| LDAP-Auth | https://github.com/jellyfin/jellyfin-plugin-ldapauth | `d11c86a` | 24 | ported |
| JavaScript Injector | https://github.com/n00bcodr/Jellyfin-JavaScript-Injector | `1bfbce1` | 4.2.0.0 | ported |
| OpenSubtitles | https://github.com/jellyfin/jellyfin-plugin-opensubtitles | `3e1ea64` | 25 | ported |
| SmartLists | https://github.com/jyourstone/jellyfin-smartlists-plugin | `1572053` | 12.3.1.0 (tag `v12.3.1.0`) | ported, five follow-ups open (AGPL-3.0) |

Ferrofin's own extensions have no row, since they port nothing: Ferrofin Settings, and Single
Sign-On, which is not the community SSO-Auth plugin (its own id and routes). Single Sign-On's
routes in `handlers::PLUGIN_ROUTES` (`/sso/admin/oidc/providers`,
`/sso/admin/oidc/providers/{provider}`, `/sso/oidc/{provider}/start`,
`/sso/oidc/{provider}/callback`, `/sso/oidc/exchange`, `/sso/quickconnect`, `/sso/link`, `/sso/links`,
`/sso/links/{provider}`, `/sso/oidc/{provider}/link` and `/sso/admin/links`) have no upstream to
compare with.

## Per-plugin notes

### Intro Skipper
- Ferrofin files:
  - the extension: `crates/ferrofin-extensions/src/intro_skipper.rs` (tasks,
    config, caches, the analysis seam) and `intro_skipper/` —
    `queue.rs` (`QueueManager`), `engine.rs` (`BaseItemAnalyzerTask`,
    `ChromaprintAnalyzer`, `TimeAdjustmentHelper`), `chapter_analyzer.rs`,
    `black_frame.rs` (`BlackFrameAnalyzer`, the legacy analyzer, and
    recaps), `subtitle_analyzer.rs` (`SubtitleAnalyzer`,
    `SubtitleSidecarFiles`), `keyframe_analyzer.rs`
    (`Analyzers/Credits/KeyframeAnalyzer`), `keyframe_scan.rs`
    (`KeyframeScan`, `KeyframeVisualTraits`, `CardRunFinder`, `CutStart`,
    `BlackFrameThresholdHelper`), `credits_combiner.rs`
    (`CreditsCandidateCombiner`), `credits_pass.rs`
    (`Analyzers/Credits/CreditsPass`), `automatic.rs`
    (`Entrypoint`, and the passes the queue runs), `scheduler.rs`
    (`AnalysisScheduler`), `config_hash.rs` (`ConfigHasher`), `platform.rs`
    (`Helper/OperatingSystem`), test data `testdata/`;
  - processes: `crates/ferrofin-extensions/src/ffmpeg.rs` (`FFmpegService`,
    `FFmpegOutputParser`), `ffmpeg/pages.rs` (`RawPageReader`, `PageFacts`),
    `ffmpeg/hardware.rs` (hardware decode), `ffmpeg/chapters.rs` (embedded
    chapters), `ffmpeg/subtitles.rs` (`ExtractSubtitleCuesAsync`,
    `SubtitleLanguageSelection`, the .NET neutral-culture table
    `ffmpeg/neutral_cultures.tsv`), `fingerprint.rs` (Chromaprint);
  - paged library reads: `crates/ferrofin-extensions/src/library_pages.rs`
    (shared with Merge Versions);
  - storage: `crates/ferrofin-core/src/intro_skipper_repository.rs`, migrations
    `0036`–`0038`, `0057`, `0058`, `0059` and `0064` (`Ferrofin*` tables), the seam
    `crates/ferrofin-traits/src/intro_skipper.rs` and its segment editor's
    changes `intro_skipper/editing.rs`;
  - routes: `crates/ferrofin-api/src/handlers/intro_skipper.rs`, the
    first-episode filter in `handlers/media_segments.rs`; tests
    `crates/ferrofin-api/tests/intro_skipper_handlers.rs`;
  - vendored assets `crates/ferrofin-extensions/assets/introskipper/`.
- Ported: the segment store and its routes, the queue, incremental analysis
  under `ConfigHasher`, settled-season reanalysis, every analyzer (Chromaprint,
  chapters, black frames, credit scenes, recaps, anime previews), silence and
  keyframe snapping, `ProbeAudioDuration`, `ProcessPriority`/`ProcessThreads`,
  the detection cache, the Clean Intro Skipper Cache task, automatic analysis
  (`Entrypoint`), `MediaSegmentsFirstEpisodeFilter`, the task identities and the
  support bundle. The upstream xUnit suites are transliterated beside the code
  they test.
- Ported from `12.0`, the branch the port re-based on (owner decision D5),
  at `e29a760`:
  - the settings page: 12.0's dashboard, built from `web/` by vite at the pin
    into `configPage.html`, `introskipper.js` and `introskipper.css` (`build.rs`;
    the web commits from `b2ca3f9` through `ee27124`, PR 1004, PR 1005,
    PR 1010, PR 1077 and PR 1095 among them). Every route it calls is served
    and every setting it edits is a member of the configuration. The episode
    list's toggle is the one `db09359` inverted: on serves the item's segments.
    Like upstream's page, it
    has no field for `UseLegacyBlackFrameAnalyzer` (it shows the legacy or the
    keyframe analyzer's settings by it) and edits the two subtitle detection
    switches per season only, reading `EnableSubtitleRecapDetection` and
    `EnableSubtitlePreviewDetection` as a season's inherited value; those are
    set through `POST /Plugins/{id}/Configuration` or adopted from
    `IntroSkipper.xml`, as on Jellyfin;
  - the analysis hash model (`2c676a2` PR 948's hash and queue parts, `6dd8c2e`
    PR 965, `9080fbc` PR 1163, `36faf99` PR 1208): `AnalyzeAgain` is gone and
    each episode's per-mode record alone decides (`AnalyzedItems`, migration
    `0064`, which moves the season states' analysed lists, hashes and file
    versions into it), with 12.0's Credits (`v3`,
    `minRegion`) and Preview (`v2`, `animePreview`) inputs, action `None`
    recorded, an empty hash read as never analysed, Chromaprint availability
    invalidating upward only, the queue reasons logged, and the Silence and
    BlackInterval cache keys. Credits' `pct` and `minRegion` hold the
    defaults' literals (`9696ff5` PR 1102): the credits window is the last
    `MaximumCreditsDuration` seconds and Chromaprint's credits minimum is
    `MinimumCreditsDuration`, so neither setting reruns Credits. 12.0's later
    hash changes arrive with the features they describe: the credits pass
    (`prefer` frozen at `False`, `bfchap` read only under the legacy
    analyzer, `bflegacy`/`bfVersion=3`, the chapter enhancement and preview
    chapter tokens), Recap's sting end token, subtitles and the newer
    detection-cache versions (the per-mode playback offsets came with the
    playback settings, the season overrides with the season phase, below);
  - the credits window is the last `MaximumCreditsDuration` seconds, without
    `AnalysisPercent`'s share or a `60 *` (`1ead5ff`, PR 885); the recap
    black-frame scan reports every frame (`amount=0`) and keeps those at least
    `BlackFrameMinimumPercentage` lifted by the window's own darkness
    (`NormalizeThreshold`), for the chapter and the Chromaprint recaps alike
    (`0ad3fc5` PR 819, `9d2cee0` PR 873), with Recap's `v3` hash and
    `|amount=0` in the recap black-frame cache key;
  - each ffmpeg filter scan names its `blackframe`, `showinfo` or `metadata`
    instance with a token drawn per scan and reads only that instance's lines,
    and `blackdetect` intervals are clipped to the probed range, in media time,
    when read (`d920687`, `abca8ef`). A file's tags, which ffmpeg prints raw,
    can then forge no black frame, keyframe or keyframe visual, nor an interval
    outside the range. `silencedetect` and `blackdetect` log under their class
    names in jellyfin-ffmpeg 7.1.3, so upstream names neither, and neither does
    Ferrofin. The cut decode names its `metadata` instance the same way
    (`abca8ef`);
  - the keyframe credits analyzer, the default for every install (`300a240`
    PR 907, `0f6869b`): `UseLegacyBlackFrameAnalyzer` opts back to the legacy
    `BlackFrameAnalyzer`, and `10.11`'s `UseAlternativeBlackFrameAnalyzer` is
    not carried over (owner decision D6, 2026-12-16), in a stored
    configuration, the settings adoption or the export. One keyframe scan
    pipes every keyframe from the credits window's start to the end of the
    file as raw `yuv420p`, measured into pages as `blackframe` and
    `signalstats` report them (`d77a08d` PR 1171; an HEVC scan that breaks the
    pipe's protocol runs once more without Dolby Vision metadata, `ffee1d0`
    PR 1210), cached once per episode under `cache|v2|KeyframePage` and
    clipped to the window when read. The black-frame rules read that one scan
    (`0012344` PR 1152, `0a70f94` PR 1143): scenes with density gating and
    `blackdetect` recovery, the dark grey lead-in, the lettering gate, the
    roll end, every verified scene a candidate, the cut start between two
    keyframes (decoded in software, cached under `cache|v1|Cut`) and the card
    run over the card kinds, as `e29a760` has them (with `ca7a40b`,
    `5f35349`, `07029e4`, `eba2142`, `c75bd40`, `efef91c`, `53c3609`,
    `7745cbe`, `751d620`, `76680f3`, `635f807`, `7f905eb`, `11d945a`,
    `25d1eb5`, `92aa426`, `a65e1ff`, `4669212`, `da3d8d5`). The candidates are
    combined as `CreditsCandidateCombiner.Combine` does, a part with more than
    180 s of story before the next one dropped (`4787fc6` PR 1151); the
    Credits hash moves to `bflegacy`/`bfVersion=3` with `|nonblack=` under the
    keyframe analyzer, so every season's credits are analysed again once. A
    keyframe snap's keyframes are clipped to its window when read
    (`0eebbd8` PR 1044);
  - the credits pass (`a3428a9` PR 958, `bd9ef27` PR 976, `d99ae2e` PR 1080,
    `c0ce71d` PR 1096, `f9762a6` PR 1116, `b3dd810` PR 1153, `54d4aa1`
    PR 1154, its side of `ff17746` PR 969 and `751d620` PR 1036) replaces the
    first-wins chain for credits: a recognized credits chapter that no story
    follows (less than `MinimumCreditsDuration` from its end to the next
    preview chapter or the credits window end) settles its episode before
    any scan; otherwise, and for every chapter under `EnhanceChapterCredits`
    (off by default), the chapter match, the keyframe analyzer's (or the
    legacy analyzer's) candidates and the season-wide Chromaprint comparison's
    candidate are combined as `CreditsCandidateCombiner.Combine` does, a
    credits chapter's end a hard boundary nothing merges or extends across.
    A BlackFrame action restricts the pass to the keyframe detector and an
    available Chromaprint one to the comparison; `PreferChromaprint` plays no
    part. An analysed sibling is recombined only when its re-derived
    Chromaprint candidate reaches outside its stored credits, never over an
    authoritative chapter. A failed analyzer costs its episode its candidate:
    the others' result settles it, with none it is retried, and a failed
    keyframe scan never replaces standing credits. Stale credits rows go only
    once an episode settles, a settled-season reset keeps the automatic
    credits rows as fallbacks, and the previews derived from the credits are
    derived again after it even when every credits result is the user's. The
    Credits hash keeps `v3`, freezes `prefer` at `False`, counts `bfchap` only
    under the legacy analyzer (`9696ff5` PR 1102), and gains
    `|enhanceChapterCredits=True` (not under a BlackFrame action) and, when
    the preview chapter pattern or limits differ from their defaults, the
    preview chapter token. The legacy analyzer's chapter step considers only
    the latest chapter in the window, refuses one past the maximum credits
    duration, and walks back up to 15 s for a second that is not black
    (12.0's form of `10.11` PR 890: `aba9322`, `a04c1e3`, `891c422`). A card
    run breaks on the same 20 s gap as a black run (`ab919e3` PR 1155) as the
    keyframe analyzer already had it. The comparison is told each episode's
    hard boundaries: the longest credits region takes in the regions of other
    alignments that lie before it in both episodes, or after it in both,
    within the combiner's 20 s merge gap and the mode's maximum, unless that
    would move its start back across a boundary (`WithinMergeGap`,
    `SameCap`), so a styled end-title sequence a few seconds longer in one
    episode joins the roll after it, in the season comparison, the
    shared-preview vote and the settled-season consensus alike (upstream's
    `CompareEpisodes`); and a Chromaprint candidate starts on
    the black it opens on, one `blackdetect` probe at the configured black
    threshold and minimum over the 20 s before it, pieces within 1 s counted
    as one, a black from the probe's start or across a boundary moving
    nothing (`4985fa6` PR 1150, the producers' side of `54d4aa1` PR 1154);
  - every open episode is compared with all the episodes numbered next to it,
    cached or not, unnumbered ones counting as 0, so an episode without a
    credits chapter among chapter-settled siblings (whose prints are neither
    extracted nor cached) is no longer compared only with another open
    episode far away (`76e0241` PR 1179). It holds for every Chromaprint
    mode, as upstream's `FindCandidatesAsync` is shared, and adds no hash
    token;
  - every erase (a mode, a season or movie, Clear Excluded, a season rescan)
    deletes automatic segments only and keeps what a user entered (PR 1091); a
    mode erase deletes the mode's records with its segments, so the next
    pass detects it again; a disabled item still serves its user-provided
    segments (`1390a29`, `GetServableSegmentsAsync`); the editor's delete of
    another provider's segment leaves the plugin's own (`8d2b7a5`); and
    disabled items through `GET /Intros/DisabledItems/{SeasonId}` and
    `PUT`/`DELETE /Intros/DisabledItems/{ItemId}`. 10.11's
    `/Intros/DisabledEpisodes/*` routes keep answering over the same flags;
  - tombstones and provenance (12.0's segment store, `1390a29`, `7c90bfe`,
    `a1faf99`, `644409e`): every segment records its source (`SegmentSource`),
    and the editor's delete of an analysed segment keeps it as a tombstone, so
    an analysis finding that range again (overlapping it and reaching no more
    than 3 s past either end, `AutoSegmentAdmissionPolicy`) stores nothing and
    the episode is left to the next analyzer; a user's delete goes for good,
    and a user's segment on exactly a deleted range takes its tombstone's
    place. `POST /Intros/EraseTimestamps`, the season and movie erases and
    `POST /Intros/ExcludedTimestamps/Clear` take `eraseTombstones` (default
    true; false keeps them refusing), a season rescan erases them, a changed
    file keeps them, and the clean task forgets those of items that are gone.
    In Recap and Preview an analysed segment never replaces a higher-ranked
    one analysed under the same or no hash (chapters, then subtitles, then
    the other analyzers, then a preview derived from the credits, which
    compares sources alone). `POST /Intros/RebuildDatabase` keeps only valid
    rows (a start not negative, an end after it), keeps a user's before a
    tombstone before an analysed one of the same range, and answers `409`
    with upstream's message, changing nothing, while a row cannot be read,
    unless `forceCleanOnBackupFailure=true`;
  - the segment editor (12.0's `SegmentsController`, the editor image of
    `SegmentEditorController`, `IntroSkipperDatabase.Changes.cs`, and
    `b8908d5` PR 1186): `GET`/`POST /Episode/{itemId}/Segments`,
    `PUT`/`DELETE /Episode/{itemId}/Segments/{segmentId}`,
    `POST …/{segmentId}/Restore` and `GET`/`PUT /MediaSegmentsApi/{itemId}`,
    with upstream's authorization (`[Authorize]` and elevation on the first
    five, elevation alone on the editor image), bodies, messages and status
    codes. Segments are addressed by id, which the published segment shares,
    so `DELETE /MediaSegmentsApi/{segmentId}` reaches the plugin's own segment
    by it first (a contradicting type is `400`, a tombstone `200`). A user's
    segment is added beside the mode's others, an analysed one on exactly its
    range becoming the user's, and the analysed ones beside it stay through
    the stale cleanup and a settled-season reset, since no analyzer takes
    that mode up again (`ResetItemsForReanalysisAsync`); a move makes the
    segment the user's and leaves no tombstone; a re-type keeps an analysed
    segment's old range as a tombstone; a delete keeps an analysed one as a
    tombstone and reopens the item's mode; a restore brings a tombstone back
    analysed with its source, its hash dropped. The editor image carries upstream's revision (SHA-256
    over every row, tombstones too) as its `ETag`: `PUT` needs `If-Match`
    (`428` without, `412` stale, `*` any), keeps the rows it names, tombstones
    the analysed ones it leaves out and reopens every mode of the item. A
    change to Credits, or a re-type away from it, reopens Preview. Every
    valid segment is published, two of a mode too (12.0's
    `SegmentDtoFactory`), under its id, its bounds rounded to the tick
    (`TickConversions`). A change answers `202` with
    `SegmentChangeAcceptedResponse` when publishing is skipped
    (`UpdateMediaSegments` off) or fails;
  - every segment write through the same change path (PR 949, `9c6f278`; the
    additive `POST` of PR 1067): `POST /MediaSegmentsApi/{itemId}` adds a
    user's segment beside the mode's others, as the plural `POST` does, so a
    client posting one row at a time keeps them all (`200`; `NotFound()` for
    an item that is not an episode or movie, then `400` for bad bounds, then
    for a type without a mode); `POST /Episode/{Id}/Timestamps` (12.0 removed
    it later, in PR 953; Ferrofin keeps it) replaces each valid slot's mode
    with the user's segment, the mode's analysed ones deleted for good
    (`204`, nothing written for no valid slot); and the disable toggle
    (`PUT`/`DELETE /Intros/DisabledItems/{ItemId}` and 10.11's
    `POST /Intros/DisabledEpisodes/Update`) keeps its flag whatever
    publishing does. Each answers `202` when publishing is skipped or fails,
    a write that changes nothing (a toggle to the flag the item has, a slot
    the user's segment already holds) as if applied. The editor's delete
    keeps what it deleted when deleting the published row fails (`202`
    `Pending`, no rollback), and `MediaSegmentEditorService` is gone, as in
    12.0. Publishing an item takes one of 32 locks by its id (12.0's
    `StripedAsyncLock`), so two publishes of one item never interleave;
  - the editor delete of a published segment no row's id names, an older id
    (12.0's `EditorDeleteSegmentIntent` and `DeleteExternalRowAsync` at
    `e29a760`, gl-2160): an id that names nothing published for the item is
    `NotFound()` and changes nothing, another item's segment too
    (`ExternalItemMismatch`), and one of another type than the requested one
    is `400` with 12.0's message (another provider's too). The plugin's own
    takes its segment with it by 12.0's `FindUncorrelatedCounterpart`: the
    one within a tick of each bound, the closest, then the lowest id; else,
    but for Commercial, the mode's only segment. It leaves `MediaSegments`
    when the item is published, so with `UpdateMediaSegments` off it answers
    `202` `Skipped` and stays published until the next publish; deleting it
    again meanwhile answers `200` and takes no other segment, as 12.0's
    pending-operation guard answers, also after a restart (the journal,
    below). Another provider's segment goes the same way, taking nothing of
    the plugin's: `202` `Skipped` while publishing is off, `202` `Pending`
    when the publish fails, and deleted at the item's next publish. An
    unknown type is `400` with 12.0's
    message (`Unknown segment type '…'.`). Measured on Intro Skipper
    12.0.8.0 (`e29a760`'s editor delete) under Jellyfin 12.4: `404`, `400`,
    `404`, then `202` `Skipped` and `200`. A JSON `null` body to
    `POST /Episode/{Id}/Timestamps` stays a `400`: the action's
    `timestamps == null` arm is never reached, since its non-nullable
    `[FromBody]` parameter fails to bind first (measured on 12.0.2.0, the
    last release with the route);
  - the projection journal (12.0's `AddSegmentProjectionJournal`,
    `IntroSkipperDatabase.ProjectionJournal.cs`, `SegmentChange` and
    `MediaSegmentMirror` at `e29a760`, gl-2164): every write that changes
    what an item serves (an edit, the toggle, an analysis write, an erase,
    the stale cleanup, a removed item) journals the item's publish in its own
    transaction (`FerrofinIntroSkipperProjectionQueue`, migration `0061`),
    and a delete of a published segment journals that delete with its type
    and bounds (`FerrofinIntroSkipperProjectionOperations`). A publish
    applies the item's journaled deletes in order, each only while the
    segment under its id still has that type and those bounds, then replaces
    the plugin's published segments, then retires the work it read, unless
    newer work was journaled meanwhile (`202` `Pending`). A failed publish
    records the failure and is tried again after 5 seconds, doubled per
    failure up to an hour. The extension's worker publishes every journaled
    item at startup, whatever its backoff, then the due ones every 10
    seconds and when the settings are saved, while `UpdateMediaSegments` is
    on and the plugin enabled. Work journaled while publishing is off carries
    no backoff, so it is published once publishing is turned on. A user's
    erase (a season, a movie, Clear Excluded, a manual season scan) journals
    every item it addresses, as 12.0 does. A changed file's prune journals
    only the items that held a segment and reaches the same result: its scan
    clears the item's published rows itself, every provider's
    (`delete_segments`), so an item without a segment already serves what a
    publish would give it, and a kept user segment is published back. A
    re-keyed item's journal moves with its rows;
  - hardware decode (`3050644`, and `bccf791`'s QSV on Windows and
    VideoToolbox): with `UseHardwareDecoding` on (off by default, in no
    hash), the keyframe scan, the recap black-frame scan and the black
    interval probe decode H.264 and HEVC on the hardware the server's playback
    uses, in the formats upstream measured under VAAPI and D3D11VA
    (`ffmpeg/hardware.rs`, `decodes_on_hardware`); QSV on Windows and
    VideoToolbox decode them on upstream's untested assumption that they
    match software. A scan starts on
    hardware only while the server's ffmpeg lists the hwaccel and no session
    transcodes video, probes the file's video stream first, adds `-xerror`, and
    a hardware run that fails to start, times out or exits nonzero is thrown
    away and run again in software, with a full timeout of its own;
  - a process that exits nonzero is logged at debug (`02be00a`), and a
    Matroska `DURATION` tag reads as `HH:MM:SS` at any fraction length
    (`98ee6e3`);
  - Chromaprint's stream choice and comparison (`3cf972c` PR 879, `74f266a`
    PR 1090's probe memo, `be5fd4f` PR 1109, `00b719a` PR 904, `d6a1fe8`
    PR 924, `dc6cd8c` PR 954, `5aec532` PR 971, `52daa3a`, `d2d1566` PR 1048,
    `4b0a17f` PR 1129, `577bcc1` PR 1130, `3614650` PR 1161, `1380a65` and
    `f011738`, over the comparison of `680feadb` PR 953 they build on):
    `PreferredAudioLanguage` and `PreferAudioStreamWithMostChannels` choose the
    stream a print maps, ffprobe listing a file's streams once a pass and only
    when a setting is not its default; the Introduction, Credits and Recap
    hashes carry the choice (`audioLanguage`, `audioMostChannels`,
    `audioRank`); a recap reads the introduction's print; credits match at
    least `MinimumCreditsDuration`; two runs of 8 s or more on one alignment
    join across a gap of up to half the shorter one, except in recaps; a
    shifted alignment compares its whole overlap; the pair is picked by its
    left range, the first on a tie; and a point lasts 1365/11025 s. A region
    discarded for exceeding the maximum is logged at `debug`;
  - Chromaprint's settled-season consensus (`28907c5` PR 1099, `a6cd8c4`
    PR 1113): with `UseSettledSeasonChromaprintConsensus` (on by default), a
    settled season's reanalysis keeps an intro or credits region only when a
    local group of neighbouring episodes shares it, a group of
    `SettledSeasonChromaprintConsensusEpisodes` (10, read as 2 to 1000)
    episodes, fewer when comparable groups or three quarters of the season
    agree, never one. The Introduction and Credits hashes carry
    `settledChromaprintConsensus=local-v2:N` only while settled-season
    reanalysis is on, so a default install keeps its hashes;
  - a settled sibling keeps another analyzer's segment (`34a9647` PR 1108):
    Chromaprint still compares an analysed sibling with a cached print (or one
    padded in beside a lone new episode) for its print, but stores a region
    for it only when it holds no segment of the mode from another source. A
    chapter intro, a user's segment, or a segment stored before provenance was
    recorded (`Unknown`, as upstream's legacy import writes) stays until the
    season is analysed again. No hash changes;
  - the cold-open recap anchor (`752f2f0` PR 955): with
    `AnchorRecapToColdOpen` (off by default), a Chromaprint recap starts at the
    last black frame up to 10 s before its sting, or at the sting, when the
    sting starts after 5 s; such a recap beats one that snaps to 0:00, so an
    anchored recap is compared with every other episode, not only until its
    first match. The Recap hash carries `coldOpen=True` only when it is on;
  - fingerprints and detections are always cached (`9080478` PR 966):
    `CacheFingerprints` is gone, and a stored or adopted `false` is ignored;
  - the failure handling (`2c676a2` PR 948's failure parts, `6e0cb17` PR 973,
    `4ed6fe7` PR 1159): an episode whose fingerprint, black-frame,
    credit-scene or recap black-frame analysis failed or timed out is left
    unrecorded (`AnalysisFailed`) and analysed again on
    the next pass. Every ffmpeg run is bounded and killed past its limit: a
    scan, a fingerprint or the hardware probe by `ScanTimeoutSeconds` (300 s;
    0 sets no limit), the audio duration probe by 10 s (it then falls back to
    the runtime), each capability probe by 15 s. A keyframe scan that times
    out while a segment is adjusted leaves only its episode failed, in every
    analyzer (`b9347eb`'s catches in the Chromaprint and chapter analyzers,
    the recap from black frames included, and the credits pass's); a recap
    card's black-frame scan that times out ends the season's pass, retried on
    the next one (upstream's `BuildRecapFromChromaprintCandidateAsync` has no
    catch). Clean Intro Skipper Cache
    removes nothing while the queue is incomplete or empty (`fe98446` PR
    847). PR 1159's probe fallback covers the audio duration probe and the
    audio stream probe (which falls back to ffmpeg's own pick). Its live
    ffmpeg path is Ferrofin's already:
    the extension runs the executable the server validated at startup, the
    one it stores as `EncoderAppPathDisplay`, and the server changes it only
    at a restart;
  - the chapter patterns (`14929a7` PR 1132, `6a5bb66` PR 1133, `fc9580b`
    PR 1134): 12.0's introduction, credits and recap defaults, which leave
    scene titles ("The Intro Scene", "Opening Night", "Happy Ending", "The
    Last Supper") out. A saved pattern still at an older release's default
    reads as the current one (`UpgradeLegacyDefaults`) on every read of the
    settings, `GET /Plugins/{id}/Configuration` and the analysis alike
    (`Extension::config_view`), and the file keeps it until the next save, as
    upstream's in-memory upgrade does. The three modes' hashes carry the
    pattern, so each season runs them once more after the upgrade (D6). An
    invalid pattern is skipped and a runaway one counts as no match, as 12.0
    does (PR 1093);
  - analysis from embedded chapters (`e167e74` PR 1082, `fe9e4dc` PR 1093):
    with `UseEmbeddedChaptersForAnalysis` on (off by default), the season
    pass reads each episode's chapters from the file with `ffprobe
    -show_chapters` (10 s timeout, 4 MiB cap), shaped as the server's probe
    stores them (milliseconds to even, untitled or timestamp titles named with
    the server's `ChapterNameValue`, chapters at or past the runtime dropped),
    instead of the server's chapter table. Chapters are read once per pass,
    and only when some mode will run an analyzer; every analyzer and the
    chapter snap read those. An episode ffprobe cannot read sits out the pass
    and keeps its rows; a failed read of the chapter table fails the season.
    Every mode's hash carries `|chapterSource=embedded` while the setting is
    on, and a switch is settled by the chapter source check: an episode whose
    record is the other source's hash stays settled until a pass reads both
    of its sources, which re-stamps its record and rows when its chapters
    agree and analyses it again otherwise;
  - chapter-sourced ends (`8b861eb` PR 1118): a chapter range takes the
    offsets and the snaps to the episode start and end, but no chapter,
    silence or keyframe snap; the black-frame recap fallback is snapped like
    any detected range;
  - the analysis queue (`3078a50` PR 923, `26e190a` PR 978, `98e8066`
    PR 983, `aa4dd88` PR 1028, `c0e9c5a` PR 1111, `75b0e29` PR 1106): one
    worker runs every pass, one at a time. Changed episodes and movies run
    together once 60 s have passed since the most recent change (no longer
    120 s after an addition, and no library-scan hook); a manual scan
    (`ScanSeason`) is its own pass, erase then analyse, ahead of a pending
    library pass, joining a pending scan of its season or queuing a follow-up
    behind a running one, and always answers `202` (no `409`); a library pass
    (the scheduled tasks) waits for the pass in flight and the manual scans,
    and cancels none. A scoped pass resolves its seasons when it starts, and
    only the requested items' series. `GET /Intros/ScanStatus/{SeasonId}`
    answers `isRunning` (a pass in flight, or a manual scan or library pass
    pending: a change waiting out its quiet period does not count),
    `isQueued` (the season's own scan pending or running) and `failed` (its
    last completed scan failed); 10.11's `GET /Intros/ScanStatus` keeps
    answering `isRunning`. A season that
    fails is logged and skipped and the pass goes on; a manual scan or a
    changed-items pass then fails, so the scan reports `failed`. A manual
    scan analyses Season 0 while `AnalyzeSeasonZero` is off, and fails before
    its erase when the Chromaprint check is inconclusive. An episode or movie
    whose runtime is not probed yet waits. Queue verification reads each
    item's row again as its season starts (`eceebf2` PR 1162): its path and
    runtime, and the windows a changed runtime moves. The support bundle's
    "Scan running" and "Queue" describe the queue, and the queue totals are
    gone;
  - `ExcludeSeries` is dropped (`f04deaa` PR 967): the configuration, the
    adoption of `IntroSkipper.xml` and the export no longer carry it, and a
    saved value excludes nothing. An exclusion list reads as an array only;
  - per-season analysis overrides (`5378c6e` PR 994, `b29a799` PR 995,
    `5a44fcc` PR 1180): `GET /Intros/AnalysisOverrides/{SeasonId}` and
    `POST /Intros/AnalysisOverrides/UpdateSeason` (elevated, `404` unless the
    id is a season key, as below, `400` for a percentage outside
    1–50 or a length limit under 1) keep a season's `AnalysisPercent`,
    `AnalysisLengthLimit`, `PreviewFromCreditsEnd`, `SubtitleRecapDetection`
    and `SubtitlePreviewDetection` in `FerrofinIntroSkipperSeasonOverrides`
    (migration `0058`); a save without a preview choice keeps the stored one.
    The season's percentage and limit set its episodes' intro window and its
    Introduction and Recap hashes. Its preview choice decides whether its
    previews derive from the credits end, in any category and only while
    `ScanPreview` is on (`fe9ada2`'s gate), and enters its Credits and
    Preview hashes. The plugin-wide `AnimePreviewFromCreditsEnd` is copied
    into each season with an anime episode once (`PreviewSettingMigration`,
    plugin-disabled libraries included, retried while an item has no path),
    before the first pass rather than at startup; until then it decides the
    anime seasons', and after it a season without a choice derives none. A
    season is recommended to derive previews when three of its episodes end
    between the preview minimum (capped at 5 s) and `MaximumPreviewDuration`
    after their last automatic credits.
    `FirstEpisodeIntroMode` (`Analyze`, `Ignore`, `IgnoreAnime`) replaces
    `SkipFirstEpisode` and `SkipFirstEpisodeAnime`, which decide while it is
    unset; the settings view answers it as the getter does, and the export
    writes it. The premiere of a series without season folders is found by
    ancestry (`e72cd93` PR 1160), as the filter here already did. `18c909d`
    (PR 980), `223a086` (PR 1165) and `a6f9fc5` change only the settings
    page. The subtitle overrides are stored and
    answered; the analysis hash, the keep hash and subtitle detection take
    them, with the percentage, the limit and the preview choice, from the
    same season inputs.
  - previews derived from the credits (`AnimePreviewDeriver`, with
    `fe9ada2` PR 1112, `1433a8d` PR 1104, `c0ce71d`'s settled reset and PR
    1180; gl-2148): a derived preview runs from the end of the episode's last
    credits run (rows that touch or overlap are one) to its end, needs at
    least the preview minimum capped at 5 s, and carries the hash of the
    credits rows it derives from (the current Credits hash for a user's) with
    the `CreditsDerived` provenance. The Credits pass's stale cleanup and
    re-stamp own it, the Preview pass's leave it alone, and any other preview
    outranks it. It is derived after the credits settle and again in the
    Preview mode for the episodes no preview analyzer settled; a derived
    preview the credits no longer give is deleted, and a matching one takes
    its credits' hash. A settled Credits reset no longer resets Preview; once
    every mode ran it derives again from the settled credits and from those a
    failed episode kept. A season that creates no derived previews (its
    choice off, or `ScanPreview` off) deletes them at the start of every pass,
    and those episodes' Preview records in the same transaction. A user's
    change to an episode's Credits (a save, or a delete) drops its Preview
    record in the same transaction, so
    the next Preview pass derives from the changed credits. In a season that
    derives previews the credits pass extends credits to the window end only
    from within 5 s, a Chromaprint candidate leaving less than the derived
    minimum is put to a vote of up to 8 numbered neighbours
    (`EndBeforeSharedPreviews`, and an episode it shortened is re-scanned even
    inside its stored credits), and its Credits and Preview hashes carry
    `PreviewCreditsToken`, `PreviewAnchorToken` and
    `PreviewDerivedMinimumToken`, so those seasons analyse Credits and Preview
    once more. A keyframe card candidate is cut at a preview chapter in every
    season (`KeepCardCreditsBeforePreview`). Erasing Preview also drops the
    Credits records of the episodes holding a derived preview, a kept
    tombstone included (12.0's `DeleteSegmentsByModeAsync`), so the next pass
    detects their credits again and derives the preview from that result.
  - `KeepExistingAnalysis` (`c92605a` PR 1197, which replaced `0a64133` PR
    1195's `DisableAutomaticHashValidation`, `UpdateHashesOnce` and
    `UpdateHashesRequestId` before any release, so none of the three exists
    here): with it on, a record also settles when its keep hash
    (`ConfigHasher.Keep`: the action, the season's overrides and preview
    choice, Chromaprint availability for Introduction, Credits and Recap, the
    re-check request) is current, and keeps the hash its results were made
    under; a record with no keep hash yet is kept and confirmed under the keep
    hash with Chromaprint available. A kept record gets no chapter source
    check (`Judge` keeps it before it compares the other source's hash).
    Passes write and confirm keep hashes with the option off too.
    `POST /Intros/RecheckAnalysis` (elevated, `[Authorize]` too, 204, queues
    no pass) stores a new request and gives every state without a keep hash an
    empty one, so the next pass judges each by its configuration hash. A
    mode's stale-segment cleanup covers only the items it analyses (12.0's
    `cleanableItems`), so a kept result keeps its rows.
  - the season resolver (the rest of `26e190a` PR 978, `SeasonResolver`):
    an episode is analysed in the season it is stored under; an in-season
    special joins the season of the number it aired in, and an episode not
    attached to a season yet joins its numbered siblings' season, or waits.
    A number resolves to the season of the first episode of the series that
    the analysis keeps (with a path, probed, not excluded), listed by season
    number descending and episode ascending, so of two season folders sharing
    a number ("Season 1" and "Season 01", one Season item each), the one
    holding the lowest episode, on every pass. A season whose episodes are
    all excluded or unprobed hosts nothing, and its special counts as Season
    0; Clean Intro Skipper Cache, which reads the same queue with excluded
    items flagged, keeps that special's Specials key too, where upstream's
    flagged resolution would key it to the season. A scoped pass (changed
    items, a manual scan) runs the seasons holding its items, so a changed
    in-season special reruns its host season. The dashboard's view of a
    season (`ResolveDisplayed`) is Jellyfin's season view (`IsShownIn`):
    every episode of the series numbered with the season, from either folder
    of that number, virtual and unprobed ones included, the in-season
    specials airing within it while the server's
    `DisplaySpecialsWithinSeasons` is on, and Season 0's every special.
    `GET /Intros/Show/{SeriesId}/{SeasonId}` lists those; `DELETE` erases and
    a manual scan (`ScanSeason`) erases and reanalyses those the analysis
    takes, wherever each is analysed. These three answer `404` unless the id
    is a movie under its own id or a season of the series in the route that
    the server knows, in a library whose `DisabledMediaSegmentProviders` does
    not name the plugin; `GET /Intros/AnalyzerActions/{SeasonId}` and the two
    analysis overrides routes apply the same rule without a series
    (`IsKnownKey`). A known season with nothing to show lists nothing and
    erases nothing.
    `GET /Intros/DisabledItems/{SeasonId}` reads the episodes shown. The
    audio duration (`ProbeAudioDuration`) is probed only as the credits pass
    starts (`SetCreditsWindowsAsync`), for every item of a season with credits
    work, so a pass that settles a season without it spawns no ffprobe.
  - the keyframe scans (the keyframe snap's listing and the credits pass's
    keyframe page scan) follow the codec of the video stream ffmpeg decodes,
    read from a zero-frame run's stream mapping (`c5ed86d` PR 1049, `159001d`
    PR 1051, `b9347eb` PR 1110, `be185e5` PR 1066): VP9, whose decoder
    ignores `-skip_frame nokey`, selects packet keyframes
    (`select=eq(key\,1)`) in front of the scan's filters, and HEVC decodes
    with slice threads (`-thread_type slice`); a scan whose log has one of
    upstream's HEVC slice structure errors is decoded again with frame
    threads, in software, and that run stands (after the page scan's Dolby
    Vision rerun, on its arguments). The probe runs only on a detection-cache
    miss, under the scan's limit, and one that fails to start or times out
    fails the scan before anything is cached. The Keyframe and credits
    BlackFrame cache keys are 12.0's `v2`, so rows written without the select
    are scanned again; the page scan's key is 12.0's `v2` too, which no
    release scanned without the select.
  - recap and preview detection from subtitles (`e5f447b` PR 1072, `79f4ccd`,
    `7a9b3b7` PR 1075, `a5a327f`, `67c224a` PR 1076, `a83b385` PR 1078): with
    `EnableSubtitleRecapDetection` or `EnableSubtitlePreviewDetection` on (both
    off by default), or a season's override of either, the subtitle analyzer
    runs after the chapter analyzer (a chapter match outranks it) and before
    the recap black-frame fallback, now an analyzer of its own, and
    Chromaprint (unless the season's action or `PreferChromaprint` puts
    Chromaprint first). It reads the text subtitle streams ffmpeg decodes to
    text (`SubtitleLanguages` selects them, untagged and `und` ones always
    read) and the text sidecars beside the file and in the item's metadata
    folder (a `.sub` beside an `.idx` is `VobSub` and skipped; a sidecar's
    language comes from its name, by code or English or native name), in one
    ffmpeg run per episode and mode, only around the window the mode needs (a
    Matroska head list or a seek and a stop), each stream's WebVTT capped at
    its share of 16 MiB. A sidecar that is not UTF-8 is decoded with its
    detected charset first. A recap starts at the first cue matching
    `SubtitleRecapPattern` inside the recap fingerprint window and ends at
    the first chapter start, else the first black run of at least 2 s,
    between `MinimumRecapDuration` and `MaximumRecapDuration` after it and
    before an intro that follows; a preview runs from the last cue matching
    `SubtitlePreviewPattern` in the last `MaximumPreviewDuration` seconds to
    the end. Neither is adjusted, and both are stored with the `Subtitle`
    source, which outranks Chromaprint's, the black-frame fallback's and a
    credits-derived preview. A scan that could not read everything leaves the
    episode unresolved: its rows stay served and it is analysed again next
    pass; a match without an end settles it with its standing rows; a
    complete scan without a match deletes the episode's subtitle rows of the
    mode before the rest of the chain runs (`ClearSubtitleSegmentsAsync`). A
    settled-season reset keeps the subtitle rows of the modes detecting from
    subtitles under an action other than None until then
    (`GetSubtitleModesToPreserve`). The patterns, with markup removed from
    the cue and its whitespace collapsed, go through the chapter patterns'
    .NET translation, which now also spells out `\b` and `\B` as .NET's
    boundaries
    (`intro_skipper/testdata/subtitle_pattern_oracle.json`, no difference); an
    invalid pattern leaves the mode open. A Chromaprint recap now ends at the
    first black run of at least 2 s after its sting (`67c224a`), an anchored
    one starting at the cold open's fade as before. While subtitle preview
    detection will run in the pass, the derive after Credits leaves the
    episodes' Preview state to it (`settlePreviewState: false`). The hashes
    carry 12.0's tokens: `|stingEnd=black2` in every Recap hash (so each
    season re-analyses Recap once, D6) and, only while a mode's subtitle
    detection is active in the season, `|chapterBeforeSubtitle` and the
    subtitle part (pattern, normalized languages, and for Recap
    `|subtitleRecapEnd=black2`) in 12.0's compound
    `subtitle-v1:{conventional}:{full}` form. `a5a327f` only relabels the
    settings page's fields.
  - subtitle detection rerun alone (`7a9b3b7` PR 1075, `a83b385` PR 1078,
    gl-2147). A change of the subtitle settings alone (the pattern, the
    languages, detection turned on or off: `IsSubtitleOnlyHashChange`, the
    stored hash being the conventional one or carrying it first) marks each
    episode the season recorded (`RecordVerdict.SubtitleOnly`), and the mode
    reruns subtitle detection alone for it before the chain
    (`RunSubtitleOnlyAnalysisAsync`): a chapter result, or a Chromaprint one
    the season prefers, is kept and the episode's subtitle rows go without a
    scan, as they do with detection off now; an episode whose result came
    from subtitles runs the full chain; the rest get the subtitle analyzer
    alone. The chain then runs over the other episodes only, and only while
    one of them is open; a marked one is a Chromaprint comparison reference,
    never written.
  - file versions (`d07e536` PR 977, `a83b385` PR 1078, gl-2147, migrations
    `0062` and `0063`): each episode a mode records carries its file version
    (`RecordedFileVersion`): the media file's (`FileVersion`, its
    `DateModified` in ticks), or while the mode detects from subtitles its
    sidecars' (`SubtitleSidecarFiles.FileVersion`: the media version with
    their names, lengths and write times), each folder listed once per pass
    (`FolderListings`). The verification compares them with every record of
    the episode, of a mode the pass runs or not (`ClassifyFileVersion`): a
    record of another media version resets the episode (its caches,
    automatic segments and records go; a user's segments and tombstones
    stay), so a replaced file a refresh missed is analysed again in every
    mode; a changed sidecar reruns that mode's subtitle detection alone while
    another record confirms the media version and the mode's conventional
    settings are unchanged, and its full chain otherwise; neither one can tell
    a sidecar change from a replaced file, so without a record that confirms
    the media version it resets the episode. A record without a version
    (written before `0063`, by the version before it beside it in a rolling
    update, or by an editor route's re-arm) is stamped with the media version
    (`BackfillFileVersionsAsync`). The pass logs "media file changed since
    analysis" and "subtitle files changed since analysis" at information.
- Accepted divergences (do NOT "fix" during sync):
  - **Storage:** the plugin's own database is not imported (owner decision D3);
    Ferrofin keeps its segments in `FerrofinIntroSkipperSegments` and publishes
    them to `MediaSegments` under the plugin's MD5 provider id (D1, D2). The
    detection cache is files beside the fingerprints (D7), not SQLite: prints
    are keyed by window in whole seconds without a settings hash (re-keying
    would re-fingerprint every library; a sub-second window change reuses the
    old print), and the clean task deletes cache files no current read hits.
    Migration `0037` seeds the segment store from the segments already
    published, as automatic rows with an empty hash (upstream's schema upgrade
    does the same): the first pass replaces each with what it detects, or
    deletes it. Hand edits made before `0037`, and the plugin's own records of
    them on an adopted database, are therefore not kept. `docs/UPGRADING.md`
    tells operators. A deleted analysed segment is a row of
    `FerrofinIntroSkipperTombstones` (migration `0057`), not 12.0's
    `Suppressed` state on the segment row, so the version before it, running
    beside it during a rolling update, sees the segment gone instead of
    serving it; and ranges compare in seconds within 0.001 s
    (`SEGMENT_COMPARISON_EPSILON`), where 12.0 compares ticks. A forced
    rebuild discards only the rows it cannot read (a column not of its type):
    the tier has no database file of its own for 12.0's recreate from the
    tables read before the failure.
    The plugin's settings are imported: on a boot where it has
    no `config.json` yet, an adopted Jellyfin's
    `plugins/configurations/IntroSkipper.xml` comes across once
    (`crates/ferrofin-core/src/plugin_config_adoption.rs`; the owner lifted D3
    for the settings file on 2026-11-24, gl-1935). Settings the `10.11` port
    saved read in `12.0`'s shape: the settings view and the export leave out
    the three `12.0` removed (`CacheFingerprints`, `ExcludeSeries`,
    `UseAlternativeBlackFrameAnalyzer`), as `XmlSerializer` skips them, and
    every `12.0` setting the file lacks reads at its default; the file keeps
    them until the next save.
  - **Segment editor:** a segment's id is the .NET MD5 GUID of its item,
    mode and range (`editing::segment_id`), not a stored GUID: the tier keys
    rows by an integer, and the id then needs no column. A row, its tombstone
    and its published segment share it, but a move or a re-type gives the
    segment a new id, where 12.0 keeps the row's (a merge onto an exact
    occupant answers the occupant's id, as 12.0). Its exact-range matches
    (an add or move onto a segment or tombstone, the image's kept rows)
    compare within 0.001 s, as the tier's other comparisons do (Storage), so
    a range that close to a row's is that row. The analysis bookkeeping (a reopened
    mode, a restore's re-arm) is written just after the change commits, not
    in its transaction, and the image's `ETag` is read after it.
    `If-Match` passes when any strong tag in it is the image's revision
    inside the transaction that applies the image (12.0 picks one tag against
    a read just before). `POST`'s `Location` is root-relative
    (`/Episode/{itemId}/Segments`), so the server's base URL is kept; 12.0's
    is absolute. Editor deletes run one at a time server-wide rather than per
    item.
  - **Projection journal:** Ferrofin's writers still publish the item at
    once after a change when `UpdateMediaSegments` is on (12.0's analysis and
    maintenance writers leave it to the worker), so the worker publishes what
    those publishes left behind; the work each publish retires is the same.
    Times are Unix milliseconds, not 12.0's `DateTime` text. A journaled
    delete or marker that cannot be read (a column not of its type, an id
    that is not a GUID) is logged and dropped rather than failing the item's
    publish. The version before `0061`, running beside it in a rolling
    update, journals nothing and publishes its own changes at once, as it
    always did. `export-jellyfin` drops the journal with Ferrofin's other
    tables, so a change still unpublished there stays unpublished in
    Jellyfin until its Intro Skipper publishes the item.
  - **Hashes:** Ferrofin's analysis hashes carry an analyzer-set token
    (`config_hash::ANALYZERS`), bumped when an analyzer lands, so earlier
    results are analysed again with it. The plugin's records are not
    imported (Storage), so a hash only has to agree with Ferrofin's own.
  - **Re-check request:** a pass (the library pass, a manual scan, changed
    items) reads the re-check request once, before its configuration
    (upstream reads it per season, before the live configuration), so a
    request made during a pass applies from the next. The request is a `FerrofinMeta` row
    (upstream's `PluginMetadata`).
  - **Fingerprinting:** ffmpeg's `chromaprint` muxer, falling back to `fpcalc`
    (upstream has only the muxer); `IncompatibleFFmpegBuild` is raised only
    when neither exists. `fpcalc` cannot choose a stream, so with the fallback
    a mapped stream's intro window is decoded to a WAV first, as a credits
    window is. A print through `fpcalc` runs ffmpeg and then `fpcalc`, each
    bounded by `ScanTimeoutSeconds`.
  - **Cached prints and their stream:** a print is one file per window that
    names the stream it maps: nothing for ffmpeg's own pick, which every print
    cached before stream selection holds, `stream-index=N` before the points
    otherwise (upstream's `audio-stream-v1|…` row hashes). Ferrofin never
    cached 12.0's channels-only pick (PR 879 before PR 1109), so a print of
    ffmpeg's pick needs no `defaultVariantIsUnambiguous` guard: one made under
    a language that selects ffmpeg's pick is read for the default settings
    too, where upstream fingerprints again. A recap caches no print of its own
    (PR 954), so erasing the Recap cache leaves the shared print and erasing
    the Introduction cache removes it, as upstream's shared row.
  - **Derived previews:** a preview the version before migration `0057`
    derived has no provenance (`Unknown`), so the Preview pass's stale
    cleanup takes it under the Preview hash it was stored with, and the
    derive makes it again.
  - **Hardware decode:** NVENC, VAAPI, QSV and VideoToolbox: under AMF (not
    supported, owner decision 2026-08-26), which upstream decodes through
    D3D11VA, the scans stay in software. The keyframe scan's
    page pipe decodes on hardware and, on a 10-bit 4:2:0 source, converts
    through `yuv420p10le` first; a hardware run that exits nonzero, times out
    or breaks the pipe is thrown away and run again in software. The video
    stream probe reads ffmpeg's whole log, as every scan here does (upstream
    caps it at 1 MiB and fails a keyframe scan whose cap cuts the log before
    the stream mapping, PR 1090 and `b9347eb`; the scan right after prints the
    same tags uncapped). A failed hardware run warns once per run of the
    server and is logged at debug after that (upstream: information, per
    file); the HEVC slice-thread retry is logged at debug (upstream:
    information).
  - **Credits pass, logging and refusals:** an
    episode whose credits analysis failed (a scan, an adjustment or a write)
    is logged at debug, the pass warns once with the first write or
    adjustment error, and the season's warning counts the episodes
    (upstream: a warning or an error per episode, LOGGING.md's volume rule).
    A failed black probe before a Chromaprint start, which keeps the start,
    is logged at debug too (upstream: a warning per episode).
    A chapter result the store refuses whole (credits over the stored intro)
    settles the episode like any refused result, its standing rows kept
    (upstream leaves it open for the next pass).
  - **Changed files:** when a library scan finds a video's file changed, it
    prunes what was extracted from the old one, and the server's
    `DeleteSegmentsAsync` asks each segment provider to `CleanupExtractedData`.
    As 12.0's (`3ea3f95` PR 1103), the provider's cleanup deletes the item's
    detection caches, its detected segments and its records, so the next
    pass analyses the new file; segments
    a user entered stay (owner decision 2026-11-14, gl-1696). As 12.0's
    (`d07e536` PR 977), each analysis also records the file's version, so a
    replaced file a refresh missed is reset by the next pass (file versions,
    above). An analysis of the episode's
    season running at the time forgets it again once it has stored its
    results, or the old file's analysis would stand (gl-1694).
  - **Failures:** a store write failure fails the season, retried next pass,
    in every analyzer (upstream's black-frame analyzers leave that episode
    failed and go on); a keyframe detection that fails other than by timing
    out keeps the end, its codec probe failing to start included (upstream
    fails that episode, `b9347eb`); a recap card's black-frame scan that
    fails so finds no frames, and a failure to start the fingerprinter
    leaves its episode failed (upstream lets each escape the analyzer and
    fail the pass); an
    episode or movie without a path leaves the queue incomplete
    wherever it is, since items are placed in their library by their path
    (upstream counts one only in an enabled library); a failed episode is
    logged at debug, with one warning per season and mode counting them
    (upstream logs each episode's failure, up to error); an invalid
    or runaway chapter pattern is warned about once per pattern (upstream: an
    invalid one once per pass, a runaway one per chapter); a negative
    adjustment window is logged once, not per segment.
  - **Chapter and subtitle patterns:** .NET patterns run on fancy-regex,
    translated where the two read a pattern differently: outside a character
    class, `$` and `\Z` become `(?=\n?\z)`, .NET's end before one final
    newline (unless the pattern turns multiline on inline); `\w` and `\W`
    become .NET's word class (`[\p{L}\p{Mn}\p{Nd}\p{Pc}]`), and `\b` and `\B`
    lookarounds over it and the zero-width (non-)joiner, .NET's boundary
    characters; inside a class, `[`, `&` and `~` stay characters. .NET's
    class subtraction is not translated (no default uses it). Against
    .NET 10's `Regex.IsMatch` with the plugin's options over upstream's chapter
    names and case, culture and whitespace edges
    (`intro_skipper/testdata/chapter_pattern_oracle.json`), the one difference
    is the long s (U+017F) in a title: Rust's Unicode case folding makes it an
    `s`, .NET's case equivalence leaves it alone.
  - **Disabled items:** the flag is kept with the item's season, as 10.11's
    `DisabledEpisodes` stored it (a movie under its own id), where 12.0 keys
    it by the item alone: `PUT` stores it under the item's season, `DELETE`
    and a re-include clear it under every season, and the served segments and
    `GET /Intros/DisabledItems` ask by item. A toggle journals the item's
    publish with the flag and answers `202` while `UpdateMediaSegments` is
    off, as 12.0 does; the item is published once it is turned on.
    `GET /Intros/DisabledItems/{SeasonId}` reads the episodes
    `GET /Intros/Show/{SeriesId}/{SeasonId}` lists.
  - **Chromaprint check** (PR 1208): upstream probes ffmpeg for every pass and
    skips a pass whose probe is inconclusive. Here the fingerprinter is chosen
    once at startup, so a pass without one checks ffmpeg first and is skipped
    when the check leaves Chromaprint's absence open: ffmpeg now lists the
    `chromaprint` muxer (the startup probe failed; a restart picks it up), or a
    probe fails after `-version` answered. An ffmpeg that cannot report its
    version settles it, so a server without ffmpeg still analyses chapters,
    as before. A skipped scheduled pass is logged, not failed, so the Media
    Segment Scan still runs its providers; a skipped changed-items pass keeps
    its items for the next change's pass (upstream retries them after a fresh
    quiet period, since it probes again).
  - **Subtitles:** in the chain, `ClearSubtitleSegmentsAsync` has no
    counterpart: a subtitle row an episode still holds when the analyzer runs
    is stale, and the cleanup after the chain removes it. The language table
    is .NET 10's neutral cultures on ICU, copied
    (`ffmpeg/neutral_cultures.tsv`); a non-UTF-8 sidecar's charset is guessed
    with `chardetng`, as the server's subtitle encoder guesses it, where
    upstream uses Jellyfin's `UtfUnknown`; the WebVTT files go to a temporary
    directory of the system's, not the plugin's; an extraction run's log and
    the stream listing are measured against their caps when the process ends
    rather than killed at them (as the embedded chapter probe); an incomplete
    scan, a recap without an end and an invalid pattern are logged at debug
    per episode, the pattern once per run of the server at warning (upstream:
    per episode and per pass, at warning and information).
  - **Concurrency:** the clean task runs as a pass of the analysis queue,
    after the pass in flight (upstream takes no lock and can delete segments a
    concurrent pass just stored). The detection task and the Media Segment
    Scan both request library passes, which run one after the other
    (upstream's one requester refuses a second).
  - **Automatic analysis:** library changes arrive through the event bus (D8),
    debounced by `LibraryUpdateDuration` and batched, and image-only updates
    are not told apart.
  - **Media Segment Scan** (`TaskExtractMediaSegments`) runs detection (D5),
    then every registered segment provider — the plugin's `SegmentProvider`
    publishing what detection stored, as upstream's scan runs it.
  - **Support bundle** (12.0's sections, `GET /IntroSkipper/SupportBundle/Json`
    and its Markdown on `GET /IntroSkipper/SupportBundle`, PR 919, PR 1003,
    PR 1105): the Jellyfin version line also names Ferrofin's; the plugin
    version has no commit suffix; "Runtime" names Rust and the target
    (`linux-x86_64`) for .NET's framework and runtime identifier; the overview
    also names the Chromaprint backend; "File Transformation plugin" says
    installed when the plugin manager lists the compiled-in extension. The
    ffmpeg checks run when the bundle is asked for (upstream: at start), and a
    check that could not start ffmpeg shows the error as its output (upstream
    shows no section for it). The settings are listed in the order Ferrofin's
    configuration declares them. A fingerprint failure reads "chromaprint
    fingerprinting timed out" for a print past `ScanTimeoutSeconds`, else
    "chromaprint output was malformed", which also lists a failure to start
    the fingerprinter (upstream lets that fail the season). The saved
    settings of the reset (`POST /IntroSkipper/Configuration/Reset`) reach the
    analysis through the configuration-changed event, as a dashboard save
    does. "Queue" counts the changed items the Chromaprint check held among
    the changed items.
  - **Task keys:** the detection task was `IntroSkipper.Detect` before D6; the
    task manager adopts what was saved under that key.
- **Memory** (implementation only, the behaviour is the same): upstream
  holds each library's list of episodes and movies while it queues them. The
  queue here takes a snapshot of the ids its query matches and reads the rows
  by id, `PAGE_SIZE` (100, upstream's `QueryPageLimit`) at a time: first to
  place each item in its library, then library by library to queue it. The
  items, their libraries and their order are the same, so the queue is the
  same. Rows that tie on all four sort keys keep whatever order SQLite's plan
  gives them; neither the snapshot nor the whole list promises one. A
  changed-items pass or a manual scan reads only its seasons' series and
  movies (each episode's ancestors hold its series), as 12.0's scoped passes
  resolve only the owning series (PR 923, PR 978): the ids it reads keep the
  whole snapshot's order, and a season's entries depend only on its series'
  items, so its seasons are queued exactly as the whole queue has them
  (given the series link every scanned season and episode row carries).
  Every row is read before any is placed, so the season a number resolves to
  is its series' first kept episode's, as upstream's one-series-at-a-time
  resolution has it.
- **Pages** (implementation only, the behaviour is the same): each page is
  measured on the async runtime's blocking pool, where upstream reads both
  streams on two threads it lowers to nice 10; the cut decode's output is
  bounded by `ScanTimeoutSeconds` rather than upstream's 64 MiB cap. A page's
  six significant digits round an exact tie to even, as `signalstats`' `%g`
  does, where .NET's `G6` rounds it away from zero.
- **File checks** (implementation only, the behaviour is the same): upstream's
  `VerifyQueueAsync` reads every queued item again and checks its file with
  `File.Exists` on every pass. Here a season's items are read and their files
  checked only when the pass can act on them:
  some mode still to analyse, or `ReanalyzeSettledSeasons` on. Otherwise every
  mode stops at `HasUncachedAnalysisWork` and nothing is published or
  recorded, so which files exist changes nothing; only the debug line naming a
  missing file is not written.
- **Playback settings** (from `12.0`): `AutoSkipIntro`,
  `AutoSkipCredits` and `SkipButtonVisibleSeconds`, applied by the skip-button
  step, whose patterns are 12.0's `Injector` (`40365df` PR 826); the credits
  offsets and `IncludeCreditsEndOffsetWhenSnapping` (`148e6f6` PR 1169); and
  `IncludeIntroStartOffsetWhenSnapping` (`e1c9d80`, PR 930's 12.0 form).
  Introduction takes the intro offsets, Credits the credits ones and the other
  modes none, and the adjustment hash is 12.0's per mode. A range the offsets
  consume stores no segment: the analyzer deletes the episode's automatic
  segment of the mode and records none, and a stored segment whose end is not
  after its start is left out of reads and the queue and cleaned as stale. The
  `regex` crate has neither the backreferences of `TimeoutAssignmentPattern`
  nor the balancing groups of `FocusabilityAssignmentPattern`: the first are
  compared in code and the second walked brace by brace, matching what
  upstream's patterns match (implementation only). A consumed range is logged
  at debug, not as a warning per episode.

### File Transformation
- Ferrofin files: `crates/ferrofin-extensions/src/file_transformation.rs`,
  vendored assets `crates/ferrofin-extensions/assets/filetransformation/`.
- Adoption (`2dd4279`): on a boot where the plugin has no `config.json` yet, an adopted
  Jellyfin's `plugins/configurations/Jellyfin.Plugin.FileTransformation.xml` is imported
  once (`crates/ferrofin-core/src/plugin_config_adoption.rs`): `DebugLoggingState` and the
  settings page's `Transformations`, each `PluginDefinedTransformation`'s members as text.
- The `/web` response for a transformed file (`transform_web_file` in
  `apps/ferrofin-server/src/lib.rs`) follows `Infrastructure/FileTransformationMiddleware.cs`:
  an `ETag` of the first 8 bytes of SHA-256 over the transformed bytes,
  `Cache-Control: no-cache`, no `Last-Modified`, and an equal `If-None-Match` answered with
  `304`. A matched path the static server answers `404` is made from nothing: the pipeline
  runs over an empty file, a non-empty result is served `200` with the content type
  `FileExtensionContentTypeProvider` gives the web client's text files
  (`application/octet-stream` for any other), and an empty one leaves the `404`.
- Accepted divergences:
  - **A relative callback endpoint is resolved against the local access URL.** The plugin
    calls `http://localhost:{HttpPort}{endpoint}`, which drops the server's base URL, so with
    one set the call is redirected to the web client. Ferrofin calls the endpoint under
    `GetApiUrlForLocalAccess()` over HTTP, base URL included, which also reaches a listener
    pinned to one address.
  - **Transformed files are compressed for every client that asks.** The plugin compresses a
    transformed file itself (`br`, else `gzip`) except for loopback, same-address and private
    IPv4 clients. Ferrofin leaves it to the server's response compression, which encodes it
    for any client that asks, under that compression's own rules (its media types, at least
    1400 bytes). The decoded bytes are the same.
  - **Every matching registration runs.** The plugin runs one pipeline per file: the
    registrations of its exact path, else those of the first regex pattern that matches
    (`ConcurrentDictionary` keys, in no set order). Ferrofin runs every registration whose
    pattern matches, exact or regex, in registration order, then the settings page's
    search/replace transformations.
  - **The pipeline's output is capped at 16 MiB** (`MAX_TRANSFORMED_BYTES`). The plugin reads
    a callback's whole answer and applies every search/replace. Ferrofin reads no more than
    16 MiB of an answer, and skips a step that would grow the file past 16 MiB, because the
    pipeline runs on every anonymous `/web` request. jellyfin-web's bundles are a few MiB.
  - **A matched file no step would change is served from disk.** The plugin's middleware runs
    the pipeline for every file a registration matches, so on a default install
    `main.jellyfin.bundle.js` goes through Intro Skipper's skip-button step, which changes
    nothing while `UseFileTransformationPlugin` is off. Ferrofin asks each in-process step
    (`FileTransformer::would_transform`) and, while none would change the file, lets the
    static server send it: its own `ETag`, `Last-Modified`, `Range` and `text/javascript`, with
    the pipeline's `Cache-Control: no-cache` kept, so a step that turns on reaches a browser
    at its next load. The bytes are the same.
  - **A registration body that does not bind is a `400`.** `FileTransformationController` has
    no `[ApiController]`, so a body that is empty or not the payload's shape reaches the action
    as `null`, `payload.Id` throws, and Jellyfin answers `500` "Error processing request."
    (read from the plugin's source and Jellyfin's `ExceptionMiddleware`, not measured).
    Ferrofin answers the `400` validation problem every other body route gives, with no
    parameter entry, since no `[ApiController]` filter would have written one.

### Merge Versions
- Ferrofin files: `crates/ferrofin-extensions/src/merge_versions.rs` (the whole
  plugin — `MergeVersionsExtension`, `MergeVersionsService`, both scheduled
  tasks, config, eligibility filters), vendored assets
  `crates/ferrofin-extensions/assets/mergeversions/`, the trait seam
  `crates/ferrofin-traits/src/merge_versions.rs`, and the thin HTTP handlers
  `crates/ferrofin-api/src/handlers/merge_versions.rs`. The single-group
  `merge_versions`/`remove_alternate_sources` core ops (backing
  `POST /Videos/MergeVersions` + `DELETE /Videos/{id}/AlternateSources`) stay
  in `crates/ferrofin-core/src/library_manager.rs` — those are core Jellyfin
  routes, not plugin surface.
- Adoption (`e6f58d6`): on a boot where the plugin has no `config.json` yet, an adopted
  Jellyfin's `plugins/configurations/Jellyfin.Plugin.MergeVersions.xml`
  (`LocationsExcluded`) is imported once
  (`crates/ferrofin-core/src/plugin_config_adoption.rs`).
- Ported at 12.0.1 semantics (`49ae79e`): every bulk merge goes through the
  core merge behind `POST /Videos/MergeVersions` (`LibraryManager::merge_versions`,
  playlist and collection entries rerouted to the primary) and every split
  through the core split behind `DELETE /Videos/{itemId}/AlternateSources`, as
  upstream calls `VideosController` since `23eee6a`; the loops run one group
  at a time, stop between groups when the task is stopped and report progress
  after each; a group whose merge failed or was cut short is merged again by the
  next run, unless the server restarted in between; the four routes require an administrator
  (`Policies.RequiresElevation`; owner decision D1, 2026-12-16, replacing the
  2026-10-24 decision to keep the plain `[Authorize]`). Numbers-first episode
  merge key (`f834b34`: numbers → Tvdb→Tmdb→Imdb → title, case-insensitive);
  a group is merged only while one member is neither a version nor has
  versions of its own (`a2cd6b3` for episodes; the movies' filter, which the
  plugin's own owned-version merges never tripped, now holds for them too).
  `LocationsExcluded` config + inactive-library eligibility filters, the two
  24-hour dashboard tasks, and the vendored settings page (unchanged since
  `e6f58d6`). Routes and tasks self-gate on the plugin's enabled flag
  (disabled → routes 404, tasks no-op).
- Accepted divergences (do NOT "fix" during sync): The four bulk operations
  (the routes and both daily tasks) run one at a time: upstream has no lock,
  so a merge and a split started together interleave their link writes; here
  a second call waits for the first. A group with fewer than two videos left
  when it is merged (deleted since the scan read it) is skipped, where
  upstream's run fails on the controller's `400`. The episode merge key is
  scoped to the series *row* (`SeriesPresentationUniqueKey`), not the series
  name as upstream does: a show present in two libraries (hot/cold tiers) has
  two series rows with one name, and the name-scoped key merged episodes
  across them — hiding each alternate from its own series' list and skewing
  season counts.
  The bulk episode task self-heals links whose key no longer matches their
  primary's (unlink + regroup within the series). The key's title fallback (no
  provider id, no episode number) also carries the core resolver's version
  key read from the episode's file name (`GetEpisodeVersionKey`: `D{yyyyMMdd}`
  for a name by air date, `S{n}E{n}` for one with both numbers): upstream's
  `title:{SeriesName}:{SeasonName}:{Name}:{ProductionYear}`
  is the same for every airing of a show whose files are named by date —
  `IsByDate` clears the number, the name is the series', the year the
  series' — so the task merged a whole season of airings into one episode.
  Two copies of one airing still merge, as the core resolver groups them. The
  stored `PremiereDate` is not used: an NFO, or a row adopted from Jellyfin
  (server-local midnight), can store an airing's date on another day. A file
  name with no such key carries the file name without its extension,
  compared case-insensitively: the resolver's name cuts everything after a
  year or release clutter, so unnumbered, undated episodes such as
  `Show (1975) - Guest A` and `Show (1975) - Christmas Special` are both
  "Show", 1975, and upstream's key merged them. Two copies with one such name
  in different folders still merge, whatever their containers; copies whose
  names differ (`Pilot 1080p`, `Pilot 720p`) no longer do. Only a row with no
  path or no file name keeps upstream's key. The self-heal also undoes a
  group made by hand through `POST /Videos/MergeVersions` of two airings, of
  two copies only one of whose file names carries the key, or of two
  unnumbered, undated episodes whose file names differ; the playlist and
  collection entries that merge rerouted to the primary stay on it.
  For the same two-libraries reason as the series-row scoping, movie
  grouping is keyed by (owning library `TopParentId`, `Tmdb` id) rather than
  the `Tmdb` id alone: the same film held in a cold (NAS) and a hot (local)
  library is two intentional entries, and merging them hid one behind the
  other. The bulk movie task self-heals existing cross-library links between
  `Tmdb`-carrying movies, and before a group is merged, a merged version of
  one of its members that sits in another library is unlinked (the core merge
  would move it to the group's primary), so a partner that never reaches the
  scan (excluded location, inactive library) cannot be re-merged through a
  stale pointer. Accepted cost, deliberately not configurable: the
  separate-4K-library setup that upstream's Tmdb-only key served — one item
  offering the HD and 4K copies as versions — no longer merges, and a
  cross-library group made by hand via `POST /Videos/MergeVersions` (which
  is itself unscoped, by design) is undone by the next nightly run whenever
  both copies carry a Tmdb id.
- **Memory** (implementation only, the behaviour is the same): upstream
  holds the whole list of eligible movies or episodes during a bulk
  operation. Ferrofin reads it a page at a time (`library_pages.rs`: a
  snapshot of the matching ids, then the rows by id, `PAGE_SIZE` at a time)
  and keeps only the fields the grouping reads, so the groups and merges are
  the same.

### LDAP-Auth
- Ferrofin files: `crates/ferrofin-extensions/src/ldap_auth.rs` (the extension, the
  configuration, the `LdapDirectory` seam, the settings page's three tests and their service),
  `ldap_auth/directory.rs` (the `ldap3` client and its rustls configuration),
  `ldap_auth/provider.rs` (the sign-in, password-change and password-reset provider),
  `ldap_auth/provider/profile_image.rs` (profile images and their sync task),
  `ldap_auth/referrals.rs` (referral following) and `ldap_auth/adoption.rs` (the
  `LDAP-Auth.xml` import), vendored assets `crates/ferrofin-extensions/assets/ldapauth/`, the
  trait seam `crates/ferrofin-traits/src/ldap.rs`, the image download seam
  `crates/ferrofin-traits/src/remote_images.rs` (implemented in
  `crates/ferrofin-providers/src/remote_images.rs`), the wire types
  `crates/ferrofin-model/src/ldap.rs`, and the thin HTTP handler
  `crates/ferrofin-api/src/handlers/ldap.rs`. The live directory test is
  `crates/ferrofin-extensions/tests/ldap_directory.rs` (`#[ignore]`d, OpenLDAP in
  docker; CI does not run it), and `contrib/ldap-test-directory/` starts a seeded directory to
  try a running server against by hand.
- Plugin, configuration and connection test (v24, `d11c86a`): `LdapPlugin` (GUID, name
  `LDAP-Auth`, version 24, `ConfigurationFileName` `LDAP-Auth.xml`, the settings page under
  its name),
  `PluginConfiguration` with upstream's defaults, `GetConnectionOptions` and its certificate
  callbacks, and `LdapController.TestServerBind` with
  `LdapAuthenticationProviderPlugin.TestServerBind`: the body is saved into the
  configuration first, then connect, StartTLS, bind (`Anonymous` for an empty password, as
  Novell's client binds) and a subtree count of the base DN with Novell's filter for an empty
  one, `(objectclass=*)`, each step `Testing...` until it passes and `Error` naming the
  failure. The route is administrators only (`RequiresElevation`), answers `404` while the
  plugin is disabled, and refuses a body without `LdapServer` or `LdapBaseDn`
  (`[Required]`) with ASP.NET's validation problem. With both `UseSsl` and `UseStartTls`
  set, StartTLS is still sent over the LDAPS connection, as Novell's client sends it, and
  the server's refusal is the StartTLS step's error (`ldap3` alone would skip it). A server
  given as an IPv6 address works over TLS too: the certificate is checked against the
  address. For a host name, a certificate with no DNS name among its subject alternative
  names is matched by its subject common name, OpenSSL's fallback, which .NET uses on
  Linux.
- Sign-in (v24, `d11c86a`): `LdapAuthenticationProviderPlugin.Authenticate`,
  `LocateLdapUser`, `ConnectToLdap` and `LdapUtils.SanitizeFilter`, as the authentication
  provider the extension contributes: `Name` `LDAP-Authentication`, stored id
  `Jellyfin.Plugin.LDAP_Auth.LdapAuthenticationProviderPlugin`, so an adopted Jellyfin's
  LDAP users select it. The bind DN searches the base DN's subtree for `[UsernameAttr,
  UidAttr]` with `LdapSearchFilter`, its `{username}` replaced ignoring case, or else
  `(&<filter>(|(<attr>=<name>)…))` over `LdapSearchAttributes` with spaces removed, split on
  commas (an empty item kept), the name escaped byte for byte as `SanitizeFilter` does; the
  first entry is used, with upstream's warning when there are more. The user is found by the
  entry's uid (the external-identity store), else by the username attribute, who is then
  linked; either way only when that user's `AuthenticationProviderId` is LDAP-Auth's, so a
  local account of that name is never taken (see the divergence on uid links below). The
  password is checked by binding as the entry on a connection of its own.
  A new user is created when `CreateUsersFromLdap` is on, with both provider ids,
  `EnableAllFolders` and, when that is off, `EnabledFolders` as configured (the strings as
  given, as `SetPreference` stores them), and linked; with it off, upstream's message and a
  `401`. A returning user follows a directory rename (`RenameUser`, case-sensitive compare).
  An entry without the username attribute is a `400`, as upstream's create or rename with a
  null name throws an `ArgumentException`. The provider is enabled only with the plugin and a
  server (D3);
  upstream's `IsEnabled` is always `true`. A new user's picture is taken from the entry (see
  Profile images).
- Password change (v24, `d11c86a`): `ChangePassword`, which the user manager calls for a user
  whose `AuthenticationProviderId` is LDAP-Auth's (`POST /Users/{userId}/Password`). With
  `AllowPassChange` off it is upstream's `NotImplementedException`, a `500`. Otherwise the user's
  entry is found by their Ferrofin name as sign-in finds it (`LocateLdapUser`; no entry is
  upstream's `401`), then the bind DN, on a connection of its own, reads the root DSE's
  `supportedExtension`: with `1.3.6.1.4.1.4203.1.11.1` it sends the RFC 3062 password modify
  operation for the entry's DN without the old password; else it replaces `LdapPasswordAttribute`
  with the new password; with that empty too, upstream's `InvalidOperationException` (`Password
  attribute is not set`, a `500`). The bind DN must be allowed to set users' passwords. The
  write goes to the configured server, also for an entry the search found behind a referral
  (see Referrals).
- Password reset (v24, `d11c86a`): the same provider is the password-reset provider
  (`IPasswordResetProvider`, registered through `Extension::password_reset_providers` under the
  same name and id), so the users it creates, whose `PasswordResetProviderId` is its id, have
  their forgotten-password requests sent to it. `StartForgotPasswordProcess` answers `PinCode`
  with `PinFile` set to `PasswordResetUrl`, `$userId` replaced by the user's id (or the entered
  name's `GetMD5` when it names no account; the user manager sends such a request to the
  built-in provider) and `$userName` by the entered name lowercased (`ToLowerInvariant`), both
  ignoring case and unencoded, as upstream; with no URL, upstream's `NotImplementedException`, a
  `500`. It is enabled under the same conditions as sign-in (D3).
- Adoption (v24, `d11c86a`; owner decision D7): on a boot where LDAP-Auth has no `config.json`
  yet, an adopted Jellyfin's `{program data}/plugins/configurations/LDAP-Auth.xml`
  (`BasePlugin<T>.ConfigurationFilePath`, written by .NET's `XmlSerializer`) is read with the
  server configuration's importer. Every setting comes across, the bind password included
  (never logged). Each `LdapUsers` entry whose user still exists becomes an external-identity
  link (`LdapUid` as the subject, `ProfileImageHash` as the avatar hash); an entry for a
  deleted user is skipped. The plugin is then enabled when any user's
  `AuthenticationProviderId` is LDAP-Auth's (ignoring case), and otherwise stays off. The file
  is only read. A missing file is silent; one that cannot be read or parsed, or a write that
  fails, is a warning, and the next boot tries again (`config.json` is written last, so its
  presence means the import finished). `scripts/migrate-jellyfin.sh` copies this file of
  Jellyfin's `plugins/`, and the settings of the metadata plugins Jellyfin builds in
  (ListenBrainz among them) and of Intro Skipper, Merge Versions, File Transformation,
  OpenSubtitles and JavaScript Injector, which adoption
  imports the same way, with no uid map (`crates/ferrofin-core/src/plugin_config_adoption.rs`).
- Profile images (v24, `d11c86a`): the profile-image block of `Authenticate`,
  `LdapUtils.TryDetermineAttributeFormat`, `ProfileImageUpdater.SetProfileImage` and
  `LdapProfileImageSyncTask`. While `EnableLdapProfileImageSync` is on, `LocateLdapUser` also
  asks for `LdapProfileImageAttribute`, and a user the sign-in creates gets the first value of
  that attribute as their picture, stored as `profile.jpg` (`image/jpeg`, whatever the format,
  as upstream), its link recording the Base64 of the picture's MD5 as the avatar hash
  (`ProfileImageHash`). `LdapProfileImageFormat` reads the value: `Binary` as the bytes,
  `Base64` with `Convert.FromBase64String`'s rules (whitespace skipped, padding required, the
  unused bits of the last character ignored), `Url` by fetching it, and `Default` detects it on
  the value read as UTF-8: a control character other than tab, CR and LF, or DEL, is binary;
  else text `Base64.IsValid` accepts (which refuses non-zero unused bits before padding) is
  Base64; else an absolute `http` or `https` URL is a URL; anything else is upstream's
  `InvalidFormatException` message, not a guess. A returning user's sign-in leaves the picture
  alone, as upstream. The task (key `LdapProfileImageSync`, name `LDAP - Synchronize profile
  images`, description `Synchronizes user profile images from LDAP.`, category Application,
  every 24 hours, task id from `Jellyfin.Plugin.LDAP_Auth.LdapProfileImageSyncTask`) does
  nothing while the plugin is off, names no server, or has sync off. Otherwise, for each LDAP
  link it finds the entry by the link's uid through the user search filter (`LocateLdapUser`
  with the uid as the name); a user it does not find is a warning. With a picture there, an
  unchanged one (same hash, a picture stored) is skipped, and otherwise the old picture is
  cleared and the new one stored with its hash. Without one, `RemoveImagesNotInLdap` clears
  the user's picture and the hash.
- Admin filter (v24, `d11c86a`): the admin block of `Authenticate`. While `LdapAdminFilter` is
  neither empty nor `_disabled_` (ordinal), after the password is checked the bind DN searches,
  on a connection of its own, the subtree of `LdapAdminBaseDn` (the base DN when that is empty)
  with the filter's `{username}` replaced, ignoring case, by the entry's username attribute
  escaped as `SanitizeFilter` does. With `EnableLdapAdminFilterMemberUid` any entry found makes
  the user an administrator; otherwise one of them must be the user's entry (DNs compared
  ordinally). A new user gets the flag at creation (`false` while the filter is off, as upstream
  sets it); a returning user's flag follows it at each sign-in, and is left alone while the
  filter is off. The provider reports the flag in `ProviderAuthenticationResult.administrator`
  and the user manager applies it, because the login lock it holds does not nest.
- `LdapController.TestLdapFilters` with `GetFilteredUsers` (v24, `d11c86a`): the body
  (`UserFilterInfo`) is saved into the configuration first, then the bind DN counts the distinct
  DNs `LdapSearchFilter` finds in the base DN's subtree and, while the admin filter is on, those
  `LdapAdminFilter` finds, answering `LdapFilterResponse` (`Users`, `Admins`, `IsSubset`). As
  upstream, both filters are used as written (no `{username}` replaced) and both search the base
  DN, not `LdapAdminBaseDn`; an empty filter is Novell's `(objectclass=*)`. A directory that
  cannot be reached or refuses the bind DN is a `401` with `Failed to Connect or Bind to
  server.`; a search it fails, a filter that does not parse included, is a `400` with `User
  Filter: ` or `Admin Filter: ` before the reason, each as `LdapTestErrorResponse`
  (`{"Message": …}`).
- `LdapController.LdapUserSearch` with `LocateLdapUser` (v24, `d11c86a`): the body
  (`UserSearchAttributes`) saves `LdapSearchAttributes`, then, for a `TestSearchUsername` that
  is not empty, answers `UserSearchResponse` with the `LocatedDn` of the entry the name signs in
  as (the sign-in's own search); with no name, `{}`. A directory that cannot be reached or
  refuses the bind DN, a search it fails, and no matching entry are each a `401` with upstream's
  message (`Failed to Connect or Bind to server.`, `Error completing LDAP login while applying
  user filter.`, `Found no LDAP users matching provided username.`).
- Referrals (v24, `d11c86a`): `GetSearchConstraints` with `LdapAuthHandler`, on the three
  searches upstream sets them on: `LocateLdapUser`'s (sign-in, the password change and the user
  search), `GetFilteredUsers` (the filter test) and the admin filter's search at sign-in. A search
  reference and a `referral` result are followed alike, as the configured bind DN with its
  password, to the first of their URLs that connects and takes that bind (the URLs are
  alternatives, as Novell's `GetReferralConnection` tries them); the search there takes the
  URL's DN (else keeps its base), continues a one-level search at the base, and keeps its
  attributes, as Novell's `RebuildRequest` does. The entries found there join the search's,
  after those of the server that referred, and a referral a referred server sends is followed
  the same way. A referral none of whose URLs leads to a server that takes the bind (the name
  does not resolve, nothing answers, the TLS handshake or StartTLS fails, the bind DN is
  refused there, or the URL does not parse) is skipped (owner decision, gl-1207): the entries
  the other servers found stand, and the search logs one warning naming each server skipped
  and why. A user only a skipped referral holds is therefore not found, and signs in as no
  matching entry does: a `401`, counted toward lockout when the name is an account's (D4,
  below), as upstream counts it. A referred server that takes the bind and fails the search, a
  referral past the hop limit, and one past the budget of 10 referrals per search fail the
  whole search, naming that server (`host:port`): a server error at sign-in and in a password
  change, a `400` in the filter test, a `401` in the user search, as any failed search is. So
  does a referral that names no URL, which RFC 4511 does not allow (Novell's client throws an
  `IndexOutOfRangeException` there). The connection test's base search, the user's own bind
  (`ConnectToLdap(userDn, password)`) and the password change's write follow no referral and
  stay on the configured server, as upstream's set no search constraints: a password change for
  a user only a referred server holds is written to the configured server, which refuses it (a
  `500`) unless it holds the entry or chains the write, as upstream's.
- `POST /Ldap/TestServerBind`, `/Ldap/TestLdapFilters` and `/Ldap/LdapUserSearch` are the
  plugin's own controller, not contract operations, so they are in `handlers::PLUGIN_ROUTES`
  (matched ignoring case, as the page calls `ldap/TestServerBind` and the others so) and have no
  `handlers::VERIFIED` row; this section is their record. All three are administrators only
  (`RequiresElevation`), answer `404` while the plugin is disabled, and refuse a body that does
  not bind with ASP.NET's validation problem.
- Verified live (gl-1150, 2026-11-03), on a running server against OpenLDAP 2.6.8 in two
  containers from `contrib/ldap-test-directory/` (a directory and a partners directory it
  refers searches to): the connection test over plain LDAP, LDAPS and StartTLS with a custom
  root CA; sign-in through jellyfin-web 12.4's login form and through
  `jellyfin-apiclient-python`, the library Jellyfin MPV Shim signs in with; the settings
  page's three tests pressed in jellyfin-web; creation on and off; a rename and a uid change in
  the directory; the admin filter with the last-administrator rule; a password change by the
  RFC 3062 operation, a blank one refused; the reset URL; pictures at creation and from the
  task; a referral followed in all three modes, with no bind sent before TLS; an empty password
  with no connection made; the plugin disabled; and a directory paused, unroutable and closed.
  Adoption was checked on copies of the data directory of a stock Jellyfin 12.4 that had installed
  LDAP-Auth v24 from the official repository and created its LDAP users: they signed in to the
  same accounts, the plugin stayed off for one with no LDAP users, and a malformed
  `LDAP-Auth.xml` was a warning until it was corrected. Client certificates and the
  `memberUid` admin-filter mode are covered by the `ldap_directory` test, not by this pass.
  **Not tested:** Active Directory (and with it a forest's referrals, the `memberOf` filters AD
  setups use, and AD's own password-change rules), and a native client app.
- Accepted divergences (do NOT "fix" during sync):
  - **An empty password is refused before any connection.** Novell's client turns it into an
    anonymous bind, which upstream then refuses as not `Bound` (kept too, at the user's bind);
    `ldap3` would send it, and a directory may accept an unauthenticated bind (RFC 4513
    section 5.1.2), which would sign anyone in.
  - **Only the directory refusing the user's own bind counts as a failed sign-in** (owner
    decision D4: a directory outage is not a wrong password, and must not lock users out of
    their accounts), with no matching entry and creation turned off: each is a `401`, which the
    user manager counts toward lockout when the name signed in with is an account's (creation
    turned off only arises for a name that is not). The user's bind counts as refused only for
    the result codes that refuse credentials: `constraintViolation` (19, a password policy's
    lockout), `inappropriateAuthentication` (48), `invalidCredentials` (49),
    `insufficientAccessRights` (50) and `unwillingToPerform` (53). A directory that cannot be
    reached, does not answer within the D6 timeouts, fails the user's bind with any other code
    (`busy`, `unavailable`, `other`, …), refuses the configured bind DN, or fails the user
    search or the admin filter's search (a referred server failing it, a referral loop, the
    referral budget and a referral naming no URL included), is a `500` that is not counted. A
    local account signs in meanwhile, and an LDAP sign-in with an account's name fails after its
    own timeout without waiting for other accounts' sign-ins. Sign-ins with a name that is no
    account's (a uid or a mail, or a first sign-in) take turns, as upstream's do
    (`AuthenticateUser` locks `user?.Id ?? Guid.Empty`): during an outage each waits for those
    before it, so the second of two waits about twice the timeout (19.8 s measured with the
    directory paused). Upstream sets no timeout, so there they wait for as long as the directory
    does not answer. Whether to key that lock differently is an open owner decision (gl-1223).
    Upstream answers each of those failures with an `AuthenticationException`, a counted `401`
    (`Error completing LDAP login while applying admin filter.` for the admin filter's search).
    Ferrofin's login backoff still counts such an attempt for pacing, as it counts every attempt
    that does not succeed.
  - **The admin filter never demotes the last administrator** (owner decision D5: there must
    always be at least one administrator): removed from the directory's administrators while no
    other administrator exists, the user signs in, stays one, and the server logs a warning.
    With two or more the filter demotes as upstream does. The user manager reads the count in
    the transaction that writes the flag.
  - **An entry without the username attribute is a `400` while the admin filter is on**, as it
    is when the user is created or renamed. Upstream's `SanitizeFilter` throws a
    `NullReferenceException` on the null name first, a `500`.
  - **The filter test keeps the saved `EnableLdapAdminFilterMemberUid` when the body leaves it
    out** (a Jellyfin bug not ported). Upstream saves the missing member as `false`, and its own
    settings page never sends it, so pressing "Test filters" there turns member-uid mode off
    until the page is saved again, and the admin filter then demotes the administrators it found
    through a group. A body that sends it still sets it, and a `null` does not bind, as a C#
    `bool` refuses it.
  - **A filter the directory client cannot parse** is reported as `User Filter: Filter Error`
    (or `Admin Filter: …`): `ldap3` gives no reason. Upstream pulls Novell's parser message out of
    the exception text with a regex.
  - **A blank new password is refused** (owner decision D11) with a `400`, before any
    connection, so the directory is not touched. That is what a reset (`ResetPassword: true`)
    sends. Upstream passes it on: its `PasswordModifyOperation` then omits the new password, and
    RFC 3062 has the directory generate a random one that nobody learns. Blank means empty or
    white space, as the user manager reads it for administrators.
  - **A password change whose directory cannot be reached, or refuses the bind DN, is a `500`**,
    as at sign-in (D4). Upstream's `ConnectToLdap` throws `AuthenticationException`, a `401`.
    The connection is closed after the change; upstream's is never disposed.
  - **A password change writes only to the user's own entry.** The entry the user's name finds
    must belong to them (by its uid link, or by name for an account LDAP-Auth owns), as at
    sign-in; otherwise the change is a `401` and nothing is written. Upstream writes to whichever
    entry matched first, so a person who can make their own entry match another user's name (a
    `mail` they may edit) would have that user's new password set on their own entry. The match
    trusts the username and uid attributes, as sign-in does, so where users can write them a new
    password can still reach the wrong entry (kept as upstream by owner decision, gl-1188).
  - **A uid link to an account LDAP-Auth no longer owns is ignored** (gl-1230), as the lookup by
    name ignores such an account. Upstream's
    `GetUserById(GetLdapUser(ldapUid).LinkedJellyfinUserId)` follows the link whatever the account's
    `AuthenticationProviderId`, and Jellyfin's `AuthenticateUser` then rewrites that id to the
    provider that succeeded. So when an administrator moves a linked user to the default provider (a
    local break-glass administrator, say), or an adopted `LdapUsers` still lists such a user, a
    sign-in with another name for the entry (its uid or mail) that the directory accepts switches
    the account back to LDAP-Auth, and its local password stops working. Here the sign-in goes on as
    if no link existed: the lookup by name, then creation (which refuses a second account of the
    same name) or upstream's creation-off `401`. The link is kept, not removed, so moving the
    account back to LDAP-Auth finds it again, unless a sign-in has meanwhile linked the entry to
    another account (one it created, or an LDAP-Auth account named as the entry's username
    attribute), which takes the link over.
  - **No PIN is ever this provider's to redeem**: `RedeemPasswordResetPin` answers no match.
    Upstream throws `NotImplementedException`, which stops the redemption before a later
    provider could redeem its own.
  - **A followed referral never downgrades TLS.** Novell's client opens the referred connection
    with default options, plain LDAP with no StartTLS, and binds over it, so upstream sends the
    bind password in clear to a referred server even when it is configured for LDAPS or
    StartTLS. Here the referred connection uses what is configured: LDAPS stays LDAPS, StartTLS
    stays StartTLS, with the same certificate checks (against the referred server's name) and
    client certificate, and an `ldaps://` URL is LDAPS whatever is configured. A URL without a
    port takes the port of the protocol used, 636 for LDAPS and 389 otherwise (Novell: the
    scheme's). The bind DN and password still go to whichever server the directory names, as
    upstream sends them: a directory that can name any host in a referral can collect the bind
    password there, though with TLS configured (and `SkipSslVerify` off) that host must pass
    the certificate check first.
  - **A referral that leads to no server is skipped wherever it arrives, with a warning**
    (owner decision, gl-1207). Upstream gets this only by accident of Novell 3.6.0's search
    results: `LdapSearchResults.BatchOfResults` keeps the `LdapReferralException` a failed chase
    throws without counting it as an entry, so an iteration that has read every entry never sees
    it (`ResetVectors` drops it), one followed by another entry throws it at the next `Next()`,
    and a `referral` result that cannot be followed ends the results empty. Active Directory
    sends its search references after the entries, where the two agree: a domain-root base DN
    whose `ForestDnsZones`, `DomainDnsZones` and `Configuration` references do not resolve or
    do not answer still signs users in, while the search stays within the referral budget
    (below). With TLS configured, a referred server whose certificate is not valid for the name
    in the reference is skipped too; upstream connects to it in plain LDAP with no check (see "A
    followed referral never downgrades TLS"). The order of a search's entries and references is
    not kept here, so a reference before an entry is skipped too, and upstream logs nothing;
    here each search that skipped any logs one warning naming each server and why (a URL that
    does not parse by its reason, never quoted).
  - **A referral chain stops after 10 referrals in a row** (owner decision, Novell's default
    `HopLimit`): a referred server that refers the search on once more fails it, which is what
    stops a referral loop. Novell 3.6.0's search results restart the hop count at every
    referral they read (`LdapSearchResults` calls `ChaseReferral` with a count of 0), so there
    the limit never trips and a loop keeps opening connections.
  - **A search chases at most 10 referrals in all** (`REFERRAL_BUDGET`, a constant, not a
    setting; owner decision, gl-1208), whether each is followed or skipped: the hop limit bounds
    only a chain, an answer may carry any number of references, and every referral costs the D6
    timeouts again (5 s to connect and 10 s per operation, for each of its URLs). So this bounds
    how many referrals one search chases, and with them most of the time it can hold the
    unknown-name sign-in lock; a referral's URLs are not counted, and a sign-in with the admin
    filter on runs two searches, each with its own budget. The referral past it fails the search
    before it is chased: `the search was referred more than 10 times in all, the last time by
    <host:port>: no search follows more referrals than that`, a server error at sign-in, a `400`
    in the filter test and a `401` in the user search. A referral counts once, whatever its
    number of URLs. The hop limit is checked first, so a chain of 11 chased before any other
    referral still fails with the hop limit's error; once any other referral has been chased,
    skipped ones included, the budget runs out first. Novell 3.6.0 sets no total, so a search
    that meets more than 10 referrals works upstream and fails here: Active Directory sends one
    reference per child domain beside its `ForestDnsZones`, `DomainDnsZones` and
    `Configuration` references, so a base DN at the root of a domain with many child domains
    can pass the budget (the referrals the referred servers send count too). A base DN at the
    OU that holds the users, which has no subordinate references, avoids it.
  - **Referral URLs are read as RFC 4516 writes them**: the DN and the filter percent-decoded,
    and the URL's filter and scope used when it names them (RFC 4511 sections 4.1.10 and
    4.5.3). Novell sends the DN as written, ignores the URL's scope, and ignores a `referral`
    result's filter. A URL that is not `ldap://` or `ldaps://`, or does not parse, is skipped
    as an alternative that fails, as Novell skips one, and is never quoted in an error or a log
    (a URL extension can carry a password).
  - **A name that finds another account's entry is refused** (a counted `401`). When the name
    signed in with is a Ferrofin user's, the entry the search found must be that user's (by
    its uid link, or by name). Upstream signs in the user the name named with whichever entry
    came first, and creates or renames another account on the way, so a person who can make
    their own entry match another user's name (a `mail` or `displayName` they may edit) could
    sign in as that user with their own password. The entry's username attribute
    (`LdapUsernameAttribute`) is still trusted, as upstream trusts it: an entry with no uid link
    yet whose username attribute names an account LDAP-Auth owns is relinked to that account
    (upstream's relink after a uid change; see the next item for an account linked to a uid the
    directory still has), so that attribute must be one users cannot edit.
    In a directory where users can write their own username attribute (OpenLDAP's common
    `by self write`), a user with no account linked to their uid yet can set it to an
    LDAP-owned account's name and sign in to that account with their own password, whatever its
    rights (while the admin filter is on, the account's administrator flag then follows the
    filter for the signing-in user's own entry). When the account's own user next signs in, it
    is relinked back, so the two can keep taking it from each other, and a relink does not end a
    session already issued. The uid attribute (`LdapUidAttribute`) is trusted the same way, as
    upstream's `GetLdapUser` trusts it: a user who can write their own can set it to a linked
    user's uid and sign in to that account, which is then renamed to their own username
    attribute. Kept as upstream by owner decision (gl-1188, 2026-11-03: to be revisited if it is
    proven a security issue). The username-attribute route was then reproduced live against
    OpenLDAP, the directory administrator editing the entry standing in for a user; the uid route
    is read from the code, not run. Whether that triggers the revisit is the owner's call.
  - **An account is never relinked by name while its own uid is still in the directory**
    (owner decision, gl-1229). When the account an entry's username attribute names is already
    linked to another uid, the bind DN searches the base DN's subtree for
    `(<LdapUidAttribute>=<that uid>)`, following referrals, after the entry's own password
    binds. An entry other than the signing-in one means the name belongs to another person: the
    sign-in is a `401` (counted when the name signed in with is the account's) and the server
    logs a warning naming both entries; a password change for the account is a `401` the same
    way, and nothing is written. No entry means the uid really changed (upstream's relink
    case), and the entry is relinked; so is it when the search finds only the signing-in entry
    itself (its uid changed only in case), and when no `LdapUidAttribute` is configured, which
    leaves nothing to tell entries apart by. A directory that fails that search is a `500`, never
    a relink (D4). Upstream relinks whatever link the account has, so two entries sharing a
    username attribute (with upstream's default `cn`, two people of the same name) take one
    account from each other at each sign-in, with its libraries, history and, while the admin
    filter is on, administrator flag. An account with no link at all is still relinked by name
    as upstream does, so for accounts not linked yet the username attribute must be unique as
    well as one users cannot edit.
  - **A relink by name is written only after the password is checked.** Upstream saves it
    before it binds as the user, so a wrong password still writes it.
  - **An entry without the uid attribute is not linked.** Upstream stores it with a null
    `LdapUid`, which no lookup finds, and in doing so drops that user's earlier link and every
    other null-uid link; its profile-image sync then fails on the null uid. Such a user is
    found by name at each sign-in, and keeps the link of the uid they had.
  - **A new user is created with its provider ids and folder access in one transaction**
    (`UserManager::create_external_user`). Upstream's `CreateUserAsync` commits a local,
    passwordless user first and sets the provider ids after, a moment in which the built-in
    provider signs that user in with an empty password. The "User … has been created"
    activity entry is recorded as `CreateUserAsync` records it.
  - **Off by default** (owner decision D3): the plugin is disabled in `/Plugins` until an
    administrator enables it, and `LdapServer` seeds empty instead of
    `ldap-server.contoso.com`. Upstream's provider is always enabled and would try the
    placeholder host on every sign-in of an unknown name. An adopted `LDAP-Auth.xml` whose
    `LdapServer` is still that placeholder is imported with the server empty, and a warning
    names `LdapServer`: the plugin is on for its LDAP users but inactive until an
    administrator sets a server.
  - **No `LdapUsers` in the configuration** (D12: one store of external identities, which
    Single Sign-On's OIDC links share, that links an identity to at most one user, writes
    each link in a transaction so concurrent first sign-ins cannot lose one, and removes a
    user's links with the user): which LDAP uid belongs to which user lives in Ferrofin's
    external-identity table, so `GET /Plugins/{id}/Configuration` does not return it, and a
    `LdapUsers` member posted to it is dropped. Upstream's settings page never reads or writes
    it.
  - **An adopted `LDAP-Auth.xml` is imported once and never written back.** Upstream reads and
    writes that file as the plugin's live store; Ferrofin keeps `config.json` and the links
    table from the import on, so a change made in Ferrofin never reaches the file, which stays
    as Jellyfin last wrote it. The importer trims each value, as it does `system.xml`'s, so a
    setting with leading or trailing spaces (a bind password, say) comes across without them.
  - **Timeouts** (D6): opening a connection (the TCP connect and an LDAPS handshake) gives up
    after 5 seconds, and each operation, StartTLS included, after 10 seconds without an
    answer (a search's timer restarts with each entry). Upstream sets none, so a directory that
    stops answering holds a sign-in, and every unknown-name sign-in queued behind it, for as long
    as it does not answer.
  - **A custom root CA is the only trust anchor**: the server's certificate must chain to a
    certificate in that file, or be one of the file's certificates itself (a self-signed
    server certificate given as the root CA, which webpki alone refuses when it is marked as a
    CA, as `openssl req -x509` marks it), and it must be valid for the server's name and
    within its validity period. Upstream also rejects a name mismatch, but its chain policy
    sets `AllowUnknownCertificateAuthority`, with which .NET accepts a chain ending at a root
    that is not in the file. A root CA file with a certificate rustls cannot use as a root
    skips it, and fails only when none is usable.
  - **Unreadable certificate files** fail the test's Connect step with the reason. Upstream
    reads the client certificate before its `try`, so the request fails with a `500`; a client
    certificate is read here only for a TLS connection, where it is used.
  - **Error wording**: `Error` is the RFC 4511 result name (spelled as Novell's client does,
    `Invalid Credentials`) with the server's diagnostic, or the transport's own message
    (rustls' certificate errors, `could not connect to host:port within 5 seconds`, `the
    directory closed the connection: …`). Upstream reports the Novell exception's message.
  - **The base search asks for no attributes** (`1.1`), and neither do the filter test's
    searches or the admin filter's at sign-in: they read only DNs, the same either way, without
    the directory sending every entry's attributes. A search reference fails the connection
    test's base search with Novell's `Search result reference received, and referral following
    is off`, as upstream's iterator throws on one there.
  - **Certificate checks are webpki's** beyond the name and the trust anchor: X.509 v3
    certificates only, no SHA-1 signatures in a chain, the `serverAuth` extended key usage
    when the certificate lists any, and no revocation check (.NET checks revocation online,
    ignoring an unknown status).
  - **The common-name fallback is Ferrofin's own, and narrower**: an exact match ignoring
    case, with no wildcard, for a host name only (never for an IP address), and off
    whenever any root in the root CA file or the system store, or any intermediate the
    server presents, carries name constraints, since webpki checks those against
    alternative names only. A legacy certificate naming its host only as a wildcard or an
    address in the common name may connect upstream and is refused here; both fail closed.
  - **A stored `LdapProfileImageFormat` that names no format** reads as `Default`, so one bad
    value cannot make the configuration unreadable. .NET's deserializer fails the whole
    configuration and the plugin starts from its defaults.
  - **A picture given as a URL is fetched under the server's image download limits**, through
    the `RemoteImageFetcher` seam over the providers' download path: a private address is
    refused, on the request and on every redirect, unless `image_private_http_allow` lists it
    (gl-1096); the body is read under `image_download_max_mb` (gl-1095); and it must start
    like an image. Upstream fetches it with the default `HttpClient`, so a directory entry
    could make the server read an internal service. A refused or failed fetch is a warning.
  - **A picture that cannot be read is a warning for that user, never a failure.** Detection
    that fails, Base64 that does not decode or a download that fails leaves a new user without
    a picture (the sign-in succeeds; at sign-in a picture or hash that cannot be stored is a
    warning too) and leaves the task's user as they were while it goes on to the next.
    Upstream's exceptions fail the sign-in of the user it has just created, before it links
    them, or stop the whole task. A search the directory fails for one user is a warning and
    the next user is synced, as upstream catches that `AuthenticationException`; a user's
    picture or link that cannot be stored fails the task, as upstream's.
  - **A new user is linked before their picture is read**, and the picture's hash is recorded
    once it is stored, so a concurrent sign-in finds the account by its uid while a URL picture
    downloads. Upstream links after the picture. The download still runs inside the sign-in, as
    upstream's does, bounded by the image download limits (the provider timeout and the origin's
    pacing); a slow picture host therefore delays the first sign-ins that wait on the same
    login lock.
  - **The task fails when the directory cannot be reached or refuses the bind DN**, naming the
    step, at the first user. Upstream catches that `AuthenticationException` for each user and
    goes on, so every user would wait out the connect timeout (D6) in turn and the run would
    report completed with nothing synced.
  - **An entry without the picture attribute is logged at debug**: most users have none, and
    the task would warn about each of them every day. Upstream's `GetAttribute` warns.
  - **The task skips a link whose user is gone and a link with an empty uid.** Links go with
    their user, so only a deletion racing the task leaves the first; upstream's
    `NullReferenceException` stops the task there. An empty uid finds nothing, so it is not
    searched for; upstream searches and warns, as the task does here.
  - **The sync asks for the picture attribute only when it is named**: an empty
    `LdapProfileImageAttribute` is not sent in the search's attribute list, since no entry has
    an attribute without a name. Upstream sends the empty name.
  - **An error's value is redacted**: a detection error names a URL by its scheme and host
    (`redact_url`, which leaves a `file:` URL whole) and any other value by its length only,
    and so does a failed fetch (the `Url` format set for an attribute that holds no URL
    included), so a web URL's path and credentials, or an attribute that is not the picture (a
    password hash, a whole encoded image), stay out of the log. A detection error still names
    the scheme of a value that has one, as upstream's does. Upstream's message quotes the
    value whole.

### JavaScript Injector
- Ferrofin files: `crates/ferrofin-extensions/src/javascript_injector.rs` and `javascript_injector/`
  (the bundles, the loader, the logo, Ferrofin's name and version, and the registrations), the
  `JavaScriptInjectorManager` trait in `crates/ferrofin-traits/src/javascript_injector.rs`, the
  routes in `crates/ferrofin-api/src/handlers/javascript_injector.rs`, the `/web` layers
  (`inject_web_index`, `brand_web_file`, `replace_web_logo`) in `apps/ferrofin-server/src/lib.rs`,
  and vendored assets `crates/ferrofin-extensions/assets/javascriptinjector/`: the settings page,
  its stylesheet, and the code editor (cdnjs's builds of CodeMirror 5.65.16 and JSHint 2.13.6, whose
  notices are in `about.hbs` and `contrib/debian/copyright`). Ferrofin's own files there are
  `ferrofin-logo-setting.html` and `logo/`.
- Ported (`1bfbce1`, tag `4.2.0.0`): the configuration and the save-time sanitizer of its entries
  (`XmlSanitizer`; an empty name becomes "My Custom Script"), the settings page with its editor,
  listed in the dashboard menu as **JS Injector** (icon `code`), the four routes
  (`/JavaScriptInjector/public.js`, `/JavaScriptInjector/private.js`,
  `/JavaScriptInjector/vendor/{fileName}`, `/JavaScriptInjector/Configuration/configPage.css`), the
  bundles (`JavaScriptInjectorController`, the escaping and `IsValidSrc` included), the loader block
  added before the last `</body>` of `index.html` (upstream's string, copied verbatim), and
  `JavaScriptRegistrationService`'s rules and messages (`ValidatePayload`: ids at most 100 UTF-16
  code units, names 200, code 524,288). A plugin settings save takes up to 30,000,000 bytes,
  Kestrel's default, as Jellyfin does (`POST /Plugins/{pluginId}/Configuration`). The routes answer
  `404` while the plugin is disabled, as on a Jellyfin whose disabled plugin is not loaded; changes
  apply at the next page load, with no restart.
- Adoption and export (`1bfbce1`; owner decisions D3 and D10): on a boot where the plugin has no
  `config.json` yet, an adopted Jellyfin's
  `plugins/configurations/Jellyfin.Plugin.JavaScriptInjector.xml` is imported once
  (`crates/ferrofin-core/src/plugin_config_adoption.rs`): the administrator's `CustomJavaScripts`
  with their switches, `AllowExternalScriptUrls` and `DisableScriptInjectionMiddleware`.
  `export-jellyfin` writes the administrator's scripts into the plugin's settings file, with an
  empty `PluginJavaScripts`; no gate run has Jellyfin's plugin read it ([`EXPORT.md`](EXPORT.md)).
- Accepted divergences:
  - **Nothing is written to the web directory** (D1). `Plugin.InjectScript`,
    `Plugin.OnUninstalling`, the `JavaScriptInjectorStartup` task and
    `TransformationPatches.IndexHtml` are not ported: the loader is added to `index.html` in the
    response, on every `/web/` load, whether or not File Transformation is enabled, so it works on
    the release image's read-only web directory and the files stay as shipped.
    `DisableScriptInjectionMiddleware` is stored, adopted and exported, and has no effect.
  - **A block an earlier version of the plugin wrote into `index.html` is removed from the
    response** (D1), and the current loader goes in while the plugin is enabled. Upstream's layer
    skips a page holding a BEGIN comment. A BEGIN comment with no END after it stays, and the loader
    still goes in.
  - **The `index.html` answer.** A page the plugin leaves unchanged keeps the inner answer's
    headers; upstream rewrites the content type and strips the validators of every HTML answer.
    Besides `Range` and `If-Range`, which upstream drops too, `If-None-Match` and
    `If-Modified-Since` are dropped from the request, so a browser holding the page from before the
    plugin was enabled gets the loader at its next load, where upstream answers `304` and the cached
    page runs without it. They are dropped while the plugin is disabled too, so the page is then
    always a whole `200`; upstream's disabled plugin is not loaded and a `304` still happens. A
    failure reading the page answers `500` with `ExceptionMiddleware`'s text, where upstream
    rethrows to it. A page that is not UTF-8 goes out as it came, without the loader (logged at
    `debug`); upstream decodes it with replacement characters and injects anyway.
  - **The bundles are built once per configuration save**, not per request: they depend on nothing
    else, and `public.js` is fetched anonymously on every page load.
  - **An anonymous `private.js` is `401` even while the plugin is disabled**: the caller is checked
    first, as for LDAP-Auth's routes. Upstream's route is not registered then, so `404`.
  - **`IsValidSrc` parses an absolute URL by WHATWG rules** (the `url` crate), where upstream uses
    `Uri.TryCreate`; the two can disagree on malformed input.
  - **A stored entry with a member of the wrong kind is skipped** with a warning naming its list and
    position, never its text (a save stores list elements as posted). Upstream's typed configuration
    cannot hold one.
  - **Registration is a trait, for compiled-in extensions** (D2). Upstream's reflection entry point
    (`PluginInterface`, which other .NET plugins call) is `JavaScriptInjectorManager`'s
    `register_script`, `unregister_script` and `unregister_plugin_scripts`; WASM plugins have
    `web-transforms` instead. A registration made while the plugin is disabled is saved, and the
    script is there when it is enabled, since Ferrofin enables a plugin without a restart; on
    Jellyfin a disabled plugin is not loaded and the call finds nothing. Registering an id again
    sets its `Enabled` back to the registration's, as upstream's `UpdateScriptEntry` does, so an
    extension that registers at every start turns a script an administrator switched off back on.
  - **Adoption leaves out `PluginJavaScripts`, and the export writes it empty** (D3, D10). Those
    scripts belong to .NET plugins that do not run in Ferrofin, and on Jellyfin each plugin
    registers its own again at every start.
  - **The exported XML** writes an entry's members in alphabetical order (the JSON map's), as File
    Transformation's entries are; `XmlSerializer` reads a class's members in any order, and the
    top-level members keep their declaration order. Its shape was read from the plugin's C# classes,
    not captured from a Jellyfin with the plugin installed.
  - **Ferrofin's logo** (D5 and D6; D7, which kept Jellyfin's name, gave way to the next item).
    Ferrofin adds a `ReplaceJellyfinLogo` setting (on by default, and when stored without it; the
    export reports it when off and never writes it) and a **Use
    Ferrofin branding** checkbox, which `build.rs` inserts into the staged copy of the vendored page
    after the "Allow external script URLs" block (the build fails if the page loses that anchor).
    While the plugin is enabled and the box ticked, the `/web` files holding jellyfin-web 12.4's
    square Jellyfin logo (`icon-transparent`, `notificationicon`, the favicon and the touch icons,
    listed in `javascript_injector/logo.rs`) answer with Ferrofin's mark, compiled in: the favicon
    and the touch icons at their sizes (`touchicon512` scaled up from the 400 px mark), and the 400
    px mark for `icon-transparent` (536 px upstream) and `notificationicon` (440 px), which the page
    scales. The two wide banners stay Jellyfin's: Ferrofin has no art of that shape (D6; the art
    they need is specified in gl-2092). The logo files go out with `Cache-Control: no-cache` whatever
    the switch, so a change reaches a browser at its next load. With the box ticked, `index.html`
    links the favicon and the touch icon under a URL of Ferrofin's own (`?ferrofin=` and the image's
    hash, `logo::icon_links`): Chrome keeps a page's icon by its URL and does not fetch it again when
    the page is opened anew (a reload does), so an icon it stored under jellyfin-web's URL would
    otherwise stay in the tab. Upstream has none of this.
  - **Ferrofin's name** (the branding plan's D1 and D4). The same switch, and the plugin enabled,
    put "Ferrofin" for "Jellyfin" in what `/web` sends: `index.html`'s `<title>` and
    `application-name`, `manifest.json`'s `name` and `short_name`, and the values of the 19
    translation keys whose English text uses Jellyfin for this server (`KEYS` in
    `javascript_injector/branding.rs`: every key naming it but `LabelDisplayLanguageHelp`, Jellyfin's
    translation project, and `ConfirmEndPlayerSession`, the app on another device), case-sensitive,
    in every translation file. Lower-case `jellyfin`, other scripts and every other key are left
    alone, and so are `ProductName` and `Version` in the API. The manifest and the translation files
    go out whole, `no-cache`, with an `ETag` of what was sent, whatever the switch or the plugin's
    enabled flag. Upstream has none of this.
  - **Ferrofin's version** (the branding plan's D2 and D3). The same switch, and the plugin enabled,
    end `private.js` with a script (`VERSION_SCRIPT` in `javascript_injector/branding.rs`) that shows
    `ferrofin_health::RELEASE_VERSION` in place of the version jellyfin-web 12.4 reads from
    `/System/Info`, in the drawer header (`DrawerHeaderLink.tsx`) and in Dashboard → Server's "Server
    version" row (`ServerInfoWidget.tsx`, matched by position, since its labels are translated). It
    changes the text node in place and again after DOM mutations, at most once a frame, and leaves
    a line that is not a version alone. It is not a registered script, so it is not under Plugin Scripts and an
    administrator cannot switch it off apart from the box. "Web version", "Build version" and the
    API's `Version` (12.4.0) are unchanged. Upstream has none of this.

### SmartLists
- Pin: tag `v12.3.1.0` (`157205362688658d14e765d797eac25d87dee36a`), the latest stable release
  when the port started (2026-12-26); the `v12.4.0.x` tags are release candidates and are not
  pinned. Bump to a stable `v12.4.x` once one ships, porting the delta.
- License: AGPL-3.0, kept on every ported file ([EXTENSIONS.md](EXTENSIONS.md#smartlists)).
- Ferrofin files:
  - the extension (`/Plugins` presentation, settings, page registration):
    `crates/ferrofin-extensions/src/smart_lists.rs` (upstream `Plugin.cs`,
    `Configuration/PluginConfiguration.cs`);
  - the saved list: `src/smart_lists/model.rs` (`Core/Models/*`, `Core/Enums/*`,
    `Core/QueryEngine/Expression.cs`, `Core/Constants/MediaTypes.cs`'s names);
  - the list folders: `src/smart_lists/store.rs` (`Services/Shared/SmartListFileSystem.cs`,
    `Services/Playlists/PlaylistStore.cs`, `Services/Collections/CollectionStore.cs`,
    `Services/Shared/StorageMigrationHostedService.cs`, `Utilities/FileSystemHelper.cs`);
  - the admin page, `Configuration/config.html` and the 17 scripts and stylesheet its `GetPages`
    registers, copied unchanged into `crates/ferrofin-extensions/assets/smartlists/` with the
    plugin's `LICENSE` (`build.rs`, `SMART_LISTS_REV`);
  - the `/Plugins/SmartLists` admin routes (`Api/Controllers/SmartListController.cs`'s list,
    field, user, library, enable and disable actions, `Api/Filters/SmartListsProblemDetailsAttribute.cs`):
    `crates/ferrofin-extensions/src/smart_lists/service.rs` behind the
    `crates/ferrofin-traits/src/smart_lists_api.rs` seam, with the handlers and the filter in
    `crates/ferrofin-api/src/handlers/smart_lists.rs`; the checks in
    `src/smart_lists/validation.rs` (`Utilities/InputValidator.cs`). Tests: `service/tests.rs`,
    the filter's cases transliterated from `DateUtilsAndFilterTests.cs` (the ProblemDetails
    region), `crates/ferrofin-api/tests/smart_lists_handlers.rs`, and `InputValidatorTests` in
    `validation/tests.rs`.
  - the rule data: the `SmartListCatalog` seam (`crates/ferrofin-traits/src/smart_lists.rs`),
    its batch reads in `crates/ferrofin-core/src/smart_list_catalog.rs` (Ferrofin's own, each
    query pinned by an `EXPLAIN QUERY PLAN` test), and the operands built from them in
    `src/smart_lists/operand.rs`, `factory.rs` and `ancestors.rs` (`Core/QueryEngine/Operand.cs`,
    `Factory.cs`, `AncestorValueResolver.cs`);
  - the engine: `src/smart_lists/fields.rs` (`FieldRegistry.cs`), `engine.rs` and its operators
    (`Engine.cs`), `name_formatter.rs`, `aspect_ratio.rs` and `prefilters/`
    (`Core/QueryEngine/Prefilters/*`);
  - sorting and limits: `src/smart_lists/orders.rs` and `orders/` (`Core/Orders/*`,
    `MultiSortPipeline`, `NaturalStringComparer`), the limits in `smart_list.rs`;
  - the evaluation and the playlists: `src/smart_lists/smart_list.rs` and
    `smart_list/containers.rs` (`Core/SmartList.cs`), `playlists.rs` (`PlaylistService.cs`) over
    the `SmartPlaylistStore` seam, implemented in
    `crates/ferrofin-core/src/collection_manager/smart_playlists.rs`;
  - the collections: `src/smart_lists/collections.rs` (`CollectionService.cs`,
    `RefreshQueueService.ProcessCollectionRefreshAsync`, `CollectionNameConflict.cs` in
    `service.rs`) over the `SmartCollectionStore` seam, implemented in
    `crates/ferrofin-core/src/collection_manager/smart_collections.rs` (the box set created
    locked with its tether in `create_collection`'s transaction, then members, aggregate,
    lock, tether, Tmdb id, `DisplayOrder` and custom metadata written in one transaction and
    re-rated). Tests: `collections/tests.rs`, `smart_collections/tests.rs` (with the
    `EXPLAIN QUERY PLAN` pin of its record read), the collection cases of `service/tests.rs`
    and `refresh/*/tests.rs`;
  - refreshing: `src/smart_lists/refresh.rs` and `refresh/` (`RefreshQueueService.cs`,
    `RefreshStatusService.cs`, `ManualRefreshService.cs`, `AutoRefreshService.cs` with its
    schedule checks in `refresh/schedule.rs`, `AutoRefreshHostedService.cs` in the server
    wiring, `CleanupTask.cs`), the refresh, status and timer routes, the library-change
    subscription in `apps/ferrofin-server/src/state.rs` and the user-data listener added to
    `crates/ferrofin-core/src/user_data_manager.rs`;
  - adoption and export of `Jellyfin.Plugin.SmartLists.xml`: the SmartLists entry of
    `apps/ferrofin-server/src/export_cmd/plugins.rs`, its `TimeSpan` members converted by
    `crates/ferrofin-common/src/xsd_duration.rs`; Differences: `Location` is root-relative, as the other ported
    `CreatedAtAction`s are. A body the list converter refuses is keyed `$` without
    System.Text.Json's ` Path: … | LineNumber: …` suffix. Success bodies are serde JSON (member
    order may differ, non-ASCII not `\u`-escaped); problem documents are byte-faithful. A
    `{x,y}` quantifier with x > y, which fancy-regex reads as text, is refused with .NET's
    message, as .NET refuses it.
- Ported: the plugin's identity (id, name "SmartLists", version 12.3.1.0, description), off by
  default; its configuration with upstream's initializers, its setters (`AllowedUserPageUsers`
  lower-cased, a `ProcessingBatchSize` below 1 read as 300), `MigrateLegacyConfiguration`
  (`DefaultHideWhenEmpty` into `DefaultMinItems`), and its enum members stored by name as
  Jellyfin's enum converter stores them (the page posts `DefaultScheduleDayOfWeek` as a
  number), on save and on read; the admin page; the list model with the JSON shape
  `SharedJsonOptions` gives it (members written as upstream writes them, `null` included,
  `DayOfWeekAsIntegerConverter`, `TimeSpan`'s constant format, `System.Text.Json`'s string
  escaping), `SmartListDtoJsonConverter`'s choice of kind, `MigrateLegacyFields`, the load
  post-processing (`ApplyPostProcessing`, the include-only migration), the lookup across the
  three layouts, the atomic save, `MigrateToUserPlaylists`, delete, and the storage migration.
- Tests: upstream's `SmartListFileSystemMigrationTests` (v12.3.1.0) are transliterated in
  `src/smart_lists/store/tests.rs`. The plan's `SavedListJsonTests` and
  `StorageMigrationHostedServiceTests` first ship in `v12.4.0.4-rc`; their cases over code that
  is unchanged between the pin and that tag are transliterated too (`model/tests.rs`,
  `store/tests.rs`), and those over the release candidate's new `ListedUsersCanManage` are not.
  Not transliterated yet: the `CollectionSearchDepth` assertion of
  `PureIncludeOnlyCollection_KeepsCollectionSearchDepthReachable` (comes with the engine);
  `ConvertingAPlaylistToACollection_DropsMaxPlayTime` (`DtoMapper`) is in `store/tests.rs`;
  `Cancelled_Throws_AndWritesNoMarker` and `Stop_IsANoOp` test the hosted-service plumbing the
  port has no counterpart of.
- Taken from `v12.4.0.4-rc` ahead of the pin, both bug fixes: saves and deletes of list files run
  one at a time (`WithConfigWriteLockAsync`: two saves of one list share its `config.json.tmp`),
  and a playlist the by-id lookup finds only by scanning has its legacy single-user members
  folded into `UserPlaylists`, as one found by its path does.
- Accepted divergences, all on input no version of the plugin writes: an enum number the enum
  does not define is refused (`System.Text.Json` stores it, and a list file whose `Type` is such
  a number still loads, as upstream's does); a member given twice in a request body is refused
  (upstream keeps the last; a file keeps the last, as upstream); a `Name` of `null` is refused
  (upstream stores the null); `Enum.TryParse`'s comma-separated flag names are not read; and a
  list's members are written base class first (`System.Text.Json` writes a derived class's own
  members first), which no reader tells apart.
- Refreshing: the queue runs one list at a time, deduplicated by list id with the triggering
  users merged; status and history as upstream reports them (one history entry per list); the
  automatic refresh batches library and user-data changes for 3 seconds, as upstream does, and
  ignores removals, as upstream does; schedules are checked every quarter hour in the server's
  local time (an interval in UTC); the cleanup task runs on Sundays at 04:00. Tests:
  `refresh/*/tests.rs` (upstream has no tests of these services at the pin; the cases are
  Ferrofin's own over the C#'s behaviour), the routes in
  `crates/ferrofin-api/tests/smart_lists_handlers.rs`.
- Collections: one server-wide box set per list, its rules read in the owner's context; the
  pool reads box sets, playlists and Live TV channels for the owner outside the library scope,
  as `GetAllMedia` does. A refresh writes the members and `FinalizeCollectionMetadataAsync` in
  one save (upstream saves twice); the formatted name is written by the refresh itself rather
  than left to the queued metadata refresh. A new box set's first refresh (the `FullRefresh`
  `CreateCollectionAsync` queues) is awaited before that save rather than queued: upstream's
  refresh works on the shared item instance, Ferrofin's on a row it read, so a queued one
  still running would write the box set back without the finalized metadata. The images of a collection (uploaded covers, the
  collage and its badge) come with the images item below.
- The user page: `UserPagesController` (the page, or upstream's "disabled" page, for a user the
  access rule refuses), `UserSmartListController` but its image routes (which come with the
  images item below) and `RequireUserPageAccessAttribute` with `UserPageAccess` in
  `crates/ferrofin-extensions/src/smart_lists/service/user.rs`, `user-playlists.html` vendored
  beside the admin page. Upstream's Plugin Pages sidebar entry needs that separate plugin; as
  upstream without it, the page is reached at `/Plugins/SmartLists/Pages/UserPlaylists`. An
  unreadable plugin configuration fails closed, as `Plugin.Instance` null does. Tests:
  `UserPageAccessTests` and `RequireUserPageAccessAttributeTests` transliterated in
  `service/user/tests.rs`, but `UserApiController_IsBehindTheFilter` (reflection over the
  controller; every user route calls the check instead, which the route tests pin) and
  `AllowAnonymousAction_IsSkipped` (no user route carries `[AllowAnonymous]`); the routes'
  binding and rendering in `crates/ferrofin-api/tests/smart_lists_handlers.rs`.
- Open items, in this order: the
  round-robin, similarity, rule-block and external-list orders (each stands as `NoOrder`
  meanwhile), `SimilarTo` scoring (a playlist or collection refresh of a list with a
  `SimilarTo` rule fails with "'Similar To' rules are not supported yet; … was left
  unchanged" meanwhile, since its other rules alone would match more than upstream's list),
  external lists (IMDb, MDBList, Trakt, TMDB, Letterboxd, ListenBrainz, Scrob; a
  list with an `ExternalList` rule fails with upstream's "could not fetch" message meanwhile),
  images (`SmartListImageService`, `CollageBuilder`), and backups (`BackupService`,
  `BackupTask`).
### OpenSubtitles
- Ferrofin files:
  - the provider: `crates/ferrofin-providers/src/opensubtitles.rs` (`OpenSubtitleDownloader`,
    `OpenSubtitlesAuthenticator`, `OpenSubtitlesApi`, `RequestHandler` and the plugin's id, name
    and version), `opensubtitles/client_side_rate_limiter.rs` (`ClientSideRateLimitedHandler`)
    and `opensubtitles/api_backoff.rs` (`ApiBackoff`);
  - the settings page, `Web/opensubtitles.html` and `Web/opensubtitles.js` copied unchanged
    into `crates/ferrofin-providers/assets/plugins/opensubtitles.{html,js}` and served as the
    pages `opensubtitles` and `opensubtitlesjs` (`config_pages`);
  - the registration (default settings, pages, the settings-save hook) in
    `apps/ferrofin-server/src/state.rs`, the move of the settings stored under Ferrofin's
    earlier id in `crates/ferrofin-core/src/plugin_manager.rs` (`move_plugin_state`), and the
    export in `apps/ferrofin-server/src/export_cmd/plugins.rs`;
  - the login check `POST /Jellyfin.Plugin.OpenSubtitles/ValidateLoginInfo` in
    `crates/ferrofin-api/src/handlers/subtitles.rs`; the search and download routes are
    Jellyfin's own, whose `handlers::VERIFIED` rows record the provider at this pin;
  - the rate-limit policy in [`PROVIDER_RATE_LIMITING.md`](PROVIDER_RATE_LIMITING.md#opensubtitles).
- Ported (`3e1ea64`, v25 and PR 232): the search and the download (`OpenSubtitleDownloader`),
  the login shared by both and reused until 5 minutes before its expiry, the login backoff and
  `CredentialsInvalid` (`OpenSubtitlesAuthenticator`), the rate limiter, its backoff and the
  `426 Upgrade Required` latch (`ClientSideRateLimitedHandler`, `ApiBackoff`), the hash-only
  search and the once-a-minute 429 warning, the `Api-Key` on every request, the GET of the
  download link and each of its redirects included (gl-2132), the login check, the plugin's identity
  (`4b9ed42f-5185-48b5-9803-6ff2989014c4`, "Open Subtitles", 25.0.0.0; settings saved under
  Ferrofin's earlier id move to it), and the settings page, which reads the configuration,
  checks the account with `ValidateLoginInfo` and saves it with `CredentialsInvalid` cleared.
  Upstream's `ClientSideRateLimitedHandlerTests`, `ApiBackoffTests` and `LoginInfoTests` are
  transliterated beside the code.
- Adoption and export: on a boot where the plugin has no `config.json` yet, an adopted
  Jellyfin's `plugins/configurations/Jellyfin.Plugin.OpenSubtitles.xml` is imported once
  (`Username`, `Password`; not `CredentialsInvalid`, which the first login finds again).
  `export-jellyfin` writes all three.
- Accepted divergences:
  - **Ferrofin's `User-Agent`.** Every request sends `Ferrofin/<release>`; the plugin sends
    the server's name and version and `Jellyfin-Plugin-OpenSubtitles/<version>`.
  - **An `ApiKey` setting.** Ferrofin's configuration has an `ApiKey` member that replaces the
    shared key (the plugin's `OpenSubtitlesPlugin.ApiKey` constant) when set, everywhere
    the plugin sends that key, the download link and its redirects included. The settings
    page does not show it, and keeps it on save, since it saves the configuration it read.
  - **The 426 messages name Ferrofin** (gl-2107). After a `426 Upgrade Required`, the failed
    download, the login check and the log line say to update Ferrofin, which carries the
    provider; the plugin's say to update the plugin.
  - **Each redirect of the download link takes a place in the rate limiter's window** (gl-2107).
    The plugin's handler sees only the final response.
  - **The download link is checked against private addresses** (gl-1160, owner decision
    2026-11-03), on the link and every redirect, unless `subtitle_private_http_allow` lists the
    host ([CONFIG.md](CONFIG.md)). The plugin fetches it with a default `HttpClient`.
  - **A refused account is marked only while the settings still name it** (gl-2106). The plugin
    marks whatever its settings hold when the refusal comes back. **A login check that works
    clears the mark** for the account it checked; the plugin leaves that to its settings page's
    save, which clears it here too.
  - **A failed `/download` reply is read** (gl-1644): its 406 count and reset time stop downloads
    until the reset, where the plugin's `ApiResponse` reads no data from a failed reply and its
    406 branch never runs; past the reset time, a spent session whose token expired or whose
    quota read is refused logs in afresh; a reply with a `null` `remaining` or a `reset_time_utc`
    that is not a date is still read. A reply that does not parse leaves its body out of the
    message (it may hold the one-time link).
  - **The subtitle file's bytes** (gl-1644): bytes not valid in the file's charset are handed on as
    sent, where `ReadAsStringAsync` writes U+FFFD; UTF-32 is not read, and a declared ISO-8859-1
    or us-ascii reads as windows-1252.
  - **A perfect-match search without a hash logs the item id** (gl-2108), not the media path
    (`docs/conventions/LOGGING.md`).
  - **An absent `upload_date`** leaves the candidate's `DateCreated` out, where the plugin's
    `DateTime` sends 0001-01-01.
- Not yet ported, each with its fix path: with an API key and no account, a manual search still
  searches, where the plugin's finds nothing (gl-808, owner decision).
