//! Connecting to a PostgreSQL database: the options, the checks that say what
//! to change when it cannot be used, and the two connection pools.
//!
//! No error or log line here quotes a setting's value, and none a server's
//! message about the login, which quotes the user and the database: a connection
//! URL pasted into the wrong setting holds the password. (A TLS error can name
//! the host or the certificate file, once the one has resolved and the other
//! been read.)

pub mod schema;
pub(crate) mod search_index;

use std::path::PathBuf;
use std::str::FromStr as _;
use std::time::Duration;

use ferrofin_model::secret::Secret;
use sqlx::postgres::{PgConnectOptions, PgConnection, PgPool, PgPoolOptions, PgSslMode};
use sqlx::{ConnectOptions as _, Connection as _, Row as _};

use crate::error::{DbError, Result};

/// The oldest PostgreSQL that is supported, as `server_version_num` counts:
/// 17.0. It is the first with the built-in `pg_c_utf8` collation, which name
/// searches need.
const MIN_VERSION_NUM: i32 = 170_000;

/// PostgreSQL's port when `database.port` is unset.
pub const DEFAULT_PORT: u16 = 5432;

/// What the server calls itself on its connections (`application_name`), and how
/// anything else tells that one is running on the database.
pub(crate) const SERVER_NAME: &str = "Ferrofin";

/// How long a statement on the writer waits for a lock before it fails: as long
/// as SQLite's writer waits for one by default ([`crate::SqliteTuning`]). Without
/// a limit, a server that hangs while it holds the write lock stops the other one
/// for good.
const WRITER_LOCK_TIMEOUT: &str = "30s";

/// How long a pooled connection has been idle when it is pinged before its next
/// use. The ping finds one that a restart of the database server cut off, and
/// costs a round trip: before every use, as sqlx does it, it doubles the time of
/// a read over a network. One in use this shortly before the restart still
/// fails a statement.
const PING_AFTER_IDLE: Duration = Duration::from_secs(1);

/// The variables sqlx's connect options start from (sqlx-postgres 0.9.1,
/// `PgConnectOptions::new_without_pgpass`; read it again when sqlx moves). Most
/// are overwritten by the settings, but `PGOPTIONS` is only ever added to, and
/// `PGHOSTADDR` and the certificates cannot be cleared.
const SQLX_VARIABLES: [&str; 12] = [
    "PGHOST",
    "PGHOSTADDR",
    "PGPORT",
    "PGUSER",
    "PGPASSWORD",
    "PGDATABASE",
    "PGSSLMODE",
    "PGSSLROOTCERT",
    "PGSSLCERT",
    "PGSSLKEY",
    "PGAPPNAME",
    "PGOPTIONS",
];

/// How to reach a PostgreSQL database: the `[database]` settings. Not `Debug`,
/// for the reason above.
#[derive(Clone)]
pub struct PostgresSettings {
    /// `database.host`: a name, an address, or the directory of a Unix socket.
    pub host: String,
    /// `database.port`; unset means 5432.
    pub port: Option<u16>,
    /// `database.user`.
    pub user: String,
    /// `database.name`.
    pub name: String,
    /// `database.password`, or what `database.password_file` holds. Unset for a
    /// server that asks for none.
    pub password: Option<Secret>,
    /// `database.ssl_mode`, by libpq's names; unset means `prefer`.
    pub ssl_mode: Option<&'static str>,
    /// `database.ssl_root_cert`: a certificate authority to trust besides the
    /// operating system's.
    pub ssl_root_cert: Option<PathBuf>,
}

/// How many connections the dedicated configuration-write pool holds: enough
/// for different keys to write at once on one pod, apart from the single
/// database-wide writer connection.
const CONFIG_POOL_CONNECTIONS: u32 = 4;

/// How many connections the dedicated coordination pool holds: lease and
/// transcode ownership heartbeats, claims and fenced writes run in
/// `READ COMMITTED` row-locked transactions on it, so a long writer
/// transaction (a scan batch, a migration, an admin write) that holds the
/// database-wide writer lock cannot block them past their TTL.
const COORDINATION_POOL_CONNECTIONS: u32 = 8;

