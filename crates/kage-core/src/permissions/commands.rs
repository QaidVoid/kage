//! Rules for shell commands by their first words
//! (`permissions.commands`).
//!
//! A rule such as `cargo test` covers every command that starts with
//! those whole words. A command line is split into the commands it runs,
//! and it is allowed only when a rule allows each of them. A line this
//! module cannot read for certain, such as one with a substitution, a
//! redirection to a file or a variable set for one command, is never
//! allowed by a rule. Rules that ask or deny still look at the commands
//! found in it. They are a guard against accidents, not a sandbox.

use std::collections::BTreeMap;

use super::PermissionAction;

/// Programs and shell words that run whatever they are given, so allowing
/// their first words would allow anything.
const RUNNERS: &[&str] = &[
    ".",
    "!",
    "[[",
    "awk",
    "bash",
    "builtin",
    "bun",
    "bunx",
    "busybox",
    "case",
    "cmd",
    "command",
    "coproc",
    "csh",
    "dash",
    "deno",
    "do",
    "doas",
    "elif",
    "else",
    "env",
    "eval",
    "exec",
    "fd",
    "find",
    "fish",
    "for",
    "function",
    "gawk",
    "if",
    "ksh",
    "lua",
    "mawk",
    "nice",
    "node",
    "nohup",
    "npx",
    "nu",
    "osascript",
    "parallel",
    "perl",
    "php",
    "pkexec",
    "pnpx",
    "powershell",
    "pwsh",
    "python",
    "ruby",
    "select",
    "setsid",
    "sh",
    "source",
    "ssh",
    "stdbuf",
    "su",
    "sudo",
    "tcsh",
    "then",
    "time",
    "timeout",
    "until",
    "uvx",
    "watch",
    "while",
    "xargs",
    "zsh",
];

/// Programs whose second word names what they do.
const WITH_SUBCOMMAND: &[&str] = &[
    "apt",
    "brew",
    "cargo",
    "docker",
    "dotnet",
    "gh",
    "git",
    "go",
    "gradle",
    "helm",
    "jj",
    "just",
    "kubectl",
    "make",
    "mix",
    "mvn",
    "nix",
    "npm",
    "pip",
    "pnpm",
    "podman",
    "poetry",
    "rustup",
    "systemctl",
    "terraform",
    "uv",
    "yarn",
    "zig",
];

/// First words after which a third one names what runs.
const WITH_TASK: &[[&str; 2]] = &[
    ["cargo", "xtask"],
    ["docker", "compose"],
    ["npm", "run"],
    ["pnpm", "run"],
    ["podman", "compose"],
    ["uv", "run"],
    ["yarn", "run"],
];

/// How the shell that runs a command line reads it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Shell {
    /// `bash`, or `zsh`, which reads what this module does the same way.
    #[default]
    Bash,
    /// `sh` and its kin. Some of them end a command at `&>`, where `bash`
    /// redirects its output.
    Posix,
    /// A shell with a syntax of its own, such as `fish` or `pwsh`. A line
    /// may run more there than it seems to, so no rule allows one.
    Other,
}

impl Shell {
    /// The shell `program` is, by its name. No program means `bash`.
    #[must_use]
    pub fn of(program: Option<&str>) -> Self {
        let Some(path) = program else {
            return Self::Bash;
        };
        let name = self::program(path);
        match name.strip_suffix(".exe").unwrap_or(name) {
            "bash" | "zsh" => Self::Bash,
            "sh" | "dash" | "ash" | "ksh" | "mksh" => Self::Posix,
            _ => Self::Other,
        }
    }
}

/// The commands a command line runs.
struct Line {
    /// The words of each command, without quotes.
    commands: Vec<Vec<String>>,
    /// Whether the line runs these commands and does nothing else.
    certain: bool,
}

/// Splits a command line into [`Line`].
struct Reader {
    shell: Shell,
    line: Line,
    command: Vec<String>,
    word: Option<String>,
    documents: Vec<Document>,
}

/// A here-document whose text starts after the line being read.
struct Document {
    /// The line that ends it.
    end: String,
    /// Whether tabs may stand before that line.
    indented: bool,
    /// Whether the shell runs the substitutions in it.
    expands: bool,
}

type Chars<'a> = std::iter::Peekable<std::str::Chars<'a>>;

