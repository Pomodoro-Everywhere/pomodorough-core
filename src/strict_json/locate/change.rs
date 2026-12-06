//! One change of a candidate, run and undone in place.
//!
//! Two mutable walks follow only the path nodes that lead to the candidate's
//! objects: the first changes each object before its children, the second
//! puts each object back after its children. Both walks therefore reach the
//! same objects in the same order, and an object is named by its ordinal
//! among the objects at the candidate's nodes instead of by its steps.
use serde_json::{Map, Value};

use super::candidates::{Edge, ROOT};
use super::{Fault, Search};

/// The answer after adding `field` as `fill` (missing) or removing it
/// (unknown) at every object of `candidate`. The input is changed in place
/// and restored before this returns, so no copy of it is made.
pub(super) fn fixed_answer(
    value: &mut Value,
    search: &Search<'_>,
    candidate: usize,
    field: &str,
    fill: &Value,
) -> Option<String> {
    let guide = Guide::new(search, candidate);
    let mut changed = Vec::new();
    guide.walk(value, Order::Before, &mut |at, node, object| {
        if guide.holds(node, object) {
            changed.push((at, apply(object, search.fault, field, fill)));
        }
    });
    let complete = changed.len() == search.found.list[candidate].objects;
    let answer = complete.then(|| (search.retry)(value));
    guide.walk(value, Order::After, &mut |at, _, object| {
        if let Ok(index) = changed.binary_search_by_key(&at, |(changed, _)| *changed) {
            restore(object, field, changed[index].1.take());
        }
    });
    // An object that an earlier change of the same candidate removed (an
    // unknown key that holds another candidate object) cannot be changed;
    // the unchanged input answers instead, so the candidate does not own it.
    answer.unwrap_or_else(|| (search.retry)(value))
}

fn apply(
    object: &mut Map<String, Value>,
    fault: &Fault<'_>,
    field: &str,
    fill: &Value,
) -> Option<Value> {
    match fault {
        Fault::Missing(_) => object.insert(field.to_owned(), fill.clone()),
        Fault::Unknown(_) => object.remove(field),
    }
}

/// Puts back what `apply` replaced. serde_json keeps object keys sorted (Core
/// does not enable `preserve_order`), so the restored input is the same value.
fn restore(object: &mut Map<String, Value>, field: &str, before: Option<Value>) {
    match before {
        Some(before) => object.insert(field.to_owned(), before),
        None => object.remove(field),
    };
}

/// When a walk visits an object relative to its children.
#[derive(Clone, Copy, PartialEq)]
enum Order {
    Before,
    After,
}

/// Called with the ordinal, node and object of each object a walk reaches.
type Visit<'f> = dyn FnMut(usize, usize, &mut Map<String, Value>) + 'f;

/// The path nodes that lead to one candidate's objects.
struct Guide<'a> {
    search: &'a Search<'a>,
    candidate: usize,
    wanted: Vec<bool>,
}

impl<'a> Guide<'a> {
    fn new(search: &'a Search<'a>, candidate: usize) -> Self {
        let nodes = &search.found.nodes;
        let mut wanted = vec![false; nodes.len()];
        for &node in &search.found.list[candidate].nodes {
            let mut at = node;
            while !wanted[at] {
                wanted[at] = true;
                at = nodes.parent(at);
            }
        }
        Self {
            search,
            candidate,
            wanted,
        }
    }

    /// Whether `object` at `node` belongs to the candidate: its fault names a
    /// field that renders the candidate's path.
    fn holds(&self, node: usize, object: &Map<String, Value>) -> bool {
        let search = self.search;
        search
            .fault
            .field(object, search.serde)
            .is_some_and(|own| search.found.nodes.candidate_at(node, own) == Some(self.candidate))
    }

    fn walk(&self, value: &mut Value, order: Order, visit: &mut Visit<'_>) {
        let mut pass = Pass {
            order,
            ordinal: 0,
            visit,
        };
        self.below(value, ROOT, &mut pass);
    }

    /// Visits every object at a node of the candidate below `value`, which
    /// sits at `node`, in document order.
    fn below(&self, value: &mut Value, node: usize, pass: &mut Pass<'_, '_>) {
        match value {
            Value::Object(object) => self.object(object, node, pass),
            Value::Array(items) => {
                let element = self.search.found.nodes.existing(node, Edge::Element);
                let Some(child) = element.filter(|child| self.wanted[*child]) else {
                    return;
                };
                for item in items {
                    self.below(item, child, pass);
                }
            }
            _ => {}
        }
    }

    fn object(&self, object: &mut Map<String, Value>, node: usize, pass: &mut Pass<'_, '_>) {
        let nodes = &self.search.found.nodes;
        let at = nodes.joins(node, self.candidate).then(|| pass.next());
        if let (Order::Before, Some(at)) = (pass.order, at) {
            (pass.visit)(at, node, object);
        }
        for (key, child) in nodes.keyed_children(node) {
            if !self.wanted[child] {
                continue;
            }
            if let Some(value) = object.get_mut(key) {
                self.below(value, child, pass);
            }
        }
        if let (Order::After, Some(at)) = (pass.order, at) {
            (pass.visit)(at, node, object);
        }
    }
}

/// One walk's order, the ordinal of the next object at a node of the
/// candidate, and what it does there.
struct Pass<'p, 'f> {
    order: Order,
    ordinal: usize,
    visit: &'p mut Visit<'f>,
}

impl Pass<'_, '_> {
    fn next(&mut self) -> usize {
        self.ordinal += 1;
        self.ordinal - 1
    }
}
