//! Installing and replacing the binary.
//!
//! An artifact is only installed when its checksum matches a value supplied with
//! it, so a tampered or truncated download is refused before it can replace
//! anything. Replacement is staged beside the target and renamed over it, so the
//! old binary is either wholly replaced or wholly kept, never half of each. On
//! Windows a running program is renamed out of the way for that, and deleted when
//! Rune next starts.
//! Each staging file has a unique name and is created exclusively, so an
//! existing file or symlink cannot redirect the write.
//!
//! A local artifact installs without any network access, which is what makes the
//! same code path usable on a machine that has none.
//! Release archives are verified as downloaded, then decoded to their single
//! regular `rune` (`rune.exe` on Windows) member before staging. Raw binaries are
//! still accepted.

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::error::{ErrorCode, Result, RuneError};
use sha2::{Digest, Sha256};
use std::io::Read as _;

mod zip;

/// Largest artifact accepted, in bytes.
pub const MAX_ARTIFACT_BYTES: u64 = 512 * 1024 * 1024;

/// Where an artifact comes from.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Source {
    /// A file already on this machine.
    Local(Utf8PathBuf),
    /// A URL to fetch.
    Remote(String),
}

impl Source {
    /// Parses a source from its written form.
    ///
    /// A value with a scheme is remote, and anything else is a path, so an
    /// air-gapped install is spelled by naming a file rather than by a flag that
    /// could be forgotten.
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
            Self::Remote(trimmed.to_owned())
        } else {
            Self::Local(Utf8PathBuf::from(trimmed))
        }
    }

    /// Returns true when this source needs the network.
    #[must_use]
    pub const fn is_remote(&self) -> bool {
        matches!(self, Self::Remote(_))
    }
}

/// A verified artifact, held in memory until it is installed.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Artifact {
    /// The bytes.
    pub bytes: Vec<u8>,
    /// Lowercase hexadecimal digest of those bytes.
    pub digest: String,
}

impl Artifact {
    /// Builds an artifact from bytes.
    #[must_use]
    pub fn new(bytes: Vec<u8>) -> Self {
        let digest = digest_of(&bytes);
        Self { bytes, digest }
    }

    /// Reads an artifact from a file.
    pub fn from_file(path: &Utf8Path) -> Result<Self> {
        let metadata = std::fs::metadata(path).map_err(|err| {
            RuneError::new(
                ErrorCode::NotFound,
                format!("`{path}` could not be read: {err}"),
            )
            .with_hint("check the path to the artifact")
        })?;
        if metadata.len() > MAX_ARTIFACT_BYTES {
            return Err(RuneError::too_large(
                "artifact",
                usize::try_from(metadata.len()).unwrap_or(usize::MAX),
                usize::try_from(MAX_ARTIFACT_BYTES).unwrap_or(usize::MAX),
            ));
        }
        let bytes = std::fs::read(path).map_err(RuneError::from)?;
        Ok(Self::new(bytes))
    }

    /// Checks the artifact against an expected digest.
    ///
    /// The comparison is case-insensitive, because a published checksum is often
    /// uppercase and a user pasting one should not have to care.
    pub fn verify(&self, expected: &str) -> Result<()> {
        let expected = expected.trim().to_ascii_lowercase();
        if expected.is_empty() {
            return Err(
                RuneError::invalid_field("checksum", "a checksum is required to install")
                    .with_hint("pass the published checksum for this artifact"),
            );
        }
        if !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(RuneError::invalid_field(
                "checksum",
                format!("`{expected}` is not a hexadecimal digest"),
            ));
        }
        if self.digest != expected {
            return Err(RuneError::new(
                ErrorCode::InvalidState,
                format!(
                    "the artifact does not match its checksum: computed {}, expected {expected}",
                    self.digest
                ),
            )
            .with_hint("download the artifact again from the published location"));
        }
        Ok(())
    }
}

/// Returns the path a local source reads from.
///
/// Present so the local path is one obvious function rather than a match arm at
/// each call site, which is what keeps an air-gapped install from growing a
/// network call by accident.
#[must_use]
pub fn local_path(source: &Source) -> &str {
    match source {
        Source::Local(path) => path.as_str(),
        Source::Remote(url) => url.as_str(),
    }
}