impl Reader {
    fn read(text: &str, shell: Shell) -> Line {
        let mut reader = Self {
            shell,
            line: Line {
                commands: Vec::new(),
                certain: shell != Shell::Other,
            },
            command: Vec::new(),
            word: None,
            documents: Vec::new(),
        };
        let mut rest = text.chars().peekable();
        while let Some(c) = rest.next() {
            if matches!(c, '$' | '&' | '<' | '>') {
                join_lines(&mut rest);
            }
            match c {
                ' ' | '\t' => reader.end_word(),
                '&' if rest.peek() == Some(&'>') => reader.both_streams(),
                '\n' => {
                    reader.end_command();
                    reader.skip_documents(&mut rest);
                }
                ';' | '&' | '|' => reader.end_command(),
                '\'' => reader.single_quoted(&mut rest),
                '"' => reader.double_quoted(&mut rest),
                '\\' => match rest.next() {
                    Some('\n') => {}
                    Some(';' | '&' | '|') if shell == Shell::Other => reader.end_command(),
                    Some(c) => reader.push(c),
                    None => reader.line.certain = false,
                },
                '`' | '(' | ')' | '{' | '}' => {
                    reader.line.certain = false;
                    reader.end_command();
                }
                '<' if rest.peek() == Some(&'<') => reader.here(&mut rest),
                '<' | '>' => reader.redirect(&mut rest),
                '#' if reader.word.is_none() => {
                    reader.line.certain = false;
                    while rest.next_if(|c| *c != '\n').is_some() {}
                }
                '$' => reader.variable(rest.peek().copied()),
                c => {
                    reader.line.certain &= !c.is_control();
                    reader.push(c);
                }
            }
        }
        reader.end_command();
        reader.line
    }

    /// Reads the `&` of `&>`, which redirects both streams in `bash`. What
    /// follows may be a command of its own in a [`Shell::Posix`] shell.
    fn both_streams(&mut self) {
        if self.shell == Shell::Bash {
            self.end_word();
        } else {
            self.line.certain = false;
            self.end_command();
        }
    }

    fn push(&mut self, c: char) {
        self.word.get_or_insert_default().push(c);
    }

    /// Adds the `$` before `next`, which is certain only as the start of
    /// a plain variable: its value can become an argument, but no command.
    fn variable(&mut self, next: Option<char>) {
        self.line.certain &= next.is_none_or(|c| !matches!(c, '(' | '{' | '[' | '\'' | '"'));
        self.push('$');
    }

    fn single_quoted(&mut self, rest: &mut Chars<'_>) {
        self.word.get_or_insert_default();
        loop {
            match rest.next() {
                Some('\'') => return,
                Some(c) => self.push(c),
                None => {
                    self.line.certain = false;
                    return;
                }
            }
        }
    }

    /// Reads to the closing quote. The commands of a substitution inside
    /// are read as well, for the rules that ask or deny.
    fn double_quoted(&mut self, rest: &mut Chars<'_>) {
        self.word.get_or_insert_default();
        let from = self.word.as_ref().map_or(0, String::len);
        let mut substitutes = false;
        loop {
            match rest.next() {
                Some('"') => break,
                Some('\\') => match rest.next_if(|c| matches!(c, '"' | '\\' | '$' | '`' | '\n')) {
                    Some('\n') => {}
                    Some(c) => self.push(c),
                    None => self.push('\\'),
                },
                Some('$') => {
                    join_lines(rest);
                    substitutes |= rest.peek() == Some(&'(');
                    self.variable(rest.peek().copied().filter(|c| *c != '"'));
                }
                Some('`') => {
                    substitutes = true;
                    self.push('`');
                }
                Some(c) => self.push(c),
                None => {
                    self.line.certain = false;
                    break;
                }
            }
        }
        if substitutes {
            self.line.certain = false;
            let inside = self.word.as_ref().map_or("", |word| &word[from..]);
            let inside = Self::read(inside, self.shell).commands;
            self.line.commands.extend(inside);
        }
    }

