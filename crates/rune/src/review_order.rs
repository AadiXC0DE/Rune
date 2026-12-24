//! The order in which changed files are worth reading: what runs or decides
//! something by itself first, what a program wrote last.

use rune_agent::verify::is_test_path;

/// Where a changed file comes in a review, and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rank {
    /// Scripts, builds and what tools read without being told to.
    Tools,
    /// What else gets installed.
    Dependencies,
    /// Stored data and what other programs rely on.
    Shape,
    /// Fewer tests than before, or more that are skipped.
    TestsLost,
    /// Everything not named here.
    Code,
    Tests,
    Text,
    /// Written by a program: read what made it instead.
    Generated,
}

impl Rank {
    /// The words beside a file's name, empty for ordinary code.
    pub const fn why(self) -> &'static str {
        match self {
            Self::Tools => "runs or sets up tools",
            Self::Dependencies => "dependencies",
            Self::Shape => "data or interface",
            Self::TestsLost => "removes or skips tests",
            Self::Code => "",
            Self::Tests => "tests",
            Self::Text => "text",
            Self::Generated => "generated",
        }
    }
}

/// Ranks a file by its path, with `/` between the parts, and by what it held
/// and holds. Text that cannot be read is absent, as is a file that is not there.
pub fn rank(path: &str, old: Option<&str>, new: Option<&str>) -> Rank {
    let mut folders: Vec<&str> = path.split('/').collect();
    let name = folders.pop().unwrap_or_default().to_lowercase();
    let ends = |endings: &[&str]| endings.iter().any(|ending| name.ends_with(ending));
    let starts = |beginnings: &[&str]| beginnings.iter().any(|start| name.starts_with(start));
    let inside = |names: &[&str]| folders.iter().any(|folder| names.contains(folder));

    if ends(&[
        ".lock",
        "-lock.json",
        "-lock.yaml",
        "go.sum",
        "npm-shrinkwrap.json",
        ".snap",
        ".min.js",
        ".min.css",
        ".map",
        ".pb.go",
        "_pb2.py",
        ".g.dart",
    ]) || inside(&["node_modules", "dist", "__snapshots__"])
        || name.contains(".generated.")
        || new.or(old).is_some_and(says_generated)
    {
        return Rank::Generated;
    }
    let prose = ends(&[".md", ".mdx", ".txt", ".rst", ".adoc"]);
    // An agent follows these like a program.
    let orders = ["agents.md", "claude.md", "gemini.md", "skill.md"].contains(&name.as_str());
    let dotted = folders.iter().any(|folder| folder.starts_with('.')) || name.starts_with('.');
    if orders
        || (dotted && !prose)
        || starts(&[
            "makefile",
            "gnumakefile",
            "dockerfile",
            "docker-compose",
            "compose.y",
            "jenkinsfile",
            "justfile",
            "taskfile",
            "rakefile",
            "procfile",
            "cmakelists",
        ])
        || ["build.rs", "setup.py", "conftest.py"].contains(&name.as_str())
        || ends(&[".sh", ".bash", ".ps1", ".bat", ".cmd", ".tf"])
        || name.contains(".config.")
        || new.is_some_and(|text| text.starts_with("#!"))
    {
        return Rank::Tools;
    }
    if [
        "cargo.toml",
        "package.json",
        "pyproject.toml",
        "pipfile",
        "go.mod",
        "gemfile",
        "composer.json",
        "pom.xml",
        "deno.json",
        "pubspec.yaml",
        "package.swift",
        "mix.exs",
    ]
    .contains(&name.as_str())
        || (starts(&["requirements"]) && prose)
        || starts(&["build.gradle"])
        || ends(&[".csproj", ".gemspec"])
    {
        return Rank::Dependencies;
    }
    if ends(&[
        ".sql", ".proto", ".graphql", ".gql", ".prisma", ".thrift", ".avsc",
    ]) || starts(&["schema.", "openapi.", "swagger."])
        || inside(&["migrations", "migrate"])
    {
        return Rank::Shape;
    }
    let (had, skipped) = old.map_or((0, 0), tests_in);
    let (has, skips) = new.map_or((0, 0), tests_in);
    let test = is_test_path(path);
    if has < had || skips > skipped || (test && old.is_some() && new.is_none()) {
        return Rank::TestsLost;
    }
    if test {
        Rank::Tests
    } else if prose {
        Rank::Text
    } else {
        Rank::Code
    }
}

/// Whether the first lines of a file say that a program wrote it.
fn says_generated(text: &str) -> bool {
    text.lines().take(5).any(|line| {
        let line = line.to_lowercase();
        line.contains("@generated")
            || line.contains("code generated")
            || (line.contains("generated") && line.contains("do not edit"))
    })
}

