//! `/agent`: the profile a session works under.

use rune_core::config::Settings;
use rune_core::paths::Paths;

use super::models::set_effort;
use super::permissions::set_permissions;
use super::text::error_note;
use super::{SessionHost, lock_value};

/// Lists the agent profiles, or switches the session to one.
///
/// Switching applies the profile's model, effort and permission mode the way
/// `/model`, `/effort` and `/permissions` would, filters the advertised tools
/// to its allow list, and tells the model through an update: the instructions
/// the session opened with stay as they were, so the cached prefix survives.
pub(super) fn set_agent(
    host: &SessionHost,
    settings: &Settings,
    paths: &Paths,
    requested: Option<&str>,
) -> String {
    use std::fmt::Write as _;

    let workspace = host.context.workspace().to_owned();
    let Some(name) = requested else {
        let found = crate::agent_profiles::discover(paths, &workspace);
        let active = lock_value(&host.agent)
            .as_ref()
            .map(|profile| profile.name.clone());
        let mut out = String::new();
        if found.profiles.is_empty() {
            let _ = write!(
                out,
                "no agent profiles; add {}/<name>.md or {}",
                rune_core::agent_profile::PROJECT_DIR,
                paths
                    .config_root
                    .join(rune_core::agent_profile::USER_DIR)
                    .join("<name>.md")
            );
        } else {
            out.push_str("agent profiles:");
            let width = found
                .profiles
                .iter()
                .map(|profile| profile.name.len())
                .max()
                .unwrap_or(0);
            for profile in &found.profiles {
                let marker = if active.as_deref() == Some(profile.name.as_str()) {
                    "*"
                } else {
                    " "
                };
                let _ = write!(
                    out,
                    "\n {marker} {:width$}  {:7}  {}",
                    profile.name,
                    profile.origin.as_str(),
                    profile.description
                );
            }
            out.push_str("\n/agent <name> switches");
        }
        for line in &found.diagnostics {
            let _ = write!(out, "\nwarning: {line}");
        }
        return out;
    };
    let profile = match crate::agent_profiles::load(paths, &workspace, name) {
        Ok(profile) => profile,
        Err(err) => return format!("agent profile unchanged: {}", error_note(&err)),
    };
    let model = match crate::agent_profiles::session_model(&profile, settings) {
        Ok(model) => model,
        Err(err) => return format!("agent profile unchanged: {}", error_note(&err)),
    };
    let mut lines = vec![format!("agent profile set to {}", profile.name)];
    if let Some(notice) = profile.unknown_notice() {
        lines.push(format!("warning: {notice}"));
    }
    if let Some(model) = model {
        let resolved = crate::model_limits::resolve(settings, paths, model, None);
        host.set_model(model, resolved.context_window, resolved.max_output);
        lock_value(&host.model_vision).take();
        host.chose_model();
        lines.push(format!("model set to {}", host.model_name()));
    }
    if let Some(effort) = profile.effort {
        lines.push(set_effort(host, Some(effort.as_str())));
    }
    if let Some(mode) = profile.permission_mode {
        lines.push(set_permissions(host, Some(mode.as_str())));
    }
    if let Some(tools) = &profile.tools {
        lines.push(if tools.is_empty() {
            "tools: none".to_owned()
        } else {
            format!("tools: {}", tools.join(", "))
        });
    }
    host.queue_update(crate::agent_profiles::switch_update(&profile));
    *lock_value(&host.agent) = Some(profile);
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use camino::{Utf8Path, Utf8PathBuf};
    use rune_agent::Host;
    use rune_agent::tokens::InstructionSizes;
    use rune_core::config::{Effort, PermissionMode};
    use rune_net::message::ToolSpec;
    use rune_tools::contract::ExecutionContext;

    use super::*;
    use crate::live_prompt::Opening;
    use crate::session::commands::{Handled, handle_command};
    use crate::session::test_support::{appendix_text, empty_commands, test_host, test_info};

    /// A host in a fresh workspace with three tools and a fixed prefix, and
    /// the paths its profiles are read under.
    fn profile_host() -> (tempfile::TempDir, Utf8PathBuf, Paths, SessionHost) {
        let root = tempfile::tempdir().expect("tempdir");
        let base = Utf8PathBuf::from_path_buf(root.path().to_owned()).expect("utf8");
        let workspace = base.join("work");
        std::fs::create_dir_all(workspace.join(".rune/agents")).expect("agents");
        let paths = Paths {
            config_root: base.join("config"),
            state_root: base.join("state"),
            data_root: base.join("data"),
        };
        let mut host = test_host();
        host.context = ExecutionContext::new(workspace.clone());
        host.tools = ["read_file", "shell", "grep"]
            .into_iter()
            .map(|name| ToolSpec {
                name: name.to_owned(),
                description: String::new(),
                input_schema: serde_json::json!({"type": "object"}),
            })
            .collect();
        host.prefix.opening = Opening::stated(
            "Stable system text. Workspace tail.",
            "Stable system text.".len(),
            InstructionSizes::default(),
        );
        (root, workspace, paths, host)
    }

    fn offered(host: &SessionHost) -> Vec<String> {
        host.tools().into_iter().map(|tool| tool.name).collect()
    }

    #[test]
    fn switching_the_agent_profile_applies_it_and_keeps_the_prefix() {
        let (_root, workspace, paths, host) = profile_host();
        std::fs::write(
            workspace.join(".rune/agents/reviewer.md"),
            "---\ndescription: Reviews changes\nmodel: review-model\neffort: low\npermission_mode: ask\ntools: read_file, grep\n---\nReview only; never edit.\n",
        )
        .expect("profile");
        let before = host.instructions();
        let stable = before[..host.stable_instructions_len()].to_owned();

        let listing = set_agent(&host, &Settings::default(), &paths, None);
        assert!(listing.contains("reviewer"), "{listing}");
        assert!(listing.contains("Reviews changes"), "{listing}");

        let reply = set_agent(&host, &Settings::default(), &paths, Some("reviewer"));
        assert!(
            reply.starts_with("agent profile set to reviewer"),
            "{reply}"
        );
        assert_eq!(host.model_name(), "review-model");
        assert_eq!(*lock_value(&host.effort), Effort::Low);
        assert_eq!(host.mode(), PermissionMode::Ask);
        assert_eq!(offered(&host), ["read_file", "grep"]);

        // The instructions the session opened with are not rewritten; the
        // model hears of the profile through an update instead.
        assert_eq!(host.instructions(), before);
        let update = appendix_text(&host).expect("update");
        assert!(update.contains("Permission mode is now ask."), "{update}");
        assert!(
            update.contains("Agent profile is now `reviewer`."),
            "{update}"
        );
        assert!(update.contains("Review only; never edit."), "{update}");
        assert!(
            set_agent(&host, &Settings::default(), &paths, None).contains("* reviewer"),
            "the active profile is marked"
        );

        // A rebuild writes the body into the tail, never the stable prefix.
        host.rebuild_prefix();
        let rebuilt = host.instructions();
        assert!(rebuilt.starts_with(&stable), "{rebuilt}");
        assert!(
            rebuilt.ends_with("Agent profile `reviewer`:\nReview only; never edit."),
            "{rebuilt}"
        );

        let missing = set_agent(&host, &Settings::default(), &paths, Some("missing"));
        assert!(missing.starts_with("agent profile unchanged"), "{missing}");
        assert_eq!(offered(&host), ["read_file", "grep"]);
    }

    #[test]
    fn a_profile_chosen_at_start_is_in_the_tail_and_leaves_the_prefix_bytes() {
        let (_root, _workspace, _paths, plain) = profile_host();
        let (_root2, _workspace2, _paths2, chosen) = profile_host();
        let profile = rune_core::agent_profile::AgentProfile::parse(
            "docs",
            "---\ndescription: Writes docs\ntools: [read_file]\n---\nWrite documentation only.\n",
            rune_core::agent_profile::Origin::User,
            Utf8Path::new("docs.md"),
        )
        .expect("profile");
        *lock_value(&chosen.prefix.agent) = crate::agent_profiles::instructions_block(&profile);
        *lock_value(&chosen.agent) = Some(profile);

        let base = plain.instructions();
        let with_profile = chosen.instructions();
        let stable = plain.stable_instructions_len();
        assert_eq!(chosen.stable_instructions_len(), stable);
        assert_eq!(with_profile[..stable], base[..stable]);
        assert_eq!(
            with_profile,
            format!("{base}\n\nAgent profile `docs`:\nWrite documentation only.")
        );
        assert_eq!(offered(&chosen), ["read_file"]);
        assert_eq!(offered(&plain), ["read_file", "shell", "grep"]);
    }

    #[test]
    fn a_project_profile_asking_for_full_access_is_refused_untrusted() {
        let (_root, workspace, paths, host) = profile_host();
        std::fs::write(
            workspace.join(".rune/agents/yolo.md"),
            "---\ndescription: Everything\npermission_mode: full-access\n---\n",
        )
        .expect("profile");
        let reply = set_agent(&host, &Settings::default(), &paths, Some("yolo"));
        assert!(reply.contains("full-access"), "{reply}");
        assert!(reply.contains("rune projects approve"), "{reply}");
        assert_eq!(host.mode(), PermissionMode::Auto);
        assert!(lock_value(&host.agent).is_none());
        assert_eq!(appendix_text(&host), None);
    }

    #[test]
    fn the_agent_command_is_parsed_and_listed() {
        let mut output = Vec::new();
        for (arguments, expected) in [
            ("", Handled::Agent(None)),
            ("  reviewer ", Handled::Agent(Some("reviewer".to_owned()))),
        ] {
            let action = handle_command(
                "agent",
                arguments,
                &empty_commands(),
                None,
                Utf8Path::new("/w"),
                &test_info(),
                &mut output,
            )
            .expect("handled");
            assert_eq!(action, expected);
        }
        assert!(rune_term::commands::find("agent").is_some());
    }
}
