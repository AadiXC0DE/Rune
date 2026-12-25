//! Project instruction discovery and assembly.
//!
//! Instructions come from `AGENTS.md` files in four places: the user file in the
//! configuration root, which applies to every workspace; each ancestor of the
//! workspace below the home directory; the workspace root; and each directory
//! between the workspace root and a tool target. A target receives the whole
//! chain arranged from widest to narrowest, so a package can add rules for its
//! own subtree without restating the rules above it.
//!
//! Only the primary workspace is read. Additional directories never contribute,
//! because instructions steer the agent and a repository that is merely open in
//! the session must not be able to supply them.
//!
//! Nothing searches ahead for files below the workspace root. A run never needs
//! most of them, and a project can hold tens of thousands of directories, so
//! [`nested`] looks only in the directories between the workspace root and a
//! path a tool touched, when it is touched. It stops at a hidden directory and
//! never follows a symlinked one.
//!
//! An instruction file that is a symlink is followed only when its resolved
//! target stays inside the directory the file was found under: the workspace
//! for a file in the workspace, the ancestor itself for a file above it, and the
//! configuration root for the user file. A link that leaves it would put a file
//! from elsewhere, such as a private key, into the prompt sent to the provider.

use std::fmt::Write as _;

use camino::{Utf8Component, Utf8Path, Utf8PathBuf};

use rune_core::budget::LimitName;
use rune_core::paths::{Paths, names};

use crate::resolve_limit;
use crate::skills::resolves_inside;

/// One instruction file, together with the directory it governs.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct InstructionFile {
    /// Path of the file on disk.
    pub path: Utf8PathBuf,
    /// Directory whose subtree receives these rules.
    pub scope: Utf8PathBuf,
    /// Contents as read, cut at one byte past the per-file cap.
    pub content: String,
    /// Size of the whole file, which may exceed the content that was read.
    pub declared_bytes: u64,
}

/// Where instructions are read from.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Options {
    /// Primary workspace root.
    pub workspace: Utf8PathBuf,
    /// Home directory bounding the upward walk, absent when unresolvable.
    pub home: Option<Utf8PathBuf>,
    /// Configuration root holding the user-wide file.
    pub config_root: Utf8PathBuf,
    /// Whether instructions are read at all.
    pub enabled: bool,
}

impl Options {
    /// Builds options for one workspace, with reading enabled.
    #[must_use]
    pub fn new(workspace: &Utf8Path, home: Option<&Utf8Path>, config_root: &Utf8Path) -> Self {
        Self {
            workspace: workspace.to_owned(),
            home: home.map(Utf8Path::to_owned),
            config_root: config_root.to_owned(),
            enabled: true,
        }
    }

    /// Reads the files every request opens with, the widest scope first: the
    /// user file, the ancestors and the workspace root file.
    ///
    /// Files below the root wait until their directory is touched, and are
    /// found then by [`nested`].
    pub fn discover(&self) -> rune_core::error::Result<Vec<InstructionFile>> {
        let places = self.places().into_iter();
        Ok(places
            .filter_map(|(directory, scope)| file_in(directory, scope, directory))
            .collect())
    }

    /// Names the files [`discover`](Self::discover) leaves out although they are
    /// there, each with the reason: rules nobody reads are worse than none.
    #[must_use]
    pub fn left_out(&self) -> Vec<(Utf8PathBuf, &'static str)> {
        let places = self.places().into_iter();
        places
            .filter_map(|(directory, _)| {
                let path = candidate(directory);
                let reason = read_candidate(&path, directory).err()??;
                Some((path, reason))
            })
            .collect()
    }

    /// The directories looked in, the widest first, each with the one its file
    /// applies to.
    fn places(&self) -> Vec<(&Utf8Path, &Utf8Path)> {
        if !self.enabled {
            return Vec::new();
        }
        let workspace = self.workspace.as_path();
        let mut places = vec![(self.config_root.as_path(), workspace)];
        self.push_ancestors(&mut places);
        places.push((workspace, workspace));
        places
    }

    /// Records every ancestor of the workspace below the home directory.
    ///
    /// The home directory itself is excluded, so a file in `$HOME` never applies
    /// to work inside a workspace below it.
    fn push_ancestors<'a>(&'a self, out: &mut Vec<(&'a Utf8Path, &'a Utf8Path)>) {
        let Some(home) = self.home.as_deref() else {
            return;
        };
        let mut current = self.workspace.parent();
        while let Some(directory) = current {
            if !below(home, directory) {
                break;
            }
            out.push((directory, directory));
            current = directory.parent();
        }
    }
}

