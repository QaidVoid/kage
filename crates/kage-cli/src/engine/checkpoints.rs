//! File checkpoints: what each turn of a session changed in its project,
//! so the files can be put back.
//!
//! The snapshots live in a git repository of kage's own per project,
//! under the state directory. The user's repository is only read: its
//! index saves the first snapshot from hashing every file again, and its
//! objects are borrowed instead of copied. A turn is kept as two trees,
//! the files before it and the files after it, under refs named by the
//! session, with the id of the message that began it. Files that git ignores, that may hold secrets, that a git
//! filter rewrites, or that are new and larger than [`MAX_NEW_FILE`] are
//! left out.

use std::collections::BTreeSet;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kage_core::environment::Environment;
use kage_core::sync::lock;
use kage_core::{CancelFlag, MessageId, SessionId};
use sha2::Digest as _;

use super::worktree::run_until;

/// The size a file git does not track yet may have to be kept.
const MAX_NEW_FILE: u64 = 2 * 1024 * 1024;

/// How long one git command may take.
const GIT_TIMEOUT: Duration = Duration::from_secs(30);

/// The file with the line ending settings of the user's repository.
const LINE_ENDINGS: &str = "line-endings";

/// What the ref that names the message of a turn starts with.
const BY: &str = "by-";

/// The extension of the file that marks a turn as shared.
const SHARED: &str = "shared";

/// How long a turn can be restored.
const KEPT: Duration = Duration::from_secs(14 * 24 * 60 * 60);

/// The projects whose snapshots failed. None are taken after that.
static FAILED: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// What to do with a file that changed since the turn being restored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Changed {
    /// Write nothing, and name the files.
    Ask,
    /// Leave those files as they are.
    Keep,
    /// Overwrite them too.
    Overwrite,
}

/// What a restore did.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Restored {
    /// The files written or removed.
    pub(crate) files: Vec<String>,
    /// The files that changed since, which were left alone. When asked
    /// to [`Changed::Ask`], nothing was written because of them.
    pub(crate) changed: Vec<String>,
}

impl From<Checked> for Restored {
    fn from(checked: Checked) -> Self {
        Self {
            files: checked.files.into_iter().collect(),
            changed: checked.left.into_iter().collect(),
        }
    }
}

/// The two stacks of a session.
#[derive(Clone, Copy)]
enum Stack {
    Undo,
    Redo,
}

impl Stack {
    fn name(self) -> &'static str {
        match self {
            Self::Undo => "undo",
            Self::Redo => "redo",
        }
    }

    fn other(self) -> Self {
        match self {
            Self::Undo => Self::Redo,
            Self::Redo => Self::Undo,
        }
    }
}

/// One step of a stack: the tree it goes to and the one it comes from.
struct Step {
    at: String,
    want: String,
    have: String,
    shared: bool,
    /// The messages whose turns it takes back.
    messages: BTreeSet<String>,
}

/// What restoring some steps would do.
struct Checked {
    /// The files to write or remove.
    files: BTreeSet<String>,
    /// The files to leave alone, because they changed since.
    left: BTreeSet<String>,
}

/// The files a turn changed, and the messages that began it.
pub(crate) struct TurnFiles {
    pub(crate) messages: BTreeSet<String>,
    pub(crate) files: Vec<String>,
}

struct Store {
    root: PathBuf,
    git_dir: PathBuf,
    /// The environment of the user's repository.
    theirs: Environment,
    /// The environment of kage's.
    ours: Environment,
}

impl Store {
    /// The store of the project `workdir` is in, under `dir`. `None`
    /// outside a repository, and when the repository is the home
    /// directory or the whole file system.
    fn of(dir: &Path, workdir: &Path, env: &Environment) -> Option<Self> {
        let workdir = workdir.canonicalize().ok()?;
        let root = workdir
            .ancestors()
            .find(|dir| dir.join(".git").exists() || dir.join(".jj").is_dir())?;
        let home = env
            .var("HOME")
            .and_then(|home| PathBuf::from(home).canonicalize().ok());
        if root.parent().is_none() || home.as_deref() == Some(root) {
            return None;
        }
        let name = digest(root);
        let git_dir = dir.join(name);
        let line_endings = git_dir.join(LINE_ENDINGS);
        let theirs = env.without(&["GIT_*".to_owned()], &[]);
        let mut vars = theirs.vars();
        for (name, value) in [
            ("GIT_DIR", git_dir.as_os_str()),
            ("GIT_WORK_TREE", root.as_os_str()),
            ("GIT_LITERAL_PATHSPECS", "1".as_ref()),
            ("GIT_CONFIG_COUNT", "3".as_ref()),
            ("GIT_CONFIG_KEY_0", "core.hooksPath".as_ref()),
            ("GIT_CONFIG_VALUE_0", "/dev/null".as_ref()),
            ("GIT_CONFIG_KEY_1", "core.fsmonitor".as_ref()),
            ("GIT_CONFIG_VALUE_1", "false".as_ref()),
            ("GIT_CONFIG_KEY_2", "include.path".as_ref()),
            ("GIT_CONFIG_VALUE_2", line_endings.as_os_str()),
        ] {
            vars.push((name.into(), value.to_owned()));
        }
        Some(Self {
            root: root.to_owned(),
            git_dir,
            theirs,
            ours: Environment::captured(vars),
        })
    }

    fn git(
        &self,
        args: &[&str],
        input: Option<&str>,
        cancel: Option<&CancelFlag>,
    ) -> Result<String, String> {
        let input = input.map(|text| self.piped(text)).transpose()?;
        run_until(
            &self.ours,
            &self.root,
            "git",
            args,
            GIT_TIMEOUT,
            cancel,
            input,
        )
        .map_err(|error| error.to_string())
    }

