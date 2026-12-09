//! Operator commands. Each prints a one-line result; failures exit nonzero.
//!
//! The app and release commands call the same functions as the admin API and are audited with
//! no principal and `"source": "cli"`. Only privileged host operators who can exec into the
//! container should invoke them directly (see `docs/OPERATIONS.md`).

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

use kernel::{ApiError, Code, Kernel, context::OperatorScope, secret::SecretRef};
use serde_json::{Map, Value};

#[derive(Debug)]
pub(crate) enum Command {
    Pack(Vec<String>),
    VerifyBackup(Vec<String>),
    WithConfig {
        config_flag: Option<PathBuf>,
        command: ConfigCommand,
    },
}

#[derive(Debug)]
pub(crate) enum ConfigCommand {
    CheckConfig,
    Db(DbCommand),
}

#[derive(Debug)]
pub(crate) enum DbCommand {
    Serve,
    Migrate,
    Operator(OperatorCommand),
}

#[derive(Debug)]
pub(crate) enum OperatorCommand {
    BootstrapOperator {
        issuer: String,
        subject: String,
    },
    MintOperatorToken {
        issuer: String,
        subject: String,
        name: String,
        scopes: Vec<OperatorScope>,
        ttl_hours: i64,
    },
    Backup {
        out: PathBuf,
    },
    LoadCorpus {
        resource: String,
        spec: PathBuf,
        writer: SecretRef,
    },
    AppEnsure {
        app: String,
        display_name: String,
        visibility: String,
        header_policy: Option<Map<String, Value>>,
    },
    ReleaseStage {
        app: String,
        archive: PathBuf,
    },
    ReleaseActivate {
        app: String,
        release: String,
        expected_version: i64,
    },
    ReleaseStatus {
        app: String,
    },
}

const ALL_FLAGS: &[&str] = &[
    "--config",
    "--scopes",
    "--ttl-hours",
    "--header-policy",
    "--expected-version",
];

/// Parse CLI arguments left-to-right in one pass so a missing option value cannot consume a
/// sibling option or `--` and misparse subsequent arguments.
pub(crate) fn parse_invocation(args: &[String]) -> Result<Option<Command>, String> {
    let mut pre_config = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "--" {
            return Err("unknown command or arguments: --".into());
        }
        if arg == "--config" {
            let v = next_flag_value(&mut it, "--config")?;
            if pre_config.replace(v).is_some() {
                return Err("--config given twice".into());
            }
            continue;
        }
        if arg.starts_with('-') && arg.len() > 1 {
            return Err(format!("unknown option: {arg}"));
        }
        let rest: Vec<String> = it.cloned().collect();
        return match arg.as_str() {
            "pack" => {
                let (_, pos) = parse_options(&rest, &["--config"], pre_config)?;
                Ok(Some(Command::Pack(pos)))
            }
            "verify-backup" => {
                let (_, pos) = parse_options(&rest, &["--config"], pre_config)?;
                Ok(Some(Command::VerifyBackup(pos)))
            }
            command => {
                let (config_flag, parsed) = parse_config_command(command, &rest, pre_config)?;
                Ok(Some(Command::WithConfig {
                    config_flag: config_flag.map(PathBuf::from),
                    command: parsed,
                }))
            }
        };
    }
    Ok(None)
}

