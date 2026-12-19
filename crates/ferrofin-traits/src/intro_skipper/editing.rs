//! The segment editor's changes: port of intro-skipper `12.0`'s segment-change
//! intents (`IntroSkipperDatabase.Changes.cs` and the cores in
//! `IntroSkipperDatabase.Segments.cs` at `e29a760`, with `b8908d5`'s re-type).
//! [`plan_edit`] works out what an edit does to one item's segments and
//! tombstones from those rows, so the store applies it in one transaction
//! ([`IntroSkipperStore::change_segments`](super::IntroSkipperStore::change_segments)).
//!
//! 12.0 gives each row a GUID it shares with its published media segment.
//! Here a segment's id is derived from its item, mode and range
//! ([`segment_id`]), so a row, its tombstone and its published segment carry
//! one id with no column to hold it. Moving a segment gives it a new id, where
//! 12.0 keeps the row's.

use ferrofin_model::intro_skipper::{AnalysisMode, SegmentSource};
use ferrofin_model::media_segments::MediaSegmentType;
use uuid::Uuid;

use super::{SEGMENT_COMPARISON_EPSILON, StoredSegment, segment_mode, segment_type};

/// `TickConversions.TryFromSeconds`: seconds as 100 ns ticks, rounded to the
/// nearest (ties to even, as `Math.Round`).
#[must_use]
#[allow(clippy::cast_possible_truncation)]
pub fn ticks(seconds: f64) -> i64 {
    (seconds * 10_000_000.0).round_ties_even() as i64
}

/// A segment's id on the editor routes and on its published media segment:
/// the .NET MD5 GUID of its item, mode and range in ticks.
#[must_use]
pub fn segment_id(segment: &StoredSegment) -> Uuid {
    ferrofin_common::extensions::get_md5(&format!(
        "intro-skipper-segment|{}|{}|{}|{}",
        segment.item_id,
        segment.mode.value(),
        ticks(segment.start),
        ticks(segment.end)
    ))
}

/// An item's stored segments and tombstones, as one read gives them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ItemRows {
    /// The item's segments.
    pub segments: Vec<StoredSegment>,
    /// The item's tombstones: analysed segments a user deleted.
    pub tombstones: Vec<StoredSegment>,
    /// The deletes of its published segments journaled and not yet
    /// published (12.0's `ProjectionExternalOperations` of the item).
    pub unpublished: Vec<PublishedDelete>,
}

/// The journaled delete of one published media segment (12.0's
/// `DbProjectionExternalOperation`): the item's next publish deletes the
/// segment under `id` only while it still has this type and these bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublishedDelete {
    /// The media segment's id.
    pub id: Uuid,
    /// Its type when the delete was decided.
    pub kind: MediaSegmentType,
    /// Its start, in ticks.
    pub start: i64,
    /// Its end, in ticks.
    pub end: i64,
}

impl PublishedDelete {
    /// The delete of a segment's published twin, which shares its id
    /// ([`segment_id`]) and bounds; `None` for a mode without a media
    /// segment type.
    #[must_use]
    pub fn of(segment: &StoredSegment) -> Option<Self> {
        Some(Self {
            id: segment_id(segment),
            kind: segment_type(segment.mode)?,
            start: ticks(segment.start),
            end: ticks(segment.end),
        })
    }
}

/// A row as the editor routes show it (12.0's `SegmentValue`).
#[derive(Debug, Clone, PartialEq)]
pub struct EditorSegment {
    /// [`segment_id`].
    pub id: Uuid,
    /// The row.
    pub segment: StoredSegment,
    /// A tombstone (12.0's `SegmentState.Suppressed`).
    pub suppressed: bool,
}

impl EditorSegment {
    fn active(segment: StoredSegment) -> Self {
        Self {
            id: segment_id(&segment),
            segment,
            suppressed: false,
        }
    }

    fn tombstone(segment: StoredSegment) -> Self {
        Self {
            suppressed: true,
            ..Self::active(segment)
        }
    }
}

impl ItemRows {
    /// The item's segments, and its tombstones with `tombstones`, by mode
    /// then start (12.0's `OrderedItemSegments`).
    #[must_use]
    pub fn editor_view(&self, tombstones: bool) -> Vec<EditorSegment> {
        let mut view: Vec<EditorSegment> = self
            .segments
            .iter()
            .cloned()
            .map(EditorSegment::active)
            .collect();
        if tombstones {
            view.extend(
                self.tombstones
                    .iter()
                    .cloned()
                    .map(EditorSegment::tombstone),
            );
        }
        sort(&mut view);
        view
    }

    /// The row the id names: a segment, else a tombstone.
    #[must_use]
    pub fn find(&self, id: Uuid) -> Option<EditorSegment> {
        self.segments
            .iter()
            .find(|s| segment_id(s) == id)
            .cloned()
            .map(EditorSegment::active)
            .or_else(|| {
                self.tombstones
                    .iter()
                    .find(|s| segment_id(s) == id)
                    .cloned()
                    .map(EditorSegment::tombstone)
            })
    }
}

/// By mode, then start.
fn sort(rows: &mut [EditorSegment]) {
    rows.sort_by(|a, b| {
        a.segment
            .mode
            .value()
            .cmp(&b.segment.mode.value())
            .then(a.segment.start.total_cmp(&b.segment.start))
    });
}

/// What an edit does to an item's rows. The store applies the lists in field
/// order, matching each row by item, mode and range.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SegmentChange {
    /// Analysed segments deleted and kept as tombstones.
    pub tombstone: Vec<StoredSegment>,
    /// Segments deleted for good.
    pub remove: Vec<StoredSegment>,
    /// Tombstones deleted.
    pub drop_tombstones: Vec<StoredSegment>,
    /// Segments added.
    pub insert: Vec<StoredSegment>,
    /// Published segments to delete at the item's next publish, journaled
    /// with the change (12.0's `JournalExternalDeleteAsync`); one already
    /// journaled is journaled once.
    pub unpublish: Vec<PublishedDelete>,
    /// Whether the item's publish is journaled with the change (12.0's
    /// `EnqueueProjectionAsync`): its published segments are behind.
    pub republish: bool,
}

/// One segment of a complete editor image (12.0's `UserSegmentInput`).
#[derive(Debug, Clone, PartialEq)]
pub struct ImageSegment {
    /// The id the editor read it under, if any: a hint that keeps the row.
    pub id: Option<Uuid>,
    /// Its mode.
    pub mode: AnalysisMode,
    /// Start, in seconds.
    pub start: f64,
    /// End, in seconds.
    pub end: f64,
}

