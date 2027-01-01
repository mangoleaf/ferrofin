//! `ferrofin-server export-jellyfin`: copies a stopped data directory and a
//! consistent snapshot of its database into a new directory in the layout of
//! Jellyfin's docker image or its Debian package (`--layout`), leaving the
//! source untouched, and writes
//! Ferrofin's configuration over the copy as the XML Jellyfin reads. It is the
//! way back to Jellyfin (`docs/EXPORT.md`).
//!
//! The copy is [`ferrofin_db::export::export_data_dir`], or
//! [`ferrofin_db::export::export_postgres_data_dir`] for a server on PostgreSQL,
//! and the configuration is [`ferrofin_core::config_export`]; this file holds the subcommand's
//! arguments and its loss report, so the phases that extend the export add
//! their flags and their report lines here.

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use ferrofin_core::config_export::{self, ConfigExport, LiveTvExport};
use ferrofin_db::export::{
    ContainerFile, DatabaseEdits, EXPORTED_DATABASE, ExportSummary, LOSS_REPORT, Layout, LeftOut,
    LibraryContainer, Preflight, SourceDirs,
};
use ferrofin_db::postgres::PostgresSettings;

use crate::config::{Config, DATABASE_FILE_NAME, DatabaseBackend};
use crate::last_backend;
use crate::settings::save;

pub mod plugins;

/// The `export-jellyfin` subcommand's arguments. The source is the data
/// directory the server would use (`--data-dir`, `FERROFIN_DATA_DIR`,
/// `config.toml`, the default), and its database the one the server would open.
#[derive(Debug, Clone, clap::Args)]
pub struct ExportJellyfinArgs {
    /// The directory to write the export into.
    #[arg(long = "out", value_name = "DIR")]
    pub out: PathBuf,

    /// The layout of the Jellyfin the export is for: the directories the
    /// paths it stores name.
    #[arg(long, value_enum, default_value = "docker")]
    pub layout: ExportLayout,
}

/// The layout `export-jellyfin` writes (`--layout`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum ExportLayout {
    /// Jellyfin's docker image: one volume at /config.
    #[default]
    Docker,
    /// Jellyfin's Debian package: program data at /var/lib/jellyfin, the
    /// configuration at /etc/jellyfin.
    Debian,
}

impl ExportLayout {
    /// The directories the stored paths name.
    fn layout(self) -> Layout {
        match self {
            Self::Docker => Layout::docker(),
            Self::Debian => Layout::debian(),
        }
    }

    /// What must reach a path or a tuner for Jellyfin, in the loss report.
    fn jellyfin(self) -> &'static str {
        match self {
            Self::Docker => "Jellyfin's container",
            Self::Debian => "the Jellyfin server",
        }
    }
}

/// How long the check for a running server waits on a listener that accepted
/// the connection to answer `GET /System/Info/Public`. A local server answers
/// within milliseconds; something that accepts and never answers is not one.
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// The most of the answer the check reads. A server's `/System/Info/Public`
/// is well under a kilobyte; something else streaming on the port is not
/// read without end.
const PROBE_ANSWER_LIMIT: usize = 64 * 1024;

/// The backups directory in the data directory, Jellyfin's too
/// (`{DataPath}/backups`).
const BACKUPS: &str = "data/backups";

/// Where Ferrofin keeps its scheduled tasks' last results, relative to its
/// data directory.
const TASK_RESULTS: &str = "task_results.json";

/// The server's configuration document in its configuration directory, which
/// Ferrofin's first start writes: a directory without it is one Ferrofin never
/// started with. The name ferrofin-core's configuration manager writes it
/// under (`CONFIG_FILE_NAME`).
const SYSTEM_DOCUMENT: &str = "system.json";

/// Exports `config`'s data directory into `args.out`, in the layout
/// `args.layout` names ([`Layout::docker`] by default), writes the loss report into it
/// ([`LOSS_REPORT`]) and prints what it wrote and the report.
///
/// Before anything is written, the export refuses to run when completing it
/// would be unsafe or meaningless ([`ferrofin_db::export::refuse_unsafe`] or
/// [`ferrofin_db::export::refuse_unsafe_postgres`], as `config` names the
/// database; a server for this data directory answering on its port), lists the
/// backups, and reads the configuration, so a directory Ferrofin never served (it has none) is refused
/// too; then it prints the preflight, the size of each class of file it
/// copies and the free space. The export is then written into `<out>.partial`
/// and renamed to `out` whole once complete; a failed one removes it, so it
/// leaves no output. Each library's options are read once the database's rows
/// have said where the server ran.
///
/// # Errors
/// Returns the refusal, or the export's error with the source and output
/// named, when a file cannot be copied, the database snapshot fails or the
/// staged database fails its checks, the source changed while it was
/// exported, the configuration cannot be written, or the loss report cannot
/// be gathered (the exported database or the scheduled-task files cannot be read)
/// or written.
pub async fn run(config: &Config, args: &ExportJellyfinArgs) -> anyhow::Result<()> {
    log_warnings_to_stderr();
    let (mut source, out) = (config.data_dir.display().to_string(), &args.out);
    if config.database.backend == DatabaseBackend::Postgres {
        source.push_str(" and its PostgreSQL database");
    }
    let nothing_written = || {
        format!(
            "failed to export {source} into {}; nothing was written",
            out.display()
        )
    };
    let not_copied = NotCopied::of(config).with_context(nothing_written)?;
    let dirs = source_dirs(config, &not_copied);
    let layout = args.layout.layout();
    let build = ferrofin_health::build_version();
    let database = Database::of(config).with_context(nothing_written)?;
    let preflight = database
        .refuse_unsafe(&dirs, &layout, out, build)
        .await
        .with_context(nothing_written)?;
    let target = preflight.target.clone();
    refuse_running(config).await.with_context(nothing_written)?;
    let (mut configuration, libraries) = read_configuration(config)
        .await
        .with_context(nothing_written)?;
    print_preflight(&preflight, config, &dirs);
    print_database(&database, config);
    let replaced = target.exists();
    let partial = ferrofin_db::export::partial_output(&target);
    let created = create_partial(&partial)
        .await
        .with_context(nothing_written)?;
    let written = async {
        let summary = database.export(&dirs, &layout, &partial, build).await?;
        let libraries = library_options(config, &summary, libraries).await?;
        configuration.files.extend(libraries.files);
        configuration.not_exported.extend(libraries.not_exported);
        let mut inputs = report_inputs(
            config,
            args.layout,
            (&dirs, &not_copied),
            &summary,
            &partial,
        )
        .await?;
        live_tv_and_plugins(config, &summary, &partial, &mut configuration, &mut inputs).await?;
        write_configuration(&configuration, &partial).await?;
        let report = loss_report(&summary.edits, &configuration, &inputs);
        let written = partial.join(LOSS_REPORT);
        tokio::fs::write(&written, &report)
            .await
            .with_context(|| format!("could not write {}", written.display()))?;
        tokio::fs::rename(&partial, &target)
            .await
            .with_context(|| {
                format!(
                    "could not rename {} to {}",
                    partial.display(),
                    target.display()
                )
            })?;
        anyhow::Ok((summary, report))
    }
    .await;
    let (summary, report) = match written {
        Ok(written) => written,
        Err(error) => {
            let cleanup = partial.clone();
            let removed = match tokio::task::spawn_blocking(move || {
                remove_partial(&cleanup, created.as_deref())
            })
            .await
            {
                Ok(Ok(())) => "its partial output was removed".to_owned(),
                Ok(Err(e)) => format!(
                    "delete {} by hand: it could not be removed ({e})",
                    partial.display()
                ),
                Err(e) => format!(
                    "delete {} by hand: its removal did not finish ({e})",
                    partial.display()
                ),
            };
            return Err(error.context(format!(
                "failed to export {source} into {}; {removed}",
                out.display()
            )));
        }
    };
    print_summary(&source, out, &target, &summary, &configuration, replaced);
    print_paths(config, args.layout, &target, &summary);
    print!("\n{report}");
    Ok(())
}

/// The database the server of the data directory uses.
enum Database {
    /// The file at this path.
    Sqlite(PathBuf),
    /// The PostgreSQL database these settings name.
    Postgres(PostgresSettings),
}

impl Database {
    /// The database `config` names, refused when it is a SQLite one and the server
    /// last ran on PostgreSQL. On PostgreSQL it logs what loading the settings
    /// warned about, which can be about the ones that name it.
    fn of(config: &Config) -> anyhow::Result<Self> {
        if config.database.backend == DatabaseBackend::Sqlite {
            last_backend::refuse_sqlite(config).map_err(|error| {
                ferrofin_db::DbError::ExportRefused {
                    reason: format!("{error:#}"),
                }
            })?;
            return Ok(Self::Sqlite(config.database_path()));
        }
        for warning in &config.load_warnings {
            tracing::warn!("{warning}");
        }
        Ok(Self::Postgres(config.database.postgres()?))
    }

