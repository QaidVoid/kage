use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use stav::ast::Item;
use stav::{NodeKind as N, SyntaxElement, SyntaxNode, TokenKind as T};

use super::Role;

pub(super) const FILE_BYTES: usize = 8192;
pub(super) const TOTAL_BYTES: usize = 32768;
pub(super) const FILES: usize = 20;
pub(super) const TOKENS: usize = 4096;
pub(super) const CHAIN: usize = 4;
const EDGES: usize = 8;
pub(super) const DEPTH: usize = 24;

pub(super) type Problem = (&'static str, usize);

pub(super) struct Import {
    pub(super) path: PathBuf,
    pub(super) offset: usize,
}

/// Bound work before asking the parser to build a tree. The Stav parser also
/// bounds tree depth independently, including unparenthesized operator chains.
fn preflight(text: &str, tokens: &mut usize, extension: bool) -> Result<(), Problem> {
    let lexed = stav::lex(text);
    if let Some(first) = lexed.diagnostics.first() {
        return Err((first.code, first.span.start));
    }
    let mut depth = 0usize;
    for token in lexed.tokens.iter().filter(|t| !t.kind.is_trivia()) {
        let offset = token.span.start;
        *tokens += 1;
        if *tokens > TOKENS {
            return Err(("token-limit", offset));
        }
        match token.kind {
            T::LParen | T::LBrace | T::LBracket | T::InterpStart => {
                depth += 1;
                if depth > DEPTH {
                    return Err(("nesting-limit", offset));
                }
            }
            T::RParen | T::RBrace | T::RBracket | T::InterpEnd => {
                depth = depth.saturating_sub(1);
            }
            T::Path => return Err(("path-literal", offset)),
            T::TypeIdent if !extension && token.text(text) == "FnName" => {
                return Err(("handler-role", offset));
            }
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn imports(
    role: Role<'_>,
    is_entry: bool,
    name: &Path,
    text: &str,
    tokens: &mut usize,
    project_group: &mut Result<bool, usize>,
) -> Result<Vec<Import>, Problem> {
    preflight(text, tokens, role.extension())?;
    let parsed = stav::parse(text);
    if let Some(error) = parsed.diagnostics.first() {
        return Err((error.code, error.span.start));
    }
    check_body(parsed.tree.root(), !role.imports())?;
    if role == Role::Project {
        *project_group = super::settings::session_group::inspect(parsed.file());
    }

    let mut imports = Vec::new();
    let mut aliases = BTreeSet::new();
    for item in parsed.file().items() {
        match item {
            Item::Import(import) => {
                let offset = import.syntax().span().start;
                if !role.imports() {
                    return Err(("imports-denied", offset));
                }
                let alias = import.alias().ok_or(("invalid-import", offset))?.text();
                if !aliases.insert(alias) {
                    return Err(("duplicate-import-alias", offset));
                }
                if imports.len() == EDGES {
                    return Err(("import-limit", offset));
                }
                let spelled = import
                    .path()
                    .and_then(stav::ast::Str::value)
                    .ok_or(("invalid-import", offset))?;
                let path = resolve(name, &spelled).map_err(|code| (code, offset))?;
                if role.extension() && imports.iter().any(|edge: &Import| edge.path == path) {
                    return Err(("duplicate-module-alias", offset));
                }
                imports.push(Import { path, offset });
            }
            Item::Fn(f) if is_entry => return Err(("entry-function", f.syntax().span().start)),
            _ => {}
        }
    }
    Ok(imports)
}

fn check_body(root: SyntaxNode<'_>, data: bool) -> Result<(), Problem> {
    let mut pending = vec![root];
    while let Some(node) = pending.pop() {
        let offset = node.span().start;
        match node.kind() {
            N::Include | N::PartExpr => return Err(("include-denied", offset)),
            N::Import if data => return Err(("imports-denied", offset)),
            N::File
            | N::Body
            | N::Attr
            | N::AttrPath
            | N::Block
            | N::Literal
            | N::Str
            | N::Name
            | N::Symbol
            | N::List
            | N::Map
            | N::MapEntry
            | N::StructLit
            | N::Paren => {}
            N::UnaryExpr if data && negative_number(node) => {}
            _ if data => return Err(("data-only", offset)),
            _ => {}
        }
        pending.extend(node.children());
    }
    Ok(())
}

fn negative_number(node: SyntaxNode<'_>) -> bool {
    node.children_with_tokens()
        .any(|e| matches!(e, SyntaxElement::Token(t) if t.kind() == T::Minus))
        && node.children().any(|child| {
            child.kind() == N::Literal
                && child.children_with_tokens().any(|e| {
                    matches!(e, SyntaxElement::Token(t) if matches!(t.kind(), T::Int | T::Float))
                })
        })
}

pub(super) fn name_component(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && !name.contains(['/', '\\', ':'])
        && !name.chars().any(char::is_control)
}

/// Mirror Stav's slash-relative resolution, then apply the narrower module tree.
fn resolve(from: &Path, import: &str) -> Result<PathBuf, &'static str> {
    const OUTSIDE: &str = "import-outside-modules";
    if !import.starts_with("./") && !import.starts_with("../") {
        return Err(OUTSIDE);
    }
    let leaf = import
        .rsplit('/')
        .next()
        .and_then(|leaf| Path::new(leaf).extension());
    if leaf.is_none_or(|extension| extension != "stav") {
        return Err("import-extension");
    }
    let mut path = from.parent().ok_or(OUTSIDE)?.to_path_buf();
    for part in import.split('/') {
        match part {
            "." | "" => (),
            ".." if path.pop() => (),
            ".." => return Err(OUTSIDE),
            component if name_component(component) => path.push(component),
            _ => return Err(OUTSIDE),
        }
    }
    if path.starts_with("modules") {
        Ok(path)
    } else {
        Err(OUTSIDE)
    }
}

pub(super) fn check_schema(schema: &str, extension: bool) -> Result<(), Problem> {
    if schema.len() > FILE_BYTES {
        return Err(("schema-limit", 0));
    }
    preflight(schema, &mut 0, extension)?;
    let parsed = stav::parse(schema);
    if let Some(error) = parsed.diagnostics.first() {
        return Err((error.code, error.span.start));
    }
    let mut has_root = false;
    for item in parsed.file().items() {
        match item {
            Item::Struct(decl) if decl.name().is_some_and(|name| name.text() == "Root") => {
                if has_root {
                    return Err(("schema-root", decl.syntax().span().start));
                }
                has_root = true;
            }
            Item::Struct(_) | Item::Type(_) => {}
            _ => return Err(("schema-declaration", item.syntax().span().start)),
        }
    }
    if !has_root {
        return Err(("schema-root", 0));
    }
    check_body(parsed.tree.root(), false)
}