/// An editor's change to one item's segments (12.0's `SegmentChangeIntent`s).
#[derive(Debug, Clone, PartialEq)]
pub enum SegmentEdit {
    /// Add a user's segment (`AddUserSegmentIntent`).
    Add {
        /// Its mode.
        mode: AnalysisMode,
        /// Start, in seconds.
        start: f64,
        /// End, in seconds.
        end: f64,
    },
    /// Move a segment, and re-type it when `mode` is given; it becomes the
    /// user's (`UpdateSegmentIntent`).
    Update {
        /// The segment.
        id: Uuid,
        /// The new mode, or `None` to keep it.
        mode: Option<AnalysisMode>,
        /// New start, in seconds.
        start: f64,
        /// New end, in seconds.
        end: f64,
    },
    /// Delete a segment: an analysed one is kept as a tombstone
    /// (`DeleteSegmentIntent`).
    Delete {
        /// The segment.
        id: Uuid,
    },
    /// Delete a published segment that no row's id names, at the item's
    /// next publish (`EditorDeleteSegmentIntent`'s uncorrelated arm,
    /// `DeleteExternalRowAsync`). The plugin's own takes the segment behind
    /// it, its [`counterpart`], as [`Self::Delete`] deletes it; another
    /// provider's takes none. A delete of it already journaled changes
    /// nothing (12.0's pending-operation guard).
    DeletePublished {
        /// The published segment.
        segment: PublishedDelete,
        /// Whether the plugin published it.
        own: bool,
    },
    /// Bring a tombstone back (`RestoreSegmentIntent`).
    Restore {
        /// The tombstone.
        id: Uuid,
    },
    /// Make the item's segments the given image
    /// (`ReplaceUserSegmentsForItemIntent`).
    Replace {
        /// The complete image.
        segments: Vec<ImageSegment>,
    },
    /// Make each mode's segments the one user's segment its slot gives
    /// (`WriteUserTimestampsIntent`, PR 949), as `(mode, start, end)` in
    /// seconds, one slot per mode.
    Timestamps {
        /// The slots.
        slots: Vec<(AnalysisMode, f64, f64)>,
    },
}

/// What came of an edit (12.0's `SegmentChangeOutcome`, before publishing).
#[derive(Debug, Clone, PartialEq)]
pub enum EditOutcome {
    /// It changed the rows (`Accepted`): the rows it affected.
    Changed(Vec<EditorSegment>),
    /// The rows already hold it (`Ignored`, published again): the rows that do.
    Unchanged(Vec<EditorSegment>),
    /// The id names no row in the state the edit needs (an absent row is
    /// `Ignored` without publishing, a tombstone to update `Rejected`).
    Missing,
}

/// An edit worked out against an item's rows.
#[derive(Debug, Clone, PartialEq)]
pub struct EditPlan {
    /// What came of it.
    pub outcome: EditOutcome,
    /// What it does to the rows.
    pub change: SegmentChange,
    /// The modes whose analysis it reopens: the item leaves their analysed
    /// lists (`ClearItemAnalysisCoreAsync`).
    pub reopen: Vec<AnalysisMode>,
    /// A restored tombstone's mode and the hash it was analysed under, so the
    /// item can be counted analysed again (`RestoreSegmentCoreAsync`).
    pub rearm: Option<(AnalysisMode, String)>,
}

impl EditPlan {
    fn new(outcome: EditOutcome, change: SegmentChange) -> Self {
        Self {
            outcome,
            change,
            reopen: Vec::new(),
            rearm: None,
        }
    }
}

/// Whether `s` lies on `mode`'s range `start`–`end` (within
/// [`SEGMENT_COMPARISON_EPSILON`]).
fn on(s: &StoredSegment, mode: AnalysisMode, start: f64, end: f64) -> bool {
    s.mode == mode
        && (s.start - start).abs() <= SEGMENT_COMPARISON_EPSILON
        && (s.end - end).abs() <= SEGMENT_COMPARISON_EPSILON
}

/// `DbSegment.PromoteToUser`.
fn promoted(segment: &StoredSegment) -> StoredSegment {
    StoredSegment {
        is_user_provided: true,
        source: SegmentSource::User,
        config_hash: String::new(),
        ..segment.clone()
    }
}

/// A user's new segment.
fn user(item_id: Uuid, mode: AnalysisMode, start: f64, end: f64) -> StoredSegment {
    StoredSegment {
        item_id,
        mode,
        start,
        end,
        is_user_provided: true,
        source: SegmentSource::User,
        config_hash: String::new(),
    }
}

/// `StageDelete`: an analysed segment becomes a tombstone, a user's goes for
/// good. The deleted value (`ToDeletedValue`).
fn stage_delete(row: &StoredSegment, change: &mut SegmentChange) -> EditorSegment {
    if row.is_user_provided {
        change.remove.push(row.clone());
        EditorSegment::active(row.clone())
    } else {
        change.tombstone.push(row.clone());
        EditorSegment::tombstone(row.clone())
    }
}

/// `DeleteOwnedRowAsync`: the segment deleted as [`stage_delete`] deletes
/// it, and its mode reopened.
fn delete(row: &StoredSegment) -> EditPlan {
    let mut change = SegmentChange::default();
    let deleted = stage_delete(row, &mut change);
    let mut plan = EditPlan::new(EditOutcome::Changed(vec![deleted]), change);
    plan.reopen.push(row.mode);
    plan
}

/// How far (`UncorrelatedTickTolerance`) a published segment's bound may sit
/// from its segment's, in ticks.
const UNCORRELATED_TICK_TOLERANCE: u64 = 1;

/// `FindUncorrelatedCounterpart`: the segment of `mode` whose bounds each lie
/// within [`UNCORRELATED_TICK_TOLERANCE`] of the published `start`–`end`
/// (ticks), the closest, then the lowest id; else, but for Commercial (many
/// per item), the mode's only segment.
fn counterpart(
    segments: &[StoredSegment],
    mode: AnalysisMode,
    start: i64,
    end: i64,
) -> Option<&StoredSegment> {
    let of_mode = || segments.iter().filter(move |s| s.mode == mode);
    let off = |s: &StoredSegment| (ticks(s.start).abs_diff(start), ticks(s.end).abs_diff(end));
    of_mode()
        .filter(|s| {
            let (a, b) = off(s);
            a <= UNCORRELATED_TICK_TOLERANCE && b <= UNCORRELATED_TICK_TOLERANCE
        })
        .min_by_key(|s| {
            let (a, b) = off(s);
            (a + b, segment_id(s))
        })
        .or_else(|| match of_mode().collect::<Vec<_>>()[..] {
            [only] if mode != AnalysisMode::Commercial => Some(only),
            _ => None,
        })
}

