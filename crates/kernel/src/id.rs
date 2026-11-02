//! The one id form shared by apps, connections and resources: `^[a-z][a-z0-9-]{1,39}$`.
//! The migrations' `CHECK` constraints hold the same rule in SQL.

use crate::{ApiError, Code};

/// The refusal text for an id that breaks the rule.
pub const ID_RULE: &str = "id must match ^[a-z][a-z0-9-]{1,39}$";

/// A lowercase letter, then 1 to 39 lowercase letters, digits or `-`.
pub fn is_valid_id(s: &str) -> bool {
    let b = s.as_bytes();
    (2..=40).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// An id that breaks the rule, pointing at the body's `/id`.
pub fn invalid_id() -> ApiError {
    ApiError::validation(ID_RULE).field("/id")
}

/// A create whose id is already taken. `what` names the record with its article ("A
/// connection"). Call only with an id that passed `is_valid_id`, so the echo is safe.
pub fn id_taken(what: &str, id: &str) -> ApiError {
    ApiError::with_message(Code::Conflict, format!("{what} with ID {id} already exists."))
        .field("/id")
        .fix("Choose another ID.")
}

#[cfg(test)]
mod tests {
    use super::is_valid_id;

    #[test]
    fn the_id_rule_matches_the_sql_check() {
        for ok in ["ab", "a-1", "facts", &format!("a{}", "b".repeat(39))] {
            assert!(is_valid_id(ok), "{ok}");
        }
        for bad in [
            "",
            "a",
            "1a",
            "-a",
            "Ab",
            "a_b",
            "a.b",
            "é1",
            &format!("a{}", "b".repeat(40)),
        ] {
            assert!(!is_valid_id(bad), "{bad}");
        }
    }
}
