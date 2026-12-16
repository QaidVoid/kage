//! Project settings never choose a session directory. Only one known
//! literal preference may be ignored. Inspect it in the fully parsed
//! data-only tree before the checker treats this field as opaque.

use stav::ast::{Expr, Item, Key, SourceFile, Stmt};

fn named(key: Option<Key<'_>>, name: &str) -> bool {
    match key {
        Some(Key::Name(token)) => token.text() == name,
        Some(Key::Str(string)) => string.value().as_deref() == Some(name),
        None => false,
    }
}

fn literal(value: Option<Expr<'_>>) -> bool {
    matches!(value, Some(Expr::Str(s)) if matches!(s.value().as_deref(), Some("cwd" | "repo")))
}

fn group_map(value: Option<Expr<'_>>) -> bool {
    let Some(Expr::Map(map)) = value else {
        return false;
    };
    let mut entries = map.entries();
    let Some(entry) = entries.next() else {
        return false;
    };
    entries.next().is_none() && named(entry.key(), "group") && literal(entry.value())
}

/// A second declaration, even with a different spelling, is ambiguous.
/// Block forms and any field beyond the single preference stay rejected.
pub(in crate::typed_input) fn inspect(file: SourceFile<'_>) -> Result<bool, usize> {
    let mut seen = false;
    for item in file.items() {
        let offset = item.syntax().span().start;
        match item {
            Item::Stmt(Stmt::Attr(attr)) => {
                let mut keys = attr.path().ok_or(offset)?.keys();
                if !named(keys.next(), "sessions") {
                    continue;
                }
                let valid = match keys.next() {
                    None => group_map(attr.value()),
                    key => named(key, "group") && keys.next().is_none() && literal(attr.value()),
                };
                if seen || !valid {
                    return Err(offset);
                }
                seen = true;
            }
            Item::Stmt(Stmt::Block(block))
                if block.kind().is_some_and(|kind| kind.text() == "sessions") =>
            {
                return Err(offset);
            }
            _ => {}
        }
    }
    Ok(seen)
}

/// The checker leaves the session field opaque. Select only independent
/// project data, never the root, which would require the opaque field.
pub(in crate::typed_input) fn safe_values(
    checked: &stav::Checked,
    limits: &stav::Limits,
) -> Result<stav::Evaluated, stav::Diagnostics> {
    let fields = ["provider", "ui", "plugins", "keybindings", "loop", "agents"]
        .map(|key| stav::AttrPath::new([key]));
    checked.eval_selected(limits, &stav::HostValues::new(), &fields)
}

#[cfg(test)]
mod tests {
    use stav::{FieldName, Host, ImportRoot, Limits, MemoryLoader, RootSpec, Source};

    use super::*;

    fn project(source: &str) -> stav::Checked {
        let mut host = Host::new(MemoryLoader::new().with_file("input/main.stav", source));
        host.prelude.push(Source::new(
            "schema",
            format!("type CommandId = Str\n{}", super::super::REPORTING_PROJECT),
        ));
        let mut spec = RootSpec::new(
            "Root",
            vec!["input/main.stav".into()],
            vec![ImportRoot::new("input")],
        );
        spec.unique_attributes = true;
        spec.opaque.push(FieldName::new("Root", "sessions"));
        stav::check(&host, &spec).unwrap()
    }

    #[test]
    fn a_literal_larger_than_the_string_limit_is_not_evaluated_as_project_data() {
        let checked = project(r#"ui = { mouse = false }, sessions.group = "repo""#);
        let visible = project(r#"ui = { theme = "repo" }"#);
        let mut limits = Limits::default();
        limits.string_bytes = 1;
        assert!(safe_values(&visible, &limits).is_err());
        assert!(safe_values(&visible, &Limits::default()).is_ok());
        let data = safe_values(&checked, &limits).unwrap();
        assert!(data.value().get("sessions").is_none());
        assert_eq!(
            data.value().get("ui").unwrap().get("mouse"),
            Some(&stav::Value::Bool(false))
        );
        let err = checked.eval(&limits).unwrap_err();
        assert!(err.iter().any(|d| d.diagnostic.code == "E0619"));
    }
}
