//! Revisions of the analyzed repository, read through the `git` command.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Context as _;

/// The repository that holds the analyzed project.
pub(crate) struct Repository {
    root: PathBuf,
}

impl Repository {
    /// The repository around `directory`.
    pub(crate) fn discover(directory: &Path) -> anyhow::Result<Self> {
        let root = git(directory, ["rev-parse", "--show-toplevel"])?;
        Ok(Self {
            root: PathBuf::from(root)
                .canonicalize()
                .context("resolving the repository root")?,
        })
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// The commit `revision` names.
    pub(crate) fn commit(&self, revision: &str) -> anyhow::Result<String> {
        let commit = format!("{revision}^{{commit}}");
        git(
            &self.root,
            ["rev-parse", "--verify", "--end-of-options", &commit],
        )
        .with_context(|| format!("unknown revision `{revision}`"))
    }

    /// The commit where `head` left `base`.
    pub(crate) fn merge_base(&self, base: &str, head: &str) -> anyhow::Result<String> {
        git(&self.root, ["merge-base", base, head]).with_context(|| {
            format!("no common ancestor of {base} and {head}, is the clone shallow?")
        })
    }

    /// Removes the worktree named in `record` if a killed review left it behind.
    pub(crate) fn remove_abandoned(&self, mut record: &File) -> anyhow::Result<()> {
        let mut root = String::new();
        record
            .read_to_string(&mut root)
            .context("reading the last checkout")?;
        let worktrees = git(&self.root, ["worktree", "list", "--porcelain"])?;
        if !worktrees
            .lines()
            .any(|line| line.strip_prefix("worktree ") == Some(root.as_str()))
        {
            return Ok(());
        }
        // The second `--force` removes a worktree git was still creating.
        git(
            &self.root,
            ["worktree", "remove", "--force", "--force", &root],
        )?;
        if let Some(directory) = Path::new(&root).parent().filter(|parent| parent.exists()) {
            std::fs::remove_dir(directory)
                .with_context(|| format!("removing {}", directory.display()))?;
        }
        Ok(())
    }

    /// Checks `commit` out in a temporary worktree, named in `record` first so
    /// that [`Self::remove_abandoned`] finds it.
    pub(crate) fn checkout(
        &self,
        commit: &str,
        record: Option<&File>,
    ) -> anyhow::Result<Checkout<'_>> {
        let directory = tempfile::Builder::new()
            .prefix("modula-")
            .tempdir()
            .context("creating a temporary directory")?;
        let root = directory
            .path()
            .canonicalize()
            .context("resolving the temporary directory")?
            .join("worktree");
        if let Some(mut record) = record {
            let name = root
                .to_str()
                .context("the temporary directory is not UTF-8")?;
            record
                .set_len(0)
                .and_then(|()| record.rewind())
                .and_then(|()| record.write_all(name.as_bytes()))
                .context("recording the checkout")?;
        }
        let checkout = Checkout {
            repository: self,
            root,
            _directory: directory,
        };
        git(
            &self.root,
            [
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("--detach"),
                OsStr::new("--quiet"),
                checkout.root.as_os_str(),
                OsStr::new(commit),
            ],
        )?;
        Ok(checkout)
    }
}

/// A temporary worktree, removed on drop.
pub(crate) struct Checkout<'r> {
    repository: &'r Repository,
    root: PathBuf,
    _directory: tempfile::TempDir,
}

impl Checkout<'_> {
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }
}

impl Drop for Checkout<'_> {
    fn drop(&mut self) {
        let removed = git(
            &self.repository.root,
            [
                OsStr::new("worktree"),
                OsStr::new("remove"),
                OsStr::new("--force"),
                self.root.as_os_str(),
            ],
        );
        if let Err(error) = removed {
            // `eprintln!` panics when stderr is closed.
            let _ = writeln!(std::io::stderr(), "warning: {error:#}");
        }
    }
}

/// Runs git in `directory` and returns its trimmed output.
fn git<S: AsRef<OsStr>>(
    directory: &Path,
    arguments: impl IntoIterator<Item = S>,
) -> anyhow::Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(arguments)
        .output()
        .context("running git")?;
    anyhow::ensure!(
        output.status.success(),
        "git: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let text = String::from_utf8(output.stdout).context("git output is not UTF-8")?;
    Ok(text.trim_end().to_owned())
}
