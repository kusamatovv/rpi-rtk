//! Pure, synchronous runner for the `rtk` subprocess.
//!
//! [`run`] spawns the `rtk` binary (resolved through `PATH`, or an explicit
//! override in [`RunSpec::binary`]) with piped stdout/stderr (and piped
//! stdin when [`RunSpec::stdin`] is set, fed by a writer thread), polls it to
//! completion subject to a timeout and a cooperative cancellation flag, and
//! caps the captured output at [`RunSpec::max_output_bytes`] per stream.
//! Output beyond the cap is drained and discarded so a chatty child cannot
//! deadlock on a full pipe.
//!
//! This module performs no plugin registration and knows nothing about the
//! rpi host: the silent `tool_result` transform in [`crate::intercept`]
//! calls it on a host blocking thread with `rtk pipe -f <filter>`. [`run`]
//! itself blocks the calling thread until the child exits, times out, or is
//! cancelled. On timeout/cancellation the child — and, on Unix, its whole
//! process group — is killed so descendants that inherited the output pipes
//! cannot keep the reader threads blocked. A descendant that escapes the
//! process group while holding a pipe open can still delay the return;
//! killing the group is the best effort available without job control.

use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

/// Default timeout for a single `rtk` invocation.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// Default maximum captured bytes per output stream (200 KiB).
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 200_000;

/// Captured output of a finished (or killed) `rtk` run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Output {
    /// Everything the child wrote to stdout (lossy UTF-8).
    pub stdout: String,
    /// Everything the child wrote to stderr (lossy UTF-8).
    pub stderr: String,
    /// Exit code, or `None` when the child was terminated by a signal.
    pub exit_code: Option<i32>,
    /// `true` when the child produced more than the configured byte cap and
    /// the excess was discarded (the first `max_output_bytes` were kept).
    pub truncated: bool,
}

/// Specification for one [`run`] call: what to execute, where, and its limits.
#[derive(Debug, Clone)]
pub struct RunSpec {
    /// Binary to execute. Defaults to `"rtk"` (resolved through `PATH`);
    /// tests and advanced callers may point this at a specific executable.
    pub binary: PathBuf,
    /// Arguments passed after the binary. Must be non-empty.
    pub argv: Vec<String>,
    /// Working directory for the child, if set.
    pub cwd: Option<PathBuf>,
    /// Maximum wall-clock time the child is allowed to run.
    pub timeout: Duration,
    /// Maximum bytes captured per output stream (stdout and stderr
    /// separately). Excess bytes are drained and discarded.
    pub max_output_bytes: usize,
    /// Bytes written to the child's stdin before it is closed (EOF).
    /// `None` (the default) gives the child `Stdio::null()` — stdin is
    /// `/dev/null`, so a child that reads stdin sees immediate EOF.
    pub stdin: Option<Vec<u8>>,
}

impl RunSpec {
    /// Creates a spec for `argv` with the defaults: binary `"rtk"`, no
    /// working directory, [`DEFAULT_TIMEOUT`], [`DEFAULT_MAX_OUTPUT_BYTES`].
    #[must_use]
    pub fn new(argv: Vec<String>) -> Self {
        Self {
            binary: PathBuf::from("rtk"),
            argv,
            cwd: None,
            timeout: DEFAULT_TIMEOUT,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            stdin: None,
        }
    }

    /// Overrides the binary executed (default `"rtk"`).
    #[must_use]
    pub fn with_binary(mut self, binary: impl Into<PathBuf>) -> Self {
        self.binary = binary.into();
        self
    }

    /// Sets the child's working directory.
    #[must_use]
    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    /// Overrides the timeout (default [`DEFAULT_TIMEOUT`]).
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Overrides the per-stream output cap
    /// (default [`DEFAULT_MAX_OUTPUT_BYTES`]).
    #[must_use]
    pub fn with_max_output_bytes(mut self, max_output_bytes: usize) -> Self {
        self.max_output_bytes = max_output_bytes;
        self
    }

