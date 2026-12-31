//! What packages reach outside kage: files, web servers and programs.
//!
//! Each request answers with a value of the package interface, and a
//! request that fails answers with its `failed` variant, so the package
//! decides what to do about it.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use kage_core::environment::Environment;
use kage_core::fsutil;
use kage_tools::{is_sensitive, resolve_under, ssrf};
use stav::Value;

use super::process;
use crate::effects::{Http, Program};

/// The largest file a package may read.
const FILE_BYTES: u64 = 2_000_000;

/// The largest response body a package gets. The rest is dropped.
const BODY_BYTES: u64 = 2_000_000;

/// Sent unless the package names its own.
const USER_AGENT: &str = "kage-plugin";

/// Where a package's requests run.
#[derive(Clone)]
pub(super) struct Outside {
    /// The project directory, which files stay inside.
    pub(super) workdir: PathBuf,
    /// The environment programs start with.
    pub(super) environment: Environment,
    /// Ends every request once set.
    pub(super) stop: Arc<AtomicBool>,
}

/// A variant of the package interface.
pub(super) fn variant(ty: &str, name: &str, fields: Vec<(&str, Value)>) -> Value {
    let fields = fields.into_iter().map(|(key, v)| (key.to_owned(), v));
    Value::Variant {
        ty: ty.to_owned(),
        name: name.to_owned(),
        fields: Some(fields.collect()),
    }
}

/// The answer of a request that did not work.
pub(super) fn failed(ty: &str, error: String) -> Value {
    variant(ty, "failed", vec![("error", Value::Str(error))])
}

fn text(bytes: &[u8]) -> Value {
    Value::Str(String::from_utf8_lossy(bytes).into_owned())
}

impl Outside {
    /// Read the file at `path`, as a `FileReply`.
    pub(super) fn read_file(&self, path: &str) -> Value {
        match read_file(&self.workdir, path) {
            Ok(text) => variant("FileReply", "file", vec![("text", Value::Str(text))]),
            Err(error) => failed("FileReply", format!("{path}: {error}")),
        }
    }

    /// Write `text` to the file at `path` inside the project.
    pub(super) fn write_file(&self, path: &str, text: &str) -> Result<(), String> {
        write_file(&self.workdir, path, text).map_err(|error| format!("write_file {path}: {error}"))
    }

    /// Run a program, as a `RunReply`.
    pub(super) fn run(&self, program: Program) -> Value {
        let mut command = Command::new(&program.program);
        self.environment.apply(&mut command);
        command.args(&program.args).current_dir(&self.workdir);
        match process::run(command, program.stdin, program.timeout, &self.stop) {
            Ok(done) => {
                let fields = vec![
                    ("code", Value::Int(done.code.into())),
                    ("stdout", text(&done.stdout)),
                    ("stderr", text(&done.stderr)),
                    ("truncated", Value::Bool(done.truncated)),
                ];
                variant("RunReply", "exited", fields)
            }
            Err(error) => failed("RunReply", format!("{}: {error}", program.program)),
        }
    }
}

/// Send a request, as an `HttpReply`. A redirect is answered as it is,
/// because it may lead to a host the package was not granted.
pub(super) fn http(request: Http) -> Value {
    let url = request.url.clone();
    match send(request, |url, timeout| {
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_global(Some(timeout));
        ssrf::agent_for(config, url, ureq::Proxy::try_from_env()).map_err(|e| e.to_string())
    }) {
        Ok(reply) => reply,
        Err(error) => failed("HttpReply", format!("{url}: {error}")),
    }
}

fn send(
    request: Http,
    agent: impl FnOnce(&url::Url, Duration) -> Result<ureq::Agent, String>,
) -> Result<Value, String> {
    let agent = agent(&request.url, request.timeout)?;
    let mut builder = ureq::http::Request::builder()
        .method(request.method.as_str())
        .uri(request.url.as_str());
    let named = |(name, _): &(String, String)| name.eq_ignore_ascii_case("user-agent");
    if !request.headers.iter().any(named) {
        builder = builder.header("user-agent", USER_AGENT);
    }
    for (name, value) in &request.headers {
        builder = builder.header(name, value);
    }
    let response = if request.body.is_empty() {
        let request = builder.body(()).map_err(|e| e.to_string())?;
        agent.run(request)
    } else {
        let request = builder.body(request.body).map_err(|e| e.to_string())?;
        agent.run(request)
    };
    let response = response.map_err(|e| e.to_string())?;
    let status = response.status().as_u16();
    let headers = headers(response.headers());
    let mut body = Vec::new();
    response
        .into_body()
        .into_reader()
        .take(BODY_BYTES + 1)
        .read_to_end(&mut body)
        .map_err(|e| e.to_string())?;
    let cap = usize::try_from(BODY_BYTES).unwrap_or(usize::MAX);
    let truncated = body.len() > cap;
    body.truncate(cap);
    let fields = vec![
        ("status", Value::Int(status.into())),
        ("body", text(&body)),
        ("headers", headers),
        ("truncated", Value::Bool(truncated)),
    ];
    Ok(variant("HttpReply", "response", fields))
}

