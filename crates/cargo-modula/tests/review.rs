//! `cargo modula --base` over throwaway git repositories.

use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

const LIB: &str = "mod a;\nmod b;\n";
const A: &str = "pub(crate) fn low() -> u32 {\n    1\n}\n";
const B: &str = "pub(crate) fn high() -> u32 {\n    crate::a::low()\n}\n";
const A_CLOSING_A_CYCLE: &str = "pub(crate) fn low() -> u32 {\n    1\n}\n\nfn back() -> u32 {\n    helper() + crate::b::high()\n}\n\npub(crate) fn helper() -> u32 {\n    2\n}\n";

fn git(root: &Path, arguments: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(arguments)
        .output()
        .expect("run git");
    assert!(output.status.success(), "git {arguments:?}: {output:?}");
    String::from_utf8(output.stdout).expect("UTF-8")
}

/// A package `demo` in the `demo` directory of a new repository.
fn repository() -> TempDir {
    let directory = tempfile::tempdir().expect("temporary directory");
    let root = directory.path();
    git(root, &["init", "-q", "-b", "main"]);
    std::fs::create_dir_all(root.join("demo/src")).expect("create sources");
    write(
        root,
        "demo/Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[workspace]\n",
    );
    write(root, ".gitignore", "target\nCargo.lock\n");
    write(root, "demo/src/lib.rs", LIB);
    write(root, "demo/src/a.rs", A);
    write(root, "demo/src/b.rs", B);
    directory
}

fn write(root: &Path, file: &str, text: &str) {
    std::fs::write(root.join(file), text).expect("write file");
}

fn commit(root: &Path, message: &str) {
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", message]);
}

fn modula(root: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-modula"))
        .arg("modula")
        .arg(root.join("demo"))
        .args(arguments)
        .output()
        .expect("run cargo-modula")
}

fn report(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("no JSON in {output:?}"))
}

#[cfg(unix)]
#[test]
#[ignore = "runs the full extractor; needs a toolchain"]
fn a_checkout_left_by_a_killed_review_is_removed_by_the_next() {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = repository();
    let root = directory.path();
    commit(root, "base");
    let hooks = root.join(".git/hooks");
    std::fs::create_dir_all(&hooks).expect("create hooks");
    git(
        root,
        &["config", "core.hooksPath", hooks.to_str().expect("UTF-8")],
    );
    // Git runs this once the worktree exists, as a grandchild of the review.
    let hook = hooks.join("post-checkout");
    std::fs::write(&hook, "#!/bin/sh\nkill -9 $(ps -o ppid= -p $PPID) $PPID\n")
        .expect("write hook");
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).expect("chmod");

    let killed = modula(root, &["--base", "main"]);
    assert_eq!(killed.status.code(), None, "{killed:?}");
    let worktrees = git(root, &["worktree", "list", "--porcelain"]);
    let abandoned = worktrees
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .nth(1)
        .expect("an abandoned worktree");
    let abandoned = Path::new(abandoned).parent().expect("parent");
    assert!(abandoned.exists());

    std::fs::remove_file(&hook).expect("remove hook");
    let output = modula(root, &["--base", "main"]);
    assert!(output.status.success(), "{output:?}");
    assert!(!abandoned.exists());
    let worktrees = git(root, &["worktree", "list"]);
    assert_eq!(worktrees.lines().count(), 1, "{worktrees}");
}

#[test]
#[ignore = "runs the full extractor; needs a toolchain"]
fn a_method_its_own_type_calls_from_another_module_is_not_over_exposed() {
    let directory = repository();
    let root = directory.path();
    write(root, "demo/src/lib.rs", "mod a;\nmod b;\nstruct Db;\n");
    commit(root, "base");
    write(
        root,
        "demo/src/a.rs",
        "impl crate::Db {\n    pub(crate) fn kept(&self) {}\n}\n",
    );
    write(
        root,
        "demo/src/b.rs",
        "impl crate::Db {\n    fn user(&self) {\n        self.kept()\n    }\n}\n",
    );

    let output = modula(root, &["--base", "main", "--json"]);
    let report = report(&output);
    assert_eq!(report["findings"], serde_json::json!([]), "{report:#}");
}

