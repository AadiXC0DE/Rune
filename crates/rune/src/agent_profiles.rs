//! Applying agent profiles to a run, and listing them.
//!
//! The format and discovery live in `rune_core::agent_profile`. This module is
//! where a chosen profile meets the rest of the harness: the settings a launch
//! resolves, the tools a host advertises, the text added to its instructions,
//! and the `rune agents` listing.

use std::fmt::Write as _;

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::agent_profile::{self, AgentProfile, Approval};
use rune_core::config::{Layer, Settings, provider_key};
use rune_core::error::{Result, RuneError};
use rune_core::paths::Paths;
use rune_net::message::ToolSpec;
use serde::Serialize;

use crate::cli::Launch;
use crate::project_trust::{Files, Kind};

/// What the user approved of the project's profiles, by name and text.
///
/// Damaged records approve nothing, because a profile refused by mistake is
/// recoverable and one granted by mistake is not.
pub fn approvals(paths: &Paths, workspace: &Utf8Path) -> impl Fn(&str, &str) -> Approval {
    let files = Files::load(paths, workspace).ok();
    move |name, text| {
        files.as_ref().map_or(Approval::None, |files| {
            files.approval(Kind::Profile, name, text)
        })
    }
}

/// The profiles this workspace can use, with what kept others out.
pub fn discover(paths: &Paths, workspace: &Utf8Path) -> agent_profile::Discovery {
    agent_profile::discover(
        workspace,
        Some(&paths.config_root),
        &approvals(paths, workspace),
    )
}

/// Loads a profile by name for this workspace, with the trust gate applied.
pub fn load(paths: &Paths, workspace: &Utf8Path, name: &str) -> Result<AgentProfile> {
    agent_profile::require(
        workspace,
        Some(&paths.config_root),
        name,
        &approvals(paths, workspace),
    )
}

/// Applies the profile named by `--agent` to the resolved settings.
///
/// A value given by its own flag wins over the profile's, so `--agent fast
/// --model other` runs the profile on the other model. Everything the profile
/// sets is recorded as coming from the command line, where it was chosen.
pub fn apply_launch(
    launch: &Launch,
    paths: &Paths,
    workspace: &Utf8Path,
    settings: &mut Settings,
) -> Result<()> {
    let Some(name) = &launch.agent else {
        return Ok(());
    };
    let profile = load(paths, workspace, name)?;
    if let Some(notice) = profile.unknown_notice() {
        eprintln!("warning: {notice}");
    }
    apply(&profile, launch, settings)
}

/// The model a profile names for a whole session, without its provider. One of
/// another provider than `settings` use is refused: only a subagent can run there
/// while the session stays where it is.
pub fn session_model<'a>(
    profile: &'a AgentProfile,
    settings: &Settings,
) -> Result<Option<&'a str>> {
    let Some(written) = profile.model.as_deref() else {
        return Ok(None);
    };
    let (provider, model) = rune_core::config::split_model(written);
    if let Some(provider) = provider
        && crate::other_provider::key(provider) != provider_key(&settings.provider)
    {
        return Err(RuneError::invalid_field(
            "model",
            format!(
                "agent profile `{}` runs on {provider}, which this session does not use",
                profile.name
            ),
        )
        .with_hint(format!(
            "start with `--provider {provider}`, name a model with `--model`, or let a subagent use the profile"
        )));
    }
    Ok(Some(model))
}

/// Copies a profile's model, effort and permission mode into the settings,
/// leaving the ones a flag named, and keeps the profile for the host.
fn apply(profile: &AgentProfile, launch: &Launch, settings: &mut Settings) -> Result<()> {
    let layer = Layer::CommandLine;
    if launch.model.is_none()
        && let Some(model) = session_model(profile, settings)?
    {
        if settings.model != model {
            settings.context_window = None;
            settings.sources.sources.remove("context_window");
        }
        model.clone_into(&mut settings.model);
        settings.sources.record("model", layer);
    }
    if let Some(effort) = profile.effort.filter(|_| launch.effort.is_none()) {
        settings.effort = effort;
        settings.sources.record("effort", layer);
    }
    if let Some(mode) = profile
        .permission_mode
        .filter(|_| launch.permission_mode.is_none())
    {
        settings.permission_mode = mode;
        settings.sources.record("permission_mode", layer);
    }
    settings.agent = Some(profile.clone());
    Ok(())
}

