use std::io::Read;
use std::process::ExitCode;

use dump::args::{self, Command};
use dump::{parse, report, summary};

fn read_input(file: Option<&str>) -> Result<String, String> {
    match file {
        Some(path) => std::fs::read_to_string(path).map_err(|error| format!("{path}: {error}")),
        None => {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .map_err(|error| format!("standard input: {error}"))?;
            Ok(text)
        }
    }
}

fn run() -> Result<(), String> {
    let words: Vec<String> = std::env::args().skip(1).collect();
    let args = args::parse(&words)?;
    let text = match args.command {
        Command::Help => {
            print!("{}", args::HELP);
            return Ok(());
        }
        _ => read_input(args.file.as_deref())?,
    };
    let dump = parse::parse_dump(&text);
    match args.command {
        Command::Total => {
            let totals = summary::totals(&dump.readings);
            print!("{}", report::totals(&totals, dump.rejected.len()));
        }
        Command::List => print!("{}", report::list(&dump.readings)),
        Command::Help => unreachable!("handled above"),
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("dump: {message}");
            ExitCode::FAILURE
        }
    }
}
