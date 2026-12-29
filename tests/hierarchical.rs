// clippy.toml allows panics in `#[test]` functions, but not in the helpers
// shared by these integration tests, which should fail the test just the same.
// Test scenarios read top to bottom, so long ones aren't split up.
#![allow(clippy::expect_used, clippy::too_many_lines)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use git2::{Oid, Repository, Signature};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let unique = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time is after epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "bumper-{name}-{}-{nanos}-{unique}",
            std::process::id()
        ));
        fs::create_dir(&path).expect("create temp directory");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn commit_all(repo: &Repository, message: &str) -> Oid {
    let mut config = repo.config().expect("open repository config");
    config
        .set_str("user.name", "Bumper Test")
        .expect("set test user name");
    config
        .set_str("user.email", "bumper@example.com")
        .expect("set test user email");
    let mut index = repo.index().expect("open index");
    index
        .add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)
        .expect("add files");
    index.write().expect("write index");
    let tree_id = index.write_tree().expect("write tree");
    let tree = repo.find_tree(tree_id).expect("find tree");
    let signature = Signature::now("Bumper Test", "bumper@example.com").expect("signature");
    let parents = repo
        .head()
        .ok()
        .and_then(|head| head.peel_to_commit().ok())
        .into_iter()
        .collect::<Vec<_>>();
    let parent_refs = parents.iter().collect::<Vec<_>>();
    repo.commit(
        Some("HEAD"),
        &signature,
        &signature,
        message,
        &tree,
        &parent_refs,
    )
    .expect("commit")
}

fn tag(repo: &Repository, name: &str, commit: Oid) {
    let commit = repo.find_commit(commit).expect("find commit");
    repo.tag_lightweight(name, commit.as_object(), false)
        .expect("create tag");
}

fn force_fixture(name: &str) -> (TempDir, TempDir) {
    let local = TempDir::new(&format!("{name}-local"));
    let remote = TempDir::new(&format!("{name}-remote"));
    let repo = Repository::init(local.path()).expect("init repository");
    Repository::init_bare(remote.path()).expect("init bare remote");
    repo.remote("origin", remote.path().to_str().expect("UTF-8 remote path"))
        .expect("add remote");
    fs::write(
        local.path().join("package.json"),
        "{\n  \"name\": \"root\",\n  \"version\": \"1.2.3\"\n}\n",
    )
    .expect("write root manifest");
    let baseline = commit_all(&repo, "chore: initialize package");
    tag(&repo, "v1.2.3", baseline);
    (local, remote)
}

fn assert_forced_bump(command: &mut Command, expected_version: &str, expected_impact: &str) {
    let output = command
        .args(["--no-commit", "--no-tag", "--no-push", "--force"])
        .output()
        .expect("run bumper");

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(&format!(
        ". (1.2.3 -> {expected_version}, {expected_impact})"
    )));
    assert!(stdout.contains(&format!("forced {expected_impact}")));
}

#[test]
fn forced_bump_type_defaults_to_patch_and_accepts_cli_or_environment() {
    let (default_local, _default_remote) = force_fixture("force-default");
    assert_forced_bump(
        Command::new(env!("CARGO_BIN_EXE_bumper"))
            .current_dir(default_local.path())
            .env_remove("FORCE_BUMP_TYPE"),
        "1.2.4",
        "patch",
    );

    let (cli_local, _cli_remote) = force_fixture("force-cli");
    assert_forced_bump(
        Command::new(env!("CARGO_BIN_EXE_bumper"))
            .current_dir(cli_local.path())
            .env("FORCE_BUMP_TYPE", "major")
            .args(["--force-bump-type", "minor"]),
        "1.3.0",
        "minor",
    );

    let (env_local, _env_remote) = force_fixture("force-env");
    assert_forced_bump(
        Command::new(env!("CARGO_BIN_EXE_bumper"))
            .current_dir(env_local.path())
            .env("FORCE_BUMP_TYPE", "major"),
        "2.0.0",
        "major",
    );
}

fn run_breaking_change(name: &str, configure: impl FnOnce(&mut Command)) -> String {
    let (local, _remote) = force_fixture(name);
    let repo = Repository::open(local.path()).expect("open repository");
    fs::write(local.path().join("index.js"), "export {};\n").expect("write source");
    commit_all(&repo, "feat!: replace the public API");

    let mut command = Command::new(env!("CARGO_BIN_EXE_bumper"));
    command
        .current_dir(local.path())
        .env_remove("BUMP_TYPE")
        .env_remove("FORCE_BUMP_TYPE")
        .env_remove("BREAKING_CHANGES")
        .env_remove("MAJOR_TYPES")
        .args(["--no-commit", "--no-tag", "--no-push"]);
    configure(&mut command);
    let output = command.output().expect("run bumper");

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn bump_type_overrides_the_impact_of_breaking_commits() {
    let default = run_breaking_change("bump-type-default", |_| {});
    assert!(default.contains(". (1.2.3 -> 2.0.0, major)"));
    assert!(default.contains("direct major\n"));

    let cli = run_breaking_change("bump-type-cli", |command| {
        command
            .env("BUMP_TYPE", "patch")
            .args(["--bump-type", "minor"]);
    });
    assert!(cli.contains(". (1.2.3 -> 1.3.0, minor)"));
    assert!(cli.contains("direct minor (bump type overrides major)"));

    let env = run_breaking_change("bump-type-env", |command| {
        command.env("BUMP_TYPE", "patch");
    });
    assert!(env.contains(". (1.2.3 -> 1.2.4, patch)"));

    let forced = run_breaking_change("bump-type-forced", |command| {
        command.args([
            "--bump-type",
            "minor",
            "--force",
            "--force-bump-type",
            "major",
        ]);
    });
    assert!(forced.contains(". (1.2.3 -> 2.0.0, major)"));
}

#[test]
fn breaking_changes_can_be_turned_off() {
    let cli = run_breaking_change("breaking-changes-cli", |command| {
        command.arg("--no-breaking-changes");
    });
    assert!(cli.contains(". (1.2.3 -> 1.3.0, minor)"));
    assert!(cli.contains("direct minor\n"));

    let env = run_breaking_change("breaking-changes-env", |command| {
        command.env("BREAKING_CHANGES", "false");
    });
    assert!(env.contains(". (1.2.3 -> 1.3.0, minor)"));

    let flag_wins = run_breaking_change("breaking-changes-flag-wins", |command| {
        command
            .env("BREAKING_CHANGES", "false")
            .arg("--breaking-changes");
    });
    assert!(flag_wins.contains(". (1.2.3 -> 2.0.0, major)"));

    let major_type = run_breaking_change("breaking-changes-major-type", |command| {
        command.args(["--no-breaking-changes", "--major-types", "feat"]);
    });
    assert!(major_type.contains(". (1.2.3 -> 2.0.0, major)"));
}

#[test]
fn bump_type_does_not_release_packages_without_impactful_commits() {
    let (local, _remote) = force_fixture("bump-type-no-impact");
    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .args([
            "--no-commit",
            "--no-tag",
            "--no-push",
            "--bump-type",
            "major",
        ])
        .output()
        .expect("run bumper");

    assert!(output.status.success());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("Release plan:"));
}

fn nested_force_fixture(name: &str) -> (TempDir, TempDir) {
    let local = TempDir::new(&format!("{name}-local"));
    let remote = TempDir::new(&format!("{name}-remote"));
    let repo = Repository::init(local.path()).expect("init repository");
    Repository::init_bare(remote.path()).expect("init bare remote");
    repo.remote("origin", remote.path().to_str().expect("UTF-8 remote path"))
        .expect("add remote");
    for (directory, name, version) in [
        ("", "root", "1.0.0"),
        ("packages/app", "app", "2.0.0"),
        ("packages/lib", "lib", "3.0.0"),
    ] {
        let directory = local.path().join(directory);
        fs::create_dir_all(&directory).expect("create package");
        fs::write(
            directory.join("package.json"),
            format!("{{\n  \"name\": \"{name}\",\n  \"version\": \"{version}\"\n}}\n"),
        )
        .expect("write manifest");
    }
    let baseline = commit_all(&repo, "chore: initialize packages");
    tag(&repo, "v1.0.0", baseline);
    tag(&repo, "packages/app/v2.0.0", baseline);
    tag(&repo, "packages/lib/v3.0.0", baseline);
    (local, remote)
}

#[test]
fn force_package_bumps_only_the_selected_package_and_its_ancestors() {
    type Configure = fn(&mut Command);
    let cases: [(&str, Configure); 2] = [
        ("force-package-cli", |command| {
            command.args(["--force-package", "packages/app"]);
        }),
        ("force-package-env", |command| {
            command.env("FORCE_PACKAGES", "packages/app");
        }),
    ];
    for (name, configure) in cases {
        let (local, _remote) = nested_force_fixture(name);
        let mut command = Command::new(env!("CARGO_BIN_EXE_bumper"));
        command
            .current_dir(local.path())
            .env_remove("FORCE")
            .env_remove("FORCE_PACKAGES")
            .args(["--no-commit", "--no-tag", "--no-push"]);
        configure(&mut command);
        let output = command.output().expect("run bumper");

        assert!(
            output.status.success(),
            "bumper failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("app (2.0.0 -> 2.0.1, patch)"), "{stdout}");
        assert!(stdout.contains("forced patch"), "{stdout}");
        assert!(stdout.contains(". (1.0.0 -> 1.0.1, patch)"), "{stdout}");
        assert!(stdout.contains("packages/lib: (skipped)"), "{stdout}");
        assert!(
            fs::read_to_string(local.path().join("packages/lib/package.json"))
                .expect("read lib manifest")
                .contains("\"version\": \"3.0.0\"")
        );
    }
}

#[test]
fn force_package_rejects_paths_that_are_not_packages() {
    let (local, _remote) = nested_force_fixture("force-package-invalid");
    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .env_remove("FORCE_PACKAGES")
        .args(["--no-commit", "--no-tag", "--no-push"])
        .args(["--force-package", "packages"])
        .output()
        .expect("run bumper");

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("forced package 'packages' is not a discovered package")
    );
}

#[test]
fn interactive_mode_requires_a_terminal() {
    let (local, _remote) = nested_force_fixture("interactive-no-terminal");
    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .args(["--no-commit", "--no-tag", "--no-push", "-i"])
        .output()
        .expect("run bumper");

    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--interactive requires a terminal"));
}

#[test]
fn invalid_force_bump_type_environment_value_fails_before_running() {
    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .env("FORCE_BUMP_TYPE", "breaking")
        .output()
        .expect("run bumper");

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("invalid FORCE_BUMP_TYPE: invalid bump type 'breaking'")
    );
}