    /// Refuses an unsafe export of this database, as ferrofin-db does.
    async fn refuse_unsafe(
        &self,
        dirs: &SourceDirs,
        layout: &Layout,
        out: &Path,
        build: &str,
    ) -> ferrofin_db::Result<Preflight> {
        match self {
            Self::Sqlite(path) => ferrofin_db::export::refuse_unsafe(dirs, layout, path, out).await,
            Self::Postgres(settings) => {
                ferrofin_db::export::refuse_unsafe_postgres(dirs, layout, settings, out, build)
                    .await
            }
        }
    }

    /// Exports `dirs` and this database into `out`, as ferrofin-db does.
    async fn export(
        &self,
        dirs: &SourceDirs,
        layout: &Layout,
        out: &Path,
        build: &str,
    ) -> ferrofin_db::Result<ExportSummary> {
        match self {
            Self::Sqlite(path) => {
                ferrofin_db::export::export_data_dir(dirs, layout, path, out, build).await
            }
            Self::Postgres(settings) => {
                ferrofin_db::export::export_postgres_data_dir(dirs, layout, settings, out, build)
                    .await
            }
        }
    }
}

/// Prints which `database` the export reads, and each SQLite file in the data
/// directory of a server on PostgreSQL, which it does not. A PostgreSQL host and
/// name are printed only once a connection with them has succeeded: until then
/// they could be a password put into the wrong setting.
fn print_database(database: &Database, config: &Config) {
    match database {
        Database::Sqlite(path) => println!("It reads the database {}.", path.display()),
        Database::Postgres(settings) => {
            println!(
                "It reads the PostgreSQL database {} on {}.",
                settings.name, settings.host
            );
            for path in sqlite_databases(config) {
                if path.exists() {
                    println!(
                        "It leaves out {}, a SQLite database this server does not use.",
                        path.display()
                    );
                }
            }
        }
    }
}

/// Where the data directory of a server on PostgreSQL can hold the SQLite
/// database it used before.
fn sqlite_databases(config: &Config) -> [PathBuf; 3] {
    let [root, data] = config.jellyfin_database_paths();
    [config.data_dir.join(DATABASE_FILE_NAME), root, data]
}

/// Reads Ferrofin's configuration as the files Jellyfin reads: the six
/// configuration documents and the server id, which a directory Ferrofin never
/// served lacks (one without [`SYSTEM_DOCUMENT`] is refused, saying so), and
/// each library's `options.xml`, read now so a library the export cannot write
/// is refused before anything is copied ([`library_options`] reads them again
/// when the server ran elsewhere).
async fn read_configuration(config: &Config) -> anyhow::Result<(ConfigExport, ConfigExport)> {
    // Refused with the reason and what to do, as the database checks refuse a
    // release that never started, which run only once the copy is staged
    // (gl-2052). Any other error reading it is the read's own, below.
    let system = config.config_dir.join(SYSTEM_DOCUMENT);
    if matches!(system.try_exists(), Ok(false)) {
        return Err(ferrofin_db::DbError::ExportRefused {
            reason: format!(
                "Ferrofin never started on this data directory with this configuration \
                 directory: {} is missing, and Ferrofin's first start writes it (a data \
                 directory only Jellyfin ran has none). Export the data directory Ferrofin runs \
                 on, with the server's own settings (its configuration directory among them: \
                 FERROFIN_CONFIG_DIR or config_dir in config.toml), or {}",
                system.display(),
                ferrofin_db::export::START_FIRST
            ),
        }
        .into());
    }
    let documents = config_export::export_configuration(&config.config_dir)
        .context("its configuration cannot be read")?;
    let libraries = config_export::export_library_options(
        &config.data_dir,
        &config.config_dir,
        &config.data_dir,
    )
    .await
    .context("its libraries' options cannot be read")?;
    Ok((documents, libraries))
}

/// Each library's options with their media paths reversed from where the
/// server ran (the data directory the aggregate root row names,
/// [`ferrofin_db::export::PathRewrite::ran_at`]) rather than from where they
/// are read: `read`, read from the data directory, unless the rows name
/// another one.
async fn library_options(
    config: &Config,
    summary: &ExportSummary,
    read: ConfigExport,
) -> anyhow::Result<ConfigExport> {
    let Some(ran_at) = summary.edits.paths.ran_at.as_deref().map(Path::new) else {
        return Ok(read);
    };
    if ran_at == config.data_dir {
        return Ok(read);
    }
    config_export::export_library_options(&config.data_dir, &config.config_dir, ran_at)
        .await
        .context("its libraries' options cannot be read")
}

/// The directories of `config`'s server, as the export reads them: its
/// metadata directory as its settings name it (the default when they cannot
/// be read, which the configuration's read then refuses), its cache, log
/// and web client directories, which hold nothing Jellyfin reads, and its own
/// files Jellyfin does not read: the configuration the export writes as
/// Jellyfin's XML, which a later adoption by Ferrofin would read over the XML
/// Jellyfin kept, every plugin's settings, the scheduled tasks' last results, and
/// the bootstrap file and the database's password file, which can hold passwords,
/// the copies of the database, Ferrofin's backups, and what a process that was
/// killed left of any of them. A server on PostgreSQL does not use a SQLite
/// database either, which a Jellyfin or a Ferrofin started on the export could take
/// for its own.
fn source_dirs(config: &Config, not_copied: &NotCopied) -> SourceDirs {
    let unused = match config.database.backend {
        DatabaseBackend::Sqlite => Vec::new(),
        DatabaseBackend::Postgres => sqlite_databases(config)
            .iter()
            .flat_map(|path| ferrofin_db::export::database_files(path))
            .chain([last_backend::marker(config)])
            .collect(),
    };
    let (left_dirs, left_files): (Vec<_>, Vec<_>) = not_copied
        .leftovers
        .iter()
        .chain(&not_copied.backups)
        .cloned()
        .partition(|path| path.is_dir());
    SourceDirs {
        program_data: config.data_dir.clone(),
        config: config.config_dir.clone(),
        metadata: config_export::metadata_dir(&config.data_dir, &config.config_dir)
            .unwrap_or_else(|_| config.data_dir.join("metadata")),
        not_needed: [
            config.cache_dir.clone(),
            config.data_dir.join("log"),
            config.web_dir.clone(),
        ]
        .into_iter()
        .chain(left_dirs)
        .collect(),
        not_needed_files: config_export::exported_sources(&config.config_dir)
            .into_iter()
            .chain(plugins::settings_files(config))
            .chain([
                config.data_dir.join(TASK_RESULTS),
                config.data_dir.join(crate::config::CONFIG_FILE_NAME),
                config.config_file.clone(),
            ])
            .chain(database_snapshots(config))
            .chain(left_files)
            .chain(config.database.password_file.clone())
            .chain(unused)
            .collect(),
    }
}

/// The copies of the database Ferrofin's starts took before they changed it
/// (`jellyfin.db.pre-ferrofin`, `<database>.pre-0044`), in either directory that
/// holds one. In name order.
fn database_snapshots(config: &Config) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = [config.data_dir.clone(), config.data_dir.join("data")]
        .iter()
        // The copy itself reports a directory that cannot be listed.
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| is_database_snapshot(path))
        .collect();
    found.sort();
    found
}

/// What of the data directory's own files the export leaves out and counts.
#[derive(Default)]
struct NotCopied {
    /// What a backup, a restore or a save left when it was killed.
    leftovers: Vec<PathBuf>,
    /// The backup archives that Jellyfin cannot restore.
    backups: Vec<PathBuf>,
}

impl NotCopied {
    /// Those of the server `config` describes, unless its backups cannot be listed.
    fn of(config: &Config) -> anyhow::Result<Self> {
        let mut leftovers = ferrofin_core::backup::leftovers(&crate::boot_tree_roots(config));
        leftovers.extend(save::leftovers(&config.config_file));
        leftovers.extend(save::leftovers(
            &config.data_dir.join(crate::config::CONFIG_FILE_NAME),
        ));
        // Both can be the same file.
        leftovers.sort();
        leftovers.dedup();
        let backups = config.data_dir.join(BACKUPS);
        let backups = ferrofin_core::backup::archives_jellyfin_cannot_restore(&backups)
            .with_context(|| format!("could not list the backups in {}", backups.display()))?;
        Ok(Self { leftovers, backups })
    }
}

/// Whether `path` is named as a copy of the database a start of Ferrofin took.
fn is_database_snapshot(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.split_once(".db.pre-"))
        .is_some_and(|(database, _)| ["ferrofin", "jellyfin"].contains(&database))
}

/// Whether the metadata directory the server's settings name, outside its
/// default place, is not there (or cannot be looked at).
fn metadata_missing(config: &Config, dirs: &SourceDirs) -> bool {
    dirs.metadata != SourceDirs::new(&config.data_dir).metadata
        && !dirs.metadata.try_exists().unwrap_or(false)
}

