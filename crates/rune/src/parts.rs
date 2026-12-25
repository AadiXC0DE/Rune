//! What a session runs with, made from the settings in one place.
//!
//! The terminal, `rune ask` and what is built on it, and the editor server all
//! start here. A host takes [`Parts`] apart by naming every field, so a part
//! added later is a compile error in each host until it is used there or named
//! as not needed. What a host goes without is said in [`hosts`](crate::hosts)
//! and read here.

use std::sync::Arc;

use camino::Utf8Path;
use rune_agent::Cancellation;
use rune_context::mcp::Client;
use rune_core::budget::{Budget, LimitName};
use rune_core::config::{Hook, Layer, PermissionMode, Settings};
use rune_core::error::Result;
use rune_core::paths::Paths;
use rune_net::message::ToolSpec;
use rune_net::transport::Endpoint;
use rune_policy::rules::RuleSet;
use rune_tools::ask_user::{Answerer, Unavailable};
use rune_tools::contract::ExecutionContext;
use rune_tools::skill::{Catalog, Fixed};
use rune_tools::{FileLimits, Registry, inventory};

use crate::auto_review::AutoReview;
use crate::helper_usage::HelperUsage;
use crate::hosts::Host;
use crate::mcp::{LateWarning, Panel};
use crate::provider_setup::CompatSource;
use crate::spend::PriceBook;

/// Where a session comes from.
pub enum Start {
    /// It begins. A server that fails once it runs is told of through this.
    Fresh(LateWarning),
    /// It goes on, on another connection, with the hooks and servers it has.
    /// What was said when it began is not said again.
    Moved {
        hooks: Vec<Hook>,
        client: Option<Arc<Client>>,
    },
    /// It is none: a connection that opens sessions and runs nothing itself.
    Idle,
}

/// The parts of a session.
pub struct Parts {
    /// The settings as the session uses them: with the project's approved hooks
    /// after the user's, the names of the command tools that only read, and
    /// without the helper models this provider does not serve.
    pub settings: Settings,
    pub endpoint: Endpoint,
    /// How requests are shaped, per model.
    pub compat: CompatSource,
    pub prices: PriceBook,
    /// Requests made outside the conversation, waiting to be counted.
    pub helper_usage: HelperUsage,
    pub rules: RuleSet,
    pub registry: Registry,
    /// What the model is offered, MCP tools that are offered one by one included.
    pub tools: Vec<ToolSpec>,
    /// Runs `subagent` calls.
    pub subagent: Option<Arc<crate::subagent::Bridge>>,
    /// The configured MCP servers.
    pub servers: Panel,
    /// Their client, when their tools are offered one by one.
    pub direct: Option<Arc<Client>>,
    /// Settles what no rule decides, in `auto` mode.
    pub review: AutoReview,
    /// The folder, sandbox, network and environment of its commands.
    pub context: ExecutionContext,
    /// What to tell the user at the start.
    pub notices: Vec<String>,
}

/// Which session is built, beside its settings.
#[derive(Clone)]
pub struct Place<'a> {
    pub host: &'a Host,
    pub paths: &'a Paths,
    pub workspace: &'a Utf8Path,
    /// Who answers what the model asks, in a host with someone there.
    pub questions: Option<Arc<dyn Answerer>>,
    /// Ends calls of MCP tools that are found by search.
    pub cancellation: Cancellation,
}

