//! `cargo modula --base`: what a change adds to the module structure.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Context as _;
use modula_extract::{SelectionError, allows};
use modula_extract_api::Extraction;
use modula_ir::{CrateGraph, CrateId, Location, SCHEMA_VERSION, SourceMap, Visibility};
use modula_metrics::analysis::{AnalysisConfig, analyze};
use modula_metrics::compare::{NewCycle, compare};
use modula_metrics::encapsulation::OverExposure;
use modula_metrics::findings::vis_str;
use serde::Serialize;

use crate::config::{self, Level, Rules};
use crate::git::Repository;
use crate::{Args, extract};

/// One thing the change adds.
#[derive(Debug, Serialize)]
struct Finding {
    rule: &'static str,
    level: Level,
    message: String,
    /// Canonical path of the item to change.
    item: String,
    /// Where to change it. Absent for code no source file holds.
    location: Option<Location>,
    /// The line at `location` with the change applied.
    replacement: Option<String>,
}

/// The measures of one side of the comparison.
#[derive(Debug, Serialize)]
struct Side {
    /// The commit, absent for the working tree.
    commit: Option<String>,
    /// The headline score, absent without a module structure to score.
    score: Option<f64>,
    /// References that reach an item outside the public API of its crate.
    leaks: usize,
}

/// The result of a review.
#[derive(Debug, Serialize)]
struct Report {
    base: Side,
    head: Side,
    findings: Vec<Finding>,
}

/// Compares the project with `base` and prints the findings. Returns whether
/// the change passes.
pub(crate) fn run(args: &Args, base: &str) -> anyhow::Result<bool> {
    let path = args
        .path
        .canonicalize()
        .with_context(|| format!("path does not exist: {}", args.path.display()))?;
    let directory = if path.is_dir() {
        path.as_path()
    } else {
        path.parent().unwrap_or(&path)
    };
    let repository = Repository::discover(directory)?;
    let project = path
        .strip_prefix(repository.root())
        .context("the project is outside its repository")?;

    let head_commit = args
        .head
        .as_deref()
        .map(|head| repository.commit(head))
        .transpose()?;
    let base_commit = repository.merge_base(
        &repository.commit(base)?,
        head_commit.as_deref().unwrap_or("HEAD"),
    )?;

    let build = CheckoutBuild::lock(&path)?;
    let build_dir = build.as_ref().map(|build| build.directory.as_path());
    let record = build.as_ref().map(|build| &build.lock);
    if let Some(record) = record {
        repository.remove_abandoned(record)?;
    }
    let base_extraction = {
        let checkout = repository.checkout(&base_commit, record)?;
        extract_base(args, &checkout.root().join(project), build_dir)
            .with_context(|| format!("analyzing the base {base_commit}"))?
    };
    let base = Side::new(Some(base_commit), &base_extraction.graph)?;

    let checkout = head_commit
        .as_deref()
        .map(|commit| repository.checkout(commit, record))
        .transpose()?;
    let root = checkout
        .as_ref()
        .map_or(repository.root(), |checkout| checkout.root());
    let config = config::load(&root.join(project), root)?;
    let head_build_dir = checkout.as_ref().and(build_dir);
    let head_extraction =
        extract(args, &root.join(project), head_build_dir).context("analyzing the head")?;

    let report = Report {
        base,
        findings: findings(
            &base_extraction.graph,
            &head_extraction,
            root,
            &config.rules,
        )?,
        head: Side::new(head_commit, &head_extraction.graph)?,
    };
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        if args.github {
            eprint!("{}", report.annotations(args.no_fail));
        }
    } else {
        print!("{}", report.human());
        if args.github {
            print!("{}", report.annotations(args.no_fail));
        }
    }
    Ok(args.no_fail
        || report
            .findings
            .iter()
            .all(|finding| finding.level != Level::Deny))
}

/// A build directory for the temporary checkouts, since Cargo confuses the
/// artifacts of two checkouts that share one.
struct CheckoutBuild {
    directory: PathBuf,
    /// Holds the path of the current checkout.
    lock: File,
}

