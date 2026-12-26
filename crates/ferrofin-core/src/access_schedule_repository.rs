//! The `AccessSchedules` table — a user's allowed viewing windows.
//!
//! Port of the `User.AccessSchedules` navigation `UserManager.UpdatePolicyAsync`
//! clears and refills, and `GetUserDto` reads back.

use ferrofin_db::sql;
use ferrofin_model::users::{AccessSchedule, DynamicDayOfWeek};
use ferrofin_traits::error::ServiceError;
use uuid::Uuid;

use crate::db_error::db_err;

/// Reads a user's access schedules, in the order they were added.
///
/// `user_id` is the stored `Guid` text used for the lookup; `uid` is that same
/// id already parsed by the caller, so the emitted `AccessSchedule.UserId`
/// cannot silently become the nil GUID.
///
/// # Errors
///
/// Returns a backend error when the query fails.
pub async fn list(
    pool: &sql::Pool,
    user_id: &str,
    uid: Uuid,
) -> Result<Vec<AccessSchedule>, ServiceError> {
    let rows: Vec<(i64, i32, f64, f64)> = sql::query_as(
        r#"SELECT "Id", "DayOfWeek", "StartHour", "EndHour"
           FROM "AccessSchedules" WHERE "UserId" = ?1 ORDER BY "Id""#,
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map_err(db_err)?;
    Ok(rows
        .into_iter()
        .map(|(id, day, start, end)| AccessSchedule {
            id: i32::try_from(id).unwrap_or(i32::MAX),
            user_id: uid,
            day_of_week: day_from_i32(day),
            start_hour: start,
            end_hour: end,
        })
        .collect())
}

/// `user.AccessSchedules.Clear()` + re-add: replaces a user's schedule rows in
/// one transaction, on [`Database::writer`](ferrofin_db::Database::writer).
///
/// # Errors
///
/// Returns a backend error when a statement fails.
pub async fn replace(
    pool: &sql::Pool,
    user_id: &str,
    schedules: &[AccessSchedule],
) -> Result<(), ServiceError> {
    let mut tx = pool.begin_write().await.map_err(db_err)?;
    replace_tx(&mut tx, user_id, schedules).await?;
    tx.commit().await.map_err(db_err)
}

/// [`replace`] inside a caller-owned transaction (the policy update writes the
/// user's columns, permissions, schedules and preferences as one unit).
///
/// # Errors
///
/// Returns a backend error when a statement fails.
pub async fn replace_tx(
    tx: &mut sql::Tx<'_>,
    user_id: &str,
    schedules: &[AccessSchedule],
) -> Result<(), ServiceError> {
    sql::query(r#"DELETE FROM "AccessSchedules" WHERE "UserId" = ?1"#)
        .bind(user_id)
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;
    for schedule in schedules {
        sql::query(
            r#"INSERT INTO "AccessSchedules" ("DayOfWeek", "StartHour", "EndHour", "UserId")
               VALUES (?1, ?2, ?3, ?4)"#,
        )
        .bind(day_to_i32(schedule.day_of_week))
        .bind(schedule.start_hour)
        .bind(schedule.end_hour)
        .bind(user_id)
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;
    }
    Ok(())
}

/// Maps a stored `DayOfWeek` discriminant to its [`DynamicDayOfWeek`].
#[must_use]
pub fn day_from_i32(value: i32) -> DynamicDayOfWeek {
    DynamicDayOfWeek::from_json_value(value)
}

/// The stored `DayOfWeek` discriminant of a [`DynamicDayOfWeek`] (the inverse
/// of [`day_from_i32`]).
#[must_use]
pub fn day_to_i32(day: DynamicDayOfWeek) -> i32 {
    day.json_value()
}

#[cfg(test)]
mod tests {
    use super::{day_from_i32, day_to_i32};
    use ferrofin_model::users::DynamicDayOfWeek;

    #[test]
    fn day_discriminants_round_trip() {
        for (i, day) in [
            DynamicDayOfWeek::Sunday,
            DynamicDayOfWeek::Monday,
            DynamicDayOfWeek::Tuesday,
            DynamicDayOfWeek::Wednesday,
            DynamicDayOfWeek::Thursday,
            DynamicDayOfWeek::Friday,
            DynamicDayOfWeek::Saturday,
            DynamicDayOfWeek::Everyday,
            DynamicDayOfWeek::Weekday,
            DynamicDayOfWeek::Weekend,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(day_to_i32(day), i32::try_from(i).unwrap());
            assert_eq!(day_from_i32(day_to_i32(day)), day);
        }
    }
}
