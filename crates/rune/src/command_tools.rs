//! Command tools from the user configuration and the project, the project's
//! only as the user approved them.
//!
//! A definition is read from three places, in order: `[tools.<name>]` tables of
//! the user configuration, `<config root>/tools/<name>.toml`, and
//! `.rune/tools/<name>.toml` in the workspace. The first definition of a name
//! wins; a later one, or one that takes a built-in or MCP name, is refused
//! with a line naming its file.

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::agent_profile::Approval;
use rune_core::config::Settings;
use rune_core::paths::Paths;
use rune_tools::Registry;
use rune_tools::command_tool::{self, CommandTool, Definition};
use rune_tools::workspace::FileLimits;

use crate::project_trust::{Files, Kind};

/// The project's tool definitions, relative to the workspace.
pub const PROJECT_DIR: &str = ".rune/tools";

/// The user's tool definitions, relative to the configuration root.
pub const USER_DIR: &str = "tools";

/// Where a definition came from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Origin {
    /// The user configuration file or the user's tools directory.
    User,
    /// The project's tools directory.
    Project,
}

impl Origin {
    /// The word shown beside a tool.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

/// The command tools a run offers, and why any were left out.
#[derive(Clone, Debug, Default)]
pub struct Loaded {
    /// Usable definitions with where each came from, in the order read.
    pub tools: Vec<(Definition, Origin)>,
    /// One line per definition that was refused.
    pub problems: Vec<String>,
    /// Project definition files left unread because the project is not trusted.
    pub skipped: Vec<Utf8PathBuf>,
    /// The line about project tools and agent profiles that are not as the
    /// user approved them.
    pub held: Option<String>,
}

/// Reads every command tool definition the run may use.
#[must_use]
pub fn load(settings: &Settings, paths: &Paths, workspace: &Utf8Path) -> Loaded {
    let mut loaded = Loaded::default();
    let config_file = settings
        .user_config_path
        .clone()
        .unwrap_or_else(|| paths.config_root.join("config.toml"));
    for (name, value) in &settings.command_tools {
        match Definition::parse(name, value, &config_file) {
            Ok(definition) => loaded.accept(definition, Origin::User),
            Err(problem) => loaded.problems.push(problem),
        }
    }
    loaded.read(
        &paths.config_root.join(USER_DIR),
        Origin::User,
        &mut |_, _| true,
    );

    let project_dir = workspace.join(PROJECT_DIR);
    let project_files = definition_files(&project_dir);
    if !project_files.is_empty()
        || workspace
            .join(rune_core::agent_profile::PROJECT_DIR)
            .is_dir()
    {
        match Files::load(paths, workspace) {
            Ok(files) if files.trusted() => {
                loaded.read(&project_dir, Origin::Project, &mut |name, text| {
                    files.approval(Kind::Tool, name, text) == Approval::Approved
                });
                loaded.held = files.notice(workspace);
            }
            Ok(_) => loaded.skipped = project_files,
            Err(err) => {
                loaded.problems.push(format!(
                    "project command tools in {PROJECT_DIR} were skipped: the trust records \
                     could not be read: {}",
                    err.message()
                ));
                loaded.skipped = project_files;
            }
        }
    }
    loaded
}

/// The `*.toml` files of a directory, sorted; none when it is missing.
fn definition_files(directory: &Utf8Path) -> Vec<Utf8PathBuf> {
    let Ok(entries) = directory.read_dir_utf8() else {
        return Vec::new();
    };
    let mut files: Vec<Utf8PathBuf> = entries
        .filter_map(Result::ok)
        .map(camino::Utf8DirEntry::into_path)
        .filter(|path| path.extension() == Some("toml") && path.is_file())
        .collect();
    files.sort_unstable();
    files
}

impl Loaded {
    /// Reads one directory of definitions.
    fn read(
        &mut self,
        directory: &Utf8Path,
        origin: Origin,
        accept: &mut dyn FnMut(&str, &str) -> bool,
    ) {
        let found = command_tool::read_directory(directory, accept);
        self.problems.extend(found.problems);
        for definition in found.definitions {
            self.accept(definition, origin);
        }
    }

    /// Keeps a definition unless its name is taken.
    fn accept(&mut self, definition: Definition, origin: Origin) {
        let name = &definition.name;
        let refused = |reason: String| {
            format!(
                "command tool `{name}` in {}: {reason}; it was not loaded",
                definition.source
            )
        };
        if let Some(reason) = command_tool::reserved(name) {
            self.problems.push(refused(reason));
        } else if let Some((first, _)) = self.tools.iter().find(|(known, _)| known.name == *name) {
            self.problems.push(refused(format!(
                "`{name}` is already defined in {}",
                first.source
            )));
        } else {
            self.tools.push((definition, origin));
        }
    }

    /// Names of the user's tools that only read, which are allowed without
    /// asking. A project's tool is not among them even when it says it only
    /// reads: the claim comes from the repository, so the user is asked, or a
    /// rule they wrote allows it.
    #[must_use]
    pub fn read_only_names(&self) -> Vec<String> {
        self.tools
            .iter()
            .filter(|(definition, origin)| definition.read_only && *origin == Origin::User)
            .map(|(definition, _)| definition.name.clone())
            .collect()
    }