impl CheckoutBuild {
    /// `None` when cargo cannot read the working tree.
    fn lock(project: &Path) -> anyhow::Result<Option<Self>> {
        let Some(target) = target_directory(project) else {
            return Ok(None);
        };
        let directory = target.join("modula");
        std::fs::create_dir_all(&directory)
            .with_context(|| format!("creating {}", directory.display()))?;
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join("review.lock"))
            .with_context(|| format!("locking {}", directory.display()))?;
        lock.lock()
            .with_context(|| format!("locking {}", directory.display()))?;
        Ok(Some(Self { directory, lock }))
    }
}

/// The target directory of the project.
fn target_directory(project: &Path) -> Option<PathBuf> {
    let manifest = if project.is_dir() {
        project.join("Cargo.toml")
    } else {
        project.to_path_buf()
    };
    let output = Command::new("cargo")
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .arg("--manifest-path")
        .arg(manifest)
        .output()
        .ok()?;
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    metadata["target_directory"].as_str().map(PathBuf::from)
}

/// Extracts the project at the base, empty when the change introduces it.
fn extract_base(args: &Args, path: &Path, build_dir: Option<&Path>) -> anyhow::Result<Extraction> {
    if !path.is_file() && !path.join("Cargo.toml").is_file() {
        return Ok(absent());
    }
    match extract(args, path, build_dir) {
        Err(error)
            if matches!(
                error.downcast_ref(),
                Some(SelectionError::PackageNotFound(_))
            ) =>
        {
            Ok(absent())
        }
        result => result,
    }
}

/// The extraction of a project that does not exist.
fn absent() -> Extraction {
    Extraction {
        graph: CrateGraph {
            schema_version: SCHEMA_VERSION,
            ra_version: String::new(),
            root_crate: CrateId(0),
            crates: Vec::new(),
            modules: Vec::new(),
            items: Vec::new(),
            edges: Vec::new(),
            visibility_needs: Vec::new(),
        },
        locations: SourceMap::default(),
    }
}

impl Side {
    fn new(commit: Option<String>, graph: &CrateGraph) -> anyhow::Result<Self> {
        if graph.crates.is_empty() {
            return Ok(Self {
                commit,
                score: None,
                leaks: 0,
            });
        }
        let result = analyze(graph, &AnalysisConfig::default()).context("analysis failed")?;
        Ok(Self {
            commit,
            score: result.composite.headline,
            leaks: result.encapsulation.leaks.len(),
        })
    }
}

/// The findings of the change that neither a level nor a comment allows, cycles first.
fn findings(
    base: &CrateGraph,
    head: &Extraction,
    root: &Path,
    rules: &Rules,
) -> anyhow::Result<Vec<Finding>> {
    let comparison = compare(base, &head.graph, &AnalysisConfig::default().weights)
        .context("comparison failed")?;
    let cycles = comparison
        .new_cycles
        .iter()
        .map(|cycle| Ok(cycle_finding(head, cycle, rules.new_cycle)));
    let exposures = comparison
        .over_exposed
        .iter()
        .map(|over| exposure_finding(head, over, root, rules.over_exposed));
    let mut findings = Vec::new();
    for finding in cycles.chain(exposures) {
        let finding = finding?;
        if finding.level != Level::Allow && !is_allowed(&finding, root)? {
            findings.push(finding);
        }
    }
    Ok(findings)
}

/// Whether a comment in the source allows `finding`.
fn is_allowed(finding: &Finding, root: &Path) -> anyhow::Result<bool> {
    let Some(at) = &finding.location else {
        return Ok(false);
    };
    Ok(allows(&read(root, at)?, at.start, finding.rule))
}

/// The source file of `location`.
fn read(root: &Path, location: &Location) -> anyhow::Result<String> {
    let path = root.join(&location.file);
    std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))
}