#[test]
fn go_module_without_a_file_version_bumps_its_existing_package_tag() {
    let local = TempDir::new("go-module-local");
    let remote = TempDir::new("go-module-remote");
    let repo = Repository::init(local.path()).expect("init repository");
    Repository::init_bare(remote.path()).expect("init bare remote");
    repo.remote("origin", remote.path().to_str().expect("UTF-8 remote path"))
        .expect("add remote");
    fs::create_dir_all(local.path().join("packages/service")).expect("create Go module");
    let go_mod = "module example.com/service/v2\n\ngo 1.24\n";
    fs::write(local.path().join("packages/service/go.mod"), go_mod).expect("write go.mod");
    fs::write(
        local.path().join("packages/service/main.go"),
        "package main\n\nfunc main() {}\n",
    )
    .expect("write Go source");
    let baseline = commit_all(&repo, "chore: initialize Go module");
    tag(&repo, "v1.0.0", baseline);
    tag(&repo, "packages/service/v2.3.4", baseline);
    fs::write(
        local.path().join("packages/service/main.go"),
        "package main\n\nfunc main() { println(\"fixed\") }\n",
    )
    .expect("update Go source");
    let changed = commit_all(&repo, "fix: repair service");

    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .args(["--no-push", "packages/service/go.mod"])
        .output()
        .expect("run bumper");

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Release plan:\n. (1.0.0 -> 1.0.1, patch)"));
    assert!(stdout.contains("propagated from child packages/service"));
    assert!(stdout.contains("service (2.3.4 -> 2.3.5, patch)"));
    assert!(stdout.contains("direct patch"));
    assert!(!stdout.contains("Would you like to proceed?"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("Would you like to proceed?"));
    let package_tag = repo
        .revparse_single("refs/tags/packages/service/v2.3.5")
        .expect("find Go package tag")
        .peel_to_commit()
        .expect("peel Go package tag");
    assert_eq!(package_tag.id(), changed);
    repo.revparse_single("refs/tags/v1.0.1")
        .expect("find propagated root tag");
    assert_eq!(
        fs::read_to_string(local.path().join("packages/service/go.mod")).expect("read go.mod"),
        go_mod
    );
}

#[test]
fn swift_package_without_a_file_version_bumps_its_existing_package_tag() {
    let local = TempDir::new("swift-package-local");
    let remote = TempDir::new("swift-package-remote");
    let repo = Repository::init(local.path()).expect("init repository");
    Repository::init_bare(remote.path()).expect("init bare remote");
    repo.remote("origin", remote.path().to_str().expect("UTF-8 remote path"))
        .expect("add remote");
    fs::create_dir_all(local.path().join("packages/kit/Sources/Kit"))
        .expect("create Swift package");
    let manifest = "// swift-tools-version:5.9\nimport PackageDescription\n\nlet package = Package(\n    name: \"Kit\",\n    dependencies: [\n        .package(url: \"https://example.com/lib.git\", from: \"2.3.4\"),\n    ],\n    targets: [.target(name: \"Kit\")]\n)\n";
    fs::write(local.path().join("packages/kit/Package.swift"), manifest)
        .expect("write Package.swift");
    fs::write(
        local.path().join("packages/kit/Sources/Kit/Kit.swift"),
        "public func kit() {}\n",
    )
    .expect("write Swift source");
    let baseline = commit_all(&repo, "chore: initialize Swift package");
    tag(&repo, "v1.0.0", baseline);
    tag(&repo, "packages/kit/v2.3.4", baseline);
    fs::write(
        local.path().join("packages/kit/Sources/Kit/Kit.swift"),
        "public func kit() { print(\"fixed\") }\n",
    )
    .expect("update Swift source");
    let changed = commit_all(&repo, "fix: repair kit");

    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .args(["--no-push"])
        .output()
        .expect("run bumper");

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Release plan:\n. (1.0.0 -> 1.0.1, patch)"));
    assert!(stdout.contains("propagated from child packages/kit"));
    assert!(stdout.contains("kit (2.3.4 -> 2.3.5, patch)"));
    assert!(!stdout.contains("Package.swift"));
    let package_tag = repo
        .revparse_single("refs/tags/packages/kit/v2.3.5")
        .expect("find Swift package tag")
        .peel_to_commit()
        .expect("peel Swift package tag");
    assert_eq!(package_tag.id(), changed);
    repo.revparse_single("refs/tags/v1.0.1")
        .expect("find propagated root tag");
    assert_eq!(
        fs::read_to_string(local.path().join("packages/kit/Package.swift"))
            .expect("read Package.swift"),
        manifest
    );
}

#[test]
fn untagged_package_uses_its_manifest_version() {
    let local = TempDir::new("untagged-manifest-local");
    let remote = TempDir::new("untagged-manifest-remote");
    let repo = Repository::init(local.path()).expect("init repository");
    Repository::init_bare(remote.path()).expect("init bare remote");
    repo.remote("origin", remote.path().to_str().expect("UTF-8 remote path"))
        .expect("add remote");
    fs::create_dir_all(local.path().join("packages/service")).expect("create package");
    fs::write(
        local.path().join("package.json"),
        "{\n  \"name\": \"root\",\n  \"version\": \"1.0.0\"\n}\n",
    )
    .expect("write root manifest");
    fs::write(
        local.path().join("packages/service/package.json"),
        "{\n  \"name\": \"service\",\n  \"version\": \"2.3.4\"\n}\n",
    )
    .expect("write service manifest");
    fs::write(
        local.path().join("packages/service/README.md"),
        "service v2.3.4\n",
    )
    .expect("write service readme");
    let baseline = commit_all(&repo, "chore: initialize workspace");
    tag(&repo, "v1.0.0", baseline);
    fs::write(
        local.path().join("packages/service/README.md"),
        "updated service v2.3.4\n",
    )
    .expect("update service readme");
    commit_all(&repo, "fix: repair service");

    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .args(["--no-push", "packages/service/README.md"])
        .output()
        .expect("run bumper");

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let package_tag = repo
        .revparse_single("refs/tags/packages/service/v2.3.5")
        .expect("find package tag")
        .peel_to_commit()
        .expect("peel package tag");
    assert_eq!(package_tag.id(), repo.head().unwrap().target().unwrap());
    repo.revparse_single("refs/tags/v1.0.1")
        .expect("find propagated root tag");
    assert!(
        fs::read_to_string(local.path().join("packages/service/package.json"))
            .expect("read service manifest")
            .contains("\"version\": \"2.3.5\"")
    );
}

#[test]
fn untagged_versionless_package_uses_nearest_parent_version() {
    let local = TempDir::new("untagged-go-local");
    let remote = TempDir::new("untagged-go-remote");
    let repo = Repository::init(local.path()).expect("init repository");
    Repository::init_bare(remote.path()).expect("init bare remote");
    repo.remote("origin", remote.path().to_str().expect("UTF-8 remote path"))
        .expect("add remote");
    fs::create_dir_all(local.path().join("packages/parent/service")).expect("create Go package");
    fs::write(
        local.path().join("package.json"),
        "{\n  \"name\": \"root\",\n  \"version\": \"1.0.0\"\n}\n",
    )
    .expect("write root manifest");
    fs::write(
        local.path().join("packages/parent/package.json"),
        "{\n  \"name\": \"parent\",\n  \"version\": \"2.3.4\"\n}\n",
    )
    .expect("write parent manifest");
    let go_mod = "module example.com/service/v2\n\ngo 1.24\n";
    fs::write(local.path().join("packages/parent/service/go.mod"), go_mod).expect("write go.mod");
    fs::write(
        local.path().join("packages/parent/service/main.go"),
        "package main\n\nfunc main() {}\n",
    )
    .expect("write Go source");
    let baseline = commit_all(&repo, "chore: initialize workspace");
    tag(&repo, "v1.0.0", baseline);
    tag(&repo, "packages/parent/v2.3.4", baseline);
    fs::write(
        local.path().join("packages/parent/service/main.go"),
        "package main\n\nfunc main() { println(\"fixed\") }\n",
    )
    .expect("update Go source");
    commit_all(&repo, "fix: repair service");

    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .args(["--no-push", "packages/parent/service/go.mod"])
        .output()
        .expect("run bumper");

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    repo.revparse_single("refs/tags/packages/parent/service/v2.3.5")
        .expect("find inherited-version package tag");
    repo.revparse_single("refs/tags/packages/parent/v2.3.5")
        .expect("find propagated parent tag");
    repo.revparse_single("refs/tags/v1.0.1")
        .expect("find propagated root tag");
    assert_eq!(
        fs::read_to_string(local.path().join("packages/parent/service/go.mod"))
            .expect("read go.mod"),
        go_mod
    );
}

#[test]
fn untagged_root_uses_manifest_version_and_full_history() {
    let local = TempDir::new("untagged-root-local");
    let remote = TempDir::new("untagged-root-remote");
    let repo = Repository::init(local.path()).expect("init repository");
    Repository::init_bare(remote.path()).expect("init bare remote");
    repo.remote("origin", remote.path().to_str().expect("UTF-8 remote path"))
        .expect("add remote");
    fs::write(
        local.path().join("package.json"),
        "{\n  \"name\": \"root\",\n  \"version\": \"1.0.0\"\n}\n",
    )
    .expect("write root manifest");
    fs::write(local.path().join("README.md"), "root v1.0.0\n").expect("write readme");
    commit_all(&repo, "chore: initialize repository");
    fs::write(local.path().join("README.md"), "fixed root v1.0.0\n").expect("update readme");
    commit_all(&repo, "fix: repair root");

    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .args(["--no-push", "README.md"])
        .output()
        .expect("run bumper");

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("README.md (1.0.0 -> 1.0.1)"));
    assert!(stdout.contains("package.json (1.0.0 -> 1.0.1)"));
    assert!(!stdout.contains("Would you like to proceed?"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("Would you like to proceed?"));
    repo.revparse_single("refs/tags/v1.0.1")
        .expect("find first root tag");
    assert!(
        fs::read_to_string(local.path().join("package.json"))
            .expect("read root manifest")
            .contains("\"version\": \"1.0.1\"")
    );
}

#[test]
fn tracked_openapi_yaml_is_bumped_during_package_scan() {
    let local = TempDir::new("openapi-scan-local");
    let remote = TempDir::new("openapi-scan-remote");
    let repo = Repository::init(local.path()).expect("init repository");
    Repository::init_bare(remote.path()).expect("init bare remote");
    repo.remote("origin", remote.path().to_str().expect("UTF-8 remote path"))
        .expect("add remote");
    fs::write(
        local.path().join("package.json"),
        "{\n  \"name\": \"root\",\n  \"version\": \"1.0.0\"\n}\n",
    )
    .expect("write root manifest");
    fs::write(
        local.path().join("openapi-public.yaml"),
        concat!(
            "openapi: 3.1.0\n",
            "info:\n",
            "  title: Fixture API\n",
            "  version: 1.0.0 # release version\n",
            "components:\n",
            "  examples:\n",
            "    release:\n",
            "      value: 1.0.0\n",
        ),
    )
    .expect("write OpenAPI document");
    let baseline = commit_all(&repo, "chore: initialize repository");
    tag(&repo, "v1.0.0", baseline);
    fs::write(local.path().join("README.md"), "document API behavior\n")
        .expect("write release change");
    commit_all(&repo, "fix: document API behavior");

    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .args(["--no-push"])
        .output()
        .expect("run bumper");

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("openapi-public.yaml (1.0.0 -> 1.0.1)"));
    repo.revparse_single("refs/tags/v1.0.1")
        .expect("find root tag");
    assert_eq!(
        fs::read_to_string(local.path().join("openapi-public.yaml"))
            .expect("read OpenAPI document"),
        concat!(
            "openapi: 3.1.0\n",
            "info:\n",
            "  title: Fixture API\n",
            "  version: 1.0.1 # release version\n",
            "components:\n",
            "  examples:\n",
            "    release:\n",
            "      value: 1.0.0\n",
        )
    );
    assert!(repo.statuses(None).expect("read status").is_empty());
}

#[test]
fn tracked_claude_plugin_manifest_is_bumped_by_its_nearest_package() {
    let local = TempDir::new("claude-plugin-local");
    let remote = TempDir::new("claude-plugin-remote");
    let repo = Repository::init(local.path()).expect("init repository");
    Repository::init_bare(remote.path()).expect("init bare remote");
    repo.remote("origin", remote.path().to_str().expect("UTF-8 remote path"))
        .expect("add remote");
    let manifest = local.path().join("plugin/.claude-plugin/plugin.json");
    fs::create_dir_all(manifest.parent().expect("manifest directory"))
        .expect("create plugin directory");
    // an earlier release left the manifest behind
    fs::write(
        &manifest,
        "{\n  \"name\": \"fixture\",\n  \"version\": \"0.9.0\",\n  \"description\": \"since 1.0.0\"\n}\n",
    )
    .expect("write plugin manifest");
    let baseline = commit_all(&repo, "chore: initialize repository");
    tag(&repo, "v1.0.0", baseline);
    fs::write(local.path().join("plugin/hook.sh"), "true\n").expect("write release change");
    commit_all(&repo, "fix: correct the hook");

    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .args(["--no-push"])
        .output()
        .expect("run bumper");

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("plugin.json (1.0.0 -> 1.0.1)"), "{stdout}");
    assert_eq!(
        fs::read_to_string(&manifest).expect("read plugin manifest"),
        "{\n  \"name\": \"fixture\",\n  \"version\": \"1.0.1\",\n  \"description\": \"since 1.0.0\"\n}\n"
    );
    // the plugin directory isn't a package, so only the root gets a tag
    let tags = repo.tag_names(None).expect("list tags");
    assert_eq!(
        tags.iter().flatten().collect::<Vec<_>>(),
        ["v1.0.0", "v1.0.1"]
    );
    assert!(repo.statuses(None).expect("read status").is_empty());
}

#[test]
fn erlang_application_is_a_package_marked_by_its_resource_file() {
    let local = TempDir::new("erlang-app-local");
    let remote = TempDir::new("erlang-app-remote");
    let repo = Repository::init(local.path()).expect("init repository");
    Repository::init_bare(remote.path()).expect("init bare remote");
    repo.remote("origin", remote.path().to_str().expect("UTF-8 remote path"))
        .expect("add remote");
    fs::write(local.path().join("rebar.config"), "{deps, []}.\n").expect("write rebar.config");
    fs::create_dir_all(local.path().join("apps/my_app/src")).expect("create application");
    let app_src = local.path().join("apps/my_app/src/my_app.app.src");
    fs::write(
        &app_src,
        concat!(
            "{application, my_app,\n",
            " [{description, \"My application\"},\n",
            "  {vsn, \"1.11.1\"},\n",
            "  {applications, [kernel, stdlib]}\n",
            " ]}.\n",
        ),
    )
    .expect("write application resource file");
    let baseline = commit_all(&repo, "chore: initialize umbrella");
    tag(&repo, "v1.0.0", baseline);
    fs::write(
        local.path().join("apps/my_app/src/my_app.erl"),
        "-module(my_app).\n",
    )
    .expect("write module");
    commit_all(&repo, "feat: add module");

    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .args(["--no-push"])
        .output()
        .expect("run bumper");

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("my_app (1.11.1 -> 1.12.0, minor)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("my_app.app.src (1.11.1 -> 1.12.0)"),
        "{stdout}"
    );
    repo.revparse_single("refs/tags/apps/my_app/v1.12.0")
        .expect("find application tag");
    repo.revparse_single("refs/tags/v1.0.1")
        .expect("find propagated root tag");
    assert!(
        fs::read_to_string(app_src)
            .expect("read application resource file")
            .contains("{vsn, \"1.12.0\"},")
    );
    assert!(repo.statuses(None).expect("read status").is_empty());
}

#[test]
fn nimble_package_is_marked_by_its_manifest() {
    let local = TempDir::new("nimble-package-local");
    let remote = TempDir::new("nimble-package-remote");
    let repo = Repository::init(local.path()).expect("init repository");
    Repository::init_bare(remote.path()).expect("init bare remote");
    repo.remote("origin", remote.path().to_str().expect("UTF-8 remote path"))
        .expect("add remote");
    fs::create_dir_all(local.path().join("packages/demo/src")).expect("create package");
    let manifest = local.path().join("packages/demo/demo.nimble");
    let original = concat!(
        "version       = \"1.11.1\"\n",
        "author        = \"me\"\n",
        "\n",
        "requires \"nim >= 2.0.0\", \"other == 1.11.1\"\n",
    );
    fs::write(&manifest, original).expect("write manifest");
    let baseline = commit_all(&repo, "chore: initialize packages");
    tag(&repo, "v1.0.0", baseline);
    fs::write(
        local.path().join("packages/demo/src/demo.nim"),
        "echo \"demo\"\n",
    )
    .expect("write module");
    commit_all(&repo, "feat: add module");

    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .args(["--no-push"])
        .output()
        .expect("run bumper");

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("demo.nimble (1.11.1 -> 1.12.0)"),
        "{stdout}"
    );
    repo.revparse_single("refs/tags/packages/demo/v1.12.0")
        .expect("find package tag");
    repo.revparse_single("refs/tags/v1.0.1")
        .expect("find propagated root tag");
    assert_eq!(
        fs::read_to_string(manifest).expect("read manifest"),
        original.replace("= \"1.11.1\"", "= \"1.12.0\"")
    );
    assert!(repo.statuses(None).expect("read status").is_empty());
}

#[test]
fn ignored_directory_changes_do_not_trigger_or_receive_a_release() {
    let local = TempDir::new("ignored-directory-local");
    let remote = TempDir::new("ignored-directory-remote");
    let repo = Repository::init(local.path()).expect("init repository");
    Repository::init_bare(remote.path()).expect("init bare remote");
    repo.remote("origin", remote.path().to_str().expect("UTF-8 remote path"))
        .expect("add remote");
    fs::create_dir(local.path().join("generated")).expect("create generated directory");
    fs::write(
        local.path().join("package.json"),
        "{\n  \"name\": \"root\",\n  \"version\": \"1.0.0\"\n}\n",
    )
    .expect("write root package");
    fs::write(
        local.path().join("generated/package.json"),
        "{\n  \"name\": \"generated\",\n  \"version\": \"1.0.0\"\n}\n",
    )
    .expect("write generated package");
    let initial = commit_all(&repo, "chore: initial");
    tag(&repo, "v1.0.0", initial);
    fs::write(
        local.path().join("generated/package.json"),
        "{\n  \"name\": \"generated\",\n  \"version\": \"1.0.0\",\n  \"generated\": true\n}\n",
    )
    .expect("update generated package");
    commit_all(&repo, "feat: regenerate package");

    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .args(["--no-push", "--ignore-directories", "generated"])
        .output()
        .expect("run bumper");

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .contains("no new impactful commits for the selected packages")
    );
    assert!(
        fs::read_to_string(local.path().join("package.json"))
            .expect("read root package")
            .contains("\"version\": \"1.0.0\"")
    );
    assert!(
        fs::read_to_string(local.path().join("generated/package.json"))
            .expect("read generated package")
            .contains("\"version\": \"1.0.0\"")
    );
}

