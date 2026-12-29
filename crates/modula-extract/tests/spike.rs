//! Phase 1 spike: prove the IR (items, ownership, and a body-level edge) is
//! producible from rust-analyzer on a real fixture crate.
//!
//! Marked `#[ignore]` because it loads a cargo workspace through rust-analyzer,
//! which needs a toolchain. Run with:
//! `cargo test -p modula-extract -- --include-ignored`.

use std::path::PathBuf;

use modula_extract::RaExtractor;
use modula_extract_api::{ExtractRequest, Extractor};
use modula_ir::{CrateGraph, ItemId, RefKind, Visibility};

fn fixture_manifest(name: &str) -> PathBuf {
    [
        env!("CARGO_MANIFEST_DIR"),
        "tests",
        "fixtures",
        name,
        "Cargo.toml",
    ]
    .iter()
    .collect()
}

fn opts(name: &str) -> ExtractRequest {
    ExtractRequest::new(fixture_manifest(name))
}

/// A normalized, id-independent view of the IR for stable snapshots: paths
/// instead of dense numeric ids, everything sorted.
fn normalized(graph: &CrateGraph) -> serde_json::Value {
    let mut modules: Vec<_> = graph
        .modules
        .iter()
        .map(|m| {
            serde_json::json!({
                "path": m.canonical_path,
                "kind": m.kind,
                "depth": m.depth,
                "visibility": m.visibility,
                "parent": m.parent.map(|p| graph.module(p).canonical_path.clone()),
            })
        })
        .collect();
    modules.sort_by_key(|v| {
        (
            v["path"].as_str().unwrap_or_default().to_owned(),
            v["kind"].as_str().unwrap_or_default().to_owned(),
        )
    });

    let mut items: Vec<_> = graph
        .items
        .iter()
        .map(|i| {
            serde_json::json!({
                "path": i.canonical_path,
                "kind": i.kind,
                "visibility": i.visibility,
                "owning_module": graph.module(i.owning_module).canonical_path,
            })
        })
        .collect();
    items.sort_by_key(|v| v["path"].as_str().unwrap_or_default().to_owned());

    let mut edges: Vec<_> = graph
        .edges
        .iter()
        .map(|e| {
            serde_json::json!({
                "from": graph.item(e.from).canonical_path,
                "to": graph.item(e.to).canonical_path,
                "kind": e.kind,
                "weight": e.weight,
            })
        })
        .collect();
    edges.sort_by_key(|v| {
        (
            v["from"].as_str().unwrap_or_default().to_owned(),
            v["to"].as_str().unwrap_or_default().to_owned(),
        )
    });

    serde_json::json!({ "modules": modules, "items": items, "edges": edges })
}

