//! The documents of YAML streams, each read on its own where that gives the same.

use std::borrow::Cow;
use std::ops::Range;

use libyaml_safer::{EventData as YamlEventData, Parser as YamlParser};
use memchr::memchr3;

use super::error::line_column;
use super::tree::Tree;
use super::value::{MAX_NESTING, call_libyaml, load_yaml_document};
use super::yaml_parser::{
    document_starts, has_plain_characters, parse_yaml_document, yaml_may_exceed_nesting,
};
use crate::{SearchError, StructuredMode};

/// A YAML stream split at its document markers.
pub(super) struct YamlStream<'t> {
    text: &'t str,
    starts: Vec<usize>,
    /// Documents can be read apart from each other.
    splits: bool,
}

impl<'t> YamlStream<'t> {
    pub(super) fn new(text: &'t str) -> Self {
        let splits = has_plain_characters(text);
        Self {
            text,
            starts: if splits {
                document_starts(text)
            } else {
                Vec::new()
            },
            splits,
        }
    }

    /// The spans of the documents, or `None` if only libyaml tells them apart. There is one
    /// for a stream without documents.
    pub(super) fn spans(&self) -> Option<Vec<Range<usize>>> {
        let ends = self.starts.iter().skip(1).copied();
        let ends = ends.chain(std::iter::once(self.text.len()));
        let spans = self.starts.iter().zip(ends);
        self.splits
            .then(|| spans.map(|(&start, end)| start..end).collect())
    }

    /// Reads the document at `span`, one of [`Self::spans`]. `None` if it can't be read apart
    /// from the others, or at all.
    pub(super) fn document(&self, span: Range<usize>) -> Option<Tree<'t>> {
        self.document_checked(span).ok().and_then(|(tree, _)| tree)
    }

    pub(super) fn document_checked(
        &self,
        span: Range<usize>,
    ) -> Result<(Option<Tree<'t>>, bool), SearchError> {
        if let Some(document) =
            parse_yaml_document(self.text, span.clone()).filter(Tree::can_follow_aliases)
        {
            return Ok((Some(document), true));
        }
        let mut documents = Vec::new();
        read_with_libyaml(self.text, span, |document| {
            documents.push(document);
            Ok(documents.len() == 1)
        })?;
        Ok((documents.pop(), false))
    }
}

/// Reads the first document of `text` if that takes no libyaml. Its aliases may stand for
/// nothing.
pub(super) fn read_first_yaml(text: &str) -> Option<Tree<'_>> {
    let first = YamlStream::new(text).spans()?.into_iter().next()?;
    parse_yaml_document(text, first)
}

/// Reads the documents of `text` up to one that can't be read.
///
/// # Returns
///
/// The documents, and the error that ended them, if any.
pub(super) fn read_yaml(text: &str) -> (Vec<Tree<'_>>, Option<SearchError>) {
    let stream = YamlStream::new(text);
    let documents = stream.spans().and_then(|spans| {
        let documents = spans.into_iter().map(|span| stream.document(span));
        documents.collect::<Option<Vec<_>>>()
    });
    if let Some(mut documents) = documents {
        // Only a stream without documents has one without nodes.
        documents.retain(|document| document.root().is_some());
        return (documents, None);
    }
    let mut documents = Vec::new();
    let read = read_with_libyaml(text, 0..text.len(), |document| {
        documents.push(document);
        Ok(true)
    });
    (documents, read.err())
}

/// `text` as libyaml-safer can read it: it panics at a block scalar or a backslash that ends
/// without a line break, so the text may get one, which is past the end that spans can have.
pub(super) fn libyaml_input(text: &str) -> Cow<'_, str> {
    let may_panic = || memchr3(b'|', b'>', b'\\', text.as_bytes()).is_some();
    if !text.ends_with('\n') && may_panic() {
        Cow::Owned(format!("{text}\n"))
    } else {
        Cow::Borrowed(text)
    }
}

pub(super) fn yaml_nesting_error(text: &str, offset: usize) -> SearchError {
    let (line, column) = line_column(text, offset);
    SearchError::StructuredParse {
        mode: StructuredMode::Yaml,
        message: format!("values are nested too deeply at line {line} column {column}"),
    }
}