#[test]
fn readme_uses_nearest_package_stream_and_propagates_to_root() {
    let local = TempDir::new("hierarchical-local");
    let remote = TempDir::new("hierarchical-remote");
    let repo = Repository::init(local.path()).expect("init repository");
    Repository::init_bare(remote.path()).expect("init bare remote");
    repo.remote("origin", remote.path().to_str().expect("UTF-8 remote path"))
        .expect("add remote");
    fs::create_dir_all(local.path().join("packages/consumer")).expect("create package");
    fs::write(
        local.path().join("package.json"),
        "{\n  \"name\": \"root\",\n  \"version\": \"1.0.0\"\n}\n",
    )
    .expect("write root manifest");
    fs::write(
        local.path().join("packages/consumer/package.json"),
        "{\n  \"name\": \"consumer\",\n  \"version\": \"2.0.0\"\n}\n",
    )
    .expect("write package manifest");
    fs::write(
        local.path().join("packages/consumer/README.md"),
        "consumer v2.0.0\n",
    )
    .expect("write package readme");
    let baseline = commit_all(&repo, "chore: initialize packages");
    tag(&repo, "v1.0.0", baseline);
    tag(&repo, "packages/consumer/v2.0.0", baseline);

    fs::write(
        local.path().join("packages/consumer/README.md"),
        "updated consumer v2.0.0\n",
    )
    .expect("update package readme");
    commit_all(&repo, "fix: update consumer documentation");
    fs::write(
        local.path().join("package-lock.json"),
        r#"{"name":"root","version":"1.0.0"}"#,
    )
    .expect("write untracked lockfile");

    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .args(["--no-push", "packages/consumer/README.md"])
        .output()
        .expect("run bumper");

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("propagated from child packages/consumer"),
        "{stdout}"
    );
    assert!(
        stdout.contains("consumer (2.0.0 -> 2.0.1, patch)"),
        "{stdout}"
    );
    assert!(stdout.contains("direct patch"), "{stdout}");
    let root_tag = repo
        .revparse_single("refs/tags/v1.0.1")
        .expect("find propagated root tag")
        .peel_to_commit()
        .expect("peel root tag");
    let package_tag = repo
        .revparse_single("refs/tags/packages/consumer/v2.0.1")
        .expect("find package tag")
        .peel_to_commit()
        .expect("peel package tag");
    assert_eq!(root_tag.id(), package_tag.id());
    assert!(repo.find_reference("refs/tags/packages/v1.0.1").is_err());
    assert!(
        fs::read_to_string(local.path().join("package.json"))
            .expect("read root manifest")
            .contains("\"version\": \"1.0.1\"")
    );
    assert!(
        fs::read_to_string(local.path().join("packages/consumer/package.json"))
            .expect("read package manifest")
            .contains("\"version\": \"2.0.1\"")
    );
    assert_eq!(
        fs::read_to_string(local.path().join("packages/consumer/README.md"))
            .expect("read package readme"),
        "updated consumer v2.0.1\n"
    );
    assert_eq!(
        fs::read_to_string(local.path().join("package-lock.json"))
            .expect("read untracked lockfile"),
        r#"{"name":"root","version":"1.0.0"}"#
    );
    assert!(
        repo.status_file(Path::new("package-lock.json"))
            .expect("read lockfile status")
            .contains(git2::Status::WT_NEW)
    );
}

fn fixed_version_fixture(name: &str) -> (TempDir, TempDir, Repository) {
    let local = TempDir::new(&format!("{name}-local"));
    let remote = TempDir::new(&format!("{name}-remote"));
    let repo = Repository::init(local.path()).expect("init repository");
    Repository::init_bare(remote.path()).expect("init bare remote");
    repo.remote("origin", remote.path().to_str().expect("UTF-8 remote path"))
        .expect("add remote");
    fs::create_dir_all(local.path().join("packages/library")).expect("create library");
    fs::create_dir_all(local.path().join("packages/app")).expect("create app");
    fs::write(
        local.path().join("package.json"),
        "{\n  \"name\": \"root\",\n  \"version\": \"1.0.0\"\n}\n",
    )
    .expect("write root manifest");
    fs::write(
        local.path().join("packages/library/package.json"),
        "{\n  \"name\": \"library\",\n  \"version\": \"3.0.0\"\n}\n",
    )
    .expect("write library manifest");
    fs::write(
        local.path().join("packages/app/package.json"),
        "{\n  \"name\": \"app\",\n  \"version\": \"2.0.0\",\n  \"dependencies\": {\"library\": \"3.0.0\"}\n}\n",
    )
    .expect("write app manifest");
    let baseline = commit_all(&repo, "chore: initialize workspace");
    tag(&repo, "v1.0.0", baseline);
    tag(&repo, "packages/library/v3.0.0", baseline);
    tag(&repo, "packages/app/v2.0.0", baseline);
    (local, remote, repo)
}

#[test]
fn fixed_version_releases_every_package_at_one_version() {
    let (local, _remote, repo) = fixed_version_fixture("fixed-version");
    fs::write(
        local.path().join("packages/library/index.js"),
        "export {};\n",
    )
    .expect("write library source");
    commit_all(&repo, "feat: add library entrypoint");

    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .env_remove("FIXED_VERSION")
        .args(["--no-push", "--fixed-version"])
        .output()
        .expect("run bumper");

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(". (1.0.0 -> 3.1.0, minor)"), "{stdout}");
    assert!(stdout.contains("app (2.0.0 -> 3.1.0, minor)"), "{stdout}");
    assert!(
        stdout.contains("library (3.0.0 -> 3.1.0, minor)"),
        "{stdout}"
    );
    assert!(stdout.contains("direct minor"), "{stdout}");
    assert!(
        stdout.contains("fixed version (minor from packages/library)"),
        "{stdout}"
    );
    assert!(!stdout.contains("propagated from"), "{stdout}");
    for tag in ["v3.1.0", "packages/app/v3.1.0", "packages/library/v3.1.0"] {
        repo.revparse_single(&format!("refs/tags/{tag}"))
            .unwrap_or_else(|e| panic!("find tag {tag}: {e}"));
    }
    assert!(
        fs::read_to_string(local.path().join("package.json"))
            .expect("read root manifest")
            .contains("\"version\": \"3.1.0\"")
    );
    let app = fs::read_to_string(local.path().join("packages/app/package.json"))
        .expect("read app manifest");
    assert!(app.contains("\"version\": \"3.1.0\""), "{app}");
    assert!(app.contains("\"library\": \"3.1.0\""), "{app}");
}

#[test]
fn fixed_version_without_impactful_commits_releases_nothing() {
    let (local, _remote, repo) = fixed_version_fixture("fixed-version-unchanged");
    fs::write(
        local.path().join("packages/library/index.js"),
        "export {};\n",
    )
    .expect("write library source");
    commit_all(&repo, "chore: add library entrypoint");

    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .env("FIXED_VERSION", "true")
        .args(["--no-commit", "--no-tag", "--no-push"])
        .output()
        .expect("run bumper");

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("no new impactful commits for the selected packages"),
        "{stdout}"
    );
}

#[test]
fn dependency_updates_release_an_unselected_sibling_package() {
    let local = TempDir::new("dependency-local");
    let remote = TempDir::new("dependency-remote");
    let repo = Repository::init(local.path()).expect("init repository");
    Repository::init_bare(remote.path()).expect("init bare remote");
    repo.remote("origin", remote.path().to_str().expect("UTF-8 remote path"))
        .expect("add remote");
    fs::create_dir_all(local.path().join("packages/library")).expect("create library");
    fs::create_dir_all(local.path().join("packages/app")).expect("create app");
    fs::write(
        local.path().join("package.json"),
        "{\n  \"name\": \"root\",\n  \"version\": \"1.0.0\"\n}\n",
    )
    .expect("write root manifest");
    fs::write(
        local.path().join("packages/library/package.json"),
        "{\n  \"name\": \"library\",\n  \"version\": \"2.0.0\"\n}\n",
    )
    .expect("write library manifest");
    fs::write(
        local.path().join("packages/library/README.md"),
        "library v2.0.0\n",
    )
    .expect("write library readme");
    fs::write(
        local.path().join("packages/app/package.json"),
        "{\n  \"name\": \"app\",\n  \"version\": \"3.0.0\",\n  \"dependencies\": {\"library\": \"2.0.0\"}\n}\n",
    )
    .expect("write app manifest");
    fs::write(local.path().join("packages/app/README.md"), "app v3.0.0\n")
        .expect("write app readme");
    let baseline = commit_all(&repo, "chore: initialize workspace");
    tag(&repo, "v1.0.0", baseline);
    tag(&repo, "packages/library/v2.0.0", baseline);
    tag(&repo, "packages/app/v3.0.0", baseline);
    fs::write(
        local.path().join("packages/library/README.md"),
        "updated library v2.0.0\n",
    )
    .expect("update library readme");
    commit_all(&repo, "fix: update library");

    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .args([
            "--no-push",
            "packages/library/README.md",
            "packages/app/README.md",
        ])
        .output()
        .expect("run bumper");

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(
            "propagated from dependency packages/library (library via packages/app/package.json)"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains("package.json (3.0.0 -> 3.0.1; library 2.0.0 -> 2.0.1)"),
        "{stdout}"
    );
    repo.revparse_single("refs/tags/packages/library/v2.0.1")
        .expect("find library tag");
    repo.revparse_single("refs/tags/packages/app/v3.0.1")
        .expect("find dependent app tag");
    repo.revparse_single("refs/tags/v1.0.1")
        .expect("find root tag");
    let commit = repo
        .head()
        .expect("find HEAD")
        .peel_to_commit()
        .expect("peel HEAD to commit");
    assert_eq!(
        commit.message().expect("read commit message"),
        "bump: v1.0.1\n\nPackage: packages/app/v3.0.1\nPackage: packages/library/v2.0.1"
    );
    let root_tag = repo
        .revparse_single("refs/tags/v1.0.1")
        .expect("find root tag object");
    assert_eq!(
        root_tag
            .as_tag()
            .expect("root tag is annotated")
            .message()
            .expect("read tag message"),
        Some(
            "bump: v1.0.0 -> v1.0.1, packages/app/v3.0.0 -> packages/app/v3.0.1, packages/library/v2.0.0 -> packages/library/v2.0.1"
        )
    );
    let app = fs::read_to_string(local.path().join("packages/app/package.json"))
        .expect("read app manifest");
    assert!(app.contains("\"version\": \"3.0.1\""));
    assert!(app.contains("\"library\": \"2.0.1\""));
    assert_eq!(
        fs::read_to_string(local.path().join("packages/app/README.md")).expect("read app readme"),
        "app v3.0.1\n"
    );
}

/// A Python package and a Cargo crate that share the name `shared`, where the Python package
/// sorts first, and a crate that depends on the `shared` crate.
fn shared_name_fixture(name: &str, changes: &[(&str, &str)]) -> (TempDir, String) {
    let local = TempDir::new(name);
    let remote = TempDir::new(&format!("{name}-remote"));
    let repo = Repository::init(local.path()).expect("init repository");
    Repository::init_bare(remote.path()).expect("init bare remote");
    repo.remote("origin", remote.path().to_str().expect("UTF-8 remote path"))
        .expect("add remote");
    for directory in ["a-python", "b-rust", "c-rust"] {
        fs::create_dir_all(local.path().join(directory)).expect("create package");
    }
    fs::write(
        local.path().join("package.json"),
        "{\n  \"name\": \"root\",\n  \"version\": \"1.0.0\"\n}\n",
    )
    .expect("write root manifest");
    fs::write(
        local.path().join("a-python/pyproject.toml"),
        "[project]\nname = \"shared\"\nversion = \"1.0.0\"\n",
    )
    .expect("write Python manifest");
    fs::write(
        local.path().join("b-rust/Cargo.toml"),
        "[package]\nname = \"shared\"\nversion = \"1.0.0\"\n",
    )
    .expect("write shared crate manifest");
    fs::write(
        local.path().join("c-rust/Cargo.toml"),
        "[package]\nname = \"consumer\"\nversion = \"3.0.0\"\n\n[dependencies]\nshared = { version = \"=1.0.0\", path = \"../b-rust\" }\n",
    )
    .expect("write consumer crate manifest");
    let baseline = commit_all(&repo, "chore: initialize workspace");
    tag(&repo, "v1.0.0", baseline);
    tag(&repo, "a-python/v1.0.0", baseline);
    tag(&repo, "b-rust/v1.0.0", baseline);
    tag(&repo, "c-rust/v3.0.0", baseline);
    for (path, message) in changes {
        fs::write(local.path().join(path), "changed\n").expect("write change");
        commit_all(&repo, message);
    }

    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .args(["--no-commit", "--no-tag", "--no-push"])
        .output()
        .expect("run bumper");
    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    (local, stdout)
}