/// Snapshots a graph with sorted object keys, because `serde_json` keeps
/// insertion order whenever another workspace member enables `preserve_order`.
macro_rules! assert_graph_snapshot {
    ($graph:expr) => {
        insta::with_settings!({ sort_maps => true }, {
            insta::assert_json_snapshot!(normalized(&$graph));
        });
    };
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn spike_captures_body_level_cross_module_edge() {
    let graph = RaExtractor
        .extract(&opts("spike"))
        .expect("extraction succeeds")
        .graph;

    // Items for both functions are present.
    let f = graph
        .items
        .iter()
        .find(|i| i.canonical_path == "spike::a::f")
        .expect("spike::a::f extracted");
    let g = graph
        .items
        .iter()
        .find(|i| i.canonical_path == "spike::b::g")
        .expect("spike::b::g extracted");

    // The crucial assertion: a Body edge from b::g into a::f, captured despite
    // there being no `use` import. This is the edge cargo-modules cannot see.
    let body_edge = graph
        .edges
        .iter()
        .find(|e| e.from == g.id && e.to == f.id)
        .expect("body-level edge b::g -> a::f captured");
    assert_eq!(body_edge.kind, RefKind::Body);

    // Module tree is present with correct depths.
    let module_a = graph
        .modules
        .iter()
        .find(|m| m.canonical_path == "spike::a")
        .expect("module spike::a");
    assert_eq!(module_a.depth, 1);
    assert_eq!(
        graph.module(module_a.parent.unwrap()).canonical_path,
        "spike"
    );

    assert_graph_snapshot!(graph);
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn extraction_is_deterministic() {
    let extract = || {
        normalized(
            &RaExtractor
                .extract(&opts("rich"))
                .expect("extraction succeeds")
                .graph,
        )
    };
    assert_eq!(extract(), extract(), "two extractions must agree");
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn field_access_produces_a_body_edge() {
    let graph = RaExtractor
        .extract(&opts("fields"))
        .expect("extraction succeeds")
        .graph;

    // `read` reaches `Config` only through the `c.value` field access.
    assert!(
        graph.edges.iter().any(|e| {
            graph.item(e.from).canonical_path == "fields::read"
                && graph.item(e.to).canonical_path == "fields::Config"
                && e.kind == RefKind::Body
        }),
        "missing field-access body edge read -> Config"
    );
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn trait_items_impl_bounds_and_impl_trait_produce_edges() {
    let graph = RaExtractor
        .extract(&opts("traits"))
        .expect("extraction succeeds")
        .graph;

    // Trait method signature: `Store::describe(&self) -> Record` (associated
    // items are type-qualified, so the path is `traits::Store::describe`).
    assert!(
        has_edge(
            &graph,
            "traits::Store::describe",
            "traits::Record",
            RefKind::Signature
        ),
        "missing trait method signature edge describe -> Record"
    );
    // Trait default method body: `helper` calls `describe`.
    assert!(
        has_edge(
            &graph,
            "traits::Store::helper",
            "traits::Store::describe",
            RefKind::Body
        ),
        "missing default-body edge helper -> describe"
    );
    // Impl generic bound: `impl<T: Marker> Pair<T>`.
    assert!(
        has_edge(
            &graph,
            "traits::Pair",
            "traits::Marker",
            RefKind::TraitBound
        ),
        "missing impl bound edge Pair -> Marker"
    );
    // impl-Trait return: `provide() -> impl Marker`.
    assert!(
        has_edge(
            &graph,
            "traits::provide",
            "traits::Marker",
            RefKind::Signature
        ),
        "missing impl-Trait return edge provide -> Marker"
    );

    assert_graph_snapshot!(graph);
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn type_containers_partition_a_flat_crate() {
    use modula_ir::ModuleKind;

    let graph = RaExtractor
        .extract(&opts("flat"))
        .expect("extraction succeeds")
        .graph;

    // A Type container exists for each struct, parented to the crate root at
    // depth 1 (the crate has no `mod` declarations).
    let container = |path: &str| {
        graph
            .modules
            .iter()
            .find(|m| m.canonical_path == path && m.kind == ModuleKind::Type)
            .unwrap_or_else(|| panic!("Type container {path} missing"))
    };
    let engine = container("flat::Engine");
    let car = container("flat::Car");
    assert_eq!(graph.module(engine.parent.unwrap()).canonical_path, "flat");
    assert_eq!(engine.depth, 1);

    // The type and its methods are owned by the container.
    let owned_by = |item_path: &str, module_id| {
        let it = graph
            .items
            .iter()
            .find(|i| i.canonical_path == item_path)
            .unwrap_or_else(|| panic!("{item_path} missing"));
        assert_eq!(
            it.owning_module, module_id,
            "{item_path} not in its container"
        );
    };
    owned_by("flat::Engine", engine.id);
    owned_by("flat::Engine::boost", engine.id);
    owned_by("flat::Engine::new", engine.id);
    owned_by("flat::Car", car.id);
    owned_by("flat::Car::drive", car.id);

    // The cross-type body edge survives reparenting.
    assert!(
        has_edge(
            &graph,
            "flat::Car::drive",
            "flat::Engine::boost",
            RefKind::Body
        ),
        "missing cross-type edge drive -> boost"
    );
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn non_local_self_impl_creates_no_container() {
    use modula_ir::ModuleKind;

    let graph = RaExtractor
        .extract(&opts("nonlocal"))
        .expect("extraction succeeds")
        .graph;

    // The trait itself gets a container...
    assert!(
        graph
            .modules
            .iter()
            .any(|m| m.kind == ModuleKind::Type && m.canonical_path == "nonlocal::Doubler"),
        "trait Doubler should get a type container"
    );
    // ...but the foreign primitive `u32` does not.
    assert!(
        !graph
            .modules
            .iter()
            .any(|m| m.kind == ModuleKind::Type && m.name == "u32"),
        "no container for a non-local self type"
    );
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn enum_and_union_fields_produce_signature_edges() {
    use modula_ir::ItemKind;

    let graph = RaExtractor
        .extract(&opts("adts"))
        .expect("extraction succeeds")
        .graph;

    let kind_of = |path: &str| {
        graph
            .items
            .iter()
            .find(|i| i.canonical_path == path)
            .unwrap_or_else(|| panic!("{path} extracted"))
            .kind
    };
    assert_eq!(kind_of("adts::Message"), ItemKind::Enum);
    assert_eq!(kind_of("adts::Raw"), ItemKind::Union);

    // Enum variant fields couple the enum to the local types they carry.
    assert!(
        has_edge(&graph, "adts::Message", "adts::Payload", RefKind::Signature),
        "missing enum variant field edge Message -> Payload"
    );
    assert!(
        has_edge(&graph, "adts::Message", "adts::Header", RefKind::Signature),
        "missing struct-variant field edge Message -> Header"
    );
    // Union fields couple the union to the local types they carry.
    assert!(
        has_edge(&graph, "adts::Raw", "adts::Payload", RefKind::Signature),
        "missing union field edge Raw -> Payload"
    );
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn const_and_static_produce_edges() {
    let graph = RaExtractor
        .extract(&opts("consts"))
        .expect("extraction succeeds")
        .graph;

    // Body edge from a const initializer: `DERIVED = BASE + 1`.
    assert!(
        has_edge(&graph, "consts::DERIVED", "consts::BASE", RefKind::Body),
        "missing initializer body edge DERIVED -> BASE"
    );
    // Signature edge from a static's type: `REGISTRY: Option<Registry>`.
    assert!(
        has_edge(
            &graph,
            "consts::REGISTRY",
            "consts::Registry",
            RefKind::Signature
        ),
        "missing signature edge REGISTRY -> Registry"
    );
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn std_generic_wrappers_resolve_to_local_type_arguments() {
    let graph = RaExtractor
        .extract(&opts("stdgen"))
        .expect("extraction succeeds")
        .graph;

    // Each std-library wrapper (`Vec`, `Option`, `Box`, `Result`) resolves with
    // the sysroot enabled, so the type walk descends into the local argument and
    // emits a signature edge to it.
    assert!(
        has_edge(
            &graph,
            "stdgen::Holder",
            "stdgen::Local",
            RefKind::Signature
        ),
        "missing Vec<Local> field edge Holder -> Local"
    );
    assert!(
        has_edge(&graph, "stdgen::first", "stdgen::Local", RefKind::Signature),
        "missing Option<Local> return edge first -> Local"
    );
    assert!(
        has_edge(&graph, "stdgen::boxed", "stdgen::Local", RefKind::Signature),
        "missing Box<Local> return edge boxed -> Local"
    );
    assert!(
        has_edge(
            &graph,
            "stdgen::fallible",
            "stdgen::Local",
            RefKind::Signature
        ),
        "missing Result<Local, _> ok-arm edge fallible -> Local"
    );
    assert!(
        has_edge(
            &graph,
            "stdgen::fallible",
            "stdgen::Failure",
            RefKind::Signature
        ),
        "missing Result<_, Failure> err-arm edge fallible -> Failure"
    );
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn trait_bounds_produce_bound_edges() {
    let graph = RaExtractor
        .extract(&opts("bounds"))
        .expect("extraction succeeds")
        .graph;

    assert!(
        has_edge(
            &graph,
            "bounds::f",
            "bounds::LocalTrait",
            RefKind::TraitBound
        ),
        "missing f -> LocalTrait bound edge"
    );
    assert!(
        has_edge(
            &graph,
            "bounds::S",
            "bounds::LocalTrait",
            RefKind::TraitBound
        ),
        "missing S -> LocalTrait bound edge"
    );
    assert!(
        has_edge(&graph, "bounds::Sub", "bounds::Super", RefKind::TraitBound),
        "missing Sub -> Super supertrait edge"
    );
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn a_supertrait_counts_once_from_the_trait_that_names_it() {
    let graph = RaExtractor
        .extract(&opts("bounds"))
        .expect("extraction succeeds")
        .graph;
    let supertraits: Vec<_> = graph
        .edges
        .iter()
        .map(|edge| {
            (
                graph.item(edge.from).canonical_path.as_str(),
                graph.item(edge.to).canonical_path.as_str(),
                edge.weight,
            )
        })
        .filter(|(from, ..)| from.starts_with("bounds::Sub"))
        .collect();
    assert_eq!(
        supertraits,
        [
            ("bounds::Sub", "bounds::Super", 1),
            ("bounds::SubSub", "bounds::Sub", 1),
        ]
    );
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn every_item_a_declaration_names_produces_an_edge() {
    let graph = RaExtractor
        .extract(&opts("bounds"))
        .expect("extraction succeeds")
        .graph;

    for (from, to, kind) in [
        ("Holder::Held", "LocalTrait", RefKind::TraitBound),
        ("projected", "Super", RefKind::TraitBound),
        ("Qualified", "Holder", RefKind::TraitBound),
        ("Aliased", "names::Name", RefKind::Signature),
    ] {
        assert!(
            has_edge(
                &graph,
                &format!("bounds::{from}"),
                &format!("bounds::{to}"),
                kind
            ),
            "missing {from} -> {to}"
        );
    }
    assert!(
        !has_edge(
            &graph,
            "bounds::Aliased",
            "bounds::names",
            RefKind::Signature
        ),
        "a path qualifier is not a reference to its module"
    );
    let bound = graph
        .edges
        .iter()
        .find(|edge| {
            edge.kind == RefKind::TraitBound
                && graph.items[edge.from.index()].canonical_path == "bounds::S"
        })
        .expect("S -> LocalTrait edge");
    assert_eq!(bound.weight, 1, "a bound found twice counts once");
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn every_item_an_impl_header_names_produces_an_edge() {
    let graph = RaExtractor
        .extract(&opts("bounds"))
        .expect("extraction succeeds")
        .graph;
    let path = |id: ItemId| graph.items[id.index()].canonical_path.as_str();

    let mut from_wrapper: Vec<_> = graph
        .edges
        .iter()
        .filter(|edge| path(edge.from) == "bounds::Wrapper")
        .map(|edge| (path(edge.to), edge.kind, edge.weight))
        .collect();
    from_wrapper.sort_unstable();
    assert_eq!(
        from_wrapper,
        [
            ("bounds::Convert", RefKind::TraitBound, 1),
            ("bounds::Convert", RefKind::Impl, 1),
            ("bounds::Holder", RefKind::TraitBound, 1),
            ("bounds::Holder::Held", RefKind::Impl, 1),
            ("bounds::Input", RefKind::Impl, 1),
            ("bounds::Output", RefKind::Signature, 1),
            ("bounds::Super", RefKind::TraitBound, 1),
        ]
    );

    let mut needed_elsewhere: Vec<_> = graph
        .visibility_needs
        .iter()
        .filter(|need| {
            need.visible_in.is_some_and(|module| {
                graph.modules[module.index()].canonical_path == "bounds::elsewhere"
            })
        })
        .map(|need| path(need.item))
        .collect();
    needed_elsewhere.sort_unstable();
    assert_eq!(
        needed_elsewhere,
        [
            "bounds::Aliased",
            "bounds::Convert",
            "bounds::Input",
            "bounds::Output",
            "bounds::Super",
        ],
        "an impl sees what its header names, wherever its type is"
    );
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn use_imports_produce_import_edges_from_module_nodes() {
    use modula_ir::ItemKind;

    let graph = RaExtractor
        .extract(&opts("imports"))
        .expect("extraction succeeds")
        .graph;

    // Module `b` is a first-class item.
    let b_module = graph
        .items
        .iter()
        .find(|i| i.canonical_path == "imports::b")
        .expect("module item imports::b");
    assert_eq!(b_module.kind, ItemKind::Module);

    // `use crate::a` and `use crate::a::Thing` produce import edges, even though
    // no item in `b` otherwise references `a`.
    assert!(
        has_edge(&graph, "imports::b", "imports::a", RefKind::Import),
        "missing import edge b -> a"
    );
    assert!(
        has_edge(&graph, "imports::b", "imports::a::Thing", RefKind::Import),
        "missing import edge b -> a::Thing"
    );
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn a_method_belongs_to_the_module_of_its_impl() {
    let graph = RaExtractor
        .extract(&opts("splitimpl"))
        .expect("extraction succeeds")
        .graph;
    let item = |path: &str| {
        graph
            .items
            .iter()
            .find(|item| item.canonical_path == path)
            .unwrap_or_else(|| panic!("{path} extracted"))
    };
    let home = |path: &str| {
        let module = graph.real_module(item(path).owning_module);
        graph.module(module).canonical_path.as_str()
    };
    assert_eq!(home("splitimpl::Db"), "splitimpl");
    assert_eq!(home("splitimpl::kept::Db::kept"), "splitimpl::kept");
    assert_eq!(home("splitimpl::users::Db::used"), "splitimpl::users");
    assert_eq!(home("splitimpl::users::Db::clone"), "splitimpl::users");

    // A method is public with its type, whatever module holds the impl.
    let is_public = |path: &str| item(path).reachable_pub_api;
    assert!(is_public("splitimpl::users::Db::used"));
    assert!(is_public("splitimpl::kept::Exported::exported"));
    assert!(!is_public("splitimpl::kept::Db::kept"));
    assert!(!is_public("splitimpl::kept::Hidden::hidden"));
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn pub_use_reexport_marks_item_as_public_api() {
    let graph = RaExtractor
        .extract(&opts("reexport"))
        .expect("extraction succeeds")
        .graph;

    let is_public = |path: &str| {
        graph
            .items
            .iter()
            .find(|i| i.canonical_path == path)
            .unwrap_or_else(|| panic!("{path} extracted"))
            .reachable_pub_api
    };

    // Every re-export form exposes its target as public API, even though they
    // live in private modules.
    assert!(is_public("reexport::private::Hidden"), "simple pub use");
    assert!(is_public("reexport::private::Nested1"), "nested pub use");
    assert!(is_public("reexport::private::Nested2"), "nested pub use");
    assert!(is_public("reexport::globbed::Globbed"), "glob pub use");
    assert!(
        is_public("reexport::globbed::globbed_fn"),
        "glob pub use fn"
    );
    assert!(is_public("reexport::private::Renamed"), "renamed pub use");

    // Negative cases: pub(crate) and private re-exports do NOT make their
    // targets public API (over-marking would suppress real over-exposure).
    assert!(
        !is_public("reexport::private::OnlyCrate"),
        "pub(crate) use must not be public API"
    );
    assert!(
        !is_public("reexport::private::OnlyPrivate"),
        "private use must not be public API"
    );
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn a_named_reexport_records_where_it_is_visible() {
    let graph = RaExtractor
        .extract(&opts("reexport"))
        .expect("extraction succeeds")
        .graph;
    let mut visible: Vec<(&str, Option<&str>)> = graph
        .visibility_needs
        .iter()
        .map(|need| {
            let module = need.visible_in.map(|id| graph.module(id));
            (
                graph.item(need.item).canonical_path.as_str(),
                module.map(|module| module.canonical_path.as_str()),
            )
        })
        .collect();
    visible.sort_unstable();

    assert_eq!(
        visible,
        [
            ("reexport::private::Hidden", None),
            ("reexport::private::Nested1", None),
            ("reexport::private::Nested2", None),
            ("reexport::private::OnlyCrate", Some("reexport")),
            ("reexport::private::OnlyPath", Some("reexport::outer")),
            ("reexport::private::OnlySuper", Some("reexport::outer")),
            ("reexport::private::Renamed", None),
        ]
    );
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn a_type_named_by_a_public_signature_exposes_its_methods() {
    let graph = RaExtractor
        .extract(&opts("interface"))
        .expect("extraction succeeds")
        .graph;
    let is_public = |path: &str| {
        graph
            .items
            .iter()
            .find(|item| item.canonical_path == path)
            .unwrap_or_else(|| panic!("{path} extracted"))
            .reachable_pub_api
    };

    assert!(is_public("interface::private::Aliased"));
    assert!(is_public("interface::private::Aliased::exposed"));
    assert!(is_public("interface::private::Chained::chained"));
    assert!(is_public("interface::private::Returned::called"));

    assert!(!is_public("interface::private::Aliased::internal"));
    assert!(!is_public("interface::private::Unexposed::unexposed"));
    assert!(!is_public("interface::private::Field"));
    assert!(!is_public("interface::private::Field::hidden"));
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn an_associated_type_is_as_visible_as_its_trait_and_type() {
    let graph = RaExtractor
        .extract(&opts("interface"))
        .expect("extraction succeeds")
        .graph;
    let visibility = |path: &str| {
        &graph
            .items
            .iter()
            .find(|item| item.canonical_path == path)
            .unwrap_or_else(|| panic!("{path} extracted"))
            .visibility
    };

    assert_eq!(
        visibility("interface::private::Returned::Item"),
        &Visibility::Public
    );
    assert_eq!(
        visibility("interface::private::Returned::Checkpoint"),
        &Visibility::Crate
    );
    assert_eq!(
        visibility("interface::private::Local::Checkpoint"),
        &Visibility::Private
    );
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn unit_tests_only_record_what_they_use() {
    let graph = RaExtractor
        .extract(&opts("unittests"))
        .expect("extraction succeeds")
        .graph;

    let mut extracted: Vec<&str> = graph
        .items
        .iter()
        .map(|item| item.canonical_path.as_str())
        .filter(|path| path.starts_with("unittests::code"))
        .collect();
    extracted.sort_unstable();
    assert_eq!(
        extracted,
        [
            "unittests::code",
            "unittests::code::code",
            "unittests::code::compiled_without_tests",
        ]
    );
    assert!(!has_edge(
        &graph,
        "unittests::code",
        "unittests::helper::imported",
        RefKind::Import
    ));

    let mut used: Vec<&str> = graph
        .visibility_needs
        .iter()
        .filter(|need| {
            let holder = need.visible_in.map(|id| graph.module(id));
            holder.is_some_and(|module| module.canonical_path == "unittests::code")
        })
        .map(|need| graph.item(need.item))
        .filter(|item| item.kind != modula_ir::ItemKind::Module)
        .map(|item| item.canonical_path.as_str())
        .collect();
    used.sort_unstable();
    assert_eq!(
        used,
        [
            "unittests::code::code",
            "unittests::helper::Shared",
            "unittests::helper::Shared::method",
            "unittests::helper::imported",
            "unittests::helper::in_file",
            "unittests::helper::in_function",
            "unittests::helper::in_impl",
            "unittests::helper::in_macro",
        ]
    );
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn target_filtering_excludes_tests_and_marks_public_api() {
    let graph = RaExtractor
        .extract(&opts("targets"))
        .expect("extraction succeeds")
        .graph;

    // Only the library crate is analyzed; the integration test target is gone.
    assert_eq!(graph.crates.len(), 1);
    assert_eq!(graph.crates[0].name, "targets");
    let in_crate = |path: &str| path == "targets" || path.starts_with("targets::");
    assert!(
        graph.items.iter().all(|i| in_crate(&i.canonical_path)),
        "found a non-library item: {:?}",
        graph.items.iter().find(|i| !in_crate(&i.canonical_path)),
    );
    assert!(
        !graph
            .items
            .iter()
            .any(|i| i.canonical_path.contains("it_works")),
        "integration-test item leaked into the analysis"
    );

    // Public-API detection: `api::visible` is public API, `internal::hidden` is
    // a pub item inside a private module and is not.
    let visible = graph
        .items
        .iter()
        .find(|i| i.canonical_path == "targets::api::visible")
        .expect("api::visible");
    let hidden = graph
        .items
        .iter()
        .find(|i| i.canonical_path == "targets::internal::hidden")
        .expect("internal::hidden");
    assert!(
        visible.reachable_pub_api,
        "api::visible should be public API"
    );
    assert!(
        !hidden.reachable_pub_api,
        "internal::hidden should not be public API"
    );
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn function_like_proc_macro_in_body_is_resolved() {
    let graph = RaExtractor
        .extract(&opts("procfn"))
        .expect("extraction succeeds")
        .graph;

    // `call_local!()` expands to `local_target()`; the edge exists only via
    // descent into the function-like proc-macro expansion.
    assert!(
        has_edge(
            &graph,
            "procfn::via_function_like",
            "procfn::local_target",
            RefKind::Body
        ),
        "missing body edge via_function_like -> local_target"
    );
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn attribute_proc_macro_rewritten_body_is_resolved() {
    let graph = RaExtractor
        .extract(&opts("procfn"))
        .expect("extraction succeeds")
        .graph;

    // `#[wrap]` rewrites the body to `local_target()`; the edge exists only if
    // the expanded (not the source) body is walked.
    assert!(
        has_edge(
            &graph,
            "procfn::via_attribute",
            "procfn::local_target",
            RefKind::Body
        ),
        "missing body edge via_attribute -> local_target"
    );
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn glob_reexport_chain_marks_item_public_api() {
    let graph = RaExtractor
        .extract(&opts("globchain"))
        .expect("extraction succeeds")
        .graph;

    // `Chained` is reachable only through `pub use relay::*` -> `pub use
    // inner::*`, so following the glob chain is required to mark it public API.
    let chained = graph
        .items
        .iter()
        .find(|i| i.canonical_path == "globchain::inner::Chained")
        .expect("globchain::inner::Chained extracted");
    assert!(
        chained.reachable_pub_api,
        "glob-through-glob chain should expose Chained as public API"
    );
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn derive_macro_generates_impl_edge() {
    let graph = RaExtractor
        .extract(&opts("procderive"))
        .expect("extraction succeeds")
        .graph;

    // `#[derive(Tag)]` expands to `impl Tag for Tagged {}`; with the proc-macro
    // server enabled that generated impl is a real internal `Impl` edge.
    assert!(
        has_edge(
            &graph,
            "procderive::Tagged",
            "procderive::Tag",
            RefKind::Impl
        ),
        "missing derive-generated impl edge Tagged -> Tag"
    );
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn macro_call_body_descent_captures_inner_reference() {
    let graph = RaExtractor
        .extract(&opts("bodymacro"))
        .expect("extraction succeeds")
        .graph;

    // `build`'s only reference to `make_marker` is inside the `marker!()`
    // expansion, so the edge exists only if the body walk descends into macros.
    assert!(
        has_edge(
            &graph,
            "bodymacro::build",
            "bodymacro::make_marker",
            RefKind::Body
        ),
        "missing macro-expansion body edge build -> make_marker"
    );
}

/// Helpers to query edges by canonical path and kind.
fn has_edge(graph: &CrateGraph, from: &str, to: &str, kind: RefKind) -> bool {
    graph.edges.iter().any(|e| {
        graph.item(e.from).canonical_path == from
            && graph.item(e.to).canonical_path == to
            && e.kind == kind
    })
}

fn has_edge_to_containing(
    graph: &CrateGraph,
    from_contains: &str,
    to_contains: &str,
    kind: RefKind,
) -> bool {
    graph.edges.iter().any(|e| {
        graph.item(e.from).canonical_path.contains(from_contains)
            && graph.item(e.to).canonical_path.contains(to_contains)
            && e.kind == kind
    })
}

#[test]
#[ignore = "loads a cargo workspace via rust-analyzer; run with --include-ignored"]
fn rich_captures_signature_impl_and_method_edges() {
    let graph = RaExtractor
        .extract(&opts("rich"))
        .expect("extraction succeeds")
        .graph;

    // Signature edge: struct field `Outer { inner: Inner }`.
    assert!(
        has_edge(
            &graph,
            "rich::types::Outer",
            "rich::types::Inner",
            RefKind::Signature
        ),
        "missing Outer -> Inner signature edge"
    );
    // Impl edge: `impl Greet for Outer`.
    assert!(
        has_edge(
            &graph,
            "rich::types::Outer",
            "rich::types::Greet",
            RefKind::Impl
        ),
        "missing Outer -> Greet impl edge"
    );
    // Signature edge: `fn run(outer: &Outer)`.
    assert!(
        has_edge(
            &graph,
            "rich::logic::run",
            "rich::types::Outer",
            RefKind::Signature
        ),
        "missing run -> Outer signature edge"
    );
    // Body edge: `run` calls `outer.greet()` (method call).
    assert!(
        has_edge_to_containing(&graph, "rich::logic::run", "greet", RefKind::Body),
        "missing run -> greet body edge"
    );
    // Body edge: `greet` calls `self.helper()` (method call).
    assert!(
        has_edge_to_containing(&graph, "greet", "helper", RefKind::Body),
        "missing greet -> helper body edge"
    );

    // The type itself stays in the module that declares it.
    let outer = graph
        .modules
        .iter()
        .find(|m| m.kind == modula_ir::ModuleKind::Type && m.canonical_path == "rich::types::Outer")
        .expect("Outer type container");
    assert_eq!(
        graph.module(outer.parent.unwrap()).canonical_path,
        "rich::types"
    );

    assert_graph_snapshot!(graph);
}
