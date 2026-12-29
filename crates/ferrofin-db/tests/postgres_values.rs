//! The column types with a decoder of their own, read from PostgreSQL.

use chrono::{DateTime, Utc};
use ferrofin_db::entities::date_time_text::DateTimeText;
use ferrofin_db::entities::finite_real::FiniteReal;
use ferrofin_db::entities::unset::{NonEmptyText, NonNilGuid};
use ferrofin_db::test_support::postgres::TestServer;

#[derive(sqlx::FromRow)]
struct Row {
    #[sqlx(try_from = "DateTimeText")]
    date: Option<DateTime<Utc>>,
    #[sqlx(try_from = "FiniteReal")]
    real: Option<f64>,
    #[sqlx(try_from = "NonNilGuid")]
    guid: Option<String>,
    #[sqlx(try_from = "NonEmptyText")]
    text: Option<String>,
}

#[tokio::test]
async fn columns_read_as_they_do_on_sqlite() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let mut db = server.admin().await;
    for unset in [
        "SELECT NULL::text AS date, NULL::float8 AS real, NULL::text AS guid, NULL::text AS text",
        "SELECT NULL::text AS date, 'Infinity'::float8 AS real, \
         '00000000-0000-0000-0000-000000000000' AS guid, '' AS text",
        "SELECT NULL::text AS date, 'NaN'::float8 AS real, '' AS guid, '' AS text",
    ] {
        let row: Row = sqlx::query_as(unset)
            .fetch_one(&mut db)
            .await
            .expect("a row");
        assert_eq!(
            (row.date, row.real, row.guid, row.text),
            (None, None, None, None),
            "{unset}"
        );
    }
    // The stored layout, and one that only the fallback reads.
    for date in [
        "2026-12-20 19:44:26.9334372",
        "2026-12-20T19:44:26.9334372Z",
    ] {
        let row: Row =
            sqlx::query_as("SELECT $1 AS date, 7.5::float8 AS real, 'AB' AS guid, 'x|y' AS text")
                .bind(date)
                .fetch_one(&mut db)
                .await
                .expect("a row");
        assert_eq!(
            row.date.map(|d| d.to_rfc3339()).as_deref(),
            Some("2026-12-20T19:44:26.933437200+00:00")
        );
        assert_eq!(row.real, Some(7.5));
        assert_eq!(row.guid.as_deref(), Some("AB"));
        assert_eq!(row.text.as_deref(), Some("x|y"));
    }
    let error = sqlx::query_scalar::<_, DateTimeText>("SELECT 'yesterday'")
        .fetch_one(&mut db)
        .await
        .expect_err("no date");
    assert!(error.to_string().contains("invalid datetime: yesterday"));
}
