//! Tools defined by a program.
//!
//! A command tool is a program named in a definition. Its arguments reach it on
//! standard input as one JSON document, and what it prints on standard output
//! is its result. It runs through the same sandbox and command environment as
//! the `shell` tool, so a definition adds a tool without adding a way around
//! either.
//!
//! A definition is a TOML table:
//!
//! ```toml
//! description = "Count the words in a file."
//! command = ["python3", "tools/count.py"]
//! parameters = { type = "object", properties = { path = { type = "string" } }, required = ["path"] }
//! read_only = true
//! timeout = 30
//! ```

use std::io::Read as _;
use std::time::Duration;

use camino::{Utf8Path, Utf8PathBuf};
use rune_context::mcp::schema::check_arguments;
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_exec::session::{Input, Leftovers, Process, SpawnOptions, Streams};
use serde::Deserialize;

use crate::contract::{Activity, ExecutionContext, MAX_DESCRIPTION_BYTES, Tool, ToolOutput};
use crate::workspace::{FileLimits, head_and_tail_split};

/// Longest tool name, in bytes.
pub const MAX_NAME_BYTES: usize = 48;

/// Seconds a call may run when the definition names no timeout.
pub const DEFAULT_TIMEOUT_SECONDS: u64 = 60;

/// Longest timeout a definition may set, in seconds.
pub const MAX_TIMEOUT_SECONDS: u64 = 600;

/// Largest definition file read, in bytes.
pub const MAX_DEFINITION_BYTES: u64 = 64 * 1024;

/// Most definition files read from one directory.
pub const MAX_DEFINITION_FILES: usize = 128;

/// Prefix of every MCP server tool's name, which no command tool may take.
pub const MCP_PREFIX: &str = "mcp_";

/// Tools a host registers besides the built-ins.
const HOST_TOOLS: &[&str] = &["subagent", "mcp_call"];

/// How long the call waits for the program to take its arguments.
const INPUT_WINDOW: Duration = Duration::from_secs(5);

/// How long the call waits past the timeout for the stopped tree to be reaped.
const STOP_WINDOW: Duration = Duration::from_secs(5);

/// How long the readers may take to reach the end of output after an exit.
const DRAIN_WINDOW: Duration = Duration::from_millis(200);

/// Lines of standard error a failed call carries.
const STDERR_LINES: usize = 20;

/// Bytes read from the end of standard error to find those lines.
const STDERR_BYTES: usize = 2048;

/// One command tool, as defined.
#[derive(Clone, Debug, PartialEq)]
pub struct Definition {
    /// Name the model calls the tool by.
    pub name: String,
    /// Description advertised to the model.
    pub description: String,
    /// JSON Schema of the arguments object.
    pub parameters: serde_json::Value,
    /// Program and arguments, run without a shell.
    pub command: Vec<String>,
    /// Whether the tool only reads.
    pub read_only: bool,
    /// Seconds a call may run before its process tree is stopped.
    pub timeout_seconds: u64,
    /// Directory the program starts in, relative to the workspace.
    pub cwd: Option<Utf8PathBuf>,
    /// The file the definition was read from.
    pub source: Utf8PathBuf,
}

/// A definition as written, before it is checked.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    description: Option<String>,
    parameters: Option<toml::Value>,
    command: Option<Vec<String>>,
    read_only: Option<bool>,
    timeout: Option<i64>,
    cwd: Option<String>,
}

/// Why `name` cannot name a command tool, if it cannot.
///
/// A name is a lower-case letter followed by at most 47 lower-case letters,
/// digits or underscores.
#[must_use]
pub fn name_problem(name: &str) -> Option<String> {
    let mut bytes = name.bytes();
    let first_ok = bytes.next().is_some_and(|byte| byte.is_ascii_lowercase());
    let rest_ok =
        bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_');
    if first_ok && rest_ok && name.len() <= MAX_NAME_BYTES {
        None
    } else {
        Some(format!(
            "a name is a lower-case letter followed by at most {} lower-case letters, digits or \
             underscores",
            MAX_NAME_BYTES.saturating_sub(1)
        ))
    }
}