/// Reads the instruction files below the workspace root that apply to
/// `targets`, in the order the targets name them and the widest scope first.
///
/// Only the directories on the way from the root to each target are looked at,
/// each of them once, and none is listed. A target outside the workspace has
/// no such directory. The root's own file is not among the results: every
/// request already opens with it.
#[must_use]
pub fn nested(workspace: &Utf8Path, targets: &[Utf8PathBuf]) -> Vec<InstructionFile> {
    let mut looked_in = std::collections::BTreeSet::new();
    let mut files: Vec<InstructionFile> = Vec::new();
    for target in targets {
        let target = lexical(target);
        let Ok(below) = endpoint(&target).strip_prefix(workspace) else {
            continue;
        };
        let mut directory = workspace.to_owned();
        for name in below.components() {
            directory.push(name.as_str());
            if name.as_str().starts_with('.')
                || !std::fs::symlink_metadata(&directory).is_ok_and(|meta| meta.is_dir())
            {
                break;
            }
            if !looked_in.insert(directory.clone()) {
                continue;
            }
            let Some(file) = file_in(&directory, &directory, workspace) else {
                continue;
            };
            let file = as_on_disk(file, workspace);
            if !files.iter().any(|known| known.path == file.path) {
                files.push(file);
            }
        }
    }
    files
}

/// Reads the instruction file of one directory, when it has a usable one.
///
/// `root` is the directory a symlinked file must resolve inside.
fn file_in(directory: &Utf8Path, scope: &Utf8Path, root: &Utf8Path) -> Option<InstructionFile> {
    #[cfg(test)]
    LOOKED_IN.with(|looked| looked.borrow_mut().push(directory.to_owned()));
    let path = candidate(directory);
    let (content, declared_bytes) = read_candidate(&path, root).ok()?;
    Some(InstructionFile {
        path,
        scope: scope.to_owned(),
        content,
        declared_bytes,
    })
}

/// The file of a directory that would hold its instructions.
fn candidate(directory: &Utf8Path) -> Utf8PathBuf {
    let primary = directory.join(names::INSTRUCTIONS_FILE);
    match std::fs::symlink_metadata(&primary) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            directory.join(names::FALLBACK_INSTRUCTIONS_FILE)
        }
        _ => primary,
    }
}

/// Names a file by its directory's spelling on disk.
///
/// Where names ignore case, a call may spell a directory in several ways, and
/// a file is delivered once per path, so each must lead to the same one.
fn as_on_disk(file: InstructionFile, workspace: &Utf8Path) -> InstructionFile {
    let spelled = (|| {
        let root = workspace.canonicalize_utf8().ok()?;
        let scope = file.scope.canonicalize_utf8().ok()?;
        Some(workspace.join(scope.strip_prefix(&root).ok()?))
    })();
    let (Some(scope), Some(name)) = (spelled, file.path.file_name()) else {
        return file;
    };
    InstructionFile {
        path: scope.join(name),
        scope,
        ..file
    }
}

/// Removes `.` and `..` from a path without asking the filesystem, as the
/// tools do before they open one.
fn lexical(path: &Utf8Path) -> Utf8PathBuf {
    let mut out = Utf8PathBuf::new();
    for component in path.components() {
        match component {
            Utf8Component::CurDir => {}
            Utf8Component::ParentDir => {
                let _ = out.pop();
            }
            other => out.push(other.as_str()),
        }
    }
    out
}

/// Discovers instructions for a workspace, using the process configuration root.
pub fn discover(
    workspace: &Utf8Path,
    home: Option<&Utf8Path>,
) -> rune_core::error::Result<Vec<InstructionFile>> {
    let config_root = Paths::from_process().config_root;
    Options::new(workspace, home, &config_root).discover()
}

/// A path as a scoped rules block names it: relative to the workspace when it
/// is inside, with `/` between its parts on every platform, as the model is
/// shown every other path.
#[must_use]
pub fn shown_path(path: &Utf8Path, workspace: &Utf8Path) -> String {
    let shown = path
        .strip_prefix(workspace)
        .map_or_else(|_| path.to_string(), ToString::to_string);
    if std::path::MAIN_SEPARATOR == '/' {
        shown
    } else {
        shown.replace(std::path::MAIN_SEPARATOR, "/")
    }
}

/// Renders a nested file for delivery when its directory is first touched,
/// cut at `cap` bytes as the prompt cuts a file, with paths relative to the
/// workspace.
#[must_use]
pub fn scoped_rules(file: &InstructionFile, workspace: &Utf8Path, cap: usize) -> String {
    let shown = |path: &Utf8Path| shown_path(path, workspace);
    let retained = prefix(&file.content, cap);
    let mut text = String::new();
    let _ = writeln!(
        text,
        "<scoped-rules from=\"{}\" applies-to=\"{}/\">",
        escape(&shown(&file.path)),
        escape(&shown(&file.scope))
    );
    text.push_str(file.content.get(..retained).unwrap_or_default().trim_end());
    text.push('\n');
    if file.declared_bytes > retained as u64 {
        let _ = writeln!(
            text,
            "<instructions-truncated limit=\"{}\" observed_bytes=\"{}\" retained_bytes=\"{}\" />",
            LimitName::ProjectInstructionFileBytes.as_str(),
            file.declared_bytes,
            retained
        );
    }
    text.push_str("</scoped-rules>");
    text
}

