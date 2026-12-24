//! Which files changed over several spans of a session, and what they held
//! before, for a review of what a session did.

use std::collections::BTreeMap;

use rune_core::error::{ErrorCode, Result, RuneError};

use super::{DEFAULT_DEADLINE, Shadow, Stored, stored, trimmed};

/// Trees named in one call, well within the longest command line of Windows.
const TREES_AT_ONCE: usize = 200;

/// What a snapshot holds of a file, or its size where that is too much to read.
pub type HeldFile = std::result::Result<Vec<u8>, usize>;

impl Shadow {
    /// The files that differ within each pair of trees or commits, in order and
    /// without private ones. Two gits answer for up to a hundred pairs, since a
    /// long session has many.
    pub fn touched(&self, spans: &[(String, String)]) -> Result<Vec<Vec<String>>> {
        let mut found = Vec::with_capacity(spans.len());
        let private = self.private_files();
        for spans in spans.chunks(TREES_AT_ONCE / 2) {
            let specs: Vec<String> = spans
                .iter()
                .flat_map(|(from, to)| [from, to])
                .map(|object| format!("{object}^{{tree}}"))
                .collect();
            let mut arguments = vec!["rev-parse"];
            arguments.extend(specs.iter().map(String::as_str));
            let named = trimmed(&self.git(&arguments, DEFAULT_DEADLINE)?);
            let trees: Vec<&str> = named.lines().collect();
            let pairs: Vec<String> = trees
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| format!("{}\n", pair.join(" ")))
                .collect();
            let listed = self
                .snapshot_git_with(
                    &[
                        "diff-tree",
                        "--stdin",
                        "-r",
                        "-z",
                        "--no-renames",
                        "--name-only",
                    ],
                    None,
                    Some(
                        &|process| Ok(process.write(pairs.concat().as_bytes(), DEFAULT_DEADLINE)?),
                    ),
                    DEFAULT_DEADLINE,
                )
                .map_err(|failure| failure.error)?;
            // Each pair is repeated on a line, and its files follow, a zero byte
            // after each.
            let mut rest = listed.as_slice();
            for (index, pair) in pairs.iter().enumerate() {
                rest = rest.strip_prefix(pair.as_bytes()).ok_or_else(|| {
                    RuneError::new(
                        ErrorCode::Internal,
                        "git compared other trees than it was asked to",
                    )
                })?;
                let next = pairs.get(index.saturating_add(1)).map(String::as_bytes);
                let mut files = Vec::new();
                while !rest.is_empty() && next.is_none_or(|next| !rest.starts_with(next)) {
                    let end = rest.iter().position(|byte| *byte == 0);
                    let (name, after) = rest.split_at(end.unwrap_or(rest.len()));
                    rest = after.get(1..).unwrap_or_default();
                    let name = String::from_utf8_lossy(name).into_owned();
                    if !private.holds(&self.workspace.join(&name)) {
                        files.push(name);
                    }
                }
                found.push(files);
            }
        }
        Ok(found)
    }

    /// What `tree` holds for each of `files`. One it does not have is left out,
    /// and so is one of more than `largest` bytes, with its size in its place.
    pub fn contents(
        &self,
        tree: &str,
        files: &[&str],
        largest: usize,
    ) -> Result<BTreeMap<String, HeldFile>> {
        let listed = self.list(tree)?;
        let held: BTreeMap<&str, Stored<'_>> = stored(&listed).collect();
        let mut found = BTreeMap::new();
        let mut wanted = Vec::new();
        for file in files {
            match held.get(file) {
                // A repository inside the workspace has its own history.
                Some(stored) if stored.mode == "160000" => {}
                Some(stored) if stored.size > largest => {
                    found.insert((*file).to_owned(), Err(stored.size));
                }
                Some(stored) => wanted.push((*file, *stored)),
                None => {}
            }
        }
        self.read_files(wanted, &mut |path, _, content| {
            found.insert(path.to_owned(), Ok(content.to_vec()));
            Ok(())
        })?;
        Ok(found)
    }
}
