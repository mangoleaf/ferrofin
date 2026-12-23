//! Previews derived from the credits end — port of the plugin's
//! `Analyzers/AnimePreviewDeriver` (intro-skipper `12.0` `e29a760`: the
//! last-run anchor and `SourceHash`, `fe9ada2` PR 1112's clear of a stale
//! derived preview, and PR 1180's capped minimum and window-end reach).
//!
//! A season that derives its previews (its choice, `ShouldDerivePreview`,
//! while `ScanPreview` is on) gets, on each episode whose credits end early
//! enough, a Preview segment from the end of its last credits run to the end
//! of the episode. The row carries the hash of the credits rows it derives
//! from, and the `CreditsDerived` provenance: the Credits pass judges it
//! stale, the Preview pass leaves it alone, and any other preview outranks
//! it.

use ferrofin_model::intro_skipper::{AnalysisMode as Mode, SegmentSource};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::intro_skipper::{StoredSegment, is_valid};

use super::DetectSegmentsTask;
use super::engine::{EpisodeState, Item};

/// `ShortestTailSeconds`: the shortest tail after the credits a season that
/// derives previews keeps for the preview. Next-episode previews after an
/// anime ending can run under the minimum credits duration, which the
/// credits pass otherwise extends the credits over.
pub(super) const SHORTEST_TAIL_SECONDS: i32 = 5;

/// `StartTolerance`: an existing preview this close to the computed one is
/// left as it is (Chromaprint times are quantised to about 0.124 s).
const START_TOLERANCE: f64 = 0.5;

/// `MinimumDuration`: a derived preview's minimum, the configured preview
/// minimum capped at [`SHORTEST_TAIL_SECONDS`].
pub(super) fn minimum_duration(minimum_preview_duration: i32) -> i32 {
    minimum_preview_duration.min(SHORTEST_TAIL_SECONDS)
}

/// `CreditsWindowEndReach`: how close to the window end a credits candidate
/// may end before the credits pass extends it to the end instead of leaving
/// the tail for a derived preview.
pub(super) fn credits_window_end_reach(
    minimum_credits_duration: i32,
    minimum_preview_duration: i32,
) -> i32 {
    SHORTEST_TAIL_SECONDS
        .min(minimum_credits_duration.max(minimum_duration(minimum_preview_duration)))
}

/// `CreditsRuns`: the episode's credits rows merged into runs, rows that
/// overlap or touch forming one, ordered by start.
fn credits_runs(segments: &[StoredSegment]) -> Vec<(f64, f64)> {
    let mut rows: Vec<(f64, f64)> = segments
        .iter()
        .filter(|s| s.mode == Mode::Credits)
        .map(|s| (s.start, s.end))
        .collect();
    rows.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut runs: Vec<(f64, f64)> = Vec::new();
    for (start, end) in rows {
        match runs.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => runs.push((start, end)),
        }
    }
    runs
}

/// `SourceHash`: the hash the run's automatic credits rows share, or
/// `fallback` (the current Credits hash) when it has none with a hash (a
/// user's credits); `None` when they carry different hashes.
fn source_hash(segments: &[StoredSegment], run: (f64, f64), fallback: &str) -> Option<String> {
    let mut hashes: Vec<&str> = segments
        .iter()
        .filter(|s| {
            s.mode == Mode::Credits
                && !s.is_user_provided
                && !s.config_hash.is_empty()
                && s.start <= run.1
                && s.end >= run.0
        })
        .map(|s| s.config_hash.as_str())
        .collect();
    hashes.sort_unstable();
    hashes.dedup();
    match hashes[..] {
        [] => Some(fallback.to_owned()),
        [hash] => Some(hash.to_owned()),
        _ => None,
    }
}

