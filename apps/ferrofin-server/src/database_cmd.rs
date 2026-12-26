//! `ferrofin-server database copy`: copies a stopped install's database from
//! its SQLite file to a PostgreSQL database, or back. `ferrofin-server database
//! restore`: fills an empty PostgreSQL database with the one in a backup archive,
//! for an install that lost its own and cannot start without it, to restore the
//! backup from the dashboard.
//!
//! The copy is [`ferrofin_db::copy`]; this file holds the subcommand's
//! arguments, the settings of the target and what the command prints. The
//! source is the database the server would run on. The target's settings are
//! the `[database]` ones under other names ([`target_names`]), and its
//! password has no flag, for the reason the server's has none.

use std::cell::Cell;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use ferrofin_db::DbError;
use ferrofin_db::copy::{CopyReport, Existing};
use ferrofin_db::postgres::setting;

use crate::config::{
    Config, DatabaseBackend, DatabaseFlags, DatabaseSettings, Env, EnvProvider, invalid_port,
};
use crate::last_backend;

/// The `database` subcommand's arguments.
#[derive(Debug, Clone, clap::Args)]
pub struct DatabaseArgs {
    /// What to do with the database.
    #[command(subcommand)]
    pub command: DatabaseCommand,
}

/// The `database` subcommands.
#[derive(Debug, Clone, clap::Subcommand)]
pub enum DatabaseCommand {
    /// Copy the database of a stopped server to PostgreSQL, or from PostgreSQL
    /// into a new SQLite file, and check that both hold the same rows.
    Copy(CopyArgs),
    /// Fill the empty PostgreSQL database of a stopped server with the database
    /// of a backup, after the server lost its own. The settings and other files
    /// in the backup are not restored.
    Restore(RestoreArgs),
}

/// The `database restore` subcommand's arguments. The target is the PostgreSQL
/// database the server would run on.
#[derive(Debug, Clone, clap::Args)]
pub struct RestoreArgs {
    /// The backup, a `.zip` file that the dashboard made.
    #[arg(value_name = "ARCHIVE")]
    pub archive: PathBuf,
}

/// The `database copy` subcommand's arguments: where to copy to, and how to
/// reach it. The source is the database the server would run on.
#[derive(Debug, Clone, clap::Args)]
pub struct CopyArgs {
    /// What to copy to: `postgres`, or `sqlite` for the file in the data
    /// directory.
    #[arg(long, value_enum, value_name = "BACKEND")]
    pub to: CopyTarget,

    /// Target PostgreSQL server's host name or address
    /// (overrides `FERROFIN_DATABASE_TO_HOST`).
    #[arg(long, value_name = "HOST")]
    pub to_host: Option<String>,

    /// Target PostgreSQL server's port (overrides `FERROFIN_DATABASE_TO_PORT`).
    #[arg(long, value_name = "PORT")]
    pub to_port: Option<u16>,

    /// PostgreSQL user to connect to the target as
    /// (overrides `FERROFIN_DATABASE_TO_USER`).
    #[arg(long, value_name = "USER")]
    pub to_user: Option<String>,

    /// Target PostgreSQL database's name, which has to be empty
    /// (overrides `FERROFIN_DATABASE_TO_NAME`).
    #[arg(long, value_name = "NAME")]
    pub to_name: Option<String>,

    /// File that holds the target's password
    /// (overrides `FERROFIN_DATABASE_TO_PASSWORD_FILE`). The password itself is
    /// read from `FERROFIN_DATABASE_TO_PASSWORD`.
    #[arg(long, value_name = "FILE")]
    pub to_password_file: Option<PathBuf>,

    /// TLS to the target: `disable`, `prefer`, `require`, `verify-ca` or
    /// `verify-full` (overrides `FERROFIN_DATABASE_TO_SSL_MODE`).
    #[arg(long, value_name = "MODE")]
    pub to_ssl_mode: Option<String>,

