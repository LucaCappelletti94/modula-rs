//! The rust-analyzer backed [`Extractor`] implementation.
//!
//! Walks every local crate's modules, items, and impl blocks, then derives
//! dependency edges from:
//! - item signatures (function params/returns, struct/enum/union fields, type
//!   aliases) as `Signature` edges,
//! - impl blocks (the implemented trait) as `Impl` edges, and
//! - function bodies (path references and method calls) as `Body` edges.
//!
//! References that resolve outside the local crates are dropped (their targets
//! are not in the item set), which keeps the graph internal to the workspace.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};

use ra_ap_hir::{
    self as hir, AssocItem, CfgAtom, CfgExpr, CfgOptions, Crate, FileRange, GenericDef,
    HasAttrs as _, HasVisibility as _, Impl, Module, ModuleDef, ModuleSource, PathResolution,
    ScopeDef, Semantics,
};
use ra_ap_ide::{Edition, RootDatabase};
use ra_ap_load_cargo::{LoadCargoConfig, ProcMacroServerChoice, load_workspace};
use ra_ap_paths::{AbsPathBuf, Utf8PathBuf};
use ra_ap_project_model::{
    CargoConfig, ProjectManifest, ProjectWorkspace, ProjectWorkspaceKind, RustLibSource,
    TargetDirectoryConfig, TargetKind,
};
use ra_ap_syntax::ast::{HasAttrs as _, HasModuleItem as _, HasName as _, HasVisibility as _};
use ra_ap_syntax::{AstNode as _, SyntaxNode, ast};
use ra_ap_vfs::Vfs;

use modula_ir::{
    Crate as IrCrate, CrateGraph, CrateId, Edge, Item, ItemId, ItemKind, Module as IrModule,
    ModuleId, ModuleKind, RefKind, SCHEMA_VERSION, Visibility, VisibilityNeed,
};

use std::path::{Path, PathBuf};

use modula_extract_api::{ExtractRequest, Extraction, Extractor, Language, Rust};

use crate::SelectionError;
use crate::locate::{self, ItemRanges, Ranges};

/// rust-analyzer version this extractor is pinned against, recorded in the IR
/// for provenance and cache invalidation.
const RA_VERSION: &str = "0.0.336";

/// The rust-analyzer backed extractor.
#[derive(Clone, Copy, Debug, Default)]
pub struct RaExtractor;

/// Rust-specific selection, derived from a language-neutral [`ExtractRequest`].
struct RustOptions {
    manifest_path: PathBuf,
    target_dir_config: TargetDirectoryConfig,
    package: Option<String>,
    workspace: bool,
}

// `RaExtractor` implements `Extractor` directly because rust-analyzer already
// hands it a fully resolved model, so it does not use the `Frontend` plus builder
// path. Do not also implement `Frontend` for it: the blanket
// `impl<F: Frontend> Extractor for F` would then overlap this impl (E0119).
impl Extractor for RaExtractor {
    fn language_id(&self) -> &'static str {
        Rust::ID
    }

    fn detect(&self, root: &Path) -> bool {
        root.join("Cargo.toml").is_file()
            || (root.is_file() && root.file_name().is_some_and(|n| n == "Cargo.toml"))
    }

    fn extract(&self, req: &ExtractRequest) -> anyhow::Result<Extraction> {
        let opts = RustOptions {
            manifest_path: resolve_manifest(&req.root)?,
            target_dir_config: match &req.options.build_dir {
                Some(directory) => {
                    TargetDirectoryConfig::Directory(absolute_path(directory)?.into())
                }
                None => TargetDirectoryConfig::None,
            },
            package: req.options.member.clone(),
            workspace: req.options.all_members,
        };
        self.extract_rust(&opts)
    }
}

/// Resolves a user path (a directory or a `Cargo.toml`) to a manifest path.
fn resolve_manifest(root: &Path) -> anyhow::Result<PathBuf> {
    if root.is_dir() {
        let manifest = root.join("Cargo.toml");
        anyhow::ensure!(
            manifest.is_file(),
            "no Cargo.toml found in {}",
            root.display()
        );
        Ok(manifest)
    } else if root.is_file() {
        Ok(root.to_path_buf())
    } else {
        anyhow::bail!("path does not exist: {}", root.display())
    }
}

impl RaExtractor {
    fn extract_rust(&self, opts: &RustOptions) -> anyhow::Result<Extraction> {
        // The sysroot is always enabled so std-library generic wrappers (`Vec`,
        // `Option`, `Box`, `Result`, ...) resolve. This lets the type walk
        // descend into a local type argument like `Vec<Local>` and emit the edge
        // to `Local`. Without it those wrappers are unknown and the local
        // argument is invisible. The cost is a roughly fixed ~4s/~500MB per run
        // (release) for loading and indexing std.
        let cargo_config = CargoConfig {
            sysroot: Some(RustLibSource::Discover),
            // Unit tests are read for the items they use, see `walk_tests`.
            set_test: true,
            target_dir_config: opts.target_dir_config.clone(),
            ..Default::default()
        };
        let load_config = LoadCargoConfig {
            // Runs `cargo check` to populate build-script `OUT_DIR`s and, crucially,
            // to discover the compiled proc-macro dylibs the server dlopens. Derive
            // and other proc-macro expansion does not happen without this.
            load_out_dirs_from_check: true,
            with_proc_macro_server: ProcMacroServerChoice::Sysroot,
            prefill_caches: false,
            num_worker_threads: 1,
            proc_macro_processes: 1,
        };
        let progress = |_: String| {};

        // Resolve the manifest, load the project workspace (kept so we can read
        // its cargo target metadata), and pick the lib/bin target roots to keep.
        let manifest_abs = absolute_path(&opts.manifest_path)?;
        let manifest_path = Path::new(manifest_abs.as_str());
        let repository = locate::repository_root(manifest_path.parent().unwrap_or(manifest_path));
        let manifest = ProjectManifest::discover_single(manifest_abs.as_path())?;
        let mut workspace = ProjectWorkspace::load(manifest, &cargo_config, &progress)?;
        let selection = select_targets(&workspace, &manifest_abs, opts)?;

        // The low-level `load_workspace` (unlike `load_workspace_at`) does not act
        // on `load_out_dirs_from_check`; it expects build scripts to be attached
        // already. Running them builds the proc-macro dylibs the server dlopens
        // and populates build-script `OUT_DIR`s, without which no proc-macro
        // (derives included) ever expands.
        if load_config.load_out_dirs_from_check {
            let build_scripts = workspace.run_build_scripts(&cargo_config, &progress)?;
            workspace.set_build_scripts(build_scripts);
        }

        let (db, vfs, _proc_macro) =
            load_workspace(workspace, &cargo_config.extra_env, &load_config)?;

        // rust-analyzer's trait solver requires the database to be attached to
        // the current thread for the duration of any HIR query.
        hir::attach_db(&db, || {
            // Keep only the crates whose root file is a selected lib/bin target,
            // ordered deterministically with the root lib crate first.
            let mut kept: Vec<Crate> = Crate::all(&db)
                .into_iter()
                .filter(|krate| {
                    crate_root_path(&db, &vfs, *krate)
                        .is_some_and(|path| selection.roots.contains(&path))
                })
                .collect();
            kept.sort_by_key(|krate| crate_root_path(&db, &vfs, *krate).unwrap_or_default());
            if let Some(lib) = &selection.lib_root
                && let Some(pos) = kept.iter().position(|krate| {
                    crate_root_path(&db, &vfs, *krate).as_deref() == Some(lib.as_str())
                })
            {
                let lib_crate = kept.remove(pos);
                kept.insert(0, lib_crate);
            }

            if kept.is_empty() {
                anyhow::bail!("no analyzable lib/bin crates were selected");
            }

            let mut builder = Builder::new(&db);
            for krate in &kept {
                builder.add_crate(*krate);
            }
            for krate in &kept {
                builder.add_impls(*krate);
            }
            builder.add_trait_items();
            builder.add_type_containers();
            builder.add_signature_edges();
            builder.add_trait_bound_edges();
            builder.add_import_edges();
            builder.collect_reexports();
            builder.walk_bodies();
            builder.walk_tests();

            let mut ranges = std::mem::take(&mut builder.ranges);
            let written = builder.locate(&mut ranges);
            for (from, to, kind) in written.edges {
                builder.add_edge(from, to, kind);
            }
            builder.visibility_needs.extend(written.needs);
            Ok(Extraction {
                graph: builder.finish(),
                locations: ranges.into_source_map(&db, &vfs, &repository),
            })
        })
    }
}

