//! Runs one program for a package and collects its output.

use std::io::{self, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use kage_core::reaper;

/// How often the waiter looks whether the program ended.
const POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Output kept per stream. The rest is dropped.
const OUTPUT_BYTES: u64 = 1024 * 1024;

/// How long output that is still on its way is read after the program
/// ended.
const DRAIN_GRACE: Duration = Duration::from_millis(100);

/// How long a reader gets to finish before its output is given up.
const JOIN_GRACE: Duration = Duration::from_secs(1);

type Drained = io::Result<(Vec<u8>, bool)>;

/// How a program ended.
#[derive(Debug)]
pub(super) struct Finished {
    /// Its exit code, or -1 when a signal ended it.
    pub(super) code: i32,
    /// Whether some output was dropped.
    pub(super) truncated: bool,
    /// What it wrote to its standard output.
    pub(super) stdout: Vec<u8>,
    /// What it wrote to its standard error.
    pub(super) stderr: Vec<u8>,
}

/// Run `command` with `input` on its standard input. The program and
/// everything it started are killed once `timeout` passes or `stop` is
/// set.
pub(super) fn run(
    mut command: Command,
    input: String,
    timeout: Duration,
    stop: &AtomicBool,
) -> Result<Finished, String> {
    command
        .stdin(if input.is_empty() {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        thread::spawn(move || stdin.write_all(input.as_bytes()));
    }
    wait(child, timeout, stop)
}

fn wait(mut child: Child, timeout: Duration, stop: &AtomicBool) -> Result<Finished, String> {
    let halt = Arc::new(AtomicBool::new(false));
    let ended = Arc::new(AtomicBool::new(false));
    let stdout = child.stdout.take().map(|pipe| {
        let reader = PipeReader::new(pipe, &halt, &ended);
        thread::spawn(move || drain(reader))
    });
    let stderr = child.stderr.take().map(|pipe| {
        let reader = PipeReader::new(pipe, &halt, &ended);
        thread::spawn(move || drain(reader))
    });
    let started = Instant::now();
    let mut given_up = None;
    let status = loop {
        let status = reaper::try_wait(&mut child).map_err(|e| e.to_string())?;
        if let Some(status) = status {
            break status;
        }
        if stop.load(Ordering::SeqCst) {
            given_up = Some("stopped".to_owned());
        } else if started.elapsed() >= timeout {
            given_up = Some(format!("timed out after {} s", timeout.as_secs()));
        }
        if given_up.is_some() {
            kill_group(&mut child);
            break reaper::wait(&mut child).map_err(|e| e.to_string())?;
        }
        thread::sleep(POLL_INTERVAL);
    };
    kill_group(&mut child);
    halt.store(given_up.is_some(), Ordering::SeqCst);
    ended.store(true, Ordering::SeqCst);
    if let Some(reason) = given_up {
        return Err(reason);
    }
    let (stdout, cut_out) = join(stdout)?;
    let (stderr, cut_err) = join(stderr)?;
    Ok(Finished {
        code: status.code().unwrap_or(-1),
        truncated: cut_out || cut_err,
        stdout,
        stderr,
    })
}

/// Read one pipe to its end but keep only [`OUTPUT_BYTES`], and tell
/// whether there was more. Closing it early would kill the program.
fn drain(mut pipe: impl Read) -> Drained {
    let mut buf = Vec::new();
    pipe.by_ref().take(OUTPUT_BYTES).read_to_end(&mut buf)?;
    let more = std::io::copy(&mut pipe, &mut std::io::sink())?;
    Ok((buf, more > 0))
}

fn join(reader: Option<thread::JoinHandle<Drained>>) -> Result<(Vec<u8>, bool), String> {
    let Some(reader) = reader else {
        return Ok((Vec::new(), false));
    };
    let deadline = Instant::now() + JOIN_GRACE;
    while !reader.is_finished() {
        if Instant::now() >= deadline {
            return Err("its output did not end".to_owned());
        }
        thread::sleep(Duration::from_millis(5));
    }
    match reader.join() {
        Ok(output) => output.map_err(|error| format!("read output: {error}")),
        Err(_) => Err("the output reader panicked".to_owned()),
    }
}

fn kill_group(child: &mut Child) {
    #[cfg(unix)]
    {
        let group = nix::unistd::Pid::from_raw(child.id().cast_signed());
        if nix::sys::signal::killpg(group, nix::sys::signal::Signal::SIGKILL).is_err() {
            let _ = child.kill();
        }
    }
    #[cfg(not(unix))]
    let _ = child.kill();
}

/// Reads a pipe that a descendant of the program may keep open. It ends
/// at once when `halt` is set, and shortly after `ended` is.
struct PipeReader<R> {
    inner: R,
    halt: Arc<AtomicBool>,
    ended: Arc<AtomicBool>,
    #[cfg(unix)]
    ended_at: Option<Instant>,
}

impl<R> PipeReader<R> {
    fn new(inner: R, halt: &Arc<AtomicBool>, ended: &Arc<AtomicBool>) -> Self {
        Self {
            inner,
            halt: Arc::clone(halt),
            ended: Arc::clone(ended),
            #[cfg(unix)]
            ended_at: None,
        }
    }
}

#[cfg(unix)]
impl<R: Read + std::os::unix::io::AsFd> Read for PipeReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.halt.load(Ordering::SeqCst) {
                return Ok(0);
            }
            let ended = self.ended.load(Ordering::SeqCst);
            if ended {
                let since = *self.ended_at.get_or_insert_with(Instant::now);
                if since.elapsed() >= DRAIN_GRACE {
                    return Ok(0);
                }
            }
            let mut fds = [nix::poll::PollFd::new(
                self.inner.as_fd(),
                nix::poll::PollFlags::POLLIN,
            )];
            match nix::poll::poll(&mut fds, nix::poll::PollTimeout::from(50u16)) {
                Ok(0) if ended => return Ok(0),
                Ok(0) | Err(nix::errno::Errno::EINTR) => {}
                Ok(_) => match self.inner.read(buf) {
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    other => return other,
                },
                Err(error) => return Err(io::Error::from_raw_os_error(error as i32)),
            }
        }
    }
}