/// Prints the preflight: what each class of file the export copies holds, and
/// the room beside the output, before anything is copied; and a warning when
/// the metadata directory of `dirs` is missing, while it can still be stopped.
fn print_preflight(preflight: &Preflight, config: &Config, dirs: &SourceDirs) {
    println!(
        "Preflight: the export needs about {} beside {} (what it copies, and a second copy of the database while it is taken), and {} is free there. What it copies:",
        amount(preflight.needed),
        preflight.target.display(),
        amount(preflight.available)
    );
    for (class, bytes) in &preflight.classes {
        println!("  {class}: {}", amount(*bytes));
    }
    if metadata_missing(config, dirs) {
        println!(
            "Warning: the metadata directory the server's settings name, {}, is not there, so no artwork or other metadata will be carried; stop this export (Ctrl-C) and run it where that directory is reachable at that path.",
            dirs.metadata.display()
        );
    }
}

/// Prints how the export laid out the source in `layout` and rewrote the
/// stored paths, and for the Debian package where each tree goes (D2).
fn print_paths(config: &Config, layout: ExportLayout, target: &Path, summary: &ExportSummary) {
    let (paths, into) = (&summary.edits.paths, layout.layout());
    let rewritten = count(paths.rewritten, "stored path was", "stored paths were");
    let from = if paths.stored.is_empty() {
        String::new()
    } else {
        format!(
            " from the data directory the database's root and library rows name ({})",
            paths.stored.join(", ")
        )
    };
    match layout {
        ExportLayout::Docker => println!(
            "It is in the layout of Jellyfin's docker image, for a volume mounted at {}: {rewritten} rewritten onto it{from}.",
            into.program_data
        ),
        ExportLayout::Debian => println!(
            "It is in the layout of Jellyfin's Debian package, with program data at {} and the configuration at {}: {rewritten} rewritten onto them{from}.",
            into.program_data, into.config
        ),
    }
    let moved = summary.edits.art.moved.len() as u64;
    if moved > 0 {
        println!(
            "{} that earlier Ferrofin builds saved in an item's {}/library/{{ID}} or {{id}} folder moved into the item's own folder, where Jellyfin keeps its art, each under the name Jellyfin gives it.",
            count(moved, "image", "images"),
            into.metadata()
        );
    }
    let elsewhere = ran_elsewhere(config, summary);
    if !elsewhere.is_empty() {
        println!(
            "The database's root and library rows name {} as the data directory the server ran at, not {}, the one exported: the paths under each were rewritten.",
            elsewhere.join(", "),
            config.data_dir.display()
        );
    }
    // In the Debian layout the configuration is read only once moved.
    let read_there = match layout {
        ExportLayout::Docker => ", where Jellyfin reads it",
        ExportLayout::Debian => "",
    };
    for (dir, place) in &summary.moved {
        println!(
            "{} was copied to {}{read_there}.",
            dir.display(),
            target.join(place).display()
        );
    }
    if layout == ExportLayout::Debian {
        println!(
            "To put it in place, move {} to {}, then {} to {}, and give both to the jellyfin user: chown -R jellyfin:jellyfin {} {}",
            target.join("config").display(),
            into.config,
            target.display(),
            into.program_data,
            into.config,
            into.program_data
        );
    }
}

/// The data directories the database's root and library rows name that are
/// not the one exported (as given or as its real path).
fn ran_elsewhere(config: &Config, summary: &ExportSummary) -> Vec<String> {
    let real = std::fs::canonicalize(&config.data_dir).ok();
    summary
        .edits
        .paths
        .stored
        .iter()
        .filter(|dir| {
            Path::new(dir) != config.data_dir && real.as_deref() != Some(Path::new(dir.as_str()))
        })
        .cloned()
        .collect()
}

/// Prints what the export of `source` into `out` (resolved to `target`) wrote:
/// `summary`'s copy and database changes, and `configuration`'s files.
fn print_summary(
    source: &str,
    out: &Path,
    target: &Path,
    summary: &ExportSummary,
    configuration: &ConfigExport,
    replaced: bool,
) {
    println!(
        "Exported {source} into {}: the database snapshot at {} and {} other files ({} bytes), then {} configuration files for Jellyfin over them. The source is unchanged.",
        out.display(),
        target.join(EXPORTED_DATABASE).display(),
        summary.files,
        summary.bytes,
        configuration.files.len()
    );
    let history = &summary.edits.history;
    if let Some(generation) = history.generation {
        println!(
            "Its Jellyfin migration history (from a database of the Jellyfin {generation} generation): {} recorded that Jellyfin would otherwise apply again, {} code migrations left for Jellyfin to run on its first start.",
            history.recorded.len(),
            history.left_to_run.len()
        );
    } else {
        println!(
            "Its Jellyfin migration history (the database was never adopted from Jellyfin): the {} migrations a fresh install of Jellyfin records, so Jellyfin runs none on its first start.",
            history.recorded.len()
        );
    }
    if replaced {
        println!(
            "The export replaced the empty directory {} with a new directory that has the source's permissions; a shell inside it must change into it again to see the files.",
            target.display()
        );
    }
    println!(
        "What it left behind is below, and in {}.",
        target.join(LOSS_REPORT).display()
    );
}

/// What the loss report reads from the exported database file and the
/// source's directories.
#[derive(Debug, Default)]
struct ReportInputs {
    /// The size of the exported database, in bytes.
    database_bytes: u64,
    /// How many backup archives were left out because Jellyfin cannot restore them.
    backups: usize,
    /// Whether the source keeps scheduled-task state Jellyfin does not read.
    task_state: bool,
    /// The directories and database copies of the data directory left out of
    /// the copy, relative to it, each with why.
    left_out: Vec<(PathBuf, &'static str)>,
    /// How many files and folders were left out because a process that was killed
    /// left them ([`NotCopied::leftovers`]).
    leftovers: usize,
    /// Whether the database's root and library rows name another data
    /// directory than the one exported.
    ran_elsewhere: bool,
    /// Whether the metadata directory the server's settings name, kept outside
    /// the data directory, was not found.
    metadata_missing: bool,
    /// The playlists' and box sets' metadata files in Jellyfin's own folders
    /// of the data directory, relative to it, each left out, kept or emptied.
    container_files: Vec<(PathBuf, ContainerFile)>,
    /// The playlists and box sets in media libraries with a metadata file
    /// Jellyfin may read, or whose path was not found.
    library_containers: Vec<LibraryContainer>,
    /// What the Live TV export wrote and left (its files already written).
    live_tv: LiveTvExport,
    /// The timers and series timers in the source's own files (Jellyfin's,
    /// from before adoption) that are not Ferrofin's, which the export
    /// replaced.
    adopted_timers: (usize, usize),
    /// What the plugin export wrote and left (its files already written).
    plugins: plugins::PluginsExport,
    /// The layout the export wrote, which names where Jellyfin runs.
    layout: ExportLayout,
}

/// Reads what the loss report needs from the files: the size of
/// the database exported into `partial`, how much of the source is `not_copied`,
/// whether `config`'s directories keep scheduled-task state, and how the export
/// laid out `dirs` (`summary`) in `layout`.
async fn report_inputs(
    config: &Config,
    layout: ExportLayout,
    (dirs, not_copied): (&SourceDirs, &NotCopied),
    summary: &ExportSummary,
    partial: &Path,
) -> anyhow::Result<ReportInputs> {
    let database = partial.join(EXPORTED_DATABASE);
    let database_bytes = tokio::fs::metadata(&database)
        .await
        .with_context(|| format!("could not read {}", database.display()))?
        .len();
    let mut task_state = false;
    for file in [
        config.config_dir.join("task_triggers.json"),
        config.data_dir.join(TASK_RESULTS),
    ] {
        task_state |= tokio::fs::try_exists(&file)
            .await
            .with_context(|| format!("could not read {}", file.display()))?;
    }
    let left_out = summary
        .left_out
        .iter()
        // They are counted.
        .filter(|(dir, _)| !not_copied.leftovers.contains(&config.data_dir.join(dir)))
        .map(|(dir, why)| {
            let why = match why {
                LeftOut::NotUsed => "not the directory the server's settings name for it",
                LeftOut::Moved => "copied where Jellyfin reads it instead",
                LeftOut::NotNeeded => {
                    "the server's cache, log or web client, which Jellyfin does not read"
                }
            };
            (dir.clone(), why)
        })
        .chain(
            dirs.not_needed_files
                .iter()
                .filter(|file| is_database_snapshot(file))
                .map(|file| {
                    (
                        file.strip_prefix(&config.data_dir)
                            .unwrap_or(file)
                            .to_owned(),
                        "a copy of the database from before Ferrofin changed it, which stays in Ferrofin's data directory",
                    )
                }),
        )
        .collect();
    let copied = [&dirs.program_data, &dirs.config, &dirs.metadata];
    Ok(ReportInputs {
        database_bytes,
        backups: not_copied.backups.len(),
        task_state,
        left_out,
        leftovers: not_copied
            .leftovers
            .iter()
            .filter(|path| copied.iter().any(|dir| path.starts_with(dir)))
            .count(),
        ran_elsewhere: !ran_elsewhere(config, summary).is_empty(),
        metadata_missing: metadata_missing(config, dirs),
        container_files: summary.container_files.clone(),
        library_containers: summary.library_containers.clone(),
        layout,
        ..ReportInputs::default()
    })
}

/// Adds the Live TV files and the plugin settings to `configuration`, from the
/// rows the export of `summary` carried out of the database and the source's
/// plugin settings, and what they wrote and left to `inputs`; `partial` is the
/// output so far, whose copies of the source's files tell what a source kept.
async fn live_tv_and_plugins(
    config: &Config,
    summary: &ExportSummary,
    partial: &Path,
    configuration: &mut ConfigExport,
    inputs: &mut ReportInputs,
) -> anyhow::Result<()> {
    let carried = &summary.edits.carried;
    inputs.live_tv =
        config_export::export_live_tv(&config.config_dir, carried, &summary.edits.paths)
            .context("its Live TV settings cannot be written")?;
    inputs.adopted_timers = adopted_timers(partial, &inputs.live_tv.files).await?;
    inputs.plugins = plugins::export(
        config,
        &carried.identity_links,
        &summary.edits.paths,
        partial,
    )
    .await?;
    for written in [&mut inputs.live_tv.files, &mut inputs.plugins.files] {
        let written = std::mem::take(written);
        configuration.files.extend(written.files);
        configuration.not_exported.extend(written.not_exported);
    }
    Ok(())
}

/// How many timers and series timers the output's copies of the source's
/// `data/livetv/timers.json` and `seriestimers.json` (Jellyfin's, kept since
/// before adoption) hold that `exported`'s do not: ones Ferrofin did not
/// import (an adoption by a version before the import) or has removed since,
/// and the export replaces the files. A file that is not there, or that
/// Jellyfin could not read either, holds none.
async fn adopted_timers(out: &Path, exported: &ConfigExport) -> anyhow::Result<(usize, usize)> {
    let ids = |json: &[u8]| -> Vec<String> {
        serde_json::from_slice::<Vec<serde_json::Value>>(json)
            .unwrap_or_default()
            .iter()
            .filter_map(|timer| Some(timer.get("Id")?.as_str()?.to_owned()))
            .collect()
    };
    let mut counts = [0, 0];
    for (count, file) in counts.iter_mut().zip([
        config_export::LIVE_TV_TIMERS_FILE,
        config_export::LIVE_TV_SERIES_TIMERS_FILE,
    ]) {
        let path = out.join(file);
        let before = match tokio::fs::read(&path).await {
            Ok(json) => ids(&json),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("could not read {}", path.display())),
        };
        let ours = exported
            .files
            .iter()
            .find(|f| f.path == file)
            .map_or_else(Vec::new, |f| ids(f.contents.as_bytes()));
        *count = before.iter().filter(|id| !ours.contains(id)).count();
    }
    Ok((counts[0], counts[1]))
}