    /// `text` as the input of a command. The caller holds the store.
    fn piped(&self, text: &str) -> Result<File, String> {
        let path = self.git_dir.join("kage.input");
        std::fs::write(&path, text)
            .and_then(|()| File::open(&path))
            .map_err(|error| format!("{}: {error}", path.display()))
    }

    /// Hold the store against every other session and process.
    fn hold(&self) -> Result<File, String> {
        let failed = |error: std::io::Error| format!("{}: {error}", self.git_dir.display());
        create_private(&self.git_dir).map_err(failed)?;
        let file = File::create(self.git_dir.join("kage.lock")).map_err(failed)?;
        file.lock().map_err(failed)?;
        Ok(file)
    }

    /// Create the repository when there is none, and follow what the
    /// user's ignores.
    fn prepare(&self) -> Result<(), String> {
        let failed = |error: std::io::Error| format!("{}: {error}", self.git_dir.display());
        let theirs = self.root.join(".git").exists().then(|| {
            run_until(
                &self.theirs,
                &self.root,
                "git",
                &[
                    "rev-parse",
                    "--show-object-format",
                    "--git-path",
                    "objects",
                    "--git-path",
                    "info/exclude",
                    "--git-path",
                    "info/attributes",
                    "--git-path",
                    "index",
                ],
                GIT_TIMEOUT,
                None,
                None,
            )
            .map_err(|error| error.to_string())
        });
        let theirs = theirs.transpose()?.unwrap_or_default();
        let mut lines = theirs.lines();
        let format = lines.next().unwrap_or("sha1");
        let mut path = || lines.next().map(|line| self.root.join(line));
        let (objects, exclude, attributes, index) = (path(), path(), path(), path());
        let info = self.git_dir.join("info");
        if !self.git_dir.join("HEAD").exists() {
            let format = format!("--object-format={format}");
            self.git(&["init", "--quiet", "--template=", &format], None, None)?;
            std::fs::create_dir_all(&info).map_err(failed)?;
            if let Some(objects) = objects {
                let line = format!("{}\n", objects.display());
                std::fs::write(self.git_dir.join("objects/info/alternates"), line)
                    .map_err(failed)?;
            }
            if let Some(index) = index.filter(|index| index.exists()) {
                std::fs::copy(index, self.git_dir.join("index")).map_err(failed)?;
            }
        }
        for (name, theirs) in [("exclude", exclude), ("attributes", attributes)] {
            let theirs = theirs.and_then(|path| std::fs::read(path).ok());
            std::fs::write(info.join(name), theirs.unwrap_or_default()).map_err(failed)?;
        }
        std::fs::write(self.git_dir.join(LINE_ENDINGS), self.line_endings()).map_err(failed)
    }

    /// How the user's repository converts line endings, as a git config
    /// file. Without it, restored files could get other line endings.
    fn line_endings(&self) -> String {
        let args = &["config", "--get-regexp", "^core\\.(autocrlf|eol)$"];
        let run = run_until(
            &self.theirs,
            &self.root,
            "git",
            args,
            GIT_TIMEOUT,
            None,
            None,
        );
        let mut text = "[core]\n".to_owned();
        for line in run.unwrap_or_default().lines() {
            if let Some((name, value)) = line.split_once(' ') {
                text.push_str(name.trim_start_matches("core."));
                text.push_str(" = ");
                text.push_str(value);
                text.push('\n');
            }
        }
        text
    }

    /// The tree of the project's files as they are now.
    fn capture(&self, cancel: Option<&CancelFlag>) -> Result<String, String> {
        let list = &[
            "ls-files",
            "-z",
            "-t",
            "-m",
            "-d",
            "-o",
            "--exclude-standard",
        ];
        let listed = self.git(list, None, cancel)?;
        let paths: BTreeSet<_> = listed
            .split('\0')
            .filter_map(|entry| entry.split_once(' '))
            .filter(|(tag, path)| self.is_kept(*tag == "?", path))
            .map(|(_, path)| path)
            .collect();
        let paths = self.unfiltered(paths, cancel)?;
        let update = &[
            "update-index",
            "-z",
            "--add",
            "--remove",
            "--replace",
            "--stdin",
        ];
        let tree = if paths.is_empty() {
            Ok(String::new())
        } else {
            self.git(update, Some(&joined(&paths)), cancel)
        }
        .and_then(|_| self.git(&["write-tree", "--missing-ok"], None, cancel));
        if tree.is_err() && !cancel.is_some_and(CancelFlag::is_cancelled) {
            // An index git cannot use would fail every later snapshot.
            let _ = std::fs::remove_file(self.git_dir.join("index"));
        }
        tree
    }

    /// Whether the snapshot follows `path`, which is `new` when git does
    /// not track it. A directory is only listed for the repository in it.
    fn is_kept(&self, new: bool, path: &str) -> bool {
        if path.ends_with('/')
            || path.contains(char::REPLACEMENT_CHARACTER)
            || path.split('/').any(|part| part == ".jj")
            || kage_tools::is_sensitive(Path::new(path))
        {
            return false;
        }
        let full = self.root.join(path);
        match full.symlink_metadata() {
            Err(_) => !new,
            Ok(meta) if meta.is_dir() => full.join(".git").exists(),
            Ok(meta) => !new || meta.len() <= MAX_NEW_FILE,
        }
    }

