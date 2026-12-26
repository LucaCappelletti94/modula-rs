//! The scripts of the GitHub Action, run against a local remote and a fake `gh`.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};
use tempfile::TempDir;

/// The head commit of the fake pull request 7 and of the fake run 99.
const HEAD: &str = "f00df00df00df00df00df00df00df00df00df00d";

/// The environment of the `workflow_run` job that posts what run 99 prepared.
const IN_WORKFLOW_RUN: &[(&str, &str)] = &[
    ("PR_NUMBER", ""),
    ("EVENT_NAME", "workflow_run"),
    ("RUN_ID", "99"),
];

fn script(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../.github/action")
        .join(name)
}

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
    String::from_utf8(output.stdout)
        .expect("UTF-8")
        .trim()
        .to_owned()
}

fn commit(root: &Path, message: &str) -> String {
    git(root, &["commit", "-q", "--allow-empty", "-m", message]);
    git(root, &["rev-parse", "HEAD"])
}

fn origin() -> TempDir {
    let origin = tempfile::tempdir().expect("temporary directory");
    git(origin.path(), &["init", "-q", "-b", "main"]);
    git(
        origin.path(),
        &["config", "uploadpack.allowAnySHA1InWant", "true"],
    );
    origin
}

/// The `base` and `head` the range script resolves in a clone of `branch` as
/// shallow as `actions/checkout` leaves it.
fn range(origin: &Path, branch: &str, event: &str, payload: &Value) -> Option<(String, String)> {
    let directory = tempfile::tempdir().expect("temporary directory");
    let clone = directory.path().join("clone");
    git(
        directory.path(),
        &[
            "clone",
            "-q",
            "--depth",
            "1",
            "--branch",
            branch,
            &format!("file://{}", origin.display()),
            clone.to_str().expect("UTF-8"),
        ],
    );
    let event_path = directory.path().join("event.json");
    let output = directory.path().join("output");
    std::fs::write(&event_path, payload.to_string()).expect("write event");
    std::fs::write(&output, "").expect("write output");
    let result = Command::new("bash")
        .arg(script("range.sh"))
        .current_dir(&clone)
        .env("GITHUB_EVENT_NAME", event)
        .env("GITHUB_EVENT_PATH", &event_path)
        .env("GITHUB_OUTPUT", &output)
        .output()
        .expect("run range.sh");
    let output = std::fs::read_to_string(&output).expect("read output");
    if !result.status.success() {
        assert_eq!(output, "");
        return None;
    }
    let value = |key: &str| {
        output
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .unwrap_or_else(|| panic!("no {key} in {output}"))
            .to_owned()
    };
    let resolved = (value("base="), value("head="));
    if !resolved.0.is_empty() {
        git(&clone, &["merge-base", &resolved.0, &resolved.1]);
    }
    Some(resolved)
}

fn pull_request(base: &str, head: &str) -> Value {
    json!({"pull_request": {"base": {"sha": base}, "head": {"sha": head}}})
}

fn push(before: &str, after: &str) -> Value {
    json!({"before": before, "after": after, "repository": {"default_branch": "main"}})
}

#[test]
fn a_pull_request_compares_its_head_with_the_commit_it_forked_from() {
    let origin = origin();
    let root = origin.path();
    let fork = commit(root, "fork");
    git(root, &["checkout", "-q", "-b", "change"]);
    // More commits than one deepening step fetches.
    for number in 0..100 {
        commit(root, &number.to_string());
    }
    let head = commit(root, "head");
    git(root, &["checkout", "-q", "main"]);
    let base = commit(root, "main moved on");
    git(root, &["merge", "-q", "--no-ff", "-m", "merge", "change"]);

    let resolved = range(root, "main", "pull_request", &pull_request(&base, &head));
    assert_eq!(resolved, Some((fork, head)));
}