/// The loss report: what the export removed from the database (`edits`), what
/// Jellyfin's first start will change, the settings `configuration` does not
/// carry, and, from `inputs`, the room the first start needs and the backups
/// and scheduled-task state Jellyfin cannot use. It names no path of the
/// source or the output, so two exports of one source write the same where
/// the same directories are reachable (the media paths it names are the
/// database's, and whether their files were found depends on what is mounted
/// where the export runs).
fn loss_report(
    edits: &DatabaseEdits,
    configuration: &ConfigExport,
    inputs: &ReportInputs,
) -> String {
    use std::fmt::Write as _;

    let mut report = String::from("What the export to Jellyfin left behind\n");
    report.push_str("\nFerrofin's own tables, removed from the exported database (what each held, and where it went):\n");
    for table in &edits.dropped.tables {
        let _ = writeln!(
            report,
            "  {} ({}): {}.",
            table.name,
            count(table.rows, "row", "rows"),
            ferrofin_db::export::table_note(&table.name)
        );
    }
    if !edits.dropped.indexes.is_empty() {
        let _ = writeln!(
            report,
            "  {} of Ferrofin's own on Jellyfin's tables (an index holds no data of its own).",
            count(edits.dropped.indexes.len() as u64, "index", "indexes")
        );
    }
    if edits.dropped.tables.is_empty() && edits.dropped.indexes.is_empty() {
        report.push_str("  None.\n");
    }

    first_start(&mut report, edits, inputs.database_bytes);

    report.push_str("\nSettings Jellyfin is not given:\n");
    for setting in &configuration.not_exported {
        let _ = writeln!(
            report,
            "  {} in {}: {}.",
            setting.setting, setting.file, setting.reason
        );
    }
    report.push_str(
        "  Settings given to Ferrofin in config.toml, FERROFIN_* environment variables or command-line flags are not exported, but for the MusicBrainz server and the Studio Images repository, which outrank those plugins' own settings and are written into them. Ferrofin's configuration file (config.toml) is left out of the copy.\n",
    );
    report.push_str(
        "  Ferrofin's own files for the documents written as XML (system.json and the named documents beside it) and for every plugin's settings (config.json and private.json) are left out of the copy",
    );
    // Only a list above can be pointed at (gl-2052).
    report.push_str(if configuration.not_exported.is_empty() {
        ".\n"
    } else {
        ", so the settings listed above from those documents and plugins are not in the output in any form.\n"
    });

    live_tv(&mut report, edits, inputs);
    plugin_lines(&mut report, &inputs.plugins, inputs.layout);

    report.push_str("\nFiles and stored paths:\n");
    left_out(&mut report, inputs);
    if inputs.metadata_missing {
        report.push_str(
            "  The metadata directory the server's settings name was not found where the export ran, so the output's metadata holds none of it: every image and folder Jellyfin looks for there through %MetadataPath% is missing. Export again where that directory is reachable at the path the settings give.\n",
        );
    }
    if inputs.ran_elsewhere {
        report.push_str(
            "  The database's root and library rows name another data directory than the one exported: the server ran at another path, or the directory moved since. The stored paths under it were rewritten for Jellyfin too; the export printed both directories.\n",
        );
    }
    let kept = &edits.art.kept;
    if let Some(first) = kept.first() {
        let _ = writeln!(
            report,
            "  {} that earlier Ferrofin builds saved in an item's {{ID}} or {{id}} folder stayed there (the first: {first}): the name Jellyfin gives each in the item's own folder is another stored image's. Jellyfin serves each, but does not count it as the item's own art: a collage or a library tile there is never drawn again, and the folder is left behind when the item is deleted.",
            count(kept.len() as u64, "image", "images")
        );
    }
    container_files(&mut report, inputs);
    if inputs.left_out.is_empty()
        && inputs.leftovers == 0
        && !inputs.metadata_missing
        && !inputs.ran_elsewhere
        && kept.is_empty()
        && inputs.container_files.is_empty()
        && inputs.library_containers.is_empty()
    {
        report.push_str("  None.\n");
    }

    report.push_str("\nBackups and scheduled tasks:\n");
    if inputs.backups > 0 {
        let _ = writeln!(
            report,
            "  {} in {BACKUPS} made by Ferrofin: left out of the copy; those Jellyfin made are copied. Jellyfin cannot restore Ferrofin's backups, and they can hold a whole database and Ferrofin's settings, with password hashes, tokens and passwords. They stay in Ferrofin's data directory: whoever deletes that directory deletes them.",
            count(inputs.backups as u64, "backup archive", "backup archives")
        );
    }
    if inputs.task_state {
        report.push_str(
            "  Scheduled tasks: Ferrofin keeps their triggers in task_triggers.json and their last results in task_results.json, which Jellyfin does not read. Its tasks keep what its own files held before adoption, or its defaults.\n",
        );
    }
    if inputs.backups == 0 && !inputs.task_state {
        report.push_str("  None.\n");
    }
    report
}

/// The loss report's lines on what was left out of the copy.
fn left_out(report: &mut String, inputs: &ReportInputs) {
    use std::fmt::Write as _;

    for (dir, why) in &inputs.left_out {
        let _ = writeln!(report, "  {}: left out of the copy; {why}.", dir.display());
    }
    if inputs.leftovers > 0 {
        let _ = writeln!(
            report,
            "  {} of unfinished backups, restores and saves: left out of the copy, because one can hold a copy of the database or of Ferrofin's settings.",
            count(inputs.leftovers as u64, "leftover", "leftovers")
        );
    }
}

