//! Skills: reusable instructions that reach the model through the system
//! prompt and that you can invoke as `/<name>`.
//!
//! ```text
//! ~/.config/kage/skills/<name>/<name>.skill.stav
//! ./.kage/skills/<name>/<name>.skill.stav
//! ./.agents/skills/<name>/<name>.skill.stav
//! ```
//!
//! The directory name is the skill's name. The fields are `description`,
//! `instructions` and `disable_model_invocation`. `instructions_file`
//! names a Markdown file in that directory instead of `instructions`.
//!
//! A `SKILL.md` in the same directory loads too, so skills written for
//! other tools work. There the body holds the instructions, and the
//! frontmatter's `name` must match the directory or be left out.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// What the name of a Stav skill file ends with.
pub(crate) const STAV_SUFFIX: &str = ".skill.stav";

/// The name of a Markdown skill file.
const MARKDOWN_FILE: &str = "SKILL.md";

pub(crate) const SCHEMA: &str = "
struct Root {
  description: Str = \"\"
  instructions: Option<Str>
  instructions_file: Option<Str>
  disable_model_invocation: Bool = false
}
";

/// A loaded skill.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skill {
    /// Canonical name. Equal to the parent directory name.
    pub name: String,
    /// Human-readable description shown in the slash palette and in the
    /// system prompt header.
    pub description: String,
    /// The instructions, as Markdown.
    pub body: String,
    /// Whether to hide this skill from the slash palette. The body still
    /// gets injected into the system prompt context.
    pub disable_model_invocation: bool,
    /// The absolute path the skill was loaded from. Used by the host to
    /// resolve body-relative file references.
    pub path: PathBuf,
}

/// Failure mode for [`load_skill_file`].
#[derive(Debug, thiserror::Error)]
pub enum SkillError {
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
    /// A schema validation rule failed.
    #[error("{path:?}: invalid skill: {message}")]
    Invalid {
        /// Path that failed.
        path: PathBuf,
        /// Human-readable reason.
        message: String,
    },
}

/// The files of the skill directory `dir` that define its skill: a Stav
/// file, a `SKILL.md`, or both.
#[must_use]
pub fn skill_files(dir: &Path) -> Vec<PathBuf> {
    let stav = dir
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| dir.join(format!("{name}{STAV_SUFFIX}")));
    stav.into_iter()
        .chain([dir.join(MARKDOWN_FILE)])
        .filter(|path| path.is_file())
        .collect()
}

/// Walk a `skills/` directory and load the skill of every directory
/// underneath it. Returns a list of per-skill results so callers can
/// surface individual failures without aborting the whole load.
///
/// Missing or non-directory inputs return an empty Vec without error;
/// this lets callers blindly try both user and project paths.
#[must_use]
pub fn load_skills_dir(dir: &Path) -> Vec<Result<Skill, SkillError>> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        match skill_files(&entry.path()).as_slice() {
            [] => {}
            [file] => out.push(load_skill_file(file)),
            [stav, markdown, ..] => {
                out.push(load_skill_file(stav));
                if crate::body_file::of(stav).as_ref() == Some(markdown) {
                    continue;
                }
                out.push(Err(SkillError::Invalid {
                    path: markdown.clone(),
                    message: format!("{} defines the same skill", stav.display()),
                }));
            }
        }
    }
    out
}

/// Whether the definition file at `path` is Stav rather than Markdown.
pub(crate) fn is_stav(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "stav")
}

/// The name a definition file has: what comes before `suffix`, or before
/// the Markdown extension, which matches in any case. `None` for every
/// other file.
pub(crate) fn stem<'a>(path: &'a Path, suffix: &str) -> Option<&'a str> {
    let name = path.file_name()?.to_str()?;
    if let Some(stem) = name.strip_suffix(suffix) {
        return Some(stem);
    }
    let (stem, ext) = name.rsplit_once('.')?;
    ext.eq_ignore_ascii_case("md").then_some(stem)
}