/// Builds the parts of a session that sends to `endpoint`.
pub fn ready(
    place: &Place<'_>,
    settings: &Settings,
    endpoint: Endpoint,
    start: Start,
) -> Result<Parts> {
    let Place {
        host,
        paths,
        workspace,
        ..
    } = place;
    let mut settings = settings.clone();
    let moved = matches!(start, Start::Moved { .. });
    let idle = matches!(start, Start::Idle);
    let mut notices = if settings.provider.is_configured() {
        crate::connections::keep_served_helpers(&mut settings, paths, moved)
    } else {
        Vec::new()
    };
    size_skill_list(&mut settings);
    let helper_usage = HelperUsage::default();
    let mut tools = Tools::load(place, &mut settings, &helper_usage)?;
    let mut servers = Panel::new(None, Vec::new());
    if tools.subagent.is_some() {
        notices.extend(crate::subagent::model_problem(&settings, paths));
    }
    if !moved {
        notices.append(&mut tools.notices);
        notices.extend(crate::subfolder::settings_line(workspace));
        notices.extend(unapproved_project_rules(&settings));
        notices.append(&mut settings.notices);
    }
    match start {
        Start::Moved { hooks, client } => {
            settings.hooks = hooks;
            servers = Panel::new(client, Vec::new());
        }
        Start::Fresh(late) => {
            // Approved project hooks run after the user's of the same event.
            let project = crate::project_trust::session_hooks(paths, workspace)?;
            notices.extend(project.warnings());
            settings.hooks.extend(project.hooks);
            if host.servers.is_there()
                && let Some(connection) =
                    crate::mcp::connect_interactive(&settings, paths, workspace, late)?
            {
                notices.extend(connection.warnings);
                servers = Panel::new(connection.client, connection.servers);
            }
        }
        Start::Idle => {}
    }
    let Tools {
        mut registry,
        subagent,
        catalog,
        rules,
        ..
    } = tools;
    let direct = match servers.client() {
        Some(client) => crate::mcp::attach(
            client,
            &settings,
            &mut registry,
            catalog,
            place.cancellation.clone(),
        )?,
        None => None,
    };
    let mut tools = inventory::advertisement(&registry);
    if let Some(client) = &direct {
        crate::mcp::append_tools(&mut tools, client)?;
    }
    let reviews = host.reviewer.is_there()
        && (host.other_modes.is_there() || settings.permission_mode == PermissionMode::Auto);
    let reviewer = if reviews {
        crate::auto_review::build(&settings, paths, helper_usage.clone())?
    } else {
        None
    };
    let review = AutoReview::new(reviewer, &settings.limits);
    let context = crate::sandbox::context(&settings, workspace)?;
    if !idle {
        if host.remembered.is_there() {
            crate::connections::remember(paths, &settings);
        }
        crate::provider_setup::refresh_catalog_in_background(&settings, paths);
    }
    Ok(Parts {
        compat: CompatSource::from_settings(&settings),
        prices: PriceBook::new(&settings, paths),
        settings,
        endpoint,
        helper_usage,
        rules,
        registry,
        tools,
        subagent,
        servers,
        direct,
        review,
        context,
        notices,
    })
}

/// The tools of a session before any server is asked for more.
struct Tools {
    registry: Registry,
    subagent: Option<Arc<crate::subagent::Bridge>>,
    /// The skills, for the search that covers servers as well.
    catalog: Arc<dyn Catalog>,
    rules: RuleSet,
    /// Why command tools and files of instructions were left out.
    notices: Vec<String>,
}

impl Tools {
    fn load(
        place: &Place<'_>,
        settings: &mut Settings,
        helper_usage: &HelperUsage,
    ) -> Result<Self> {
        let Place {
            host,
            paths,
            workspace,
            ..
        } = place;
        // Before the rules, so a command tool that only reads is allowed like
        // the built-in readers.
        let mut command_tools = crate::command_tools::load(settings, paths, workspace);
        settings.read_only_tools = command_tools.read_only_names();
        // Checked here, so a bad rule stops the session from opening, not a turn.
        let rules = crate::permissions::validated(settings)?;
        let (skills, left_out) = skills(settings, paths, workspace)?;
        let mut notices = command_tools.notices();
        notices.extend(left_out);
        notices.extend(crate::permissions::idle_rules(
            settings,
            workspace,
            &command_tools.all_names(),
        ));
        let catalog: Arc<dyn Catalog> = Arc::new(Fixed::new(skills));
        let file_limits = FileLimits::from_budget(&settings.limits);
        let mut registry = inventory::builtin_with_vision(
            &file_limits,
            &settings.limits,
            &paths.managed_skills_dir(),
            crate::web_client::backends(settings, paths),
            place
                .questions
                .clone()
                .unwrap_or_else(|| Arc::new(Unavailable)),
            Arc::clone(&catalog),
            crate::vision_client::backend(settings, paths, Some(helper_usage.clone()))?,
        )?;
        // Chosen once for the session, so the request prefix stays stable after `/model`.
        inventory::tailor(
            &mut registry,
            &inventory::Tailoring {
                workspace,
                interactive: host.new_skills.is_there(),
                edit_tool: rune_net::compat::edit_tool(settings.edit_tool, &settings.model),
            },
        );
        command_tools.register(&mut registry, &file_limits);
        let subagent = if host.subagents.is_there() {
            Some(crate::subagent::register(
                &mut registry,
                settings,
                paths,
                workspace,
                &rules,
            )?)
        } else {
            None
        };
        if let Some(text) = rune_tools::tool_text::from_env()? {
            registry.set_tool_text(text)?;
        }
        Ok(Self {
            registry,
            subagent,
            catalog,
            rules,
            notices,
        })
    }
}