    /// Root certificate the target's is checked against
    /// (overrides `FERROFIN_DATABASE_TO_SSL_ROOT_CERT`).
    #[arg(long, value_name = "FILE")]
    pub to_ssl_root_cert: Option<String>,
}

/// What `database copy` writes (`--to`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum CopyTarget {
    /// An empty PostgreSQL database.
    Postgres,
    /// A new SQLite file, where the server looks for its database.
    Sqlite,
}

/// What the command says before minutes without a word.
const PATIENCE: &str = "A large library takes minutes, and nothing is kept before the end.";

/// Runs the `database` subcommand `args` names on `config`'s install.
///
/// # Errors
/// Returns what stopped it: settings that name no target, a server that is
/// running, an archive that cannot be restored, or the copy's own error
/// ([`ferrofin_db::copy::sqlite_to_postgres`],
/// [`ferrofin_db::copy::postgres_to_sqlite`],
/// [`ferrofin_db::copy::archive::restore`]).
pub async fn run(config: &Config, args: &DatabaseArgs) -> anyhow::Result<()> {
    crate::export_cmd::log_warnings_to_stderr();
    for warning in &config.load_warnings {
        tracing::warn!("{warning}");
    }
    match &args.command {
        DatabaseCommand::Copy(args) => copy(config, args).await,
        DatabaseCommand::Restore(args) => restore(config, &args.archive).await,
    }
}

/// `database restore`: fills `config`'s empty PostgreSQL database.
async fn restore(config: &Config, archive: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(
        config.database.backend == DatabaseBackend::Postgres,
        "this command fills a PostgreSQL database, and {} is `sqlite`; restore a backup of a \
         server on SQLite from its dashboard",
        setting("backend")
    );
    let target = config.database.postgres()?;
    let backup = archive.display();
    anyhow::ensure!(archive.is_file(), "there is no backup at {backup}");
    crate::export_cmd::refuse_running(config).await?;
    println!("Restoring the database in {backup} into PostgreSQL. {PATIENCE}");
    let failed = || format!("could not restore {backup}");
    let extracted =
        ferrofin_core::backup::archived_database(archive, &crate::boot_tree_roots(config))
            .with_context(failed)?;
    let report = ferrofin_db::copy::archive::restore(
        &extracted.path(),
        &target,
        Existing::Refuse,
        ferrofin_health::build_version(),
    )
    .await
    .with_context(failed)?;
    let source = format!("the database in {backup}");
    print!("{}", summary(&report, &source, "the PostgreSQL database"));
    println!(
        "The settings and other files in the backup were not restored. Start the server to go on."
    );
    Ok(())
}

/// `database copy`: copies `config`'s database to the target `args` name.
async fn copy(config: &Config, args: &CopyArgs) -> anyhow::Result<()> {
    let target = target(args, &EnvProvider)?;
    anyhow::ensure!(
        config.database.backend != target.backend,
        "--to names the database this install already runs on; {} names the source",
        setting("backend")
    );
    let path = config.database_path();
    let build = ferrofin_health::build_version();
    let (file, server) = (path.display().to_string(), "the PostgreSQL database");
    match args.to {
        CopyTarget::Postgres => {
            last_backend::refuse_sqlite(config)?;
            anyhow::ensure!(path.is_file(), "there is no database at {file}");
            let target = target.postgres().map_err(|error| in_target_names(&error))?;
            crate::export_cmd::refuse_running(config).await?;
            println!("Copying {file} to {server}. {PATIENCE}");
            let report = ferrofin_db::copy::sqlite_to_postgres(&path, &target, build)
                .await
                .map_err(|error| match error {
                    DbError::Postgres { reason } => DbError::Postgres {
                        reason: target_names(&reason),
                    },
                    error => error,
                })
                .with_context(|| format!("could not copy {file} to {server}"))?;
            print!("{}", summary(&report, &file, server));
            println!(
                "To run on the copy, set {} to `postgres` and the other [database] settings to \
                 the target's, then start the server.",
                setting("backend")
            );
        }
        CopyTarget::Sqlite => {
            let dir = config.data_dir.display();
            anyhow::ensure!(config.data_dir.is_dir(), "there is no data directory {dir}");
            let source = config.database.postgres()?;
            crate::export_cmd::refuse_running(config).await?;
            println!("Copying {server} to {file}. {PATIENCE}");
            let report = ferrofin_db::copy::postgres_to_sqlite(&source, &path, build)
                .await
                .with_context(|| format!("could not copy {server} to {file}"))?;
            print!("{}", summary(&report, server, &file));
            last_backend::forget(config)?;
            println!("To run on the copy, remove the [database] settings, then start the server.");
        }
    }
    Ok(())
}