/// The loss report's lines on the playlists' and box sets' metadata files
/// (gl-1903): those left out of the copy and why, a `collection.xml` kept, and
/// those in media libraries, which the export never writes.
fn container_files(report: &mut String, inputs: &ReportInputs) {
    use std::fmt::Write as _;

    let left_out = |name: &str| {
        inputs
            .container_files
            .iter()
            .filter(|(path, what)| {
                *what == ContainerFile::LeftOut && path.file_name().is_some_and(|file| file == name)
            })
            .count() as u64
    };
    let files: Vec<String> = [
        (
            left_out("playlist.xml"),
            "playlist.xml of",
            "playlist in data/playlists",
            "playlists in data/playlists",
        ),
        (
            left_out("collection.xml"),
            "collection.xml of",
            "collection in data/collections",
            "collections in data/collections",
        ),
    ]
    .into_iter()
    .filter(|(n, ..)| *n > 0)
    .map(|(n, file, one, many)| format!("{file} {}", count(n, one, many)))
    .collect();
    if !files.is_empty() {
        let _ = writeln!(
            report,
            "  {}: left out of the copy. Each may hold what Jellyfin last wrote rather than the changes made in Ferrofin since (a share or a member removed, a rename), which Jellyfin's metadata refresh would merge back; Jellyfin finds the playlists and collections without them, and writes each file again from the database when it next saves the playlist or collection.",
            files.join(", ")
        );
    }
    for (path, _) in inputs
        .container_files
        .iter()
        .filter(|(_, what)| *what == ContainerFile::Kept)
    {
        let _ = writeln!(
            report,
            "  {}: kept, though it may hold what Jellyfin last wrote rather than the changes made in Ferrofin since: its folder's name lacks [boxset], so the file is what makes the folder a collection for Jellyfin.",
            path.display()
        );
    }
    for (path, _) in inputs
        .container_files
        .iter()
        .filter(|(_, what)| *what == ContainerFile::Emptied)
    {
        let _ = writeln!(
            report,
            "  {}: emptied in the copy, because Ferrofin had not written the last change into it yet. Its folder's name lacks [boxset], so the file is what makes the folder a collection for Jellyfin, which writes it again from the database when it next saves the collection.",
            path.display()
        );
    }
    for container in inputs.library_containers.iter().filter(|c| c.found) {
        let what = if container.kind == "playlist" {
            "the members and shares it lists back into the playlist"
        } else {
            "the members it lists back into the collection"
        };
        let _ = writeln!(
            report,
            "  {}: the {} it belongs to is in a media library, which the export never writes, so the file stays; Jellyfin's metadata refresh may merge {what}.",
            container.file.display(),
            container.kind
        );
        if container.stale {
            let _ = writeln!(
                report,
                "    It is out of date: Ferrofin has not written the last change into it yet. If its library saves into its media folders, make sure Ferrofin can write to this one, start it once, stop it and export again; otherwise that refresh may undo the change."
            );
        }
    }
    // A library not mounted where the export ran hides every one of them: one line.
    let unchecked: Vec<&LibraryContainer> = inputs
        .library_containers
        .iter()
        .filter(|c| !c.found)
        .collect();
    if let Some(first) = unchecked.first() {
        let _ = writeln!(
            report,
            "  {} in media libraries not found where the export ran (the first: {}): whether each has a metadata file that Jellyfin's metadata refresh may merge back is not known. Export where the media is mounted at the paths Ferrofin used, so each can be checked.",
            count(
                unchecked.len() as u64,
                "playlist or collection",
                "playlists and collections"
            ),
            first.file.display()
        );
    }
}

/// The loss report's section on Live TV (gl-1556): what was written for
/// Jellyfin, the channels and programmes kept as items, and what the operator
/// must do or mount.
fn live_tv(report: &mut String, edits: &DatabaseEdits, inputs: &ReportInputs) {
    use std::fmt::Write as _;

    let (tv, mirrored) = (&inputs.live_tv, &edits.carried.mirrored);
    let jellyfin = inputs.layout.jellyfin();
    let (from, at, loopback) = match inputs.layout {
        ExportLayout::Docker => (
            "from inside",
            "in",
            "which inside Jellyfin's container is the container itself: written as it is because every channel's id is derived from it, so give the container that address (host networking)",
        ),
        ExportLayout::Debian => (
            "from",
            "on",
            "which is the Jellyfin server's own machine: written as it is because every channel's id is derived from it, so the tuner must answer there",
        ),
    };
    report.push_str("\nLive TV:\n");
    let _ = writeln!(
        report,
        "  Written for Jellyfin: {} and {} in config/livetv.xml, {} ({} among them) in {}, {} in {}.",
        count(tv.tuners as u64, "tuner", "tuners"),
        count(tv.guides as u64, "guide provider", "guide providers"),
        count(tv.timers as u64, "timer", "timers"),
        count(
            tv.recordings as u64,
            "completed recording",
            "completed recordings"
        ),
        config_export::LIVE_TV_TIMERS_FILE,
        count(tv.series_timers as u64, "series timer", "series timers"),
        config_export::LIVE_TV_SERIES_TIMERS_FILE,
    );
    if mirrored.channels + mirrored.programs > 0 {
        let _ = writeln!(
            report,
            "  Kept in the database: {} and {}, which Jellyfin reads as its own, with the users' data on them ({}). Jellyfin's guide refresh updates them in place where it derives the same ids, which was checked for an M3U tuner with an XMLTV guide; for an HDHomeRun tuner or a Schedules Direct guide it was not, and a channel or programme whose id Jellyfin derives differently is replaced at the refresh, its favourites and the timers on it with it.",
            count(mirrored.channels, "channel", "channels"),
            count(mirrored.programs, "guide programme", "guide programmes"),
            count(
                mirrored.favorite_channels,
                "favourite channel",
                "favourite channels"
            ),
        );
    }
    if tv.tuners > 0 {
        let _ = writeln!(
            report,
            "  Before Jellyfin's first guide refresh (its schedule runs one an hour after its start at the earliest; run Refresh Guide in its scheduled tasks to have it at once), make sure every tuner answers {from} {jellyfin}: a refresh that cannot read a tuner's channels deletes them, with their favourites, their guide and every timer on them, as Jellyfin does on any refresh. A guide it cannot read leaves the channels, the guide and the timers as they are."
        );
    }
    let (timers, series) = inputs.adopted_timers;
    if timers + series > 0 {
        let _ = writeln!(
            report,
            "  {} and {} that Jellyfin kept before adoption and Ferrofin does not hold are replaced by Ferrofin's.",
            count(timers as u64, "timer", "timers"),
            count(series as u64, "series timer", "series timers"),
        );
    }
    for (setting, path) in &tv.outside {
        let _ = writeln!(
            report,
            "  {setting}: {path} is outside the data directory, so it is written as it is: {jellyfin} must reach it at that path."
        );
    }
    for (tuner, path) in &tv.tuner_files {
        let _ = writeln!(
            report,
            "  Tuner {tuner}: its playlist {path} is a file, written as it is because every channel's id is derived from it: make it readable at that path {at} {jellyfin}, or Jellyfin's guide refresh finds no channels and deletes them."
        );
    }
    for (tuner, url) in &tv.tuner_loopback {
        let _ = writeln!(
            report,
            "  Tuner {tuner}: it is at {url}, a loopback address, {loopback}, or Jellyfin's guide refresh finds no channels and deletes them."
        );
    }
    if !tv.unreadable.is_empty() {
        let _ = writeln!(
            report,
            "  Not written, as their stored settings could not be read: {}.",
            tv.unreadable.join(", ")
        );
    }
}

/// The loss report's section on plugin settings (gl-1556, D7), for an export
/// in `layout`.
fn plugin_lines(report: &mut String, plugins: &plugins::PluginsExport, layout: ExportLayout) {
    use std::fmt::Write as _;

    report.push_str("\nPlugins:\n");
    if !plugins.written.is_empty() {
        let _ = writeln!(
            report,
            "  Settings written for Jellyfin in {}: {}.",
            config_export::PLUGIN_CONFIGURATIONS,
            plugins.written.join(", ")
        );
    }
    let installed: Vec<&str> = plugins
        .written
        .iter()
        .map(String::as_str)
        .filter(|name| {
            !ferrofin_providers::builtin_plugins::ALL
                .iter()
                .any(|bundled| bundled.name == *name)
        })
        .collect();
    if !installed.is_empty() {
        let _ = writeln!(
            report,
            "  Not part of Jellyfin, so read only once installed from its plugin catalogue: {}.",
            installed.join(", ")
        );
    }
    if plugins.written.iter().any(|name| name == "LDAP-Auth") {
        let _ = writeln!(
            report,
            "  LDAP-Auth: {} from directory uids to users in its settings; until the plugin is installed, the users who sign in through it cannot sign in.",
            count(plugins.ldap_users as u64, "link", "links")
        );
    }
    for setting in &plugins.host_paths {
        let _ = writeln!(
            report,
            "  LDAP-Auth's {setting} names a file on Ferrofin's server, written as it is: {} must reach it at that path.",
            layout.jellyfin()
        );
    }
    for (plugin, setting) in &plugins.rounded {
        let _ = writeln!(
            report,
            "  {plugin}'s {setting} held a fraction, which Jellyfin's plugin reads only as a whole number: written rounded to the nearest one."
        );
    }
    if !plugins.kept.is_empty() {
        let _ = writeln!(
            report,
            "  Kept as Jellyfin left them before adoption, as Ferrofin never held settings for them: the settings of {}.",
            plugins.kept.join(", ")
        );
    }
    if !plugins.without_counterpart.is_empty() {
        let _ = writeln!(
            report,
            "  No Jellyfin counterpart, so nothing in Jellyfin would read their settings or the data they stored, which can hold passwords and keys, and both are left out of the copy: {}.",
            plugins.without_counterpart.join(", ")
        );
    }
    if plugins.written.is_empty()
        && plugins.kept.is_empty()
        && plugins.without_counterpart.is_empty()
    {
        report.push_str("  None.\n");
    }
}