/// Where a `use` declaration is written and how far it is visible.
struct UseSite<'a> {
    module: Module,
    module_id: ModuleId,
    scope: &'a HashMap<String, ModuleDef>,
    edition: Edition,
    /// The module within which the `use` is visible, `None` for a plain `pub`.
    visible_in: Option<ModuleId>,
    /// Whether only unit tests compile the `use`.
    test_only: bool,
}

/// What the text of the declarations shows beyond their resolved types and
/// bounds.
#[derive(Default)]
struct Written {
    /// References such as the bound of an associated type.
    edges: Vec<(ItemId, ItemId, RefKind)>,
    /// Items named by an impl outside the module of its type.
    needs: Vec<VisibilityNeed>,
}

/// A piece of code that only unit tests compile.
enum TestCode {
    Module(Module),
    Impl(Impl),
    Item(ModuleDef),
}

/// Accumulates the IR while walking the rust-analyzer HIR.
struct Builder<'db> {
    db: &'db RootDatabase,
    crates: Vec<IrCrate>,
    modules: Vec<IrModule>,
    items: Vec<Item>,
    /// Maps a hir crate to its dense [`CrateId`].
    crate_ids: HashMap<Crate, CrateId>,
    /// Maps a hir module to its dense [`ModuleId`].
    module_ids: HashMap<Module, ModuleId>,
    /// Maps a hir item to its dense [`ItemId`] (the node-identity map).
    item_ids: HashMap<ModuleDef, ItemId>,
    /// Every item's def paired with its id, for signature walking.
    defs: Vec<(ModuleDef, ItemId)>,
    /// Functions paired with their item id, for the body-walk pass.
    functions: Vec<(hir::Function, ItemId)>,
    /// Const/static items paired with their item id, for walking initializers.
    value_bodies: Vec<(ItemId, ValueBody)>,
    /// `pub use` re-exports: `(re-exporting module, target item)`, including
    /// nested and glob re-exports.
    reexports: Vec<(ModuleId, ItemId)>,
    /// How visible items must stay beyond their edges.
    visibility_needs: BTreeSet<VisibilityNeed>,
    /// For each associated item or enum variant, the [`ItemId`] of the type it
    /// belongs to. Drives the per-type containers added by
    /// [`add_type_containers`](Self::add_type_containers).
    assoc_owner: BTreeMap<ItemId, ItemId>,
    /// The unit test code left out of the graph, each with the module that
    /// holds it.
    tests: Vec<(TestCode, ModuleId)>,
    /// Edge multiplicities, keyed by `(from, to, kind)`.
    edges: BTreeMap<(ItemId, ItemId, RefKind), u32>,
    /// Where items and edges are written.
    ranges: Ranges,
}

impl<'db> Builder<'db> {
    fn new(db: &'db RootDatabase) -> Self {
        Self {
            db,
            crates: Vec::new(),
            modules: Vec::new(),
            items: Vec::new(),
            crate_ids: HashMap::new(),
            module_ids: HashMap::new(),
            item_ids: HashMap::new(),
            defs: Vec::new(),
            functions: Vec::new(),
            value_bodies: Vec::new(),
            reexports: Vec::new(),
            visibility_needs: BTreeSet::new(),
            assoc_owner: BTreeMap::new(),
            tests: Vec::new(),
            edges: BTreeMap::new(),
            ranges: Ranges::default(),
        }
    }

    fn add_crate(&mut self, krate: Crate) {
        let crate_id = CrateId(self.crates.len() as u32);
        self.crate_ids.insert(krate, crate_id);
        let edition = krate.edition(self.db);
        let name = crate_name(self.db, krate);
        let root = krate.root_module(self.db);

        let root_module_id = ModuleId(self.modules.len() as u32);
        self.crates.push(IrCrate {
            id: crate_id,
            name,
            is_local: true,
            root_module: root_module_id,
        });

        self.add_module(root, crate_id, None, edition);
    }

    fn add_module(
        &mut self,
        module: Module,
        crate_id: CrateId,
        parent: Option<ModuleId>,
        edition: Edition,
    ) {
        let id = ModuleId(self.modules.len() as u32);
        self.module_ids.insert(module, id);

        let name = if module.is_crate_root(self.db) {
            String::new()
        } else {
            module
                .name(self.db)
                .map(|n| n.display(self.db, edition).to_string())
                .unwrap_or_default()
        };
        let canonical_path = module_path(self.db, module, edition);
        let depth = parent.map_or(0, |_| {
            (module.path_to_root(self.db).len() as u32).saturating_sub(1)
        });
        let visibility = map_visibility(self.db, module.visibility(self.db), module, edition);

        self.modules.push(IrModule {
            id,
            crate_id,
            parent,
            name,
            canonical_path: canonical_path.clone(),
            depth,
            visibility: visibility.clone(),
            kind: ModuleKind::Mod,
        });

        // The module is also a first-class item so that `use` imports have a
        // source node and `use module` targets resolve. It owns itself, so its
        // import edges aggregate as this module depending on the target.
        let module_item_id = ItemId(self.items.len() as u32);
        self.item_ids
            .insert(ModuleDef::Module(module), module_item_id);
        self.items.push(Item {
            id: module_item_id,
            canonical_path,
            kind: ItemKind::Module,
            visibility,
            owning_module: id,
            crate_id,
            has_canonical_path: true,
            reachable_pub_api: false,
            visibility_fixed_by_trait: false,
        });

        for def in module.declarations(self.db) {
            if matches!(def, ModuleDef::Module(_)) {
                continue;
            }
            self.add_item(def, crate_id, id, module, edition, None);
        }

        for child in module.children(self.db) {
            if self.is_test_only(ModuleDef::Module(child)) {
                self.tests.push((TestCode::Module(child), id));
            } else {
                self.add_module(child, crate_id, Some(id), edition);
            }
        }
    }

