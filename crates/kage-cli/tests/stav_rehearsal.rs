//! The dormant Stav paths, rehearsed through the shipped binary and in
//! process: startup touches no cache, the flag is hidden from help,
//! the rehearsal route writes the Stav catalog cache and only it, and
//! an artifact's documented endpoints never set a request destination.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::SystemTime;

use kage_core::{Content, Effort, Efforts, Message, Modalities, Modality, Reasoning, Role};
use kage_provider::catalog::source;
use kage_provider::catalog::stav::{self, Artifact, CATALOG_SCHEMA_VERSION};
use kage_provider::compat::{CompatKind, CompatProvider};
use kage_provider::{ProviderEvent, ProviderModel, StreamRequest};

/// One isolated environment: its own HOME and XDG directories, a
/// config with `[models] auto_refresh = false`, and a cache directory
/// seeded with the legacy caches and their Stav destinations.
struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn fresh() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config/kage");
        fs::create_dir_all(&config).unwrap();
        fs::write(
            config.join("config.toml"),
            "[models]\nauto_refresh = false\n",
        )
        .unwrap();
        Self { dir }
    }

    fn cache(&self) -> PathBuf {
        let root = self.dir.path().join("cache/kage");
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn seed(&self, name: &str, body: &str) -> PathBuf {
        let path = self.cache().join(name);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(&path, body).unwrap();
        path
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kage"));
        command
            .args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.dir.path())
            .env("XDG_CACHE_HOME", self.dir.path().join("cache"))
            .env("XDG_CONFIG_HOME", self.dir.path().join("config"))
            .env("XDG_DATA_HOME", self.dir.path().join("data"))
            .env("XDG_STATE_HOME", self.dir.path().join("state"))
            .current_dir(self.dir.path())
            .stdin(Stdio::null());
        command
    }
}

/// Every file under `root`: bytes and modification time, so a command
/// that rewrites or touches a cache shows up either way.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, (Vec<u8>, SystemTime)> {
    let mut files = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(meta) = entry.metadata() {
                let modified = meta.modified().unwrap();
                let body = fs::read(&path).unwrap();
                files.insert(path, (body, modified));
            }
        }
    }
    files
}

/// `--help`, `--version` and a listing command create and change
/// nothing: no legacy cache, no Stav destination, no new file.
#[test]
fn startup_creates_and_changes_nothing() {
    let env = Env::fresh();
    let models = env.seed(
        "models.json",
        r#"{"anthropic": {"name": "Anthropic", "models": {
            "a": {"id": "a", "name": "A", "tool_call": true}}}}"#,
    );
    env.seed(
        "models.json.etag",
        "\"v1\"\nabc\nhttps://catalog.example/catalog.json\n",
    );
    env.seed(
        "providers/lab.json",
        r#"{"url": "https://lab.example/models.json", "models": [
            {"id": "a", "name": "A"}]}"#,
    );
    env.seed(
        "chatgpt-models.json",
        r#"{"models": [{"slug": "gpt-6-sol"}]}"#,
    );
    env.seed("models.cache.stav", "version = 1\nproviders = exact({})\n");
    let before = snapshot(env.dir.path());

    for args in [
        vec!["--help"],
        vec!["--version"],
        vec!["models", "refresh", "--help"],
        vec!["plugin", "list"],
    ] {
        let output = env.command(&args).output().unwrap();
        assert!(
            output.status.success(),
            "{args:?} failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            snapshot(env.dir.path()),
            before,
            "{args:?} created or changed a file"
        );
    }
    assert!(models.exists());
}

/// The dormant flag is hidden: neither the top-level help nor the
/// `models refresh` help mentions it.
#[test]
fn the_stav_flag_is_hidden_from_help() {
    let env = Env::fresh();
    for args in [vec!["--help"], vec!["models", "refresh", "--help"]] {
        let output = env.command(&args).output().unwrap();
        let help = String::from_utf8_lossy(&output.stdout);
        assert!(!help.contains("--stav"), "{args:?} shows the flag: {help}");
    }
}

/// The frozen catalog fixture, resolved from the crate's own directory
/// so the test never depends on the working directory.
fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/catalog.json")
}

/// The published artifact for the frozen fixture, staged at test time.
fn staged_artifact(dir: &Path) -> (PathBuf, usize) {
    let json = fs::read_to_string(fixture_path()).unwrap();
    let providers = source::parse(&json).unwrap();
    let count: usize = providers.iter().map(|p| p.models.len()).sum();
    let text = stav::render_catalog(CATALOG_SCHEMA_VERSION, &providers).unwrap();
    let path = dir.join("catalog.stav");
    fs::write(&path, &text).unwrap();
    (path, count)
}

/// The rehearsal route reads the staged artifact and writes the Stav
/// catalog cache, and only it: no JSON cache appears, and the caches
/// the other legs own stay absent without a login or a custom provider.
#[test]
fn the_rehearsal_route_writes_the_stav_catalog_cache() {
    let env = Env::fresh();
    let (artifact, count) = staged_artifact(env.dir.path());
    let source = format!("file://{}", artifact.display());
    let output = env
        .command(&["models", "refresh", "--stav", "--source", &source])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "refresh failed: {stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let dest = env.cache().join("models.cache.stav");
    assert!(
        stdout.starts_with(&format!("wrote {count} models to ")),
        "{stdout}"
    );
    assert!(stdout.trim_end().ends_with("models.cache.stav"), "{stdout}");

    let cache = stav::read_cache(&fs::read_to_string(&dest).unwrap()).unwrap();
    let providers = stav::providers(&Artifact {
        version: cache.version,
        providers: cache.providers,
    });
    assert_eq!(
        providers.iter().map(|p| p.models.len()).sum::<usize>(),
        count
    );
    assert!(!env.cache().join("models.json").exists(), "no JSON cache");
    assert!(!dest.with_file_name("models.cache.stav.etag").exists());
    assert!(!env.cache().join("chatgpt-models.json").exists());
    assert!(!env.cache().join("chatgpt.cache.stav").exists());
    assert!(!env.cache().join("providers").exists());
}

