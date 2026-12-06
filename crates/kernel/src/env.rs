//! Environment variable resolution with `KUROKEEP_*` primary names and
//! `MW_*` / `MIDDLEWARE_*` compatibility aliases.

use std::{env::VarError, ffi::OsString, path::PathBuf};

/// Resolve the first non-empty (after trimming whitespace) variable across `names`. Unset or
/// whitespace-only values are treated as absent so Compose `${VAR:-}` expansions fall back cleanly.
pub fn env_var_chain(names: &[&str]) -> Option<String> {
    env_var_chain_with(names, |k| std::env::var(k))
}

/// Injectable-lookup variant of [`env_var_chain`] for deterministic unit tests.
pub fn env_var_chain_with(
    names: &[&str],
    mut lookup: impl FnMut(&str) -> Result<String, VarError>,
) -> Option<String> {
    for &name in names {
        if let Ok(val) = lookup(name)
            && !val.trim().is_empty()
        {
            return Some(val);
        }
    }
    None
}

/// Resolve the first non-empty path across `names`, preserving non-UTF-8 Unix paths via `var_os`.
pub fn env_path_chain(names: &[&str]) -> Option<PathBuf> {
    env_path_chain_with(names, |k| std::env::var_os(k))
}

/// Injectable-lookup variant of [`env_path_chain`] for deterministic unit tests.
pub fn env_path_chain_with(
    names: &[&str],
    mut lookup: impl FnMut(&str) -> Option<OsString>,
) -> Option<PathBuf> {
    for &name in names {
        if let Some(val) = lookup(name)
            && !val.is_empty()
            && !val.to_str().is_some_and(|s| s.trim().is_empty())
        {
            return Some(PathBuf::from(val));
        }
    }
    None
}

/// Resolve the deployment environment name (`KUROKEEP_ENV` > `MW_ENV` > `MIDDLEWARE_ENV`).
pub fn runtime_env() -> Option<String> {
    runtime_env_with(|k| std::env::var(k))
}

/// Injectable-lookup variant of [`runtime_env`] for deterministic unit tests.
pub fn runtime_env_with(lookup: impl FnMut(&str) -> Result<String, VarError>) -> Option<String> {
    env_var_chain_with(&["KUROKEEP_ENV", "MW_ENV", "MIDDLEWARE_ENV"], lookup)
}

/// Resolve the test database URL (`KUROKEEP_TEST_DATABASE_URL` > `MW_TEST_DATABASE_URL` > `default`).
pub fn test_database_url(default: &str) -> String {
    test_database_url_with(default, |k| std::env::var(k))
}