#[test]
#[ignore = "runs the full extractor; needs a toolchain"]
fn a_working_tree_that_closes_a_cycle_is_denied() {
    let directory = repository();
    let root = directory.path();
    commit(root, "base");
    write(root, "demo/src/a.rs", A_CLOSING_A_CYCLE);

    let output = modula(root, &["--base", "main", "--json"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let report = report(&output);
    let findings = report["findings"].as_array().expect("findings");
    assert_eq!(findings.len(), 2, "{report:#}");

    assert_eq!(findings[0]["rule"], "new-cycle");
    assert_eq!(findings[0]["level"], "deny");
    assert_eq!(findings[0]["location"]["file"], "demo/src/a.rs");
    assert_eq!(findings[0]["location"]["start"]["line"], 6);

    assert_eq!(findings[1]["rule"], "over-exposed");
    assert_eq!(findings[1]["item"], "demo::a::helper");
    assert_eq!(findings[1]["location"]["start"]["line"], 9);
    assert_eq!(findings[1]["replacement"], "fn helper() -> u32 {");

    let annotated = modula(root, &["--base", "main", "--github", "--no-fail"]);
    assert_eq!(annotated.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&annotated.stdout).into_owned();
    assert!(
        stdout.contains("::warning file=demo/src/a.rs,line=6,endLine=6,title=new-cycle::"),
        "{stdout}"
    );
    assert_eq!(git(root, &["worktree", "list"]).lines().count(), 1);
}

#[test]
#[ignore = "runs the full extractor; needs a toolchain"]
fn allowed_findings_are_not_reported() {
    let directory = repository();
    let root = directory.path();
    commit(root, "base");
    let back = A_CLOSING_A_CYCLE.replace("fn back", "// modula: allow(new-cycle)\nfn back");
    write(root, "demo/src/a.rs", &back);

    let output = modula(root, &["--base", "main", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let first = report(&output);
    assert_eq!(first["findings"].as_array().map(Vec::len), Some(1));
    assert_eq!(first["findings"][0]["rule"], "over-exposed");

    let both = back.replace(
        "pub(crate) fn helper",
        "// modula: allow(over-exposed)\npub(crate) fn helper",
    );
    write(root, "demo/src/a.rs", &both);
    let output = modula(root, &["--base", "main", "--json"]);
    assert_eq!(report(&output)["findings"], serde_json::json!([]));
}

#[test]
#[ignore = "runs the full extractor; needs a toolchain"]
fn the_project_sets_the_level_of_each_rule() {
    let directory = repository();
    let root = directory.path();
    commit(root, "base");
    write(root, "demo/src/a.rs", A_CLOSING_A_CYCLE);
    write(
        root,
        ".modula.toml",
        "[rules]\nnew-cycle = \"allow\"\nover-exposed = \"deny\"\n",
    );

    let output = modula(root, &["--base", "main", "--json"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let report = report(&output);
    let findings = report["findings"].as_array().expect("findings");
    assert_eq!(findings.len(), 1, "{report:#}");
    assert_eq!(findings[0]["rule"], "over-exposed");
    assert_eq!(findings[0]["level"], "deny");
}

#[test]
#[ignore = "runs the full extractor; needs a toolchain"]
fn commits_on_the_base_after_the_branch_point_are_not_reported() {
    let directory = repository();
    let root = directory.path();
    commit(root, "base");
    git(root, &["checkout", "-q", "-b", "change"]);
    write(
        root,
        "demo/src/b.rs",
        &format!("{B}\nfn unrelated() {{}}\n"),
    );
    commit(root, "change");
    git(root, &["checkout", "-q", "main"]);
    write(root, "demo/src/a.rs", A_CLOSING_A_CYCLE);
    commit(root, "cycle on main");

    let output = modula(root, &["--base", "main", "--head", "change", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(report(&output)["findings"], serde_json::json!([]));
}

#[test]
#[ignore = "runs the full extractor; needs a toolchain"]
fn a_project_the_change_introduces_has_an_empty_base() {
    let directory = repository();
    let root = directory.path();
    git(root, &["commit", "-q", "--allow-empty", "-m", "empty"]);
    let output = modula(root, &["--base", "main", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(report(&output)["base"]["score"], serde_json::Value::Null);
}

#[test]
#[ignore = "runs the full extractor; needs a toolchain"]
fn a_directory_without_a_manifest_is_an_empty_base() {
    let directory = repository();
    let root = directory.path();
    write(root, "demo/README.md", "Soon a crate.\n");
    git(root, &["add", "demo/README.md"]);
    git(root, &["commit", "-q", "-m", "readme"]);
    let output = modula(root, &["--base", "main", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(report(&output)["base"]["score"], serde_json::Value::Null);
}

#[test]
fn an_unknown_revision_is_an_error() {
    let directory = repository();
    let root = directory.path();
    commit(root, "base");
    let output = modula(root, &["--base", "nowhere"]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(stderr.contains("unknown revision `nowhere`"), "{stderr}");
}
