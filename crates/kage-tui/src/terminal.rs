//! Acquire and release the terminal in raw alt-screen mode.
//!
//! [`Tui`] wraps [`ratatui::DefaultTerminal`] with a small lifecycle
//! helper that also enables bracketed paste, opts into the kitty
//! keyboard protocol (so `Shift+Enter` and other modified keys are
//! transmitted reliably), and installs a panic hook so a crashing run
//! never strands the user's tty in raw mode. Drop reverses every state
//! change in the right order.
//!
//! Tests render against [`ratatui::backend::TestBackend`] directly; the
//! lifecycle wrapper is only meaningful with a real tty.
//!
//! `InputReader` reads terminal events on a thread so the run loop
//! can wait on them next to engine events. It drops OSC replies
//! (`ESC ] 11;rgb:... BEL`) that reach the input after the program
//! which asked for them has gone: crossterm would report them as
//! typed keys, and their BEL as `Ctrl+G`.
//!
//! [`forward_typed_lines`] reads lines from the terminal while the TUI
//! is suspended and stops on request, so a host flow that waits for
//! either typed input or something else can hand the terminal back
//! without asking for a key press.

use std::collections::VecDeque;
use std::io::{self, IsTerminal as _, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
#[cfg(unix)]
use nix::sys::signal::{Signal, raise};
use ratatui::DefaultTerminal;
use ratatui::crossterm::cursor::SetCursorStyle;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{self, EnterAlternateScreen};

use kage_core::sync::lock;

use crate::error::TuiError;
use crate::theme::ColorDepth;

static PANIC_HOOK: Once = Once::new();

/// Terminal features this process currently has enabled. The panic
/// hook and [`Tui`] cleanup read these so a feature is released once,
/// and only when this process actually owns it.
static BRACKETED_PASTE_OWNED: AtomicBool = AtomicBool::new(false);
static KITTY_FLAGS_OWNED: AtomicBool = AtomicBool::new(false);
static MOUSE_CAPTURE_OWNED: AtomicBool = AtomicBool::new(false);

/// Features this process has enabled and must release.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct OwnedModes {
    bracketed_paste: bool,
    kitty_flags: bool,
    mouse_capture: bool,
}

/// Claim ownership of every enabled feature and clear the flags, so a
/// second cleanup call releases nothing.
fn take_owned_modes() -> OwnedModes {
    OwnedModes {
        bracketed_paste: BRACKETED_PASTE_OWNED.swap(false, Ordering::SeqCst),
        kitty_flags: KITTY_FLAGS_OWNED.swap(false, Ordering::SeqCst),
        mouse_capture: MOUSE_CAPTURE_OWNED.swap(false, Ordering::SeqCst),
    }
}

/// Release every feature this process still owns and report what was
/// released. Safe to call from [`Drop`] and the panic hook in either
/// order; a second call has nothing left to release.
fn release_owned_modes() -> OwnedModes {
    let owned = take_owned_modes();
    if owned.mouse_capture {
        let _ = execute!(io::stdout(), DisableMouseCapture);
    }
    if owned.kitty_flags {
        let _ = execute!(io::stdout(), PopKeyboardEnhancementFlags);
    }
    if owned.bracketed_paste {
        let _ = execute!(io::stdout(), DisableBracketedPaste);
    }
    owned
}

/// The keyboard-enhancement flags we request. We only ask for the bare
/// minimum that buys `Shift+Enter` and `Ctrl+I` vs `Tab` disambiguation.
/// Pushing more aggressive flags (`REPORT_ALL_KEYS_AS_ESCAPE_CODES`,
/// `REPORT_EVENT_TYPES`) caused some terminals to ignore the entire
/// request, dropping Shift+Enter back to plain Enter.
const KITTY_FLAGS: KeyboardEnhancementFlags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES;

/// How often [`forward_typed_lines`] checks its stop flag.
const LINE_POLL: Duration = Duration::from_millis(50);

/// How long a possible OSC reply may pause before its held keys are
/// delivered as typed. A terminal writes a reply in one burst.
const REPLY_GAP: Duration = Duration::from_millis(50);