fn cycle_finding(head: &Extraction, cycle: &NewCycle, level: Level) -> Finding {
    let graph = &head.graph;
    let path = |index: usize| {
        let module = cycle.modules[index % cycle.modules.len()];
        graph.module(module).canonical_path.as_str()
    };
    let around: Vec<String> = (1..=cycle.modules.len())
        .map(|index| format!("`{}`", path(index)))
        .collect();
    let from = &graph.item(cycle.from).canonical_path;
    let to = &graph.item(cycle.to).canonical_path;
    Finding {
        rule: "new-cycle",
        level,
        message: format!(
            "`{from}` uses `{to}`, which makes `{}` depend on `{}` and closes a module cycle through {}",
            path(0),
            path(1),
            around.join(" → ")
        ),
        item: from.clone(),
        location: head
            .locations
            .reference(cycle.from, cycle.to, cycle.kind)
            .cloned(),
        replacement: None,
    }
}

fn exposure_finding(
    head: &Extraction,
    over: &OverExposure,
    root: &Path,
    level: Level,
) -> anyhow::Result<Finding> {
    let item = head.locations.items.get(&over.item);
    let visibility = item.and_then(|item| item.visibility.as_ref());
    let replacement = visibility
        .map(|location| narrowed_line(root, location, &over.required))
        .transpose()?
        .flatten();
    Ok(Finding {
        rule: "over-exposed",
        level,
        message: format!(
            "`{}` is `{}` but its users only need it {}",
            over.path,
            vis_str(&over.declared),
            match &over.required {
                Visibility::Private => "private".to_owned(),
                required => format!("`{}`", vis_str(required)),
            }
        ),
        item: over.path.clone(),
        location: visibility.or(item.map(|item| &item.name)).cloned(),
        replacement,
    })
}

/// The source line of a visibility qualifier with `required` in its place.
/// `None` when the qualifier spans several lines.
fn narrowed_line(
    root: &Path,
    location: &Location,
    required: &Visibility,
) -> anyhow::Result<Option<String>> {
    if location.start.line != location.end.line {
        return Ok(None);
    }
    let source = read(root, location)?;
    let line = source
        .lines()
        .nth(location.start.line as usize - 1)
        .with_context(|| format!("{} changed during the analysis", location.file))?;
    let (before, after) = (
        &line[..location.start.column as usize - 1],
        &line[location.end.column as usize - 1..],
    );
    Ok(Some(match required {
        Visibility::Private => format!("{before}{}", after.trim_start()),
        required => format!("{before}{}{after}", vis_str(required)),
    }))
}

impl Report {
    fn human(&self) -> String {
        use std::fmt::Write as _;

        let mut out = String::new();
        for finding in &self.findings {
            let level = match finding.level {
                Level::Deny => "error",
                Level::Warn | Level::Allow => "warning",
            };
            let _ = writeln!(out, "{level}[{}]: {}", finding.rule, finding.message);
            if let Some(at) = &finding.location {
                let _ = writeln!(
                    out,
                    "  --> {}:{}:{}",
                    at.file, at.start.line, at.start.column
                );
            }
            if let Some(line) = &finding.replacement {
                let _ = writeln!(out, "  help: {}", line.trim());
            }
            out.push('\n');
        }
        let score = |side: &Side| {
            side.score
                .map_or_else(|| "n/a".to_owned(), |s| format!("{s:.3}"))
        };
        let _ = writeln!(
            out,
            "{} finding(s), score {} -> {}, references into internals {} -> {}",
            self.findings.len(),
            score(&self.base),
            score(&self.head),
            self.base.leaks,
            self.head.leaks
        );
        out
    }

    /// GitHub workflow commands, one per located finding. A denial is an error
    /// only when it fails the run.
    fn annotations(&self, no_fail: bool) -> String {
        use std::fmt::Write as _;

        let mut out = String::new();
        for finding in &self.findings {
            let Some(at) = &finding.location else {
                continue;
            };
            let command = if finding.level == Level::Deny && !no_fail {
                "error"
            } else {
                "warning"
            };
            let _ = writeln!(
                out,
                "::{command} file={},line={},endLine={},title={}::{}",
                escape(&at.file).replace(':', "%3A").replace(',', "%2C"),
                at.start.line,
                at.end.line,
                finding.rule,
                escape(&finding.message)
            );
        }
        out
    }
}

/// Escapes the characters that end a workflow command.
fn escape(text: &str) -> String {
    text.replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}
