//! Candidate paths of one fault, found by one walk over the parsed input.
//!
//! The walk keeps no copy of an object's steps and renders no path per
//! object. Each position it reaches is a path node, interned per parent and
//! key (array elements share one node), so every object at one position finds
//! its candidate by node and field. A path is rendered only when a node first
//! holds a field, which happens at most once per node and field. Nodes that
//! render the same text (a key holding a dot, or an empty key) join one
//! candidate, as every object at one rendered path is changed together.
use std::collections::BTreeMap;

use serde_json::Value;

use super::Fault;
use crate::strict_json::shape::push_child;

/// The node of the input root.
pub(super) const ROOT: usize = 0;

/// One position below the input root.
struct PathNode {
    parent: usize,
    /// The key that leads here from the parent; `None` for array elements and
    /// the root.
    key: Option<String>,
    keys: BTreeMap<String, usize>,
    elements: Option<usize>,
    /// The candidate of the objects here whose fault names each field.
    fields: Vec<(String, usize)>,
}

impl PathNode {
    fn new(parent: usize, key: Option<String>) -> Self {
        Self {
            parent,
            key,
            keys: BTreeMap::new(),
            elements: None,
            fields: Vec::new(),
        }
    }
}

/// The interned positions that lead to a candidate object.
pub(super) struct PathNodes(Vec<PathNode>);

/// How the walk went from a position to one of its children.
#[derive(Clone, Copy)]
pub(super) enum Edge<'v> {
    Key(&'v str),
    Element,
}

impl PathNodes {
    fn new() -> Self {
        Self(vec![PathNode::new(ROOT, None)])
    }

    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    pub(super) fn parent(&self, node: usize) -> usize {
        self.0[node].parent
    }

    /// The node reached from `node` over `edge`, if the walk interned it.
    pub(super) fn existing(&self, node: usize, edge: Edge<'_>) -> Option<usize> {
        match edge {
            Edge::Key(key) => self.0[node].keys.get(key).copied(),
            Edge::Element => self.0[node].elements,
        }
    }

    /// The interned children of `node` reached over a key, in key order.
    pub(super) fn keyed_children(&self, node: usize) -> impl Iterator<Item = (&str, usize)> {
        self.0[node]
            .keys
            .iter()
            .map(|(key, child)| (key.as_str(), *child))
    }

    pub(super) fn candidate_at(&self, node: usize, field: &str) -> Option<usize> {
        let fields = &self.0[node].fields;
        fields
            .iter()
            .find(|(held, _)| held == field)
            .map(|(_, candidate)| *candidate)
    }

    /// Whether some objects at `node` belong to `candidate`.
    pub(super) fn joins(&self, node: usize, candidate: usize) -> bool {
        let fields = &self.0[node].fields;
        fields.iter().any(|(_, joined)| *joined == candidate)
    }

    fn child(&mut self, node: usize, edge: Edge<'_>) -> usize {
        if let Some(child) = self.existing(node, edge) {
            return child;
        }
        let child = self.0.len();
        let key = match edge {
            Edge::Key(key) => {
                self.0[node].keys.insert(key.to_owned(), child);
                Some(key.to_owned())
            }
            Edge::Element => {
                self.0[node].elements = Some(child);
                None
            }
        };
        self.0.push(PathNode::new(node, key));
        child
    }

    /// The field path of `field` in an object at `node`, as `shape::child`
    /// renders it, with `[]` for every array element.
    fn render(&self, node: usize, field: &str) -> String {
        let mut keys = Vec::new();
        let mut at = node;
        while at != ROOT {
            keys.push(self.0[at].key.as_deref());
            at = self.0[at].parent;
        }
        let mut path = String::new();
        for key in keys.into_iter().rev() {
            match key {
                Some(key) => push_child(&mut path, key),
                None => path.push_str("[]"),
            }
        }
        push_child(&mut path, field);
        path
    }
}

/// Every object at one rendered path that could hold the fault.
pub(super) struct Candidate {
    pub(super) path: String,
    /// The field of the first object found at the path; every change of the
    /// candidate adds or removes this field.
    pub(super) field: String,
    /// The nodes whose objects belong here.
    pub(super) nodes: Vec<usize>,
    /// How many objects the walk found at the path.
    pub(super) objects: usize,
    /// Whether the input root is one of the objects.
    pub(super) at_root: bool,
}

