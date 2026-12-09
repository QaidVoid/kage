//! Opt-in wire dump of provider connections, for debugging.
//!
//! When `KAGE_HTTP_DUMP` names a directory, every connection a provider
//! request opens writes one log file there. The file holds the TLS
//! `ClientHello` kage offered and the `ServerHello` it got back,
//! decoded (cipher suites, extensions, groups, ALPN, the JA3 string)
//! and as raw hex, followed by every byte of the HTTP exchange as it
//! travels inside TLS: request line, headers and body out, status,
//! headers and body back, each chunk stamped with its direction, size
//! and time since the connection opened. Bodies are written as sent,
//! so a zstd-compressed request body stays compressed.
//!
//! The dump holds credentials such as `Authorization` headers verbatim,
//! and through a proxy also the proxy URL with any user and password in
//! it and the `Proxy-Authorization` header.
//! Files are created readable by the owner alone on Unix.
//!
//! With the variable unset, a connection pays one check of a cached
//! lookup and nothing is wrapped.

use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use kage_core::sync::lock;
use ureq::Error;
use ureq::unversioned::transport::{Buffers, NextTimeout, Transport};

/// The environment variable naming the directory dumps are written to.
pub const ENV: &str = "KAGE_HTTP_DUMP";

/// The most bytes buffered while waiting for a whole hello message.
/// A hello is a few KiB at most, so a larger one is not TLS.
const HELLO_LIMIT: usize = 64 * 1024;

/// The directory `KAGE_HTTP_DUMP` names, read once per process.
pub(crate) fn dir() -> Option<&'static Path> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        std::env::var_os(ENV)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    })
    .as_deref()
}

/// Whether this process dumps provider connections.
///
/// A shared host reads its own environment, so a client that sets
/// `KAGE_HTTP_DUMP` must run a private engine for the dump to happen.
#[must_use]
pub fn active() -> bool {
    dir().is_some()
}

/// The log file of one connection.
#[derive(Debug)]
pub(crate) struct Log {
    file: Mutex<File>,
    opened: Instant,
}

impl Log {
    /// Open a fresh log in `dir` for a connection to `target`, or
    /// `None` when the file cannot be created. A dump is a debugging
    /// aid, so failing to write one never fails the request.
    pub(crate) fn open(dir: &Path, target: &str) -> Option<Arc<Self>> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        fs::create_dir_all(dir).ok()?;
        let name = format!(
            "{}-{}-{}.log",
            chrono::Local::now().format("%Y%m%dT%H%M%S%.3f"),
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed),
        );
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(dir.join(name)).ok()?;
        let _ = writeln!(
            file,
            "# kage {} connection to {target} at {}",
            env!("CARGO_PKG_VERSION"),
            chrono::Local::now().to_rfc3339(),
        );
        Some(Arc::new(Self {
            file: Mutex::new(file),
            opened: Instant::now(),
        }))
    }

    fn note(&self, text: &str) {
        let _ = writeln!(lock(&self.file), "\n{text}");
    }

    fn chunk(&self, arrow: &str, bytes: &[u8]) {
        let mut file = lock(&self.file);
        let _ = writeln!(
            file,
            "\n{arrow} {} bytes at +{:.3}s",
            bytes.len(),
            self.opened.elapsed().as_secs_f64(),
        );
        let _ = file.write_all(bytes);
        let _ = file.write_all(b"\n");
    }
}

/// Wrap the transport under TLS, so the hellos it carries are decoded
/// into `log`. Bytes that do not open with a TLS handshake record are
/// left alone.
pub(crate) fn tap_handshake(inner: Box<dyn Transport>, log: &Arc<Log>) -> Box<dyn Transport> {
    Box::new(Tap {
        inner,
        log: Arc::clone(log),
        mode: Mode::Handshake {
            sent: Hello::default(),
            received: Hello::default(),
        },
    })
}