    /// Supplies the child's stdin bytes (default: `Stdio::null()`).
    /// The bytes are written from a dedicated thread so a payload
    /// larger than the pipe buffer cannot deadlock against a child
    /// that is still producing output; the pipe is closed (EOF) when
    /// the writer finishes — or when the child ends first, in which
    /// case the writer's write fails and is ignored.
    #[must_use]
    pub fn with_stdin(mut self, stdin: impl Into<Vec<u8>>) -> Self {
        self.stdin = Some(stdin.into());
        self
    }
}

/// Result of a [`run`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub enum RunOutcome {
    /// The child exited on its own (with any exit code).
    Completed(Output),
    /// The timeout elapsed; the child was killed and `partial` holds what
    /// was captured up to that point.
    TimedOut { partial: Output },
    /// Cancellation was requested through the flag; the child was killed
    /// and `partial` holds what was captured up to that point.
    Cancelled { partial: Output },
    /// The child could not be spawned (e.g. `rtk` is not on `PATH`), or the
    /// spec was invalid (empty argv).
    SpawnFailed(String),
}

/// Runs `spec.binary` with `spec.argv`, blocking until the child exits, the
/// timeout elapses, or `cancelled` is set.
///
/// Stdout and stderr are drained concurrently by reader threads, so the
/// child never blocks on a full pipe; only the first
/// [`RunSpec::max_output_bytes`] of each stream are kept. On timeout or
/// cancellation the child (and on Unix its process group) is killed and
/// reaped before returning the partial output.
pub fn run(spec: &RunSpec, cancelled: &AtomicBool) -> RunOutcome {
    if spec.argv.is_empty() {
        return RunOutcome::SpawnFailed("empty argv".to_string());
    }

    let mut command = Command::new(&spec.binary);
    command
        .args(&spec.argv)
        .stdin(if spec.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = &spec.cwd {
        command.current_dir(cwd);
    }
    // Own process group so timeout/cancel can kill the whole tree.
    #[cfg(unix)]
    command.process_group(0);

    // A just-(re)written executable can briefly fail exec with ETXTBSY
    // ("Text file busy") while the kernel still sees it as open for
    // writing — common when a replaced binary (or a test fake) is spawned
    // immediately after being written. Retry a bounded number of times
    // with a short backoff before reporting the spawn failure.
    let mut child = match spawn_with_retry(&mut command) {
        Ok(child) => child,
        Err(err) => return spawn_failed(&spec.binary, err),
    };
    let started = Instant::now();

    // Feed stdin from a writer thread: the payload can exceed the pipe
    // buffer while the child is still producing output, so writing on
    // this thread could deadlock. The handle is joined below, after
    // the child's end is decided — by then the pipe is closed (child
    // exited or was killed), so a blocked writer fails with EPIPE
    // instead of hanging, and the join always returns.
    let stdin_writer = match (&spec.stdin, child.stdin.take()) {
        (Some(bytes), Some(mut stdin)) => {
            let bytes = bytes.clone();
            Some(thread::spawn(move || {
                let _ = stdin.write_all(&bytes);
                // Dropping `stdin` here closes the pipe (EOF).
            }))
        }
        _ => None,
    };

    let stdout_reader = child
        .stdout
        .take()
        .map(|stdout| spawn_reader(stdout, spec.max_output_bytes));
    let stderr_reader = child
        .stderr
        .take()
        .map(|stderr| spawn_reader(stderr, spec.max_output_bytes));

    /// How polling the child ended.
    enum End {
        Exited(ExitStatus),
        TimedOut,
        Cancelled,
    }

    let end = loop {
        if let Ok(Some(status)) = child.try_wait() {
            break End::Exited(status);
        }
        if cancelled.load(Ordering::SeqCst) {
            break End::Cancelled;
        }
        if started.elapsed() >= spec.timeout {
            break End::TimedOut;
        }
        thread::sleep(Duration::from_millis(10));
    };

    let status = match end {
        End::Exited(status) => Some(status),
        End::TimedOut | End::Cancelled => {
            kill_child(&mut child);
            child.wait().ok()
        }
    };

    // The child has exited or been killed and reaped, so its stdin
    // pipe is closed: joining the writer cannot hang (a still-blocked
    // write fails with EPIPE once the read end is gone).
    if let Some(writer) = stdin_writer {
        let _ = writer.join();
    }

    let output = finish_output(
        join_reader(stdout_reader),
        join_reader(stderr_reader),
        status.and_then(|status| status.code()),
    );

    match end {
        End::Exited(_) => RunOutcome::Completed(output),
        End::TimedOut => RunOutcome::TimedOut { partial: output },
        End::Cancelled => RunOutcome::Cancelled { partial: output },
    }
}

/// Spawns `command`, retrying briefly when the kernel reports
/// `ExecutableFileBusy` (ETXTBSY): the target was likely just written and
/// is momentarily still open for writing somewhere. Any other error is
/// returned immediately; the last busy error is returned after the final
/// attempt.
fn spawn_with_retry(command: &mut Command) -> std::io::Result<std::process::Child> {
    const ATTEMPTS: usize = 6;
    let mut attempt = 0;
    loop {
        attempt += 1;
        match command.spawn() {
            Ok(child) => return Ok(child),
            Err(err) if err.kind() == ErrorKind::ExecutableFileBusy && attempt < ATTEMPTS => {
                thread::sleep(Duration::from_millis(5 * attempt as u64));
            }
            Err(err) => return Err(err),
        }
    }
}

/// Builds the [`RunOutcome::SpawnFailed`] for a spawn error, with an install
/// hint when the binary simply was not found.
fn spawn_failed(binary: &Path, err: std::io::Error) -> RunOutcome {
    if err.kind() == ErrorKind::NotFound {
        RunOutcome::SpawnFailed(format!(
            "failed to spawn `{}`: {err}. Install RTK from \
             https://github.com/rtk-ai/rtk and make sure it is on PATH.",
            binary.display()
        ))
    } else {
        RunOutcome::SpawnFailed(format!("failed to spawn `{}`: {err}", binary.display()))
    }
}

/// Spawns a thread draining `reader` to EOF, keeping only the first
/// `max_output_bytes` and flagging whether anything was discarded.
fn spawn_reader<R>(mut reader: R, max_output_bytes: usize) -> JoinHandle<(Vec<u8>, bool)>
where
    R: Read + Send + 'static,
{
    thread::spawn(move || {
        let mut stored = Vec::new();
        let mut truncated = false;
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    truncated |= push_capped(&mut stored, &buf[..n], max_output_bytes);
                }
            }
        }
        (stored, truncated)
    })
}

