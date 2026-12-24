//! Reads an entity document (JSON) from a file or stdin, parses it, runs the
//! structural validation and prints the canonical JSON, or the errors in the
//! same shape as the API's 422 response.
//!
//!     cargo run -q --example check -- doc.json
//!     echo '{"kind":"item"}' | cargo run -q --example check

use std::io::Read;
use std::process::ExitCode;

use olobase_core::{EntityDoc, ValidationConfig, check_structure};

fn main() -> ExitCode {
    let mut input = String::new();
    let read = match std::env::args().nth(1) {
        Some(path) => std::fs::read_to_string(path).map(|s| input = s),
        None => std::io::stdin().read_to_string(&mut input).map(|_| ()),
    };
    if let Err(e) = read {
        eprintln!("cannot read input: {e}");
        return ExitCode::FAILURE;
    }

    match serde_json::from_str::<EntityDoc>(&input) {
        Ok(doc) => {
            let violations = check_structure(&doc, &ValidationConfig::default());
            if violations.is_empty() {
                println!("{}", serde_json::to_string_pretty(&doc).unwrap());
                eprintln!("✓ valid ({} statement groups)", doc.statements.len());
                ExitCode::SUCCESS
            } else {
                let count = match violations.len() {
                    1 => "1 validation error".to_string(),
                    n => format!("{n} validation errors"),
                };
                let body = serde_json::json!({ "error": {
                    "code": "validation_failed",
                    "message": format!("document has {count}"),
                    "violations": violations,
                } });
                println!("{}", serde_json::to_string_pretty(&body).unwrap());
                eprintln!("✗ {count}");
                ExitCode::FAILURE
            }
        }
        Err(e) => {
            eprintln!("✗ {e}");
            ExitCode::FAILURE
        }
    }
}