/// Wrap the transport the HTTP exchange travels on, so every byte sent
/// and received is written to `log`.
pub(crate) fn tap_payload(inner: Box<dyn Transport>, log: &Arc<Log>) -> Box<dyn Transport> {
    Box::new(Tap {
        inner,
        log: Arc::clone(log),
        mode: Mode::Payload,
    })
}

#[derive(Debug)]
struct Tap {
    inner: Box<dyn Transport>,
    log: Arc<Log>,
    mode: Mode,
}

#[derive(Debug)]
enum Mode {
    Handshake { sent: Hello, received: Hello },
    Payload,
}

/// Bytes gathered until one whole TLS hello message is in hand.
#[derive(Debug, Default)]
struct Hello {
    bytes: Vec<u8>,
    done: bool,
}

impl Hello {
    /// Gather `chunk`, returning the first handshake message once it is
    /// whole. Gives up on bytes that are not a TLS handshake record.
    fn feed(&mut self, chunk: &[u8]) -> Option<Vec<u8>> {
        if self.done {
            return None;
        }
        self.bytes.extend_from_slice(chunk);
        match handshake_message(&self.bytes) {
            Framing::Whole(message) => {
                self.done = true;
                Some(message.to_vec())
            }
            Framing::Partial if self.bytes.len() < HELLO_LIMIT => None,
            Framing::Partial | Framing::NotTls => {
                self.done = true;
                self.bytes = Vec::new();
                None
            }
        }
    }
}

impl Tap {
    fn sent(&mut self, amount: usize) {
        let bytes = &self.inner.buffers().output()[..amount];
        match &mut self.mode {
            Mode::Payload => self.log.chunk(">>", bytes),
            Mode::Handshake { sent, .. } => {
                if let Some(message) = sent.feed(bytes) {
                    self.log.note(&describe_client_hello(&message));
                }
            }
        }
    }

    fn received(&mut self, from: usize) {
        let input = self.inner.buffers().input();
        let bytes = input.get(from..).unwrap_or_default();
        match &mut self.mode {
            Mode::Payload => self.log.chunk("<<", bytes),
            Mode::Handshake { received, .. } => {
                if let Some(message) = received.feed(bytes) {
                    self.log.note(&describe_server_hello(&message));
                }
            }
        }
    }
}

impl Transport for Tap {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
        self.sent(amount);
        self.inner.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
        let before = self.inner.buffers().input().len();
        let more = self.inner.await_input(timeout)?;
        self.received(before);
        Ok(more)
    }

    fn is_open(&mut self) -> bool {
        self.inner.is_open()
    }

    fn is_tls(&self) -> bool {
        self.inner.is_tls()
    }
}

enum Framing<'a> {
    Whole(&'a [u8]),
    Partial,
    NotTls,
}

/// The first handshake message in `bytes`, which open with a TLS
/// record. Only the first record is read: hellos fit in one.
fn handshake_message(bytes: &[u8]) -> Framing<'_> {
    const HANDSHAKE: u8 = 0x16;
    match bytes.first() {
        None => return Framing::Partial,
        Some(&HANDSHAKE) => {}
        Some(_) => return Framing::NotTls,
    }
    let Some(header) = bytes.get(..9) else {
        return Framing::Partial;
    };
    let length =
        usize::from(header[6]) << 16 | usize::from(header[7]) << 8 | usize::from(header[8]);
    match bytes.get(5..9 + length) {
        Some(message) => Framing::Whole(message),
        None => Framing::Partial,
    }
}

