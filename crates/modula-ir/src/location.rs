//! Source locations of a graph's items and edges.
//!
//! A [`SourceMap`] travels next to a [`CrateGraph`](crate::CrateGraph), never
//! inside it, so a serialized graph carries no file paths.

use std::collections::HashMap;

use serde::Serialize;

use crate::{ItemId, RefKind};

/// A position in a source file. Both fields count from 1, columns in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Position {
    /// The line.
    pub line: u32,
    /// The byte column within the line.
    pub column: u32,
}

/// A range of source text.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Location {
    /// The file, relative to the repository root with `/` separators.
    pub file: String,
    /// Where the range starts.
    pub start: Position,
    /// Where the range ends, exclusive.
    pub end: Position,
}

/// Where an item is declared.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ItemLocation {
    /// The whole declaration, attributes and doc comments included.
    pub declaration: Location,
    /// The item's name.
    pub name: Location,
    /// The visibility qualifier. `None` when the item has none, or when a macro
    /// wrote the item and no source text can be edited.
    pub visibility: Option<Location>,
}

/// The source locations of one extracted graph, keyed by its ids.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SourceMap {
    /// The declaration of each item written in the repository.
    pub items: HashMap<ItemId, ItemLocation>,
    /// The first reference behind each edge.
    pub edges: HashMap<(ItemId, ItemId, RefKind), Location>,
}

impl SourceMap {
    /// Where `from` refers to `to`, or the name of `from` when the reference has
    /// no source text of its own, as with one a derive macro generates.
    #[must_use]
    pub fn reference(&self, from: ItemId, to: ItemId, kind: RefKind) -> Option<&Location> {
        self.edges
            .get(&(from, to, kind))
            .or_else(|| self.items.get(&from).map(|item| &item.name))
    }
}

#[cfg(test)]
mod tests {
    use super::{ItemLocation, Location, Position, SourceMap};
    use crate::{ItemId, RefKind};

    fn at(line: u32) -> Location {
        Location {
            file: "src/lib.rs".to_owned(),
            start: Position { line, column: 1 },
            end: Position { line, column: 2 },
        }
    }

    #[test]
    fn a_reference_without_source_text_falls_back_to_the_name() {
        let (from, to) = (ItemId(0), ItemId(1));
        let mut map = SourceMap::default();
        map.items.insert(
            from,
            ItemLocation {
                declaration: at(1),
                name: at(2),
                visibility: None,
            },
        );
        map.edges.insert((from, to, RefKind::Body), at(3));

        assert_eq!(map.reference(from, to, RefKind::Body), Some(&at(3)));
        assert_eq!(map.reference(from, to, RefKind::Impl), Some(&at(2)));
        assert_eq!(map.reference(to, from, RefKind::Body), None);
    }
}