#[test]
fn pushes_compare_with_the_last_commit_both_sides_share() {
    let zero = "0".repeat(40);
    let origin = origin();
    let root = origin.path();
    let fork = commit(root, "fork");
    let main = commit(root, "main");
    git(root, &["checkout", "-q", "-b", "topic", &fork]);
    let old = commit(root, "old tip");
    git(root, &["update-ref", "refs/keep/old", &old]);
    git(root, &["reset", "-q", "--hard", &fork]);
    let new = commit(root, "new tip");

    let resolve =
        |branch: &str, before: &str, after: &str| range(root, branch, "push", &push(before, after));
    let expected = |base: &str, head: &str| Some((base.to_owned(), head.to_owned()));
    assert_eq!(
        resolve("main", &fork, &main),
        expected(&fork, &main),
        "fast forward"
    );
    assert_eq!(
        resolve("topic", &old, &new),
        expected(&fork, &new),
        "force push"
    );
    assert_eq!(
        resolve("topic", &zero, &new),
        expected(&fork, &new),
        "new branch"
    );
    assert_eq!(
        resolve("main", &new, &zero),
        expected("", ""),
        "deleted branch"
    );
}

#[test]
fn unrelated_histories_and_manual_runs_have_nothing_to_compare() {
    let origin = origin();
    let root = origin.path();
    let main = commit(root, "main");
    git(root, &["checkout", "-q", "--orphan", "pages"]);
    let pages = commit(root, "pages");
    let nothing = Some((String::new(), String::new()));
    assert_eq!(
        range(root, "pages", "pull_request", &pull_request(&main, &pages)),
        nothing
    );
    assert_eq!(
        range(root, "main", "workflow_dispatch", &json!({})),
        nothing
    );
}

#[test]
fn a_run_holding_the_credentials_of_the_base_repository_is_refused() {
    let origin = origin();
    let head = commit(origin.path(), "head");
    let event = pull_request(&head, &head);
    assert_eq!(
        range(origin.path(), "main", "pull_request_target", &event),
        None
    );
}

/// The report of a change that closes a cycle at `src/a.rs:6` and leaves an
/// item over-exposed at `src/a.rs:9`.
fn report() -> Value {
    json!({
        "base": {"commit": null, "score": 0.5, "leaks": 1},
        "head": {"commit": HEAD, "score": 0.25, "leaks": 3},
        "findings": [
            {
                "rule": "new-cycle",
                "level": "deny",
                "message": "`demo::a::back` uses `demo::b::high`, which makes `demo::a` depend on `demo::b` and closes a module cycle through `demo::b` → `demo::a`",
                "item": "demo::a::back",
                "location": {"file": "src/a.rs", "start": {"line": 6, "column": 5}, "end": {"line": 6, "column": 9}},
                "replacement": null,
            },
            {
                "rule": "over-exposed",
                "level": "warn",
                "message": "`demo::a::helper` is `pub(crate)` but its users only need it private",
                "item": "demo::a::helper",
                "location": {"file": "src/a.rs", "start": {"line": 9, "column": 1}, "end": {"line": 9, "column": 11}},
                "replacement": "fn helper() -> u32 {",
            },
        ],
    })
}

fn clean() -> Value {
    let mut report = report();
    report["findings"] = json!([]);
    report
}

/// A `gh` that logs its calls and answers for a pull request that already has a
/// review of modula (101, thread T1) and one of a maintainer (102, thread T2).
struct FakeGh {
    directory: TempDir,
}

/// How a run of the review script ended.
#[derive(Debug)]
struct Outcome {
    success: bool,
    status: String,
    summary: String,
}

