//! Release upgrade regressions through the actual command-line dispatch path.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use flate2::{Compression, write::GzEncoder};
use sha2::{Digest, Sha256};
use std::io::Write as _;
use std::process::{Command, Output};

const MEMBER: &str = if cfg!(windows) { "rune.exe" } else { "rune" };

fn checksum(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn seal_header(header: &mut [u8]) {
    header[148..156].fill(b' ');
    let sum: u32 = header[..512].iter().map(|byte| u32::from(*byte)).sum();
    header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
}

// Mirrors the single-member USTAR format published by `cargo xtask release`.
fn tar(name: &str, payload: &[u8]) -> Vec<u8> {
    let mut header = [0_u8; 512];
    header[..name.len()].copy_from_slice(name.as_bytes());
    header[100..108].copy_from_slice(b"0000755\0");
    header[108..116].copy_from_slice(b"0000000\0");
    header[116..124].copy_from_slice(b"0000000\0");
    header[124..136].copy_from_slice(format!("{:011o}\0", payload.len()).as_bytes());
    header[136..148].copy_from_slice(b"00000000000\0");
    header[156] = b'0';
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    seal_header(&mut header);

    let mut bytes = header.to_vec();
    bytes.extend_from_slice(payload);
    let padding = 512_usize.saturating_sub(payload.len() % 512) % 512;
    bytes.resize(bytes.len().saturating_add(padding).saturating_add(1024), 0);
    bytes
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(bytes).expect("compress fixture");
    encoder.finish().expect("finish fixture")
}

fn upgrade(root: &std::path::Path, bytes: &[u8], expected: &str) -> Output {
    // No filename suffix is needed to recognize the archive format.
    let source = root.join("release.artifact");
    std::fs::write(&source, bytes).expect("write release");
    Command::new(env!("CARGO_BIN_EXE_rune"))
        .args(["upgrade", "--from"])
        .arg(source)
        .args(["--checksum", expected, "--target"])
        .arg(root.join(MEMBER))
        .arg("--json")
        .env("RUNE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .output()
        .expect("run upgrade")
}

fn staging_entries(root: &std::path::Path) -> Vec<std::ffi::OsString> {
    std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name.to_string_lossy().starts_with(".rune-install-staged"))
        .collect()
}

fn assert_refused(bytes: &[u8], expected: &str, code: &str) {
    let dir = tempfile::tempdir().expect("tempdir");
    let target = dir.path().join(MEMBER);
    std::fs::write(&target, b"original").expect("seed target");

    let output = upgrade(dir.path(), bytes, expected);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.starts_with(&format!("rune: {code}:")), "{error}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert_eq!(std::fs::read(target).expect("read target"), b"original");
    assert!(staging_entries(dir.path()).is_empty());
}

#[test]
fn a_verified_release_installs_the_executable_member() {
    for kind in [0, b'0'] {
        for size in [1, 511, 512, 513] {
            let dir = tempfile::tempdir().expect("tempdir");
            let payload = vec![b'x'; size];
            let mut archive = tar(MEMBER, &payload);
            archive[156] = kind;
            seal_header(&mut archive);
            let bytes = gzip(&archive);
            let digest = checksum(&bytes);
            std::fs::write(dir.path().join(MEMBER), b"original").expect("seed target");

            let output = upgrade(dir.path(), &bytes, &digest);
            assert!(output.status.success(), "{output:?}");
            assert!(output.stderr.is_empty(), "{output:?}");
            assert_eq!(std::fs::read(dir.path().join(MEMBER)).unwrap(), payload);
            let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(result["checksum"], digest);
            assert_eq!(result["bytes"], bytes.len());
            assert!(staging_entries(dir.path()).is_empty());
        }
    }
}

#[test]
#[cfg(unix)]
fn upgrading_from_a_release_archive_runs_its_version_command() {
    let dir = tempfile::tempdir().expect("tempdir");
    let payload = b"#!/bin/sh\n[ \"$1\" = version ] || exit 1\nprintf 'rune release-fixture\\n'\n";
    let archive = gzip(&tar(MEMBER, payload));
    std::fs::write(dir.path().join(MEMBER), b"original").expect("seed target");

    let output = upgrade(dir.path(), &archive, &checksum(&archive));
    assert!(output.status.success(), "{output:?}");
    let version = Command::new(dir.path().join(MEMBER))
        .arg("version")
        .output()
        .expect("execute installed member");
    assert!(version.status.success(), "{version:?}");
    assert_eq!(version.stdout, b"rune release-fixture\n");
    assert!(version.stderr.is_empty());
}

#[test]
#[cfg(unix)]
fn a_preexisting_staging_symlink_cannot_redirect_an_upgrade() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    let payload = b"#!/bin/sh\nprintf 'rune staging-fixture\\n'\n";
    for bytes in [payload.to_vec(), gzip(&tar(MEMBER, payload))] {
        let dir = tempfile::tempdir().expect("tempdir");
        let victim = dir.path().join("victim");
        std::fs::write(&victim, b"keep these bytes").expect("seed victim");
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o640))
            .expect("set victim permissions");
        let staged = dir.path().join(".rune-install-staged");
        symlink(&victim, &staged).expect("seed staging symlink");
        let target = dir.path().join(MEMBER);
        std::fs::write(&target, b"original").expect("seed target");

        let output = upgrade(dir.path(), &bytes, &checksum(&bytes));
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep these bytes");
        assert_eq!(
            std::fs::metadata(&victim).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(std::fs::read_link(&staged).unwrap(), victim);
        assert!(std::fs::symlink_metadata(&target).unwrap().is_file());
        assert_eq!(std::fs::read(&target).unwrap(), payload);
        assert_eq!(staging_entries(dir.path()), [".rune-install-staged"]);
    }
}