/// Owns the terminal while the TUI is running. Restoring is automatic on
/// drop and via a panic hook so a crashing run never strands the tty.
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent terminal features: paste, kitty keyboard, mouse"
)]
pub struct Tui {
    terminal: DefaultTerminal,
    bracketed_paste_active: bool,
    kitty_flags_active: bool,
    mouse_capture_active: bool,
    /// Between a [`Self::suspend`] and [`Self::resume`] pair.
    suspended: bool,
    /// Colors the terminal shows, detected once on entry.
    color_depth: ColorDepth,
}

impl std::fmt::Debug for Tui {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tui")
            .field("bracketed_paste_active", &self.bracketed_paste_active)
            .field("kitty_flags_active", &self.kitty_flags_active)
            .field("mouse_capture_active", &self.mouse_capture_active)
            .finish_non_exhaustive()
    }
}

impl Tui {
    /// Enter raw alt-screen mode against process stdout and arm the
    /// panic-hook restore. On success the caller is the sole owner of
    /// the terminal until the returned [`Tui`] is dropped.
    pub fn enter() -> Result<Self, TuiError> {
        install_panic_hook();
        keep_blocking();
        let terminal = ratatui::try_init()?;
        let bracketed_paste_active = match execute!(io::stdout(), EnableBracketedPaste) {
            Ok(()) => {
                BRACKETED_PASTE_OWNED.store(true, Ordering::SeqCst);
                true
            }
            Err(err) => {
                ratatui::restore();
                return Err(err.into());
            }
        };
        let kitty_flags_active =
            execute!(io::stdout(), PushKeyboardEnhancementFlags(KITTY_FLAGS)).is_ok();
        if kitty_flags_active {
            KITTY_FLAGS_OWNED.store(true, Ordering::SeqCst);
        }
        let mouse_capture_active = execute!(io::stdout(), EnableMouseCapture).is_ok();
        if mouse_capture_active {
            MOUSE_CAPTURE_OWNED.store(true, Ordering::SeqCst);
        }
        Ok(Self {
            terminal,
            bracketed_paste_active,
            kitty_flags_active,
            mouse_capture_active,
            suspended: false,
            color_depth: ColorDepth::detect(),
        })
    }

    /// Colors the terminal shows, read from `COLORTERM` and `TERM`
    /// when the TUI started.
    #[must_use]
    pub fn color_depth(&self) -> ColorDepth {
        self.color_depth
    }

    /// Borrow the wrapped ratatui terminal so the caller can `draw` to it.
    pub fn terminal(&mut self) -> &mut DefaultTerminal {
        &mut self.terminal
    }

    /// Toggle mouse capture at runtime. With capture off the host
    /// receives no [`ratatui::crossterm`] mouse events, but the terminal's
    /// native selection (drag to highlight, double-click word, etc.)
    /// becomes available again - the user can copy any visible text
    /// via the terminal's own clipboard binding without the TUI
    /// having to map row/col into block coordinates. Returns the new
    /// state.
    pub fn set_mouse_capture(&mut self, enable: bool) -> bool {
        if enable
            && !self.mouse_capture_active
            && execute!(io::stdout(), EnableMouseCapture).is_ok()
        {
            self.mouse_capture_active = true;
            MOUSE_CAPTURE_OWNED.store(true, Ordering::SeqCst);
        } else if !enable
            && self.mouse_capture_active
            && execute!(io::stdout(), DisableMouseCapture).is_ok()
        {
            self.mouse_capture_active = false;
            MOUSE_CAPTURE_OWNED.store(false, Ordering::SeqCst);
        }
        self.mouse_capture_active
    }

    /// Whether mouse capture is currently on.
    #[must_use]
    pub fn mouse_capture(&self) -> bool {
        self.mouse_capture_active
    }

    /// Suspend the TUI so an external program can own the tty:
    /// leaves the alternate screen, disables raw mode, and tears
    /// down paste/keyboard/mouse state this struct enabled. The
    /// remembered enablement flags stay untouched so [`Self::resume`]
    /// can restore exactly what was active. Idempotent; if resume
    /// never runs, [`Drop`](Self::drop) still restores everything.
    pub fn suspend(&mut self) {
        if self.suspended {
            return;
        }
        let _ = self.terminal.flush();
        let _ = execute!(io::stdout(), SetCursorStyle::DefaultUserShape);
        release_owned_modes();
        let _ = io::stdout().flush();
        ratatui::restore();
        self.suspended = true;
    }