/// The definition files directly under `dir`, sorted. A Markdown file
/// carries the Stav file of the same name, when there is one. One that a
/// Stav file takes its text from is not a definition.
pub(crate) fn definition_files(dir: &Path, suffix: &str) -> Vec<(PathBuf, Option<PathBuf>)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| stem(path, suffix).is_some() && path.is_file())
        .collect();
    paths.sort();
    let bodies: Vec<PathBuf> = paths
        .iter()
        .filter_map(|path| crate::body_file::of(path))
        .collect();
    paths.retain(|path| !bodies.contains(path));
    let twin = |path: &PathBuf| {
        let stav = paths.iter().find(|other| {
            *other != path && is_stav(other) && stem(other, suffix) == stem(path, suffix)
        });
        (path.clone(), stav.cloned())
    };
    paths.iter().map(twin).collect()
}

/// Read and validate one skill file. The skill's canonical name is taken
/// from the parent directory; the frontmatter `name` field of a
/// `SKILL.md`, if present, must match.
pub fn load_skill_file(path: &Path) -> Result<Skill, SkillError> {
    let raw = fs::read_to_string(path).map_err(|source| SkillError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let dir_name = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .ok_or_else(|| SkillError::Invalid {
            path: path.to_path_buf(),
            message: "skill must live under a named directory".to_owned(),
        })?
        .to_owned();
    validate_name(&dir_name).map_err(|message| SkillError::Invalid {
        path: path.to_path_buf(),
        message,
    })?;
    let file = if is_stav(path) {
        crate::data::read(SCHEMA, &raw).map_err(|message| SkillError::Invalid {
            path: path.to_path_buf(),
            message,
        })?
    } else {
        from_markdown(path, &dir_name, &raw)?
    };
    let description = file.description.trim().to_owned();
    if description.len() > MAX_DESCRIPTION_LEN {
        return Err(SkillError::Invalid {
            path: path.to_path_buf(),
            message: format!(
                "description is {}/{MAX_DESCRIPTION_LEN} chars",
                description.len(),
            ),
        });
    }
    let instructions = crate::body_file::text(
        path,
        "instructions_file",
        file.instructions,
        file.instructions_file.as_deref(),
    )
    .map_err(|message| SkillError::Invalid {
        path: path.to_path_buf(),
        message,
    })?;
    Ok(Skill {
        name: dir_name,
        description,
        body: instructions.trim_end().to_owned(),
        disable_model_invocation: file.disable_model_invocation,
        path: path.to_path_buf(),
    })
}

/// A skill file before its values are checked.
#[derive(Deserialize)]
struct SkillFile {
    description: String,
    instructions: Option<String>,
    instructions_file: Option<String>,
    disable_model_invocation: bool,
}

fn from_markdown(path: &Path, dir_name: &str, raw: &str) -> Result<SkillFile, SkillError> {
    let (front, body) = split_frontmatter(raw).map_err(|message| SkillError::Frontmatter {
        path: path.to_path_buf(),
        message,
    })?;
    if let Some(declared) = front.get("name")
        && declared != dir_name
    {
        return Err(SkillError::Invalid {
            path: path.to_path_buf(),
            message: format!(
                "frontmatter name {declared:?} disagrees with directory name {dir_name:?}",
            ),
        });
    }
    Ok(SkillFile {
        description: front.get("description").cloned().unwrap_or_default(),
        instructions: Some(body.to_owned()),
        instructions_file: None,
        disable_model_invocation: front
            .get("disable_model_invocation")
            .is_some_and(|value| value.eq_ignore_ascii_case("true")),
    })
}

const MAX_NAME_LEN: usize = 64;
const MAX_DESCRIPTION_LEN: usize = 1024;

/// Crate-internal alias of [`validate_name`] for reuse by sibling
/// modules (e.g. templates) without making the function part of the
/// public API.
pub(crate) fn validate_name_pub(name: &str) -> Result<(), String> {
    validate_name(name)
}

/// Validate the directory name against the `^[a-z0-9-]+$` regex with the
/// added constraint that consecutive hyphens are not allowed.
fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("name is empty".to_owned());
    }
    if name.len() > MAX_NAME_LEN {
        return Err(format!("name is {}/{MAX_NAME_LEN} chars", name.len()));
    }
    let mut last_was_hyphen = false;
    for ch in name.chars() {
        let ok = ch.is_ascii_digit() || ch.is_ascii_lowercase() || ch == '-';
        if !ok {
            return Err(format!(
                "name {name:?} contains illegal character {ch:?}; only [a-z0-9-] allowed",
            ));
        }
        if ch == '-' && last_was_hyphen {
            return Err(format!("name {name:?} contains consecutive hyphens"));
        }
        last_was_hyphen = ch == '-';
    }
    Ok(())
}

