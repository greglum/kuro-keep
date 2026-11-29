use super::*;

fn base_manifest(redirects: Vec<Redirect>, rewrites: Vec<Rewrite>) -> Manifest {
    let entry = FileEntry {
        sha256: "a".repeat(64),
        size: 1,
    };
    Manifest {
        schema: 1,
        app: "app".to_owned(),
        release: "r1".to_owned(),
        base: "/_r/r1/".to_owned(),
        entry: "index.html".to_owned(),
        files: BTreeMap::from([("index.html".to_owned(), entry)]),
        routing: Routing {
            redirects,
            rewrites,
            trailing_slash: TrailingSlash::Preserve,
            spa_fallback: None,
        },
        stable_paths: Vec::new(),
        cache: Vec::new(),
        cross_origin_resource: Vec::new(),
    }
}

#[test]
fn redirect_target_enforces_max_route_pattern_length() {
    let exact = format!("/{}", "a".repeat(MAX_ROUTE_PATTERN - 1));
    assert_eq!(exact.len(), MAX_ROUTE_PATTERN);
    let ok = base_manifest(
        vec![Redirect {
            from: "/old".to_owned(),
            to: exact,
            status: 301,
        }],
        Vec::new(),
    );
    ok.validate("app", 512)
        .expect("redirect target at exact MAX_ROUTE_PATTERN should pass");

    let too_long = format!("/{}", "a".repeat(MAX_ROUTE_PATTERN));
    assert_eq!(too_long.len(), MAX_ROUTE_PATTERN + 1);
    let bad = base_manifest(
        vec![Redirect {
            from: "/old".to_owned(),
            to: too_long,
            status: 301,
        }],
        Vec::new(),
    );
    let err = bad
        .validate("app", 512)
        .expect_err("redirect target over MAX_ROUTE_PATTERN must fail");
    assert!(err.contains("same-origin path"), "unexpected error: {err}");
}

#[test]
fn redirect_and_rewrite_targets_cap_placeholder_repetitions() {
    let reuse_with_query = base_manifest(
        vec![Redirect {
            from: "/items/<id>".to_owned(),
            to: "/v2/<id>?ref=<id>".to_owned(),
            status: 302,
        }],
        Vec::new(),
    );
    reuse_with_query
        .validate("app", 512)
        .expect("redirect reusing <id> twice with query string should pass");

    let at_cap = base_manifest(
        vec![Redirect {
            from: "/items/<id>".to_owned(),
            to: "/<id>".repeat(MAX_TARGET_PARAMS),
            status: 301,
        }],
        Vec::new(),
    );
    at_cap
        .validate("app", 512)
        .expect("redirect with MAX_TARGET_PARAMS placeholders should pass");

    let over_cap = base_manifest(
        vec![Redirect {
            from: "/items/<id>".to_owned(),
            to: "/<id>".repeat(MAX_TARGET_PARAMS + 1),
            status: 301,
        }],
        Vec::new(),
    );
    let err = over_cap
        .validate("app", 512)
        .expect_err("redirect with 17 placeholders must fail");
    assert!(err.contains("same-origin path"), "unexpected error: {err}");

    let rewrite_over_cap = base_manifest(
        Vec::new(),
        vec![Rewrite {
            from: "/items/<id>".to_owned(),
            to: format!("{}.html", "/<id>".repeat(MAX_TARGET_PARAMS + 1))[1..].to_owned(),
        }],
    );
    let err = rewrite_over_cap
        .validate("app", 512)
        .expect_err("rewrite with 17 placeholders must fail");
    assert!(err.contains("parameter"), "unexpected error: {err}");

    for bad_gt in ["/><id>", "/<id>><id>"] {
        let rd_bad = base_manifest(
            vec![Redirect {
                from: "/items/<id>".to_owned(),
                to: bad_gt.to_owned(),
                status: 301,
            }],
            Vec::new(),
        );
        assert!(
            rd_bad.validate("app", 512).is_err(),
            "unmatched '>' redirect {bad_gt:?} must fail"
        );
        let rw_bad = base_manifest(
            Vec::new(),
            vec![Rewrite {
                from: "/items/<id>".to_owned(),
                to: format!("{}x.html", &bad_gt[1..]),
            }],
        );
        assert!(
            rw_bad.validate("app", 512).is_err(),
            "unmatched '>' rewrite {bad_gt:?} must fail"
        );
    }
}