#[test]
fn cargo_dependencies_do_not_resolve_to_python_packages_of_the_same_name() {
    let (local, stdout) = shared_name_fixture(
        "shared-name-python",
        &[("a-python/main.py", "feat: python")],
    );

    assert!(!stdout.contains("c-rust ("), "{stdout}");
    assert!(
        fs::read_to_string(local.path().join("c-rust/Cargo.toml"))
            .expect("read consumer manifest")
            .contains("shared = { version = \"=1.0.0\", path = \"../b-rust\" }"),
        "the Python release doesn't change the Cargo dependency"
    );

    let (local, stdout) = shared_name_fixture(
        "shared-name-both",
        &[
            ("a-python/main.py", "feat: python"),
            ("b-rust/lib.rs", "fix: rust"),
        ],
    );

    assert!(
        stdout.contains("propagated from dependency b-rust (shared via c-rust/Cargo.toml)"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("propagated from dependency a-python"),
        "{stdout}"
    );
    assert!(
        fs::read_to_string(local.path().join("c-rust/Cargo.toml"))
            .expect("read consumer manifest")
            .contains("shared = { version = \"=1.0.1\", path = \"../b-rust\" }"),
        "the Cargo dependency takes the crate's version"
    );
}

#[test]
fn workspace_members_in_a_shared_cargo_lock_are_not_dependencies_of_the_root_crate() {
    let (local, _remote, repo) = files_fixture(
        "cargo-workspace-lock",
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"root\"\nversion = \"1.0.0\"\n\n[workspace]\nmembers = [\"m\"]\n",
            ),
            (
                "m/Cargo.toml",
                "[package]\nname = \"m\"\nversion = \"1.0.0\"\n\n[dependencies]\nroot = { version = \"1.0.0\", path = \"..\" }\n",
            ),
            (
                "Cargo.lock",
                "version = 4\n\n[[package]]\nname = \"m\"\nversion = \"1.0.0\"\ndependencies = [\n \"root\",\n]\n\n[[package]]\nname = \"root\"\nversion = \"1.0.0\"\n",
            ),
        ],
    );
    let baseline = commit_all(&repo, "chore: initialize workspace");
    tag(&repo, "v1.0.0", baseline);
    tag(&repo, "m/v1.0.0", baseline);
    fs::create_dir_all(local.path().join("m/src")).expect("create m/src");
    fs::write(local.path().join("m/src/lib.rs"), "pub fn g() {}\n").expect("write lib.rs");
    commit_all(&repo, "feat: add g to m");

    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .args(["--no-commit", "--no-tag", "--no-push"])
        .output()
        .expect("run bumper");
    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(stdout.contains(". (1.0.0 -> 1.0.1, patch)"), "{stdout}");
    assert!(stdout.contains("propagated from child m"), "{stdout}");
    assert!(
        !stdout.contains("propagated from dependency m"),
        "root doesn't depend on m: {stdout}"
    );
    assert!(
        stdout.contains("Cargo.lock (1.0.0 -> 1.0.1; m 1.0.0 -> 1.1.0)"),
        "the lock still takes the member's version: {stdout}"
    );
    assert!(
        !stdout.contains("propagated from dependency root"),
        "m's requirement already accepts root 1.0.1: {stdout}"
    );
    assert!(
        fs::read_to_string(local.path().join("m/Cargo.toml"))
            .expect("read m manifest")
            .contains("root = { version = \"1.0.1\", path = \"..\" }"),
        "m releases anyway, so its requirement rises"
    );
    let lock = fs::read_to_string(local.path().join("Cargo.lock")).expect("read Cargo.lock");
    assert!(lock.contains("name = \"m\"\nversion = \"1.1.0\""), "{lock}");
    assert!(
        lock.contains("name = \"root\"\nversion = \"1.0.1\""),
        "{lock}"
    );
}

#[test]
fn a_local_crate_does_not_change_a_crates_io_crate_of_the_same_name() {
    let app_manifest = "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nlog = \"0.4\"\n";
    let app_lock = concat!(
        "version = 4\n",
        "\n",
        "[[package]]\n",
        "name = \"app\"\n",
        "version = \"0.1.0\"\n",
        "dependencies = [\n",
        " \"log\",\n",
        "]\n",
        "\n",
        "[[package]]\n",
        "name = \"log\"\n",
        "version = \"0.4.35\"\n",
        "source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
        "checksum = \"abc123\"\n",
    );
    let (local, _remote, repo) = files_fixture(
        "cargo-registry-namesake",
        &[
            (
                "package.json",
                "{\n  \"name\": \"root\",\n  \"version\": \"0.1.0\"\n}\n",
            ),
            (
                "shim/Cargo.toml",
                "[package]\nname = \"log\"\nversion = \"0.4.999\"\nedition = \"2021\"\npublish = false\n",
            ),
            ("app/Cargo.toml", app_manifest),
            ("app/Cargo.lock", app_lock),
        ],
    );
    let baseline = commit_all(&repo, "chore: initialize workspace");
    for name in ["v0.1.0", "shim/v0.4.999", "app/v0.1.0"] {
        tag(&repo, name, baseline);
    }
    fs::create_dir_all(local.path().join("shim/src")).expect("create shim/src");
    fs::write(local.path().join("shim/src/lib.rs"), "pub fn f() {}\n").expect("write shim");
    commit_all(&repo, "feat: change the shim");

    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .env_remove("BUMP_TYPE")
        .env_remove("FIXED_VERSION")
        .args(["--no-commit", "--no-tag", "--no-push", "--no-fixed-version"])
        .output()
        .expect("run bumper");

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let read = |path: &str| fs::read_to_string(local.path().join(path)).expect("read file");

    assert!(
        stdout.contains("shim (0.4.999 -> 0.5.0, minor)"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("app ("),
        "app doesn't use the shim: {stdout}"
    );
    assert!(!stdout.contains("Cargo.lock"), "{stdout}");
    assert_eq!(read("app/Cargo.toml"), app_manifest);
    assert_eq!(read("app/Cargo.lock"), app_lock);
}

#[test]
fn gleam_manifest_path_dependencies_release_the_dependent_package() {
    let local = TempDir::new("gleam-manifest-local");
    let remote = TempDir::new("gleam-manifest-remote");
    let repo = Repository::init(local.path()).expect("init repository");
    Repository::init_bare(remote.path()).expect("init bare remote");
    repo.remote("origin", remote.path().to_str().expect("UTF-8 remote path"))
        .expect("add remote");
    fs::create_dir_all(local.path().join("library-erlang")).expect("create library");
    fs::create_dir_all(local.path().join("app")).expect("create app");
    fs::write(
        local.path().join("package.json"),
        "{\n  \"name\": \"root\",\n  \"version\": \"1.0.0\"\n}\n",
    )
    .expect("write root manifest");
    fs::write(
        local.path().join("library-erlang/gleam.toml"),
        "name = \"library\"\nversion = \"1.11.1\"\n",
    )
    .expect("write library gleam.toml");
    fs::write(
        local.path().join("app/gleam.toml"),
        "name = \"app\"\nversion = \"2.0.0\"\n\n[dependencies]\nlibrary = { path = \"../library-erlang\" }\n",
    )
    .expect("write app gleam.toml");
    let manifest = concat!(
        "packages = [\n",
        "  { name = \"gleam_stdlib\", version = \"1.11.1\", build_tools = [\"gleam\"], requirements = [], otp_app = \"gleam_stdlib\", source = \"hex\", outer_checksum = \"ABC\" },\n",
        "  { name = \"library\", version = \"1.11.1\", build_tools = [\"gleam\"], requirements = [\"gleam_stdlib\"], source = \"local\", path = \"../library-erlang\" },\n",
        "]\n",
        "\n",
        "[requirements]\n",
        "library = { path = \"../library-erlang\" }\n",
    );
    fs::write(local.path().join("app/manifest.toml"), manifest).expect("write app manifest.toml");
    // the manifest doesn't say that tested only tests against the library
    fs::create_dir_all(local.path().join("tested")).expect("create tested");
    fs::write(
        local.path().join("tested/gleam.toml"),
        "name = \"tested\"\nversion = \"3.0.0\"\n\n[dev-dependencies]\nlibrary = { path = \"../library-erlang\" }\n",
    )
    .expect("write tested gleam.toml");
    fs::write(local.path().join("tested/manifest.toml"), manifest)
        .expect("write tested manifest.toml");
    let baseline = commit_all(&repo, "chore: initialize workspace");
    tag(&repo, "v1.0.0", baseline);
    tag(&repo, "library-erlang/v1.11.1", baseline);
    tag(&repo, "app/v2.0.0", baseline);
    tag(&repo, "tested/v3.0.0", baseline);
    fs::write(local.path().join("library-erlang/README.md"), "library\n")
        .expect("write library readme");
    commit_all(&repo, "feat: add library readme");

    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .args(["--no-push"])
        .output()
        .expect("run bumper");

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout
            .contains("propagated from dependency library-erlang (library via app/manifest.toml)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("manifest.toml (library 1.11.1 -> 1.12.0)"),
        "{stdout}"
    );
    repo.revparse_single("refs/tags/library-erlang/v1.12.0")
        .expect("find library tag");
    repo.revparse_single("refs/tags/app/v2.0.1")
        .expect("find dependent app tag");
    let updated = manifest.replace(
        "{ name = \"library\", version = \"1.11.1\"",
        "{ name = \"library\", version = \"1.12.0\"",
    );
    assert_eq!(
        fs::read_to_string(local.path().join("app/manifest.toml")).expect("read app manifest"),
        updated
    );
    assert!(stdout.contains("tested: (skipped)"), "{stdout}");
    assert_eq!(
        fs::read_to_string(local.path().join("tested/manifest.toml"))
            .expect("read tested manifest"),
        updated
    );
    assert!(repo.revparse_single("refs/tags/tested/v3.0.1").is_err());
    assert!(
        repo.statuses(None)
            .expect("read statuses")
            .iter()
            .all(|entry| entry.status().is_empty()),
        "the bump commit includes every change"
    );
}

#[test]
fn gradle_project_dependencies_release_the_dependent_package() {
    let protovalidate = concat!(
        "version = \"1.14.1\"\n",
        "\n",
        "dependencies {\n",
        "    api(project(\":core\"))\n",
        "}\n",
    );
    let testkit = concat!(
        "version = \"2.0.0\"\n",
        "\n",
        "dependencies {\n",
        "    testImplementation(projects.core)\n",
        "}\n",
    );
    let (local, _remote, repo) = files_fixture(
        "gradle-project-dependencies",
        &[
            (
                "package.json",
                "{\n  \"name\": \"root\",\n  \"version\": \"1.0.0\"\n}\n",
            ),
            (
                "kotlin/settings.gradle.kts",
                "rootProject.name = \"trevrpc\"\ninclude(\"core\", \"protovalidate\", \"testkit\")\n",
            ),
            ("kotlin/build.gradle.kts", "version = \"1.14.1\"\n"),
            ("kotlin/core/build.gradle.kts", "dependencies {}\n"),
            ("kotlin/protovalidate/build.gradle.kts", protovalidate),
            ("kotlin/testkit/build.gradle.kts", testkit),
        ],
    );
    let baseline = commit_all(&repo, "chore: initialize build");
    tag(&repo, "v1.0.0", baseline);
    tag(&repo, "kotlin/v1.14.1", baseline);
    tag(&repo, "kotlin/protovalidate/v1.14.1", baseline);
    tag(&repo, "kotlin/testkit/v2.0.0", baseline);
    fs::create_dir_all(local.path().join("kotlin/core/src")).expect("create core sources");
    fs::write(
        local.path().join("kotlin/core/src/Core.kt"),
        "object Core\n",
    )
    .expect("write core source");
    commit_all(&repo, "feat: add core");

    let output = run_bumper(&local);

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(
            "propagated from dependency kotlin (project(\":core\") via kotlin/protovalidate/build.gradle.kts)"
        ),
        "{stdout}"
    );
    repo.revparse_single("refs/tags/kotlin/v1.15.0")
        .expect("find kotlin tag");
    repo.revparse_single("refs/tags/kotlin/protovalidate/v1.14.2")
        .expect("find dependent protovalidate tag");
    assert_eq!(
        fs::read_to_string(local.path().join("kotlin/protovalidate/build.gradle.kts"))
            .expect("read protovalidate build file"),
        protovalidate.replace("1.14.1", "1.14.2")
    );
    // a test dependency only reaches the dependent's own tests
    assert!(
        repo.revparse_single("refs/tags/kotlin/testkit/v2.0.1")
            .is_err()
    );
    assert_eq!(
        fs::read_to_string(local.path().join("kotlin/testkit/build.gradle.kts"))
            .expect("read testkit build file"),
        testkit
    );
}

#[test]
fn dotnet_project_references_release_the_dependent_package() {
    // Visual Studio writes a byte order mark and CRLF line endings
    let app = concat!(
        "\u{feff}<Project Sdk=\"Microsoft.NET.Sdk\">\r\n",
        "  <PropertyGroup>\r\n",
        "    <Version>3.1.0</Version>\r\n",
        "    <FileVersion>3.1.0.0</FileVersion>\r\n",
        "  </PropertyGroup>\r\n",
        "  <ItemGroup>\r\n",
        "    <PackageReference Include=\"Other\" Version=\"3.1.0\" />\r\n",
        "    <ProjectReference Include=\"..\\..\\lib\\Core\\Core.csproj\" />\r\n",
        "  </ItemGroup>\r\n",
        "</Project>\r\n",
    );
    let tests = concat!(
        "<Project Sdk=\"Microsoft.NET.Sdk\">\n",
        "  <PropertyGroup>\n",
        "    <Version>2.0.0</Version>\n",
        "    <IsTestProject>true</IsTestProject>\n",
        "  </PropertyGroup>\n",
        "  <ItemGroup>\n",
        "    <ProjectReference Include=\"../../lib/Core/Core.csproj\" />\n",
        "  </ItemGroup>\n",
        "</Project>\n",
    );
    let props = "<Project>\n  <PropertyGroup>\n    <VersionPrefix>1.4.0</VersionPrefix>\n  </PropertyGroup>\n</Project>\n";
    let (local, _remote, repo) = files_fixture(
        "dotnet-project-references",
        &[
            ("lib/Directory.Build.props", props),
            (
                "lib/Core/Core.csproj",
                "<Project Sdk=\"Microsoft.NET.Sdk\" />\n",
            ),
            ("src/App/App.csproj", app),
            ("tests/Suite/Suite.fsproj", tests),
        ],
    );
    let baseline = commit_all(&repo, "chore: initialize solution");
    tag(&repo, "v1.0.0", baseline);
    fs::write(
        local.path().join("lib/Core/Core.cs"),
        "public class Core;\n",
    )
    .expect("write core source");
    commit_all(&repo, "feat: add core");

    let output = run_bumper(&local);

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    for expected in [
        "Directory.Build.props (1.4.0 -> 1.5.0)",
        "propagated from dependency lib (Core via src/App/App.csproj)",
        "App.csproj (3.1.0 -> 3.1.1)",
    ] {
        assert!(stdout.contains(expected), "{expected}:\n{stdout}");
    }
    repo.revparse_single("refs/tags/lib/v1.5.0")
        .expect("find library tag");
    repo.revparse_single("refs/tags/src/App/v3.1.1")
        .expect("find dependent application tag");
    let read = |path: &str| fs::read_to_string(local.path().join(path)).expect("read project");
    assert_eq!(
        read("lib/Directory.Build.props"),
        props.replace("1.4.0", "1.5.0")
    );
    assert_eq!(
        read("src/App/App.csproj"),
        app.replace("Version>3.1.0", "Version>3.1.1")
    );
    // a test project has no users that need the new version
    assert!(
        repo.revparse_single("refs/tags/tests/Suite/v2.0.1")
            .is_err()
    );
    assert_eq!(read("tests/Suite/Suite.fsproj"), tests);
    assert!(repo.statuses(None).expect("read status").is_empty());
}

#[test]
fn untagged_dotnet_packages_never_move_below_their_version() {
    let project = |version: &str| {
        format!(
            "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup>\n    <Version>{version}</Version>\n  </PropertyGroup>\n</Project>\n"
        )
    };
    let (local, _remote, repo) = files_fixture(
        "dotnet-short-versions",
        &[
            ("src/Short/Short.csproj", &project("2.5")),
            ("src/Next/Next.csproj", &project("2.0.0-rc.1")),
        ],
    );
    let baseline = commit_all(&repo, "chore: initialize solution");
    tag(&repo, "v1.0.0", baseline);
    for name in ["Short", "Next"] {
        fs::write(
            local.path().join(format!("src/{name}/{name}.cs")),
            "public class Program;\n",
        )
        .expect("write source");
    }
    commit_all(&repo, "fix: add programs");

    let output = run_bumper(&local);

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    for (name, version) in [("Short", "2.5.1"), ("Next", "2.0.1")] {
        repo.revparse_single(&format!("refs/tags/src/{name}/v{version}"))
            .expect("find package tag");
        assert_eq!(
            fs::read_to_string(local.path().join(format!("src/{name}/{name}.csproj")))
                .expect("read project"),
            project(version)
        );
    }
}