    /// The `paths` that no filter of the user's repository rewrites.
    /// kage has neither the keys nor the objects such filters need.
    fn unfiltered<'a>(
        &self,
        paths: BTreeSet<&'a str>,
        cancel: Option<&CancelFlag>,
    ) -> Result<BTreeSet<&'a str>, String> {
        if paths.is_empty() {
            return Ok(paths);
        }
        let args = &["check-attr", "-z", "--stdin", "filter"];
        let listed = self.git(args, Some(&joined(&paths)), cancel)?;
        let fields: Vec<_> = listed.split('\0').collect();
        let filtered: BTreeSet<_> = fields
            .chunks_exact(3)
            .filter(|field| !["unspecified", "unset"].contains(&field[2]))
            .map(|field| field[0])
            .collect();
        Ok(paths
            .into_iter()
            .filter(|path| !filtered.contains(path))
            .collect())
    }

    /// The `files` that cannot be written without losing something the
    /// snapshot `current` does not hold, such as an ignored file.
    fn blocked(
        &self,
        files: &BTreeSet<String>,
        current: &str,
        want: &str,
    ) -> Result<BTreeSet<String>, String> {
        let args = &[
            "diff-tree",
            "-r",
            "-z",
            "--name-only",
            "--no-renames",
            "--diff-filter=A",
            current,
            want,
        ];
        let added = self.git(args, None, None)?;
        let in_the_way = |path: &Path| {
            let found = self.root.join(path).symlink_metadata();
            found.is_ok_and(|meta| !meta.is_dir() || self.holds_others(path, files))
                || path.ancestors().skip(1).any(|parent| {
                    let found = self.root.join(parent).symlink_metadata();
                    found.is_ok_and(|meta| !meta.is_dir())
                        && !files.contains(&*parent.to_string_lossy())
                })
        };
        Ok(added
            .split('\0')
            .filter(|path| files.contains(*path) && in_the_way(Path::new(path)))
            .map(str::to_owned)
            .collect())
    }

    /// Whether the directory `dir` holds anything but `files`.
    fn holds_others(&self, dir: &Path, files: &BTreeSet<String>) -> bool {
        let Ok(entries) = std::fs::read_dir(self.root.join(dir)) else {
            return true;
        };
        entries.into_iter().any(|entry| {
            entry.map_or(true, |entry| {
                let path = dir.join(entry.file_name());
                match entry.file_type() {
                    Ok(kind) if kind.is_dir() => self.holds_others(&path, files),
                    _ => !files.contains(&*path.to_string_lossy()),
                }
            })
        })
    }

    /// The marks of the turns that run in this project, in any process.
    /// The caller holds the store. Marks a crash left behind are removed.
    fn running(&self) -> Result<Vec<PathBuf>, String> {
        let dir = self.git_dir.join("running");
        let mut running = Vec::new();
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path
                .extension()
                .is_some_and(|extension| extension == SHARED)
            {
                continue;
            }
            let Ok(file) = File::open(&path) else {
                continue;
            };
            match file.try_lock() {
                Ok(()) => {
                    let _ = std::fs::remove_file(path.with_extension(SHARED));
                    let _ = std::fs::remove_file(&path);
                }
                Err(std::fs::TryLockError::WouldBlock) => running.push(path),
                Err(std::fs::TryLockError::Error(error)) => {
                    return Err(format!("{}: {error}", path.display()));
                }
            }
        }
        Ok(running)
    }

    /// The files that differ between two trees.
    fn changes(&self, from: &str, to: &str) -> Result<BTreeSet<String>, String> {
        let args = &[
            "diff-tree",
            "-r",
            "-z",
            "--name-only",
            "--no-renames",
            from,
            to,
        ];
        let names = self.git(args, None, None)?;
        Ok(names
            .split('\0')
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// Put a step on top of a stack of `session`.
    fn push(
        &self,
        session: &str,
        stack: Stack,
        want: &str,
        have: &str,
        shared: bool,
        messages: &BTreeSet<String>,
    ) -> Result<(), String> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let at = format!(
            "refs/turns/{session}/{}/{:015}",
            stack.name(),
            now.as_millis()
        );
        let mut lines = format!("create {at}/have {have}\ncreate {at}/want {want}\n");
        let by = messages.iter().map(|id| format!("{BY}{id}"));
        for part in by.chain(shared.then(|| "shared".to_owned())) {
            lines.extend(["create ", at.as_str(), "/", &part, " ", have, "\n"]);
        }
        self.git(&["update-ref", "--stdin"], Some(&lines), None)?;
        Ok(())
    }

    /// The refs under `prefix` with their trees, in order.
    fn refs(&self, prefix: &str) -> Result<Vec<(String, String)>, String> {
        let format = "--format=%(refname) %(objectname)";
        let listed = self.git(&["for-each-ref", format, prefix], None, None)?;
        Ok(listed
            .lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(name, tree)| (name.to_owned(), tree.to_owned()))
            .collect())
    }

    /// The steps of a stack of `session`, the top one last.
    fn steps(&self, session: &str, stack: Stack) -> Result<Vec<Step>, String> {
        let mut steps: Vec<Step> = Vec::new();
        for (name, tree) in self.refs(&format!("refs/turns/{session}/{}", stack.name()))? {
            let Some((at, part)) = name.rsplit_once('/') else {
                continue;
            };
            if steps.last().is_none_or(|step| step.at != at) {
                steps.push(Step {
                    at: at.to_owned(),
                    want: String::new(),
                    have: String::new(),
                    shared: false,
                    messages: BTreeSet::new(),
                });
            }
            let step = steps.last_mut().expect("a step was pushed");
            match part {
                "want" => step.want = tree,
                "have" => step.have = tree,
                "shared" => step.shared = true,
                _ => step
                    .messages
                    .extend(part.strip_prefix(BY).map(str::to_owned)),
            }
        }
        match steps
            .iter()
            .find(|step| step.want.is_empty() || step.have.is_empty())
        {
            Some(step) => Err(format!("{} is not complete", step.at)),
            None => Ok(steps),
        }
    }

    /// What going from the files `current` back to before the first of
    /// `steps` would do. A file counts as changed since when it changed
    /// after the last of them or between two of them, even when that change
    /// is gone from the files and only the steps still hold it.
    fn check(&self, steps: &[Step], current: &str, changed: Changed) -> Result<Checked, String> {
        let (Some(first), Some(last)) = (steps.first(), steps.last()) else {
            return Err("there is nothing to restore".to_owned());
        };
        let (mut ours, mut since) = (BTreeSet::new(), self.changes(&last.have, current)?);
        for step in steps {
            let files = self.changes(&step.want, &step.have)?;
            if step.shared {
                since.extend(files.iter().cloned());
            }
            ours.extend(files);
        }
        let mut held = BTreeSet::new();
        for pair in steps.windows(2) {
            let between = self.changes(&pair[0].have, &pair[1].want)?;
            let gone = self.changes(&pair[1].want, current)?;
            held.extend(between.intersection(&gone).cloned());
            since.extend(between);
        }
        let differ = self.changes(current, &first.want)?;
        let mut files: BTreeSet<_> = ours.intersection(&differ).cloned().collect();
        let blocked = self.blocked(&files, current, &first.want)?;
        if changed == Changed::Overwrite {
            if !blocked.is_empty() {
                let blocked: Vec<_> = blocked.into_iter().collect();
                return Err(format!(
                    "kage has no copy of what is in the way of {}, so it does not replace it. \
                     Move it away first",
                    blocked.join(", ")
                ));
            }
            return Ok(Checked {
                files,
                left: BTreeSet::new(),
            });
        }
        let mut left: BTreeSet<_> = files
            .iter()
            .filter(|file| since.contains(*file) || blocked.contains(*file))
            .cloned()
            .collect();
        left.extend(held.intersection(&ours).cloned());
        if changed == Changed::Ask && !left.is_empty() {
            files.clear();
        }
        files.retain(|file| !left.contains(file));
        Ok(Checked { files, left })
    }

    /// Do what [`Self::check`] found for `steps`, and put it on the other
    /// stack so it can be taken back.
    fn write(
        &self,
        session: &str,
        stack: Stack,
        steps: &[Step],
        current: &str,
        checked: Checked,
    ) -> Result<Restored, String> {
        if let Some(first) = steps.first().filter(|_| !checked.files.is_empty()) {
            let source = format!("--source={}", first.want);
            let args = &[
                "restore",
                &source,
                "--staged",
                "--worktree",
                "--pathspec-from-file=-",
                "--pathspec-file-nul",
            ];
            self.git(args, Some(&joined(&checked.files)), None)?;
            let now = self.capture(None)?;
            let messages = steps
                .iter()
                .flat_map(|step| step.messages.iter().cloned())
                .collect();
            self.push(session, stack.other(), current, &now, false, &messages)?;
        }
        for step in steps {
            self.delete(&step.at, |_| true)?;
        }
        Ok(checked.into())
    }

    /// The files each of `steps` changed, in the same order.
    fn files_of(&self, steps: &[Step]) -> Result<Vec<Vec<String>>, String> {
        let pairs: Vec<_> = steps
            .iter()
            .map(|step| format!("{} {}\n", step.want, step.have))
            .collect();
        let args = &[
            "diff-tree",
            "-r",
            "-z",
            "--name-only",
            "--no-renames",
            "--stdin",
        ];
        let listed = self.git(args, Some(&pairs.concat()), None)?;
        let mut files = vec![Vec::new(); steps.len()];
        let mut next = 0;
        for mut name in listed.split('\0') {
            while let Some(rest) = pairs.get(next).and_then(|pair| name.strip_prefix(pair)) {
                (name, next) = (rest, next + 1);
            }
            if !name.is_empty()
                && let Some(of) = next.checked_sub(1)
            {
                files[of].push(name.to_owned());
            }
        }
        Ok(files)
    }

    /// Delete the refs whose names `gone` picks.
    fn delete(&self, prefix: &str, gone: impl Fn(&str) -> bool) -> Result<(), String> {
        let mut lines = String::new();
        for (name, _) in self.refs(prefix)? {
            if gone(&name) {
                lines.push_str("delete ");
                lines.push_str(&name);
                lines.push('\n');
            }
        }
        if !lines.is_empty() {
            self.git(&["update-ref", "--stdin"], Some(&lines), None)?;
        }
        Ok(())
    }

    /// Forget the turns older than [`KEPT`], and let git tidy up.
    fn expire(&self) -> Result<(), String> {
        let oldest = SystemTime::now()
            .checked_sub(KEPT)
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .unwrap_or_default()
            .as_millis();
        self.delete("refs/turns", |name| {
            let at = name.rsplit('/').nth(1).and_then(|at| at.parse().ok());
            at.is_none_or(|at: u128| at < oldest)
        })?;
        self.git(&["gc", "--auto", "--quiet"], None, None)?;
        Ok(())
    }
}