#[test]
fn validate_route_bounds_rejects_legacy_oversized_or_repeated_rules() {
    let too_many_redirects: Manifest = serde_json::from_value(serde_json::json!({
        "schema": 1,
        "app": "app",
        "release": "r1",
        "base": "/_r/r1/",
        "entry": "index.html",
        "files": {},
        "routing": {
            "redirects": [{"from": "/<a>", "to": "/<a>".repeat(17), "status": 302}],
            "rewrites": []
        }
    }))
    .expect("deserialize legacy redirect manifest");
    assert!(too_many_redirects.validate_route_bounds().is_err());

    let too_long_redirect: Manifest = serde_json::from_value(serde_json::json!({
        "schema": 1,
        "app": "app",
        "release": "r1",
        "base": "/_r/r1/",
        "entry": "index.html",
        "files": {},
        "routing": {
            "redirects": [{"from": "/old", "to": format!("/{}", "a".repeat(512)), "status": 301}],
            "rewrites": []
        }
    }))
    .expect("deserialize legacy long redirect manifest");
    assert!(too_long_redirect.validate_route_bounds().is_err());

    let too_many_rewrites: Manifest = serde_json::from_value(serde_json::json!({
        "schema": 1,
        "app": "app",
        "release": "r1",
        "base": "/_r/r1/",
        "entry": "index.html",
        "files": {},
        "routing": {
            "redirects": [],
            "rewrites": [{"from": "/<a>", "to": &format!("{}.html", "/<a>".repeat(17))[1..]}]
        }
    }))
    .expect("deserialize legacy rewrite manifest");
    assert!(too_many_rewrites.validate_route_bounds().is_err());

    let valid = base_manifest(
        vec![Redirect {
            from: "/items/<id>".to_owned(),
            to: "/v2/<id>?ref=<id>".to_owned(),
            status: 302,
        }],
        Vec::new(),
    );
    valid
        .validate_route_bounds()
        .expect("valid manifest should pass route bounds check");
}

#[test]
fn oversized_route_patterns_return_bounded_diagnostics() {
    let long_from = format!("/{}", "a".repeat(10_000));
    let long_redirect: Manifest = serde_json::from_value(serde_json::json!({
        "schema": 1,
        "app": "app",
        "release": "r1",
        "base": "/_r/r1/",
        "entry": "index.html",
        "files": {},
        "routing": {
            "redirects": [{"from": long_from, "to": "/next", "status": 301}],
            "rewrites": []
        }
    }))
    .expect("deserialize oversized redirect from manifest");
    let err = long_redirect
        .validate_route_bounds()
        .expect_err("10KB redirect from must fail");
    assert!(err.len() < 128, "diagnostic too long: {}", err.len());
    assert!(!err.contains(&"a".repeat(64)));

    let long_rewrite: Manifest = serde_json::from_value(serde_json::json!({
        "schema": 1,
        "app": "app",
        "release": "r1",
        "base": "/_r/r1/",
        "entry": "index.html",
        "files": {},
        "routing": {
            "redirects": [],
            "rewrites": [{"from": long_from, "to": "index.html"}]
        }
    }))
    .expect("deserialize oversized rewrite from manifest");
    let err = long_rewrite
        .validate_route_bounds()
        .expect_err("10KB rewrite from must fail");
    assert!(err.len() < 128, "diagnostic too long: {}", err.len());
    assert!(!err.contains(&"a".repeat(64)));

    let long_to = format!("/{}", "a".repeat(10_000));
    let bad_to = base_manifest(
        vec![Redirect {
            from: "/old".to_owned(),
            to: long_to,
            status: 301,
        }],
        Vec::new(),
    );
    let err = bad_to
        .validate("app", 512)
        .expect_err("10KB redirect target must fail");
    assert!(err.len() < 128, "diagnostic too long: {}", err.len());
    assert!(!err.contains(&"a".repeat(64)));
}