/// `AddUserSegmentCoreAsync` given the rows it reads: the segment on exactly
/// the range becomes the user's (a tombstone comes back as the user's), else
/// a user's segment is added beside the mode's others. The user's segment,
/// and `false` when it was already there (`UserSegmentAlreadyExists`).
fn add_user(
    rows: &ItemRows,
    item_id: Uuid,
    (mode, start, end): (AnalysisMode, f64, f64),
    change: &mut SegmentChange,
) -> (EditorSegment, bool) {
    if let Some(active) = rows.segments.iter().find(|s| on(s, mode, start, end)) {
        if active.is_user_provided {
            return (EditorSegment::active(active.clone()), false);
        }
        change.remove.push(active.clone());
        change.insert.push(promoted(active));
        return (EditorSegment::active(promoted(active)), true);
    }
    let added = if let Some(tombstone) = rows.tombstones.iter().find(|s| on(s, mode, start, end)) {
        change.drop_tombstones.push(tombstone.clone());
        promoted(tombstone)
    } else {
        user(item_id, mode, start, end)
    };
    change.insert.push(added.clone());
    (EditorSegment::active(added), true)
}

/// Works out `edit` against `rows`, the item's segments and tombstones, as
/// `IntroSkipperDatabase.MutateAsync` does. A changed Credits segment
/// reopens Preview, whose anime preview derives from it (`ApplyChangeAsync`;
/// `b8908d5` for one re-typed away from Credits).
#[must_use]
pub fn plan_edit(rows: &ItemRows, item_id: Uuid, edit: &SegmentEdit) -> EditPlan {
    let mut change = SegmentChange::default();
    let mut plan = match edit {
        SegmentEdit::Add { mode, start, end } => {
            let (row, changed) = add_user(rows, item_id, (*mode, *start, *end), &mut change);
            if changed {
                EditPlan::new(EditOutcome::Changed(vec![row]), change)
            } else {
                EditPlan::new(EditOutcome::Unchanged(vec![row]), change)
            }
        }
        SegmentEdit::Update {
            id,
            mode,
            start,
            end,
        } => update(rows, item_id, *id, *mode, (*start, *end)),
        SegmentEdit::Delete { id } => {
            if let Some(row) = rows.segments.iter().find(|s| segment_id(s) == *id) {
                // Its published twin's delete is journaled with it, so a
                // repeat while the publish waits answers by the guard.
                let mut plan = delete(row);
                plan.change.unpublish.extend(PublishedDelete::of(row));
                plan
            } else if let Some(tombstone) = rows.tombstones.iter().find(|s| segment_id(s) == *id) {
                EditPlan::new(
                    EditOutcome::Unchanged(vec![EditorSegment::tombstone(tombstone.clone())]),
                    change,
                )
            } else {
                EditPlan::new(EditOutcome::Missing, change)
            }
        }
        SegmentEdit::DeletePublished { segment, own } => {
            if rows.unpublished.contains(segment) {
                EditPlan::new(EditOutcome::Unchanged(Vec::new()), change)
            } else {
                let mine = segment_mode(segment.kind)
                    .filter(|_| *own)
                    .and_then(|mode| counterpart(&rows.segments, mode, segment.start, segment.end));
                let mut plan = mine.map_or_else(
                    || EditPlan::new(EditOutcome::Changed(Vec::new()), change),
                    delete,
                );
                plan.change.unpublish.push(*segment);
                plan
            }
        }
        SegmentEdit::Restore { id } => {
            if let Some(tombstone) = rows.tombstones.iter().find(|s| segment_id(s) == *id) {
                // The restore is the user's intent, but the segment stays an
                // analysed one; without its hash, the stale cleanup leaves it.
                let restored = StoredSegment {
                    config_hash: String::new(),
                    ..tombstone.clone()
                };
                change.drop_tombstones.push(tombstone.clone());
                change.insert.push(restored.clone());
                let mut plan = EditPlan::new(
                    EditOutcome::Changed(vec![EditorSegment::active(restored)]),
                    change,
                );
                plan.rearm = (!tombstone.config_hash.is_empty())
                    .then(|| (tombstone.mode, tombstone.config_hash.clone()));
                plan
            } else if let Some(active) = rows.segments.iter().find(|s| segment_id(s) == *id) {
                EditPlan::new(
                    EditOutcome::Unchanged(vec![EditorSegment::active(active.clone())]),
                    change,
                )
            } else {
                EditPlan::new(EditOutcome::Missing, change)
            }
        }
        SegmentEdit::Replace { segments } => replace(rows, item_id, segments),
        SegmentEdit::Timestamps { slots } => timestamps(rows, item_id, slots),
    };
    if let EditOutcome::Changed(affected) = &plan.outcome
        && affected
            .iter()
            .any(|row| row.segment.mode == AnalysisMode::Credits)
        && !plan.reopen.contains(&AnalysisMode::Preview)
    {
        plan.reopen.push(AnalysisMode::Preview);
    }
    // Every edit but one naming nothing is published again, an already held
    // one too, which heals a diverged publish.
    plan.change.republish = plan.outcome != EditOutcome::Missing;
    plan
}

/// The `UpdateSegmentIntent` arm with `UpdateSegmentCoreAsync`: the segment
/// (not a tombstone) moves and becomes the user's; moved exactly onto another
/// segment of its mode, that one survives as the user's and the moved one
/// goes; onto a tombstone, the tombstone goes. Re-typed (`b8908d5`), the old
/// segment is deleted (an analysed one kept as a tombstone) and a user's of
/// the new mode added as [`add_user`] adds it.
fn update(
    rows: &ItemRows,
    item_id: Uuid,
    id: Uuid,
    mode: Option<AnalysisMode>,
    (start, end): (f64, f64),
) -> EditPlan {
    let mut change = SegmentChange::default();
    let Some(index) = rows.segments.iter().position(|s| segment_id(s) == id) else {
        return EditPlan::new(EditOutcome::Missing, change);
    };
    let row = &rows.segments[index];
    let mode = mode.unwrap_or(row.mode);
    if row.is_user_provided && on(row, mode, start, end) {
        return EditPlan::new(
            EditOutcome::Unchanged(vec![EditorSegment::active(row.clone())]),
            change,
        );
    }
    if row.mode != mode {
        stage_delete(row, &mut change);
        let (retyped, _) = add_user(rows, item_id, (mode, start, end), &mut change);
        let mut plan = EditPlan::new(EditOutcome::Changed(vec![retyped]), change);
        if row.mode == AnalysisMode::Credits {
            plan.reopen.push(AnalysisMode::Preview);
        }
        return plan;
    }
    let occupant = rows
        .segments
        .iter()
        .enumerate()
        .find(|(i, s)| *i != index && on(s, mode, start, end));
    change.remove.push(row.clone());
    let survivor = if let Some((_, occupant)) = occupant {
        if !occupant.is_user_provided {
            change.remove.push(occupant.clone());
            change.insert.push(promoted(occupant));
        }
        promoted(occupant)
    } else {
        if let Some(tombstone) = rows.tombstones.iter().find(|s| on(s, mode, start, end)) {
            change.drop_tombstones.push(tombstone.clone());
        }
        let moved = user(item_id, mode, start, end);
        change.insert.push(moved.clone());
        moved
    };
    EditPlan::new(
        EditOutcome::Changed(vec![EditorSegment::active(survivor)]),
        change,
    )
}