/// A cursor over TLS wire structures. Every read returns `None` past
/// the end, so a truncated message stops the decode instead of
/// panicking.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(n)?;
        self.0 = rest;
        Some(head)
    }

    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }

    fn u16(&mut self) -> Option<u16> {
        self.take(2).map(|b| u16::from_be_bytes([b[0], b[1]]))
    }

    fn vec8(&mut self) -> Option<&'a [u8]> {
        let n = self.u8()?;
        self.take(usize::from(n))
    }

    fn vec16(&mut self) -> Option<&'a [u8]> {
        let n = self.u16()?;
        self.take(usize::from(n))
    }

    fn u16s(bytes: &[u8]) -> Vec<u16> {
        bytes
            .chunks_exact(2)
            .map(|b| u16::from_be_bytes([b[0], b[1]]))
            .collect()
    }
}

/// The fields of a hello message after its handshake header.
struct Fields<'a> {
    version: u16,
    random: &'a [u8],
    ciphers: Vec<u16>,
    extensions: Vec<(u16, &'a [u8])>,
}

/// Decode a `ClientHello` (`client` true) or `ServerHello` handshake
/// message, header included.
fn parse_hello(message: &[u8], client: bool) -> Option<Fields<'_>> {
    let mut r = Reader(message);
    let kind = r.u8()?;
    if kind != if client { 1 } else { 2 } {
        return None;
    }
    r.take(3)?;
    let version = r.u16()?;
    let random = r.take(32)?;
    r.vec8()?;
    let ciphers = if client {
        let list = r.vec16()?;
        r.vec8()?;
        Reader::u16s(list)
    } else {
        let chosen = r.u16()?;
        r.u8()?;
        vec![chosen]
    };
    let mut extensions = Vec::new();
    if let Some(block) = r.vec16() {
        let mut r = Reader(block);
        while let (Some(id), Some(data)) = (r.u16(), r.vec16()) {
            extensions.push((id, data));
        }
    }
    Some(Fields {
        version,
        random,
        ciphers,
        extensions,
    })
}

impl Fields<'_> {
    fn extension(&self, id: u16) -> Option<&[u8]> {
        self.extensions
            .iter()
            .find_map(|&(each, data)| (each == id).then_some(data))
    }
}

/// The `random` of a `ServerHello` that is really a `HelloRetryRequest`.
const RETRY_RANDOM: [u8; 32] = [
    0xcf, 0x21, 0xad, 0x74, 0xe5, 0x9a, 0x61, 0x11, 0xbe, 0x1d, 0x8c, 0x02, 0x1e, 0x65, 0xb8, 0x91,
    0xc2, 0xa2, 0x11, 0x16, 0x7a, 0xbb, 0x8c, 0x5e, 0x07, 0x9e, 0x09, 0xe2, 0xc8, 0xa8, 0x33, 0x9c,
];

const SERVER_NAME: u16 = 0;
const SUPPORTED_GROUPS: u16 = 10;
const POINT_FORMATS: u16 = 11;
const SIGNATURE_ALGORITHMS: u16 = 13;
const ALPN: u16 = 16;
const SUPPORTED_VERSIONS: u16 = 43;
const KEY_SHARE: u16 = 51;

