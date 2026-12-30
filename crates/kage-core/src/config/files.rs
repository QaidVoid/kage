//! The Stav files that hold settings.
//!
//! You write `kage.config.stav`. What kage saves for you, such as a
//! theme picked in the settings dialog, goes to `kage.managed.stav`
//! beside it and wins over your file, so kage never edits what you
//! wrote. A project has only its own `.kage/kage.config.stav`.
//!
//! Settings are JSON objects here, keyed as [`Config`] reads them.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};

use figment::Figment;
use figment::providers::Serialized;
use serde_json::{Map, Value as Json};
use stav::{
    AttrPath, Checked, Diagnostics, Edition, Evaluated, Host, ImportRoot, Limits, LoadError,
    Loader, RelPath, RootSpec, SchemaField, SchemaIndex, Severity, Source, Value,
};

use super::Config;
use crate::error::{Error, Result};

/// The name of a settings file you write.
pub const USER_FILE: &str = "kage.config.stav";

/// The name of the settings file kage writes.
pub const MANAGED_FILE: &str = "kage.managed.stav";

/// The name of the settings file kage read before settings were Stav.
pub const LEGACY_FILE: &str = "config.toml";

const SCHEMA: &str = include_str!("files/settings.stav");

const MANAGED_HEADER: &str =
    "# kage writes this file. Put your own settings in kage.config.stav.\n";

/// The largest settings file, and the largest file it imports.
const FILE_BYTES: usize = 1024 * 1024;

/// The settings of one file, with only the keys it sets.
pub type Fields = Map<String, Json>;

/// One settings file, read and checked.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Document {
    /// What the file sets.
    pub fields: Fields,
    /// The line of each setting in the file, by its dotted path.
    pub lines: BTreeMap<String, u32>,
}

/// Reads the settings file at `path`. A missing file is `None`.
///
/// # Errors
///
/// The file cannot be read, or it does not fit the settings. The error
/// names the file, line and column.
pub fn read(path: &Path) -> Result<Option<Document>> {
    if !path.exists() {
        return Ok(None);
    }
    let checked = check(path, Disk)?;
    let (fields, evaluated) = fields(path, &checked)?;
    let mut lines = BTreeMap::new();
    if let Some(source) = entry_source(&checked, path) {
        locate(&evaluated, source, &AttrPath::root(), &mut lines);
    }
    Ok(Some(Document { fields, lines }))
}

/// The settings `text` holds. It cannot import another file.
///
/// # Errors
///
/// The text does not fit the settings.
pub fn parse(text: &str) -> Result<Fields> {
    let entry = PathBuf::from("/settings").join(USER_FILE);
    let checked = check(&entry, stav::MemoryLoader::new().with_file(&entry, text))?;
    fields(&entry, &checked).map(|(fields, _)| fields)
}

fn fields(path: &Path, checked: &Checked) -> Result<(Fields, Evaluated)> {
    let evaluated = checked
        .eval(&Limits::default())
        .map_err(|errors| invalid(path, &errors))?;
    let mut fields = object(evaluated.value());
    nest(&mut fields, Shape::Native);
    Ok((fields, evaluated))
}

/// The managed file beside the settings file at `path`.
#[must_use]
pub fn managed_path(path: &Path) -> PathBuf {
    path.with_file_name(MANAGED_FILE)
}

/// Refuses to go on without the settings of an older kage: `path` does
/// not exist, but a `config.toml` beside it does.
///
/// # Errors
///
/// Names the command that converts the old file.
pub fn check_migrated(path: &Path) -> Result<()> {
    let old = path.with_file_name(LEGACY_FILE);
    if path.exists() || !old.exists() {
        return Ok(());
    }
    Err(super::config_error(format!(
        "settings moved from {} to {USER_FILE}. Run `kage config migrate` to convert them",
        old.display()
    )))
}

/// What the files of one user set, the managed file apart from the one
/// at `path`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UserFiles {
    /// What you wrote, without the settings kage removed for you.
    pub user: Document,
    /// What kage saved.
    pub managed: Document,
}

impl UserFiles {
    /// Reads the settings file at `path` and the managed file beside it.
    ///
    /// # Errors
    ///
    /// Either file does not read, or the settings are still in a
    /// `config.toml`.
    pub fn read(path: &Path) -> Result<Self> {
        check_migrated(path)?;
        let mut user = read(path)?.unwrap_or_default();
        let mut managed = read(&managed_path(path))?.unwrap_or_default();
        for path in take_masked(&mut managed.fields) {
            remove(&mut user.fields, &path);
        }
        Ok(Self { user, managed })
    }