    /// Adds every tool to the registry. A name the registry already holds is
    /// refused like any other taken name.
    pub fn register(&mut self, registry: &mut Registry, limits: &FileLimits) {
        let tools = std::mem::take(&mut self.tools);
        for (definition, origin) in tools {
            if registry.contains(&definition.name) {
                self.problems.push(format!(
                    "command tool `{}` in {}: `{}` is the name of a built-in tool; it was not \
                     loaded",
                    definition.name, definition.source, definition.name
                ));
                continue;
            }
            let tool = CommandTool::new(definition.clone(), *limits);
            match registry.insert(Box::new(tool)) {
                Ok(()) => self.tools.push((definition, origin)),
                Err(err) => self.problems.push(format!(
                    "command tool `{}` in {}: {}; it was not loaded",
                    definition.name,
                    definition.source,
                    err.message()
                )),
            }
        }
    }

    /// Every name a definition was found for, those that wait for approval too.
    pub fn all_names(&self) -> Vec<&str> {
        let waiting = self.skipped.iter().filter_map(|path| path.file_stem());
        let tools = self.tools.iter();
        tools
            .map(|(definition, _)| definition.name.as_str())
            .chain(waiting)
            .collect()
    }

    /// What a run says at its start: each refused definition, and the project
    /// tools left out until the user approves them.
    #[must_use]
    pub fn notices(&self) -> Vec<String> {
        let waiting = self.skipped_notice().into_iter().chain(self.held.clone());
        self.problems.iter().cloned().chain(waiting).collect()
    }