    /// Walks every impl block in `krate`, adding its associated items and an
    /// `Impl` edge from the implementing type to the implemented trait.
    fn add_impls(&mut self, krate: Crate) {
        let crate_id = self.crate_ids[&krate];
        let edition = krate.edition(self.db);
        for imp in Impl::all_in_crate(self.db, krate) {
            let module = imp.module(self.db);
            let Some(&owning) = self.module_ids.get(&module) else {
                continue;
            };
            if self.is_test_impl(imp) {
                self.tests.push((TestCode::Impl(imp), owning));
                continue;
            }

            // Associated items are qualified by the implementing type, so an
            // inherent or trait impl method reads `module::SelfType::method`.
            let self_adt = imp.self_ty(self.db).as_adt();
            let self_name =
                self_adt.map(|adt| adt.name(self.db).display(self.db, edition).to_string());
            // The implementing type's item id (None for impls on non-local or
            // non-ADT self types, e.g. generic params or primitives); used to
            // cluster the associated items under the type's container.
            let self_type_id =
                self_adt.and_then(|adt| self.item_ids.get(&ModuleDef::from(adt)).copied());

            // Members of a trait impl take their visibility from the trait and
            // cannot be narrowed, so the over-exposure metric must skip them.
            // Inherent impl methods carry no trait and stay narrowable.
            let implemented = imp.trait_(self.db);

            for assoc in imp.items(self.db) {
                let def = match assoc {
                    AssocItem::Function(f) => ModuleDef::Function(f),
                    AssocItem::Const(c) => ModuleDef::Const(c),
                    AssocItem::TypeAlias(t) => ModuleDef::TypeAlias(t),
                };
                self.add_item(def, crate_id, owning, module, edition, self_name.as_deref());
                if let Some(&assoc_id) = self.item_ids.get(&def) {
                    if let Some(type_id) = self_type_id {
                        self.assoc_owner.insert(assoc_id, type_id);
                    }
                    if let Some(trait_) = implemented {
                        let item = &mut self.items[assoc_id.index()];
                        item.visibility_fixed_by_trait = true;
                        // The type behind an associated type is part of the
                        // interface that the trait and the implementing type share.
                        if matches!(def, ModuleDef::TypeAlias(_)) {
                            let of_trait = trait_.visibility(self.db);
                            let of_type = self_adt.map(|adt| adt.visibility(self.db));
                            item.visibility = std::iter::once(of_trait)
                                .chain(of_type)
                                .map(|it| map_visibility(self.db, it, module, edition))
                                .min_by_key(Visibility::restrictiveness)
                                .unwrap_or(Visibility::Private);
                        }
                    }
                }
            }

            // From the implementing type: an `Impl` edge to the implemented
            // trait, and `TraitBound` edges to the traits in the impl's bounds.
            if let Some(self_adt) = imp.self_ty(self.db).as_adt()
                && let Some(&from) = self.item_ids.get(&ModuleDef::from(self_adt))
            {
                for (to, kind) in self.impl_traits(imp) {
                    self.add_edge(from, to, kind);
                }
            }
        }
    }

    /// The trait `imp` implements and the traits its type parameters must have.
    fn impl_traits(&self, imp: Impl) -> Vec<(ItemId, RefKind)> {
        let implemented = imp.trait_(self.db).map(|it| (it, RefKind::Impl));
        let bounds = GenericDef::Impl(imp)
            .type_or_const_params(self.db)
            .into_iter()
            .filter_map(|param| param.as_type_param(self.db))
            .flat_map(|param| param.trait_bounds(self.db))
            .map(|it| (it, RefKind::TraitBound));
        implemented
            .into_iter()
            .chain(bounds)
            .filter_map(|(it, kind)| Some((*self.item_ids.get(&ModuleDef::Trait(it))?, kind)))
            .collect()
    }

    /// Walks every trait's associated items (methods, consts, types), adding them
    /// as first-class items so their signatures, default bodies, and bounds
    /// contribute edges. The mirror of [`add_impls`](Self::add_impls).
    fn add_trait_items(&mut self) {
        let traits: Vec<hir::Trait> = self
            .defs
            .iter()
            .filter_map(|(def, _)| match def {
                ModuleDef::Trait(t) => Some(*t),
                _ => None,
            })
            .collect();
        for trait_ in traits {
            let module = trait_.module(self.db);
            let Some(&owning) = self.module_ids.get(&module) else {
                continue;
            };
            let Some(&crate_id) = self.crate_ids.get(&module.krate(self.db)) else {
                continue;
            };
            let edition = module.krate(self.db).edition(self.db);
            // Trait items are qualified by the trait, e.g. `module::Trait::method`.
            let trait_name = trait_.name(self.db).display(self.db, edition).to_string();
            let trait_id = self.item_ids.get(&ModuleDef::Trait(trait_)).copied();
            for assoc in trait_.items(self.db) {
                let def = match assoc {
                    AssocItem::Function(f) => ModuleDef::Function(f),
                    AssocItem::Const(c) => ModuleDef::Const(c),
                    AssocItem::TypeAlias(t) => ModuleDef::TypeAlias(t),
                };
                self.add_item(def, crate_id, owning, module, edition, Some(&trait_name));
                if let Some(&assoc_id) = self.item_ids.get(&def) {
                    // Default trait methods/consts/types cluster with the trait.
                    if let Some(type_id) = trait_id {
                        self.assoc_owner.insert(assoc_id, type_id);
                    }
                    // A trait's own items take their visibility from the trait, so
                    // they are not independently narrowable either.
                    self.items[assoc_id.index()].visibility_fixed_by_trait = true;
                }
            }
        }
    }

    /// Moves each type and its associated items into synthetic containers, one
    /// beneath every `mod` that holds the type or an impl of it, so a type and
    /// its methods cluster without leaving the module they are written in.
    fn add_type_containers(&mut self) {
        let mut containers: HashMap<(ItemId, ModuleId), ModuleId> = HashMap::new();
        for item in &mut self.items {
            if matches!(
                item.kind,
                ItemKind::Struct | ItemKind::Enum | ItemKind::Union | ItemKind::Trait
            ) {
                let module = item.owning_module;
                let container = push_type_container(&mut self.modules, item, module);
                containers.insert((item.id, module), container);
                item.owning_module = container;
            }
        }
        for (&assoc, &owner) in &self.assoc_owner {
            let module = self.items[assoc.index()].owning_module;
            let container = *containers.entry((owner, module)).or_insert_with(|| {
                push_type_container(&mut self.modules, &self.items[owner.index()], module)
            });
            self.items[assoc.index()].owning_module = container;
        }
    }

    fn add_item(
        &mut self,
        def: ModuleDef,
        crate_id: CrateId,
        owning_module: ModuleId,
        owning_hir_module: Module,
        edition: Edition,
        qualifier: Option<&str>,
    ) {
        if self.item_ids.contains_key(&def) {
            return;
        }
        let Some(kind) = item_kind(def) else {
            return;
        };
        if self.is_test_only(def) {
            self.tests.push((TestCode::Item(def), owning_module));
            return;
        }
        let id = ItemId(self.items.len() as u32);
        self.item_ids.insert(def, id);
        self.defs.push((def, id));

        let crate_name = self.crates[crate_id.index()].name.clone();
        let (canonical_path, has_canonical_path) = match def.canonical_path(self.db, edition) {
            // Associated items are otherwise module-qualified (`m::method`), which
            // collides when two types in a module have a same-named method. Insert
            // the implementing type or trait so the path reads `m::Type::method`.
            Some(relative) => {
                let relative =
                    qualifier.map_or(relative.clone(), |q| qualify_assoc_path(&relative, q));
                (format!("{crate_name}::{relative}"), true)
            }
            None => (
                synthetic_path(self.db, def, owning_module, id, edition),
                false,
            ),
        };
        let visibility =
            map_visibility(self.db, def.visibility(self.db), owning_hir_module, edition);

        self.items.push(Item {
            id,
            canonical_path,
            kind,
            visibility,
            owning_module,
            crate_id,
            has_canonical_path,
            reachable_pub_api: false,
            visibility_fixed_by_trait: false,
        });

        match def {
            ModuleDef::Function(function) => self.functions.push((function, id)),
            ModuleDef::Const(c) => self.value_bodies.push((id, ValueBody::Const(c))),
            ModuleDef::Static(s) => self.value_bodies.push((id, ValueBody::Static(s))),
            _ => {}
        }
    }