/// `Compute`: the preview to write after `credits`, or `None` when there are
/// no valid credits, less than `minimum` remains before `preview_end`, or an
/// existing preview already matches both ends within [`START_TOLERANCE`].
fn compute(
    preview_end: f64,
    credits: Option<(f64, f64)>,
    existing: &[(f64, f64)],
    minimum: f64,
) -> Option<(f64, f64)> {
    let (start, end) = credits?;
    if !is_valid(start, end) || preview_end - end < minimum {
        return None;
    }
    let matched = existing.iter().any(|&(s, e)| {
        is_valid(s, e)
            && (s - end).abs() <= START_TOLERANCE
            && (e - preview_end).abs() <= START_TOLERANCE
    });
    (!matched).then_some((end, preview_end))
}

impl DetectSegmentsTask {
    /// `AnimePreviewDeriver.DeriveAsync`: creates or refreshes the derived
    /// preview of each `selected` item whose credits end at least `minimum` seconds
    /// before it does, under the hash of the credits rows it derives from
    /// ([`source_hash`], `credits_hash` for a user's), and with `settle` marks
    /// the item's Preview analysed. An item holding any other preview (a
    /// chapter's, a user's) keeps it, unsettled, so its Preview pass can
    /// retire that row once it is stale. A derived preview the credits no
    /// longer give is deleted. Whether anything was written or deleted, so the
    /// season republishes.
    ///
    /// # Errors
    /// A store read or write failed.
    pub(super) async fn derive_previews(
        &self,
        (items, selected): (&mut [Item], &[usize]),
        (credits_hash, minimum): (&str, i32),
        settle: bool,
    ) -> Result<bool, ServiceError> {
        let minimum = f64::from(minimum);
        let mut changed = false;
        for &index in selected {
            let item = &mut items[index];
            let id = item.entry.episode_id;
            let segments = self.actions.segments(id).await?;
            if segments
                .iter()
                .any(|s| s.mode == Mode::Preview && s.source != SegmentSource::CreditsDerived)
            {
                continue;
            }
            let derived: Vec<&StoredSegment> = segments
                .iter()
                .filter(|s| s.mode == Mode::Preview)
                .collect();
            let credits = credits_runs(&segments).last().copied();
            let preview_end = item.entry.duration;
            let existing: Vec<(f64, f64)> = derived.iter().map(|s| (s.start, s.end)).collect();
            let hash = credits.and_then(|run| source_hash(&segments, run, credits_hash));
            let derivable = credits
                .is_some_and(|(start, end)| is_valid(start, end) && preview_end - end >= minimum);
            let derive = Some(SegmentSource::CreditsDerived);
            let Some((start, end)) = compute(preview_end, credits, &existing, minimum) else {
                if !derivable {
                    // Nothing derivable leaves an earlier derived preview
                    // stale: it could overlap the credits that replaced it.
                    if !derived.is_empty() {
                        let cleared = self
                            .actions
                            .replace_automatic(id, Mode::Preview, &[], derive, credits_hash)
                            .await?;
                        changed |= cleared.changed;
                    }
                    continue;
                }
                // The preview stands: carry the hash of its credits now.
                let credits_end = credits.map_or(0.0, |c| c.1);
                if let Some(hash) = hash
                    && let Some(matching) = derived.iter().find(|s| {
                        (s.start - credits_end).abs() <= START_TOLERANCE
                            && (s.end - preview_end).abs() <= START_TOLERANCE
                    })
                    && matching.config_hash != hash
                {
                    let standing = [(*matching).clone()];
                    self.actions
                        .replace_automatic(id, Mode::Preview, &standing, derive, &hash)
                        .await?;
                }
                continue;
            };
            let Some(hash) = hash else {
                continue;
            };
            // A deleted range refuses it; the episode still counts as
            // analysed, since running again would not change the answer.
            let preview = StoredSegment {
                item_id: id,
                mode: Mode::Preview,
                start,
                end,
                is_user_provided: false,
                source: SegmentSource::CreditsDerived,
                config_hash: hash.clone(),
            };
            changed |= self
                .actions
                .replace_automatic(id, Mode::Preview, &[preview], derive, &hash)
                .await?
                .changed;
            if settle && item.get(Mode::Preview) != EpisodeState::AnalysisFailed {
                item.set(Mode::Preview, EpisodeState::Analyzed);
            }
        }
        Ok(changed)
    }
}

