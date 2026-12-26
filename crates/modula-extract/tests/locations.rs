//! Source locations of items and edges, compared as the text they cover.

use std::path::{Path, PathBuf};

use modula_extract::RaExtractor;
use modula_extract_api::{ExtractRequest, Extraction, Extractor};
use modula_ir::{ItemId, ItemLocation, Location, RefKind};

const FIXTURES: &str = "crates/modula-extract/tests/fixtures";

fn extract(fixture: &str) -> Extraction {
    let root = repository().join(FIXTURES).join(fixture);
    RaExtractor
        .extract(&ExtractRequest::new(root))
        .expect("extraction succeeds")
}

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the crate sits two levels below the repository root")
        .to_path_buf()
}

fn item(extraction: &Extraction, path: &str) -> ItemId {
    extraction
        .graph
        .items
        .iter()
        .find(|item| item.canonical_path == path)
        .unwrap_or_else(|| panic!("no item {path}"))
        .id
}

fn declared<'a>(extraction: &'a Extraction, path: &str) -> &'a ItemLocation {
    &extraction.locations.items[&item(extraction, path)]
}

fn reference<'a>(extraction: &'a Extraction, from: &str, to: &str, kind: RefKind) -> &'a Location {
    let edge = (item(extraction, from), item(extraction, to), kind);
    extraction
        .locations
        .edges
        .get(&edge)
        .unwrap_or_else(|| panic!("no location for {from} -> {to} ({kind:?})"))
}

/// The file within its fixture directory, the start line, and the text of a
/// location that spans one line.
fn covered(location: &Location) -> (String, u32, String) {
    assert_eq!(location.start.line, location.end.line);
    let source = std::fs::read_to_string(repository().join(&location.file)).expect("source file");
    let line = source
        .lines()
        .nth(location.start.line as usize - 1)
        .expect("line exists");
    let text = &line[location.start.column as usize - 1..location.end.column as usize - 1];
    let file = location
        .file
        .strip_prefix(FIXTURES)
        .expect("path is relative to the repository root");
    (file.to_owned(), location.start.line, text.to_owned())
}

fn at(file: &str, line: u32, text: &str) -> (String, u32, String) {
    (file.to_owned(), line, text.to_owned())
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn declarations_cover_name_visibility_and_docs() {
    let extraction = extract("spike");
    let function = declared(&extraction, "spike::a::f");
    assert_eq!(covered(&function.name), at("/spike/src/a.rs", 4, "f"));
    assert_eq!(
        function.visibility.as_ref().map(covered),
        Some(at("/spike/src/a.rs", 4, "pub(crate)"))
    );
    assert_eq!(
        (
            function.declaration.start.line,
            function.declaration.end.line
        ),
        (3, 6)
    );

    let module = declared(&extraction, "spike::b");
    assert_eq!(covered(&module.name), at("/spike/src/lib.rs", 4, "b"));
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn edges_point_at_the_reference() {
    let rich = extract("rich");
    let logic = "/rich/src/logic.rs";
    let outer = "rich::types::Outer";
    assert_eq!(
        covered(reference(
            &rich,
            "rich::logic::run",
            outer,
            RefKind::Signature
        )),
        at(logic, 21, "Outer")
    );
    assert_eq!(
        covered(reference(&rich, outer, "rich::types::Greet", RefKind::Impl)),
        at(logic, 12, "Greet")
    );
    assert_eq!(
        covered(reference(
            &rich,
            outer,
            "rich::types::Inner",
            RefKind::Signature
        )),
        at("/rich/src/types.rs", 8, "Inner")
    );

    let spike = extract("spike");
    assert_eq!(
        covered(reference(
            &spike,
            "spike::b::g",
            "spike::a::f",
            RefKind::Body
        )),
        at("/spike/src/b.rs", 8, "crate::a::f")
    );

    let bounds = extract("bounds");
    assert_eq!(
        covered(reference(
            &bounds,
            "bounds::Sub",
            "bounds::Super",
            RefKind::TraitBound
        )),
        at("/bounds/src/lib.rs", 10, "Super")
    );

    let imports = extract("imports");
    assert_eq!(
        covered(reference(
            &imports,
            "imports::b",
            "imports::a::Thing",
            RefKind::Import
        )),
        at("/imports/src/b.rs", 6, "crate::a::Thing")
    );
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn macro_written_code_points_at_the_macro_call() {
    let extraction = extract("bodymacro");
    assert_eq!(
        covered(reference(
            &extraction,
            "bodymacro::build",
            "bodymacro::make_marker",
            RefKind::Body
        )),
        at("/bodymacro/src/lib.rs", 25, "marker!")
    );

    let generated = declared(&extraction, "bodymacro::Generated");
    assert_eq!(
        covered(&generated.name),
        at("/bodymacro/src/lib.rs", 35, "Generated")
    );
    assert_eq!(generated.visibility, None);
}