    /// Adds `Signature` edges from each item to the local types and traits named
    /// in its signature.
    fn add_signature_edges(&mut self) {
        for (def, from) in self.defs.clone() {
            match def {
                ModuleDef::Function(function) => {
                    for param in function.params_without_self(self.db) {
                        self.push_type_edges(from, param.ty(), RefKind::Signature);
                    }
                    let return_type = function.ret_type(self.db);
                    self.push_type_edges(from, &return_type, RefKind::Signature);
                }
                ModuleDef::Adt(hir::Adt::Struct(s)) => {
                    for field in s.fields(self.db) {
                        let ty = field.ty(self.db);
                        self.push_type_edges(from, &ty, RefKind::Signature);
                    }
                }
                ModuleDef::Adt(hir::Adt::Union(u)) => {
                    for field in u.fields(self.db) {
                        let ty = field.ty(self.db);
                        self.push_type_edges(from, &ty, RefKind::Signature);
                    }
                }
                ModuleDef::Adt(hir::Adt::Enum(e)) => {
                    for variant in e.variants(self.db) {
                        for field in variant.fields(self.db) {
                            let ty = field.ty(self.db);
                            self.push_type_edges(from, &ty, RefKind::Signature);
                        }
                    }
                }
                ModuleDef::TypeAlias(t) => {
                    let ty = t.ty(self.db);
                    self.push_type_edges(from, &ty, RefKind::Signature);
                }
                ModuleDef::Const(c) => {
                    let ty = c.ty(self.db);
                    self.push_type_edges(from, &ty, RefKind::Signature);
                }
                ModuleDef::Static(s) => {
                    let ty = s.ty(self.db);
                    self.push_type_edges(from, &ty, RefKind::Signature);
                }
                _ => {}
            }
        }
    }

    /// Adds `Import` edges from each module item to the local items it brings
    /// into scope via `use` (including globs).
    fn add_import_edges(&mut self) {
        let modules: Vec<Module> = self.module_ids.keys().copied().collect();
        for module in modules {
            let from = self.item_ids[&ModuleDef::Module(module)];
            let edition = module.krate(self.db).edition(self.db);
            let test_only = self.test_only_imports(module);
            for (name, scope_def) in module.scope(self.db, None) {
                if test_only.contains(&name.display(self.db, edition).to_string()) {
                    continue;
                }
                let ScopeDef::ModuleDef(def) = scope_def else {
                    continue;
                };
                // Items declared in (or as a submodule of) this module are not
                // imports.
                if def.module(self.db) == Some(module) {
                    continue;
                }
                if let Some(&to) = self.item_ids.get(&def) {
                    self.add_edge(from, to, RefKind::Import);
                }
            }
        }
    }

    /// Records the re-exports of every module, handling simple (`pub use a::B`),
    /// nested (`pub use a::{B, C}`), and glob (`pub use a::*`) ones.
    fn collect_reexports(&mut self) {
        let modules: Vec<(Module, ModuleId)> =
            self.module_ids.iter().map(|(m, id)| (*m, *id)).collect();
        for (module, module_id) in modules {
            let edition = module.krate(self.db).edition(self.db);
            let scope = self.scope_map(module, edition);
            for use_item in module_use_items(self.db, module) {
                let Some(visibility) = use_item.visibility() else {
                    continue;
                };
                let kind = visibility.kind();
                let is_pub = matches!(kind, ast::VisibilityKind::Pub);
                let within = match kind {
                    ast::VisibilityKind::PubCrate => {
                        Some(module.krate(self.db).root_module(self.db))
                    }
                    ast::VisibilityKind::PubSuper => module.parent(self.db),
                    ast::VisibilityKind::In(path) => {
                        self.resolve_module_path(module, &scope, edition, &path_segments(path))
                    }
                    ast::VisibilityKind::Pub | ast::VisibilityKind::PubSelf => None,
                };
                let visible_in = within.and_then(|it| self.module_ids.get(&it).copied());
                if visible_in.is_none() && !is_pub {
                    continue;
                }
                let site = UseSite {
                    module,
                    module_id,
                    scope: &scope,
                    edition,
                    visible_in,
                    test_only: self.is_test_use(module.krate(self.db), &use_item),
                };
                if let Some(tree) = use_item.use_tree() {
                    self.collect_use_tree(&site, &tree, &[]);
                }
            }
        }
    }

    /// Recursively walks a use tree, recording each re-exported local item.
    /// `prefix` is the path accumulated from enclosing nested trees.
    fn collect_use_tree(&mut self, site: &UseSite<'_>, tree: &ast::UseTree, prefix: &[String]) {
        let mut full = prefix.to_vec();
        full.extend(tree.path().map(path_segments).unwrap_or_default());

        if let Some(list) = tree.use_tree_list() {
            for subtree in list.use_trees() {
                self.collect_use_tree(site, &subtree, &full);
            }
        } else if tree.star_token().is_some() {
            if site.visible_in.is_some() || site.test_only {
                return;
            }
            // `pub use prefix::*`: re-export the public items of `prefix`. Use the
            // target's fully resolved scope (not just its declarations) so the
            // glob follows `prefix`'s own re-exports, including chains through
            // further globs. Items the target only re-exports privately keep a
            // non-public original visibility and are filtered out; untracked
            // (external/std) items are dropped by the `item_ids` lookup.
            if let Some(target) =
                self.resolve_module_path(site.module, site.scope, site.edition, &full)
            {
                for (_name, scope_def) in target.scope(self.db, None) {
                    let ScopeDef::ModuleDef(def) = scope_def else {
                        continue;
                    };
                    if matches!(def.visibility(self.db), hir::Visibility::Public)
                        && let Some(&to) = self.item_ids.get(&def)
                    {
                        self.reexports.push((site.module_id, to));
                    }
                }
            }
        } else {
            // `pub use prefix::Item [as Alias]`: the name brought into scope is
            // the alias or the path's last segment.
            let name = tree
                .rename()
                .and_then(|r| r.name())
                .map(|n| n.text().to_string())
                .or_else(|| full.last().cloned());
            if let Some(name) = name
                && let Some(def) = site.scope.get(&name)
                && let Some(&to) = self.item_ids.get(def)
            {
                self.visibility_needs.insert(VisibilityNeed {
                    item: to,
                    visible_in: site.visible_in,
                });
                if site.visible_in.is_none() && !site.test_only {
                    self.reexports.push((site.module_id, to));
                }
            }
        }
    }

    /// Builds a `name -> ModuleDef` map of a module's scope.
    fn scope_map(&self, module: Module, edition: Edition) -> HashMap<String, ModuleDef> {
        module
            .scope(self.db, None)
            .into_iter()
            .filter_map(|(name, scope_def)| match scope_def {
                ScopeDef::ModuleDef(def) => Some((name.display(self.db, edition).to_string(), def)),
                _ => None,
            })
            .collect()
    }

    /// Resolves a path (the segments of a glob's prefix) to a module, following
    /// `crate`/`self`/`super` and descending through child modules.
    fn resolve_module_path(
        &self,
        module: Module,
        scope: &HashMap<String, ModuleDef>,
        edition: Edition,
        segments: &[String],
    ) -> Option<Module> {
        let (first, rest) = segments.split_first()?;
        let mut current = match first.as_str() {
            "crate" => module.krate(self.db).root_module(self.db),
            "self" => module,
            "super" => module.parent(self.db)?,
            name => match scope.get(name)? {
                ModuleDef::Module(m) => *m,
                _ => return None,
            },
        };
        for segment in rest {
            if segment == "super" {
                current = current.parent(self.db)?;
                continue;
            }
            current = current.children(self.db).find(|child| {
                child
                    .name(self.db)
                    .is_some_and(|n| n.display(self.db, edition).to_string() == *segment)
            })?;
        }
        Some(current)
    }