#[cfg(test)]
#[allow(clippy::float_cmp)] // exact fixture times
mod tests {
    use uuid::Uuid;

    use super::*;

    fn row(
        mode: Mode,
        (start, end): (f64, f64),
        source: SegmentSource,
        hash: &str,
    ) -> StoredSegment {
        StoredSegment {
            item_id: Uuid::nil(),
            mode,
            start,
            end,
            is_user_provided: source == SegmentSource::User,
            source,
            config_hash: hash.to_owned(),
        }
    }

    fn credits(range: (f64, f64), hash: &str) -> StoredSegment {
        row(Mode::Credits, range, SegmentSource::Chromaprint, hash)
    }

    /// `MinimumDuration` and `CreditsWindowEndReach` (PR 1180).
    #[rstest::rstest]
    #[case(15, 15, 5, 5)]
    #[case(3, 15, 3, 5)]
    #[case(15, 3, 5, 5)]
    #[case(2, 3, 2, 3)]
    fn the_minimum_and_the_reach_cap_at_five_seconds(
        #[case] minimum_preview: i32,
        #[case] minimum_credits: i32,
        #[case] minimum: i32,
        #[case] reach: i32,
    ) {
        assert_eq!(minimum_duration(minimum_preview), minimum);
        assert_eq!(
            credits_window_end_reach(minimum_credits, minimum_preview),
            reach
        );
    }

    /// `CreditsRuns`: rows that overlap or touch are one run; a gap starts
    /// another.
    #[test]
    fn credits_rows_that_touch_form_one_run() {
        let rows = [
            credits((1300.0, 1350.0), "A"),
            credits((1200.0, 1250.0), "A"),
            credits((1250.0, 1260.0), "A"),
            row(
                Mode::Preview,
                (1360.0, 1400.0),
                SegmentSource::CreditsDerived,
                "A",
            ),
        ];
        assert_eq!(credits_runs(&rows), [(1200.0, 1260.0), (1300.0, 1350.0)]);
    }

    /// `SourceHash`: the run's automatic rows' shared hash, the fallback with
    /// only a user's row, none when the run's rows disagree; a row outside
    /// the run does not count.
    #[test]
    fn the_source_hash_is_the_runs() {
        let user = row(Mode::Credits, (1200.0, 1260.0), SegmentSource::User, "");
        assert_eq!(
            source_hash(std::slice::from_ref(&user), (1200.0, 1260.0), "CURRENT").as_deref(),
            Some("CURRENT")
        );
        let rows = [credits((1200.0, 1260.0), "A"), credits((100.0, 160.0), "B")];
        assert_eq!(
            source_hash(&rows, (1200.0, 1260.0), "CURRENT").as_deref(),
            Some("A")
        );
        let split = [
            credits((1200.0, 1230.0), "A"),
            credits((1230.0, 1260.0), "B"),
        ];
        assert_eq!(source_hash(&split, (1200.0, 1260.0), "CURRENT"), None);
        let with_user = [credits((1200.0, 1230.0), "A"), user];
        assert_eq!(
            source_hash(&with_user, (1200.0, 1260.0), "CURRENT").as_deref(),
            Some("A")
        );
    }

