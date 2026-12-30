use smallvec::SmallVec;

use super::expression::Formula;
use crate::Match;

/// Queries compiled so that a line costs only the terms on it: each group of a query counts
/// its members that hold, starting from what holds without terms, and a term's first
/// occurrence moves the counts of the groups it decides.
#[derive(Debug)]
pub(super) struct Program {
    /// Groups, each after the one it is a member of. The first holds when any query does.
    groups: Vec<Group>,
    /// How many members of each group hold on a line without terms.
    counts_without_terms: Vec<u32>,
    /// Where each term occurs in the queries, by term.
    uses: Vec<SmallVec<[TermUse; 2]>>,
    /// The group of each query.
    query_groups: Vec<u32>,
    /// The first query that holds on a line without terms.
    query_without_terms: Option<usize>,
}

#[derive(Debug, Clone, Copy)]
struct Group {
    parent: u32,
    /// How many members must hold for the group to.
    needed: u32,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct TermUse {
    group: u32,
    pub(super) query: u32,
    pub(super) negated: bool,
}

fn index(position: usize) -> u32 {
    u32::try_from(position).expect("queries have fewer than 2^32 terms")
}

impl Program {
    /// Compiles `queries`, whose terms are numbered below `term_count`.
    pub(super) fn new(queries: &[Formula], term_count: usize) -> Self {
        let mut program = Self {
            groups: Vec::new(),
            counts_without_terms: Vec::new(),
            uses: vec![SmallVec::new(); term_count],
            query_groups: Vec::with_capacity(queries.len()),
            query_without_terms: None,
        };
        // One query is its own first group, which lets its members decide a line at once.
        if queries.len() > 1 {
            program.push_group(0, 1);
        }
        for (query, formula) in queries.iter().enumerate() {
            let group = program.groups.len();
            program.query_groups.push(index(group));
            match formula {
                Formula::Term { .. } => {
                    program.push_group(0, 1);
                    program.add_member(formula, group, index(query));
                }
                Formula::Group { all, members } => {
                    program.add_group(*all, members, 0, index(query));
                }
            }
        }
        // Groups come after their parents, so each count is final when it is passed up.
        for group in (1..program.groups.len()).rev() {
            let Group { parent, needed } = program.groups[group];
            program.counts_without_terms[parent as usize] +=
                u32::from(program.counts_without_terms[group] >= needed);
        }
        program.query_without_terms = program.query_groups.iter().position(|&group| {
            let group = group as usize;
            program.counts_without_terms[group] >= program.groups[group].needed
        });
        program
    }

    fn push_group(&mut self, parent: usize, needed: usize) {
        self.groups.push(Group {
            parent: index(parent),
            needed: index(needed),
        });
        self.counts_without_terms.push(0);
    }

    fn add_group(&mut self, all: bool, members: &[Formula], parent: usize, query: u32) {
        let group = self.groups.len();
        self.push_group(parent, if all { members.len() } else { 1 });
        for member in members {
            self.add_member(member, group, query);
        }
    }

    fn add_member(&mut self, member: &Formula, group: usize, query: u32) {
        match member {
            Formula::Term { term, negated } => {
                self.uses[*term].push(TermUse {
                    group: index(group),
                    query,
                    negated: *negated,
                });
                self.counts_without_terms[group] += u32::from(*negated);
            }
            Formula::Group { all, members } => self.add_group(*all, members, group, query),
        }
    }

    pub(super) fn uses(&self, term: usize) -> &[TermUse] {
        &self.uses[term]
    }

    pub(super) fn query_without_terms(&self) -> Option<usize> {
        self.query_without_terms
    }

    /// Whether some query holds on a line without any term.
    pub(super) fn holds_without_terms(&self) -> bool {
        self.query_without_terms.is_some()
    }

    /// Whether every term only ever moves the outcome of a line away from that of a line
    /// without terms, so that it can't move back.
    pub(super) fn is_one_way(&self) -> bool {
        let away = self.holds_without_terms();
        (self.uses.iter().flatten()).all(|term_use| term_use.negated == away)
    }

    /// Whether `term_use` alone gives a line the outcome of a line without terms. A member of
    /// the only query is true or false in every such outcome, or the first group would not
    /// have it, so its opposite decides the group.
    fn settles(&self, term_use: TermUse) -> bool {
        term_use.group == 0 && term_use.negated != self.holds_without_terms()
    }
}

/// The terms seen on a line, and what of the queries holds by them.
pub(super) struct Tally<'p> {
    program: &'p Program,
    counts: SmallVec<[u32; 8]>,
    /// One bit per term.
    seen: SmallVec<[u64; 4]>,
}

