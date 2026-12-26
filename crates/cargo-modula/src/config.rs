//! The `.modula.toml` of a project.

use std::path::Path;

use anyhow::Context as _;
use serde::{Deserialize, Serialize};

const FILE_NAME: &str = ".modula.toml";

/// How much a finding weighs on the change, in the words of Cargo lint levels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Level {
    /// Not reported.
    Allow,
    /// Reported only.
    Warn,
    /// Fails the run.
    Deny,
}

/// The settings of a project.
#[derive(Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Config {
    pub(crate) rules: Rules,
}

/// The level of each rule.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub(crate) struct Rules {
    pub(crate) new_cycle: Level,
    pub(crate) over_exposed: Level,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            new_cycle: Level::Deny,
            over_exposed: Level::Warn,
        }
    }
}

/// The settings in the nearest file at or above `project`, a path inside the
/// repository at `root`.
pub(crate) fn load(project: &Path, root: &Path) -> anyhow::Result<Config> {
    let Some(path) = project
        .ancestors()
        .take_while(|directory| directory.starts_with(root))
        .map(|directory| directory.join(FILE_NAME))
        .find(|path| path.is_file())
    else {
        return Ok(Config::default());
    };
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("reading {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::{Config, FILE_NAME, Level, Rules, load};

    #[test]
    fn a_rule_left_out_keeps_its_level() {
        let config: Config = toml::from_str("[rules]\nover-exposed = \"deny\"\n").expect("valid");
        let rules = Rules {
            new_cycle: Level::Deny,
            over_exposed: Level::Deny,
        };
        assert_eq!(config, Config { rules });
    }

    #[test]
    fn unknown_names_are_errors() {
        for text in [
            "[rules]\nnew-cycles = \"warn\"\n",
            "[rules]\nnew-cycle = \"error\"\n",
            "[rule]\nnew-cycle = \"warn\"\n",
        ] {
            assert!(toml::from_str::<Config>(text).is_err(), "{text}");
        }
    }

    #[test]
    fn the_nearest_file_inside_the_repository_is_read() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let root = directory.path().join("repository");
        let project = root.join("crates/a");
        std::fs::create_dir_all(&project).expect("create project");
        let write = |at: &std::path::Path, level: &str| {
            let text = format!("[rules]\nnew-cycle = \"{level}\"\n");
            std::fs::write(at.join(FILE_NAME), text).expect("write file");
        };
        let level = || load(&project, &root).expect("valid").rules.new_cycle;

        write(directory.path(), "allow");
        assert_eq!(level(), Level::Deny);
        write(&root, "warn");
        assert_eq!(level(), Level::Warn);
        write(&project, "allow");
        assert_eq!(level(), Level::Allow);
        // A project given as its manifest starts from the same directory.
        let manifest = load(&project.join("Cargo.toml"), &root).expect("valid");
        assert_eq!(manifest.rules.new_cycle, Level::Allow);
    }
}