fn parse_config_command(
    command: &str,
    args: &[String],
    initial_config: Option<String>,
) -> Result<(Option<String>, ConfigCommand), String> {
    if command == "mint-operator-token" {
        return parse_mint_operator_token(args, initial_config);
    }
    if command == "app-ensure" {
        return parse_app_ensure(args, initial_config);
    }
    if command == "release-activate" {
        return parse_release_activate(args, initial_config);
    }
    if !matches!(
        command,
        "check-config"
            | "serve"
            | "migrate"
            | "bootstrap-operator"
            | "backup"
            | "load-corpus"
            | "release-stage"
            | "release-status"
    ) {
        return Err(format!("unknown command or arguments: {command}"));
    }
    let (mut flags, pos) = parse_options(args, &["--config"], initial_config)?;
    let cmd = match (command, pos.as_slice()) {
        ("check-config", []) => ConfigCommand::CheckConfig,
        ("serve", []) => ConfigCommand::Db(DbCommand::Serve),
        ("migrate", []) => ConfigCommand::Db(DbCommand::Migrate),
        ("bootstrap-operator", [issuer, subject]) => {
            if issuer.trim_end_matches('/').is_empty() || subject.is_empty() {
                return Err("issuer and subject are required".into());
            }
            ConfigCommand::Db(DbCommand::Operator(OperatorCommand::BootstrapOperator {
                issuer: issuer.clone(),
                subject: subject.clone(),
            }))
        }
        ("backup", [out]) => {
            if out.is_empty() {
                return Err("backup output directory is required".into());
            }
            ConfigCommand::Db(DbCommand::Operator(OperatorCommand::Backup {
                out: PathBuf::from(out),
            }))
        }
        ("load-corpus", [resource, spec, writer]) => {
            if !kernel::id::is_valid_id(resource) {
                return Err(kernel::id::ID_RULE.to_owned());
            }
            if spec.is_empty() {
                return Err("corpus spec path is required".into());
            }
            ConfigCommand::Db(DbCommand::Operator(OperatorCommand::LoadCorpus {
                resource: resource.clone(),
                spec: PathBuf::from(spec),
                writer: SecretRef::try_from(writer.clone())?,
            }))
        }
        ("release-stage", [app, archive]) => {
            if !kernel::id::is_valid_id(app) {
                return Err(kernel::id::ID_RULE.to_owned());
            }
            if archive.is_empty() {
                return Err("release archive path is required".into());
            }
            ConfigCommand::Db(DbCommand::Operator(OperatorCommand::ReleaseStage {
                app: app.clone(),
                archive: PathBuf::from(archive),
            }))
        }
        ("release-status", [app]) => {
            if !kernel::id::is_valid_id(app) {
                return Err(kernel::id::ID_RULE.to_owned());
            }
            ConfigCommand::Db(DbCommand::Operator(OperatorCommand::ReleaseStatus {
                app: app.clone(),
            }))
        }
        _ => return Err(format!("unknown command or arguments: {command}")),
    };
    Ok((flags.remove("--config"), cmd))
}

fn next_flag_value<'a>(it: &mut std::slice::Iter<'a, String>, flag: &str) -> Result<String, String> {
    let v = it.next().ok_or_else(|| format!("{flag} needs a value"))?;
    if v == "--" || ALL_FLAGS.contains(&v.as_str()) {
        return Err(format!("{flag} needs a value"));
    }
    Ok(v.clone())
}

fn parse_options(
    args: &[String],
    allowed: &[&'static str],
    initial_config: Option<String>,
) -> Result<(BTreeMap<&'static str, String>, Vec<String>), String> {
    let mut flags = BTreeMap::new();
    if let Some(cfg) = initial_config {
        flags.insert("--config", cfg);
    }
    let mut pos = Vec::with_capacity(args.len());
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--" {
            pos.extend(it.cloned());
            break;
        }
        if let Some(&flag) = allowed.iter().find(|&&f| f == a) {
            let v = next_flag_value(&mut it, flag)?;
            if flags.insert(flag, v).is_some() {
                return Err(format!("{flag} given twice"));
            }
            continue;
        }
        if a.starts_with('-') && a.len() > 1 {
            return Err(format!("unknown option: {a}"));
        }
        pos.push(a.clone());
    }
    Ok((flags, pos))
}