/// The skills of a workspace, and a line for each file of instructions, command
/// and skill that is left out because it cannot be read.
pub fn skills(
    settings: &Settings,
    paths: &Paths,
    workspace: &Utf8Path,
) -> Result<(Vec<rune_context::Skill>, Vec<String>)> {
    let home = rune_core::paths::home_directory();
    let found = rune_context::skills::scan(workspace, home.as_deref(), &paths.config_root)?;
    let options = rune_context::Options {
        enabled: settings.context,
        ..rune_context::Options::new(workspace, home.as_deref(), &paths.config_root)
    };
    let left_out = rune_context::left_out(&options, &found.warnings);
    Ok((found.skills, left_out))
}

/// The settings a session of `place` runs with and the tools it offers before any
/// server is started, for `rune prompt`, which shows what is sent.
pub fn advertised(place: &Place<'_>, settings: &Settings) -> Result<(Settings, Vec<ToolSpec>)> {
    let mut settings = settings.clone();
    size_skill_list(&mut settings);
    let tools = Tools::load(place, &mut settings, &HelperUsage::default())?;
    Ok((settings, inventory::advertisement(&tools.registry)))
}

/// The notice for project `allow` rules that do not apply until approved.
fn unapproved_project_rules(settings: &Settings) -> Option<String> {
    let count = crate::permissions::project_allow_rules(settings).len();
    (count > 0 && !settings.project_allow_approved).then(|| {
        format!(
            "{count} allow rule(s) in .rune.toml are not approved and do not apply; review them with rune projects status"
        )
    })
}

/// Sizes the list of skills by the window the user declared.
///
/// A fixed size is wrong at both ends: too small for a model with a large
/// window, wasting room it has, and too large for a small one, crowding out
/// the conversation. A size the user set is not this program's to overwrite,
/// and a window nobody declared is a guess: sizing by it would shrink the list
/// for every model that states none.
fn size_skill_list(settings: &mut Settings) {
    let limits = &mut settings.limits;
    if limits.source(LimitName::SkillCatalogBytes).is_some() {
        return;
    }
    let derived = rune_core::budget::skill_catalog_bytes(settings.context_window);
    // Always inside the limit's own range, which the derivation keeps to.
    // Reported as a default, because nobody set it: naming the user file would
    // send a reader to look for a line that is not there.
    let _ = limits.set(
        LimitName::SkillCatalogBytes,
        Budget::Bounded(derived),
        Layer::Default,
    );
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;

    #[test]
    fn unapproved_project_allow_rules_are_noticed() {
        let rule = |decision| rune_core::config::ConfiguredRule {
            tool: "shell".to_owned(),
            pattern: "curl*".to_owned(),
            decision,
            workspace: None,
            saved: None,
        };
        let mut settings = Settings::default();
        assert_eq!(unapproved_project_rules(&settings), None);
        settings.project_rules = vec![rule(rune_core::config::RuleDecision::Deny)];
        assert_eq!(unapproved_project_rules(&settings), None);
        settings.project_rules = vec![
            rule(rune_core::config::RuleDecision::Allow),
            rule(rune_core::config::RuleDecision::Allow),
        ];
        assert_eq!(
            unapproved_project_rules(&settings).as_deref(),
            Some(
                "2 allow rule(s) in .rune.toml are not approved and do not apply; review them with rune projects status"
            )
        );
        settings.project_allow_approved = true;
        assert_eq!(unapproved_project_rules(&settings), None);
    }

    /// The bytes the list of skills gets with this window declared.
    fn skill_bytes(window: Option<u64>, chosen: Option<u64>) -> u64 {
        let mut settings = Settings {
            context_window: window,
            ..Settings::default()
        };
        if let Some(bytes) = chosen {
            settings
                .limits
                .set(
                    LimitName::SkillCatalogBytes,
                    Budget::Bounded(bytes),
                    Layer::User,
                )
                .expect("set");
        }
        size_skill_list(&mut settings);
        settings.limits.get_bytes(LimitName::SkillCatalogBytes)
    }

    #[test]
    fn the_list_of_skills_is_sized_by_a_declared_window_only() {
        assert!(skill_bytes(Some(8_000), None) < skill_bytes(Some(2_000_000), None));
        // The compiled window is a guess, so nothing is derived from it.
        assert_eq!(
            skill_bytes(None, None),
            rune_core::budget::SKILL_CATALOG_FALLBACK_BYTES
        );
        // A size someone chose stays.
        assert_eq!(skill_bytes(Some(2_000_000), Some(1234)), 1234);
    }
}
