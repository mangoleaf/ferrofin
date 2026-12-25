//! The `[database]` settings: which database the server runs on, and how it
//! reaches a PostgreSQL one.
//!
//! No error built here quotes a value: a connection URL pasted into the wrong
//! setting holds the password, and the error reaches the terminal, the log
//! and the settings page.

use std::path::PathBuf;

use anyhow::Context as _;
use ferrofin_db::postgres::{PostgresSettings, setting as named};
use ferrofin_model::secret::Secret;

use super::{Env, FileConfig, non_blank};

/// What `database.ssl_mode` takes: libpq's `sslmode` names, without `allow`.
pub const SSL_MODES: [&str; 5] = ["disable", "prefer", "require", "verify-ca", "verify-full"];

/// The `--database-*` flags. There is none for the password, since every user
/// of the host can read a command line; it comes from `config.toml`, its
/// variable or `database.password_file`, which those two set as well.
// Each id is the setting's `config.toml` key, as every other flag's is.
#[derive(Debug, Default, Clone, clap::Args)]
pub struct DatabaseFlags {
    /// Database to run on, `sqlite` or `postgres`
    /// (overrides `FERROFIN_DATABASE_BACKEND`).
    #[arg(
        id = "database.backend",
        long = "database-backend",
        value_name = "BACKEND"
    )]
    pub backend: Option<String>,

    /// PostgreSQL server's host name or address
    /// (overrides `FERROFIN_DATABASE_HOST`).
    #[arg(id = "database.host", long = "database-host", value_name = "HOST")]
    pub host: Option<String>,

    /// PostgreSQL server's port (overrides `FERROFIN_DATABASE_PORT`).
    #[arg(id = "database.port", long = "database-port", value_name = "PORT")]
    pub port: Option<u16>,

    /// PostgreSQL user to connect as (overrides `FERROFIN_DATABASE_USER`).
    #[arg(id = "database.user", long = "database-user", value_name = "USER")]
    pub user: Option<String>,

    /// PostgreSQL database's name (overrides `FERROFIN_DATABASE_NAME`).
    #[arg(id = "database.name", long = "database-name", value_name = "NAME")]
    pub name: Option<String>,

    /// TLS to the PostgreSQL server: `disable`, `prefer`, `require`,
    /// `verify-ca` or `verify-full` (overrides `FERROFIN_DATABASE_SSL_MODE`).
    #[arg(
        id = "database.ssl_mode",
        long = "database-ssl-mode",
        value_name = "MODE"
    )]
    pub ssl_mode: Option<String>,

    /// Certificate authority to trust for the PostgreSQL server's certificate,
    /// besides the system's (overrides `FERROFIN_DATABASE_SSL_ROOT_CERT`).
    #[arg(
        id = "database.ssl_root_cert",
        long = "database-ssl-root-cert",
        value_name = "FILE"
    )]
    pub ssl_root_cert: Option<String>,
}

/// The database the server runs on (`database.backend`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DatabaseBackend {
    /// The SQLite file in the data directory
    /// ([`Config::database_path`](super::Config::database_path)).
    #[default]
    Sqlite,
    /// A PostgreSQL server.
    Postgres,
}

/// The `[database]` settings as resolved: a flag, else the variable, else
/// `config.toml`. One that nothing sets, or that is blank, is `None`.
/// [`check`](Self::check) judges them together.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DatabaseSettings {
    /// The database to run on.
    pub backend: DatabaseBackend,
    /// The PostgreSQL server's host name or address.
    pub host: Option<String>,
    /// The PostgreSQL server's port; unset means PostgreSQL's own, 5432.
    pub port: Option<u16>,
    /// The PostgreSQL user to connect as.
    pub user: Option<String>,
    /// The PostgreSQL database's name.
    pub name: Option<String>,
    /// The PostgreSQL password, exactly as written.
    pub password: Option<Secret>,
    /// The file that holds the PostgreSQL password, read when the server connects
    /// ([`postgres`](Self::postgres)).
    pub password_file: Option<PathBuf>,
    /// How the connection uses TLS, one of [`SSL_MODES`]; unset means libpq's
    /// default, `prefer`.
    pub ssl_mode: Option<&'static str>,
    /// A certificate authority to trust for the server's certificate, besides
    /// the operating system's.
    pub ssl_root_cert: Option<PathBuf>,
}

