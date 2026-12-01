//! Checks an IR read from a JSON file (the output of `anabasis extract`),
//! as `anabasis check --format json` would, on everystate. The field test
//! (`docs/field-test/`) uses it to check IRs it transformed on purpose, such
//! as one entity with the processes that only havoc it left out. Such a
//! check is a diagnostic, not a verdict: leaving a process out drops
//! behaviours, which the contract forbids in `anabasis check`.
//!
//! ```sh
//! cargo run --release --example check_ir -- ir.json [instances]
//! ```

use std::process::ExitCode;

use anabasis::check::{self, Checker, Options};
use anabasis::ir::Ir;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(path) = args.first() else {
        eprintln!("usage: check_ir <ir.json> [instances]");
        return ExitCode::from(2);
    };
    let instances = match args.get(1).map(|n| n.parse::<u32>()) {
        None => check::DEFAULT_INSTANCES,
        Some(Ok(n)) if n > 0 => n,
        Some(_) => {
            eprintln!("instances must be a positive integer");
            return ExitCode::from(2);
        }
    };
    let ir: Ir = match std::fs::read_to_string(path)
        .map_err(|e| e.to_string())
        .and_then(|text| serde_json::from_str(&text).map_err(|e| e.to_string()))
    {
        Ok(ir) => ir,
        Err(e) => {
            eprintln!("{path}: {e}");
            return ExitCode::from(2);
        }
    };
    let opts = Options {
        checker: Checker::everystate(),
        instances,
        values: check::DEFAULT_VALUES,
        rows: check::DEFAULT_ROWS,
        symmetry: check::DEFAULT_SYMMETRY,
        budget: check::Budget::default(),
        out: None,
    };
    match check::check(&ir, &opts) {
        Ok(report) => {
            match serde_json::to_string_pretty(&report) {
                Ok(json) => println!("{json}"),
                Err(e) => {
                    eprintln!("cannot serialize the report: {e}");
                    return ExitCode::from(2);
                }
            }
            if report.violated() {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(e) => {
            eprintln!("{e:?}");
            ExitCode::from(2)
        }
    }
}
