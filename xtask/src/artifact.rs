//! The executable people download: built in one way, held to one size, and
//! named with one number everywhere.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{
    cargo_home, cargo_with_env, executable_name, target_directory, targets, workspace_root,
};

/// The targets a release publishes. Only these are held to the size ceiling: a
/// build nobody downloads says nothing about the one people do.
const PUBLISHED: [&str; 5] = [
    LINUX,
    "aarch64-unknown-linux-musl",
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "x86_64-pc-windows-msvc",
];

/// The build whose size the site and the reference state.
pub const LINUX: &str = "x86_64-unknown-linux-musl";

/// The size and date they state, as `--record` last wrote them: bytes, then the
/// day of the commit that was measured.
const RECORD: &str = include_str!("published_size.txt");

/// Where that record lives, from the workspace root.
const RECORD_PATH: &str = "xtask/src/published_size.txt";

/// Largest difference between the stated size and the published one, in bytes.
const STATED_SIZE_TOLERANCE: u64 = 50 * 1024;

/// What the linker is told for a target.
///
/// A static Linux binary carries two tables nobody needs at their full size. The
/// addresses to adjust when it is loaded take 24 bytes each, or a little over
/// one bit in the packed form, which musl reads. The unwinding tables, a
/// megabyte of them, are read by nothing: see `no_unwind_tables.ld`.
///
/// The linker is the one that comes with the compiler. It keeps one copy of
/// functions with the same code, as the linker on Windows does, and its version
/// is pinned with the compiler's.
fn link_arguments(target: &str) -> Result<Vec<String>, String> {
    if !target.ends_with("-linux-musl") {
        return Ok(Vec::new());
    }
    let script = workspace_root()?.join("xtask/src/no_unwind_tables.ld");
    Ok(vec![
        "-Clink-arg=-fuse-ld=lld".to_owned(),
        format!("-Clink-arg=-B{}", compiler_linker()?.to_string_lossy()),
        "-Clink-arg=-Wl,--icf=all,-z,pack-relative-relocs".to_owned(),
        format!(
            "-Clink-arg=-Wl,--no-eh-frame-hdr,-T,{}",
            script.to_string_lossy()
        ),
    ])
}

/// The folder in which the compiler keeps its linker, under the name by which a C
/// compiler looks for one.
fn compiler_linker() -> Result<PathBuf, String> {
    let sysroot = crate::rustc_stdout(&["--print", "sysroot"])
        .ok_or("could not ask rustc for the folder it is in")?;
    let folder = Path::new(sysroot.trim_end())
        .join("lib/rustlib")
        .join(env!("TARGET"))
        .join("bin/gcc-ld");
    if folder.is_dir() {
        Ok(folder)
    } else {
        Err(format!("rustc has no linker in {}", folder.display()))
    }
}

/// Leaves the folder dependencies are unpacked in out of the binary, which names
/// a source file for every place that could panic. Nobody else has that folder,
/// and its name stands there some 300 times.
fn path_arguments(cargo_home: Option<&Path>) -> Vec<String> {
    let sources = cargo_home.map(|home| home.join("registry").join("src"));
    let registries = sources.and_then(|sources| std::fs::read_dir(sources).ok());
    let mut arguments: Vec<String> = registries
        .into_iter()
        .flatten()
        .flatten()
        .map(|registry| format!("--remap-path-prefix={}=", registry.path().display()))
        .collect();
    arguments.sort();
    arguments
}

/// Whether the output goes under the target's name. A host build's does not,
/// unless its link arguments have to be kept from the build scripts.
fn under_target_name(target: &str) -> bool {
    target != env!("TARGET") || target.ends_with("-linux-musl")
}

/// Builds the executable for a target exactly as a release does and returns it.
pub fn build(target: &str, channel: &str) -> Result<PathBuf, String> {
    let mut args = vec!["build", "--release", "--locked", "-p", "rune"];
    if under_target_name(target) {
        args.extend(["--target", target]);
    }
    let mut arguments = path_arguments(cargo_home().as_deref());
    arguments.extend(link_arguments(target)?);
    // A JSON list of strings is also a TOML one.
    let config = format!("target.{target}.rustflags={}", serde_json::json!(arguments));
    if !arguments.is_empty() {
        args.extend(["--config", config.as_str()]);
    }
    cargo_with_env(&args, &[("RUNE_CHANNEL", channel)])?;
    let mut path = target_directory();
    if under_target_name(target) {
        path.push(target);
    }
    Ok(path.join("release").join(executable_name(target)))
}

