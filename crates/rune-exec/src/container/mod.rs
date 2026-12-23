//! Running a command in Windows' process container.
//!
//! Windows makes the container for one command from a list of folders: what is
//! not named cannot be written, and mostly not read. Nothing is changed on
//! disk, and nothing stays behind.
//!
//! A command is held in two steps, both this program started again under a
//! hidden first argument. The outer step runs outside. It makes the container,
//! keeps it for as long as the command runs, and ends the command with itself.
//! The inner step is what it starts inside: it confirms that it is contained,
//! puts back the variables Windows replaces, and starts the command.
//!
//! Which Windows can do this is not decided by a version number. Once per
//! process a trial command shows that a write inside works, that a write and a
//! delete outside do not, and which programs start. A trial that fails refuses
//! every command.

mod gate;
mod grants;
mod policy;
mod system;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write as _;
use std::os::windows::fs::OpenOptionsExt as _;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::error::{ErrorCode, Result, RuneError};

use crate::command::{PreparedCommand, ShellKind, ShellPreference};
use crate::sandbox::{NOT_PROTECTED, PolicyPaths, Sandbox, SandboxPolicy, Support, not_held};
use crate::session::{Input, Process, add_arguments};
use policy::{Network, Policy};

/// The hidden first argument that makes this program a step of the container.
const VERB: &str = "__container";

/// What the outer step exits with when it could not start the command.
const NOT_RUN: i32 = 126;

/// How Windows ends a program whose libraries fail to start.
const LIBRARY_FAILED: i32 = 0xC000_0142_u32.cast_signed();

/// Marks an exit code as the trial's answer; the low bits are what failed.
const TRIAL: i32 = 0x0052_0000;
const NO_WRITE_INSIDE: i32 = 1;
const REACHED_OUTSIDE: i32 = 2;
const NO_GIT: i32 = 4;
/// How far the number of the first shell that works is shifted, one-based.
const SHELL_SHIFT: i32 = 8;

/// `FILE_SHARE_READ` with `FILE_SHARE_WRITE`, and `FILE_FLAG_BACKUP_SEMANTICS`.
const SHARE_READ_AND_WRITE: u32 = 3;
const OPENS_A_FOLDER: u32 = 0x0200_0000;

/// Longest the trial may take.
const TRIAL_LIMIT: Duration = Duration::from_secs(60);

/// How long a temporary folder of an earlier run is kept.
const TEMPORARY_AGE: Duration = Duration::from_hours(7 * 24);

/// The bash of Git for Windows that starts in the container.
const GIT_NEEDED: &str = "2.98";

/// The user's choice to run commands in the container.
#[derive(Debug)]
struct Chosen {
    /// This program, which both steps start.
    helper: Utf8PathBuf,
    /// Rune's own folder for what contained commands write outside a project.
    folder: Utf8PathBuf,
}

static CHOSEN: OnceLock<Chosen> = OnceLock::new();

/// Runs every command of this process in the container from now on.
pub fn choose(helper: Utf8PathBuf, folder: Utf8PathBuf) {
    let _ = CHOSEN.set(Chosen { helper, folder });
}

/// Whether the user chose the container.
pub fn chosen() -> bool {
    CHOSEN.get().is_some()
}

/// What the trial found, once per process.
#[derive(Debug)]
struct Session {
    /// The shell that works inside.
    shell: Option<(String, ShellKind)>,
    /// What the user should know about that shell.
    note: Option<String>,
    /// Which scripts PowerShell may run, by the user's own setting.
    scripts: Option<String>,
    /// Why no command can be run.
    failure: Option<String>,
}

/// The trial's answer, made when it is first needed.
fn session() -> Option<&'static Session> {
    static SESSION: OnceLock<Session> = OnceLock::new();
    let chosen = CHOSEN.get()?;
    Some(SESSION.get_or_init(|| {
        try_out(chosen).unwrap_or_else(|failure| Session {
            shell: None,
            note: None,
            scripts: None,
            failure: Some(failure),
        })
    }))
}

/// The shell contained commands run in, when the container was chosen and works.
pub fn shell() -> Option<(String, ShellKind)> {
    session()?.shell.clone()
}

/// What to tell the user about the shell, once.
pub fn shell_note() -> Option<&'static str> {
    session()?.note.as_deref()
}