impl FakeGh {
    /// `patch` is the diff of `src/a.rs`. `refuse` is an extended regular
    /// expression, and a call whose arguments and input match it fails with the
    /// HTTP status beside it.
    fn new(patch: &str, refuse: Option<(&str, u16)>) -> Self {
        let directory = tempfile::tempdir().expect("temporary directory");
        let (pattern, status) = refuse.unwrap_or(("^$", 0));
        let thread = |id: &str, review: u64, body: &str| {
            json!({"id": id, "isResolved": false, "comments": {"nodes": [
                {"id": format!("{id}-comment"), "pullRequestReview": {"databaseId": review, "body": body}}
            ]}})
        };
        let answers = [
            (
                "reviews",
                format!(
                    "{}\n{}\n",
                    json!({"id": 101, "state": "CHANGES_REQUESTED", "body": "old <!-- modula -->"}),
                    json!({"id": 102, "state": "CHANGES_REQUESTED", "body": "a maintainer"}),
                ),
            ),
            (
                "threads",
                format!(
                    "{}\n{}\n",
                    thread("T1", 101, "old <!-- modula -->"),
                    thread("T2", 102, "a maintainer")
                ),
            ),
            (
                "files",
                json!({"filename": "src/a.rs", "patch": patch}).to_string(),
            ),
            ("refuse", pattern.to_owned()),
            ("log", String::new()),
            (
                "gh",
                format!(
                    r#"#!/usr/bin/env bash
cd "$(dirname "$0")"
input=''
[[ "$*" == *'--input -'* ]] && input="$(cat)"
call="$(tr '\n' ' ' <<< "$*")$input"
echo "$call" >> log
if grep -qE -f refuse <<< "$call"; then
  echo 'gh: Resource not accessible by integration (HTTP {status})' >&2
  exit 1
fi
case "$call" in
  *reviewThreads*) cat threads ;;
  *graphql*) echo '{{}}' ;;
  *dismissals*) echo '{{}}' ;;
  *'"event":"COMMENT"'*) echo '{{"id": 103, "state": "COMMENTED"}}' ;;
  *'"event":"REQUEST_CHANGES"'*) echo '{{"id": 103, "state": "CHANGES_REQUESTED"}}' ;;
  *pulls/7/reviews*) cat reviews ;;
  *pulls/7/files*) cat files ;;
  *actions/runs/99*) cat run ;;
  *'pulls?state=open'*) cat open ;;
  *pulls/7*) echo {HEAD} ;;
  *) echo "unexpected gh $call" >&2; exit 1 ;;
esac
"#
                ),
            ),
        ];
        for (name, text) in answers {
            std::fs::write(directory.path().join(name), text).expect("write answer");
        }
        std::fs::set_permissions(
            directory.path().join("gh"),
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");
        let gh = Self { directory };
        gh.run_built(7, "pull_request", HEAD);
        gh
    }

    /// Covers both findings of [`report`].
    fn over_the_findings() -> Self {
        Self::new(&format!("@@ -0,0 +1,20 @@\n{}", "+\n".repeat(20)), None)
    }

    /// Makes run 99 one that `event` started on `head`, the head of the open
    /// pull request `number`.
    fn run_built(&self, number: u64, event: &str, head: &str) {
        let repository = json!({"full_name": "fork/repo", "owner": {"login": "fork"}});
        let run = json!({"event": event, "head_sha": head, "head_branch": "change", "head_repository": repository});
        let open = json!({"number": number, "head": {"sha": HEAD, "repo": repository}});
        std::fs::write(self.directory.path().join("run"), run.to_string()).expect("write run");
        std::fs::write(self.directory.path().join("open"), open.to_string()).expect("write open");
    }

    fn review(
        &self,
        mode: &str,
        payload: &Path,
        report: &str,
        environment: &[(&str, &str)],
    ) -> Outcome {
        let directory = tempfile::tempdir().expect("temporary directory");
        let file = |name: &str| directory.path().join(name);
        std::fs::write(file("report"), report).expect("write report");
        std::fs::write(file("summary"), "").expect("write summary");
        let path = std::env::var("PATH").expect("PATH");
        let result = Command::new("bash")
            .arg(script("review.sh"))
            .env(
                "PATH",
                format!("{}:{path}", self.directory.path().display()),
            )
            .env("MODE", mode)
            .env("DRY_RUN", "false")
            .env("PR_NUMBER", "7")
            .env("REPORT", file("report"))
            .env("PAYLOAD", payload)
            .env("STATUS", file("status"))
            .env("VERSION", "0.1.0")
            .env("SCANNED_HEAD", HEAD)
            .env("GITHUB_REPOSITORY", "owner/repo")
            .env("GITHUB_SERVER_URL", "https://github.com")
            .env("GITHUB_RUN_ID", "42")
            .env("GITHUB_STEP_SUMMARY", file("summary"))
            .envs(environment.iter().copied())
            .output()
            .expect("run review.sh");
        Outcome {
            success: result.status.success(),
            status: std::fs::read_to_string(file("status"))
                .unwrap_or_else(|_| panic!("no status: {result:?}"))
                .trim()
                .to_owned(),
            summary: std::fs::read_to_string(file("summary")).expect("read summary"),
        }
    }

    fn review_now(&self, report: &Value) -> Outcome {
        let payload = tempfile::tempdir().expect("temporary directory");
        self.review("review", payload.path(), &report.to_string(), &[])
    }

    /// Prepares `report` in one job and posts it from another.
    fn prepare_and_post(&self, report: &str, environment: &[(&str, &str)]) -> Outcome {
        let payload = tempfile::tempdir().expect("temporary directory");
        let prepared = self.review("prepare", payload.path(), report, &[]);
        assert_eq!(prepared.status, "prepared");
        assert_eq!(self.log(), "", "preparing calls no API");
        self.review("post", payload.path(), "", environment)
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.directory.path().join("log")).expect("read log")
    }

    /// The reviews posted, in order.
    fn posted(&self) -> Vec<Value> {
        self.log()
            .lines()
            .filter(|call| call.contains("--input -"))
            .map(|call| {
                let input = call.find('{').expect("an input");
                serde_json::from_str(&call[input..]).expect("JSON")
            })
            .collect()
    }

    /// Whether the earlier review of modula was dismissed and its thread
    /// closed. The maintainer's never may be.
    fn cleaned(&self) -> (bool, bool) {
        let log = self.log();
        assert!(!log.contains("reviews/102/dismissals"), "{log}");
        assert!(!log.contains("id=T2"), "{log}");
        (
            log.contains("reviews/101/dismissals"),
            log.contains("id=T1"),
        )
    }
}

