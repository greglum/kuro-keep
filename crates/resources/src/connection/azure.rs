//! Azure OpenAI URL shapes for the `azure_openai` preset.

use kernel::ApiError;

/// Azure OpenAI's two URL shapes: `/openai/deployments/{name}` needs a dated `api_version`
/// (`YYYY-MM-DD`, optionally `-preview`); `/openai/v1` takes none, `v1` or `preview`.
pub(super) fn check(base_url: &str, api_version: Option<&str>) -> Result<(), ApiError> {
    let path = url::Url::parse(base_url)
        .map(|u| u.path().trim_end_matches('/').to_owned())
        .unwrap_or_default();
    let dated = |v: &str| {
        let (date, rest) = v.split_at_checked(10).unwrap_or((v, "x"));
        let digits = date.char_indices().all(|(i, c)| {
            if i == 4 || i == 7 {
                c == '-'
            } else {
                c.is_ascii_digit()
            }
        });
        digits && (rest.is_empty() || rest == "-preview")
    };
    if path.contains("/openai/deployments/") && !api_version.is_some_and(dated) {
        return Err(ApiError::validation(
            "azure_openai deployment URLs need a dated api_version (YYYY-MM-DD or YYYY-MM-DD-preview)",
        ));
    }
    if path.ends_with("/openai/v1") && !matches!(api_version, None | Some("v1" | "preview")) {
        return Err(ApiError::validation(
            "azure_openai /openai/v1 URLs take api_version v1, preview or none",
        ));
    }
    Ok(())
}
