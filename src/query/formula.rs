//! `trendsFilter.formulaNodes`: arithmetic between a trends query's series, as PostHog's `FormulaAST` and
//! `apply_formula` answer it (docs/compat/query.md).

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::QueryError;
use super::filters::{NULL_VALUE, OTHER_VALUE};

type Row = Map<String, Value>;

#[derive(Debug, Clone, Deserialize)]
pub struct FormulaNode {
    pub formula: String,
    #[serde(default)]
    pub custom_name: Option<String>,
}

/// A number as Python holds it: whole numbers stay `Int` until a division or a float makes them `Float`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Num {
    Int(i128),
    Float(f64),
}

impl Num {
    fn of(value: &Value) -> Option<Self> {
        let Value::Number(number) = value else {
            return None;
        };
        Some(match (number.as_i64(), number.as_u64()) {
            (Some(int), _) => Self::Int(int.into()),
            (_, Some(int)) => Self::Int(int.into()),
            _ => Self::Float(number.as_f64().unwrap_or(f64::NAN)),
        })
    }

    fn float(self) -> f64 {
        match self {
            Self::Int(int) => int as f64,
            Self::Float(float) => float,
        }
    }

    fn json(self) -> Value {
        match self {
            Self::Int(int) => {
                i64::try_from(int).map_or_else(|_| json!(int as f64), |int| json!(int))
            }
            Self::Float(float) => json!(float),
        }
    }

    fn whole(
        self,
        other: Self,
        op: fn(i128, i128) -> Option<i128>,
        float: fn(f64, f64) -> f64,
    ) -> Self {
        match (self, other) {
            (Self::Int(a), Self::Int(b)) => {
                op(a, b).map_or_else(|| Self::Float(float(a as f64, b as f64)), Self::Int)
            }
            _ => Self::Float(float(self.float(), other.float())),
        }
    }

    fn add(self, other: Self) -> Self {
        self.whole(other, i128::checked_add, |a, b| a + b)
    }

    fn neg(self) -> Self {
        match self {
            Self::Int(int) => int
                .checked_neg()
                .map_or(Self::Float(-(int as f64)), Self::Int),
            Self::Float(float) => Self::Float(-float),
        }
    }

