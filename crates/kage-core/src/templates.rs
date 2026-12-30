//! Prompt templates: text you send as `/<name>`, with your arguments
//! filled in. They never reach the system prompt.
//!
//! ```text
//! ~/.config/kage/templates/<name>.template.stav
//! ./.kage/templates/<name>.template.stav
//! ```
//!
//! The fields are `description`, `argument_hint` and `prompt`. Markdown
//! files load too: there the body is the prompt, and the frontmatter may
//! hold `name` (which must match the file), `description` and
//! `argument-hint`.
//!
//! Prompt placeholders:
//! * `$1`, `$2`, ... positional, 1-indexed
//! * `$@` and `$ARGUMENTS` - all args joined by single space
//! * `${@:N:L}` - bash-style slice: starting at index `N`, up to `L` args
//!
//! Unknown placeholders pass through unchanged so a template can
//! include literal `$VAR` strings; write `$$` for a literal `$`.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// What the name of a Stav template file ends with.
pub(crate) const STAV_SUFFIX: &str = ".template.stav";

pub(crate) const SCHEMA: &str = "
struct Root {
  description: Str = \"\"
  argument_hint: Str = \"\"
  prompt: Option<Str>
  prompt_file: Option<Str>
}
";

/// A loaded prompt template.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Template {
    /// Canonical name. Equal to the file stem.
    pub name: String,
    /// Description shown in completion.
    pub description: String,
    /// Free-form hint shown next to the name in completion
    /// (e.g. `"<path>"` or `"<bug-id> [reproducer]"`).
    pub argument_hint: String,
    /// Raw template body with placeholders intact.
    pub body: String,
    /// Path the template was loaded from.
    pub path: PathBuf,
}

/// Failure mode for [`load_template_file`].
#[derive(Debug, thiserror::Error)]
pub enum TemplateError {
    /// I/O failure while reading the file.
    #[error("read {path:?}: {source}")]
    Io {
        /// Path that failed.
        path: PathBuf,
        /// Underlying io error.
        #[source]
        source: std::io::Error,
    },
    /// Frontmatter was missing or malformed.
    #[error("{path:?}: invalid frontmatter: {message}")]
    Frontmatter {
        /// Path that failed.
        path: PathBuf,
        /// Human-readable reason.
        message: String,
    },
    /// Schema validation failed.
    #[error("{path:?}: invalid template: {message}")]
    Invalid {
        /// Path that failed.
        path: PathBuf,
        /// Human-readable reason.
        message: String,
    },
}

/// The name the template file at `path` defines, or `None` when it is
/// not a template file.
#[must_use]
pub fn defined_name(path: &Path) -> Option<&str> {
    crate::skills::stem(path, STAV_SUFFIX)
}

/// Load every template file directly under `dir`, one result per file. A
/// missing directory is empty. A Markdown file whose name a Stav file
/// also defines is an error.
#[must_use]
pub fn load_templates_dir(dir: &Path) -> Vec<Result<Template, TemplateError>> {
    crate::skills::definition_files(dir, STAV_SUFFIX)
        .into_iter()
        .map(|(path, stav)| match stav {
            Some(stav) => Err(TemplateError::Invalid {
                path,
                message: format!("{} defines the same template", stav.display()),
            }),
            None => load_template_file(&path),
        })
        .collect()
}

/// A template file before its values are checked.
#[derive(Deserialize)]
struct TemplateFile {
    description: String,
    argument_hint: String,
    prompt: Option<String>,
    prompt_file: Option<String>,
}

