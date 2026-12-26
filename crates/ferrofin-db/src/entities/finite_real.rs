//! The `BaseItems` rating and gain columns as Jellyfin 12.3 reads them.
//!
//! `BaseItem.CommunityRating`, `CriticRating`, `LUFS` and `NormalizationGain`
//! go through `FiniteOrNull` on every assignment, and `BaseItemMapper` assigns
//! them when it reads a row back. So a non-finite value a database already
//! holds (Jellyfin 12.2 could write an infinity; SQLite stores a NaN as NULL)
//! is read as no value. [`FiniteReal`] is that read, for the `FromRow`
//! structs' `#[sqlx(try_from = "FiniteReal")]` fields.

use ferrofin_util::finite::finite_or_none;
use sqlx::error::BoxDynError;
use sqlx::{Database, Decode, Type};

/// A nullable `REAL` column (PostgreSQL's `DOUBLE PRECISION`) decoded through
/// [`finite_or_none`]: NULL, NaN and the infinities read as `None`. Converts
/// into the field's `Option<f64>`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FiniteReal(Option<f64>);

impl<DB: Database> Type<DB> for FiniteReal
where
    f64: Type<DB>,
{
    fn type_info() -> DB::TypeInfo {
        <f64 as Type<DB>>::type_info()
    }

    fn compatible(ty: &DB::TypeInfo) -> bool {
        <f64 as Type<DB>>::compatible(ty)
    }
}

impl<'r, DB: Database> Decode<'r, DB> for FiniteReal
where
    f64: Decode<'r, DB>,
{
    fn decode(value: DB::ValueRef<'r>) -> Result<Self, BoxDynError> {
        <Option<f64> as Decode<'r, DB>>::decode(value).map(|v| Self(finite_or_none(v)))
    }
}

impl From<FiniteReal> for Option<f64> {
    fn from(value: FiniteReal) -> Self {
        value.0
    }
}