/// Keeps only the tools a profile allows, in their advertised order. A profile
/// without a list keeps every tool.
pub fn filter_tools(tools: &mut Vec<ToolSpec>, allowed: Option<&[String]>) {
    if let Some(allowed) = allowed {
        tools.retain(|tool| allowed.contains(&tool.name));
    }
}

/// The text a profile adds after the instructions, or `None` when its body is
/// empty.
///
/// It goes after everything that is fixed for the session, so choosing a
/// profile leaves the cached front of the prompt as it was.
pub fn instructions_block(profile: &AgentProfile) -> Option<String> {
    (!profile.instructions.is_empty()).then(|| {
        format!(
            "Agent profile `{}`:\n{}",
            profile.name, profile.instructions
        )
    })
}

/// The update a running session sends when the profile changes, since the
/// instructions it opened with stay as they were.
pub fn switch_update(profile: &AgentProfile) -> String {
    let mut line = format!("Agent profile is now `{}`.", profile.name);
    if let Some(tools) = &profile.tools {
        let _ = write!(line, " Tools offered: {}.", tools.join(", "));
    }
    if !profile.instructions.is_empty() {
        let _ = write!(line, " Its instructions:\n{}", profile.instructions);
    }
    line
}

/// One row of `rune agents`.
#[derive(Debug, Serialize)]
struct Row {
    name: String,
    kind: &'static str,
    origin: &'static str,
    description: Option<String>,
    /// The model the profile names, as it writes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    source: Utf8PathBuf,
    /// For a JSON role, the profile that is used in its place.
    #[serde(skip_serializing_if = "Option::is_none")]
    shadowed_by: Option<Utf8PathBuf>,
}

/// JSON role files in the workspace, by name.
fn json_roles(workspace: &Utf8Path) -> Vec<(String, Utf8PathBuf)> {
    let dir = workspace.join(agent_profile::PROJECT_DIR);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut roles: Vec<(String, Utf8PathBuf)> = entries
        .filter_map(std::result::Result::ok)
        .filter_map(|entry| Utf8PathBuf::from_path_buf(entry.path()).ok())
        .filter(|path| path.extension() == Some("json"))
        .filter_map(|path| {
            let name = path.file_stem()?.to_owned();
            agent_profile::check_name(&name).ok()?;
            Some((name, path))
        })
        .collect();
    roles.sort_unstable();
    roles
}