fn create_private(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// The directory name of the project at `root`.
fn digest(root: &Path) -> String {
    let bytes = sha2::Sha256::digest(root.as_os_str().as_encoded_bytes());
    let mut name = [0; 16];
    name.copy_from_slice(&bytes[..16]);
    format!("{:032x}", u128::from_be_bytes(name))
}

fn joined<T: AsRef<str>>(paths: &BTreeSet<T>) -> String {
    let mut text = String::new();
    for path in paths {
        text.push_str(path.as_ref());
        text.push('\0');
    }
    text
}

/// The mark of a running turn, a locked file that every kage process
/// sees. The lock ends with the process, so a crash leaves no turn
/// running.
struct Running {
    path: PathBuf,
    _lock: File,
}

impl Running {
    /// Mark a turn of `session` as running in `store`, which the caller
    /// holds. Turns that run at the same time are marked as shared.
    fn mark(store: &Store, session: &str) -> Result<Self, String> {
        let failed = |error: std::io::Error| format!("{}: {error}", store.git_dir.display());
        let others = store.running()?;
        let dir = store.git_dir.join("running");
        std::fs::create_dir_all(&dir).map_err(failed)?;
        let path = dir.join(format!("{session}-{}", std::process::id()));
        let lock = File::create(&path).map_err(failed)?;
        lock.lock().map_err(failed)?;
        let running = Self { path, _lock: lock };
        let shared = others
            .iter()
            .chain((!others.is_empty()).then_some(&running.path));
        for path in shared {
            File::create(path.with_extension(SHARED)).map_err(failed)?;
        }
        Ok(running)
    }

    /// Whether another turn ran at the same time.
    fn shared(&self) -> bool {
        self.path.with_extension(SHARED).exists()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.path.with_extension(SHARED));
        let _ = std::fs::remove_file(&self.path);
    }
}