    /// `TestAnimePreviewRefresh.Cases` (credits from 1200 s on a 22-minute
    /// episode, minimum 15 s; `(0, 0)` is an invalid stored row), and the
    /// capped minimum: a 5 s tail is enough at 5, not at 15.
    #[rstest::rstest]
    #[case::no_preview_yet(Some(1260.0), 1320.0, &[], Some(1260.0))]
    #[case::credits_end_shifted(Some(1260.0), 1320.0, &[(1080.0, 1320.0)], Some(1260.0))]
    #[case::already_matches(Some(1260.0), 1320.0, &[(1260.0, 1320.0)], None)]
    #[case::half_second_drift(Some(1260.5), 1320.0, &[(1260.0, 1320.0)], None)]
    #[case::longer_cut(Some(1260.0), 1380.0, &[(1260.0, 1320.0)], Some(1260.0))]
    #[case::drift_beyond_tolerance(Some(1260.0), 1320.0, &[(1259.0, 1320.0)], Some(1260.0))]
    #[case::no_credits(None, 1320.0, &[], None)]
    #[case::invalid_credits(Some(0.0), 1320.0, &[], None)]
    #[case::credits_reach_the_end(Some(1320.0), 1320.0, &[], None)]
    #[case::invalid_stored_preview(Some(1260.0), 1320.0, &[(0.0, 0.0)], Some(1260.0))]
    #[case::any_match_suffices(Some(1260.0), 1320.0, &[(1080.0, 1320.0), (1260.0, 1320.0)], None)]
    fn compute_cases(
        #[case] credits_end: Option<f64>,
        #[case] duration: f64,
        #[case] existing: &[(f64, f64)],
        #[case] expected_start: Option<f64>,
    ) {
        let credits = credits_end.map(|end| (1200.0, end));
        assert_eq!(
            compute(duration, credits, existing, 15.0),
            expected_start.map(|start| (start, duration))
        );
        assert_eq!(compute(1320.0, Some((1200.0, 1315.0)), &[], 15.0), None);
        assert_eq!(
            compute(1320.0, Some((1200.0, 1315.0)), &[], 5.0),
            Some((1315.0, 1320.0))
        );
    }

    mod derive {
        use super::*;
        use crate::intro_skipper::engine::{EpisodeState, Item};
        use crate::intro_skipper::tests::{EP_A, TWO_EPISODES, harness};

        const DURATION: f64 = 1320.0;

        /// `TestAnimePreviewRefresh`'s `DeriveAsync` cases on the in-memory
        /// store: `rows` seeded on episode A (its runtime 1320 s), derived
        /// with the stamped Credits hash `"current"` and the 15 s minimum;
        /// the Preview rows after, and whether the episode settled.
        async fn derive(rows: &[StoredSegment]) -> (Vec<StoredSegment>, EpisodeState, bool) {
            derive_after(rows, false).await
        }

        /// [`derive`], with the Preview row the user deleted first when
        /// `delete_preview`.
        async fn derive_after(
            rows: &[StoredSegment],
            delete_preview: bool,
        ) -> (Vec<StoredSegment>, EpisodeState, bool) {
            let h = harness(&TWO_EPISODES, true, "{}", false).await;
            for row in rows {
                h.task
                    .actions
                    .update_timestamp(StoredSegment {
                        item_id: EP_A,
                        ..row.clone()
                    })
                    .await
                    .expect("seed");
            }
            if delete_preview {
                h.task
                    .actions
                    .delete_timestamp(EP_A, Mode::Preview, None)
                    .await
                    .expect("delete");
            }
            let config = crate::intro_skipper::IntroSkipperConfig::default();
            let queued = h.task.queue(&config, None).await.expect("queue");
            let mut items: Vec<Item> = queued[0]
                .1
                .iter()
                .filter(|e| e.episode_id == EP_A)
                .map(|e| {
                    Item::new(crate::intro_skipper::queue::QueuedEpisode {
                        duration: DURATION,
                        ..e.clone()
                    })
                })
                .collect();
            let changed = h
                .task
                .derive_previews((&mut items, &[0]), ("current", 15), true)
                .await
                .expect("derive");
            let previews = h
                .task
                .actions
                .segments(EP_A)
                .await
                .expect("segments")
                .into_iter()
                .filter(|s| s.mode == Mode::Preview)
                .collect();
            (previews, items[0].get(Mode::Preview), changed)
        }

        fn derived(range: (f64, f64), hash: &str) -> StoredSegment {
            row(Mode::Preview, range, SegmentSource::CreditsDerived, hash)
        }

        fn ranges(rows: &[StoredSegment]) -> Vec<(f64, f64, SegmentSource, String)> {
            rows.iter()
                .map(|s| (s.start, s.end, s.source, s.config_hash.clone()))
                .collect()
        }

