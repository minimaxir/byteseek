//! Values of YAML documents with the aliases in them replaced by what they stand for.

use std::borrow::Cow;
use std::cell::OnceCell;
use std::iter;

use hashbrown::HashMap;
use libyaml_safer::{
    Document as YamlDocument, Node as YamlNode, NodeData as YamlNodeData, Parser as YamlParser,
};

use super::compact::{
    comparable_json, one_line_value, write_comparable_scalar, write_list, write_quoted, write_tag,
};
use super::value::{load_yaml_document, yaml_document_byte_range, yaml_mapping_entries};
use super::with_stack_room;
use crate::{StructuredMatch, StructuredMode};

/// A structured document or a stream of them, parsed when a value can't be told from its own
/// text.
pub(crate) struct Documents<'t> {
    text: &'t str,
    mode: StructuredMode,
    /// There may be several YAML documents.
    may_be_stream: bool,
    yaml: OnceCell<Yaml<'t>>,
}

/// YAML documents and where their nodes are.
struct Yaml<'t> {
    documents: Vec<YamlDocument>,
    /// The start and end of each node, and its document and index there, in order.
    nodes: Vec<(usize, usize, usize, usize)>,
    /// The nodes that have each anchor, in order.
    anchors: HashMap<&'t str, Vec<usize>>,
}

impl<'t> Yaml<'t> {
    /// Reads the documents of `text`, up to one that can't be read.
    fn new(text: &'t str) -> Self {
        let mut parser = YamlParser::new();
        let mut bytes = text.as_bytes();
        parser.set_input_string(&mut bytes);
        let documents: Vec<_> = iter::from_fn(|| load_yaml_document(&mut parser).ok())
            .take_while(|document| !document.nodes.is_empty())
            .collect();
        let mut nodes: Vec<_> = (documents.iter().enumerate())
            .flat_map(|(document, read)| {
                (read.nodes.iter().enumerate()).filter_map(move |(index, node)| {
                    let (start, end) = yaml_document_byte_range(node)?;
                    Some((start, end, document, index))
                })
            })
            .collect();
        nodes.sort_unstable();
        let mut anchors = HashMap::<_, Vec<usize>>::new();
        for (index, &(start, ..)) in nodes.iter().enumerate() {
            if let Some(anchor) = text[start..].strip_prefix('&') {
                anchors.entry(anchor_name(anchor)).or_default().push(index);
            }
        }
        Self {
            documents,
            nodes,
            anchors,
        }
    }
}

/// The name of an anchor or alias that starts `text`.
fn anchor_name(text: &str) -> &str {
    let end = text.find(|next: char| next.is_whitespace() || matches!(next, ',' | ']' | '}'));
    &text[..end.unwrap_or(text.len())]
}

impl<'t> Documents<'t> {
    pub(crate) fn new(text: &'t str, mode: StructuredMode) -> Self {
        Self {
            text,
            mode,
            may_be_stream: mode == StructuredMode::Yaml && text.contains("---"),
            yaml: OnceCell::new(),
        }
    }