/// Rejects excessive nesting before libyaml builds a document, while events are still lazy.
fn check_yaml_nesting(input: &str, text: &str, span: &Range<usize>) -> Result<(), SearchError> {
    let mut parser = YamlParser::new();
    let mut bytes = input.as_bytes();
    parser.set_input_string(&mut bytes);
    let mut depth = 0_usize;
    for event in parser {
        let event = call_libyaml(|| event)?;
        let offset = || {
            usize::try_from(event.start_mark.index).map_or(text.len(), |index| {
                span.start.saturating_add(index).min(text.len())
            })
        };
        match &event.data {
            YamlEventData::SequenceStart { .. } | YamlEventData::MappingStart { .. } => {
                if depth >= MAX_NESTING {
                    return Err(yaml_nesting_error(text, offset()));
                }
                depth += 1;
            }
            YamlEventData::SequenceEnd | YamlEventData::MappingEnd => {
                depth = depth.saturating_sub(1);
            }
            YamlEventData::Scalar { .. } | YamlEventData::Alias { .. } if depth >= MAX_NESTING => {
                return Err(yaml_nesting_error(text, offset()));
            }
            YamlEventData::StreamEnd => break,
            _ => {}
        }
    }
    Ok(())
}

/// Has libyaml read the part of `text` at `span`, and passes on each document until `visit`
/// returns false.
///
/// # Errors
///
/// Returns the error of the first document that can't be read, or that of `visit`.
pub(super) fn read_with_libyaml<'t>(
    text: &'t str,
    span: Range<usize>,
    mut visit: impl FnMut(Tree<'t>) -> Result<bool, SearchError>,
) -> Result<(), SearchError> {
    let input = libyaml_input(&text[span.clone()]);
    let trim_final_newline = input.len() > span.len();
    let mut parser = YamlParser::new();
    let mut bytes = input.as_bytes();
    parser.set_input_string(&mut bytes);
    loop {
        if yaml_may_exceed_nesting(&text[span.clone()]) {
            check_yaml_nesting(&input, text, &span)?;
        }
        let document = load_yaml_document(&mut parser)?;
        if document.nodes.is_empty() {
            return Ok(());
        }
        if !visit(Tree::from_libyaml(
            document,
            text,
            (span.start, span.len()),
            trim_final_newline,
        ))? {
            return Ok(());
        }
    }
}

#[cfg(all(test, feature = "cli"))]
mod tests {
    use super::*;
    use crate::json_scanner::PathSegment;
    use crate::structured::path::{yaml_event_navigate, yaml_tree_navigate};
    use crate::structured::tree::{NodeData, NodeRef};

    /// YAML with the syntax that files have, in ways that are easy to misread.
    const SNIPPETS: &[&str] = &[
        "a: 1\nb:\n  - x\n  - y: 2\n    z: 3\n  -\n  - - p\n    - q\nc: d\n",
        "a:\n- 1\n- b: 2\n  c:\n  - 3\nd:\n\ne: # none\nf: ''\n",
        "# top\n\n---\na: b # c\n---\n- 1\n...\n# end\n---\nlast\n",
        "text: one\n  two\n\n  three # not text\nurl: http://a.b/c#d?e=f\nq: a:b -c ? d\n",
        "s: 'it''s\n  folded\n\n  here'\nd: \"a\\tb\\\n  c\\u00e9 \\x41\n  d\"\n'k': \"v\"\n",
        "l: |\n  a\n   b\n\n  c\n\nf: >-\n  a\n  b\n\n   c\n  d\nk: |+\n  x\n\nn: |2\n    y\nz: 1\n",
        "f: {a: 1, 'b': [x, \"y\", {}], c, d: , e: {f: g}}\ng: [ ]\nh: [a,\n  b # c\n  , d]\n",
        "base: &b {x: 1, y: 2}\nd:\n  <<: *b\n  y: 3\nl: [*b, &s t, *s]\ne: &e\n  z: 1\nf: *e\n",
        "t: !!str 1\nu: !Ref a\nv: !Sub\n  - x\n  - y: !GetAtt a.b\nw: &a !!map\n  k: v\n&c k: *a\n",
        "a:\r\n  - b: c\r\n    d: |\r\n      x\r\n      y\r\n  - 'e\r\n    f'\r\n",
        "a: \"\u{e9}\u{4e2d}\" \nk\u{fc}: \u{1f600} x\nb: |\n  \u{e9}\n",
        "a:\n    b:\n        - c\n    d: -1\n    e: - 1\n",
        "- |\n a\n- >\n\n\n  b\n  c\n\n\n- |-\n- end",
        "a: |\n  foo",
        "a b: c\n? x\n: y\nd: %e\n@f: g\n",
        "properties:\n  ? ''\n  : type: array\n    items:\n      $ref: '#/x'\n  required:\n  - ''\n",
        "? key\n: value\nother: entry\n",
        "a: &x\n  ? k\n  : v\nb: *x\n",
        "\ta: 1\nb:\t2\nc: 3\t# d\n",
        "a: [1, 2\nb: 3\n",
        "plain\n",
        "\"quoted\"",
        "",
        "# only a comment",
        "# c\n%YAML 1.2\n---\na: 1\n",
        "%YAML 1.1\r\n\n--- !t\n- b\n...\n",
        "--- a\n--- |\n  b\n---\n--- {c: d}\n",
    ];