    /// Python's operator; a `ZeroDivisionError` answers `0`, and a complex power `NaN`.
    fn apply(self, op: Op, other: Self) -> Self {
        let zero = other.float() == 0.0;
        match op {
            Op::Add => self.add(other),
            Op::Sub => self.whole(other, i128::checked_sub, |a, b| a - b),
            Op::Mult => self.whole(other, i128::checked_mul, |a, b| a * b),
            Op::Div if zero => Self::Int(0),
            Op::Div => Self::Float(self.float() / other.float()),
            Op::Mod if zero => Self::Int(0),
            Op::Mod => match (self, other) {
                (Self::Int(a), Self::Int(b)) => {
                    let rest = a.checked_rem(b).unwrap_or(0);
                    Self::Int(if rest != 0 && (rest < 0) != (b < 0) {
                        rest + b
                    } else {
                        rest
                    })
                }
                _ => {
                    let (a, b) = (self.float(), other.float());
                    let rest = a % b;
                    Self::Float(if rest == 0.0 {
                        0.0_f64.copysign(b)
                    } else if (b < 0.0) != (rest < 0.0) {
                        rest + b
                    } else {
                        rest
                    })
                }
            },
            Op::Pow => match (self, other) {
                (Self::Int(a), Self::Int(b)) if b >= 0 => u32::try_from(b)
                    .ok()
                    .and_then(|b| a.checked_pow(b))
                    .map_or_else(|| Self::Float((a as f64).powf(b as f64)), Self::Int),
                _ if self.float() == 0.0 && other.float() < 0.0 => Self::Int(0),
                _ => Self::Float(self.float().powf(other.float())),
            },
            Op::Refused(_) => Self::Int(0),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Op {
    Add,
    Sub,
    Mult,
    Div,
    Mod,
    Pow,
    /// An operator PostHog refuses after reading both sides, by its Python AST name.
    Refused(&'static str),
}

/// The longest formula in bytes.
pub const MAX_FORMULA_BYTES: usize = 1024;
/// The deepest a formula nests: its parse tree's height, and the parser's own recursion.
pub const MAX_FORMULA_DEPTH: usize = 100;
/// The most nodes (numbers, letters and operators) one formula has.
pub const MAX_FORMULA_NODES: usize = 256;

#[derive(Debug)]
enum Node {
    Number(Num),
    Name(String),
    Positive(Box<Node>),
    Negative(Box<Node>),
    /// `a ** b`, which reads right to left.
    Binary(Op, Box<Node>, Box<Node>),
    /// Operators of one precedence read left to right: `a - b + c` is `(a - b) + c`.
    Chain(Box<Node>, Vec<(Op, Node)>),
    /// `~` or `not`: PostHog reads the operand, then refuses the operator.
    Unary(&'static str, Box<Node>),
    /// What PostHog refuses without reading inside: its message.
    Refused(String),
}

const ARITHMETIC: &str = "Formulas only support arithmetic ( + - * / % ** ) between series";

impl Node {
    /// The error PostHog's evaluation raises first with `letters` series, if any.
    fn check(&self, letters: usize) -> Result<(), String> {
        match self {
            Self::Number(_) => Ok(()),
            Self::Name(name) if letter(name, letters).is_some() => Ok(()),
            Self::Name(name) => {
                let available: Vec<String> = (0..letters.min(26))
                    .map(|at| char::from(b'A' + at as u8).to_string())
                    .collect();
                let word = if available.len() == 1 {
                    "series is"
                } else {
                    "series are"
                };
                let list = if available.is_empty() {
                    "none".to_owned()
                } else {
                    available.join(", ")
                };
                Err(format!(
                    "Formula references series {}, but only {} {word} defined ({list})",
                    name.to_uppercase(),
                    available.len()
                ))
            }
            Self::Positive(operand) | Self::Negative(operand) => operand.check(letters),
            Self::Unary(name, operand) => {
                operand.check(letters)?;
                Err(format!("{ARITHMETIC}, not {name}"))
            }
            Self::Binary(op, left, right) => {
                left.check(letters)?;
                right.check(letters)?;
                refuse(*op)
            }
            Self::Chain(first, rest) => {
                first.check(letters)?;
                for (op, node) in rest {
                    node.check(letters)?;
                    refuse(*op)?;
                }
                Ok(())
            }
            Self::Refused(message) => Err(message.clone()),
        }
    }

    /// Levels from this node to its deepest leaf; its children were checked when they were built.
    fn height(&self) -> usize {
        1 + match self {
            Self::Number(_) | Self::Name(_) | Self::Refused(_) => 0,
            Self::Positive(node) | Self::Negative(node) | Self::Unary(_, node) => node.height(),
            Self::Binary(_, left, right) => left.height().max(right.height()),
            Self::Chain(first, rest) => rest
                .iter()
                .map(|(_, node)| node.height())
                .fold(first.height(), usize::max),
        }
    }

    fn nodes(&self) -> usize {
        1 + match self {
            Self::Number(_) | Self::Name(_) | Self::Refused(_) => 0,
            Self::Positive(node) | Self::Negative(node) | Self::Unary(_, node) => node.nodes(),
            Self::Binary(_, left, right) => left.nodes() + right.nodes(),
            Self::Chain(first, rest) => {
                first.nodes() + rest.iter().map(|(_, node)| 1 + node.nodes()).sum::<usize>()
            }
        }
    }

    /// The value for one bucket's series values; `None` only where a bare letter reads one.
    fn eval(&self, values: &[Option<Num>]) -> Option<Num> {
        let operand = |node: &Self| node.eval(values).unwrap_or(Num::Int(0));
        match self {
            Self::Number(number) => Some(*number),
            Self::Name(name) => letter(name, values.len()).and_then(|at| values[at]),
            Self::Positive(node) => Some(operand(node)),
            Self::Negative(node) => Some(operand(node).neg()),
            Self::Binary(op, left, right) => Some(operand(left).apply(*op, operand(right))),
            Self::Chain(first, rest) => {
                Some(rest.iter().fold(operand(first), |value, (op, node)| {
                    value.apply(*op, operand(node))
                }))
            }
            Self::Unary(..) | Self::Refused(_) => None,
        }
    }
}

fn refuse(op: Op) -> Result<(), String> {
    match op {
        Op::Refused(name) => Err(format!("{ARITHMETIC}, not {name}")),
        _ => Ok(()),
    }
}

/// The series `name` reads: `a` is the first, up to `z`.
fn letter(name: &str, letters: usize) -> Option<usize> {
    let mut chars = name.chars();
    match (chars.next(), chars.next()) {
        (Some(first @ 'a'..='z'), None) => {
            Some(first as usize - 'a' as usize).filter(|at| *at < letters)
        }
        _ => None,
    }
}

/// One formula node: PostHog raises its errors only when a row is computed, and so does this.
pub struct Formula {
    text: String,
    custom_name: Option<String>,
    node: Result<Node, String>,
}

impl Formula {
    /// A formula past [`MAX_FORMULA_BYTES`], [`MAX_FORMULA_DEPTH`] or [`MAX_FORMULA_NODES`] is refused here;
    /// PostHog's own errors wait for a row, as there.
    pub fn new(node: &FormulaNode) -> Result<Self, QueryError> {
        let parsed = match parse(&node.formula) {
            Ok(parsed) => Ok(parsed),
            Err(Refusal::Invalid(error)) => Err(error),
            Err(Refusal::Bound(error)) => return Err(QueryError::new(error)),
        };
        Ok(Self {
            text: node.formula.clone(),
            custom_name: node.custom_name.clone(),
            node: parsed,
        })
    }

    /// `FormulaAST.call`: the formula per position of the zipped series values.
    fn call(&self, series: &[Vec<Option<Num>>]) -> Result<Vec<Option<Num>>, QueryError> {
        let rows = series.iter().map(Vec::len).min().unwrap_or(0);
        if rows == 0 {
            return Ok(Vec::new());
        }
        let node = self
            .node
            .as_ref()
            .map_err(|error| QueryError::new(error.clone()))?;
        node.check(series.len()).map_err(QueryError::new)?;
        Ok((0..rows)
            .map(|at| node.eval(&series.iter().map(|values| values[at]).collect::<Vec<_>>()))
            .collect())
    }

    /// `apply_formula_to_results_group`: the first row, its numbers replaced by the formula's.
    fn on_group(&self, group: &[Cow<'_, Row>], aggregate: bool) -> Result<Row, QueryError> {
        let numbers = |value: Option<&Value>| -> Vec<Option<Num>> {
            value
                .and_then(Value::as_array)
                .map_or_else(Vec::new, |items| items.iter().map(Num::of).collect())
        };
        let series: Vec<Vec<Option<Num>>> = if aggregate {
            group
                .iter()
                .map(|row| vec![row.get("aggregated_value").and_then(Num::of)])
                .collect()
        } else {
            group.iter().map(|row| numbers(row.get("data"))).collect()
        };
        let sum = |values: &[Option<Num>]| {
            values
                .iter()
                .flatten()
                .fold(Num::Int(0), |sum, value| sum.add(*value))
        };
        let mut base = group[0].clone().into_owned();
        let label = self
            .custom_name
            .clone()
            .unwrap_or_else(|| format!("Formula ({})", self.text));
        base.insert("label".into(), json!(label));
        base.insert("custom_name".into(), json!(self.custom_name));
        if aggregate {
            let total = sum(&self.call(&series)?);
            base.insert("aggregated_value".into(), json!(total.float()));
            base.insert("data".into(), Value::Null);
            base.insert("count".into(), json!(0));
        } else {
            let data = self.call(&series)?;
            base.insert(
                "data".into(),
                Value::Array(
                    data.iter()
                        .map(|value| value.map_or(Value::Null, Num::json))
                        .collect(),
                ),
            );
            let totals: Vec<Vec<Option<Num>>> = series
                .iter()
                .map(|values| vec![Some(sum(values))])
                .collect();
            let count = self
                .call(&totals)?
                .first()
                .copied()
                .flatten()
                .map_or(0.0, Num::float);
            base.insert("count".into(), json!(count));
        }
        Ok(base)
    }
}

/// `apply_formula` over one period's rows per series: one row per value of `by` (the breakdown value or the compare
/// label), each series missing it read as zeros; without `by`, one row from each series' first.
pub fn apply(
    formula: &Formula,
    results: &[Vec<Row>],
    by: Option<&str>,
    compare: bool,
    aggregate: bool,
) -> Result<Vec<Row>, QueryError> {
    let Some(by) = by else {
        let group: Vec<Cow<'_, Row>> = results
            .iter()
            .filter_map(|rows| rows.first().map(Cow::Borrowed))
            .collect();
        if group.is_empty() {
            return Ok(Vec::new());
        }
        return Ok(vec![formula.on_group(&group, aggregate)?]);
    };
    // A value's JSON text is its key: equal values have equal text.
    let key = |row: &Row| row.get(by).unwrap_or(&Value::Null).to_string();
    let found: Vec<HashMap<String, &Row>> = results
        .iter()
        .map(|rows| {
            let mut found = HashMap::with_capacity(rows.len());
            for row in rows {
                found.entry(key(row)).or_insert(row);
            }
            found
        })
        .collect();
    let mut seen = HashSet::new();
    let mut values: Vec<(Value, String)> = Vec::new();
    for row in results.iter().flatten() {
        let text = key(row);
        if seen.insert(text.clone()) {
            values.push((row.get(by).cloned().unwrap_or(Value::Null), text));
        }
    }
    values.sort_by_cached_key(|(value, _)| natural_key(value));
    let first_width = results
        .first()
        .and_then(|rows| rows.first())
        .map(data_len)
        .filter(|width| *width > 0);
    let mut computed = Vec::with_capacity(values.len());
    for (value, text) in values {
        let Some(any) = found.iter().find_map(|rows| rows.get(&text).copied()) else {
            continue;
        };
        let width = first_width.unwrap_or_else(|| data_len(any));
        let group: Vec<Cow<'_, Row>> = found
            .iter()
            .map(|rows| match rows.get(&text) {
                Some(row) => Cow::Borrowed(*row),
                None => Cow::Owned(filler(any, &value, width)),
            })
            .collect();
        computed.push(formula.on_group(&group, aggregate)?);
    }
    if compare {
        computed.sort_by(|a, b| number(b.get("count")).total_cmp(&number(a.get("count"))));
        computed.sort_by_key(|row| text(row.get("compare_label")));
    } else {
        computed.sort_by(|a, b| breakdown_order(b, a));
    }
    Ok(computed)
}

fn data_len(row: &Row) -> usize {
    row.get("data")
        .and_then(Value::as_array)
        .map_or(0, Vec::len)
}

/// PostHog's stand-in for a series without the value: zeros, with the other row's dates and ranking.
fn filler(any: &Row, value: &Value, width: usize) -> Row {
    let mut row = Row::new();
    let shown = match value {
        Value::String(text) => text.clone(),
        other => py_repr(other),
    };
    row.insert("label".into(), json!(format!("filler for {shown}")));
    row.insert("data".into(), json!(vec![0; width]));
    row.insert("count".into(), json!(0));
    row.insert("aggregated_value".into(), json!(0));
    for key in ["breakdown_value", "compare_label", "days", "labels"] {
        row.insert(key.into(), any.get(key).cloned().unwrap_or(Value::Null));
    }
    for key in ["breakdown_event_count", "breakdown_other_values_count"] {
        if let Some(value) = any.get(key) {
            row.insert(key.into(), value.clone());
        }
    }
    row
}

/// A number for sorting: `-0.0` as `0.0`, anything else (a missing value) lowest.
fn number(value: Option<&Value>) -> f64 {
    value
        .and_then(Value::as_f64)
        .map_or(f64::NEG_INFINITY, |number| number + 0.0)
}

fn text(value: Option<&Value>) -> String {
    value.and_then(Value::as_str).unwrap_or_default().to_owned()
}

/// PostHog's order of breakdown formula rows, ascending: Other, then none, then by total, count, data and `repr`.
fn breakdown_order(a: &Row, b: &Row) -> Ordering {
    let class = |row: &Row| match row.get("breakdown_value").and_then(Value::as_str) {
        Some(OTHER_VALUE) => -2,
        Some(NULL_VALUE) => -1,
        _ => 0,
    };
    let total = |row: &Row| match row.get("aggregated_value") {
        Some(value) => number(Some(value)),
        None => row
            .get("data")
            .and_then(Value::as_array)
            .map_or(0.0, |data| {
                data.iter().map(|value| number(Some(value))).sum()
            }),
    };
    let data = |row: &Row| -> Vec<f64> {
        row.get("data")
            .and_then(Value::as_array)
            .map_or_else(Vec::new, |data| {
                data.iter().map(|value| number(Some(value))).collect()
            })
    };
    let repr = |row: &Row| py_repr(row.get("breakdown_value").unwrap_or(&Value::Null));
    class(a)
        .cmp(&class(b))
        .then(total(a).total_cmp(&total(b)))
        .then(number(a.get("count")).total_cmp(&number(b.get("count"))))
        .then_with(|| {
            let (a, b) = (data(a), data(b));
            a.iter()
                .zip(&b)
                .map(|(a, b)| a.total_cmp(b))
                .find(|order| order.is_ne())
                .unwrap_or(a.len().cmp(&b.len()))
        })
        .then_with(|| repr(a).cmp(&repr(b)))
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Part {
    Text(String),
    /// Digits without leading zeros, compared by length first.
    Number(usize, String),
}

/// `natsorted(…, alg=ns.IGNORECASE)`'s key: lowercase text and whole numbers, each starting with text.
fn natural_key(value: &Value) -> Vec<Vec<Part>> {
    let parts = |text: &str| {
        let lower = text.to_lowercase();
        let mut parts = Vec::new();
        let mut rest = lower.as_str();
        while let Some(first) = rest.chars().next() {
            let digits = first.is_ascii_digit();
            let end = rest
                .find(|c: char| c.is_ascii_digit() != digits)
                .unwrap_or(rest.len());
            let (run, after) = rest.split_at(end);
            if digits {
                if parts.is_empty() {
                    parts.push(Part::Text(String::new()));
                }
                let number = run.trim_start_matches('0');
                parts.push(Part::Number(number.len(), number.to_owned()));
            } else {
                parts.push(Part::Text(run.to_owned()));
            }
            rest = after;
        }
        parts
    };
    match value {
        Value::Array(items) => items.iter().map(|item| parts(&text(Some(item)))).collect(),
        Value::String(single) => vec![parts(single)],
        other => vec![parts(&other.to_string())],
    }
}

/// Python's `repr` of a breakdown value: a quoted string, or a list of them.
fn py_repr(value: &Value) -> String {
    match value {
        Value::String(text) => {
            let quote = if text.contains('\'') && !text.contains('"') {
                '"'
            } else {
                '\''
            };
            let mut out = String::from(quote);
            for c in text.chars() {
                match c {
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if c == quote => {
                        out.push('\\');
                        out.push(c);
                    }
                    c if (c as u32) < 0x20 || (0x7f..0xa0).contains(&(c as u32)) => {
                        out.push_str(&format!("\\x{:02x}", c as u32));
                    }
                    c => out.push(c),
                }
            }
            out.push(quote);
            out
        }
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(py_repr).collect::<Vec<_>>().join(", ")
        ),
        Value::Null => "None".to_owned(),
        other => other.to_string(),
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Number(Num),
    /// A number with a `j` suffix: a complex constant.
    Imaginary,
    Name(String),
    /// Adjacent string literals; `true` when one is an f-string.
    Text(bool),
    Op(&'static str),
    /// A newline or `;` outside brackets.
    End,
}

const OPERATORS: &[&str] = &[
    "**=", "//=", ">>=", "<<=", "...", "**", "//", "<<", ">>", "<=", ">=", "==", "!=", "->", ":=",
    "+=", "-=", "*=", "/=", "%=", "@=", "&=", "|=", "^=", "+", "-", "*", "/", "%", "@", "&", "|",
    "^", "~", "<", ">", "(", ")", "[", "]", "{", "}", ",", ":", ".", "=",
];

const KEYWORDS: &[&str] = &[
    "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del", "elif",
    "else", "except", "finally", "for", "from", "global", "if", "import", "in", "is", "lambda",
    "nonlocal", "not", "or", "pass", "raise", "return", "try", "while", "with", "yield",
];

/// Python statements PostHog refuses by their AST name.
const STATEMENTS: &[(&str, &str)] = &[
    ("assert", "Assert"),
    ("class", "ClassDef"),
    ("def", "FunctionDef"),
    ("del", "Delete"),
    ("for", "For"),
    ("from", "ImportFrom"),
    ("global", "Global"),
    ("if", "If"),
    ("import", "Import"),
    ("nonlocal", "Nonlocal"),
    ("pass", "Pass"),
    ("raise", "Raise"),
    ("try", "Try"),
    ("while", "While"),
    ("with", "With"),
];

fn refused(name: &str) -> Node {
    Node::Refused(format!(
        "Formulas only support arithmetic between series, not {name}"
    ))
}

/// Why a formula has no tree: PostHog's own refusal, raised when a row is computed, or one of Oxtrail's bounds.
enum Refusal {
    Invalid(String),
    Bound(String),
}

/// The formula as PostHog reads it: stripped, lowercased, one Python expression.
fn parse(formula: &str) -> Result<Node, Refusal> {
    if formula.len() > MAX_FORMULA_BYTES {
        return Err(Refusal::Bound(format!(
            "The formula is {} bytes; a formula can have at most {MAX_FORMULA_BYTES}.",
            formula.len()
        )));
    }
    let invalid = |detail: String| {
        Refusal::Invalid(format!("The formula {formula:?} isn't valid: {detail}."))
    };
    let tokens = tokens(&formula.trim().to_lowercase()).map_err(invalid)?;
    let mut parser = Parser {
        tokens,
        at: 0,
        depth: 0,
        deep: false,
    };
    parser.skip_ends();
    if parser.peek().is_none() {
        return Err(Refusal::Invalid(format!(
            "The formula {formula:?} is empty."
        )));
    }
    let node = match parser.statement() {
        Ok(node) => node,
        Err(_) if parser.deep => {
            return Err(Refusal::Bound(format!(
                "The formula {formula:?} is too deeply nested: too many nested parentheses, signs, powers or \
                 operators; a formula can nest at most {MAX_FORMULA_DEPTH} levels."
            )));
        }
        Err(detail) => return Err(invalid(detail)),
    };
    match parser.peek() {
        None => {}
        Some(Token::End) => {
            parser.skip_ends();
            if parser.peek().is_some() {
                return Err(Refusal::Invalid(format!(
                    "The formula {formula:?} holds more than one expression; a formula is one."
                )));
            }
        }
        Some(token) => return Err(invalid(format!("{} can't stand there", describe(token)))),
    }
    let nodes = node.nodes();
    if nodes > MAX_FORMULA_NODES {
        return Err(Refusal::Bound(format!(
            "The formula {formula:?} has {nodes} numbers, letters and operators; a formula can have at most \
             {MAX_FORMULA_NODES}."
        )));
    }
    Ok(node)
}

fn describe(token: &Token) -> String {
    match token {
        Token::Number(_) | Token::Imaginary => "a number".to_owned(),
        Token::Name(name) => format!("`{name}`"),
        Token::Text(_) => "a string".to_owned(),
        Token::Op(op) => format!("`{op}`"),
        Token::End => "a line break".to_owned(),
    }
}

fn tokens(text: &str) -> Result<Vec<Token>, String> {
    let chars: Vec<char> = text.chars().collect();
    let mut tokens = Vec::new();
    let mut depth = 0usize;
    let mut at = 0;
    let identifier = |c: char| c == '_' || c.is_alphanumeric();
    while at < chars.len() {
        let c = chars[at];
        match c {
            ' ' | '\t' | '\x0c' => at += 1,
            '\\' if chars.get(at + 1) == Some(&'\n') => at += 2,
            '\\' if chars.get(at + 1) == Some(&'\r') => {
                at += if chars.get(at + 2) == Some(&'\n') {
                    3
                } else {
                    2
                }
            }
            '#' => {
                while at < chars.len() && chars[at] != '\n' && chars[at] != '\r' {
                    at += 1;
                }
            }
            '\n' | '\r' | ';' => {
                if depth == 0 && tokens.last() != Some(&Token::End) {
                    tokens.push(Token::End);
                }
                if depth > 0 && c == ';' {
                    return Err("`;` inside brackets".to_owned());
                }
                at += 1;
            }
            '0'..='9' => {
                let (token, end) = literal(&chars, at)?;
                tokens.push(token);
                at = end;
            }
            '.' if chars.get(at + 1).is_some_and(char::is_ascii_digit) => {
                let (token, end) = literal(&chars, at)?;
                tokens.push(token);
                at = end;
            }
            '\'' | '"' => {
                at = string(&chars, at)?;
                push_text(&mut tokens, false);
            }
            c if identifier(c) && !c.is_numeric() => {
                let start = at;
                while at < chars.len() && identifier(chars[at]) {
                    at += 1;
                }
                let word: String = chars[start..at].iter().collect();
                let prefix = ["r", "u", "b", "f", "br", "rb", "fr", "rf"].contains(&word.as_str());
                if prefix && matches!(chars.get(at), Some('\'' | '"')) {
                    at = string(&chars, at)?;
                    push_text(&mut tokens, word.contains('f'));
                } else {
                    tokens.push(Token::Name(word));
                }
            }
            _ => {
                let rest: String = chars[at..chars.len().min(at + 3)].iter().collect();
                let Some(op) = OPERATORS.iter().find(|op| rest.starts_with(**op)) else {
                    return Err(format!("it can't hold {c:?}"));
                };
                match *op {
                    "(" | "[" | "{" => depth += 1,
                    ")" | "]" | "}" => {
                        depth = depth
                            .checked_sub(1)
                            .ok_or_else(|| format!("{op:?} closes nothing"))?;
                    }
                    _ => {}
                }
                tokens.push(Token::Op(op));
                at += op.chars().count();
            }
        }
    }
    if depth > 0 {
        return Err("a bracket is never closed".to_owned());
    }
    Ok(tokens)
}

fn push_text(tokens: &mut Vec<Token>, formatted: bool) {
    match tokens.last_mut() {
        Some(Token::Text(any)) => *any |= formatted,
        _ => tokens.push(Token::Text(formatted)),
    }
}

/// The index after the string literal that starts at `at`.
fn string(chars: &[char], at: usize) -> Result<usize, String> {
    let quote = chars[at];
    let triple = chars.get(at + 1) == Some(&quote) && chars.get(at + 2) == Some(&quote);
    let mut at = at + if triple { 3 } else { 1 };
    while at < chars.len() {
        match chars[at] {
            '\\' => at += 2,
            c if c == quote && !triple => return Ok(at + 1),
            c if c == quote
                && chars.get(at + 1) == Some(&quote)
                && chars.get(at + 2) == Some(&quote) =>
            {
                return Ok(at + 3);
            }
            '\n' | '\r' if !triple => return Err("a string isn't closed on its line".to_owned()),
            _ => at += 1,
        }
    }
    Err("a string is never closed".to_owned())
}

/// The digits in `radix` from `at` on, single underscores between them dropped.
fn digits(chars: &[char], at: &mut usize, radix: u32) -> String {
    let mut digits = String::new();
    while let Some(&c) = chars.get(*at) {
        let underscore = c == '_'
            && !digits.is_empty()
            && chars.get(*at + 1).is_some_and(|next| next.is_digit(radix));
        if !c.is_digit(radix) && !underscore {
            break;
        }
        if !underscore {
            digits.push(c);
        }
        *at += 1;
    }
    digits
}

/// A Python number literal at `start`: decimal, hex, octal or binary integer, float, or imaginary.
fn literal(chars: &[char], start: usize) -> Result<(Token, usize), String> {
    let invalid = || "it has an invalid number".to_owned();
    let mut at = start;
    let radix = match (chars[at], chars.get(at + 1)) {
        ('0', Some('x')) => Some(16),
        ('0', Some('o')) => Some(8),
        ('0', Some('b')) => Some(2),
        _ => None,
    };
    let token = if let Some(radix) = radix {
        at += 2 + usize::from(chars.get(at + 2) == Some(&'_'));
        let whole = digits(chars, &mut at, radix);
        let value = u128::from_str_radix(&whole, radix).map_err(|_| invalid())?;
        Token::Number(i128::try_from(value).map_or(Num::Float(value as f64), Num::Int))
    } else {
        let whole = digits(chars, &mut at, 10);
        let mut text = whole.clone();
        if chars.get(at) == Some(&'.') {
            at += 1;
            text = format!("{text}.{}", digits(chars, &mut at, 10));
        }
        if chars.get(at) == Some(&'e') {
            at += 1;
            if let Some(sign @ ('+' | '-')) = chars.get(at) {
                text.push('e');
                text.push(*sign);
                at += 1;
            } else {
                text.push('e');
            }
            let exponent = digits(chars, &mut at, 10);
            if exponent.is_empty() {
                return Err(invalid());
            }
            text += &exponent;
        }
        if chars.get(at) == Some(&'j') {
            at += 1;
            Token::Imaginary
        } else if text != whole {
            Token::Number(Num::Float(
                format!("0{text}").parse().map_err(|_| invalid())?,
            ))
        } else if whole.len() > 1 && whole.starts_with('0') && whole.contains(|c| c != '0') {
            return Err("a whole number starts with 0".to_owned());
        } else {
            Token::Number(whole.parse::<i128>().map_or_else(
                |_| Num::Float(whole.parse().unwrap_or(f64::INFINITY)),
                Num::Int,
            ))
        }
    };
    if chars
        .get(at)
        .is_some_and(|c| *c == '_' || c.is_alphanumeric())
    {
        return Err(invalid());
    }
    Ok((token, at))
}

/// Python's binary operators by level, loosest first: `|`, `^`, `&`, shifts, `+ -`, then `* / // % @`.
const LEVELS: &[&[(&str, Op)]] = &[
    &[("|", Op::Refused("BitOr"))],
    &[("^", Op::Refused("BitXor"))],
    &[("&", Op::Refused("BitAnd"))],
    &[("<<", Op::Refused("LShift")), (">>", Op::Refused("RShift"))],
    &[("+", Op::Add), ("-", Op::Sub)],
    &[
        ("*", Op::Mult),
        ("/", Op::Div),
        ("//", Op::Refused("FloorDiv")),
        ("%", Op::Mod),
        ("@", Op::Refused("MatMult")),
    ],
];

struct Parser {
    tokens: Vec<Token>,
    at: usize,
    /// Parser calls in progress that recurse: brackets, signs, powers, `not`, `lambda` and `if`.
    depth: usize,
    /// A bound of [`MAX_FORMULA_DEPTH`] stopped the parse.
    deep: bool,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.at)
    }

    /// `read` one level deeper, refused past [`MAX_FORMULA_DEPTH`] before it recurses.
    fn deeper(
        &mut self,
        read: impl FnOnce(&mut Self) -> Result<Node, String>,
    ) -> Result<Node, String> {
        if self.depth >= MAX_FORMULA_DEPTH {
            self.deep = true;
            return Err("it nests too deeply".to_owned());
        }
        self.depth += 1;
        let node = read(self);
        self.depth -= 1;
        node
    }

    /// `node`, refused when its tree is higher than [`MAX_FORMULA_DEPTH`].
    fn nest(&mut self, node: Node) -> Result<Node, String> {
        if node.height() > MAX_FORMULA_DEPTH {
            self.deep = true;
            return Err("it nests too deeply".to_owned());
        }
        Ok(node)
    }

    fn skip_ends(&mut self) {
        while self.peek() == Some(&Token::End) {
            self.at += 1;
        }
    }

    fn op(&mut self, ops: &[&'static str]) -> Option<&'static str> {
        match self.peek() {
            Some(Token::Op(op)) if ops.contains(op) => {
                let op = *op;
                self.at += 1;
                Some(op)
            }
            _ => None,
        }
    }

    fn word(&mut self, word: &str) -> bool {
        let found = matches!(self.peek(), Some(Token::Name(name)) if name == word);
        self.at += usize::from(found);
        found
    }

    /// Skips to the bracket that closes the one just read; whether `,`, `:` or `for` stood at its top.
    fn skip_brackets(&mut self) -> (bool, bool, bool) {
        let (mut depth, mut comma, mut colon, mut comprehension) = (1, false, false, false);
        while let Some(token) = self.tokens.get(self.at).cloned() {
            self.at += 1;
            match token {
                Token::Op("(" | "[" | "{") => depth += 1,
                Token::Op(")" | "]" | "}") => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                Token::Op(",") if depth == 1 => comma = true,
                Token::Op(":") if depth == 1 => colon = true,
                Token::Name(name) if depth == 1 && name == "for" => comprehension = true,
                _ => {}
            }
        }
        (comma, colon, comprehension)
    }

    fn statement(&mut self) -> Result<Node, String> {
        if let Some(Token::Name(word)) = self.peek()
            && let Some((_, name)) = STATEMENTS.iter().find(|(keyword, _)| keyword == word)
        {
            self.at = self.tokens.len();
            return Ok(refused(name));
        }
        let node = self.expression()?;
        if self.op(&["="]).is_some() {
            self.at = self.tokens.len();
            return Ok(refused("Assign"));
        }
        if let Some(&Token::Op(op)) = self.peek()
            && op.len() > 1
            && op.ends_with('=')
            && !["==", "<=", ">=", "!="].contains(&op)
        {
            self.at = self.tokens.len();
            return Ok(refused(if op == ":=" { "NamedExpr" } else { "AugAssign" }));
        }
        if self.op(&[":"]).is_some() {
            self.at = self.tokens.len();
            return Ok(refused("AnnAssign"));
        }
        Ok(node)
    }

    fn expression(&mut self) -> Result<Node, String> {
        if self.word("lambda") {
            while self.peek().is_some() && self.op(&[":"]).is_none() {
                self.at += 1;
            }
            self.deeper(Self::expression)?;
            return Ok(refused("Lambda"));
        }
        let node = self.disjunction()?;
        if self.word("if") {
            self.disjunction()?;
            if !self.word("else") {
                return Err("`if` has no `else`".to_owned());
            }
            self.deeper(Self::expression)?;
            return Ok(refused("IfExp"));
        }
        Ok(node)
    }

    /// `or` and `and` between inversions: any of them is a `BoolOp`, refused whatever its operands.
    fn disjunction(&mut self) -> Result<Node, String> {
        let node = self.inversion()?;
        if !self.word("or") && !self.word("and") {
            return Ok(node);
        }
        loop {
            self.inversion()?;
            if !self.word("or") && !self.word("and") {
                return Ok(refused("BoolOp"));
            }
        }
    }

    fn inversion(&mut self) -> Result<Node, String> {
        let mut nots = 0;
        while self.word("not") {
            nots += 1;
        }
        let mut node = self.comparison()?;
        for _ in 0..nots {
            node = self.nest(Node::Unary("Not", Box::new(node)))?;
        }
        Ok(node)
    }

    fn compare_op(&mut self) -> bool {
        if self.op(&["<", ">", "==", ">=", "<=", "!="]).is_some() || self.word("in") {
            return true;
        }
        if self.word("is") {
            self.word("not");
            return true;
        }
        if matches!(self.tokens.get(self.at..self.at + 2), Some([Token::Name(not), Token::Name(is_in)]) if not == "not" && is_in == "in")
        {
            self.at += 2;
            return true;
        }
        false
    }

    fn comparison(&mut self) -> Result<Node, String> {
        let node = self.binary(0)?;
        if !self.compare_op() {
            return Ok(node);
        }
        loop {
            self.binary(0)?;
            if !self.compare_op() {
                return Ok(refused("Compare"));
            }
        }
    }

    /// The next operator of `level` or tighter, read, with its level.
    fn binary_op(&mut self, level: usize) -> Option<(usize, Op)> {
        let Some(Token::Op(symbol)) = self.peek() else {
            return None;
        };
        let (found, op) = LEVELS
            .iter()
            .enumerate()
            .skip(level)
            .find_map(|(found, ops)| {
                ops.iter()
                    .find(|(candidate, _)| candidate == symbol)
                    .map(|(_, op)| (found, *op))
            })?;
        self.at += 1;
        Some((found, op))
    }

    /// Factors joined by the operators of [`LEVELS`] from `level` on, by precedence climbing: operators of one level
    /// make one flat [`Node::Chain`].
    fn binary(&mut self, level: usize) -> Result<Node, String> {
        let mut node = self.factor()?;
        // The level of the chain `node` is, while this call builds it.
        let mut chained = None;
        while let Some((found, op)) = self.binary_op(level) {
            let right = self.binary(found + 1)?;
            node = match node {
                Node::Chain(first, mut rest) if chained == Some(found) => {
                    rest.push((op, right));
                    Node::Chain(first, rest)
                }
                node => Node::Chain(Box::new(node), vec![(op, right)]),
            };
            node = self.nest(node)?;
            chained = Some(found);
        }
        Ok(node)
    }

    /// Signs before a power, the first sign outermost: `-a ** b` is `-(a ** b)`.
    fn factor(&mut self) -> Result<Node, String> {
        let mut signs = Vec::new();
        while let Some(sign) = self.op(&["+", "-", "~"]) {
            signs.push(sign);
        }
        let base = self.primary()?;
        let mut node = if self.op(&["**"]).is_some() {
            let exponent = self.deeper(Self::factor)?;
            self.nest(Node::Binary(Op::Pow, Box::new(base), Box::new(exponent)))?
        } else {
            base
        };
        for sign in signs.into_iter().rev() {
            let operand = Box::new(node);
            node = self.nest(match sign {
                "+" => Node::Positive(operand),
                "-" => Node::Negative(operand),
                _ => Node::Unary("Invert", operand),
            })?;
        }
        Ok(node)
    }

    fn primary(&mut self) -> Result<Node, String> {
        let mut node = self.atom()?;
        loop {
            match self.op(&[".", "(", "["]) {
                Some(".") => {
                    if !matches!(self.peek(), Some(Token::Name(_))) {
                        return Err("`.` has no name after it".to_owned());
                    }
                    self.at += 1;
                    node = refused("Attribute");
                }
                Some("(") => {
                    self.skip_brackets();
                    let called = match &node {
                        Node::Name(name) => format!("{}()", name.to_uppercase()),
                        _ => "function calls".to_owned(),
                    };
                    node = Node::Refused(format!(
                        "Formulas only support arithmetic between series (like (A + B) / 2), not {called}. \
                         To aggregate a series, set its measurement (for example median or p95) on the series itself."
                    ));
                }
                Some(_) => {
                    self.skip_brackets();
                    node = refused("Subscript");
                }
                None => return Ok(node),
            }
        }
    }

    fn atom(&mut self) -> Result<Node, String> {
        let Some(token) = self.peek().cloned() else {
            return Err("it ends too early".to_owned());
        };
        self.at += 1;
        Ok(match token {
            Token::Number(number) => Node::Number(number),
            Token::Imaginary => refused("Constant"),
            Token::Text(formatted) => refused(if formatted { "JoinedStr" } else { "Constant" }),
            Token::Op("...") => refused("Constant"),
            Token::Name(name) if KEYWORDS.contains(&name.as_str()) => {
                return Err(format!("`{name}` can't stand there"));
            }
            Token::Name(name) => Node::Name(name),
            Token::Op("(") => {
                if self.op(&[")"]).is_some() {
                    return Ok(refused("Tuple"));
                }
                let inner = self.deeper(Self::expression)?;
                if self.op(&[")"]).is_some() {
                    return Ok(inner);
                }
                let kind = match self.peek() {
                    Some(Token::Op(",")) => "Tuple",
                    Some(Token::Op(":=")) => "NamedExpr",
                    Some(Token::Name(name)) if name == "for" => "GeneratorExp",
                    _ => return Err("`(` isn't closed where it should be".to_owned()),
                };
                self.skip_brackets();
                refused(kind)
            }
            Token::Op("[") => {
                let (_, _, comprehension) = self.skip_brackets();
                refused(if comprehension { "ListComp" } else { "List" })
            }
            Token::Op("{") => {
                let empty = self.op(&["}"]).is_some();
                let (_, colon, comprehension) = if empty {
                    (false, true, false)
                } else {
                    self.skip_brackets()
                };
                refused(match (colon, comprehension) {
                    (true, false) => "Dict",
                    (true, true) => "DictComp",
                    (false, true) => "SetComp",
                    (false, false) => "Set",
                })
            }
            Token::Op(op) => return Err(format!("{op:?} can't stand there")),
            Token::End => return Err("it ends too early".to_owned()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn formula(text: &str) -> Formula {
        Formula::new(&FormulaNode {
            formula: text.to_owned(),
            custom_name: None,
        })
        .unwrap()
    }

    /// The bound a formula is refused by, if any.
    fn bound(text: &str) -> Option<String> {
        let node = FormulaNode {
            formula: text.to_owned(),
            custom_name: None,
        };
        Formula::new(&node).err().map(|error| error.0)
    }

    /// The deepest formulas each bound allows: brackets, signs, powers, `not`, and a chain inside each bracket.
    fn deepest() -> Vec<String> {
        let depth = MAX_FORMULA_DEPTH;
        vec![
            format!("{}a{}", "(".repeat(depth), ")".repeat(depth)),
            format!("{}a", "-".repeat(depth - 1)),
            format!("{}a", "+-~".repeat(depth / 3)),
            vec!["a"; depth].join("**"),
            format!("{}a", "not ".repeat(depth - 1)),
            format!(
                "{}a{}",
                "a*(".repeat(MAX_FORMULA_NODES / 3),
                ")".repeat(MAX_FORMULA_NODES / 3)
            ),
            format!("{}a{}", "-(".repeat(depth / 2), ")".repeat(depth / 2)),
            vec!["a"; MAX_FORMULA_NODES.div_ceil(2)].join("+"),
        ]
    }

    /// A breakdown formula matches each value's rows by key, not by scanning every row for every value: 40,000
    /// values take minutes the quadratic way.
    #[test]
    fn breakdown_formulas_are_linear_in_values() {
        let rows = |series: usize, values: std::ops::Range<usize>| -> Vec<Row> {
            values
                .map(|at| {
                    let mut row = Row::new();
                    row.insert("breakdown_value".into(), json!(format!("v{at}")));
                    row.insert("aggregated_value".into(), json!(at * (series + 1)));
                    row
                })
                .collect()
        };
        let results = [rows(0, 0..40_000), rows(1, 20_000..60_000)];
        let began = std::time::Instant::now();
        let computed = apply(
            &formula("A + B"),
            &results,
            Some("breakdown_value"),
            false,
            true,
        )
        .unwrap();
        assert!(began.elapsed() < std::time::Duration::from_secs(30));
        assert_eq!(computed.len(), 60_000);
        let total = |value: &str| {
            computed
                .iter()
                .find(|row| row["breakdown_value"] == json!(value))
                .map(|row| row["aggregated_value"].clone())
        };
        assert_eq!(total("v1"), Some(json!(1.0)));
        assert_eq!(total("v30000"), Some(json!(90_000.0)));
        assert_eq!(total("v59999"), Some(json!(119_998.0)));
        assert_eq!(computed[0]["breakdown_value"], json!("v59999"));
    }

    /// A formula is refused past each bound with a 400 that names it, before any recursion goes deep.
    #[test]
    fn formulas_past_a_bound_are_refused() {
        for text in deepest() {
            assert_eq!(bound(&text), None, "{text}");
        }
        let depth = MAX_FORMULA_DEPTH;
        let nested = "too deeply nested";
        for (text, named) in [
            (format!("a+{}", "b".repeat(MAX_FORMULA_BYTES - 2)), None),
            (
                format!("a+{}", "b".repeat(MAX_FORMULA_BYTES - 1)),
                Some("1024"),
            ),
            (
                format!("{}a{}", "(".repeat(depth + 1), ")".repeat(depth + 1)),
                Some(nested),
            ),
            (format!("{}a", "-".repeat(depth)), Some(nested)),
            (vec!["a"; depth + 1].join("**"), Some(nested)),
            (format!("{}a", "not ".repeat(depth)), Some(nested)),
            (
                format!("{}a{}", "a*(".repeat(depth), ")".repeat(depth)),
                Some(nested),
            ),
            (
                vec!["a"; MAX_FORMULA_NODES.div_ceil(2) + 1].join("+"),
                Some("at most 256"),
            ),
            // The review's cases: every one aborted the process before.
            (
                format!("{}a{}", "(".repeat(552), ")".repeat(552)),
                Some("bytes"),
            ),
            (format!("{}a", "-".repeat(3001)), Some("bytes")),
            (vec!["a"; 3002].join("**"), Some("bytes")),
            (vec!["a"; 8077].join("+"), Some("bytes")),
            (
                format!("{}a{}", "-(".repeat(150), ")".repeat(150)),
                Some(nested),
            ),
        ] {
            match (bound(&text), named) {
                (None, None) => {}
                (Some(error), Some(named)) => assert!(error.contains(named), "{error}"),
                (found, _) => panic!("{}: {found:?}", &text[..40]),
            }
        }
        // Text over the bound is refused even where PostHog would only refuse it on a row.
        assert!(bound(&"x".repeat(MAX_FORMULA_BYTES + 1)).is_some());
    }

    /// Each deepest formula a bound allows is read, checked, computed and dropped on a 2 MiB stack, an eighth of the
    /// server's [`crate::THREAD_STACK`]; a debug build needs 512 KiB to 1 MiB.
    #[test]
    fn the_deepest_formulas_fit_a_small_stack() {
        let worker = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                for text in deepest() {
                    let formula = formula(&text);
                    let series = vec![ints(&[3, 0, -2]); 2];
                    let computed = formula.call(&series);
                    assert!(
                        computed.is_ok() != text.contains("not") || text.contains("~"),
                        "{text}"
                    );
                    drop(formula);
                }
            })
            .unwrap();
        worker.join().unwrap();
    }

    fn ints(values: &[i64]) -> Vec<Option<Num>> {
        values
            .iter()
            .map(|value| Some(Num::Int((*value).into())))
            .collect()
    }

    fn one(text: &str, series: &[i64]) -> Result<Value, String> {
        let data: Vec<Vec<Option<Num>>> = series.iter().map(|value| ints(&[*value])).collect();
        formula(text)
            .call(&data)
            .map(|values| values[0].map_or(Value::Null, Num::json))
            .map_err(|error| error.0)
    }

    #[test]
    fn arithmetic_follows_python() {
        let cases: &[(&str, &[i64], Value)] = &[
            ("A + B", &[3, 4], json!(7)),
            ("a - b * 2", &[3, 4], json!(-5)),
            ("(A + B) / 2", &[3, 4], json!(3.5)),
            ("A / B", &[6, 3], json!(2.0)),
            ("A / B", &[6, 0], json!(0)),
            ("A % B", &[0, 0], json!(0)),
            ("A % B", &[-7, 3], json!(2)),
            ("A % B", &[7, -3], json!(-2)),
            ("A % 2.5", &[-7, 0], json!(0.5)),
            ("A ** 2", &[3, 0], json!(9)),
            ("A ** -1", &[4, 0], json!(0.25)),
            ("A ** -1", &[0, 0], json!(0)),
            ("-A ** 2", &[3, 0], json!(-9)),
            ("2 ** 3 ** 2", &[0, 0], json!(512)),
            ("--A + +B", &[3, 4], json!(7)),
            ("A * 1.5", &[2, 0], json!(3.0)),
            (
                "1_000 + 0x10 + 0o10 + 0b10 + 1e1 + .5",
                &[0, 0],
                json!(1036.5),
            ),
            ("  a*100/b  # share\n", &[1, 4], json!(25.0)),
            ("(a\n + b)", &[1, 2], json!(3)),
            ("a;", &[1, 2], json!(1)),
            ("A", &[5, 0], json!(5)),
        ];
        for (text, series, expected) in cases {
            assert_eq!(one(text, series).as_ref(), Ok(expected), "{text}");
        }
    }

    #[test]
    fn refusals_name_what_posthog_names() {
        let cases: &[(&str, usize, &str)] = &[
            (
                "A + C",
                2,
                "Formula references series C, but only 2 series are defined (A, B)",
            ),
            (
                "A + B",
                1,
                "Formula references series B, but only 1 series is defined (A)",
            ),
            (
                "total + 1",
                2,
                "Formula references series TOTAL, but only 2 series are defined (A, B)",
            ),
            (
                "A // B",
                2,
                "Formulas only support arithmetic ( + - * / % ** ) between series, not FloorDiv",
            ),
            (
                "A // Z",
                2,
                "Formula references series Z, but only 2 series are defined (A, B)",
            ),
            (
                "A @ B",
                2,
                "Formulas only support arithmetic ( + - * / % ** ) between series, not MatMult",
            ),
            (
                "A | B",
                2,
                "Formulas only support arithmetic ( + - * / % ** ) between series, not BitOr",
            ),
            (
                "~A",
                2,
                "Formulas only support arithmetic ( + - * / % ** ) between series, not Invert",
            ),
            (
                "not A",
                2,
                "Formulas only support arithmetic ( + - * / % ** ) between series, not Not",
            ),
            (
                "A > B",
                2,
                "Formulas only support arithmetic between series, not Compare",
            ),
            (
                "A and B",
                2,
                "Formulas only support arithmetic between series, not BoolOp",
            ),
            (
                "A if B else 1",
                2,
                "Formulas only support arithmetic between series, not IfExp",
            ),
            (
                "'a'",
                2,
                "Formulas only support arithmetic between series, not Constant",
            ),
            (
                "True",
                2,
                "Formula references series TRUE, but only 2 series are defined (A, B)",
            ),
            (
                "2j",
                2,
                "Formulas only support arithmetic between series, not Constant",
            ),
            (
                "(A, B)",
                2,
                "Formulas only support arithmetic between series, not Tuple",
            ),
            (
                "[A]",
                2,
                "Formulas only support arithmetic between series, not List",
            ),
            (
                "A.b",
                2,
                "Formulas only support arithmetic between series, not Attribute",
            ),
            (
                "A[0]",
                2,
                "Formulas only support arithmetic between series, not Subscript",
            ),
            (
                "a = 1",
                2,
                "Formulas only support arithmetic between series, not Assign",
            ),
        ];
        for (text, letters, expected) in cases {
            let series: Vec<i64> = vec![1; *letters];
            assert_eq!(one(text, &series), Err((*expected).to_owned()), "{text}");
        }
        let called = one("sum(A)", &[1]).unwrap_err();
        assert!(called.starts_with(
            "Formulas only support arithmetic between series (like (A + B) / 2), not SUM()."
        ));
        for text in ["", "A +", "A B", "A; B", "(A", "A $ B", "012", "a\n+b"] {
            let error = one(text, &[1, 2]).unwrap_err();
            assert!(
                error.starts_with(&format!("The formula {text:?}")),
                "{text}: {error}"
            );
        }
        assert_eq!(formula("A +").call(&[vec![], vec![]]).unwrap(), vec![]);
    }

    #[test]
    fn breakdown_rows_sort_as_posthog_sorts_them() {
        let mut values = vec![
            json!("b10"),
            json!("B9"),
            json!("a"),
            json!("10"),
            json!("9"),
        ];
        values.sort_by_cached_key(natural_key);
        assert_eq!(
            values,
            vec![
                json!("9"),
                json!("10"),
                json!("a"),
                json!("B9"),
                json!("b10")
            ]
        );
        assert_eq!(py_repr(&json!(["it's", "a\\b"])), "[\"it's\", 'a\\\\b']");
    }
}