/// Returns the lowercase hexadecimal SHA-256 digest of some bytes.
#[must_use]
pub fn digest_of(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Decodes only the single-file archive formats used by release staging. No archive
/// path is ever used as a filesystem destination.
pub(crate) fn release_binary(bytes: &[u8]) -> Result<std::borrow::Cow<'_, [u8]>> {
    const MAX_TRAILER_BYTES: u64 = 20 * 512;

    if bytes.starts_with(b"PK") {
        return zip::release_binary(bytes).map(std::borrow::Cow::Owned);
    }

    if !bytes.starts_with(&[0x1f, 0x8b]) {
        return Ok(std::borrow::Cow::Borrowed(bytes));
    }

    let mut decoder = flate2::bufread::GzDecoder::new(bytes);
    let mut header = [0_u8; 512];
    decoder
        .read_exact(&mut header)
        .map_err(|err| archive_read_error(&err))?;
    let checksum: u64 = header
        .iter()
        .enumerate()
        .map(|(index, byte)| {
            if (148..156).contains(&index) {
                u64::from(b' ')
            } else {
                u64::from(*byte)
            }
        })
        .sum();
    if tar_octal(&header[148..156])? != checksum {
        return Err(invalid_archive("the tar header checksum does not match"));
    }

    let name = if cfg!(windows) { "rune.exe" } else { "rune" };
    if !header[..100]
        .strip_prefix(name.as_bytes())
        .is_some_and(|suffix| suffix.iter().all(|byte| *byte == 0))
        || header[345..500].iter().any(|byte| *byte != 0)
        || header[157..257].iter().any(|byte| *byte != 0)
        || !matches!(header[156], 0 | b'0')
    {
        return Err(invalid_archive(format!(
            "expected a single regular `{name}` member at the archive root"
        )));
    }

    let size = tar_octal(&header[124..136])?;
    if size == 0 {
        return Err(invalid_archive("the executable member is empty"));
    }
    if size > MAX_ARTIFACT_BYTES {
        return Err(RuneError::too_large(
            "archive executable",
            usize::try_from(size).unwrap_or(usize::MAX),
            usize::try_from(MAX_ARTIFACT_BYTES).unwrap_or(usize::MAX),
        ));
    }
    let mut binary = Vec::new();
    decoder
        .by_ref()
        .take(size)
        .read_to_end(&mut binary)
        .map_err(|err| archive_read_error(&err))?;
    if binary.len() as u64 != size {
        return Err(invalid_archive("the executable member is truncated"));
    }

    let padding = (512_u64.saturating_sub(size % 512) % 512) as usize;
    let mut block = [0_u8; 512];
    decoder
        .read_exact(&mut block[..padding])
        .map_err(|err| archive_read_error(&err))?;
    if block[..padding].iter().any(|byte| *byte != 0) {
        return Err(invalid_archive("the executable padding is not zero"));
    }

    // Require both end blocks and allow conventional tar record padding. Bound
    // this read too, so compressed zeroes cannot cause unbounded allocation.
    let mut trailer = Vec::new();
    decoder
        .by_ref()
        .take(MAX_TRAILER_BYTES.saturating_add(1))
        .read_to_end(&mut trailer)
        .map_err(|err| archive_read_error(&err))?;
    if trailer.len() < 1024
        || trailer.len() as u64 > MAX_TRAILER_BYTES
        || trailer.len() % 512 != 0
        || trailer.iter().any(|byte| *byte != 0)
        || !decoder.get_ref().is_empty()
    {
        return Err(invalid_archive(
            "expected only tar end blocks after the executable member",
        ));
    }
    Ok(std::borrow::Cow::Owned(binary))
}

fn tar_octal(field: &[u8]) -> Result<u64> {
    let text = std::str::from_utf8(field)
        .map_err(|_| invalid_archive("a tar numeric field is not ASCII"))?
        .trim_matches(['\0', ' ']);
    u64::from_str_radix(text, 8)
        .map_err(|_| invalid_archive("a tar numeric field is not valid octal"))
}