/// Renders instruction files into the prompt, the widest scope first.
///
/// Each file becomes a section labelled with its scope and path. A file over
/// `project_instruction_file_bytes` is shortened at a line boundary and marked
/// inline, and every file that was shortened or left out is also recorded as an
/// omission naming its path, so a reader can tell that instructions are
/// incomplete. The narrowest file is reserved first, so the rules closest to the
/// work are never the ones dropped to fit `project_instructions_total_bytes`.
///
/// The rendered text, omission records included, stays within the combined cap.
#[must_use]
pub fn render(files: &[&InstructionFile]) -> String {
    let per_file = resolve_limit(LimitName::ProjectInstructionFileBytes);
    let total = resolve_limit(LimitName::ProjectInstructionsTotalBytes);
    let sections: Vec<Section> = files.iter().map(|file| section(file, per_file)).collect();
    if sections.is_empty() {
        return String::new();
    }

    // Narrowest scope first, so the rules closest to the work are paid for
    // before the ones that merely widen it. Emission stays in chain order.
    let mut kept: Vec<Option<&str>> = vec![None; sections.len()];
    let mut remaining = total;
    for (index, part) in sections.iter().enumerate().rev() {
        let carried = part.text.len();
        let record = part.dropped.as_str();
        if carried <= remaining {
            remaining = remaining.saturating_sub(carried);
            kept[index] = Some(part.text.as_str());
        } else if record.len() <= remaining {
            remaining = remaining.saturating_sub(record.len());
            kept[index] = Some(record);
        }
    }

    let mut out = String::new();
    for part in kept.into_iter().flatten() {
        out.push_str(part);
    }
    out
}

/// A rendered instruction section.
#[derive(Debug)]
struct Section {
    /// Framed text, marker, and the record a truncated file always carries.
    text: String,
    /// Record naming the file when the whole section does not fit.
    dropped: String,
}

/// Renders one section, shortening the content when it exceeds `cap`.
fn section(file: &InstructionFile, cap: usize) -> Section {
    let retained = prefix(&file.content, cap);
    let truncated = file.declared_bytes > retained as u64;
    let mut text = String::new();
    let _ = writeln!(
        text,
        "<project-instructions scope=\"{}\" from=\"{}\">",
        escape(file.scope.as_str()),
        escape(file.path.as_str())
    );
    text.push_str(file.content.get(..retained).unwrap_or_default().trim_end());
    text.push('\n');
    if truncated {
        let _ = writeln!(
            text,
            "<instructions-truncated limit=\"{}\" observed_bytes=\"{}\" retained_bytes=\"{}\" />",
            LimitName::ProjectInstructionFileBytes.as_str(),
            file.declared_bytes,
            retained
        );
        text.push_str(&omission(
            file,
            LimitName::ProjectInstructionFileBytes.as_str(),
        ));
    }
    text.push_str("</project-instructions>\n");
    Section {
        text,
        dropped: omission(file, LimitName::ProjectInstructionsTotalBytes.as_str()),
    }
}

/// Renders a record naming one file that was not included in full.
fn omission(file: &InstructionFile, reason: &str) -> String {
    format!(
        "<project-instructions-omitted from=\"{}\" reason=\"{reason}\" />\n",
        escape(file.path.as_str())
    )
}

/// Returns the directory whose rules apply to a target.
fn endpoint(target: &Utf8Path) -> &Utf8Path {
    match std::fs::metadata(target) {
        Ok(meta) if meta.is_dir() => target,
        _ => target.parent().unwrap_or(target),
    }
}

/// Returns true when `path` is strictly below `home`.
///
/// Shared with skill discovery, which stops its upward walk at the same
/// boundary.
pub(crate) fn below(home: &Utf8Path, path: &Utf8Path) -> bool {
    path != home && path.starts_with(home)
}

/// Returns the largest prefix length of `text` that fits in `max` bytes.
///
/// The cut is taken at a character boundary and then at a line boundary, so a
/// multi-byte character and an individual rule are never shown half written.
fn prefix(text: &str, max: usize) -> usize {
    if text.len() <= max {
        return text.len();
    }
    let mut end = max.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    match text.get(..end).and_then(|head| head.rfind('\n')) {
        Some(newline) if newline > 0 => newline,
        _ => end,
    }
}

/// Escapes the characters that would break out of an attribute value.
fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(character),
        }
    }
    out
}