/// Why `name` is taken by a built-in or an MCP tool, if it is.
#[must_use]
pub fn reserved(name: &str) -> Option<String> {
    if crate::inventory::ADVERTISEMENT_ORDER.contains(&name) || HOST_TOOLS.contains(&name) {
        Some(format!("`{name}` is the name of a built-in tool"))
    } else if name.starts_with(MCP_PREFIX) {
        Some(format!(
            "names starting with `{MCP_PREFIX}` are kept for MCP server tools"
        ))
    } else {
        None
    }
}

impl Definition {
    /// Checks a definition named `name`, read from `source`.
    ///
    /// # Errors
    ///
    /// Returns the first problem, as one line naming the tool and the file.
    pub fn parse(
        name: &str,
        value: &toml::Value,
        source: &Utf8Path,
    ) -> std::result::Result<Self, String> {
        let problem = |message: String| format!("command tool `{name}` in {source}: {message}");
        if let Some(message) = name_problem(name) {
            return Err(problem(message));
        }
        if !value.is_table() {
            return Err(problem("a definition is a table".to_owned()));
        }
        let written: Written = value
            .clone()
            .try_into()
            .map_err(|err: toml::de::Error| problem(err.message().to_owned()))?;
        let description = written
            .description
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
            .ok_or_else(|| problem("`description` is required".to_owned()))?;
        if description.len() > MAX_DESCRIPTION_BYTES {
            return Err(problem(format!(
                "`description` is {} bytes; the most is {MAX_DESCRIPTION_BYTES}",
                description.len()
            )));
        }
        let command = written
            .command
            .ok_or_else(|| problem("`command` is required".to_owned()))?;
        if command
            .first()
            .is_none_or(|program| program.trim().is_empty())
        {
            return Err(problem(
                "`command` names the program first, as a list such as [\"python3\", \"tool.py\"]"
                    .to_owned(),
            ));
        }
        if command.iter().any(|argument| argument.contains('\0')) {
            return Err(problem("`command` holds a NUL character".to_owned()));
        }
        let parameters = parameters(written.parameters).map_err(problem)?;
        let timeout_seconds = match written.timeout {
            None => DEFAULT_TIMEOUT_SECONDS,
            Some(seconds) => u64::try_from(seconds)
                .ok()
                .filter(|seconds| (1..=MAX_TIMEOUT_SECONDS).contains(seconds))
                .ok_or_else(|| {
                    problem(format!(
                        "`timeout` is {seconds}; it is 1 to {MAX_TIMEOUT_SECONDS} seconds"
                    ))
                })?,
        };
        let cwd = written
            .cwd
            .map(|cwd| relative_cwd(&cwd))
            .transpose()
            .map_err(problem)?;
        Ok(Self {
            name: name.to_owned(),
            description,
            parameters,
            command,
            read_only: written.read_only.unwrap_or(false),
            timeout_seconds,
            cwd,
            source: source.to_owned(),
        })
    }
}

/// The arguments schema: a TOML table, or a string holding JSON.
fn parameters(written: Option<toml::Value>) -> std::result::Result<serde_json::Value, String> {
    let schema = match written {
        None => return Ok(serde_json::json!({ "type": "object" })),
        Some(toml::Value::String(text)) => serde_json::from_str(&text)
            .map_err(|err| format!("`parameters` is not valid JSON: {err}"))?,
        Some(value @ toml::Value::Table(_)) => serde_json::to_value(value)
            .map_err(|err| format!("`parameters` cannot be read as JSON: {err}"))?,
        Some(_) => {
            return Err(
                "`parameters` is a JSON Schema object, as a table or a JSON string".to_owned(),
            );
        }
    };
    if schema.get("type").and_then(serde_json::Value::as_str) != Some("object") {
        return Err("`parameters` must be a schema with `type = \"object\"`".to_owned());
    }
    if schema
        .get("properties")
        .is_some_and(|properties| !properties.is_object())
    {
        return Err("`parameters.properties` must be a table".to_owned());
    }
    Ok(schema)
}