/// The connection pools of a PostgreSQL database.
#[derive(Debug, Clone)]
pub struct PostgresPools {
    /// The reader pool.
    pub read: PgPool,
    /// The writer pool, of one connection, as on SQLite: the code is written for
    /// writes that never interleave within a server.
    pub write: PgPool,
    /// The dedicated pool of the per-key configuration write, serialised by its
    /// row lock rather than the database-wide writer lock.
    pub config: PgPool,
    /// The dedicated pool of the HA coordination hot paths: leases, claims,
    /// ownership and presence heartbeats, serialised by row locks and fences
    /// instead of the database-wide writer lock.
    pub coord: PgPool,
}

/// The `[database]` setting `field` by its key and its variable.
#[must_use]
pub fn setting(field: &str) -> String {
    format!(
        "database.{field} (FERROFIN_DATABASE_{})",
        field.to_ascii_uppercase()
    )
}

impl PostgresPools {
    /// Connects to the database `settings` names, checks that Ferrofin can run
    /// on it, and opens its pools: `pool_size` readers and one writer, each
    /// connection keeping `statement_cache` prepared statements.
    ///
    /// # Errors
    /// Returns [`DbError::Postgres`], naming the setting to change, when the
    /// server cannot be reached, refuses the login or the TLS connection, or is
    /// older than 17, or when the database is not UTF-8 or grants no right to
    /// create tables, and [`DbError::Sqlx`] when the connection fails over
    /// something no setting is about.
    pub async fn connect(
        settings: &PostgresSettings,
        pool_size: u32,
        statement_cache: usize,
    ) -> Result<Self> {
        // The pools' own connections would wait out a refused one and then
        // report only a timeout.
        connect_one(settings, SERVER_NAME).await?.close().await?;

        let options =
            connect_options(settings, SERVER_NAME)?.statement_cache_capacity(statement_cache);
        let read = pool_options()
            .max_connections(pool_size)
            .connect_with(options.clone())
            .await
            .map_err(connect_error)?;
        let write = pool_options()
            .max_connections(1)
            .connect_with(
                options
                    .clone()
                    .options([("lock_timeout", WRITER_LOCK_TIMEOUT)]),
            )
            .await
            .map_err(connect_error)?;
        let config = pool_options()
            .max_connections(CONFIG_POOL_CONNECTIONS)
            .connect_with(
                options
                    .clone()
                    .options([("lock_timeout", WRITER_LOCK_TIMEOUT)]),
            )
            .await
            .map_err(connect_error)?;
        let coord = pool_options()
            .max_connections(COORDINATION_POOL_CONNECTIONS)
            .connect_with(options.options([("lock_timeout", WRITER_LOCK_TIMEOUT)]))
            .await
            .map_err(connect_error)?;
        Ok(Self {
            read,
            write,
            config,
            coord,
        })
    }

    /// Closes every pool, waiting for checked-out connections to be returned.
    pub async fn close(&self) {
        self.coord.close().await;
        self.config.close().await;
        self.write.close().await;
        self.read.close().await;
    }
}

/// A pool whose connections are pinged before use only after
/// [`PING_AFTER_IDLE`]. One that does not answer is replaced.
fn pool_options() -> PgPoolOptions {
    PgPoolOptions::new()
        .test_before_acquire(false)
        .before_acquire(|conn, pooled| {
            Box::pin(async move {
                if pooled.idle_for < PING_AFTER_IDLE {
                    return Ok(true);
                }
                let answer = conn.ping().await;
                if let Err(error) = &answer {
                    tracing::info!(%error, "an idle PostgreSQL connection is gone: opening another");
                }
                Ok(answer.is_ok())
            })
        })
}

