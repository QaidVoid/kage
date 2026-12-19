use std::fmt::Write;

use super::{Data, Error, Fields, syntax};

pub(super) fn document(fields: &Fields) -> Result<String, Error> {
    render(fields, false)
}

/// Authored documents may include explicitly empty binding maps and
/// empty sections. The managed edit grammar still rejects empty objects.
pub(in crate::typed_input) fn authored(fields: &Fields) -> Result<String, Error> {
    render(fields, true)
}

fn render(fields: &Fields, authored: bool) -> Result<String, Error> {
    let mut text = String::new();
    for (key, value) in sorted(fields)? {
        if !key.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
            return Err(Error::Managed);
        }
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(key);
        text.push_str(" = ");
        literal(&mut text, value, 0, authored)?;
    }
    Ok(text)
}

pub(super) fn size(value: &Data) -> Result<usize, Error> {
    let mut text = String::new();
    literal(&mut text, value, 0, false)?;
    Ok(text.len())
}

fn sorted(fields: &Fields) -> Result<Vec<(&String, &Data)>, Error> {
    if fields.len() > syntax::TOKENS {
        return Err(Error::Managed);
    }
    let mut pairs: Vec<_> = fields.iter().collect();
    pairs.sort_unstable_by_key(|(key, _)| *key);
    Ok(pairs)
}

fn string(text: &mut String, value: &str) -> Result<(), Error> {
    text.push('"');
    for c in value.chars() {
        match c {
            '\\' => text.push_str("\\\\"),
            '"' => text.push_str("\\\""),
            '#' => text.push_str("\\#"),
            '\n' => text.push_str("\\n"),
            '\r' => text.push_str("\\r"),
            '\t' => text.push_str("\\t"),
            c if c.is_control() => {
                write!(text, "\\u{{{:x}}}", u32::from(c)).map_err(|_| Error::Managed)?;
            }
            _ => text.push(c),
        }
        if text.len() > syntax::FILE_BYTES {
            return Err(Error::Managed);
        }
    }
    text.push('"');
    Ok(())
}

fn literal(text: &mut String, value: &Data, depth: usize, authored: bool) -> Result<(), Error> {
    if depth > syntax::DEPTH || text.len() > syntax::FILE_BYTES {
        return Err(Error::Managed);
    }
    match value {
        Data::Bool(v) => text.push_str(if *v { "true" } else { "false" }),
        Data::Number(n) => text.push_str(&n.to_string()),
        Data::String(s) if authored || s != "<redacted>" => string(text, s)?,
        Data::Array(items) => {
            text.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    text.push_str(", ");
                }
                literal(text, item, depth + 1, authored)?;
            }
            text.push(']');
        }
        Data::Object(fields) if authored && fields.is_empty() => text.push_str("{}"),
        Data::Object(fields) if !fields.is_empty() => {
            text.push_str("{ ");
            for (i, (key, item)) in sorted(fields)?.into_iter().enumerate() {
                if key.is_empty() {
                    return Err(Error::Managed);
                }
                if i > 0 {
                    text.push_str(", ");
                }
                string(text, key)?;
                text.push_str(" = ");
                literal(text, item, depth + 1, authored)?;
            }
            text.push_str(" }");
        }
        _ => return Err(Error::Managed),
    }
    if text.len() > syntax::FILE_BYTES {
        return Err(Error::Managed);
    }
    Ok(())
}
