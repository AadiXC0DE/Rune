//! What an output teaches stays with secrets: ordinary text that names a `.env`
//! file keeps every line. In a process of its own, because what is learned is
//! known to the whole process.

#![allow(clippy::expect_used)]

use std::fmt::Write as _;

use camino::Utf8PathBuf;
use rune_core::secrets::{self, MARK};

/// Masks a text as a tool's output is, and returns how many marks that added.
fn added(text: &str) -> usize {
    if secrets::names_env_file(text) {
        secrets::learn_shown(text);
    }
    let there = text.matches(MARK).count();
    let masked = secrets::mask(text);
    masked.matches(MARK).count().saturating_sub(there)
}

#[test]
fn reading_this_repository_or_a_build_teaches_nothing_false() {
    let mut folders = vec![Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")];
    let (mut files, mut named, mut marked) = (0_usize, 0_usize, Vec::new());
    while let Some(folder) = folders.pop() {
        for entry in folder.read_dir_utf8().expect("folder").flatten() {
            let path = entry.path().to_owned();
            if path.is_dir() {
                if !matches!(
                    entry.file_name(),
                    "target" | "node_modules" | ".git" | "docs"
                ) {
                    folders.push(path);
                }
            } else if path.file_name() != Some("learned_secrets.rs")
                && let Ok(text) = std::fs::read_to_string(&path)
            {
                files = files.saturating_add(1);
                named = named.saturating_add(usize::from(secrets::names_env_file(&text)));
                let count = added(&text);
                if count > 0 {
                    marked.push((path, count));
                }
            }
        }
    }
    println!("{files} files, {named} name a .env file, marked: {marked:?}");
    assert!(files > 200 && named > 5, "{files} files, {named}");
    let total: usize = marked.iter().map(|(_, count)| count).sum();
    assert!(total <= 5, "{total} in {marked:?}");

    let mut build = String::from(
        "docker compose --env-file api/.env up --build\n\
         CARGO_MANIFEST_KEY_ORDER=stable\nKEYBOARD=us-intl-layout-2\n\
         API_KEY=$API_KEY_FROM_VAULT\nTOKEN_URL=https://auth.internal/token2\n\
         SECRET_KEY=get_random_secret_key(50)\nACCESS_TOKEN=os.environ[\"ACCESS_TOKEN\"]\n\
         const token = process.env.SESSION_TOKEN_V2\nlet api_key=settings.api_key_value_2\n\
         PASSWORD=\nCI=true\n",
    );
    for number in 0..400 {
        let _ = writeln!(
            build,
            "   Compiling key-package-{number} v0.{number}.1 (key={number}, tokens={number}000)\n\
             [{number}/400] cc -DMAX_TOKENS=4096 -DPASSWORD_MAX_LEN=128 -o obj/token_{number}.o\n\
             ::set-output name=cache-key::Linux-build-{number}a9f3c1"
        );
    }
    assert_eq!(added(&build), 0, "{}", secrets::mask(&build));
}

#[test]
fn a_value_is_learned_from_every_form_its_line_is_shown_in() {
    let forms = [
        "FORM_SECRET={}",
        "export FORM_SECRET='{}'",
        "     3\tFORM_SECRET=\"{}\"",
        "+FORM_SECRET={}",
        "api/.env:12:FORM_SECRET={}",
        "      - FORM_SECRET={} # for the tests",
    ];
    for (index, form) in forms.iter().enumerate() {
        let secret = format!("q7Rz{index}mWv{index}Kd9Tb{index}Xs4");
        let shown = format!("$ cat .env\n{}\nPORT=3000\n", form.replace("{}", &secret));
        assert_eq!(added(&shown), 1, "{shown}");
        assert!(!secrets::mask(&shown).contains(&secret), "{shown}");
    }
    for (text, names) in [
        ("cat .env", true),
        ("diff --git a/x/.env b/x/.env", true),
        ("grep KEY api/.env.*", true),
        ("cat .env.example", false),
        ("process.env.PORT and import.meta.env.MODE", false),
        ("Command::new(\"x\").env(\"HOME\", root)", false),
    ] {
        assert_eq!(secrets::names_env_file(text), names, "{text}");
    }
}
