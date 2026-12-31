//! Files kage writes as plain Stav data, checked against a schema.

use std::collections::BTreeMap;
use std::io::{ErrorKind, Read as _};
use std::path::Path;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value as Json};
use stav::{
    Checked, Diagnostics, Edition, Host, ImportRoot, Limits, MemoryLoader, RootSpec, SchemaField,
    SchemaIndex, Severity, Source, Value,
};

const ENTRY: &str = "/data/data.stav";

/// Reads `text` as the struct `Root` that `schema` declares.
///
/// # Errors
///
/// The text does not fit the schema, or it imports another file.
pub fn read<T: DeserializeOwned>(schema: &str, text: &str) -> Result<T, String> {
    read_root(schema, "Root", text)
}

/// [`read`] for a schema whose root is the struct `root`.
pub(crate) fn read_root<T: DeserializeOwned>(
    schema: &str,
    root: &str,
    text: &str,
) -> Result<T, String> {
    let checked = check(schema, root, text)?;
    let evaluated = checked
        .eval(&Limits::default())
        .map_err(|errors| describe(&errors))?;
    serde_json::from_value(json(evaluated.value())).map_err(|error| error.to_string())
}

/// Replaces the text of the file at `path` with what `change` makes of
/// it, under a lock that every writer of the file shares. A missing file
/// is an empty text, and an unchanged text writes nothing. Only the
/// owner can read the file afterwards.
///
/// # Errors
///
/// The file cannot be locked, read or written, or `change` fails.
pub fn update<T>(
    path: &Path,
    change: impl FnOnce(&str) -> Result<(String, T), String>,
) -> Result<T, String> {
    crate::config::edit::update(path, |text| {
        change(text).map_err(crate::error::Error::ConfigWrite)
    })
    .map_err(|error| error.to_string())
}

/// The text of `value` as the struct `Root` that `schema` declares.
///
/// # Errors
///
/// The value does not fit the schema.
pub fn render<T: Serialize>(schema: &str, value: &T) -> Result<String, String> {
    render_root(schema, "Root", value)
}

/// The text of the file at `path`, which holds secrets, or `None` when
/// there is no such file.
///
/// # Errors
///
/// The file cannot be read, or other users can read or write it. The
/// error names the command that fixes that.
pub fn read_private(path: &Path) -> Result<Option<String>, String> {
    let failed = |error: std::io::Error| format!("{}: {error}", path.display());
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(failed(error)),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if file.metadata().map_err(failed)?.permissions().mode() & 0o077 != 0 {
            return Err(format!(
                "other users can read or change {0}. Run `chmod 600 {0}`",
                path.display()
            ));
        }
    }
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(failed)?;
    Ok(Some(text))
}

/// [`render`] for a schema whose root is the struct `root`.
pub(crate) fn render_root<T: Serialize>(
    schema: &str,
    root: &str,
    value: &T,
) -> Result<String, String> {
    let Json::Object(fields) = serde_json::to_value(value).map_err(|error| error.to_string())?
    else {
        return Err("a Stav file holds a struct".to_owned());
    };
    let checked = check(schema, root, "")?;
    let value = Converter(checked.schema()).structure(root, &fields)?;
    checked
        .render_stav_source(Path::new(ENTRY), &value, &Limits::default(), Edition::FIRST)
        .map_err(|error| error.to_string())
}

fn check(schema: &str, root: &str, text: &str) -> Result<Checked, String> {
    let mut host = Host::new(MemoryLoader::new().with_file(ENTRY, text));
    host.prelude.push(Source::new("kage-data", schema));
    let entry = Path::new(ENTRY).to_owned();
    let roots = vec![ImportRoot::new("/data")];
    stav::check(&host, &RootSpec::new(root, vec![entry], roots)).map_err(|errors| describe(&errors))
}

/// The first error of `errors` with its line and column. The text there
/// is left out because it can hold a secret.
fn describe(errors: &Diagnostics) -> String {
    let Some(entry) = errors
        .iter()
        .find(|entry| entry.diagnostic.severity == Severity::Error)
    else {
        return "the file is not valid".to_owned();
    };
    let message = &entry.diagnostic.message;
    let source = entry.file.and_then(|file| errors.source(file));
    match source {
        Some(source) => {
            let (line, column) = line_column(source, entry.diagnostic.span.start);
            format!("line {line}, column {column}: {message}")
        }
        None => message.clone(),
    }
}

