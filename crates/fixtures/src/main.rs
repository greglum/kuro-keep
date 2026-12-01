//! `fixtures`: local protocol doubles for development and tests. Never used in production.
//!
//! Each provider is a module with an `async fn run(args: &[String]) -> Result<(), String>`
//! and a subcommand below.

mod mcp;
mod model;
mod oidc;
mod openai;
mod serve;
mod stores;
mod vendors;

fn usage() -> ! {
    eprintln!("usage: fixtures <oidc|model|mcp|openai|vendors|stores> [flags]");
    std::process::exit(2)
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((command, rest)) = args.split_first() else {
        usage()
    };
    let result = match command.as_str() {
        "oidc" => oidc::run(rest).await,
        "model" => model::run(rest).await,
        "mcp" => mcp::run(rest).await,
        "openai" => openai::run(rest).await,
        "vendors" => vendors::run(rest).await,
        "stores" => stores::run(rest).await,
        _ => usage(),
    };
    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}
