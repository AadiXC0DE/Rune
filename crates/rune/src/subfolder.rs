//! What somebody who starts Rune in a subfolder of a project has to know: the folder it
//! is started in is the project, so sessions and settings of the one above are not here.

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::paths::Paths;

/// The folders above `workspace`, the nearest first, as far as the home folder.
fn above(workspace: &Utf8Path) -> impl Iterator<Item = Utf8PathBuf> {
    let home = rune_core::paths::home_directory()
        .map(|home| rune_policy::trust::canonical_workspace(&home));
    let here = rune_policy::trust::canonical_workspace(workspace);
    let folders: Vec<Utf8PathBuf> = here.ancestors().skip(1).map(Utf8Path::to_owned).collect();
    folders
        .into_iter()
        .take_while(move |folder| Some(folder) != home.as_ref())
}

/// Names the nearest folder above that has sessions.
#[must_use]
pub fn sessions_line(paths: &Paths, workspace: &Utf8Path) -> Option<String> {
    above(workspace).find_map(|folder| {
        let count = crate::session_log::list_scoped(paths, Some(&folder)).len();
        let has = match count {
            0 => return None,
            1 => "has 1".to_owned(),
            count => format!("has {count}"),
        };
        let folder = rune_core::paths::display_path(folder.as_str());
        Some(format!(
            "{folder} above {has}: start rune there, or see rune sessions --all"
        ))
    })
}

/// What a project says that is read only in the folder Rune is started in.
const OF_THE_FOLDER: [&str; 6] = [
    ".rune.toml",
    ".mcp.json",
    ".rune/hooks.toml",
    ".rune/commands",
    ".rune/tools",
    ".rune/agents",
];

/// Names what the repository this folder is in says at its root and is not read here.
#[must_use]
pub fn settings_line(workspace: &Utf8Path) -> Option<String> {
    if workspace.join(".git").exists() {
        return None;
    }
    let root = above(workspace).find(|folder| folder.join(".git").exists())?;
    let unread: Vec<&str> = OF_THE_FOLDER
        .into_iter()
        .filter(|name| root.join(name).exists() && !workspace.join(name).exists())
        .collect();
    (!unread.is_empty()).then(|| {
        format!(
            "this is a folder in {}; read only when rune is started there: {}",
            rune_core::paths::display_path(root.as_str()),
            unread.join(", ")
        )
    })
}
