use std::cmp::Reverse;

use super::parser::ParsedExpr;

/// A query with its negations pushed down to its terms, by De Morgan's laws.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Formula {
    Term {
        term: usize,
        negated: bool,
    },
    /// Holds when every member does if `all`, and when any does otherwise. Members of a query
    /// are never groups of the same kind.
    Group {
        all: bool,
        members: Vec<Self>,
    },
}

impl Formula {
    /// Converts `parsed`, or its negation when `negated`, numbering its terms with `intern`.
    pub(super) fn new<E>(
        parsed: ParsedExpr,
        negated: bool,
        intern: &mut impl FnMut(String) -> Result<usize, E>,
    ) -> Result<Self, E> {
        let (all, left, right) = match parsed {
            ParsedExpr::Literal(text) => {
                let term = intern(text)?;
                return Ok(Self::Term { term, negated });
            }
            ParsedExpr::Not(operand) => return Self::new(*operand, !negated, intern),
            ParsedExpr::And(left, right) => (!negated, left, right),
            ParsedExpr::Or(left, right) => (negated, left, right),
        };
        let mut members = Self::new(*left, negated, intern)?.into_members(all);
        members.extend(Self::new(*right, negated, intern)?.into_members(all));
        Ok(Self::Group { all, members })
    }

    fn into_members(self, of_all: bool) -> Vec<Self> {
        match self {
            Self::Group { all, members } if all == of_all => members,
            Self::Term { .. } | Self::Group { .. } => vec![self],
        }
    }

    /// Orders the members of each group for [`Self::holds`] to be decided early: likely false
    /// ones first where all must hold, and likely true ones first where any must.
    pub(super) fn order_members(&mut self, term_lengths: &[usize]) {
        if let Self::Group { all, members } = self {
            members
                .iter_mut()
                .for_each(|it| it.order_members(term_lengths));
            // Few lines have a given term, and fewer a long one. The groups in a group are of
            // the other kind, so they hold more often than a term where all must, and less
            // often where any must.
            members.sort_by_key(|member| match (member, *all) {
                (Self::Term { term, negated }, true) => {
                    (if *negated { 2 } else { 0 }, Reverse(term_lengths[*term]))
                }
                (Self::Group { .. }, true) => (1, Reverse(0)),
                (Self::Term { negated: true, .. }, false) => (0, Reverse(0)),
                (Self::Term { term, .. }, false) => (1, Reverse(usize::MAX - term_lengths[*term])),
                (Self::Group { .. }, false) => (2, Reverse(0)),
            });
        }
    }

    /// What is left to evaluate where `known` is present, in the order for a formula of its
    /// own. A group without members is left if nothing is: it holds if all of them must.
    pub(super) fn given(&self, known: usize, term_lengths: &[usize]) -> Self {
        let mut left = match self {
            Self::Term { term, negated } if *term == known => Self::Group {
                all: !*negated,
                members: Vec::new(),
            },
            Self::Term { .. } => self.clone(),
            Self::Group { all, members } => {
                let mut left = Vec::with_capacity(members.len());
                for member in members {
                    match member.given(known, term_lengths) {
                        Self::Group {
                            all: holds,
                            members,
                        } if members.is_empty() => {
                            if holds != *all {
                                return Self::Group {
                                    all: holds,
                                    members,
                                };
                            }
                        }
                        member => left.extend(member.into_members(*all)),
                    }
                }
                match <[Self; 1]>::try_from(left) {
                    Ok([only]) => only,
                    Err(members) => Self::Group { all: *all, members },
                }
            }
        };
        left.order_members(term_lengths);
        left
    }

    /// Evaluates the formula, asking `is_present` only for the terms that can still decide it.
    pub(super) fn holds(&self, is_present: &mut impl FnMut(usize) -> bool) -> bool {
        match self {
            Self::Term { term, negated } => is_present(*term) != *negated,
            Self::Group { all: true, members } => members.iter().all(|it| it.holds(is_present)),
            Self::Group {
                all: false,
                members,
            } => members.iter().any(|it| it.holds(is_present)),
        }
    }

