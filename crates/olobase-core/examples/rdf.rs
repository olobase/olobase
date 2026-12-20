//! Prints the RDF of an entity (JSON with `id` and `rev`) from a file or stdin.
//!
//!     cargo run -q --example rdf -- entity.json            # Turtle
//!     cargo run -q --example rdf -- entity.json ntriples
//!     cargo run -q --example rdf -- entity.json nquads

use std::io::Read;
use std::process::ExitCode;

use olobase_core::Entity;
use olobase_core::rdf::{RdfContext, entity_triples, to_nquads, to_ntriples, to_turtle};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut input = String::new();
    let read = match args.first().filter(|a| a.as_str() != "-") {
        Some(path) => std::fs::read_to_string(path).map(|s| input = s),
        None => std::io::stdin().read_to_string(&mut input).map(|_| ()),
    };
    if let Err(e) = read {
        eprintln!("cannot read input: {e}");
        return ExitCode::FAILURE;
    }
    let entity: Entity = match serde_json::from_str(&input) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("✗ {e}");
            return ExitCode::FAILURE;
        }
    };
    let ctx = RdfContext::new("https://data.example.org");
    let triples = entity_triples(&entity, &ctx);
    let out = match args.get(1).map(String::as_str) {
        Some("ntriples") => to_ntriples(&triples),
        Some("nquads") => to_nquads(&triples, &ctx.ns.entity_iri(entity.id)),
        _ => to_turtle(&triples, &ctx.ns),
    };
    print!("{out}");
    ExitCode::SUCCESS
}
