//! What a change adds to a crate graph: the module cycles it closes and the
//! items it exposes more widely than their users need.
//!
//! Ids are private to one extraction, so the two graphs are matched by canonical
//! path, after pairing the modules that were renamed or moved.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use modula_ir::{CrateGraph, ItemId, ItemKind, ModuleId, RefKind, Visibility};
use serde::Serialize;

use crate::cycles::strongly_connected;
use crate::encapsulation::{OverExposure, over_exposed};
use crate::graph::GraphError;
use crate::module_graph::ModuleAggregation;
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

/// A module cycle closed by a dependency the base does not have.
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

/// The items of every real module, module stubs left out.
fn module_items(ir: &CrateGraph) -> BTreeMap<ModuleId, HashSet<LocalItem<'_>>> {
    let mut items: BTreeMap<ModuleId, HashSet<LocalItem<'_>>> = BTreeMap::new();
    for item in &ir.items {
        if item.kind != ItemKind::Module {
            let module = ir.real_module(item.owning_module);
            items
                .entry(module)
                .or_default()
                .insert((item.kind, local_path(ir, module, &item.canonical_path)));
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
    candidates.sort_by_key(|&(shared, module, origin)| (usize::MAX - shared, module, origin));
    let mut taken = HashSet::new();
    for (_, module, origin) in candidates {
        if !origins.contains_key(&module) && taken.insert(origin) {
            origins.insert(module, origin);
        }
    }
    origins
}

/// Finds the head components that were not one component at the base.
fn new_cycles(
    base: &CrateGraph,
    head: &CrateGraph,
    origins: &HashMap<ModuleId, ModuleId>,
    weights: &RefKindWeights,
) -> Result<Vec<NewCycle>, GraphError> {
    let before = ModuleAggregation::build(base, weights);
    let after = ModuleAggregation::build(head, weights);

    let mut component_before: HashMap<usize, usize> = HashMap::new();
    for (index, component) in strongly_connected(&before)?.into_iter().enumerate() {
        component_before.extend(component.into_iter().map(|node| (node, index)));
    }
    let origin = |node: usize| {
        origins
            .get(&after.nodes[node])
            .and_then(|module| before.index_of.get(module))
            .copied()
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
        (Some(a), Some(b)) => !before.inter.contains_key(&(a, b)),
        _ => true,
    };

    let mut found = Vec::new();
    for component in strongly_connected(&after)? {
        let members: HashSet<usize> = component.into_iter().collect();
        let mut successors: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for &(from, to) in after.inter.keys() {
            if members.contains(&from) && members.contains(&to) {
                successors.entry(from).or_default().push(to);
            }
        }
        // The base components form a DAG, so a head component that spans several
        // of them holds a new dependency between two of them.
        let shortest = successors
            .iter()
            .flat_map(|(&from, targets)| targets.iter().map(move |&to| (from, to)))
            .filter(|&(from, to)| !together(from, to) && is_new(from, to))
            .filter_map(|(from, to)| shortest_path(&successors, to, from))
            .min_by_key(Vec::len);
        let Some(mut path) = shortest else {
            continue;
        };
        // The path runs from the target back to the source, which goes first.
        path.rotate_right(1);
        let (source, target) = (after.nodes[path[0]], after.nodes[path[1]]);
        let edge = head
            .edges
            .iter()
            .find(|edge| {
                weights.edge_weight(edge) > 0.0
                    && head.real_module(head.item(edge.from).owning_module) == source
                    && head.real_module(head.item(edge.to).owning_module) == target
            })
            .expect("a module dependency comes from at least one weighted item edge");
        found.push(NewCycle {
            modules: path.into_iter().map(|node| after.nodes[node]).collect(),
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
    let mut interface: HashMap<ItemId, &Visibility> = HashMap::new();
    let mut used = HashSet::new();
    for edge in &head.edges {
        used.insert(edge.to);
        if matches!(edge.kind, RefKind::Signature | RefKind::TraitBound) {
            let user = &head.item(edge.from).visibility;
            interface
                .entry(edge.to)
                .and_modify(|widest| {
                    if user.restrictiveness() > widest.restrictiveness() {
                        *widest = user;
                    }
                })
                .or_insert(user);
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
            if let Some(&widest) = interface.get(&over.item)
                && widest.restrictiveness() > over.required.restrictiveness()
            {
                over.required = widest.clone();
            }
            (over.declared.restrictiveness() > over.required.restrictiveness()).then_some(over)
        })
        .collect()
}