/// One connection to the database `settings` names, as `application_name`, once
/// it is checked that Ferrofin can run on it. A server that does not answer is
/// given up after as long as a pool would wait.
///
/// # Errors
/// As [`PostgresPools::connect`].
pub(crate) async fn connect_one(
    settings: &PostgresSettings,
    application_name: &str,
) -> Result<PgConnection> {
    refuse_ambient_variables(|name| std::env::var_os(name).is_some())?;
    check_root_cert(settings).await?;
    let mut conn = open(&connect_options(settings, application_name)?).await?;
    let server = check(&mut conn).await?;
    tracing::info!(
        server_version = %server.version,
        tls = server.tls.as_deref().unwrap_or("off"),
        "connected to PostgreSQL"
    );
    Ok(conn)
}

/// Whether the database `settings` name holds a user: `false` for one that
/// Ferrofin never migrated, for one that holds only what the migrations insert,
/// and for one that a failed copy left without its users. It changes nothing.
///
/// A copy that is filling the database shows its rows only once it is done, and
/// holds the migrations' lock until then. So "no user" is the answer only when the
/// database still has none with that lock held.
///
/// # Errors
/// As [`PostgresPools::connect`] and, when the lock stays taken, as
/// [`schema::migrate`]; [`DbError::Sqlx`] when a query fails.
pub async fn has_users(settings: &PostgresSettings) -> Result<bool> {
    let mut conn = connect_one(settings, SERVER_NAME).await?;
    let mut held = any_user(&mut conn).await?;
    conn.close().await?;
    if !held {
        let options = connect_options(settings, SERVER_NAME)?;
        let mut conn = schema::lock(&options, schema::LOCK_TIMEOUT, schema::LOCK_PAUSE).await?;
        held = any_user(&mut conn).await?;
        // This frees the lock.
        conn.close().await?;
    }
    Ok(held)
}