#[test]
fn a_preexisting_staging_file_is_preserved() {
    let dir = tempfile::tempdir().expect("tempdir");
    let staged = dir.path().join(".rune-install-staged");
    std::fs::write(&staged, b"another install owns this file").expect("seed staging file");
    let bytes = b"new binary";

    let output = upgrade(dir.path(), bytes, &checksum(bytes));
    assert!(output.status.success(), "{output:?}");
    assert_eq!(std::fs::read(dir.path().join(MEMBER)).unwrap(), bytes);
    assert_eq!(
        std::fs::read(&staged).unwrap(),
        b"another install owns this file"
    );
    assert_eq!(staging_entries(dir.path()), [".rune-install-staged"]);
}

#[test]
fn a_failed_replacement_cleans_up_only_its_own_staging_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Renaming a regular staging file over a nonempty directory must fail.
    let target = dir.path().join(MEMBER);
    std::fs::create_dir(&target).expect("seed target directory");
    let original = target.join("original");
    std::fs::write(&original, b"keep these bytes").expect("seed original");
    let staged = dir.path().join(".rune-install-staged");
    std::fs::write(&staged, b"another install owns this file").expect("seed staging file");
    let bytes = b"new binary";

    let output = upgrade(dir.path(), bytes, &checksum(bytes));
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.starts_with("rune: permission_denied:"), "{error}");
    assert_eq!(std::fs::read(&original).unwrap(), b"keep these bytes");
    assert_eq!(
        std::fs::read(&staged).unwrap(),
        b"another install owns this file"
    );
    assert_eq!(staging_entries(dir.path()), [".rune-install-staged"]);
}

#[test]
fn an_archive_requires_the_archive_checksum_before_extraction() {
    let archive = gzip(&tar(MEMBER, b"new binary"));
    assert_refused(&archive, &checksum(b"new binary"), "invalid_state");
    // Verification also precedes decoding a corrupt archive.
    assert_refused(&[0x1f, 0x8b, 0], &checksum(&archive), "invalid_state");
}

#[test]
fn archive_members_cannot_name_other_files_or_links() {
    for name in ["../rune", "/rune", "bin/rune", "other", "./rune"] {
        let bytes = gzip(&tar(name, b"new"));
        assert_refused(&bytes, &checksum(&bytes), "invalid_field");
    }
    for kind in *b"125xL" {
        let mut archive = tar(MEMBER, b"new");
        archive[156] = kind;
        seal_header(&mut archive);
        let bytes = gzip(&archive);
        assert_refused(&bytes, &checksum(&bytes), "invalid_field");
    }
    for offset in [157, 345] {
        let mut archive = tar(MEMBER, b"new");
        archive[offset] = b'x';
        seal_header(&mut archive);
        let bytes = gzip(&archive);
        assert_refused(&bytes, &checksum(&bytes), "invalid_field");
    }
}

#[test]
fn an_archive_must_hold_exactly_one_executable() {
    let mut duplicate = tar(MEMBER, b"new");
    duplicate.truncate(1024);
    duplicate.extend_from_slice(&tar(MEMBER, b"duplicate"));
    for archive in [vec![0; 1024], tar(MEMBER, b""), duplicate] {
        let bytes = gzip(&archive);
        assert_refused(&bytes, &checksum(&bytes), "invalid_field");
    }
}

