//! Whether the server of a data directory last ran on PostgreSQL, kept as a file
//! in that directory. The settings that name the PostgreSQL database can be in the
//! service's environment alone. Without them a server would start on an old SQLite
//! database in the directory, or on a new one, and `export-jellyfin` and `database
//! copy` would read the old one; the file stops them.

use std::io::ErrorKind;
use std::path::PathBuf;

use anyhow::Context as _;

use crate::config::{Config, DatabaseBackend};

/// In the data directory itself, which a backup takes only named folders from. Not
/// a `.jellyfin-` name: Jellyfin does not start on a directory with one it does not
/// expect.
const FILE: &str = "ferrofin-on-postgresql";

/// For a person who finds it.
const TEXT: &str = "The server of this data directory last ran on a PostgreSQL database. While \
                    this file is here, Ferrofin does not start on a SQLite database. \
                    `ferrofin-server database copy --to sqlite` removes the file. Delete it \
                    yourself only to use the SQLite database in this directory as it is.\n";

/// The file that is there after a start on PostgreSQL.
pub(crate) fn marker(config: &Config) -> PathBuf {
    config.data_dir.join(FILE)
}

/// Records that the server has opened the database `config` names, if that is a
/// PostgreSQL one. A failure is logged: it stops no server.
pub(crate) fn record(config: &Config) {
    if config.database.backend == DatabaseBackend::Sqlite {
        return;
    }
    let path = marker(config);
    if let Err(error) = std::fs::write(&path, TEXT) {
        tracing::warn!(
            path = %path.display(),
            %error,
            "could not record that this data directory's server runs on PostgreSQL; without that \
             file, a start without the [database] settings would use a SQLite database"
        );
    }
}

/// Records that the SQLite database holds what the PostgreSQL one does.
///
/// # Errors
/// The file could not be removed, so no server starts on the SQLite database.
pub(crate) fn forget(config: &Config) -> anyhow::Result<()> {
    let path = marker(config);
    match std::fs::remove_file(&path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error).with_context(|| {
            format!(
                "the copy is complete, but {} could not be removed: delete it, then start the \
                 server",
                path.display()
            )
        }),
        _ => Ok(()),
    }
}

/// Refuses to use the SQLite database `config` names when the server last ran on
/// PostgreSQL: it holds nothing done since. A PostgreSQL one is never refused.
///
/// # Errors
/// The refusal, or the failure to look for the file.
pub(crate) fn refuse_sqlite(config: &Config) -> anyhow::Result<()> {
    if config.database.backend == DatabaseBackend::Postgres {
        return Ok(());
    }
    let path = marker(config);
    let on_postgres = path
        .try_exists()
        .with_context(|| format!("could not look for {}", path.display()))?;
    anyhow::ensure!(
        !on_postgres,
        "this data directory's server last ran on a PostgreSQL database ({marker} says so), and \
         without that database's settings Ferrofin would use the SQLite database {sqlite} \
         instead, which holds nothing done since. Give it the server's [database] settings again \
         (FERROFIN_DATABASE_BACKEND=postgres and the others). To go back to SQLite on purpose, \
         copy the PostgreSQL database into a new SQLite file with `ferrofin-server database copy \
         --to sqlite`; or, to use the SQLite database as it is, delete {marker}",
        marker = path.display(),
        sqlite = config.database_path().display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{forget, marker, record, refuse_sqlite};
    use crate::config::{Config, DatabaseBackend};
    use crate::test_logs::CapturedLogs;

    #[test]
    fn a_start_on_postgresql_stops_the_use_of_sqlite_until_it_is_forgotten() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = Config::test_stub(dir.path());
        std::fs::create_dir_all(&config.data_dir).expect("data directory");
        let logs = CapturedLogs::default();
        let _guard = logs.install();
        // A server that only ever ran on SQLite: nothing is written.
        record(&config);
        assert!(!marker(&config).exists());
        refuse_sqlite(&config).expect("on SQLite");
        forget(&config).expect("nothing to forget");

        config.database.backend = DatabaseBackend::Postgres;
        record(&config);
        record(&config);
        refuse_sqlite(&config).expect("on PostgreSQL");
        config.database.backend = DatabaseBackend::Sqlite;
        let refused = format!("{:#}", refuse_sqlite(&config).expect_err("stale"));
        let marker = marker(&config);
        for part in [
            &marker.display().to_string(),
            &config.database_path().display().to_string(),
            "FERROFIN_DATABASE_BACKEND=postgres",
            "`ferrofin-server database copy --to sqlite`",
        ] {
            assert!(refused.contains(part), "{part}\n{refused}");
        }
        record(&config);
        assert!(marker.exists(), "only a copy or a person removes it");

        forget(&config).expect("removed");
        assert!(!marker.exists());
        refuse_sqlite(&config).expect("back on SQLite");
        assert_eq!(logs.lines_at("WARN"), Vec::<String>::new());
    }

    /// A `config.toml` edited back to SQLite does not stop a running server when it
    /// restarts itself: it goes on, on PostgreSQL.
    #[test]
    fn a_restart_stays_on_postgresql() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sqlite = Config::test_stub(dir.path());
        std::fs::create_dir_all(&sqlite.data_dir).expect("data directory");
        let mut running = sqlite.clone();
        running.database.backend = DatabaseBackend::Postgres;
        record(&running);
        let next = || crate::next_lifetime_config(&running, Ok(sqlite.clone()));
        assert_eq!(next().database.backend, DatabaseBackend::Postgres);
        forget(&running).expect("removed");
        assert_eq!(next().database.backend, DatabaseBackend::Sqlite);
    }

    /// A file that can be neither written nor removed (here: a directory) is a
    /// warning to a server on PostgreSQL, and an error that says what to do after a
    /// copy.
    #[test]
    fn a_file_that_cannot_be_changed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = Config::test_stub(dir.path());
        std::fs::create_dir_all(marker(&config)).expect("a directory in its place");
        config.database.backend = DatabaseBackend::Postgres;
        let logs = CapturedLogs::default();
        let _guard = logs.install();
        record(&config);
        let warned = logs.lines_at("WARN");
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(warned[0].contains("could not record"), "{warned:?}");
        let error = format!("{:#}", forget(&config).expect_err("a directory"));
        assert!(
            error.contains("the copy is complete") && error.contains("delete it"),
            "{error}"
        );
    }
}
