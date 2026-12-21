//! Tiny CLI over a file-backed bough-db database.
//!
//! Usage:
//!   cargo run --example demo -- <path> put <key> <value>
//!   cargo run --example demo -- <path> get <key>

use std::env;
use std::process::ExitCode;

use bough_db::{Db, FileDevice};

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.len() < 3 {
        eprintln!("usage: demo <path> put <key> <value> | demo <path> get <key>");
        return ExitCode::from(2);
    }
    let path = &args[0];
    let op = args[1].as_str();
    let dev = match FileDevice::open(path) {
        Ok(dev) => dev,
        Err(err) => {
            eprintln!("open {path}: {err}");
            return ExitCode::FAILURE;
        }
    };
    let mut db = match Db::open(dev) {
        Ok(db) => db,
        Err(err) => {
            eprintln!("open database: {err}");
            return ExitCode::FAILURE;
        }
    };
    let key: u64 = match args[2].parse() {
        Ok(key) => key,
        Err(_) => {
            eprintln!("key must be an unsigned integer");
            return ExitCode::from(2);
        }
    };
    match op {
        "get" => match db.get(key) {
            Ok(Some(value)) => {
                println!("{key} => {value}");
                ExitCode::SUCCESS
            }
            Ok(None) => {
                println!("{key} => (absent)");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("get: {err}");
                ExitCode::FAILURE
            }
        },
        "put" => {
            let value: u64 = match args.get(3).and_then(|v| v.parse().ok()) {
                Some(value) => value,
                None => {
                    eprintln!("put needs an unsigned integer value");
                    return ExitCode::from(2);
                }
            };
            let old = match db.insert(key, value) {
                Ok(old) => old,
                Err(err) => {
                    eprintln!("insert: {err}");
                    return ExitCode::FAILURE;
                }
            };
            match db.commit() {
                Ok(generation) => {
                    match old {
                        Some(previous) => {
                            println!("{key}: {previous} -> {value} (generation {generation})")
                        }
                        None => println!("{key}: inserted {value} (generation {generation})"),
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("commit: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        other => {
            eprintln!("unknown command `{other}`");
            ExitCode::from(2)
        }
    }
}
