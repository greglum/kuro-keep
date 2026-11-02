//! Operator commands. Each prints a one-line result; failures exit nonzero.
//!
//! The app and release commands call the same functions as the admin API and are audited with
//! no principal and `"source": "cli"`. They are trusted without a session because only root on
//! the host, reached through the scoped SSM deployer role, can exec into the container
//! (docs/ARCHITECTURE.md, "Operator CLI").

use std::{path::Path, time::Duration};

use kernel::{ApiError, Code, Kernel, secret::SecretRef};
use serde_json::{Map, Value};

pub async fn run(kernel: &Kernel, command: &str, args: &[String]) -> Result<(), String> {
    match (command, args) {
        ("bootstrap-operator", [issuer, subject]) => {
            let id = access::bootstrap_operator(kernel, issuer, subject).await?;
            println!("operator {id}");
        }
        ("backup", [out]) => {
            let dir = releases::backup::backup(kernel, Path::new(out)).await?;
            println!("recovery set {}", dir.display());
        }
        ("load-corpus", [resource, spec, writer]) => {
            let writer = SecretRef::try_from(writer.clone())?;
            println!(
                "{}",
                resources::load_corpus(kernel, resource, Path::new(spec), &writer).await?
            );
        }
        ("app-ensure", _) => app_ensure(kernel, args).await?,
        ("release-stage", [app, archive]) => {
            let staged = stage_with_retry(kernel, app, Path::new(archive)).await?;
            println!("{staged}");
        }
        ("release-activate", _) => release_activate(kernel, args).await?,
        ("release-status", [app]) => {
            println!(
                "{}",
                releases::status(kernel, app)
                    .await
                    .map_err(|e| api("status", e))?
            );
        }
        _ => return Err(format!("unknown command or arguments: {command}")),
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

/// `app-ensure <app> <display_name> <public|protected> [--header-policy file.json]`
async fn app_ensure(kernel: &Kernel, args: &[String]) -> Result<(), String> {
    const USAGE: &str = "app-ensure <app> <display_name> <public|protected> [--header-policy file.json]";
    let (policy, rest) = split_flag(args, "--header-policy")?;
    let [app, name, visibility] = rest.as_slice() else {
        return Err(USAGE.into());
    };
    let header_policy = match policy {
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
    let done = access::ensure_app(kernel, app, name, visibility, header_policy)
        .await
        .map_err(|e| api("app-ensure", e))?;
    println!("app {app} {done}");
    Ok(())
}

/// `release-activate <app> <release> --expected-version N`
async fn release_activate(kernel: &Kernel, args: &[String]) -> Result<(), String> {
    const USAGE: &str = "release-activate <app> <release> --expected-version N";
    let (expected, rest) = split_flag(args, "--expected-version")?;
    let ([app, release], Some(expected)) = (rest.as_slice(), expected) else {
        return Err(USAGE.into());
    };
    let expected: i64 = expected
        .parse()
        .map_err(|_| format!("--expected-version must be an integer; {USAGE}"))?;
    let version = releases::activate(kernel, app, release, expected)
        .await
        .map_err(|e| api("activation refused", e))?;
    println!(
        "{}",
        serde_json::json!({"app": app, "active_release": release, "release_version": version})
    );
    Ok(())
}

/// Remove `flag <value>` from `args`. A flag given twice or without a value is an error.
pub(crate) fn split_flag(args: &[String], flag: &str) -> Result<(Option<String>, Vec<String>), String> {
    let mut value = None;
    let mut rest = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == flag {
            let v = it.next().ok_or_else(|| format!("{flag} needs a value"))?;
            if value.replace(v.clone()).is_some() {
                return Err(format!("{flag} given twice"));
            }
        } else {
            rest.push(a.clone());
        }
    }
    Ok((value, rest))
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