impl DatabaseSettings {
    /// Resolves each setting on its own, so `config.toml` can be loaded alone
    /// for the settings page while a variable sets the backend. An unknown
    /// backend or TLS mode and an unusable port are errors.
    pub(super) fn resolve(
        flags: DatabaseFlags,
        env: &dyn Env,
        file: &FileConfig,
    ) -> anyhow::Result<Self> {
        let text = |flag: Option<String>, var: &str, file: Option<&String>| {
            flag.or_else(|| non_blank(env, var))
                .or_else(|| file.cloned())
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        let backend = text(
            flags.backend,
            "FERROFIN_DATABASE_BACKEND",
            file.database_backend.as_ref(),
        );
        let ssl_mode = text(
            flags.ssl_mode,
            "FERROFIN_DATABASE_SSL_MODE",
            file.database_ssl_mode.as_ref(),
        );
        let port = match flags.port {
            Some(port) => Some(port),
            None => port_variable(env)?,
        }
        .or(file.database_port);
        anyhow::ensure!(port != Some(0), invalid_port());
        Ok(Self {
            backend: match backend.map(|raw| raw.to_ascii_lowercase()).as_deref() {
                None | Some("sqlite") => DatabaseBackend::Sqlite,
                Some("postgres") => DatabaseBackend::Postgres,
                Some(_) => anyhow::bail!(
                    "invalid {}: expected `sqlite` or `postgres`",
                    named("backend")
                ),
            },
            host: text(
                flags.host,
                "FERROFIN_DATABASE_HOST",
                file.database_host.as_ref(),
            ),
            port,
            user: text(
                flags.user,
                "FERROFIN_DATABASE_USER",
                file.database_user.as_ref(),
            ),
            name: text(
                flags.name,
                "FERROFIN_DATABASE_NAME",
                file.database_name.as_ref(),
            ),
            password: [
                env.var("FERROFIN_DATABASE_PASSWORD").map(Secret::from),
                file.database_password.clone(),
            ]
            .into_iter()
            .flatten()
            .find(|password| !password.expose().trim().is_empty()),
            password_file: text(
                None,
                "FERROFIN_DATABASE_PASSWORD_FILE",
                file.database_password_file.as_ref(),
            )
            .map(PathBuf::from),
            ssl_mode: ssl_mode
                .map(|raw| {
                    SSL_MODES
                        .into_iter()
                        .find(|mode| raw.eq_ignore_ascii_case(mode))
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "invalid {}: expected one of {}",
                                named("ssl_mode"),
                                SSL_MODES.join(", ")
                            )
                        })
                })
                .transpose()?,
            ssl_root_cert: text(
                flags.ssl_root_cert,
                "FERROFIN_DATABASE_SSL_ROOT_CERT",
                file.database_ssl_root_cert.as_ref(),
            )
            .map(PathBuf::from),
        })
    }

    /// [`resolve`](Self::resolve) without a `config.toml`: the target of
    /// `ferrofin-server database copy`, which the file does not name.
    pub(crate) fn without_file(flags: DatabaseFlags, env: &dyn Env) -> anyhow::Result<Self> {
        Self::resolve(flags, env, &FileConfig::default())
    }

    /// Whether a server may start on these settings.
    ///
    /// # Errors
    ///
    /// Names each PostgreSQL setting that is set while the backend is SQLite,
    /// each one PostgreSQL needs that is missing, and the password given
    /// twice.
    pub(crate) fn check(&self) -> anyhow::Result<()> {
        let required = [
            ("host", self.host.is_some()),
            ("user", self.user.is_some()),
            ("name", self.name.is_some()),
        ];
        // The password too: a server may trust the host or a certificate.
        let optional = [
            ("port", self.port.is_some()),
            ("password", self.password.is_some()),
            ("password_file", self.password_file.is_some()),
            ("ssl_mode", self.ssl_mode.is_some()),
            ("ssl_root_cert", self.ssl_root_cert.is_some()),
        ];
        match self.backend {
            DatabaseBackend::Sqlite => {
                let set = names(required.iter().chain(&optional), true);
                anyhow::ensure!(
                    set.is_empty(),
                    "PostgreSQL settings set while {} is `sqlite`: {set}. Set the backend to \
                     `postgres`, or remove them",
                    named("backend")
                );
                Ok(())
            }
            DatabaseBackend::Postgres => {
                let missing = names(required.iter(), false);
                anyhow::ensure!(
                    missing.is_empty(),
                    "PostgreSQL settings missing while {} is `postgres`: {missing}",
                    named("backend")
                );
                anyhow::ensure!(
                    self.password.is_none() || self.password_file.is_none(),
                    "{} and {} are both set: set only one",
                    named("password"),
                    named("password_file")
                );
                Ok(())
            }
        }
    }

    /// The settings to connect to PostgreSQL with, once [`check`](Self::check)
    /// has passed. The password file is read here, on every start.
    ///
    /// # Errors
    ///
    /// When the password file cannot be read or holds nothing, naming the
    /// setting but not the path.
    pub(crate) fn postgres(&self) -> anyhow::Result<PostgresSettings> {
        let password = match &self.password_file {
            None => self.password.clone(),
            Some(path) => {
                let mut text = std::fs::read_to_string(path)
                    .with_context(|| format!("cannot read {}", named("password_file")))?;
                // The line end an editor or `echo` leaves, and no other blank: a
                // password may end in one.
                if text.ends_with('\n') {
                    text.pop();
                    if text.ends_with('\r') {
                        text.pop();
                    }
                }
                anyhow::ensure!(!text.is_empty(), "{} is empty", named("password_file"));
                Some(Secret::from(text))
            }
        };
        Ok(PostgresSettings {
            host: self.host.clone().unwrap_or_default(),
            port: self.port,
            user: self.user.clone().unwrap_or_default(),
            name: self.name.clone().unwrap_or_default(),
            password,
            ssl_mode: self.ssl_mode,
            ssl_root_cert: self.ssl_root_cert.clone(),
        })
    }
}