/// Reads a candidate file, or says why it is unusable: nothing when there is no
/// such file.
///
/// At most one byte past the per-file cap is read, so a huge or hostile file
/// cannot be loaded into memory merely because it is named `AGENTS.md`. The
/// extra byte is what makes an over-cap file detectable.
///
/// UTF-16 and code pages are read as the text they are, as `read_file` does. A
/// missing, unreadable or non-regular file, and one that is no text, is skipped
/// rather than failing the turn: a broken instruction file must not stop work in
/// a repository that merely contains one. A symlink whose target leaves `root`
/// is skipped the same way.
fn read_candidate(path: &Utf8Path, root: &Utf8Path) -> Result<(String, u64), Option<&'static str>> {
    let link = std::fs::symlink_metadata(path).map_err(|_| None)?;
    if link.is_symlink() && !resolves_inside(path, root) {
        return Err(Some("it is a link that leads out of its folder"));
    }
    let unreadable = |_| Some("it cannot be read");
    let meta = std::fs::metadata(path).map_err(unreadable)?;
    if !meta.is_file() {
        return Err(Some("it is not a file"));
    }
    let bound = resolve_limit(LimitName::ProjectInstructionFileBytes).saturating_add(1);
    let file = std::fs::File::open(path).map_err(unreadable)?;
    let mut bytes = Vec::new();
    let mut handle = std::io::Read::take(file, u64::try_from(bound).unwrap_or(u64::MAX));
    std::io::Read::read_to_end(&mut handle, &mut bytes).map_err(unreadable)?;
    let cut = meta.len() > u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let mut content = rune_core::encoding::text(&bytes, cut).ok_or(Some(crate::NOT_TEXT))?;
    // In UTF-8, so that a file read whole is not taken for one that was cut.
    let size = if cut {
        meta.len()
    } else {
        content.len() as u64
    };
    rune_core::secrets::mask_typed_in(&mut content);
    Ok((content, size))
}

