//! Print-mode resume behavior through the real CLI.

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use kage_core::config::SessionGrouping;
use kage_session::{
    Custom, EntryId, FORMAT_VERSION, Header, SessionEntry, SessionId, SessionWriter,
    ThinkingLevelChange,
};
use serde_json::{Value, json};

/// One scripted OpenAI-compatible response body.
type Script = Vec<String>;

/// A local provider that answers each connection with the next scripted
/// SSE body and keeps every request body it read.
struct Provider {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl Provider {
    fn start(scripts: Script) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            for body in scripts {
                let deadline = Instant::now() + Duration::from_secs(20);
                let stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            if Instant::now() > deadline {
                                return;
                            }
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => return,
                    }
                };
                let _ = read_request(&stream).map(|request| {
                    seen.lock().unwrap().push(request);
                });
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let mut writer = &stream;
                let _ = writer.write_all(response.as_bytes());
                let _ = writer.flush();
            }
        });
        Self { addr, requests }
    }

    fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }
}

/// Read one request and return its JSON body. Blocking is set first,
/// because on macOS and Windows a socket accepted from a non-blocking
/// listener is non-blocking too.
fn read_request(stream: &TcpStream) -> std::io::Result<Value> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut length = 0;
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    Ok(serde_json::from_slice(&body).unwrap())
}

fn tool_turn(name: &str, input: &Value) -> String {
    let arguments = input.to_string();
    format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1",
            "type":"function","function":{"name":name,"arguments":arguments}}]}}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],
            "usage":{"prompt_tokens":1,"completion_tokens":1}})
    )
}

fn text_turn(text: &str) -> String {
    format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,"delta":{"role":"assistant","content":text}}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":1,"completion_tokens":1}})
    )
}

struct Env {
    dir: tempfile::TempDir,
    provider: Provider,
}

impl Env {
    fn new(scripts: Script) -> Self {
        let provider = Provider::start(scripts);
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config/kage");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            config.join("kage.config.stav"),
            format!(
                "provider.default_model = \"fake/small\"\n\
                 providers.custom.fake.base_url = \"http://{}/v1\"\n\
                 providers.custom.fake.api_key_env = \"\"\n\
                 providers.custom.fake.models = [{{ id = \"small\", name = \"Small\" }}]\n\
                 models.auto_refresh = false\n",
                provider.addr
            ),
        )
        .unwrap();
        Self { dir, provider }
    }

    fn with_thinking(self, level: &str) -> Self {
        self.with_setting(&format!("ui.thinking_level = \"{level}\""))
    }

    fn with_setting(self, line: &str) -> Self {
        let path = self.dir.path().join("config/kage/kage.config.stav");
        let mut text = std::fs::read_to_string(&path).unwrap();
        let _ = writeln!(text, "{line}");
        std::fs::write(&path, text).unwrap();
        self
    }

    fn session(&self, entries: &[SessionEntry]) -> (SessionId, std::path::PathBuf) {
        let root = self.dir.path().join("data/kage/sessions");
        let project =
            kage_session::layout::project_dir(&root, self.dir.path(), SessionGrouping::Repo);
        std::fs::create_dir_all(&project).unwrap();
        let session = SessionId::new();
        let path = project.join(format!("{session}.jsonl"));
        let header = Header {
            version: FORMAT_VERSION,
            session,
            id: EntryId::new(),
            ts: Utc::now(),
            cwd: self.dir.path().to_path_buf(),
            model: "fake/small".into(),
            system_prompt: String::new(),
            backend: None,
            parent_session: None,
            parent_entry: None,
        };
        let mut writer = SessionWriter::create(&path, header).unwrap();
        for entry in entries {
            writer.append(entry).unwrap();
        }
        drop(writer);
        (session, path)
    }

    fn resume(&self, session: &SessionId, prompt: &str, no_session: bool) -> std::process::Output {
        let root = self.dir.path();
        let mut command = Command::new(env!("CARGO_BIN_EXE_kage"));
        if no_session {
            command.arg("--no-session");
        }
        command.env_clear();
        // Windows cannot open a socket in a process started without
        // SystemRoot (WSAEPROVIDERFAILEDINIT).
        if let Some(system_root) = std::env::var_os("SystemRoot") {
            command.env("SystemRoot", system_root);
        }
        command
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root)
            .env("XDG_RUNTIME_DIR", root.join("runtime"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .current_dir(root)
            .args(["resume", &session.to_string(), "-p", prompt])
            .output()
            .unwrap()
    }
}

fn custom(kind: &str, data: Value) -> SessionEntry {
    SessionEntry::Custom(Custom {
        id: EntryId::new(),
        ts: Utc::now(),
        kind: kind.to_owned(),
        data,
    })
}

fn thinking(level: &str) -> SessionEntry {
    SessionEntry::ThinkingLevelChange(ThinkingLevelChange {
        id: EntryId::new(),
        ts: Utc::now(),
        level: level.to_owned(),
    })
}

#[test]
fn print_resume_keeps_plan_mode_and_thinking_level() {
    let write = json!({"path": "target.txt", "content": "changed"});
    let env = Env::new(vec![tool_turn("write", &write), text_turn("done")]);
    let (session, _) = env.session(&[
        thinking("high"),
        custom("kage:plan_mode", json!({"on": true})),
    ]);

    let output = env.resume(&session, "make the change", false);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "resume failed: {stderr}\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        !env.dir.path().join("target.txt").exists(),
        "plan mode did not keep the write refused"
    );

    let requests = env.provider.requests();
    assert!(!requests.is_empty(), "the provider saw no request");
    assert_eq!(
        requests[0]["reasoning_effort"], "high",
        "the recorded thinking level did not reach the request: {}",
        requests[0]
    );
}

