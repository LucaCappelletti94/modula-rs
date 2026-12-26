//! Comparison of two hand-built graphs.

use modula_ir::{
    Crate, CrateGraph, CrateId, Edge, Item, ItemId, ItemKind, Module, ModuleId, ModuleKind,
    RefKind, SCHEMA_VERSION, Visibility,
};
use modula_metrics::compare::{Comparison, compare};
use modula_metrics::weighting::RefKindWeights;

/// The private module at `path`, added with its parents when it is missing.
fn module_at(modules: &mut Vec<Module>, path: &str) -> ModuleId {
    if let Some(module) = modules.iter().find(|module| module.canonical_path == path) {
        return module.id;
    }
    let (parent, name) = match path.rsplit_once("::") {
        Some((parent, name)) => (Some(module_at(modules, parent)), name),
        None => (None, path),
    };
    let id = ModuleId(u32::try_from(modules.len()).unwrap());
    modules.push(Module {
        id,
        crate_id: CrateId(0),
        parent,
        name: name.to_owned(),
        canonical_path: path.to_owned(),
        depth: parent.map_or(0, |parent| modules[parent.index()].depth + 1),
        visibility: Visibility::Private,
        kind: ModuleKind::Mod,
    });
    id
}

/// Builds a crate `k` from `(module, item, visibility)` declarations and
/// `(from, to, kind)` references between `module::item` paths.
fn graph(items: &[(&str, &str, Visibility)], references: &[(&str, &str, RefKind)]) -> CrateGraph {
    let mut modules = Vec::new();
    module_at(&mut modules, "k");
    let mut declared: Vec<Item> = Vec::new();
    for (owner, name, visibility) in items {
        let owning_module = module_at(&mut modules, &format!("k::{owner}"));
        declared.push(Item {
            id: ItemId(u32::try_from(declared.len()).unwrap()),
            canonical_path: format!("k::{owner}::{name}"),
            kind: ItemKind::Function,
            visibility: visibility.clone(),
            owning_module,
            crate_id: CrateId(0),
            has_canonical_path: true,
            reachable_pub_api: false,
            visibility_fixed_by_trait: false,
        });
    }
    let id = |path: &str| {
        declared
            .iter()
            .find(|item| item.canonical_path == format!("k::{path}"))
            .unwrap_or_else(|| panic!("no item {path}"))
            .id
    };
    let edges = references
        .iter()
        .map(|&(from, to, kind)| Edge {
            from: id(from),
            to: id(to),
            kind,
            weight: 1,
        })
        .collect();
    CrateGraph {
        schema_version: SCHEMA_VERSION,
        ra_version: String::new(),
        root_crate: CrateId(0),
        crates: vec![Crate {
            id: CrateId(0),
            name: "k".to_owned(),
            is_local: true,
            root_module: ModuleId(0),
        }],
        modules,
        items: declared,
        edges,
        visibility_needs: Vec::new(),
    }
}

/// One `pub(crate)` item `f` per module, with body references between modules.
fn modules(names: &[&str], dependencies: &[(&str, &str)]) -> CrateGraph {
    let items: Vec<_> = names
        .iter()
        .map(|&name| (name, "f", Visibility::Crate))
        .collect();
    let paths: Vec<_> = dependencies
        .iter()
        .map(|(from, to)| (format!("{from}::f"), format!("{to}::f")))
        .collect();
    let references: Vec<_> = paths
        .iter()
        .map(|(from, to)| (from.as_str(), to.as_str(), RefKind::Body))
        .collect();
    graph(&items, &references)
}

fn run(base: &CrateGraph, head: &CrateGraph) -> Comparison {
    compare(base, head, &RefKindWeights::default()).expect("comparison")
}

/// The module paths around each new cycle.
fn cycles(base: &CrateGraph, head: &CrateGraph) -> Vec<Vec<String>> {
    run(base, head)
        .new_cycles
        .iter()
        .map(|cycle| {
            cycle
                .modules
                .iter()
                .map(|&module| head.module(module).canonical_path.replacen("k::", "", 1))
                .collect()
        })
        .collect()
}

/// The path and the needed visibility of each over-exposed item.
fn exposed(base: &CrateGraph, head: &CrateGraph) -> Vec<(String, Visibility)> {
    run(base, head)
        .over_exposed
        .into_iter()
        .map(|over| (over.path, over.required))
        .collect()
}

#[test]
fn identical_graphs_report_nothing() {
    let g = modules(&["a", "b"], &[("a", "b"), ("b", "a")]);
    let comparison = run(&g, &g);
    assert!(comparison.new_cycles.is_empty());
    assert!(comparison.over_exposed.is_empty());
}

#[test]
fn a_closing_dependency_is_reported_at_its_reference() {
    let base = modules(&["a", "b", "c"], &[("a", "b"), ("b", "c")]);
    let head = modules(&["a", "b", "c"], &[("a", "b"), ("b", "c"), ("c", "a")]);
    let found = run(&base, &head).new_cycles;
    assert_eq!(cycles(&base, &head), [["c", "a", "b"]]);
    assert_eq!(head.item(found[0].from).canonical_path, "k::c::f");
    assert_eq!(head.item(found[0].to).canonical_path, "k::a::f");
    assert_eq!(found[0].kind, RefKind::Body);
}

