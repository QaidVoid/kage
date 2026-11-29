//! `kage fork` reports the new session when stdout cannot be written.

#![cfg(target_os = "linux")]

use std::fs::File;
use std::process::Command;

use chrono::Utc;
use kage_core::{Content, Message, Role};
use kage_session::{
    EntryId, FORMAT_VERSION, Header, MessageEntry, SessionEntry, SessionId, SessionWriter,
};

#[test]
fn fork_names_the_new_session_when_stdout_fails() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("data/kage/sessions");
    let project = kage_session::layout::project_dir(
        &root,
        dir.path(),
        kage_core::config::SessionGrouping::Repo,
    );
    std::fs::create_dir_all(&project).unwrap();
    let session = SessionId::new();
    let src = project.join(format!("{session}.jsonl"));
    let header = Header {
        version: FORMAT_VERSION,
        session,
        id: EntryId::new(),
        ts: Utc::now(),
        cwd: dir.path().to_path_buf(),
        model: "fake/small".into(),
        system_prompt: String::new(),
        backend: None,
        parent_session: None,
        parent_entry: None,
    };
    let message = MessageEntry {
        id: EntryId::new(),
        ts: Utc::now(),
        message: std::sync::Arc::new(Message::new(
            Role::User,
            vec![Content::Text {
                text: "hello".to_owned(),
            }],
            None,
        )),
        usage: None,
    };
    let at = message.id.to_string();
    let mut writer = SessionWriter::create(&src, header).unwrap();
    writer.append(&SessionEntry::Message(message)).unwrap();
    drop(writer);

    let output = Command::new(env!("CARGO_BIN_EXE_kage"))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir.path())
        .env("XDG_RUNTIME_DIR", dir.path().join("runtime"))
        .env("XDG_DATA_HOME", dir.path().join("data"))
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("XDG_STATE_HOME", dir.path().join("state"))
        .env("XDG_CACHE_HOME", dir.path().join("cache"))
        .current_dir(dir.path())
        .args(["fork", &session.to_string(), "--at", &at])
        .stdout(File::create("/dev/full").unwrap())
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "fork succeeded: {stderr}");
    assert!(
        !stderr.contains("panicked"),
        "fork panicked on a failed stdout write: {stderr}"
    );

    let forked = std::fs::read_dir(&project)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .find(|path| path.file_name() != src.file_name())
        .expect("the fork file was not created");
    let id = forked.file_stem().unwrap().to_string_lossy();
    assert!(
        stderr.contains(id.as_ref()),
        "stderr does not name the fork {id}: {stderr}"
    );
}