/// What a copy from `source` to `target` did, for the terminal.
fn summary(report: &CopyReport, source: &str, target: &str) -> String {
    use std::fmt::Write as _;

    let mut text = format!(
        "Copied {source} to {target}: {} rows in {} tables, each table read back and equal to its \
         source. The source is unchanged.\n",
        report.rows(),
        report.tables.len()
    );
    if report.negative_zeros > 0 {
        let _ = writeln!(
            text,
            "{} numbers were -0.0, which SQLite cannot store; they are 0.0 in the copy.",
            report.negative_zeros
        );
    }
    if !report.left_out.is_empty() {
        let _ = writeln!(
            text,
            "Left out, since they are not Ferrofin's and hold nothing: {}.",
            report.left_out.join(", ")
        );
    }
    text
}

/// The target `args` and the `FERROFIN_DATABASE_TO_*` variables of `env` name,
/// under the rules of the server's own `[database]` settings.
fn target(args: &CopyArgs, env: &dyn Env) -> anyhow::Result<DatabaseSettings> {
    let env = TargetEnv {
        env,
        invalid: Cell::new(false),
    };
    let args = args.clone();
    let flags = DatabaseFlags {
        backend: Some(
            match args.to {
                CopyTarget::Postgres => "postgres",
                CopyTarget::Sqlite => "sqlite",
            }
            .to_owned(),
        ),
        host: args.to_host,
        port: args.to_port,
        user: args.to_user,
        name: args.to_name,
        ssl_mode: args.to_ssl_mode,
        ssl_root_cert: args.to_ssl_root_cert,
    };
    let mut target =
        DatabaseSettings::without_file(flags, &env).map_err(|error| in_target_names(&error))?;
    if args.to_password_file.is_some() {
        target.password_file = args.to_password_file;
    }
    // The server ignores Kubernetes' `tcp://…` in its port variable with a
    // warning. Kubernetes does not set this one, and the port to fall back to
    // could be another server's.
    anyhow::ensure!(!env.invalid.get(), in_target_names(&invalid_port()));
    target.check().map_err(|error| in_target_names(&error))?;
    Ok(target)
}

/// Every setting of `[database]`.
const FIELDS: [&str; 9] = [
    "backend",
    "host",
    "port",
    "user",
    "name",
    "password",
    "password_file",
    "ssl_mode",
    "ssl_root_cert",
];

/// What the target's `field` is set with.
fn target_name(field: &str) -> String {
    let variable = format!("FERROFIN_DATABASE_TO_{}", field.to_ascii_uppercase());
    match field {
        "backend" => "--to".to_owned(),
        "password" => variable,
        _ => format!("--to-{} ({variable})", field.replace('_', "-")),
    }
}

/// `message` with the server's settings named as the target's.
fn target_names(message: &str) -> String {
    FIELDS.iter().fold(message.to_owned(), |message, field| {
        message.replace(&setting(field), &target_name(field))
    })
}

/// `error` with the server's settings named as the target's.
fn in_target_names(error: &anyhow::Error) -> anyhow::Error {
    anyhow::Error::msg(target_names(&format!("{error:#}")))
}