/// The candidate paths of one fault and the work spent finding them.
pub(super) struct Candidates {
    pub(super) nodes: PathNodes,
    pub(super) list: Vec<Candidate>,
    by_path: BTreeMap<String, usize>,
    /// Bytes of every path rendered, one per node and field.
    pub(super) rendered: usize,
    /// Steps from a node to its child that the walk looked up: one per
    /// frame that first led to an object, so the walk's node work grows
    /// with the input, not with depth times objects.
    pub(super) steps: usize,
}

impl Candidates {
    /// Candidate indices in rendered-path order.
    pub(super) fn in_path_order(&self) -> impl Iterator<Item = usize> + '_ {
        self.by_path.values().copied()
    }
}

/// Where the walk stopped early.
#[derive(Debug, PartialEq)]
pub(super) enum Stop {
    /// One more candidate path than the limit.
    PastLimit,
    /// Rendered paths over the byte budget.
    OverBudget,
}

/// Limits of one walk.
pub(super) struct Bounds {
    pub(super) paths: usize,
    pub(super) rendered: usize,
}

/// The candidate paths of `fault` in `value`, or where the walk stopped.
pub(super) fn find(
    value: &Value,
    fault: &Fault<'_>,
    serde: &str,
    bounds: &Bounds,
) -> Result<Candidates, Stop> {
    let mut walk = Walk {
        fault,
        serde,
        bounds,
        frames: Vec::new(),
        found: Candidates {
            nodes: PathNodes::new(),
            list: Vec::new(),
            by_path: BTreeMap::new(),
            rendered: 0,
            steps: 0,
        },
    };
    walk.value(value)?;
    Ok(walk.found)
}

/// One step of the walk from the root to the current value, and its node once
/// an object below needed it.
struct Frame<'v> {
    edge: Edge<'v>,
    node: Option<usize>,
}

struct Walk<'s, 'v> {
    fault: &'s Fault<'s>,
    serde: &'s str,
    bounds: &'s Bounds,
    frames: Vec<Frame<'v>>,
    found: Candidates,
}

impl<'v> Walk<'_, 'v> {
    /// Visits every object that could hold the fault, in document order.
    fn value(&mut self, value: &'v Value) -> Result<(), Stop> {
        match value {
            Value::Object(object) => {
                if let Some(field) = self.fault.field(object, self.serde) {
                    self.object(field)?;
                }
                object
                    .iter()
                    .try_for_each(|(key, child)| self.child(Edge::Key(key), child))
            }
            Value::Array(items) => items
                .iter()
                .try_for_each(|child| self.child(Edge::Element, child)),
            _ => Ok(()),
        }
    }

    fn child(&mut self, edge: Edge<'v>, value: &'v Value) -> Result<(), Stop> {
        self.frames.push(Frame { edge, node: None });
        let walked = self.value(value);
        self.frames.pop();
        walked
    }

    /// Counts an object whose fault names `field` into its candidate.
    fn object(&mut self, field: &str) -> Result<(), Stop> {
        let node = self.node_here();
        let found = &mut self.found;
        if let Some(candidate) = found.nodes.candidate_at(node, field) {
            found.list[candidate].objects += 1;
            return Ok(());
        }
        let path = found.nodes.render(node, field);
        found.rendered = found.rendered.saturating_add(path.len());
        if found.rendered > self.bounds.rendered {
            return Err(Stop::OverBudget);
        }
        let candidate = match found.by_path.get(&path) {
            Some(candidate) => *candidate,
            None if found.list.len() == self.bounds.paths => return Err(Stop::PastLimit),
            None => found.add(path, field),
        };
        found.nodes.0[node]
            .fields
            .push((field.to_owned(), candidate));
        let joined = &mut found.list[candidate];
        joined.nodes.push(node);
        joined.objects += 1;
        joined.at_root |= node == ROOT;
        Ok(())
    }

    /// The node of the current value, interning the steps that lead to it.
    /// Interned frames form a prefix of the stack, so only the frames pushed
    /// since the last object are looked up.
    fn node_here(&mut self) -> usize {
        let (start, mut node) = self
            .frames
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, frame)| frame.node.map(|node| (index + 1, node)))
            .unwrap_or((0, ROOT));
        for frame in &mut self.frames[start..] {
            node = self.found.nodes.child(node, frame.edge);
            frame.node = Some(node);
            self.found.steps += 1;
        }
        node
    }
}

impl Candidates {
    fn add(&mut self, path: String, field: &str) -> usize {
        let candidate = self.list.len();
        self.list.push(Candidate {
            path: path.clone(),
            field: field.to_owned(),
            nodes: Vec::new(),
            objects: 0,
            at_root: false,
        });
        self.by_path.insert(path, candidate);
        candidate
    }
}