/// `ReplaceUserSegmentsForItemCoreAsync`: each requested segment keeps the
/// row on exactly its range (an analysed one stays analysed, a tombstone comes
/// back as the user's), else the segment its id names in its mode, moved and
/// made the user's, else is added as the user's; every other segment is
/// deleted (an analysed one kept as a tombstone). The image settles every
/// mode, so each is reopened. The survivors by mode, then start.
fn replace(rows: &ItemRows, item_id: Uuid, requested: &[ImageSegment]) -> EditPlan {
    let mut change = SegmentChange::default();
    let mut kept = vec![false; rows.segments.len()];
    let mut revived = vec![false; rows.tombstones.len()];
    let mut seen: Vec<(AnalysisMode, i64, i64)> = Vec::new();
    let mut survivors = Vec::new();
    for input in requested {
        let key = (input.mode, ticks(input.start), ticks(input.end));
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        let (mode, start, end) = (input.mode, input.start, input.end);
        if let Some(i) =
            (0..rows.segments.len()).find(|&i| !kept[i] && on(&rows.segments[i], mode, start, end))
        {
            kept[i] = true;
            survivors.push(EditorSegment::active(rows.segments[i].clone()));
            continue;
        }
        if let Some(i) = (0..rows.tombstones.len())
            .find(|&i| !revived[i] && on(&rows.tombstones[i], mode, start, end))
        {
            revived[i] = true;
            change.drop_tombstones.push(rows.tombstones[i].clone());
            let back = promoted(&rows.tombstones[i]);
            change.insert.push(back.clone());
            survivors.push(EditorSegment::active(back));
            continue;
        }
        if let Some(i) = input.id.and_then(|id| {
            (0..rows.segments.len()).find(|&i| {
                !kept[i] && rows.segments[i].mode == mode && segment_id(&rows.segments[i]) == id
            })
        }) {
            kept[i] = true;
            change.remove.push(rows.segments[i].clone());
        }
        let added = user(item_id, mode, start, end);
        change.insert.push(added.clone());
        survivors.push(EditorSegment::active(added));
    }
    for (row, _) in rows.segments.iter().zip(&kept).filter(|(_, kept)| !**kept) {
        stage_delete(row, &mut change);
    }
    sort(&mut survivors);
    let mut plan = EditPlan::new(EditOutcome::Changed(survivors), change);
    plan.reopen = AnalysisMode::ALL.to_vec();
    plan
}

/// The `WriteUserTimestampsIntent` arm with `ReplaceUserSegmentsCoreAsync`
/// (PR 949): each slot's mode keeps one user's segment on the slot's range
/// (the row on exactly that range, a tombstone too, becomes the user's) and
/// its other segments are deleted for good, analysed ones too. Unchanged
/// (`UserImageAlreadyExists`) when each slot's mode already holds only the
/// user's segment on its range.
fn timestamps(rows: &ItemRows, item_id: Uuid, slots: &[(AnalysisMode, f64, f64)]) -> EditPlan {
    let mut change = SegmentChange::default();
    let mut survivors = Vec::new();
    let mut held = true;
    for &(mode, start, end) in slots {
        let of_mode: Vec<&StoredSegment> =
            rows.segments.iter().filter(|s| s.mode == mode).collect();
        let exact = of_mode.iter().find(|s| on(s, mode, start, end));
        held &= of_mode.len() == 1 && exact.is_some_and(|s| s.is_user_provided);
        let kept = if let Some(row) = exact {
            if !row.is_user_provided {
                change.remove.push((*row).clone());
                change.insert.push(promoted(row));
            }
            promoted(row)
        } else if let Some(tombstone) = rows.tombstones.iter().find(|t| on(t, mode, start, end)) {
            change.drop_tombstones.push(tombstone.clone());
            change.insert.push(promoted(tombstone));
            promoted(tombstone)
        } else {
            change.insert.push(user(item_id, mode, start, end));
            user(item_id, mode, start, end)
        };
        change.remove.extend(
            of_mode
                .into_iter()
                .filter(|s| !on(s, mode, start, end))
                .cloned(),
        );
        survivors.push(EditorSegment::active(kept));
    }
    let outcome = if held {
        EditOutcome::Unchanged(survivors)
    } else {
        EditOutcome::Changed(survivors)
    };
    EditPlan::new(outcome, change)
}

/// Applies `change` to rows held in memory (the in-memory store's
/// [`IntroSkipperStore::change_segments`](super::IntroSkipperStore::change_segments)).
pub(super) fn apply(rows: &mut ItemRows, change: &SegmentChange) {
    let listed = |row: &StoredSegment, list: &[StoredSegment]| {
        list.iter()
            .any(|g| g.item_id == row.item_id && on(row, g.mode, g.start, g.end))
    };
    let tombstoned: Vec<StoredSegment> = rows
        .segments
        .iter()
        .filter(|s| !s.is_user_provided && listed(s, &change.tombstone))
        .cloned()
        .collect();
    rows.tombstones.extend(tombstoned);
    rows.segments
        .retain(|s| !listed(s, &change.tombstone) && !listed(s, &change.remove));
    rows.tombstones
        .retain(|t| !listed(t, &change.drop_tombstones));
    rows.segments.extend(change.insert.iter().cloned());
}

#[cfg(test)]
mod tests {
    use super::*;
    use AnalysisMode::{Commercial, Credits, Introduction, Preview, Recap};
    use rstest::rstest;

    const ITEM: Uuid = Uuid::from_u128(7);

    fn auto(mode: AnalysisMode, start: f64, end: f64) -> StoredSegment {
        StoredSegment {
            item_id: ITEM,
            mode,
            start,
            end,
            is_user_provided: false,
            source: SegmentSource::Chromaprint,
            config_hash: "h".to_owned(),
        }
    }

    /// Applies the edit and gives back the outcome and the rows after it, as
    /// `(mode, start, end, user)` for segments and tombstones.
    #[allow(clippy::type_complexity)]
    fn run(
        rows: &ItemRows,
        edit: &SegmentEdit,
    ) -> (
        EditPlan,
        Vec<(AnalysisMode, f64, f64, bool)>,
        Vec<(AnalysisMode, f64, f64)>,
    ) {
        let plan = plan_edit(rows, ITEM, edit);
        let mut after = rows.clone();
        apply(&mut after, &plan.change);
        let shape = |rows: &[StoredSegment]| {
            let mut out: Vec<_> = rows
                .iter()
                .map(|s| (s.mode, s.start, s.end, s.is_user_provided))
                .collect();
            out.sort_by(|a, b| (a.0.value(), a.1).partial_cmp(&(b.0.value(), b.1)).unwrap());
            out
        };
        let tombstones = shape(&after.tombstones)
            .into_iter()
            .map(|(m, s, e, _)| (m, s, e))
            .collect();
        (plan, shape(&after.segments), tombstones)
    }

