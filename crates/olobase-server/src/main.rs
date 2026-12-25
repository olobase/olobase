//! `olobase`: the Olobase server binary.
//!
//! Configuration comes from environment variables (see `config.rs`):
//!
//!     DATABASE_URL=postgres://olobase:olobase@127.0.0.1:55432/olobase \
//!     OLOBASE_TOKENS=ayse=change-me-0123456789 \
//!     cargo run -p olobase-server
//!
//! Commands:
//!
//!     olobase                  API server (+ sync worker if OLOBASE_QLEVER_TOKEN is set)
//!     olobase sync             sync worker only, no HTTP
//!     olobase sync-reset <seq> set the QLever position (0 = replay everything)
//!     olobase search-reset     empty the search engine's index and refill it from PostgreSQL
//!     olobase dump             all entities as N-Quads on stdout, for a full rebuild
//!     olobase admin-password   reads a password, prints its hash for OLOBASE_ADMIN_PASSWORD_HASH
//!     olobase new-token <name> prints a new static token and its OLOBASE_TOKENS entry

use std::process::ExitCode;

use olobase_server::config::Config;
use tracing_subscriber::EnvFilter;

const USAGE: &str = "usage: olobase [sync | sync-reset <seq> | search-reset | dump | admin-password | new-token <name>]";
const MIN_PASSWORD: usize = 12;

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,sqlx=warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    // Needs no configuration: run before it is read.
    let first: Vec<String> = std::env::args().skip(1).take(3).collect();
    match first
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["admin-password"] => return admin_password(),
        ["new-token", name] => return new_token(name),
        ["new-token", ..] => {
            eprintln!("usage: olobase new-token <name>");
            return ExitCode::FAILURE;
        }
        _ => {}
    }

    let config = match Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("configuration error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        [] | ["serve"] => olobase_server::run(config).await,
        ["sync"] => sync_only(config).await,
        ["sync-reset", seq] => match seq.parse::<i64>() {
            Ok(seq) if seq >= 0 => sync_reset(config, seq).await,
            _ => {
                eprintln!("{USAGE}");
                return ExitCode::FAILURE;
            }
        },
        ["search-reset"] => search_reset(config).await,
        ["dump"] => dump(config).await,
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!(error = %e, "olobase stopped");
            ExitCode::FAILURE
        }
    }
}

type Res = Result<(), Box<dyn std::error::Error>>;

async fn sync_only(config: Config) -> Res {
    let pool = olobase_server::connect(&config).await?;
    if !olobase_server::spawn_sync(&pool, &config) {
        return Err("OLOBASE_QLEVER_URL and OLOBASE_QLEVER_TOKEN are required".into());
    }
    tracing::info!("QLever sync worker started");
    tokio::signal::ctrl_c().await?;
    Ok(())
}

async fn sync_reset(config: Config, seq: i64) -> Res {
    let pool = olobase_server::connect(&config).await?;
    olobase_server::sync::reset(&pool, seq).await?;
    eprintln!("QLever sync position set to {seq}");
    Ok(())
}

async fn search_reset(config: Config) -> Res {
    let pool = olobase_server::connect(&config).await?;
    let (_, indexer) = olobase_server::search_engine(&pool, &config);
    let Some(indexer) = indexer else {
        return Err("OLOBASE_SEARCH is `postgres`: there is no separate index to reset".into());
    };
    olobase_server::search_sync::reset(&pool, indexer.as_ref()).await?;
    eprintln!(
        "search index emptied; the search worker of a running server refills it from PostgreSQL"
    );
    Ok(())
}

async fn dump(config: Config) -> Res {
    let pool = olobase_server::connect(&config).await?;
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let seq = olobase_server::sync::dump(&pool, &config.base_iri, &mut out).await?;
    std::io::Write::flush(&mut out)?;
    eprintln!(
        "dump corresponds to change_log seq {seq}; after indexing it run: olobase sync-reset {seq}"
    );
    Ok(())
}

/// `olobase new-token <name>`: a random static token, shown once, and the
/// `OLOBASE_TOKENS` entry that stores only its SHA-256 digest.
fn new_token(name: &str) -> ExitCode {
    if name.is_empty() || name.contains([',', '=', ' ']) {
        eprintln!("the name may not be empty or contain `,`, `=` or spaces");
        return ExitCode::FAILURE;
    }
    let (token, hashed) = olobase_server::auth::new_static_token();
    println!("token:  {token}");
    println!("entry:  {name}={hashed}");
    eprintln!(
        "Give the token to the client (Authorization: Bearer <token>); it is not shown again.\n\
         Add the entry to OLOBASE_TOKENS (comma-separated) and restart olobase."
    );
    ExitCode::SUCCESS
}

/// `olobase admin-password`: reads a password (twice, hidden, on a terminal;
/// one line otherwise) and prints its argon2id hash.
fn admin_password() -> ExitCode {
    use std::io::{BufRead, IsTerminal, Write};
    let terminal = std::io::stdin().is_terminal();
    let read = |prompt: &str| -> std::io::Result<String> {
        if terminal {
            eprint!("{prompt}");
            std::io::stderr().flush()?;
            set_echo(false);
        }
        let mut line = String::new();
        let n = std::io::stdin().lock().read_line(&mut line);
        if terminal {
            set_echo(true);
            eprintln!();
        }
        n?;
        Ok(line.trim_end_matches(['\r', '\n']).to_owned())
    };
    let password = match read("Admin password: ") {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    if password.chars().count() < MIN_PASSWORD {
        eprintln!("the password must be at least {MIN_PASSWORD} characters");
        return ExitCode::FAILURE;
    }
    if terminal && read("Again: ").ok().as_deref() != Some(password.as_str()) {
        eprintln!("the passwords do not match");
        return ExitCode::FAILURE;
    }
    match olobase_server::auth::hash_password(&password) {
        Ok(hash) => {
            println!("{hash}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

/// Turns terminal echo off or on (Unix `stty`); without `stty` the password
/// is visible, but nothing fails.
fn set_echo(on: bool) {
    let _ = std::process::Command::new("stty")
        .arg(if on { "echo" } else { "-echo" })
        .stdin(std::process::Stdio::inherit())
        .status();
}