    fn yaml(&self) -> &Yaml<'t> {
        self.yaml.get_or_init(|| Yaml::new(self.text))
    }

    /// The length of the index that `path` starts with if it names one of several documents.
    pub(crate) fn index_len(&self, path: &str) -> usize {
        let is_stream = self.may_be_stream && self.yaml().documents.len() > 1;
        match path.find(']') {
            Some(end) if is_stream && path.starts_with("$[") => end - "$".len() + 1,
            _ => 0,
        }
    }

    /// The text of the value `item`: what its alias stands for if it is one, and without the
    /// anchor that names it for others.
    pub(crate) fn node_text(&self, item: &StructuredMatch<'t>) -> &'t str {
        let text = item.node_text;
        if self.mode != StructuredMode::Yaml || !text.starts_with(['*', '&']) {
            return text;
        }
        let Some((_, node)) = self.node(item) else {
            return text;
        };
        let text =
            yaml_document_byte_range(node).map_or(text, |(start, end)| &self.text[start..end]);
        text.strip_prefix('&')
            .and_then(|named| named.split_once(' '))
            .filter(|(_, value)| !value.contains('\n'))
            .map_or(text, |(_, value)| value.trim_start())
    }

    /// The value of `item` as JSON on one line, so that equal values are the same text however
    /// their documents write them: `0x10` as `16`, `~` as `null`, and `'a'` as `"a"`. Values
    /// that JSON doesn't have, or that can't be read, are as they are written.
    pub(crate) fn comparable(&self, item: &StructuredMatch<'t>) -> Cow<'t, str> {
        let value = match self.mode {
            StructuredMode::Yaml => self.node(item).map(|(document, node)| {
                let mut value = String::with_capacity(item.node_text.len());
                with_stack_room(|| self.write(&mut value, document, node));
                value
            }),
            StructuredMode::Json | StructuredMode::Toml => {
                comparable_json(self.mode, item.node_text, &item.path)
            }
        };
        let written = || one_line_value(self.mode, item.node_text, &item.path, 0);
        value.map_or_else(written, Cow::Owned)
    }

    /// The YAML node that `item` is, or that its alias stands for.
    fn node(&self, item: &StructuredMatch) -> Option<(&YamlDocument, &YamlNode)> {
        let yaml = self.yaml();
        let first = yaml.nodes.partition_point(|node| node.0 < item.start);
        let node = if let Some(alias) = item.node_text.strip_prefix('*') {
            // An anchor can be defined again, and an alias stands for the last one before it.
            let named = yaml.anchors.get(anchor_name(alias))?;
            named[..named.partition_point(|&node| node < first)]
                .last()
                .copied()?
        } else {
            let text = item.node_text.trim_end();
            let same = (first..yaml.nodes.len())
                .take_while(|&node| yaml.nodes[node].0 == item.start)
                .filter(|&node| self.text[item.start..yaml.nodes[node].1].trim_end() == text);
            // A collection starts where its first item does.
            same.max_by_key(|&node| {
                let (.., document, index) = yaml.nodes[node];
                let data = &yaml.documents[document].nodes[index].data;
                !matches!(data, YamlNodeData::Scalar { .. })
            })?
        };
        let (.., document, index) = yaml.nodes[node];
        let document = &yaml.documents[document];
        Some((document, &document.nodes[index]))
    }

    fn write(&self, out: &mut String, document: &YamlDocument, node: &YamlNode) {
        // Nodes without a tag have the standard one for what they are.
        let is_tagged = |tag: &str| {
            let start = yaml_document_byte_range(node).map_or(0, |(start, _)| start);
            !tag.starts_with("tag:yaml.org,2002:") || self.text[start..].starts_with('!')
        };
        write_tag(out, node.tag.as_deref().filter(|tag| is_tagged(tag)));
        match &node.data {
            YamlNodeData::NoNode => out.push_str("null"),
            YamlNodeData::Scalar { value, style } => write_comparable_scalar(out, value, *style),
            YamlNodeData::Sequence { items, .. } => {
                let items = items.iter().filter_map(|&item| document.get_node(item));
                write_list(out, ('[', ']'), items, |out, item| {
                    self.write(out, document, item);
                });
            }
            YamlNodeData::Mapping { pairs, .. } => {
                let mut entries: Vec<_> =
                    yaml_mapping_entries(document, pairs, self.text).collect();
                entries.sort_unstable_by_key(|&(key, _)| key);
                write_list(out, ('{', '}'), entries.into_iter(), |out, (key, value)| {
                    write_quoted(out, key);
                    out.push_str(": ");
                    self.write(out, document, value);
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SearchConfig, Searcher, StructuredMatchKind};

    /// The comparable values that `pattern` finds in `yaml`.
    fn values(yaml: &str, pattern: &str) -> Vec<String> {
        let config = SearchConfig::builder()
            .structured_mode(Some(StructuredMode::Yaml))
            .build();
        let searcher = Searcher::new([pattern], config).expect("the pattern is a path");
        let documents = Documents::new(yaml, StructuredMode::Yaml);
        let found = searcher.find_structured(yaml).expect("the text is YAML");
        found
            .iter()
            .map(|item| documents.comparable(item).into_owned())
            .collect()
    }

    #[test]
    fn aliases_and_merges_are_what_they_stand_for() {
        let yaml =
            "d: &d\n  cpu: 4\n  mem: 8Gi\na:\n  x: *d\n  y:\n    <<: *d\n    cpu: 1\n  z: [*d]\n";

        assert_eq!(values(yaml, "$.a.x"), [r#"{"cpu": 4, "mem": "8Gi"}"#]);
        assert_eq!(values(yaml, "$.a.y"), [r#"{"cpu": 1, "mem": "8Gi"}"#]);
        assert_eq!(values(yaml, "$.a.z"), [r#"[{"cpu": 4, "mem": "8Gi"}]"#]);
    }

    #[test]
    fn predicates_compare_what_aliases_stand_for() {
        let yaml = "n: &n 9\na:\n  replicas: *n\n";

        assert_eq!(values(yaml, "$.a.replicas > 0"), ["9"]);
        assert_eq!(values(yaml, "$.a.replicas"), ["9"]);
    }

    /// The comparable value of `text`, a whole document.
    fn comparable(mode: StructuredMode, text: &str) -> String {
        let item = StructuredMatch {
            pattern_index: 0,
            match_kind: StructuredMatchKind::Path,
            path: "$.a".to_owned(),
            node_text: text,
            start: 0,
            end: text.len(),
        };
        Documents::new(text, mode).comparable(&item).into_owned()
    }

    #[test]
    fn equal_values_compare_the_same_in_every_format() {
        let json = |text| comparable(StructuredMode::Json, text);
        let yaml = |text| comparable(StructuredMode::Yaml, text);
        let toml = |text| comparable(StructuredMode::Toml, text);

        for value in [
            json("\"256Mi\""),
            yaml("256Mi"),
            yaml("'256Mi'"),
            toml("'256Mi'"),
        ] {
            assert_eq!(value, "\"256Mi\"");
        }
        for value in [
            json("8080.0"),
            yaml("8_080"),
            yaml("0x1F90"),
            toml("0x1F90"),
        ] {
            assert_eq!(value, "8080");
        }
        for value in [json("null"), yaml("~"), yaml(""), yaml("Null")] {
            assert_eq!(value, "null");
        }
        assert_eq!(yaml("\"504\""), "\"504\"");
        assert_eq!([yaml("0644"), yaml("644")], ["0644", "644"]);
        assert_eq!([yaml("!Ref a"), yaml("a")], ["!Ref \"a\"", "\"a\""]);
        assert_eq!(
            [toml("2026-01-02"), toml("'2026-01-02'")],
            ["2026-01-02", "\"2026-01-02\""]
        );
        assert_eq!(json("{\"b\":1,\"a\":[1.5]}"), yaml("{a: [1.5], b: 1}"));
        assert_eq!(json("12345678901234567890123"), "12345678901234567890123");
    }

    #[test]
    fn only_paths_in_streams_start_with_a_document() {
        let one = Documents::new("- a: 1\n", StructuredMode::Yaml);
        let two = Documents::new("a: 1\n---\na: 2\n", StructuredMode::Yaml);

        assert_eq!(one.index_len("$[0].a"), 0);
        assert_eq!(two.index_len("$[12].a"), "[12]".len());
    }
}
