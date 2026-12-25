//! The `[database]` settings through the loader the binary runs, with a fake
//! environment and a temporary `config.toml`: which layer wins, and what stops
//! the boot.

use clap::{CommandFactory as _, Parser as _};
use rstest::rstest;

use super::*;
use crate::config::{Cli, Config};

/// PostgreSQL settings nothing is missing from.
const COMPLETE: &str = "backend = \"postgres\"\nhost = \"db\"\nuser = \"u\"\nname = \"ferrofin\"\n";

/// What a start does with `section` as `[database]` in `config.toml` (blank:
/// no file), `vars` and `flags`.
fn start(section: &str, vars: &[(&str, &str)], flags: &[&str]) -> anyhow::Result<Config> {
    let dir = tempfile::tempdir().expect("temp dir");
    if !section.is_empty() {
        std::fs::write(
            dir.path().join("config.toml"),
            format!("[database]\n{section}"),
        )
        .expect("write");
    }
    let data_dir = dir.path().to_str().expect("UTF-8 path");
    let cli = Cli::try_parse_from(
        ["ferrofin-server", "--data-dir", data_dir]
            .iter()
            .chain(flags),
    )
    .expect("flags");
    Config::load_with_vars(cli, &|key| {
        vars.iter()
            .find(|(var, _)| *var == key)
            .map(|(_, value)| (*value).to_owned())
    })
}

/// [`start`]'s error.
fn refusal(section: &str, vars: &[(&str, &str)], flags: &[&str]) -> String {
    match start(section, vars, flags) {
        Ok(config) => panic!("starts on {:?}", config.database),
        Err(err) => format!("{err:#}"),
    }
}

/// B1: SQLite with nothing set, or with only what says so.
#[rstest]
#[case::no_section("", &[])]
#[case::empty_section("# nothing\n", &[])]
#[case::sqlite("backend = \"sqlite\"\n", &[])]
#[case::any_case("backend = \" SQLite \"\n", &[])]
#[case::blank("host = \"\"\npassword = \"\"\n", &[("FERROFIN_DATABASE_USER", " ")])]
fn sqlite_starts(#[case] section: &str, #[case] vars: &[(&str, &str)]) {
    let config = start(section, vars, &[]).expect("starts");
    assert_eq!(config.database, DatabaseSettings::default());
    assert!(
        config.load_warnings.is_empty(),
        "{:?}",
        config.load_warnings
    );
}

/// A Kubernetes Service named `ferrofin-database` sets this variable to a
/// URL: a warning, and no port, so the next layer's applies.
#[rstest]
#[case::on_sqlite("", None)]
#[case::on_postgres(&format!("{COMPLETE}port = 5433\n"), Some(5433))]
fn a_service_variable_in_the_port_is_ignored_with_a_warning(
    #[case] section: &str,
    #[case] port: Option<u16>,
) {
    let vars = [("FERROFIN_DATABASE_PORT", "tcp://10.0.0.5:5432")];
    let config = start(section, &vars, &[]).expect("starts");
    assert_eq!(config.database.port, port);
    assert_eq!(config.load_warnings.len(), 1);
    assert!(config.load_warnings[0].contains("FERROFIN_DATABASE_PORT"));
}

/// Any other variable that holds no port number stops the start, whatever the
/// backend, and so does 0 from every layer: the port of the layer below could
/// be another server's.
#[rstest]
#[case::typing_error("", &[("FERROFIN_DATABASE_PORT", "5433x")], &[])]
#[case::out_of_range("", &[("FERROFIN_DATABASE_PORT", "70000")], &[])]
#[case::a_connection_url("", &[("FERROFIN_DATABASE_PORT", "postgres://u:hunter2@db:5433")], &[])]
#[case::zero_in_the_variable("", &[("FERROFIN_DATABASE_PORT", "0")], &[])]
#[case::zero_in_the_flag("", &[], &["--database-port", "0"])]
#[case::zero_in_the_file("port = 0\n", &[], &[])]
fn an_unusable_port_stops_the_start(
    #[case] port: &str,
    #[case] vars: &[(&str, &str)],
    #[case] flags: &[&str],
) {
    for section in ["", COMPLETE] {
        assert_eq!(
            refusal(&format!("{section}{port}"), vars, flags),
            "invalid database.port (FERROFIN_DATABASE_PORT): expected a port number from 1 to 65535"
        );
    }
}