/// A turn being watched.
pub(crate) struct Turn {
    store: Arc<Store>,
    session: String,
    message: MessageId,
    cancel: CancelFlag,
    before: Mutex<Before>,
}

enum Before {
    Starting(JoinHandle<Result<(Running, String), String>>),
    Taken(Running, String),
    Missing,
}

impl Turn {
    /// Start watching the turn of `session` in `workdir` that `message`
    /// begins. The first
    /// snapshot is taken on a thread of its own, so the model can be
    /// asked meanwhile. `None` where no snapshots are taken.
    pub(crate) fn begin(
        dir: &Path,
        workdir: &Path,
        env: &Environment,
        session: SessionId,
        message: MessageId,
        cancel: CancelFlag,
    ) -> Option<Self> {
        let store = Arc::new(Store::of(dir, workdir, env)?);
        if lock(&FAILED).contains(&store.root) {
            return None;
        }
        let session = session.to_string();
        let (theirs, stop, name) = (Arc::clone(&store), cancel.clone(), session.clone());
        let before = std::thread::spawn(move || {
            let _held = theirs.hold()?;
            theirs.prepare()?;
            let running = Running::mark(&theirs, &name)?;
            Ok((running, theirs.capture(Some(&stop))?))
        });
        Some(Self {
            store,
            session,
            message,
            cancel,
            before: Mutex::new(Before::Starting(before)),
        })
    }

    /// Wait until the files are safe to change. Returns why no snapshot
    /// could be taken, once.
    pub(crate) fn wait(&self) -> Option<String> {
        let mut before = lock(&self.before);
        let thread = match std::mem::replace(&mut *before, Before::Missing) {
            Before::Starting(thread) => thread,
            taken => {
                *before = taken;
                return None;
            }
        };
        match thread.join() {
            Ok(Ok((running, tree))) => {
                *before = Before::Taken(running, tree);
                None
            }
            Ok(Err(_)) if self.cancel.is_cancelled() => None,
            Ok(Err(error)) => Some(self.fail(&error)),
            Err(_) => Some(self.fail("the snapshot panicked")),
        }
    }

    /// Keep what the turn changed. Returns why it could not be kept.
    pub(crate) fn finish(&self) -> Option<String> {
        let before = std::mem::replace(&mut *lock(&self.before), Before::Missing);
        let (running, before) = match before {
            Before::Taken(running, before) => (running, before),
            Before::Starting(thread) => {
                let _ = thread.join();
                return None;
            }
            Before::Missing => return None,
        };
        let keep = || {
            let _held = self.store.hold()?;
            let after = self.store.capture(None)?;
            if after == before {
                return Ok(());
            }
            let shared = running.shared();
            let messages = BTreeSet::from([self.message.to_string()]);
            self.store.push(
                &self.session,
                Stack::Undo,
                &before,
                &after,
                shared,
                &messages,
            )?;
            self.store.expire()
        };
        keep().err().map(|error: String| self.fail(&error))
    }

    fn fail(&self, error: &str) -> String {
        lock(&FAILED).insert(self.store.root.clone());
        format!("/restore is off for this project: {error}")
    }
}

/// Put back the files the last turn of `session` changed, or with
/// `redo` undo the last restore.
///
/// # Errors
///
/// When a turn is running in the project, there is nothing to restore,
/// or git fails.
pub(crate) fn restore(
    dir: &Path,
    workdir: &Path,
    env: &Environment,
    session: SessionId,
    redo: bool,
    changed: Changed,
) -> Result<Restored, String> {
    let (stack, nothing) = if redo {
        (Stack::Redo, "there is no restore to redo")
    } else {
        (Stack::Undo, "no turn of this session changed files")
    };
    let (store, _held) = open(dir, workdir, env)?.ok_or(nothing)?;
    let session = session.to_string();
    let current = store.capture(None)?;
    while let Some(step) = store.steps(&session, stack)?.pop() {
        let steps = [step];
        let checked = store.check(&steps, &current, changed)?;
        let found = !checked.files.is_empty() || !checked.left.is_empty();
        if changed == Changed::Ask && !checked.left.is_empty() {
            return Ok(checked.into());
        }
        let restored = store.write(&session, stack, &steps, &current, checked)?;
        if found {
            return Ok(restored);
        }
    }
    Err(nothing.to_owned())
}

