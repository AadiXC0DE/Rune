//! The permission mode and the rules of a session: `/permissions`, `/network` and
//! the key that steps through the modes.

use std::sync::Mutex;

use camino::Utf8PathBuf;
use rune_core::config::{PermissionMode, Settings};
use rune_core::error::{ErrorCode, RuneError};
use rune_policy::rules::RuleSet;
use rune_term::shell::Input;

use super::commands::Step;
use super::composer::take_submission;
use super::line::Conversation;
use super::{SessionHost, lock_value};

impl SessionHost {
    /// Whether plan mode refuses a tool, whatever the rules say of it.
    pub(super) fn refused_by_plan(&self, name: &str) -> bool {
        self.planning.load(std::sync::atomic::Ordering::Relaxed)
            && name != "update_plan"
            && !self
                .registry
                .get(name)
                .is_some_and(rune_tools::Tool::is_read_only)
    }

    /// Says once that commands run without a sandbox on Windows.
    pub(super) fn note_unsandboxed(&self) {
        if let Some(paths) = &self.usage_paths
            && let Some(notice) =
                crate::sandbox::windows_notice(&self.permission_settings, &paths.state_root)
        {
            self.checkpoint_notice(notice.to_owned());
        }
    }

    /// The settings the rules are built from, with the user rules as this
    /// session has them.
    fn rule_settings(&self) -> Settings {
        let mut settings = self.permission_settings.clone();
        settings
            .user_rules
            .clone_from(&lock_value(&self.user_rules));
        settings.permission_mode = self.mode();
        settings
    }

    /// The user file approvals are saved to.
    pub(super) fn user_config_file(&self) -> Option<Utf8PathBuf> {
        self.permission_settings
            .user_config_path
            .clone()
            .or_else(|| {
                self.usage_paths
                    .as_ref()
                    .map(|paths| paths.config_file(std::env::var("RUNE_CONFIG").ok().as_deref()))
            })
    }

    /// The workspace a saved rule is limited to, as a person writes its path.
    pub(super) fn rule_workspace(&self) -> Utf8PathBuf {
        let workspace = self
            .permission_settings
            .workspace
            .clone()
            .unwrap_or_else(|| rune_policy::trust::canonical_workspace(self.context.workspace()));
        rune_core::paths::display_path(workspace.as_str()).into()
    }