    /// Adds `TraitBound` edges from each item to the local traits named in its
    /// generic bounds, where-clauses, and (for traits) supertraits.
    fn add_trait_bound_edges(&mut self) {
        for (def, from) in self.defs.clone() {
            let generic = match def {
                ModuleDef::Function(f) => Some(GenericDef::Function(f)),
                ModuleDef::Adt(adt) => Some(GenericDef::Adt(adt)),
                ModuleDef::Trait(t) => Some(GenericDef::Trait(t)),
                ModuleDef::TypeAlias(t) => Some(GenericDef::TypeAlias(t)),
                _ => None,
            };

            let mut traits: Vec<hir::Trait> = Vec::new();
            if let Some(generic) = generic {
                for param in generic.type_or_const_params(self.db) {
                    if let Some(type_param) = param.as_type_param(self.db) {
                        traits.extend(type_param.trait_bounds(self.db));
                    }
                }
            }
            if let ModuleDef::Trait(trait_) = def {
                for supertrait in trait_.all_supertraits(self.db) {
                    if supertrait != trait_ {
                        traits.push(supertrait);
                    }
                }
            }

            for trait_ in traits {
                if let Some(&to) = self.item_ids.get(&ModuleDef::Trait(trait_)) {
                    self.add_edge(from, to, RefKind::TraitBound);
                }
            }
        }
    }

    /// Walks a type and adds an edge to each local ADT or trait it names.
    fn push_type_edges(&mut self, from: ItemId, ty: &hir::Type<'db>, kind: RefKind) {
        let mut targets: Vec<ModuleDef> = Vec::new();
        ty.strip_references().walk(self.db, |t| {
            if let Some(adt) = t.as_adt() {
                targets.push(ModuleDef::from(adt));
            } else if let Some(trait_) = t.as_dyn_trait() {
                targets.push(ModuleDef::Trait(trait_));
            } else if let Some(impl_traits) = t.as_impl_traits(self.db) {
                // `impl Trait` positions resolve to their bound traits.
                targets.extend(impl_traits.map(ModuleDef::Trait));
            }
        });
        for target in targets {
            if let Some(&to) = self.item_ids.get(&target) {
                self.add_edge(from, to, kind);
            }
        }
    }

    /// Resolves references inside each function body and each const/static
    /// initializer to item-level `Body` edges. Each body is processed in
    /// isolation so one malformed body cannot sink the whole extraction.
    fn walk_bodies(&mut self) {
        let sema = Semantics::new(self.db);
        let db = self.db;

        let functions = self.functions.clone();
        for (function, from) in functions {
            let item_ids = &self.item_ids;
            let resolved = catch_unwind(AssertUnwindSafe(|| {
                body_targets(&sema, db, item_ids, function)
            }));
            if let Ok(targets) = resolved {
                self.add_body_edges(from, targets);
            }
        }

        let value_bodies = self.value_bodies.clone();
        for (from, value) in value_bodies {
            let item_ids = &self.item_ids;
            let resolved = catch_unwind(AssertUnwindSafe(|| {
                value_init_targets(&sema, db, item_ids, value)
            }));
            if let Ok(targets) = resolved {
                self.add_body_edges(from, targets);
            }
        }
    }

    /// Records every item the unit tests use, which must stay visible in the
    /// module that holds them. The tests themselves are not part of the graph.
    fn walk_tests(&mut self) {
        let sema = Semantics::new(self.db);
        let mut pending = std::mem::take(&mut self.tests);
        let mut needs = Vec::new();
        for (&module, &id) in &self.module_ids {
            let krate = module.krate(self.db);
            sema.module_definition_node(module);
            for use_item in module_use_items(self.db, module) {
                if self.is_test_use(krate, &use_item) {
                    needs.extend(self.needs_in(id, &sema, use_item.syntax()));
                }
            }
        }
        while let Some((code, holder)) = pending.pop() {
            let node = match code {
                TestCode::Module(module) => {
                    let files = module.children(self.db).filter(|it| !it.is_inline(self.db));
                    pending.extend(files.map(|child| (TestCode::Module(child), holder)));
                    Some(sema.module_definition_node(module).value)
                }
                TestCode::Impl(imp) => sema.source(imp).map(|it| it.value.syntax().clone()),
                TestCode::Item(def) => definition_node(&sema, def),
            };
            if let Some(node) = node {
                needs.extend(self.needs_in(holder, &sema, &node));
            }
        }
        self.visibility_needs.extend(needs);
    }

    /// The items `code` uses, which must stay visible in `module`.
    fn needs_in(
        &self,
        module: ModuleId,
        sema: &Semantics<'_, RootDatabase>,
        code: &SyntaxNode,
    ) -> Vec<VisibilityNeed> {
        let used = catch_unwind(AssertUnwindSafe(|| {
            resolve_refs(sema, self.db, &self.item_ids, code)
        }));
        used.unwrap_or_default()
            .into_iter()
            .map(|(item, _)| VisibilityNeed {
                item,
                visible_in: Some(module),
            })
            .collect()
    }

    /// Whether only unit tests compile `def`.
    fn is_test_only(&self, def: ModuleDef) -> bool {
        let is_test =
            matches!(def, ModuleDef::Function(it) if it.is_test(self.db) || it.is_bench(self.db));
        is_test
            || def.module(self.db).is_some_and(|module| {
                ModuleDef::attrs(&def, self.db)
                    .and_then(|attrs| attrs.cfgs(self.db))
                    .is_some_and(|cfg| needs_test(module.krate(self.db).cfg(self.db), cfg))
            })
    }

    /// Whether only unit tests compile `imp`.
    fn is_test_impl(&self, imp: Impl) -> bool {
        let options = imp.module(self.db).krate(self.db).cfg(self.db);
        imp.attrs(self.db)
            .cfgs(self.db)
            .is_some_and(|cfg| needs_test(options, cfg))
    }

    /// Whether only unit tests compile `use_item`.
    fn is_test_use(&self, krate: Crate, use_item: &ast::Use) -> bool {
        use_item
            .attrs()
            .filter_map(|attribute| match attribute.meta()? {
                ast::Meta::CfgMeta(cfg) => cfg.cfg_predicate(),
                _ => None,
            })
            .any(|cfg| needs_test(krate.cfg(self.db), &CfgExpr::parse_from_ast(cfg)))
    }

    /// The names only unit tests import into `module`, globs aside.
    fn test_only_imports(&self, module: Module) -> HashSet<String> {
        let krate = module.krate(self.db);
        module_use_items(self.db, module)
            .iter()
            .filter(|use_item| self.is_test_use(krate, use_item))
            .flat_map(|use_item| {
                use_item
                    .syntax()
                    .descendants()
                    .filter_map(ast::UseTree::cast)
            })
            .filter(|tree| tree.use_tree_list().is_none() && tree.star_token().is_none())
            .filter_map(
                |tree| match tree.rename().and_then(|rename| rename.name()) {
                    Some(name) => Some(name.text().to_string()),
                    None => path_segments(tree.path()?).pop(),
                },
            )
            .collect()
    }

    /// Records the references of one body, keeping the first range per target.
    fn add_body_edges(&mut self, from: ItemId, targets: Vec<(ItemId, FileRange)>) {
        for (to, range) in targets {
            self.add_edge(from, to, RefKind::Body);
            self.ranges
                .edges
                .entry((from, to, RefKind::Body))
                .or_insert(range);
        }
    }

