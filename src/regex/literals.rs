//! Literals that the matches of an expression must contain, to find lines by.

use regex_syntax::hir::{Class, Hir, HirKind};

/// Most literals that stand for one part of an expression, as each adds to the cost of a scan.
const MOST_ALTERNATIVES: usize = 8;
/// Most literals that a whole pattern set is found by.
const MOST_LITERALS: usize = 64;
/// Most characters of a class that are told apart.
const MOST_MEMBERS: usize = 16;
/// Shortest literal that is rarer than the lines it is looked for in.
const MIN_LEN: usize = 2;

/// Literals of which every match contains one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Literals {
    pub(super) texts: Vec<Vec<u8>>,
    /// Their ASCII letters stand for both cases.
    pub(super) folds: bool,
}

impl Literals {
    /// The rarest literals of which every match of one of `expressions` contains one.
    pub(super) fn required_by(expressions: &[Hir]) -> Option<Self> {
        let mut all = Self::empty_text();
        all.texts.clear();
        for expression in expressions {
            let required = required(expression)?;
            all.folds |= required.folds;
            all.texts.extend(required.texts);
        }
        all.texts.sort_unstable();
        all.texts.dedup();
        (1..=MOST_LITERALS)
            .contains(&all.texts.len())
            .then_some(all)
    }

    /// What an expression that only matches empty text matches.
    fn empty_text() -> Self {
        Self {
            texts: vec![Vec::new()],
            folds: false,
        }
    }

    /// Every text of `self` followed by every one of `next`, unless there are too many.
    fn then(&self, next: &Self) -> Option<Self> {
        if self.texts.len() * next.texts.len() > MOST_ALTERNATIVES {
            return None;
        }
        let pairs =
            (self.texts.iter()).flat_map(|text| next.texts.iter().map(move |end| (text, end)));
        Some(Self {
            texts: pairs
                .map(|(text, end)| [text.as_slice(), end].concat())
                .collect(),
            folds: self.folds || next.folds,
        })
    }

    /// Roughly how many of them a byte of text starts, with a charge for looking for each.
    /// `None` if they are too short to look for.
    fn cost(&self) -> Option<f64> {
        const CHARGE: f64 = 1e-6;
        let frequency = |byte: &u8| match byte.to_ascii_lowercase() {
            b' ' => 0.15,
            b'e' | b't' | b'a' | b'o' | b'i' | b'n' | b's' | b'r' => 0.06,
            b'0'..=b'9' if !byte.is_ascii_alphabetic() => 0.04,
            _ if byte.is_ascii_uppercase() && !self.folds => 0.01,
            b'a'..=b'z' => 0.025,
            b'.' | b',' | b'-' | b'_' | b':' | b'/' | b'"' | b'=' => 0.02,
            _ => 0.005,
        };
        let is_long = self.texts.iter().all(|text| text.len() >= MIN_LEN);
        let expected = |text: &Vec<u8>| text.iter().map(frequency).product::<f64>() + CHARGE;
        (is_long && !self.texts.is_empty()).then(|| self.texts.iter().map(expected).sum())
    }
}

/// The best literals found so far and what they cost.
#[derive(Default)]
struct Best(Option<(f64, Literals)>);

impl Best {
    fn offer(&mut self, literals: Literals) {
        if let Some(cost) = literals.cost()
            && self.0.as_ref().is_none_or(|(least, _)| cost < *least)
        {
            self.0 = Some((cost, literals));
        }
    }
}

/// The rarest literals of which every match of `expression` contains one.
fn required(expression: &Hir) -> Option<Literals> {
    let mut best = Best::default();
    if let Some(texts) = all_texts(expression) {
        best.offer(texts);
    }
    match expression.kind() {
        HirKind::Capture(capture) => return required(&capture.sub),
        HirKind::Repetition(repetition) if repetition.min > 0 => return required(&repetition.sub),
        HirKind::Alternation(branches) => {
            let mut all = Literals {
                texts: Vec::new(),
                folds: false,
            };
            for branch in branches {
                let required = required(branch)?;
                all.folds |= required.folds;
                all.texts.extend(required.texts);
            }
            if all.texts.len() <= MOST_LITERALS {
                best.offer(all);
            }
        }
        HirKind::Concat(parts) => {
            // Text that parts next to each other match.
            let mut run = Literals::empty_text();
            for part in parts {
                let repeated = match part.kind() {
                    HirKind::Repetition(repetition) if repetition.min > 0 => Some(&repetition.sub),
                    _ => None,
                };
                let texts = all_texts(repeated.map_or(part, |sub| sub));
                let joined = texts.as_ref().and_then(|texts| run.then(texts));
                if joined.is_none() || texts.as_ref().is_some_and(|texts| texts.texts.len() > 1) {
                    best.offer(run);
                }
                run = match (joined, texts) {
                    (Some(joined), Some(texts)) if repeated.is_some() => {
                        // More may come between its first text and its last.
                        best.offer(joined);
                        texts
                    }
                    (Some(joined), _) => joined,
                    (None, Some(texts)) => texts,
                    (None, None) => {
                        if let Some(required) = required(part) {
                            best.offer(required);
                        }
                        Literals::empty_text()
                    }
                };
            }
            best.offer(run);
        }
        HirKind::Empty
        | HirKind::Literal(_)
        | HirKind::Class(_)
        | HirKind::Look(_)
        | HirKind::Repetition(_) => {}
    }
    best.0.map(|(_, literals)| literals)
}