/// Fails when a published executable is over the ceiling.
pub fn check_size(target: &str, bytes: u64) -> Result<(), String> {
    println!("binary size  {bytes} bytes ({} MiB, {target})", mib(bytes));
    if !PUBLISHED.contains(&target) {
        println!(
            "  not a published build, so its size is not checked; cargo xtask budget {LINUX} checks that one"
        );
        return Ok(());
    }
    if bytes > targets::MAX_BINARY_BYTES {
        return Err(format!(
            "binary exceeds the {} byte ceiling by {}",
            targets::MAX_BINARY_BYTES,
            bytes.saturating_sub(targets::MAX_BINARY_BYTES)
        ));
    }
    Ok(())
}

/// Fails when the site would state another size than the one being released.
pub fn check_stated_size(target: &str, bytes: u64) -> Result<(), String> {
    let (stated, _) = record()?;
    if target == LINUX && stated.abs_diff(bytes) > STATED_SIZE_TOLERANCE {
        return Err(format!(
            "the site states {} MiB and this build is {} MiB; run `cargo xtask budget {LINUX} --record` and commit it",
            mib(stated),
            mib(bytes)
        ));
    }
    Ok(())
}

/// Returns the stated size in bytes and the day it was measured.
fn record() -> Result<(u64, &'static str), String> {
    let (bytes, day) = RECORD
        .trim()
        .split_once(' ')
        .ok_or_else(|| format!("{RECORD_PATH} is not a size and a day"))?;
    let bytes = bytes
        .parse()
        .map_err(|err| format!("{RECORD_PATH} does not start with a size: {err}"))?;
    Ok((bytes, day))
}

/// Returns the size the site states, in MiB.
pub fn stated_mib() -> String {
    record().map_or_else(|_| "unknown".to_owned(), |(bytes, _)| mib(bytes))
}

/// Writes a measured size into every place that states it.
pub fn write_stated_size(root: &Path, target: &str, bytes: u64) -> Result<(), String> {
    if target != LINUX {
        return Err(format!(
            "only the size of {LINUX} is stated, not {target}'s"
        ));
    }
    let day = Command::new("git")
        .args(["log", "-1", "--format=%cd", "--date=format:%d %B %Y"])
        .current_dir(root)
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|day| day.trim().trim_start_matches('0').to_owned())
        .filter(|day| !day.is_empty())
        .ok_or("git did not name the day of the commit")?;
    let share = bytes as f64 * 100.0 / targets::MAX_BINARY_BYTES as f64;
    let shown = mib(bytes);
    let size = "<dt>Binary, static Linux</dt><dd><span class=\"value\">";
    edit(root, "site/index.html", |page| {
        let page = replace_between(page, size, "<small>", &shown)?;
        let meter =
            format!("{size}{shown}<small>MiB</small></span><div class=\"meter\"><i style=\"--v:");
        let page = replace_between(&page, &meter, "%", &format!("{share:.1}"))?;
        replace_between(&page, "The size is from the build of ", ".", &day)
    })?;
    edit(root, "REFERENCE.md", |text| {
        replace_between(text, "stripped, measured ", " MiB", &shown)
    })?;
    edit(root, RECORD_PATH, |_| Ok(format!("{bytes} {day}\n")))
}

/// Rewrites one file of the workspace.
fn edit(
    root: &Path,
    path: &str,
    change: impl Fn(&str) -> Result<String, String>,
) -> Result<(), String> {
    let file = root.join(path);
    let text =
        std::fs::read_to_string(&file).map_err(|err| format!("could not read {path}: {err}"))?;
    let changed = change(&text).map_err(|err| format!("{path}: {err}"))?;
    std::fs::write(&file, changed).map_err(|err| format!("could not write {path}: {err}"))
}