#[test]
fn corrupt_or_truncated_archives_leave_the_target_untouched() {
    let valid = tar(MEMBER, b"new");
    let mut bad_checksum = valid.clone();
    bad_checksum[100] = b'1';
    let mut bad_size = valid.clone();
    bad_size[124] = b'9';
    seal_header(&mut bad_size);
    let mut bad_padding = valid.clone();
    bad_padding[515] = b'x';
    let mut bad_end = valid.clone();
    bad_end[1536] = b'x';
    let mut excessive_padding = valid.clone();
    excessive_padding.resize(20 * 512 + 1024 + 512, 0);
    for archive in [
        bad_checksum,
        bad_size,
        bad_padding,
        bad_end,
        excessive_padding,
        valid[..511].to_vec(),
        valid[..514].to_vec(),
        valid[..515].to_vec(),
        valid[..1024].to_vec(),
        valid[..1536].to_vec(),
        valid[..2047].to_vec(),
    ] {
        let bytes = gzip(&archive);
        assert_refused(&bytes, &checksum(&bytes), "invalid_field");
    }
    let bytes = gzip(&valid);
    let mut bad_crc = bytes.clone();
    let crc_offset = bad_crc.len().saturating_sub(8);
    bad_crc[crc_offset] ^= 1;
    let mut concatenated = bytes.clone();
    concatenated.extend_from_slice(&bytes);
    let mut trailing_bytes = bytes.clone();
    trailing_bytes.push(0);
    for archive in [
        bad_crc,
        concatenated,
        trailing_bytes,
        bytes[..bytes.len().saturating_sub(1)].to_vec(),
    ] {
        assert_refused(&archive, &checksum(&archive), "invalid_field");
    }
}

#[test]
fn an_oversized_member_is_refused_before_reading_its_payload() {
    let mut archive = tar(MEMBER, b"new");
    let size = (512_u64 * 1024 * 1024).saturating_add(1);
    archive[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
    seal_header(&mut archive);
    let bytes = gzip(&archive);
    assert_refused(&bytes, &checksum(&bytes), "too_large");
}

#[test]
fn conventional_tar_record_padding_is_accepted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut archive = tar(MEMBER, b"new");
    archive.resize(20 * 512, 0);
    let bytes = gzip(&archive);
    let output = upgrade(dir.path(), &bytes, &checksum(&bytes));
    assert!(output.status.success(), "{output:?}");
    assert_eq!(std::fs::read(dir.path().join(MEMBER)).unwrap(), b"new");
}

/// Every published target, so the release served below fits whatever host
/// runs the test.
const TARGETS: [&str; 5] = [
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
    "x86_64-pc-windows-msvc",
];

/// A release server: `/release.json`, the archive and `SHA256SUMS`, which lists
/// `listed` as the archive's digest. Returns its base address.
fn release_server(version: &str, archive: Vec<u8>, listed: &str) -> String {
    use std::io::{BufRead as _, BufReader};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!(
        "http://127.0.0.1:{}",
        listener.local_addr().expect("address").port()
    );
    let names: Vec<String> = TARGETS
        .iter()
        .map(|target| {
            let extension = if target.contains("windows") {
                "zip"
            } else {
                "tar.gz"
            };
            format!("rune-{version}-{target}.{extension}")
        })
        .collect();
    let assets: Vec<serde_json::Value> = names
        .iter()
        .map(|name| serde_json::json!({"name": name, "browser_download_url": format!("{base}/archive")}))
        .chain(std::iter::once(
            serde_json::json!({"name": "SHA256SUMS", "browser_download_url": format!("{base}/SHA256SUMS")}),
        ))
        .collect();
    let document =
        serde_json::json!({"tag_name": format!("v{version}"), "assets": assets}).to_string();
    let mut sums = String::new();
    for name in &names {
        sums.push_str(listed);
        sums.push_str("  ");
        sums.push_str(name);
        sums.push('\n');
    }
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut line = String::new();
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            if reader.read_line(&mut line).is_err() {
                continue;
            }
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
                    break;
                }
            }
            let path = line.split_whitespace().nth(1).unwrap_or_default();
            let body: &[u8] = match path {
                "/release.json" => document.as_bytes(),
                "/archive" => &archive,
                "/SHA256SUMS" => sums.as_bytes(),
                _ => b"",
            };
            let status = if body.is_empty() {
                "404 Not Found"
            } else {
                "200 OK"
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(body);
        }
    });
    base
}