    /// What both files set together.
    #[must_use]
    pub fn settings(self) -> Fields {
        let mut fields = self.user.fields;
        overlay(&mut fields, &self.managed.fields);
        fields
    }

    /// Both files over the defaults.
    pub(super) fn figment(self) -> Figment {
        Figment::from(Serialized::defaults(Config::default()))
            .merge(Serialized::defaults(self.user.fields))
            .merge(Serialized::defaults(self.managed.fields))
    }
}

/// The settings of one user while kage changes them. Every change goes
/// to the managed file.
#[derive(Debug)]
pub struct Edits {
    user: Fields,
    managed: Fields,
    masked: BTreeSet<Vec<String>>,
}

impl Edits {
    /// The setting at `keys`, as the two files together have it.
    #[must_use]
    pub fn current(&self, keys: &[&str]) -> Option<Json> {
        let mut fields = self.visible_user();
        overlay(&mut fields, &self.managed);
        let (first, rest) = keys.split_first()?;
        rest.iter()
            .try_fold(fields.get(*first)?, |at, key| at.get(*key))
            .cloned()
    }

    /// The settings the two files produce, not yet validated.
    ///
    /// # Errors
    ///
    /// A value does not fit its setting.
    pub fn config(&self) -> Result<Config> {
        Ok(Figment::from(Serialized::defaults(Config::default()))
            .merge(Serialized::defaults(self.visible_user()))
            .merge(Serialized::defaults(&self.managed))
            .extract()?)
    }

    /// Sets the entry at `keys` to `value` as a whole, or removes it
    /// when `value` is `None`.
    ///
    /// # Errors
    ///
    /// `keys` is empty.
    pub fn set(&mut self, keys: &[&str], value: Option<&Json>) -> Result<()> {
        let path: Vec<String> = keys.iter().map(|key| (*key).to_owned()).collect();
        let Some((last, parents)) = path.split_last() else {
            return Err(Error::ConfigWrite("no setting to change".to_owned()));
        };
        remove(&mut self.managed, &path);
        self.masked.retain(|masked| !masked.starts_with(&path));
        let value = value.map(without_null);
        let written = get(&self.visible_user(), &path).cloned();
        if written == value {
            return Ok(());
        }
        if written.is_some_and(|written| value.is_none() || written.is_object()) {
            self.masked.insert(path.clone());
        }
        let Some(value) = value else {
            return Ok(());
        };
        let mut at = &mut self.managed;
        for key in parents {
            let entry = at
                .entry(key.clone())
                .or_insert_with(|| Json::Object(Map::new()));
            if !entry.is_object() {
                *entry = Json::Object(Map::new());
            }
            let Some(next) = entry.as_object_mut() else {
                return Err(Error::ConfigWrite(format!("`{key}` holds no settings")));
            };
            at = next;
        }
        at.insert(last.clone(), value);
        Ok(())
    }

    fn visible_user(&self) -> Fields {
        let mut fields = self.user.clone();
        for path in &self.masked {
            remove(&mut fields, path);
        }
        fields
    }

    fn render(self) -> Result<String> {
        let mut fields = self.managed;
        if !self.masked.is_empty() {
            fields.insert("masked".to_owned(), serde_json::to_value(self.masked)?);
        }
        if fields.is_empty() {
            return Ok(String::new());
        }
        render(&fields).map(|text| format!("{MANAGED_HEADER}{text}"))
    }
}

/// Changes the settings of the user whose file is at `path`, and writes
/// the managed file beside it unless `change` fails. The lock of that
/// file is held throughout, so two changes at once both survive.
///
/// # Errors
///
/// The files do not read, `change` fails, or the result cannot be
/// written or is not a valid settings file.
pub fn edit<T>(path: &Path, change: impl FnOnce(&mut Edits) -> Result<T>) -> Result<T> {
    check_migrated(path)?;
    let managed = managed_path(path);
    super::edit::update(&managed, |_| {
        let user = read(path)?.unwrap_or_default().fields;
        let mut fields = read(&managed)?.unwrap_or_default().fields;
        let mut edits = Edits {
            user,
            masked: take_masked(&mut fields),
            managed: fields,
        };
        let output = change(&mut edits)?;
        edits.config()?;
        Ok((edits.render()?, output))
    })
}