/// `headers` by lowercase name, with the values of a repeated header
/// joined by commas.
fn headers(headers: &ureq::http::HeaderMap) -> Value {
    let mut map = std::collections::BTreeMap::<String, String>::new();
    for (name, value) in headers {
        let value = String::from_utf8_lossy(value.as_bytes());
        map.entry(name.as_str().to_owned())
            .and_modify(|joined| {
                joined.push_str(", ");
                joined.push_str(&value);
            })
            .or_insert_with(|| value.clone().into_owned());
    }
    let entries = map
        .into_iter()
        .map(|(name, value)| (name, Value::Str(value)));
    Value::Map(entries.collect())
}

/// Where `path` is inside `root`, which holds for its symlinks too.
fn resolve(root: &Path, path: &str) -> Result<PathBuf, String> {
    let resolved = resolve_under(root, Path::new(path)).map_err(|e| e.to_string())?;
    if is_sensitive(&resolved) {
        return Err("kage keeps packages away from files that hold secrets".to_owned());
    }
    Ok(resolved)
}

fn read_file(root: &Path, path: &str) -> Result<String, String> {
    let path = resolve(root, path)?;
    let meta = std::fs::metadata(&path).map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("not a regular file".to_owned());
    }
    if meta.len() > FILE_BYTES {
        return Err(format!("larger than {FILE_BYTES} bytes"));
    }
    std::fs::read_to_string(&path).map_err(|e| e.to_string())
}

/// Creating the parent directories follows symlinks, so the parent is
/// checked again afterwards. The file itself is replaced, which never
/// follows one.
fn write_file(root: &Path, path: &str, text: &str) -> Result<(), String> {
    let path = resolve(root, path)?;
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err("not a file name".to_owned());
    };
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let parent = parent.canonicalize().map_err(|e| e.to_string())?;
    if !parent.starts_with(&root) {
        return Err("outside the project".to_owned());
    }
    fsutil::atomic_write_entry(&parent.join(name), text.as_bytes()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};

    use super::*;

    #[test]
    fn files_stay_inside_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(dir.path().join("secret"), "x").unwrap();

        write_file(&root, "notes/a.txt", "hi").unwrap();
        assert_eq!(read_file(&root, "notes/a.txt").unwrap(), "hi");
        assert!(read_file(&root, "../secret").is_err());
        assert!(write_file(&root, "../made", "x").is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.path(), root.join("out")).unwrap();
            assert!(read_file(&root, "out/secret").is_err());
            assert!(write_file(&root, "out/made", "x").is_err());
        }
        assert!(!dir.path().join("made").exists());
    }

    #[test]
    fn a_request_to_a_private_address_fails() {
        let request = Http {
            url: "http://127.0.0.1:9/".parse().unwrap(),
            method: "GET".to_owned(),
            headers: Vec::new(),
            body: String::new(),
            timeout: Duration::from_secs(5),
        };
        let reply = http(request);
        let Value::Variant { name, .. } = &reply else {
            panic!("{reply:?}");
        };
        assert_eq!(name, "failed");
    }

    #[test]
    fn a_redirect_is_not_followed() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/a", server.local_addr().unwrap());
        let answered = std::thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = String::new();
            while !head.ends_with("\r\n\r\n") {
                reader.read_line(&mut head).unwrap();
            }
            let answer = "HTTP/1.1 302 Found\r\nlocation: http://other.example/\r\n\
                          content-length: 2\r\nconnection: close\r\n\r\nno";
            stream.write_all(answer.as_bytes()).unwrap();
            (head, stream)
        });
        let request = Http {
            url: url.parse().unwrap(),
            method: "POST".to_owned(),
            headers: vec![("X-Token".to_owned(), "t".to_owned())],
            body: "data".to_owned(),
            timeout: Duration::from_secs(10),
        };
        let reply = send(request, |_, timeout| {
            let config = ureq::Agent::config_builder()
                .http_status_as_error(false)
                .max_redirects(0)
                .timeout_global(Some(timeout));
            Ok(ssrf::guarded_agent_allowing_loopback(config.build()))
        })
        .unwrap();
        assert_eq!(reply.get("status"), Some(&Value::Int(302)));
        assert_eq!(reply.get("body"), Some(&Value::Str("no".to_owned())));
        let location = reply.get("headers").and_then(|h| h.get("location"));
        assert_eq!(
            location,
            Some(&Value::Str("http://other.example/".to_owned()))
        );
        let (head, _open) = answered.join().unwrap();
        assert!(head.starts_with("POST /a "), "{head}");
        assert!(head.contains("x-token: t"), "{head}");
    }
}