/// Replaces what stands between two pieces of text, the first time both occur.
fn replace_between(text: &str, before: &str, after: &str, new: &str) -> Result<String, String> {
    let missing = || format!("no text between `{before}` and `{after}`");
    let start = text
        .find(before)
        .map(|at| at.saturating_add(before.len()))
        .ok_or_else(missing)?;
    let (head, rest) = text.split_at(start);
    let end = rest.find(after).ok_or_else(missing)?;
    Ok(format!("{head}{new}{}", rest.split_at(end).1))
}

/// Bytes in MiB with two decimals.
fn mib(bytes: u64) -> String {
    format!("{:.2}", bytes as f64 / (1024.0 * 1024.0))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;

    #[test]
    fn only_a_published_build_is_held_to_the_ceiling() {
        let over = targets::MAX_BINARY_BYTES + 1;
        for target in PUBLISHED {
            assert!(check_size(target, targets::MAX_BINARY_BYTES).is_ok());
            let err = check_size(target, over).expect_err("over the ceiling");
            assert!(err.ends_with("ceiling by 1"), "{err}");
        }
        assert!(check_size("x86_64-unknown-linux-gnu", over).is_ok());
    }

    #[test]
    fn a_release_whose_size_is_not_the_stated_one_is_stopped() {
        let (stated, _) = record().expect("record");
        assert!(check_stated_size(LINUX, stated + STATED_SIZE_TOLERANCE).is_ok());
        assert!(check_stated_size(LINUX, stated + STATED_SIZE_TOLERANCE + 1).is_err());
        // Smaller is as untrue as larger.
        assert!(check_stated_size(LINUX, stated - STATED_SIZE_TOLERANCE - 1).is_err());
        assert!(check_stated_size("aarch64-apple-darwin", 1).is_ok());
    }

    #[test]
    fn the_static_builds_alone_get_link_arguments() {
        for target in PUBLISHED {
            let arguments = link_arguments(target).expect("arguments");
            assert_eq!(arguments.is_empty(), !target.ends_with("musl"), "{target}");
        }
    }

    #[test]
    fn the_folder_of_the_dependencies_is_left_out() {
        let home = tempfile::tempdir().expect("tempdir");
        assert!(path_arguments(Some(home.path())).is_empty());
        let registry = home.path().join("registry/src/index-1");
        std::fs::create_dir_all(&registry).expect("directory");
        let arguments = path_arguments(Some(home.path()));
        assert_eq!(arguments.len(), 1, "{arguments:?}");
        let folder = arguments[0]
            .strip_prefix("--remap-path-prefix=")
            .and_then(|mapped| mapped.strip_suffix('='))
            .expect("mapped to nothing");
        assert_eq!(Path::new(folder), registry);
        assert!(path_arguments(None).is_empty());
    }

    #[test]
    fn a_measured_size_reaches_every_place_that_states_one() {
        let root = workspace_root().expect("root");
        let dir = tempfile::tempdir().expect("tempdir");
        for path in ["site/index.html", "REFERENCE.md", RECORD_PATH] {
            let copy = dir.path().join(path);
            std::fs::create_dir_all(copy.parent().expect("parent")).expect("directory");
            std::fs::copy(root.join(path), copy).expect("copied");
        }
        // The day comes from git, which reads the repository named here.
        let git = |args: &[&str]| {
            let done = Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .env("GIT_COMMITTER_DATE", "2027-02-03T04:05:06Z")
                .output()
                .expect("git");
            assert!(done.status.success(), "{done:?}");
        };
        git(&["init", "-q"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "measured",
        ]);
        write_stated_size(dir.path(), LINUX, 4 * 1024 * 1024).expect("written");
        let read = |path: &str| std::fs::read_to_string(dir.path().join(path)).expect("read");
        let page = read("site/index.html");
        assert!(page.contains(
            ">4.00<small>MiB</small></span><div class=\"meter\"><i style=\"--v:50.0%\">"
        ));
        assert!(page.contains("The size is from the build of 3 February 2027."));
        assert!(read("REFERENCE.md").contains("stripped, measured 4.00 MiB"));
        assert_eq!(read(RECORD_PATH), "4194304 3 February 2027\n");
        assert!(write_stated_size(dir.path(), "x86_64-pc-windows-msvc", 1).is_err());
    }
}