/// A working directory inside the workspace, as written relative to it.
fn relative_cwd(cwd: &str) -> std::result::Result<Utf8PathBuf, String> {
    let path = Utf8PathBuf::from(cwd);
    let escapes = path.components().any(|component| {
        !matches!(
            component,
            camino::Utf8Component::Normal(_) | camino::Utf8Component::CurDir
        )
    });
    if cwd.trim().is_empty() || escapes {
        return Err(format!(
            "`cwd` is `{cwd}`; it is a directory inside the workspace, written relative to it"
        ));
    }
    Ok(path)
}

/// Reads one definition file; the tool is named by the file's stem. `None` when
/// `accept` turns its text down.
///
/// # Errors
///
/// Returns the problem as one line naming the file.
fn read_file(
    path: &Utf8Path,
    accept: &mut dyn FnMut(&str, &str) -> bool,
) -> std::result::Result<Option<Definition>, String> {
    let name = path.file_stem().unwrap_or_default();
    let unreadable = |message: String| format!("command tool `{name}` in {path}: {message}");
    let file = std::fs::File::open(path).map_err(|err| unreadable(err.to_string()))?;
    let mut bytes = Vec::new();
    file.take(MAX_DEFINITION_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| unreadable(err.to_string()))?;
    if bytes.len() as u64 > MAX_DEFINITION_BYTES {
        return Err(unreadable(format!(
            "the file is larger than {MAX_DEFINITION_BYTES} bytes"
        )));
    }
    let text =
        String::from_utf8(bytes).map_err(|_| unreadable("the file is not UTF-8".to_owned()))?;
    if !accept(name, &text) {
        return Ok(None);
    }
    let value: toml::Value = toml::from_str(&text)
        .map_err(|err| unreadable(format!("could not parse: {}", err.message())))?;
    Definition::parse(name, &value, path).map(Some)
}

/// What a directory of definition files holds.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Directory {
    /// Usable definitions, ordered by name.
    pub definitions: Vec<Definition>,
    /// One line per file that could not be used.
    pub problems: Vec<String>,
}

/// Reads every `*.toml` file of `directory` whose name and text `accept` takes.
/// A missing directory holds nothing.
#[must_use]
pub fn read_directory(
    directory: &Utf8Path,
    accept: &mut dyn FnMut(&str, &str) -> bool,
) -> Directory {
    let mut found = Directory::default();
    let Ok(entries) = directory.read_dir_utf8() else {
        return found;
    };
    let mut files: Vec<Utf8PathBuf> = entries
        .filter_map(std::result::Result::ok)
        .map(camino::Utf8DirEntry::into_path)
        .filter(|path| path.extension() == Some("toml") && path.is_file())
        .collect();
    files.sort_unstable();
    if files.len() > MAX_DEFINITION_FILES {
        found.problems.push(format!(
            "{directory} holds {} tool definitions; only the first {MAX_DEFINITION_FILES} are read",
            files.len()
        ));
        files.truncate(MAX_DEFINITION_FILES);
    }
    for file in files {
        match read_file(&file, accept) {
            Ok(definition) => found.definitions.extend(definition),
            Err(problem) => found.problems.push(problem),
        }
    }
    found
}

/// A tool that runs its definition's program.
#[derive(Debug)]
pub struct CommandTool {
    definition: Definition,
    limits: FileLimits,
}

impl CommandTool {
    /// Builds the tool, with output bounded by `limits`.
    #[must_use]
    pub fn new(definition: Definition, limits: FileLimits) -> Self {
        Self { definition, limits }
    }

    /// The definition the tool runs.
    #[must_use]
    pub fn definition(&self) -> &Definition {
        &self.definition
    }