pub(crate) async fn run(kernel: &Kernel, command: OperatorCommand) -> Result<(), String> {
    match command {
        OperatorCommand::BootstrapOperator { issuer, subject } => {
            let id = access::bootstrap_operator(kernel, &issuer, &subject).await?;
            println!("operator {id}");
        }
        OperatorCommand::MintOperatorToken {
            issuer,
            subject,
            name,
            scopes,
            ttl_hours,
        } => {
            let created =
                access::mint_operator_token(kernel, &issuer, &subject, &name, &scopes, ttl_hours).await?;
            println!("{}", serde_json::to_string(&created).map_err(|e| e.to_string())?);
        }
        OperatorCommand::Backup { out } => {
            let dir = releases::backup::backup(kernel, &out).await?;
            println!("recovery set {}", dir.display());
        }
        OperatorCommand::LoadCorpus {
            resource,
            spec,
            writer,
        } => {
            println!(
                "{}",
                resources::load_corpus(kernel, &resource, &spec, &writer).await?
            );
        }
        OperatorCommand::AppEnsure {
            app,
            display_name,
            visibility,
            header_policy,
        } => {
            let done = access::ensure_app(kernel, &app, &display_name, &visibility, header_policy)
                .await
                .map_err(|e| api("app-ensure", e))?;
            println!("app {app} {done}");
        }
        OperatorCommand::ReleaseStage { app, archive } => {
            let staged = stage_with_retry(kernel, &app, &archive).await?;
            println!("{staged}");
        }
        OperatorCommand::ReleaseActivate {
            app,
            release,
            expected_version,
        } => {
            let version = releases::activate(kernel, &app, &release, expected_version)
                .await
                .map_err(|e| api("activation refused", e))?;
            println!(
                "{}",
                serde_json::json!({"app": app, "active_release": release, "release_version": version})
            );
        }
        OperatorCommand::ReleaseStatus { app } => {
            println!(
                "{}",
                releases::status(kernel, &app)
                    .await
                    .map_err(|e| api("status", e))?
            );
        }
    }
    Ok(())
}

pub fn pack(args: &[String]) -> Result<(), String> {
    let [dir, app, release, spec, out] = args else {
        return Err("pack <dist-dir> <app> <release> <spec.json> <out.tar.gz>".into());
    };
    let summary = releases::pack::pack(Path::new(dir), app, release, Path::new(spec), Path::new(out))?;
    println!("{summary:?}");
    Ok(())
}

pub fn verify_backup(args: &[String]) -> Result<(), String> {
    let [dir] = args else {
        return Err("verify-backup <dir>".into());
    };
    let manifest = releases::backup::verify_backup(Path::new(dir))?;
    println!("recovery set verified: {manifest:?}");
    Ok(())
}

/// `mint-operator-token <issuer> <subject> <name> [--scopes csv] [--ttl-hours N]`
fn parse_mint_operator_token(
    args: &[String],
    initial_config: Option<String>,
) -> Result<(Option<String>, ConfigCommand), String> {
    const USAGE: &str = "mint-operator-token <issuer> <subject> <name> [--scopes csv] [--ttl-hours N]";
    let (mut flags, pos) = parse_options(args, &["--config", "--scopes", "--ttl-hours"], initial_config)?;
    let [issuer, subject, name] = pos.as_slice() else {
        return Err(USAGE.into());
    };
    if issuer.trim_end_matches('/').is_empty() || subject.is_empty() {
        return Err("issuer and subject are required".into());
    }
    let scopes = match flags.remove("--scopes") {
        Some(csv) => {
            let mut out = Vec::new();
            for raw in csv.split(',') {
                let s = raw.trim();
                let parsed = OperatorScope::parse(s)
                    .ok_or_else(|| format!("unknown operator scope '{s}'; {USAGE}"))?;
                if !out.contains(&parsed) {
                    out.push(parsed);
                }
            }
            if out.is_empty() {
                return Err(format!("--scopes must not be empty; {USAGE}"));
            }
            out
        }
        None => vec![OperatorScope::AdminRead],
    };
    let ttl_hours = match flags.remove("--ttl-hours") {
        Some(raw) => raw
            .parse::<i64>()
            .map_err(|_| format!("--ttl-hours must be an integer; {USAGE}"))?,
        None => 8,
    };
    access::validate_operator_token_params(name, &scopes, ttl_hours)?;
    Ok((
        flags.remove("--config"),
        ConfigCommand::Db(DbCommand::Operator(OperatorCommand::MintOperatorToken {
            issuer: issuer.clone(),
            subject: subject.clone(),
            name: name.clone(),
            scopes,
            ttl_hours,
        })),
    ))
}

