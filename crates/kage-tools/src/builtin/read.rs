//! `read` tool: read a file from the workspace page by page, optionally limited to a line range.

use std::io::{BufRead, BufReader, Read, Seek};
use std::path::Path;

use base64::Engine as _;
use kage_core::tool_output::{char_start, grouped};
use kage_core::{OutputLimits, Risk, ToolMedia, ToolOutput};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::{Tool, ToolContext, ToolError, schema_for};

/// Largest image the tool attaches to its result, in raw bytes.
/// Anthropic accepts at most 5 MB per image before base64 encoding, so
/// staying under it keeps the attachment deliverable to every provider.
const MAX_IMAGE_BYTES: usize = 5_000_000;

/// What a page leaves free for its last line, which says where to read on.
const NOTE_BYTES: usize = 300;

/// The largest file whose lines are counted for that line.
const COUNTED_BYTES: u64 = 32_000_000;

/// Input shape for the `read` tool.
#[derive(Debug, Deserialize, JsonSchema)]
struct ReadInput {
    /// Path to read, relative to the workdir. Reach outside it with an absolute or `~` path.
    #[serde(alias = "filePath")]
    path: String,
    /// Optional 1-indexed start line (inclusive). Line numbers are
    /// 1-based and 0 is rejected; sliced lines fold `\r\n` to `\n`.
    /// A start past the file's last line is an error.
    #[serde(default)]
    start_line: Option<u64>,
    /// Optional 1-indexed end line (inclusive). 0 is rejected.
    #[serde(default)]
    end_line: Option<u64>,
}

/// Read a file from disk.
#[derive(Debug)]
pub struct ReadTool {
    description: String,
}

impl Default for ReadTool {
    fn default() -> Self {
        Self::new(OutputLimits::default())
    }
}

impl ReadTool {
    /// A `read` tool whose description names `limits`, which its pages
    /// follow when the context of a call carries them.
    #[must_use]
    pub fn new(limits: OutputLimits) -> Self {
        Self {
            description: format!(
                "Read a file. Optional `start_line` and `end_line` limit \
                 the returned range (1-indexed, inclusive). One call returns at \
                 most {} lines or {}. When there is more, the last line says \
                 which `start_line` reads on. Images (png, jpeg, \
                 gif, webp) come back as an image attached to the result \
                 instead of text, so a model that sees images can view them.",
                grouped(limits.lines),
                super::human_bytes(limits.bytes as u64)
            ),
        }
    }
}

impl Tool for ReadTool {
    fn name(&self) -> &'static str {
        "read"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn schema(&self) -> serde_json::Value {
        schema_for::<ReadInput>()
    }

    fn risk(&self) -> Risk {
        Risk::Read
    }

    fn execute(
        &self,
        input: serde_json::Value,
        cx: &ToolContext<'_>,
    ) -> Result<ToolOutput, ToolError> {
        let input: ReadInput = serde_json::from_value(input)?;
        let path = cx.resolve_file_to_read(Path::new(&input.path))?;
        if input.start_line == Some(0) || input.end_line == Some(0) {
            return Err(ToolError::InvalidInput(
                "line numbers are 1-based; line numbers must be at least 1".into(),
            ));
        }

        let file = cx.open_file(&path)?;
        let total_bytes = file
            .metadata()
            .map_err(ToolError::io_at("read", &path))?
            .len();
        // Sniff the head before treating the file as text: an image
        // comes back whole as attached media, everything else is
        // rewound and sliced line by line.
        let mut file = file;
        let mut head = Vec::with_capacity(16);
        (&mut file)
            .take(16)
            .read_to_end(&mut head)
            .map_err(ToolError::io_at("read", &path))?;
        if let Some(mime) = kage_core::image::sniff_mime(&head) {
            return read_image(&path, &input, file, total_bytes, mime);
        }
        file.rewind().map_err(ToolError::io_at("read", &path))?;
        let text = read_page(&file, &path, &input, total_bytes, cx.output_limits())?;

        Ok(ToolOutput {
            is_error: false,
            text,
            structured: None,
            terminate: false,
            media: Vec::new(),
        })
    }
}