    /// Re-enter the TUI after [`Self::suspend`]: raw mode, alternate
    /// screen, and the remembered paste/keyboard/mouse state come
    /// back, and the next frame repaints from scratch. Idempotent
    /// while resumed.
    ///
    /// # Errors
    ///
    /// Returns the terminal error when raw mode cannot be restored.
    /// The TUI stays marked suspended, so a later call retries the
    /// restore instead of pretending it already succeeded.
    pub fn resume(&mut self) -> Result<(), TuiError> {
        let mut suspended = self.suspended;
        restore_suspended(&mut suspended, || {
            keep_blocking();
            ratatui::crossterm::terminal::enable_raw_mode()?;
            let _ = execute!(io::stdout(), EnterAlternateScreen);
            if self.bracketed_paste_active && execute!(io::stdout(), EnableBracketedPaste).is_ok() {
                BRACKETED_PASTE_OWNED.store(true, Ordering::SeqCst);
            }
            if self.kitty_flags_active
                && execute!(io::stdout(), PushKeyboardEnhancementFlags(KITTY_FLAGS)).is_ok()
            {
                KITTY_FLAGS_OWNED.store(true, Ordering::SeqCst);
            }
            if self.mouse_capture_active && execute!(io::stdout(), EnableMouseCapture).is_ok() {
                MOUSE_CAPTURE_OWNED.store(true, Ordering::SeqCst);
            }
            let _ = self.terminal.clear();
            Ok(())
        })?;
        self.suspended = suspended;
        Ok(())
    }
}

/// Run `restore` only while the terminal is suspended and clear the
/// suspended flag after it succeeds. A failure leaves the flag set so
/// a later resume retries instead of reporting a state the terminal
/// never reached.
fn restore_suspended(
    suspended: &mut bool,
    restore: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    if !*suspended {
        return Ok(());
    }
    restore()?;
    *suspended = false;
    Ok(())
}

/// Clear `O_NONBLOCK` on `fd`. The flag lives on the terminal's open
/// file description, which every process on the tty shares, so a
/// program that sets it (Node and Electron apps do) makes kage's next
/// write fail with `EAGAIN`.
#[cfg(unix)]
fn clear_nonblocking(fd: impl std::os::fd::AsFd) {
    use nix::fcntl::{FcntlArg, OFlag, fcntl};
    let Ok(bits) = fcntl(&fd, FcntlArg::F_GETFL) else {
        return;
    };
    let flags = OFlag::from_bits_truncate(bits);
    if flags.contains(OFlag::O_NONBLOCK) {
        let _ = fcntl(&fd, FcntlArg::F_SETFL(flags - OFlag::O_NONBLOCK));
    }
}

/// Put the terminal back in blocking mode if another program on the
/// same tty switched it to non-blocking.
pub(crate) fn keep_blocking() {
    #[cfg(unix)]
    clear_nonblocking(io::stdout());
}

impl Drop for Tui {
    fn drop(&mut self) {
        keep_blocking();
        // Reset the DECSCUSR cursor shape we may have pushed (block
        // in Normal, bar in Insert) so the user's shell prompt
        // doesn't inherit it.
        let _ = execute!(io::stdout(), SetCursorStyle::DefaultUserShape);
        release_owned_modes();
        let _ = io::stdout().flush();
        ratatui::restore();
    }
}

/// Install a panic hook that restores raw-mode terminals before the
/// default handler prints the backtrace. Idempotent across runs.
fn install_panic_hook() {
    PANIC_HOOK.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = execute!(io::stdout(), SetCursorStyle::DefaultUserShape);
            release_owned_modes();
            ratatui::restore();
            prev(info);
        }));
    });
}

