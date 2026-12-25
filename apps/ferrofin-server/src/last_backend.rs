//! Whether the server of a data directory last ran on PostgreSQL, kept as a file
//! in that directory. The settings that name the PostgreSQL database can be in the
//! service's environment alone. `export-jellyfin` run without them would take an
//! old SQLite file in the directory for the server's database; the file stops it.

use std::io::ErrorKind;
use std::path::PathBuf;

use anyhow::Context as _;

use crate::config::{Config, DatabaseBackend};

/// In the data directory itself, which a backup takes only named folders from. Not
/// a `.jellyfin-` name: Jellyfin does not start on a directory with one it does not
/// expect.
const FILE: &str = "ferrofin-on-postgresql";

/// For a person who finds it.
const TEXT: &str = "The server of this data directory last ran on a PostgreSQL database. \
                    Ferrofin writes this file, and removes it when it starts on SQLite.\n";

/// The file that is there after a start on PostgreSQL.
pub(crate) fn marker(config: &Config) -> PathBuf {
    config.data_dir.join(FILE)
}

/// Records that the server has opened the database `config` names. A failure is
/// logged: it stops no server.
pub(crate) fn record(config: &Config) {
    let path = marker(config);
    let recorded = match config.database.backend {
        DatabaseBackend::Postgres => std::fs::write(&path, TEXT),
        DatabaseBackend::Sqlite => match std::fs::remove_file(&path) {
            Ok(()) => {
                tracing::warn!(
                    database = %config.database_path().display(),
                    "this data directory's server last ran on PostgreSQL, and now runs on the \
                     SQLite database; if that is not meant, stop it and give it its [database] \
                     settings again"
                );
                Ok(())
            }
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        },
    };
    if let Err(error) = recorded {
        tracing::warn!(
            path = %path.display(),
            %error,
            "could not record whether the server runs on PostgreSQL; export-jellyfin goes by that file"
        );
    }
}

/// Refuses an export of the SQLite database `config` names when the server last
/// ran on PostgreSQL: it would hold nothing done since.
///
/// # Errors
/// The refusal, or the failure to look for the file.
pub(crate) fn refuse_export_of_sqlite(config: &Config) -> anyhow::Result<()> {
    let path = marker(config);
    let on_postgres = path
        .try_exists()
        .with_context(|| format!("could not look for {}", path.display()))?;
    if !on_postgres {
        return Ok(());
    }
    Err(ferrofin_db::DbError::ExportRefused {
        reason: format!(
            "this data directory's server last ran on a PostgreSQL database ({} says so), and \
             without that database's settings the export would read the SQLite database {} \
             instead. Give the command the server's own [database] settings \
             (FERROFIN_DATABASE_BACKEND=postgres and the others). If you went back to SQLite on \
             purpose, start Ferrofin on it once and stop it, then export",
            path.display(),
            config.database_path().display()
        ),
    }
    .into())
}

#[cfg(test)]
mod tests {
    use super::{marker, record, refuse_export_of_sqlite};
    use crate::config::{Config, DatabaseBackend};
    use crate::test_logs::CapturedLogs;

    #[test]
    fn a_start_on_postgresql_stops_an_export_of_sqlite_until_a_start_on_sqlite() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = Config::test_stub(dir.path());
        std::fs::create_dir_all(&config.data_dir).expect("data directory");
        let logs = CapturedLogs::default();
        let _guard = logs.install();
        // A server that only ever ran on SQLite: nothing is written or logged.
        record(&config);
        assert!(!marker(&config).exists());
        refuse_export_of_sqlite(&config).expect("on SQLite");
        assert_eq!(logs.lines_at("WARN"), Vec::<String>::new());

        config.database.backend = DatabaseBackend::Postgres;
        record(&config);
        record(&config);
        config.database.backend = DatabaseBackend::Sqlite;
        let refused = format!("{:#}", refuse_export_of_sqlite(&config).expect_err("stale"));
        for part in [
            "the export is refused: ",
            &marker(&config).display().to_string(),
            &config.database_path().display().to_string(),
            "FERROFIN_DATABASE_BACKEND=postgres",
        ] {
            assert!(refused.contains(part), "{part}\n{refused}");
        }

        record(&config);
        assert!(!marker(&config).exists());
        refuse_export_of_sqlite(&config).expect("back on SQLite");
        let warned = logs.lines_at("WARN");
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(warned[0].contains("last ran on PostgreSQL"), "{warned:?}");
    }

    /// A file that can be neither written nor removed (here: a directory) is one
    /// warning on either database.
    #[rstest::rstest]
    fn a_record_that_fails_is_a_warning(
        #[values(DatabaseBackend::Sqlite, DatabaseBackend::Postgres)] backend: DatabaseBackend,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = Config::test_stub(dir.path());
        std::fs::create_dir_all(&config.data_dir).expect("data directory");
        config.database.backend = backend;
        std::fs::create_dir(marker(&config)).expect("a directory in its place");
        let logs = CapturedLogs::default();
        let _guard = logs.install();
        record(&config);
        let warned = logs.lines_at("WARN");
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(warned[0].contains("could not record"), "{warned:?}");
    }
}