    /// Starts the program with its arguments on standard input.
    fn start(&self, arguments: &serde_json::Value, context: &ExecutionContext) -> Result<Process> {
        let definition = &self.definition;
        let cwd = definition.cwd.as_ref().map_or_else(
            || context.workspace.clone(),
            |cwd| context.workspace.join(cwd),
        );
        let prepared = rune_exec::PreparedCommand {
            argv: definition.command.clone(),
            cwd,
            environment: rune_exec::command_environment(&context.environment, false),
            limits: rune_exec::resource_limits(),
            reviewed: definition.command.join(" "),
        };
        let (process, _) = crate::shell::spawn(
            &prepared,
            self.limits.output_cap(context),
            context,
            Input::Piped,
            None,
            SpawnOptions {
                streams: Streams::Separate,
                leftovers: Leftovers::End,
            },
        )
        .map_err(|err| {
            err.with_hint(format!(
                "`{}` runs `{}`, as defined in {}",
                definition.name, prepared.reviewed, definition.source
            ))
        })?;
        process
            .kill_after(Duration::from_secs(definition.timeout_seconds))
            .map_err(RuneError::from)?;
        let payload = serde_json::to_vec(arguments)?;
        // A program that ends without reading its input, or reads it slowly,
        // is judged by how it exits; the write goes on as it reads.
        let _ = process.write(&payload, INPUT_WINDOW);
        process.close_input();
        Ok(process)
    }

    /// Builds the result of a call whose program has ended.
    fn result(&self, process: &Process, cap: usize) -> ToolOutput {
        let definition = &self.definition;
        if process.timed_out() {
            return with_stderr(
                format!(
                    "`{}` did not finish within its timeout of {} s and was stopped; the timeout \
                     is set in {}",
                    definition.name, definition.timeout_seconds, definition.source
                ),
                process,
            );
        }
        let exit = process.exit().unwrap_or(rune_exec::command::Exit::Unknown);
        if !exit.is_success() {
            return with_stderr(
                format!("`{}` {}", definition.name, exit.describe()),
                process,
            );
        }
        let (stdout, complete) = captured(process.stdout());
        let produced = process.stdout().totals().1;
        if complete && let Some((content, is_error)) = structured(&stdout) {
            let (text, full_text) = bounded(content, cap);
            return ToolOutput {
                produced_bytes: produced,
                full_text,
                ..if is_error {
                    ToolOutput::failure(text)
                } else {
                    ToolOutput::success(text)
                }
            };
        }
        let (text, full_text) = bounded(crate::plain_output::plain(stdout), cap);
        ToolOutput {
            produced_bytes: produced,
            full_text,
            ..ToolOutput::success(text)
        }
    }
}

/// A stream's retained bytes, with what was not retained marked, and whether
/// every byte it produced was retained.
fn captured(stream: &rune_exec::Buffer) -> (String, bool) {
    let reading = stream.since(0);
    let complete = reading.produced == reading.bytes.len() as u64;
    let mut text = String::from_utf8_lossy(&reading.bytes).into_owned();
    if !complete {
        crate::shell::push_tail(&mut text, stream);
    }
    (text, complete)
}

/// The `content` and `is_error` of a JSON result, when stdout is one.
fn structured(stdout: &str) -> Option<(String, bool)> {
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).ok()?;
    let object = value.as_object()?;
    let content = object.get("content")?.as_str()?.to_owned();
    let is_error = match object.get("is_error") {
        None => false,
        Some(flag) => flag.as_bool()?,
    };
    Some((content, is_error))
}

/// Text cut to `cap` bytes, keeping its start and end, with the complete text
/// beside it when it was cut.
fn bounded(text: String, cap: usize) -> (String, Option<String>) {
    if text.len() <= cap {
        return (text, None);
    }
    let total = text.len();
    let room = cap.saturating_sub(crate::shell::marker(cap, total, cap).len());
    let (start, end) = head_and_tail_split(&text, room, 3);
    let kept = start.len().saturating_add(end.len());
    let cut = format!("{start}{}{end}", crate::shell::marker(kept, total, cap));
    (cut, Some(text))
}

/// A failure carrying the newest lines of standard error.
fn with_stderr(mut message: String, process: &Process) -> ToolOutput {
    let lines = process.stderr().last_lines(STDERR_LINES, STDERR_BYTES);
    if lines.is_empty() {
        message.push_str("\n[no standard error]");
    } else {
        message.push_str("\nstandard error:");
        // A program on Windows ends its lines with CRLF; the newline is kept
        // as the separator and the carriage return dropped.
        for line in &lines {
            message.push('\n');
            message.push_str(line.trim_end_matches('\r'));
        }
    }
    ToolOutput::failure(message)
}

impl Tool for CommandTool {
    fn name(&self) -> &str {
        &self.definition.name
    }