fn text(value: &Value) -> &str {
    value.as_str().expect("a string")
}

#[test]
fn a_new_cycle_requests_changes_and_an_exposed_item_gets_a_suggestion() {
    let gh = FakeGh::over_the_findings();
    let outcome = gh.review_now(&report());
    assert_eq!(outcome.status, "posted");

    let posted = gh.posted();
    assert_eq!(posted.len(), 1);
    assert_eq!(posted[0]["event"], "REQUEST_CHANGES");
    assert_eq!(posted[0]["commit_id"], HEAD);
    let comments = posted[0]["comments"].as_array().expect("comments");
    assert_eq!(comments.len(), 2);
    assert_eq!(
        (&comments[0]["path"], &comments[0]["line"]),
        (&json!("src/a.rs"), &json!(6))
    );
    assert!(text(&comments[0]["body"]).contains("closes a module cycle"));
    assert!(!text(&comments[0]["body"]).contains("suggestion"));
    assert_eq!(comments[1]["line"], 9);
    assert!(
        text(&comments[1]["body"]).contains("\n```suggestion\nfn helper() -> u32 {\n```\n"),
        "{}",
        comments[1]["body"]
    );

    let body = text(&posted[0]["body"]);
    assert!(
        body.starts_with(
            "modula found 1 new module cycle and 1 item more visible than its users need. The score goes from 0.5 to 0.25. References into internals go from 1 to 3."
        ),
        "{body}"
    );
    assert!(!body.contains("not on a line"), "{body}");
    assert!(outcome.summary.contains(body));
    assert_eq!(gh.cleaned(), (true, true));
}

#[test]
fn an_exposed_item_alone_only_comments() {
    let gh = FakeGh::over_the_findings();
    let mut report = report();
    report["findings"].as_array_mut().expect("array").remove(0);
    assert_eq!(gh.review_now(&report).status, "posted");
    assert_eq!(gh.posted()[0]["event"], "COMMENT");
}