    /// Finds where every item is declared and where its declaration names the
    /// targets of its signature, bound, impl, and import edges. Each definition
    /// is processed in isolation, like the bodies.
    fn locate(&self, ranges: &mut Ranges) -> Written {
        let sema = Semantics::new(self.db);
        let mut written = Written::default();
        for &(def, id) in &self.defs {
            let found = catch_unwind(AssertUnwindSafe(|| {
                (
                    definition_ranges(&sema, def),
                    definition_node(&sema, def).map(|node| self.named_items(&sema, &node)),
                )
            }));
            let Ok((item, named)) = found else {
                continue;
            };
            if let Some(item) = item {
                ranges.items.insert(id, item);
            }
            for (to, range) in named.unwrap_or_default() {
                let edges = [RefKind::Signature, RefKind::TraitBound].map(|kind| (id, to, kind));
                if edges.iter().any(|edge| self.edges.contains_key(edge)) {
                    for edge in edges {
                        self.locate_edge(ranges, edge, range);
                    }
                    continue;
                }
                let kind = match self.items[to.index()].kind {
                    // A module is only the qualifier of a longer path.
                    ItemKind::Module => continue,
                    ItemKind::Trait => RefKind::TraitBound,
                    _ => RefKind::Signature,
                };
                if to != id {
                    ranges.edges.entry((id, to, kind)).or_insert(range);
                    written.edges.push((id, to, kind));
                }
            }
        }

        // Id order keeps the first reference of an edge the same on every run.
        let mut crates: Vec<Crate> = self.crate_ids.keys().copied().collect();
        crates.sort_unstable_by_key(|krate| self.crate_ids[krate]);
        for imp in crates
            .into_iter()
            .flat_map(|krate| Impl::all_in_crate(self.db, krate))
        {
            let Some(&holder) = self.module_ids.get(&imp.module(self.db)) else {
                continue;
            };
            if self.is_test_impl(imp) {
                continue;
            }
            let named = catch_unwind(AssertUnwindSafe(|| {
                let source = sema.source(imp)?;
                Some(self.named_items(&sema, source.value.syntax()))
            }));
            let mut named = named.ok().flatten().unwrap_or_default();
            // A module is only the qualifier of a longer path.
            named.retain(|(to, _)| self.items[to.index()].kind != ItemKind::Module);

            let self_adt = imp.self_ty(self.db).as_adt();
            if self_adt.is_none_or(|adt| adt.module(self.db) != imp.module(self.db)) {
                written
                    .needs
                    .extend(named.iter().map(|&(item, _)| VisibilityNeed {
                        item,
                        visible_in: Some(holder),
                    }));
            }
            let Some(&from) = self_adt.and_then(|adt| self.item_ids.get(&ModuleDef::from(adt)))
            else {
                continue;
            };
            let counted = self.impl_traits(imp);
            for (to, range) in named {
                if counted.iter().any(|&(trait_, _)| trait_ == to) {
                    self.locate_edge(ranges, (from, to, RefKind::Impl), range);
                    self.locate_edge(ranges, (from, to, RefKind::TraitBound), range);
                    continue;
                }
                let kind = if self.items[to.index()].kind == ItemKind::Trait {
                    RefKind::TraitBound
                } else if imp.trait_(self.db).is_some() {
                    // The compiler lets the header of a trait impl name items
                    // narrower than its type, unlike an inherent impl.
                    RefKind::Impl
                } else {
                    RefKind::Signature
                };
                if to != from {
                    ranges.edges.entry((from, to, kind)).or_insert(range);
                    written.edges.push((from, to, kind));
                }
            }
        }

        for &module in self.module_ids.keys() {
            let id = self.item_ids[&ModuleDef::Module(module)];
            let found = catch_unwind(AssertUnwindSafe(|| {
                let item = module.declaration_source(self.db).and_then(|source| {
                    sema.module_definition_node(module.parent(self.db)?);
                    let visibility = source.value.visibility();
                    locate::declaration(&sema, &source, visibility)
                });
                (item, self.imported_items(&sema, module))
            }));
            let Ok((item, imported)) = found else {
                continue;
            };
            if let Some(item) = item {
                ranges.items.insert(id, item);
            }
            for (to, range) in imported {
                self.locate_edge(ranges, (id, to, RefKind::Import), range);
            }
        }
        written
    }

    /// Keeps `range` for an existing edge that has no location yet.
    fn locate_edge(&self, ranges: &mut Ranges, edge: (ItemId, ItemId, RefKind), range: FileRange) {
        if self.edges.contains_key(&edge) {
            ranges.edges.entry(edge).or_insert(range);
        }
    }

    /// The items a declaration names outside its bodies, in source order.
    fn named_items(
        &self,
        sema: &Semantics<'_, RootDatabase>,
        declaration: &SyntaxNode,
    ) -> Vec<(ItemId, FileRange)> {
        locate::header_paths(declaration)
            .into_iter()
            .filter_map(|path| {
                Some((
                    self.resolve_item(sema, &path)?,
                    sema.original_range(path.syntax()),
                ))
            })
            .collect()
    }

    /// The items the `use` declarations of `module` name one by one. A glob names
    /// none, so its edges stay without a location of their own.
    fn imported_items(
        &self,
        sema: &Semantics<'_, RootDatabase>,
        module: Module,
    ) -> Vec<(ItemId, FileRange)> {
        sema.module_definition_node(module);
        module_use_items(self.db, module)
            .iter()
            .flat_map(|item| item.syntax().descendants().filter_map(ast::UseTree::cast))
            .filter(|tree| tree.use_tree_list().is_none() && tree.star_token().is_none())
            .filter_map(|tree| {
                let to = self.resolve_item(sema, &tree.path()?)?;
                Some((to, sema.original_range(tree.syntax())))
            })
            .collect()
    }

    fn resolve_item(&self, sema: &Semantics<'_, RootDatabase>, path: &ast::Path) -> Option<ItemId> {
        match sema.resolve_path(path)? {
            PathResolution::Def(def) => self.item_ids.get(&def).copied(),
            _ => None,
        }
    }

    /// Records one edge occurrence, skipping self-edges.
    fn add_edge(&mut self, from: ItemId, to: ItemId, kind: RefKind) {
        if from != to {
            *self.edges.entry((from, to, kind)).or_insert(0) += 1;
        }
    }

    fn finish(self) -> CrateGraph {
        let edges = self
            .edges
            .into_iter()
            .map(|((from, to, kind), weight)| Edge {
                from,
                to,
                kind,
                weight,
            })
            .collect();

        let reexports = self.reexports;
        let mut graph = CrateGraph {
            schema_version: SCHEMA_VERSION,
            ra_version: RA_VERSION.to_owned(),
            root_crate: CrateId(0),
            crates: self.crates,
            modules: self.modules,
            items: self.items,
            edges,
            visibility_needs: self.visibility_needs.into_iter().collect(),
        };
        // A `pub use` only exposes its target if the re-exporting module is
        // itself publicly reachable.
        let public_reexports: HashSet<ItemId> = reexports
            .into_iter()
            .filter(|(module, _)| graph.module_public_reachable(*module))
            .map(|(_, item)| item)
            .collect();
        graph.compute_public_api_with_reexports(&public_reexports);
        expose_through_signatures(&mut graph, &self.assoc_owner);
        graph
    }
}

/// Marks as public API what callers reach through the public items: the public
/// members of a public type, whatever module holds the impl, and the public
/// types a public signature names, even when their own path is private.
fn expose_through_signatures(graph: &mut CrateGraph, owners: &BTreeMap<ItemId, ItemId>) {
    let mut exposes: HashMap<ItemId, Vec<ItemId>> = HashMap::new();
    for (&member, &owner) in owners {
        graph.items[member.index()].reachable_pub_api = false;
        exposes.entry(owner).or_default().push(member);
    }
    for edge in &graph.edges {
        // The fields of a type may be private, so they expose nothing.
        let has_fields = matches!(
            graph.item(edge.from).kind,
            ItemKind::Struct | ItemKind::Enum | ItemKind::Union
        );
        if edge.kind == RefKind::Signature && !has_fields {
            exposes.entry(edge.from).or_default().push(edge.to);
        }
    }

    let mut pending: Vec<ItemId> = graph
        .items
        .iter()
        .filter(|item| item.reachable_pub_api)
        .map(|item| item.id)
        .collect();
    while let Some(id) = pending.pop() {
        for exposed in exposes.remove(&id).unwrap_or_default() {
            let item = &mut graph.items[exposed.index()];
            if item.visibility == Visibility::Public && !item.reachable_pub_api {
                item.reachable_pub_api = true;
                pending.push(exposed);
            }
        }
    }
}