    /// Finds sets of terms of which every text needs one for the formula to come out as
    /// `outcome`. There are none if a text without terms does. `prune` drops sets as they
    /// multiply.
    pub(super) fn needed_terms(
        &self,
        outcome: bool,
        prune: &impl Fn(&mut Vec<Vec<usize>>),
    ) -> Vec<Vec<usize>> {
        match self {
            Self::Term { term, negated } if *negated != outcome => vec![vec![*term]],
            Self::Term { .. } => Vec::new(),
            Self::Group { all, members } => Self::group_needs(*all, members, outcome, prune),
        }
    }

    /// [`Self::needed_terms`] of a group.
    pub(super) fn group_needs(
        all: bool,
        members: &[Self],
        outcome: bool,
        prune: &impl Fn(&mut Vec<Vec<usize>>),
    ) -> Vec<Vec<usize>> {
        let mut needs = members.iter().map(|it| it.needed_terms(outcome, prune));
        if all == outcome {
            // Every member must come out this way, so the needs of any one will do.
            let mut sets = needs.flatten().collect();
            prune(&mut sets);
            return sets;
        }
        let mut unions = vec![Vec::new()];
        while !unions.is_empty()
            && let Some(sets) = needs.next()
        {
            unions = (unions.iter())
                .flat_map(|union| sets.iter().map(|set| [union.as_slice(), set].concat()))
                .collect();
            prune(&mut unions);
        }
        unions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boolean_query::parser::parse_query;

    /// Parses `query`, numbering its terms by their letters from `a` on.
    fn formula(query: &str) -> Formula {
        parse_query(query, 0, &mut |term: String| {
            usize::from(term.as_bytes()[0] - b'a')
        })
        .expect("test queries are valid")
    }

    #[test]
    fn negations_reach_terms_and_like_groups_merge() {
        assert_eq!(formula("NOT (NOT a)"), formula("a"));
        assert_eq!(formula("NOT (a AND NOT b)"), formula("NOT a OR b"));
        assert_eq!(
            formula("NOT (a OR (b OR NOT c))"),
            Formula::Group {
                all: true,
                members: [(0, true), (1, true), (2, false)]
                    .map(|(term, negated)| Formula::Term { term, negated })
                    .to_vec(),
            }
        );
    }

    #[test]
    fn what_is_left_given_a_term_holds_where_the_formula_does() {
        let lengths = [3; 5];
        let queries = [
            "a",
            "NOT a",
            "a AND b",
            "a OR b",
            "NOT a AND b",
            "((a AND b) OR (c AND d)) AND e",
            "((a AND b) OR (c AND NOT a)) AND NOT d",
            "(a OR b) AND (c OR (a AND NOT d)) OR e",
        ];
        for query in queries {
            let whole = formula(query);
            for known in 0..5 {
                let left = whole.given(known, &lengths);
                for present in (0..32_u32).filter(|present| present >> known & 1 == 1) {
                    let mut has = |term: usize| present >> term & 1 == 1;
                    let expected = whole.holds(&mut has);
                    let holds = left.holds(&mut |term| {
                        assert_ne!(term, known, "{query}");
                        has(term)
                    });

                    assert_eq!(holds, expected, "{query} given {known} of {present:b}");
                }
            }
        }
    }

    #[test]
    fn needed_terms_are_ones_every_line_of_an_outcome_has() {
        let needs = |query, outcome| formula(query).needed_terms(outcome, &|_| ());

        assert_eq!(needs("a AND b AND NOT c", true), [[0], [1]]);
        assert_eq!(needs("(a AND b) OR c", true), [[0, 2], [1, 2]]);
        // A line without terms holds, so no term is needed to.
        assert!(needs("a OR NOT b", true).is_empty());
        assert_eq!(needs("a OR NOT b", false), [[1]]);
    }
}