fn invalid_archive(message: impl Into<String>) -> RuneError {
    RuneError::invalid_field("archive", message)
}

fn archive_read_error(error: &std::io::Error) -> RuneError {
    invalid_archive(format!("the release archive could not be decoded: {error}"))
}

/// Replaces the binary at `target` with a verified artifact.
///
/// The staged file is written beside the target and renamed over it, so a crash
/// or a failed write leaves the original in place. The executable bit is set on
/// the staged file before the rename, because a binary that cannot be executed
/// is not an installed binary.
pub fn install(target: &Utf8Path, artifact: &Artifact, expected: &str) -> Result<()> {
    artifact.verify(expected)?;
    let binary = release_binary(&artifact.bytes)?;

    let parent = target.parent().ok_or_else(|| {
        RuneError::invalid_field("target", format!("`{target}` has no parent directory"))
    })?;
    let (staged, mut file) = create_staged(parent)?;

    // Written first, then checked, then renamed. A failure at any point before
    // the rename leaves the original untouched.
    let written = write_staged(&mut file, &staged, &binary)
        .and_then(|()| set_executable(&file))
        .and_then(|()| file.sync_all().map_err(RuneError::from));
    // Close the file before removing or renaming it, including on Windows.
    drop(file);
    if let Err(err) = written {
        let _ = std::fs::remove_file(&staged);
        return Err(err);
    }

    put_in_place(&staged, target).map_err(|err| {
        let _ = std::fs::remove_file(&staged);
        RuneError::new(
            ErrorCode::PermissionDenied,
            format!("`{target}` could not be replaced: {err}"),
        )
        .with_hint("check that the directory is writable")
    })
}

/// Most replaced programs kept beside the new one, while each still runs.
const REPLACED_KEPT: u8 = 4;

/// Where a program that Windows would not replace while it runs is moved to.
fn replaced_paths(target: &Utf8Path) -> impl Iterator<Item = Utf8PathBuf> {
    (1..=REPLACED_KEPT).map(move |number| format!("{target}.replaced-{number}").into())
}

/// Moves `staged` to `target`.
///
/// Windows neither writes over nor deletes the file of a running program, but
/// lets it be renamed. So there the old program steps aside first, and comes
/// back when the new one cannot take its place.
fn put_in_place(staged: &Utf8Path, target: &Utf8Path) -> std::io::Result<()> {
    let refused = match std::fs::rename(staged, target) {
        Err(err) if cfg!(windows) => err,
        done => return done,
    };
    let Some(aside) = step_aside(target) else {
        return Err(refused);
    };
    std::fs::rename(staged, target).map_err(|err| match std::fs::rename(&aside, target) {
        Ok(()) => err,
        Err(_) => std::io::Error::new(
            err.kind(),
            format!("{err}; the old program is now {aside}, rename it back by hand"),
        ),
    })
}

/// Renames the program at `target` to a free name beside it, and returns that.
fn step_aside(target: &Utf8Path) -> Option<Utf8PathBuf> {
    if !std::fs::symlink_metadata(target).is_ok_and(|found| found.is_file()) {
        return None;
    }
    // A name still taken by a running program refuses the rename.
    replaced_paths(target).find(|aside| std::fs::rename(target, aside).is_ok())
}

/// Deletes the programs an upgrade replaced while they ran, except one that
/// still runs, which a later start deletes. Windows only: nothing is left
/// behind elsewhere.
pub fn delete_replaced(target: &Utf8Path) {
    if cfg!(windows) {
        for path in replaced_paths(target) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Creates an owned staging file beside the target, retrying name collisions.
fn create_staged(parent: &Utf8Path) -> Result<(Utf8PathBuf, std::fs::File)> {
    for _ in 0..16 {
        let path = parent.join(format!(
            ".rune-install-staged-{}",
            rune_core::SessionId::generate()
        ));
        match open_staged(&path) {
            Ok(file) => return Ok((path, file)),
            // An existing file, including a dangling symlink, belongs to
            // someone else. Leave it untouched and try a fresh name.
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(RuneError::new(
                    ErrorCode::PermissionDenied,
                    format!("`{path}` could not be created: {err}"),
                ));
            }
        }
    }
    Err(RuneError::new(
        ErrorCode::PermissionDenied,
        format!("could not create a unique upgrade staging file in `{parent}`"),
    ))
}

/// Atomically refuses any existing path rather than following or truncating it.
fn open_staged(path: &Utf8Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}

/// Writes only through the handle returned by exclusive creation.
fn write_staged(file: &mut std::fs::File, path: &Utf8Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    file.write_all(bytes).map_err(|err| {
        RuneError::new(
            ErrorCode::TransportFailure,
            format!("`{path}` could not be written: {err}"),
        )
    })
}

/// Marks a file executable.
#[cfg(unix)]
fn set_executable(file: &std::fs::File) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    file.set_permissions(std::fs::Permissions::from_mode(0o755))
        .map_err(RuneError::from)
}