#[test]
fn gradle_coordinates_follow_included_builds_requirements_and_lockfiles() {
    let pinned = "version = \"4.0.0\"\n\ndependencies {\n    implementation(\"com.example:core:1.4.0!!\")\n}\n";
    let consumer = concat!(
        "version = \"3.0.0\"\n",
        "\n",
        "dependencies {\n",
        "    api(libs.library.core)\n",
        "    testImplementation(\"com.example:core:1.4.0!!\")\n",
        "}\n",
    );
    let catalog = "[versions]\nlibrary = \"1.4.0\"\n\n[libraries]\nlibrary-core = { module = \"com.example:core\", version.ref = \"library\" }\n";
    let lockfile = "com.example:core:1.4.0=compileClasspath,runtimeClasspath\nempty=\n";
    let (local, _remote, repo) = files_fixture(
        "gradle-coordinates",
        &[
            (
                "package.json",
                "{\n  \"name\": \"root\",\n  \"version\": \"1.0.0\"\n}\n",
            ),
            (
                "library/settings.gradle.kts",
                "rootProject.name = \"library\"\ninclude(\"core\")\n",
            ),
            (
                "library/build.gradle.kts",
                "version = \"1.4.0\"\n\nallprojects {\n    group = \"com.example\"\n}\n",
            ),
            ("library/core/build.gradle.kts", "dependencies {}\n"),
            (
                "app/settings.gradle.kts",
                "rootProject.name = \"app\"\nincludeBuild(\"../library\")\n",
            ),
            (
                "app/build.gradle.kts",
                "version = \"2.0.0\"\n\ndependencies {\n    implementation(\"com.example:core\")\n}\n",
            ),
            ("pinned/build.gradle.kts", pinned),
            ("pinned/gradle.lockfile", lockfile),
            ("consumer/build.gradle.kts", consumer),
            ("consumer/gradle/libs.versions.toml", catalog),
            ("consumer/gradle.lockfile", lockfile),
        ],
    );
    let baseline = commit_all(&repo, "chore: initialize builds");
    for name in [
        "v1.0.0",
        "library/v1.4.0",
        "app/v2.0.0",
        "pinned/v4.0.0",
        "consumer/v3.0.0",
    ] {
        tag(&repo, name, baseline);
    }
    fs::create_dir_all(local.path().join("library/core/src")).expect("create core sources");
    fs::write(
        local.path().join("library/core/src/Core.kt"),
        "object Core\n",
    )
    .expect("write core source");
    commit_all(&repo, "feat: add core");

    let output = run_bumper(&local);

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    repo.revparse_single("refs/tags/library/v1.5.0")
        .expect("find library tag");
    // the included build substitutes the dependency with its project
    assert!(
        stdout.contains(
            "propagated from dependency library (com.example:core via app/build.gradle.kts)"
        ),
        "{stdout}"
    );
    repo.revparse_single("refs/tags/app/v2.0.1")
        .expect("find dependent app tag");
    // a strict version no longer accepts the new version
    assert!(
        stdout.contains(
            "propagated from dependency library (com.example:core via pinned/build.gradle.kts)"
        ),
        "{stdout}"
    );
    repo.revparse_single("refs/tags/pinned/v4.0.1")
        .expect("find dependent pinned tag");
    assert_eq!(
        fs::read_to_string(local.path().join("pinned/build.gradle.kts"))
            .expect("read pinned build file"),
        pinned
            .replace("4.0.0", "4.0.1")
            .replace("core:1.4.0!!", "core:1.5.0!!")
    );
    let updated_lockfile = lockfile.replace("1.4.0", "1.5.0");
    assert_eq!(
        fs::read_to_string(local.path().join("pinned/gradle.lockfile"))
            .expect("read pinned lockfile"),
        updated_lockfile
    );
    // a test dependency and a lockfile change without releasing the consumer, and the catalog's
    // version still accepts the new version
    assert!(stdout.contains("consumer: (skipped)"), "{stdout}");
    assert!(repo.revparse_single("refs/tags/consumer/v3.0.1").is_err());
    assert_eq!(
        fs::read_to_string(local.path().join("consumer/build.gradle.kts"))
            .expect("read consumer build file"),
        consumer.replace("core:1.4.0!!", "core:1.5.0!!")
    );
    assert_eq!(
        fs::read_to_string(local.path().join("consumer/gradle/libs.versions.toml"))
            .expect("read consumer catalog"),
        catalog
    );
    assert_eq!(
        fs::read_to_string(local.path().join("consumer/gradle.lockfile"))
            .expect("read consumer lockfile"),
        updated_lockfile
    );
    assert!(
        repo.statuses(None)
            .expect("read statuses")
            .iter()
            .all(|entry| entry.status().is_empty()),
        "the bump commit includes every change"
    );
}

#[test]
fn rejecting_ranges_shift_to_the_new_version_or_warn() {
    let manifest = |name: &str, version: &str, range: &str| {
        format!(
            "{{\n  \"name\": \"{name}\",\n  \"version\": \"{version}\",\n  \"dependencies\": {{\n    \"library\": \"{range}\"\n  }}\n}}\n"
        )
    };
    let tilde = manifest("tilde", "2.0.0", "~1.4");
    let window = manifest("window", "3.0.0", ">=1.4.0 <1.5");
    let stale = manifest("stale", "4.0.0", "1.3.0");
    let (local, _remote, repo) = files_fixture(
        "rejecting-ranges",
        &[
            (
                "package.json",
                "{\n  \"name\": \"root\",\n  \"version\": \"1.0.0\"\n}\n",
            ),
            (
                "packages/library/package.json",
                "{\n  \"name\": \"library\",\n  \"version\": \"1.4.2\"\n}\n",
            ),
            ("packages/tilde/package.json", &tilde),
            ("packages/window/package.json", &window),
            ("packages/stale/package.json", &stale),
        ],
    );
    let baseline = commit_all(&repo, "chore: initialize packages");
    for name in [
        "v1.0.0",
        "packages/library/v1.4.2",
        "packages/tilde/v2.0.0",
        "packages/window/v3.0.0",
        "packages/stale/v4.0.0",
    ] {
        tag(&repo, name, baseline);
    }
    fs::write(local.path().join("packages/library/README.md"), "library\n")
        .expect("write library readme");
    commit_all(&repo, "feat: add library readme");

    let output = run_bumper(&local);

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    repo.revparse_single("refs/tags/packages/library/v1.5.0")
        .expect("find library tag");
    // a range that no longer accepts the new version shifts to its line
    repo.revparse_single("refs/tags/packages/tilde/v2.0.1")
        .expect("find tilde tag");
    assert_eq!(
        fs::read_to_string(local.path().join("packages/tilde/package.json"))
            .expect("read tilde manifest"),
        manifest("tilde", "2.0.1", "~1.5")
    );
    repo.revparse_single("refs/tags/packages/window/v3.0.1")
        .expect("find window tag");
    assert_eq!(
        fs::read_to_string(local.path().join("packages/window/package.json"))
            .expect("read window manifest"),
        manifest("window", "3.0.1", ">=1.5.0 <1.6")
    );
    // a requirement that can't be updated stays, with a warning
    assert!(
        stdout.contains(
            "warning: packages/stale/package.json requires library 1.3.0, which doesn't accept 1.5.0, and bumper can't update it"
        ),
        "{stdout}"
    );
    assert!(
        repo.revparse_single("refs/tags/packages/stale/v4.0.1")
            .is_err()
    );
    assert_eq!(
        fs::read_to_string(local.path().join("packages/stale/package.json"))
            .expect("read stale manifest"),
        stale
    );
}

#[test]
fn npm_dependents_only_release_when_their_range_rejects_the_new_version() {
    let library = |range: &str| format!(",\n  \"dependencies\": {{\"library\": \"{range}\"}}");
    let manifest = |name: &str, version: &str, dependencies: &str| {
        format!("{{\n  \"name\": \"{name}\",\n  \"version\": \"{version}\"{dependencies}\n}}\n")
    };
    let caret_manifest = manifest(
        "caret",
        "1.13.1",
        ",\n  \"peerDependencies\": {\"library\": \"^1.14.0\"}",
    );
    let caret_lock = concat!(
        "{\n",
        "  \"name\": \"caret\",\n",
        "  \"lockfileVersion\": 3,\n",
        "  \"packages\": {\n",
        "    \"\": {\n",
        "      \"name\": \"caret\",\n",
        "      \"version\": \"1.13.1\",\n",
        "      \"peerDependencies\": {\"library\": \"^1.14.0\"}\n",
        "    },\n",
        "    \"node_modules/library\": {\n",
        "      \"version\": \"1.14.0\"\n",
        "    }\n",
        "  }\n",
        "}\n",
    );
    // tested against the library next to it, which its users get through the peer range
    let linked_manifest = manifest(
        "linked",
        "1.13.1",
        ",\n  \"devDependencies\": {\"library\": \"file:../library\"},\n  \"peerDependencies\": {\"library\": \"^1.14.0\"}",
    );
    let linked_lock = concat!(
        "{\n",
        "  \"name\": \"linked\",\n",
        "  \"lockfileVersion\": 3,\n",
        "  \"packages\": {\n",
        "    \"\": {\n",
        "      \"name\": \"linked\",\n",
        "      \"version\": \"1.13.1\",\n",
        "      \"devDependencies\": {\"library\": \"file:../library\"},\n",
        "      \"peerDependencies\": {\"library\": \"^1.14.0\"}\n",
        "    },\n",
        "    \"../library\": {\n",
        "      \"name\": \"library\",\n",
        "      \"version\": \"1.14.0\",\n",
        "      \"dev\": true\n",
        "    },\n",
        "    \"node_modules/library\": {\n",
        "      \"resolved\": \"../library\",\n",
        "      \"link\": true\n",
        "    }\n",
        "  }\n",
        "}\n",
    );
    let (local, _remote, repo) = files_fixture(
        "npm-ranges",
        &[
            ("package.json", &manifest("root", "1.0.0", "")),
            ("linked/package.json", &linked_manifest),
            ("linked/package-lock.json", linked_lock),
            (
                "bumper.toml",
                "[groups.pair]\npackages = [\"exact\", \"grouped\"]\n",
            ),
            ("library/package.json", &manifest("library", "1.14.0", "")),
            ("caret/package.json", &caret_manifest),
            ("caret/package-lock.json", caret_lock),
            (
                "exact/package.json",
                &manifest("exact", "1.0.0", &library("1.14.0")),
            ),
            (
                "grouped/package.json",
                &manifest("grouped", "1.0.0", &library("^1.14.0")),
            ),
            (
                "busy/package.json",
                &manifest("busy", "2.0.0", &library("^1.14.0")),
            ),
        ],
    );
    let baseline = commit_all(&repo, "chore: initialize workspace");
    for name in [
        "v1.0.0",
        "library/v1.14.0",
        "caret/v1.13.1",
        "linked/v1.13.1",
        "exact/v1.0.0",
        "grouped/v1.0.0",
        "busy/v2.0.0",
    ] {
        tag(&repo, name, baseline);
    }
    fs::write(local.path().join("library/index.js"), "library\n").expect("write library");
    commit_all(&repo, "fix(library): repair");
    fs::write(local.path().join("busy/index.js"), "busy\n").expect("write busy");
    commit_all(&repo, "fix(busy): repair");

    let output = run_bumper(&local);

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let read = |path: &str| fs::read_to_string(local.path().join(path)).expect("read file");

    // `^1.14.0` already accepts 1.14.1, so caret doesn't release and keeps its range, but its
    // lock takes the version it now resolves
    assert!(stdout.contains("caret: (skipped)"), "{stdout}");
    assert_eq!(read("caret/package.json"), caret_manifest);
    assert_eq!(
        read("caret/package-lock.json"),
        caret_lock.replace("\"version\": \"1.14.0\"", "\"version\": \"1.14.1\"")
    );
    assert!(repo.revparse_single("refs/tags/caret/v1.13.2").is_err());

    // a dev dependency on the library's directory doesn't reach linked's users, so only its
    // peer range decides
    assert!(stdout.contains("linked: (skipped)"), "{stdout}");
    assert_eq!(read("linked/package.json"), linked_manifest);
    assert_eq!(
        read("linked/package-lock.json"),
        linked_lock.replace("\"version\": \"1.14.0\"", "\"version\": \"1.14.1\"")
    );
    assert!(repo.revparse_single("refs/tags/linked/v1.13.2").is_err());

    // an exact version doesn't accept 1.14.1
    assert!(
        stdout.contains("propagated from dependency library (library via exact/package.json)"),
        "{stdout}"
    );
    assert!(read("exact/package.json").contains("\"library\": \"1.14.1\""));

    // grouped and busy release anyway, so their ranges rise without explaining their releases
    assert!(
        stdout.contains("grouped (1.0.0 -> 1.0.1, patch)"),
        "{stdout}"
    );
    assert!(read("grouped/package.json").contains("\"library\": \"^1.14.1\""));
    assert!(stdout.contains("busy (2.0.0 -> 2.0.1, patch)"), "{stdout}");
    assert!(read("busy/package.json").contains("\"library\": \"^1.14.1\""));
    for dependent in ["grouped", "busy"] {
        assert!(
            !stdout.contains(&format!("library via {dependent}/package.json")),
            "{stdout}"
        );
    }

    for name in [
        "v1.0.1",
        "library/v1.14.1",
        "exact/v1.0.1",
        "grouped/v1.0.1",
        "busy/v2.0.1",
    ] {
        repo.revparse_single(&format!("refs/tags/{name}"))
            .unwrap_or_else(|_| panic!("find {name}"));
    }
    assert!(repo.statuses(None).expect("read status").is_empty());
}