    /// What a tree says, however its values are stored.
    fn describe(node: NodeRef, out: &mut String) {
        use std::fmt::Write as _;

        if let NodeData::Alias(_) = node.data() {
            // libyaml's documents only have what an alias stands for.
            write!(out, "*{:?} ", node.resolved().span()).expect("strings can be written to");
            return;
        }
        let kind = match node.data() {
            NodeData::Sequence => "sequence",
            NodeData::Mapping => "mapping",
            NodeData::Written(_) | NodeData::Read(..) | NodeData::Alias(_) => "scalar",
        };
        let is_standard = |tag: &&str| {
            ["str", "map", "seq"]
                .iter()
                .any(|name| tag.strip_prefix("tag:yaml.org,2002:") == Some(name))
        };
        let tag = node.tag().filter(|tag| !is_standard(tag));
        let span = node.span();
        let scalar = node.scalar();
        write!(out, "{kind} {span:?} {scalar:?} {tag:?} (").expect("strings can be written to");
        node.children().for_each(|child| describe(child, out));
        out.push_str(") ");
    }

    fn described(tree: &Tree) -> String {
        let mut out = String::new();
        if let Some(root) = tree.root() {
            describe(root, &mut out);
        }
        out
    }

    /// Asserts that `text` reads as it does with libyaml, and returns whether it reads without.
    fn assert_reads_as_libyaml(text: &str) -> bool {
        // A last line of blanks only counts for a block scalar with a line break, which libyaml
        // is given.
        if matches!(libyaml_input(text), Cow::Owned(_)) && text.ends_with([' ', '\t', '\r']) {
            return false;
        }
        let stream = YamlStream::new(text);
        let mut expected = Vec::new();
        let result = read_with_libyaml(text, 0..text.len(), |tree| {
            expected.push(described(&tree));
            Ok(true)
        });
        // libyaml-safer panics at a tag right before a comma.
        let panicked = |error: &SearchError| error.to_string().contains("can't be read");
        if result.as_ref().is_err_and(panicked) {
            return false;
        }
        // The byte parser keeps the nearest repeated anchor; libyaml rejects those documents.
        if result
            .as_ref()
            .is_err_and(|error| error.to_string().contains("duplicate anchor"))
        {
            return false;
        }
        let Some(spans) = stream.spans() else {
            return false;
        };
        let read: Vec<_> = (spans.into_iter())
            .map(|span| parse_yaml_document(text, span).filter(Tree::can_follow_aliases))
            .collect();
        // Documents before one that isn't valid read the same too.
        let mut documents = Vec::new();
        for tree in read.iter().flatten().filter(|tree| tree.root().is_some()) {
            documents.push(described(tree));
        }
        if read.iter().all(Option::is_some) {
            assert!(result.is_ok(), "{result:?} from libyaml for {text:?}");
            assert_eq!(documents, expected, "{text:?}");
        }
        if let Some(tree) = read_first_yaml(text) {
            assert_navigates_as_events(text, &tree);
        }
        read.iter().all(Option::is_some)
    }

    /// Asserts that paths to some nodes of `tree` find what libyaml's events find.
    fn assert_navigates_as_events(text: &str, tree: &Tree) {
        let Some(root) = tree.root() else {
            return;
        };
        let mut paths = vec![(root, Vec::new())];
        let mut next = 0;
        while next < paths.len().min(12) {
            let (node, path) = paths[next].clone();
            next += 1;
            let mut add = |child, segment| {
                let mut path = path.clone();
                path.push(segment);
                paths.push((child, path));
            };
            match node.data() {
                NodeData::Sequence => {
                    let items = node.children().enumerate();
                    items.for_each(|(index, item)| add(item, PathSegment::Index(index)));
                }
                NodeData::Mapping => {
                    for (key, value) in node.written_pairs() {
                        let key = key.scalar().map_or("none", |(key, _)| key);
                        add(value, PathSegment::Key(key.to_owned()));
                    }
                }
                NodeData::Written(_) | NodeData::Read(..) | NodeData::Alias(_) => {}
            }
        }
        for (_, path) in paths.iter().take(12) {
            let expected = match yaml_event_navigate(text, path) {
                Some(Ok(span)) => Some(span),
                Some(Err(error)) => panic!("{error} for {text:?}"),
                None => None,
            };
            let found = yaml_tree_navigate(tree, path);
            assert_eq!(found, expected, "{path:?} in {text:?}");
        }
    }