/// Crate-internal alias of [`split_frontmatter`] for reuse by sibling
/// modules.
pub(crate) fn split_frontmatter_pub(
    input: &str,
) -> Result<(std::collections::HashMap<String, String>, &str), String> {
    split_frontmatter(input)
}

/// Split YAML-subset frontmatter from the body. Returns
/// `(key_value_pairs, body)` where `body` is everything after the closing
/// `---` delimiter (or the entire file if no frontmatter exists).
///
/// Supported frontmatter:
/// * `key: value` (single-line)
/// * `key: "quoted value"` (double-quoted, no escapes besides standard)
/// * `key: >` / `key: |` block scalars: the indented lines below fold
///   into one value, `>` joining with spaces and `|` keeping line
///   breaks. The trailing newline is trimmed whatever the chomp marker
///   says.
/// * `key:` with no value opens a nested map or list; its indented
///   lines are skipped, since only flat keys are kept.
/// * Lines starting with `#` are comments and are ignored.
fn split_frontmatter(
    input: &str,
) -> Result<(std::collections::HashMap<String, String>, &str), String> {
    let body_only = || (std::collections::HashMap::new(), input);
    let mut rest = input
        .strip_prefix("---\n")
        .or_else(|| input.strip_prefix("---\r\n"));
    if rest.is_none() {
        return Ok(body_only());
    }
    let remaining = rest.take().unwrap_or("");
    // Locate the closing delimiter on its own line.
    let mut end_byte: Option<usize> = None;
    let mut after_end: Option<&str> = None;
    let mut cursor: &str = remaining;
    let mut absolute_offset = 0usize;
    while !cursor.is_empty() {
        let line_end = cursor.find('\n').map_or(cursor.len(), |i| i + 1);
        let line = &cursor[..line_end];
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed == "---" {
            end_byte = Some(absolute_offset);
            after_end = Some(&cursor[line_end..]);
            break;
        }
        absolute_offset += line.len();
        cursor = &cursor[line_end..];
    }
    let Some(end) = end_byte else {
        return Err("frontmatter has no closing `---` delimiter".to_owned());
    };
    let header = &remaining[..end];
    let body = after_end.unwrap_or("");

    let lines: Vec<&str> = header.lines().collect();
    let mut map = std::collections::HashMap::new();
    let mut at = 0;
    while at < lines.len() {
        let line = lines[at].trim_end();
        let lineno = at + 1;
        at += 1;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            return Err(format!("line {lineno} is not `key: value`"));
        };
        let key = key.trim();
        if key.is_empty() {
            return Err(format!("line {lineno} has empty key"));
        }
        let value = value.trim();
        // A block scalar (`>` folded, `|` literal, either with an
        // optional chomp marker) continues on the indented lines
        // below.
        let opened = value.strip_suffix(['-', '+']).unwrap_or(value);
        if matches!(opened, ">" | "|") {
            let (text, taken) = block_scalar(&lines[at..], opened == "|");
            at += taken;
            map.insert(key.to_owned(), text);
            continue;
        }
        if value.is_empty() {
            // A key with no value opens a nested map or list; its
            // indented lines are skipped, since only flat keys are
            // kept.
            while at < lines.len() {
                let next = lines[at];
                if next.trim().is_empty() || next.starts_with([' ', '\t']) {
                    at += 1;
                } else {
                    break;
                }
            }
            map.insert(key.to_owned(), String::new());
            continue;
        }
        map.insert(key.to_owned(), unquote(value));
    }
    Ok((map, body))
}

/// Count leading ASCII spaces and tabs, the only characters that open a
/// block scalar. Counting bytes here keeps a later slice on a character
/// boundary even when a line starts with multi-byte whitespace.
fn leading_indent(line: &str) -> usize {
    line.bytes()
        .take_while(|byte| *byte == b' ' || *byte == b'\t')
        .count()
}

