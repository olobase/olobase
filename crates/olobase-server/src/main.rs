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
//!     olobase search status    the search index: engine, documents, entities, lag
//!     olobase search create    create the search index and its settings (if missing)
//!     olobase search reindex   empty the search index and fill it again from PostgreSQL
//!     olobase search reindex <id>…  index only these entities again (deleted ones are removed)
//!     olobase search dump      the whole index as a file for QLever's own indexer (on stdout)
//!     olobase search sync-reset <seq>  set the search worker's position, after loading a dump
//!     olobase search drop      delete the search index and the search worker's position
//!     olobase import <file>    loads many entities from an NDJSON file (`-`: standard input);
//!                              --dry-run only checks it, --online never locks out a server
//!     olobase dump             all entities as N-Quads on stdout, for a full rebuild
//!     olobase admin-password   reads a password, prints its hash for OLOBASE_ADMIN_PASSWORD_HASH
//!     olobase new-token <name> prints a new static token and its OLOBASE_TOKENS entry

use std::process::ExitCode;

use olobase_server::config::Config;
use olobase_server::import::{ImportError, Options};
use tracing_subscriber::EnvFilter;

const USAGE: &str = "usage: olobase [sync | sync-reset <seq> | search status|create|reindex [<id>…]|dump|sync-reset <seq>|drop | import [--dry-run] [--online] [--comment <text>] <file>|- | dump | admin-password | new-token <name>]";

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
        [
            "search",
            cmd @ ("status" | "create" | "reindex" | "dump" | "drop"),
        ] => search(config, cmd, &[]).await,
        ["search", "sync-reset", seq] if seq.parse::<i64>().is_ok_and(|n| n >= 0) => {
            search_sync_reset(config, seq.parse().unwrap_or(0)).await
        }
        ["search", "reindex", ids @ ..] => search(config, "reindex", ids).await,
        ["import", rest @ ..] => match import_options(rest) {
            Some((path, options)) => import(config, path, options).await,
            None => {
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

async fn search_sync_reset(config: Config, seq: i64) -> Res {
    let pool = olobase_server::connect(&config).await?;
    let (_, Some(indexer)) = olobase_server::search_engine(&pool, &config) else {
        return Err("OLOBASE_SEARCH is `postgres`: there is no separate index".into());
    };
    olobase_server::search_sync::set_position(&pool, indexer.as_ref(), seq).await?;
    eprintln!("position of the search worker set to {seq}");
    Ok(())
}

/// `olobase search …`: the same commands for every search engine.
async fn search(config: Config, cmd: &str, ids: &[&str]) -> Res {
    let ids = ids
        .iter()
        .map(|s| {
            s.parse::<olobase_core::EntityId>()
                .map_err(|_| format!("not an entity ID: {s}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    use olobase_server::search_sync;
    let pool = olobase_server::connect(&config).await?;
    let (_, indexer) = olobase_server::search_engine(&pool, &config);
    let Some(indexer) = indexer else {
        if cmd == "status" {
            println!("engine: postgres (searches PostgreSQL directly; no separate index)");
            return Ok(());
        }
        return Err("OLOBASE_SEARCH is `postgres`: there is no separate index".into());
    };
    let indexer = indexer.as_ref();
    match cmd {
        "status" => {
            let s = search_sync::status(&pool, indexer).await?;
            let documents = match s.documents {
                Some(n) => n.to_string(),
                None => "- (no index: run `olobase search create`)".into(),
            };
            let lag = match s.lag {
                Some(n) => n.to_string(),
                None => "- (never indexed)".into(),
            };
            println!("engine:    {}", s.describe);
            println!("documents: {documents}");
            println!("entities:  {} (not deleted, in PostgreSQL)", s.entities);
            println!("lag:       {lag}");
            if s.documents.map(|d| d as i64) != Some(s.entities) && s.lag == Some(0) {
                println!("documents and entities differ: run `olobase search reindex`");
            }
        }
        "create" => {
            search_sync::create(&pool, indexer).await?;
            eprintln!(
                "{} is ready; a running server's search worker fills it",
                indexer.describe()
            );
        }
        "reindex" if !ids.is_empty() => {
            let r =
                search_sync::index_entities(&pool, indexer, &config.type_property, &ids).await?;
            let list = |v: &[olobase_core::EntityId]| {
                v.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            if !r.upserted.is_empty() {
                eprintln!("indexed: {}", list(&r.upserted));
            }
            if !r.removed.is_empty() {
                eprintln!(
                    "deleted entities, removed from the index: {}",
                    list(&r.removed)
                );
            }
            if !r.unknown.is_empty() {
                return Err(format!("no such entity: {}", list(&r.unknown)).into());
            }
        }
        "reindex" => {
            eprintln!("reindexing {} from PostgreSQL …", indexer.describe());
            search_sync::reindex(&pool, indexer, &config.type_property, |n| {
                eprintln!("  {n} changes applied");
            })
            .await?;
            let s = search_sync::status(&pool, indexer).await?;
            eprintln!(
                "done: {} documents, {} entities",
                s.documents.unwrap_or(0),
                s.entities
            );
        }
        "dump" => {
            let mut out = std::io::BufWriter::new(std::io::stdout().lock());
            let seq = search_sync::dump(&pool, indexer, &config.type_property, &mut out).await?;
            std::io::Write::flush(&mut out)?;
            let Some(seq) = seq else {
                let engine = config.search.engine();
                return Err(
                    format!("{engine} has no bulk loader; use `olobase search reindex`").into(),
                );
            };
            eprintln!(
                "dump corresponds to change_log seq {seq}; after indexing it run: olobase search sync-reset {seq}"
            );
        }
        "drop" => {
            search_sync::drop(&pool, indexer).await?;
            eprintln!(
                "{} deleted; servers still configured for it stop indexing until restarted",
                indexer.describe()
            );
        }
        _ => unreachable!("matched above"),
    }
    Ok(())
}

/// The file and the options of `olobase import`.
fn import_options<'a>(args: &[&'a str]) -> Option<(&'a str, Options)> {
    let mut options = Options::default();
    let mut path = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match *arg {
            "--dry-run" => options.dry_run = true,
            "--online" => options.online = true,
            "--comment" => options.comment = Some((*args.next()?).to_owned()),
            file if path.is_none() && (file == "-" || !file.starts_with('-')) => path = Some(file),
            _ => return None,
        }
    }
    Some((path?, options))
}

async fn import(config: Config, path: &str, options: Options) -> Res {
    let file = olobase_server::import::open(path).map_err(|e| format!("{path}: {e}"))?;
    let pool = olobase_server::connect(&config).await?;
    let started = std::time::Instant::now();
    let mut progress = |line: String| eprintln!("{line}");
    let done = olobase_server::import::run(&pool, &config, &file, &options, &mut progress).await;
    let s = match done {
        Ok(summary) => summary,
        Err(ImportError::Invalid(problems)) => {
            eprintln!("{problems}");
            return Err("the file has problems".into());
        }
        Err(e) => return Err(e.into()),
    };
    if !s.created_properties.is_empty() {
        let keys = s.created_properties.join(", ");
        eprintln!("properties created for new keys: {keys}");
    }
    let verb = if options.dry_run { "valid" } else { "imported" };
    eprintln!(
        "{verb}: {} items, {} properties, {} schemas ({:.1} s)",
        s.items,
        s.properties,
        s.schemas,
        started.elapsed().as_secs_f64()
    );
    if !options.dry_run {
        eprintln!("SPARQL and the search index follow while a server is running");
    }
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
    if password.chars().count() < olobase_server::auth::MIN_PASSWORD {
        eprintln!(
            "the password must be at least {} characters",
            olobase_server::auth::MIN_PASSWORD
        );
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
