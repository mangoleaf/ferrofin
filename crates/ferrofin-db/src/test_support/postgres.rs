//! PostgreSQL databases for tests, on the server that
//! `FERROFIN_TEST_DATABASE_URL` names. The server itself never reads that
//! variable.
//!
//! ```text
//! docker run -d --name ferrofin-pg --memory 1g -p 127.0.0.1:15432:5432 \
//!     -e POSTGRES_PASSWORD=test postgres:17-alpine -c max_connections=300 -c fsync=off
//! FERROFIN_TEST_DATABASE_URL=postgres://postgres:test@127.0.0.1:15432/postgres \
//!     scripts/postgres-suite.py -p ferrofin-db
//! ```
//!
//! Of the URL only the host, the port, the login (written plainly, not
//! percent-encoded) and the database count. The user has to be a superuser, as
//! the image's `postgres` is. Each open database handle can hold up to 15
//! connections (2 readers, 1 writer, 4 configuration, 8 coordination) and many
//! tests open more than one, so a run of many tests at once needs the higher
//! `max_connections`. Without `fsync`, creating a database is quick on a busy
//! disk too.
//!
//! With the variable set, [`test_db`](super::test_db) and
//! [`file_db`](super::file_db) open a PostgreSQL database too. The script
//! fails for each test that then fails, but for the tests of SQLite itself
//! (`ci/postgres-sqlite-only.txt`).
//!
//! A test that cannot run without a server lives in a test binary named
//! `postgres*` or in a module named `postgres`: by that name the script counts
//! them, and `scripts/coverage-gate.sh` runs this crate's. It asks for
//! [`TestServer::from_env`], returns early on `None`, and creates what it needs:
//!
//! ```ignore
//! let Some(server) = TestServer::from_env() else { return };
//! let db = server.migrated().await;
//! let pools = db.connect().await;
//! ```

use std::collections::BTreeMap;
use std::path::Path;
use std::str::FromStr as _;

use ferrofin_model::secret::Secret;
use sha2::{Digest as _, Sha256};
use sqlx::postgres::{PgConnectOptions, PgConnection, PgPool};
use sqlx::{AssertSqlSafe, ConnectOptions as _, Executor as _, Row as _};

use crate::Database;
use crate::postgres::{PostgresPools, PostgresSettings, schema};
use crate::sql::{Pool, Query};

/// The variable that names the PostgreSQL server for tests.
pub const TEST_DATABASE_URL: &str = "FERROFIN_TEST_DATABASE_URL";

/// What the name of every test's own database starts with.
const TEST_PREFIX: &str = "ferrofin_test_";

/// How many readers a test's database gets.
const TEST_READERS: u32 = 2;

/// How the template that [`TestServer::migrated`] copies is created: sorting by
/// a language, as most servers do, so that a missing `COLLATE "C"` fails a test.
const TEMPLATE_CLAUSE: &str = "TEMPLATE template0 LOCALE_PROVIDER icu ICU_LOCALE 'en-US'";

/// The PostgreSQL server the tests run on.
#[derive(Clone)]
pub struct TestServer {
    /// Its settings; `name` is the database the URL names, where the others are
    /// created from.
    pub settings: PostgresSettings,
}

/// A database of one test. A later test drops it.
pub struct TestDatabase {
    /// How to reach it.
    pub settings: PostgresSettings,
    /// Holds the claim that keeps other tests from dropping the database before
    /// its first connection is open.
    _claim: PgConnection,
}

impl TestServer {
    /// The server [`TEST_DATABASE_URL`] names, `None` (with a line on standard
    /// error) when it is unset or empty.
    ///
    /// # Panics
    /// When its value is no PostgreSQL URL.
    #[must_use]
    pub fn from_env() -> Option<Self> {
        let server = Self::configured();
        if server.is_none() {
            eprintln!("skipped: {TEST_DATABASE_URL} is not set");
        }
        server
    }

    /// [`from_env`](Self::from_env) without the line, for what runs on SQLite
    /// then.
    ///
    /// # Panics
    /// When its value is no PostgreSQL URL.
    #[must_use]
    pub fn configured() -> Option<Self> {
        let url = std::env::var(TEST_DATABASE_URL)
            .ok()
            .filter(|url| !url.is_empty())?;
        let options = PgConnectOptions::from_str(&url).expect("a PostgreSQL URL");
        // As the URL spells it: sqlx has no accessor for it, and one that needs
        // percent-encoding is not supported here.
        let password = url
            .split_once("://")
            .and_then(|(_, rest)| rest.rsplit_once('@'))
            .and_then(|(login, _)| login.split_once(':'))
            .map(|(_, password)| Secret::new(password));
        Some(Self {
            settings: PostgresSettings {
                host: options.get_host().to_owned(),
                port: Some(options.get_port()),
                user: options.get_username().to_owned(),
                name: options.get_database().unwrap_or("postgres").to_owned(),
                password,
                ssl_mode: None,
                ssl_root_cert: None,
            },
        })
    }

