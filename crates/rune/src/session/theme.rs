//! The colours of a session: `/theme`, and which theme fits the terminal.

use rune_core::config::Settings;
use rune_core::error::{Result, RuneError};
use rune_core::paths::Paths;
use rune_term::input::KeyAction;
use rune_term::probe::TerminalCaps;
use rune_term::theme::{ColorDepth, Ground, Slot, Theme};

use super::composer::{draw_prompt, next_key, suspend_session};
use super::pickers::picker_menu;
use super::screen::LiveSink;
use super::viewer::view_transcript;
use super::{SessionHost, lock_value};

impl SessionHost {
    /// Returns the theme the interface is drawn with.
    pub(super) fn theme(&self) -> Theme {
        lock_value(&self.theme).clone()
    }

    /// Switches the theme, recolouring the reasoning lane and repainting the
    /// live region in full so no row keeps the old colours.
    fn set_theme(&self, theme: Theme) {
        *lock_value(&self.stream.reasoning_style) = theme.sgr(Slot::Dim, self.depth);
        *lock_value(&self.theme) = theme;
        if let Ok(mut inline) = self.screen.inline.lock() {
            inline.invalidate();
        }
    }

    /// Returns what is known about the terminal's background.
    fn ground(&self) -> Ground {
        rune_term::theme::ground(&self.terminal())
    }

    /// What the terminal reported, with a background it named late.
    pub(super) fn terminal(&self) -> TerminalCaps {
        let mut caps = self.caps.clone();
        caps.background = caps.background.or(*lock_value(&self.late_background));
        caps
    }

    /// Takes the colours for a background the terminal named after the first
    /// screen was drawn, unless a theme that needs none was chosen.
    pub(super) fn follow_background(&self) {
        let Some(background) = rune_term::events::late_background() else {
            return;
        };
        *lock_value(&self.late_background) = Some(background);
        let paths = self.usage_paths.clone().unwrap_or_else(Paths::from_process);
        let name = lock_value(&self.theme_name).clone();
        if self.theme().base() != rune_term::theme::Base::Mono
            && let Ok(theme) = theme_named(Some(&name), self.ground(), &paths)
        {
            self.set_theme(theme);
        }
    }

    /// Returns how many colors the terminal renders.
    pub(super) const fn depth(&self) -> ColorDepth {
        self.depth
    }
}

/// Resolves the theme for a session.
///
/// A terminal that accepts no color gets the colorless theme whatever the
/// configuration names, because the setting expresses a preference and the
/// terminal states a capability.
pub(super) fn resolve_theme(
    settings: &Settings,
    paths: &Paths,
    ground: Ground,
) -> (Theme, Option<String>) {
    resolve_theme_for(
        settings,
        paths,
        std::env::var_os("NO_COLOR").is_some(),
        ground,
    )
}

/// Resolves the theme for a stated terminal capability.
///
/// The capability is a parameter because reading it from the environment makes a
/// test that asserts the colorless path pass or fail depending on the shell it
/// happens to run in.
fn resolve_theme_for(
    settings: &Settings,
    paths: &Paths,
    accepts_no_color: bool,
    ground: Ground,
) -> (Theme, Option<String>) {
    if accepts_no_color {
        return (Theme::no_color(), None);
    }
    let name = settings.theme.as_deref();
    match theme_named(name, ground, paths) {
        Ok(theme) => (theme, None),
        Err(err) => {
            let (fallback, instead) = match ground {
                Ground::Light => (Theme::light(), "light"),
                Ground::Dark => (Theme::dark(), "dark"),
                Ground::Unknown => (Theme::neutral(), "auto"),
            };
            let warning = format!(
                "theme {}: {}; using {instead}",
                name.unwrap_or_default(),
                err.message()
            );
            (fallback, Some(warning))
        }
    }
}

