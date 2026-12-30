#[cfg(feature = "python")]
use toml_spanner::{Item as TomlItem, Value as TomlValue};

use super::fast::path_ends_with;
use super::objects::PredicateObjects;
use super::predicate::PredicateNode;
use super::tree::{NodeData, NodeRef, Tree};
use super::value::mapping_entries;
use super::{CompiledPredicatePattern, StructuredEngine, with_stack_room};
use crate::jq_path::{append_array_segment, append_key_segment};
use crate::structured_predicate::evaluate_clause;
use crate::{SearchConfig, SearchError, StructuredPredicateHandling};

/// The state of one sequential object search over a parsed tree.
struct ObjectWalk<'engine, 'text, I> {
    haystack: &'text str,
    states: Vec<(&'engine CompiledPredicatePattern, PredicateObjects)>,
    /// Resolved nodes used to build values, indexed by their walk-order number.
    nodes: Vec<I>,
}

impl<'engine, 'text, I> ObjectWalk<'engine, 'text, I> {
    fn new(engine: &'engine StructuredEngine, haystack: &'text str) -> Self {
        let states = engine
            .compiled_predicates
            .iter()
            .map(|pattern| (pattern, PredicateObjects::new(pattern.clauses.len())))
            .collect();
        Self {
            haystack,
            states,
            nodes: Vec::new(),
        }
    }

    /// Enters a container, assigning its walk-order number.
    fn enter(&mut self, node: I, containers: &mut Vec<usize>) {
        let key = self.nodes.len();
        self.nodes.push(node);
        containers.push(key);
    }

    /// Records every clause satisfied by one scalar and its containing objects.
    fn record_scalar(
        &mut self,
        node: impl PredicateNode<'text>,
        path: &[u8],
        depth: usize,
        containers: &[usize],
    ) {
        let Ok(resolved) = node.scalar(self.haystack) else {
            return;
        };
        let value = resolved.value;
        let span = (resolved.start, resolved.end);
        for (pattern, objects) in &mut self.states {
            for clause in &pattern.clauses {
                if !path_ends_with(path, &clause.suffix_bytes)
                    || !matches!(evaluate_clause(&value, &clause.operator), Ok(true))
                {
                    continue;
                }
                let Some(object_depth) = depth.checked_sub(clause.segments.len()) else {
                    continue;
                };
                let Some(&key) = containers.get(object_depth) else {
                    continue;
                };
                objects.record(&key.to_ne_bytes(), clause.clause_index, span);
            }
        }
    }

    /// Returns complete objects in document order, deduplicated across patterns.
    fn finish(self, limit: usize) -> Vec<I>
    where
        I: Copy + Send + Sync,
    {
        let mut found = Vec::new();
        for (_, objects) in &self.states {
            found.extend(objects.map_complete(|key, _| {
                let key =
                    usize::from_ne_bytes(key.try_into().expect("object keys are usize values"));
                (key, self.nodes[key])
            }));
        }
        found.sort_unstable_by_key(|(order, _)| *order);
        found.dedup_by_key(|(order, _)| *order);
        found.truncate(limit);
        found.into_iter().map(|(_, identity)| identity).collect()
    }
}

/// Walks one YAML value, retaining container identities by depth.
fn walk_yaml<'engine, 'text, 'source>(
    walk: &mut ObjectWalk<'engine, 'text, u32>,
    node: NodeRef<'text, 'source>,
    path: &mut Vec<u8>,
    depth: usize,
    containers: &mut Vec<usize>,
) {
    match node.data() {
        NodeData::Mapping => {
            walk.enter(node.index(), containers);
            for (key, child) in mapping_entries(node, walk.haystack, false) {
                let path_len = path.len();
                append_key_segment(path, key.as_bytes());
                walk_yaml(walk, child, path, depth + 1, containers);
                path.truncate(path_len);
            }
            containers.pop();
        }
        NodeData::Sequence => {
            walk.enter(node.index(), containers);
            for (index, child) in node.items().enumerate() {
                let path_len = path.len();
                append_array_segment(path, index);
                walk_yaml(walk, child, path, depth + 1, containers);
                path.truncate(path_len);
            }
            containers.pop();
        }
        NodeData::Written(_) | NodeData::Read(..) | NodeData::Alias(_) => {
            walk.record_scalar(node, path, depth, containers);
        }
    }
}

/// Walks one TOML value, retaining table identities by depth.
#[cfg(feature = "python")]
fn walk_toml<'engine, 'text, 'source>(
    walk: &mut ObjectWalk<'engine, 'text, &'text TomlItem<'source>>,
    node: &'text TomlItem<'source>,
    path: &mut Vec<u8>,
    depth: usize,
    containers: &mut Vec<usize>,
) {
    match node.value() {
        TomlValue::Array(values) => {
            walk.enter(node, containers);
            for (index, child) in values.iter().enumerate() {
                let path_len = path.len();
                append_array_segment(path, index);
                walk_toml(walk, child, path, depth + 1, containers);
                path.truncate(path_len);
            }
            containers.pop();
        }
        TomlValue::Table(entries) => {
            walk.enter(node, containers);
            for (key, child) in entries {
                let path_len = path.len();
                append_key_segment(path, key.name.as_bytes());
                walk_toml(walk, child, path, depth + 1, containers);
                path.truncate(path_len);
            }
            containers.pop();
        }
        TomlValue::String(_)
        | TomlValue::Integer(_)
        | TomlValue::Float(_)
        | TomlValue::Boolean(_)
        | TomlValue::DateTime(_) => walk.record_scalar(node, path, depth, containers),
    }
}

impl StructuredEngine {
    /// Runs one object walk with the shared validation and search setup.
    fn predicate_objects<'engine, 'text, I>(
        &'engine self,
        haystack: &'text str,
        config: SearchConfig,
        limit: usize,
        visit: impl FnOnce(&mut ObjectWalk<'engine, 'text, I>, &mut Vec<u8>, &mut Vec<usize>),
    ) -> Result<Vec<I>, SearchError>
    where
        I: Copy + Send + Sync,
    {
        if config.structured_predicate_handling() != StructuredPredicateHandling::Ignore {
            return Err(SearchError::PredicateObjectsStrict);
        }
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut walk = ObjectWalk::new(self, haystack);
        let mut path = vec![b'$'];
        let mut containers = Vec::new();
        with_stack_room(|| visit(&mut walk, &mut path, &mut containers));
        Ok(walk.finish(limit))
    }

    /// Finds YAML objects satisfying every clause of each predicate pattern.
    pub(crate) fn yaml_predicate_objects<'text, 'source>(
        &self,
        tree: &'text Tree<'source>,
        haystack: &'text str,
        config: SearchConfig,
        limit: usize,
    ) -> Result<Vec<u32>, SearchError> {
        self.predicate_objects(haystack, config, limit, |walk, path, containers| {
            if let Some(root) = tree.root() {
                walk_yaml(walk, root, path, 0, containers);
            }
        })
    }

    /// Finds TOML tables and arrays satisfying every clause of each predicate pattern.
    #[cfg(feature = "python")]
    pub(crate) fn toml_predicate_objects<'text, 'source>(
        &self,
        root: &'text TomlItem<'source>,
        haystack: &'text str,
        config: SearchConfig,
        limit: usize,
    ) -> Result<Vec<&'text TomlItem<'source>>, SearchError> {
        self.predicate_objects(haystack, config, limit, |walk, path, containers| {
            walk_toml(walk, root, path, 0, containers);
        })
    }
}