    /// A connection to the database the URL names.
    ///
    /// # Panics
    /// When the server cannot be reached.
    pub async fn admin(&self) -> PgConnection {
        let options = PgConnectOptions::new_without_pgpass()
            .host(&self.settings.host)
            .port(self.settings.port.expect("from_env sets it"))
            .username(&self.settings.user)
            .database(&self.settings.name);
        match &self.settings.password {
            Some(password) => options.password(password.expose()),
            None => options,
        }
        .connect()
        .await
        .expect("connect to the test server")
    }

    /// A new database with the head schema.
    ///
    /// # Panics
    /// When it cannot be created.
    pub async fn migrated(&self) -> TestDatabase {
        let template = self.template().await;
        self.create(&format!("TEMPLATE \"{template}\"")).await
    }

    /// A new database made by `CREATE DATABASE … <clause>`; an empty clause
    /// makes an empty one, which sorts by the server's own locale.
    ///
    /// # Panics
    /// When it cannot be created.
    pub async fn create(&self, clause: &str) -> TestDatabase {
        let mut admin = self.admin().await;
        drop_leftovers(&mut admin).await;
        let name = format!("{TEST_PREFIX}{}", uuid::Uuid::new_v4().simple());
        lock(&mut admin, &name).await;
        run(&mut admin, format!("CREATE DATABASE \"{name}\" {clause}")).await;
        TestDatabase {
            settings: self.named(name),
            _claim: admin,
        }
    }

    /// The database that takes the place of the SQLite file `path`. Its name
    /// comes from the path, so every process that opens `path` finds the same
    /// one. The empty file `<path>.postgres` says that it was made. Without that
    /// file, `at` makes a new database with the head schema and drops the one an
    /// earlier run left under the name.
    ///
    /// The process that makes it claims it for as long as it runs, so no other
    /// test drops it while a server under test is down. After that, a later test
    /// that makes a database drops it (`drop_leftovers`). So another process may
    /// open it only once it is made, and only while its maker runs.
    ///
    /// # Panics
    /// When it cannot be created, the folder of `path` is not there, or `path` is
    /// an SQLite file.
    pub async fn at(&self, path: &Path) -> PostgresSettings {
        assert!(
            !path.exists(),
            "this test opened SQLite while {TEST_DATABASE_URL} is set: {} is an SQLite file",
            path.display()
        );
        let name = name_of(path);
        let made = path.with_added_extension("postgres");
        if !made.exists() {
            let template = self.template().await;
            let mut admin = self.admin().await;
            drop_leftovers(&mut admin).await;
            // The answer is not read: when a test removed that file, another
            // connection of this process still holds the claim.
            sqlx::query("SELECT pg_try_advisory_lock(hashtext($1))")
                .bind(&name)
                .execute(&mut admin)
                .await
                .expect("claim a test database");
            // Left by an earlier run with the same path, or by the test that
            // removed the file.
            run(&mut admin, format!("DROP DATABASE IF EXISTS \"{name}\"")).await;
            run(
                &mut admin,
                format!("CREATE DATABASE \"{name}\" TEMPLATE \"{template}\""),
            )
            .await;
            std::fs::write(&made, "").expect("say that the database was made");
            // Leaked on purpose: the claim ends with its connection.
            std::mem::forget(admin);
        }
        self.named(name)
    }

    /// How to reach this server's database `name`.
    fn named(&self, name: String) -> PostgresSettings {
        PostgresSettings {
            name,
            ..self.settings.clone()
        }
    }

    /// The name of the migrated template, made by the first test that needs it.
    async fn template(&self) -> String {
        let name = format!("ferrofin_template_{}", schema_fingerprint());
        let mut admin = self.admin().await;
        if exists(&mut admin, &name).await {
            return name;
        }
        lock(&mut admin, &name).await;
        if exists(&mut admin, &name).await {
            return name;
        }
        // Renamed once it is whole: a test that dies half-way leaves no
        // template that looks finished.
        let unfinished = format!("{name}_unfinished");
        run(
            &mut admin,
            format!("DROP DATABASE IF EXISTS \"{unfinished}\""),
        )
        .await;
        run(
            &mut admin,
            format!("CREATE DATABASE \"{unfinished}\" {TEMPLATE_CLAUSE}"),
        )
        .await;
        let pools = connect(&PostgresSettings {
            name: unfinished.clone(),
            ..self.settings.clone()
        })
        .await;
        schema::migrate(&pools.write)
            .await
            .expect("migrate the template");
        pools.close().await;
        run(
            &mut admin,
            format!("ALTER DATABASE \"{unfinished}\" RENAME TO \"{name}\""),
        )
        .await;
        name
    }
}