/// `path` holds image bytes the sniffer recognized: attach the whole
/// file to the result as base64 media instead of its text, so a model
/// that reads images sees it and hosts render it. An image past
/// [`MAX_IMAGE_BYTES`] is refused with its size, which the model can
/// act on by downscaling with `shell`, rather than silently dropped.
fn read_image(
    path: &Path,
    input: &ReadInput,
    mut file: std::fs::File,
    total_bytes: u64,
    mime: &'static str,
) -> Result<ToolOutput, ToolError> {
    let too_large = |bytes: usize| {
        ToolError::InvalidInput(format!(
            "{} is a {} {}; the largest image this tool attaches is {} ({} bytes). \
             Downscale or re-encode it first, then read it again",
            input.path,
            kage_core::image::human_bytes(bytes),
            mime,
            kage_core::image::human_bytes(MAX_IMAGE_BYTES),
            MAX_IMAGE_BYTES,
        ))
    };
    if usize::try_from(total_bytes).map_or(true, |n| n > MAX_IMAGE_BYTES) {
        return Err(too_large(
            usize::try_from(total_bytes).unwrap_or(usize::MAX),
        ));
    }
    // The metadata check bounds the common case; the take bounds a
    // file that grew between the two. The sniffer consumed the head,
    // so rewind first.
    file.rewind().map_err(ToolError::io_at("read", path))?;
    let mut bytes = Vec::with_capacity(usize::try_from(total_bytes).unwrap_or(0));
    (&mut file)
        .take(MAX_IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(ToolError::io_at("read", path))?;
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(too_large(bytes.len()));
    }
    let mut text = format!(
        "{} is an image ({}, {}). It comes with this result, and the user sees it.",
        input.path,
        mime,
        kage_core::image::human_bytes(bytes.len()),
    );
    if input.start_line.is_some() || input.end_line.is_some() {
        text.push_str(" Line ranges do not apply to images.");
    }
    Ok(ToolOutput {
        is_error: false,
        text,
        structured: None,
        terminate: false,
        media: vec![ToolMedia {
            mime: mime.to_owned(),
            data: base64::engine::general_purpose::STANDARD.encode(&bytes),
        }],
    })
}

/// The lines `input` asks for, or the first of them when they are more
/// than `limits` let into the conversation. A last line then says what is
/// missing and where to read on. Lines are streamed, so memory stays
/// bounded by the limits, not by the file.
fn read_page(
    file: &std::fs::File,
    path: &Path,
    input: &ReadInput,
    total_bytes: u64,
    limits: OutputLimits,
) -> Result<String, ToolError> {
    let start = input
        .start_line
        .map_or(1, |line| usize::try_from(line).unwrap_or(usize::MAX));
    let wanted = input.end_line.map_or(usize::MAX, |end| {
        usize::try_from(end)
            .unwrap_or(usize::MAX)
            .saturating_add(1)
            .saturating_sub(start)
    });
    let past_the_end = |lines: usize| {
        ToolError::InvalidInput(format!(
            "{} has {lines} lines ({total_bytes} bytes); line {start} is past the end of the file",
            input.path
        ))
    };
    let mut reader = BufReader::new(file);
    if let Some((whole, partial)) = skip_lines(&mut reader, path, start - 1)? {
        return Err(past_the_end(whole + usize::from(partial > 0)));
    }

    let mut raw: Vec<u8> = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    let mut bytes = 0;
    let mut closed = false;
    while lines.len() < wanted {
        let gather = gather_line(&mut reader, path, &mut raw, limits.bytes + "\r\n".len())?;
        if raw.is_empty() {
            if lines.is_empty() && start > 1 {
                return Err(past_the_end(start - 1));
            }
            if closed {
                lines.push(String::new());
            }
            break;
        }
        closed = raw.ends_with(b"\n");
        let line = raw.strip_suffix(b"\n").unwrap_or(&raw);
        let line = line.strip_suffix(b"\r").filter(|_| closed).unwrap_or(line);
        lines.push(decode(line, gather, input)?.to_owned());
        bytes += lines[lines.len() - 1].len() + usize::from(closed);
        if gather == Gather::Capped || bytes > limits.bytes || lines.len() > limits.lines {
            let counted = count_lines(file, path, total_bytes, start)?;
            return Ok(page(lines, start, counted, total_bytes, limits));
        }
    }
    Ok(lines.join("\n"))
}

