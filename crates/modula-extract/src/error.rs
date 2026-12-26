//! Errors of the target selection, typed so callers can tell them apart.

/// Why no crate of a project was selected for extraction.
#[derive(Debug, thiserror::Error)]
pub enum SelectionError {
    /// The project is not a cargo workspace.
    #[error("modula only supports cargo workspaces")]
    NotCargo,
    /// No workspace member has the requested name.
    #[error("package `{0}` not found in workspace")]
    PackageNotFound(String),
    /// The manifest at the path declares no package.
    #[error("no package found at the given path; pass --package <NAME> or --workspace")]
    NoPackageAtPath,
}