#[test]
fn cargo_dependents_only_release_when_their_requirement_rejects_the_new_version() {
    let lock = |name: &str| {
        format!(
            "version = 4\n\n[[package]]\nname = \"{name}\"\nversion = \"2.0.0\"\ndependencies = [\n \"library\",\n]\n\n[[package]]\nname = \"library\"\nversion = \"1.14.0\"\n"
        )
    };
    let caret_manifest = "[package]\nname = \"caret\"\nversion = \"2.0.0\"\n\n[dependencies]\nlibrary = { version = \"1.14.0\", path = \"../library\" }\n";
    let tested_manifest = "[package]\nname = \"tested\"\nversion = \"2.0.0\"\n\n[dev-dependencies]\nlibrary = { path = \"../library\" }\n";
    let (local, _remote, repo) = files_fixture(
        "cargo-requirements",
        &[
            (
                "package.json",
                "{\n  \"name\": \"root\",\n  \"version\": \"1.0.0\"\n}\n",
            ),
            (
                "library/Cargo.toml",
                "[package]\nname = \"library\"\nversion = \"1.14.0\"\n",
            ),
            ("caret/Cargo.toml", caret_manifest),
            ("caret/Cargo.lock", &lock("caret")),
            (
                "app/Cargo.toml",
                "[package]\nname = \"app\"\nversion = \"2.0.0\"\n\n[dependencies]\nlibrary = { path = \"../library\" }\n",
            ),
            ("app/Cargo.lock", &lock("app")),
            ("tested/Cargo.toml", tested_manifest),
            ("tested/Cargo.lock", &lock("tested")),
        ],
    );
    let baseline = commit_all(&repo, "chore: initialize workspace");
    for name in [
        "v1.0.0",
        "library/v1.14.0",
        "caret/v2.0.0",
        "app/v2.0.0",
        "tested/v2.0.0",
    ] {
        tag(&repo, name, baseline);
    }
    fs::write(local.path().join("library/lib.rs"), "pub fn f() {}\n").expect("write library");
    commit_all(&repo, "fix(library): repair");

    let output = run_bumper(&local);

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let read = |path: &str| fs::read_to_string(local.path().join(path)).expect("read file");
    let updated = |name: &str| {
        lock(name).replace(
            "name = \"library\"\nversion = \"1.14.0\"",
            "name = \"library\"\nversion = \"1.14.1\"",
        )
    };

    // `1.14.0` is `^1.14.0` in Cargo, so caret keeps it, and only its lock changes
    assert!(stdout.contains("caret: (skipped)"), "{stdout}");
    assert_eq!(read("caret/Cargo.toml"), caret_manifest);
    assert_eq!(read("caret/Cargo.lock"), updated("caret"));
    assert!(repo.revparse_single("refs/tags/caret/v2.0.1").is_err());

    // `cargo publish` removes a dev dependency without a version, so tested only tests
    // against the library's directory
    assert!(stdout.contains("tested: (skipped)"), "{stdout}");
    assert_eq!(read("tested/Cargo.toml"), tested_manifest);
    assert_eq!(read("tested/Cargo.lock"), updated("tested"));
    assert!(repo.revparse_single("refs/tags/tested/v2.0.1").is_err());

    // app builds against the library's directory, with no requirement that accepts it
    assert!(
        stdout.contains("propagated from dependency library (library via app/Cargo.lock)"),
        "{stdout}"
    );
    assert_eq!(
        read("app/Cargo.lock"),
        updated("app").replace("version = \"2.0.0\"", "version = \"2.0.1\"")
    );
    repo.revparse_single("refs/tags/app/v2.0.1")
        .expect("find app tag");
    assert!(repo.statuses(None).expect("read status").is_empty());
}

#[test]
fn explicit_file_is_added_to_discovered_package_targets() {
    let local = TempDir::new("pathless-packages-local");
    let remote = TempDir::new("pathless-packages-remote");
    let repo = Repository::init(local.path()).expect("init repository");
    Repository::init_bare(remote.path()).expect("init bare remote");
    repo.remote("origin", remote.path().to_str().expect("UTF-8 remote path"))
        .expect("add remote");
    fs::create_dir_all(local.path().join("packages/library/plugin"))
        .expect("create nested library package");
    fs::create_dir_all(local.path().join("packages/app")).expect("create app package");
    fs::create_dir_all(local.path().join("packages/idle")).expect("create idle package");
    fs::write(
        local.path().join("package.json"),
        "{\n  \"name\": \"root\",\n  \"version\": \"1.0.0\"\n}\n",
    )
    .expect("write root manifest");
    fs::write(
        local.path().join("packages/library/package.json"),
        "{\n  \"name\": \"library\",\n  \"version\": \"2.0.0\"\n}\n",
    )
    .expect("write library manifest");
    fs::write(
        local.path().join("packages/library/README.md"),
        "library v2.0.0\n",
    )
    .expect("write library readme");
    fs::write(
        local.path().join("packages/library/plugin/Cargo.toml"),
        "[package]\nname = \"plugin\"\nversion = \"3.0.0\"\n",
    )
    .expect("write plugin manifest");
    fs::write(
        local.path().join("packages/library/plugin/README.md"),
        "plugin v3.0.0\n",
    )
    .expect("write plugin readme");
    fs::write(
        local.path().join("packages/library/plugin/version.txt"),
        "plugin version 3.0.0\n",
    )
    .expect("write explicit version file");
    fs::write(
        local.path().join("packages/app/package.json"),
        "{\n  \"name\": \"app\",\n  \"version\": \"4.0.0\",\n  \"dependencies\": {\"library\": \"2.0.0\"}\n}\n",
    )
    .expect("write app manifest");
    fs::write(
        local.path().join("packages/idle/package.json"),
        "{\n  \"name\": \"idle\",\n  \"version\": \"5.0.0\"\n}\n",
    )
    .expect("write idle manifest");
    let baseline = commit_all(&repo, "chore: initialize workspace");
    tag(&repo, "v1.0.0", baseline);
    tag(&repo, "packages/library/v2.0.0", baseline);
    tag(&repo, "packages/library/plugin/v3.0.0", baseline);
    tag(&repo, "packages/app/v4.0.0", baseline);
    tag(&repo, "packages/idle/v5.0.0", baseline);
    fs::write(
        local.path().join("packages/library/README.md"),
        "updated library v2.0.0\n",
    )
    .expect("update library readme");
    fs::write(
        local.path().join("packages/library/plugin/README.md"),
        "updated plugin v3.0.0\n",
    )
    .expect("update plugin readme");
    commit_all(&repo, "fix: update library packages");

    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .args([
            "--no-push",
            "packages/library/plugin/version.txt",
            "./packages/library/plugin/version.txt",
        ])
        .output()
        .expect("run bumper");

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("packages/idle: (skipped)"));
    assert!(!stdout.contains("packages/app: (skipped)"));
    assert!(!stdout.contains('\x1b'));
    repo.revparse_single("refs/tags/packages/library/v2.0.1")
        .expect("find library tag");
    repo.revparse_single("refs/tags/packages/library/plugin/v3.0.1")
        .expect("find nested plugin tag");
    repo.revparse_single("refs/tags/packages/app/v4.0.1")
        .expect("find dependent app tag");
    repo.revparse_single("refs/tags/v1.0.1")
        .expect("find propagated root tag");
    let app = fs::read_to_string(local.path().join("packages/app/package.json"))
        .expect("read app manifest");
    assert!(app.contains("\"version\": \"4.0.1\""));
    assert!(app.contains("\"library\": \"2.0.1\""));
    assert_eq!(
        fs::read_to_string(local.path().join("packages/library/README.md"))
            .expect("read library readme"),
        "updated library v2.0.1\n"
    );
    assert_eq!(
        fs::read_to_string(local.path().join("packages/library/plugin/README.md"))
            .expect("read plugin readme"),
        "updated plugin v3.0.1\n"
    );
    assert_eq!(
        fs::read_to_string(local.path().join("packages/library/plugin/version.txt"))
            .expect("read explicit version file"),
        "plugin version 3.0.1\n"
    );
    assert!(repo.statuses(None).expect("read status").is_empty());
}

#[test]
fn explicit_parent_file_is_additive_to_nested_package_detection() {
    let local = TempDir::new("unselected-child-local");
    let remote = TempDir::new("unselected-child-remote");
    let repo = Repository::init(local.path()).expect("init repository");
    Repository::init_bare(remote.path()).expect("init bare remote");
    repo.remote("origin", remote.path().to_str().expect("UTF-8 remote path"))
        .expect("add remote");
    fs::create_dir_all(local.path().join("packages/parent/plugins/cache"))
        .expect("create nested package");
    fs::write(
        local.path().join("package.json"),
        "{\n  \"name\": \"root\",\n  \"version\": \"1.0.0\"\n}\n",
    )
    .expect("write root manifest");
    fs::write(
        local.path().join("packages/parent/package.json"),
        "{\n  \"name\": \"parent\",\n  \"version\": \"2.0.0\"\n}\n",
    )
    .expect("write parent manifest");
    fs::write(
        local.path().join("packages/parent/README.md"),
        "parent v2.0.0\n",
    )
    .expect("write parent readme");
    fs::write(
        local
            .path()
            .join("packages/parent/plugins/cache/package.json"),
        "{\n  \"name\": \"cache\",\n  \"version\": \"3.0.0\"\n}\n",
    )
    .expect("write cache manifest");
    fs::write(
        local.path().join("packages/parent/plugins/cache/README.md"),
        "cache v3.0.0\n",
    )
    .expect("write cache readme");
    let baseline = commit_all(&repo, "chore: initialize packages");
    tag(&repo, "v1.0.0", baseline);
    tag(&repo, "packages/parent/v2.0.0", baseline);
    fs::write(
        local.path().join("packages/parent/plugins/cache/README.md"),
        "new cache feature v3.0.0\n",
    )
    .expect("update cache readme");
    commit_all(&repo, "feat: add cache feature");
    let before = repo.head().expect("read HEAD").target();

    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .args(["--no-push", "packages/parent/README.md"])
        .output()
        .expect("run bumper");

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("packages/parent: (skipped)"));
    assert!(
        stdout.contains("propagated from child packages/parent/plugins/cache"),
        "{stdout}"
    );
    assert!(
        stdout.contains("propagated from child packages/parent"),
        "{stdout}"
    );
    repo.revparse_single("refs/tags/packages/parent/plugins/cache/v3.1.0")
        .expect("find nested cache tag");
    repo.revparse_single("refs/tags/packages/parent/v2.0.1")
        .expect("find parent tag");
    repo.revparse_single("refs/tags/v1.0.1")
        .expect("find root tag");
    assert_ne!(repo.head().expect("read HEAD").target(), before);
    assert_eq!(
        fs::read_to_string(local.path().join("packages/parent/README.md"))
            .expect("read parent readme"),
        "parent v2.0.1\n"
    );
}

#[test]
fn untagged_dependent_uses_manifest_version() {
    let local = TempDir::new("missing-dependent-tag-local");
    let remote = TempDir::new("missing-dependent-tag-remote");
    let repo = Repository::init(local.path()).expect("init repository");
    Repository::init_bare(remote.path()).expect("init bare remote");
    repo.remote("origin", remote.path().to_str().expect("UTF-8 remote path"))
        .expect("add remote");
    fs::create_dir_all(local.path().join("packages/library")).expect("create library");
    fs::create_dir_all(local.path().join("packages/app")).expect("create app");
    fs::write(
        local.path().join("package.json"),
        "{\n  \"name\": \"root\",\n  \"version\": \"1.0.0\"\n}\n",
    )
    .expect("write root manifest");
    fs::write(
        local.path().join("packages/library/package.json"),
        "{\n  \"name\": \"library\",\n  \"version\": \"2.0.0\"\n}\n",
    )
    .expect("write library manifest");
    fs::write(
        local.path().join("packages/library/README.md"),
        "library v2.0.0\n",
    )
    .expect("write library readme");
    let app_path = local.path().join("packages/app/package.json");
    let app_source = "{\n  \"name\": \"app\",\n  \"version\": \"3.0.0\",\n  \"dependencies\": {\"library\": \"2.0.0\"}\n}\n";
    fs::write(&app_path, app_source).expect("write app manifest");
    let baseline = commit_all(&repo, "chore: initialize workspace");
    tag(&repo, "v1.0.0", baseline);
    tag(&repo, "packages/library/v2.0.0", baseline);
    fs::write(
        local.path().join("packages/library/README.md"),
        "updated library v2.0.0\n",
    )
    .expect("update library readme");
    commit_all(&repo, "fix: update library");
    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .args(["--no-push", "packages/library/README.md"])
        .output()
        .expect("run bumper");

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(
            "propagated from dependency packages/library (library via packages/app/package.json)"
        ),
        "{stdout}"
    );
    assert!(
        fs::read_to_string(local.path().join("packages/library/package.json"))
            .expect("read library manifest")
            .contains("\"version\": \"2.0.1\"")
    );
    let app = fs::read_to_string(&app_path).expect("read app manifest");
    assert!(app.contains("\"version\": \"3.0.1\""));
    assert!(
        app.contains("\"library\": \"2.0.1\""),
        "dependency was not updated: {app}"
    );
    assert!(repo.statuses(None).expect("read status").is_empty());
    repo.revparse_single("refs/tags/v1.0.1")
        .expect("find propagated root tag");
    repo.revparse_single("refs/tags/packages/library/v2.0.1")
        .expect("find library tag");
    repo.revparse_single("refs/tags/packages/app/v3.0.1")
        .expect("find dependent tag");
}

#[test]
fn dependency_propagation_tree_shows_each_immediate_hop() {
    let local = TempDir::new("dependency-chain-local");
    let remote = TempDir::new("dependency-chain-remote");
    let repo = Repository::init(local.path()).expect("init repository");
    Repository::init_bare(remote.path()).expect("init bare remote");
    repo.remote("origin", remote.path().to_str().expect("UTF-8 remote path"))
        .expect("add remote");
    for package in ["library", "app", "cli"] {
        fs::create_dir_all(local.path().join(format!("packages/{package}")))
            .expect("create package");
    }
    fs::write(
        local.path().join("package.json"),
        "{\n  \"name\": \"root\",\n  \"version\": \"1.0.0\"\n}\n",
    )
    .expect("write root manifest");
    fs::write(
        local.path().join("packages/library/package.json"),
        "{\n  \"name\": \"library\",\n  \"version\": \"2.0.0\"\n}\n",
    )
    .expect("write library manifest");
    fs::write(
        local.path().join("packages/library/README.md"),
        "library v2.0.0\n",
    )
    .expect("write library readme");
    fs::write(
        local.path().join("packages/app/package.json"),
        "{\n  \"name\": \"app\",\n  \"version\": \"3.0.0\",\n  \"dependencies\": {\"library\": \"2.0.0\"}\n}\n",
    )
    .expect("write app manifest");
    fs::write(
        local.path().join("packages/cli/package.json"),
        "{\n  \"name\": \"cli\",\n  \"version\": \"4.0.0\",\n  \"dependencies\": {\"app\": \"3.0.0\"}\n}\n",
    )
    .expect("write cli manifest");
    let baseline = commit_all(&repo, "chore: initialize dependency chain");
    tag(&repo, "v1.0.0", baseline);
    tag(&repo, "packages/library/v2.0.0", baseline);
    tag(&repo, "packages/app/v3.0.0", baseline);
    tag(&repo, "packages/cli/v4.0.0", baseline);
    fs::write(
        local.path().join("packages/library/README.md"),
        "updated library v2.0.0\n",
    )
    .expect("update library readme");
    commit_all(&repo, "fix: update library");

    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .args(["--no-push"])
        .output()
        .expect("run bumper");

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(
            "propagated from dependency packages/library (library via packages/app/package.json)"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "propagated from dependency packages/app (app via packages/cli/package.json)"
        ),
        "{stdout}"
    );
    assert!(
        !stdout.contains(
            "propagated from dependency packages/library (library via packages/cli/package.json)"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains("package.json (4.0.0 -> 4.0.1; app 3.0.0 -> 3.0.1)"),
        "{stdout}"
    );

    for tag_name in [
        "v1.0.1",
        "packages/library/v2.0.1",
        "packages/app/v3.0.1",
        "packages/cli/v4.0.1",
    ] {
        repo.revparse_single(&format!("refs/tags/{tag_name}"))
            .unwrap_or_else(|_| panic!("find {tag_name}"));
    }
    let app = fs::read_to_string(local.path().join("packages/app/package.json"))
        .expect("read app manifest");
    assert!(app.contains("\"version\": \"3.0.1\""));
    assert!(app.contains("\"library\": \"2.0.1\""));
    let cli = fs::read_to_string(local.path().join("packages/cli/package.json"))
        .expect("read cli manifest");
    assert!(cli.contains("\"version\": \"4.0.1\""));
    assert!(cli.contains("\"app\": \"3.0.1\""));
    assert!(repo.statuses(None).expect("read status").is_empty());
}

