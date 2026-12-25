//! What proves that Ferrofin did the work of each Jellyfin code migration the
//! export records as applied (gl-1902): the marker the one-shot boot repair
//! porting it leaves once it ran (`ferrofin-core`'s `adoption_repairs` and
//! `item_persistence_service`).
//!
//! Recording an id tells Jellyfin the routine ran, so it never runs it. Every
//! start of a Ferrofin release that has the repair runs it once, so a database
//! without the marker was last started by a release before the repair, and its
//! data still waits for that work. The export refuses it rather than record a
//! routine nothing did: start this release on the data directory once, stop it
//! and export again. `ferrofin-server database copy` refuses it too: copied,
//! it would never get that work on PostgreSQL.
//!
//! A SQLite file that `database copy` made from a PostgreSQL database has the
//! markers too, though the repairs do not run on PostgreSQL. They are true there
//! as well: its data was either created by a release that needs none of the
//! repairs, or copied from a SQLite database on which a full start had run them
//! ([`repair_markers`]).

use super::classify::{Disposition, JELLYFIN_MIGRATIONS};
use super::refusal::{Records, START_FIRST};
use crate::repair_markers;

/// A marker of a one-shot repair, which each repair leaves where it ran, and on
/// PostgreSQL, where its data cannot exist ([`repair_markers`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Marker {
    /// A `FerrofinMeta` key the repair writes once it is done; it runs on every
    /// database.
    Meta(&'static str),
    /// The same, for a repair that runs only on a database whose adoption
    /// record names a 10.11 release (`sweep_missing_items`).
    From1011(&'static str),
    /// The adoption record's `MembershipImportDone`: the playlist, collection
    /// and version links a 10.11 database keeps in its items' data, moved into
    /// `LinkedChildren` (`import_membership_once`), on a database whose record
    /// names a 10.11 release. One adopted before the record existed has none,
    /// and migration 0034 folded those links into the table.
    MembershipImport,
}

impl Marker {
    fn name(self) -> &'static str {
        match self {
            Marker::Meta(key) | Marker::From1011(key) => key,
            Marker::MembershipImport => "the adoption's membership import",
        }
    }
}

/// Each code migration the export records as applied, with the markers of the
/// repairs that do its work. Not among them: `strip_embedded_linked_children_v121`,
/// which ports 12.1's `StripEmbeddedLinkedChildren`, a routine the export
/// leaves to run (so Jellyfin does its work whatever the marker says); and
/// `user_data_harmonized_v122`, whose `HarmonizeConflictingUserData` is left to
/// run too, the rows it would change counted in the loss report instead.
const PROOFS: [(&str, &[Marker]); 3] = [
    (
        // Its move of the links out of the items' data, its version cleanups
        // (`rehome_local_versions`, which keeps additional parts and local
        // versions where upstream deletes them, then `rederive_adopted_versions`,
        // which hands the versions upstream re-creates back to the scan) and its
        // sweeps of the items of deleted libraries and of missing files.
        "20260113120000_MigrateLinkedChildren",
        &[
            Marker::MembershipImport,
            Marker::Meta(repair_markers::REHOME_LOCAL_VERSIONS),
            Marker::Meta(repair_markers::REDERIVE_ADOPTED_VERSIONS),
            Marker::From1011(repair_markers::MISSING_ITEM_SWEEPS),
        ],
    ),
    (
        "20260115120000_FixIncorrectOwnerIdRelationships",
        &[Marker::Meta(repair_markers::OWNER_ID_RELATIONSHIPS)],
    ),
    (
        "20260915120000_MigrateRatingLevels",
        &[Marker::Meta(repair_markers::RATING_LEVELS)],
    ),
];

/// Refuses a database the export would record a code migration of as applied
/// (one `ids`, its Jellyfin history, lacks) without the marker of each repair
/// doing that migration's work, naming each routine and the markers it lacks.
pub(super) fn require(records: &Records, ids: &[String]) -> Result<(), String> {
    let mut missing = Vec::new();
    for (id, disposition) in JELLYFIN_MIGRATIONS {
        if disposition != Disposition::CodeRecordedAsApplied || ids.iter().any(|held| held == id) {
            continue;
        }
        for &marker in markers(id) {
            if !done(records, marker) {
                missing.push(format!(
                    "{} ({})",
                    id.split_once('_').map_or(id, |(_, name)| name),
                    marker.name()
                ));
            }
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    Err(format!(
        "Ferrofin does the work of these Jellyfin code migrations itself, and this database lacks the \
         proof that it did: {}. A Ferrofin release older than the repair doing it last started on it: \
         {START_FIRST}",
        missing.join(", ")
    ))
}

/// The markers of the repairs doing `id`'s work.
fn markers(id: &str) -> &'static [Marker] {
    PROOFS
        .iter()
        .find(|(proved, _)| *proved == id)
        .map_or(&[], |(_, markers)| markers)
}

/// Whether `marker` says its repair ran on the database, or that the repair
/// does not run on it.
fn done(records: &Records, marker: Marker) -> bool {
    // The adoption record, on a database it names a 10.11 release for; 12.0's
    // own routine moved the links before Ferrofin adopted a 12.x database.
    let from_1011 = records
        .adoption
        .as_ref()
        .filter(|(generation, _)| generation.starts_with("10.11."));
    match marker {
        Marker::Meta(key) => records.meta.contains_key(key),
        Marker::From1011(key) => from_1011.is_none() || records.meta.contains_key(key),
        Marker::MembershipImport => from_1011.is_none_or(|&(_, imported)| imported),
    }
}

#[cfg(test)]
mod tests {
    use super::{Disposition, JELLYFIN_MIGRATIONS, PROOFS};

    /// A code migration recorded as applied without a proof would be recorded
    /// whether or not its work was done; a proof of one left to run is dead.
    #[test]
    fn every_code_migration_recorded_as_applied_and_nothing_else_has_a_proof() {
        for (id, disposition) in JELLYFIN_MIGRATIONS {
            let proofs = PROOFS.iter().filter(|(proved, _)| *proved == id).count();
            let recorded = disposition == Disposition::CodeRecordedAsApplied;
            assert_eq!(proofs, usize::from(recorded), "{id}");
        }
        assert!(PROOFS.iter().all(|(_, markers)| !markers.is_empty()));
    }
}
