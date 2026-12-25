//! The command line.

pub const HELP: &str = "\
Reads the nightly dump of a metering statoin.

usage: dump COMMAND [FILE]

Without a file the dump is read from standard input.

commands:
  total    what each meter counted from its first to its last reading
  list     every reading, by meter and time
  help     this text
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Total,
    List,
    Help,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Args {
    pub command: Command,
    pub file: Option<String>,
}

/// Reads the words after the name of the program.
pub fn parse(words: &[String]) -> Result<Args, String> {
    let mut command = None;
    let mut file = None;
    for word in words {
        if word == "--help" || word == "-h" {
            return Ok(Args { command: Command::Help, file: None });
        }
        if word.starts_with("--") {
            return Err(format!("there is no option {word}"));
        }
        if command.is_none() {
            command = Some(match word.as_str() {
                "total" => Command::Total,
                "list" => Command::List,
                "help" => Command::Help,
                other => return Err(format!("there is no command {other}, see dump help")),
            });
        } else if file.is_none() {
            file = Some(word.clone());
        } else {
            return Err(format!("only one file at a time, not {word} as well"));
        }
    }
    match command {
        Some(command) => Ok(Args { command, file }),
        None => Err("say what to do, see dump help".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn a_command_and_a_file() {
        let args = parse(&words("total north.txt")).unwrap();
        assert_eq!(args, Args { command: Command::Total, file: Some("north.txt".into()) });
    }

    #[test]
    fn what_makes_no_sense_is_named() {
        assert!(parse(&words("totals")).unwrap_err().contains("totals"));
        assert!(parse(&words("total --all")).unwrap_err().contains("--all"));
        assert!(parse(&words("total a b")).unwrap_err().contains("b as well"));
        assert!(parse(&[]).is_err());
    }
}