/// Terminal events read on a thread, handed over one at a time.
///
/// The thread reads an event, sends it on [`Self::events`] and reads the
/// next one only after [`Self::resume`]. The run loop suspends the TUI
/// only while it handles an event, so the thread never reads while an
/// editor, a login prompt or another owner has the terminal. Dropping
/// the reader stops the thread and waits for it.
pub(crate) struct InputReader {
    events: Receiver<io::Result<Event>>,
    resume: Option<Sender<()>>,
    stop: Arc<AtomicBool>,
    reading: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl InputReader {
    /// Start the reader thread. Fails when the terminal cannot be read.
    pub(crate) fn spawn() -> io::Result<Self> {
        // Opens crossterm's event source, and with it the SIGWINCH
        // handler that `Drop` relies on, before the thread can block.
        event::poll(Duration::ZERO)?;
        let (event_tx, events) = crossbeam_channel::bounded(1);
        let (resume, resume_rx) = crossbeam_channel::bounded::<()>(1);
        let stop = Arc::new(AtomicBool::new(false));
        let reading = Arc::new(AtomicBool::new(false));
        let thread = {
            let (stop, reading) = (Arc::clone(&stop), Arc::clone(&reading));
            thread::spawn(move || {
                let mut source = lock(&EARLY).take().unwrap_or_default();
                loop {
                    reading.store(true, Ordering::SeqCst);
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let event = source.next();
                    reading.store(false, Ordering::SeqCst);
                    let failed = event.is_err();
                    if event_tx.send(event).is_err() || failed || resume_rx.recv().is_err() {
                        break;
                    }
                }
            })
        };
        Ok(Self {
            events,
            resume: Some(resume),
            stop,
            reading,
            thread: Some(thread),
        })
    }

    /// The events read from the terminal. The thread waits for
    /// [`Self::resume`] after each one.
    pub(crate) fn events(&self) -> &Receiver<io::Result<Event>> {
        &self.events
    }

    /// Let the thread read the next event. Call it once for each event
    /// taken from [`Self::events`], after handling it.
    pub(crate) fn resume(&self) {
        if let Some(resume) = &self.resume {
            let _ = resume.send(());
        }
    }
}

impl Drop for InputReader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.resume = None;
        #[cfg(unix)]
        {
            // A blocked read returns on the resize this signal reports.
            if self.reading.load(Ordering::SeqCst) {
                let _ = raise(Signal::SIGWINCH);
            }
        }
        #[cfg(not(unix))]
        {
            // Windows has no SIGWINCH and a blocked console read cannot
            // be interrupted; detach instead of blocking Drop forever.
            // The stop flag ends the thread after its current read, and
            // process exit reclaims it regardless.
            if self.reading.load(Ordering::SeqCst) {
                let _ = self.thread.take();
                return;
            }
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// How long the keys of one paste may lie apart in a terminal that types
/// pastes as keys. Held keys repeat more slowly.
const BURST_GAP: Duration = Duration::from_millis(5);

/// The number of keys that arrive at once only when they were pasted.
const BURST_KEYS: usize = 16;

/// The events of the terminal, without the replies [`ReplyFilter`]
/// drops, and with a paste in one piece even in a terminal that types it
/// as keys.
#[derive(Default)]
struct EventSource {
    replies: ReplyFilter,
    ready: VecDeque<Event>,
    /// Whether the terminal marks its pastes, so keys are always typed.
    marks_pastes: bool,
}

impl EventSource {
    /// Read until there is an event to deliver.
    fn next(&mut self) -> io::Result<Event> {
        loop {
            if let Some(event) = self.ready.pop_front() {
                return Ok(event);
            }
            self.read()?;
        }
    }

    /// Read what the terminal sends next and queue what it leaves to
    /// deliver.
    fn read(&mut self) -> io::Result<()> {
        if self.replies.holding() && !event::poll(REPLY_GAP)? {
            self.ready.extend(self.replies.release());
            return Ok(());
        }
        let event = event::read()?;
        self.marks_pastes |= matches!(event, Event::Paste(_));
        if self.marks_pastes || self.replies.holding() || typed_char(&event).is_none() {
            self.ready.extend(self.replies.push(event));
            return Ok(());
        }
        self.read_burst(event)
    }

    /// Read the text keys that follow `first` without a pause and deliver
    /// them with it.
    fn read_burst(&mut self, first: Event) -> io::Result<()> {
        let mut breaks = typed_char(&first) == Some('\n');
        let mut burst = vec![first];
        let mut after = None;
        loop {
            let pasting = burst.len() >= BURST_KEYS || (breaks && burst.len() > 1);
            let gap = if pasting { BURST_GAP } else { Duration::ZERO };
            if !event::poll(gap)? {
                break;
            }
            let event = event::read()?;
            let Some(c) = typed_char(&event) else {
                after = Some(event);
                break;
            };
            breaks |= c == '\n';
            burst.push(event);
        }
        self.ready.extend(join_burst(burst));
        if let Some(event) = after {
            self.ready.extend(self.replies.push(event));
        }
        Ok(())
    }
}

/// What the terminal sent before the reader started, such as text typed
/// while kage starts, for the reader to deliver first.
static EARLY: Mutex<Option<EventSource>> = Mutex::new(None);

/// Ask the terminal for its background color and return its answer, such
/// as `rgb:1e1e/1e1e/2e2e`. `None` when none comes within `timeout`. What
/// the user types meanwhile is kept for the prompt. Call it before the
/// TUI starts.
pub(crate) fn query_background(timeout: Duration) -> Option<String> {
    let answers = std::env::var("TERM").is_ok_and(|term| {
        !matches!(term.as_str(), "dumb" | "screen" | "Eterm") && !term.starts_with("screen.")
    });
    if !answers || !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return None;
    }
    terminal::enable_raw_mode().ok()?;
    let mut source = EventSource::default();
    let _ = ask_background(&mut source, timeout);
    let _ = terminal::disable_raw_mode();
    let reply = source.replies.reply.take();
    *lock(&EARLY) = Some(source);
    reply?.strip_prefix("11;").map(str::to_owned)
}

fn ask_background(source: &mut EventSource, timeout: Duration) -> io::Result<()> {
    let mut out = io::stdout();
    out.write_all(b"\x1b]11;?\x07")?;
    out.flush()?;
    let deadline = Instant::now() + timeout;
    while source.replies.reply.is_none()
        && event::poll(deadline.saturating_duration_since(Instant::now()))?
    {
        source.read()?;
    }
    Ok(())
}

/// The character a plain text key types, with a line break for Enter and
/// for the line feed some terminals send instead.
fn typed_char(event: &Event) -> Option<char> {
    let Event::Key(key) = event else {
        return None;
    };
    if is_key(event, KeyModifiers::CONTROL, 'j') {
        return Some('\n');
    }
    if key.kind != KeyEventKind::Press || !(key.modifiers - KeyModifiers::SHIFT).is_empty() {
        return None;
    }
    match key.code {
        KeyCode::Char(c) => Some(c),
        KeyCode::Tab => Some('\t'),
        KeyCode::Enter if key.modifiers.is_empty() => Some('\n'),
        _ => None,
    }
}

/// `burst`, keys read without a pause between them, as one paste when a
/// line break stands before more text or when nobody types that many at
/// once. One Enter at the very end stays a key, so typing ahead and
/// submitting works, and so does the `!` before a line, which arms the
/// shell.
fn join_burst(mut burst: Vec<Event>) -> Vec<Event> {
    let text: String = burst.iter().filter_map(typed_char).collect();
    let line = text.strip_suffix('\n').unwrap_or(&text);
    if line.contains('\n') && !line.trim().is_empty() {
        vec![Event::Paste(text)]
    } else if line.chars().count() >= BURST_KEYS {
        let enter = burst.split_off(line.chars().count());
        let shell = line.strip_prefix('!');
        burst.truncate(usize::from(shell.is_some()));
        burst.push(Event::Paste(shell.unwrap_or(line).to_owned()));
        burst.extend(enter);
        burst
    } else {
        burst
    }
}

/// Holds keys that may spell an OSC reply and drops them once one
/// completes. crossterm reads `ESC ]` as `Alt+]`, the reply body as
/// plain characters, and the BEL or ST terminator as `Ctrl+G` or
/// `Alt+\`. Keys that stop matching `Ps ; ...` are released as typed.
#[derive(Default)]
struct ReplyFilter {
    held: Vec<Event>,
    body: String,
    /// The body of the last complete reply.
    reply: Option<String>,
}

impl ReplyFilter {
    fn holding(&self) -> bool {
        !self.held.is_empty()
    }

