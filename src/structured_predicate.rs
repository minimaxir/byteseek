use std::borrow::Cow;
use std::cmp::Ordering;

use regex_automata::meta::Regex;
use regex_automata::util::syntax;
use time::format_description::well_known::Rfc3339;
use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time};

use crate::SearchError;
use crate::jq_path::unquote;
use crate::json_scanner::{PathSegment, has_wildcard, parse_path_pattern};
#[cfg(feature = "cli")]
use crate::structured::format_path_from_segments;

use self::lexer::{
    Keyword, joins_paths, split_alternatives, split_clauses, split_keyword_once, split_operator,
};

mod lexer;

#[derive(Debug, Clone)]
pub(crate) struct PredicatePattern {
    pub(crate) clauses: Vec<PredicateClause>,
    pub(crate) pattern_index: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct PredicateClause {
    pub(crate) segments: Vec<PathSegment>,
    pub(crate) operator: PredicateOperator,
}

#[derive(Debug, Clone)]
pub(crate) enum PredicateOperator {
    Eq(PredicateLiteral),
    NotEq(PredicateLiteral),
    GreaterThan(PredicateLiteral),
    GreaterThanOrEqual(PredicateLiteral),
    LessThan(PredicateLiteral),
    LessThanOrEqual(PredicateLiteral),
    Between {
        lower: PredicateLiteral,
        upper: PredicateLiteral,
    },
    /// Whether a regular expression matches some of a string's text.
    Matches {
        regex: Regex,
        negated: bool,
    },
}

#[derive(Debug, Clone)]
pub(crate) enum PredicateLiteral {
    Null,
    Bool(bool),
    Number(Number),
    String(String),
    /// A string that compares without regard to ASCII case.
    CaselessString(String),
    /// An instant, which only text with an offset names too.
    Timestamp(OffsetDateTime),
    /// A date, or a time without an offset, in UTC. It orders text of either kind.
    Date(OffsetDateTime),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PredicateValue<'a> {
    Null,
    Bool(bool),
    Number(Number),
    String(Cow<'a, str>),
}

/// A number in a predicate or a document. Integers stay exact, so IDs above 2^53 compare
/// correctly; a comparison involving a float compares as `f64`.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Number {
    Integer(i64),
    Float(f64),
}

impl Number {
    /// Parses a decimal integer or float.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        text.parse()
            .map(Self::Integer)
            .or_else(|_| text.parse().map(Self::Float))
            .ok()
    }

    fn as_f64(self) -> f64 {
        match self {
            Self::Integer(value) => value as f64,
            Self::Float(value) => value,
        }
    }
}

impl PartialEq for Number {
    fn eq(&self, other: &Self) -> bool {
        self.partial_cmp(other) == Some(Ordering::Equal)
    }
}