/// The loss report's section on what Jellyfin changes on its first start: the
/// code migrations the history `edits` wrote leaves to run, each with the rows
/// it changes where they were counted, the room they take beside a database of
/// `database_bytes`, and the code migrations it records as applied, with why.
fn first_start(report: &mut String, edits: &DatabaseEdits, database_bytes: u64) {
    use std::fmt::Write as _;

    let (history, counts) = (&edits.history, &edits.counts);
    let routine = |report: &mut String, name: &str, text: &str| {
        let _ = writeln!(report, "  {name}: {text}.");
        if let Some(here) = counts.note(name) {
            let _ = writeln!(report, "    Here: {here}.");
        }
    };
    report.push_str("\nWhat Jellyfin will change on its first start");
    let Some(generation) = history.generation else {
        report.push_str(
            ":\n  None: the database was never adopted from Jellyfin, so its history is the one a fresh install of Jellyfin records, and Jellyfin runs no migration.\n",
        );
        return;
    };
    let _ = writeln!(
        report,
        ", running the code migrations its history leaves out (the database was adopted as Jellyfin {generation}):"
    );
    for (name, effect) in ferrofin_db::export::first_start_effects(&history.left_to_run) {
        routine(report, name, effect);
    }
    if history.left_to_run.is_empty() {
        report.push_str("  None.\n");
    } else {
        // One copy for the backup, one for the VACUUM that follows the migrations.
        // Jellyfin copies only for a routine marked `JellyfinMigrationBackup(JellyfinDb
        // = true)`; every set a supported source leaves holds one
        // (HarmonizeConflictingUserData among them), so every non-empty one copies.
        let _ = writeln!(
            report,
            "  Before them Jellyfin copies the database ({}) into data/SQLiteBackups, and after them it rebuilds it, so the output's volume needs about {} free besides the export. A start whose migrations fail restores the database from that copy and keeps the copy, one more each time.",
            mebibytes(database_bytes),
            mebibytes(database_bytes.saturating_mul(2))
        );
    }
    let applied = ferrofin_db::export::recorded_as_applied(&history.recorded);
    if !applied.is_empty() {
        report.push_str(
            "\nWhat Jellyfin does not run, as Ferrofin already did it (its history marks it done):\n",
        );
        for (name, why) in applied {
            routine(report, name, why);
        }
    }
}

/// `n` and the noun for it, `one` or `many`.
fn count(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// `bytes` in gibibytes from 1 GiB up, else in mebibytes ([`mebibytes`]), to
/// one decimal, rounded up.
fn amount(bytes: u64) -> String {
    const GIB: u64 = 1 << 30;
    if bytes < GIB {
        return mebibytes(bytes);
    }
    let tenths = bytes.saturating_mul(10).div_ceil(GIB);
    format!("{}.{} GiB", tenths / 10, tenths % 10)
}

/// `bytes` in mebibytes, to one decimal, rounded up: a size the report gives
/// is space the operator must find.
fn mebibytes(bytes: u64) -> String {
    let tenths = bytes.saturating_mul(10).div_ceil(1024 * 1024);
    format!("{}.{} MiB", tenths / 10, tenths % 10)
}

/// Sends warnings to stderr. A subcommand runs without the server's logging,
/// which would create `{data}/log` in the source, so the warnings the
/// configuration reads give (a document that does not parse exports its
/// defaults) go there. sqlx is left out: it warns about any statement over a
/// second, which the snapshot's `VACUUM INTO` of a real library always is.
pub(crate) fn log_warnings_to_stderr() {
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(tracing_subscriber::EnvFilter::new("warn,sqlx=off"))
        // Colour only to a terminal, and never under `NO_COLOR`, which an
        // explicit `with_ansi` would otherwise override.
        .with_ansi(
            std::io::IsTerminal::is_terminal(&std::io::stderr())
                && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty()),
        )
        .without_time()
        .with_target(false)
        .try_init();
}

/// Creates the export's working directory, private to its owner (the copy
/// gives it the source's mode once complete), and refuses one that is already
/// there: another export started writing it since the checks ran. Returns the
/// outermost directory above it that this created, for a failed export to
/// remove again.
async fn create_partial(partial: &Path) -> anyhow::Result<Option<PathBuf>> {
    let mut created = None;
    let mut ancestor = partial.parent();
    while let Some(dir) = ancestor.filter(|dir| !dir.as_os_str().is_empty() && !dir.exists()) {
        created = Some(dir.to_owned());
        ancestor = dir.parent();
    }
    if let Some(parent) = partial.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("could not create {}", parent.display()))?;
    }
    let mut builder = tokio::fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    match builder.create(partial).await {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => anyhow::bail!(
            "another export is writing {}; let it finish, or delete it once it has stopped",
            partial.display()
        ),
        created_dir => created_dir.with_context(|| {
            format!(
                "could not create {} (an export is written beside its output and renamed onto \
                 it, so the output's parent must be writable)",
                partial.display()
            )
        })?,
    }
    Ok(created)
}

/// Removes a failed export's `partial`, and the directories above it the
/// export created (`created` the outermost) while they are empty. The copy
/// keeps the source's modes, so a directory in it may be read-only; the
/// export made every one of them, and makes each writable to empty it.
fn remove_partial(partial: &Path, created: Option<&Path>) -> std::io::Result<()> {
    match std::fs::remove_dir_all(partial) {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            make_writable(partial)?;
            std::fs::remove_dir_all(partial)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        removed => removed?,
    }
    if let Some(created) = created {
        let mut dir = partial.parent();
        while let Some(empty) = dir.filter(|dir| dir.starts_with(created)) {
            if std::fs::remove_dir(empty).is_err() {
                break;
            }
            dir = empty.parent();
        }
    }
    Ok(())
}