/// Marks a file executable.
#[cfg(not(unix))]
fn set_executable(_file: &std::fs::File) -> Result<()> {
    // The platform decides executability from the file name.
    Ok(())
}

/// What became of a program that was to be removed.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Removal {
    /// Nothing was there.
    Absent,
    /// It is gone.
    Removed,
    /// It runs no more from its place, but Windows keeps its file, renamed to
    /// this, for as long as it runs.
    Left(Utf8PathBuf),
}

/// Removes the binary at `target`, and what upgrades left beside it.
///
/// Reports what was there and what is left, so a caller says what happened.
pub fn remove_binary(target: &Utf8Path) -> Result<Removal> {
    delete_replaced(target);
    match std::fs::remove_file(target) {
        Ok(()) => Ok(Removal::Removed),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Removal::Absent),
        Err(_)
            if cfg!(windows)
                && let Some(aside) = step_aside(target) =>
        {
            Ok(Removal::Left(aside))
        }
        Err(err) => Err(RuneError::new(
            ErrorCode::PermissionDenied,
            format!("`{target}` could not be removed: {err}"),
        )
        .with_hint("check that the directory is writable")),
    }
}

/// Refuses to remove a binary that was not installed: a development build, or
/// one inside a build output directory, unless the caller named it.
///
/// Uninstall removes the binary it was started from, so running it from a
/// checkout would delete the build being worked on.
pub fn check_removable_binary(target: &Utf8Path, named: bool, channel: &str) -> Result<()> {
    if named {
        return Ok(());
    }
    let parts: Vec<&str> = target.components().map(|part| part.as_str()).collect();
    let in_build_output = parts.windows(2).any(|pair| pair[0] == "target");
    if channel == "dev" || in_build_output {
        return Err(RuneError::new(
            ErrorCode::Unsupported,
            format!("`{target}` is a development build, not an installed copy"),
        )
        .with_hint("pass `--target <path>` to remove that file anyway"));
    }
    Ok(())
}

/// Refuses to remove a state directory that may not be Rune's own.
///
/// `RUNE_HOME` names the state directory itself, so a mistaken value could
/// point at a home directory or a filesystem root. Removal goes ahead only for
/// a directory that is none of those and holds something Rune writes there,
/// or that does not exist.
pub fn check_removable_state(
    paths: &rune_core::paths::Paths,
    home: Option<&Utf8Path>,
) -> Result<()> {
    let root = paths.state_root.as_path();
    if !root.exists() {
        return Ok(());
    }
    let refuse = |why: &str| {
        RuneError::new(
            ErrorCode::UnsafePath,
            format!("the state directory `{root}` {why}, so it was not removed"),
        )
        .with_hint("remove the directory yourself if it really holds only Rune's state")
    };
    if root
        .parent()
        .is_none_or(|parent| parent.as_str().is_empty())
    {
        return Err(refuse("is a filesystem root"));
    }
    if home.is_some_and(|home| home.starts_with(root)) {
        return Err(refuse("is or contains the home directory"));
    }
    let written_by_rune = [
        paths.trust_file(),
        paths.sessions_dir(),
        paths.usage_file(),
        paths.history_file(),
        paths.credentials_file(),
        paths.plan_sign_in_file(rune_net::chatgpt::NAME),
        paths.logs_dir(),
        paths.models_cache_file(),
        paths.mcp_tools_dir(),
    ];
    if !written_by_rune.iter().any(|path| path.exists()) {
        return Err(refuse("holds nothing Rune writes"));
    }
    Ok(())
}

