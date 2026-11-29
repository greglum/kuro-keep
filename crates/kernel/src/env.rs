//! Environment variable resolution with `KUROGATE_*` primary names and `MW_*` /
//! `MIDDLEWARE_*` compatibility aliases.

use std::{env::VarError, ffi::OsString, path::PathBuf};

/// Resolve the first non-empty (after trimming whitespace) variable among `primary`, `compat`,
/// and optional `legacy`. Unset or whitespace-only values are treated as absent so Compose
/// `${VAR:-}` expansions fall back cleanly.
pub fn env_var(primary: &str, compat: &str, legacy: Option<&str>) -> Option<String> {
    env_var_with(primary, compat, legacy, |k| std::env::var(k))
}

/// Injectable-lookup variant of [`env_var`] for deterministic unit tests.
pub fn env_var_with(
    primary: &str,
    compat: &str,
    legacy: Option<&str>,
    mut lookup: impl FnMut(&str) -> Result<String, VarError>,
) -> Option<String> {
    for name in std::iter::once(primary)
        .chain(std::iter::once(compat))
        .chain(legacy)
    {
        if let Ok(val) = lookup(name)
            && !val.trim().is_empty()
        {
            return Some(val);
        }
    }
    None
}

/// Resolve the first non-empty path from `primary`, `compat`, and optional `legacy`.
/// Preserves non-UTF-8 Unix paths via `std::env::var_os`.
pub fn env_path(primary: &str, compat: &str, legacy: Option<&str>) -> Option<PathBuf> {
    env_path_with(primary, compat, legacy, |k| std::env::var_os(k))
}

/// Injectable-lookup variant of [`env_path`] for deterministic unit tests.
pub fn env_path_with(
    primary: &str,
    compat: &str,
    legacy: Option<&str>,
    mut lookup: impl FnMut(&str) -> Option<OsString>,
) -> Option<PathBuf> {
    for name in std::iter::once(primary)
        .chain(std::iter::once(compat))
        .chain(legacy)
    {
        if let Some(val) = lookup(name)
            && !val.is_empty()
            && !val.to_str().is_some_and(|s| s.trim().is_empty())
        {
            return Some(PathBuf::from(val));
        }
    }
    None
}

/// Resolve the deployment environment name (`KUROGATE_ENV` > `MW_ENV` > `MIDDLEWARE_ENV`).
pub fn runtime_env() -> Option<String> {
    runtime_env_with(|k| std::env::var(k))
}

/// Injectable-lookup variant of [`runtime_env`] for deterministic unit tests.
pub fn runtime_env_with(lookup: impl FnMut(&str) -> Result<String, VarError>) -> Option<String> {
    env_var_with("KUROGATE_ENV", "MW_ENV", Some("MIDDLEWARE_ENV"), lookup)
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
            env_var_with(
                "KUROGATE_CONFIG",
                "MW_CONFIG",
                Some("MIDDLEWARE_CONFIG"),
                lookup_from(&[
                    ("KUROGATE_CONFIG", "/primary.toml"),
                    ("MW_CONFIG", "/compat.toml"),
                    ("MIDDLEWARE_CONFIG", "/legacy.toml"),
                ]),
            ),
            Some("/primary.toml".into())
        );

        assert_eq!(
            env_var_with(
                "KUROGATE_CONFIG",
                "MW_CONFIG",
                Some("MIDDLEWARE_CONFIG"),
                lookup_from(&[
                    ("KUROGATE_CONFIG", "   "),
                    ("MW_CONFIG", "/compat.toml"),
                    ("MIDDLEWARE_CONFIG", "/legacy.toml"),
                ]),
            ),
            Some("/compat.toml".into())
        );

        assert_eq!(
            env_var_with(
                "KUROGATE_CONFIG",
                "MW_CONFIG",
                Some("MIDDLEWARE_CONFIG"),
                lookup_from(&[
                    ("KUROGATE_CONFIG", ""),
                    ("MW_CONFIG", "\t\n"),
                    ("MIDDLEWARE_CONFIG", "/legacy.toml"),
                ]),
            ),
            Some("/legacy.toml".into())
        );

        assert_eq!(
            env_var_with(
                "KUROGATE_CONFIG",
                "MW_CONFIG",
                None,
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
            env_path_with(
                "KUROGATE_CONFIG",
                "MW_CONFIG",
                Some("MIDDLEWARE_CONFIG"),
                lookup_os_from(&[
                    ("KUROGATE_CONFIG", OsString::from("  \t")),
                    ("MW_CONFIG", OsString::from("/etc/kurogate/config.toml")),
                ]),
            ),
            Some(PathBuf::from("/etc/kurogate/config.toml"))
        );

        assert_eq!(
            runtime_env_with(lookup_from(&[
                ("KUROGATE_ENV", " "),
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
            env_path_with(
                "KUROGATE_CONFIG",
                "MW_CONFIG",
                Some("MIDDLEWARE_CONFIG"),
                lookup_os_from(&[
                    ("KUROGATE_CONFIG", raw),
                    ("MW_CONFIG", OsString::from("/fallback.toml")),
                ]),
            ),
            Some(expected)
        );
    }
}