/// A JSON body through the rehearsal route is refused whole: the strict
/// read does not parse JSON, and nothing is written.
#[test]
fn the_rehearsal_route_refuses_a_json_body() {
    let env = Env::fresh();
    let source = format!("file://{}", fixture_path().display());
    let output = env
        .command(&["models", "refresh", "--stav", "--source", &source])
        .output()
        .unwrap();
    assert!(!output.status.success(), "a JSON catalog must not convert");
    assert!(!env.cache().join("models.cache.stav").exists());
}

/// Answers one request on `listener` with a complete Anthropic SSE
/// turn, returning the request it read.
fn serve_anthropic_turn(listener: &std::net::TcpListener) -> String {
    let (mut stream, _) = listener.accept().unwrap();
    let mut request = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let read = stream.read(&mut buf).unwrap_or(0);
        request.extend_from_slice(&buf[..read]);
        let head_end = request.windows(4).position(|window| window == b"\r\n\r\n");
        let Some(head_end) = head_end else {
            continue;
        };
        let length = String::from_utf8_lossy(&request[..head_end])
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0);
        if request.len() >= head_end + 4 + length {
            break;
        }
    }
    let reply = "event: message_start\ndata: {\"message\":{\"usage\":{\"input_tokens\":5}}}\n\n\
         event: content_block_start\ndata: {\"index\":0,\"content_block\":{\"type\":\"text\"}}\n\n\
         event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"pong\"}}\n\n\
         event: content_block_stop\ndata: {\"index\":0}\n\n\
         event: message_delta\ndata: {\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n\
         event: message_stop\ndata: {}\n\n";
    write!(
        stream,
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
        reply.len()
    )
    .unwrap();
    String::from_utf8(request).unwrap()
}

/// The api-documentation rule through the Stav reader: the conversion
/// carries the artifact's documented endpoint for the listing, and an
/// actual provider request goes to the endpoint the provider is built
/// with, never to the documented one.
#[test]
fn the_documented_endpoint_never_sets_a_request_destination() {
    let artifact_text = stav::render_catalog(
        CATALOG_SCHEMA_VERSION,
        &[source::SourceProvider {
            id: "zai".to_owned(),
            name: "Z.AI".to_owned(),
            api: None,
            models: vec![source::SourceModel {
                id: "glm-test".to_owned(),
                name: "GLM Test".to_owned(),
                context: Some(400_000),
                input_limit: None,
                output: Some(32_000),
                reasoning: Reasoning::Effort {
                    efforts: Efforts::of(&[Effort::Low, Effort::High]),
                    toggle: false,
                },
                input: Modalities::of(&[Modality::Text]),
                produces: Modalities::of(&[]),
                interleaved: None,
                release_date: None,
                cost: None,
            }],
        }],
    )
    .unwrap();
    // The producer publishes the documented endpoint under the same
    // catalog key the artifact carries.
    let artifact_text = artifact_text.replace(
        "api    = none,",
        "api    = \"https://api.z.ai/api/paas/v4\",",
    );
    let artifact: Artifact = stav::read_artifact(&artifact_text).unwrap();
    let providers = stav::providers(&artifact);
    assert_eq!(providers.len(), 1);
    assert_eq!(
        providers[0].api.as_deref(),
        Some("https://api.z.ai/api/paas/v4"),
        "the listing carries the documented endpoint"
    );

    let models: Vec<ProviderModel> = providers[0]
        .models
        .iter()
        .map(|m| ProviderModel {
            id: m.id.clone(),
            name: m.name.clone(),
            context: m.context,
            input_limit: m.input_limit,
            max_output: m.output.and_then(|o| u32::try_from(o).ok()),
            reasoning: m.reasoning,
            input: m.input,
            produces: m.produces,
            interleaved: m.interleaved,
            release_date: m.release_date.clone(),
            cost: m.cost,
        })
        .collect();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || serve_anthropic_turn(&listener));
    let configured = CompatProvider {
        id: "zai",
        display_name: "Z.AI",
        base_url: "https://api.z.ai/api/paas/v4",
        kind: CompatKind::Anthropic,
    }
    .build_with_models(
        "key",
        format!("http://127.0.0.1:{port}"),
        BTreeMap::new(),
        models,
    );
    let request = StreamRequest::new(
        "glm-test",
        vec![Arc::new(Message::new(
            Role::User,
            vec![Content::Text {
                text: "Reply with exactly the word: pong".to_owned(),
            }],
            None,
        ))],
    );
    let events: Vec<_> = configured
        .stream(request, &kage_core::CancelFlag::new())
        .expect("the request goes out")
        .collect();
    let sent = server.join().unwrap();
    assert!(
        sent.starts_with("POST /v1/messages HTTP/1.1\r\n"),
        "the request hit the configured endpoint: {sent}"
    );
    assert!(
        sent.to_lowercase().contains("host: 127.0.0.1"),
        "the request went to the local endpoint, not the documented one: {sent}"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Ok(ProviderEvent::TextDelta { .. }))),
        "the turn completed: {events:?}"
    );
}
