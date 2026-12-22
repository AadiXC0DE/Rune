//! Telling whether a `sed` or `awk` command only prints.
//!
//! Both take a program of their own, and that program can write files and start
//! commands: `sed 'w out'`, `sed 's/x/id/e'`, `awk '{print > "out"}'`,
//! `awk 'BEGIN{system("id")}'`. So the program is read here. What this reader
//! does not know, or two versions of the tool read differently, is not vouched
//! for, which leaves the command to whoever judges any other.

use crate::command_line::Word;

/// A `sed` command whose script only prints or edits lines.
#[derive(Debug)]
pub(crate) struct Sed {
    /// Whether it writes the result back to its files.
    pub(crate) in_place: bool,
    /// The files it names.
    pub(crate) files: Vec<Word>,
}

/// Reads the arguments of `sed`, or returns `None` when it may do more than
/// print or edit its files.
pub(crate) fn sed(arguments: &[Word]) -> Option<Sed> {
    // On these systems `-i` takes the word after it, which elsewhere is the script.
    let suffix_apart = cfg!(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ));
    let mut in_place = false;
    let mut scripts: Vec<&str> = Vec::new();
    let mut operands: Vec<&Word> = Vec::new();
    let mut options = true;
    let mut words = arguments.iter();
    while let Some(word) = words.next() {
        let text = word.text.as_str();
        // A pattern could turn into a file named like an option.
        if word.shape.expands || (word.shape.pattern && options && !starts_plainly(text)) {
            return None;
        }
        if !options || !text.starts_with('-') || text == "-" {
            operands.push(word);
            continue;
        }
        match text {
            "--" => options = false,
            "--quiet" | "--silent" | "--regexp-extended" | "--separate" | "--null-data"
            | "--unbuffered" | "--posix" | "--sandbox" => {}
            "--in-place" => in_place = true,
            "--expression" => scripts.push(next_literal(&mut words)?),
            _ if text.starts_with("--") => scripts.push(text.strip_prefix("--expression=")?),
            _ => {
                for (at, letter) in text.char_indices().skip(1) {
                    let rest = text.get(at.saturating_add(1)..).unwrap_or_default();
                    match letter {
                        'n' | 'E' | 'r' | 's' | 'z' | 'u' => {}
                        'e' if rest.is_empty() => scripts.push(next_literal(&mut words)?),
                        'e' => {
                            scripts.push(rest);
                            break;
                        }
                        // Letters after it would be the ending of a backup.
                        'i' if rest.is_empty() => {
                            in_place = true;
                            if suffix_apart && !words.next()?.text.is_empty() {
                                return None;
                            }
                        }
                        _ => return None,
                    }
                }
            }
        }
    }
    if scripts.is_empty() {
        scripts.push(operands.first()?.text.as_str());
        operands.remove(0);
    }
    scripts
        .iter()
        .all(|script| sed_script_is_plain(script))
        .then(|| Sed {
            in_place,
            files: operands.into_iter().cloned().collect(),
        })
}

fn starts_plainly(text: &str) -> bool {
    !text.starts_with(['*', '?', '['])
}

fn next_literal<'a>(words: &mut std::slice::Iter<'a, Word>) -> Option<&'a str> {
    let word = words.next()?;
    (!word.shape.expands && !word.shape.pattern).then_some(word.text.as_str())
}

/// Whether a `sed` script holds only addresses and commands that print, delete,
/// replace or move text between its two buffers.
fn sed_script_is_plain(script: &str) -> bool {
    let mut reader = Script::new(script);
    loop {
        reader.skip(&[' ', '\t', ';', '\n', '{', '}']);
        if reader.peek().is_none() {
            return true;
        }
        if reader.sed_command().is_none() {
            return false;
        }
    }
}

/// A reader over a script. Each of its functions returns `None` where the
/// script is not plainly harmless.
struct Script {
    chars: Vec<char>,
    at: usize,
}