/// As many of `lines` as fit into `limits` with the line after them that
/// says where to read on. Of a first line that does not fit alone it keeps
/// the start.
fn page(
    mut lines: Vec<String>,
    start: usize,
    counted: Option<Counted>,
    total_bytes: u64,
    limits: OutputLimits,
) -> String {
    let room = limits.bytes.saturating_sub(NOTE_BYTES);
    let mut bytes = 0;
    let fitting = lines
        .iter()
        .take(limits.lines.saturating_sub(1))
        .take_while(|line| {
            bytes += line.len() + 1;
            bytes <= room
        })
        .count();
    lines.truncate(fitting.max(1));
    let size = kage_core::image::human_bytes(usize::try_from(total_bytes).unwrap_or(usize::MAX));
    let last = start + lines.len() - 1;
    let next = last + 1;
    let note = if fitting == 0 {
        let end = char_start(&lines[0], room.min(lines[0].len()));
        lines[0].truncate(end);
        let shown = format!("Only its first {} bytes are shown.", grouped(end));
        let rest = "Show another part of it with shell";
        match counted {
            Some(Counted { total, first }) => {
                let on = if start < total {
                    format!("{rest}, or read on with start_line {next}.")
                } else {
                    format!("{rest}.")
                };
                let (total, first) = (grouped(total), grouped(first));
                format!("Line {start} of {total} is {first} bytes long. {shown} {on}")
            }
            None => format!(
                "Line {start} of this file of {size} is too long for one result. {shown} {rest}."
            ),
        }
    } else {
        let of = counted.map_or_else(
            || format!("a file of {size}"),
            |counted| grouped(counted.total),
        );
        format!("Lines {start} to {last} of {of}. Read on with start_line {next}.")
    };
    format!("{}\n[{note}]", lines.join("\n"))
}

/// `raw` as text. A [`Gather::Capped`] line may end inside a character,
/// which is left out. The same at [`Gather::Eof`] means that the file
/// itself ends there, so it is refused like any other file that is no text.
fn decode<'a>(raw: &'a [u8], gather: Gather, input: &ReadInput) -> Result<&'a str, ToolError> {
    let whole = match std::str::from_utf8(raw) {
        Err(err) if gather == Gather::Capped && err.error_len().is_none() => {
            &raw[..err.valid_up_to()]
        }
        _ => raw,
    };
    std::str::from_utf8(whole).map_err(|_| super::not_utf8(&input.path))
}

/// The lines of a file, and the bytes of the first one a call asked for.
struct Counted {
    total: usize,
    first: usize,
}

/// Counts the lines of `file` and the bytes of line `start`, unless the
/// file is over [`COUNTED_BYTES`].
fn count_lines(
    mut file: &std::fs::File,
    path: &Path,
    total_bytes: u64,
    start: usize,
) -> Result<Option<Counted>, ToolError> {
    if total_bytes > COUNTED_BYTES {
        return Ok(None);
    }
    file.rewind().map_err(ToolError::io_at("read", path))?;
    let mut reader = BufReader::new(file.take(COUNTED_BYTES));
    let mut counted = Counted { total: 0, first: 0 };
    let mut line = Vec::new();
    while reader
        .read_until(b'\n', &mut line)
        .map_err(ToolError::io_at("read", path))?
        > 0
    {
        counted.total += 1;
        if counted.total == start {
            counted.first = line.strip_suffix(b"\n").unwrap_or(&line).len();
        }
        line.clear();
    }
    Ok(Some(counted))
}

/// Scan `skip` lines out of `reader` without keeping them. Returns
/// `Some((whole, partial))` when the file ended first, so the caller
/// can name the real line count: `whole` complete lines plus a
/// trailing line with no newline.
fn skip_lines<R: BufRead>(
    reader: &mut R,
    path: &Path,
    skip: usize,
) -> Result<Option<(usize, usize)>, ToolError> {
    let mut skip_left = skip;
    let mut whole = 0usize;
    let mut partial = 0usize;
    while skip_left > 0 {
        // A chunk without a newline is a partial line, not a whole
        // one: lines span refills, so only a newline ends a line here.
        let step = {
            let available = reader.fill_buf().map_err(ToolError::io_at("read", path))?;
            if available.is_empty() {
                None
            } else if let Some(i) = available.iter().position(|&b| b == b'\n') {
                whole += 1;
                partial = 0;
                Some((i + 1, true))
            } else {
                partial += available.len();
                Some((available.len(), false))
            }
        };
        match step {
            Some((consumed, found_newline)) => {
                reader.consume(consumed);
                if found_newline {
                    skip_left -= 1;
                }
            }
            None => return Ok(Some((whole, partial))),
        }
    }
    Ok(None)
}

/// How [`gather_line`]'s line ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gather {
    /// A newline was read into the buffer.
    Newline,
    /// The cap was reached without a newline, and more bytes remain.
    Capped,
    /// The file ended. The buffer holds a trailing line without a
    /// newline, or nothing at all.
    Eof,
}