#[cfg(not(unix))]
impl<R: Read> Read for PipeReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.halt.load(Ordering::SeqCst) && self.ended.load(Ordering::SeqCst) {
            return Ok(0);
        }
        self.inner.read(buf)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(script: &str, input: &str, timeout: Duration) -> Result<Finished, String> {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        run(command, input.to_owned(), timeout, &AtomicBool::new(false))
    }

    #[test]
    fn a_program_reads_its_input_and_reports_how_it_ended() {
        let done = sh("cat; echo no >&2; exit 3", "hi", Duration::from_secs(10)).unwrap();
        assert_eq!((done.code, done.truncated), (3, false));
        assert_eq!(
            (done.stdout, done.stderr),
            (b"hi".to_vec(), b"no\n".to_vec())
        );
    }

    #[test]
    fn a_program_that_prints_too_much_still_finishes() {
        let script = "head -c 3000000 /dev/zero; echo end >&2; exit 4";
        let done = sh(script, "", Duration::from_secs(30)).unwrap();
        assert_eq!((done.code, done.truncated), (4, true));
        assert_eq!(done.stdout.len() as u64, OUTPUT_BYTES);
        assert_eq!(done.stderr, b"end\n");
    }

    #[test]
    fn a_program_that_hangs_is_killed_with_what_it_started() {
        let started = Instant::now();
        let error = sh("sleep 60 & sleep 60", "", Duration::from_secs(1)).unwrap_err();
        assert!(error.contains("timed out"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_program_that_leaves_a_child_with_its_pipes_still_ends() {
        let started = Instant::now();
        let done = sh("setsid sleep 5 & echo started", "", Duration::from_secs(10));
        assert_eq!(done.unwrap().stdout, b"started\n");
        assert!(started.elapsed() < Duration::from_secs(4));
    }
}
