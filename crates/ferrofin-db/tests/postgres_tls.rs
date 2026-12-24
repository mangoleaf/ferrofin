//! TLS to a PostgreSQL server: which `database.ssl_mode` accepts which
//! certificate. Runs on the server `FERROFIN_TEST_DATABASE_URL` names, which it
//! gives certificates of its own through SQL and takes them from again.

use std::path::{Path, PathBuf};

use ferrofin_db::postgres::{PostgresPools, PostgresSettings};
use ferrofin_db::test_support::postgres::TestServer;
use ferrofin_model::secret::Secret;
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair};
use sqlx::{AssertSqlSafe, PgConnection};

/// Set for the child process that trusts the certificate file it names as the
/// operating system's.
const SYSTEM_STORE: &str = "SSL_CERT_FILE";

/// A certificate authority.
struct Ca {
    issuer: Issuer<'static, KeyPair>,
    /// Its certificate, as a file.
    file: PathBuf,
}

impl Ca {
    fn new(dir: &Path, name: &str) -> Self {
        let key = KeyPair::generate().expect("ca key");
        let mut params = CertificateParams::new(Vec::<String>::new()).expect("ca params");
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.distinguished_name.push(DnType::CommonName, name);
        let file = dir.join(format!("{name}.pem"));
        let certificate = params.self_signed(&key).expect("ca certificate");
        std::fs::write(&file, certificate.pem()).expect("write the ca");
        Self {
            issuer: Issuer::new(params, key),
            file,
        }
    }

    /// Has the server present a certificate for `host`, signed by this one.
    async fn serve(&self, server: &TestServer, host: &str) {
        let key = KeyPair::generate().expect("key");
        let certificate = CertificateParams::new(vec![host.to_owned()])
            .expect("params")
            .signed_by(&key, &self.issuer)
            .expect("certificate");
        let name = format!("ferrofin-test-{}", uuid::Uuid::new_v4().simple());
        let mut admin = server.admin().await;
        for (pem, suffix) in [(certificate.pem(), "crt"), (key.serialize_pem(), "key")] {
            // Relative to the data directory. PostgreSQL refuses a key others may read.
            run(
                &mut admin,
                format!(
                    "COPY (SELECT unnest(string_to_array('{}', E'\\n'))) \
                     TO PROGRAM 'umask 077 && cat > {name}.{suffix}'",
                    pem.trim()
                ),
            )
            .await;
            let setting = if suffix == "crt" { "cert" } else { "key" };
            run(
                &mut admin,
                format!("ALTER SYSTEM SET ssl_{setting}_file = '{name}.{suffix}'"),
            )
            .await;
        }
        run(&mut admin, "ALTER SYSTEM SET ssl = on".to_owned()).await;
        reload(server, "ssl_key_file", &format!("{name}.key")).await;
    }
}

/// Turns the server's TLS off and forgets the certificate.
async fn stop_serving(server: &TestServer) {
    let mut admin = server.admin().await;
    for setting in ["ssl", "ssl_cert_file", "ssl_key_file"] {
        run(&mut admin, format!("ALTER SYSTEM RESET {setting}")).await;
    }
    reload(server, "ssl", "off").await;
}

