//! What several unit tests share.

use std::path::Path;

/// Runs `test` with an empty home directory, which it gets the path of.
/// Settings are in `config` there, and data, state and caches in `data`,
/// `state` and `cache`.
///
/// Tests that change the environment take turns, here and in
/// [`temp_env`].
pub(crate) fn in_home(test: impl FnOnce(&Path)) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let vars = [
        ("HOME", Some(root.clone())),
        ("XDG_CONFIG_HOME", Some(root.join("config"))),
        ("XDG_DATA_HOME", Some(root.join("data"))),
        ("XDG_STATE_HOME", Some(root.join("state"))),
        ("XDG_CACHE_HOME", Some(root.join("cache"))),
    ];
    temp_env::with_vars(vars, || test(&root));
}
