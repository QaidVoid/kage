//! Stav values and how they are written.

use std::fmt::Write as _;

/// The longest line a value is kept on when it can be split.
const WIDTH: usize = 100;

/// Spaces per level of nesting.
pub(super) const INDENT: usize = 4;

/// A Stav value. Structs and variants name their type, so a value can be
/// compared with the declarations.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Literal {
    /// The absence of an optional value.
    None,
    /// A `Bool`.
    Bool(bool),
    /// An `Int`.
    Int(i64),
    /// A finite `Float`.
    Float(f64),
    /// A `Str`.
    Text(String),
    /// A `List`.
    List(Vec<Literal>),
    /// A `Map` with string keys.
    Map(Vec<(String, Literal)>),
    /// A struct.
    Struct(Record),
    /// The named variant of a sum type, with its payload.
    Variant(&'static str, Record),
}

/// The fields of a struct or of a variant's payload.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Record {
    /// The struct or the sum type.
    pub(super) ty: &'static str,
    /// Every field, in declaration order.
    pub(super) fields: Vec<(&'static str, Literal)>,
}

impl Record {
    fn inline(&self) -> String {
        let fields = self.fields.iter();
        joined(fields.map(|(name, value)| format!("{name} = {}", value.inline())))
    }
}

impl Literal {
    /// The value as Stav source. `indent` is the indentation of the line
    /// it starts on, and `column` the place on that line. A collection or
    /// struct that would pass [`WIDTH`] takes one line per item.
    pub(super) fn render(&self, indent: usize, column: usize) -> String {
        let line = self.inline();
        if column + line.len() <= WIDTH {
            return line;
        }
        let (mut out, items, close): (String, Vec<(String, &Literal)>, char) = match self {
            Self::List(items) => (
                "[".to_owned(),
                items.iter().map(|item| (String::new(), item)).collect(),
                ']',
            ),
            Self::Map(entries) => (
                "{".to_owned(),
                entries
                    .iter()
                    .map(|(key, value)| (format!("{} = ", quoted(key)), value))
                    .collect(),
                '}',
            ),
            Self::Struct(record) => (
                format!("{} {{", record.ty),
                record
                    .fields
                    .iter()
                    .map(|(name, value)| (format!("{name} = "), value))
                    .collect(),
                '}',
            ),
            _ => return line,
        };
        if items.is_empty() {
            return line;
        }
        let inner = indent + INDENT;
        for (label, item) in items {
            let value = item.render(inner, inner + label.len());
            let _ = write!(out, "\n{:inner$}{label}{value}", "");
        }
        let _ = write!(out, "\n{:indent$}{close}", "");
        out
    }

    fn inline(&self) -> String {
        match self {
            Self::None => "none".to_owned(),
            Self::Bool(value) => value.to_string(),
            Self::Int(value) => value.to_string(),
            Self::Float(value) => format!("{value:?}"),
            Self::Text(value) => quoted(value),
            Self::List(items) => format!("[{}]", joined(items.iter().map(Self::inline))),
            Self::Map(entries) if entries.is_empty() => "{}".to_owned(),
            Self::Map(entries) => {
                let entries = entries.iter();
                let entries =
                    entries.map(|(key, value)| format!("{} = {}", quoted(key), value.inline()));
                format!("{{ {} }}", joined(entries))
            }
            Self::Struct(record) if record.fields.is_empty() => format!("{} {{}}", record.ty),
            Self::Struct(record) => format!("{} {{ {} }}", record.ty, record.inline()),
            Self::Variant(name, record) if record.fields.is_empty() => (*name).to_owned(),
            Self::Variant(name, record) => format!("{name}({})", record.inline()),
        }
    }
}

fn joined(items: impl Iterator<Item = String>) -> String {
    items.collect::<Vec<_>>().join(", ")
}

/// `text` as an ASCII Stav string literal without interpolation.
pub(super) fn quoted(text: &str) -> String {
    let mut out = String::from("\"");
    for (at, c) in text.char_indices() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '#' if text[at + 1..].starts_with('{') => out.push_str("\\#"),
            ' '..='~' => out.push(c),
            _ => {
                let _ = write!(out, "\\u{{{:x}}}", u32::from(c));
            }
        }
    }
    out.push('"');
    out
}