/// `app-ensure <app> <display_name> <public|protected> [--header-policy file.json]`
fn parse_app_ensure(
    args: &[String],
    initial_config: Option<String>,
) -> Result<(Option<String>, ConfigCommand), String> {
    const USAGE: &str = "app-ensure <app> <display_name> <public|protected> [--header-policy file.json]";
    let (mut flags, pos) = parse_options(args, &["--config", "--header-policy"], initial_config)?;
    let [app, name, visibility] = pos.as_slice() else {
        return Err(USAGE.into());
    };
    let header_policy = match flags.remove("--header-policy") {
        Some(path) => {
            let text = std::fs::read_to_string(&path).map_err(|e| format!("cannot read {path}: {e}"))?;
            let value: Value = serde_json::from_str(&text).map_err(|e| format!("{path} is not JSON: {e}"))?;
            let Value::Object(map) = value else {
                return Err(format!(
                    "{path} must hold a JSON object of header names to values"
                ));
            };
            Some(map)
        }
        None => None::<Map<String, Value>>,
    };
    access::validate_app_fields(app, name, visibility, header_policy.as_ref())?;
    Ok((
        flags.remove("--config"),
        ConfigCommand::Db(DbCommand::Operator(OperatorCommand::AppEnsure {
            app: app.clone(),
            display_name: name.clone(),
            visibility: visibility.clone(),
            header_policy,
        })),
    ))
}

/// `release-activate <app> <release> --expected-version N`
fn parse_release_activate(
    args: &[String],
    initial_config: Option<String>,
) -> Result<(Option<String>, ConfigCommand), String> {
    const USAGE: &str = "release-activate <app> <release> --expected-version N";
    let (mut flags, pos) = parse_options(args, &["--config", "--expected-version"], initial_config)?;
    let ([app, release], Some(expected)) = (pos.as_slice(), flags.remove("--expected-version")) else {
        return Err(USAGE.into());
    };
    if !kernel::id::is_valid_id(app) {
        return Err(kernel::id::ID_RULE.to_owned());
    }
    if !releases::valid_release_id(release) {
        return Err(format!("invalid release id; {USAGE}"));
    }
    let expected_version: i64 = expected
        .parse()
        .map_err(|_| format!("--expected-version must be an integer; {USAGE}"))?;
    if expected_version < 0 {
        return Err(format!("--expected-version must be nonnegative; {USAGE}"));
    }
    Ok((
        flags.remove("--config"),
        ConfigCommand::Db(DbCommand::Operator(OperatorCommand::ReleaseActivate {
            app: app.clone(),
            release: release.clone(),
            expected_version,
        })),
    ))
}

/// Tries before `release-stage` gives up while another upload holds the staging lock. The waits
/// double from 2 s, so the last try starts about 30 s after the first.
const STAGE_TRIES: u32 = 5;

/// Uploads run one at a time (`503 overloaded` otherwise). Every publish reaches the server
/// through this command, so it is the one place that waits and retries.
async fn stage_with_retry(kernel: &Kernel, app: &str, archive: &Path) -> Result<Value, String> {
    let mut attempt = 1;
    loop {
        match releases::stage_file(kernel, app, archive).await {
            Ok(staged) => return Ok(staged),
            Err(e) if e.code == Code::Overloaded && attempt < STAGE_TRIES => {
                let wait = Duration::from_secs(1 << attempt);
                eprintln!(
                    "release-stage: another release upload is in progress; try {attempt} of {STAGE_TRIES} failed, retrying in {}s",
                    wait.as_secs()
                );
                tokio::time::sleep(wait).await;
                attempt += 1;
            }
            Err(e) if e.code == Code::Overloaded => {
                return Err(format!(
                    "release rejected: another release upload was still in progress after {STAGE_TRIES} tries; publish again when it finishes"
                ));
            }
            Err(e) => return Err(api("release rejected", e)),
        }
    }
}

fn api(what: &str, e: ApiError) -> String {
    match e.message {
        Some(m) => format!("{what}: {}: {m}", e.code.as_str()),
        None => format!("{what}: {}", e.code.as_str()),
    }
}

#[cfg(test)]
#[path = "cli_tests.rs"]
mod tests;