        /// `DeriveAsync_NewPreviewTakesTheHashOfItsCreditsRows`.
        #[tokio::test]
        async fn a_new_preview_takes_the_hash_of_its_credits_rows() {
            let (previews, state, changed) = derive(&[credits((1200.0, 1260.0), "old")]).await;
            assert_eq!(
                ranges(&previews),
                [(
                    1260.0,
                    DURATION,
                    SegmentSource::CreditsDerived,
                    "old".to_owned()
                )]
            );
            assert_eq!(state, EpisodeState::Analyzed);
            assert!(changed);
        }

        /// `DeriveAsync_UserCreditsTakeTheStampedHash`.
        #[tokio::test]
        async fn a_users_credits_take_the_stamped_hash() {
            let user = row(Mode::Credits, (1200.0, 1260.0), SegmentSource::User, "");
            let (previews, _, _) = derive(&[user]).await;
            assert_eq!(
                ranges(&previews),
                [(
                    1260.0,
                    DURATION,
                    SegmentSource::CreditsDerived,
                    "current".to_owned()
                )]
            );
        }

        /// `DeriveAsync_KeepsTheHashOfItsCreditsRows` and
        /// `DeriveAsync_MatchingPreviewRestampsItsCreditsHash`: a matching
        /// preview is not rewritten, only re-stamped with its credits' hash.
        #[rstest::rstest]
        #[case::keeps("old", "old")]
        #[case::restamps("old", "preview-hash")]
        #[tokio::test]
        async fn a_matching_preview_carries_its_credits_hash(
            #[case] credits_hash: &str,
            #[case] preview_hash: &str,
        ) {
            let (previews, state, changed) = derive(&[
                credits((1200.0, 1260.0), credits_hash),
                derived((1260.0, DURATION), preview_hash),
            ])
            .await;
            assert_eq!(
                ranges(&previews),
                [(
                    1260.0,
                    DURATION,
                    SegmentSource::CreditsDerived,
                    credits_hash.to_owned()
                )]
            );
            // Nothing new to publish, and left for the Preview pass to record.
            assert!(!changed);
            assert_eq!(state, EpisodeState::NotAnalyzed);
        }

        /// `DeriveAsync_CreditsReachingTheEnd_ClearsTheStaleDerivedPreview`,
        /// and credits leaving less than the minimum.
        #[rstest::rstest]
        #[case::to_the_end((1200.0, DURATION))]
        #[case::under_the_minimum((1200.0, 1310.0))]
        #[tokio::test]
        async fn credits_leaving_no_preview_clear_the_derived_one(#[case] range: (f64, f64)) {
            let (previews, _, changed) =
                derive(&[credits(range, "A"), derived((1260.0, DURATION), "A")]).await;
            assert!(previews.is_empty(), "{previews:?}");
            assert!(changed);
        }

        /// `DeriveAsync_HigherRankedPreview_KeepsItAndLeavesTheEpisodeUnsettled`,
        /// and a user's preview.
        #[rstest::rstest]
        #[case::subtitle(SegmentSource::Subtitle)]
        #[case::chapter(SegmentSource::Chapter)]
        #[case::user(SegmentSource::User)]
        #[tokio::test]
        async fn any_other_preview_is_kept_and_the_episode_left_open(
            #[case] source: SegmentSource,
        ) {
            let (previews, state, changed) = derive(&[
                credits((1100.0, 1200.0), "A"),
                row(Mode::Preview, (1250.0, DURATION), source, "A"),
            ])
            .await;
            assert_eq!(
                previews.iter().map(|s| s.source).collect::<Vec<_>>(),
                [source]
            );
            assert_eq!(state, EpisodeState::NotAnalyzed);
            assert!(!changed);
        }

        /// A derived preview the user deleted is not derived again (its
        /// tombstone refuses it), and the episode still settles: running
        /// again would not change the answer (`DeriveAsync`'s remarks).
        #[tokio::test]
        async fn a_deleted_preview_is_refused_and_the_episode_settles() {
            let rows = [
                credits((1200.0, 1260.0), "A"),
                derived((1260.0, DURATION), "A"),
            ];
            let (previews, state, changed) = derive_after(&rows, true).await;
            assert!(previews.is_empty(), "{previews:?}");
            assert_eq!(state, EpisodeState::Analyzed);
            assert!(!changed);
        }
    }
}