    fn rows(segments: Vec<StoredSegment>, tombstones: Vec<StoredSegment>) -> ItemRows {
        ItemRows {
            segments,
            tombstones,
            unpublished: Vec::new(),
        }
    }

    /// The published `mode` segment on `start`–`end` (ticks) under an id no
    /// row's id names.
    fn published_at(mode: AnalysisMode, start: i64, end: i64) -> PublishedDelete {
        PublishedDelete {
            id: Uuid::from_u128(0xabc),
            kind: segment_type(mode).unwrap(),
            start,
            end,
        }
    }

    /// An edit the rows already hold: nothing changes, and the item is
    /// published again (12.0's `Ignored` intent, journaled).
    fn republished() -> SegmentChange {
        SegmentChange {
            republish: true,
            ..SegmentChange::default()
        }
    }

    /// `plan` as a published segment's delete journals it: `segment`'s
    /// delete with the change, and the item's publish.
    fn journaled(mut plan: EditPlan, segment: PublishedDelete) -> EditPlan {
        plan.change.unpublish.push(segment);
        plan.change.republish = true;
        plan
    }

    fn affected(plan: &EditPlan) -> Vec<(AnalysisMode, f64, f64, SegmentSource, bool)> {
        match &plan.outcome {
            EditOutcome::Changed(rows) | EditOutcome::Unchanged(rows) => rows
                .iter()
                .map(|r| {
                    (
                        r.segment.mode,
                        r.segment.start,
                        r.segment.end,
                        r.segment.source,
                        r.suppressed,
                    )
                })
                .collect(),
            EditOutcome::Missing => Vec::new(),
        }
    }

    #[test]
    fn ids_follow_the_item_mode_and_range() {
        let a = auto(Introduction, 10.0, 60.0);
        assert_eq!(segment_id(&a), segment_id(&promoted(&a)));
        assert_ne!(segment_id(&a), segment_id(&auto(Recap, 10.0, 60.0)));
        assert_ne!(segment_id(&a), segment_id(&auto(Introduction, 10.0, 61.0)));
        assert_ne!(
            segment_id(&a),
            segment_id(&StoredSegment {
                item_id: Uuid::from_u128(8),
                ..a.clone()
            })
        );
        // 0.3 s is 2 999 999.999… ticks in binary: rounded, not truncated.
        assert_eq!(ticks(0.3), 3_000_000);
    }