#[test]
fn an_extra_dependency_inside_a_cycle_is_not_a_new_cycle() {
    let ring = [("a", "b"), ("b", "c"), ("c", "a")];
    let base = modules(&["a", "b", "c"], &ring);
    let head = modules(&["a", "b", "c"], &[ring[0], ring[1], ring[2], ("b", "a")]);
    assert!(cycles(&base, &head).is_empty());
}

#[test]
fn a_cycle_that_gains_a_module_is_reported_through_that_module() {
    let base = modules(&["a", "b", "c"], &[("a", "b"), ("b", "a"), ("b", "c")]);
    let head = modules(
        &["a", "b", "c"],
        &[("a", "b"), ("b", "a"), ("b", "c"), ("c", "b")],
    );
    assert_eq!(cycles(&base, &head), [["c", "b"]]);
}

#[test]
fn a_dependency_that_merges_two_cycles_is_reported_once() {
    let names = ["a", "b", "c", "d"];
    let before = [("a", "b"), ("b", "a"), ("c", "d"), ("d", "c"), ("b", "c")];
    let mut after = before.to_vec();
    after.push(("d", "a"));
    let found = cycles(&modules(&names, &before), &modules(&names, &after));
    assert_eq!(found, [["d", "a", "b", "c"]]);
}

#[test]
fn a_renamed_module_keeps_its_cycle_and_its_items() {
    let base = modules(&["a", "b"], &[("a", "b"), ("b", "a")]);
    let head = modules(&["a", "renamed"], &[("a", "renamed"), ("renamed", "a")]);
    assert!(cycles(&base, &head).is_empty());
    assert!(exposed(&base, &head).is_empty());
}

/// A module whose items each have a private caller next to them.
fn module_with(name: &'static str, items: &[&'static str]) -> CrateGraph {
    let mut declared = vec![(name, "caller", Visibility::Private)];
    declared.extend(items.iter().map(|&item| (name, item, Visibility::Crate)));
    let paths: Vec<_> = items.iter().map(|item| format!("{name}::{item}")).collect();
    let caller = format!("{name}::caller");
    let calls: Vec<_> = paths
        .iter()
        .map(|path| (caller.as_str(), path.as_str(), RefKind::Body))
        .collect();
    graph(&declared, &calls)
}

#[test]
fn a_module_that_shares_only_half_its_items_is_new() {
    let head = graph(
        &[
            ("new", "other", Visibility::Private),
            ("new", "f", Visibility::Crate),
        ],
        &[("new::other", "new::f", RefKind::Body)],
    );
    assert_eq!(
        exposed(&module_with("old", &["f"]), &head),
        [("k::new::f".to_owned(), Visibility::Private)]
    );
}

#[test]
fn only_the_closest_of_two_modules_is_the_renamed_one() {
    let base = module_with("old", &["f", "g"]);
    let head = graph(
        &[
            ("copy", "caller", Visibility::Private),
            ("copy", "f", Visibility::Crate),
            ("renamed", "caller", Visibility::Private),
            ("renamed", "f", Visibility::Crate),
            ("renamed", "g", Visibility::Crate),
        ],
        &[
            ("copy::caller", "copy::f", RefKind::Body),
            ("renamed::caller", "renamed::f", RefKind::Body),
            ("renamed::caller", "renamed::g", RefKind::Body),
        ],
    );
    assert_eq!(
        exposed(&base, &head),
        [("k::copy::f".to_owned(), Visibility::Private)]
    );
}

#[test]
fn the_reported_reference_is_the_one_that_makes_the_dependency() {
    let items = ["a", "b", "c"].map(|module| (module, "f", Visibility::Crate));
    let forward = ("a::f", "b::f", RefKind::Body);
    let base = graph(&items, &[forward]);
    let head = graph(
        &items,
        &[
            forward,
            ("b::f", "c::f", RefKind::Body),
            ("b::f", "a::f", RefKind::Import),
            ("b::f", "a::f", RefKind::Signature),
        ],
    );
    let found = run(&base, &head).new_cycles;
    assert_eq!(found.len(), 1);
    assert_eq!(head.item(found[0].to).canonical_path, "k::a::f");
    assert_eq!(found[0].kind, RefKind::Signature);
}

#[test]
fn a_module_and_its_submodules_form_no_cycle() {
    let names = ["a", "a::x", "a::x::deep"];
    let head = modules(
        &names,
        &[
            ("a", "a::x"),
            ("a::x", "a"),
            ("a", "a::x::deep"),
            ("a::x::deep", "a"),
        ],
    );
    assert!(cycles(&modules(&names, &[]), &head).is_empty());
}

