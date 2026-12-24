//! Connecting to a PostgreSQL database: the options, the checks that say what
//! to change when it cannot be used, and the two connection pools.
//!
//! No error or log line here quotes a setting's value, a server's message
//! included: a connection URL pasted into the wrong setting holds the password.

use std::path::{Path, PathBuf};
use std::str::FromStr as _;

use ferrofin_model::secret::Secret;
use sqlx::postgres::{PgConnectOptions, PgConnection, PgPool, PgPoolOptions, PgSslMode};
use sqlx::{ConnectOptions as _, Connection as _, Row as _};

use crate::error::{DbError, Result};

/// The oldest PostgreSQL that is supported, as `server_version_num` counts:
/// 17.0. It is the first with the built-in `pg_c_utf8` collation, which name
/// searches need.
const MIN_VERSION_NUM: i32 = 170_000;

/// PostgreSQL's port when `database.port` is unset.
const DEFAULT_PORT: u16 = 5432;

/// How long a statement on the writer waits for a lock before it fails: as
/// long as SQLite's writer waits for one (its busy timeout). Without a limit, a
/// server that hangs while it holds the write lock stops the other one for good.
const WRITER_LOCK_TIMEOUT: &str = "30s";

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

/// How to reach a PostgreSQL database: the `[database]` settings.
#[derive(Debug, Clone)]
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

/// The connection pools of a PostgreSQL database.
#[derive(Debug, Clone)]
pub struct PostgresPools {
    /// The reader pool.
    pub read: PgPool,
    /// The writer pool, of one connection, as on SQLite: the code is written for
    /// writes that never interleave within a server.
    pub write: PgPool,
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
    /// create tables.
    pub async fn connect(
        settings: &PostgresSettings,
        pool_size: u32,
        statement_cache: usize,
    ) -> Result<Self> {
        let options = connect_options(settings, statement_cache).await?;
        // The pools' own connections would wait out a refused one and then
        // report only a timeout, so the first is made here.
        let limit = PgPoolOptions::new().get_acquire_timeout();
        let mut conn = tokio::time::timeout(limit, options.connect())
            .await
            .map_err(|_| unreachable("it did not answer in time"))?
            .map_err(connect_error)?;
        let server = check(&mut conn).await?;
        conn.close().await?;

        let read = PgPoolOptions::new()
            .max_connections(pool_size)
            .connect_with(options.clone())
            .await?;
        let write = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.options([("lock_timeout", WRITER_LOCK_TIMEOUT)]))
            .await?;
        tracing::info!(
            server_version = %server.version,
            tls = server.tls.as_deref().unwrap_or("off"),
            reader_connections = pool_size,
            writer_connections = 1,
            "connected to PostgreSQL"
        );
        Ok(Self { read, write })
    }

    /// Closes both pools, waiting for checked-out connections to be returned.
    pub async fn close(&self) {
        self.write.close().await;
        self.read.close().await;
    }
}

/// sqlx's options for `settings`, field by field: a connection URL would have
/// sqlx read `~/.pgpass` too.
async fn connect_options(
    settings: &PostgresSettings,
    statement_cache: usize,
) -> Result<PgConnectOptions> {
    refuse_ambient_variables(|name| std::env::var_os(name).is_some())?;
    let mut options = PgConnectOptions::new_without_pgpass()
        .host(&settings.host)
        .port(settings.port.unwrap_or(DEFAULT_PORT))
        .username(&settings.user)
        .database(&settings.name)
        .ssl_mode(ssl_mode(settings)?)
        .application_name("Ferrofin")
        .statement_cache_capacity(statement_cache)
        // `jit`: compiling a browse query can take seconds, running it
        // milliseconds. `synchronous_commit`: as SQLite's `synchronous =
        // NORMAL`, a crash of the database server can lose the last commits but
        // corrupts nothing.
        .options([("jit", "off"), ("synchronous_commit", "off")]);
    if let Some(password) = &settings.password {
        options = options.password(password.expose());
    }
    if let Some(path) = &settings.ssl_root_cert {
        check_root_cert(path).await?;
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

/// Checks that `database.ssl_root_cert` can be read and holds a certificate:
/// sqlx takes a file without one for no certificate at all.
async fn check_root_cert(path: &Path) -> Result<()> {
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

/// Says which setting an `error` of the first connection comes down to. A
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
    unusable(match code.as_str() {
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
    })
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
    use super::*;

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