fn upgrade_latest(root: &std::path::Path, base: &str, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rune"))
        .arg("upgrade")
        .args(extra)
        .arg("--target")
        .arg(root.join(MEMBER))
        .env("RUNE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("RUNE_RELEASES_API", format!("{base}/release.json"))
        .output()
        .expect("run upgrade")
}

/// The payload the served release installs.
const RELEASED: &[u8] = b"#!/bin/sh\necho rune 9.9.9\n";

fn release_archive() -> Vec<u8> {
    if cfg!(windows) {
        zip(MEMBER, RELEASED)
    } else {
        gzip(&tar(MEMBER, RELEASED))
    }
}

/// A single-member Deflate ZIP laid out as the Windows release is: one local
/// header, the stream, one central record and the end record, with no extra
/// fields, comment or data descriptor.
fn zip(name: &str, payload: &[u8]) -> Vec<u8> {
    use flate2::write::DeflateEncoder;

    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(payload).expect("deflate fixture");
    let packed = encoder.finish().expect("finish fixture");
    let mut crc = flate2::Crc::new();
    crc.update(payload);
    let u16le = |value: usize| u16::try_from(value).expect("fits").to_le_bytes();
    let u32le = |value: usize| u32::try_from(value).expect("fits").to_le_bytes();
    // Version needed, flags, method, time, date, CRC, sizes, name and extra lengths.
    let mut common = Vec::new();
    common.extend_from_slice(&20_u16.to_le_bytes());
    common.extend_from_slice(&0_u16.to_le_bytes());
    common.extend_from_slice(&8_u16.to_le_bytes());
    common.extend_from_slice(&[0; 4]);
    common.extend_from_slice(&crc.sum().to_le_bytes());
    common.extend_from_slice(&u32le(packed.len()));
    common.extend_from_slice(&u32le(payload.len()));
    common.extend_from_slice(&u16le(name.len()));
    common.extend_from_slice(&0_u16.to_le_bytes());

    let mut bytes = b"PK\x03\x04".to_vec();
    bytes.extend_from_slice(&common);
    bytes.extend_from_slice(name.as_bytes());
    bytes.extend_from_slice(&packed);
    let central_offset = bytes.len();
    bytes.extend_from_slice(b"PK\x01\x02");
    bytes.extend_from_slice(&20_u16.to_le_bytes());
    bytes.extend_from_slice(&common);
    // Comment length, disk, internal and external attributes, local offset.
    bytes.extend_from_slice(&[0; 6]);
    bytes.extend_from_slice(&[0; 4]);
    bytes.extend_from_slice(&[0; 4]);
    bytes.extend_from_slice(name.as_bytes());
    let central_size = bytes.len().saturating_sub(central_offset);
    bytes.extend_from_slice(b"PK\x05\x06");
    bytes.extend_from_slice(&[0; 4]);
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&u32le(central_size));
    bytes.extend_from_slice(&u32le(central_offset));
    bytes.extend_from_slice(&0_u16.to_le_bytes());
    bytes
}

#[test]
fn upgrade_installs_a_verified_release() {
    let dir = tempfile::tempdir().expect("tempdir");
    let target = dir.path().join(MEMBER);
    std::fs::write(&target, b"original").expect("seed target");
    let archive = release_archive();
    let base = release_server("9.9.9", archive.clone(), &checksum(&archive));
    let output = upgrade_latest(dir.path(), &base, &[]);
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.starts_with("upgraded rune 0."), "{stdout}");
    assert!(stdout.contains(" to 9.9.9 ("), "{stdout}");
    assert_eq!(
        std::fs::read(&target).expect("installed"),
        b"#!/bin/sh\necho rune 9.9.9\n"
    );
}

#[test]
fn upgrade_refuses_a_bad_digest() {
    let dir = tempfile::tempdir().expect("tempdir");
    let target = dir.path().join(MEMBER);
    std::fs::write(&target, b"original").expect("seed target");
    let archive = release_archive();
    let base = release_server("9.9.9", archive, &"0".repeat(64));
    let output = upgrade_latest(dir.path(), &base, &[]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("does not match SHA256SUMS; nothing was installed"),
        "{stderr}"
    );
    assert_eq!(std::fs::read(&target).expect("kept"), b"original");
    assert!(staging_entries(dir.path()).is_empty());
}