/// Appends as much of `chunk` as fits under `max_output_bytes` total stored
/// bytes. Returns `true` when part of `chunk` had to be discarded.
fn push_capped(stored: &mut Vec<u8>, chunk: &[u8], max_output_bytes: usize) -> bool {
    let remaining = max_output_bytes.saturating_sub(stored.len());
    if chunk.len() <= remaining {
        stored.extend_from_slice(chunk);
        false
    } else {
        stored.extend_from_slice(&chunk[..remaining]);
        true
    }
}

/// Joins a reader thread, treating a panicked thread (or a missing pipe) as
/// empty, non-truncated output.
fn join_reader(handle: Option<JoinHandle<(Vec<u8>, bool)>>) -> (Vec<u8>, bool) {
    handle
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default()
}

/// Lossy-converts captured bytes to a `String`.
fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Assembles the final [`Output`] from the two drained streams and the exit
/// code.
fn finish_output(
    stdout: (Vec<u8>, bool),
    stderr: (Vec<u8>, bool),
    exit_code: Option<i32>,
) -> Output {
    Output {
        stdout: lossy(&stdout.0),
        stderr: lossy(&stderr.0),
        exit_code,
        truncated: stdout.1 || stderr.1,
    }
}

/// Kills the child (on Unix, its whole process group first, then the child
/// itself as a fallback in case the group signal raced with exit).
fn kill_child(child: &mut std::process::Child) {
    #[cfg(unix)]
    kill::kill_process_group(child.id());
    let _ = child.kill();
}