/// Adds the container of the type `item` beneath `parent`.
fn push_type_container(modules: &mut Vec<IrModule>, item: &Item, parent: ModuleId) -> ModuleId {
    let id = ModuleId(modules.len() as u32);
    let name = item
        .canonical_path
        .rsplit("::")
        .next()
        .unwrap_or(&item.canonical_path)
        .to_owned();
    let IrModule {
        canonical_path,
        depth,
        ..
    } = &modules[parent.index()];
    let container = IrModule {
        id,
        crate_id: item.crate_id,
        parent: Some(parent),
        canonical_path: format!("{canonical_path}::{name}"),
        name,
        depth: depth + 1,
        visibility: item.visibility.clone(),
        kind: ModuleKind::Type,
    };
    modules.push(container);
    id
}

/// Where a definition is declared.
fn definition_ranges(sema: &Semantics<'_, RootDatabase>, def: ModuleDef) -> Option<ItemRanges> {
    match def {
        ModuleDef::Function(it) => locate::definition(sema, it),
        ModuleDef::Adt(hir::Adt::Struct(it)) => locate::definition(sema, it),
        ModuleDef::Adt(hir::Adt::Enum(it)) => locate::definition(sema, it),
        ModuleDef::Adt(hir::Adt::Union(it)) => locate::definition(sema, it),
        ModuleDef::EnumVariant(it) => locate::definition(sema, it),
        ModuleDef::Const(it) => locate::definition(sema, it),
        ModuleDef::Static(it) => locate::definition(sema, it),
        ModuleDef::Trait(it) => locate::definition(sema, it),
        ModuleDef::TypeAlias(it) => locate::definition(sema, it),
        ModuleDef::Macro(it) => locate::declaration(sema, &sema.source(it)?, None),
        ModuleDef::Module(_) | ModuleDef::BuiltinType(_) => None,
    }
}

/// The syntax of a definition that can carry signature or bound edges.
fn definition_node(sema: &Semantics<'_, RootDatabase>, def: ModuleDef) -> Option<SyntaxNode> {
    Some(match def {
        ModuleDef::Function(it) => sema.source(it)?.value.syntax().clone(),
        ModuleDef::Adt(it) => sema.source(it)?.value.syntax().clone(),
        ModuleDef::Const(it) => sema.source(it)?.value.syntax().clone(),
        ModuleDef::Static(it) => sema.source(it)?.value.syntax().clone(),
        ModuleDef::Trait(it) => sema.source(it)?.value.syntax().clone(),
        ModuleDef::TypeAlias(it) => sema.source(it)?.value.syntax().clone(),
        _ => return None,
    })
}

/// Whether `cfg` holds with these options, but not without `test`.
fn needs_test(options: &CfgOptions, cfg: &CfgExpr) -> bool {
    let without_test = |atom: &CfgAtom| {
        let is_test = matches!(atom, CfgAtom::Flag(flag) if flag.as_str() == "test");
        !is_test && options.check_atom(atom)
    };
    options.check(cfg) == Some(true) && cfg.fold(&without_test) == Some(false)
}

/// The segments of a path as plain strings (`crate`/`self`/`super` keywords are
/// kept as those words).
fn path_segments(path: ast::Path) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = Some(path);
    while let Some(node) = current {
        if let Some(text) = node.segment().and_then(|seg| segment_text(&seg)) {
            segments.push(text);
        }
        current = node.qualifier();
    }
    segments.reverse();
    segments
}

/// The text of a single path segment.
fn segment_text(segment: &ast::PathSegment) -> Option<String> {
    if segment.crate_token().is_some() {
        return Some("crate".to_owned());
    }
    if segment.self_token().is_some() {
        return Some("self".to_owned());
    }
    if segment.super_token().is_some() {
        return Some("super".to_owned());
    }
    segment.name_ref().map(|n| n.text().to_string())
}

/// The `ast::Use` items declared directly in a module.
fn module_use_items(db: &RootDatabase, module: Module) -> Vec<ast::Use> {
    let items: Vec<ast::Item> = match module.definition_source(db).value {
        ModuleSource::SourceFile(file) => file.items().collect(),
        ModuleSource::Module(inline) => inline
            .item_list()
            .map(|list| list.items().collect())
            .unwrap_or_default(),
        ModuleSource::BlockExpr(_) => Vec::new(),
    };
    items
        .into_iter()
        .filter_map(|item| match item {
            ast::Item::Use(use_item) => Some(use_item),
            _ => None,
        })
        .collect()
}

/// A const or static whose initializer body should be walked.
#[derive(Clone, Copy)]
enum ValueBody {
    Const(hir::Const),
    Static(hir::Static),
}

/// Resolves the local items referenced inside a function body.
fn body_targets(
    sema: &Semantics<'_, RootDatabase>,
    db: &RootDatabase,
    item_ids: &HashMap<ModuleDef, ItemId>,
    function: hir::Function,
) -> Vec<(ItemId, FileRange)> {
    let Some(source) = sema.source(function) else {
        return Vec::new();
    };
    let Some(body) = source.value.body() else {
        return Vec::new();
    };
    resolve_refs(sema, db, item_ids, body.syntax())
}

/// Resolves the local items referenced inside a const/static initializer.
fn value_init_targets(
    sema: &Semantics<'_, RootDatabase>,
    db: &RootDatabase,
    item_ids: &HashMap<ModuleDef, ItemId>,
    value: ValueBody,
) -> Vec<(ItemId, FileRange)> {
    // The initializer is the first expression child of the item node; there is
    // no `body()` accessor on `ast::Const`/`ast::Static`.
    let item = match value {
        ValueBody::Const(c) => sema.source(c).map(|s| s.value.syntax().clone()),
        ValueBody::Static(s) => sema.source(s).map(|s| s.value.syntax().clone()),
    };
    let Some(initializer) = item.and_then(|node| node.children().find_map(ast::Expr::cast)) else {
        return Vec::new();
    };
    resolve_refs(sema, db, item_ids, initializer.syntax())
}

/// Walks the descendants of `root`, resolving path references, method calls, and
/// field accesses to local item ids, descending into macro-call expansions.
fn resolve_refs(
    sema: &Semantics<'_, RootDatabase>,
    db: &RootDatabase,
    item_ids: &HashMap<ModuleDef, ItemId>,
    root: &SyntaxNode,
) -> Vec<(ItemId, FileRange)> {
    let mut targets = Vec::new();
    collect_refs(sema, db, item_ids, root, 0, &mut targets);
    targets
}