    /// Returns the model the session is sending to.
    /// Returns the permission mode in force.
    pub(super) fn mode(&self) -> PermissionMode {
        *self
            .mode
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Conversation<'_> {
    /// `/plan`: turns plan mode on, with a first task that is sent, or off.
    pub(super) fn plan_mode(&self, argument: Option<String>, note: &mut dyn FnMut(String)) -> Step {
        let host = self.host;
        let leave = argument.as_deref() == Some("off");
        host.planning
            .store(!leave, std::sync::atomic::Ordering::Relaxed);
        host.keep_choice();
        if leave {
            note("plan mode is off; changes and commands may run again".to_owned());
        } else {
            note(format!(
                "plan mode is on: Rune reads and plans, and changes nothing{}; /plan off leaves it",
                super::plan_model::note(host)
            ));
            if let Some(task) = argument {
                // As if it had been typed at the prompt, with the images of the draft.
                let images = std::mem::take(&mut *lock_value(&host.drafts.pending_images));
                take_submission(host, &Input::Prompt(task.clone()), images);
                return Step::Retry(task);
            }
        }
        Step::Continue
    }
}

pub(super) fn set_network(host: &SessionHost, requested: Option<&str>) -> String {
    use std::sync::atomic::Ordering;
    let state = |on: bool| if on { "on" } else { "off" };
    match requested {
        None => {
            let on = host.network.load(Ordering::Relaxed);
            let hosts = host.permission_settings.network_hosts.as_ref();
            let only = hosts.filter(|_| !on).map_or_else(String::new, |hosts| {
                format!(", except for {}", crate::sandbox::listed_hosts(hosts))
            });
            let offline = if lock_value(&host.endpoint).offline {
                " (offline mode overrides it)"
            } else {
                ""
            };
            format!("shell network: {}{only}{offline}", state(on))
        }
        Some(choice @ ("on" | "off")) => {
            let on = choice == "on";
            if host.network.swap(on, Ordering::Relaxed) != on {
                host.queue_update(
                    if on {
                        "Commands now have network access."
                    } else {
                        "Commands no longer have network access."
                    }
                    .to_owned(),
                );
            }
            format!("shell network: {} for this session", state(on))
        }
        Some(_) => "usage: /network on|off".to_owned(),
    }
}

/// Shows the reasoning effort, or sets it when a level is named.
///
/// Only a level the provider's dialect can express is accepted, so the
/// setting never claims an effort the request cannot carry.
/// Locks the session's rules, which a poisoned lock does not invalidate.
pub(super) fn lock_rules(rules: &Mutex<RuleSet>) -> std::sync::MutexGuard<'_, RuleSet> {
    rules
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Shows the permission mode, or switches it for the calls that follow.
///
/// The rules are rebuilt from the session's settings for the new mode, so
/// the switch is the same as having started in it. Moving to a mode that
/// allows less also forgets what was approved for the session.
pub(super) fn set_permissions(host: &SessionHost, requested: Option<&str>) -> String {
    let current = host.mode();
    let Some(requested) = requested else {
        return permissions_panel(host);
    };
    if let Some(number) = requested.strip_prefix("delete") {
        return delete_rule(host, number.trim());
    }
    let Some(mode) = PermissionMode::from_name(requested) else {
        return format!("`{requested}` is not a permission mode; choose ask, auto, or full-access");
    };
    let mut settings = host.rule_settings();
    settings.permission_mode = mode;
    let rules = match crate::permissions::validated(&settings) {
        Ok(rules) => rules,
        Err(err) => return format!("permissions unchanged: {err}"),
    };
    *lock_rules(&host.rules) = rules;
    *host
        .mode
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = mode;
    host.mode_set
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let name = match mode {
        PermissionMode::Ask => "ask",
        PermissionMode::Auto => "auto",
        PermissionMode::FullAccess => "full-access",
    };
    host.queue_update(format!("Permission mode is now {name}."));
    if mode < current
        && let Ok(mut grants) = host.approvals.grants.lock()
    {
        grants.clear();
    }
    format!(
        "permissions set to {} for the calls that follow",
        mode.label()
    )
}

/// A configured rule as `/permissions` lists it: `allow shell "git status *"`.
fn rule_text(rule: &rune_policy::rules::Rule) -> String {
    format!(
        "{} {} {:?}",
        rule.outcome.as_str(),
        rule.tool.escape_debug(),
        rule.pattern
    )
}

/// The mode, the session grants and the configured rules, numbered for
/// `/permissions delete <n>`. Built-in rules are left to `rune permissions`.
fn permissions_panel(host: &SessionHost) -> String {
    use std::fmt::Write as _;

    let mut out = format!(
        "permission mode: {}\nsession grants:\n",
        host.mode().label()
    );
    let grants = lock_value(&host.approvals.grants);
    if grants.is_empty() {
        out.push_str("  (none)\n");
    }
    for grant in grants.entries() {
        let _ = writeln!(out, "  {} {}", grant.tool, grant.target.escape_debug());
    }
    drop(grants);
    out.push_str("saved rules:\n");
    let configured = crate::permissions::configured(&host.rule_settings());
    if configured.is_empty() {
        out.push_str("  (none)\n");
    }
    for (index, entry) in configured.iter().enumerate() {
        let source = match &entry.source {
            crate::permissions::RuleSource::UserFile(_) => "user file".to_owned(),
            crate::permissions::RuleSource::SavedFromPrompt(date) => {
                format!("saved {date}, this project")
            }
            crate::permissions::RuleSource::ProjectFile(_) => "project file".to_owned(),
        };
        let _ = writeln!(
            out,
            "  {}. {}  ({source})",
            index.saturating_add(1),
            rule_text(&entry.rule)
        );
    }
    out.trim_end().to_owned()
}

/// Deletes rule `n` of the panel from the user file and from this session.
fn delete_rule(host: &SessionHost, number: &str) -> String {
    let settings = host.rule_settings();
    let configured = crate::permissions::configured(&settings);
    let Some(n) = number
        .parse::<usize>()
        .ok()
        .filter(|n| (1..=configured.len()).contains(n))
    else {
        return format!("`{number}` is not a saved rule number; /permissions lists them");
    };
    let entry = &configured[n.saturating_sub(1)];
    if let crate::permissions::RuleSource::ProjectFile(path) = &entry.source {
        return format!("rule {n} comes from {path} in the repository; edit that file");
    }
    // User rules come first in the panel, in the order the session holds them.
    let Some(rule) = settings
        .user_rules
        .iter()
        .filter(|rule| crate::permissions::applies_here(rule, &settings))
        .nth(n.saturating_sub(1))
        .cloned()
    else {
        return format!("`{number}` is not a saved rule number; /permissions lists them");
    };
    let Some(path) = host.user_config_file() else {
        return "there is no user configuration file".to_owned();
    };
    let result = rune_policy::settings::update(&path, |old| {
        let old = old.unwrap_or_default();
        let missing = || {
            RuneError::new(
                ErrorCode::InvalidConfiguration,
                format!(
                    "rule {n} is not in a [[permission.rules]] block of {path}; remove it by hand"
                ),
            )
        };
        let text = without_rule_block(old, &rule).ok_or_else(missing)?;
        rune_core::config::from_text::<rune_core::config::UserConfig>(&text)
            .map_err(|_| missing())?;
        Ok(text)
    });
    if let Err(err) = result {
        return err.message().to_owned();
    }
    {
        let mut user_rules = lock_value(&host.user_rules);
        if let Some(position) = user_rules.iter().position(|kept| *kept == rule) {
            user_rules.remove(position);
        }
    }
    lock_rules(&host.rules).remove(&entry.rule);
    format!("deleted rule {n}: {}", rule_text(&entry.rule))
}

/// Removes the first `[[permission.rules]]` block whose fields equal `rule`.
///
/// A block runs from its header line to the line before the next line that
/// starts with `[`, or to the end of the file. Returns None when no block
/// matches.
fn without_rule_block(text: &str, rule: &rune_core::config::ConfiguredRule) -> Option<String> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let starts = |line: &str| line.trim_start().starts_with('[');
    let mut index = 0;
    while index < lines.len() {
        if lines[index].trim() != "[[permission.rules]]" {
            index = index.saturating_add(1);
            continue;
        }
        let end = lines[index.saturating_add(1)..]
            .iter()
            .position(|line| starts(line))
            .map_or(lines.len(), |offset| {
                index.saturating_add(1).saturating_add(offset)
            });
        let block = lines[index..end].concat();
        let parsed = rune_core::config::from_text::<rune_core::config::UserConfig>(&block)
            .ok()
            .and_then(|config| config.permission)
            .map(|table| table.rules);
        if parsed.as_deref() == Some(std::slice::from_ref(rule)) {
            return Some([lines[..index].concat(), lines[end..].concat()].concat());
        }
        index = end;
    }
    None
}

