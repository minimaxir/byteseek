//! Search for whether text has a match of patterns, a byte at a time.
//!
//! After Wu and Manber: a bit per pattern byte and number of edits tells whether text ending
//! here matches the pattern up to that byte within those edits. A step takes several short
//! patterns at once, and the search ends right at the first match, so it finds that something
//! matches short text sooner than [`EditRows`](super::rows::EditRows) do.

/// Most edits that automata count.
const MAX_EDITS: usize = 7;
/// Length of the longest pattern that automata search for.
pub(super) const MAX_PATTERN_LEN: usize = u64::BITS as usize;

/// Finds whether text is within some edits of patterns of 64 bytes together.
#[derive(Debug)]
pub(super) struct EditAutomaton {
    /// Pattern bits whose byte equals the index byte.
    masks: Box<[u64; 256]>,
    first_bits: u64,
    last_bits: u64,
    edits: usize,
}

impl EditAutomaton {
    /// Compiles automata that together search for `patterns` in order, none of them empty or
    /// longer than [`MAX_PATTERN_LEN`], or none if they don't count that many `edits`. With
    /// `folds`, lowercase letters also match uppercase ones.
    pub(super) fn cover<'p>(
        patterns: impl Iterator<Item = &'p [u8]>,
        edits: usize,
        folds: bool,
    ) -> Vec<Self> {
        let mut automata: Vec<Self> = Vec::new();
        if edits > MAX_EDITS {
            return automata;
        }
        let mut free = 0..0;
        for pattern in patterns {
            debug_assert!((1..=MAX_PATTERN_LEN).contains(&pattern.len()));
            if free.len() < pattern.len() {
                free = 0..MAX_PATTERN_LEN;
                automata.push(Self {
                    masks: Box::new([0; 256]),
                    first_bits: 0,
                    last_bits: 0,
                    edits,
                });
            }
            let Some(automaton) = automata.last_mut() else {
                continue;
            };
            automaton.first_bits |= 1 << free.start;
            automaton.last_bits |= 1 << (free.start + pattern.len() - 1);
            for (&byte, bit) in pattern.iter().zip(&mut free) {
                automaton.masks[usize::from(byte)] |= 1 << bit;
                if folds {
                    automaton.masks[usize::from(byte.to_ascii_uppercase())] |= 1 << bit;
                }
            }
        }
        automata
    }

    /// Whether part of `text` that is not empty is within the edits of a pattern.
    pub(super) fn matches(&self, text: &[u8]) -> bool {
        match self.edits {
            0 => self.matches_within::<1>(text),
            1 => self.matches_within::<2>(text),
            2 => self.matches_within::<3>(text),
            3 => self.matches_within::<4>(text),
            4 => self.matches_within::<5>(text),
            5 => self.matches_within::<6>(text),
            6 => self.matches_within::<7>(text),
            _ => self.matches_within::<{ MAX_EDITS + 1 }>(text),
        }
    }

    fn matches_within<const STATES: usize>(&self, text: &[u8]) -> bool {
        let first = self.first_bits;
        // Before any text, as many bytes of a pattern may be missing as there are edits.
        let mut states = [0; STATES];
        for edits in 1..STATES {
            states[edits] = states[edits - 1] << 1 | first;
        }
        text.iter().any(|&byte| {
            let mask = self.masks[usize::from(byte)];
            // A shift carries into the next pattern's first bit, which is set anyway.
            let mut fewer_before = states[0];
            let mut fewer = (states[0] << 1 | first) & mask;
            states[0] = fewer;
            for state in &mut states[1..] {
                let before = *state;
                // The text has a byte too many, or one in place of the pattern's, or lacks one.
                let edited = fewer_before | (fewer_before | fewer) << 1 | first;
                *state = before << 1 & mask | edited;
                fewer_before = before;
                fewer = *state;
            }
            states[STATES - 1] & self.last_bits != 0
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn covering(patterns: &[&str], edits: usize) -> Vec<EditAutomaton> {
        EditAutomaton::cover(patterns.iter().map(|text| text.as_bytes()), edits, true)
    }

    fn matches(patterns: &[&str], edits: usize, text: &str) -> bool {
        let automata = covering(patterns, edits);
        assert!(!automata.is_empty());
        (automata.iter()).any(|automaton| automaton.matches(text.as_bytes()))
    }

    #[test]
    fn text_within_the_edits_of_any_pattern_matches() {
        let patterns = ["kernel", "mutex"];

        assert!(matches(&patterns, 0, "a MUTEX."));
        assert!(!matches(&patterns, 0, "a mute"));
        assert!(matches(&patterns, 1, "a mute"));
        assert!(matches(&patterns, 1, "kerxnel"));
        assert!(!matches(&patterns, 1, "krnl"));
        assert!(matches(&patterns, 2, "krnl"));
        // The end of one pattern and the start of the next are not a match.
        assert!(!matches(&patterns, 1, "nelmut"));
    }

    #[test]
    fn any_byte_matches_a_pattern_that_may_lack_all_of_its_own() {
        for edits in 3..=7 {
            assert!(matches(&["zzz", "a longer one"], edits, "."));
            assert!(!matches(&["zzz", "a longer one"], edits, ""));
        }
    }

    #[test]
    fn patterns_share_automata_of_64_bytes() {
        let count = |patterns: &[&str], edits| covering(patterns, edits).len();
        let long = "x".repeat(64);

        assert_eq!(count(&["12345678"; 8], 2), 1);
        assert_eq!(count(&["12345678"; 9], 2), 2);
        assert_eq!(count(&["a", &long, "b"], 7), 3);
        assert_eq!(count(&["12345678"], 8), 0);
    }
}