/// Gives the owner write and search permission on `dir` and every directory
/// under it, links not followed.
#[cfg(unix)]
fn make_writable(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let mut pending = vec![dir.to_owned()];
    while let Some(dir) = pending.pop() {
        let mode = std::fs::symlink_metadata(&dir)?.permissions().mode();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode | 0o700))?;
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn make_writable(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Refuses to work on `config`'s data directory while its server answers where
/// it would listen ([`refuse_running_server`]).
pub(crate) async fn refuse_running(config: &Config) -> anyhow::Result<()> {
    // The Networking page's saved port and base URL outrank `config.toml`'s,
    // and a flag or variable outranks both.
    let saved =
        crate::state::load_network_configuration(&crate::bootstrap::application_paths(config))
            .await;
    let port = crate::listen::ports(config, &saved).0;
    let base_url = crate::base_url::resolve(&config.base_url, config.base_url_from_env, &saved);
    let probed = config.clone();
    tokio::task::spawn_blocking(move || refuse_running_server(&probed, port, &base_url))
        .await
        .context("the check for a running server did not finish")
        .and_then(|refused| refused)
}

/// Refuses an export while this data directory's server answers on `port`,
/// the one it would listen on ([`crate::listen::ports`]): `GET
/// {base_url}/System/Info/Public` there, under the base URL it would mount
/// ([`crate::base_url::resolve`]), returns the id in `{config}/system_id`.
/// Another server on that port (a Jellyfin the operator started already, say)
/// is not this one, and is no reason to refuse. The database lock check finds
/// a server on this data directory however it is reached; this one also finds
/// it when the database is on a filesystem that does not share locks, if it
/// answers plain HTTP on `config.bind_addr` (localhost when unspecified): a
/// server that only redirects to HTTPS, or listens on other addresses only,
/// is left to the lock check.
fn refuse_running_server(config: &Config, port: u16, base_url: &str) -> anyhow::Result<()> {
    use std::io::{Read as _, Write as _};

    let Ok(id) = std::fs::read_to_string(config.config_dir.join("system_id")) else {
        return Ok(());
    };
    let id = id.trim();
    let host = match config.bind_addr {
        std::net::IpAddr::V4(ip) if ip.is_unspecified() => std::net::Ipv4Addr::LOCALHOST.into(),
        std::net::IpAddr::V6(ip) if ip.is_unspecified() => std::net::Ipv6Addr::LOCALHOST.into(),
        ip => ip,
    };
    let address = std::net::SocketAddr::new(host, port);
    // A refused, failed or unanswered connection is no server at all.
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(&address, PROBE_TIMEOUT) else {
        return Ok(());
    };
    // `resolve` normalizes (a leading `/`, no trailing one, or empty) but does
    // not escape: `my jellyfin` would make an invalid request line.
    let request = format!(
        "GET {}/System/Info/Public HTTP/1.0\r\nHost: localhost\r\n\r\n",
        ferrofin_networking::escape_base_url(base_url)
    );
    let sent = stream
        .set_write_timeout(Some(PROBE_TIMEOUT))
        .and_then(|()| stream.write_all(request.as_bytes()));
    if sent.is_err() {
        return Ok(());
    }
    // An HTTP/1.0 answer ends when the server closes; what arrived before the
    // deadline or the limit still counts.
    let deadline = std::time::Instant::now() + PROBE_TIMEOUT;
    let mut response = Vec::new();
    let mut chunk = [0_u8; 4096];
    while response.len() < PROBE_ANSWER_LIMIT {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() || stream.set_read_timeout(Some(left)).is_err() {
            break;
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => response.extend_from_slice(&chunk[..read]),
        }
    }
    let body = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map_or(&[][..], |at| &response[at + 4..]);
    let answering = serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|info| info.get("Id")?.as_str().map(str::to_owned));
    if answering.is_some_and(|answering| answering.eq_ignore_ascii_case(id)) {
        anyhow::bail!(
            "this data directory's server is running at http://{address} (it answers with its server id {id}); stop it first"
        );
    }
    Ok(())
}