/// Read and validate one template file.
pub fn load_template_file(path: &Path) -> Result<Template, TemplateError> {
    let invalid = |message: String| TemplateError::Invalid {
        path: path.to_path_buf(),
        message,
    };
    let raw = fs::read_to_string(path).map_err(|source| TemplateError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let name = defined_name(path).ok_or_else(|| invalid("not a template file".to_owned()))?;
    crate::skills::validate_name_pub(name).map_err(invalid)?;
    let file = if crate::skills::is_stav(path) {
        crate::data::read(SCHEMA, &raw).map_err(invalid)?
    } else {
        from_markdown(path, name, &raw)?
    };
    let prompt = crate::body_file::text(
        path,
        "prompt_file",
        file.prompt,
        file.prompt_file.as_deref(),
    )
    .map_err(invalid)?;
    Ok(Template {
        name: name.to_owned(),
        description: file.description.trim().to_owned(),
        argument_hint: file.argument_hint.trim().to_owned(),
        body: prompt,
        path: path.to_path_buf(),
    })
}

fn from_markdown(path: &Path, name: &str, raw: &str) -> Result<TemplateFile, TemplateError> {
    let (front, body) = crate::skills::split_frontmatter_pub(raw).map_err(|message| {
        TemplateError::Frontmatter {
            path: path.to_path_buf(),
            message,
        }
    })?;
    if let Some(declared) = front.get("name")
        && declared != name
    {
        return Err(TemplateError::Invalid {
            path: path.to_path_buf(),
            message: format!("frontmatter name {declared:?} disagrees with filename stem {name:?}"),
        });
    }
    let text = |key: &str| front.get(key).cloned().unwrap_or_default();
    Ok(TemplateFile {
        description: text("description"),
        argument_hint: text("argument-hint"),
        prompt: Some(body.to_owned()),
        prompt_file: None,
    })
}

/// Render a template body by substituting positional placeholders with
/// the provided args. Unknown placeholders pass through unchanged and
/// `$$` renders a literal `$`, so `price $$5.00` renders
/// `price $5.00` while a missing `$N` arg renders empty. Characters
/// outside placeholders are copied verbatim, multibyte ones included.
#[must_use]
pub fn render_template(body: &str, args: &[&str]) -> String {
    let joined = args.join(" ");
    let mut out = String::with_capacity(body.len());
    let mut i = 0;
    while i < body.len() {
        let rest = &body[i..];
        let c = rest.chars().next().expect("i sits on a char boundary");
        if c != '$' {
            out.push(c);
            i += c.len_utf8();
            continue;
        }
        // Try to match a placeholder starting at i.
        if let Some((replacement, consumed)) = try_match_placeholder(rest, args, &joined) {
            out.push_str(&replacement);
            i += consumed;
        } else {
            out.push('$');
            i += 1;
        }
    }
    out
}

/// Look at `s` starting with `$` and try to parse a placeholder. Returns
/// `(replacement, bytes_consumed)` on a match.
fn try_match_placeholder(s: &str, args: &[&str], joined: &str) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    debug_assert_eq!(bytes.first().copied(), Some(b'$'));
    // $$ escapes a literal dollar.
    if bytes.get(1).copied() == Some(b'$') {
        return Some(("$".to_owned(), 2));
    }
    // $@
    if bytes.get(1).copied() == Some(b'@') {
        return Some((joined.to_owned(), 2));
    }
    // $ARGUMENTS
    if s.starts_with("$ARGUMENTS") {
        return Some((joined.to_owned(), "$ARGUMENTS".len()));
    }
    // $N (1-indexed positional)
    if let Some(c) = bytes.get(1).copied()
        && c.is_ascii_digit()
    {
        let mut end = 1;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        let n: usize = s[1..end].parse().ok()?;
        if n == 0 {
            return None;
        }
        let value = args.get(n - 1).copied().unwrap_or("");
        return Some((value.to_owned(), end));
    }
    // ${@:N:L}  bash-style slice
    if s.starts_with("${@:") {
        let close = s.find('}')?;
        let inner = &s["${@:".len()..close];
        let mut parts = inner.split(':');
        let n: usize = parts.next()?.parse().ok()?;
        let l: usize = parts.next()?.parse().ok()?;
        if parts.next().is_some() {
            return None;
        }
        if n == 0 {
            return None;
        }
        let start = n - 1;
        let end = start.saturating_add(l).min(args.len());
        let slice = if start < args.len() {
            args[start..end].join(" ")
        } else {
            String::new()
        };
        return Some((slice, close + 1));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positional_substitution() {
        assert_eq!(
            render_template("$1 vs $2", &["alpha", "beta"]),
            "alpha vs beta"
        );
        assert_eq!(render_template("$1", &[]), "");
        assert_eq!(render_template("$3", &["a", "b"]), "");
    }

    #[test]
    fn at_and_arguments_join_all() {
        assert_eq!(render_template("$@", &["a", "b c", "d"]), "a b c d");
        assert_eq!(render_template("$ARGUMENTS", &["x", "y"]), "x y");
    }

    #[test]
    fn bash_slice_picks_args() {
        let args = ["a", "b", "c", "d", "e"];
        let args_ref: Vec<&str> = args.to_vec();
        assert_eq!(render_template("${@:2:2}", &args_ref), "b c");
        assert_eq!(render_template("${@:1:1}", &args_ref), "a");
        assert_eq!(render_template("${@:4:99}", &args_ref), "d e");
        assert_eq!(render_template("${@:10:1}", &args_ref), "");
    }

    #[test]
    fn unknown_placeholders_pass_through() {
        assert_eq!(render_template("$FOO bar", &["x"]), "$FOO bar");
        assert_eq!(render_template("price $5.00", &[]), "price .00");
        // ^ $5 is empty because there's no 5th arg; remainder passes through.
    }

    #[test]
    fn a_doubled_dollar_renders_one_literal_dollar() {
        assert_eq!(render_template("price $$5.00", &[]), "price $5.00");
        assert_eq!(render_template("$$1 and $$@", &["a", "b"]), "$1 and $@");
        assert_eq!(render_template("$$$", &[]), "$$");
    }

    #[test]
    fn multibyte_text_around_placeholders_survives() {
        assert_eq!(render_template("caf\u{e9} $1", &["x"]), "caf\u{e9} x");
        assert_eq!(
            render_template("\u{4f60}\u{597d}$1\u{1f600}", &["ok"]),
            "\u{4f60}\u{597d}ok\u{1f600}"
        );
        assert_eq!(render_template("\u{00fc}$3", &["a", "b"]), "\u{00fc}");
    }

    #[test]
    fn loads_a_template_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("review.md");
        std::fs::write(
            &path,
            "---\ndescription: review code\nargument-hint: <path>\n---\nReview $1 carefully.\n",
        )
        .unwrap();
        let tpl = load_template_file(&path).unwrap();
        assert_eq!(tpl.name, "review");
        assert_eq!(tpl.description, "review code");
        assert_eq!(tpl.argument_hint, "<path>");
        let rendered = render_template(&tpl.body, &["src/lib.rs"]);
        assert!(rendered.contains("Review src/lib.rs carefully."));
    }

    #[test]
    fn unicode_indentation_in_a_block_scalar_is_a_normal_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("review.md");
        std::fs::write(&path, "---\ndescription: >\n a\n\u{00a0}b\n---\nbody\n").unwrap();
        let err = load_template_file(&path).unwrap_err();
        assert!(err.to_string().contains("not `key: value`"), "{err}");
    }

    #[test]
    fn rejects_when_frontmatter_name_disagrees_with_stem() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("review.md");
        std::fs::write(&path, "---\nname: typo\n---\n").unwrap();
        let err = load_template_file(&path).unwrap_err();
        assert!(err.to_string().contains("disagrees"));
    }

    #[test]
    fn rejects_invalid_filename_stem() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Bad_Name.md");
        std::fs::write(&path, "---\n---\n").unwrap();
        let err = load_template_file(&path).unwrap_err();
        assert!(err.to_string().contains("illegal character"));
    }

    #[test]
    fn loads_templates_dir_ignores_non_md() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("review.md"), "---\n---\nbody\n").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "ignored").unwrap();
        std::fs::write(dir.path().join("review.mdown"), "ignored").unwrap();
        let results = load_templates_dir(dir.path());
        assert_eq!(results.len(), 1);
        assert!(results.into_iter().next().unwrap().is_ok());
    }

    #[test]
    fn loads_templates_dir_matches_the_extension_case_insensitively() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("review.MD"),
            "---\ndescription: caps\n---\nbody\n",
        )
        .unwrap();
        let mut results = load_templates_dir(dir.path());
        assert_eq!(results.len(), 1);
        let tpl = results.pop().unwrap().unwrap();
        assert_eq!(tpl.name, "review");
        assert_eq!(tpl.description, "caps");
    }

    #[test]
    fn missing_directory_returns_empty() {
        assert!(load_templates_dir(Path::new("/definitely/not/here")).is_empty());
    }
}