#[test]
fn findings_off_the_diff_move_to_the_body() {
    let gh = FakeGh::new(
        "@@ -1 +1 @@\n-a\n+b\n@@ -4,2 +4,3 @@ mod a\n a\n-b\n+c\n+d\n",
        None,
    );
    let mut report = report();
    report["findings"][1]["location"] = Value::Null;
    assert_eq!(gh.review_now(&report).status, "posted");
    let posted = gh.posted();
    assert_eq!(posted[0]["comments"].as_array().map(Vec::len), Some(1));
    let body = text(&posted[0]["body"]);
    assert!(
        body.contains("not on a line of this pull request diff.\n\n- `demo::a::helper` is"),
        "{body}"
    );

    let gh = FakeGh::new("@@ -50 +50 @@\n-a\n+b", None);
    gh.review_now(&report);
    let posted = gh.posted();
    assert_eq!(posted[0]["comments"], json!([]));
    let body = text(&posted[0]["body"]);
    assert!(
        body.contains(&format!(
            "- [`src/a.rs:6`](https://github.com/owner/repo/blob/{HEAD}/src/a.rs#L6) `demo::a::back` uses"
        )),
        "{body}"
    );
}

#[test]
fn a_clean_change_closes_the_earlier_review() {
    let gh = FakeGh::over_the_findings();
    assert_eq!(gh.review_now(&clean()).status, "skipped-clean");
    assert_eq!(gh.posted(), Vec::<Value>::new());
    assert_eq!(gh.cleaned(), (true, true));
}

