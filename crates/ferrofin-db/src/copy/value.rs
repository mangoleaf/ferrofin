//! The values a copy carries: what each column takes, what it refuses, and
//! the digest that says two tables hold the same rows.

use sha2::{Digest as _, Sha256};

use super::tables::Column;
use crate::sql::{BindKind, BindValue};

/// One row, a value for each of its table's columns. A guide airing on its way to
/// PostgreSQL has its two clean values after them.
pub(crate) type Row = Vec<BindValue<'static>>;

/// `value` as `column` stores it, or why neither database can hold it there.
///
/// SQLite stores a boolean as a number and any value in any column, so what
/// comes from it is checked against the column's type; PostgreSQL text holds no
/// NUL character. SQLite has no NaN and reads -0.0 back as 0.0.
pub(super) fn fit(
    value: BindValue<'static>,
    column: &Column,
) -> Result<BindValue<'static>, &'static str> {
    use BindValue::{Bool, Bytes, F64, I32, I64, Null, Text};

    Ok(match (column.kind, value) {
        (kind, Null(_)) => Null(kind),
        (BindKind::Bool, I64(flag @ 0..=1)) => Bool(flag == 1),
        (BindKind::Bool, I64(_)) => {
            return Err("a number other than 0 and 1, where a boolean belongs");
        }
        (BindKind::I32, I64(number)) => {
            I32(i32::try_from(number)
                .map_err(|_| "a number outside the range of a 32-bit integer")?)
        }
        (BindKind::F64, F64(number)) if number.is_nan() => {
            return Err("NaN, which SQLite cannot store");
        }
        // -0.0 matches too.
        (BindKind::F64, F64(0.0)) => F64(0.0),
        (BindKind::Text, Text(text)) if text.contains('\0') => {
            return Err("text with a NUL character, which PostgreSQL cannot store");
        }
        (BindKind::Bool, value @ Bool(_))
        | (BindKind::I32, value @ I32(_))
        | (BindKind::I64, value @ I64(_))
        | (BindKind::F64, value @ F64(_))
        | (BindKind::Text, value @ Text(_))
        | (BindKind::Bytes, value @ Bytes(_)) => value,
        (BindKind::Bool | BindKind::I32 | BindKind::I64, _) => {
            return Err("a value that is no whole number, where one belongs");
        }
        (BindKind::F64, _) => {
            return Err("a value that is no floating-point number, where one belongs");
        }
        (BindKind::Text, _) => return Err("a value that is no UTF-8 text, where text belongs"),
        (BindKind::Bytes, _) => return Err("a value that is no byte string, where one belongs"),
    })
}

/// Whether `value` is -0.0, which becomes 0.0 in SQLite.
pub(super) fn negative_zero(value: &BindValue<'_>) -> bool {
    matches!(value, BindValue::F64(number) if *number == 0.0 && number.is_sign_negative())
}

/// How many bytes `value` takes in a row or an index entry, near enough to
/// bound a batch and to find an entry that is too long.
pub(super) fn size(value: &BindValue<'_>) -> usize {
    match value {
        BindValue::Null(_) => 0,
        // With the length PostgreSQL stores before it.
        BindValue::Text(text) => text.len() + 4,
        BindValue::Bytes(bytes) => bytes.len() + 4,
        _ => 8,
    }
}

/// What a table holds: how many rows, and the sum of their SHA-256 hashes.
///
/// The sum does not depend on the order the rows are read in, which differs
/// between the databases. The order that matters, that of the tables with a
/// `FerrofinSeq`, is in the rows: it is one of their columns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Digest {
    /// How many rows were added.
    pub(crate) rows: u64,
    sum: [u64; 4],
}

impl Digest {
    /// Adds `row`: every value with its type and, where it has no fixed length,
    /// its length, so that no two rows hash alike. A float is hashed by its
    /// bits, a boolean as the number SQLite stores for it.
    pub(super) fn add(&mut self, row: &[BindValue<'_>]) {
        let mut hash = Sha256::new();
        for value in row {
            let (tag, number, bytes): (u8, u64, &[u8]) = match value {
                BindValue::Null(_) => (0, 0, &[]),
                BindValue::Bool(flag) => (1, u64::from(*flag), &[]),
                BindValue::I32(number) => (1, i64::from(*number).cast_unsigned(), &[]),
                BindValue::I64(number) => (1, number.cast_unsigned(), &[]),
                BindValue::F64(number) => (2, number.to_bits(), &[]),
                BindValue::Text(text) => (3, text.len() as u64, text.as_bytes()),
                BindValue::Bytes(bytes) => (4, bytes.len() as u64, bytes),
            };
            hash.update([tag]);
            hash.update(number.to_le_bytes());
            hash.update(bytes);
        }
        let hash = hash.finalize();
        for (sum, word) in self.sum.iter_mut().zip(hash.as_chunks::<8>().0) {
            *sum = sum.wrapping_add(u64::from_le_bytes(*word));
        }
        self.rows += 1;
    }
}