/// Resolves a theme name against the configuration and data theme folders.
fn theme_named(name: Option<&str>, ground: Ground, paths: &Paths) -> Result<Theme> {
    let auto = name.is_none_or(|name| matches!(name.trim(), "" | "auto"));
    if auto && ground == Ground::Unknown {
        return Ok(Theme::neutral());
    }
    Theme::try_resolve(
        name,
        ground.is_light(),
        &paths.config_root.join("themes"),
        &paths.themes_dir(),
    )
}

/// Refuses a `--theme` that names no theme, on a dark terminal or a light one:
/// which of them this is has yet to be asked.
pub fn check_theme(name: &str, paths: &Paths) -> Result<()> {
    let found = theme_named(Some(name), Ground::Dark, paths);
    let found = found.or_else(|err| theme_named(Some(name), Ground::Light, paths).map_err(|_| err));
    found.map(|_| ()).map_err(|err| {
        RuneError::invalid_field("--theme", format!("theme {name}: {}", err.message()))
            .with_hint(THEME_USAGE.replace("use /theme <name>", "the themes are"))
    })
}

/// What `/theme` says where no picker can be drawn.
pub(super) const THEME_USAGE: &str = "use /theme <name>: auto, dark, light, high-contrast, colorblind, ansi, ember, fjord, moss, dusk, or a file in the themes folder";

/// Lets the user pick a theme, previewing each highlighted one live.
///
/// Enter keeps and saves the highlighted theme; Esc and Ctrl-C put back the
/// theme in force before the picker. Returns the line to report, if any.
pub(super) fn choose_theme(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    paths: &Paths,
) -> Result<Option<String>> {
    let before = host.theme();
    let current = lock_value(&host.theme_name).clone();
    let mut picker = rune_term::picker::Picker::new(
        "themes",
        theme_names(paths),
        rune_term::picker::DEFAULT_WINDOW,
    )
    .with_current(Some(current.as_str()))
    .with_fuzzy();
    let marker = rune_term::shell::prompt();
    let draft = reader.line().to_owned();
    reader.clear();
    let ground = host.ground();
    let preview = |picker: &rune_term::picker::Picker| {
        if before.base() == rune_term::theme::Base::Mono {
            return;
        }
        if let Some(name) = picker.selected()
            && let Ok(theme) = theme_named(Some(name), ground, paths)
        {
            host.set_theme(theme);
        }
    };
    let chosen = loop {
        let room = host.menu_room();
        let below = picker_menu(&mut picker, "enter use", &host.menu_look(), room);
        draw_prompt(reader, host, out, &below, marker, None)?;
        let Some(key) = next_key(reader, host) else {
            continue;
        };
        match key {
            KeyAction::Suspend => suspend_session(host, out)?,
            KeyAction::Submit | KeyAction::Complete => {
                if let Some(choice) = picker.selected().map(str::to_owned) {
                    break Some(choice);
                }
            }
            KeyAction::Interrupt | KeyAction::Cancel | KeyAction::Escape => break None,
            response @ (KeyAction::Up | KeyAction::Down) => {
                if response == KeyAction::Up {
                    picker.up();
                } else {
                    picker.down();
                }
                preview(&picker);
            }
            KeyAction::Transcript => view_transcript(reader, host)?,
            KeyAction::ExternalEditor | KeyAction::HistorySearch => {}
            KeyAction::Ignored
            | KeyAction::CycleReasoning
            | KeyAction::ModeCycle
            | KeyAction::TogglePlan
            | KeyAction::EffortCycle
            | KeyAction::ModelCycle
            | KeyAction::Help
            | KeyAction::PasteImage
            | KeyAction::ExpandChip
            | KeyAction::PullQueued
            | KeyAction::Agents
            | KeyAction::Queue => {
                picker.set_query(reader.line());
                preview(&picker);
            }
        }
    };
    reader.replace(&draft);
    if let Some(name) = chosen {
        return Ok(Some(set_theme_named(host, paths, &name)));
    }
    host.set_theme(before);
    Ok(None)
}