/// The line and column of byte `offset` of `text`, both from one.
pub(crate) fn line_column(text: &str, offset: usize) -> (usize, usize) {
    let before = text.get(..offset).unwrap_or(text);
    let line = before.matches('\n').count() + 1;
    let column = before.chars().rev().take_while(|c| *c != '\n').count() + 1;
    (line, column)
}

/// `value` as JSON. A field that is not set is left out.
#[must_use]
pub fn json(value: &Value) -> Json {
    match value {
        Value::Bool(v) => (*v).into(),
        Value::Str(v) => v.as_str().into(),
        Value::Int(v) => (*v).into(),
        Value::Float(v) => (*v).into(),
        Value::List(items) => items.iter().map(json).collect(),
        Value::Map(entries) => entries
            .iter()
            .map(|(key, value)| (key.clone(), json(value)))
            .collect::<Map<_, _>>()
            .into(),
        Value::Struct { fields, .. } => fields
            .iter()
            .filter(|(_, value)| *value != Value::None)
            .map(|(key, value)| (key.clone(), json(value)))
            .collect::<BTreeMap<_, _>>()
            .into_iter()
            .collect::<Map<_, _>>()
            .into(),
        _ => Json::Null,
    }
}

/// Turns JSON into the values a schema declares.
pub(crate) struct Converter(pub(crate) SchemaIndex);

impl Converter {
    /// The struct `name` holding `table`.
    pub(crate) fn structure(
        &self,
        name: &str,
        table: &Map<String, Json>,
    ) -> std::result::Result<Value, String> {
        self.fields(name, table, "")
    }

    fn fields(
        &self,
        name: &str,
        table: &Map<String, Json>,
        at: &str,
    ) -> std::result::Result<Value, String> {
        let declared: &[SchemaField] = self
            .0
            .structs
            .iter()
            .find(|decl| decl.name == name)
            .map_or(&[], |decl| &decl.fields);
        let place = |key: &str| {
            if at.is_empty() {
                key.to_owned()
            } else {
                format!("{at}.{key}")
            }
        };
        if let Some(key) = table
            .keys()
            .find(|key| !declared.iter().any(|field| field.name == **key))
        {
            return Err(format!("kage has no setting `{}`", place(key)));
        }
        let fields = declared
            .iter()
            .filter_map(|field| Some((field, table.get(&field.name)?)))
            .map(|(field, value)| {
                let value = self.value(field.ty.trim(), value, &place(&field.name))?;
                Ok((field.name.clone(), value))
            })
            .collect::<std::result::Result<_, String>>()?;
        Ok(Value::Struct {
            name: name.to_owned(),
            fields,
        })
    }

    fn value(&self, ty: &str, value: &Json, at: &str) -> std::result::Result<Value, String> {
        let inner = |prefix| ty.strip_prefix(prefix)?.strip_suffix('>').map(str::trim);
        let expected = |what: &str| format!("`{at}` takes {what}");
        if let Some(ty) = inner("Option<") {
            return self.value(ty, value, at);
        }
        if let Some(ty) = inner("List<") {
            let items = value.as_array().ok_or_else(|| expected("a list"))?;
            return items
                .iter()
                .map(|item| self.value(ty, item, at))
                .collect::<std::result::Result<_, _>>()
                .map(Value::List);
        }
        if let Some((_, ty)) = inner("Map<").and_then(|ty| ty.split_once(',')) {
            let entries = value.as_object().ok_or_else(|| expected("a table"))?;
            let mut entries: Vec<(String, Value)> = entries
                .iter()
                .map(|(key, item)| {
                    let path = format!("{at}.{key}");
                    Ok((key.clone(), self.value(ty.trim(), item, &path)?))
                })
                .collect::<std::result::Result<_, String>>()?;
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            return Ok(Value::Map(entries));
        }
        match ty {
            "Bool" => value
                .as_bool()
                .map(Value::Bool)
                .ok_or_else(|| expected("true or false")),
            "Int" => value
                .as_i64()
                .map(Value::Int)
                .ok_or_else(|| expected("an integer")),
            "Float" => value
                .as_f64()
                .map(Value::Float)
                .ok_or_else(|| expected("a number")),
            "Str" => value
                .as_str()
                .map(|text| Value::Str(text.to_owned()))
                .ok_or_else(|| expected("text")),
            name => {
                let table = value.as_object().ok_or_else(|| expected("a table"))?;
                self.fields(name, table, at)
            }
        }
    }
}
