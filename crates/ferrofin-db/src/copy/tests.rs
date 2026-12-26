//! What the copy checks without a server; the copy itself is tested against one
//! in [`postgres`].

use sqlx::Connection as _;
use sqlx::sqlite::SqliteConnection;

use super::value::Digest;
use crate::sql::{BindKind, BindValue};

mod postgres;

/// Values that are easily taken for one another do not hash alike.
#[test]
fn a_digest_tells_values_apart() {
    let text = |text: &'static str| BindValue::Text(text.into());
    let rows: [Vec<BindValue<'static>>; 11] = [
        vec![BindValue::I64(1), BindValue::I64(0)],
        vec![BindValue::I64(0), BindValue::I64(1)],
        vec![text("1"), BindValue::I64(0)],
        vec![BindValue::F64(1.0), BindValue::I64(0)],
        vec![BindValue::Bytes(b"1".to_vec().into()), BindValue::I64(0)],
        vec![BindValue::Null(BindKind::I64), BindValue::I64(0)],
        vec![text(""), BindValue::I64(0)],
        vec![text("a"), text("bc")],
        vec![text("ab"), text("c")],
        vec![BindValue::F64(0.0), BindValue::I64(0)],
        vec![BindValue::F64(-0.0), BindValue::I64(0)],
    ];
    let digests: Vec<Digest> = rows
        .iter()
        .map(|row| {
            let mut digest = Digest::default();
            digest.add(row);
            digest
        })
        .collect();
    for (at, digest) in digests.iter().enumerate() {
        assert_eq!(digests.iter().position(|other| other == digest), Some(at));
    }
    // One that SQLite stores alike does.
    let mut flag = Digest::default();
    flag.add(&[BindValue::Bool(true), BindValue::I32(0)]);
    assert_eq!(flag, digests[0]);
    // Two equal rows do not cancel out.
    let (mut once, mut thrice) = (Digest::default(), Digest::default());
    once.add(&rows[0]);
    for _ in 0..3 {
        thrice.add(&rows[0]);
    }
    thrice.rows = 1;
    assert_ne!(once, thrice);
}

/// The statement docs/CONFIG.md gives for a source the copy refuses for its NUL
/// characters: SQLite's `replace` alone does not find them.
#[tokio::test]
async fn the_documented_statement_replaces_nul_characters() {
    let docs = include_str!("../../../../docs/CONFIG.md");
    let (_, statement) = docs.split_once("```sql\n").expect("the statement");
    let (statement, _) = statement.split_once("```").expect("its end");
    let mut conn = SqliteConnection::connect("sqlite::memory:")
        .await
        .expect("open");
    sqlx::raw_sql(
        r#"CREATE TABLE "BaseItems" ("Overview" TEXT);
           INSERT INTO "BaseItems" VALUES ('a "b" \ é' || char(0) || 'c' || char(0)), ('d'), (NULL)"#,
    )
    .execute(&mut conn)
    .await
    .expect("rows");
    sqlx::raw_sql(statement)
        .execute(&mut conn)
        .await
        .expect(statement);
    let overviews: Vec<Option<String>> =
        sqlx::query_scalar(r#"SELECT "Overview" FROM "BaseItems" ORDER BY rowid"#)
            .fetch_all(&mut conn)
            .await
            .expect("read");
    let expected = [Some("a \"b\" \\ é\u{fffd}c\u{fffd}"), Some("d"), None];
    assert_eq!(overviews, expected.map(|text| text.map(str::to_owned)));
}

/// The copy holds password hashes and tokens: whatever the umask lets a program
/// create, nobody but the owner can read the file, nor what SQLite puts beside it.
#[cfg(unix)]
#[rstest::rstest]
#[case::the_usual_umask(0o022)]
#[case::no_umask(0o000)]
#[tokio::test]
async fn the_new_file_is_its_owners_alone(#[case] umask: libc::mode_t) {
    use std::os::unix::fs::PermissionsExt as _;

    use super::side::Shape;

    let dir = tempfile::tempdir().expect("tempdir");
    // SAFETY: it sets a number of this process and cannot fail.
    let before = unsafe { libc::umask(umask) };
    let created = super::create(&dir.path().join("new.db"), &Shape::new(), false).await;
    // SAFETY: as above.
    unsafe { libc::umask(before) };
    let mut conn = created.expect("create");
    sqlx::raw_sql("PRAGMA journal_mode = DELETE; BEGIN; CREATE TABLE t (a)")
        .execute(&mut conn)
        .await
        .expect("a transaction with a journal");
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir.path()).expect("list") {
        let entry = entry.expect("entry");
        let mode = entry.metadata().expect("metadata").permissions().mode();
        found.push(format!(
            "{} {:o}",
            entry.file_name().display(),
            mode & 0o777
        ));
    }
    found.sort();
    assert_eq!(found, ["new.db 600", "new.db-journal 600"]);
}