/// The built-in theme names the picker offers, before the user's own files.
const BUILTIN_THEME_NAMES: [&str; 10] = [
    "auto",
    "dark",
    "light",
    "high-contrast",
    "colorblind",
    "ansi",
    "ember",
    "fjord",
    "moss",
    "dusk",
];

/// Returns the names `/theme` offers: the built-ins, then the stems of the
/// TOML files in the configuration themes folder, sorted.
pub(super) fn theme_names(paths: &Paths) -> Vec<String> {
    let mut own: Vec<String> = std::fs::read_dir(paths.config_root.join("themes"))
        .into_iter()
        .flatten()
        .filter_map(std::result::Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            name.strip_suffix(".toml").map(str::to_owned)
        })
        .collect();
    own.sort_unstable();
    BUILTIN_THEME_NAMES
        .iter()
        .map(|name| (*name).to_owned())
        .chain(own)
        .collect()
}

/// Switches to the named theme and saves it, or reports why it cannot be used
/// and keeps the current one.
pub(super) fn set_theme_named(host: &SessionHost, paths: &Paths, name: &str) -> String {
    match theme_named(Some(name), host.ground(), paths) {
        Ok(theme) => {
            // A terminal without colour stays without it, whatever is chosen.
            if host.theme().base() != rune_term::theme::Base::Mono {
                host.set_theme(theme);
            }
            name.clone_into(&mut lock_value(&host.theme_name));
            match crate::provider_setup::save_key(
                paths,
                "theme",
                Some(toml::Value::String(name.to_owned())),
            ) {
                Ok(()) => format!("theme {name}"),
                Err(err) => format!("theme {name} for this session; it was not saved: {err}"),
            }
        }
        Err(err) => format!("theme {name}: {}", err.message()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use camino::{Utf8Path, Utf8PathBuf};
    use rune_agent::Host;
    use rune_agent::turn::{self, Event};
    use rune_core::error::ErrorCode;
    use rune_term::transcript::Entry;
    use rune_tools::contract::ToolOutput;

    use super::*;
    use crate::session::saved::render_entries;
    use crate::session::test_support::{SharedSink, test_host};
    use crate::session::turn_report::report_failed_turn;

    #[test]
    fn a_colorless_terminal_cannot_be_forced_into_color() {
        // Capability beats preference: the setting expresses a wish, the
        // terminal states what it accepts, and the terminal wins.
        let settings = Settings::default();
        let paths = test_paths();
        let (theme, _) = resolve_theme_for(&settings, &paths, true, Ground::Dark);
        assert_eq!(theme.base(), Theme::no_color().base());

        // The same configuration with a terminal that accepts color does take
        // the configured theme, which is what shows the capability is the input
        // rather than the configuration.
        let (with_color, _) = resolve_theme_for(&settings, &paths, false, Ground::Dark);
        assert_ne!(with_color.base(), Theme::no_color().base());
    }

    #[test]
    fn a_light_terminal_gets_the_light_theme_and_a_broken_one_warns() {
        let mut settings = Settings::default();
        let (theme, warning) = resolve_theme_for(&settings, &test_paths(), false, Ground::Light);
        assert_eq!(theme, Theme::light());
        assert!(warning.is_none());
        // A theme directory of its own: the shared fixture root is used by
        // other tests running at the same time.
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = Paths::resolve(
            Some(root.as_str()),
            None,
            None,
            None,
            Some(root.join("s").as_str()),
        );
        let themes = paths.config_root.join("themes");
        std::fs::create_dir_all(&themes).expect("themes");
        std::fs::write(
            themes.join("mine.toml"),
            "base = \"dark\"\ncolour = \"#fff\"\n",
        )
        .expect("theme");
        settings.theme = Some("mine".to_owned());
        let (theme, warning) = resolve_theme_for(&settings, &paths, false, Ground::Dark);
        assert_eq!(theme, Theme::dark());
        let warning = warning.expect("a warning");
        assert!(
            warning.starts_with("theme mine: unknown theme slot `colour`"),
            "{warning}"
        );
        assert!(warning.ends_with("; using dark"), "{warning}");
    }

    #[test]
    fn auto_reads_on_any_background_when_the_terminal_names_none() {
        let mut settings = Settings::default();
        let resolve = |settings: &Settings, ground| {
            resolve_theme_for(settings, &test_paths(), false, ground).0
        };
        assert_eq!(resolve(&settings, Ground::Unknown), Theme::neutral());
        settings.theme = Some("auto".to_owned());
        assert_eq!(resolve(&settings, Ground::Unknown), Theme::neutral());
        assert_eq!(resolve(&settings, Ground::Light), Theme::light());
        // A theme that was named is what it was.
        settings.theme = Some("dark".to_owned());
        assert_eq!(resolve(&settings, Ground::Unknown), Theme::dark());
    }

    fn theme_paths() -> (tempfile::TempDir, Paths) {
        let root = tempfile::tempdir().expect("tempdir");
        let base = Utf8PathBuf::from_path_buf(root.path().to_owned()).expect("utf8");
        let paths = Paths {
            config_root: base.join("config"),
            state_root: base.join("state"),
            data_root: base.join("data"),
        };
        rune_core::paths::create_dir_private(&paths.config_root).expect("config");
        (root, paths)
    }

    #[test]
    fn a_theme_command_switches_and_saves() {
        let (_root, paths) = theme_paths();
        let mut host = test_host();
        host.theme = Mutex::new(Theme::dark());
        let reply = set_theme_named(&host, &paths, "light");
        assert_eq!(reply, "theme light");
        assert_eq!(host.theme(), Theme::light());
        let saved = std::fs::read_to_string(paths.config_file(None)).expect("config");
        assert!(saved.contains("theme = \"light\""), "{saved}");
    }

    #[test]
    fn an_unknown_theme_name_keeps_the_current_theme() {
        let (_root, paths) = theme_paths();
        let mut host = test_host();
        host.theme = Mutex::new(Theme::dark());
        let reply = set_theme_named(&host, &paths, "../elsewhere");
        assert!(reply.contains("is a path, not a theme name"), "{reply}");
        assert_eq!(host.theme(), Theme::dark());
        assert!(!paths.config_file(None).exists());
        // A colourless terminal stays colourless, whatever is named.
        host.theme = Mutex::new(Theme::no_color());
        assert_eq!(set_theme_named(&host, &paths, "ansi"), "theme ansi");
        assert_eq!(host.theme(), Theme::no_color());
    }

    #[test]
    fn no_color_overrides_the_named_high_contrast_theme() {
        let settings = Settings {
            theme: Some("high-contrast".to_owned()),
            ..Settings::default()
        };
        let paths = test_paths();
        assert_eq!(
            resolve_theme_for(&settings, &paths, false, Ground::Dark).0,
            Theme::high_contrast()
        );
        let (theme, _) = resolve_theme_for(&settings, &paths, true, Ground::Dark);
        assert_eq!(theme, Theme::no_color());
        for slot in rune_term::theme::SLOTS {
            for depth in ColorDepth::ALL {
                assert!(theme.sgr(slot, depth).is_empty());
            }
        }
    }

    #[test]
    fn no_deeper_escape_than_the_depth_is_written() {
        let themes = [
            Theme::dark(),
            Theme::light(),
            Theme::high_contrast(),
            Theme::no_color(),
        ];
        for theme in themes {
            for depth in ColorDepth::ALL {
                let written = fixture_transcript(&theme, depth);
                let context = format!("{:?} at {depth:?}", theme.base());
                let codes = sgr_codes(&written);
                assert!(!codes.is_empty(), "{context}: no styling at all");
                let colored = codes.iter().any(|code| {
                    code.starts_with("38;") || code.starts_with("48;") || basic_color_code(code)
                });
                match depth {
                    ColorDepth::TrueColor | ColorDepth::Ansi256 | ColorDepth::Ansi16
                        if theme.base() != rune_term::theme::Base::Mono =>
                    {
                        assert!(colored, "{context}: no color written");
                    }
                    _ => {}
                }
                for code in &codes {
                    match depth {
                        ColorDepth::TrueColor => {}
                        ColorDepth::Ansi256 => {
                            assert!(
                                !code.contains("38;2;") && !code.contains("48;2;"),
                                "{context}: {code}"
                            );
                        }
                        ColorDepth::Ansi16 => {
                            for deep in ["38;5;", "48;5;", "38;2;", "48;2;"] {
                                assert!(!code.contains(deep), "{context}: {code}");
                            }
                        }
                        ColorDepth::None => {
                            assert!(
                                !code.contains("38;")
                                    && !code.contains("48;")
                                    && !basic_color_code(code),
                                "{context}: {code}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// The colour of a palette entry above the sixteen a user can change.
    // Every value stays within a byte for the entries there are.
    #[allow(clippy::arithmetic_side_effects)]
    fn palette(index: u8) -> (u8, u8, u8) {
        assert!(index >= 16, "entry {index} depends on the terminal");
        if index >= 232 {
            let grey = 8 + (index - 232) * 10;
            return (grey, grey, grey);
        }
        let axis = |at: u8| if at == 0 { 0 } else { 55 + 40 * at };
        let at = index - 16;
        (axis(at / 36), axis(at / 6 % 6), axis(at % 6))
    }

    /// The least contrast of a letter drawn with `theme` in a terminal with
    /// this text and background, with the row it is in.
    fn least_contrast(
        theme: &Theme,
        depth: ColorDepth,
        text: (u8, u8, u8),
        ground: (u8, u8, u8),
    ) -> (f64, String) {
        use rune_term::{Color, flag};
        let mut grid = rune_term::Grid::new(100, 60).expect("grid");
        grid.feed(fixture_transcript(theme, depth).as_bytes())
            .expect("the screen");
        let mut least = (f64::MAX, String::new());
        for row in 0..60 {
            for column in 0..100 {
                let cell = grid.cell(row, column).expect("cell");
                if cell.codepoint == ' ' {
                    continue;
                }
                let shown = |color, default| match color {
                    Color::Default => default,
                    Color::Rgb(r, g, b) => (r, g, b),
                    Color::Indexed(index) => palette(index),
                };
                let (mut fg, bg) = (shown(cell.style.fg, text), shown(cell.style.bg, ground));
                if cell.style.has_flag(flag::DIM) {
                    // A faint letter is drawn about halfway to its background.
                    fg = (
                        fg.0.midpoint(bg.0),
                        fg.1.midpoint(bg.1),
                        fg.2.midpoint(bg.2),
                    );
                }
                let ratio = rune_term::theme::contrast(fg, bg);
                if ratio < least.0 {
                    least = (ratio, grid.row_text(row));
                }
            }
        }
        least
    }

    /// The text and background of three terminals: black, the console of
    /// Windows, and a white one.
    const TERMINALS: [[(u8, u8, u8); 2]; 3] = [
        [(0xcc, 0xcc, 0xcc), (0x00, 0x00, 0x00)],
        [(0xcc, 0xcc, 0xcc), (0x0c, 0x0c, 0x0c)],
        [(0x33, 0x33, 0x33), (0xff, 0xff, 0xff)],
    ];

    #[test]
    fn everything_reads_where_the_background_is_not_known() {
        // Diff lines, code, the status row and dimmed text.
        for depth in [
            ColorDepth::TrueColor,
            ColorDepth::Ansi256,
            ColorDepth::Ansi16,
        ] {
            for [text, ground] in TERMINALS {
                let (ratio, row) = least_contrast(&Theme::neutral(), depth, text, ground);
                assert!(ratio >= 4.5, "{ratio:.1} at {depth:?} on {ground:?}: {row}");
            }
        }
        // The measure sees what a dark theme does to a light terminal.
        let [text, ground] = TERMINALS[2];
        let (ratio, _) = least_contrast(&Theme::dark(), ColorDepth::TrueColor, text, ground);
        assert!(ratio < 1.5, "{ratio:.1}");
    }

    /// Returns the bytes a turn with tool rows, an edit diff, a Markdown answer,
    /// a failure notice and the footer writes with one theme and depth.
    fn fixture_transcript(theme: &Theme, depth: ColorDepth) -> String {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let mut host = test_host();
        host.theme = Mutex::new(theme.clone());
        host.depth = depth;
        *host.screen.live_out.lock().expect("lock") =
            Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes)))));
        host.emit(Event::ToolFinished {
            call: turn::PreparedCall {
                id: "c1".to_owned(),
                name: "read_file".to_owned(),
                arguments: r#"{"path":"src/lib.rs"}"#.to_owned(),
            },
            output: ToolOutput::success("     1\ta\n     2\tb\n"),
            elapsed: std::time::Duration::from_millis(2),
        });
        host.emit(Event::ToolFinished {
            call: turn::PreparedCall {
                id: "c2".to_owned(),
                name: "edit_file".to_owned(),
                arguments: serde_json::json!({
                    "path": "src/lib.rs",
                    "old_string": "keep\nold line",
                    "new_string": "keep\nnew line",
                })
                .to_string(),
            },
            output: ToolOutput::success("edited src/lib.rs (1 replacement, +1 -1, line 2)"),
            elapsed: std::time::Duration::from_millis(3),
        });
        host.emit(Event::ToolFinished {
            call: turn::PreparedCall {
                id: "c3".to_owned(),
                name: "read_file".to_owned(),
                arguments: r#"{"path":"missing.rs"}"#.to_owned(),
            },
            output: ToolOutput::failure("missing.rs does not exist"),
            elapsed: std::time::Duration::from_millis(1),
        });
        let mut written = String::from_utf8_lossy(&bytes.lock().expect("lock")).into_owned();
        let answer = "# Plan\n\nSome **bold** and `code` with a [link](https://a.test).\n\n\
                      ```rust\nfn main() { let x = 1; // note\n}\n```\n\n- one\n- two\n";
        written.push_str(&render_entries(&[Entry::assistant(answer)], &host).join("\r\n"));
        let err = RuneError::new(ErrorCode::InvalidField, "the provider refused the request")
            .with_hint("check the model name");
        written.push_str(&report_failed_turn(&err, &host, None, "test").join("\r\n"));
        written.push_str(&host.status_line(100));
        written
    }

    /// Returns the parameters of every SGR sequence in a byte string.
    fn sgr_codes(text: &str) -> Vec<String> {
        let mut codes = Vec::new();
        let mut rest = text;
        while let Some(start) = rest.find("\u{1b}[") {
            let after = &rest[start.saturating_add(2)..];
            let end = after
                .find(|ch: char| !(ch.is_ascii_digit() || ch == ';' || ch == ':'))
                .unwrap_or(after.len());
            if after[end..].starts_with('m') {
                codes.push(format!("{};", &after[..end]));
            }
            rest = &after[end..];
        }
        codes
    }

    /// Returns true when an SGR parameter list holds a basic color code.
    fn basic_color_code(code: &str) -> bool {
        let params: Vec<u16> = code
            .split(';')
            .filter_map(|param| param.parse().ok())
            .collect();
        let mut index = 0;
        while let Some(param) = params.get(index) {
            match param {
                38 | 48 => {
                    // Skip the extended color's own arguments.
                    let skip = if params.get(index.saturating_add(1)) == Some(&2) {
                        5
                    } else {
                        3
                    };
                    index = index.saturating_add(skip);
                    continue;
                }
                30..=37 | 40..=47 | 90..=97 | 100..=107 => return true,
                _ => {}
            }
            index = index.saturating_add(1);
        }
        false
    }

    /// Paths of a profile that holds nothing.
    fn test_paths() -> Paths {
        Paths::resolve(Some("/tmp"), None, None, None, Some("/tmp/s"))
    }
}