/// Removes a directory and everything under it.
///
/// Reports what was removed, so a caller can say what happened rather than
/// claiming a removal that did not occur.
pub fn remove_state(root: &Utf8Path) -> Result<bool> {
    match std::fs::remove_dir_all(root) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(RuneError::new(
            ErrorCode::PermissionDenied,
            format!("`{root}` could not be removed: {err}"),
        )),
    }
}

/// Returns the path the running binary was started from.
///
/// Used as the default install target, so an upgrade replaces the binary the
/// user actually ran rather than a copy somewhere else.
pub fn current_binary() -> Result<Utf8PathBuf> {
    let path = std::env::current_exe().map_err(|err| {
        RuneError::new(
            ErrorCode::NotFound,
            format!("the running binary could not be located: {err}"),
        )
    })?;
    Utf8PathBuf::from_path_buf(path).map_err(|_| {
        RuneError::new(
            ErrorCode::UnsafePath,
            "the running binary is not at a UTF-8 path",
        )
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

    use super::*;

    #[test]
    fn uninstall_refuses_a_development_build_unless_it_is_named() {
        let built = Utf8Path::new("/work/rune/target/debug/rune");
        let installed = Utf8Path::new("/usr/local/bin/rune");
        assert!(check_removable_binary(built, false, "stable").is_err());
        assert!(check_removable_binary(installed, false, "dev").is_err());
        assert!(check_removable_binary(installed, false, "stable").is_ok());
        assert!(check_removable_binary(built, true, "dev").is_ok());
    }

    #[test]
    fn uninstall_removes_only_a_state_directory_that_is_runes() {
        let (_dir, root) = artifact_dir();
        let paths = |state: &Utf8Path| {
            rune_core::paths::Paths::resolve(
                Some(root.as_str()),
                None,
                None,
                None,
                Some(state.as_str()),
            )
        };
        // Missing: nothing to refuse.
        assert!(check_removable_state(&paths(&root.join("absent")), Some(&root)).is_ok());
        // The home directory itself, or a directory holding it.
        let home = root.join("home");
        std::fs::create_dir_all(home.join("sessions")).expect("home");
        let err = check_removable_state(&paths(&home), Some(&home)).expect_err("home");
        assert!(err.message().contains("home directory"), "{err}");
        assert!(check_removable_state(&paths(&root), Some(&home)).is_err());
        // A directory with nothing Rune writes.
        let other = root.join("projects");
        std::fs::create_dir_all(other.join("src")).expect("other");
        let err = check_removable_state(&paths(&other), Some(&home)).expect_err("foreign");
        assert!(err.message().contains("nothing Rune writes"), "{err}");
        // Rune's own state.
        let state = root.join("state");
        std::fs::create_dir_all(state.join("sessions")).expect("state");
        assert!(check_removable_state(&paths(&state), Some(&home)).is_ok());
    }

    fn artifact_dir() -> (tempfile::TempDir, Utf8PathBuf) {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8");
        (dir, root)
    }

    fn assert_no_staging_files(root: &Utf8Path) {
        assert!(std::fs::read_dir(root).expect("entries").all(|entry| {
            !entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .starts_with(".rune-install-staged")
        }));
    }

    #[test]
    fn staging_files_have_unique_names_beside_the_target() {
        let (_dir, root) = artifact_dir();
        let (first_path, first) = create_staged(&root).expect("first stage");
        let (second_path, second) = create_staged(&root).expect("second stage");

        assert_ne!(first_path, second_path);
        assert_eq!(first_path.parent(), Some(root.as_path()));
        assert_eq!(second_path.parent(), Some(root.as_path()));
        assert!(first.metadata().expect("first metadata").is_file());
        assert!(second.metadata().expect("second metadata").is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                first.metadata().unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn exclusive_staging_creation_does_not_truncate_existing_files() {
        let (_dir, root) = artifact_dir();
        let path = root.join(".rune-install-staged-collision");
        std::fs::write(&path, b"original").expect("seed collision");

        let error = open_staged(&path).expect_err("existing path refused");
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&path).unwrap(), b"original");
    }

    #[test]
    #[cfg(unix)]
    fn exclusive_staging_creation_refuses_live_and_dangling_symlinks() {
        let (_dir, root) = artifact_dir();
        let victim = root.join("victim");
        let path = root.join(".rune-install-staged-collision");
        std::os::unix::fs::symlink(&victim, &path).expect("seed symlink");

        for bytes in [None, Some(b"original".as_slice())] {
            if let Some(bytes) = bytes {
                std::fs::write(&victim, bytes).expect("seed victim");
            }
            let error = open_staged(&path).expect_err("symlink refused");
            assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
            assert_eq!(std::fs::read_link(&path).unwrap(), victim.as_std_path());
            assert_eq!(std::fs::read(&victim).ok().as_deref(), bytes);
        }
    }

    #[test]
    fn a_source_names_a_file_or_a_url() {
        assert_eq!(
            Source::parse("/tmp/rune.tar.gz"),
            Source::Local(Utf8PathBuf::from("/tmp/rune.tar.gz"))
        );
        assert_eq!(
            Source::parse("https://example.test/rune.tar.gz"),
            Source::Remote(String::from("https://example.test/rune.tar.gz"))
        );
        assert!(Source::parse("https://example.test/x").is_remote());
        assert!(!Source::parse("./rune.tar.gz").is_remote());
    }

    #[test]
    fn a_checksum_round_trips_through_its_written_form() {
        let artifact = Artifact::new(b"payload".to_vec());
        artifact.verify(&artifact.digest).expect("verified");
        // A published checksum is often uppercase.
        artifact
            .verify(&artifact.digest.to_ascii_uppercase())
            .expect("verified");
    }

    #[test]
    fn a_tampered_artifact_is_refused() {
        let artifact = Artifact::new(b"payload".to_vec());
        let err = artifact
            .verify(&digest_of(b"different"))
            .expect_err("refused");
        assert_eq!(err.code(), ErrorCode::InvalidState);
        assert!(err.hint().is_some());
    }

    #[test]
    fn a_missing_checksum_is_refused() {
        // Installing without one would make verification optional, which is the
        // same as not having it.
        let artifact = Artifact::new(b"payload".to_vec());
        let err = artifact.verify("").expect_err("refused");
        assert_eq!(err.code(), ErrorCode::InvalidField);
    }

    #[test]
    fn a_checksum_that_is_not_hexadecimal_is_refused() {
        let artifact = Artifact::new(b"payload".to_vec());
        let err = artifact.verify("not a digest").expect_err("refused");
        assert_eq!(err.code(), ErrorCode::InvalidField);
    }

    #[test]
    fn a_verified_artifact_replaces_the_target() {
        let (_dir, root) = artifact_dir();
        let target = root.join("rune");
        std::fs::write(&target, b"old").expect("seeded");

        let artifact = Artifact::new(b"new binary".to_vec());
        install(&target, &artifact, &artifact.digest).expect("installed");

        assert_eq!(std::fs::read(&target).expect("read"), b"new binary");
        assert_no_staging_files(&root);
    }

    #[test]
    fn a_refused_install_leaves_the_original_untouched() {
        // A checksum failure must not have replaced anything, even partially.
        let (_dir, root) = artifact_dir();
        let target = root.join("rune");
        std::fs::write(&target, b"original").expect("seeded");

        let artifact = Artifact::new(b"tampered".to_vec());
        let err = install(&target, &artifact, &digest_of(b"expected")).expect_err("refused");
        assert_eq!(err.code(), ErrorCode::InvalidState);
        assert_eq!(std::fs::read(&target).expect("read"), b"original");
        assert_no_staging_files(&root);
    }

    #[cfg(unix)]
    #[test]
    fn an_installed_binary_is_executable() {
        use std::os::unix::fs::PermissionsExt as _;

        let (_dir, root) = artifact_dir();
        let target = root.join("rune");
        let artifact = Artifact::new(b"binary".to_vec());
        install(&target, &artifact, &artifact.digest).expect("installed");

        let mode = std::fs::metadata(&target)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o755, "the installed binary is not executable");
    }

    #[test]
    fn a_replacement_never_leaves_a_half_written_file() {
        // The target always holds either the old bytes or the new ones, which is
        // what the staged rename buys.
        let (_dir, root) = artifact_dir();
        let target = root.join("rune");
        std::fs::write(&target, b"v1").expect("seeded");

        for index in 0..5 {
            let payload = format!("v{}", index + 2).into_bytes();
            let artifact = Artifact::new(payload.clone());
            install(&target, &artifact, &artifact.digest).expect("installed");
            assert_eq!(std::fs::read(&target).expect("read"), payload);
        }
    }

    #[test]
    fn installing_twice_over_the_same_target_succeeds() {
        let (_dir, root) = artifact_dir();
        let target = root.join("rune");
        for payload in [b"one".to_vec(), b"two".to_vec()] {
            let artifact = Artifact::new(payload.clone());
            install(&target, &artifact, &artifact.digest).expect("installed");
            assert_eq!(std::fs::read(&target).expect("read"), payload);
        }
    }

    #[test]
    fn reading_an_artifact_from_a_file_matches_its_bytes() {
        let (_dir, root) = artifact_dir();
        let path = root.join("artifact.bin");
        std::fs::write(&path, b"contents").expect("write");

        let artifact = Artifact::from_file(&path).expect("read");
        assert_eq!(artifact.bytes, b"contents");
        assert_eq!(artifact.digest, digest_of(b"contents"));
    }

    #[test]
    fn reading_a_missing_artifact_names_the_path() {
        let (_dir, root) = artifact_dir();
        let err = Artifact::from_file(&root.join("absent")).expect_err("refused");
        assert_eq!(err.code(), ErrorCode::NotFound);
        assert!(err.message().contains("absent"), "{}", err.message());
    }

    #[test]
    fn removing_a_binary_reports_whether_one_was_there() {
        let (_dir, root) = artifact_dir();
        let target = root.join("rune");
        assert_eq!(remove_binary(&target).expect("checked"), Removal::Absent);
        std::fs::write(&target, b"binary").expect("write");
        assert_eq!(remove_binary(&target).expect("removed"), Removal::Removed);
        assert!(!target.exists());
    }

    #[test]
    fn a_program_that_cannot_be_replaced_is_back_in_its_place() {
        let (_dir, root) = artifact_dir();
        let target = root.join("rune");
        std::fs::write(&target, b"old").expect("seeded");
        // Nothing was staged, so neither rename can work.
        assert!(put_in_place(&root.join("absent"), &target).is_err());
        assert_eq!(std::fs::read(&target).expect("read"), b"old");
        assert_eq!(std::fs::read_dir(&root).expect("entries").count(), 1);
    }

    #[test]
    fn removing_state_removes_what_is_there_and_reports_a_miss() {
        let (_dir, root) = artifact_dir();
        let state = root.join("state/sessions");
        std::fs::create_dir_all(&state).expect("mkdir");
        std::fs::write(state.join("a.log"), b"x").expect("write");

        assert!(remove_state(&root.join("state")).expect("removed"));
        assert!(!root.join("state").exists());
        assert!(!remove_state(&root.join("state")).expect("checked"));
    }

    #[test]
    fn a_local_source_needs_no_network() {
        // An air-gapped install is spelled by naming a file, so the path that
        // reads one must not consult a remote anything. The check is that the
        // local source carries no URL at all, which is what makes the install
        // possible with no route out.
        let local = Source::parse("/srv/artifacts/rune.tar.gz");
        assert!(!local.is_remote());
        assert_eq!(
            local_path(&local),
            "/srv/artifacts/rune.tar.gz",
            "a local source was resolved through something other than its path"
        );
    }

    #[test]
    fn a_remote_source_is_recognized_rather_than_treated_as_a_path() {
        // Reading a URL as a filename would produce a confusing not-found.
        let remote = Source::parse("https://example.test/rune");
        assert!(remote.is_remote());
    }

    #[test]
    fn the_digest_of_known_bytes_is_stable() {
        // A published checksum is only useful if the algorithm does not change.
        assert_eq!(
            digest_of(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