/// The port in `FERROFIN_DATABASE_PORT`. A Kubernetes Service named
/// `ferrofin-database` puts `tcp://<address>:<port>` there, which is ignored with
/// a warning. Any other value that is no port number is an error: ignored, it
/// would lead to another server than the one meant.
fn port_variable(env: &dyn Env) -> anyhow::Result<Option<u16>> {
    match non_blank(env, "FERROFIN_DATABASE_PORT") {
        None => Ok(None),
        Some(raw) if raw.starts_with("tcp://") => {
            env.warn(
                "FERROFIN_DATABASE_PORT holds a `tcp://` URL, as Kubernetes sets it for a Service \
                 named `ferrofin-database`, and is ignored, as if it were unset"
                    .to_owned(),
            );
            Ok(None)
        }
        Some(raw) => raw.parse().map(Some).map_err(|_| invalid_port()),
    }
}

/// What stops a start whose `database.port` cannot be used.
pub(crate) fn invalid_port() -> anyhow::Error {
    anyhow::anyhow!(
        "invalid {}: expected a port number from 1 to 65535",
        named("port")
    )
}

/// The `fields` that are set, or those that are not, each [`named`].
fn names<'a>(fields: impl Iterator<Item = &'a (&'a str, bool)>, set: bool) -> String {
    fields
        .filter(|(_, is_set)| *is_set == set)
        .map(|(field, _)| named(field))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests;