/// How many tests a text defines, and how many of them it leaves out of a run,
/// going by how the usual test tools mark both.
fn tests_in(text: &str) -> (usize, usize) {
    const TESTS: [&str; 11] = [
        "#[test]",
        "#[tokio::test",
        "def test_",
        "async def test_",
        "func Test",
        "@Test",
        "[Fact]",
        "[Test]",
        "it(",
        "it.each",
        "test(",
    ];
    const SKIPPED: [&str; 11] = [
        "#[ignore",
        "@pytest.mark.skip",
        "@unittest.skip",
        "it.skip(",
        "test.skip(",
        "describe.skip(",
        "xit(",
        "xdescribe(",
        "t.Skip(",
        "@Disabled",
        "@Ignore",
    ];
    let mut found = (0_usize, 0_usize);
    for line in text.lines().map(str::trim_start) {
        // A skipped test is there still.
        let skipped = SKIPPED.iter().any(|mark| line.starts_with(mark));
        let test = TESTS.iter().any(|mark| line.starts_with(mark))
            || ["it.skip(", "test.skip(", "xit("]
                .iter()
                .any(|mark| line.starts_with(mark));
        found.0 = found.0.saturating_add(usize::from(test));
        found.1 = found.1.saturating_add(usize::from(skipped));
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_alone_ranks_most_files() {
        for (path, expected) in [
            (".github/workflows/ci.yml", Rank::Tools),
            (".vscode/tasks.json", Rank::Tools),
            ("AGENTS.md", Rank::Tools),
            (".rune/skills/deploy/SKILL.md", Rank::Tools),
            ("scripts/release.sh", Rank::Tools),
            ("crates/a/build.rs", Rank::Tools),
            ("web/vite.config.ts", Rank::Tools),
            ("Dockerfile.dev", Rank::Tools),
            ("Cargo.toml", Rank::Dependencies),
            ("web/package.json", Rank::Dependencies),
            ("requirements-dev.txt", Rank::Dependencies),
            ("db/migrations/0004_users.py", Rank::Shape),
            ("api/user.proto", Rank::Shape),
            ("src/lib.rs", Rank::Code),
            ("tests/api.rs", Rank::Tests),
            ("src/cart.test.ts", Rank::Tests),
            ("README.md", Rank::Text),
            (".github/PULL_REQUEST_TEMPLATE.md", Rank::Text),
            ("Cargo.lock", Rank::Generated),
            ("web/package-lock.json", Rank::Generated),
            ("web/dist/app.js", Rank::Generated),
        ] {
            assert_eq!(rank(path, Some("a"), Some("b")), expected, "{path}");
        }
    }

    #[test]
    fn what_a_file_holds_can_say_more_than_its_name() {
        let made = "// Code generated by tool. DO NOT EDIT.\npackage x\n";
        assert_eq!(rank("x/api.go", None, Some(made)), Rank::Generated);
        assert_eq!(
            rank("bin/run", None, Some("#!/bin/sh\necho\n")),
            Rank::Tools
        );
    }

    #[test]
    fn fewer_tests_or_more_skipped_ones_come_before_the_code() {
        let one = "#[test]\nfn a() {}\n";
        let two = "#[test]\nfn a() {}\n    #[test]\n    fn b() {}\n";
        assert_eq!(rank("src/a.rs", Some(two), Some(one)), Rank::TestsLost);
        assert_eq!(rank("src/a.rs", Some(one), Some(two)), Rank::Code);
        assert_eq!(rank("tests/a.rs", Some(one), None), Rank::TestsLost);
        assert_eq!(rank("tests/a.rs", None, Some(one)), Rank::Tests);
        let skipped = "#[test]\n#[ignore = \"slow\"]\nfn a() {}\n";
        assert_eq!(rank("src/a.rs", Some(one), Some(skipped)), Rank::TestsLost);
        let (runs, waits) = ("it('adds', f)\n", "it.skip('adds', f)\n");
        assert_eq!(rank("a.test.js", Some(runs), Some(waits)), Rank::TestsLost);
        assert_eq!(rank("a.test.js", Some(waits), Some(runs)), Rank::Tests);
    }

    #[test]
    fn the_ranks_are_in_the_order_they_are_read() {
        let mut ranks = [Rank::Generated, Rank::Code, Rank::TestsLost, Rank::Tools];
        ranks.sort_unstable();
        assert_eq!(
            ranks,
            [Rank::Tools, Rank::TestsLost, Rank::Code, Rank::Generated]
        );
    }
}