/// Returns the mode Shift+Tab moves to, and whether it plans.
///
/// The cycle is ask, auto, then plan on auto's rules. Full access is never
/// entered this way; leaving it goes to ask.
const fn next_mode(mode: PermissionMode, planning: bool) -> (PermissionMode, bool) {
    match (mode, planning) {
        (_, true) | (PermissionMode::FullAccess, false) => (PermissionMode::Ask, false),
        (PermissionMode::Ask, false) => (PermissionMode::Auto, false),
        (PermissionMode::Auto, false) => (PermissionMode::Auto, true),
    }
}

/// Moves to the next mode of the cycle and returns the line that names it.
pub(super) fn cycle_mode(host: &SessionHost) -> String {
    let planning = host.planning.load(std::sync::atomic::Ordering::Relaxed);
    let current = host.mode();
    let (mode, plan) = next_mode(current, planning);
    if mode != current {
        let message = set_permissions(host, Some(mode.as_str()));
        if host.mode() != mode {
            return message;
        }
    }
    host.planning
        .store(plan, std::sync::atomic::Ordering::Relaxed);
    host.keep_choice();
    if plan && !planning {
        host.queue_update("Plan mode is on: only reads and plan updates run.".to_owned());
    } else if planning && !plan {
        host.queue_update("Plan mode is off; changes and commands may run.".to_owned());
    }
    format!("mode: {}", if plan { "plan" } else { mode.label() })
}