#[test]
fn submodules_of_one_module_form_a_cycle() {
    let names = ["a::x", "a::y"];
    let base = modules(&names, &[("a::x", "a::y")]);
    let head = modules(&names, &[("a::x", "a::y"), ("a::y", "a::x")]);
    assert_eq!(cycles(&base, &head), [["a::y", "a::x"]]);
}

#[test]
fn a_cycle_spread_over_submodules_is_reported_between_their_parents() {
    let names = ["a::w", "a::x::deep", "b::y", "b::z"];
    let forward = ("a::x::deep", "b::y");
    let base = modules(&names, &[forward]);
    let head = modules(&names, &[forward, ("b::z", "a::w")]);
    let found = run(&base, &head).new_cycles;
    assert_eq!(cycles(&base, &head), [["b", "a"]]);
    assert_eq!(head.item(found[0].from).canonical_path, "k::b::z::f");
    assert_eq!(head.item(found[0].to).canonical_path, "k::a::w::f");
}

#[test]
fn a_renamed_parent_without_items_keeps_its_cycle() {
    let base = modules(
        &["old::x", "b::y"],
        &[("old::x", "b::y"), ("b::y", "old::x")],
    );
    let head = modules(
        &["new::x", "b::y"],
        &[("new::x", "b::y"), ("b::y", "new::x")],
    );
    assert!(cycles(&base, &head).is_empty());
}

#[test]
fn a_deleted_module_reports_nothing() {
    let base = modules(&["a", "b", "c"], &[("a", "b"), ("b", "c"), ("c", "a")]);
    let head = modules(&["a", "b"], &[("a", "b")]);
    assert!(cycles(&base, &head).is_empty());
}

#[test]
fn a_crate_absent_from_the_base_reports_its_cycles() {
    let head = modules(&["a", "b"], &[("a", "b"), ("b", "a")]);
    assert_eq!(cycles(&graph(&[], &[]), &head).len(), 1);
}

#[test]
fn imports_alone_close_no_cycle() {
    let items = [("a", "f", Visibility::Crate), ("b", "f", Visibility::Crate)];
    let forward = ("a::f", "b::f", RefKind::Body);
    let base = graph(&items, &[forward]);
    let head = graph(&items, &[forward, ("b::f", "a::f", RefKind::Import)]);
    assert!(cycles(&base, &head).is_empty());
}

#[test]
fn only_new_and_widened_items_are_over_exposed() {
    let items = |widened: Visibility| {
        vec![
            ("a", "caller", Visibility::Private),
            ("a", "old", Visibility::Crate),
            ("a", "widened", widened),
        ]
    };
    let calls = [
        ("a::caller", "a::old", RefKind::Body),
        ("a::caller", "a::widened", RefKind::Body),
    ];
    let base = graph(&items(Visibility::Private), &calls);
    let mut after = items(Visibility::Crate);
    after.push(("a", "new", Visibility::Crate));
    let mut calls = calls.to_vec();
    calls.push(("a::caller", "a::new", RefKind::Body));
    assert_eq!(
        exposed(&base, &graph(&after, &calls)),
        [
            ("k::a::widened".to_owned(), Visibility::Private),
            ("k::a::new".to_owned(), Visibility::Private),
        ]
    );
}

#[test]
fn an_item_without_users_is_not_reported() {
    let head = graph(&[("a", "unused", Visibility::Crate)], &[]);
    assert!(exposed(&graph(&[], &[]), &head).is_empty());
}

#[test]
fn a_type_in_a_visible_signature_is_not_reported() {
    let items = [
        ("a", "Type", Visibility::Crate),
        ("a", "make", Visibility::Crate),
        ("b", "caller", Visibility::Private),
    ];
    let head = graph(
        &items,
        &[
            ("a::make", "a::Type", RefKind::Signature),
            ("b::caller", "a::make", RefKind::Body),
        ],
    );
    let found = exposed(&graph(&[], &[]), &head);
    assert!(found.iter().all(|(path, _)| path != "k::a::Type"));
}

#[test]
fn the_widest_signature_decides_what_a_type_needs() {
    let items = [
        ("a", "Type", Visibility::Public),
        ("a", "private", Visibility::Private),
        ("a", "shared", Visibility::Crate),
    ];
    let private = ("a::private", "a::Type", RefKind::Signature);
    let shared = ("a::shared", "a::Type", RefKind::Signature);
    for users in [[private, shared], [shared, private]] {
        assert_eq!(
            exposed(&graph(&[], &[]), &graph(&items, &users)),
            [("k::a::Type".to_owned(), Visibility::Crate)]
        );
    }
}

#[test]
fn a_moved_item_is_judged_at_its_new_place() {
    let base = graph(
        &[
            ("a", "helper", Visibility::Crate),
            ("b", "caller", Visibility::Private),
        ],
        &[("b::caller", "a::helper", RefKind::Body)],
    );
    let head = graph(
        &[
            ("b", "caller", Visibility::Private),
            ("b", "helper", Visibility::Crate),
        ],
        &[("b::caller", "b::helper", RefKind::Body)],
    );
    assert_eq!(
        exposed(&base, &head),
        [("k::b::helper".to_owned(), Visibility::Private)]
    );
}
