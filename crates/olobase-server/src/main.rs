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
//!     olobase dump             all entities as N-Quads on stdout, for a full rebuild

use std::process::ExitCode;

use olobase_server::config::Config;
use tracing_subscriber::EnvFilter;

const USAGE: &str = "usage: olobase [sync | sync-reset <seq> | dump]";

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,sqlx=warn")),
        )
        .with_writer(std::io::stderr)
        .init();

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