/// An [`Env`] in which the server's `[database]` variables are the target's.
struct TargetEnv<'a> {
    env: &'a dyn Env,
    /// Whether one was set to what it cannot be. Which value is not kept: a
    /// connection URL pasted into the wrong variable holds the password.
    invalid: Cell<bool>,
}

impl Env for TargetEnv<'_> {
    fn var(&self, key: &str) -> Option<String> {
        let field = key.strip_prefix("FERROFIN_DATABASE_")?;
        self.env.var(&format!("FERROFIN_DATABASE_TO_{field}"))
    }

    fn warn(&self, _warning: String) {
        self.invalid.set(true);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use clap::Parser as _;

    use super::*;
    use crate::config::{Cli, Command, DatabaseBackend};

    struct Vars(HashMap<&'static str, &'static str>);

    impl Env for Vars {
        fn var(&self, key: &str) -> Option<String> {
            self.0.get(key).map(|value| (*value).to_owned())
        }
    }

    /// What `flags` and `vars` name as the target.
    fn resolve(
        flags: &[&str],
        vars: &[(&'static str, &'static str)],
    ) -> anyhow::Result<DatabaseSettings> {
        let cli = Cli::try_parse_from(["ferrofin-server", "database", "copy"].iter().chain(flags))?;
        let Some(Command::Database(args)) = cli.command else {
            panic!("another command");
        };
        let DatabaseCommand::Copy(args) = args.command else {
            panic!("another command");
        };
        target(&args, &Vars(vars.iter().copied().collect()))
    }

    fn refusal(flags: &[&str], vars: &[(&'static str, &'static str)]) -> String {
        format!("{:#}", resolve(flags, vars).expect_err("refused"))
    }

    #[test]
    fn the_target_comes_from_the_flags_then_the_variables() {
        let vars = [
            ("FERROFIN_DATABASE_TO_HOST", "from-the-variable"),
            ("FERROFIN_DATABASE_TO_PORT", "5433"),
            ("FERROFIN_DATABASE_TO_USER", "u"),
            ("FERROFIN_DATABASE_TO_NAME", "ferrofin"),
            ("FERROFIN_DATABASE_TO_PASSWORD", " kept as written "),
            ("FERROFIN_DATABASE_TO_SSL_MODE", "require"),
            // The source's own settings are not the target's.
            ("FERROFIN_DATABASE_SSL_ROOT_CERT", "/source.pem"),
        ];
        let target = resolve(&["--to", "postgres", "--to-host", "flag"], &vars).expect("complete");
        assert_eq!(target.backend, DatabaseBackend::Postgres);
        assert_eq!(target.host.as_deref(), Some("flag"));
        assert_eq!(target.port, Some(5433));
        assert_eq!(target.user.as_deref(), Some("u"));
        assert_eq!(target.name.as_deref(), Some("ferrofin"));
        assert_eq!(target.ssl_mode, Some("require"));
        assert_eq!(target.ssl_root_cert, None);
        assert_eq!(target.password.expect("set").expose(), " kept as written ");
    }

    #[test]
    fn a_mistake_is_named_by_the_targets_own_settings() {
        assert_eq!(
            refusal(&["--to", "postgres", "--to-host", "db"], &[]),
            "PostgreSQL settings missing while --to is `postgres`: --to-user \
             (FERROFIN_DATABASE_TO_USER), --to-name (FERROFIN_DATABASE_TO_NAME)"
        );
        assert!(
            refusal(&["--to", "sqlite", "--to-host", "db"], &[]).starts_with(
                "PostgreSQL settings set while --to is `sqlite`: --to-host \
                 (FERROFIN_DATABASE_TO_HOST)."
            )
        );
        let complete = [
            "--to",
            "postgres",
            "--to-host",
            "h",
            "--to-user",
            "u",
            "--to-name",
            "n",
        ];
        let with = |more: &[&'static str]| [complete.as_slice(), more].concat();
        assert_eq!(
            refusal(
                &with(&["--to-password-file", "/p"]),
                &[("FERROFIN_DATABASE_TO_PASSWORD", "hunter2")]
            ),
            "FERROFIN_DATABASE_TO_PASSWORD and --to-password-file \
             (FERROFIN_DATABASE_TO_PASSWORD_FILE) are both set: set only one"
        );
        for port in ["u:hunter2@db", "tcp://10.0.0.5:5432", "0"] {
            assert_eq!(
                refusal(&complete, &[("FERROFIN_DATABASE_TO_PORT", port)]),
                "invalid --to-port (FERROFIN_DATABASE_TO_PORT): expected a port number from 1 to \
                 65535"
            );
        }
        assert!(
            refusal(&with(&["--to-ssl-mode", "maybe"]), &[]).starts_with(
                "invalid --to-ssl-mode (FERROFIN_DATABASE_TO_SSL_MODE): expected one of disable"
            )
        );
    }

    /// `[database]` names the source and `--to-*` the target: the settings of
    /// one are not those of the other, and only the target's are the command's.
    #[test]
    fn the_settings_of_the_target_are_not_the_sources() {
        let dir = tempfile::tempdir().expect("tempdir");
        let load = |more: &[&str], prefix: &'static str| {
            let data_dir = dir.path().to_str().expect("UTF-8");
            let args = ["ferrofin-server", "--data-dir", data_dir];
            let copy = ["database", "copy", "--to", "postgres"];
            let cli = Cli::try_parse_from([args.as_slice(), more, &copy].concat()).expect("flags");
            Config::load_with_vars(cli, &|key| {
                let value = match key.strip_prefix(prefix)? {
                    "HOST" => "db",
                    "USER" | "NAME" => "n",
                    "PASSWORD" => "hunter2",
                    _ => return None,
                };
                Some(value.to_owned())
            })
        };
        let source = load(&[], "FERROFIN_DATABASE_TO_").expect("a SQLite source");
        assert_eq!(source.database, DatabaseSettings::default());
        // The server's own rule still holds for the source.
        let error = load(&[], "FERROFIN_DATABASE_").expect_err("PostgreSQL settings on SQLite");
        assert!(error.to_string().contains("database.host"), "{error}");
        let source = load(&["--database-backend", "postgres"], "FERROFIN_DATABASE_");
        let source = source.expect("a PostgreSQL source").database;
        assert_eq!(source.backend, DatabaseBackend::Postgres);
    }

    /// Every user of the host can read a command line.
    #[test]
    fn the_password_has_no_flag() {
        assert!(refusal(&["--to", "postgres", "--to-password", "x"], &[]).contains("unexpected"));
        assert!(refusal(&[], &[]).contains("--to <BACKEND>"));
    }

    /// The settings of the target are those of the server, one for one.
    #[test]
    fn every_setting_has_a_name_for_the_target() {
        let known: Vec<String> = crate::settings::SETTINGS
            .iter()
            .filter_map(|row| row.key.strip_prefix("database."))
            .map(str::to_owned)
            .collect();
        assert_eq!(known.len(), FIELDS.len(), "{known:?}");
        assert!(known.iter().all(|field| FIELDS.contains(&field.as_str())));
    }

    #[test]
    fn the_summary_names_what_is_not_as_it_was() {
        let mut report = CopyReport {
            tables: vec![("Users".to_owned(), 2), ("UserData".to_owned(), 40)],
            ..CopyReport::default()
        };
        let plain = "Copied a to b: 42 rows in 2 tables, each table read back and equal to its \
                     source. The source is unchanged.\n";
        assert_eq!(summary(&report, "a", "b"), plain);
        report.negative_zeros = 3;
        report.left_out = vec!["the table \"Plugin\"".to_owned()];
        assert_eq!(
            summary(&report, "a", "b"),
            format!(
                "{plain}3 numbers were -0.0, which SQLite cannot store; they are 0.0 in the \
                 copy.\nLeft out, since they are not Ferrofin's and hold nothing: the table \
                 \"Plugin\".\n"
            )
        );
    }
}