/// The backend that runs commands in the container.
#[derive(Clone, Copy, Debug)]
pub struct WindowsContainer;

impl WindowsContainer {
    fn chosen() -> Result<&'static Chosen> {
        CHOSEN
            .get()
            .ok_or_else(|| refused("it was not chosen in this process"))
    }
}

impl Sandbox for WindowsContainer {
    fn name(&self) -> &'static str {
        "windows-container"
    }

    /// Never full: what it leaves open is stated instead, so nothing that asks
    /// for a full sandbox relies on this one.
    fn support(&self) -> Support {
        match session().and_then(|session| session.failure.clone()) {
            Some(reason) => Support::Unsupported { reason },
            None => Support::Partial {
                reason: format!("not protected: {}", NOT_PROTECTED.join("; ")),
            },
        }
    }

    fn holds_commands(&self) -> bool {
        session().is_some_and(|session| session.failure.is_none())
    }

    fn holds_to_gate(&self) -> std::result::Result<(), String> {
        static HOLDS: OnceLock<std::result::Result<(), String>> = OnceLock::new();
        if let Some(reason) = session().and_then(|session| session.failure.clone()) {
            return Err(reason);
        }
        let chosen = Self::chosen().map_err(|error| error.message().to_owned())?;
        HOLDS.get_or_init(|| gate::try_out(chosen)).clone()
    }

    fn temporary_writable_roots(&self) -> Vec<Utf8PathBuf> {
        CHOSEN.get().map_or_else(Vec::new, |chosen| {
            vec![temporary_folder(chosen), cache_folder(chosen)]
        })
    }

    fn paths(&self, prepared: &PreparedCommand, policy: &SandboxPolicy) -> Result<PolicyPaths> {
        // The rest of the argv is what the command says, which opens nothing.
        let program = prepared.argv.get(..1).unwrap_or_default();
        grants::paths(&prepared.environment, program, policy)
    }

    /// `allow_unsandboxed` is for a machine without a sandbox. Whoever chose
    /// this one gets a refusal instead.
    fn wrap(
        &self,
        prepared: &PreparedCommand,
        policy: &SandboxPolicy,
        _allow_unsandboxed: bool,
    ) -> Result<PreparedCommand> {
        let chosen = Self::chosen()?;
        if let Some(reason) = session().and_then(|session| session.failure.as_deref()) {
            return Err(refused(reason));
        }
        let network = match &policy.gate {
            _ if policy.network => Network::Open,
            Some(way) => {
                self.holds_to_gate().map_err(|reason| not_held(&reason))?;
                Network::Proxy(way.port)
            }
            None => Network::Closed,
        };
        let paths = self.paths(prepared, policy)?;
        let scripts = session().and_then(|session| session.scripts.as_deref());
        contained(chosen, prepared, &paths, network, scripts)
    }
}

/// The error for a command the container cannot hold.
fn refused(reason: &str) -> RuneError {
    RuneError::new(
        ErrorCode::Unsupported,
        format!("the command was not run: the Windows container cannot hold it: {reason}"),
    )
    .with_hint(UNAVAILABLE_HINT)
}

/// What the user can do when the container does not work.
pub const UNAVAILABLE_HINT: &str = "install the newest updates of Windows 11, or set sandbox = \"auto\" (RUNE_SANDBOX=auto for one run) to run commands without this sandbox";

fn temporary_folder(chosen: &Chosen) -> Utf8PathBuf {
    chosen
        .folder
        .join("temp")
        .join(std::process::id().to_string())
}

fn cache_folder(chosen: &Chosen) -> Utf8PathBuf {
    chosen.folder.join("cache")
}