/// Reloads the server's configuration and waits until a new connection has
/// `setting` at `value`.
async fn reload(server: &TestServer, setting: &str, value: &str) {
    run(
        &mut server.admin().await,
        "SELECT pg_reload_conf()".to_owned(),
    )
    .await;
    for _ in 0..100 {
        let now: String = sqlx::query_scalar("SELECT current_setting($1)")
            .bind(setting)
            .fetch_one(&mut server.admin().await)
            .await
            .expect(setting);
        if now == value {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("the server did not take {setting} = {value}");
}

async fn run(admin: &mut PgConnection, statement: String) {
    sqlx::query(AssertSqlSafe(statement))
        .execute(admin)
        .await
        .expect("change the server's TLS");
}

/// Whether a connection in `mode`, trusting `ca` besides the system's store,
/// uses TLS, or why there is none.
async fn connect(server: &TestServer, mode: &'static str, ca: Option<&Ca>) -> Result<bool, String> {
    let settings = PostgresSettings {
        ssl_mode: Some(mode),
        ssl_root_cert: ca.map(|ca| ca.file.clone()),
        ..server.settings.clone()
    };
    let pools = PostgresPools::connect(&settings, 1, 10)
        .await
        .map_err(|error| error.to_string())
        .inspect_err(|message| {
            let password = server.settings.password.as_ref().map(Secret::expose);
            assert!(password.is_none_or(|it| it.is_empty() || !message.contains(it)));
        })?;
    let mut used = Vec::new();
    for pool in [&pools.read, &pools.write] {
        used.push(
            sqlx::query_scalar("SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()")
                .fetch_one(pool)
                .await
                .expect("whether TLS is in use"),
        );
    }
    pools.close().await;
    assert_eq!(used[0], used[1], "the pools differ");
    Ok(used[0])
}

/// Asserts that the connection failed over its certificate, and that the error
/// names the TLS settings.
fn assert_refused(connected: Result<bool, String>, why: &str) {
    let message = connected.expect_err(why);
    assert!(message.contains(why), "{message}");
    assert!(message.contains("FERROFIN_DATABASE_SSL_MODE"), "{message}");
    assert!(
        message.contains("FERROFIN_DATABASE_SSL_ROOT_CERT"),
        "{message}"
    );
}

/// One test, since each step changes the certificate of the one server.
#[tokio::test]
async fn each_ssl_mode_accepts_what_it_says() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let server = &server;
    let host = server.settings.host.as_str();
    let dir = tempfile::tempdir().expect("temp dir");
    let ours = Ca::new(dir.path(), "ours");
    let other = Ca::new(dir.path(), "other");

    stop_serving(server).await;
    assert_eq!(connect(server, "disable", None).await, Ok(false));
    assert_eq!(connect(server, "prefer", None).await, Ok(false));
    assert_refused(
        connect(server, "require", None).await,
        "server does not support TLS",
    );

    ours.serve(server, host).await;
    assert_eq!(connect(server, "disable", None).await, Ok(false));
    assert_eq!(connect(server, "prefer", None).await, Ok(true));
    assert_eq!(connect(server, "require", None).await, Ok(true));
    assert_eq!(connect(server, "verify-ca", Some(&ours)).await, Ok(true));
    assert_eq!(connect(server, "verify-full", Some(&ours)).await, Ok(true));
    // Signed by an authority nobody told us to trust. `require` checks that
    // once it is given one, as libpq does.
    for mode in ["require", "verify-ca", "verify-full"] {
        assert_refused(connect(server, mode, Some(&other)).await, "UnknownIssuer");
    }
    assert_refused(connect(server, "verify-full", None).await, "UnknownIssuer");

    // `ssl_root_cert` adds to the operating system's store, it does not replace
    // it: a server the store vouches for passes though `other` signed nothing.
    let store = std::process::Command::new(std::env::current_exe().expect("this test binary"))
        .args(["--exact", "the_system_store_is_trusted_too", "--ignored"])
        .env(SYSTEM_STORE, &ours.file)
        .env("FERROFIN_TEST_OTHER_CA", &other.file)
        .output()
        .expect("run the child test");
    let output = String::from_utf8_lossy(&store.stdout);
    assert!(
        store.status.success() && output.contains("1 passed"),
        "{output}"
    );

    ours.serve(server, "elsewhere.example").await;
    assert_eq!(connect(server, "verify-ca", Some(&ours)).await, Ok(true));
    assert_refused(
        connect(server, "verify-full", Some(&ours)).await,
        "not valid for name",
    );
    stop_serving(server).await;
}

/// The child of [`each_ssl_mode_accepts_what_it_says`], whose operating system
/// store is the authority that signed the server's certificate.
#[tokio::test]
#[ignore = "run by each_ssl_mode_accepts_what_it_says"]
async fn the_system_store_is_trusted_too() {
    let (Some(server), Ok(other)) = (
        TestServer::from_env(),
        std::env::var("FERROFIN_TEST_OTHER_CA"),
    ) else {
        return;
    };
    let settings = PostgresSettings {
        ssl_mode: Some("verify-full"),
        ssl_root_cert: Some(other.into()),
        ..server.settings
    };
    PostgresPools::connect(&settings, 1, 10)
        .await
        .expect("the system's store vouches for the server");
}