impl Script {
    fn new(text: &str) -> Self {
        Self {
            chars: text.chars().collect(),
            at: 0,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn ahead(&self, count: usize) -> Option<char> {
        self.chars.get(self.at.saturating_add(count)).copied()
    }

    fn next(&mut self) -> Option<char> {
        let character = self.peek()?;
        self.at = self.at.saturating_add(1);
        Some(character)
    }

    fn skip(&mut self, characters: &[char]) {
        while self
            .peek()
            .is_some_and(|character| characters.contains(&character))
        {
            self.at = self.at.saturating_add(1);
        }
    }

    fn digits(&mut self) {
        while self
            .peek()
            .is_some_and(|character| character.is_ascii_digit())
        {
            self.at = self.at.saturating_add(1);
        }
    }

    fn sed_command(&mut self) -> Option<()> {
        if self.sed_address()? {
            self.skip(&[' ', '\t']);
            if self.peek() == Some(',') {
                self.at = self.at.saturating_add(1);
                self.skip(&[' ', '\t']);
                if matches!(self.peek(), Some('+' | '~')) {
                    self.at = self.at.saturating_add(1);
                    self.digits();
                } else if !self.sed_address()? {
                    return None;
                }
            }
            self.skip(&[' ', '\t', '!']);
        }
        match self.next()? {
            '{' => return Some(()),
            '=' | 'd' | 'D' | 'g' | 'G' | 'h' | 'H' | 'n' | 'N' | 'p' | 'P' | 'x' | 'z' => {}
            'q' | 'Q' => {
                self.skip(&[' ']);
                self.digits();
            }
            's' => {
                self.sed_parts()?;
                // Not `e`, which runs the line, nor `w`, which writes a file.
                self.skip(&[
                    'g', 'p', 'i', 'I', 'm', 'M', '0', '1', '2', '3', '4', '5', '6', '7', '8', '9',
                ]);
            }
            'y' => self.sed_parts()?,
            _ => return None,
        }
        self.skip(&[' ', '\t']);
        matches!(self.peek(), None | Some(';' | '\n' | '}')).then_some(())
    }

    /// Reads one address, returning whether there was one.
    fn sed_address(&mut self) -> Option<bool> {
        match self.peek() {
            Some('$') => self.at = self.at.saturating_add(1),
            Some(digit) if digit.is_ascii_digit() => {
                self.digits();
                if self.peek() == Some('~') {
                    self.at = self.at.saturating_add(1);
                    self.digits();
                }
            }
            Some('/') => {
                self.at = self.at.saturating_add(1);
                self.sed_part('/', true)?;
                self.skip(&['I', 'M']);
            }
            _ => return Some(false),
        }
        Some(true)
    }

    /// Reads the two delimited parts of `s` or `y`.
    fn sed_parts(&mut self) -> Option<()> {
        let delimiter = self.next()?;
        if delimiter.is_alphanumeric() || delimiter.is_whitespace() || delimiter == '\\' {
            return None;
        }
        self.sed_part(delimiter, true)?;
        self.sed_part(delimiter, false)
    }

    /// Reads up to `delimiter`. A delimiter inside `[...]` ends the expression
    /// in one version of `sed` and not in another, so it is not vouched for.
    fn sed_part(&mut self, delimiter: char, expression: bool) -> Option<()> {
        loop {
            match self.next()? {
                '\n' => return None,
                '\\' => {
                    if self.next()? == '\n' {
                        return None;
                    }
                }
                '[' if expression => {
                    self.skip(&['^']);
                    if self.peek() == Some(']') {
                        self.at = self.at.saturating_add(1);
                    }
                    loop {
                        match self.next()? {
                            ']' => break,
                            '\\' | '\n' => return None,
                            character if character == delimiter => return None,
                            _ => {}
                        }
                    }
                }
                character if character == delimiter => return Some(()),
                _ => {}
            }
        }
    }
}

/// Whether an `awk` command only prints: its program starts no command, opens
/// no other file and sends its output nowhere else.
pub(crate) fn awk_only_prints(arguments: &[Word]) -> bool {
    awk_program(arguments).is_some_and(|program| awk_program_is_plain(program).is_some())
}

/// Finds the program among the arguments of `awk`.
fn awk_program(arguments: &[Word]) -> Option<&str> {
    if arguments.iter().any(|word| word.shape.expands) {
        return None;
    }
    let mut words = arguments.iter();
    let program = loop {
        let word = words.next()?;
        match word.text.as_str() {
            "--" => break words.next()?,
            "-F" | "-v" => {
                words.next()?;
            }
            text if text.starts_with("-F") || text.starts_with("-v") => {}
            text if text.starts_with('-') => return None,
            _ => break word,
        }
    };
    // One version of awk opens these as network connections.
    if program.shape.pattern || words.any(|word| word.text.starts_with("/inet")) {
        return None;
    }
    Some(&program.text)
}

/// What stands before a `/`, which decides whether it divides or opens an
/// expression.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Before {
    /// Something with a value: it divides.
    Value,
    /// Something that wants a value: it opens an expression.
    Open,
    /// Either, depending on more than this reader follows.
    Unclear,
}

/// Words of `awk` that are followed by a value rather than being one.
const AWK_KEYWORDS: &[&str] = &[
    "print", "printf", "return", "in", "else", "do", "exit", "delete", "case",
];

/// Reads an `awk` program, returning `None` unless it plainly only prints.
fn awk_program_is_plain(program: &str) -> Option<()> {
    if program.contains("system") || program.contains("getline") {
        return None;
    }
    let mut reader = Script::new(program);
    let mut before = Before::Open;
    let mut depth = 0_usize;
    // The depth of the parentheses a `print` statement stands in.
    let mut printing: Option<usize> = None;
    while let Some(character) = reader.next() {
        match character {
            ' ' | '\t' | '\r' => {}
            '\\' if reader.peek() == Some('\n') => {
                reader.next();
            }
            // A newline may continue the statement, so `printing` stays.
            '\n' => before = Before::Open,
            ';' | '{' | '}' => {
                printing = None;
                before = Before::Open;
            }
            '"' => {
                loop {
                    match reader.next()? {
                        '"' => break,
                        '\\' => {
                            reader.next()?;
                        }
                        '\n' => return None,
                        _ => {}
                    }
                }
                before = Before::Value;
            }
            '/' => {
                before = match before {
                    Before::Value => Before::Unclear,
                    Before::Unclear => return None,
                    Before::Open => {
                        reader.sed_part('/', true)?;
                        Before::Value
                    }
                };
            }
            '(' => {
                depth = depth.saturating_add(1);
                before = Before::Open;
            }
            ')' => {
                depth = depth.checked_sub(1)?;
                before = Before::Unclear;
            }
            '|' => {
                // One bar is a pipe to or from a command.
                if reader.peek() != Some('|') {
                    return None;
                }
                reader.next();
                before = Before::Open;
            }
            '>' => {
                // Not in parentheses of its own, it sends a print to a file.
                if printing.is_some_and(|start| depth <= start) {
                    return None;
                }
                before = Before::Unclear;
            }
            ',' | '!' | '~' | '&' | '=' | '?' | ':' | '[' => before = Before::Open,
            '+' | '-' | '*' | '%' | '^' | '<' => before = Before::Unclear,
            ']' => before = Before::Value,
            '$' => before = Before::Unclear,
            letter if letter.is_ascii_alphanumeric() || letter == '_' || letter == '.' => {
                let mut word = String::from(letter);
                while let Some(next) = reader.ahead(0)
                    && (next.is_ascii_alphanumeric() || next == '_' || next == '.')
                {
                    word.push(next);
                    reader.next();
                }
                if word == "print" || word == "printf" {
                    printing = Some(depth);
                }
                before = if AWK_KEYWORDS.contains(&word.as_str()) {
                    Before::Open
                } else if word == "length" {
                    // It may stand without its parentheses.
                    Before::Unclear
                } else {
                    Before::Value
                };
            }
            // A comment, a directive, or something this reader does not know.
            _ => return None,
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command_line::split;

    fn arguments(line: &str) -> Vec<Word> {
        let commands = split(line);
        assert_eq!(commands.len(), 1, "{line}");
        commands[0].shaped().split_off(1)
    }

    #[test]
    fn a_sed_script_that_only_prints_is_told_from_one_that_writes_or_runs() {
        for line in [
            "sed -n 1p a.txt",
            "sed -n '10,20p' a.txt b.txt",
            "sed -n '/start/,/end/p' a.txt",
            "sed -ne '$p' a.txt",
            "sed -n '1~2p;5q' a.txt",
            "sed 's/a/b/g' a.txt",
            "sed -E 's#(a|b)[^/]+#\\1#gI; /^$/d' a.txt",
            "sed -e 's/a/b/' -e '3,+2{s/x/y/;p}' a.txt",
            "sed --expression='s/a/b/' a.txt",
            "sed 's/[^]a]/x/' a.txt",
            "sed 'y/abc/xyz/' a.txt",
            "sed -n '/a/!p' src/*.txt",
        ] {
            let read = sed(&arguments(line));
            assert!(read.is_some_and(|read| !read.in_place), "{line}");
        }
        for line in [
            "sed 'w out' a.txt",
            "sed -n '/a/w out' a.txt",
            "sed 's/a/b/w out' a.txt",
            "sed 's/a/id/e' a.txt",
            "sed '1e id' a.txt",
            "sed -n '1,3p;W out' a.txt",
            "sed 'r /etc/passwd' a.txt",
            "sed '1a text' a.txt",
            "sed -f script a.txt",
            "sed -i.bak s/a/b/ a.txt",
            "sed -ie s/a/b/ a.txt",
            "sed --in-place=.bak s/a/b/ a.txt",
            "sed \"s/a/$B/\" a.txt",
            "sed -n $'1w out' a.txt",
            // Where the expression ends depends on the version of sed.
            "sed 's/[/]w out/x/' a.txt",
            "sed 's/[\\/]w out/x/' a.txt",
            // The pattern could name a file called `-i.txt`.
            "sed -n 1p *.txt",
            "sed 's/a/b' a.txt",
            "sed -n '1p\nw out' a.txt",
            "sed 'sxaxbxw out' a.txt",
            "sed -s",
        ] {
            assert!(sed(&arguments(line)).is_none(), "{line}");
        }
    }

    #[test]
    fn sed_in_place_names_the_files_it_writes() {
        let line = if cfg!(target_os = "macos") {
            "sed -i '' -E 's/a/b/' a.txt b.txt"
        } else {
            "sed -i -E 's/a/b/' a.txt b.txt"
        };
        let read = sed(&arguments(line)).expect("read");
        assert!(read.in_place);
        let files: Vec<&str> = read.files.iter().map(|file| file.text.as_str()).collect();
        assert_eq!(files, ["a.txt", "b.txt"]);
    }

    #[test]
    fn an_awk_program_that_only_prints_is_told_from_one_that_writes_or_runs() {
        for line in [
            "awk '{print}' a.txt",
            "awk '{print $1, $NF}' a.txt",
            "awk -F: '{print $1}' a.txt",
            "awk -F '|' '$3 > 5 {print $1}' a.txt",
            "awk -v n=3 'NR==n' a.txt",
            "awk '/foo|bar/ {c++} END {print c}' a.txt",
            "awk 'NR>=10 && NR<=20' a.txt",
            "awk '{s+=$1} END {print s/NR}' a.txt",
            "awk '{print ($1 > 5 ? \"big\" : \"small\")}' a.txt",
            "awk '!seen[$0]++' a.txt",
            "awk 'BEGIN{printf \"%s | %s > x\\n\", 1, 2}'",
            "awk '$1 ~ /a[^b]/ || $2 == \"x\"' src/*.txt",
        ] {
            assert!(awk_only_prints(&arguments(line)), "{line}");
        }
        for line in [
            "awk 'BEGIN{system(\"id\")}'",
            "awk '{print > \"out\"}' a.txt",
            "awk '{print >> \"out\"}' a.txt",
            "awk '{print $1 > \"out\"}' a.txt",
            "awk '{print($1) > \"out\"}' a.txt",
            "awk '{if (1) print $1 > $2}' a.txt",
            "awk '{print $1,\n$2 > \"out\"}' a.txt",
            "awk '{print $1 \\\n> \"out\"}' a.txt",
            "awk '{print | \"sh\"}' a.txt",
            "awk '{\"id\" | getline x; print x}' a.txt",
            "awk '{print |& \"sh\"}' a.txt",
            "awk 'BEGIN{while ((getline l < \"/etc/passwd\") > 0) print l}'",
            "awk -f prog.awk a.txt",
            "awk -i inplace '{print}' a.txt",
            "awk '@load \"x\"; {print}' a.txt",
            "awk \"{print $HOME}\" a.txt",
            "awk '{print}' /inet/tcp/0/example.com/80",
            // Quotes and slashes placed to hide the redirection from a reader
            // that takes the slash for a division, or the other way round.
            "awk '{if(1)/\"/;print>\"f\";x=/\"/}' a.txt",
            "awk '{x++ / 2;print > \"f\" / 1}' a.txt",
            "awk '{if(1)/#/;print > \"f\"}' a.txt",
            "awk",
        ] {
            assert!(!awk_only_prints(&arguments(line)), "{line}");
        }
    }
}