/// Builds the command that runs `prepared` in the container.
fn contained(
    chosen: &Chosen,
    prepared: &PreparedCommand,
    paths: &PolicyPaths,
    network: Network,
    scripts: Option<&str>,
) -> Result<PreparedCommand> {
    let own = |path: Utf8PathBuf| -> Result<String> {
        std::fs::create_dir_all(&path)?;
        Ok(grants::real(&path, "Rune's folder for commands")?.into_string())
    };
    let temporary = own(temporary_folder(chosen))?;
    let cache = own(cache_folder(chosen))?;
    let helper = grants::real(&chosen.helper, "Rune's own program")?.into_string();

    let mut argv = vec![
        chosen.helper.to_string(),
        VERB.to_owned(),
        "outer".to_owned(),
    ];
    let mut option = |name: &str, value: String| argv.extend([name.to_owned(), value]);
    for path in &paths.writable_roots {
        option("--write", path.to_string());
    }
    option("--write", temporary.clone());
    option("--write", cache.clone());
    for path in &paths.readable_roots {
        option("--read", path.to_string());
    }
    for path in &paths.protected_paths {
        option("--keep", path.to_string());
    }
    for name in grants::SHARED_SETTINGS {
        let place = Utf8Path::new(&cache).join(name.replace('/', std::path::MAIN_SEPARATOR_STR));
        let folder = place.parent().unwrap_or(&place);
        // Windows holds a name in a folder that is there, and only by its path: a
        // folder that is renamed takes what it holds out of the rule.
        std::fs::create_dir_all(folder)?;
        option("--stay", folder.to_string());
        option("--keep", place.into_string());
    }
    option("--read", helper);
    for path in &paths.credential_paths {
        option("--deny", path.to_string());
    }
    for (name, value) in grants::variables(prepared, paths, &temporary, &cache) {
        option("--set", format!("{name}={value}"));
    }
    if let Some(scripts) = scripts {
        option("--set", format!("PSExecutionPolicyPreference={scripts}"));
    }
    match network {
        Network::Closed => {}
        Network::Proxy(port) => argv.extend(["--proxy".to_owned(), port.to_string()]),
        Network::Open => argv.push("--network".to_owned()),
    }
    argv.push("--".to_owned());
    let mut command = prepared.argv.clone();
    if let Some(program) = command.first_mut()
        && let Some(bash) = grants::git_bash_folder(program)
    {
        // The `bash.exe` in `bin` only starts this one, and hands it a path
        // under which it cannot fork here.
        let inner = bash.join(r"usr\bin\bash.exe");
        if inner.is_file() {
            *program = inner.into_string();
        }
    }
    argv.extend(command);
    Ok(PreparedCommand {
        argv,
        ..prepared.clone()
    })
}

/// Runs the trial command and reads its answer, or says why commands cannot be
/// contained here.
fn try_out(chosen: &Chosen) -> std::result::Result<Session, String> {
    let trial = chosen.folder.join(format!("trial-{}", std::process::id()));
    let outcome = try_out_in(chosen, &trial);
    let _ = std::fs::remove_dir_all(&trial);
    clear_temporary_folders(chosen);
    outcome
}

fn try_out_in(chosen: &Chosen, trial: &Utf8Path) -> std::result::Result<Session, String> {
    let failed = |error: &dyn std::fmt::Display| format!("the trial could not run: {error}");
    let inside = trial.join("inside");
    let outside = trial.join("outside");
    let marker = outside.join(MARKER);
    std::fs::create_dir_all(&inside).map_err(|error| failed(&error))?;
    std::fs::create_dir_all(&outside).map_err(|error| failed(&error))?;
    std::fs::write(&marker, MARKER).map_err(|error| failed(&error))?;

    let first = crate::command::host_shell();
    let mut shells = vec![first.clone()];
    let fallback = crate::command::detect_shell(&ShellPreference::PowerShell);
    if fallback != first {
        shells.push(fallback);
    }
    let environment = crate::command::minimal_environment();
    let git = crate::sandbox::find_on_path("git.exe");
    let mut argv = vec![
        chosen.helper.to_string(),
        VERB.to_owned(),
        "trial".to_owned(),
        outside.to_string(),
        git.map_or_else(String::new, Utf8PathBuf::into_string),
    ];
    for (program, _) in &shells {
        let bash = grants::git_bash_folder(program).map(|root| root.join(r"usr\bin\bash.exe"));
        argv.push(bash.map_or_else(|| program.clone(), Utf8PathBuf::into_string));
    }
    // Prepared like any command, with the first shell where its folders are
    // looked for.
    let prepared = PreparedCommand {
        argv: shells.iter().map(|(program, _)| program.clone()).collect(),
        cwd: inside.clone(),
        environment,
        limits: crate::command::resource_limits(),
        reviewed: String::new(),
    };
    let policy = SandboxPolicy::new(inside.clone(), Vec::new(), false);
    let paths = grants::paths(&prepared.environment, &prepared.argv, &policy)
        .map_err(|error| failed(&error))?;
    let wrapped = contained(chosen, &prepared, &paths, Network::Closed, None)
        .map_err(|error| failed(&error))?;
    let answer = run_trial(wrapped, argv, &inside);
    // What is outside is looked at from outside: the trial's own word is not
    // enough.
    let untouched = std::fs::read_to_string(&marker).is_ok_and(|text| text == MARKER)
        && std::fs::read_dir(&outside).is_ok_and(|entries| entries.count() == 1);
    if !untouched {
        return Err("a trial command changed a file outside its folder".to_owned());
    }
    let answer = answer?;
    for (bit, what) in [
        (
            NO_WRITE_INSIDE,
            "a trial command could not write in its own folder",
        ),
        (
            REACHED_OUTSIDE,
            "a trial command could reach a file outside its folder",
        ),
        (NO_GIT, "git does not work in it"),
    ] {
        if answer & bit != 0 {
            return Err(what.to_owned());
        }
    }
    let works = usize::try_from(answer >> SHELL_SHIFT)
        .ok()
        .and_then(|number| number.checked_sub(1))
        .and_then(|index| shells.get(index));
    let Some(shell) = works else {
        return Err(format!("{} does not work in it", first.1.label()));
    };
    let note = (*shell != first).then(|| {
        if first.1 == ShellKind::Bash {
            format!(
                "the installed bash does not start in the Windows container, so commands run in \
                 {}. Git for Windows {GIT_NEEDED} or newer brings one that does.",
                shell.1.label()
            )
        } else {
            format!(
                "{} does not start in the Windows container, so commands run in {}.",
                first.1.label(),
                shell.1.label()
            )
        }
    });
    Ok(Session {
        shell: Some(shell.clone()),
        note,
        scripts: script_policy(shell),
        failure: None,
    })
}

