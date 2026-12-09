use super::*;

fn s(items: &[&str]) -> Vec<String> {
    items.iter().map(|v| (*v).to_owned()).collect()
}

fn parse(items: &[&str]) -> Result<Option<Command>, String> {
    parse_invocation(&s(items))
}

#[test]
fn invocation_validates_commands_flags_and_missing_values() {
    assert!(matches!(parse(&[]), Ok(None)));
    assert!(matches!(parse(&["--config", "a.toml"]), Ok(None)));
    assert!(matches!(
        parse(&["pack", "d", "a", "r", "s", "o"]),
        Ok(Some(Command::Pack(_)))
    ));
    match parse(&["pack", "--config", "config.toml", "d", "a", "r", "s", "o"]).expect("pack with --config") {
        Some(Command::Pack(pos)) => assert_eq!(pos, s(&["d", "a", "r", "s", "o"])),
        other => panic!("unexpected parsed command: {other:?}"),
    }
    assert!(matches!(
        parse(&["verify-backup", "dir"]),
        Ok(Some(Command::VerifyBackup(_)))
    ));
    match parse(&["verify-backup", "--config", "config.toml", "/backup"])
        .expect("verify-backup with --config")
    {
        Some(Command::VerifyBackup(pos)) => assert_eq!(pos, s(&["/backup"])),
        other => panic!("unexpected parsed command: {other:?}"),
    }
    match parse(&["--config", "config.toml", "verify-backup", "/backup"])
        .expect("leading --config before verify-backup")
    {
        Some(Command::VerifyBackup(pos)) => assert_eq!(pos, s(&["/backup"])),
        other => panic!("unexpected parsed command: {other:?}"),
    }

    assert!(matches!(
        parse(&["check-config"]),
        Ok(Some(Command::WithConfig {
            config_flag: None,
            command: ConfigCommand::CheckConfig
        }))
    ));
    match parse(&["--config", "a.toml", "serve"]).expect("serve parses") {
        Some(Command::WithConfig {
            config_flag,
            command: ConfigCommand::Db(DbCommand::Serve),
        }) => assert_eq!(config_flag, Some(PathBuf::from("a.toml"))),
        other => panic!("unexpected parsed command: {other:?}"),
    }
    assert!(matches!(
        parse(&["migrate"]),
        Ok(Some(Command::WithConfig {
            command: ConfigCommand::Db(DbCommand::Migrate),
            ..
        }))
    ));
    assert!(matches!(
        parse(&["release-status", "demo"]),
        Ok(Some(Command::WithConfig {
            command: ConfigCommand::Db(DbCommand::Operator(OperatorCommand::ReleaseStatus { .. })),
            ..
        }))
    ));
    assert!(matches!(
        parse(&["release-activate", "demo", "r1", "--expected-version", "4"]),
        Ok(Some(Command::WithConfig {
            command: ConfigCommand::Db(DbCommand::Operator(OperatorCommand::ReleaseActivate {
                expected_version: 4,
                ..
            })),
            ..
        }))
    ));
    assert!(matches!(
        parse(&[
            "mint-operator-token",
            "iss",
            "sub",
            "tok",
            "--scopes",
            "admin.read",
            "--ttl-hours",
            "2",
        ]),
        Ok(Some(Command::WithConfig {
            command: ConfigCommand::Db(DbCommand::Operator(OperatorCommand::MintOperatorToken {
                ttl_hours: 2,
                ..
            })),
            ..
        }))
    ));

    for args in [
        vec!["release-unknown", "demo"],
        vec!["release-status", "--bogus"],
        vec!["release-status", "--", "--bogus"],
        vec!["release-status", "Bad_Id"],
        vec!["serve", "extra"],
        vec!["serve", "--bogus"],
        vec!["serve", "--", "--bogus"],
        vec!["migrate", "extra"],
        vec!["check-config", "extra"],
        vec!["app-ensure", "demo", "Demo", "private"],
        vec!["app-ensure", "demo", "Demo", "public", "--bogus"],
        vec!["release-activate", "demo", "-bad", "--expected-version", "0"],
        vec!["release-activate", "demo", "r1", "--expected-version", "bad"],
        vec!["release-activate", "demo", "r1", "--expected-version", "-1"],
        vec!["mint-operator-token", "iss", "sub", "tok", "--scopes", "bogus"],
        vec!["mint-operator-token", "iss", "sub", "tok", "--ttl-hours", "bad"],
        vec!["mint-operator-token", "iss", "sub", "tok", "--ttl-hours", "0"],
        vec!["mint-operator-token", "iss", "sub", "tok", "--ttl-hours", "721"],
        vec![
            "mint-operator-token",
            "https://iss",
            "--",
            "-operator",
            "tok",
            "--ttl-hours",
            "0",
        ],
        vec!["load-corpus", "res", "spec.json", "plaintext"],
        vec!["--bogus", "serve"],
        vec!["--", "serve"],
    ] {
        assert!(parse(&args).is_err(), "{args:?} should fail parse");
    }

    for args in [
        vec!["release-activate", "demo", "bad/id", "--expected-version", "0"],
        vec!["release-activate", "demo", "", "--expected-version", "0"],
        vec![
            "release-activate",
            "--expected-version",
            "0",
            "--",
            "demo",
            "bad/id",
        ],
        vec![
            "release-activate",
            "--expected-version",
            "0",
            "--",
            "demo",
            "-bad",
        ],
        vec!["release-activate", "--expected-version", "0", "--", "demo", ""],
    ] {
        let err = parse(&args).expect_err("release-activate should fail parse");
        assert!(
            err.contains("invalid release id"),
            "{args:?} error {err:?} missing invalid release id"
        );
    }

    for (args, expected) in [
        (
            vec![
                "mint-operator-token",
                "https://issuer.example",
                "op",
                "token",
                "--ttl-hours",
                "--scopes",
                "admin.read",
                "8",
            ],
            "--ttl-hours needs a value",
        ),
        (
            vec![
                "mint-operator-token",
                "https://issuer.example",
                "op",
                "token",
                "--ttl-hours",
                "--config",
                "valid.toml",
                "8",
            ],
            "--ttl-hours needs a value",
        ),
        (
            vec![
                "release-activate",
                "demo",
                "r1",
                "--expected-version",
                "--config",
                "valid.toml",
                "0",
            ],
            "--expected-version needs a value",
        ),
        (
            vec![
                "release-activate",
                "demo",
                "r1",
                "--config",
                "--expected-version",
                "0",
            ],
            "--config needs a value",
        ),
        (
            vec!["check-config", "--config", "--", "--bogus"],
            "--config needs a value",
        ),
        (
            vec!["release-activate", "demo", "r1", "--expected-version", "--"],
            "--expected-version needs a value",
        ),
        (
            vec!["--config", "a.toml", "serve", "--config", "b.toml"],
            "--config given twice",
        ),
        (
            vec![
                "--config",
                "a.toml",
                "verify-backup",
                "--config",
                "b.toml",
                "/backup",
            ],
            "--config given twice",
        ),
        (
            vec![
                "--config",
                "--scopes",
                "mint-operator-token",
                "https://issuer.example",
                "op",
                "token",
            ],
            "--config needs a value",
        ),
        (vec!["backup", ""], "backup output directory is required"),
        (
            vec!["load-corpus", "res", "", "env:WRITER"],
            "corpus spec path is required",
        ),
        (
            vec!["release-stage", "demo", ""],
            "release archive path is required",
        ),
    ] {
        let err = parse(&args).expect_err("invalid options should fail parse");
        assert!(
            err.contains(expected),
            "{args:?} error {err:?} missing {expected:?}"
        );
    }
}