    /// Reads the start of a here-document or of a here-string, neither of
    /// which a rule allows.
    fn here(&mut self, rest: &mut Chars<'_>) {
        self.line.certain = false;
        self.end_word();
        rest.next();
        if rest.next_if_eq(&'<').is_some() {
            return;
        }
        let indented = rest.next_if_eq(&'-').is_some();
        while rest.next_if(|c| matches!(c, ' ' | '\t')).is_some() {}
        let mut end = String::new();
        while let Some(c) =
            rest.next_if(|c| !c.is_whitespace() && !matches!(c, ';' | '&' | '|' | '<' | '>' | ')'))
        {
            end.push(c);
        }
        let plain = end.replace(['\'', '"', '\\'], "");
        self.documents.push(Document {
            expands: plain == end,
            end: plain,
            indented,
        });
    }

    /// Skips the text of the here-documents of the line that just ended,
    /// apart from the substitutions the shell runs in it. One without an
    /// end is read as commands, since `<<` may have been something else.
    fn skip_documents(&mut self, rest: &mut Chars<'_>) {
        for document in std::mem::take(&mut self.documents) {
            let mut after = rest.clone();
            let mut text = Vec::new();
            let ended = loop {
                if after.peek().is_none() {
                    break false;
                }
                let line: String = after.by_ref().take_while(|c| *c != '\n').collect();
                let shown = if document.indented {
                    line.trim_start_matches('\t')
                } else {
                    &line
                };
                if shown == document.end {
                    break true;
                }
                text.push(line);
            };
            if !ended {
                continue;
            }
            *rest = after;
            for line in text.iter().filter(|_| document.expands) {
                for part in line.split("$(").skip(1).chain(line.split('`').skip(1)) {
                    self.line
                        .commands
                        .extend(Self::read(part, self.shell).commands);
                }
            }
        }
    }

    /// Reads past a redirection. Only one into another stream or to and
    /// from `/dev/null` leaves the line certain.
    fn redirect(&mut self, rest: &mut Chars<'_>) {
        let stream = |word: &str| word.chars().all(|c| c.is_ascii_digit());
        if self.word.as_deref().is_some_and(stream) {
            self.word = None;
        }
        self.end_word();
        while rest.next_if_eq(&'>').is_some() {}
        let to_stream = rest.next_if_eq(&'&').is_some();
        while !to_stream && rest.next_if(|c| matches!(c, ' ' | '\t')).is_some() {}
        let mut target = String::new();
        while let Some(c) =
            rest.next_if(|c| !c.is_whitespace() && !matches!(c, ';' | '&' | '|' | '<' | '>' | '('))
        {
            target.push(c);
        }
        self.line.certain &= if to_stream {
            !target.is_empty() && stream(&target)
        } else {
            target == "/dev/null"
        };
    }

    fn end_word(&mut self) {
        let Some(word) = self.word.take() else {
            return;
        };
        if self.command.is_empty() && is_assignment(&word) {
            self.line.certain = false;
        } else {
            self.command.push(word);
        }
    }

    fn end_command(&mut self) {
        self.end_word();
        if !self.command.is_empty() {
            self.line.commands.push(std::mem::take(&mut self.command));
        }
    }
}

/// Drops the backslash and line end pairs `rest` starts with. A shell
/// removes them before it reads a line, so `$` and a `(` on the next line
/// start a substitution.
fn join_lines(rest: &mut Chars<'_>) {
    loop {
        let mut after = rest.clone();
        if after.next() != Some('\\') || after.next() != Some('\n') {
            return;
        }
        *rest = after;
    }
}

/// Whether `word` sets a variable, as in `NAME=value`.
fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        let name = name.strip_suffix('+').unwrap_or(name);
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// The name of the program `word` runs, without its directory.
fn program(word: &str) -> &str {
    word.rsplit(['/', '\\']).next().unwrap_or(word)
}

/// Whether `word` starts something that runs whatever it is given, such
/// as `sh` or `python3.13`.
fn is_runner(word: &str) -> bool {
    let name = program(word);
    let name = name.strip_suffix(".exe").unwrap_or(name);
    let unversioned = name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    RUNNERS.contains(&name) || RUNNERS.contains(&unversioned)
}

/// The words of `rule`, when it is one plain command.
fn rule_words(rule: &str) -> Option<Vec<String>> {
    let mut line = Reader::read(rule, Shell::Bash);
    (line.certain && line.commands.len() == 1).then(|| line.commands.remove(0))
}