#[test]
fn a_rejected_comment_moves_every_finding_to_the_body() {
    let patch = format!("@@ -0,0 +1,20 @@\n{}", "+\n".repeat(20));
    let gh = FakeGh::new(&patch, Some((r#""comments":\[\{"#, 422)));
    assert_eq!(gh.review_now(&report()).status, "posted");
    let posted = gh.posted();
    assert_eq!(posted.len(), 2);
    let body = text(&posted[1]["body"]);
    for message in ["closes a module cycle", "only need it private"] {
        assert!(body.contains(message), "{body}");
    }
    assert_eq!(
        gh.cleaned(),
        (true, false),
        "the earlier threads are the only pointers left"
    );
}

#[test]
fn a_review_that_is_not_posted_leaves_the_earlier_one() {
    for (status, expected) in [(403, (true, "skipped-readonly")), (500, (false, "failed"))] {
        let gh = FakeGh::new("@@ -1 +1 @@\n+a", Some(("--input -", status)));
        let outcome = gh.review_now(&report());
        assert_eq!((outcome.success, outcome.status.as_str()), expected);
        assert_eq!(gh.cleaned(), (false, false));
    }
}

#[test]
fn a_token_that_cannot_resolve_threads_hides_their_comments() {
    let gh = FakeGh::new("@@ -1 +1 @@\n+a", Some(("resolveReviewThread", 403)));
    assert_eq!(gh.review_now(&report()).status, "posted");
    assert!(gh.log().contains("id=T1-comment"), "{}", gh.log());
}

#[test]
fn a_pull_request_that_moved_on_is_not_reviewed() {
    let gh = FakeGh::over_the_findings();
    let payload = tempfile::tempdir().expect("temporary directory");
    let scanned = [("SCANNED_HEAD", "0123456789012345678901234567890123456789")];
    let outcome = gh.review("review", payload.path(), &report().to_string(), &scanned);
    assert_eq!(outcome.status, "skipped-stale");
    assert_eq!(gh.posted(), Vec::<Value>::new());
}

#[test]
fn a_dry_run_calls_no_api() {
    let gh = FakeGh::over_the_findings();
    let payload = tempfile::tempdir().expect("temporary directory");
    let environment = [("DRY_RUN", "true"), ("PR_NUMBER", "")];
    let outcome = gh.review(
        "review",
        payload.path(),
        &report().to_string(),
        &environment,
    );
    assert_eq!(outcome.status, "dry-run");
    assert_eq!(gh.log(), "");
    for expected in [
        "#### `src/a.rs:6`",
        "```suggestion",
        "modula found 1 new module cycle",
    ] {
        assert!(outcome.summary.contains(expected), "{}", outcome.summary);
    }
}

#[test]
fn a_prepared_report_is_posted_on_the_pull_request_its_run_built() {
    let gh = FakeGh::over_the_findings();
    let outcome = gh.prepare_and_post(&report().to_string(), IN_WORKFLOW_RUN);
    assert_eq!(outcome.status, "posted");
    assert_eq!(gh.posted()[0]["comments"].as_array().map(Vec::len), Some(2));
}

#[test]
fn a_prepared_report_is_refused_away_from_the_pull_request_its_run_built() {
    let other = "0123456789012345678901234567890123456789";
    for (number, event, head, expected) in [
        (8, "pull_request", HEAD, "rejected"),
        (7, "push", HEAD, "rejected"),
        (7, "pull_request", other, "skipped-stale"),
    ] {
        for report in [report(), clean()] {
            let gh = FakeGh::over_the_findings();
            gh.run_built(number, event, head);
            let outcome = gh.prepare_and_post(&report.to_string(), IN_WORKFLOW_RUN);
            assert_eq!(outcome.status, expected);
            assert_eq!(gh.posted(), Vec::<Value>::new());
            assert_eq!(gh.cleaned(), (false, false));
        }
    }
}

#[test]
fn a_prepared_report_with_text_modula_does_not_write_is_refused() {
    let link = "[a link](https://example.com)";
    let forged = |change: &dyn Fn(&mut Value)| {
        let mut report = report();
        change(&mut report["findings"][1]);
        report
    };
    let message = text(&report()["findings"][1]["message"]).to_owned();
    for report in [
        forged(&|finding| finding["message"] = json!(format!("{message} {link}"))),
        forged(&|finding| finding["message"] = json!(format!("{link}\n{message}"))),
        forged(&|finding| {
            finding["message"] = json!(message.replace("helper", &format!("` {link} `")))
        }),
        forged(&|finding| finding["rule"] = json!(link)),
        forged(&|finding| finding["replacement"] = json!(format!("a\n```\n{link}"))),
        forged(&|finding| finding["location"]["file"] = json!(format!("a`]() {link}"))),
        forged(&|finding| finding["location"]["start"]["line"] = json!(link)),
    ] {
        let gh = FakeGh::over_the_findings();
        let outcome = gh.prepare_and_post(&report.to_string(), IN_WORKFLOW_RUN);
        assert_eq!(
            (outcome.success, outcome.status.as_str()),
            (false, "rejected"),
            "{report:#}"
        );
        assert_eq!(gh.posted(), Vec::<Value>::new());
    }
}

#[test]
#[ignore = "runs the full extractor; needs a toolchain"]
fn the_script_accepts_the_report_modula_writes() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let root = directory.path();
    let write = |file: &str, text: &str| std::fs::write(root.join(file), text).expect("write");
    git(root, &["init", "-q", "-b", "main"]);
    std::fs::create_dir(root.join("src")).expect("create sources");
    write(
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
    );
    write(".gitignore", "target\nCargo.lock\n");
    write("src/lib.rs", "mod a;\nmod b;\n");
    write("src/a.rs", "pub(crate) fn low() {}\n");
    write(
        "src/b.rs",
        "pub(crate) fn high() {\n    crate::a::low()\n}\n",
    );
    git(root, &["add", "."]);
    commit(root, "base");
    write(
        "src/a.rs",
        "pub(crate) fn low() {}\n\nfn back() {\n    helper();\n    crate::b::high()\n}\n\npub(crate) fn helper() {}\n\npub mod inner {\n    fn user() {\n        shared()\n    }\n    pub fn shared() {}\n}\n",
    );
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-modula"))
        .args(["modula", "--workspace", "--base", "main"])
        .args(["--json", "--github", "--no-fail"])
        .arg(root)
        .output()
        .expect("run cargo-modula");
    assert!(output.status.success(), "{output:?}");
    let report = String::from_utf8(output.stdout).expect("UTF-8");
    let annotations = String::from_utf8(output.stderr).expect("UTF-8");
    assert!(
        annotations.contains("::warning file=src/a.rs,line=5,endLine=5,title=new-cycle::"),
        "{annotations}"
    );

    let gh = FakeGh::over_the_findings();
    let payload = tempfile::tempdir().expect("temporary directory");
    let outcome = gh.review("review", payload.path(), &report, &[]);
    assert_eq!(outcome.status, "posted", "{report}");
    let findings: Value = serde_json::from_str(&report).expect("JSON");
    assert_eq!(
        gh.posted()[0]["comments"].as_array().map(Vec::len),
        findings["findings"].as_array().map(Vec::len)
    );
}