#[cfg(test)]
thread_local! {
    /// Every directory looked in, so a test can show that no other one was.
    static LOOKED_IN: std::cell::RefCell<Vec<Utf8PathBuf>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// Returns the directories looked in on this thread since the last call.
    fn looked_in() -> Vec<Utf8PathBuf> {
        LOOKED_IN.with(std::cell::RefCell::take)
    }

    /// Creates a fixture tree and returns its root.
    fn tree() -> (TempDir, Utf8PathBuf) {
        let dir = TempDir::new().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8 tempdir");
        (dir, root)
    }

    /// Joins a path written with forward slashes.
    ///
    /// A separator in a fixture names a separator on the platform, so joining
    /// the string whole leaves the forward slashes in place and the result
    /// compares unequal to the path discovery reports where the platform spells
    /// its separator differently.
    fn under(base: &Utf8Path, parts: &str) -> Utf8PathBuf {
        parts
            .split('/')
            .fold(base.to_path_buf(), |path, part| path.join(part))
    }

    /// Writes a fixture file, creating its parents.
    fn write(path: &Utf8Path, contents: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(path, contents).expect("write fixture");
    }

    /// Discovers from an explicit configuration root.
    fn files_of(
        workspace: &Utf8Path,
        home: &Utf8Path,
        config_root: &Utf8Path,
    ) -> Vec<InstructionFile> {
        Options::new(workspace, Some(home), config_root)
            .discover()
            .expect("discover")
    }

    /// Everything that applies to `target`: what is sent up front, then what
    /// touching the target adds.
    fn chain_of(
        workspace: &Utf8Path,
        home: &Utf8Path,
        config_root: &Utf8Path,
        target: &Utf8Path,
    ) -> Vec<InstructionFile> {
        let mut files = files_of(workspace, home, config_root);
        files.extend(nested(workspace, &[target.to_owned()]));
        files
    }

    /// Borrows each file, as rendering takes them.
    fn refs(files: &[InstructionFile]) -> Vec<&InstructionFile> {
        files.iter().collect()
    }

    /// Returns the scopes of a chain.
    fn scopes(chain: &[InstructionFile]) -> Vec<String> {
        chain.iter().map(|file| file.scope.to_string()).collect()
    }

    #[test]
    fn a_nested_package_receives_the_root_and_its_own_instructions() {
        let (_dir, root) = tree();
        let home = root.join("home");
        let workspace = home.join("proj");
        let config = root.join("config");
        write(&workspace.join("AGENTS.md"), "root rules\n");
        write(&under(&workspace, "pkg/nested/AGENTS.md"), "nested rules\n");

        let chain = chain_of(
            &workspace,
            &home,
            &config,
            &under(&workspace, "pkg/nested/src/lib.rs"),
        );

        assert_eq!(
            scopes(&chain),
            vec![
                workspace.to_string(),
                under(&workspace, "pkg/nested").to_string()
            ]
        );
        assert!(chain[1].content.contains("nested rules"));
    }

    #[test]
    fn a_file_that_cannot_be_used_is_left_out_with_the_reason() {
        let (_dir, root) = tree();
        let home = root.join("home");
        let workspace = under(&home, "work/proj");
        let config = root.join("config");
        write(&workspace.join("AGENTS.md"), "a\0b\n");
        write(&under(&home, "work/AGENTS.md"), "fine\n");
        std::fs::create_dir_all(config.join("AGENTS.md")).expect("folder");
        let mut options = Options::new(&workspace, Some(&home), &config);
        assert_eq!(options.discover().expect("discover").len(), 1);
        assert_eq!(
            options.left_out(),
            [
                (config.join("AGENTS.md"), "it is not a file"),
                (workspace.join("AGENTS.md"), crate::NOT_TEXT),
            ]
        );
        options.enabled = false;
        assert!(options.left_out().is_empty());
    }

    #[test]
    fn a_call_outside_a_package_receives_only_the_root_instructions() {
        let (_dir, root) = tree();
        let home = root.join("home");
        let workspace = home.join("proj");
        let config = root.join("config");
        write(&workspace.join("AGENTS.md"), "root rules\n");
        write(&under(&workspace, "pkg/nested/AGENTS.md"), "nested rules\n");

        let chain = chain_of(
            &workspace,
            &home,
            &config,
            &under(&workspace, "other/main.rs"),
        );

        assert_eq!(scopes(&chain), vec![workspace.to_string()]);
        assert_eq!(chain[0].content, "root rules\n");
    }

    #[test]
    fn a_target_directory_inside_a_package_receives_its_instructions() {
        let (_dir, root) = tree();
        let home = root.join("home");
        let workspace = home.join("proj");
        let config = root.join("config");
        write(&workspace.join("AGENTS.md"), "root rules\n");
        write(&under(&workspace, "pkg/AGENTS.md"), "package rules\n");
        std::fs::create_dir_all(under(&workspace, "pkg/src")).expect("create dir");

        let chain = chain_of(&workspace, &home, &config, &under(&workspace, "pkg/src"));

        assert_eq!(
            scopes(&chain),
            vec![workspace.to_string(), workspace.join("pkg").to_string()]
        );
    }

    #[test]
    fn the_user_file_applies_to_every_target_and_ranks_first() {
        let (_dir, root) = tree();
        let home = root.join("home");
        let workspace = home.join("proj");
        let config = root.join("config");
        write(&config.join("AGENTS.md"), "user rules\n");
        write(&workspace.join("AGENTS.md"), "root rules\n");

        let files = files_of(&workspace, &home, &config);
        assert_eq!(files[0].path, config.join("AGENTS.md"));

        let chain = chain_of(
            &workspace,
            &home,
            &config,
            &under(&workspace, "src/main.rs"),
        );
        assert_eq!(chain[0].path, config.join("AGENTS.md"));
        assert_eq!(chain[1].path, workspace.join("AGENTS.md"));
        assert!(render(&refs(&chain)).contains("user rules"));
    }

    #[test]
    fn the_upward_walk_stops_below_the_home_directory() {
        let (_dir, root) = tree();
        let home = root.join("home");
        let workspace = under(&home, "work/proj");
        write(&home.join("AGENTS.md"), "home rules\n");
        write(&under(&home, "work/AGENTS.md"), "work rules\n");
        write(&workspace.join("AGENTS.md"), "root rules\n");

        let files = files_of(&workspace, &home, &root.join("config"));
        let paths: Vec<String> = files.iter().map(|file| file.path.to_string()).collect();

        assert!(paths.contains(&under(&home, "work/AGENTS.md").to_string()));
        assert!(!paths.contains(&home.join("AGENTS.md").to_string()));
    }

    #[test]
    fn an_ancestor_file_widens_a_target_chain() {
        let (_dir, root) = tree();
        let home = root.join("home");
        let workspace = under(&home, "work/proj");
        write(&under(&home, "work/AGENTS.md"), "work rules\n");
        write(&workspace.join("AGENTS.md"), "root rules\n");

        let chain = chain_of(
            &workspace,
            &home,
            &root.join("config"),
            &under(&workspace, "src/main.rs"),
        );

        assert_eq!(
            scopes(&chain),
            vec![home.join("work").to_string(), workspace.to_string()]
        );
    }

    #[test]
    fn an_unresolvable_home_leaves_only_the_workspace_root() {
        let (_dir, root) = tree();
        let workspace = root.join("proj");
        write(&workspace.join("AGENTS.md"), "root rules\n");
        write(&under(&workspace, "pkg/AGENTS.md"), "package rules\n");

        let files = Options::new(&workspace, None, &root.join("config"))
            .discover()
            .expect("discover");
        assert_eq!(scopes(&files), vec![workspace.to_string()]);

        assert!(nested(&workspace, &[under(&workspace, "other/main.rs")]).is_empty());
        let below = nested(&workspace, &[under(&workspace, "pkg/main.rs")]);
        assert_eq!(scopes(&below), vec![workspace.join("pkg").to_string()]);
    }

    #[test]
    fn a_claude_file_is_used_only_without_an_agents_file() {
        let (_dir, root) = tree();
        let workspace = root.join("proj");
        write(&under(&workspace, "a/AGENTS.md"), "agents rules\n");
        write(&under(&workspace, "a/CLAUDE.md"), "claude rules in a\n");
        write(&under(&workspace, "b/CLAUDE.md"), "claude rules in b\n");
        write(&workspace.join("CLAUDE.md"), "root claude rules\n");

        let upfront = Options::new(&workspace, None, &root.join("config"))
            .discover()
            .expect("discover");
        let below = nested(
            &workspace,
            &[under(&workspace, "a/x.rs"), under(&workspace, "b/x.rs")],
        );
        let names: Vec<String> = below.iter().map(|file| file.path.to_string()).collect();
        assert_eq!(
            names,
            vec![
                under(&workspace, "a/AGENTS.md").to_string(),
                under(&workspace, "b/CLAUDE.md").to_string(),
            ]
        );
        assert_eq!(upfront.len(), 1);
        assert_eq!(upfront[0].path, workspace.join("CLAUDE.md"));
        assert_eq!(upfront[0].content, "root claude rules\n");
    }

    #[test]
    fn nested_files_are_not_loaded_up_front() {
        let (_dir, root) = tree();
        let workspace = root.join("proj");
        write(&workspace.join("AGENTS.md"), "root rules\n");
        write(&under(&workspace, "pkg/AGENTS.md"), "package rules\n");
        let upfront = Options::new(&workspace, None, &root.join("config"))
            .discover()
            .expect("discover");
        assert_eq!(upfront.len(), 1);
        assert_eq!(upfront[0].content, "root rules\n");
        let below = nested(&workspace, &[under(&workspace, "pkg/lib.rs")]);
        assert_eq!(below.len(), 1);
        assert_eq!(below[0].content, "package rules\n");

        let file = &below[0];
        let rendered = scoped_rules(file, &workspace, 1_000);
        assert!(
            rendered.starts_with(
                "<scoped-rules from=\"pkg/AGENTS.md\" applies-to=\"pkg/\">\npackage rules\n"
            ),
            "{rendered}"
        );
        assert!(rendered.ends_with("</scoped-rules>"));
    }

    #[test]
    fn disabling_reading_produces_nothing() {
        let (_dir, root) = tree();
        let workspace = root.join("proj");
        write(&workspace.join("AGENTS.md"), "root rules\n");

        let options = Options {
            enabled: false,
            ..Options::new(&workspace, Some(&root), &root.join("config"))
        };
        assert!(options.discover().expect("discover").is_empty());
        assert!(render(&[]).is_empty());
    }

    #[test]
    fn an_oversized_file_is_truncated_with_a_marker_and_an_omission_record() {
        let (_dir, root) = tree();
        let home = root.join("home");
        let workspace = home.join("proj");
        let path = workspace.join("AGENTS.md");
        let content = "rule line\n".repeat(20_000);
        assert!(content.len() > resolve_limit(LimitName::ProjectInstructionFileBytes));
        write(&path, &content);

        let files = files_of(&workspace, &home, &root.join("config"));
        assert_eq!(files.len(), 1);
        let rendered = render(&[&files[0]]);

        assert!(rendered.contains("<instructions-truncated"));
        assert!(rendered.contains(&format!(
            "reason=\"{}\"",
            LimitName::ProjectInstructionFileBytes.as_str()
        )));
        assert!(rendered.contains(&path.to_string()));
        assert!(rendered.len() <= resolve_limit(LimitName::ProjectInstructionsTotalBytes));
        assert!(!rendered.contains(&content));
    }

    #[test]
    fn an_oversized_file_is_read_within_its_bound_and_reports_its_true_size() {
        let (_dir, root) = tree();
        let home = root.join("home");
        let workspace = home.join("proj");
        let path = workspace.join("AGENTS.md");
        let declared = resolve_limit(LimitName::ProjectInstructionFileBytes)
            .saturating_mul(4)
            .saturating_add(7);
        std::fs::create_dir_all(&workspace).expect("create dir");
        std::fs::write(&path, "a".repeat(declared)).expect("write");

        let files = files_of(&workspace, &home, &root.join("config"));
        let file = files.first().expect("one file");

        assert!(
            file.content.len()
                <= resolve_limit(LimitName::ProjectInstructionFileBytes).saturating_add(1)
        );
        assert_eq!(file.declared_bytes, declared as u64);

        let rendered = render(&[file]);
        assert!(rendered.contains(&format!("observed_bytes=\"{declared}\"")));
    }

    #[test]
    fn a_bound_that_cuts_a_character_keeps_the_text_before_it() {
        let (_dir, root) = tree();
        let home = root.join("home");
        let workspace = home.join("proj");
        let cap = resolve_limit(LimitName::ProjectInstructionFileBytes);
        // Two-byte characters from the first byte, so a read of one byte past
        // an even cap stops inside one.
        assert_eq!(cap % 2, 0);
        let content = "\u{e9}".repeat(cap);
        write(&workspace.join("AGENTS.md"), &content);

        let files = files_of(&workspace, &home, &root.join("config"));
        let file = files.first().expect("the file is kept");

        assert_eq!(file.content.len(), cap);
        assert!(file.content.chars().all(|character| character == '\u{e9}'));
        assert_eq!(file.declared_bytes, content.len() as u64);
        assert!(render(&[file]).contains("<instructions-truncated"));
    }

    #[test]
    fn a_short_file_ending_inside_a_character_is_read_in_a_code_page() {
        let (_dir, root) = tree();
        let home = root.join("home");
        let workspace = home.join("proj");
        std::fs::create_dir_all(&workspace).expect("create dir");
        std::fs::write(workspace.join("AGENTS.md"), b"rules \xc3").expect("write");

        // Nothing was cut from it, so the byte is a character of its own.
        let files = files_of(&workspace, &home, &root.join("config"));
        assert_eq!(files[0].content, "rules \u{c3}");
    }

    /// Returns the paths of every discovered file.
    #[cfg(unix)]
    fn paths_of(files: &[InstructionFile]) -> Vec<Utf8PathBuf> {
        files.iter().map(|file| file.path.clone()).collect()
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_leaving_the_workspace_is_not_read() {
        let (_dir, root) = tree();
        let home = root.join("home");
        let workspace = home.join("proj");
        write(&home.join("secret"), "private key material\n");
        std::fs::create_dir_all(workspace.join("pkg")).expect("create dir");
        std::os::unix::fs::symlink("../../secret", under(&workspace, "pkg/AGENTS.md"))
            .expect("symlink");
        write(&workspace.join("AGENTS.md"), "root rules\n");

        let files = chain_of(
            &workspace,
            &home,
            &root.join("config"),
            &under(&workspace, "pkg/lib.rs"),
        );

        assert_eq!(paths_of(&files), vec![workspace.join("AGENTS.md")]);
        assert!(render(&refs(&files)).contains("root rules"));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_that_stays_inside_the_workspace_is_read() {
        let (_dir, root) = tree();
        let home = root.join("home");
        let workspace = home.join("proj");
        write(&under(&workspace, "shared/rules.md"), "shared rules\n");
        std::fs::create_dir_all(workspace.join("pkg")).expect("create dir");
        std::os::unix::fs::symlink("../shared/rules.md", under(&workspace, "pkg/AGENTS.md"))
            .expect("symlink");

        let files = chain_of(
            &workspace,
            &home,
            &root.join("config"),
            &under(&workspace, "pkg/lib.rs"),
        );

        assert_eq!(paths_of(&files), vec![under(&workspace, "pkg/AGENTS.md")]);
        assert_eq!(files[0].content, "shared rules\n");
    }

    #[cfg(unix)]
    #[test]
    fn an_ancestor_or_user_file_linking_out_of_its_directory_is_not_read() {
        let (_dir, root) = tree();
        let home = root.join("home");
        let work = home.join("work");
        let workspace = work.join("proj");
        let config = root.join("config");
        write(&home.join("secret"), "private key material\n");
        std::fs::create_dir_all(&workspace).expect("create dir");
        std::fs::create_dir_all(&config).expect("create dir");
        std::os::unix::fs::symlink("../secret", work.join("AGENTS.md")).expect("symlink");
        std::os::unix::fs::symlink(home.join("secret"), config.join("AGENTS.md")).expect("symlink");

        assert!(files_of(&workspace, &home, &config).is_empty());
    }

    #[test]
    fn the_combined_cap_drops_wider_files_before_the_narrowest() {
        let (_dir, root) = tree();
        let home = root.join("home");
        let workspace = home.join("proj");
        let wide = under(&workspace, "pkg/AGENTS.md");
        let narrow = under(&workspace, "pkg/nested/AGENTS.md");
        write(&workspace.join("AGENTS.md"), "root rules\n");
        write(&wide, &"wide rule\n".repeat(20_000));
        write(&narrow, &"narrow rule\n".repeat(20_000));

        let chain = chain_of(
            &workspace,
            &home,
            &root.join("config"),
            &under(&workspace, "pkg/nested/src/lib.rs"),
        );
        let rendered = render(&refs(&chain));

        assert!(rendered.len() <= resolve_limit(LimitName::ProjectInstructionsTotalBytes));
        assert!(rendered.contains("narrow rule"));
        assert!(rendered.contains(&format!(
            "reason=\"{}\"",
            LimitName::ProjectInstructionsTotalBytes.as_str()
        )));
        assert!(rendered.contains(&wide.to_string()));
        assert!(!rendered.contains(&"wide rule".repeat(2)));
    }

    #[test]
    fn sections_are_labelled_with_their_scope() {
        let (_dir, root) = tree();
        let home = root.join("home");
        let workspace = home.join("proj");
        write(&workspace.join("AGENTS.md"), "root rules\n");

        let files = files_of(&workspace, &home, &root.join("config"));
        let rendered = render(&[&files[0]]);

        assert!(rendered.contains(&format!("scope=\"{workspace}\"")));
        assert!(rendered.contains(&format!("from=\"{}\"", workspace.join("AGENTS.md"))));
        assert!(rendered.contains("root rules"));
    }

    #[test]
    fn only_the_directories_on_the_way_to_a_target_are_looked_in() {
        let (_dir, root) = tree();
        let home = root.join("home");
        let workspace = home.join("proj");
        let config = root.join("config");
        for index in 0..1500 {
            std::fs::create_dir_all(under(&workspace, &format!("node_modules/d{index:04}")))
                .expect("create dir");
        }
        write(&under(&workspace, "node_modules/d1499/AGENTS.md"), "last\n");
        write(&under(&workspace, "src/ui/button.rs"), "\n");
        let _ = looked_in();

        assert!(files_of(&workspace, &home, &config).is_empty());
        assert_eq!(looked_in(), [config, workspace.clone()]);

        // A folder two calls of a step touch is looked in once.
        let target = under(&workspace, "src/ui/button.rs");
        assert!(nested(&workspace, &[target.clone(), target]).is_empty());
        assert_eq!(
            looked_in(),
            [workspace.join("src"), under(&workspace, "src/ui")]
        );

        // However many directories there are, the touched one is not missed.
        let last = nested(
            &workspace,
            &[under(&workspace, "node_modules/d1499/index.js")],
        );
        assert_eq!(last[0].content, "last\n");
        assert_eq!(
            looked_in(),
            [
                workspace.join("node_modules"),
                under(&workspace, "node_modules/d1499"),
            ]
        );
    }

    #[test]
    fn hidden_directories_are_not_scanned() {
        let (_dir, root) = tree();
        let home = root.join("home");
        let workspace = home.join("proj");
        write(&under(&workspace, ".cache/AGENTS.md"), "cache rules\n");
        write(
            &under(&workspace, ".cache/pkg/AGENTS.md"),
            "cached package\n",
        );
        write(&workspace.join("AGENTS.md"), "root rules\n");

        let files = chain_of(
            &workspace,
            &home,
            &root.join("config"),
            &under(&workspace, ".cache/pkg/lib.rs"),
        );
        let paths: Vec<String> = files.iter().map(|file| file.path.to_string()).collect();

        assert_eq!(paths, vec![workspace.join("AGENTS.md").to_string()]);
    }

    #[test]
    fn a_target_is_followed_to_where_its_dots_lead() {
        let (_dir, root) = tree();
        let workspace = root.join("proj");
        write(&under(&workspace, "a/AGENTS.md"), "rules in a\n");
        write(&under(&workspace, "b/AGENTS.md"), "rules in b\n");
        write(&root.join("AGENTS.md"), "outside\n");

        let found = nested(&workspace, &[under(&workspace, "a/../b/./x.rs")]);
        assert_eq!(scopes(&found), vec![workspace.join("b").to_string()]);
        assert!(nested(&workspace, &[under(&workspace, "a/../../x.rs")]).is_empty());
    }

    #[test]
    fn a_directory_is_named_as_it_is_spelled_on_disk() {
        let (_dir, root) = tree();
        let workspace = root.join("proj");
        write(&under(&workspace, "Pkg/AGENTS.md"), "package rules\n");
        if !workspace.join("pKG").is_dir() {
            return; // Names differ by case here, so there is one spelling only.
        }

        let found = nested(
            &workspace,
            &[under(&workspace, "pKG/a.rs"), under(&workspace, "Pkg/b.rs")],
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, under(&workspace, "Pkg/AGENTS.md"));
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_directory_on_the_way_is_not_followed() {
        let (_dir, root) = tree();
        let workspace = root.join("proj");
        write(&under(&workspace, "real/AGENTS.md"), "real rules\n");
        std::os::unix::fs::symlink("real", workspace.join("linked")).expect("symlink");

        assert!(nested(&workspace, &[under(&workspace, "linked/a.rs")]).is_empty());
    }

    #[test]
    fn an_unreadable_candidate_is_skipped_rather_than_failing() {
        let (_dir, root) = tree();
        let home = root.join("home");
        let workspace = home.join("proj");
        std::fs::create_dir_all(workspace.join("AGENTS.md")).expect("create dir named like a file");
        write(&under(&workspace, "pkg/AGENTS.md"), "package rules\n");

        let files = chain_of(
            &workspace,
            &home,
            &root.join("config"),
            &under(&workspace, "pkg/lib.rs"),
        );
        let paths: Vec<String> = files.iter().map(|file| file.path.to_string()).collect();

        assert_eq!(paths, vec![under(&workspace, "pkg/AGENTS.md").to_string()]);
    }

    #[test]
    fn discovery_falls_back_to_the_process_configuration_root() {
        let (_dir, root) = tree();
        let workspace = root.join("proj");
        write(&workspace.join("AGENTS.md"), "root rules\n");

        let files = discover(&workspace, None).expect("discover");
        assert!(
            files
                .iter()
                .any(|file| file.path == workspace.join("AGENTS.md"))
        );
    }
}