#[cfg(test)]
mod tests {
    use camino::Utf8Path;
    use rune_agent::turn::{self, Host};
    use rune_policy::approval::{ApprovalOutcome, SessionGrant};
    use rune_policy::decision::Outcome;

    use super::*;
    use crate::session::test_support::test_host;

    #[test]
    fn network_command_shows_and_switches_shell_network() {
        let host = test_host();
        assert_eq!(set_network(&host, None), "shell network: off");
        assert!(!host.context().network);
        let mut listed = test_host();
        listed.permission_settings.network_hosts = Some(vec!["npm".to_owned()]);
        assert_eq!(
            set_network(&listed, None),
            "shell network: off, except for npm"
        );
        assert_eq!(
            set_network(&host, Some("on")),
            "shell network: on for this session"
        );
        assert!(host.context().network, "the next call's context has it");
        assert_eq!(set_network(&host, None), "shell network: on");
        assert_eq!(
            set_network(&host, Some("off")),
            "shell network: off for this session"
        );
        assert_eq!(set_network(&host, Some("bogus")), "usage: /network on|off");
        assert!(!host.context().network);
    }

    #[test]
    fn next_mode_never_enters_full_access() {
        use PermissionMode::{Ask, Auto, FullAccess};
        assert_eq!(next_mode(Ask, false), (Auto, false));
        assert_eq!(next_mode(Auto, false), (Auto, true));
        assert_eq!(next_mode(Auto, true), (Ask, false));
        assert_eq!(next_mode(Ask, true), (Ask, false));
        assert_eq!(next_mode(FullAccess, false), (Ask, false));
        assert_eq!(next_mode(FullAccess, true), (Ask, false));
        let mut state = (FullAccess, false);
        for _ in 0..6 {
            state = next_mode(state.0, state.1);
            assert_ne!(state.0, FullAccess);
        }
    }