#[test]
fn upgrade_check_reports_without_writing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let target = dir.path().join(MEMBER);
    std::fs::write(&target, b"original").expect("seed target");
    let archive = release_archive();
    let base = release_server("9.9.9", archive.clone(), &checksum(&archive));
    let output = upgrade_latest(dir.path(), &base, &["--check"]);
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.starts_with("rune 9.9.9 is available (this is 0."),
        "{stdout}"
    );
    let json = upgrade_latest(dir.path(), &base, &["--check", "--json"]);
    let value: serde_json::Value = serde_json::from_slice(&json.stdout).expect("json");
    assert_eq!(value["latest"], "9.9.9");
    assert_eq!(value["newer"], true);
    assert_eq!(std::fs::read(&target).expect("kept"), b"original");
    let older = release_server("0.0.1", archive.clone(), &checksum(&archive));
    let latest = upgrade_latest(dir.path(), &older, &[]);
    assert!(latest.status.success(), "{latest:?}");
    assert!(
        String::from_utf8_lossy(&latest.stdout).ends_with(" is the latest release\n"),
        "{latest:?}"
    );
    assert_eq!(std::fs::read(&target).expect("kept"), b"original");
}

/// A copy of the program in a folder of its own, with the state it uses.
#[cfg(windows)]
struct Installed(tempfile::TempDir);

#[cfg(windows)]
impl Installed {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("bin")).expect("folder");
        let installed = Self(dir);
        std::fs::copy(env!("CARGO_BIN_EXE_rune"), installed.program()).expect("a copy");
        installed
    }

    fn program(&self) -> std::path::PathBuf {
        self.0.path().join("bin").join(MEMBER)
    }

    /// The names in the program's folder.
    fn files(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.0.path().join("bin"))
            .expect("folder")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    fn command(&self, args: &[&str]) -> Command {
        let root = self.0.path();
        let mut command = Command::new(self.program());
        command
            .args(args)
            .env("HOME", root)
            .env("RUNE_HOME", root.join("state"))
            .env("RUNE_CONFIG", root.join("config.toml"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"));
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("run the copy")
    }

    /// Upgrades the program from itself, without naming a target.
    fn upgrade_to(&self, bytes: &[u8]) -> Output {
        let source = self.0.path().join("release.artifact");
        std::fs::write(&source, bytes).expect("write release");
        self.run(&[
            "upgrade",
            "--from",
            source.to_str().expect("UTF-8"),
            "--checksum",
            &checksum(bytes),
        ])
    }
}

/// The program with something after its end, which Windows does not read.
#[cfg(windows)]
fn next_version() -> Vec<u8> {
    let mut bytes = std::fs::read(env!("CARGO_BIN_EXE_rune")).expect("program");
    bytes.extend_from_slice(b"the next version");
    bytes
}

#[test]
#[cfg(windows)]
fn a_running_program_upgrades_itself_and_a_later_start_deletes_the_old_one() {
    let installed = Installed::new();
    let next = next_version();
    let output = installed.upgrade_to(&next);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(std::fs::read(installed.program()).expect("program"), next);
    assert_eq!(installed.files(), ["rune.exe", "rune.exe.replaced-1"]);

    let started = installed.run(&["limits"]);
    assert!(started.status.success(), "{started:?}");
    assert_eq!(installed.files(), ["rune.exe"]);
}

#[test]
#[cfg(windows)]
fn an_old_program_that_still_runs_is_kept_until_it_has_ended() {
    let installed = Installed::new();
    // An editor's server, which runs until its input ends.
    let mut running = installed
        .command(&["acp"])
        .env("RUNE_PROVIDER", "chat_completions")
        .env("RUNE_BASE_URL", "http://127.0.0.1:1/v1")
        .env("RUNE_MODEL", "m")
        .env("RUNE_API_KEY_ENV", "FIXTURE_KEY")
        .env("FIXTURE_KEY", "k")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("a session");
    for _ in 0..2 {
        let output = installed.upgrade_to(&next_version());
        assert!(output.status.success(), "{output:?}");
    }
    assert!(running.try_wait().expect("state").is_none(), "it ended");
    let started = installed.run(&["limits"]);
    assert!(started.status.success(), "{started:?}");
    assert_eq!(installed.files(), ["rune.exe", "rune.exe.replaced-1"]);

    drop(running.stdin.take());
    running.wait().expect("ended");
    installed.run(&["limits"]);
    assert_eq!(installed.files(), ["rune.exe"]);
}

#[test]
#[cfg(windows)]
fn uninstall_takes_the_running_program_from_its_place_and_says_what_is_left() {
    let installed = Installed::new();
    let program = installed.program();
    let output = installed.run(&["uninstall", "--target", program.to_str().expect("UTF-8")]);
    assert!(output.status.success(), "{output:?}");
    assert!(!program.exists());
    assert_eq!(installed.files(), ["rune.exe.replaced-1"]);
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(said.contains("rune.exe.replaced-1"), "{said}");
    assert!(said.contains("delete that file"), "{said}");
}