fn describe_client_hello(message: &[u8]) -> String {
    let Some(hello) = parse_hello(message, true) else {
        return format!("== tls client hello (undecoded) ==\nraw: {}", hex(message));
    };
    let mut out = String::from("== tls client hello ==\n");
    let _ = writeln!(
        out,
        "legacy version: {}",
        list(&[hello.version], version_name)
    );
    let _ = writeln!(out, "cipher suites: {}", list(&hello.ciphers, cipher_name));
    let ids: Vec<u16> = hello.extensions.iter().map(|&(id, _)| id).collect();
    let _ = writeln!(out, "extensions: {}", list(&ids, extension_name));
    if let Some(name) = hello.extension(SERVER_NAME).and_then(server_name) {
        let _ = writeln!(out, "server name: {name}");
    }
    if let Some(protocols) = hello.extension(ALPN).and_then(alpn) {
        let _ = writeln!(out, "alpn: {}", protocols.join(", "));
    }
    let versions = hello
        .extension(SUPPORTED_VERSIONS)
        .and_then(|data| Reader(data).vec8())
        .map(Reader::u16s)
        .unwrap_or_default();
    let _ = writeln!(out, "supported versions: {}", list(&versions, version_name));
    let groups = u16_list(hello.extension(SUPPORTED_GROUPS));
    let _ = writeln!(out, "supported groups: {}", list(&groups, group_name));
    let shares = key_share_groups(hello.extension(KEY_SHARE));
    let _ = writeln!(out, "key shares: {}", list(&shares, group_name));
    let algorithms = u16_list(hello.extension(SIGNATURE_ALGORITHMS));
    let _ = writeln!(out, "signature algorithms: {}", list(&algorithms, |_| None));
    let formats = hello
        .extension(POINT_FORMATS)
        .and_then(|data| Reader(data).vec8())
        .unwrap_or_default();
    let _ = writeln!(
        out,
        "ja3: {},{},{},{},{}",
        hello.version,
        ja3_list(&hello.ciphers),
        ja3_list(&ids),
        ja3_list(&groups),
        formats
            .iter()
            .map(u8::to_string)
            .collect::<Vec<_>>()
            .join("-"),
    );
    let _ = write!(out, "raw: {}", hex(message));
    out
}

fn describe_server_hello(message: &[u8]) -> String {
    let Some(hello) = parse_hello(message, false) else {
        return format!("== tls server hello (undecoded) ==\nraw: {}", hex(message));
    };
    let title = if hello.random == RETRY_RANDOM {
        "hello retry request"
    } else {
        "server hello"
    };
    let mut out = format!("== tls {title} ==\n");
    let version = hello
        .extension(SUPPORTED_VERSIONS)
        .and_then(|data| Reader(data).u16())
        .unwrap_or(hello.version);
    let _ = writeln!(out, "version: {}", list(&[version], version_name));
    let _ = writeln!(out, "cipher suite: {}", list(&hello.ciphers, cipher_name));
    let ids: Vec<u16> = hello.extensions.iter().map(|&(id, _)| id).collect();
    let _ = writeln!(out, "extensions: {}", list(&ids, extension_name));
    if let Some(group) = hello
        .extension(KEY_SHARE)
        .and_then(|data| Reader(data).u16())
    {
        let _ = writeln!(out, "key share: {}", list(&[group], group_name));
    }
    if let Some(protocols) = hello.extension(ALPN).and_then(alpn) {
        let _ = writeln!(out, "alpn: {}", protocols.join(", "));
    }
    let _ = write!(out, "raw: {}", hex(message));
    out
}

fn u16_list(data: Option<&[u8]>) -> Vec<u16> {
    data.and_then(|data| Reader(data).vec16())
        .map(Reader::u16s)
        .unwrap_or_default()
}

fn key_share_groups(data: Option<&[u8]>) -> Vec<u16> {
    let Some(entries) = data.and_then(|data| Reader(data).vec16()) else {
        return Vec::new();
    };
    let mut r = Reader(entries);
    let mut groups = Vec::new();
    while let (Some(group), Some(_)) = (r.u16(), r.vec16()) {
        groups.push(group);
    }
    groups
}

fn server_name(data: &[u8]) -> Option<String> {
    let mut r = Reader(Reader(data).vec16()?);
    r.u8()?;
    Some(String::from_utf8_lossy(r.vec16()?).into_owned())
}

fn alpn(data: &[u8]) -> Option<Vec<String>> {
    let mut r = Reader(Reader(data).vec16()?);
    let mut protocols = Vec::new();
    while let Some(protocol) = r.vec8() {
        protocols.push(String::from_utf8_lossy(protocol).into_owned());
    }
    Some(protocols)
}

/// Whether `value` is a GREASE placeholder, which JA3 leaves out.
fn is_grease(value: u16) -> bool {
    value & 0x0f0f == 0x0a0a && value >> 8 == value & 0xff
}