/// Injectable-lookup variant of [`test_database_url`] for deterministic unit tests.
pub fn test_database_url_with(default: &str, lookup: impl FnMut(&str) -> Result<String, VarError>) -> String {
    env_var_chain_with(&["KUROKEEP_TEST_DATABASE_URL", "MW_TEST_DATABASE_URL"], lookup)
        .unwrap_or_else(|| default.to_owned())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn lookup_from(map: &[(&str, &str)]) -> impl FnMut(&str) -> Result<String, VarError> {
        let table: HashMap<String, String> = map
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |k| table.get(k).cloned().ok_or(VarError::NotPresent)
    }

    #[test]
    fn env_var_respects_precedence_and_treats_blank_as_absent() {
        assert_eq!(
            env_var_chain_with(
                &["KUROKEEP_CONFIG", "MW_CONFIG", "MIDDLEWARE_CONFIG"],
                lookup_from(&[
                    ("KUROKEEP_CONFIG", "/kurokeep.toml"),
                    ("MW_CONFIG", "/compat.toml"),
                    ("MIDDLEWARE_CONFIG", "/legacy.toml"),
                ]),
            ),
            Some("/kurokeep.toml".into())
        );

        assert_eq!(
            env_var_chain_with(
                &["KUROKEEP_CONFIG", "MW_CONFIG", "MIDDLEWARE_CONFIG"],
                lookup_from(&[
                    ("MW_CONFIG", "/compat.toml"),
                    ("MIDDLEWARE_CONFIG", "/legacy.toml"),
                ]),
            ),
            Some("/compat.toml".into())
        );

        assert_eq!(
            env_var_chain_with(
                &["KUROKEEP_CONFIG", "MW_CONFIG", "MIDDLEWARE_CONFIG"],
                lookup_from(&[
                    ("KUROKEEP_CONFIG", "   "),
                    ("MW_CONFIG", "/compat.toml"),
                    ("MIDDLEWARE_CONFIG", "/legacy.toml"),
                ]),
            ),
            Some("/compat.toml".into())
        );

        assert_eq!(
            env_var_chain_with(
                &["KUROKEEP_CONFIG", "MW_CONFIG", "MIDDLEWARE_CONFIG"],
                lookup_from(&[
                    ("KUROKEEP_CONFIG", ""),
                    ("MW_CONFIG", "\t\n"),
                    ("MIDDLEWARE_CONFIG", "/legacy.toml"),
                ]),
            ),
            Some("/legacy.toml".into())
        );

        assert_eq!(
            env_var_chain_with(
                &["KUROKEEP_CONFIG", "MW_CONFIG"],
                lookup_from(&[("MIDDLEWARE_CONFIG", "/legacy.toml")]),
            ),
            None
        );
    }

    fn lookup_os_from(map: &[(&str, OsString)]) -> impl FnMut(&str) -> Option<OsString> {
        let table: HashMap<String, OsString> =
            map.iter().map(|(k, v)| ((*k).to_owned(), v.clone())).collect();
        move |k| table.get(k).cloned()
    }

    #[test]
    fn env_path_and_runtime_env_use_configured_fallback_order() {
        assert_eq!(
            env_path_chain_with(
                &["KUROKEEP_CONFIG", "MW_CONFIG", "MIDDLEWARE_CONFIG"],
                lookup_os_from(&[
                    ("KUROKEEP_CONFIG", OsString::from("  \t")),
                    ("MW_CONFIG", OsString::from("/etc/kurokeep/config.toml")),
                ]),
            ),
            Some(PathBuf::from("/etc/kurokeep/config.toml"))
        );

        assert_eq!(
            runtime_env_with(lookup_from(&[("KUROKEEP_ENV", "prod"), ("MW_ENV", "staging")])),
            Some("prod".into())
        );
        assert_eq!(
            runtime_env_with(lookup_from(&[
                ("KUROKEEP_ENV", " "),
                ("MW_ENV", "staging"),
                ("MIDDLEWARE_ENV", "prod"),
            ])),
            Some("staging".into())
        );
        assert_eq!(
            runtime_env_with(lookup_from(&[("MIDDLEWARE_ENV", "production")])),
            Some("production".into())
        );
        assert_eq!(runtime_env_with(lookup_from(&[])), None);

        assert_eq!(
            test_database_url_with(
                "postgres://default",
                lookup_from(&[
                    ("KUROKEEP_TEST_DATABASE_URL", "postgres://kurokeep"),
                    ("MW_TEST_DATABASE_URL", "postgres://mw"),
                ]),
            ),
            "postgres://kurokeep"
        );
        assert_eq!(
            test_database_url_with(
                "postgres://default",
                lookup_from(&[
                    ("KUROKEEP_TEST_DATABASE_URL", "   "),
                    ("MW_TEST_DATABASE_URL", "postgres://mw"),
                ]),
            ),
            "postgres://mw"
        );
        assert_eq!(
            test_database_url_with("postgres://default", lookup_from(&[])),
            "postgres://default"
        );
    }

    #[cfg(unix)]
    #[test]
    fn env_path_preserves_non_utf8_unix_paths_without_falling_through() {
        use std::os::unix::ffi::OsStringExt;

        let raw = OsString::from_vec(vec![
            b'/', b't', b'm', b'p', b'/', 0xff, b'.', b't', b'o', b'm', b'l',
        ]);
        let expected = PathBuf::from(raw.clone());
        assert_eq!(
            env_path_chain_with(
                &["KUROKEEP_CONFIG", "MW_CONFIG", "MIDDLEWARE_CONFIG"],
                lookup_os_from(&[
                    ("KUROKEEP_CONFIG", raw),
                    ("MW_CONFIG", OsString::from("/fallback.toml")),
                ]),
            ),
            Some(expected)
        );
    }
}
