use super::*;

fn preview_config(preview_host: &str, preview_url: &str, extra_origins: &str) -> Result<Config, ConfigError> {
    let raw = format!(
        r#"
        listen = "127.0.0.1:8080"
        database_url = "env:KUROKEEP_DATABASE_URL"
        artifacts_dir = "/tmp/artifacts"
        staging_dir = "/tmp/staging"
        console_dir = "/tmp/console"
        [oidc]
        issuer = "https://issuer.example.test"
        client_id = "kurokeep"
        [[origins]]
        host = "console.example.test"
        kind = "management"
        public_url = "https://console.example.test"
        [[origins]]
        host = "{preview_host}"
        kind = "preview"
        public_url = "{preview_url}"
        {extra_origins}
        "#
    );
    let cfg: Config = toml::from_str(&raw)?;
    cfg.validate()?;
    Ok(cfg)
}

#[test]
fn resolve_origin_host_accepts_only_exact_or_preview_label_subdomains() {
    let cfg =
        preview_config("preview.example.test", "https://preview.example.test", "").expect("valid config");
    let valid_label = "pv-0123456789abcdef0123456789abcdef";
    let valid_host = format!("{valid_label}.preview.example.test");

    assert_eq!(
        cfg.resolve_origin_host("console.example.test")
            .map(|(o, l)| (o.kind, l)),
        Some((OriginKind::Management, None))
    );
    assert_eq!(
        cfg.resolve_origin_host("preview.example.test")
            .map(|(o, l)| (o.kind, l)),
        Some((OriginKind::Preview, None))
    );
    assert_eq!(
        cfg.resolve_origin_host(&valid_host).map(|(o, l)| (o.kind, l)),
        Some((OriginKind::Preview, Some(valid_label)))
    );

    let nested = format!("a.{valid_label}.preview.example.test");
    let upper = "PV-0123456789abcdef0123456789abcdef.preview.example.test";
    let upper_hex = "pv-0123456789ABCDEF0123456789abcdef.preview.example.test";
    let short_hex = "pv-0123456789abcdef.preview.example.test";
    let long_hex = "pv-0123456789abcdef0123456789abcdef00.preview.example.test";
    let non_hex = "pv-0123456789abcdef0123456789abcdeg.preview.example.test";
    let on_console = format!("{valid_label}.console.example.test");
    for bad in [
        &nested,
        upper,
        upper_hex,
        short_hex,
        long_hex,
        non_hex,
        &on_console,
    ] {
        assert!(cfg.resolve_origin_host(bad).is_none(), "expected None for {bad}");
    }
}

#[test]
fn validate_rejects_invalid_preview_topology_configs() {
    let dup = preview_config(
        "preview.example.test",
        "https://preview.example.test",
        r#"
        [[origins]]
        host = "preview2.example.test"
        kind = "preview"
        public_url = "https://preview2.example.test"
        "#,
    );
    assert!(dup.is_err());

    let ip = preview_config("127.0.0.1", "https://127.0.0.1", "");
    assert!(ip.is_err());

    let long_host = format!("{}.example.test", "a".repeat(210));
    let long_url = format!("https://{long_host}");
    assert!(preview_config(&long_host, &long_url, "").is_err());

    let overlap = preview_config(
        "preview.example.test",
        "https://preview.example.test",
        r#"
        [[origins]]
        host = "app.preview.example.test"
        kind = "app"
        app = "demo"
        public_url = "https://app.preview.example.test"
        "#,
    );
    assert!(overlap.is_err());
}