    fn description(&self) -> &str {
        &self.definition.description
    }

    fn input_schema(&self) -> serde_json::Value {
        self.definition.parameters.clone()
    }

    fn activity(&self) -> Activity {
        if self.definition.read_only {
            Activity::Read
        } else {
            Activity::Execute
        }
    }

    fn call(
        &self,
        arguments: &serde_json::Value,
        context: &ExecutionContext,
    ) -> Result<ToolOutput> {
        context.check_cancelled()?;
        let definition = &self.definition;
        if let Err(reason) = check_arguments(&definition.parameters, arguments) {
            return Ok(ToolOutput::failure(format!(
                "arguments for `{}` do not match its schema: {reason}\nschema: {}",
                definition.name, definition.parameters
            )));
        }
        let process = self.start(arguments, context)?;
        let window = Duration::from_secs(definition.timeout_seconds).saturating_add(STOP_WINDOW);
        let waited = crate::shell::wait_for_exit(&process, window, context);
        match waited {
            Err(err) => {
                process.terminate(true);
                if err.code() == ErrorCode::Cancelled {
                    process.drain_output(DRAIN_WINDOW);
                    let (stdout, _) = captured(process.stdout());
                    let cap = self.limits.output_cap(context);
                    return Err(crate::shell::stopped(bounded(stdout, cap).0));
                }
                return Err(err);
            }
            // The timeout ends the tree on its own thread; this only covers a
            // tree that outlived it.
            Ok(None) => {
                process.terminate(true);
            }
            Ok(Some(_)) => {}
        }
        process.drain_output(DRAIN_WINDOW);
        let mut output = self.result(&process, self.limits.output_cap(context));
        let ended_well = !output.is_error;
        crate::hosts::tell_refused(&mut output.text, ended_well, &process, context);
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> Utf8PathBuf {
        Utf8PathBuf::from("/config/tools/fixture.toml")
    }

    fn parse(name: &str, text: &str) -> std::result::Result<Definition, String> {
        let value: toml::Value = toml::from_str(text).expect("TOML");
        Definition::parse(name, &value, &source())
    }

    #[test]
    fn a_minimal_definition_takes_the_defaults() {
        let definition =
            parse("count", "description = 'Count.'\ncommand = ['count']\n").expect("valid");
        assert_eq!(
            definition.parameters,
            serde_json::json!({ "type": "object" })
        );
        assert!(!definition.read_only);
        assert_eq!(definition.timeout_seconds, DEFAULT_TIMEOUT_SECONDS);
        assert_eq!(definition.cwd, None);
        assert_eq!(definition.source, source());
        let tool = CommandTool::new(definition, FileLimits::default());
        assert_eq!(tool.activity(), Activity::Execute);
        assert!(!tool.is_read_only());
    }

    #[test]
    fn parameters_are_a_table_or_a_json_string() {
        let table = parse(
            "count",
            "description = 'Count.'\ncommand = ['count']\nread_only = true\n\
             parameters = { type = 'object', properties = { path = { type = 'string' } }, \
             required = ['path'] }\n",
        )
        .expect("valid");
        let json = parse(
            "count",
            "description = 'Count.'\ncommand = ['count']\nparameters = '''{\"type\": \"object\", \
             \"properties\": {\"path\": {\"type\": \"string\"}}, \"required\": [\"path\"]}'''\n",
        )
        .expect("valid");
        assert_eq!(table.parameters, json.parameters);
        assert_eq!(table.parameters["required"], serde_json::json!(["path"]));
        let tool = CommandTool::new(table, FileLimits::default());
        assert_eq!(tool.activity(), Activity::Read);
        assert!(tool.is_read_only());
    }

    #[test]
    fn invalid_definitions_name_the_tool_the_file_and_the_problem() {
        let cases = [
            (
                "Count",
                "description = 'x'\ncommand = ['x']\n",
                "a name is a lower-case letter",
            ),
            ("count", "command = ['x']\n", "`description` is required"),
            ("count", "description = 'x'\n", "`command` is required"),
            (
                "count",
                "description = 'x'\ncommand = []\n",
                "`command` names the program first",
            ),
            (
                "count",
                "description = 'x'\ncommand = 'x y'\n",
                "invalid type",
            ),
            (
                "count",
                "description = 'x'\ncommand = ['x']\ntimeout = 0\n",
                "`timeout` is 0",
            ),
            (
                "count",
                "description = 'x'\ncommand = ['x']\ntimeout = 601\n",
                "`timeout` is 601",
            ),
            (
                "count",
                "description = 'x'\ncommand = ['x']\ncwd = '../up'\n",
                "`cwd` is `../up`",
            ),
            (
                "count",
                "description = 'x'\ncommand = ['x']\ncwd = '/abs'\n",
                "`cwd` is `/abs`",
            ),
            (
                "count",
                "description = 'x'\ncommand = ['x']\nparameters = { type = 'string' }\n",
                "`type = \"object\"`",
            ),
            (
                "count",
                "description = 'x'\ncommand = ['x']\nparameters = '{nope'\n",
                "`parameters` is not valid JSON",
            ),
            (
                "count",
                "description = 'x'\ncommand = ['x']\nshell = true\n",
                "unknown field `shell`",
            ),
        ];
        for (name, text, expected) in cases {
            let problem = parse(name, text).expect_err(text);
            assert!(
                problem.starts_with(&format!("command tool `{name}` in {}: ", source())),
                "{problem}"
            );
            assert!(problem.contains(expected), "{text}: {problem}");
        }
        let long = format!("{}a", "a".repeat(MAX_NAME_BYTES));
        assert!(name_problem(&long).is_some());
        assert!(name_problem(&long[1..]).is_none());
        assert!(name_problem("9lives").is_some());
        assert!(name_problem("fmt_rust2").is_none());
    }

    #[test]
    fn built_in_and_mcp_names_are_reserved() {
        for name in [
            "shell",
            "read_file",
            "subagent",
            "mcp_call",
            "capability_search",
        ] {
            assert_eq!(
                reserved(name),
                Some(format!("`{name}` is the name of a built-in tool"))
            );
        }
        assert_eq!(
            reserved("mcp_github_search").as_deref(),
            Some("names starting with `mcp_` are kept for MCP server tools")
        );
        assert_eq!(reserved("count"), None);
    }

    #[test]
    fn a_directory_reads_each_toml_file_and_reports_the_bad_ones() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8");
        std::fs::write(root.join("b.toml"), "description = 'B.'\ncommand = ['b']\n").expect("b");
        std::fs::write(root.join("a.toml"), "description = 'A.'\ncommand = ['a']\n").expect("a");
        std::fs::write(
            root.join("Bad-Name.toml"),
            "description = 'x'\ncommand = ['x']\n",
        )
        .expect("bad");
        std::fs::write(root.join("broken.toml"), "description = \n").expect("broken");
        std::fs::write(root.join("notes.txt"), "not a tool").expect("notes");
        let found = read_directory(&root, &mut |_, _| true);
        let names: Vec<&str> = found.definitions.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["a", "b"]);
        assert_eq!(found.problems.len(), 2, "{:?}", found.problems);
        assert!(
            found.problems[0].starts_with(&format!(
                "command tool `Bad-Name` in {}: a name is",
                root.join("Bad-Name.toml")
            )),
            "{:?}",
            found.problems
        );
        assert!(
            found.problems[1].starts_with(&format!(
                "command tool `broken` in {}: could not parse",
                root.join("broken.toml")
            )),
            "{:?}",
            found.problems
        );
        assert_eq!(
            read_directory(&root.join("missing"), &mut |_, _| true),
            Directory::default()
        );
    }

    /// The interpreter the fixture runs under: Windows installs it as `python`.
    fn python() -> &'static str {
        if cfg!(windows) { "python" } else { "python3" }
    }

    fn fixture() -> String {
        format!(
            "{}/tests/fixtures/command_tool.py",
            env!("CARGO_MANIFEST_DIR")
        )
    }

    /// A tool running the fixture, with `extra` lines added to its definition.
    fn tool(extra: &str) -> CommandTool {
        let text = format!(
            "description = 'Echo.'\ncommand = [{:?}, {:?}]\n{extra}",
            python(),
            fixture()
        );
        CommandTool::new(parse("echo", &text).expect("valid"), FileLimits::default())
    }

    /// A workspace whose commands run unconfined, as the shell tests run them.
    fn workspace() -> (tempfile::TempDir, ExecutionContext) {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("a UTF-8 path");
        (
            dir,
            ExecutionContext::new(path)
                .with_allow_unsandboxed(true)
                .unconfined(),
        )
    }

    fn call(tool: &CommandTool, arguments: &serde_json::Value) -> ToolOutput {
        let (_dir, context) = workspace();
        tool.call(arguments, &context).expect("a result")
    }

    #[test]
    fn plain_output_is_the_result() {
        let output = call(&tool(""), &serde_json::json!({ "word": "hi" }));
        assert!(!output.is_error, "{}", output.text);
        assert_eq!(output.text, "echo {\"word\": \"hi\"}");
    }

    #[test]
    fn a_json_result_supplies_the_content_and_the_error_flag() {
        let output = call(
            &tool(""),
            &serde_json::json!({ "mode": "json", "word": "hi" }),
        );
        assert!(!output.is_error, "{}", output.text);
        assert_eq!(output.text, "structured hi");

        let output = call(&tool(""), &serde_json::json!({ "mode": "error" }));
        assert!(output.is_error);
        assert_eq!(output.text, "the tool refused");

        // A JSON document of another shape is plain text.
        let output = call(&tool(""), &serde_json::json!({ "mode": "odd_json" }));
        assert!(!output.is_error, "{}", output.text);
        assert_eq!(output.text, "{\"content\": 7}");
    }

    #[test]
    fn a_non_zero_exit_is_an_error_carrying_standard_error() {
        let output = call(&tool(""), &serde_json::json!({ "mode": "fail" }));
        assert!(output.is_error);
        assert_eq!(
            output.text,
            "`echo` exited with status 3\nstandard error:\nfirst line\nsomething broke"
        );
    }

    #[test]
    fn a_tool_past_its_timeout_is_stopped_and_says_so() {
        let started = std::time::Instant::now();
        let output = call(
            &tool("timeout = 1\n"),
            &serde_json::json!({ "mode": "sleep" }),
        );
        assert!(output.is_error);
        assert!(
            output.text.starts_with(&format!(
                "`echo` did not finish within its timeout of 1 s and was stopped; the timeout is \
                 set in {}",
                source()
            )),
            "{}",
            output.text
        );
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn arguments_that_miss_the_schema_never_start_the_program() {
        let tool = tool(
            "parameters = { type = 'object', properties = { word = { type = 'string' } }, \
             required = ['word'] }\n",
        );
        let output = call(&tool, &serde_json::json!({ "word": 7 }));
        assert!(output.is_error);
        assert!(
            output
                .text
                .starts_with("arguments for `echo` do not match its schema: "),
            "{}",
            output.text
        );
    }

    #[test]
    fn the_program_starts_in_its_directory_inside_the_workspace() {
        let (dir, context) = workspace();
        std::fs::create_dir(dir.path().join("sub")).expect("sub");
        let output = tool("cwd = 'sub'\n")
            .call(&serde_json::json!({ "mode": "cwd" }), &context)
            .expect("a result");
        assert!(!output.is_error, "{}", output.text);
        let expected = context
            .workspace
            .join("sub")
            .canonicalize_utf8()
            .expect("canonical");
        let observed = Utf8PathBuf::from(output.text.trim())
            .canonicalize_utf8()
            .expect("canonical");
        assert_eq!(observed, expected);
    }

    #[test]
    fn long_output_is_cut_to_the_cap_with_the_whole_kept_beside_it() {
        let (_dir, mut context) = workspace();
        context.max_output_bytes = 4096;
        let output = tool("")
            .call(&serde_json::json!({ "mode": "flood" }), &context)
            .expect("a result");
        assert!(!output.is_error);
        assert!(output.text.len() <= 4096, "{}", output.text.len());
        assert!(
            output.text.contains("[output truncated: "),
            "{}",
            output.text
        );
        assert_eq!(output.produced_bytes, 200_000);
        assert!(output.full_text.is_some());
    }
}