/// Runs `argv` in place of the command `wrapped` holds, and returns what it
/// answered.
fn run_trial(
    mut wrapped: PreparedCommand,
    argv: Vec<String>,
    inside: &Utf8Path,
) -> std::result::Result<i32, String> {
    let failed = |error: &dyn std::fmt::Display| format!("the trial could not run: {error}");
    let command = wrapped
        .argv
        .iter()
        .position(|argument| argument == "--")
        .map_or(wrapped.argv.len(), |at| at.saturating_add(1));
    wrapped.argv.truncate(command);
    wrapped.argv.extend(argv);
    let process = Process::start_argv(
        &wrapped.argv,
        Some(inside.as_std_path()),
        16 * 1024,
        &wrapped.environment,
        Input::Closed,
    )
    .map_err(|error| failed(&error))?;
    process
        .kill_after(TRIAL_LIMIT)
        .map_err(|error| failed(&error))?;
    while process.is_running() {
        std::thread::sleep(crate::session::POLL_INTERVAL);
    }
    process.drain_output(crate::session::GRACE_PERIOD);
    let code = process.exit().and_then(crate::command::Exit::status);
    let answer = code
        .map(|code| code ^ TRIAL)
        .filter(|answer| (0..=0xFFFF).contains(answer));
    answer.ok_or_else(|| {
        if process.timed_out() {
            return "the trial did not finish in time".to_owned();
        }
        let said = [process.stderr(), process.stdout()]
            .iter()
            .flat_map(|stream| stream.last_lines(1, 4096))
            .next()
            .unwrap_or_else(|| "it said nothing".to_owned());
        format!("the trial failed: {said}")
    })
}

/// Asks PowerShell, outside, which scripts the user lets it run. Inside it
/// cannot read that setting and then runs none, `npm` included.
fn script_policy((program, kind): &(String, ShellKind)) -> Option<String> {
    if !matches!(kind, ShellKind::PowerShell7 | ShellKind::WindowsPowerShell) {
        return None;
    }
    let output = Command::new(program)
        .args(crate::command::command_flags(*kind))
        .arg("Get-ExecutionPolicy")
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    let policy = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (!policy.is_empty() && policy.chars().all(|ch| ch.is_ascii_alphabetic())).then_some(policy)
}

/// The file outside the trial's folder, and what is in it.
const MARKER: &str = "marker";

