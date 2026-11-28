//! Shared Server-Sent-Events frame parsing.
//!
//! One reader serves both SSE consumers: HTTP providers stream model
//! events with event names, and the MCP HTTP transport forwards
//! JSON-RPC payloads under a per-frame byte cap so a server cannot
//! exhaust memory with one endless stream of lines. A frame is the
//! data payload (successive `data` fields joined with `\n`) plus the
//! optional `event:` name; blank lines terminate a frame and `:`
//! lines are comments.

use std::io::{self, BufRead, Read};

/// One decoded SSE frame: the `event:` name, when the stream sends
/// one, and the joined `data:` payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SseFrame {
    /// The `event:` field, `None` when the frame has none.
    pub name: Option<String>,
    /// The data field values joined with `\n`.
    pub data: String,
}

/// How an SSE frame ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameEnd {
    /// A blank line terminated the frame.
    BlankLine,
    /// The stream ended with the frame still buffered.
    Eof,
}

/// Read one SSE frame from `reader`, or `None` at end of stream.
///
/// Blank lines terminate a frame, `:` lines are comments, `event:`
/// sets the name, and successive data fields join with `\n`. A data
/// field is `data: value` with at most one leading space removed, or
/// a bare `data` line with an empty value. A frame still buffered at
/// EOF is flushed before the terminating `None`. An unnamed frame
/// with empty data (a bare `data` keepalive line) is skipped rather
/// than returned. When `max_bytes` is set, a frame reading more than
/// that many bytes fails with an [`io::ErrorKind::InvalidData`] error,
/// and each line is read only up to what remains of the cap.
///
/// # Errors
///
/// A line read fails, or `max_bytes` is set and the frame exceeds it.
pub fn read_frame<R: BufRead>(
    reader: &mut R,
    max_bytes: Option<u64>,
) -> io::Result<Option<SseFrame>> {
    Ok(read_frame_with_end(reader, max_bytes)?.map(|(frame, _)| frame))
}

/// Read one SSE frame and its ending, or `None` at end of stream.
///
/// Uses the same framing, keepalive handling, and optional byte cap as
/// [`read_frame`]. A buffered frame flushed at EOF has [`FrameEnd::Eof`],
/// even when its final data line ends with a newline. Only a blank line
/// produces [`FrameEnd::BlankLine`].
///
/// # Errors
///
/// A line read fails, or `max_bytes` is set and the frame exceeds it.
pub fn read_frame_with_end<R: BufRead>(
    reader: &mut R,
    max_bytes: Option<u64>,
) -> io::Result<Option<(SseFrame, FrameEnd)>> {
    let mut name = String::new();
    let mut data = String::new();
    let mut have_content = false;
    let mut have_data = false;
    let mut frame_bytes = 0u64;
    let mut line = String::new();
    loop {
        line.clear();
        let n = match max_bytes {
            Some(limit) => {
                let remaining = limit.saturating_sub(frame_bytes).saturating_add(1);
                reader.by_ref().take(remaining).read_line(&mut line)?
            }
            None => reader.read_line(&mut line)?,
        };
        if let Some(limit) = max_bytes {
            frame_bytes = frame_bytes.saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
            if frame_bytes > limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "sse frame exceeds size cap",
                ));
            }
        }
        if n == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if have_content && !(name.is_empty() && data.is_empty()) {
                return Ok(Some((
                    take_frame(&mut name, &mut data),
                    FrameEnd::BlankLine,
                )));
            }
            // An unnamed empty-data frame is a keepalive, not an
            // event: reset and keep reading instead of surfacing a
            // payload the consumers would fail to parse.
            frame_bytes = 0;
            name.clear();
            data.clear();
            have_content = false;
            have_data = false;
        } else if let Some(rest) = trimmed.strip_prefix("event:") {
            rest.trim_start().clone_into(&mut name);
            have_content = true;
        } else if let Some(rest) = trimmed.strip_prefix("data:") {
            if have_data {
                data.push('\n');
            }
            data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
            have_data = true;
            have_content = true;
        } else if trimmed == "data" {
            if have_data {
                data.push('\n');
            }
            have_data = true;
            have_content = true;
        }
        // Comment lines (`:` prefix) match no field and are ignored.
    }
    if have_content && !(name.is_empty() && data.is_empty()) {
        return Ok(Some((take_frame(&mut name, &mut data), FrameEnd::Eof)));
    }
    Ok(None)
}

