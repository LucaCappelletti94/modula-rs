//! What a change adds to a crate graph: the module cycles it closes and the
//! items it exposes more widely than their users need.
//!
//! Ids are private to one extraction, so the two graphs are matched by canonical
//! path, after pairing the modules that were renamed or moved.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use modula_ir::{CrateGraph, Edge, ItemId, ItemKind, ModuleId, RefKind, Visibility};
use serde::Serialize;

use crate::cycles::strongly_connected;
use crate::encapsulation::{OverExposure, over_exposed};
use crate::graph::GraphError;
use crate::weighting::RefKindWeights;

/// What the head graph has that the base graph does not. Every id belongs to the
/// head graph.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Comparison {
    /// Cycles that join modules the base kept apart, one per group of mutually
    /// dependent modules.
    pub new_cycles: Vec<NewCycle>,
    /// Items that are new or widened, and more visible than their users need.
    pub over_exposed: Vec<OverExposure>,
}

/// A cycle of sibling modules closed by a dependency the base does not have. A
/// module stands for everything inside it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NewCycle {
    /// The shortest way around the cycle. The first module holds the new
    /// dependency, the second is its target, and the last depends on the first.
    pub modules: Vec<ModuleId>,
    /// The item that makes the new dependency.
    pub from: ItemId,
    /// The item it refers to.
    pub to: ItemId,
    /// The kind of reference.
    pub kind: RefKind,
}

/// Compares the graphs of one project before and after a change.
///
/// # Errors
/// Returns [`GraphError`] if a module graph cannot be built.
pub fn compare(
    base: &CrateGraph,
    head: &CrateGraph,
    weights: &RefKindWeights,
) -> Result<Comparison, GraphError> {
    let origins = module_origins(base, head);
    Ok(Comparison {
        new_cycles: new_cycles(base, head, &origins, weights)?,
        over_exposed: newly_over_exposed(base, head, &origins),
    })
}

/// An item within its module: its kind and its path below the module.
type LocalItem<'a> = (ItemKind, &'a str);

/// The items in and below every real module, module stubs left out.
fn module_items(ir: &CrateGraph) -> BTreeMap<ModuleId, HashSet<LocalItem<'_>>> {
    let mut items: BTreeMap<ModuleId, HashSet<LocalItem<'_>>> = BTreeMap::new();
    for item in &ir.items {
        if item.kind != ItemKind::Module {
            let mut enclosing = Some(ir.real_module(item.owning_module));
            while let Some(module) = enclosing {
                items
                    .entry(module)
                    .or_default()
                    .insert((item.kind, local_path(ir, module, &item.canonical_path)));
                enclosing = ir.module(module).parent;
            }
        }
    }
    items
}

/// `path` below `module`, or all of it for an item written outside the module
/// its path names, such as a method of a type from another module.
fn local_path<'a>(ir: &CrateGraph, module: ModuleId, path: &'a str) -> &'a str {
    path.strip_prefix(ir.module(module).canonical_path.as_str())
        .and_then(|rest| rest.strip_prefix("::"))
        .unwrap_or(path)
}

/// The base module each head module comes from: the one with the same path, or
/// one that disappeared and shares most of its items.
fn module_origins(base: &CrateGraph, head: &CrateGraph) -> HashMap<ModuleId, ModuleId> {
    let base_items = module_items(base);
    let head_items = module_items(head);
    let mut base_by_path: HashMap<&str, ModuleId> = base_items
        .keys()
        .map(|&module| (base.module(module).canonical_path.as_str(), module))
        .collect();

    let mut origins = HashMap::new();
    let mut appeared = Vec::new();
    for (&module, items) in &head_items {
        match base_by_path.remove(head.module(module).canonical_path.as_str()) {
            Some(origin) => {
                origins.insert(module, origin);
            }
            None => appeared.push((module, items)),
        }
    }

    let mut disappeared: Vec<ModuleId> = base_by_path.into_values().collect();
    disappeared.sort_unstable();
    let mut candidates = Vec::new();
    for &(module, items) in &appeared {
        for &origin in &disappeared {
            let before = &base_items[&origin];
            let shared = items.intersection(before).count();
            if shared * 2 > items.len().max(before.len()) {
                candidates.push((shared, module, origin));
            }
        }
    }
    candidates.sort_by_key(|&(shared, module, origin)| (Reverse(shared), module, origin));
    let mut taken = HashSet::new();
    for (_, module, origin) in candidates {
        if !origins.contains_key(&module) && taken.insert(origin) {
            origins.insert(module, origin);
        }
    }
    origins
}

/// The first reference behind each dependency between two sibling modules, by
/// module index. A reference counts for the siblings that hold its two ends.
fn sibling_dependencies<'a>(
    ir: &'a CrateGraph,
    weights: &RefKindWeights,
) -> BTreeMap<(usize, usize), &'a Edge> {
    let mut dependencies = BTreeMap::new();
    for edge in &ir.edges {
        if weights.edge_weight(edge) > 0.0
            && let Some((from, to)) = siblings_around(
                ir,
                ir.real_module(ir.item(edge.from).owning_module),
                ir.real_module(ir.item(edge.to).owning_module),
            )
        {
            dependencies
                .entry((from.index(), to.index()))
                .or_insert(edge);
        }
    }
    dependencies
}

/// The two siblings that hold `a` and `b`, `None` when one module holds the
/// other, since a module and its submodules are written to use each other.
fn siblings_around(ir: &CrateGraph, a: ModuleId, b: ModuleId) -> Option<(ModuleId, ModuleId)> {
    let depth = ir.module(a).depth.min(ir.module(b).depth);
    let mut a = ir.ancestor_module_at_depth(a, depth);
    let mut b = ir.ancestor_module_at_depth(b, depth);
    if a == b {
        return None;
    }
    while ir.module(a).parent != ir.module(b).parent {
        a = ir.module(a).parent?;
        b = ir.module(b).parent?;
    }
    Some((a, b))
}