/// Resolves references in `root`, recursing into each macro-call expansion so
/// items referenced only inside a macro body are captured. `depth` bounds the
/// recursion against pathologically deep (or cyclic) macro expansion.
fn collect_refs(
    sema: &Semantics<'_, RootDatabase>,
    db: &RootDatabase,
    item_ids: &HashMap<ModuleDef, ItemId>,
    root: &SyntaxNode,
    depth: u32,
    targets: &mut Vec<(ItemId, FileRange)>,
) {
    /// Caps macro-expansion recursion; real call graphs nest far shallower.
    const MAX_MACRO_DEPTH: u32 = 16;

    for node in root.descendants() {
        if let Some(path) = ast::Path::cast(node.clone()) {
            if let Some(PathResolution::Def(def)) = sema.resolve_path(&path)
                && let Some(&to) = item_ids.get(&def)
            {
                targets.push((to, sema.original_range(path.syntax())));
            }
        } else if let Some(call) = ast::MethodCallExpr::cast(node.clone()) {
            if let Some(function) = sema.resolve_method_call(&call)
                && let Some(&to) = item_ids.get(&ModuleDef::Function(function))
            {
                let name = call.name_ref();
                let named = name.as_ref().map_or(call.syntax(), |name| name.syntax());
                targets.push((to, sema.original_range(named)));
            }
        } else if let Some(field_expr) = ast::FieldExpr::cast(node.clone()) {
            // A field access `x.field` couples to the ADT that owns the field.
            if let Some(field) = sema.resolve_field(&field_expr).and_then(|f| f.left()) {
                let owner = ModuleDef::from(field.parent_def(db));
                if let Some(&to) = item_ids.get(&owner) {
                    targets.push((to, sema.original_range(field_expr.syntax())));
                }
            }
        } else if let Some(macro_call) = ast::MacroCall::cast(node) {
            // The references a macro introduces live in its expansion, not the
            // call site, so resolve them by walking the expanded syntax.
            if depth < MAX_MACRO_DEPTH
                && let Some(expanded) = sema.expand_macro_call(&macro_call)
            {
                collect_refs(sema, db, item_ids, &expanded.value, depth + 1, targets);
            }
        }
    }
}

/// The lib/bin target root paths to analyze, plus the root lib target's path.
struct Selection {
    roots: HashSet<String>,
    lib_root: Option<String>,
}

/// Resolves a possibly-relative path to an absolute UTF-8 path.
fn absolute_path(path: &Path) -> anyhow::Result<AbsPathBuf> {
    let joined = std::env::current_dir()?.join(path);
    let canonical = joined.canonicalize().unwrap_or(joined);
    let utf8 = Utf8PathBuf::from_path_buf(canonical)
        .map_err(|p| anyhow::anyhow!("path is not valid UTF-8: {}", p.display()))?;
    Ok(AbsPathBuf::assert(utf8))
}

/// Selects which cargo lib/bin targets to analyze, excluding test, bench, and
/// example targets.
fn select_targets(
    workspace: &ProjectWorkspace,
    manifest_abs: &AbsPathBuf,
    opts: &RustOptions,
) -> anyhow::Result<Selection> {
    let cargo = match &workspace.kind {
        ProjectWorkspaceKind::Cargo { cargo, .. } => cargo,
        _ => return Err(SelectionError::NotCargo.into()),
    };

    let members: Vec<_> = cargo.packages().filter(|p| cargo[*p].is_member).collect();
    let selected: Vec<_> = if opts.workspace {
        members.clone()
    } else if let Some(name) = &opts.package {
        members
            .iter()
            .copied()
            .filter(|p| cargo[*p].name == *name)
            .collect()
    } else {
        members
            .iter()
            .copied()
            .filter(|p| cargo[*p].manifest.as_str() == manifest_abs.as_str())
            .collect()
    };

    if selected.is_empty() {
        if let Some(name) = &opts.package {
            return Err(SelectionError::PackageNotFound(name.clone()).into());
        }
        return Err(SelectionError::NoPackageAtPath.into());
    }

    let mut roots = HashSet::new();
    let mut lib_root = None;
    for package in &selected {
        for target in &cargo[*package].targets {
            let target = &cargo[*target];
            match target.kind {
                TargetKind::Lib { .. } => {
                    let root = target.root.as_str().to_owned();
                    lib_root.get_or_insert_with(|| root.clone());
                    roots.insert(root);
                }
                TargetKind::Bin => {
                    roots.insert(target.root.as_str().to_owned());
                }
                _ => {}
            }
        }
    }
    Ok(Selection { roots, lib_root })
}

/// The absolute path of a crate's root source file, as a string.
fn crate_root_path(db: &RootDatabase, vfs: &Vfs, krate: Crate) -> Option<String> {
    let file = krate.root_file(db);
    vfs.file_path(file).as_path().map(|p| p.as_str().to_owned())
}

/// Inserts an associated item's qualifier (the implementing type or trait)
/// before its final path segment, turning `m::method` into `m::Type::method`.
fn qualify_assoc_path(relative: &str, qualifier: &str) -> String {
    match relative.rsplit_once("::") {
        Some((prefix, last)) => format!("{prefix}::{qualifier}::{last}"),
        None => format!("{qualifier}::{relative}"),
    }
}

fn item_kind(def: ModuleDef) -> Option<ItemKind> {
    Some(match def {
        ModuleDef::Module(_) => return None,
        ModuleDef::Function(_) => ItemKind::Function,
        ModuleDef::Adt(hir::Adt::Struct(_)) => ItemKind::Struct,
        ModuleDef::Adt(hir::Adt::Enum(_)) => ItemKind::Enum,
        ModuleDef::Adt(hir::Adt::Union(_)) => ItemKind::Union,
        ModuleDef::EnumVariant(_) => ItemKind::EnumVariant,
        ModuleDef::Const(_) => ItemKind::Const,
        ModuleDef::Static(_) => ItemKind::Static,
        ModuleDef::Trait(_) => ItemKind::Trait,
        ModuleDef::TypeAlias(_) => ItemKind::TypeAlias,
        ModuleDef::Macro(_) => ItemKind::Macro,
        ModuleDef::BuiltinType(_) => ItemKind::BuiltinType,
    })
}

fn crate_name(db: &RootDatabase, krate: Crate) -> String {
    krate
        .display_name(db)
        .map(|name| name.to_string().replace('-', "_"))
        .unwrap_or_default()
}

/// Builds a module's canonical path (for example `my_crate::parser`).
fn module_path(db: &RootDatabase, module: Module, edition: Edition) -> String {
    let mut chain = module.path_to_root(db);
    chain.reverse();
    let mut parts = Vec::with_capacity(chain.len());
    for m in chain {
        if m.is_crate_root(db) {
            parts.push(crate_name(db, m.krate(db)));
        } else if let Some(name) = m.name(db) {
            parts.push(name.display(db, edition).to_string());
        }
    }
    parts.join("::")
}

/// A stable synthesized path for an item rust-analyzer reports no path for.
fn synthetic_path(
    db: &RootDatabase,
    def: ModuleDef,
    owning_module: ModuleId,
    id: ItemId,
    edition: Edition,
) -> String {
    let name = def
        .name(db)
        .map(|n| n.display(db, edition).to_string())
        .unwrap_or_else(|| "_".to_owned());
    format!("{{anon#{}#{}#{name}}}", owning_module.index(), id.index())
}

/// Maps a hir visibility to the IR visibility, relative to the item's owning
/// module so `pub(self)` and `pub(super)` are distinguished.
fn map_visibility(
    db: &RootDatabase,
    visibility: hir::Visibility,
    owning: Module,
    edition: Edition,
) -> Visibility {
    match visibility {
        hir::Visibility::Public => Visibility::Public,
        hir::Visibility::PubCrate(_) => Visibility::Crate,
        hir::Visibility::Module(module_id, _) => {
            let vis_module = Module::from(module_id);
            if vis_module.is_crate_root(db) {
                Visibility::Crate
            } else if vis_module == owning {
                Visibility::Private
            } else if Some(vis_module) == owning.parent(db) {
                Visibility::Super
            } else {
                Visibility::Module(module_path(db, vis_module, edition))
            }
        }
    }
}