    /// Feed one event; returns the events to deliver now.
    fn push(&mut self, event: Event) -> Vec<Event> {
        if !self.holding() {
            if is_key(&event, KeyModifiers::ALT, ']') {
                self.held.push(event);
                return Vec::new();
            }
            return vec![event];
        }
        if let Event::Key(key) = &event
            && let KeyCode::Char(c) = key.code
            && (key.modifiers - KeyModifiers::SHIFT).is_empty()
            && (self.body.contains(';')
                || c.is_ascii_digit()
                || (c == ';' && !self.body.is_empty()))
        {
            self.body.push(c);
            self.held.push(event);
            return Vec::new();
        }
        if self.body.contains(';')
            && (is_key(&event, KeyModifiers::CONTROL, 'g')
                || is_key(&event, KeyModifiers::ALT, '\\'))
        {
            self.held.clear();
            self.reply = Some(std::mem::take(&mut self.body));
            return Vec::new();
        }
        let mut out = self.release();
        out.extend(self.push(event));
        out
    }

    /// Give up on the held keys and hand them back as typed.
    fn release(&mut self) -> Vec<Event> {
        self.body.clear();
        std::mem::take(&mut self.held)
    }
}

fn is_key(event: &Event, modifiers: KeyModifiers, c: char) -> bool {
    matches!(event, Event::Key(key)
        if key.code == KeyCode::Char(c) && key.modifiers == modifiers)
}

/// Send each line typed on the terminal to `tx` until `stop` is set,
/// `tx` closes or reading the terminal fails. Call it only while the
/// TUI is suspended: the terminal is then in cooked mode, so it echoes
/// and edits the line itself and crossterm reports the finished line
/// as keys ending in Enter. Input typed but not submitted when it
/// returns is discarded, so none of it reaches the TUI.
pub fn forward_typed_lines(tx: &mpsc::Sender<String>, stop: &AtomicBool) {
    let mut line = String::new();
    while !stop.load(Ordering::SeqCst) {
        match event::poll(LINE_POLL) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(_) => break,
        }
        let Ok(event) = event::read() else { break };
        if let Some(done) = edit_line(&mut line, event)
            && tx.send(done).is_err()
        {
            break;
        }
    }
    discard_typed_input();
}