fn unversioned_fixture(name: &str) -> (TempDir, TempDir, Repository) {
    let local = TempDir::new(&format!("{name}-local"));
    let remote = TempDir::new(&format!("{name}-remote"));
    let repo = Repository::init(local.path()).expect("init repository");
    Repository::init_bare(remote.path()).expect("init bare remote");
    repo.remote("origin", remote.path().to_str().expect("UTF-8 remote path"))
        .expect("add remote");
    fs::create_dir_all(local.path().join("packages/library")).expect("create library");
    fs::create_dir_all(local.path().join("packages/web")).expect("create web");
    fs::write(
        local.path().join("package.json"),
        "{\n  \"name\": \"root\",\n  \"version\": \"1.0.0\"\n}\n",
    )
    .expect("write root manifest");
    fs::write(
        local.path().join("packages/library/package.json"),
        "{\n  \"name\": \"library\",\n  \"version\": \"1.0.0\"\n}\n",
    )
    .expect("write library manifest");
    fs::write(
        local.path().join("packages/web/package.json"),
        "{\n  \"name\": \"web\",\n  \"version\": \"0.0.0\",\n  \"dependencies\": {\"library\": \"1.0.0\"}\n}\n",
    )
    .expect("write web manifest");
    let baseline = commit_all(&repo, "chore: initialize workspace");
    tag(&repo, "v1.0.0", baseline);
    tag(&repo, "packages/library/v1.0.0", baseline);
    fs::write(local.path().join("packages/library/index.js"), "library\n")
        .expect("write library source");
    fs::write(local.path().join("packages/web/index.js"), "web\n").expect("write web source");
    commit_all(&repo, "feat: add sources");
    (local, remote, repo)
}

fn run_unversioned(local: &TempDir, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .env_remove("FORCE")
        .env_remove("FORCE_PACKAGES")
        .env_remove("FIXED_VERSION")
        .args(["--no-push"])
        .args(args)
        .output()
        .expect("run bumper");
    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn untagged_zero_version_package_is_skipped_but_keeps_dependencies_current() {
    for (name, args) in [
        ("unversioned-default", &[][..]),
        ("unversioned-force", &["--force"][..]),
        ("unversioned-fixed", &["--fixed-version"][..]),
    ] {
        let (local, _remote, repo) = unversioned_fixture(name);
        let stdout = run_unversioned(&local, args);

        assert!(
            stdout.contains("packages/web: (skipped, unversioned 0.0.0)"),
            "{name}: {stdout}"
        );
        assert!(
            stdout.contains("library (1.0.0 -> 1.1.0, minor)"),
            "{name}: {stdout}"
        );
        let web = fs::read_to_string(local.path().join("packages/web/package.json"))
            .expect("read web manifest");
        assert!(web.contains("\"version\": \"0.0.0\""), "{name}: {web}");
        assert!(web.contains("\"library\": \"1.1.0\""), "{name}: {web}");
        assert!(
            repo.find_reference("refs/tags/packages/web/v0.0.1")
                .is_err()
                && repo
                    .find_reference("refs/tags/packages/web/v1.1.0")
                    .is_err(),
            "{name}: web was tagged"
        );
        assert!(repo.statuses(None).expect("read status").is_empty());
    }
}

#[test]
fn force_package_starts_releasing_an_unversioned_package() {
    let (local, _remote, repo) = unversioned_fixture("unversioned-force-package");
    let stdout = run_unversioned(&local, &["--force-package", "packages/web"]);

    assert!(!stdout.contains("packages/web: (skipped"), "{stdout}");
    assert!(stdout.contains("web (0.0.0 -> 0.1.0, minor)"), "{stdout}");
    repo.revparse_single("refs/tags/packages/web/v0.1.0")
        .expect("find web tag");
    let web = fs::read_to_string(local.path().join("packages/web/package.json"))
        .expect("read web manifest");
    assert!(web.contains("\"version\": \"0.1.0\""), "{web}");
}

#[test]
fn tagged_zero_version_package_releases_normally() {
    let (local, _remote, repo) = unversioned_fixture("unversioned-tagged");
    let head = repo
        .head()
        .expect("read head")
        .target()
        .expect("head commit");
    tag(&repo, "packages/web/v0.0.0", head);
    fs::write(local.path().join("packages/web/index.js"), "web fix\n").expect("update web");
    commit_all(&repo, "fix: repair web");
    let stdout = run_unversioned(&local, &[]);

    assert!(stdout.contains("web (0.0.0 -> 0.0.1, patch)"), "{stdout}");
    repo.revparse_single("refs/tags/packages/web/v0.0.1")
        .expect("find web tag");
}

#[test]
fn unversioned_package_commits_apply_to_its_parent() {
    let (local, _remote, repo) = unversioned_fixture("unversioned-parent");
    let head = repo
        .head()
        .expect("read head")
        .target()
        .expect("head commit");
    tag(&repo, "v1.0.1", head);
    tag(&repo, "packages/library/v1.1.0", head);
    fs::create_dir_all(local.path().join("packages/web/nested")).expect("create nested package");
    fs::write(
        local.path().join("packages/web/nested/package.json"),
        "{\n  \"name\": \"nested\",\n  \"version\": \"3.0.0\"\n}\n",
    )
    .expect("write nested manifest");
    let nested = commit_all(&repo, "chore: add nested package");
    tag(&repo, "packages/web/nested/v3.0.0", nested);
    fs::write(local.path().join("packages/web/index.js"), "web feature\n").expect("update web");
    commit_all(&repo, "feat: add web feature");
    let stdout = run_unversioned(&local, &[]);

    assert!(stdout.contains(". (1.0.1 -> 1.1.0, minor)"), "{stdout}");
    assert!(stdout.contains("direct minor"), "{stdout}");
    assert!(
        stdout.contains("packages/web: (skipped, unversioned 0.0.0)"),
        "{stdout}"
    );
    assert!(stdout.contains("packages/library: (skipped)"), "{stdout}");
    assert!(
        stdout.contains("packages/web/nested: (skipped)"),
        "{stdout}"
    );
    repo.revparse_single("refs/tags/v1.1.0")
        .expect("find root tag");
    assert!(
        repo.find_reference("refs/tags/packages/web/v0.1.0")
            .is_err()
    );

    // once forced, the package claims its own commits and its parent only gets a patch
    let (local, _remote, repo) = unversioned_fixture("unversioned-parent-forced");
    let head = repo
        .head()
        .expect("read head")
        .target()
        .expect("head commit");
    tag(&repo, "v1.0.1", head);
    tag(&repo, "packages/library/v1.1.0", head);
    fs::write(local.path().join("packages/web/index.js"), "web feature\n").expect("update web");
    commit_all(&repo, "feat: add web feature");
    let stdout = run_unversioned(&local, &["--force-package", "packages/web"]);

    assert!(stdout.contains(". (1.0.1 -> 1.0.2, patch)"), "{stdout}");
    assert!(stdout.contains("web (0.0.0 -> 0.1.0, minor)"), "{stdout}");
}

fn files_fixture(name: &str, files: &[(&str, &str)]) -> (TempDir, TempDir, Repository) {
    let local = TempDir::new(&format!("{name}-local"));
    let remote = TempDir::new(&format!("{name}-remote"));
    let repo = Repository::init(local.path()).expect("init repository");
    Repository::init_bare(remote.path()).expect("init bare remote");
    repo.remote("origin", remote.path().to_str().expect("UTF-8 remote path"))
        .expect("add remote");
    for (path, content) in files {
        let path = local.path().join(path);
        fs::create_dir_all(path.parent().expect("file parent")).expect("create file parent");
        fs::write(path, content).expect("write fixture file");
    }
    (local, remote, repo)
}

fn run_bumper(local: &TempDir) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .env_remove("BUMP_TYPE")
        .env_remove("FIXED_VERSION")
        .args(["--no-push"])
        .output()
        .expect("run bumper")
}

#[test]
fn go_major_release_moves_the_module_path_and_its_local_dependents() {
    let lib_import = "package main\n\nimport \"example.com/lib\"\n\nfunc main() { _ = lib.Name }\n";
    let (local, _remote, repo) = files_fixture(
        "go-major-release",
        &[
            ("go.mod", "module example.com/lib\n\ngo 1.24\n"),
            ("go.work", "go 1.24\n\nuse (\n\t.\n\t./app\n)\n"),
            ("lib.go", "package lib\n\nconst Name = \"lib\"\n"),
            (
                "internal/text/text.go",
                "package text\n\nconst Value = \"text\"\n",
            ),
            (
                "cmd/lib/main.go",
                concat!(
                    "package main\n\n",
                    "import (\n",
                    "\t\"fmt\"\n\n",
                    "\t\"example.com/lib\"\n",
                    "\t\"example.com/lib/internal/text\"\n",
                    ")\n\n",
                    "func main() { fmt.Println(lib.Name, text.Value, \"example.com/lib\") }\n",
                ),
            ),
            (
                "testdata/fixture.go",
                "package fixture\n\nimport \"example.com/lib\"\n",
            ),
            (
                "tools/go.mod",
                concat!(
                    "module example.com/lib/tools\n\n",
                    "go 1.24\n\n",
                    "require example.com/lib v1.2.3\n\n",
                    "replace example.com/lib => ../\n",
                ),
            ),
            ("tools/main.go", lib_import),
            (
                "app/go.mod",
                "module example.com/app\n\ngo 1.24\n\nrequire example.com/lib v1.2.3\n",
            ),
            ("app/main.go", lib_import),
            (
                "remote/go.mod",
                "module example.com/remote\n\ngo 1.24\n\nrequire example.com/lib v1.0.0\n",
            ),
            ("remote/main.go", lib_import),
        ],
    );
    let baseline = commit_all(&repo, "chore: initialize Go modules");
    for name in ["v1.2.3", "tools/v0.4.0", "app/v1.1.0", "remote/v0.1.0"] {
        tag(&repo, name, baseline);
    }
    fs::write(
        local.path().join("lib.go"),
        "package lib\n\nconst Name = \"library\"\n",
    )
    .expect("update library");
    commit_all(&repo, "feat!: rename the library");

    let output = run_bumper(&local);

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(". (1.2.3 -> 2.0.0, major)"), "{stdout}");
    assert!(
        stdout.contains("go.mod (example.com/lib -> example.com/lib/v2)"),
        "{stdout}"
    );
    assert!(stdout.contains("tools (0.4.0 -> 0.4.1, patch)"), "{stdout}");
    assert!(
        stdout.contains("propagated from dependency root (example.com/lib via tools/go.mod)"),
        "{stdout}"
    );
    assert!(stdout.contains("app (1.1.0 -> 1.1.1, patch)"), "{stdout}");
    assert!(!stdout.contains("remote ("), "{stdout}");
    for name in ["v2.0.0", "tools/v0.4.1", "app/v1.1.1"] {
        repo.revparse_single(&format!("refs/tags/{name}"))
            .expect("find release tag");
    }
    assert!(repo.revparse_single("refs/tags/remote/v0.1.1").is_err());

    let read = |path: &str| fs::read_to_string(local.path().join(path)).expect("read Go file");
    let v2_import = lib_import.replace("example.com/lib", "example.com/lib/v2");
    assert_eq!(read("go.mod"), "module example.com/lib/v2\n\ngo 1.24\n");
    assert_eq!(
        read("cmd/lib/main.go"),
        concat!(
            "package main\n\n",
            "import (\n",
            "\t\"fmt\"\n\n",
            "\t\"example.com/lib/v2\"\n",
            "\t\"example.com/lib/v2/internal/text\"\n",
            ")\n\n",
            "func main() { fmt.Println(lib.Name, text.Value, \"example.com/lib\") }\n",
        )
    );
    assert_eq!(
        read("testdata/fixture.go"),
        "package fixture\n\nimport \"example.com/lib\"\n"
    );
    assert_eq!(
        read("tools/go.mod"),
        concat!(
            "module example.com/lib/tools\n\n",
            "go 1.24\n\n",
            "require example.com/lib/v2 v2.0.0\n\n",
            "replace example.com/lib/v2 => ../\n",
        )
    );
    assert_eq!(read("tools/main.go"), v2_import);
    assert_eq!(
        read("app/go.mod"),
        "module example.com/app\n\ngo 1.24\n\nrequire example.com/lib/v2 v2.0.0\n"
    );
    assert_eq!(read("app/main.go"), v2_import);
    assert_eq!(
        read("remote/go.mod"),
        "module example.com/remote\n\ngo 1.24\n\nrequire example.com/lib v1.0.0\n"
    );
    assert_eq!(read("remote/main.go"), lib_import);
    assert!(repo.statuses(None).expect("read status").is_empty());
}