/// Writes `export`'s files under `out`. Each goes through a `.partial` file and
/// a rename, which also replaces a copy the source left read-only. A directory
/// the source left read-only (the copy keeps its mode) cannot take one, and the
/// export fails, naming it. A private file (one that can hold a password or a
/// key) is created readable by its owner alone, then given the mode of the copy
/// it replaces, if any, once written.
async fn write_configuration(export: &ConfigExport, out: &Path) -> anyhow::Result<()> {
    for file in &export.files {
        let path = out.join(&file.path);
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .with_context(|| format!("could not create {}", parent.display()))?;
        }
        let mut partial = path.clone().into_os_string();
        partial.push(".partial");
        let partial = PathBuf::from(partial);
        // A `.partial` the source happened to hold is not reused: a file is
        // created here, with the mode below.
        match tokio::fs::remove_file(&partial).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("could not replace {}", partial.display()));
            }
            _ => {}
        }
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        // A private file is created with its mode, never readable by others
        // even for a moment: the output's directories have the source's modes
        // by now. The replaced copy's mode is set exactly once written, as the
        // umask may have narrowed it.
        #[cfg(unix)]
        let mode = if file.private {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = tokio::fs::metadata(&path)
                .await
                .map_or(0o600, |replaced| replaced.permissions().mode() & 0o7777);
            options.mode(mode & 0o700);
            Some(mode)
        } else {
            None
        };
        let written = async {
            let mut handle = options.open(&partial).await?;
            tokio::io::AsyncWriteExt::write_all(&mut handle, file.contents.as_bytes()).await?;
            tokio::io::AsyncWriteExt::flush(&mut handle).await?;
            #[cfg(unix)]
            if let Some(mode) = mode {
                use std::os::unix::fs::PermissionsExt as _;
                tokio::fs::set_permissions(&partial, std::fs::Permissions::from_mode(mode)).await?;
            }
            std::io::Result::Ok(())
        };
        written
            .await
            .with_context(|| format!("could not write {}", partial.display()))?;
        tokio::fs::rename(&partial, &path)
            .await
            .with_context(|| format!("could not replace {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use ferrofin_core::config_export::{ConfigExport, LiveTvExport, NotExported};
    use ferrofin_db::export::{
        ArtRelocation, CarriedRows, ContainerFile, DatabaseEdits, DroppedObjects, DroppedTable,
        FirstStartCounts, HistoryRewrite, LibraryContainer, MirroredLiveTv,
    };

    use super::{ExportLayout, ReportInputs, amount, loss_report, mebibytes, plugins};
    use crate::config::{Config, DatabaseBackend};

    /// With PostgreSQL configured, a SQLite file left in the data directory is not
    /// exported for the server's database, not even when PostgreSQL does not answer.
    #[tokio::test]
    async fn a_server_on_postgresql_never_exports_a_sqlite_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = Config::test_stub(&dir.path().join("data"));
        std::fs::create_dir_all(&config.data_dir).expect("data");
        std::fs::write(config.database_path(), "stale").expect("file");
        config.database.backend = DatabaseBackend::Postgres;
        config.database.host = Some("127.0.0.1".to_owned());
        // Nothing listens on the port a listener has just given up.
        let taken = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        config.database.port = Some(taken.local_addr().expect("address").port());
        drop(taken);
        config.database.user = Some("nobody".to_owned());
        config.database.name = Some("nothing".to_owned());
        let args = super::ExportJellyfinArgs {
            out: dir.path().join("out"),
            layout: ExportLayout::Docker,
        };
        let refused = format!(
            "{:#}",
            super::run(&config, &args).await.expect_err("refused")
        );
        assert!(
            refused.contains("its PostgreSQL database")
                && refused.contains("nothing was written")
                && refused.contains("FERROFIN_DATABASE_HOST"),
            "{refused}"
        );
        assert!(!args.out.exists());
        // And one that does answer leaves out every file of such a database.
        config.database.password_file = Some(config.data_dir.join("secrets/password"));
        let left_out = super::source_dirs(&config, &super::NotCopied::default()).not_needed_files;
        for file in [
            "ferrofin.db",
            "ferrofin.db-wal",
            "jellyfin.db",
            "jellyfin.db-shm",
            "data/jellyfin.db",
            "data/jellyfin.db-journal",
            "ferrofin-on-postgresql",
            "secrets/password",
        ] {
            assert!(left_out.contains(&config.data_dir.join(file)), "{file}");
        }
        config.database.backend = DatabaseBackend::Sqlite;
        let left_out = super::source_dirs(&config, &super::NotCopied::default()).not_needed_files;
        assert!(!left_out.contains(&config.data_dir.join("jellyfin.db")));
        // The same command without the settings, after a start on PostgreSQL.
        std::fs::write(crate::last_backend::marker(&config), "").expect("marker");
        let refused = format!(
            "{:#}",
            super::run(&config, &args).await.expect_err("refused")
        );
        assert!(
            refused.contains("last ran on a PostgreSQL database")
                && refused.contains("nothing was written"),
            "{refused}"
        );
        assert!(!args.out.exists());
    }

    fn table(name: &str, rows: u64) -> DroppedTable {
        DroppedTable {
            name: name.to_owned(),
            rows,
        }
    }

    /// The Live TV and plugin lines of [`the_loss_report_reads_as_its_golden_file`].
    fn with_live_tv_and_plugins(inputs: &mut ReportInputs) {
        inputs.live_tv = LiveTvExport {
            tuners: 2,
            guides: 1,
            timers: 3,
            recordings: 1,
            series_timers: 1,
            outside: vec![("MovieRecordingPath".to_owned(), "/mnt/films".to_owned())],
            tuner_files: vec![("Attic".to_owned(), "/srv/ferrofin/tuner.m3u".to_owned())],
            tuner_loopback: vec![("Lounge".to_owned(), "http://127.0.0.1:5004".to_owned())],
            unreadable: vec!["a timer".to_owned()],
            ..LiveTvExport::default()
        };
        inputs.adopted_timers = (2, 1);
        inputs.plugins = plugins::PluginsExport {
            written: vec![
                "TMDb".to_owned(),
                "LDAP-Auth".to_owned(),
                "Intro Skipper".to_owned(),
            ],
            ldap_users: 2,
            kept: vec!["Merge Versions".to_owned()],
            without_counterpart: vec![
                "Single Sign-On".to_owned(),
                "a WASM plugin (5f0e8d1c-0000-4000-8000-000000000001)".to_owned(),
            ],
            host_paths: vec!["LdapRootCaPath"],
            rounded: vec![("Intro Skipper".to_owned(), "IntroStartOffset".to_owned())],
            ..plugins::PluginsExport::default()
        };
    }

    /// The database edits of [`the_loss_report_reads_as_its_golden_file`]: every kind of
    /// first-start line among them.
    fn golden_edits() -> DatabaseEdits {
        DatabaseEdits {
            history: HistoryRewrite {
                generation: Some("10.11.8"),
                recorded: vec![
                    "20260113102337_AddLinkedChildrenTable",
                    "20260113120000_MigrateLinkedChildren",
                    "20260115120000_FixIncorrectOwnerIdRelationships",
                    "20260915120000_MigrateRatingLevels",
                ],
                left_to_run: vec![
                    "20260508130000_MergeDuplicatePeople",
                    "20260522092304_UpdateNormalizedUsername",
                    "20260531160000_DisableLegacyAuthorization",
                    "20260912120000_HarmonizeConflictingUserData",
                ],
            },
            dropped: DroppedObjects {
                tables: vec![
                    table("FerrofinIntroSkipperSegments", 3),
                    table("FerrofinMeta", 1),
                    table("FerrofinNew", 0),
                    table("_sqlx_migrations", 52),
                ],
                indexes: vec![
                    "FerrofinIX_BaseItems_Name".to_owned(),
                    "FerrofinIX_UserData_UserId".to_owned(),
                ],
            },
            carried: CarriedRows {
                mirrored: MirroredLiveTv {
                    channels: 2,
                    programs: 8,
                    favorite_channels: 1,
                },
                ..CarriedRows::default()
            },
            counts: FirstStartCounts {
                shared_paths: 2,
                persons: 1,
                credits: 3,
                play_states: 1,
                ..FirstStartCounts::default()
            },
            art: ArtRelocation {
                kept: vec![
                    "/config/metadata/library/CCCCCCCC-0000-4000-8000-000000000003/primary.jpg"
                        .to_owned(),
                    "/config/metadata/library/DDDDDDDD-0000-4000-8000-000000000004/thumb.jpg"
                        .to_owned(),
                ],
                ..ArtRelocation::default()
            },
            ..DatabaseEdits::default()
        }
    }

    /// Every kind of line the report has, in its order: the golden file is
    /// what an operator reads.
    #[test]
    fn the_loss_report_reads_as_its_golden_file() {
        assert_eq!(
            golden_report(ExportLayout::Docker, &golden_edits()),
            include_str!("export_cmd/testdata/loss_report.txt")
        );
    }

    /// For the Debian package, the lines on what Jellyfin must reach name the
    /// Jellyfin server rather than a container (gl-1900); the rest reads as
    /// for docker.
    #[test]
    fn the_debian_loss_report_reads_as_its_golden_file() {
        let mut edits = golden_edits();
        for kept in &mut edits.art.kept {
            *kept = kept.replacen("/config/", "/var/lib/jellyfin/", 1);
        }
        assert_eq!(
            golden_report(ExportLayout::Debian, &edits),
            include_str!("export_cmd/testdata/loss_report_debian.txt")
        );
    }

    /// The loss report of an export in `layout` with `edits` and every kind
    /// of line's inputs.
    fn golden_report(layout: ExportLayout, edits: &DatabaseEdits) -> String {
        let configuration = ConfigExport {
            files: Vec::new(),
            not_exported: vec![NotExported {
                file: "config/network.xml".to_owned(),
                setting: "CertificatePath".to_owned(),
                reason: "a path in Ferrofin's filesystem",
            }],
        };
        let mut inputs = ReportInputs {
            database_bytes: 43_198_464,
            backups: 2,
            task_state: true,
            left_out: vec![
                (
                    "cache".into(),
                    "the server's cache, log or web client, which Jellyfin does not read",
                ),
                (
                    "metadata".into(),
                    "not the directory the server's settings name for it",
                ),
            ],
            leftovers: 2,
            ran_elsewhere: true,
            metadata_missing: true,
            container_files: vec![
                (
                    "data/collections/Odd/collection.xml".into(),
                    ContainerFile::Kept,
                ),
                (
                    "data/collections/Old/collection.xml".into(),
                    ContainerFile::Emptied,
                ),
                (
                    "data/collections/Saga [boxset]/collection.xml".into(),
                    ContainerFile::LeftOut,
                ),
                (
                    "data/playlists/Mix/playlist.xml".into(),
                    ContainerFile::LeftOut,
                ),
                (
                    "data/playlists/Road/playlist.xml".into(),
                    ContainerFile::LeftOut,
                ),
            ],
            library_containers: vec![
                LibraryContainer {
                    kind: "collection",
                    file: "/media/movies/Heist [boxset]/collection.xml".into(),
                    found: true,
                    stale: true,
                },
                LibraryContainer {
                    kind: "playlist",
                    file: "/media/music/Gone [playlist]/playlist.xml".into(),
                    found: false,
                    stale: false,
                },
                LibraryContainer {
                    kind: "playlist",
                    file: "/media/music/Road.xml".into(),
                    found: true,
                    stale: false,
                },
            ],
            layout,
            ..ReportInputs::default()
        };
        with_live_tv_and_plugins(&mut inputs);
        loss_report(edits, &configuration, &inputs)
    }

    /// A Ferrofin-native database is given a fresh install's history, on
    /// which Jellyfin runs nothing, and a source without backups or task
    /// state leaves nothing outside the database.
    #[test]
    fn an_empty_section_says_so() {
        let edits = DatabaseEdits {
            history: HistoryRewrite::default(),
            dropped: DroppedObjects {
                tables: vec![table("_sqlx_migrations", 1)],
                indexes: Vec::new(),
            },
            ..DatabaseEdits::default()
        };
        let report = loss_report(&edits, &ConfigExport::default(), &ReportInputs::default());
        assert!(
            report.contains(
                "What Jellyfin will change on its first start:\n  None: the database was never adopted from Jellyfin, so its history is the one a fresh install of Jellyfin records, and Jellyfin runs no migration.\n\nSettings Jellyfin is not given:\n  Settings given"
            ),
            "{report}"
        );
        assert!(
            report.ends_with("Backups and scheduled tasks:\n  None.\n"),
            "{report}"
        );
        assert!(report.contains("  _sqlx_migrations (1 row): "), "{report}");
        assert!(!report.contains("indexes"), "{report}");
        // No setting is listed, so the report points at none (gl-2052).
        assert!(
            report.contains("settings (config.json and private.json) are left out of the copy.\n"),
            "{report}"
        );
        assert!(!report.contains("listed above"), "{report}");

        // An adopted database whose history leaves nothing to run.
        let edits = DatabaseEdits {
            history: HistoryRewrite {
                generation: Some("12.2.0"),
                ..HistoryRewrite::default()
            },
            ..edits
        };
        let report = loss_report(&edits, &ConfigExport::default(), &ReportInputs::default());
        assert!(
            report.contains("(the database was adopted as Jellyfin 12.2.0):\n  None.\n\n"),
            "{report}"
        );
        assert!(!report.contains("SQLiteBackups"), "{report}");
    }

    /// A private file replacing a copy keeps the copy's mode; a new one is
    /// its owner's alone.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_private_file_keeps_the_replaced_mode_or_is_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;

        use ferrofin_core::config_export::ExportedFile;

        let out = tempfile::tempdir().expect("tempdir");
        let replaced = out.path().join("plugins/configurations/LDAP-Auth.xml");
        std::fs::create_dir_all(replaced.parent().expect("parent")).expect("dir");
        std::fs::write(&replaced, "old").expect("write");
        std::fs::set_permissions(&replaced, std::fs::Permissions::from_mode(0o640)).expect("mode");
        let file = |path: &str, private| ExportedFile {
            path: path.to_owned(),
            contents: "new".to_owned(),
            private,
        };
        let export = ConfigExport {
            files: vec![
                file("plugins/configurations/LDAP-Auth.xml", true),
                file("config/livetv.xml", true),
                file("config/system.xml", false),
            ],
            not_exported: Vec::new(),
        };
        super::write_configuration(&export, out.path())
            .await
            .expect("writes");
        let mode = |path: &str| {
            std::fs::metadata(out.path().join(path))
                .expect("written")
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode("plugins/configurations/LDAP-Auth.xml"), 0o640);
        assert_eq!(mode("config/livetv.xml"), 0o600);
        assert_eq!(
            std::fs::read_to_string(&replaced).expect("read"),
            "new",
            "replaced"
        );
    }

    #[test]
    fn sizes_are_mebibytes_rounded_up_to_one_decimal() {
        assert_eq!(mebibytes(0), "0.0 MiB");
        assert_eq!(mebibytes(1024 * 1024 * 3 / 2), "1.5 MiB");
        assert_eq!(mebibytes(1), "0.1 MiB", "rounded up");
        assert_eq!(mebibytes(u64::MAX), "1759218604441.6 MiB");
        assert_eq!(amount((1 << 30) - 1), "1024.0 MiB");
        assert_eq!(amount(1 << 30), "1.0 GiB");
        assert_eq!(amount((3 << 30) + 1), "3.1 GiB", "rounded up");
    }
}