/// The indented lines below a `key: >` or `key: |` opener, folded to
/// one value: `>` joins them with spaces, `|` keeps the line breaks.
/// Indentation follows the first body line, blank lines separate, and
/// the trailing blank lines are trimmed whatever the chomp marker
/// says. Returns the text and how many lines were consumed.
fn block_scalar(lines: &[&str], literal: bool) -> (String, usize) {
    let mut taken = 0;
    let mut indent = None;
    let mut body: Vec<&str> = Vec::new();
    for line in lines {
        if line.trim().is_empty() {
            body.push("");
            taken += 1;
            continue;
        }
        let depth = leading_indent(line);
        if depth == 0 {
            break;
        }
        let base = *indent.get_or_insert(depth);
        body.push(line[base.min(depth)..].trim_end());
        taken += 1;
    }
    while body.last().is_some_and(|line| line.is_empty()) {
        body.pop();
    }
    let text = if literal {
        body.join("\n")
    } else {
        body.iter()
            .filter(|line| !line.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join(" ")
    };
    (text, taken)
}

fn unquote(value: &str) -> String {
    if value.len() >= 2 {
        let bytes = value.as_bytes();
        if (bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\'')
        {
            return value[1..value.len() - 1].to_owned();
        }
    }
    value.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_name_regex_and_length() {
        assert!(validate_name("foo").is_ok());
        assert!(validate_name("foo-bar").is_ok());
        assert!(validate_name("123").is_ok());
        assert!(validate_name("").is_err());
        assert!(validate_name("Foo").is_err()); // uppercase
        assert!(validate_name("foo bar").is_err());
        assert!(validate_name("foo--bar").is_err()); // consecutive hyphens
        assert!(validate_name(&"x".repeat(65)).is_err());
    }

    #[test]
    fn parses_simple_frontmatter() {
        let input = "---\nname: foo\ndescription: bar\n---\nbody text\n";
        let (map, body) = split_frontmatter(input).unwrap();
        assert_eq!(map.get("name").map(String::as_str), Some("foo"));
        assert_eq!(map.get("description").map(String::as_str), Some("bar"));
        assert_eq!(body, "body text\n");
    }

    #[test]
    fn no_frontmatter_returns_whole_input_as_body() {
        let input = "no frontmatter here\n";
        let (map, body) = split_frontmatter(input).unwrap();
        assert!(map.is_empty());
        assert_eq!(body, input);
    }

    #[test]
    fn folded_block_scalar_joins_indented_lines() {
        let input = "---\nname: foo\ndescription: >\n  one two\n  three four\n---\nbody\n";
        let (map, body) = split_frontmatter(input).unwrap();
        assert_eq!(
            map.get("description").map(String::as_str),
            Some("one two three four")
        );
        assert_eq!(map.get("name").map(String::as_str), Some("foo"));
        assert_eq!(body, "body\n");
    }

    #[test]
    fn literal_block_scalar_keeps_line_breaks_and_chomp_markers() {
        let input = "---\nsteps: |-\n  a\n  b\nname: foo\n---\nbody\n";
        let (map, _) = split_frontmatter(input).unwrap();
        assert_eq!(map.get("steps").map(String::as_str), Some("a\nb"));
        assert_eq!(map.get("name").map(String::as_str), Some("foo"));
    }

    #[test]
    fn unicode_indentation_in_a_block_scalar_is_a_normal_error() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join("unicode-indent");
        std::fs::create_dir_all(&skill_dir).unwrap();
        let path = skill_dir.join("SKILL.md");
        std::fs::write(&path, "---\ndescription: >\n a\n\u{00a0}b\n---\nbody\n").unwrap();
        let err = load_skill_file(&path).unwrap_err();
        assert!(err.to_string().contains("not `key: value`"), "{err}");
    }

    #[test]
    fn nested_maps_and_block_scalars_parse_like_a_real_skill() {
        let input = "---\nname: dms\ndescription: >\n  Develop plugins for DMS, a QML\n  desktop shell.\ncompatibility: Claude Code\nmetadata:\n  author: DMS\n  version: \"1.2\"\n  languages: qml, javascript\nallowed-tools: Bash Read Write Edit\n---\nbody\n";
        let (map, body) = split_frontmatter(input).unwrap();
        assert_eq!(
            map.get("description").map(String::as_str),
            Some("Develop plugins for DMS, a QML desktop shell.")
        );
        assert_eq!(
            map.get("compatibility").map(String::as_str),
            Some("Claude Code")
        );
        assert_eq!(map.get("metadata").map(String::as_str), Some(""));
        assert_eq!(
            map.get("allowed-tools").map(String::as_str),
            Some("Bash Read Write Edit")
        );
        assert_eq!(body, "body\n");
    }

    #[test]
    fn unterminated_frontmatter_errors() {
        let input = "---\nname: foo\n";
        let err = split_frontmatter(input).unwrap_err();
        assert!(err.contains("no closing"));
    }

    #[test]
    fn quoted_values_are_unquoted() {
        let input = "---\nname: \"foo bar\"\n---\n";
        let (map, _) = split_frontmatter(input).unwrap();
        assert_eq!(map.get("name").map(String::as_str), Some("foo bar"));
    }

    #[test]
    fn loads_a_skill_directory() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join("code-review");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\ndescription: review code\n---\n# Body\n",
        )
        .unwrap();
        let results = load_skills_dir(dir.path());
        assert_eq!(results.len(), 1);
        let skill = results.into_iter().next().unwrap().unwrap();
        assert_eq!(skill.name, "code-review");
        assert_eq!(skill.description, "review code");
        assert_eq!(skill.body.trim(), "# Body");
        assert!(!skill.disable_model_invocation);
    }

    #[test]
    fn skill_name_must_match_directory() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join("code-review");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(skill_dir.join("SKILL.md"), "---\nname: typo-name\n---\n").unwrap();
        let results = load_skills_dir(dir.path());
        let err = results.into_iter().next().unwrap().unwrap_err();
        let s = err.to_string();
        assert!(s.contains("disagrees with directory name"), "got {s}");
    }

    #[test]
    fn invalid_directory_name_errors() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join("Bad_Name");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(skill_dir.join("SKILL.md"), "---\n---\n").unwrap();
        let results = load_skills_dir(dir.path());
        let err = results.into_iter().next().unwrap().unwrap_err();
        assert!(err.to_string().contains("illegal character"));
    }

    #[test]
    fn disable_model_invocation_parses() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join("hidden");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\ndisable_model_invocation: true\n---\n",
        )
        .unwrap();
        let skill = load_skills_dir(dir.path())
            .into_iter()
            .next()
            .unwrap()
            .unwrap();
        assert!(skill.disable_model_invocation);
    }

    #[test]
    fn empty_directory_returns_empty_list() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_skills_dir(dir.path()).is_empty());
    }

    #[test]
    fn missing_directory_returns_empty_list() {
        assert!(load_skills_dir(Path::new("/definitely/not/here")).is_empty());
    }

    #[test]
    fn description_over_max_length_errors() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join("verbose");
        std::fs::create_dir_all(&skill_dir).unwrap();
        let long = "a".repeat(MAX_DESCRIPTION_LEN + 1);
        std::fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\ndescription: {long}\n---\n"),
        )
        .unwrap();
        let err = load_skills_dir(dir.path())
            .into_iter()
            .next()
            .unwrap()
            .unwrap_err();
        assert!(err.to_string().contains("description is"));
    }

    #[test]
    fn a_stav_skill_wins_over_the_skill_md_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join("review");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("review.skill.stav"),
            "description = \"Reviews.\"\ninstructions = \"\"\"\n  Look for bugs.\n  \"\"\"\n",
        )
        .unwrap();
        std::fs::write(skill_dir.join("SKILL.md"), "Older text.\n").unwrap();

        let loaded = load_skills_dir(dir.path());
        let skill = loaded[0].as_ref().unwrap();
        assert_eq!(
            (
                skill.name.as_str(),
                skill.description.as_str(),
                skill.body.as_str()
            ),
            ("review", "Reviews.", "Look for bugs.")
        );
        let error = loaded[1].as_ref().unwrap_err().to_string();
        assert!(error.contains("SKILL.md") && error.contains("review.skill.stav"));
    }
}