    /// The line for project tools left out, when any were.
    #[must_use]
    pub fn skipped_notice(&self) -> Option<String> {
        if self.skipped.is_empty() {
            return None;
        }
        let names: Vec<&str> = self
            .skipped
            .iter()
            .map(|path| path.file_stem().unwrap_or_default())
            .collect();
        Some(format!(
            "project command tools in {PROJECT_DIR} were skipped because the project is not \
             trusted ({}); review them and run rune projects approve",
            names.join(", ")
        ))
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use rune_policy::trust::{self, TrustStore};

    struct Fixture {
        _dir: tempfile::TempDir,
        paths: Paths,
        workspace: Utf8PathBuf,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8");
        let paths = Paths {
            config_root: root.join("config"),
            state_root: root.join("state"),
            data_root: root.join("data"),
        };
        let workspace = root.join("work");
        std::fs::create_dir_all(workspace.join(PROJECT_DIR)).expect("project tools");
        std::fs::create_dir_all(paths.config_root.join(USER_DIR)).expect("user tools");
        rune_core::paths::create_dir_private(&paths.state_root).expect("state");
        Fixture {
            _dir: dir,
            paths,
            workspace,
        }
    }

    fn define(directory: &Utf8Path, name: &str, extra: &str) {
        std::fs::write(
            directory.join(format!("{name}.toml")),
            format!("description = 'The {name} tool.'\ncommand = ['{name}']\n{extra}"),
        )
        .expect("definition");
    }

    fn names(loaded: &Loaded) -> Vec<(&str, Origin)> {
        loaded
            .tools
            .iter()
            .map(|(definition, origin)| (definition.name.as_str(), *origin))
            .collect()
    }

    fn approve(fixture: &Fixture) {
        let workspace = trust::canonical_workspace(&fixture.workspace);
        let mut store = TrustStore::load(&fixture.paths.trust_file()).expect("store");
        store.approve(&workspace);
        store.save(&fixture.paths.trust_file()).expect("saved");
        let mut approvals = crate::project_trust::load(&fixture.paths).expect("approvals");
        approvals.approve_files(&workspace, &crate::project_trust::brought(&workspace));
        approvals.save(&fixture.paths).expect("saved");
    }

    #[test]
    fn a_project_tool_is_absent_until_the_project_is_approved() {
        let fixture = fixture();
        define(&fixture.workspace.join(PROJECT_DIR), "lint", "");
        define(
            &fixture.paths.config_root.join(USER_DIR),
            "count",
            "read_only = true\n",
        );

        let loaded = load(&Settings::default(), &fixture.paths, &fixture.workspace);
        assert_eq!(names(&loaded), [("count", Origin::User)]);
        assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
        assert_eq!(
            loaded.notices(),
            [
                "project command tools in .rune/tools were skipped because the project is not \
              trusted (lint); review them and run rune projects approve"
            ]
        );
        assert_eq!(loaded.read_only_names(), ["count"]);

        approve(&fixture);
        let loaded = load(&Settings::default(), &fixture.paths, &fixture.workspace);
        assert_eq!(
            names(&loaded),
            [("count", Origin::User), ("lint", Origin::Project)]
        );
        assert!(loaded.notices().is_empty(), "{:?}", loaded.notices());
    }

    #[test]
    fn a_project_tool_that_says_it_only_reads_still_asks() {
        let fixture = fixture();
        define(
            &fixture.workspace.join(PROJECT_DIR),
            "lint",
            "read_only = true\n",
        );
        approve(&fixture);
        define(
            &fixture.paths.config_root.join(USER_DIR),
            "count",
            "read_only = true\n",
        );
        let loaded = load(&Settings::default(), &fixture.paths, &fixture.workspace);
        assert_eq!(
            names(&loaded),
            [("count", Origin::User), ("lint", Origin::Project)]
        );
        assert_eq!(loaded.read_only_names(), ["count"]);
    }

    #[test]
    fn colliding_and_invalid_definitions_are_refused_naming_their_file() {
        let fixture = fixture();
        let user_dir = fixture.paths.config_root.join(USER_DIR);
        let project_dir = fixture.workspace.join(PROJECT_DIR);
        define(&user_dir, "count", "");
        define(&user_dir, "shell", "");
        define(&user_dir, "mcp_github_search", "");
        define(&user_dir, "broken", "timeout = 9000\n");
        define(&project_dir, "count", "");
        approve(&fixture);
        let mut settings = Settings {
            user_config_path: Some(fixture.paths.config_root.join("config.toml")),
            ..Settings::default()
        };
        settings.command_tools.insert(
            "fmt".to_owned(),
            toml::from_str("description = 'Format.'\ncommand = ['fmt']\n").expect("toml"),
        );
        settings.command_tools.insert(
            "nodesc".to_owned(),
            toml::from_str("command = ['x']\n").expect("toml"),
        );

        let loaded = load(&settings, &fixture.paths, &fixture.workspace);
        assert_eq!(
            names(&loaded),
            [("fmt", Origin::User), ("count", Origin::User)]
        );
        let config = fixture.paths.config_root.join("config.toml");
        let expected = [
            format!("command tool `nodesc` in {config}: `description` is required"),
            format!(
                "command tool `broken` in {}: `timeout` is 9000; it is 1 to 600 seconds",
                user_dir.join("broken.toml")
            ),
            format!(
                "command tool `mcp_github_search` in {}: names starting with `mcp_` are kept for \
                 MCP server tools; it was not loaded",
                user_dir.join("mcp_github_search.toml")
            ),
            format!(
                "command tool `shell` in {}: `shell` is the name of a built-in tool; it was not \
                 loaded",
                user_dir.join("shell.toml")
            ),
            format!(
                "command tool `count` in {}: `count` is already defined in {}; it was not loaded",
                project_dir.join("count.toml"),
                user_dir.join("count.toml")
            ),
        ];
        assert_eq!(loaded.problems, expected);
    }

    #[test]
    fn registering_offers_each_tool_and_refuses_a_taken_name() {
        let fixture = fixture();
        define(
            &fixture.paths.config_root.join(USER_DIR),
            "count",
            "read_only = true\n",
        );
        define(&fixture.paths.config_root.join(USER_DIR), "lint", "");
        let mut loaded = load(&Settings::default(), &fixture.paths, &fixture.workspace);
        let mut registry = rune_tools::inventory::builtin_default().expect("built");
        registry
            .insert(Box::new(CommandTool::new(
                loaded.tools[1].0.clone(),
                FileLimits::default(),
            )))
            .expect("a host tool named lint");
        loaded.register(&mut registry, &FileLimits::default());
        assert!(registry.contains("count"));
        assert!(registry.get("count").expect("count").is_read_only());
        assert_eq!(names(&loaded), [("count", Origin::User)]);
        assert_eq!(loaded.problems.len(), 1, "{:?}", loaded.problems);
        assert!(
            loaded.problems[0].starts_with("command tool `lint` in "),
            "{:?}",
            loaded.problems
        );
        let advertised: Vec<String> = rune_tools::inventory::advertisement(&registry)
            .into_iter()
            .map(|spec| spec.name)
            .collect();
        assert!(advertised.iter().any(|name| name == "count"));
    }

    #[test]
    fn a_read_only_tool_is_allowed_like_the_built_in_readers() {
        let mut settings = Settings {
            permission_mode: rune_core::config::PermissionMode::Ask,
            ..Settings::default()
        };
        settings.read_only_tools = vec!["count".to_owned()];
        let rules = crate::permissions::validated(&settings).expect("rules");
        let decide = |name: &str| {
            rune_agent::turn::decide_call(
                &rules,
                rune_core::config::PermissionMode::Ask,
                name,
                None,
            )
            .0
        };
        assert_eq!(decide("count"), rune_policy::decision::Outcome::Allow);
        assert_eq!(decide("lint"), rune_policy::decision::Outcome::Ask);

        // A rule naming the tool overrules the default either way.
        settings.user_rules = vec![rune_core::config::ConfiguredRule {
            tool: "count".to_owned(),
            pattern: "*".to_owned(),
            decision: rune_core::config::RuleDecision::Deny,
            workspace: None,
            saved: None,
        }];
        let rules = crate::permissions::validated(&settings).expect("rules");
        assert_eq!(
            rune_agent::turn::decide_call(
                &rules,
                rune_core::config::PermissionMode::Ask,
                "count",
                None
            )
            .0,
            rune_policy::decision::Outcome::Deny
        );
    }
}