/// Lists the agent profiles and subagent roles this workspace can use, with
/// where each was read from.
pub fn run_list(paths: &Paths, workspace: &Utf8Path, json: bool) -> Result<String> {
    let found = discover(paths, workspace);
    let mut rows: Vec<Row> = found
        .profiles
        .iter()
        .map(|profile| Row {
            name: profile.name.clone(),
            kind: "profile",
            origin: profile.origin.as_str(),
            description: Some(profile.description.clone()),
            model: profile.model.clone(),
            source: profile.source.clone(),
            shadowed_by: None,
        })
        .collect();
    let mut diagnostics = found.diagnostics.clone();
    for (name, source) in json_roles(workspace) {
        let shadowed_by = found.find(&name).map(|profile| profile.source.clone());
        if let Some(profile) = &shadowed_by {
            diagnostics.push(format!(
                "subagent role `{name}`: {profile} is used instead of {source}"
            ));
        }
        rows.push(Row {
            name,
            kind: "role",
            origin: "project",
            description: None,
            model: None,
            source,
            shadowed_by,
        });
    }
    if json {
        return Ok(format!(
            "{}\n",
            serde_json::to_string_pretty(&serde_json::json!({
                "agents": rows,
                "diagnostics": diagnostics,
            }))?
        ));
    }
    let mut out = String::new();
    if rows.is_empty() {
        let _ = writeln!(
            out,
            "no agent profiles; add {}/<name>.md or {}",
            agent_profile::PROJECT_DIR,
            paths
                .config_root
                .join(agent_profile::USER_DIR)
                .join("<name>.md")
        );
    }
    let width = rows.iter().map(|row| row.name.len()).max().unwrap_or(0);
    for row in &rows {
        let what = match row.kind {
            "profile" => row.origin.to_owned(),
            _ => format!("{} role", row.origin),
        };
        let description = row.description.as_deref().unwrap_or("JSON subagent role");
        let model = row.model.as_ref();
        let _ = writeln!(
            out,
            "{:width$}  {what:12}  {description}{}  ({})",
            row.name,
            model.map_or(String::new(), |model| format!("  on {model}")),
            rune_core::paths::display_path(row.source.as_str()),
        );
    }
    for line in &diagnostics {
        let _ = writeln!(out, "warning: {line}");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(name: &str) -> ToolSpec {
        ToolSpec {
            name: name.to_owned(),
            description: String::new(),
            input_schema: serde_json::json!({"type": "object"}),
        }
    }

    fn profile(text: &str) -> AgentProfile {
        AgentProfile::parse(
            "reviewer",
            text,
            agent_profile::Origin::User,
            Utf8Path::new("reviewer.md"),
        )
        .expect("profile")
    }

    #[test]
    fn the_allow_list_filters_the_advertised_tools_in_order() {
        let mut tools = vec![spec("read_file"), spec("shell"), spec("grep")];
        filter_tools(&mut tools, None);
        assert_eq!(tools.len(), 3);
        filter_tools(
            &mut tools,
            Some(&[
                "grep".to_owned(),
                "read_file".to_owned(),
                "absent".to_owned(),
            ]),
        );
        let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(names, ["read_file", "grep"]);
        filter_tools(&mut tools, Some(&[]));
        assert!(tools.is_empty());
    }

    #[test]
    fn a_flag_wins_over_the_profile_and_the_rest_is_applied() {
        let profile = profile(
            "---\ndescription: d\nmodel: small\neffort: low\npermission_mode: ask\n---\nBody\n",
        );
        let mut launch =
            crate::cli::parse(vec!["--model".into(), "chosen".into()], false).expect("launch");
        launch.model = Some("chosen".to_owned());
        let mut settings = Settings {
            model: "chosen".to_owned(),
            ..Settings::default()
        };
        apply(&profile, &launch, &mut settings).expect("applied");
        assert_eq!(settings.model, "chosen");
        assert_eq!(settings.effort, rune_core::config::Effort::Low);
        assert_eq!(
            settings.permission_mode,
            rune_core::config::PermissionMode::Ask
        );
        assert_eq!(settings.source_of("effort"), Layer::CommandLine);
        assert_eq!(
            settings.agent.as_ref().map(|agent| agent.name.as_str()),
            Some("reviewer")
        );

        let launch = crate::cli::parse(Vec::new(), false).expect("launch");
        let mut settings = Settings::default();
        apply(&profile, &launch, &mut settings).expect("applied");
        assert_eq!(settings.model, "small");
    }

    #[test]
    fn a_session_takes_the_model_of_a_profile_only_from_its_own_provider() {
        let profile = profile(
            "---
description: Reads
model: second::small
---
",
        );
        let on = |provider: &str| Settings {
            provider: rune_core::config::parse_provider(provider),
            ..Settings::default()
        };
        let here = session_model(&profile, &on("second")).expect("its provider");
        assert_eq!(here, Some("small"));
        let refused = session_model(&profile, &on("first")).expect_err("another provider");
        assert!(refused.to_string().contains("second"), "{refused}");
    }

    #[test]
    fn the_block_and_the_update_carry_the_body() {
        let with_body = profile("---\ndescription: d\ntools: read_file\n---\nReview only.\n");
        assert_eq!(
            instructions_block(&with_body).as_deref(),
            Some("Agent profile `reviewer`:\nReview only.")
        );
        let update = switch_update(&with_body);
        assert!(
            update.starts_with("Agent profile is now `reviewer`."),
            "{update}"
        );
        assert!(update.contains("Tools offered: read_file."), "{update}");
        assert!(update.ends_with("Review only."), "{update}");
        let empty = profile("---\ndescription: d\n---\n");
        assert_eq!(instructions_block(&empty), None);
        assert_eq!(switch_update(&empty), "Agent profile is now `reviewer`.");
    }
}
