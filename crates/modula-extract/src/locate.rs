//! Resolves rust-analyzer text ranges into repository-relative locations.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use modula_ir::{ItemId, ItemLocation, Location, Position, RefKind, SourceMap};
use ra_ap_hir::{FileRange, HasSource, InFile, Semantics};
use ra_ap_ide::RootDatabase;
use ra_ap_ide_db::line_index;
use ra_ap_syntax::ast::{self, HasName, HasVisibility};
use ra_ap_syntax::{AstNode, SyntaxNode, TextSize};
use ra_ap_vfs::Vfs;

/// The text ranges of an item's declaration.
pub(crate) struct ItemRanges {
    declaration: FileRange,
    name: FileRange,
    visibility: Option<FileRange>,
}

/// The ranges found while walking the HIR, converted once at the end.
#[derive(Default)]
pub(crate) struct Ranges {
    pub(crate) items: HashMap<ItemId, ItemRanges>,
    /// The first reference behind each edge.
    pub(crate) edges: HashMap<(ItemId, ItemId, RefKind), FileRange>,
}

impl Ranges {
    /// Converts every range inside the repository at `root`, dropping the rest.
    pub(crate) fn into_source_map(self, db: &RootDatabase, vfs: &Vfs, root: &Path) -> SourceMap {
        let convert = |range: FileRange| location(db, vfs, root, range);
        SourceMap {
            items: self
                .items
                .into_iter()
                .filter_map(|(id, ranges)| {
                    let item = ItemLocation {
                        declaration: convert(ranges.declaration)?,
                        name: convert(ranges.name)?,
                        visibility: ranges.visibility.and_then(convert),
                    };
                    Some((id, item))
                })
                .collect(),
            edges: self
                .edges
                .into_iter()
                .filter_map(|(edge, range)| Some((edge, convert(range)?)))
                .collect(),
        }
    }
}

/// The ranges of a definition with a name and a visibility.
pub(crate) fn definition<D>(sema: &Semantics<'_, RootDatabase>, definition: D) -> Option<ItemRanges>
where
    D: HasSource,
    D::Ast: HasName + HasVisibility,
{
    let source = sema.source(definition)?;
    let visibility = source.value.visibility();
    declaration(sema, &source, visibility)
}

/// The ranges of a parsed declaration.
pub(crate) fn declaration<N: HasName>(
    sema: &Semantics<'_, RootDatabase>,
    source: &InFile<N>,
    visibility: Option<ast::Visibility>,
) -> Option<ItemRanges> {
    let node = source.value.syntax();
    let declaration = sema.original_range(node);
    Some(ItemRanges {
        declaration,
        name: source
            .value
            .name()
            .map_or(declaration, |name| sema.original_range(name.syntax())),
        visibility: visibility
            .filter(|_| !source.file_id.is_macro())
            .map(|visibility| sema.original_range(visibility.syntax())),
    })
}

/// The paths a declaration names outside its bodies and nested items.
pub(crate) fn header_paths(declaration: &SyntaxNode) -> Vec<ast::Path> {
    let mut paths = Vec::new();
    let mut walk = declaration.preorder();
    while let Some(event) = walk.next() {
        let ra_ap_syntax::WalkEvent::Enter(node) = event else {
            continue;
        };
        if ast::Expr::can_cast(node.kind())
            || ast::AssocItemList::can_cast(node.kind())
            || ast::Attr::can_cast(node.kind())
            || ast::Visibility::can_cast(node.kind())
        {
            walk.skip_subtree();
        } else if let Some(path) = ast::Path::cast(node) {
            paths.push(path);
        }
    }
    paths
}

/// The nearest directory at or above `start` that holds a `.git` entry, or
/// `start` itself outside a repository.
pub(crate) fn repository_root(start: &Path) -> PathBuf {
    start
        .ancestors()
        .find(|directory| directory.join(".git").exists())
        .unwrap_or(start)
        .to_path_buf()
}

fn location(db: &RootDatabase, vfs: &Vfs, root: &Path, range: FileRange) -> Option<Location> {
    let file_id = range.file_id.file_id(db);
    let path = vfs.file_path(file_id).as_path()?;
    let relative = Path::new(path.as_str()).strip_prefix(root).ok()?;
    let file = relative.to_str()?.replace(std::path::MAIN_SEPARATOR, "/");
    let index = line_index(db, file_id);
    let position = |offset: TextSize| {
        let at = index.line_col(offset);
        Position {
            line: at.line + 1,
            column: at.col + 1,
        }
    };
    Some(Location {
        file,
        start: position(range.range.start()),
        end: position(range.range.end()),
    })
}