/// Move the accumulators into a frame, dropping an empty event name.
fn take_frame(name: &mut String, data: &mut String) -> SseFrame {
    SseFrame {
        name: (!name.is_empty()).then(|| std::mem::take(name)),
        data: std::mem::take(data),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;

    fn frame(bytes: &[u8]) -> Option<SseFrame> {
        let mut reader = BufReader::new(bytes);
        read_frame(&mut reader, None).unwrap()
    }

    #[test]
    fn frame_end_distinguishes_blank_lines_from_eof() {
        for (bytes, expected) in [
            (&b"data: tail\n\n"[..], FrameEnd::BlankLine),
            (&b"data: tail\r\n\r\n"[..], FrameEnd::BlankLine),
            (&b"data: tail"[..], FrameEnd::Eof),
            (&b"data: tail\n"[..], FrameEnd::Eof),
            (&b"data: tail\r\n"[..], FrameEnd::Eof),
        ] {
            let mut reader = BufReader::new(bytes);
            let (frame, end) = read_frame_with_end(&mut reader, None).unwrap().unwrap();
            assert_eq!(frame.data, "tail");
            assert_eq!(end, expected);
            assert!(read_frame_with_end(&mut reader, None).unwrap().is_none());
        }
    }

    #[test]
    fn frame_end_is_preserved_after_skipping_keepalives() {
        let mut reader = BufReader::new(&b": comment\n\ndata:\n\ndata: first\n\ndata: tail"[..]);
        let (frame, end) = read_frame_with_end(&mut reader, None).unwrap().unwrap();
        assert_eq!(frame.data, "first");
        assert_eq!(end, FrameEnd::BlankLine);
        let (frame, end) = read_frame_with_end(&mut reader, None).unwrap().unwrap();
        assert_eq!(frame.data, "tail");
        assert_eq!(end, FrameEnd::Eof);
    }

    #[test]
    fn multi_line_data_joins_with_newlines() {
        let f = frame(b"data: a\ndata: b\ndata: c\n\n").unwrap();
        assert_eq!(f.name, None);
        assert_eq!(f.data, "a\nb\nc");
    }

    #[test]
    fn event_names_and_data_fields_are_kept() {
        let f = frame(b"event: message\ndata: {\"a\":1}\n\n").unwrap();
        assert_eq!(f.name.as_deref(), Some("message"));
        assert_eq!(f.data, "{\"a\":1}");
    }

    #[test]
    fn comments_and_unknown_fields_are_skipped() {
        let f = frame(b": keep-alive\nretry: 5\ndata: x\n\n").unwrap();
        assert_eq!(f.name, None);
        assert_eq!(f.data, "x");
        assert!(frame(b": only a comment\n\n").is_none());
    }

    #[test]
    fn a_bare_data_line_is_a_keepalive_between_frames() {
        let mut reader = BufReader::new(&b"data:\n\ndata: real\n\n"[..]);
        let f = read_frame(&mut reader, None).unwrap().unwrap();
        assert_eq!(f.name, None);
        assert_eq!(f.data, "real");
    }

    #[test]
    fn a_data_value_keeps_all_but_one_separator_space() {
        assert_eq!(frame(b"data:  x\n\n").unwrap().data, " x");
        assert_eq!(frame(b"data:\tx\n\n").unwrap().data, "\tx");
        assert_eq!(frame(b"data:   x\n\n").unwrap().data, "  x");
    }

    #[test]
    fn leading_empty_data_fields_are_preserved() {
        assert_eq!(frame(b"data:\ndata: x\n\n").unwrap().data, "\nx");
        assert_eq!(frame(b"data:\ndata:\ndata: x\n\n").unwrap().data, "\n\nx");
    }

    #[test]
    fn a_bare_data_field_is_an_empty_data_line() {
        assert_eq!(frame(b"data\ndata: x\n\n").unwrap().data, "\nx");
        assert_eq!(frame(b"data: x\ndata\n\n").unwrap().data, "x\n");
    }

    #[test]
    fn a_named_frame_with_empty_data_is_kept() {
        let f = frame(b"event: ping\ndata:\n\n").unwrap();
        assert_eq!(f.name.as_deref(), Some("ping"));
        assert!(f.data.is_empty());
    }

    #[test]
    fn crlf_endings_and_missing_space_after_the_colon_parse() {
        let f = frame(b"event:ping\r\ndata:x\r\n\r\n").unwrap();
        assert_eq!(f.name.as_deref(), Some("ping"));
        assert_eq!(f.data, "x");
    }

    #[test]
    fn an_unterminated_frame_flushes_at_eof() {
        assert_eq!(frame(b"data: tail").unwrap().data, "tail");
        assert!(frame(b"").is_none());
    }

    #[test]
    fn a_frame_over_the_cap_is_rejected() {
        let mut reader = BufReader::new(&b"data: 0123456789abcdef\n\n"[..]);
        let err = read_frame(&mut reader, Some(8)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(err.to_string(), "sse frame exceeds size cap");
    }

    #[test]
    fn the_cap_spans_the_whole_frame_but_resets_per_frame() {
        let mut reader = BufReader::new(&b"data: 12\ndata: 34\ndata: 56\n\ndata: ok\n\n"[..]);
        // Three data lines (27 bytes) exceed the 20-byte cap together.
        assert_eq!(
            read_frame(&mut reader, Some(20)).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let mut reader = BufReader::new(&b"data: 12\ndata: 34\n\ndata: ok\n\n"[..]);
        let f = read_frame(&mut reader, Some(20)).unwrap().unwrap();
        assert_eq!(f.data, "12\n34");
        let f = read_frame(&mut reader, Some(20)).unwrap().unwrap();
        assert_eq!(f.data, "ok");
    }
}