impl TestDatabase {
    /// Opens the database as the server does.
    ///
    /// # Panics
    /// When it cannot be opened.
    pub async fn connect(&self) -> PostgresPools {
        connect(&self.settings).await
    }

    /// [`connect`](Self::connect), as the handle the managers take. Two of them
    /// are two servers on one database.
    ///
    /// # Panics
    /// When it cannot be opened.
    pub async fn open(&self) -> Database {
        Database::on_postgres(self.connect().await)
    }

    /// Runs statements written for PostgreSQL.
    ///
    /// # Panics
    /// When one fails.
    pub async fn execute(&self, sql: &str) {
        let done = sqlx::raw_sql(AssertSqlSafe(sql))
            .execute(&self.connect().await.write)
            .await;
        done.expect(sql);
    }

    /// How PostgreSQL runs a statement written for SQLite, whatever is bound to it.
    ///
    /// # Panics
    /// When it has no such statement.
    pub async fn plan(&self, sql: &str) -> String {
        let sql = crate::sql::render(sql).expect("PostgreSQL's text");
        let explain = format!("EXPLAIN (GENERIC_PLAN, COSTS OFF) {sql}");
        let steps = sqlx::raw_sql(AssertSqlSafe(explain))
            .fetch_all(&self.connect().await.read)
            .await
            .expect("a plan");
        let steps: Vec<String> = steps.iter().map(|step| step.get(0)).collect();
        steps.join("\n")
    }

    /// The server's release, as PostgreSQL numbers it: 170004 is 17.4.
    ///
    /// # Panics
    /// When it cannot be read.
    pub async fn server_version_num(&self) -> i32 {
        sqlx::query_scalar("SELECT current_setting('server_version_num')::int4")
            .fetch_one(&self.connect().await.read)
            .await
            .expect("the server's version")
    }

    /// Every table with a hash of its rows, to see what a server wrote. Two
    /// databases with the same rows have the same hashes.
    ///
    /// # Panics
    /// When the tables cannot be read.
    pub async fn table_hashes(&self) -> BTreeMap<String, String> {
        let hashes: Vec<(String, String)> = sqlx::query_as(
            "SELECT table_name::text,
                    md5(query_to_xml(format('SELECT t.* FROM %I t ORDER BY t::text COLLATE \"C\"',
                                            table_name), true, false, '')::text)
             FROM information_schema.tables WHERE table_schema = 'public'",
        )
        .fetch_all(&self.connect().await.read)
        .await
        .expect("hash the tables");
        hashes.into_iter().collect()
    }
}

/// How PostgreSQL runs `statement`, a line for each step: the text it gets there, with
/// its binds.
///
/// # Panics
/// When `pool` is SQLite's, or PostgreSQL does not plan the statement.
pub async fn plan(pool: &Pool, statement: Query<'_>) -> Vec<String> {
    let statement = statement.into_postgres().expect("PostgreSQL's text");
    let explain = AssertSqlSafe(format!("EXPLAIN (COSTS OFF) {}", statement.sql.as_str()));
    let plan = sqlx::query_scalar_with(explain, statement.arguments);
    plan.fetch_all(of_postgres(pool)).await.expect("a plan")
}

/// The plan PostgreSQL makes of `statement` once for all binds, a line for each step.
///
/// # Panics
/// As [`plan`].
pub async fn generic_plan(pool: &Pool, statement: Query<'_>) -> Vec<String> {
    let statement = statement.into_postgres().expect("PostgreSQL's text");
    let explain = statement.sql.as_str();
    let explain = format!("EXPLAIN (GENERIC_PLAN, COSTS OFF) {explain}");
    // As a simple query, which has no binds to miss.
    let plan = sqlx::raw_sql(AssertSqlSafe(explain)).fetch_all(of_postgres(pool));
    let plan = plan.await.expect("a plan");
    plan.iter().map(|line| line.get(0)).collect()
}