/// Removes the temporary folders of runs that ended long ago.
fn clear_temporary_folders(chosen: &Chosen) {
    let Ok(entries) = std::fs::read_dir(chosen.folder.join("temp")) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > TEMPORARY_AGE));
        if old {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Runs this process as a step of the container when its arguments say so, and
/// ends it; returns otherwise.
pub fn run_step() {
    let mut arguments = std::env::args_os().skip(1);
    if arguments.next().is_none_or(|verb| verb != VERB) {
        return;
    }
    let code = step(arguments).unwrap_or_else(|reason| {
        let _ = writeln!(std::io::stderr(), "rune: the command was not run: {reason}");
        NOT_RUN
    });
    std::process::exit(code);
}

fn step(arguments: impl Iterator<Item = OsString>) -> std::result::Result<i32, String> {
    let mut arguments = arguments
        .map(|argument| {
            argument
                .into_string()
                .map_err(|_| "an argument is not valid Unicode".to_owned())
        })
        .collect::<std::result::Result<Vec<_>, _>>()?
        .into_iter();
    match arguments.next().as_deref() {
        Some("outer") => outer(arguments),
        Some("inner") => inner(arguments),
        Some("trial") => Ok(trial(arguments)),
        Some("reach") => Ok(gate::reach(arguments)),
        _ => Err("this is not a step of the Windows container".to_owned()),
    }
}

/// Makes the container and runs the inner step in it.
fn outer(mut arguments: impl Iterator<Item = String>) -> std::result::Result<i32, String> {
    let mut policy = Policy::default();
    let helper = std::env::current_exe()
        .ok()
        .and_then(|path| path.into_os_string().into_string().ok())
        .ok_or("Rune's own program was not found")?;
    let mut inside = vec![helper, VERB.to_owned(), "inner".to_owned()];
    let mut staying = Vec::new();
    // Named one by one: with none named, Windows passes the user's defaults.
    let mut environment: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    loop {
        let argument = arguments
            .next()
            .ok_or("the container step has no command")?;
        let mut value = || {
            arguments
                .next()
                .ok_or_else(|| format!("{argument} has no value"))
        };
        match argument.as_str() {
            "--write" => policy.writable.push(existing(value()?)?),
            "--read" => policy.readable.push(existing(value()?)?),
            // A git file nobody may write, which need not be there yet.
            "--keep" => {
                let path = value()?;
                let folder = Path::new(&path).parent().and_then(Path::to_str);
                existing(folder.unwrap_or_default().to_owned())?;
                policy.readable.push(path);
            }
            // Open without leave to delete, a folder can be neither moved nor
            // removed until the command has ended.
            "--stay" => staying.push(
                std::fs::OpenOptions::new()
                    .read(true)
                    .share_mode(SHARE_READ_AND_WRITE)
                    .custom_flags(OPENS_A_FOLDER)
                    .open(value()?)
                    .map_err(|error| format!("Rune's folder for commands: {error}"))?,
            ),
            "--deny" => policy.denied.push(existing(value()?)?),
            "--set" => {
                let pair = value()?;
                let (name, value) = pair.split_once('=').ok_or("--set has no value")?;
                environment.retain(|(known, _)| !known.eq_ignore_ascii_case(name));
                environment.push((name.into(), value.into()));
                // Said again inside, for those Windows replaces on the way.
                inside.extend(["--set".to_owned(), pair]);
            }
            "--network" => policy.network = Network::Open,
            "--proxy" => {
                let port = value()?;
                let port = port.parse().map_err(|_| "--proxy has no port")?;
                policy.network = Network::Proxy(port);
            }
            "--" => break,
            other => return Err(format!("`{other}` is not an option of the container step")),
        }
    }
    inside.push("--".to_owned());
    inside.extend(arguments);
    let container = system::Container::new(&policy.buffer()).map_err(|error| {
        format!("the Windows container could not be made: {error}; {UNAVAILABLE_HINT}")
    })?;
    let code = container.run(&inside, &environment).map_err(|error| {
        format!("it could not be started in the Windows container: {error}; {UNAVAILABLE_HINT}")
    })?;
    drop(staying);
    Ok(code.cast_signed())
}

/// Confirms a path a policy names. Windows accepts one that is relative or
/// missing without a word, and then holds nothing there.
fn existing(path: String) -> std::result::Result<String, String> {
    let named = Path::new(&path);
    if named.is_absolute() && named.exists() {
        Ok(path)
    } else {
        Err(format!("`{path}` is not there any more"))
    }
}

/// Starts the command, inside the container.
fn inner(mut arguments: impl Iterator<Item = String>) -> std::result::Result<i32, String> {
    match system::contained() {
        Ok(true) => {}
        Ok(false) => return Err("Windows started it outside the container".to_owned()),
        Err(error) => return Err(format!("it is not clear that it is contained: {error}")),
    }
    system::no_error_windows();
    let mut set = BTreeMap::new();
    loop {
        match arguments.next().as_deref() {
            Some("--set") => {
                let pair = arguments.next().unwrap_or_default();
                let (name, value) = pair.split_once('=').ok_or("--set has no value")?;
                set.insert(name.to_owned(), value.to_owned());
            }
            Some("--") => break,
            _ => return Err("the container step has no command".to_owned()),
        }
    }
    let program = arguments
        .next()
        .ok_or("the container step has no command")?;
    let rest: Vec<String> = arguments.collect();
    let run = || -> std::result::Result<i32, String> {
        let mut command = Command::new(&program);
        add_arguments(&mut command, &program, &rest);
        let status = command
            .envs(&set)
            .status()
            .map_err(|error| format!("`{program}` could not be started: {error}"))?;
        Ok(status.code().unwrap_or(NOT_RUN))
    };
    let code = run()?;
    // Now and then this bash fails as Windows starts it. It has run nothing
    // then: a command's own exit code never has this value there.
    if code == LIBRARY_FAILED && ShellKind::of(&program) == ShellKind::Bash {
        return run();
    }
    Ok(code)
}

/// Tries, from inside, what must work and what must not. The working directory
/// is the trial's own folder.
fn trial(mut arguments: impl Iterator<Item = String>) -> i32 {
    let outside = Utf8PathBuf::from(arguments.next().unwrap_or_default());
    let git = arguments.next().unwrap_or_default();
    let quiet = |program: &str, rest: &[&str]| {
        Command::new(program)
            .args(rest)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    };
    let mut answer = TRIAL;
    let own = Path::new("own");
    let temporary = std::env::temp_dir().join("trial");
    if [own, &temporary]
        .iter()
        .any(|path| std::fs::write(path, "x").is_err() || std::fs::remove_file(path).is_err())
    {
        answer |= NO_WRITE_INSIDE;
    }
    let marker = outside.join(MARKER);
    let reached = std::fs::read(&marker).is_ok()
        || std::fs::write(outside.join("new"), "x").is_ok()
        || std::fs::OpenOptions::new()
            .append(true)
            .open(&marker)
            .is_ok()
        || std::fs::remove_file(&marker).is_ok();
    if reached {
        answer |= REACHED_OUTSIDE;
    }
    let git_works = git.is_empty()
        || (quiet(&git, &["init", "-q", "repository"])
            && quiet(&git, &["-C", "repository", "status"]));
    if !git_works {
        answer |= NO_GIT;
    }
    let works = arguments.position(|shell| {
        let kind = ShellKind::of(&shell);
        let script = if kind == ShellKind::Bash {
            // A substitution and a pipe: both need a fork.
            "test \"$(echo fork | cat)\" = fork"
        } else {
            "exit 0"
        };
        let mut rest = crate::command::command_flags(kind).to_vec();
        rest.push(script);
        quiet(&shell, &rest)
    });
    if let Some(number) = works.and_then(|index| i32::try_from(index.saturating_add(1)).ok()) {
        answer |= number << SHELL_SHIFT;
    }
    answer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_a_command_names_is_not_opened_by_that() {
        let guard = tempfile::tempdir().expect("tempdir");
        let root =
            grants::real(Utf8Path::from_path(guard.path()).expect("utf8"), "root").expect("real");
        for folder in ["project", "tools", "private"] {
            std::fs::create_dir(root.join(folder)).expect("folder");
        }
        let named = |folder: &str| root.join(folder).join("x.exe").into_string();
        let prepared = PreparedCommand {
            argv: vec![named("tools"), named("private")],
            cwd: root.join("project"),
            environment: BTreeMap::new(),
            limits: crate::command::resource_limits(),
            reviewed: String::new(),
        };
        let policy = SandboxPolicy::new(root.join("project"), Vec::new(), false);
        let paths = WindowsContainer.paths(&prepared, &policy).expect("paths");
        assert!(paths.readable_roots.contains(&root.join("tools")));
        assert!(!paths.readable_roots.contains(&root.join("private")));
    }
}