fn ja3_list(values: &[u16]) -> String {
    values
        .iter()
        .filter(|&&value| !is_grease(value))
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join("-")
}

fn list(values: &[u16], name: impl Fn(u16) -> Option<&'static str>) -> String {
    values
        .iter()
        .map(|&value| match name(value) {
            Some(name) => format!("{name} (0x{value:04x})"),
            None => format!("0x{value:04x}"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

fn version_name(value: u16) -> Option<&'static str> {
    Some(match value {
        0x0301 => "TLS 1.0",
        0x0302 => "TLS 1.1",
        0x0303 => "TLS 1.2",
        0x0304 => "TLS 1.3",
        _ => return None,
    })
}

fn cipher_name(value: u16) -> Option<&'static str> {
    Some(match value {
        0x1301 => "TLS13_AES_128_GCM_SHA256",
        0x1302 => "TLS13_AES_256_GCM_SHA384",
        0x1303 => "TLS13_CHACHA20_POLY1305_SHA256",
        0xc02b => "TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256",
        0xc02c => "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384",
        0xc02f => "TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256",
        0xc030 => "TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384",
        0xcca8 => "TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256",
        0xcca9 => "TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256",
        0x00ff => "TLS_EMPTY_RENEGOTIATION_INFO_SCSV",
        _ => return None,
    })
}

fn group_name(value: u16) -> Option<&'static str> {
    Some(match value {
        0x0017 => "secp256r1",
        0x0018 => "secp384r1",
        0x0019 => "secp521r1",
        0x001d => "x25519",
        0x001e => "x448",
        0x11ec => "X25519MLKEM768",
        _ => return None,
    })
}

fn extension_name(value: u16) -> Option<&'static str> {
    Some(match value {
        0 => "server_name",
        5 => "status_request",
        10 => "supported_groups",
        11 => "ec_point_formats",
        13 => "signature_algorithms",
        16 => "alpn",
        18 => "signed_certificate_timestamp",
        23 => "extended_master_secret",
        35 => "session_ticket",
        41 => "pre_shared_key",
        42 => "early_data",
        43 => "supported_versions",
        45 => "psk_key_exchange_modes",
        51 => "key_share",
        0xff01 => "renegotiation_info",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    use super::*;
    use crate::interrupt::{InterruptibleConnector, KillRegistry};

    fn agent(dir: &Path) -> ureq::Agent {
        let config = ureq::Agent::config_builder()
            .proxy(None)
            .timeout_global(Some(Duration::from_secs(5)))
            .http_status_as_error(false)
            .build();
        ureq::Agent::with_parts(
            config,
            InterruptibleConnector::dumping_to(Arc::new(KillRegistry::new()), dir.to_path_buf()),
            ureq::unversioned::resolver::DefaultResolver::default(),
        )
    }

    /// Serve one connection on loopback: hand the client's request, or
    /// its first TLS record, back over the channel, then write `reply`.
    /// The whole request is read first, since closing with bytes unread
    /// resets the connection on Windows.
    fn serve_once(reply: &'static [u8]) -> (u16, std::sync::mpsc::Receiver<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("addr").port();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut sent = Vec::new();
            let mut buf = vec![0; 64 * 1024];
            loop {
                let n = stream.read(&mut buf).unwrap_or(0);
                sent.extend_from_slice(&buf[..n]);
                if n == 0 || request_complete(&sent) {
                    break;
                }
            }
            let _ = tx.send(sent);
            let _ = stream.write_all(reply);
        });
        (port, rx)
    }

    /// Whether `sent` holds a whole HTTP request, its head and the
    /// `Content-Length` bytes of body after it, or starts a TLS record,
    /// whose sender waits for an answer before it sends more.
    fn request_complete(sent: &[u8]) -> bool {
        if sent.first() == Some(&0x16) {
            return true;
        }
        let Some(head_end) = sent.windows(4).position(|window| window == b"\r\n\r\n") else {
            return false;
        };
        let length = String::from_utf8_lossy(&sent[..head_end])
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0);
        sent.len() >= head_end + 4 + length
    }

    fn only_dump(dir: &Path) -> String {
        let mut files: Vec<_> = fs::read_dir(dir)
            .expect("dump dir")
            .map(|entry| entry.expect("entry").path())
            .collect();
        assert_eq!(files.len(), 1, "one connection, one dump: {files:?}");
        String::from_utf8_lossy(&fs::read(files.remove(0)).expect("read dump")).into_owned()
    }

    #[test]
    fn plain_exchange_is_dumped_byte_for_byte() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (port, _) = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        let response = agent(dir.path())
            .post(format!("http://127.0.0.1:{port}/v1/responses"))
            .header("authorization", "Bearer secret")
            .send("{\"model\":\"m\"}")
            .expect("request");
        assert_eq!(response.status(), 200);

        let dump = only_dump(dir.path());
        assert!(dump.contains("POST /v1/responses HTTP/1.1\r\n"), "{dump}");
        assert!(dump.contains("authorization: Bearer secret\r\n"), "{dump}");
        assert!(dump.contains("{\"model\":\"m\"}"), "{dump}");
        assert!(dump.contains("\n<< "), "{dump}");
        assert!(dump.contains("HTTP/1.1 200 OK\r\n"), "{dump}");
        assert!(!dump.contains("== tls"), "{dump}");
    }

    #[test]
    fn tls_client_hello_is_decoded() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (port, sent) = serve_once(b"");
        let _ = agent(dir.path())
            .get(format!("https://localhost:{port}/"))
            .call();
        let hello = sent.recv().expect("client hello");

        let dump = only_dump(dir.path());
        assert!(dump.contains("== tls client hello =="), "{dump}");
        assert!(dump.contains("server name: localhost\n"), "{dump}");
        assert!(dump.contains("TLS13_AES_128_GCM_SHA256 (0x1301)"), "{dump}");
        assert!(dump.contains("TLS 1.3 (0x0304)"), "{dump}");
        assert!(dump.contains("\nja3: 771,"), "{dump}");
        assert!(
            dump.contains(&hex(&hello[5..])),
            "raw hex is the wire bytes"
        );
    }

    fn server_hello(random: [u8; 32]) -> Vec<u8> {
        let mut body = vec![0x03, 0x03];
        body.extend_from_slice(&random);
        body.push(0);
        body.extend_from_slice(&[0x13, 0x01, 0x00]);
        let extensions = [0x00, 0x2b, 0x00, 0x02, 0x03, 0x04];
        body.extend_from_slice(&u16::try_from(extensions.len()).unwrap().to_be_bytes());
        body.extend_from_slice(&extensions);
        let mut message = vec![2, 0];
        message.extend_from_slice(&u16::try_from(body.len()).unwrap().to_be_bytes());
        message.extend_from_slice(&body);
        message
    }

    #[test]
    fn server_hello_reports_the_negotiated_version_and_cipher() {
        let text = describe_server_hello(&server_hello([7; 32]));
        assert!(text.starts_with("== tls server hello =="), "{text}");
        assert!(text.contains("version: TLS 1.3 (0x0304)"), "{text}");
        assert!(
            text.contains("cipher suite: TLS13_AES_128_GCM_SHA256 (0x1301)"),
            "{text}"
        );
    }

    #[test]
    fn hello_retry_request_is_named() {
        let text = describe_server_hello(&server_hello(RETRY_RANDOM));
        assert!(text.starts_with("== tls hello retry request =="), "{text}");
    }

    #[test]
    fn truncated_hello_is_dumped_raw_without_panicking() {
        let message = server_hello([7; 32]);
        let text = describe_server_hello(&message[..20]);
        assert!(
            text.starts_with("== tls server hello (undecoded) =="),
            "{text}"
        );
    }
}