/// Whether the rule covers `command`. One that asks or denies also covers
/// the program under a path, such as `/usr/bin/git`, and after words that
/// run what follows them, such as `then`, `time` or `sudo`.
fn covers(rule: &str, action: PermissionAction, command: &[String]) -> bool {
    let Some(words) = rule_words(rule) else {
        return false;
    };
    let [first, rest @ ..] = words.as_slice() else {
        return false;
    };
    if action == PermissionAction::Allow {
        return &command[0] == first && command[1..].starts_with(rest);
    }
    let before = command
        .iter()
        .take_while(|word| is_runner(word) || is_assignment(word))
        .count();
    (0..=before).any(|from| {
        command[from..].split_first().is_some_and(|(name, words)| {
            (name == first || program(name) == first.as_str()) && words.starts_with(rest)
        })
    })
}

fn is_allowed(rules: &BTreeMap<String, PermissionAction>, command: &[String]) -> bool {
    !is_runner(&command[0])
        && rules.iter().any(|(rule, action)| {
            *action == PermissionAction::Allow && covers(rule, *action, command)
        })
}

/// What `rules` say about the command line `text`, which `shell` runs. One denied command
/// denies the line, one that asks makes it ask, and it is allowed only
/// when every command in it is. `None` when the rules do not cover it.
#[must_use]
pub fn verdict(
    rules: &BTreeMap<String, PermissionAction>,
    text: &str,
    shell: Shell,
) -> Option<PermissionAction> {
    if rules.is_empty() {
        return None;
    }
    let line = Reader::read(text, shell);
    let any = |action| {
        rules.iter().any(|(rule, of)| {
            *of == action
                && line
                    .commands
                    .iter()
                    .any(|command| covers(rule, *of, command))
        })
    };
    if any(PermissionAction::Deny) {
        return Some(PermissionAction::Deny);
    }
    if any(PermissionAction::Ask) {
        return Some(PermissionAction::Ask);
    }
    let allowed = line.certain
        && !line.commands.is_empty()
        && line
            .commands
            .iter()
            .all(|command| is_allowed(rules, command));
    allowed.then_some(PermissionAction::Allow)
}

/// The narrowest useful rules that would allow the command line `text`
/// in `shell` beside `rules`: the program and what it is told to do where kage knows
/// the program, else the whole command. `None` when no rule can allow it.
#[must_use]
pub fn suggest(
    rules: &BTreeMap<String, PermissionAction>,
    text: &str,
    shell: Shell,
) -> Option<Vec<String>> {
    let line = Reader::read(text, shell);
    if !line.certain {
        return None;
    }
    let mut out: Vec<String> = Vec::new();
    for command in &line.commands {
        if is_allowed(rules, command) {
            continue;
        }
        let words: Vec<_> = narrow(command).iter().map(|word| quoted(word)).collect();
        let rule = words.join(" ");
        check(&rule, PermissionAction::Allow).ok()?;
        if !out.contains(&rule) {
            out.push(rule);
        }
    }
    (!out.is_empty()).then_some(out)
}

/// The first words of `command` that say what it does.
fn narrow(command: &[String]) -> &[String] {
    let names = |word: &String| {
        word.starts_with(|c: char| c.is_ascii_lowercase())
            && word
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':'))
    };
    match command {
        [first, second, third, ..]
            if WITH_TASK.contains(&[first.as_str(), second.as_str()]) && names(third) =>
        {
            &command[..3]
        }
        [first, second, ..] if WITH_TASK.contains(&[first.as_str(), second.as_str()]) => command,
        [first, second, ..] if WITH_SUBCOMMAND.contains(&first.as_str()) && names(second) => {
            &command[..2]
        }
        _ => command,
    }
}

