use super::json_marks::select::{Relation, Selector};
use super::value_de::{Shape, ValueDeError, ValueNode};
use super::with_stack_room;

/// The nodes below `root` that a path of `selector` matches, in document order, without entering
/// what no path can match in.
pub(super) fn items<'source, N: ValueNode<'source>>(
    root: N,
    selector: &Selector,
    limit: usize,
) -> Result<Vec<N>, ValueDeError> {
    let mut items = Vec::with_capacity(limit.min(64));
    if limit != 0 {
        visit(
            root,
            selector,
            selector.initial(),
            selector.initial_accepted(),
            limit,
            &mut items,
        )?;
    }
    Ok(items)
}

fn visit<'source, N: ValueNode<'source>>(
    node: N,
    selector: &Selector,
    state: u64,
    accepted: u64,
    limit: usize,
    items: &mut Vec<N>,
) -> Result<(), ValueDeError> {
    if items.len() >= limit || (state == 0 && accepted == 0) {
        return Ok(());
    }
    if accepted != 0 {
        let mut pending = accepted;
        while pending != 0 && items.len() < limit {
            items.push(node);
            pending &= pending - 1;
        }
        if state == 0 || items.len() >= limit {
            return Ok(());
        }
    }
    if !node.is_collection() {
        return Ok(());
    }
    match node.shape()? {
        Shape::List(values) => {
            for (index, child) in values.enumerate() {
                visit_child(child, Relation::Index(index), selector, state, limit, items)?;
                if items.len() >= limit {
                    break;
                }
            }
        }
        Shape::Table(_, entries) => {
            for (key, child) in entries {
                visit_child(child, Relation::Key(&key), selector, state, limit, items)?;
                if items.len() >= limit {
                    break;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn visit_child<'source, N: ValueNode<'source>>(
    child: N,
    relation: Relation<'_>,
    selector: &Selector,
    state: u64,
    limit: usize,
    items: &mut Vec<N>,
) -> Result<(), ValueDeError> {
    let (child_state, child_accepted) = selector.child(state, relation);
    with_stack_room(|| visit(child, selector, child_state, child_accepted, limit, items))
}

#[cfg(test)]
mod tests {
    use super::super::StructuredEngine;
    use crate::{SearchConfig, StructuredMode};

    #[test]
    fn walk_matches_the_collector_for_paths_and_limits() {
        let documents = [
            "version = \"1\"\n[[package]]\nname = \"one\"\ndependencies = [{name = \"a\"}]\n[[package]]\nname = \"two\"\ndependencies = []\n",
            "[server]\nhost = \"h\"\n[other]\nk = 1\n[server.tls]\non = true\n[[jobs]]\nname = \"one\"\n[[jobs]]\nname = \"two\"\n",
            "a.b.c = 1\na.d = 2\nt = {x = 1, y = {z = 2}}\n[[items]]\nname = \"one\"\n[[items]]\nname = \"two\"\n",
        ];
        let pattern_sets: &[&[&str]] = &[
            &["$.version"],
            &["$"],
            &["$.package[*].name"],
            &["$.package[*].dependencies[*].name"],
            &["$.a", "$..a"],
            &["$.items[0]", "$.items[*]"],
            &["$.items[*].name", "$.items[*].dependencies[*].name"],
        ];
        for text in documents {
            for patterns in pattern_sets {
                let raw: Vec<Vec<u8>> = patterns
                    .iter()
                    .map(|pattern| pattern.as_bytes().to_vec())
                    .collect();
                let config = SearchConfig::builder()
                    .structured_mode(Some(StructuredMode::Toml))
                    .build();
                let engine = StructuredEngine::new(&raw, config).expect("patterns compile");
                let arena = toml_spanner::Arena::new();
                let document = toml_spanner::parse(text, &arena).expect("document parses");
                for limit in [0, 1, 2, usize::MAX] {
                    let walked = engine
                        .toml_value_items(document.table().as_item(), text, config, limit)
                        .expect("walk reads values");
                    let collected = engine
                        .toml_value_items_collected(document.table().as_item(), text, config, limit)
                        .expect("collector reads values");
                    assert_eq!(walked.len(), collected.len(), "{patterns:?} {limit}");
                    for (left, right) in walked.iter().zip(&collected) {
                        assert!(std::ptr::eq(*left, *right), "{patterns:?} {limit}");
                    }
                }
            }
        }
    }
}