/// The text of a settings file that sets `fields`.
///
/// # Errors
///
/// `fields` holds a setting kage does not know, or a value of the wrong
/// type.
pub fn render(fields: &Fields) -> Result<String> {
    let mut fields = object_without_null(fields);
    nest(&mut fields, Shape::File);
    let entry = PathBuf::from("/settings").join(USER_FILE);
    let loader = stav::MemoryLoader::new().with_file(&entry, "");
    let checked = check(&entry, loader)?;
    let value = Converter(checked.schema())
        .structure("Root", &fields, "")
        .map_err(Error::ConfigWrite)?;
    checked
        .render_stav_source(&entry, &value, &Limits::default(), Edition::FIRST)
        .map_err(|error| Error::ConfigWrite(error.to_string()))
}

fn check(path: &Path, loader: impl Loader + 'static) -> Result<Checked> {
    let root = path.parent().unwrap_or(Path::new("."));
    let mut host = Host::new(loader);
    host.prelude.push(Source::new("kage-settings", SCHEMA));
    let spec = RootSpec::new("Root", vec![path.to_owned()], vec![ImportRoot::new(root)]);
    stav::check(&host, &spec).map_err(|errors| invalid(path, &errors))
}

/// The first error of `errors`, with its place. The rest of the line is
/// left out because it can hold a secret.
fn invalid(path: &Path, errors: &Diagnostics) -> Error {
    let first = errors
        .iter()
        .find(|entry| entry.diagnostic.severity == Severity::Error);
    let Some(entry) = first else {
        return super::config_error(format!("{}: {errors}", path.display()));
    };
    let place = entry.file.and_then(|file| {
        let (line, column) = line_column(errors.source(file)?, entry.diagnostic.span.start);
        Some(format!("{}:{line}:{column}", errors.file_name(file)?))
    });
    let place = place.unwrap_or_else(|| path.display().to_string());
    let help = entry.diagnostic.help.as_deref().unwrap_or_default();
    let separator = if help.is_empty() { "" } else { ". " };
    super::config_error(format!(
        "{place}: {}{separator}{help}",
        entry.diagnostic.message
    ))
}

fn line_column(text: &str, offset: usize) -> (usize, usize) {
    let before = text.get(..offset).unwrap_or(text);
    let line = before.matches('\n').count() + 1;
    let column = before.chars().rev().take_while(|c| *c != '\n').count() + 1;
    (line, column)
}

/// Reads settings files and what they import from their own directory.
struct Disk;

impl Loader for Disk {
    fn std_module(&self, _: &str) -> Option<Cow<'static, str>> {
        None
    }

    fn read(&self, root: &ImportRoot, rel: &RelPath) -> std::result::Result<String, LoadError> {
        let failed = |error: std::io::Error| match error.kind() {
            std::io::ErrorKind::NotFound => LoadError::NotFound,
            _ => LoadError::Other(error.to_string()),
        };
        let file = std::fs::File::open(root.path().join(rel.to_path())).map_err(failed)?;
        if !file.metadata().map_err(failed)?.is_file() {
            return Err(LoadError::NotAFile);
        }
        let mut text = String::new();
        let read = file.take(FILE_BYTES as u64 + 1).read_to_string(&mut text);
        if read.map_err(failed)? > FILE_BYTES {
            return Err(LoadError::TooLarge);
        }
        Ok(text)
    }
}

/// Which spelling of the open-ended tables an object has.
#[derive(Clone, Copy)]
enum Shape {
    /// `providers.<id>` and `tools.<name>`, as [`Config`] reads them.
    Native,
    /// `providers.overrides.<id>` and `tools.other.<name>`, as a file
    /// writes them, because a Stav struct has a fixed set of fields.
    File,
}

/// The tables whose other keys a file writes under a field of their own,
/// with the keys that stay.
const OPEN_TABLES: [(&str, &str, &[&str]); 2] = [
    ("providers", "overrides", &["custom"]),
    (
        "tools",
        "other",
        &[
            "rename",
            "read",
            "edit",
            "grep",
            "find",
            "ls",
            "shell",
            "web_fetch",
            "web_search",
            "generate_image",
            "edit_image",
            "generate_music",
            "generate_speech",
        ],
    ),
];