/// `word` as a rule writes it, in quotes when it needs them.
fn quoted(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./:=@%+,~^".contains(c);
    if !word.is_empty() && word.chars().all(plain) {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// Checks that `rule` is one plain command, and that one which allows
/// does not name a program that runs whatever it is given.
///
/// # Errors
///
/// A sentence that says what is wrong with the rule.
pub fn check(rule: &str, action: PermissionAction) -> Result<(), String> {
    let words = rule_words(rule).ok_or_else(|| {
        format!(
            "`{rule}` is not a rule for one command; write its first words, such as `cargo test`"
        )
    })?;
    if action == PermissionAction::Allow && is_runner(&words[0]) {
        return Err(format!(
            "`{}` runs whatever it is given, so a rule cannot allow it",
            words[0]
        ));
    }
    Ok(())
}

/// The rules in `text`, separated by `;`.
///
/// # Errors
///
/// A sentence that says what is wrong with the first bad rule.
pub fn parse_allowed(text: &str) -> Result<Vec<String>, String> {
    let line = Reader::read(text, Shell::Bash);
    if !line.certain || line.commands.is_empty() {
        check(text.trim(), PermissionAction::Allow)?;
    }
    line.commands
        .iter()
        .map(|command| {
            let words: Vec<_> = command.iter().map(|word| quoted(word)).collect();
            let rule = words.join(" ");
            check(&rule, PermissionAction::Allow).map(|()| rule)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use PermissionAction::{Allow, Ask, Deny};

    fn rules(rules: &[(&str, PermissionAction)]) -> BTreeMap<String, PermissionAction> {
        rules
            .iter()
            .map(|(rule, action)| ((*rule).to_owned(), *action))
            .collect()
    }

    #[test]
    fn a_command_split_over_two_lines_is_still_denied() {
        let rules = rules(&[("cargo test", Allow), ("rm", Deny)]);
        for line in [
            "cargo test $\\\n(rm -rf x)",
            "cargo test \"$\\\n\\\n(rm -rf x)\"",
            "cargo test; \"r\\\nm\" -rf x",
        ] {
            for shell in [Shell::Bash, Shell::Posix] {
                assert_eq!(verdict(&rules, line, shell), Some(Deny), "{line}");
            }
        }
    }

    #[test]
    fn a_line_is_allowed_only_when_every_command_in_it_is() {
        let rules = rules(&[
            ("cargo test", Allow),
            ("tail", Allow),
            ("git log", Allow),
            ("sh", Allow),
            ("python", Allow),
        ]);
        for allowed in [
            "cargo test",
            "cargo test -p kage-core -- --nocapture",
            "cargo 'test'",
            "cargo test 2>&1 | tail -20",
            "cargo test > /dev/null 2>&1 && git log",
            "cargo test &>/dev/null",
            "cargo test \\\n  --all",
            "cargo test \"$CRATE\" $FLAGS",
            "cargo test 'a; rm -rf b'",
        ] {
            assert_eq!(
                verdict(&rules, allowed, Shell::Bash),
                Some(Allow),
                "{allowed}"
            );
        }
        for asks in [
            "cargo testing",
            "cargo",
            "./cargo test",
            "cargo test; rm -rf x",
            "cargo test && rm -rf x",
            "cargo test & rm -rf x",
            "cargo test | sh",
            "cargo test\nrm -rf x",
            "cargo test $(rm -rf x)",
            "cargo test \"$(rm -rf x)\"",
            "cargo test `rm -rf x`",
            "cargo test \"`rm -rf x`\"",
            "cargo test <(rm x)",
            "cargo test ${X:=$(rm x)}",
            "cargo test > src/lib.rs",
            "cargo test >> src/lib.rs",
            "cargo test >& log",
            "RUSTC_WRAPPER=./x cargo test",
            "(cargo test)",
            "cargo test # note",
            "cargo test 'open",
            "cargo test $\\\n(rm -rf x)",
            "cargo test \"$\\\n(rm -rf x)\"",
            "cargo test $\\\n'\\'' ; rm -rf x #'",
            "sh -c 'cargo test'",
            "python3.13 -c pass",
            "/usr/bin/env cargo test",
            "",
        ] {
            assert_eq!(verdict(&rules, asks, Shell::Bash), None, "{asks}");
        }
    }

    #[test]
    fn deny_beats_ask_and_ask_beats_allow() {
        let rules = rules(&[
            ("git", Allow),
            ("git push", Ask),
            ("git push --force", Deny),
            ("sudo", Deny),
        ]);
        assert_eq!(verdict(&rules, "git status", Shell::Bash), Some(Allow));
        assert_eq!(verdict(&rules, "git push", Shell::Bash), Some(Ask));
        assert_eq!(
            verdict(&rules, "git status && git push origin", Shell::Bash),
            Some(Ask)
        );
        for denied in [
            "git push --force",
            "git status; git push --force",
            "/usr/bin/git push --force",
            "X=1 git push --force",
            "echo $(git push --force)",
            "echo \"at $(git push --force)\"",
            "echo \"$(date)\"; git push --force",
            "echo \"a\" | sudo tee x",
            "if cargo test; then git push --force; fi",
            "for r in a b; do git push --force $r; done",
            "! time git push --force",
            "env X=1 git push --force",
            "cat > n.md <<'EOF'\nit's done\nEOF\ngit push --force",
            "cat <<-EOF | tee n.md; git push --force\n\tit's\n\tEOF",
            "cat <<EOF\nit's $(git push --force)\nEOF",
            "x=$((1<<2))\ngit push --force",
        ] {
            assert_eq!(verdict(&rules, denied, Shell::Bash), Some(Deny), "{denied}");
        }
    }

    #[test]
    fn a_line_is_read_the_way_its_shell_reads_it() {
        let rules = rules(&[("cargo test", Allow), ("rm", Deny)]);
        let both = "cargo test &>/dev/null";
        let hidden = "cargo test &>/dev/null rm -rf src";
        for (program, plain, streams, second) in [
            (None, Some(Allow), Some(Allow), Some(Allow)),
            (Some("/usr/bin/zsh"), Some(Allow), Some(Allow), Some(Allow)),
            (Some("/bin/sh"), Some(Allow), None, Some(Deny)),
            (Some("dash"), Some(Allow), None, Some(Deny)),
            (Some("fish"), None, None, Some(Deny)),
            (Some("pwsh.exe"), None, None, Some(Deny)),
        ] {
            let shell = Shell::of(program);
            let read = |text| verdict(&rules, text, shell);
            assert_eq!(read("cargo test 2>&1"), plain, "{program:?}");
            assert_eq!(read(both), streams, "{program:?}");
            assert_eq!(read(hidden), second, "{program:?}");
        }
        assert_eq!(suggest(&rules, "cargo build", Shell::Other), None);
        let literal = r"cargo test \; rm -rf src";
        assert_eq!(verdict(&rules, literal, Shell::Other), Some(Deny));
    }

    #[test]
    fn the_text_of_a_here_document_is_no_command() {
        let rules = rules(&[("cat", Allow), ("git push", Deny)]);
        let text = "cat <<'EOF'\ngit push\n$(git push)\nEOF";
        assert_eq!(verdict(&rules, text, Shell::Bash), None);
    }

    #[test]
    fn a_suggested_rule_is_the_narrowest_useful_one_and_allows_the_command() {
        let cases: [(&str, &[&str]); 8] = [
            ("cargo test -p kage-core", &["cargo test"]),
            ("npm run build -- --watch", &["npm run build"]),
            ("git -C x log", &["git -C x log"]),
            ("rm -rf target", &["rm -rf target"]),
            ("cut -d, -f1 'a b'", &["cut -d, -f1 'a b'"]),
            ("cargo test 2>&1 | tail -20", &["cargo test", "tail -20"]),
            ("cargo test; cargo test -q", &["cargo test"]),
            ("ls && cargo build", &["cargo build"]),
        ];
        let have = rules(&[("ls", Allow)]);
        for (command, expected) in cases {
            let suggested = suggest(&have, command, Shell::Bash).unwrap();
            assert_eq!(suggested, expected, "{command}");
            assert_eq!(parse_allowed(&suggested.join("; ")).unwrap(), expected);
            let mut all = have.clone();
            all.extend(suggested.into_iter().map(|rule| (rule, Allow)));
            assert_eq!(
                verdict(&all, command, Shell::Bash),
                Some(Allow),
                "{command}"
            );
        }
        for none in [
            "sh -c ls",
            "cargo test | python3 x.py",
            "echo $(date)",
            "sudo rm x",
            "for f in *; do rm $f; done",
            "",
        ] {
            assert_eq!(suggest(&have, none, Shell::Bash), None, "{none}");
        }
    }

    #[test]
    fn a_rule_that_could_never_apply_or_allows_everything_is_refused() {
        assert!(check("cargo test", Allow).is_ok());
        assert!(check("sudo", Deny).is_ok());
        for bad in ["", "a; b", "a > b", "bash", "/bin/sh -c", "python3"] {
            assert!(check(bad, Allow).is_err(), "{bad}");
            assert!(parse_allowed(bad).is_err() || bad == "a; b", "{bad}");
        }
    }
}
