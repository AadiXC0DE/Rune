//! Project instructions, skills, MCP client, and prompt assembly.
//!
//! Project instructions come from
//! `AGENTS.md` files and are selected per tool target, so a call inside a nested
//! package sees that package's rules on top of the workspace-wide ones. Skills
//! come from `SKILL.md` directories and enter the prompt as a catalog of names
//! and descriptions, with bodies loaded on demand. Rust repository symbol maps
//! add bounded declaration and lexical reference locations from current sources.

#![forbid(unsafe_code)]
// Tests assert by panicking. The guards that forbid panicking apply to the
// shipped build, where a panic on user input is a defect.
#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used, clippy::panic))]

pub mod catalog;
pub mod commands;
pub mod instructions;
pub mod limits;
pub mod mcp;
pub mod mcp_trust;
pub mod prompt;
pub mod skill_invocation;
pub mod skills;
pub mod symbol_map;

pub use catalog::{CatalogOutput, read_body, render_catalog};
// `discover` exists in both modules with a different signature, so each stays
// reachable through its module rather than being re-exported bare.
pub use instructions::{InstructionFile, Options, render};
pub use limits::{LimitRow, Limits, describe, effective};
pub use skill_invocation::{LoadedSkill, load_by_location, load_whole, resolve_reference};
pub use skills::{Discovery, SKILL_FILE, Skill, USER_ROOTS, WORKSPACE_ROOTS, Warning};

use camino::Utf8Path;
use rune_core::budget::LimitName;
use rune_core::error::{ErrorCode, Result, RuneError};

/// Why a file that has to be text is left out.
pub(crate) const NOT_TEXT: &str = "it is not text; save it as UTF-8";

/// Reads a file whole, in whatever encoding `read_file` reads.
pub(crate) fn read_text(path: &Utf8Path) -> Result<String> {
    let bytes = std::fs::read(path).map_err(|err| {
        RuneError::new(
            ErrorCode::InvalidField,
            format!("{path} could not be read: {err}"),
        )
    })?;
    rune_core::encoding::text(&bytes, false)
        .ok_or_else(|| RuneError::new(ErrorCode::InvalidField, format!("{path}: {NOT_TEXT}")))
}

/// One line for each file of instructions, each command and each skill that is
/// there and is left out because it cannot be read. `skills` are the warnings
/// of the scan that found the skills.
#[must_use]
pub fn left_out(options: &Options, skills: &[Warning]) -> Vec<String> {
    let system = options
        .config_root
        .join(rune_core::paths::names::SYSTEM_PROMPT_FILE);
    let mut found = options.left_out();
    if std::fs::read(&system).is_ok_and(|bytes| rune_core::encoding::text(&bytes, false).is_none())
    {
        found.push((system, NOT_TEXT));
    }
    let commands = commands::discover(&options.workspace, &options.config_root).unwrap_or_default();
    let commands = commands.warnings.into_iter();
    found.extend(
        commands
            .filter(|warning| warning.reason == NOT_TEXT)
            .map(|warning| (warning.path, NOT_TEXT)),
    );
    found.extend(skills.iter().filter_map(|warning| match warning {
        Warning::Malformed { path, detail } if detail == NOT_TEXT => Some((path.clone(), NOT_TEXT)),
        _ => None,
    }));
    found
        .into_iter()
        .map(|(path, reason)| {
            // Components, so that Windows is not shown two kinds of separators.
            let path: camino::Utf8PathBuf = path.components().collect();
            let path = rune_core::paths::display_path(path.as_str());
            format!("{path} is left out: {reason}")
        })
        .collect()
}

/// Resolves a limit to a byte or item count from its compiled default.
///
/// Used where no configured set is available, such as a discovery scan. A
/// caller holding a resolved [`Limits`] reads the configured value instead. The
/// emergency ceiling stands in for a limit set to `off` either way, so an
/// unbounded setting cannot make discovery or rendering unbounded.
pub(crate) fn resolve_limit(name: LimitName) -> usize {
    limits::default_limit(name)
}