/// All texts that `expression` matches, if they are few.
fn all_texts(expression: &Hir) -> Option<Literals> {
    match expression.kind() {
        // Assertions match no text of their own.
        HirKind::Empty | HirKind::Look(_) => Some(Literals::empty_text()),
        HirKind::Literal(literal) => Some(Literals {
            texts: vec![literal.0.to_vec()],
            folds: false,
        }),
        HirKind::Class(class) => class_texts(class),
        HirKind::Capture(capture) => all_texts(&capture.sub),
        HirKind::Concat(parts) => parts
            .iter()
            .try_fold(Literals::empty_text(), |texts, part| {
                texts.then(&all_texts(part)?)
            }),
        HirKind::Alternation(branches) => {
            let mut all = Literals {
                texts: Vec::new(),
                folds: false,
            };
            for branch in branches {
                let texts = all_texts(branch)?;
                all.folds |= texts.folds;
                all.texts.extend(texts.texts);
                if all.texts.len() > MOST_ALTERNATIVES {
                    return None;
                }
            }
            Some(all)
        }
        HirKind::Repetition(_) => None,
    }
}

/// The characters of `class`, if they are few, with letters in both cases as one.
fn class_texts(class: &Class) -> Option<Literals> {
    let mut texts: Vec<Vec<u8>> = Vec::new();
    match class {
        Class::Unicode(class) => {
            for range in class.iter() {
                for character in range.start()..=range.end() {
                    if texts.len() == MOST_MEMBERS {
                        return None;
                    }
                    texts.push(character.to_string().into_bytes());
                }
            }
        }
        Class::Bytes(class) => {
            for range in class.iter() {
                for byte in range.start()..=range.end() {
                    if texts.len() == MOST_MEMBERS {
                        return None;
                    }
                    texts.push(vec![byte]);
                }
            }
        }
    }
    let has_both_cases = |text: &Vec<u8>| {
        text[0].is_ascii_lowercase() && texts.contains(&vec![text[0].to_ascii_uppercase()])
    };
    let folds = texts.iter().any(has_both_cases);
    if folds {
        texts
            .iter_mut()
            .for_each(|text| text.make_ascii_lowercase());
        texts.sort_unstable();
        texts.dedup();
    }
    (texts.len() <= MOST_ALTERNATIVES).then_some(Literals { texts, folds })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn required_by(patterns: &[&str]) -> Option<(Vec<String>, bool)> {
        let parse = |pattern: &&str| regex_syntax::parse(pattern).expect("the pattern parses");
        let expressions: Vec<_> = patterns.iter().map(parse).collect();
        Literals::required_by(&expressions).map(|literals| {
            let texts = literals.texts.into_iter();
            let texts = texts.map(|text| String::from_utf8(text).expect("literals are UTF-8"));
            (texts.collect(), literals.folds)
        })
    }

    #[test]
    fn every_match_contains_a_literal() {
        let cases: &[(&[&str], &[&str])] = &[
            (&[r"\w+Exception"], &["Exception"]),
            (&[r#"^\S+ .*" 50[0-9] "#], &["\" 50"]),
            (&[r"\bINFO\b"], &["INFO"]),
            (&[" [DI] "], &[" D ", " I "]),
            (&["(ERROR|WARN).*timeout"], &["timeout"]),
            (&[r"(ERROR|WARN)\d"], &["ERROR", "WARN"]),
            (&[r"(foo+bar|qux\d+)!"], &["obar", "qux"]),
            (&["(ab)+cd"], &["abcd"]),
            (&["x(abc)?yz"], &["yz"]),
            (&[r"\d+ms", "[a-z]=(yes|no);"], &["=no;", "=yes;", "ms"]),
        ];
        for (patterns, expected) in cases {
            let (texts, folds) = required_by(patterns).expect("there are literals");
            assert_eq!(texts, *expected, "{patterns:?}");
            assert!(!folds);
        }
    }

    #[test]
    fn letters_in_both_cases_are_folded() {
        let (texts, folds) = required_by(&[r"\w+(?i)error"]).expect("there are literals");
        assert_eq!(
            (texts.as_slice(), folds),
            (["error".to_owned()].as_slice(), true)
        );
        // Unicode has more letters that are `k` and `s` in another case.
        let (texts, folds) = required_by(&["(?i)task"]).expect("there are literals");
        assert_eq!(texts.len(), 4);
        assert!(folds && texts.contains(&"task".to_owned()));
    }

    #[test]
    fn matches_without_a_literal_of_some_length_have_none() {
        for patterns in [
            &[r"\d+"][..],
            &["a*"],
            &["a"],
            &["(foo)?"],
            &["foo", r"\d+"],
            &["foo|.x"],
            &[""],
        ] {
            assert_eq!(required_by(patterns), None, "{patterns:?}");
        }
    }
}
