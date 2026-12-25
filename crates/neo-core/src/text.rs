//! Validation helpers for text persisted in database `TEXT` columns.
//!
//! PostgreSQL `TEXT` forbids the NUL character (`U+0000`, SQLSTATE `22021`),
//! whereas SQLite accepts it. Rejecting NUL uniformly at the API boundary
//! keeps both backends consistent and prevents `db copy` failures.

/// Returns `true` when `value` contains a NUL character (`U+0000`).
#[must_use]
pub fn contains_nul(value: &str) -> bool {
    value.contains('\0')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_nul_bytes() {
        assert!(!contains_nul(""));
        assert!(!contains_nul("hello 世界"));
        assert!(contains_nul("\0"));
        assert!(contains_nul("hello\0world"));
    }
}