/// Unix process-group kill helper.
///
/// This is the only `unsafe` code in the module: `libc::kill` is an
/// `unsafe` fn and there is no safe std API for signalling a process group.
#[cfg(unix)]
#[allow(unsafe_code)]
mod kill {
    /// Sends `SIGKILL` to the process group led by `pid`.
    ///
    /// The caller must have spawned the child with `process_group(0)` so
    /// that the child's pid is its process-group id.
    #[allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)]
    pub(super) fn kill_process_group(pid: u32) {
        if pid == 0 {
            return;
        }
        // SAFETY: `pid` is the pid of a not-yet-reaped child we just
        // spawned, made a process-group leader via
        // `CommandExt::process_group(0)`. Negating it targets exactly that
        // process group (`kill(2)` semantics). Pids fit in `pid_t` on every
        // supported Unix target, so the cast cannot wrap in practice.
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::fs;
    #[cfg(unix)]
    use std::sync::Arc;
    #[cfg(unix)]
    use std::thread;

    #[test]
    fn defaults_are_120s_and_200kb() {
        let spec = RunSpec::new(vec!["gain".to_string()]);
        assert_eq!(spec.timeout, Duration::from_secs(120));
        assert_eq!(spec.max_output_bytes, 200_000);
        assert_eq!(spec.binary, PathBuf::from("rtk"));
        assert!(spec.cwd.is_none());
    }

    #[test]
    fn builders_override_fields() {
        let cwd = PathBuf::from("/tmp");
        let spec = RunSpec::new(vec!["x".to_string()])
            .with_timeout(Duration::from_secs(5))
            .with_cwd(cwd.clone())
            .with_max_output_bytes(42)
            .with_binary("other");
        assert_eq!(spec.timeout, Duration::from_secs(5));
        assert_eq!(spec.cwd, Some(cwd));
        assert_eq!(spec.max_output_bytes, 42);
        assert_eq!(spec.binary, PathBuf::from("other"));
    }

    #[test]
    fn empty_argv_fails_without_spawning() {
        let spec = RunSpec::new(Vec::new());
        match run(&spec, &AtomicBool::new(false)) {
            RunOutcome::SpawnFailed(msg) => assert_eq!(msg, "empty argv"),
            other => panic!("expected SpawnFailed, got {other:?}"),
        }
    }

    #[test]
    fn missing_binary_reports_install_hint() {
        let spec = RunSpec::new(vec!["--version".to_string()])
            .with_binary("definitely-missing-rtk-binary-xyz");
        match run(&spec, &AtomicBool::new(false)) {
            RunOutcome::SpawnFailed(msg) => {
                assert!(
                    msg.contains("definitely-missing-rtk-binary-xyz"),
                    "msg: {msg}"
                );
                assert!(msg.contains("https://github.com/rtk-ai/rtk"), "msg: {msg}");
            }
            other => panic!("expected SpawnFailed, got {other:?}"),
        }
    }

    #[test]
    fn push_capped_keeps_first_bytes_and_reports_truncation() {
        let mut stored = Vec::new();
        assert!(!push_capped(&mut stored, b"ab", 4));
        assert!(!push_capped(&mut stored, b"cd", 4));
        assert_eq!(stored, b"abcd");
        // Already at the cap: anything more is discarded.
        assert!(push_capped(&mut stored, b"ef", 4));
        assert_eq!(stored, b"abcd");
        // Empty chunks never count as truncation.
        assert!(!push_capped(&mut stored, b"", 4));
        // A single oversized chunk keeps only its head.
        let mut stored = Vec::new();
        assert!(push_capped(&mut stored, b"abcdef", 3));
        assert_eq!(stored, b"abc");
        // Zero cap discards everything.
        let mut stored = Vec::new();
        assert!(push_capped(&mut stored, b"x", 0));
        assert!(stored.is_empty());
        assert!(!push_capped(&mut stored, b"", 0));
    }

    #[test]
    fn lossy_conversion_replaces_invalid_utf8() {
        assert_eq!(lossy(&[0xff, b'a']), "\u{fffd}a");
        assert_eq!(lossy(b"plain"), "plain");
        assert_eq!(lossy(b""), "");
    }

    /// Writes an executable `fake-rtk` shell script with `body` into a
    /// per-test temp directory and returns its path.
    #[cfg(unix)]
    fn write_fake_rtk(test_name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // A fresh, never-reused directory per call. Tests run in parallel
        // threads and successive `cargo test` invocations can recycle the
        // same pid, so a deterministic name lets one run collide with a
        // still-executing script from another (spawn then fails with
        // ETXTBSY, "Text file busy"). Leftover dirs are reclaimed by the
        // OS tempdir sweeper; uniqueness matters more than tidiness here.
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "rpi-rtk-kusamatovv-runner-test-{}-{seq}-{nanos}-{test_name}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create fake rtk dir");
        let path = dir.join("fake-rtk");
        fs::write(&path, body).expect("write fake rtk");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod fake rtk");
        path
    }