/// Finds the head components that were not one component at the base.
fn new_cycles(
    base: &CrateGraph,
    head: &CrateGraph,
    origins: &HashMap<ModuleId, ModuleId>,
    weights: &RefKindWeights,
) -> Result<Vec<NewCycle>, GraphError> {
    let before = sibling_dependencies(base, weights);
    let after = sibling_dependencies(head, weights);

    let mut component_before: HashMap<usize, usize> = HashMap::new();
    let components = strongly_connected(base.modules.len(), before.keys().copied())?;
    for (index, component) in components.into_iter().enumerate() {
        component_before.extend(component.into_iter().map(|node| (node, index)));
    }
    let origin = |node: usize| {
        origins
            .get(&head.modules[node].id)
            .map(|module| module.index())
    };
    // Whether the base already had both modules in one cycle.
    let together = |a: usize, b: usize| match (origin(a), origin(b)) {
        (Some(a), Some(b)) => {
            a == b
                || component_before
                    .get(&a)
                    .is_some_and(|component| component_before.get(&b) == Some(component))
        }
        _ => false,
    };
    let is_new = |a: usize, b: usize| match (origin(a), origin(b)) {
        (Some(a), Some(b)) => !before.contains_key(&(a, b)),
        _ => true,
    };

    let mut successors: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for &(from, to) in after.keys() {
        successors.entry(from).or_default().push(to);
    }

    let mut found = Vec::new();
    for component in strongly_connected(head.modules.len(), after.keys().copied())? {
        let members: BTreeSet<usize> = component.into_iter().collect();
        // The base components form a DAG, so a head component that spans several
        // of them holds a new dependency between two of them.
        let shortest = members
            .iter()
            .flat_map(|from| successors[from].iter().map(move |to| (*from, *to)))
            .filter(|(_, to)| members.contains(to))
            .filter(|&(from, to)| !together(from, to) && is_new(from, to))
            .filter_map(|(from, to)| shortest_path(&successors, to, from))
            .min_by_key(Vec::len);
        let Some(mut path) = shortest else {
            continue;
        };
        // The path runs from the target back to the source, which goes first.
        path.rotate_right(1);
        let edge = after[&(path[0], path[1])];
        found.push(NewCycle {
            modules: path.into_iter().map(|node| head.modules[node].id).collect(),
            from: edge.from,
            to: edge.to,
            kind: edge.kind,
        });
    }
    found.sort_by(|a, b| a.modules.cmp(&b.modules));
    Ok(found)
}

/// The shortest path between two nodes, both included.
fn shortest_path(
    successors: &BTreeMap<usize, Vec<usize>>,
    from: usize,
    to: usize,
) -> Option<Vec<usize>> {
    let mut previous: HashMap<usize, usize> = HashMap::from([(from, from)]);
    let mut queue = VecDeque::from([from]);
    while let Some(node) = queue.pop_front() {
        if node == to {
            let mut path = vec![to];
            let mut current = to;
            while current != from {
                current = previous[&current];
                path.push(current);
            }
            path.reverse();
            return Some(path);
        }
        for &next in successors.get(&node).into_iter().flatten() {
            previous.entry(next).or_insert_with(|| {
                queue.push_back(next);
                node
            });
        }
    }
    None
}

/// The over-exposed head items the author of the change can act on.
fn newly_over_exposed(
    base: &CrateGraph,
    head: &CrateGraph,
    origins: &HashMap<ModuleId, ModuleId>,
) -> Vec<OverExposure> {
    let mut visible_before: HashMap<(ModuleId, LocalItem<'_>), u8> = HashMap::new();
    for item in &base.items {
        let module = base.real_module(item.owning_module);
        let local = (item.kind, local_path(base, module, &item.canonical_path));
        let rank = item.visibility.restrictiveness();
        visible_before
            .entry((module, local))
            .and_modify(|widest| *widest = rank.max(*widest))
            .or_insert(rank);
    }

    // How visible the declarations that name an item are. Narrowing the item
    // below them puts a private type in a wider interface.
    let mut interface: HashMap<ItemId, Vec<&Visibility>> = HashMap::new();
    let mut used = HashSet::new();
    for edge in &head.edges {
        used.insert(edge.to);
        if matches!(edge.kind, RefKind::Signature | RefKind::TraitBound) {
            interface
                .entry(edge.to)
                .or_default()
                .push(&head.item(edge.from).visibility);
        }
    }

    over_exposed(head)
        .into_iter()
        .filter(|over| {
            let item = head.item(over.item);
            // A variant is as visible as its enum, a module's visibility governs
            // the paths of its contents, and a macro's scope is textual.
            if matches!(
                item.kind,
                ItemKind::EnumVariant | ItemKind::Module | ItemKind::Macro
            ) {
                return false;
            }
            // Without a user the graph cannot tell what the item needs.
            if !used.contains(&over.item) {
                return false;
            }
            let module = head.real_module(item.owning_module);
            let local = (item.kind, local_path(head, module, &item.canonical_path));
            origins
                .get(&module)
                .and_then(|&origin| visible_before.get(&(origin, local)))
                .is_none_or(|&before| item.visibility.restrictiveness() > before)
        })
        .filter_map(|mut over| {
            let widest = interface
                .get(&over.item)
                .into_iter()
                .flatten()
                .copied()
                .chain([&over.required])
                .max_by_key(|visibility| visibility.restrictiveness())
                .cloned();
            if let Some(widest) = widest {
                over.required = widest;
            }
            (over.declared.restrictiveness() > over.required.restrictiveness()).then_some(over)
        })
        .collect()
}