/// Apply one terminal event to the line being typed. Returns the line
/// once Enter, or a line break inside a paste, finishes it.
fn edit_line(line: &mut String, event: Event) -> Option<String> {
    match event {
        Event::Key(key) if key.kind != KeyEventKind::Release => match key.code {
            KeyCode::Enter => Some(std::mem::take(line)),
            KeyCode::Backspace => {
                line.pop();
                None
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                line.push(c);
                None
            }
            _ => None,
        },
        Event::Paste(text) => {
            if let Some((head, _)) = text.split_once(['\r', '\n']) {
                line.push_str(head);
                Some(std::mem::take(line))
            } else {
                line.push_str(&text);
                None
            }
        }
        _ => None,
    }
}

/// Drop what is left in the terminal's input. A line still being edited
/// in cooked mode only becomes readable in raw mode, so this switches
/// to raw mode while it drains and back afterwards.
fn discard_typed_input() {
    if terminal::enable_raw_mode().is_err() {
        return;
    }
    while matches!(event::poll(Duration::ZERO), Ok(true)) {
        if event::read().is_err() {
            break;
        }
    }
    let _ = terminal::disable_raw_mode();
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    use ratatui::widgets::Paragraph;

    use super::{
        BRACKETED_PASTE_OWNED, KITTY_FLAGS_OWNED, MOUSE_CAPTURE_OWNED, OwnedModes, ReplyFilter,
        edit_line, join_burst, release_owned_modes, restore_suspended, take_owned_modes,
    };

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::from(code))
    }

    fn chord(modifiers: KeyModifiers, c: char) -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char(c), modifiers))
    }

    /// The events crossterm reports for `bytes` read from the terminal.
    fn parsed(bytes: &str) -> Vec<Event> {
        let mut events = Vec::new();
        let mut chars = bytes.chars();
        while let Some(c) = chars.next() {
            events.push(match c {
                '\x1b' => chord(KeyModifiers::ALT, chars.next().unwrap()),
                '\x07' => chord(KeyModifiers::CONTROL, 'g'),
                c => key(KeyCode::Char(c)),
            });
        }
        events
    }

    fn filter(events: Vec<Event>) -> (Vec<Event>, ReplyFilter) {
        let mut replies = ReplyFilter::default();
        let out = events.into_iter().flat_map(|e| replies.push(e)).collect();
        (out, replies)
    }

    #[test]
    fn osc_colour_replies_are_dropped() {
        for reply in [
            "\x1b]10;rgb:c0c0/caca/f5f5\x07\x1b]11;rgb:1a1a/1b1b/2626\x07",
            "\x1b]11;rgb:1a1a/1b1b/2626\x1b\\",
        ] {
            let (out, replies) = filter(parsed(reply));
            assert!(out.is_empty(), "{reply:?} leaked {out:?}");
            assert!(!replies.holding());
        }
    }

    #[test]
    fn keys_around_a_reply_still_arrive_in_order() {
        let (out, _) = filter(parsed("a\x1b]11;rgb:1/2/3\x07b"));
        assert_eq!(out, parsed("ab"));
    }

    #[test]
    fn keys_that_stop_matching_a_reply_are_released_as_typed() {
        for typed in ["\x1b]x", "\x1b];", "\x1b]1x", "\x1b]1\x07", "\x1b]\x1b]x"] {
            let (out, replies) = filter(parsed(typed));
            assert_eq!(out, parsed(typed), "{typed:?}");
            assert!(!replies.holding());
        }
    }

    #[test]
    fn an_unfinished_reply_is_released_on_timeout() {
        let (out, mut replies) = filter(parsed("\x1b]11;rg"));
        assert!(out.is_empty());
        assert_eq!(replies.release(), parsed("\x1b]11;rg"));
        assert!(!replies.holding());
    }

    #[test]
    fn typed_characters_become_a_line_on_enter() {
        let mut line = String::new();
        for c in "http://x/cb?code=c".chars() {
            assert_eq!(edit_line(&mut line, key(KeyCode::Char(c))), None);
        }
        assert_eq!(
            edit_line(&mut line, key(KeyCode::Enter)).as_deref(),
            Some("http://x/cb?code=c")
        );
        assert!(line.is_empty());
        assert_eq!(
            edit_line(&mut line, key(KeyCode::Enter)).as_deref(),
            Some("")
        );
    }

    #[test]
    fn backspace_removes_the_last_character() {
        let mut line = "abc".to_owned();
        assert_eq!(edit_line(&mut line, key(KeyCode::Backspace)), None);
        assert_eq!(line, "ab");
        line.clear();
        assert_eq!(edit_line(&mut line, key(KeyCode::Backspace)), None);
        assert!(line.is_empty());
    }

    #[test]
    fn releases_control_keys_and_other_events_are_ignored() {
        let mut line = "a".to_owned();
        let release = KeyEvent::new_with_kind(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        );
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        for event in [
            Event::Key(release),
            Event::Key(ctrl_c),
            key(KeyCode::Tab),
            key(KeyCode::Up),
            key(KeyCode::Esc),
            Event::Resize(80, 24),
            Event::FocusGained,
        ] {
            assert_eq!(edit_line(&mut line, event), None);
        }
        assert_eq!(line, "a");
        let release_enter =
            KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Release);
        assert_eq!(edit_line(&mut line, Event::Key(release_enter)), None);
    }

    #[test]
    fn a_paste_joins_the_line_and_a_line_break_finishes_it() {
        let mut line = "> ".to_owned();
        assert_eq!(
            edit_line(&mut line, Event::Paste("http://x".to_owned())),
            None
        );
        assert_eq!(line, "> http://x");
        let done = edit_line(&mut line, Event::Paste("/cb?code=c\nrest".to_owned()));
        assert_eq!(done.as_deref(), Some("> http://x/cb?code=c"));
        assert!(line.is_empty());
    }

    #[test]
    fn owned_terminal_modes_are_released_exactly_once() {
        BRACKETED_PASTE_OWNED.store(true, std::sync::atomic::Ordering::SeqCst);
        KITTY_FLAGS_OWNED.store(true, std::sync::atomic::Ordering::SeqCst);
        MOUSE_CAPTURE_OWNED.store(true, std::sync::atomic::Ordering::SeqCst);

        assert_eq!(
            take_owned_modes(),
            OwnedModes {
                bracketed_paste: true,
                kitty_flags: true,
                mouse_capture: true,
            },
            "every enabled feature is owned"
        );
        assert_eq!(
            take_owned_modes(),
            OwnedModes::default(),
            "a second cleanup has nothing left to release"
        );

        KITTY_FLAGS_OWNED.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            release_owned_modes(),
            OwnedModes {
                kitty_flags: true,
                ..OwnedModes::default()
            },
            "cleanup releases the one feature still owned"
        );
        assert_eq!(
            release_owned_modes(),
            OwnedModes::default(),
            "the drop after a suspend has nothing left to pop"
        );
    }

    #[test]
    fn a_failed_restore_stays_suspended_and_a_retry_succeeds() {
        let mut suspended = true;
        let failed =
            restore_suspended(&mut suspended, || Err(std::io::Error::other("no terminal")));
        assert!(failed.is_err(), "the restore error must surface");
        assert!(suspended, "a failed restore must stay suspended");
        restore_suspended(&mut suspended, || Ok(())).expect("the retry restores");
        assert!(!suspended, "a successful restore clears the flag");
    }

    #[cfg(unix)]
    #[test]
    fn a_nonblocking_terminal_is_made_blocking_again() {
        use nix::fcntl::{FcntlArg, OFlag, fcntl};
        let (_read, write) = nix::unistd::pipe().expect("a pipe opens");
        fcntl(&write, FcntlArg::F_SETFL(OFlag::O_NONBLOCK)).expect("the flag sets");
        super::clear_nonblocking(&write);
        let bits = fcntl(&write, FcntlArg::F_GETFL).expect("the flags read");
        assert!(!OFlag::from_bits_truncate(bits).contains(OFlag::O_NONBLOCK));
    }

    /// Sanity check: ratatui can render a widget through `TestBackend`.
    /// Production `Tui` requires a tty, so renderer tests in this crate
    /// always go through `TestBackend` rather than [`Tui`].
    #[test]
    fn ratatui_test_backend_renders_a_paragraph() {
        let backend = TestBackend::new(20, 1);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                frame.render_widget(Paragraph::new("hello"), frame.area());
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        let line: String = (0..5).map(|x| buf[(x, 0)].symbol().to_owned()).collect();
        assert_eq!(line, "hello");
    }

    fn keys(text: &str) -> Vec<Event> {
        text.chars()
            .map(|c| {
                key(match c {
                    '\n' => KeyCode::Enter,
                    c => KeyCode::Char(c),
                })
            })
            .collect()
    }

    #[test]
    fn lines_that_arrive_at_once_are_a_paste_and_not_keys() {
        for text in ["y\nq", "one\ntwo\n", "a whole line without a break"] {
            assert_eq!(join_burst(keys(text)), vec![Event::Paste(text.to_owned())]);
        }
    }

    #[test]
    fn a_line_typed_ahead_is_still_submitted_by_its_enter() {
        assert_eq!(join_burst(keys("fix it\n")), keys("fix it\n"));
        assert_eq!(
            join_burst(keys("fix the failing test\n")),
            vec![
                Event::Paste("fix the failing test".to_owned()),
                key(KeyCode::Enter),
            ],
        );
        assert_eq!(
            join_burst(keys("!cargo test --all\n")),
            vec![
                key(KeyCode::Char('!')),
                Event::Paste("cargo test --all".to_owned()),
                key(KeyCode::Enter),
            ],
        );
    }
}
