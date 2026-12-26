//! Built-in tools and the tool registry.

#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used, clippy::panic))]

pub mod apply_patch;
pub mod ask_user;
pub mod changes;
pub mod command_tool;
pub mod contract;
pub mod create_directory;
mod edit_check;
pub mod edit_file;
pub mod git_diff;
pub mod git_programs;
pub mod glob_files;
pub mod grep_files;
pub mod hosts;
pub mod inventory;
pub mod matching;
pub mod mcp_tools;
pub mod mutation;
mod plain_output;
pub mod preview;
pub mod read_file;
pub mod read_tool_result;
pub mod registry;
pub mod rename_file;
pub mod result_store;
#[cfg(target_os = "linux")]
mod scratch;
pub mod shell;
pub mod skill;
pub mod syntax_diagnostics;
pub mod test_report;
pub mod tool_text;
pub mod update_plan;
mod utf16;
pub mod vision;
pub mod web;
pub mod workspace;
pub mod write_file;

pub use contract::{
    Activity, BackgroundTask, Cancellation, CheckRun, EndedTask, ExecutionContext, Printed, Tool,
    ToolImage, ToolOutput,
};
pub use create_directory::CreateDirectory;
pub use edit_file::EditFile;
pub use git_diff::GitDiff;
pub use glob_files::GlobFiles;
pub use grep_files::GrepFiles;
pub use mutation::{Applied, ChangeSpan, Occurrence, Prepared, Preview};
pub use read_file::ReadFile;
pub use read_tool_result::ReadToolResult;
pub use registry::Registry;
pub use rename_file::RenameFile;
pub use result_store::{Handle, Preview as ResultPreview, Store};
pub use rune_exec::EnvironmentPolicy;
pub use syntax_diagnostics::SyntaxDiagnostics;
pub use update_plan::{PlanUpdate, UpdatePlan};
pub use vision::{ImageAnalysis, Vision, VisionBackend, VisionSource};
pub use web::{
    FetchBackend, Fetched, SearchBackend, SearchFilters, SearchResult, WebFetch, WebSearch,
};
pub use workspace::{FileLimits, ResolvedPath, Walker, resolve};
pub use write_file::WriteFile;