/// Hold the store of the project `workdir` is in, for a restore. `None`
/// when no snapshot was ever taken.
fn open(dir: &Path, workdir: &Path, env: &Environment) -> Result<Option<(Store, File)>, String> {
    let store = Store::of(dir, workdir, env).ok_or("files are only kept inside a repository")?;
    if !store.git_dir.join("HEAD").exists() {
        return Ok(None);
    }
    let held = store.hold()?;
    if !store.running()?.is_empty() {
        return Err("a turn is running in this project".to_owned());
    }
    store.prepare()?;
    Ok(Some((store, held)))
}

/// The files of several turns, checked and ready to be put back. It holds
/// the store, so no turn starts before it is written or dropped.
pub(crate) struct Rewind {
    store: Store,
    _held: File,
    session: String,
    steps: Vec<Step>,
    current: String,
    checked: Checked,
    changed: Changed,
}

impl Rewind {
    /// Check putting back the files as they were before the first turn of
    /// `session` that one of `messages` began. `None` when no such turn
    /// changed files.
    ///
    /// # Errors
    ///
    /// When a turn is running in the project or git fails.
    pub(crate) fn check(
        dir: &Path,
        workdir: &Path,
        env: &Environment,
        session: SessionId,
        messages: &BTreeSet<String>,
        changed: Changed,
    ) -> Result<Option<Self>, String> {
        let Some((store, held)) = open(dir, workdir, env)? else {
            return Ok(None);
        };
        let session = session.to_string();
        let mut steps = store.steps(&session, Stack::Undo)?;
        let first = |step: &Step| !step.messages.is_disjoint(messages);
        let Some(first) = steps.iter().position(first) else {
            return Ok(None);
        };
        steps.drain(..first);
        let current = store.capture(None)?;
        let checked = store.check(&steps, &current, changed)?;
        Ok(Some(Self {
            store,
            _held: held,
            session,
            steps,
            current,
            checked,
            changed,
        }))
    }

    /// The files that changed since, when it was told to ask about them.
    pub(crate) fn asks(&self) -> Option<Vec<String>> {
        let left = &self.checked.left;
        (self.changed == Changed::Ask && !left.is_empty()).then(|| left.iter().cloned().collect())
    }

    /// Write the files.
    ///
    /// # Errors
    ///
    /// When git fails.
    pub(crate) fn write(self) -> Result<Restored, String> {
        self.store.write(
            &self.session,
            Stack::Undo,
            &self.steps,
            &self.current,
            self.checked,
        )
    }
}

