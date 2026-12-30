//! The Markdown file that an agent, skill or template in Stav can keep
//! its long text in.

use std::fs;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use crate::{agents, skills, templates};

/// The text of the declaration at `path`: `inline`, or what the Markdown
/// file `file` holds. `key` is the field that names the file.
pub(crate) fn text(
    path: &Path,
    key: &str,
    inline: Option<String>,
    file: Option<&str>,
) -> Result<String, String> {
    let field = key.trim_end_matches("_file");
    match (inline, file) {
        (Some(text), None) => Ok(text),
        (None, Some(file)) => {
            let failed = |reason: String| format!("{key} {file:?}: {reason}");
            let found = locate(path, file).map_err(failed)?;
            fs::read_to_string(found).map_err(|error| failed(error.to_string()))
        }
        (Some(_), Some(_)) => Err(format!("set {field} or {key}, not both")),
        (None, None) => Err(format!("{field} is required")),
    }
}

/// The Markdown file that the Stav declaration at `path` takes its text
/// from. `None` when it names none, or one that cannot be used.
pub(crate) fn of(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?.to_str()?;
    let (schema, key) = [
        (agents::STAV_SUFFIX, agents::SCHEMA, "prompt_file"),
        (templates::STAV_SUFFIX, templates::SCHEMA, "prompt_file"),
        (skills::STAV_SUFFIX, skills::SCHEMA, "instructions_file"),
    ]
    .into_iter()
    .find_map(|(suffix, schema, key)| name.ends_with(suffix).then_some((schema, key)))?;
    let fields: Value = crate::data::read(schema, &fs::read_to_string(path).ok()?).ok()?;
    locate(path, fields.get(key)?.as_str()?).ok()
}

/// Where `file` is, which must be Markdown inside the directory of the
/// declaration at `path`, also when it is a symlink.
fn locate(path: &Path, file: &str) -> Result<PathBuf, String> {
    let relative = Path::new(file);
    let markdown = relative
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("md"));
    if !markdown {
        return Err("not a .md file".to_owned());
    }
    let outside = || "outside the directory of the file that names it".to_owned();
    let inside = |part| matches!(part, Component::Normal(_) | Component::CurDir);
    if !relative.components().all(inside) {
        return Err(outside());
    }
    let dir = path.parent().unwrap_or(Path::new(""));
    let found = dir.join(relative);
    let real = |path: &Path| path.canonicalize().map_err(|error| error.to_string());
    if real(&found)?.starts_with(real(dir)?) {
        Ok(found)
    } else {
        Err(outside())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::AgentSource;

    fn write(dir: &Path, files: &[(&str, &str)]) {
        for (file, text) in files {
            let path = dir.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
    }

    #[test]
    fn a_definition_takes_its_text_from_the_file_it_names() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            &[
                (
                    "agents/scout.agent.stav",
                    "description = \"Looks.\"\nprompt_file = \"prompts/scout.md\"\n",
                ),
                ("agents/prompts/scout.md", "Look around.\n"),
                (
                    "templates/review.template.stav",
                    "prompt_file = \"review.md\"\n",
                ),
                ("templates/review.md", "Review $1.\n"),
                (
                    "skills/lint/lint.skill.stav",
                    "instructions_file = \"SKILL.md\"\n",
                ),
                ("skills/lint/SKILL.md", "Lint it.\n"),
            ],
        );
        let agents = agents::load_agents_dir(&dir.path().join("agents"), AgentSource::User);
        let templates = templates::load_templates_dir(&dir.path().join("templates"));
        let skills = skills::load_skills_dir(&dir.path().join("skills"));
        assert_eq!((agents.len(), templates.len(), skills.len()), (1, 1, 1));
        assert_eq!(agents[0].as_ref().unwrap().body, "Look around.");
        assert_eq!(templates[0].as_ref().unwrap().body, "Review $1.\n");
        assert_eq!(skills[0].as_ref().unwrap().body, "Lint it.");
    }

    #[test]
    fn a_file_that_is_missing_or_outside_the_directory_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            &[("secret.md", "no"), ("templates/a.txt", "no")],
        );
        #[cfg(unix)]
        std::os::unix::fs::symlink("../secret.md", dir.path().join("templates/link.md")).unwrap();
        for (text, reason) in [
            ("prompt_file = \"../secret.md\"", "outside the directory"),
            #[cfg(unix)]
            ("prompt_file = \"link.md\"", "outside the directory"),
            ("prompt_file = \"none.md\"", "none.md"),
            ("prompt_file = \"a.txt\"", "not a .md file"),
            ("prompt = \"a\"\nprompt_file = \"a.md\"", "not both"),
            ("description = \"a\"", "prompt is required"),
        ] {
            write(dir.path(), &[("templates/x.template.stav", text)]);
            let path = dir.path().join("templates/x.template.stav");
            let error = templates::load_template_file(&path)
                .unwrap_err()
                .to_string();
            assert!(error.contains(reason), "{text}: {error}");
        }
    }
}