impl PartialOrd for Number {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        match (*self, *other) {
            (Self::Integer(left), Self::Integer(right)) => Some(left.cmp(&right)),
            (left, right) => left.as_f64().partial_cmp(&right.as_f64()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum PredicateTypeError {
    #[error("path resolves to a non-scalar value")]
    MissingScalar,
    #[error("path resolves to null")]
    NullValue,
    #[error("path traverses through the wrong container type")]
    InvalidContainer,
    #[error("path does not contain a boolean value")]
    InvalidBoolean,
    #[error("path does not contain a numeric value")]
    InvalidNumber,
    #[error("path does not contain an RFC 3339 timestamp")]
    InvalidTimestamp,
    #[error("path value type does not match the predicate literal")]
    TypeMismatch,
}

/// Whether `text` compares paths to values. A lone `=` with no space around it is the exact
/// `$.path=value` form instead, whose value is compared as written, unless AND or OR joins it
/// to another path.
pub(crate) fn is_predicate_pattern(text: &str) -> bool {
    if !text.starts_with('$') {
        return false;
    }
    match split_operator(text) {
        Some((path, "=", value)) => {
            path.ends_with(char::is_whitespace)
                || value.starts_with(char::is_whitespace)
                || joins_paths(text)
        }
        Some(_) => true,
        None => [Keyword::And, Keyword::Or, Keyword::Between]
            .into_iter()
            .any(|keyword| split_keyword_once(text, keyword).is_some()),
    }
}

/// Parses a pattern of comparisons, which AND joins before OR does.
///
/// # Arguments
///
/// * `text` - The pattern
/// * `pattern_index` - Its position among the patterns, for matches and errors
/// * `ignores_case` - Whether strings compare without regard to case
///
/// # Returns
///
/// The alternatives that OR separates, each with the clauses an object must satisfy.
///
/// # Errors
///
/// Returns [`SearchError::InvalidStructuredPattern`] for a clause that does not parse.
pub(crate) fn parse_predicate_pattern(
    text: &str,
    pattern_index: usize,
    ignores_case: bool,
) -> Result<Vec<PredicatePattern>, SearchError> {
    let parse_alternative = |alternative| {
        let clauses = split_clauses(alternative)
            .into_iter()
            .map(|clause| parse_clause(clause, ignores_case))
            .collect::<Result<_, _>>()?;
        Ok(PredicatePattern {
            clauses,
            pattern_index,
        })
    };
    split_alternatives(text)
        .into_iter()
        .map(parse_alternative)
        .collect::<Result<_, _>>()
        .map_err(|message| SearchError::InvalidStructuredPattern {
            index: pattern_index,
            message,
        })
}

/// Patterns that each find one of the values a predicate compares, wherever the whole
/// predicate holds.
///
/// # Returns
///
/// For each comparison of `text`, a pattern that is equal but starts with it, and its path
/// without the `$`. Nothing if `text` isn't a predicate or doesn't parse.
#[cfg(feature = "cli")]
pub(crate) fn clause_patterns(text: &str) -> Vec<(String, String)> {
    let text = text.trim_end();
    if !is_predicate_pattern(text) {
        return Vec::new();
    }
    let mut patterns = Vec::new();
    for alternative in split_alternatives(text) {
        let clauses = split_clauses(alternative);
        for (index, clause) in clauses.iter().enumerate() {
            let Ok(PredicateClause { segments, .. }) = parse_clause(clause, false) else {
                return Vec::new();
            };
            let mut ordered = vec![*clause];
            ordered.extend(
                clauses
                    .iter()
                    .enumerate()
                    .filter_map(|(other, clause)| (other != index).then_some(*clause)),
            );
            let path = format_path_from_segments(&segments);
            patterns.push((ordered.join(" AND "), path[1..].to_owned()));
        }
    }
    patterns
}

pub(crate) fn evaluate_clause(
    value: &PredicateValue<'_>,
    operator: &PredicateOperator,
) -> Result<bool, PredicateTypeError> {
    match operator {
        PredicateOperator::Eq(literal) => compare_equality(value, literal),
        PredicateOperator::NotEq(literal) => compare_equality(value, literal).map(|equal| !equal),
        PredicateOperator::GreaterThan(literal) => {
            compare_ordering(value, literal, Ordering::is_gt)
        }
        PredicateOperator::GreaterThanOrEqual(literal) => {
            compare_ordering(value, literal, Ordering::is_ge)
        }
        PredicateOperator::LessThan(literal) => compare_ordering(value, literal, Ordering::is_lt),
        PredicateOperator::LessThanOrEqual(literal) => {
            compare_ordering(value, literal, Ordering::is_le)
        }
        PredicateOperator::Between { lower, upper } => compare_between(value, lower, upper),
        PredicateOperator::Matches { regex, negated } => match value {
            PredicateValue::String(text) => Ok(regex.is_match(text.as_ref()) != *negated),
            PredicateValue::Null => Err(PredicateTypeError::NullValue),
            PredicateValue::Bool(_) | PredicateValue::Number(_) => {
                Err(PredicateTypeError::TypeMismatch)
            }
        },
    }
}

/// Parses one comparison, or returns what is wrong with it.
fn parse_clause(text: &str, ignores_case: bool) -> Result<PredicateClause, String> {
    if text.is_empty() {
        return Err("AND and OR each need a comparison on both sides".to_owned());
    }
    if let Some((path, bounds)) = split_keyword_once(text, Keyword::Between)
        && split_operator(path).is_none()
    {
        let (lower, upper) = split_keyword_once(bounds, Keyword::And)
            .ok_or("BETWEEN needs two bounds, as in `$.count BETWEEN 1 AND 5`")?;
        let lower = ordered_literal(parse_literal(lower, ignores_case)?);
        let upper = ordered_literal(parse_literal(upper, ignores_case)?);
        validate_between_bounds(&lower, &upper)?;
        return Ok(PredicateClause {
            segments: parse_predicate_path(path)?,
            operator: PredicateOperator::Between { lower, upper },
        });
    }

    let Some((path, operator, literal)) = split_operator(text) else {
        return Err(format!(
            "`{text}` compares nothing; expected a comparison such as `$.count > 5`, with \
             quotes around text that holds AND or OR"
        ));
    };
    let segments = parse_predicate_path(path.trim())?;
    let literal = literal.trim();
    if literal.is_empty() {
        return Err(format!("a value is missing after `{operator}`"));
    }
    if let "=~" | "!~" = operator {
        return Ok(PredicateClause {
            segments,
            operator: PredicateOperator::Matches {
                regex: parse_regex(literal, ignores_case)?,
                negated: operator == "!~",
            },
        });
    }
    let literal = parse_literal(literal, ignores_case)?;
    let ordered = |literal| match ordered_literal(literal) {
        literal @ (PredicateLiteral::Number(_)
        | PredicateLiteral::Timestamp(_)
        | PredicateLiteral::Date(_)) => Ok(literal),
        PredicateLiteral::Null
        | PredicateLiteral::Bool(_)
        | PredicateLiteral::String(_)
        | PredicateLiteral::CaselessString(_) => Err(format!(
            "`{operator}` compares numbers, dates such as 2026-01-31, or RFC 3339 timestamps"
        )),
    };
    let operator = match operator {
        "!=" => PredicateOperator::NotEq(literal),
        ">" => PredicateOperator::GreaterThan(ordered(literal)?),
        ">=" => PredicateOperator::GreaterThanOrEqual(ordered(literal)?),
        "<" => PredicateOperator::LessThan(ordered(literal)?),
        "<=" => PredicateOperator::LessThanOrEqual(ordered(literal)?),
        // Only `=` and `==` are left.
        _ => PredicateOperator::Eq(literal),
    };
    Ok(PredicateClause { segments, operator })
}

/// Compiles the regular expression after `=~`, which may be quoted.
fn parse_regex(text: &str, ignores_case: bool) -> Result<Regex, String> {
    let pattern = unquoted_literal(text)?.map_or(Cow::Borrowed(text), Cow::Owned);
    Regex::builder()
        .syntax(syntax::Config::new().case_insensitive(ignores_case))
        .build(&pattern)
        .map_err(|error| {
            let reason = (error.syntax_error()).map_or_else(
                || error.to_string(),
                |syntax| {
                    // The parser's own message spans lines to point into the pattern.
                    let message = syntax.to_string();
                    message.lines().last().unwrap_or_default().to_owned()
                },
            );
            format!("`{pattern}` is not a regular expression: {reason}")
        })
}

/// `literal`, with a date read as the timestamp it starts at, as orderings compare it.
fn ordered_literal(literal: PredicateLiteral) -> PredicateLiteral {
    match &literal {
        PredicateLiteral::String(text) | PredicateLiteral::CaselessString(text) => {
            local_time(text.as_bytes()).map_or(literal, PredicateLiteral::Date)
        }
        PredicateLiteral::Null
        | PredicateLiteral::Bool(_)
        | PredicateLiteral::Number(_)
        | PredicateLiteral::Timestamp(_)
        | PredicateLiteral::Date(_) => literal,
    }
}

fn validate_between_bounds(
    lower: &PredicateLiteral,
    upper: &PredicateLiteral,
) -> Result<(), String> {
    match (lower, upper) {
        (PredicateLiteral::Number(_), PredicateLiteral::Number(_))
        | (
            PredicateLiteral::Timestamp(_) | PredicateLiteral::Date(_),
            PredicateLiteral::Timestamp(_) | PredicateLiteral::Date(_),
        ) => Ok(()),
        _ => Err("BETWEEN needs two numbers, two dates, or two RFC 3339 timestamps".to_owned()),
    }
}

/// Parses the path of a comparison, which is matched at any depth.
fn parse_predicate_path(text: &str) -> Result<Vec<PathSegment>, String> {
    if text.is_empty() {
        return Err("a comparison starts with a path, such as `$.count`".to_owned());
    }
    if !text.starts_with('$') {
        let hint = if text.starts_with('(') {
            "; parentheses don't group comparisons, and AND binds before OR"
        } else {
            ""
        };
        return Err(format!(
            "`{text}` is not a path, which starts with `$`{hint}"
        ));
    }
    if text == "$" {
        return Err("a comparison needs a key or an index after `$`".to_owned());
    }
    if has_wildcard(text) {
        let key = text.rsplit(['.', '*', ']']).next().unwrap_or_default();
        let key = if key.is_empty() { "name" } else { key };
        return Err(format!(
            "`{text}` has a wildcard, which comparisons don't need: they match at any depth, so \
             `$.{key}` compares every `{key}`"
        ));
    }
    parse_path_pattern(text, 0).map(|query| query.segments)
}

fn parse_literal(text: &str, ignores_case: bool) -> Result<PredicateLiteral, String> {
    if text.is_empty() {
        return Err("a value to compare with is missing".to_owned());
    }
    if text.starts_with('=') {
        return Err("`===` is not an operator; use `==`".to_owned());
    }
    // Quotes make a string, as in `== "2018"`, or a timestamp, whose text needs no quotes.
    let literal = match unquoted_literal(text)? {
        Some(unquoted) => OffsetDateTime::parse(&unquoted, &Rfc3339).map_or(
            PredicateLiteral::String(unquoted),
            PredicateLiteral::Timestamp,
        ),
        None => classify_literal(text),
    };
    Ok(match literal {
        PredicateLiteral::String(text) if ignores_case => PredicateLiteral::CaselessString(text),
        PredicateLiteral::Null
        | PredicateLiteral::Bool(_)
        | PredicateLiteral::Number(_)
        | PredicateLiteral::String(_)
        | PredicateLiteral::CaselessString(_)
        | PredicateLiteral::Timestamp(_)
        | PredicateLiteral::Date(_) => literal,
    })
}

/// The text between the quotes of `text`, or `None` if it doesn't start with one.
fn unquoted_literal(text: &str) -> Result<Option<String>, String> {
    if !text.starts_with(['"', '\'']) {
        return Ok(None);
    }
    match unquote(text) {
        Some((unquoted, "")) => Ok(Some(unquoted)),
        Some((_, rest)) => Err(format!("`{}` follows a quoted value", rest.trim_start())),
        None => Err(format!("the quote that starts `{text}` is never closed")),
    }
}

fn classify_literal(text: &str) -> PredicateLiteral {
    let normalized = text.trim();
    if normalized.eq_ignore_ascii_case("null") {
        return PredicateLiteral::Null;
    }
    if normalized.eq_ignore_ascii_case("true") {
        return PredicateLiteral::Bool(true);
    }
    if normalized.eq_ignore_ascii_case("false") {
        return PredicateLiteral::Bool(false);
    }
    if let Some(number) = Number::parse(normalized) {
        return PredicateLiteral::Number(number);
    }
    if let Ok(timestamp) = OffsetDateTime::parse(normalized, &Rfc3339) {
        return PredicateLiteral::Timestamp(timestamp);
    }
    PredicateLiteral::String(normalized.to_owned())
}

/// Parses an RFC 3339 timestamp. The common `YYYY-MM-DDTHH:MM:SSZ` form is decoded directly;
/// other spellings go through the general parser.
fn parse_timestamp(text: &str) -> Result<OffsetDateTime, PredicateTypeError> {
    text.strip_suffix('Z')
        .filter(|local| local.as_bytes().get(10) == Some(&b'T'))
        .and_then(|local| local_time(local.as_bytes()))
        .or_else(|| OffsetDateTime::parse(text, &Rfc3339).ok())
        .ok_or(PredicateTypeError::InvalidTimestamp)
}

/// Orders the time that `text` names against `literal`, or returns `None` if that is not a
/// time.
fn compare_times(
    text: &str,
    literal: &PredicateLiteral,
) -> Option<Result<Ordering, PredicateTypeError>> {
    match literal {
        PredicateLiteral::Timestamp(expected) => {
            Some(parse_timestamp(text).map(|time| time.cmp(expected)))
        }
        PredicateLiteral::Date(expected) => {
            let time = local_time(text.as_bytes()).map_or_else(|| parse_timestamp(text), Ok);
            Some(time.map(|time| time.cmp(expected)))
        }
        PredicateLiteral::Null
        | PredicateLiteral::Bool(_)
        | PredicateLiteral::Number(_)
        | PredicateLiteral::String(_)
        | PredicateLiteral::CaselessString(_) => None,
    }
}

/// Reads `YYYY-MM-DD`, alone or before `THH:MM:SS`, with `T` or a space, as a time in UTC.
fn local_time(text: &[u8]) -> Option<OffsetDateTime> {
    let (date, time) = text.split_at_checked(10)?;
    let time = if time.is_empty() { b"T00:00:00" } else { time };
    let separators_match = date[4] == b'-'
        && date[7] == b'-'
        && time.len() == 9
        && matches!(time[0], b'T' | b' ')
        && time[3] == b':'
        && time[6] == b':';
    if !separators_match {
        return None;
    }
    let number = |digits: &[u8]| {
        digits.iter().try_fold(0_u16, |value, &byte| {
            byte.is_ascii_digit()
                .then(|| value * 10 + u16::from(byte - b'0'))
        })
    };
    let small = |digits: &[u8]| u8::try_from(number(digits)?).ok();
    let month = Month::try_from(small(&date[5..7])?).ok()?;
    let date =
        Date::from_calendar_date(i32::from(number(&date[..4])?), month, small(&date[8..])?).ok()?;
    // `from_hms` rejects second 60, leaving leap seconds to the general parser.
    let clock =
        Time::from_hms(small(&time[1..3])?, small(&time[4..6])?, small(&time[7..])?).ok()?;
    Some(PrimitiveDateTime::new(date, clock).assume_utc())
}

fn compare_equality(
    value: &PredicateValue<'_>,
    literal: &PredicateLiteral,
) -> Result<bool, PredicateTypeError> {
    Ok(match (value, literal) {
        (value, PredicateLiteral::Null) => *value == PredicateValue::Null,
        (PredicateValue::Null, _) => return Err(PredicateTypeError::NullValue),
        (PredicateValue::Bool(actual), PredicateLiteral::Bool(expected)) => actual == expected,
        (PredicateValue::Number(actual), PredicateLiteral::Number(expected)) => actual == expected,
        (PredicateValue::String(actual), PredicateLiteral::String(expected)) => actual == expected,
        (PredicateValue::String(actual), PredicateLiteral::CaselessString(expected)) => {
            actual.eq_ignore_ascii_case(expected)
        }
        (PredicateValue::String(actual), PredicateLiteral::Timestamp(expected)) => {
            parse_timestamp(actual)? == *expected
        }
        (PredicateValue::Bool(_) | PredicateValue::Number(_) | PredicateValue::String(_), _) => {
            return Err(PredicateTypeError::TypeMismatch);
        }
    })
}

fn compare_ordering(
    value: &PredicateValue<'_>,
    literal: &PredicateLiteral,
    compare: impl FnOnce(Ordering) -> bool,
) -> Result<bool, PredicateTypeError> {
    let ordering = match (value, literal) {
        (PredicateValue::String(actual), literal)
            if let Some(ordering) = compare_times(actual, literal) =>
        {
            Some(ordering?)
        }
        (PredicateValue::Number(actual), PredicateLiteral::Number(expected)) => {
            actual.partial_cmp(expected)
        }
        (PredicateValue::Null, _) => return Err(PredicateTypeError::NullValue),
        (PredicateValue::Bool(_), _) => return Err(PredicateTypeError::InvalidBoolean),
        (PredicateValue::String(_), PredicateLiteral::Number(_)) => {
            return Err(PredicateTypeError::InvalidNumber);
        }
        (PredicateValue::Number(_) | PredicateValue::String(_), _) => {
            return Err(PredicateTypeError::TypeMismatch);
        }
    };

    // NaN is unordered, so no ordering holds for it.
    Ok(ordering.is_some_and(compare))
}

fn compare_between(
    value: &PredicateValue<'_>,
    lower: &PredicateLiteral,
    upper: &PredicateLiteral,
) -> Result<bool, PredicateTypeError> {
    match (value, lower, upper) {
        (
            PredicateValue::Number(actual),
            PredicateLiteral::Number(lower),
            PredicateLiteral::Number(upper),
        ) => Ok(lower <= actual && actual <= upper),
        (PredicateValue::String(actual), lower, upper)
            if let Some(from_lower) = compare_times(actual, lower)
                && let Some(from_upper) = compare_times(actual, upper) =>
        {
            Ok(from_lower?.is_ge() && from_upper?.is_le())
        }
        (PredicateValue::Null, _, _) => Err(PredicateTypeError::NullValue),
        (PredicateValue::Bool(_), _, _) => Err(PredicateTypeError::InvalidBoolean),
        (PredicateValue::String(_), PredicateLiteral::Number(_), PredicateLiteral::Number(_)) => {
            Err(PredicateTypeError::InvalidNumber)
        }
        _ => Err(PredicateTypeError::TypeMismatch),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spaced_and_double_equals_are_predicates_while_bare_equals_is_a_path_value() {
        for predicate in [
            "$.a == true",
            "$.a==true",
            "$.a = \"x\"",
            "$.a =null",
            "$.a= 1",
            "$.a != 1",
            "$.a > 1",
            "$.a >",
            "$.a =",
            "$.a =~ x",
            "$.a=1 OR $.b=2",
            "$.a BETWEEN 1 AND 2",
        ] {
            assert!(is_predicate_pattern(predicate), "{predicate}");
        }
        for path_value in [
            "$.a=true",
            "$.a=\"x\"",
            "$.name=Zo\u{eb} \"Z\"",
            "$.name=War AND Peace",
            "$.home=~/bin AND more",
            "$.a=",
            "$.a",
            "a = 1",
        ] {
            assert!(!is_predicate_pattern(path_value), "{path_value}");
        }
    }

    #[test]
    fn quoted_literals_are_strings_or_timestamps() {
        for (literal, expected) in [
            (r#""2018""#, "2018"),
            (r#"'true'"#, "true"),
            (r#""null""#, "null"),
            (r#"" padded ""#, " padded "),
        ] {
            assert!(
                matches!(parse_literal(literal, false), Ok(PredicateLiteral::String(text)) if text == expected),
                "{literal}"
            );
        }
        assert!(matches!(
            parse_literal(r#""2026-03-18T10:59:00Z""#, false),
            Ok(PredicateLiteral::Timestamp(_))
        ));
        assert!(matches!(
            parse_literal("2018", false),
            Ok(PredicateLiteral::Number(Number::Integer(2018)))
        ));
        assert!(matches!(
            parse_literal("true", false),
            Ok(PredicateLiteral::Bool(true))
        ));
    }

    #[test]
    fn comparisons_that_are_missing_a_part_say_which() {
        for (pattern, expected) in [
            ("$.a >", "a value is missing after `>`"),
            ("$.a == 1 AND", "both sides"),
            ("OR $.a == 1", "both sides"),
            ("$.a == 1 OR 2", "`2` compares nothing"),
            ("$.a > x", "`>` compares numbers"),
            ("$.a == \"x", "never closed"),
            ("$.a == \"x\" y", "`y` follows a quoted value"),
            ("$.a == 1 AND ($.b == 2)", "parentheses"),
            ("$.a[*].b == 1", "any depth"),
            ("$.a.* == 1", "any depth"),
            ("$.a === 1", "use `==`"),
            ("$.a BETWEEN 1", "two bounds"),
            ("$.a BETWEEN 1 AND 2026-01-01", "two numbers"),
            ("$.a =~ \"(\"", "not a regular expression"),
            ("$ == 1", "after `$`"),
        ] {
            let error = parse_predicate_pattern(pattern, 3, false).expect_err(pattern);
            let message = error.to_string();
            assert!(message.contains(expected), "{pattern}: {message}");
        }
    }

    #[test]
    fn or_separates_alternatives_that_and_joins_first() {
        let pattern = "$.a == 1 AND $.b == 2 OR $.c =~ \"^x\\d\"";

        let alternatives = parse_predicate_pattern(pattern, 0, false).expect("the pattern parses");

        let clauses: Vec<_> = alternatives.iter().map(|one| one.clauses.len()).collect();
        assert_eq!(clauses, [2, 1]);
        let matches = |text: &'static str| {
            evaluate_clause(
                &PredicateValue::String(text.into()),
                &alternatives[1].clauses[0].operator,
            )
        };
        assert_eq!(matches("x1"), Ok(true));
        assert_eq!(matches("xy"), Ok(false));
    }

    #[test]
    fn everything_but_null_differs_from_null() {
        for (value, equal) in [
            (PredicateValue::Null, true),
            (PredicateValue::Bool(false), false),
            (PredicateValue::String("".into()), false),
        ] {
            assert_eq!(compare_equality(&value, &PredicateLiteral::Null), Ok(equal));
        }
    }

    #[test]
    fn dates_order_text_with_and_without_offsets() {
        let after = |pattern: &str, text: &'static str| {
            let alternatives = parse_predicate_pattern(pattern, 0, false).expect(pattern);
            evaluate_clause(
                &PredicateValue::String(text.into()),
                &alternatives[0].clauses[0].operator,
            )
        };
        let invalid = Err(PredicateTypeError::InvalidTimestamp);

        for text in [
            "2026-03-18",
            "2026-03-18T00:00:00",
            "2026-03-18 23:59:59",
            "2026-03-18T10:59:00+02:00",
        ] {
            assert_eq!(after("$.a >= 2026-03-18", text), Ok(true), "{text}");
            assert_eq!(after("$.a > 2026-03-19", text), Ok(false), "{text}");
            assert_eq!(
                after("$.a BETWEEN 2026-03-18 AND 2026-03-19", text),
                Ok(true)
            );
        }
        for text in ["2026-03", "2026-03-18Z", "2026-13-01", "soon"] {
            assert_eq!(after("$.a > 2026-03-19", text), invalid, "{text}");
        }
        // Without an offset, text names no instant to compare with one.
        assert_eq!(after("$.a > 2026-03-18T00:00:00Z", "2026-03-19"), invalid);
    }

    #[test]
    fn canonical_timestamps_match_the_general_parser() {
        for text in [
            "2026-03-18T10:59:00Z",
            "2024-02-29T23:59:59Z",
            "0000-01-01T00:00:00Z",
            "9999-12-31T23:59:59Z",
        ] {
            let expected = OffsetDateTime::parse(text, &Rfc3339).expect("valid RFC 3339");
            assert_eq!(parse_timestamp(text), Ok(expected));
        }
    }

    #[test]
    fn non_canonical_timestamps_defer_to_the_general_parser() {
        for text in [
            "2026-03-18T10:59:00+02:00",
            "2026-03-18T10:59:00.5Z",
            "2026-03-18t10:59:00z",
            "2016-12-31T23:59:60Z",
        ] {
            assert_eq!(
                parse_timestamp(text).ok(),
                OffsetDateTime::parse(text, &Rfc3339).ok()
            );
        }
        for invalid in [
            "2023-02-29T00:00:00Z",
            "2026-13-01T00:00:00Z",
            "2026-03-18T24:00:00Z",
            "2026-03-18T10:60:00Z",
            "2026-0a-18T10:59:00Z",
        ] {
            assert_eq!(
                parse_timestamp(invalid),
                Err(PredicateTypeError::InvalidTimestamp)
            );
        }
    }
}