    #[test]
    fn yaml_reads_as_libyaml_reads_it() {
        let own = SNIPPETS.iter().filter(|text| assert_reads_as_libyaml(text));
        assert!(own.count() >= 17);
        assert!(assert_reads_as_libyaml(
            "properties:\n  ? ''\n  : type: array\n    items:\n      $ref: '#/x'\n  required:\n  - ''\n"
        ));
        assert!(assert_reads_as_libyaml("? key\n: value\nother: entry\n"));
    }

    #[test]
    fn libyaml_block_scalars_do_not_keep_an_appended_line_break() {
        fn final_scalar(text: &str) -> String {
            let mut values = Vec::new();
            read_with_libyaml(text, 0..text.len(), |tree| {
                values.extend(
                    tree.nodes()
                        .filter_map(|node| node.scalar().map(|(value, _)| value.to_owned())),
                );
                Ok(true)
            })
            .expect("the YAML reads");
            values.pop().expect("the document has a scalar")
        }

        for (text, expected) in [
            ("- - '\u{2028}'\n- >\n i", "i"),
            (" e: \n y: #\n ? é\n :\n#\n >+\n ", ""),
            ("a: |\n  x", "x"),
            ("a: |+\n  x", "x"),
            ("a: |+\n  x\r", "x\n"),
            ("a: |+\n  x\n\n  ", "x\n\n"),
            ("a: |+\n  x\n\n", "x\n\n"),
            ("a: |-\n  x\n\n  ", "x"),
            ("a: >+\n  x\n  ", "x\n"),
            ("a: >-\n  x\n\n  ", "x"),
        ] {
            assert_eq!(final_scalar(text), expected, "{text:?}");
        }
    }

    #[test]
    fn libyaml_indentless_sequence_ends_before_an_explicit_key() {
        use crate::{SearchConfig, Searcher};

        let text = "a:\n- x\n? t\n: y\n";
        let config = SearchConfig::builder()
            .structured_mode(Some(StructuredMode::Yaml))
            .build();
        let searcher = Searcher::new(["$.a"], config).expect("the pattern compiles");
        let matches = searcher.find_structured(text).expect("the YAML reads");
        assert_eq!(matches.len(), 1);
        assert_eq!((matches[0].start, matches[0].end), (3, 7));
        assert_eq!(matches[0].node_text, "- x\n");
        let values: Vec<serde_json::Value> = searcher
            .find_structured_values(text)
            .expect("the matched sequence reads");
        assert_eq!(values, [serde_json::json!(["x"])]);
    }

    #[test]
    fn changed_yaml_reads_as_libyaml_reads_it_or_is_left_to_it() {
        const ROUNDS: usize = 400;
        const PIECES: &[&str] = &[
            " ", "  ", "\n", "\n\n", ":", ": ", "- ", "#", " #", "'", "\"", "\\", "[", "]", "{",
            "}", ",", "|", ">", "&a ", "*a", "!t ", "?", "? ", "\t", "\r\n", "---", "\n---\n",
            "...", "<<: ", "%", "-", "+", "2", "a", "\u{e9}", "@", "`", "=", "\n  ", "\n- ",
            "\nb: ",
        ];
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut random = |below: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state >> 33).expect("31 bits fit") % below
        };
        let mut own = 0;
        for _ in 0..ROUNDS {
            for snippet in SNIPPETS {
                let mut text = (*snippet).to_owned();
                for _ in 0..=random(3) {
                    let mut at = random(text.len() + 1);
                    while !text.is_char_boundary(at) {
                        at -= 1;
                    }
                    let removed = text[at..]
                        .chars()
                        .take(random(4))
                        .map(char::len_utf8)
                        .sum::<usize>();
                    text.replace_range(
                        at..at + removed,
                        if random(4) == 0 {
                            ""
                        } else {
                            PIECES[random(PIECES.len())]
                        },
                    );
                }
                own += usize::from(assert_reads_as_libyaml(&text));
            }
        }
        assert!(own > ROUNDS * SNIPPETS.len() / 4, "{own}");
    }
}