/// Whether the database has the `Users` table and a row in it.
async fn any_user(conn: &mut PgConnection) -> Result<bool> {
    let migrated: bool = sqlx::query_scalar(r#"SELECT to_regclass('"Users"') IS NOT NULL"#)
        .fetch_one(&mut *conn)
        .await?;
    Ok(migrated
        && sqlx::query_scalar(r#"SELECT EXISTS (SELECT 1 FROM "Users")"#)
            .fetch_one(conn)
            .await?)
}

/// Connects with `options`, for no longer than a pool would wait.
pub(crate) async fn open(options: &PgConnectOptions) -> Result<PgConnection> {
    let limit = PgPoolOptions::new().get_acquire_timeout();
    tokio::time::timeout(limit, options.connect())
        .await
        .map_err(|_| unreachable("it did not answer in time"))?
        .map_err(connect_error)
}

/// sqlx's options for `settings`, field by field: a connection URL would have
/// sqlx read `~/.pgpass` too.
fn connect_options(
    settings: &PostgresSettings,
    application_name: &str,
) -> Result<PgConnectOptions> {
    let mut options = PgConnectOptions::new_without_pgpass()
        .host(&settings.host)
        .port(settings.port.unwrap_or(DEFAULT_PORT))
        .username(&settings.user)
        .database(&settings.name)
        .ssl_mode(ssl_mode(settings)?)
        .application_name(application_name)
        // `jit`: compiling a browse query can take seconds, running it
        // milliseconds. `synchronous_commit`: as SQLite's `synchronous =
        // NORMAL`, a crash of the database server can lose the last commits but
        // corrupts nothing.
        .options([("jit", "off"), ("synchronous_commit", "off")]);
    if let Some(password) = &settings.password {
        options = options.password(password.expose());
    }
    if let Some(path) = &settings.ssl_root_cert {
        options = options.ssl_root_cert(path);
    }
    Ok(options)
}

/// Refuses to connect while a variable sqlx would take a connection setting
/// from is set, whatever its value.
fn refuse_ambient_variables(is_set: impl Fn(&str) -> bool) -> Result<()> {
    let set: Vec<&str> = SQLX_VARIABLES
        .into_iter()
        .filter(|name| is_set(name))
        .collect();
    if set.is_empty() {
        return Ok(());
    }
    Err(unusable(format!(
        "{} set in the environment, which would change the connection behind the `[database]` \
         settings: unset it, and use those settings",
        set.join(", ")
    )))
}

/// The TLS mode `settings` ask for. `require` with a root certificate checks the
/// server's against it (`verify-ca`), as libpq does and sqlx says it does but
/// does not.
fn ssl_mode(settings: &PostgresSettings) -> Result<PgSslMode> {
    let mode = settings
        .ssl_mode
        .map_or(Ok(PgSslMode::Prefer), PgSslMode::from_str)
        .map_err(|_| unusable(format!("{} is no TLS mode", setting("ssl_mode"))))?;
    Ok(match mode {
        PgSslMode::Require if settings.ssl_root_cert.is_some() => PgSslMode::VerifyCa,
        mode => mode,
    })
}

/// Whether a connection in `mode` checks who signed the server's certificate.
fn checks_certificate(mode: PgSslMode) -> bool {
    matches!(mode, PgSslMode::VerifyCa | PgSslMode::VerifyFull)
}

/// Checks that `database.ssl_root_cert`, when it is set, can be read and holds a
/// certificate: sqlx takes a file without one for no certificate at all.
async fn check_root_cert(settings: &PostgresSettings) -> Result<()> {
    let Some(path) = &settings.ssl_root_cert else {
        return Ok(());
    };
    if !checks_certificate(ssl_mode(settings)?) {
        tracing::warn!(
            "{} is set, but the TLS mode in {} does not check the server's certificate",
            setting("ssl_root_cert"),
            setting("ssl_mode")
        );
    }
    let pem = tokio::fs::read(path)
        .await
        .map_err(|error| unusable(format!("cannot read {}: {error}", setting("ssl_root_cert"))))?;
    if String::from_utf8_lossy(&pem).contains("-----BEGIN CERTIFICATE-----") {
        return Ok(());
    }
    Err(unusable(format!(
        "{} holds no PEM certificate",
        setting("ssl_root_cert")
    )))
}

/// What [`check`] learned of the server.
struct Server {
    /// Its version, e.g. `17.10`.
    version: String,
    /// The TLS version of the connection, `None` without TLS.
    tls: Option<String>,
}

/// Checks that Ferrofin can run on the database `conn` is connected to.
async fn check(conn: &mut PgConnection) -> Result<Server> {
    let row = sqlx::query(
        "SELECT current_setting('server_version_num')::int4 AS version_num,
                current_setting('server_version') AS version,
                current_setting('server_encoding') AS encoding,
                current_schema()::text AS schema,
                has_schema_privilege(current_schema()::text, 'CREATE') AS may_create,
                (SELECT version FROM pg_stat_ssl WHERE pid = pg_backend_pid()) AS tls",
    )
    .fetch_one(conn)
    .await?;
    let version: String = row.try_get("version")?;
    refuse_old_server(row.try_get("version_num")?, &version)?;
    let encoding: String = row.try_get("encoding")?;
    if encoding != "UTF8" {
        return Err(unusable(format!(
            "the database's encoding is {encoding}, not UTF8: name one created with \
             `ENCODING 'UTF8'` in {}",
            setting("name")
        )));
    }
    let Some(schema) = row.try_get::<Option<String>, _>("schema")? else {
        return Err(unusable(format!(
            "the database has no schema on the search path of {}: create one, or set the \
             user's `search_path`",
            setting("user")
        )));
    };
    if !row
        .try_get::<Option<bool>, _>("may_create")?
        .unwrap_or(false)
    {
        return Err(unusable(format!(
            "{} may not create tables in the schema `{schema}`: make that user the owner of the \
             database in {}, or `GRANT CREATE ON SCHEMA` to it",
            setting("user"),
            setting("name")
        )));
    }
    Ok(Server {
        version,
        tls: row.try_get("tls")?,
    })
}

/// Refuses a server older than [`MIN_VERSION_NUM`].
fn refuse_old_server(version_num: i32, version: &str) -> Result<()> {
    if version_num >= MIN_VERSION_NUM {
        return Ok(());
    }
    Err(unusable(format!(
        "the server at {} runs PostgreSQL {version}; Ferrofin needs {} or later",
        setting("host"),
        MIN_VERSION_NUM / 10_000
    )))
}

/// The error for a database Ferrofin cannot use as it is configured.
fn unusable(reason: String) -> DbError {
    DbError::Postgres { reason }
}

/// The error for a server that does not answer.
fn unreachable(cause: impl std::fmt::Display) -> DbError {
    unusable(format!(
        "no PostgreSQL server answered at {} and {}: {cause}",
        setting("host"),
        setting("port")
    ))
}

/// Says which setting an `error` of a new connection comes down to. A
/// server's own message is left out: it quotes the user and the database.
fn connect_error(error: sqlx::Error) -> DbError {
    let code = match error {
        // What rustls refuses is `InvalidData`; no socket error is.
        sqlx::Error::Io(cause) if cause.kind() == std::io::ErrorKind::InvalidData => {
            return tls_error(&cause);
        }
        sqlx::Error::Tls(cause) => return tls_error(&cause),
        sqlx::Error::Io(cause) => return unreachable(cause),
        sqlx::Error::Database(ref cause) => cause.code().unwrap_or_default().into_owned(),
        other => return other.into(),
    };
    unusable(refusal(&code))
}

/// What a server that refused the connection with the SQLSTATE `code` says is
/// wrong.
fn refusal(code: &str) -> String {
    match code {
        "28P01" => format!(
            "the server refused the password: check {}, {} or {}",
            setting("user"),
            setting("password"),
            setting("password_file")
        ),
        "28000" => format!(
            "the server refused the login: it has no such user, or its `pg_hba.conf` does not \
             allow this user, database, address or TLS mode; check {}, {} and {}",
            setting("user"),
            setting("name"),
            setting("ssl_mode")
        ),
        "3D000" => format!("the server has no such database: check {}", setting("name")),
        "42501" => format!(
            "{} may not connect to the database in {}",
            setting("user"),
            setting("name")
        ),
        "53300" => "the server has no connection left: raise its `max_connections`, or lower \
                    `db_pool` (FERROFIN_DB_POOL)"
            .to_owned(),
        "57P03" => format!(
            "the server at {} is starting up or shutting down",
            setting("host")
        ),
        code => format!("the server refused the connection with SQLSTATE {code}; its log says why"),
    }
}

/// The error for a TLS connection that failed.
fn tls_error(cause: &dyn std::fmt::Display) -> DbError {
    unusable(format!(
        "the TLS connection failed: {cause}; check {} and {}",
        setting("ssl_mode"),
        setting("ssl_root_cert")
    ))
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    /// Settings for a server that is not there.
    fn nowhere() -> PostgresSettings {
        PostgresSettings {
            host: "127.0.0.1".to_owned(),
            port: Some(1),
            user: "ferrofin".to_owned(),
            name: "ferrofin".to_owned(),
            password: Some(Secret::from("hunter2")),
            ssl_mode: None,
            ssl_root_cert: None,
        }
    }

    #[tokio::test]
    async fn a_server_that_does_not_answer_names_the_host_and_the_port() {
        // Nothing listens on port 1, and `.invalid` never resolves.
        for host in ["127.0.0.1", "ferrofin.invalid"] {
            let settings = PostgresSettings {
                host: host.to_owned(),
                ..nowhere()
            };
            let options = connect_options(&settings, SERVER_NAME).expect("options");
            let refused = open(&options).await.expect_err("nobody listens");
            let message = refused.to_string();
            assert!(
                message.contains("database.host (FERROFIN_DATABASE_HOST)")
                    && message.contains("database.port (FERROFIN_DATABASE_PORT)"),
                "{message}"
            );
            assert!(
                !message.contains("hunter2") && !message.contains(host),
                "{message}"
            );
        }
    }

    #[tokio::test]
    async fn a_root_certificate_file_without_one_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ca.crt");
        let mut settings = nowhere();
        settings.ssl_root_cert = Some(path.clone());
        let missing = check_root_cert(&settings).await.expect_err("no file");
        std::fs::write(&path, "-----BEGIN PRIVATE KEY-----").expect("write");
        let empty = check_root_cert(&settings).await.expect_err("no PEM");
        for message in [missing.to_string(), empty.to_string()] {
            assert!(
                message.contains("database.ssl_root_cert (FERROFIN_DATABASE_SSL_ROOT_CERT)"),
                "{message}"
            );
            assert!(!message.contains("ca.crt"), "{message}");
        }
    }

    #[rstest]
    #[case::disable(Some("disable"), false, PgSslMode::Disable, false)]
    #[case::unset(None, false, PgSslMode::Prefer, false)]
    #[case::prefer(Some("prefer"), true, PgSslMode::Prefer, false)]
    #[case::require(Some("require"), false, PgSslMode::Require, false)]
    #[case::require_with_a_certificate(Some("require"), true, PgSslMode::VerifyCa, true)]
    #[case::verify_ca(Some("verify-ca"), false, PgSslMode::VerifyCa, true)]
    #[case::verify_full(Some("verify-full"), true, PgSslMode::VerifyFull, true)]
    fn each_tls_mode_is_libpqs(
        #[case] mode: Option<&'static str>,
        #[case] root_cert: bool,
        #[case] expected: PgSslMode,
        #[case] checks: bool,
    ) {
        let settings = PostgresSettings {
            ssl_mode: mode,
            ssl_root_cert: root_cert.then(|| PathBuf::from("ca.crt")),
            ..nowhere()
        };
        let read = ssl_mode(&settings).expect("a mode");
        assert_eq!(format!("{read:?}"), format!("{expected:?}"));
        assert_eq!(checks_certificate(read), checks);
    }

    #[rstest]
    #[case::password("28P01", "database.password (FERROFIN_DATABASE_PASSWORD)")]
    #[case::login("28000", "database.user (FERROFIN_DATABASE_USER)")]
    #[case::database("3D000", "database.name (FERROFIN_DATABASE_NAME)")]
    #[case::connect_right("42501", "database.name (FERROFIN_DATABASE_NAME)")]
    #[case::no_connection_left("53300", "FERROFIN_DB_POOL")]
    #[case::starting("57P03", "database.host (FERROFIN_DATABASE_HOST)")]
    #[case::another("XX000", "SQLSTATE XX000")]
    fn a_refused_connection_names_the_setting(#[case] code: &str, #[case] says: &str) {
        let message = refusal(code);
        assert!(message.contains(says), "{message}");
    }

    #[test]
    fn a_server_older_than_17_is_refused() {
        // The last 16 and the first 17, betas of 17 included.
        let error = refuse_old_server(160_014, "16.14").expect_err("too old");
        assert_eq!(
            error.to_string(),
            "cannot use the PostgreSQL database: the server at database.host \
             (FERROFIN_DATABASE_HOST) runs PostgreSQL 16.14; Ferrofin needs 17 or later"
        );
        refuse_old_server(170_000, "17.0").expect("supported");
    }

    #[test]
    fn a_variable_sqlx_reads_is_refused_by_name() {
        refuse_ambient_variables(|_| false).expect("nothing is set");
        // `PGID` is a container's group id, no setting of PostgreSQL's.
        refuse_ambient_variables(|name| name == "PGID").expect("not sqlx's");
        let error = refuse_ambient_variables(|name| ["PGHOST", "PGOPTIONS"].contains(&name))
            .expect_err("set");
        assert!(
            error.to_string().contains(": PGHOST, PGOPTIONS set in"),
            "{error}"
        );
    }
}