/// How many of eight runs of a statement on one connection used the plan PostgreSQL keeps
/// for any binds: as Ferrofin sends the statement, and with the connection made to keep it.
/// It plans the first five for their binds. A statement the connection does not keep leaves
/// nothing to count, so the second number shows that PostgreSQL would use such a plan.
///
/// # Panics
/// When `pool` is SQLite's, or the statement fails.
pub async fn runs_with_kept_plan<'q>(pool: &Pool, statement: impl Fn() -> Query<'q>) -> (i64, i64) {
    let sql = "SELECT COALESCE(sum(generic_plans), 0)::bigint FROM pg_prepared_statements WHERE statement = $1";
    let run = || statement().into_postgres().expect("PostgreSQL's text");
    let text = run().sql;
    let count = || sqlx::query_scalar(sql).bind(text.as_str());
    let mut conn = of_postgres(pool).acquire().await.expect("a connection");
    for _ in 0..8 {
        conn.fetch_all(run()).await.expect("the rows");
    }
    let as_sent = count().fetch_one(&mut *conn).await.expect("a number");
    for _ in 0..8 {
        let kept = sqlx::query_with(AssertSqlSafe(text.as_str()), run().arguments);
        conn.fetch_all(kept).await.expect("the rows");
    }
    let kept = count().fetch_one(&mut *conn).await.expect("a number");
    (as_sent, kept)
}

fn of_postgres(pool: &Pool) -> &PgPool {
    match pool {
        Pool::Postgres(pool) | Pool::PostgresWriter(pool) => pool,
        Pool::Sqlite(_) => panic!("a pool of SQLite's"),
    }
}

/// What the template is made of, for its name: a changed schema, or an edit of a
/// migration not released yet, makes a new one.
fn schema_fingerprint() -> String {
    let hash = schema::MIGRATOR
        .iter()
        .fold(
            Sha256::new_with_prefix(TEMPLATE_CLAUSE),
            |hash, migration| hash.chain_update(&migration.checksum),
        )
        .finalize();
    let head = hash[..8].try_into().expect("a SHA-256 has 32 bytes");
    format!("{:016x}", u64::from_be_bytes(head))
}

/// The name of the database that takes the place of the SQLite file `path`,
/// which need not be there.
fn name_of(path: &Path) -> String {
    let folder = path.parent().expect("the path of a file");
    let folder = folder.canonicalize().expect("the folder of the database");
    let file = folder.join(path.file_name().expect("the path of a file"));
    let hash = Sha256::digest(file.as_os_str().as_encoded_bytes());
    let id = uuid::Uuid::from_slice(&hash[..16]).expect("16 bytes");
    format!("{TEST_PREFIX}{}", id.simple())
}

pub(super) async fn connect(settings: &PostgresSettings) -> PostgresPools {
    PostgresPools::connect(
        settings,
        TEST_READERS,
        crate::DEFAULT_STATEMENT_CACHE_CAPACITY,
    )
    .await
    .expect("connect to the test database")
}

/// Drops up to two databases of tests that are over (more than the one a test
/// adds, so they run out): nobody is connected to them and nobody holds their
/// claim. One that got a connection meanwhile stays, since
/// PostgreSQL refuses to drop it.
async fn drop_leftovers(admin: &mut PgConnection) {
    let leftovers: Vec<String> = sqlx::query_scalar(
        "SELECT datname::text FROM pg_database AS d
         WHERE starts_with(datname, $1)
           AND CASE WHEN pg_try_advisory_lock(hashtext(datname))
               THEN NOT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datid = d.oid) END
         LIMIT 2",
    )
    .bind(TEST_PREFIX)
    .fetch_all(&mut *admin)
    .await
    .expect("list the leftover test databases");
    for name in leftovers {
        let drop = format!("DROP DATABASE IF EXISTS \"{name}\"");
        if let Err(error) = sqlx::query(AssertSqlSafe(drop)).execute(&mut *admin).await {
            eprintln!("left {name} in place: {error}");
        }
    }
}

/// Takes the claim on the database `name`, held until `admin` closes.
async fn lock(admin: &mut PgConnection, name: &str) {
    sqlx::query("SELECT pg_advisory_lock(hashtext($1))")
        .bind(name)
        .execute(admin)
        .await
        .expect("claim a test database");
}

async fn exists(admin: &mut PgConnection, name: &str) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)")
        .bind(name)
        .fetch_one(admin)
        .await
        .expect("look for a database")
}

async fn run(admin: &mut PgConnection, statement: String) {
    let failed = statement.clone();
    if let Err(error) = sqlx::query(AssertSqlSafe(statement)).execute(admin).await {
        panic!("{failed}: {error}");
    }
}