#[test]
fn go_release_only_updates_the_requires_of_local_dependents_that_release() {
    let lib_import = "package main\n\nimport \"example.com/lib\"\n\nfunc main() { _ = lib.Name }\n";
    let (local, _remote, repo) = files_fixture(
        "go-minor-release",
        &[
            ("go.mod", "module example.com/lib\n\ngo 1.24\n"),
            ("go.work", "go 1.24\n\nuse (\n\t.\n\t./app\n)\n"),
            ("lib.go", "package lib\n\nconst Name = \"lib\"\n"),
            (
                "otel/go.mod",
                concat!(
                    "module example.com/lib/otel\n\n",
                    "go 1.24\n\n",
                    "require example.com/lib v1.3.2\n\n",
                    "replace example.com/lib v1.3.2 => ../\n",
                ),
            ),
            ("otel/main.go", lib_import),
            (
                "app/go.mod",
                "module example.com/app\n\ngo 1.24\n\nrequire example.com/lib v1.3.2\n",
            ),
            ("app/main.go", lib_import),
            (
                "remote/go.mod",
                "module example.com/remote\n\ngo 1.24\n\nrequire example.com/lib v1.0.0\n",
            ),
            ("remote/main.go", lib_import),
        ],
    );
    let baseline = commit_all(&repo, "chore: initialize Go modules");
    for name in ["v1.3.2", "otel/v1.3.2", "app/v0.2.0", "remote/v0.1.0"] {
        tag(&repo, name, baseline);
    }
    fs::write(
        local.path().join("lib.go"),
        "package lib\n\nconst Name = \"lib\"\n\nconst Version = \"1.4.0\"\n",
    )
    .expect("update library");
    commit_all(&repo, "feat: add the library version");
    fs::write(local.path().join("otel/README.md"), "otel\n").expect("update otel");
    commit_all(&repo, "fix: add the otel readme");

    let output = run_bumper(&local);

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(". (1.3.2 -> 1.4.0, minor)"), "{stdout}");
    assert!(stdout.contains("otel (1.3.2 -> 1.3.3, patch)"), "{stdout}");
    assert!(
        !stdout.contains("propagated from dependency root"),
        "a require is a minimum, which 1.4.0 meets: {stdout}"
    );
    assert!(
        stdout.contains("go.mod (example.com/lib 1.3.2 -> 1.4.0)"),
        "{stdout}"
    );
    assert!(!stdout.contains("app ("), "{stdout}");
    assert!(!stdout.contains("remote ("), "{stdout}");
    for name in ["v1.4.0", "otel/v1.3.3"] {
        repo.revparse_single(&format!("refs/tags/{name}"))
            .expect("find release tag");
    }
    for name in ["app/v0.2.1", "remote/v0.1.1"] {
        assert!(repo.revparse_single(&format!("refs/tags/{name}")).is_err());
    }

    let read = |path: &str| fs::read_to_string(local.path().join(path)).expect("read Go file");
    assert_eq!(read("go.mod"), "module example.com/lib\n\ngo 1.24\n");
    assert_eq!(
        read("otel/go.mod"),
        concat!(
            "module example.com/lib/otel\n\n",
            "go 1.24\n\n",
            "require example.com/lib v1.4.0\n\n",
            "replace example.com/lib v1.4.0 => ../\n",
        )
    );
    assert_eq!(
        read("app/go.mod"),
        "module example.com/app\n\ngo 1.24\n\nrequire example.com/lib v1.3.2\n"
    );
    assert_eq!(
        read("remote/go.mod"),
        "module example.com/remote\n\ngo 1.24\n\nrequire example.com/lib v1.0.0\n"
    );
    for module in ["otel", "app", "remote"] {
        assert_eq!(read(&format!("{module}/main.go")), lib_import);
    }
    assert!(repo.statuses(None).expect("read status").is_empty());
}

#[test]
fn go_major_release_moves_the_go_packages_of_generated_protobuf_code() {
    let buf_template = concat!(
        "version: v2\n",
        "plugins:\n",
        "  - local: protoc-gen-go\n",
        "    out: server/gen\n",
        "    opt:\n",
        "      - paths=source_relative\n",
        "  - local: protoc-gen-go-grpc\n",
        "    out: server/gen\n",
        "    opt: module=example.com/stack/server/gen\n",
        "managed:\n",
        "  enabled: true\n",
        "  override:\n",
        "    - file_option: go_package_prefix\n",
        "      value: example.com/stack/server/gen\n",
        "  disable:\n",
        "    - file_option: go_package_prefix\n",
        "      module: buf.build/acme/weather\n",
    );
    let proto = concat!(
        "syntax = \"proto3\";\n\n",
        "package foo.v1;\n\n",
        "option go_package = \"example.com/stack/server/gen/foo/v1;foov1\";\n",
    );
    let main = |module: &str| {
        format!(
            "package main\n\nimport foov1 \"{module}/gen/foo/v1\"\n\nfunc main() {{ _ = foov1.Name }}\n"
        )
    };
    let (local, _remote, repo) = files_fixture(
        "go-major-release-protobuf",
        &[
            ("buf.gen.yaml", buf_template),
            ("proto/foo/v1/foo.proto", proto),
            (
                "server/go.mod",
                "module example.com/stack/server\n\ngo 1.24\n",
            ),
            (
                "server/gen/foo/v1/foo.pb.go",
                "package foov1\n\nconst Name = \"foo\"\n",
            ),
            ("server/main.go", &main("example.com/stack/server")),
        ],
    );
    let baseline = commit_all(&repo, "chore: initialize stack");
    for name in ["v1.0.0", "server/v1.2.3"] {
        tag(&repo, name, baseline);
    }
    fs::write(
        local.path().join("server/main.go"),
        main("example.com/stack/server").replace("_ = foov1.Name", "println(foov1.Name)"),
    )
    .expect("update server");
    commit_all(&repo, "feat(server)!: print the name");

    let output = run_bumper(&local);

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("server (1.2.3 -> 2.0.0, major)"),
        "{stdout}"
    );
    for file in ["buf.gen.yaml", "foo.proto"] {
        assert!(
            stdout.contains(&format!(
                "{file} (example.com/stack/server -> example.com/stack/server/v2)"
            )),
            "{stdout}"
        );
    }

    let read = |path: &str| fs::read_to_string(local.path().join(path)).expect("read file");
    assert_eq!(
        read("buf.gen.yaml"),
        buf_template.replace(
            "example.com/stack/server/gen",
            "example.com/stack/server/v2/gen"
        )
    );
    assert_eq!(
        read("proto/foo/v1/foo.proto"),
        proto.replace(
            "example.com/stack/server/gen",
            "example.com/stack/server/v2/gen"
        )
    );
    assert_eq!(
        read("server/go.mod"),
        "module example.com/stack/server/v2\n\ngo 1.24\n"
    );
    assert_eq!(
        read("server/main.go"),
        main("example.com/stack/server/v2").replace("_ = foov1.Name", "println(foov1.Name)")
    );
    assert!(repo.statuses(None).expect("read status").is_empty());
}

#[test]
fn go_major_subdirectory_releases_under_its_parent_tag_prefix() {
    let (local, _remote, repo) = files_fixture(
        "go-major-subdirectory",
        &[
            ("go.mod", "module example.com/lib\n\ngo 1.24\n"),
            ("lib.go", "package lib\n"),
            ("v2/go.mod", "module example.com/lib/v2\n\ngo 1.24\n"),
            ("v2/lib.go", "package lib\n"),
        ],
    );
    let baseline = commit_all(&repo, "chore: initialize Go modules");
    tag(&repo, "v1.4.0", baseline);
    tag(&repo, "v2.1.0", baseline);
    fs::write(local.path().join("v2/lib.go"), "package lib // fixed\n").expect("fix v2");
    commit_all(&repo, "fix: repair v2");

    let output = run_bumper(&local);

    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(". (1.4.0 -> 1.4.1, patch)"), "{stdout}");
    assert!(stdout.contains("v2 (2.1.0 -> 2.1.1, patch)"), "{stdout}");
    for name in ["v1.4.1", "v2.1.1"] {
        repo.revparse_single(&format!("refs/tags/{name}"))
            .expect("find release tag");
    }
    assert!(repo.revparse_single("refs/tags/v2/v2.1.1").is_err());
    assert_eq!(
        fs::read_to_string(local.path().join("v2/go.mod")).expect("read go.mod"),
        "module example.com/lib/v2\n\ngo 1.24\n"
    );

    fs::write(local.path().join("v2/lib.go"), "package lib // broken\n").expect("break v2");
    commit_all(&repo, "feat!: break v2");

    let output = run_bumper(&local);

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("v2: Go module 'example.com/lib/v2' is in a major version subdirectory, so it can't release 3.0.0; copy it to a v3 directory instead"), "{stderr}");
    assert!(repo.revparse_single("refs/tags/v3.0.0").is_err());
}

fn group_fixture(name: &str) -> (TempDir, TempDir, Repository) {
    let local = TempDir::new(&format!("{name}-local"));
    let remote = TempDir::new(&format!("{name}-remote"));
    let repo = Repository::init(local.path()).expect("init repository");
    Repository::init_bare(remote.path()).expect("init bare remote");
    repo.remote("origin", remote.path().to_str().expect("UTF-8 remote path"))
        .expect("add remote");
    for (path, manifest) in [
        (
            "",
            "{\n  \"name\": \"root\",\n  \"version\": \"1.0.0\"\n}\n",
        ),
        (
            "packages/library",
            "{\n  \"name\": \"library\",\n  \"version\": \"3.0.0\"\n}\n",
        ),
        (
            "packages/library/inner",
            "{\n  \"name\": \"inner\",\n  \"version\": \"1.0.0\"\n}\n",
        ),
        (
            "packages/app",
            "{\n  \"name\": \"app\",\n  \"version\": \"2.0.0\",\n  \"dependencies\": {\"library\": \"3.0.0\"}\n}\n",
        ),
        (
            "packages/cli",
            "{\n  \"name\": \"cli\",\n  \"version\": \"4.0.0\",\n  \"dependencies\": {\"app\": \"2.0.0\"}\n}\n",
        ),
        (
            "packages/other",
            "{\n  \"name\": \"other\",\n  \"version\": \"5.0.0\"\n}\n",
        ),
    ] {
        let directory = local.path().join(path);
        fs::create_dir_all(&directory).expect("create package directory");
        fs::write(directory.join("package.json"), manifest).expect("write manifest");
    }
    fs::write(
        local.path().join("bumper.toml"),
        "[groups.sdk]\npackages = [\"packages/library\", \"packages/app\"]\n",
    )
    .expect("write bumper.toml");
    let baseline = commit_all(&repo, "chore: initialize workspace");
    for tag_name in [
        "v1.0.0",
        "packages/library/v3.0.0",
        "packages/library/inner/v1.0.0",
        "packages/app/v2.0.0",
        "packages/cli/v4.0.0",
        "packages/other/v5.0.0",
    ] {
        tag(&repo, tag_name, baseline);
    }
    (local, remote, repo)
}

fn run_group(local: &TempDir) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
        .current_dir(local.path())
        .env_remove("FIXED_VERSION")
        .args(["--no-push"])
        .output()
        .expect("run bumper");
    assert!(
        output.status.success(),
        "bumper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn group_releases_its_members_together_at_the_highest_version() {
    let (local, _remote, repo) = group_fixture("group-together");
    fs::write(local.path().join("packages/app/index.js"), "app\n").expect("write app source");
    commit_all(&repo, "fix: repair app");
    fs::write(local.path().join("packages/library/index.js"), "library\n")
        .expect("write library source");
    commit_all(&repo, "feat: add library entrypoint");
    let stdout = run_group(&local);

    assert!(
        stdout.contains("library (3.0.0 -> 3.1.0, minor)"),
        "{stdout}"
    );
    assert!(stdout.contains("app (2.0.0 -> 3.1.0, minor)"), "{stdout}");
    assert!(stdout.contains("direct patch"), "{stdout}");
    assert!(
        stdout.contains("group sdk (minor from packages/library)"),
        "{stdout}"
    );
    // the group explains app's release, so its dependency on library isn't listed
    assert!(
        !stdout.contains("propagated from dependency packages/library"),
        "{stdout}"
    );
    assert!(stdout.contains("cli (4.0.0 -> 4.0.1, patch)"), "{stdout}");
    assert!(
        stdout.contains("propagated from dependency packages/app"),
        "{stdout}"
    );
    assert!(stdout.contains("packages/other: (skipped)"), "{stdout}");
    assert!(
        stdout.contains("packages/library/inner: (skipped)"),
        "{stdout}"
    );
    assert!(stdout.contains(". (1.0.0 -> 1.0.1, patch)"), "{stdout}");
    for tag_name in [
        "v1.0.1",
        "packages/library/v3.1.0",
        "packages/app/v3.1.0",
        "packages/cli/v4.0.1",
    ] {
        repo.revparse_single(&format!("refs/tags/{tag_name}"))
            .unwrap_or_else(|e| panic!("find tag {tag_name}: {e}"));
    }
    let app = fs::read_to_string(local.path().join("packages/app/package.json"))
        .expect("read app manifest");
    assert!(app.contains("\"version\": \"3.1.0\""), "{app}");
    assert!(app.contains("\"library\": \"3.1.0\""), "{app}");
    let cli = fs::read_to_string(local.path().join("packages/cli/package.json"))
        .expect("read cli manifest");
    assert!(cli.contains("\"app\": \"3.1.0\""), "{cli}");
    assert!(repo.statuses(None).expect("read status").is_empty());
}

#[test]
fn release_propagated_into_a_group_releases_the_whole_group() {
    let (local, _remote, repo) = group_fixture("group-propagated");
    fs::write(
        local.path().join("packages/library/inner/index.js"),
        "inner\n",
    )
    .expect("write inner source");
    commit_all(&repo, "fix: repair inner");
    let stdout = run_group(&local);

    assert!(stdout.contains("inner (1.0.0 -> 1.0.1, patch)"), "{stdout}");
    assert!(
        stdout.contains("library (3.0.0 -> 3.0.1, patch)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("propagated from child packages/library/inner"),
        "{stdout}"
    );
    assert!(stdout.contains("app (2.0.0 -> 3.0.1, patch)"), "{stdout}");
    assert!(
        stdout.contains("group sdk (patch from packages/library)"),
        "{stdout}"
    );
    assert!(stdout.contains("cli (4.0.0 -> 4.0.1, patch)"), "{stdout}");
    assert!(stdout.contains("packages/other: (skipped)"), "{stdout}");
    repo.revparse_single("refs/tags/packages/app/v3.0.1")
        .expect("find app tag");
}

#[test]
fn invalid_config_file_fails_before_running() {
    for (source, message) in [
        (
            "[groups.sdk]\npackages = [\"packages/missing\"]\n",
            "group 'sdk' package 'packages/missing' matches no discovered package",
        ),
        ("fixed = true\n", "bumper.toml: unknown key 'fixed'"),
    ] {
        let (local, _remote, repo) = group_fixture("group-invalid");
        fs::write(local.path().join("bumper.toml"), source).expect("write bumper.toml");
        commit_all(&repo, "chore: configure bumper");

        let output = Command::new(env!("CARGO_BIN_EXE_bumper"))
            .current_dir(local.path())
            .args(["--no-push"])
            .output()
            .expect("run bumper");

        assert!(!output.status.success(), "{source}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(message), "{source}: {stderr}");
    }
}
