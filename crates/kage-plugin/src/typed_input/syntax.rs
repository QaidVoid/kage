use std::collections::{BTreeMap, BTreeSet};
use std::num::IntErrorKind;
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;

use stav::ast::{self, Expr, Item};
use stav::{NodeKind as N, SyntaxElement, SyntaxNode, TokenKind as T};

#[cfg(target_os = "linux")]
use super::Role;

#[cfg(target_os = "linux")]
pub(super) const FILE_BYTES: usize = 8192;
#[cfg(target_os = "linux")]
pub(super) const TOTAL_BYTES: usize = 32768;
#[cfg(target_os = "linux")]
pub(super) const FILES: usize = 20;
pub(super) const TOKENS: usize = 4096;
#[cfg(target_os = "linux")]
pub(super) const CHAIN: usize = 4;
#[cfg(target_os = "linux")]
const EDGES: usize = 8;
pub(super) const DEPTH: usize = 24;

pub(super) type Problem = (&'static str, usize);

#[cfg(target_os = "linux")]
pub(super) struct Import {
    pub(super) path: PathBuf,
    pub(super) offset: usize,
}

/// Bound work before asking the parser to build a tree. The Stav parser also
/// bounds tree depth independently, including unparenthesized operator chains.
fn preflight(text: &str, mut tokens: Option<&mut usize>, extension: bool) -> Result<(), Problem> {
    let lexed = stav::lex(text);
    if let Some(first) = lexed.diagnostics.first() {
        return Err((first.code, first.span.start));
    }
    let mut depth = 0usize;
    for token in lexed.tokens.iter().filter(|t| !t.kind.is_trivia()) {
        let offset = token.span.start;
        if let Some(count) = tokens.as_deref_mut() {
            *count += 1;
            if *count > TOKENS {
                return Err(("token-limit", offset));
            }
        }
        match token.kind {
            T::LParen | T::LBrace | T::LBracket | T::InterpStart => {
                depth += 1;
                if tokens.is_some() && depth > DEPTH {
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

#[cfg(target_os = "linux")]
pub(super) fn imports(
    role: Role<'_>,
    is_entry: bool,
    name: &Path,
    text: &str,
    tokens: &mut usize,
    project_group: &mut Result<bool, usize>,
) -> Result<Vec<Import>, Problem> {
    preflight(text, Some(tokens), role.extension())?;
    let parsed = stav::parse(text);
    if let Some(error) = parsed.diagnostics.first() {
        return Err((error.code, error.span.start));
    }
    check_body(parsed.tree.root(), !role.imports(), None)?;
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

struct DataSchema<'a> {
    structs: BTreeMap<&'a str, ast::StructDecl<'a>>,
    owners: BTreeMap<&'a str, BTreeSet<&'a str>>,
}

impl<'a> DataSchema<'a> {
    fn new(file: ast::SourceFile<'a>) -> Self {
        let mut structs = BTreeMap::new();
        let mut owners: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
        for item in file.items() {
            match item {
                Item::Struct(decl) => {
                    if let Some(name) = decl.name() {
                        structs.insert(name.text(), decl);
                    }
                }
                Item::Type(decl) => {
                    if let Some(owner) = decl.name() {
                        for name in decl.variants().filter_map(ast::Variant::name) {
                            owners.entry(name.text()).or_default().insert(owner.text());
                        }
                    }
                }
                _ => {}
            }
        }
        Self { structs, owners }
    }

    fn block_target(&self, parent: &str, block: ast::Block<'_>) -> Option<&'a str> {
        if block.label().is_some() {
            return None;
        }
        let kind = block.kind()?.text();
        let field = self
            .structs
            .get(parent)?
            .fields()
            .find(|f| f.name().is_some_and(|n| n.text() == kind) && f.block_kind().is_none())?;
        let ast::Type::Named(mut ty) = field.ty()? else {
            return None;
        };
        if ty.path()?.syntax().text() == "Option" {
            let ast::Type::Named(inner) = ty.args().next()? else {
                return None;
            };
            ty = inner;
        }
        let name = ty.path()?.syntax().text();
        self.structs.contains_key(name).then_some(name)
    }

    fn qualified_variant(&self, field: ast::FieldExpr<'_>) -> Option<usize> {
        let Expr::Name(owner) = field.base()? else {
            return None;
        };
        let variant = field.field()?;
        (!field.is_optional()
            && self
                .owners
                .get(variant.text())?
                .contains(owner.token()?.text()))
        .then_some(variant.span().start)
    }

    fn arguments<'d>(
        &self,
        call: ast::Call<'d>,
        variants: &mut BTreeSet<usize>,
    ) -> Option<ast::ArgList<'d>> {
        let args = call.args()?;
        let callee = match call.callee()? {
            Expr::Name(name) => name,
            Expr::Field(field) => {
                variants.insert(self.qualified_variant(field)?);
                return Some(args);
            }
            _ => return None,
        };
        match callee.token()?.text() {
            name @ ("exact" | "path") => {
                let mut values = args.args();
                let arg = values.next()?;
                if values.next().is_some() || arg.name().is_some() {
                    return None;
                }
                if name == "path"
                    && !matches!(arg.value(), Some(Expr::Str(s)) if s.kind() == Some(ast::StrKind::Plain))
                {
                    return None;
                }
            }
            name if self.owners.contains_key(name) => {
                variants.insert(callee.token()?.span().start);
            }
            _ => return None,
        }
        Some(args)
    }
}

fn check_body(
    root: SyntaxNode<'_>,
    data: bool,
    schema: Option<(&DataSchema<'_>, &str)>,
) -> Result<BTreeSet<usize>, Problem> {
    let mut variants = BTreeSet::new();
    let mut pending = vec![(root, schema)];
    while let Some((node, mut schema)) = pending.pop() {
        let offset = node.span().start;
        if let Some((names, parent)) = schema {
            let invalid = ("literal-required", offset);
            match node.kind() {
                N::Call => {
                    let args = ast::Call::cast(node)
                        .and_then(|call| names.arguments(call, &mut variants))
                        .ok_or(("data-only", offset))?;
                    for arg in args.args() {
                        pending.push((arg.value().ok_or(invalid)?.syntax(), schema));
                    }
                    continue;
                }
                N::FieldExpr => {
                    let variant = ast::FieldExpr::cast(node)
                        .and_then(|field| names.qualified_variant(field))
                        .ok_or(invalid)?;
                    variants.insert(variant);
                    continue;
                }
                N::Name | N::Symbol => {
                    if !names.owners.contains_key(node.text()) {
                        return Err(invalid);
                    }
                    variants.insert(offset);
                }
                N::TypePath if names.structs.contains_key(node.text()) => continue,
                N::Block => {
                    let target = ast::Block::cast(node)
                        .and_then(|block| names.block_target(parent, block))
                        .ok_or(invalid)?;
                    schema = Some((names, target));
                }
                N::MapEntry
                    if !node
                        .children_with_tokens()
                        .any(|e| matches!(e, SyntaxElement::Token(t) if t.kind() == T::Eq)) =>
                {
                    return Err(invalid);
                }
                N::Literal
                    if ast::Literal::cast(node).and_then(ast::Literal::kind)
                        == Some(ast::LiteralKind::Absent) =>
                {
                    return Err(invalid);
                }
                _ => {}
            }
        }
        match node.kind() {
            N::Include | N::PartExpr => return Err(("include-denied", offset)),
            N::Import if data => return Err(("imports-denied", offset)),
            N::Paren if schema.is_some() => {
                if node.text() == MINIMUM_INTEGER {
                    continue;
                }
                return Err(("data-only", offset));
            }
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
        pending.extend(node.children().map(|child| (child, schema)));
    }
    Ok(variants)
}

/// The only parenthesized expression the renderer writes, for `i64::MIN`.
const MINIMUM_INTEGER: &str = "(-9223372036854775807 - 1)";
const LARGEST_INTEGER: &str = "9223372036854775807";

/// Whether `text` has none of the tokens that the data reader accepts and
/// this module refuses: the name `FnName`, and [`MINIMUM_INTEGER`] in another
/// spacing. Only a text that contains such a spelling is lexed, to tell a
/// token from the content of a string.
pub(super) fn passes_token_guards(text: &str) -> bool {
    let canonical = |at: usize| {
        let after = &text[at + LARGEST_INTEGER.len()..];
        !after.trim_start().starts_with('-')
            || text[..at].ends_with("(-") && after.starts_with(" - 1)")
    };
    let integers_pass = text
        .match_indices(LARGEST_INTEGER)
        .all(|(at, _)| canonical(at))
        || stav::lex(text)
            .tokens
            .iter()
            .filter(|t| t.kind == T::Int && t.text(text) == LARGEST_INTEGER)
            .all(|t| canonical(t.span.start));
    integers_pass && (!text.contains("FnName") || preflight(text, None, false).is_ok())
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

#[cfg(target_os = "linux")]
pub(super) fn name_component(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && !name.contains(['/', '\\', ':'])
        && !name.chars().any(char::is_control)
}

/// Mirror Stav's slash-relative resolution, then apply the narrower module tree.
#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
pub(super) fn check_schema(schema: &str, extension: bool) -> Result<(), Problem> {
    if schema.len() > FILE_BYTES {
        return Err(("schema-limit", 0));
    }
    preflight(schema, Some(&mut 0), extension)?;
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
    check_body(parsed.tree.root(), false, None).map(|_| ())
}

/// The top-level `schema` attributes of `file`, including those that the
/// parser recovers around errors.
fn schema_attributes(file: ast::SourceFile<'_>) -> impl Iterator<Item = ast::Attr<'_>> {
    file.items().filter_map(|item| {
        let Item::Stmt(ast::Stmt::Attr(attr)) = item else {
            return None;
        };
        let mut keys = attr.path()?.keys();
        let schema = match keys.next()? {
            ast::Key::Name(name) => name.text() == "schema",
            ast::Key::Str(name) => name.value().as_deref() == Some("schema"),
        };
        (schema && keys.next().is_none()).then_some(attr)
    })
}

/// The integer literal that `attr` sets and its offset. A literal that is too
/// large for `i64` counts as the largest integer.
fn schema_version(attr: ast::Attr<'_>) -> Option<(i64, usize)> {
    let Expr::Literal(literal) = attr.value()? else {
        return None;
    };
    let token = literal.token().filter(|t| t.kind() == T::Int)?;
    let digits = token.text().replace('_', "");
    let (digits, radix) = [("0x", 16), ("0o", 8), ("0b", 2)]
        .iter()
        .find_map(|(prefix, radix)| digits.strip_prefix(prefix).map(|d| (d, *radix)))
        .unwrap_or((&digits, 10));
    let value = match i64::from_str_radix(digits, radix) {
        Ok(value) => value,
        Err(e) if *e.kind() == IntErrorKind::PosOverflow => i64::MAX,
        Err(_) => return None,
    };
    Some((value, token.span().start))
}

/// Whether `text` clearly declares a newer edition or schema version, even
/// when the rest of it is invalid. A byte order mark does not hide either.
pub(super) fn declares_newer(text: &str, current: i64) -> bool {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let newer_edition = match stav::edition(text) {
        Ok(edition) => edition != stav::Edition::FIRST,
        Err(d) => d.code == "E0731",
    };
    newer_edition
        || schema_attributes(stav::parse(text).file())
            .filter_map(schema_version)
            .any(|(value, _)| value > current)
}

/// Select the version and collect uses that Stav must resolve to schema variants.
pub(super) fn version(
    text: &str,
    current: i64,
    class: Option<&super::data_document::Class>,
) -> Result<BTreeSet<usize>, super::data_document::Error> {
    use super::data_document::Error;
    if declares_newer(text, current) {
        return Err(Error::Newer);
    }
    let problem = |diagnostic| {
        Error::Invalid(stav::Diagnostics::single(
            "document".into(),
            text,
            diagnostic,
        ))
    };
    stav::edition(text).map_err(problem)?;
    let parsed = stav::parse(text);
    if let Some(d) = parsed.diagnostics.first() {
        return Err(problem(d.clone()));
    }
    let mut found = false;
    for attr in schema_attributes(parsed.file()) {
        let (value, offset) = schema_version(attr)
            .ok_or_else(|| Error::problem_at(text, "schema-literal", attr.syntax().span().start))?;
        if value != current || found {
            return Err(Error::problem_at(text, "unsupported-schema", offset));
        }
        found = true;
    }
    if !found {
        return Err(Error::problem_at(text, "missing-schema", 0));
    }
    let mut tokens = 0;
    preflight(text, class.is_none().then_some(&mut tokens), false)
        .map_err(|(code, offset)| Error::problem_at(text, code, offset))?;
    let checked = if let Some(class) = class {
        let declarations = stav::parse(class.schema);
        let names = DataSchema::new(declarations.file());
        check_body(parsed.tree.root(), true, Some((&names, class.root)))
    } else {
        check_body(parsed.tree.root(), true, None)
    };
    checked.map_err(|(code, offset)| Error::problem_at(text, code, offset))
}

/// Check the resolved meaning before evaluation. A schema variant may share
/// its spelling with a built-in that Stav selects in a different field.
pub(super) fn check_variant_uses(
    checked: &stav::Checked,
    entry: &Path,
    text: &str,
    mut offsets: BTreeSet<usize>,
) -> Result<(), super::data_document::Error> {
    if offsets.is_empty() {
        return Ok(());
    }
    if let Some((file, _)) = checked
        .files()
        .find(|(id, _)| checked.path(*id).as_deref() == Some(entry))
    {
        for token in checked.highlight(file) {
            if token.kind == stav::HighlightKind::Variant {
                offsets.remove(&token.span.start);
            }
        }
    }
    match offsets.first() {
        Some(&offset) => Err(super::data_document::Error::problem_at(
            text,
            "literal-required",
            offset,
        )),
        None => Ok(()),
    }
}