/// B4: each invalid combination stops the start, naming the setting at fault
/// and no other but the backend.
#[rstest]
#[case::unknown_backend("backend = \"mysql\"\n", &["database.backend", "`sqlite` or `postgres`"])]
#[case::host_on_sqlite("host = \"db\"\n", &["database.host", "`sqlite`"])]
#[case::port_on_sqlite("backend = \"sqlite\"\nport = 5432\n", &["database.port"])]
#[case::user_on_sqlite("user = \"u\"\n", &["database.user"])]
#[case::name_on_sqlite("name = \"n\"\n", &["database.name"])]
#[case::password_on_sqlite("password = \"hunter2\"\n", &["database.password"])]
#[case::password_file_on_sqlite("password_file = \"/f\"\n", &["database.password_file"])]
#[case::ssl_mode_on_sqlite("ssl_mode = \"prefer\"\n", &["database.ssl_mode"])]
#[case::ssl_root_cert_on_sqlite("ssl_root_cert = \"/c\"\n", &["database.ssl_root_cert"])]
#[case::all_missing(
    "backend = \"postgres\"\n",
    &["database.host (FERROFIN_DATABASE_HOST)", "database.user", "database.name"]
)]
#[case::one_missing(
    "backend = \"postgres\"\nhost = \"db\"\nuser = \"u\"\n",
    &["missing", "database.name"]
)]
#[case::blank_is_missing(
    "backend = \"postgres\"\nhost = \" \"\nuser = \"u\"\nname = \"n\"\n",
    &["missing", "database.host"]
)]
#[case::unknown_ssl_mode(
    "backend = \"postgres\"\nssl_mode = \"allow\"\n",
    &["database.ssl_mode", "disable, prefer, require, verify-ca, verify-full"]
)]
#[case::port_out_of_range("backend = \"postgres\"\nport = 70000\n", &["database.port"])]
fn an_invalid_section_stops_the_start(#[case] section: &str, #[case] says: &[&str]) {
    let message = refusal(section, &[], &[]);
    for text in says {
        assert!(message.contains(text), "{text}: {message}");
    }
    for field in [
        "host",
        "port",
        "user",
        "name",
        "password",
        "password_file",
        "ssl_mode",
        "ssl_root_cert",
    ] {
        let named = message.contains(&format!("database.{field} ("));
        let at_fault = says
            .iter()
            .any(|text| text.split(' ').next() == Some(&format!("database.{field}")));
        assert!(!named || at_fault, "{field}: {message}");
    }
    assert!(!message.contains("hunter2"), "{message}");
}

/// B4: the password given twice, from the same layer or two.
#[rstest]
#[case::one_file("password = \"hunter2\"\npassword_file = \"/f\"\n", &[])]
#[case::two_layers("password_file = \"/f\"\n", &[("FERROFIN_DATABASE_PASSWORD", "hunter2")])]
fn a_password_and_a_password_file_stop_the_start(
    #[case] section: &str,
    #[case] vars: &[(&str, &str)],
) {
    let message = refusal(&format!("{COMPLETE}{section}"), vars, &[]);
    assert!(message.contains("database.password ("), "{message}");
    assert!(message.contains("database.password_file ("), "{message}");
    assert!(!message.contains("hunter2"), "{message}");
}

/// Valid PostgreSQL settings are accepted, and are what the server connects
/// with.
#[rstest]
#[case::file(COMPLETE, &[], &[])]
#[case::every_field(
    "backend = \"Postgres\"\nhost = \"db\"\nport = 6543\nuser = \"u\"\nname = \"n\"\n\
     password = \"hunter2\"\nssl_mode = \"Verify-Full\"\nssl_root_cert = \"/c\"\n",
    &[],
    &[]
)]
#[case::variables(
    "",
    &[
        ("FERROFIN_DATABASE_BACKEND", "postgres"),
        ("FERROFIN_DATABASE_HOST", "db"),
        ("FERROFIN_DATABASE_USER", "u"),
        ("FERROFIN_DATABASE_NAME", "n"),
        ("FERROFIN_DATABASE_PASSWORD_FILE", "/f"),
    ],
    &[]
)]
#[case::flags(
    "",
    &[],
    &[
        "--database-backend=postgres", "--database-host=db", "--database-user=u",
        "--database-name=n",
    ]
)]
fn valid_postgresql_settings_are_accepted(
    #[case] section: &str,
    #[case] vars: &[(&str, &str)],
    #[case] flags: &[&str],
) {
    let config = start(section, vars, flags).expect("valid");
    assert_eq!(config.database.backend, DatabaseBackend::Postgres);
}

/// `database.password_file`: one line end is dropped, nothing else, and what is
/// wrong with the file is said without its path or its contents.
#[test]
fn the_password_file_is_read_when_the_server_connects() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("secret-path");
    let settings = DatabaseSettings {
        backend: DatabaseBackend::Postgres,
        host: Some("db".to_owned()),
        user: Some("u".to_owned()),
        name: Some("n".to_owned()),
        password_file: Some(path.clone()),
        ..DatabaseSettings::default()
    };
    for (written, password) in [
        ("hunter2", "hunter2"),
        ("hunter2\n", "hunter2"),
        ("hunter2\r\n", "hunter2"),
        (" hunter2 \n\n", " hunter2 \n"),
    ] {
        std::fs::write(&path, written).expect("write");
        let read = settings.postgres().expect("readable");
        assert_eq!(read.password.expect("read").expose(), password);
    }
    std::fs::write(&path, "\n").expect("write");
    let empty = format!("{:#}", settings.postgres().err().expect("empty"));
    std::fs::remove_file(&path).expect("remove");
    let missing = format!("{:#}", settings.postgres().err().expect("missing"));
    for message in [empty, missing] {
        assert!(message.contains("database.password_file ("), "{message}");
        assert!(!message.contains("secret-path"), "{message}");
    }
}