impl<'p> Tally<'p> {
    /// Starts without a line: call [`Self::reset`] before counting terms.
    pub(super) fn new(program: &'p Program) -> Self {
        Self {
            program,
            counts: SmallVec::new(),
            seen: SmallVec::new(),
        }
    }

    /// Starts a line, without terms.
    pub(super) fn reset(&mut self) {
        self.counts.clear();
        self.counts
            .extend_from_slice(&self.program.counts_without_terms);
        self.seen.clear();
        self.seen.resize(self.program.uses.len().div_ceil(64), 0);
    }

    /// Counts the terms of a line, given their occurrences.
    pub(super) fn count(&mut self, terms: &[Match]) {
        if let [seen] = self.seen[..] {
            let bits = |bits, found: &Match| bits | 1 << found.pattern_index;
            if terms.iter().fold(0, bits) == seen {
                // The last line had the same terms.
                return;
            }
        }
        self.reset();
        for found in terms {
            self.see(found.pattern_index);
        }
    }

    /// Notes that `term` is on the line. Returns whether that settles that the line has the
    /// outcome of a line without terms, whatever else is on it.
    #[inline]
    pub(super) fn see(&mut self, term: usize) -> bool {
        let (word, bit) = (&mut self.seen[term / 64], 1 << (term % 64));
        if *word & bit != 0 {
            return false;
        }
        *word |= bit;
        let mut settled = false;
        for &term_use in self.program.uses(term) {
            settled |= self.program.settles(term_use);
            self.apply(term_use);
        }
        settled
    }

    /// Changes the count of a term's group, and of each group above whose member changed.
    #[inline]
    fn apply(&mut self, term_use: TermUse) {
        let mut group = term_use.group as usize;
        loop {
            let held = self.holds(group);
            if term_use.negated {
                self.counts[group] -= 1;
            } else {
                self.counts[group] += 1;
            }
            if group == 0 || held == self.holds(group) {
                return;
            }
            group = self.program.groups[group].parent as usize;
        }
    }

    #[inline]
    fn holds(&self, group: usize) -> bool {
        self.counts[group] >= self.program.groups[group].needed
    }

    /// Whether query number `query` holds on the line.
    pub(super) fn query_holds(&self, query: usize) -> bool {
        self.holds(self.program.query_groups[query] as usize)
    }

    /// Whether the terms change the outcome of the line from that of a line without terms.
    #[inline]
    pub(super) fn differs(&self) -> bool {
        self.holds(0) != self.program.holds_without_terms()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boolean_query::parser::parse_query;

    /// Compiles `queries`, whose terms are `a`, `b`, `c` and `d`.
    fn program(queries: &[&str]) -> Program {
        let mut intern = |term: String| usize::from(term.as_bytes()[0] - b'a');
        let formulas = queries
            .iter()
            .map(|query| parse_query(query, 0, &mut intern).expect("test queries are valid"))
            .collect::<Vec<_>>();
        Program::new(&formulas, 4)
    }

    #[test]
    fn tallies_agree_with_formulas_for_every_set_of_terms() {
        for query in [
            "a",
            "NOT a",
            "a AND NOT b",
            "(a OR b) AND (c OR NOT d)",
            "a AND (b OR (c AND (d OR NOT a)))",
            "NOT (a AND (b OR NOT c)) OR d",
        ] {
            let program = program(&[query]);
            let formula = parse_query(query, 0, &mut |term: String| {
                usize::from(term.as_bytes()[0] - b'a')
            })
            .expect("test queries are valid");
            let mut tally = Tally::new(&program);
            for terms in 0..1 << 4 {
                let mut is_present = |term: usize| terms >> term & 1 == 1;
                let expected = formula.holds(&mut is_present);

                tally.reset();
                let mut settled = false;
                for term in (0..4).filter(|&term| is_present(term)) {
                    // Only the first occurrence of a term counts.
                    settled |= tally.see(term) | tally.see(term);
                }

                assert_eq!(tally.query_holds(0), expected, "{query} {terms:b}");
                assert_eq!(tally.differs(), expected != program.holds_without_terms());
                assert!(!(settled && tally.differs()), "{query} {terms:b}");
            }
        }
    }

    #[test]
    fn programs_know_the_first_query_that_holds_without_terms() {
        assert_eq!(program(&["a", "b"]).query_without_terms(), None);
        assert_eq!(program(&["a", "NOT b"]).query_without_terms(), Some(1));
        assert!(program(&["a", "b AND c"]).is_one_way());
        assert!(!program(&["a AND NOT b"]).is_one_way());
    }
}