#[test]
fn print_resume_seeds_the_configured_thinking_default() {
    let env = Env::new(vec![text_turn("done")]).with_thinking("high");
    let (session, _) = env.session(&[]);

    let output = env.resume(&session, "hello", false);
    assert!(
        output.status.success(),
        "resume failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = env.provider.requests();
    assert!(!requests.is_empty(), "the provider saw no request");
    assert_eq!(
        requests[0]["reasoning_effort"], "high",
        "the configured default did not reach the request: {}",
        requests[0]
    );
}

#[test]
fn print_resume_keeps_an_explicit_automatic_thinking_level() {
    let env = Env::new(vec![text_turn("done")]).with_thinking("high");
    let (session, _) = env.session(&[thinking("default")]);

    let output = env.resume(&session, "hello", false);
    assert!(
        output.status.success(),
        "resume failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = env.provider.requests();
    assert!(!requests.is_empty(), "the provider saw no request");
    assert!(
        requests[0].get("reasoning_effort").is_none(),
        "an explicitly automatic level fell back to the configured default: {}",
        requests[0]
    );
}

#[test]
fn print_resume_without_session_leaves_the_recording_unchanged() {
    // Each resume spends two connections: its run, then the title it
    // asks for afterwards.
    let env = Env::new(vec![
        text_turn("one"),
        text_turn("titled one"),
        text_turn("two"),
        text_turn("titled two"),
    ]);
    let (quiet, quiet_path) = env.session(&[]);
    let (recorded, recorded_path) = env.session(&[]);
    let before = std::fs::read(&quiet_path).unwrap();
    let recorded_before = std::fs::read(&recorded_path).unwrap();

    let output = env.resume(&quiet, "hello", true);
    assert!(
        output.status.success(),
        "resume failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read(&quiet_path).unwrap(),
        before,
        "--no-session appended to the recording"
    );

    let output = env.resume(&recorded, "hello", false);
    assert!(
        output.status.success(),
        "resume failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_ne!(
        std::fs::read(&recorded_path).unwrap(),
        recorded_before,
        "the control run did not record the resumed turn"
    );
}

/// The result sent to the model is within the limits of the config and has
/// the last lines of the command. The session keeps all of them.
#[cfg(unix)]
#[test]
fn a_long_command_is_cut_to_the_configured_limit_and_saved_with_the_session() {
    let command = "i=1; while [ $i -le 3000 ]; do echo \"row $i\"; i=$((i+1)); done; exit 3";
    let env = Env::new(vec![
        tool_turn("shell", &json!({"command": command})),
        text_turn("done"),
    ])
    .with_setting("tools.max_output_lines = 40")
    .with_setting("permissions.tools.shell.default = \"allow\"");
    let (session, path) = env.session(&[]);
    let output = env.resume(&session, "run it", false);
    assert!(
        output.status.success(),
        "resume failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = env.provider.requests();
    let messages = requests[1]["messages"].as_array().unwrap();
    let result = messages.iter().find(|m| m["role"] == "tool").unwrap()["content"]
        .as_str()
        .unwrap();
    assert_eq!(result.lines().count(), 40, "{result}");
    assert!(result.starts_with("stdout:\nrow 1\n"), "{result}");
    assert!(result.contains("\nrow 2999\nrow 3000\n"), "{result}");
    assert!(result.contains("exit: 3"), "{result}");

    let saved = path.with_extension("").join("output/call_1.txt");
    assert!(result.contains(saved.to_str().unwrap()), "{result}");
    let saved = std::fs::read_to_string(saved).unwrap();
    for row in 1..=3_000 {
        assert!(
            saved.contains(&format!("\nrow {row}\n")),
            "{row} is missing"
        );
    }
}

#[test]
fn a_print_run_lets_packages_finish_before_it_exits() {
    let env = Env::new(vec![text_turn("done"), text_turn("titled")]);
    let config = env.dir.path().join("config/kage");
    let mut text = std::fs::read_to_string(config.join("kage.config.stav")).unwrap();
    text.push_str("plugins.capabilities.mark = [\"hook_events\", \"session_write\"]\n");
    std::fs::write(config.join("kage.config.stav"), text).unwrap();
    let dir = config.join("plugins/mark");
    std::fs::create_dir_all(dir.join("modules")).unwrap();
    for (file, source) in [
        ("stav.pkg.stav", "name = \"mark\"\nversion = \"0.1.0\"\n"),
        (
            "kage.plugin.stav",
            "descriptor_version = 1\napi = 1\ncapabilities = [hook_events, session_write]\n\
             hooks = { done = { event = \"agent_end\" } }\n",
        ),
        (
            "init.stav",
            "import \"./modules/m.stav\" as m\nhook done { run = m.done }\n",
        ),
        (
            "modules/m.stav",
            "fn done(p: Str) -> List<Effect> = [append(\"marked\")]\n",
        ),
    ] {
        std::fs::write(dir.join(file), source).unwrap();
    }
    let (session, path) = env.session(&[]);
    let output = env.resume(&session, "hello", false);
    assert!(
        output.status.success(),
        "resume failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(std::fs::read_to_string(path).unwrap().contains("marked"));
}