#[test]
fn end_of_options_separator_allows_dash_prefixed_subjects_and_keeps_config_isolated() {
    for args in [
        vec!["bootstrap-operator", "--", "https://iss", "-operator"],
        vec!["bootstrap-operator", "https://iss", "--", "-operator"],
    ] {
        match parse(&args).expect("parse bootstrap-operator") {
            Some(Command::WithConfig {
                config_flag: None,
                command:
                    ConfigCommand::Db(DbCommand::Operator(OperatorCommand::BootstrapOperator { issuer, subject })),
            }) => {
                assert_eq!(issuer, "https://iss");
                assert_eq!(subject, "-operator");
            }
            other => panic!("unexpected parsed command: {other:?}"),
        }
    }

    match parse(&[
        "bootstrap-operator",
        "--config",
        "a.toml",
        "--",
        "https://iss",
        "-operator",
    ])
    .expect("bootstrap-operator parses")
    {
        Some(Command::WithConfig {
            config_flag,
            command:
                ConfigCommand::Db(DbCommand::Operator(OperatorCommand::BootstrapOperator { issuer, subject })),
        }) => {
            assert_eq!(config_flag, Some(PathBuf::from("a.toml")));
            assert_eq!(issuer, "https://iss");
            assert_eq!(subject, "-operator");
        }
        other => panic!("unexpected parsed command: {other:?}"),
    }

    match parse(&["bootstrap-operator", "--", "https://iss", "--config"])
        .expect("bootstrap-operator allows --config as positional after --")
    {
        Some(Command::WithConfig {
            config_flag,
            command:
                ConfigCommand::Db(DbCommand::Operator(OperatorCommand::BootstrapOperator { issuer, subject })),
        }) => {
            assert_eq!(config_flag, None);
            assert_eq!(issuer, "https://iss");
            assert_eq!(subject, "--config");
        }
        other => panic!("unexpected parsed command: {other:?}"),
    }

    match parse(&[
        "mint-operator-token",
        "--scopes",
        "admin.read",
        "--ttl-hours",
        "2",
        "--",
        "https://iss",
        "-operator",
        "-tok",
    ])
    .expect("parse mint-operator-token")
    {
        Some(Command::WithConfig {
            config_flag: None,
            command:
                ConfigCommand::Db(DbCommand::Operator(OperatorCommand::MintOperatorToken {
                    issuer,
                    subject,
                    name,
                    ttl_hours,
                    ..
                })),
        }) => {
            assert_eq!(issuer, "https://iss");
            assert_eq!(subject, "-operator");
            assert_eq!(name, "-tok");
            assert_eq!(ttl_hours, 2);
        }
        other => panic!("unexpected parsed command: {other:?}"),
    }
}