/// Read one line out of `reader` into `raw`, which is cleared first
/// and never extended past `cap` bytes, so a newline-free line cannot
/// balloon the buffer.
fn gather_line<R: BufRead>(
    reader: &mut R,
    path: &Path,
    raw: &mut Vec<u8>,
    cap: usize,
) -> Result<Gather, ToolError> {
    raw.clear();
    raw.reserve(cap.min(4096));
    loop {
        let step = {
            let available = reader.fill_buf().map_err(ToolError::io_at("read", path))?;
            if available.is_empty() {
                None
            } else {
                let room = cap - raw.len();
                let window = &available[..room.min(available.len())];
                if let Some(i) = window.iter().position(|&b| b == b'\n') {
                    raw.extend_from_slice(&window[..=i]);
                    Some((i + 1, true))
                } else {
                    raw.extend_from_slice(window);
                    Some((window.len(), false))
                }
            }
        };
        match step {
            Some((consumed, found_newline)) => {
                reader.consume(consumed);
                if found_newline {
                    return Ok(Gather::Newline);
                }
            }
            None => return Ok(Gather::Eof),
        }
        if raw.len() >= cap {
            // Peek past the cap: bytes still waiting mean a genuine
            // cap, an empty buffer means the file ended exactly on
            // the cap, which is EOF, not a cut character.
            let more = !reader
                .fill_buf()
                .map_err(ToolError::io_at("read", path))?
                .is_empty();
            return Ok(if more { Gather::Capped } else { Gather::Eof });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::fs;
    use std::path::PathBuf;

    use kage_core::CancelFlag;

    use super::*;

    fn run(
        tool: &ReadTool,
        workdir: &Path,
        input: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let cancel = CancelFlag::new();
        let cx = ToolContext::new(workdir, &cancel);
        tool.execute(input, &cx)
    }

    #[test]
    fn reads_full_file() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("hello.txt"), "line1\nline2\nline3").unwrap();
        let out = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"path":"hello.txt"}),
        )
        .unwrap();
        assert_eq!(out.text, "line1\nline2\nline3");
        assert!(!out.is_error);
    }

    #[test]
    fn slices_by_line_range() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("f.txt"), "a\nb\nc\nd\ne").unwrap();
        let out = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"path":"f.txt","start_line":2,"end_line":4}),
        )
        .unwrap();
        assert_eq!(out.text, "b\nc\nd");
    }

    /// What one call returns of `path`, which the loop never cuts again.
    fn page(dir: &Path, path: &str, start_line: usize) -> String {
        let input = serde_json::json!({"path": path, "start_line": start_line});
        let text = run(&ReadTool::default(), dir, input).unwrap().text;
        assert!(OutputLimits::default().fit(&text), "{}", text.len());
        text
    }

    /// The `start_line` the last line of a page names, and the lines before
    /// it.
    fn read_on(page: &str) -> Option<(&str, usize)> {
        let (lines, note) = page.rsplit_once("\n[")?;
        let (_, next) = note
            .strip_suffix(".]")?
            .rsplit_once(" on with start_line ")?;
        Some((lines, next.parse().unwrap()))
    }

    #[test]
    fn pages_join_up_to_the_whole_file() {
        let dir = tempfile::tempdir().unwrap();
        let numbered = |lines: usize, rest: &str| -> String {
            let lines: Vec<String> = (1..=lines).map(|n| format!("{n}{rest}\n")).collect();
            lines.concat()
        };
        for (file, pages) in [
            (numbered(5_000, ""), 3),
            (numbered(5_000, &" caf\u{e9}".repeat(6)), 5),
            (numbered(2_001, ""), 2),
            (numbered(2_000, ""), 1),
            (format!("{}end", numbered(2_500, "")), 2),
            (format!("{}\n", "x".repeat(99)).repeat(500), 1),
            (format!("{}\n", "x".repeat(99)).repeat(500) + "x", 2),
        ] {
            fs::write(dir.path().join("f.txt"), &file).unwrap();
            let (mut joined, mut start, mut count) = (String::new(), 1, 1);
            loop {
                let text = page(dir.path(), "f.txt", start);
                let Some((lines, next)) = read_on(&text) else {
                    joined.push_str(&text);
                    break;
                };
                joined.push_str(lines);
                joined.push('\n');
                (start, count) = (next, count + 1);
            }
            assert!(joined == file, "{} bytes of {}", joined.len(), file.len());
            assert_eq!(count, pages);
        }
    }

    #[test]
    fn a_page_says_which_lines_it_has_and_where_to_read_on() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("f.txt"), "line\n".repeat(5_230)).unwrap();
        let text = page(dir.path(), "f.txt", 1);
        let note = text.lines().last().unwrap();
        assert_eq!(
            note,
            "[Lines 1 to 1999 of 5,230. Read on with start_line 2000.]"
        );
        let input = serde_json::json!({"path": "f.txt", "start_line": 10, "end_line": 2_009});
        let asked = run(&ReadTool::default(), dir.path(), input).unwrap().text;
        assert_eq!(asked.lines().count(), 2_000);
        assert!(!asked.contains('['), "{asked}");
    }

    #[test]
    fn a_file_too_large_to_count_is_named_by_its_size() {
        let dir = tempfile::tempdir().unwrap();
        let file = fs::File::create(dir.path().join("f.txt")).unwrap();
        std::io::Write::write_all(&mut &file, "line\n".repeat(3_000).as_bytes()).unwrap();
        file.set_len(64 * 1024 * 1024).unwrap();
        let text = page(dir.path(), "f.txt", 1);
        let note = text.lines().last().unwrap();
        assert_eq!(
            note,
            "[Lines 1 to 1999 of a file of 64.0 MB. Read on with start_line 2000.]"
        );
    }

    /// The line is never cut inside a character, and the lines after it
    /// stay within reach.
    #[test]
    fn a_line_longer_than_a_page_shows_its_start_and_says_how_long_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let long = "\u{1F600}".repeat(20_000);
        fs::write(dir.path().join("f.txt"), format!("a\n{long}\nlast\n")).unwrap();

        let (first, next) = (page(dir.path(), "f.txt", 1), 2);
        assert_eq!(read_on(&first), Some(("a", next)));
        let text = page(dir.path(), "f.txt", next);
        let (shown, next) = read_on(&text).unwrap();
        assert!(shown.len() > 49_000, "{}", shown.len());
        assert!(shown.chars().all(|c| c == '\u{1F600}'));
        assert!(
            text.contains("[Line 2 of 3 is 80,000 bytes long. Only its first "),
            "{}",
            &text[shown.len()..]
        );
        assert_eq!(page(dir.path(), "f.txt", next), "last\n");

        fs::write(dir.path().join("one.txt"), "a".repeat(50_001)).unwrap();
        let only = page(dir.path(), "one.txt", 1);
        assert!(only.ends_with(" Show another part of it with shell.]"));
    }

    /// `end_line` before `start_line` has always been an empty
    /// success; it must not turn into a false line-count error.
    #[test]
    fn an_inverted_range_is_an_empty_success() {
        let dir = tempfile::tempdir().unwrap();
        let mut body = String::new();
        for n in 1..=1000 {
            let _ = writeln!(body, "L{n}");
        }
        fs::write(dir.path().join("f.txt"), &body).unwrap();
        let out = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"path":"f.txt","start_line":50,"end_line":10}),
        )
        .unwrap();
        assert_eq!(out.text, "");
    }

    #[test]
    fn missing_file_error_names_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let err = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"path":"missing.txt"}),
        )
        .unwrap_err()
        .to_string();
        let missing = dir.path().canonicalize().unwrap().join("missing.txt");
        let prefix = format!("cannot read {}: ", missing.display());
        assert!(err.starts_with(&prefix), "{err}");
    }

    #[test]
    fn invalid_input_returns_json_error() {
        let dir = tempfile::tempdir().unwrap();
        let err = run(&ReadTool::default(), dir.path(), serde_json::json!({})).unwrap_err();
        assert!(matches!(err, ToolError::Json(_)), "got {err:?}");
    }

    #[test]
    fn end_line_beyond_eof_clamps() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("short.txt"), "a\nb").unwrap();
        let out = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"path":"short.txt","start_line":1,"end_line":1000}),
        )
        .unwrap();
        assert_eq!(out.text, "a\nb");
    }

    #[test]
    fn zero_line_numbers_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("f.txt"), "a\nb\n").unwrap();
        for input in [
            serde_json::json!({"path":"f.txt","start_line":0}),
            serde_json::json!({"path":"f.txt","end_line":0}),
            serde_json::json!({"path":"f.txt","start_line":1,"end_line":0}),
        ] {
            let err = run(&ReadTool::default(), dir.path(), input).unwrap_err();
            assert!(matches!(err, ToolError::InvalidInput(_)), "{err:?}");
            assert!(err.to_string().contains("1-based"), "{err}");
        }
    }

    #[test]
    fn a_slice_reaching_eof_keeps_the_trailing_newline() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("f.txt"), "a\nb\nc\n").unwrap();
        let out = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"path":"f.txt","start_line":2}),
        )
        .unwrap();
        assert_eq!(out.text, "b\nc\n");
        let out = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"path":"f.txt"}),
        )
        .unwrap();
        assert_eq!(out.text, "a\nb\nc\n");
        let out = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"path":"f.txt","end_line":2}),
        )
        .unwrap();
        assert_eq!(out.text, "a\nb");
    }

    #[test]
    fn sliced_crlf_lines_are_folded_to_lf() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("f.txt"), "a\r\nb\r\n").unwrap();
        let out = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"path":"f.txt","start_line":1,"end_line":1}),
        )
        .unwrap();
        assert_eq!(out.text, "a");
    }

    /// Invalid bytes before the cap are still a binary file: the
    /// oversized-line tolerance must not loosen the rejection.
    #[test]
    fn a_long_line_with_invalid_utf8_is_still_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = vec![b'x'; 25_000];
        bytes.extend_from_slice(&[0xff, 0xfe]);
        bytes.resize(75_000, b'y');
        fs::write(dir.path().join("bin.txt"), &bytes).unwrap();
        let err = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"path":"bin.txt"}),
        )
        .unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)), "{err:?}");
        assert!(err.to_string().contains("UTF-8"), "{err}");
    }

    /// A file that merely ends with an incomplete sequence, with the
    /// cap nowhere in sight, is a torn file and stays rejected.
    #[test]
    fn an_incomplete_sequence_at_eof_is_still_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = b"ok text ".to_vec();
        bytes.extend_from_slice(&[0xf0, 0x9f, 0x98]);
        fs::write(dir.path().join("torn.txt"), &bytes).unwrap();
        let err = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"path":"torn.txt"}),
        )
        .unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)), "{err:?}");
        assert!(err.to_string().contains("UTF-8"), "{err}");
    }

    /// A file of exactly gather-cap bytes ending in an incomplete
    /// sequence is torn at EOF, not split by the cap: nothing is left
    /// to read, so no character was cut. It must stay a binary-file
    /// error, like any torn file.
    #[test]
    fn an_incomplete_sequence_at_eof_on_the_cap_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = vec![b'a'; 49_999];
        bytes.extend_from_slice(&[0xf0, 0x9f, 0x98]);
        fs::write(dir.path().join("torn.txt"), &bytes).unwrap();
        let out = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"path":"torn.txt"}),
        );
        let err = match out {
            Ok(out) => panic!(
                "a file torn at EOF on the cap came back as truncated text, not an error: {:?}",
                &out.text[..out.text.len().min(80)]
            ),
            Err(err) => err,
        };
        assert!(matches!(err, ToolError::InvalidInput(_)), "{err:?}");
        assert!(err.to_string().contains("UTF-8"), "{err}");
    }

    #[test]
    fn a_binary_file_is_rejected_not_mojibake() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("bin.dat"), [0xffu8, 0xfe, 0x00]).unwrap();
        let err = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"path":"bin.dat"}),
        )
        .unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)), "{err:?}");
        assert!(err.to_string().contains("bin.dat"), "{err}");
        assert!(err.to_string().contains("UTF-8"), "{err}");
    }

    /// One small file per sniffable format: the tool attaches it as
    /// base64 media instead of rejecting it as binary.
    #[test]
    fn image_files_come_back_as_attached_media() {
        use base64::Engine as _;
        let cases: [(&str, Vec<u8>, &str); 4] = [
            (
                "shot.png",
                [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 7, 8].into(),
                "image/png",
            ),
            (
                "photo.jpg",
                [0xFF, 0xD8, 0xFF, 0xE0, 1, 2].into(),
                "image/jpeg",
            ),
            ("anim.gif", b"GIF89a\x01\x00\x01\x00".to_vec(), "image/gif"),
            (
                "pic.webp",
                b"RIFF\x12\x00\x00\x00WEBPVP8 ".to_vec(),
                "image/webp",
            ),
        ];
        for (name, bytes, mime) in cases {
            let dir = tempfile::tempdir().unwrap();
            fs::write(dir.path().join(name), &bytes).unwrap();
            let out = run(
                &ReadTool::default(),
                dir.path(),
                serde_json::json!({"path": name}),
            )
            .unwrap();
            assert!(!out.is_error, "{name}");
            assert_eq!(out.media.len(), 1, "{name}");
            assert_eq!(out.media[0].mime, mime, "{name}");
            assert_eq!(
                base64::engine::general_purpose::STANDARD
                    .decode(&out.media[0].data)
                    .unwrap(),
                bytes,
                "{name}"
            );
            assert!(
                out.text.contains(name) && out.text.contains(mime),
                "{}",
                out.text
            );
        }
    }

    /// A text file named `.png` is read as text: the sniffer trusts
    /// bytes, never the declared extension.
    #[test]
    fn an_extension_alone_does_not_make_an_image() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("fake.png"), "just text").unwrap();
        let out = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"path":"fake.png"}),
        )
        .unwrap();
        assert!(out.media.is_empty());
        assert_eq!(out.text, "just text");
    }

    #[test]
    fn an_oversized_image_is_refused_with_its_size() {
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = vec![0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        bytes.resize(MAX_IMAGE_BYTES + 1, 0);
        fs::write(dir.path().join("huge.png"), &bytes).unwrap();
        let err = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"path":"huge.png"}),
        )
        .unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)), "{err:?}");
        let msg = err.to_string();
        assert!(msg.contains("huge.png"), "{msg}");
        assert!(msg.contains("Downscale"), "{msg}");
        assert!(msg.contains(&MAX_IMAGE_BYTES.to_string()), "{msg}");
    }

    #[test]
    fn line_ranges_are_ignored_for_images_with_a_note() {
        let dir = tempfile::tempdir().unwrap();
        let png = [0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        fs::write(dir.path().join("shot.png"), png).unwrap();
        let out = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"path":"shot.png","start_line":1,"end_line":2}),
        )
        .unwrap();
        assert_eq!(out.media.len(), 1);
        assert!(
            out.text.contains("Line ranges do not apply to images"),
            "{}",
            out.text
        );
    }

    #[test]
    fn confined_read_rejects_escape() {
        let (root, work) = nested_workdir();
        fs::write(root.path().join("outside-read.txt"), "secret").unwrap();
        let cancel = CancelFlag::new();
        let cx = ToolContext::new(&work, &cancel).with_confine();
        let err = ReadTool::default()
            .execute(serde_json::json!({"path":"../outside-read.txt"}), &cx)
            .unwrap_err();
        assert!(matches!(err, ToolError::Path { .. }), "got {err:?}");
    }

    /// The note at a cut names a file outside the worktree of a confined
    /// agent. It may read and search that one, but not the files around it,
    /// and it may not write there.
    #[test]
    fn a_confined_agent_reads_the_saved_outputs_of_its_own_session() {
        use kage_core::OutputLimits;
        use kage_core::permissions::PermissionAction::Deny;

        use crate::builtin::{grep::GrepTool, write::WriteTool};

        let (root, work) = nested_workdir();
        let own = root.path().join("sessions/own/output");
        let other = root.path().join("sessions/other/output");
        for dir in [&own, &other] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("call_1.txt"), "first\nneedle\n").unwrap();
        }
        fs::write(root.path().join("sessions/own.jsonl"), "needle").unwrap();
        let cancel = CancelFlag::new();
        let cx = ToolContext::new(&work, &cancel)
            .with_confine()
            .with_output(OutputLimits::default(), Some(&own));
        let read = |path: PathBuf, cx: &ToolContext<'_>| {
            let input = serde_json::json!({"path": path});
            ReadTool::default().execute(input, cx)
        };
        let grep = |path: PathBuf| {
            let input = serde_json::json!({"path": path, "pattern": "needle"});
            GrepTool::default().execute(input, &cx)
        };

        let saved = own.join("call_1.txt");
        assert_eq!(read(saved.clone(), &cx).unwrap().text, "first\nneedle\n");
        assert!(grep(saved.clone()).unwrap().text.contains(":2:needle"));
        for refused in [
            other.join("call_1.txt"),
            own.join("../../own.jsonl"),
            root.path().join("sessions"),
        ] {
            let said = read(refused.clone(), &cx).unwrap_err().to_string();
            assert!(said.contains("escapes workdir"), "{said}");
            grep(refused).unwrap_err();
        }
        let input = serde_json::json!({"path": saved, "content": "changed"});
        WriteTool.execute(input, &cx).unwrap_err();
        assert_eq!(fs::read_to_string(&saved).unwrap(), "first\nneedle\n");

        let rules = [(format!("{}/**", own.display()), Deny)].into();
        let said = read(saved, &cx.clone().with_read_rules(&rules)).unwrap_err();
        assert!(said.to_string().contains("permissions.read denies it"));
    }

    #[test]
    fn unconfined_read_reaches_outside_only_by_an_absolute_path() {
        let (root, work) = nested_workdir();
        let outside = root.path().join("outside-read.txt");
        fs::write(&outside, "text").unwrap();
        let err = run(
            &ReadTool::default(),
            &work,
            serde_json::json!({"path":"../outside-read.txt"}),
        )
        .unwrap_err();
        assert!(err.to_string().contains("use an absolute path"), "{err}");
        let out = run(
            &ReadTool::default(),
            &work,
            serde_json::json!({"path": outside}),
        )
        .unwrap();
        assert_eq!(out.text, "text");
    }

    #[cfg(unix)]
    #[test]
    fn a_secret_name_linking_to_another_file_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("app.conf"), "KEY=secret").unwrap();
        std::os::unix::fs::symlink(dir.path().join("app.conf"), dir.path().join(".env")).unwrap();
        let err = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"path":".env"}),
        )
        .unwrap_err();
        assert!(err.to_string().contains("holds secrets"), "{err}");
    }

    #[test]
    fn a_secret_file_is_not_read_but_its_template_is() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".env"), "KEY=secret").unwrap();
        fs::write(dir.path().join(".env.example"), "KEY=").unwrap();
        let err = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"path":".env"}),
        )
        .unwrap_err();
        assert!(err.to_string().contains("holds secrets"), "{err}");
        assert!(!err.to_string().contains("KEY=secret"), "{err}");
        let out = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"path":".env.example"}),
        )
        .unwrap();
        assert_eq!(out.text, "KEY=");
    }

    /// A workdir inside its own temp root, so `..` stays private to
    /// the test.
    fn nested_workdir() -> (tempfile::TempDir, std::path::PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        fs::create_dir(&work).unwrap();
        (root, work)
    }

    #[test]
    fn filepath_is_accepted_as_an_alias_for_path() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "hello").unwrap();
        let out = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"filePath":"a.txt"}),
        )
        .unwrap();
        assert_eq!(out.text, "hello");
        // The canonical key still works: the alias is additive.
        let out = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"path":"a.txt"}),
        )
        .unwrap();
        assert_eq!(out.text, "hello");
    }

    /// ~2.1MB, 10,000 lines, each tagged with its 1-based number.
    fn big_numbered_file(dir: &Path) -> u64 {
        let filler = "x".repeat(199);
        let mut body = String::new();
        for n in 1..=10_000u64 {
            let _ = writeln!(body, "L{n:06} {filler}");
        }
        fs::write(dir.join("big.txt"), &body).unwrap();
        10_000
    }

    #[test]
    fn read_past_the_byte_cap_returns_the_requested_lines() {
        let dir = tempfile::tempdir().unwrap();
        let last = big_numbered_file(dir.path());
        let out = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"path":"big.txt","start_line":last,"end_line":last}),
        )
        .unwrap();
        assert!(
            out.text.starts_with("L010000 "),
            "wanted the requested line, got: {}",
            &out.text[..60.min(out.text.len())]
        );
    }

    /// A requested line that straddles the reader's refill boundary
    /// must still land exactly: 40 lines of 208 bytes cross the
    /// default 8192-byte chunk edge mid-line.
    #[test]
    fn a_line_spanning_a_reader_refill_is_still_found() {
        let dir = tempfile::tempdir().unwrap();
        let filler = "x".repeat(199);
        let mut body = String::new();
        for n in 1..=41usize {
            let _ = writeln!(body, "L{n:06} {filler}");
        }
        fs::write(dir.path().join("f.txt"), &body).unwrap();
        let out = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"path":"f.txt","start_line":41,"end_line":41}),
        )
        .unwrap();
        assert_eq!(out.text.lines().count(), 1, "{}", &out.text[..80]);
        assert!(
            out.text.starts_with("L000041 "),
            "wanted line 41, got: {}",
            &out.text[..60.min(out.text.len())]
        );
    }

    #[test]
    fn read_distinguishes_past_the_cap_from_past_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let last = big_numbered_file(dir.path());
        let existing = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"path":"big.txt","start_line":last,"end_line":last}),
        );
        let absent = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"path":"big.txt","start_line":last + 1_000_000,"end_line":last + 1_000_000}),
        );
        assert!(existing.is_ok(), "an existing line past the cap must read");
        let err = absent.unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)), "{err:?}");
        assert!(err.to_string().contains("past the end"), "{err}");
        assert!(err.to_string().contains("10000 lines"), "{err}");
    }

    #[test]
    fn a_range_that_fits_has_no_note() {
        let dir = tempfile::tempdir().unwrap();
        big_numbered_file(dir.path());
        let out = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"path":"big.txt","start_line":1,"end_line":5}),
        )
        .unwrap();
        assert_eq!(out.text.lines().count(), 5, "{}", out.text);
        assert!(out.text.starts_with("L000001 "), "{}", out.text);
        assert!(!out.text.contains('['), "{}", out.text);
    }

    #[test]
    fn read_past_the_end_of_the_file_is_an_error_naming_the_count() {
        let dir = tempfile::tempdir().unwrap();
        let last = big_numbered_file(dir.path());
        let err = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"path":"big.txt","start_line":last,"end_line":last + 500}),
        )
        .unwrap();
        assert!(err.text.starts_with("L010000 "), "{}", err.text);
        // An `end_line` past EOF still clamps; only a `start_line` past
        // EOF is an error.
        let err = run(
            &ReadTool::default(),
            dir.path(),
            serde_json::json!({"path":"big.txt","start_line":last + 1}),
        )
        .unwrap_err();
        assert!(err.to_string().contains("past the end"), "{err}");
    }
}