    /// `CreateSegment_PersistsUserRow_AndPushesUniformSync`,
    /// `CreateSegment_AppendsEverySupportedType` and the exact-range rules
    /// of `AddUserSegmentCoreAsync`: another of a mode is added beside it; an
    /// analysed segment on the range becomes the user's, a tombstone comes
    /// back as the user's, a user's is already there.
    #[rstest]
    #[case::beside_another(rows(vec![auto(Introduction, 0.0, 30.0)], vec![]), (50.0, 60.0), true,
        vec![(Introduction, 0.0, 30.0, false), (Introduction, 50.0, 60.0, true)], vec![])]
    #[case::promotes_an_analysed_one(rows(vec![auto(Introduction, 0.0, 30.0)], vec![]), (0.0, 30.0), true,
        vec![(Introduction, 0.0, 30.0, true)], vec![])]
    #[case::revives_a_tombstone(rows(vec![], vec![auto(Introduction, 0.0, 30.0)]), (0.0, 30.0), true,
        vec![(Introduction, 0.0, 30.0, true)], vec![])]
    #[case::a_users_is_already_there(rows(vec![promoted(&auto(Introduction, 0.0, 30.0))], vec![]), (0.0, 30.0), false,
        vec![(Introduction, 0.0, 30.0, true)], vec![])]
    fn add_follows_add_user_segment_core(
        #[case] before: ItemRows,
        #[case] (start, end): (f64, f64),
        #[case] changed: bool,
        #[case] segments: Vec<(AnalysisMode, f64, f64, bool)>,
        #[case] tombstones: Vec<(AnalysisMode, f64, f64)>,
    ) {
        let (plan, after, gone) = run(
            &before,
            &SegmentEdit::Add {
                mode: Introduction,
                start,
                end,
            },
        );
        assert_eq!(matches!(plan.outcome, EditOutcome::Changed(_)), changed);
        assert_eq!(
            affected(&plan),
            [(Introduction, start, end, SegmentSource::User, false)]
        );
        assert_eq!(after, segments);
        assert_eq!(gone, tombstones);
        assert!(plan.reopen.is_empty(), "{:?}", plan.reopen);
    }

    /// `UpdateSegment_MovesBoundaries_404ForWrongItem_MergesOnExactCollision`:
    /// a move makes the segment the user's and leaves no tombstone; moved
    /// exactly onto a sibling, the sibling survives as the user's.
    #[test]
    fn update_moves_and_merges_onto_an_exact_sibling() {
        let before = rows(
            vec![auto(Commercial, 10.0, 20.0), auto(Commercial, 50.0, 60.0)],
            vec![],
        );
        let first = segment_id(&before.segments[0]);
        let (plan, after, gone) = run(
            &before,
            &SegmentEdit::Update {
                id: first,
                mode: None,
                start: 12.0,
                end: 22.0,
            },
        );
        assert_eq!(
            affected(&plan),
            [(Commercial, 12.0, 22.0, SegmentSource::User, false)]
        );
        assert_eq!(
            after,
            [
                (Commercial, 12.0, 22.0, true),
                (Commercial, 50.0, 60.0, false)
            ]
        );
        assert!(gone.is_empty(), "{gone:?}");

        let (plan, after, _) = run(
            &before,
            &SegmentEdit::Update {
                id: first,
                mode: None,
                start: 50.0,
                end: 60.0,
            },
        );
        let EditOutcome::Changed(survivor) = &plan.outcome else {
            panic!("{plan:?}")
        };
        assert_eq!(survivor[0].id, segment_id(&before.segments[1]));
        assert_eq!(after, [(Commercial, 50.0, 60.0, true)]);
    }

    /// A move onto a tombstone's exact range drops the tombstone; an update
    /// of a tombstone or of an unknown id finds nothing; a user's segment
    /// already there is unchanged.
    #[test]
    fn update_takes_a_tombstones_range_and_misses_tombstones() {
        let before = rows(
            vec![auto(Introduction, 0.0, 30.0)],
            vec![auto(Introduction, 40.0, 70.0)],
        );
        let (plan, after, gone) = run(
            &before,
            &SegmentEdit::Update {
                id: segment_id(&before.segments[0]),
                mode: None,
                start: 40.0,
                end: 70.0,
            },
        );
        assert!(matches!(plan.outcome, EditOutcome::Changed(_)));
        assert_eq!(after, [(Introduction, 40.0, 70.0, true)]);
        assert!(gone.is_empty(), "{gone:?}");
        for id in [segment_id(&before.tombstones[0]), Uuid::from_u128(9)] {
            let plan = plan_edit(
                &before,
                ITEM,
                &SegmentEdit::Update {
                    id,
                    mode: None,
                    start: 1.0,
                    end: 2.0,
                },
            );
            assert_eq!(plan.outcome, EditOutcome::Missing);
            assert_eq!(plan.change, SegmentChange::default());
        }
        let mine = rows(vec![promoted(&auto(Introduction, 0.0, 30.0))], vec![]);
        let plan = plan_edit(
            &mine,
            ITEM,
            &SegmentEdit::Update {
                id: segment_id(&mine.segments[0]),
                mode: Some(Introduction),
                start: 0.0,
                end: 30.0,
            },
        );
        assert!(matches!(plan.outcome, EditOutcome::Unchanged(_)));
        assert_eq!(plan.change, republished());
    }

    /// `b8908d5`: re-typing an analysed segment keeps its old mode's range as
    /// a tombstone and adds the user's of the new mode (a user's re-typed
    /// leaves none); one re-typed away from Credits, or to it, reopens Preview.
    #[rstest]
    #[case::analysed_intro_to_recap(auto(Introduction, 0.0, 30.0), Recap,
        vec![(Recap, 0.0, 30.0, true)], vec![(Introduction, 0.0, 30.0)], vec![])]
    #[case::users_intro_to_recap(promoted(&auto(Introduction, 0.0, 30.0)), Recap,
        vec![(Recap, 0.0, 30.0, true)], vec![], vec![])]
    #[case::credits_to_commercial(auto(Credits, 0.0, 30.0), Commercial,
        vec![(Commercial, 0.0, 30.0, true)], vec![(Credits, 0.0, 30.0)], vec![Preview])]
    #[case::intro_to_credits(auto(Introduction, 0.0, 30.0), Credits,
        vec![(Credits, 0.0, 30.0, true)], vec![(Introduction, 0.0, 30.0)], vec![Preview])]
    fn update_retypes_as_b8908d5(
        #[case] row: StoredSegment,
        #[case] to: AnalysisMode,
        #[case] segments: Vec<(AnalysisMode, f64, f64, bool)>,
        #[case] tombstones: Vec<(AnalysisMode, f64, f64)>,
        #[case] reopen: Vec<AnalysisMode>,
    ) {
        let before = rows(vec![row.clone()], vec![]);
        let (plan, after, gone) = run(
            &before,
            &SegmentEdit::Update {
                id: segment_id(&row),
                mode: Some(to),
                start: 0.0,
                end: 30.0,
            },
        );
        assert_eq!(
            affected(&plan),
            [(to, 0.0, 30.0, SegmentSource::User, false)]
        );
        assert_eq!(after, segments);
        assert_eq!(gone, tombstones);
        assert_eq!(plan.reopen, reopen);
    }

    /// `DeleteSegment_TombstonesAuto_HardDeletesUser_AndDeletesJellyfinRowById`
    /// and `RestoreSegment_ReactivatesTombstone_404Otherwise`.
    #[test]
    fn delete_tombstones_analysed_ones_and_restore_brings_them_back() {
        let analysed = StoredSegment {
            source: SegmentSource::BlackFrame,
            ..auto(Introduction, 10.0, 60.0)
        };
        let users = promoted(&auto(Credits, 1200.0, 1260.0));
        let before = rows(vec![analysed.clone(), users.clone()], vec![]);
        let (plan, after, gone) = run(
            &before,
            &SegmentEdit::Delete {
                id: segment_id(&analysed),
            },
        );
        assert_eq!(
            affected(&plan),
            [(Introduction, 10.0, 60.0, SegmentSource::BlackFrame, true)]
        );
        assert_eq!(plan.reopen, [Introduction]);
        assert_eq!(after, [(Credits, 1200.0, 1260.0, true)]);
        assert_eq!(gone, [(Introduction, 10.0, 60.0)]);

        let deleted = rows(vec![users.clone()], vec![analysed.clone()]);
        let plan = plan_edit(
            &deleted,
            ITEM,
            &SegmentEdit::Delete {
                id: segment_id(&analysed),
            },
        );
        assert!(
            matches!(plan.outcome, EditOutcome::Unchanged(_)),
            "{plan:?}"
        );
        let (plan, after, gone) = run(
            &deleted,
            &SegmentEdit::Delete {
                id: segment_id(&users),
            },
        );
        assert_eq!(plan.reopen, [Credits, Preview]);
        assert!(after.is_empty(), "{after:?}");
        assert_eq!(gone, [(Introduction, 10.0, 60.0)], "a user's leaves none");

        let (plan, after, gone) = run(
            &deleted,
            &SegmentEdit::Restore {
                id: segment_id(&analysed),
            },
        );
        assert_eq!(
            affected(&plan),
            [(Introduction, 10.0, 60.0, SegmentSource::BlackFrame, false)]
        );
        assert_eq!(plan.rearm, Some((Introduction, "h".to_owned())));
        assert_eq!(plan.change.insert[0].config_hash, "");
        assert_eq!(
            after,
            [
                (Introduction, 10.0, 60.0, false),
                (Credits, 1200.0, 1260.0, true)
            ]
        );
        assert!(gone.is_empty(), "{gone:?}");
        for id in [segment_id(&users), Uuid::from_u128(9)] {
            let plan = plan_edit(&deleted, ITEM, &SegmentEdit::Restore { id });
            assert!(!matches!(plan.outcome, EditOutcome::Changed(_)), "{plan:?}");
        }
        assert_eq!(
            plan_edit(
                &deleted,
                ITEM,
                &SegmentEdit::Delete {
                    id: Uuid::from_u128(9)
                }
            )
            .outcome,
            EditOutcome::Missing
        );
    }

    /// `ReplaceSegments_ReplacesCompleteMixedImage_KeepsIds_AndTombstonesRemovedAutomaticRows`
    /// and the round trip of `GetSegments_ReturnsUnfilteredActiveImageWithEtag…`:
    /// exact rows stay as they are (an analysed one stays analysed), an
    /// addressed one moves and becomes the user's, the rest are added; what
    /// the image leaves out is deleted, an analysed one kept as a tombstone.
    #[test]
    fn replace_keeps_exact_rows_moves_addressed_ones_and_deletes_the_rest() {
        let users = |mode, start, end| promoted(&auto(mode, start, end));
        let before = rows(
            vec![
                users(Introduction, 10.0, 20.0),
                users(Introduction, 22.0, 28.0),
                users(Commercial, 30.0, 40.0),
                auto(Credits, 50.0, 60.0),
                auto(Recap, 0.0, 5.0),
            ],
            vec![auto(Preview, 900.0, 930.0)],
        );
        let image = |id: Option<Uuid>, mode, start, end| ImageSegment {
            id,
            mode,
            start,
            end,
        };
        let recap = segment_id(&before.segments[4]);
        let (plan, after, gone) = run(
            &before,
            &SegmentEdit::Replace {
                segments: vec![
                    image(
                        Some(segment_id(&before.segments[0])),
                        Introduction,
                        10.0,
                        20.0,
                    ),
                    image(
                        Some(segment_id(&before.segments[1])),
                        Introduction,
                        22.0,
                        28.0,
                    ),
                    image(None, Commercial, 30.0, 40.0),
                    image(None, Credits, 70.0, 80.0),
                    image(None, Credits, 70.0, 80.0),
                    image(Some(recap), Recap, 0.0, 6.0),
                    image(None, Preview, 900.0, 930.0),
                ],
            },
        );
        assert_eq!(
            after,
            [
                (Introduction, 10.0, 20.0, true),
                (Introduction, 22.0, 28.0, true),
                (Credits, 70.0, 80.0, true),
                (Preview, 900.0, 930.0, true),
                (Recap, 0.0, 6.0, true),
                (Commercial, 30.0, 40.0, true),
            ]
        );
        assert_eq!(gone, [(Credits, 50.0, 60.0)]);
        assert_eq!(plan.reopen, AnalysisMode::ALL);
        let EditOutcome::Changed(survivors) = &plan.outcome else {
            panic!("{plan:?}")
        };
        assert_eq!(survivors.len(), 6);
        assert_eq!(survivors[0].id, segment_id(&before.segments[0]));

        // The round trip of an analysed image keeps it analysed; an empty one
        // deletes everything.
        let analysed = rows(vec![auto(Introduction, 10.0, 20.0)], vec![]);
        let (_, after, gone) = run(
            &analysed,
            &SegmentEdit::Replace {
                segments: vec![image(None, Introduction, 10.0, 20.0)],
            },
        );
        assert_eq!(after, [(Introduction, 10.0, 20.0, false)]);
        assert!(gone.is_empty(), "{gone:?}");
        let (_, after, gone) = run(&analysed, &SegmentEdit::Replace { segments: vec![] });
        assert!(after.is_empty(), "{after:?}");
        assert_eq!(gone, [(Introduction, 10.0, 20.0)]);
    }

    /// PR 949's `UpdateTimestampsAsync_CommercialSlot_ReplacesAllStoredCommercials`
    /// and `WriteUserTimestampsIntent`: a slot replaces every segment of its
    /// mode with the user's, analysed ones for good (no tombstone), and leaves
    /// other modes alone; the row or tombstone on exactly the slot's range
    /// becomes the user's; posted again, it is unchanged; a Credits slot
    /// reopens Preview.
    #[test]
    fn timestamps_replace_each_slots_mode_with_the_users() {
        let before = rows(
            vec![
                auto(Commercial, 300.0, 330.0),
                auto(Commercial, 600.0, 630.0),
                auto(Introduction, 10.0, 20.0),
            ],
            vec![],
        );
        let slots = |slots: &[(AnalysisMode, f64, f64)]| SegmentEdit::Timestamps {
            slots: slots.to_vec(),
        };
        let (plan, after, gone) = run(&before, &slots(&[(Commercial, 400.0, 430.0)]));
        assert_eq!(
            affected(&plan),
            [(Commercial, 400.0, 430.0, SegmentSource::User, false)]
        );
        assert!(matches!(plan.outcome, EditOutcome::Changed(_)));
        assert_eq!(
            after,
            [
                (Introduction, 10.0, 20.0, false),
                (Commercial, 400.0, 430.0, true)
            ]
        );
        assert!(gone.is_empty(), "{gone:?}");
        assert!(plan.reopen.is_empty(), "{:?}", plan.reopen);

        let mut written = before;
        apply(&mut written, &plan.change);
        let plan = plan_edit(&written, ITEM, &slots(&[(Commercial, 400.0, 430.0)]));
        assert!(
            matches!(plan.outcome, EditOutcome::Unchanged(_)),
            "{plan:?}"
        );
        assert_eq!(plan.change, republished());

        let kept = rows(
            vec![
                auto(Introduction, 10.0, 20.0),
                auto(Introduction, 30.0, 40.0),
            ],
            vec![auto(Credits, 900.0, 960.0)],
        );
        let (plan, after, gone) = run(
            &kept,
            &slots(&[(Introduction, 10.0, 20.0), (Credits, 900.0, 960.0)]),
        );
        assert_eq!(
            after,
            [
                (Introduction, 10.0, 20.0, true),
                (Credits, 900.0, 960.0, true)
            ]
        );
        assert!(gone.is_empty(), "{gone:?}");
        assert_eq!(plan.reopen, [Preview]);
    }

    /// PR 949's `IgnoredIdempotentAddAndUpdate_ReportTheExistingRow`: an add
    /// of a user's segment already there, and an update to the values the
    /// segment has, are unchanged and answer with that segment.
    #[test]
    fn an_idempotent_add_and_update_answer_with_the_existing_segment() {
        let mut item = ItemRows::default();
        let add = SegmentEdit::Add {
            mode: Introduction,
            start: 10.0,
            end: 20.0,
        };
        let first = plan_edit(&item, ITEM, &add);
        let EditOutcome::Changed(added) = &first.outcome else {
            panic!("{first:?}")
        };
        apply(&mut item, &first.change);
        let again = plan_edit(&item, ITEM, &add);
        assert_eq!(again.outcome, EditOutcome::Unchanged(added.clone()));
        let same = plan_edit(
            &item,
            ITEM,
            &SegmentEdit::Update {
                id: added[0].id,
                mode: None,
                start: 10.0,
                end: 20.0,
            },
        );
        assert_eq!(same.outcome, EditOutcome::Unchanged(added.clone()));
    }

    #[test]
    fn the_editor_view_orders_by_mode_then_start_and_marks_tombstones() {
        let item = rows(
            vec![auto(Commercial, 5.0, 6.0), auto(Introduction, 50.0, 60.0)],
            vec![auto(Introduction, 10.0, 20.0)],
        );
        let shape: Vec<_> = item
            .editor_view(true)
            .iter()
            .map(|r| (r.segment.mode, r.segment.start, r.suppressed))
            .collect();
        assert_eq!(
            shape,
            [
                (Introduction, 10.0, true),
                (Introduction, 50.0, false),
                (Commercial, 5.0, false)
            ]
        );
        assert_eq!(item.editor_view(false).len(), 2);
        let tombstone = segment_id(&item.tombstones[0]);
        assert!(item.find(tombstone).is_some_and(|r| r.suppressed));
        assert!(item.find(Uuid::from_u128(9)).is_none());
    }

    /// 12.0's `FindUncorrelatedCounterpart` behind an editor delete of a
    /// published segment under an older id (`TestSegmentChange`,
    /// `TestSegmentEditorController`): the segment of the mode within one
    /// tick of each bound (`EditorDelete_Uncorrelated_MatchesWithinOneTick`),
    /// the closest of several (`…_SeveralRowsWithinTolerance_DeletesTheExactMatch`),
    /// else the mode's only segment (`ModeWideFallback_HealsDrift`), not one
    /// of two (`DeleteSegment_DriftedRow_KeepsExactMatching_…`), never a
    /// Commercial (`DeleteSegment_DriftedCommercialRow_KeepsExactMatching`)
    /// and never a tombstone. With none, nothing changes.
    #[rstest]
    #[case::within_one_tick(vec![users(Introduction, 0.123_839_8, 50.0)], vec![], Introduction,
        (1_238_397, 500_000_000), Some(0))]
    #[case::the_exact_one_of_two_in_tolerance(
        vec![users(Introduction, 0.123_839_7, 50.0), users(Introduction, 0.123_839_8, 50.0)], vec![],
        Introduction, (1_238_398, 500_000_000), Some(1))]
    #[case::two_ticks_off_is_a_drift(vec![auto(Introduction, 50.0, 60.0)], vec![], Introduction,
        (500_000_002, 600_000_000), Some(0))]
    #[case::the_modes_only_segment(vec![auto(Introduction, 50.0, 60.0), auto(Recap, 1.0, 2.0)], vec![],
        Introduction, (100_000_000, 200_000_000), Some(0))]
    #[case::not_one_of_two(vec![users(Introduction, 10.0, 60.0), users(Introduction, 100.0, 160.0)], vec![],
        Introduction, (2_000_000_000, 2_600_000_000), None)]
    #[case::never_a_commercial(vec![users(Commercial, 10.0, 20.0)], vec![], Commercial,
        (300_000_000, 400_000_000), None)]
    #[case::a_commercial_within_one_tick(vec![users(Commercial, 10.0, 20.0)], vec![], Commercial,
        (100_000_001, 200_000_000), Some(0))]
    #[case::never_a_tombstone(vec![], vec![auto(Introduction, 10.0, 20.0)], Introduction,
        (100_000_000, 200_000_000), None)]
    fn a_published_segment_takes_its_counterpart(
        #[case] segments: Vec<StoredSegment>,
        #[case] tombstones: Vec<StoredSegment>,
        #[case] mode: AnalysisMode,
        #[case] (start, end): (i64, i64),
        #[case] taken: Option<usize>,
    ) {
        let before = rows(segments, tombstones);
        let segment = published_at(mode, start, end);
        let plan = plan_edit(
            &before,
            ITEM,
            &SegmentEdit::DeletePublished { segment, own: true },
        );
        let want = taken.map_or_else(
            || EditPlan::new(EditOutcome::Changed(Vec::new()), SegmentChange::default()),
            |i| delete(&before.segments[i]),
        );
        assert_eq!(plan, journaled(want, segment));
    }

    /// Two segments one tick off either way: the lower id is taken, as 12.0
    /// orders a tie by id.
    #[test]
    fn a_tie_takes_the_lower_id() {
        let pair = vec![
            users(Introduction, 0.123_839_7, 50.0),
            users(Introduction, 0.123_839_9, 50.0),
        ];
        let lower = pair.iter().min_by_key(|s| segment_id(s)).unwrap().clone();
        let segment = published_at(Introduction, 1_238_398, 500_000_000);
        let edit = SegmentEdit::DeletePublished { segment, own: true };
        assert_eq!(
            plan_edit(&rows(pair, vec![]), ITEM, &edit),
            journaled(delete(&lower), segment)
        );
    }

    /// 12.0's journal through the editor delete (`TestSegmentChange`): a
    /// segment's delete journals its published twin's
    /// (`EditorDelete_CorrelatedActiveRow_JournalsItsTwinRowsTargetedDelete`);
    /// another provider's segment is journaled and takes none of the plugin's
    /// (`EditorDelete_ForeignRow_LeavesPluginSegmentAndAnalysisAlone`); a
    /// delete already journaled changes nothing and takes no other segment
    /// (`RetriedDelete_IsIgnored_AndClaimsNoFurtherSegment`), while one of
    /// the same id rewritten since journals afresh
    /// (`EditorDelete_RewrittenExternalRow_JournalsAFreshOperation`); an id
    /// naming nothing journals nothing (`DeleteAndRestoreOfUnknownId_JournalNothing`).
    #[test]
    fn a_delete_of_a_published_segment_is_journaled() {
        let intro = users(Introduction, 10.0, 20.0);
        let other = users(Introduction, 50.0, 60.0);
        let item = rows(vec![intro.clone()], vec![]);
        let twin = PublishedDelete::of(&intro).unwrap();
        let plan = plan_edit(&item, ITEM, &SegmentEdit::Delete { id: twin.id });
        assert_eq!(plan, journaled(delete(&intro), twin));

        let foreign = published_at(Introduction, 100_000_000, 200_000_000);
        let plan = plan_edit(
            &item,
            ITEM,
            &SegmentEdit::DeletePublished {
                segment: foreign,
                own: false,
            },
        );
        let none = EditPlan::new(EditOutcome::Changed(Vec::new()), SegmentChange::default());
        assert_eq!(plan, journaled(none, foreign));

        // The first delete took `intro`; its published row still stands, and
        // `other` is now the mode's only segment, which the fallback would take.
        let mut after = rows(vec![other], vec![]);
        after.unpublished.push(twin);
        let again = SegmentEdit::DeletePublished {
            segment: twin,
            own: true,
        };
        let plan = plan_edit(&after, ITEM, &again);
        assert_eq!(plan.outcome, EditOutcome::Unchanged(Vec::new()));
        assert_eq!(plan.change, republished());
        let moved = PublishedDelete {
            start: twin.start + 1,
            ..twin
        };
        let plan = plan_edit(
            &after,
            ITEM,
            &SegmentEdit::DeletePublished {
                segment: moved,
                own: true,
            },
        );
        assert_eq!(plan.change.unpublish, [moved]);

        let nothing = plan_edit(&item, ITEM, &SegmentEdit::Delete { id: foreign.id });
        assert_eq!(nothing.outcome, EditOutcome::Missing);
        assert_eq!(nothing.change, SegmentChange::default());
    }

    fn users(mode: AnalysisMode, start: f64, end: f64) -> StoredSegment {
        promoted(&auto(mode, start, end))
    }
}