/// Rewrite the open-ended tables of `fields` to `shape`.
fn nest(fields: &mut Fields, shape: Shape) {
    for (section, field, own) in OPEN_TABLES {
        let Some(Json::Object(table)) = fields.get_mut(section) else {
            continue;
        };
        match shape {
            Shape::Native => {
                if let Some(Json::Object(entries)) = table.remove(field) {
                    for (key, value) in entries {
                        table.entry(key).or_insert(value);
                    }
                }
            }
            Shape::File => {
                let (kept, open): (Fields, Fields) = std::mem::take(table)
                    .into_iter()
                    .partition(|(key, _)| own.contains(&key.as_str()));
                *table = kept;
                if !open.is_empty() {
                    table.insert(field.to_owned(), Json::Object(open));
                }
            }
        }
    }
}

/// The paths of the settings kage removed from the user's file.
fn take_masked(fields: &mut Fields) -> BTreeSet<Vec<String>> {
    fields
        .remove("masked")
        .and_then(|paths| serde_json::from_value(paths).ok())
        .unwrap_or_default()
}

fn get<'a>(fields: &'a Fields, path: &[String]) -> Option<&'a Json> {
    let (first, rest) = path.split_first()?;
    rest.iter()
        .try_fold(fields.get(first)?, |at, key| at.get(key))
}

/// Remove the entry at `path`, and the tables that leaves empty.
fn remove(fields: &mut Fields, path: &[String]) {
    match path {
        [] => {}
        [key] => {
            fields.remove(key);
        }
        [key, rest @ ..] => {
            if let Some(Json::Object(table)) = fields.get_mut(key) {
                remove(table, rest);
                if table.is_empty() {
                    fields.remove(key);
                }
            }
        }
    }
}

fn overlay(fields: &mut Fields, over: &Fields) {
    for (key, value) in over {
        match (fields.get_mut(key), value) {
            (Some(Json::Object(table)), Json::Object(over)) => overlay(table, over),
            _ => {
                fields.insert(key.clone(), value.clone());
            }
        }
    }
}

fn without_null(value: &Json) -> Json {
    match value {
        Json::Object(table) => object_without_null(table).into(),
        Json::Array(items) => items.iter().map(without_null).collect(),
        value => value.clone(),
    }
}

fn object_without_null(table: &Fields) -> Fields {
    table
        .iter()
        .filter(|(_, value)| !value.is_null())
        .map(|(key, value)| (key.clone(), without_null(value)))
        .collect()
}

/// The settings a checked value holds, without the fields left out.
fn object(value: &Value) -> Fields {
    match json(value) {
        Json::Object(fields) => fields,
        _ => Fields::new(),
    }
}

fn json(value: &Value) -> Json {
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

fn entry_source<'a>(checked: &'a Checked, path: &Path) -> Option<(stav::FileId, &'a str)> {
    let (file, _) = checked
        .files()
        .find(|(file, _)| checked.path(*file).as_deref() == Some(path))?;
    Some((file, checked.source(file)?))
}

/// Record the line of every setting below `at` that `source` sets.
fn locate(
    evaluated: &Evaluated,
    source: (stav::FileId, &str),
    at: &AttrPath,
    lines: &mut BTreeMap<String, u32>,
) {
    let (file, text) = source;
    let Ok(value) = evaluated.value_at(at) else {
        return;
    };
    let entries: Vec<String> = match value {
        Value::Struct { fields, .. } | Value::Map(fields) => fields
            .iter()
            .filter(|(_, value)| *value != Value::None)
            .map(|(key, _)| key.clone())
            .collect(),
        _ => Vec::new(),
    };
    for key in entries {
        let path = at.join(key);
        let spans = evaluated.spans(&path);
        if let Some(span) = spans.iter().rev().find(|span| span.file == file) {
            let (line, _) = line_column(text, span.span.start);
            lines.insert(
                native_path(path.keys()),
                u32::try_from(line).unwrap_or(u32::MAX),
            );
        }
        locate(evaluated, source, &path, lines);
    }
}

/// The dotted path [`Config`] has for the path `keys` of a file.
fn native_path(keys: &[String]) -> String {
    let mut keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    let nested = |(section, field, _): &(&str, &str, _)| keys.starts_with(&[*section, *field]);
    if OPEN_TABLES.iter().any(nested) {
        keys.remove(1);
    }
    keys.join(".")
}

/// Turns JSON settings into the values the settings schema declares.
struct Converter(SchemaIndex);

impl Converter {
    fn structure(
        &self,
        name: &str,
        table: &Fields,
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
                self.structure(name, table, at)
            }
        }
    }
}

#[cfg(test)]
mod tests;