/// The files each turn of `session` changed, oldest first, as far as they
/// can still be put back.
///
/// # Errors
///
/// When git fails.
pub(crate) fn turns(
    dir: &Path,
    workdir: &Path,
    env: &Environment,
    session: SessionId,
) -> Result<Vec<TurnFiles>, String> {
    let Some(store) = Store::of(dir, workdir, env) else {
        return Ok(Vec::new());
    };
    if !store.git_dir.join("HEAD").exists() {
        return Ok(Vec::new());
    }
    let _held = store.hold()?;
    let steps = store.steps(&session.to_string(), Stack::Undo)?;
    let files = store.files_of(&steps)?;
    Ok(steps
        .into_iter()
        .zip(files)
        .map(|(step, files)| TurnFiles {
            messages: step.messages,
            files,
        })
        .collect())
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    struct Repo {
        dir: tempfile::TempDir,
        env: Environment,
    }

    impl Repo {
        /// A repository with one commit of `kept.txt`, `gone.txt` and
        /// `run.sh`.
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("home");
            std::fs::create_dir_all(dir.path().join("work")).unwrap();
            std::fs::create_dir(&home).unwrap();
            let vars = [
                ("PATH", std::env::var_os("PATH").unwrap()),
                ("HOME", home.into_os_string()),
            ];
            let env = vars.map(|(name, value)| (name.into(), value)).into();
            let repo = Self {
                dir,
                env: Environment::captured(env),
            };
            repo.write("kept.txt", b"one\n");
            repo.write("gone.txt", b"gone\n");
            repo.write("run.sh", b"#!/bin/sh\n");
            repo.sh("git init -q && git add . && \
                     git -c user.name=t -c user.email=t@example.com commit -qm first");
            repo
        }

        fn work(&self) -> PathBuf {
            self.dir.path().join("work")
        }

        fn write(&self, name: &str, bytes: &[u8]) {
            std::fs::write(self.work().join(name), bytes).unwrap();
        }

        fn read(&self, name: &str) -> Option<Vec<u8>> {
            std::fs::read(self.work().join(name)).ok()
        }

        fn sh(&self, script: &str) -> String {
            let args = &["-c", script];
            run_until(&self.env, &self.work(), "sh", args, GIT_TIMEOUT, None, None).unwrap()
        }

        fn begin(&self, session: SessionId) -> Turn {
            self.begin_with(session, MessageId::new())
        }

        fn begin_with(&self, session: SessionId, message: MessageId) -> Turn {
            let store = self.dir.path().join("store");
            let cancel = CancelFlag::new();
            let turn = Turn::begin(&store, &self.work(), &self.env, session, message, cancel);
            let turn = turn.unwrap();
            assert_eq!(turn.wait(), None);
            turn
        }

        fn turn(&self, session: SessionId, script: &str) {
            let turn = self.begin(session);
            self.sh(script);
            assert_eq!(turn.finish(), None);
        }

        /// Run a turn and return the message that began it.
        fn sent(&self, session: SessionId, script: &str) -> String {
            let message = MessageId::new();
            let turn = self.begin_with(session, message);
            self.sh(script);
            assert_eq!(turn.finish(), None);
            message.to_string()
        }

        fn rewind(
            &self,
            session: SessionId,
            messages: &[&String],
            changed: Changed,
        ) -> Result<Option<Rewind>, String> {
            let store = self.dir.path().join("store");
            let messages = messages.iter().map(|id| (*id).clone()).collect();
            Rewind::check(&store, &self.work(), &self.env, session, &messages, changed)
        }

        fn restore(
            &self,
            session: SessionId,
            redo: bool,
            changed: Changed,
        ) -> Result<Restored, String> {
            let store = self.dir.path().join("store");
            restore(&store, &self.work(), &self.env, session, redo, changed)
        }
    }

    #[test]
    fn a_turn_is_restored_and_redone_without_touching_the_users_repository() {
        let repo = Repo::new();
        let session = SessionId::new();
        let index = std::fs::read(repo.work().join(".git/index")).unwrap();
        repo.turn(
            session,
            "echo two > kept.txt; rm gone.txt; chmod +x run.sh; \
             mkdir -p 'new dir'; printf 'a\\000b' > 'new dir/bin'",
        );
        repo.turn(session, "echo three > kept.txt");

        repo.restore(session, false, Changed::Ask).unwrap();
        assert_eq!(repo.read("kept.txt").unwrap(), b"two\n");
        let restored = repo.restore(session, false, Changed::Ask).unwrap();
        assert_eq!(
            restored.files,
            ["gone.txt", "kept.txt", "new dir/bin", "run.sh"]
        );
        assert_eq!(repo.read("kept.txt").unwrap(), b"one\n");
        assert_eq!(repo.read("gone.txt").unwrap(), b"gone\n");
        assert_eq!(repo.read("new dir/bin"), None);
        let mode = |name| {
            repo.work()
                .join(name)
                .metadata()
                .unwrap()
                .permissions()
                .mode()
        };
        assert_eq!(mode("run.sh") & 0o111, 0);
        assert!(repo.restore(session, false, Changed::Ask).is_err());

        repo.restore(session, true, Changed::Ask).unwrap();
        assert_eq!(repo.read("kept.txt").unwrap(), b"two\n");
        assert_eq!(repo.read("gone.txt"), None);
        assert_eq!(repo.read("new dir/bin").unwrap(), b"a\0b");
        assert_ne!(mode("run.sh") & 0o111, 0);
        repo.restore(session, true, Changed::Ask).unwrap();
        assert_eq!(repo.read("kept.txt").unwrap(), b"three\n");
        assert_eq!(
            std::fs::read(repo.work().join(".git/index")).unwrap(),
            index
        );
    }

    #[test]
    fn a_rewind_takes_back_every_turn_from_a_prompt_on_and_redoes_them_at_once() {
        let repo = Repo::new();
        let session = SessionId::new();
        repo.sent(session, "echo two > kept.txt");
        let second = repo.sent(session, "echo three > kept.txt; echo x > new.txt");
        let third = repo.sent(session, "rm gone.txt; echo four > kept.txt");

        let store = repo.dir.path().join("store");
        let listed = turns(&store, &repo.work(), &repo.env, session).unwrap();
        let files: Vec<_> = listed.iter().map(|turn| turn.files.clone()).collect();
        assert_eq!(
            files,
            [
                vec!["kept.txt"],
                vec!["kept.txt", "new.txt"],
                vec!["gone.txt", "kept.txt"]
            ]
        );
        assert!(listed[2].messages.contains(&third));

        let rewind = repo.rewind(session, &[&second, &third], Changed::Ask);
        let restored = rewind.unwrap().unwrap().write().unwrap();
        assert_eq!(restored.files, ["gone.txt", "kept.txt", "new.txt"]);
        assert_eq!(repo.read("kept.txt").unwrap(), b"two\n");
        assert_eq!(repo.read("new.txt"), None);

        repo.restore(session, true, Changed::Ask).unwrap();
        assert_eq!(repo.read("kept.txt").unwrap(), b"four\n");
        assert_eq!(repo.read("gone.txt"), None);
        let again = repo.rewind(session, &[&third], Changed::Ask).unwrap();
        assert!(again.is_some(), "the turns can be rewound again");
    }

    #[test]
    fn a_rewind_asks_about_edits_made_between_its_turns() {
        let repo = Repo::new();
        let session = SessionId::new();
        let first = repo.sent(session, "echo two > kept.txt");
        repo.write("gone.txt", b"mine\n");
        let second = repo.sent(session, "echo three > gone.txt");
        let unknown = MessageId::new().to_string();
        let none = repo.rewind(session, &[&unknown], Changed::Ask).unwrap();
        assert!(none.is_none());

        let asks = repo.rewind(session, &[&first, &second], Changed::Ask);
        assert_eq!(asks.unwrap().unwrap().asks().unwrap(), ["gone.txt"]);
        assert_eq!(repo.read("kept.txt").unwrap(), b"two\n");

        let keep = repo.rewind(session, &[&first, &second], Changed::Keep);
        let kept = keep.unwrap().unwrap().write().unwrap();
        assert_eq!(
            (kept.files, kept.changed),
            (vec!["kept.txt".to_owned()], vec!["gone.txt".to_owned()])
        );
        assert_eq!(repo.read("gone.txt").unwrap(), b"three\n");
    }

    #[test]
    fn a_rewind_names_a_file_only_the_steps_still_hold() {
        let repo = Repo::new();
        let session = SessionId::new();
        let first = repo.sent(session, "echo two > kept.txt");
        repo.write("notes.txt", b"mine\n");
        let second = repo.sent(session, "rm notes.txt");
        let asks = repo.rewind(session, &[&first, &second], Changed::Ask);
        assert_eq!(asks.unwrap().unwrap().asks().unwrap(), ["notes.txt"]);
        repo.restore(session, false, Changed::Ask).unwrap();
        assert_eq!(repo.read("notes.txt").unwrap(), b"mine\n");
    }

    #[test]
    fn a_file_changed_since_is_only_overwritten_when_told_to() {
        let repo = Repo::new();
        let session = SessionId::new();
        repo.turn(session, "echo two > kept.txt; echo two > gone.txt");
        repo.write("kept.txt", b"mine\n");

        let asked = repo.restore(session, false, Changed::Ask).unwrap();
        assert_eq!(
            (asked.files.len(), asked.changed),
            (0, vec!["kept.txt".to_owned()])
        );
        assert_eq!(repo.read("gone.txt").unwrap(), b"two\n");

        let kept = repo.restore(session, false, Changed::Keep).unwrap();
        assert_eq!(kept.files, ["gone.txt"]);
        assert_eq!(repo.read("kept.txt").unwrap(), b"mine\n");

        repo.turn(session, "echo three > kept.txt");
        repo.write("kept.txt", b"mine again\n");
        repo.restore(session, false, Changed::Overwrite).unwrap();
        assert_eq!(repo.read("kept.txt").unwrap(), b"mine\n");
        repo.restore(session, true, Changed::Ask).unwrap();
        assert_eq!(repo.read("kept.txt").unwrap(), b"mine again\n");
    }

    #[test]
    fn secrets_ignored_and_large_new_files_are_not_kept() {
        let repo = Repo::new();
        let session = SessionId::new();
        repo.sh(
            "echo SECRET=1 > .env; git add -f .env; echo '*.log' > .gitignore; \
                 echo '*.note' > .git/info/exclude",
        );
        repo.turn(
            session,
            "echo SECRET=2 > .env; echo x > a.log; echo x > a.note; echo x > ok; \
             head -c 2097153 /dev/zero > large; head -c 2097152 /dev/zero > fits",
        );
        let restored = repo.restore(session, false, Changed::Ask).unwrap();
        assert_eq!(restored.files, ["fits", "ok"]);
        for left in ["a.log", "a.note", "large"] {
            assert!(repo.read(left).is_some(), "{left}");
        }
        assert_eq!(repo.read(".env").unwrap(), b"SECRET=2\n");
    }

    #[test]
    fn a_turn_beside_another_session_asks_first_and_blocks_a_restore() {
        let repo = Repo::new();
        let (one, two) = (SessionId::new(), SessionId::new());
        let first = repo.begin(one);
        let second = repo.begin(two);
        repo.sh("echo two > kept.txt");
        assert_eq!(first.finish(), None);
        let error = repo.restore(one, false, Changed::Ask).unwrap_err();
        assert!(error.contains("a turn is running"), "{error}");
        assert_eq!(second.finish(), None);
        let asked = repo.restore(one, false, Changed::Ask).unwrap();
        assert_eq!(asked.changed, ["kept.txt"]);
        assert_eq!(repo.read("kept.txt").unwrap(), b"two\n");
    }

    #[test]
    fn a_file_kage_has_no_copy_of_is_never_replaced() {
        let repo = Repo::new();
        let session = SessionId::new();
        repo.turn(session, "rm kept.txt gone.txt");
        repo.sh("echo kept.txt > .git/info/exclude; echo mine > kept.txt; \
                 echo gone.txt/cache >> .git/info/exclude; mkdir gone.txt; echo x > gone.txt/cache");
        let asked = repo.restore(session, false, Changed::Ask).unwrap();
        assert_eq!(asked.changed, ["gone.txt", "kept.txt"]);
        let error = repo
            .restore(session, false, Changed::Overwrite)
            .unwrap_err();
        assert!(error.contains("gone.txt, kept.txt"), "{error}");
        assert_eq!(repo.read("kept.txt").unwrap(), b"mine\n");
        assert!(repo.read("gone.txt/cache").is_some());
    }

    #[test]
    fn jj_metadata_and_filtered_files_are_left_alone() {
        let repo = Repo::new();
        let session = SessionId::new();
        repo.sh(
            "mkdir .jj; echo 1 > .jj/state; echo '*.enc filter=crypt' > .gitattributes; \
                 echo secret > a.enc",
        );
        repo.turn(
            session,
            "echo 2 > .jj/state; echo changed > a.enc; echo two > kept.txt",
        );
        let restored = repo.restore(session, false, Changed::Ask).unwrap();
        assert_eq!(restored.files, ["kept.txt"]);
        assert_eq!(repo.read(".jj/state").unwrap(), b"2\n");
        assert_eq!(repo.read("a.enc").unwrap(), b"changed\n");
    }

    #[test]
    fn line_endings_come_back_as_the_repository_has_them() {
        let repo = Repo::new();
        let session = SessionId::new();
        repo.sh("git config core.autocrlf true; printf 'one\\r\\n' > kept.txt; git add kept.txt");
        repo.turn(session, "printf 'two\\r\\n' > kept.txt");
        repo.restore(session, false, Changed::Ask).unwrap();
        assert_eq!(repo.read("kept.txt").unwrap(), b"one\r\n");
    }

    #[test]
    fn a_cancelled_snapshot_does_not_turn_restoring_off() {
        let repo = Repo::new();
        let session = SessionId::new();
        let cancel = CancelFlag::new();
        cancel.cancel();
        let store = repo.dir.path().join("store");
        let message = MessageId::new();
        let turn = Turn::begin(&store, &repo.work(), &repo.env, session, message, cancel).unwrap();
        assert_eq!(turn.wait(), None);
        assert_eq!(turn.finish(), None);
        repo.turn(session, "echo two > kept.txt");
        assert!(repo.restore(session, false, Changed::Ask).is_ok());
    }
}