    #[test]
    fn cycling_the_mode_tells_the_model() {
        let mut host = test_host();
        *host.mode.get_mut().expect("mode") = PermissionMode::Ask;
        assert_eq!(cycle_mode(&host), "mode: auto");
        assert_eq!(host.take_updates(), ["Permission mode is now auto."]);
        assert_eq!(cycle_mode(&host), "mode: plan");
        assert_eq!(host.mode(), PermissionMode::Auto);
        assert!(host.planning.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(
            host.take_updates(),
            ["Plan mode is on: only reads and plan updates run."]
        );
        assert_eq!(cycle_mode(&host), "mode: ask");
        assert!(!host.planning.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(
            host.take_updates(),
            [
                "Permission mode is now ask.",
                "Plan mode is off; changes and commands may run."
            ]
        );
    }

    #[test]
    fn plan_mode_refuses_changes_whatever_the_permission_mode() {
        let mut host = test_host();
        *host.mode.get_mut().expect("mode") = PermissionMode::FullAccess;
        host.registry
            .insert(Box::new(rune_tools::WriteFile))
            .expect("write tool");
        host.registry
            .insert(Box::new(rune_tools::UpdatePlan))
            .expect("plan tool");
        host.planning
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let (write, reason) = Host::decide(&host, "write_file", Some("a.txt"));
        assert_eq!(write, Outcome::Deny);
        assert!(reason.contains("plan mode"), "{reason}");
        assert_eq!(Host::decide(&host, "shell", Some("ls")).0, Outcome::Deny);
        assert_eq!(
            Host::decide(&host, "read_file", Some("a.txt")).0,
            Outcome::Allow
        );
        assert_eq!(Host::decide(&host, "update_plan", None).0, Outcome::Allow);
        host.planning
            .store(false, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            Host::decide(&host, "write_file", Some("a.txt")).0,
            Outcome::Allow
        );
    }

    fn panel_host(settings: Settings) -> SessionHost {
        let mut host = test_host();
        *host.user_rules.get_mut().expect("rules") = settings.user_rules.clone();
        host.permission_settings = settings;
        *host.rules.get_mut().expect("rules") =
            crate::permissions::validated(&host.rule_settings()).expect("rules");
        host
    }

    fn configured_rule(
        tool: &str,
        pattern: &str,
        decision: rune_core::config::RuleDecision,
    ) -> rune_core::config::ConfiguredRule {
        rune_core::config::ConfiguredRule {
            tool: tool.to_owned(),
            pattern: pattern.to_owned(),
            decision,
            workspace: None,
            saved: None,
        }
    }

    #[test]
    fn permissions_panel_lists_rules_with_sources() {
        use rune_core::config::RuleDecision;
        let empty = test_host();
        assert_eq!(
            set_permissions(&empty, None),
            "permission mode: auto\nsession grants:\n  (none)\nsaved rules:\n  (none)"
        );

        let settings = Settings {
            user_config_path: Some(Utf8PathBuf::from("/home/u/config.toml")),
            workspace: Some(Utf8PathBuf::from("/work/app")),
            user_rules: vec![
                configured_rule("shell", "rm *", RuleDecision::Deny),
                rune_core::config::ConfiguredRule {
                    workspace: Some(Utf8PathBuf::from("/work/app")),
                    saved: Some("2026-11-10".to_owned()),
                    ..configured_rule("shell", "docker ps*", RuleDecision::Allow)
                },
                rune_core::config::ConfiguredRule {
                    workspace: Some(Utf8PathBuf::from("/work/other")),
                    ..configured_rule("shell", "make*", RuleDecision::Allow)
                },
            ],
            project_rules: vec![
                configured_rule("write_file", "migrations/*", RuleDecision::Ask),
                configured_rule("shell", "curl*", RuleDecision::Allow),
            ],
            ..Settings::default()
        };
        let host = panel_host(settings);
        host.approvals
            .grants
            .lock()
            .expect("grants")
            .insert(SessionGrant::literal("shell", "npm run e2e"));
        assert_eq!(
            set_permissions(&host, None),
            "permission mode: auto\n\
             session grants:\n  shell npm run e2e\n\
             saved rules:\n\
             \x20 1. deny shell \"rm *\"  (user file)\n\
             \x20 2. allow shell \"docker ps*\"  (saved 2026-11-10, this project)\n\
             \x20 3. ask write_file \"migrations/*\"  (project file)"
        );
    }

    #[test]
    fn deleting_a_saved_rule_rewrites_only_its_block() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf8");
        let config = root.join("config.toml");
        let head = "# rules\ntheme = \"dark\"\n\n[[permission.rules]]\n# no rm\ntool = \"shell\"\nmatch = \"rm *\"\ndecision = \"deny\"\n\n";
        let saved = "[[permission.rules]]\ntool = \"shell\"\nmatch = \"docker ps*\"\ndecision = \"allow\"\nworkspace = \"/work/app\"\nsaved = \"2026-11-10\"\n\n";
        let tail = "[limits]\nmax_agent_steps = 40\n";
        rune_core::paths::write_private(&config, &format!("{head}{saved}{tail}")).expect("config");
        let mut settings = rune_core::config::load(
            None,
            Some(&config),
            &rune_core::config::EnvironmentOverrides::default(),
        );
        assert_eq!(settings.user_rules.len(), 2, "{:?}", settings.diagnostics);
        settings.workspace = Some(Utf8PathBuf::from("/work/app"));
        let host = panel_host(settings);
        assert_eq!(host.decide("shell", Some("docker ps")).0, Outcome::Allow);

        assert_eq!(
            set_permissions(&host, Some("delete 2")),
            "deleted rule 2: allow shell \"docker ps*\""
        );
        assert_eq!(
            std::fs::read_to_string(&config).expect("read"),
            format!("{head}{tail}")
        );
        assert_eq!(host.decide("shell", Some("docker ps")).0, Outcome::Ask);
        // A rebuild for another mode keeps the deletion and the other rule.
        set_permissions(&host, Some("auto"));
        assert_eq!(host.decide("shell", Some("docker ps")).0, Outcome::Ask);
        assert_eq!(host.decide("shell", Some("rm -rf x")).0, Outcome::Deny);
        assert!(
            set_permissions(&host, None)
                .ends_with("saved rules:\n  1. deny shell \"rm *\"  (user file)")
        );
        assert_eq!(
            set_permissions(&host, Some("delete 5")),
            "`5` is not a saved rule number; /permissions lists them"
        );

        // A rule written another way is not rewritten.
        let inline = "permission = { rules = [{ tool = \"shell\", match = \"rm *\", decision = \"deny\" }] }\n";
        rune_core::paths::write_private(&config, inline).expect("config");
        let mut settings = rune_core::config::load(
            None,
            Some(&config),
            &rune_core::config::EnvironmentOverrides::default(),
        );
        settings.workspace = Some(Utf8PathBuf::from("/work/app"));
        let host = panel_host(settings);
        assert_eq!(
            set_permissions(&host, Some("delete 1")),
            format!("rule 1 is not in a [[permission.rules]] block of {config}; remove it by hand")
        );
        assert_eq!(std::fs::read_to_string(&config).expect("read"), inline);
        assert_eq!(host.decide("shell", Some("rm -rf x")).0, Outcome::Deny);
    }

    #[test]
    fn project_rules_cannot_be_deleted_here() {
        let settings = Settings {
            workspace: Some(Utf8PathBuf::from("/work/app")),
            project_rules: vec![configured_rule(
                "shell",
                "rm *",
                rune_core::config::RuleDecision::Deny,
            )],
            ..Settings::default()
        };
        let host = panel_host(settings);
        assert_eq!(
            set_permissions(&host, Some("delete 1")),
            format!(
                "rule 1 comes from {} in the repository; edit that file",
                Utf8Path::new("/work/app").join(".rune.toml")
            )
        );
        assert_eq!(host.decide("shell", Some("rm -rf x")).0, Outcome::Deny);
    }

    #[test]
    fn permissions_switch_the_mode_and_rules_and_forget_grants_when_narrowed() {
        let host = test_host();
        assert!(set_permissions(&host, None).starts_with("permission mode: auto\n"));
        // Auto allows a routine test command; ask leaves it to the mode default.
        let (before, _) = host.decide("shell", Some("cargo test"));
        assert_eq!(before, Outcome::Allow);
        ApprovalOutcome::RememberForSession.apply(
            &mut host.approvals.grants.lock().expect("grants"),
            &rune_policy::approval::Scope::new("shell", "npm run e2e"),
        );
        assert_eq!(
            set_permissions(&host, Some("ask")),
            "permissions set to ask for the calls that follow"
        );
        assert_eq!(host.mode(), PermissionMode::Ask);
        let (after, _) = turn::decide_call_in_workspace(
            &lock_rules(&host.rules),
            host.mode(),
            "shell",
            Some("cargo test"),
            host.context.workspace(),
        );
        assert_ne!(after, Outcome::Allow);
        assert!(
            !host
                .approvals
                .grants
                .lock()
                .expect("grants")
                .allows("shell", "npm run e2e")
        );
        assert!(set_permissions(&host, Some("sideways")).contains("not a permission mode"));
        assert_eq!(host.mode(), PermissionMode::Ask);
        set_permissions(&host, Some("yolo"));
        assert_eq!(host.mode(), PermissionMode::FullAccess);
    }
}
