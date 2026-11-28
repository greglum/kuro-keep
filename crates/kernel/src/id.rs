//! The one id form shared by apps, connections and resources: `^[a-z][a-z0-9-]{1,39}$`.
//! The migrations' `CHECK` constraints hold the same rule in SQL. The display names those
//! records carry share one rule too ([`check_display_name`]).

use crate::{ApiError, ApiResult, Code};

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

/// Longest display name, in characters. The columns are plain `text`; the console's
/// connection form holds the same limit.
pub const MAX_DISPLAY_NAME_CHARS: usize = 200;

/// The refusal text for a display name that breaks the rule.
pub const DISPLAY_NAME_RULE: &str = "display_name must be 1-200 characters, with no control characters";

/// Not blank, at most `MAX_DISPLAY_NAME_CHARS` characters, no control characters. Apps,
/// connections and resources all check names with this.
pub fn is_valid_display_name(name: &str) -> bool {
    !name.trim().is_empty()
        && name.chars().count() <= MAX_DISPLAY_NAME_CHARS
        && !name.chars().any(char::is_control)
}

/// Validate `app_id` and confirm a matching row exists in `apps`.
pub async fn require_existing_app<'e, E: sqlx::PgExecutor<'e>>(db: E, app_id: &str) -> ApiResult<()> {
    if !is_valid_id(app_id) {
        return Err(invalid_id().field("/app_id"));
    }
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM apps WHERE id = $1)")
        .bind(app_id)
        .fetch_one(db)
        .await?;
    if !exists {
        return Err(ApiError::new(Code::NotFound)
            .field("/app_id")
            .fix("Choose an existing app_id."));
    }
    Ok(())
}

/// `Ok` for a valid display name, else a refusal pointing at the body's `/display_name`.
pub fn check_display_name(name: &str) -> Result<(), ApiError> {
    if is_valid_display_name(name) {
        Ok(())
    } else {
        Err(ApiError::validation(DISPLAY_NAME_RULE).field("/display_name"))
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_DISPLAY_NAME_CHARS, is_valid_display_name, is_valid_id};

    #[test]
    fn display_names_count_characters_and_refuse_control_characters() {
        let longest = "é".repeat(MAX_DISPLAY_NAME_CHARS);
        assert!(is_valid_display_name(&longest), "200 two-byte characters fit");
        assert!(is_valid_display_name("Facts store"));
        for bad in ["", "   ", "a\nb", "tab\there", &format!("{longest}x")] {
            assert!(!is_valid_display_name(bad), "{bad:?}");
        }
    }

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