/// Every `FERROFIN_DATABASE_*` variable set, the password with blanks around
/// it.
struct Vars;

impl Env for Vars {
    fn var(&self, key: &str) -> Option<String> {
        let value = match key.strip_prefix("FERROFIN_DATABASE_")? {
            "BACKEND" => "postgres",
            "HOST" => "env-host",
            "PORT" => "2",
            "USER" => "env-user",
            "NAME" => "env-name",
            "PASSWORD" => " env-password ",
            "PASSWORD_FILE" => "/env-password-file",
            "SSL_MODE" => "require",
            "SSL_ROOT_CERT" => "/env-cert",
            _ => return None,
        };
        Some(value.to_owned())
    }
}

/// An environment that sets nothing.
struct NoVars;

impl Env for NoVars {
    fn var(&self, _key: &str) -> Option<String> {
        None
    }
}

/// Each field from each layer: a flag beats its variable, which beats
/// `config.toml`; the password is taken exactly as written.
#[test]
fn a_flag_beats_a_variable_beats_the_file() {
    let text = |value: &str| Some(value.to_owned());
    let file = FileConfig {
        database_backend: text("sqlite"),
        database_host: text("file-host"),
        database_port: Some(1),
        database_user: text("file-user"),
        database_name: text("file-name"),
        database_password: Some(Secret::from(" file-password ")),
        database_password_file: text("/file-password-file"),
        database_ssl_mode: text("disable"),
        database_ssl_root_cert: text("/file-cert"),
        ..FileConfig::default()
    };
    let flags = DatabaseFlags {
        backend: text("sqlite"),
        host: text("flag-host"),
        port: Some(3),
        user: text("flag-user"),
        name: text("flag-name"),
        ssl_mode: text("verify-ca"),
        ssl_root_cert: text("/flag-cert"),
    };
    let expected = |layer: &str, backend, port, ssl_mode, password_from: &str| DatabaseSettings {
        backend,
        host: Some(format!("{layer}-host")),
        port: Some(port),
        user: Some(format!("{layer}-user")),
        name: Some(format!("{layer}-name")),
        password: Some(Secret::from(format!(" {password_from}-password "))),
        password_file: Some(format!("/{password_from}-password-file").into()),
        ssl_mode: Some(ssl_mode),
        ssl_root_cert: Some(format!("/{layer}-cert").into()),
    };
    let resolve =
        |flags, env: &dyn Env| DatabaseSettings::resolve(flags, env, &file).expect("resolves");
    assert_eq!(
        resolve(DatabaseFlags::default(), &NoVars),
        expected("file", DatabaseBackend::Sqlite, 1, "disable", "file")
    );
    assert_eq!(
        resolve(DatabaseFlags::default(), &Vars),
        expected("env", DatabaseBackend::Postgres, 2, "require", "env")
    );
    assert_eq!(
        resolve(flags, &Vars),
        expected("flag", DatabaseBackend::Sqlite, 3, "verify-ca", "env")
    );
}

/// D26: a command line is readable by every user of the host, so no flag takes
/// the password.
#[test]
fn no_flag_takes_the_password() {
    let flags: Vec<String> = Cli::command()
        .get_arguments()
        .filter_map(|arg| arg.get_long().map(str::to_owned))
        .collect();
    assert!(flags.iter().any(|flag| flag == "database-user"));
    assert!(!flags.iter().any(|flag| flag.contains("pass")), "{flags:?}");
}

/// A key of the section that is no setting, or in the wrong case, warns as any
/// other key does.
#[test]
fn an_unknown_database_key_is_a_warning_naming_it() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "database_host = \"db\"\n[database]\npool = 4\n[Database]\nbackend = \"postgres\"\n",
    )
    .expect("write");
    let cli = Cli {
        config_file: Some(path),
        ..Cli::default()
    };
    let config = Config::load_with_vars(cli, &|_| None).expect("starts");
    assert_eq!(config.database, DatabaseSettings::default());
    assert_eq!(
        config.load_warnings,
        [
            "unknown key `Database.backend` in config.toml is ignored; did you mean \
             `database.backend`?",
            "unknown key `database.pool` in config.toml is ignored",
            "unknown key `database_host` in config.toml is ignored; did you mean \
             `database.host`?",
        ]
    );
}