    #[cfg(unix)]
    const PRINTING_SCRIPT: &str =
        "#!/bin/sh\nprintf 'hello-from-fake-rtk'\nprintf 'some-stderr' >&2\nexit 7\n";

    #[cfg(unix)]
    const SLEEPING_SCRIPT: &str = "#!/bin/sh\nprintf 'starting'\nexec sleep 30\n";

    #[cfg(unix)]
    #[test]
    fn completed_run_captures_streams_and_exit_code() {
        let binary = write_fake_rtk("printing", PRINTING_SCRIPT);
        let spec = RunSpec::new(vec!["anything".to_string()]).with_binary(binary);
        match run(&spec, &AtomicBool::new(false)) {
            RunOutcome::Completed(out) => {
                assert_eq!(out.stdout, "hello-from-fake-rtk");
                assert_eq!(out.stderr, "some-stderr");
                assert_eq!(out.exit_code, Some(7));
                assert!(!out.truncated);
            }
            other => panic!("expected Completed, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_sleeping_child_and_returns_partial() {
        let binary = write_fake_rtk("sleeping-timeout", SLEEPING_SCRIPT);
        let spec = RunSpec::new(vec!["sleep".to_string()])
            .with_binary(binary)
            .with_timeout(Duration::from_millis(200));
        let started = Instant::now();
        let outcome = run(&spec, &AtomicBool::new(false));
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(150),
            "elapsed: {elapsed:?}"
        );
        assert!(elapsed < Duration::from_secs(5), "elapsed: {elapsed:?}");
        match outcome {
            RunOutcome::TimedOut { partial } => {
                assert!(
                    partial.stdout.contains("starting"),
                    "stdout: {:?}",
                    partial.stdout
                );
                assert_eq!(partial.exit_code, None);
            }
            other => panic!("expected TimedOut, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_kills_sleeping_child_and_returns_partial() {
        let binary = write_fake_rtk("sleeping-cancel", SLEEPING_SCRIPT);
        let spec = RunSpec::new(vec!["sleep".to_string()])
            .with_binary(binary)
            .with_timeout(Duration::from_secs(30));
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancelled);
        let started = Instant::now();
        let handle = thread::spawn(move || run(&spec, &flag));
        thread::sleep(Duration::from_millis(200));
        cancelled.store(true, Ordering::SeqCst);
        let outcome = handle.join().expect("runner thread panicked");
        assert!(started.elapsed() < Duration::from_secs(5));
        match outcome {
            RunOutcome::Cancelled { partial } => {
                assert!(
                    partial.stdout.contains("starting"),
                    "stdout: {:?}",
                    partial.stdout
                );
            }
            other => panic!("expected Cancelled, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn pre_set_cancellation_flag_cancels_immediately() {
        let binary = write_fake_rtk("sleeping-preset", SLEEPING_SCRIPT);
        let spec = RunSpec::new(vec!["sleep".to_string()])
            .with_binary(binary)
            .with_timeout(Duration::from_secs(30));
        let started = Instant::now();
        match run(&spec, &AtomicBool::new(true)) {
            RunOutcome::Cancelled { .. } => {}
            other => panic!("expected Cancelled, got {other:?}"),
        }
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[test]
    fn output_beyond_cap_is_drained_and_truncated() {
        // 200_000 bytes >> pipe buffer: completing at all proves the readers
        // keep draining past the cap instead of deadlocking the child.
        let binary = write_fake_rtk("chatty", "#!/bin/sh\nhead -c 200000 /dev/zero\n");
        let spec = RunSpec::new(vec!["chatty".to_string()])
            .with_binary(binary)
            .with_max_output_bytes(1000)
            .with_timeout(Duration::from_secs(10));
        match run(&spec, &AtomicBool::new(false)) {
            RunOutcome::Completed(out) => {
                assert_eq!(out.stdout.len(), 1000);
                assert!(out.stdout.bytes().all(|b| b == 0));
                assert!(out.truncated);
                assert_eq!(out.exit_code, Some(0));
            }
            other => panic!("expected Completed, got {other:?}"),
        }
    }

    #[cfg(unix)]
    const CAT_SCRIPT: &str = "#!/bin/sh\ncat\n";

    #[cfg(unix)]
    #[test]
    fn stdin_is_delivered_to_child() {
        let binary = write_fake_rtk("cat-stdin", CAT_SCRIPT);
        let spec = RunSpec::new(vec!["cat".to_string()])
            .with_binary(binary)
            .with_stdin(b"hello-stdin".to_vec());
        match run(&spec, &AtomicBool::new(false)) {
            RunOutcome::Completed(out) => {
                assert_eq!(out.stdout, "hello-stdin");
                assert_eq!(out.exit_code, Some(0));
            }
            other => panic!("expected Completed, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn stdin_none_gives_immediate_eof() {
        // No stdin configured: the child reads /dev/null, so `cat`
        // exits at once instead of hanging.
        let binary = write_fake_rtk("cat-eof", CAT_SCRIPT);
        let spec = RunSpec::new(vec!["cat".to_string()])
            .with_binary(binary)
            .with_timeout(Duration::from_secs(10));
        match run(&spec, &AtomicBool::new(false)) {
            RunOutcome::Completed(out) => {
                assert_eq!(out.stdout, "");
                assert_eq!(out.exit_code, Some(0));
            }
            other => panic!("expected Completed, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn large_stdin_does_not_deadlock() {
        // 300_000 bytes >> the 64 KiB pipe buffer: completing proves
        // the writer thread feeds stdin while the readers drain stdout.
        let binary = write_fake_rtk("cat-large", CAT_SCRIPT);
        let payload = vec![b'a'; 300_000];
        let spec = RunSpec::new(vec!["cat".to_string()])
            .with_binary(binary)
            .with_stdin(payload)
            .with_max_output_bytes(400_000)
            .with_timeout(Duration::from_secs(10));
        match run(&spec, &AtomicBool::new(false)) {
            RunOutcome::Completed(out) => {
                assert_eq!(out.stdout.len(), 300_000);
                assert!(out.stdout.bytes().all(|b| b == b'a'));
                assert_eq!(out.exit_code, Some(0));
            }
            other => panic!("expected Completed, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn stdin_writer_unblocks_when_child_exits_early() {
        // The child never reads stdin and exits immediately: the
        // writer's blocked write must fail (EPIPE) and run() must
        // return promptly instead of hanging on the join.
        let binary = write_fake_rtk("exit-early", "#!/bin/sh\nexit 0\n");
        let spec = RunSpec::new(vec!["cat".to_string()])
            .with_binary(binary)
            .with_stdin(vec![b'x'; 300_000])
            .with_timeout(Duration::from_secs(10));
        let started = Instant::now();
        let outcome = run(&spec, &AtomicBool::new(false));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "elapsed: {:?}",
            started.elapsed()
        );
        match outcome {
            RunOutcome::Completed(out) => assert_eq!(out.exit_code, Some(0)),
            other => panic!("expected Completed, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn cwd_is_honoured() {
        let binary = write_fake_rtk("pwd", "#!/bin/sh\npwd\n");
        let dir =
            std::env::temp_dir().join(format!("rpi-rtk-kusamatovv-runner-test-{}-cwd", std::process::id()));
        fs::create_dir_all(&dir).expect("create cwd dir");
        let spec = RunSpec::new(vec!["pwd".to_string()])
            .with_binary(binary)
            .with_cwd(dir.clone());
        match run(&spec, &AtomicBool::new(false)) {
            RunOutcome::Completed(out) => {
                let printed = fs::canonicalize(out.stdout.trim()).unwrap_or_else(|e| {
                    panic!("stdout={:?} exit={:?} err={e}", out.stdout, out.exit_code)
                });
                let expected = fs::canonicalize(&dir).expect("canonical cwd dir");
                assert_eq!(printed, expected);
            }
            other => panic!("expected Completed, got {other:?}"),
        }
    }
}
