//! The `rtk` tool: argv passthrough to the `rtk` binary (Stage 3).
//!
//! Lifecycle (the SDK's four-function handle):
//!
//! - `execute` parses the JSON params, builds a [`RunSpec`], inserts a
//!   drive into [`RTK_DRIVES`] sharing its cancellation flag via
//!   `insert_with_cancel`, and immediately spawns a detached worker
//!   thread running the blocking [`runner::run`]. Validation failures
//!   still produce a handle: the drive carries a precomputed error that
//!   the first poll returns as `Err` (a null handle would look like an
//!   allocation failure to the host, which is much less friendly).
//! - `poll` is non-blocking in every sense that matters: it returns
//!   `Pending` (after a short 15 ms sleep, so the host's blocking poll
//!   loop does not busy-spin) until the worker has stored its outcome,
//!   then consumes the outcome and returns `Done`/`Err`. It never waits
//!   for the subprocess itself; the worker thread does that.
//! - `cancel` flips the shared flag the worker passes to
//!   [`runner::run`], which kills the child (and its process group).
//! - `destroy` removes the drive (which also cancels it) and detaches
//!   the worker: the `JoinHandle` is dropped, never joined, so destroy
//!   can never hang on shutdown. The worker writes into an `Arc` slot
//!   that outlives the drive, so a detached thread finishing after
//!   destroy is safe — it just writes into a slot nobody reads.
//!
//! Outcome mapping: `Completed`/`TimedOut`/`Cancelled` become `Done`
//! with an `AgentToolResult` JSON body (partial output is still useful
//! to the model after a timeout or cancel); `SpawnFailed` becomes
//! `Err`, so a missing `rtk` binary surfaces as a distinct tool error.
//! Unknown params keys — including the host-injected `__rpi` context —
//! are tolerated; only `argv`, `cwd`, and `timeoutSeconds` are read.

use crate::runner::{self, Output, RunOutcome, RunSpec, DEFAULT_MAX_OUTPUT_BYTES};
use rpi_plugin_sdk::handles::ToolHandles;
use rpi_plugin_sdk::{
    callbacks, PluginApi, StableToolSchema, StbString, StbStringRef, StepHandle, StepResult,
    ToolPartialCb, HOST_CONTEXT_KEY,
};
use serde_json::{json, Value};
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// Name of the registered tool.
pub const TOOL_NAME: &str = "rtk";

/// Provider-facing description of the [`TOOL_NAME`] tool.
pub const TOOL_DESCRIPTION: &str = "Run the RTK (Rust Token Killer) binary from PATH with the given argv and return its token-reduced output. RTK must be installed (https://github.com/rtk-ai/rtk). Use for git/gh/cargo/ls/read/grep-style commands to save context tokens. Exit code and truncation are reported in details/footer.";

/// Smallest timeout a caller can request via `timeoutSeconds` (clamp floor).
const MIN_TIMEOUT_SECONDS: f64 = 1.0;
/// Largest timeout a caller can request via `timeoutSeconds` (clamp ceiling).
const MAX_TIMEOUT_SECONDS: f64 = 600.0;
/// Pause inside a `Pending` poll so the host's blocking poll loop does
/// not busy-spin while the worker runs the subprocess.
const POLL_INTERVAL: Duration = Duration::from_millis(15);

/// Test seam / advanced override for the binary executed instead of
/// `"rtk"` on `PATH`. Consulted by [`build_spec`] after all validation;
/// `None` (the production state) means plain `"rtk"`.
pub(crate) static BINARY_OVERRIDE: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Current binary override, if any. Shared by the `rtk` tool, the
/// `rtk_rewrite` tool, and the `/rtk` command so all three execute the
/// same binary.
pub(crate) fn binary_override() -> Option<PathBuf> {
    BINARY_OVERRIDE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// Serializes tests that consult [`BINARY_OVERRIDE`] (in this module
/// and in `rewrite`) so the parallel test runner cannot race a fake
/// binary into another test's run.
#[cfg(test)]
pub(crate) static BINARY_TEST_LOCK: Mutex<()> = Mutex::new(());

/// Shared slot the worker thread writes its outcome into.
pub(crate) type OutcomeSlot = Arc<Mutex<Option<RunOutcome>>>;

/// One in-flight `rtk` execution, owned by [`RTK_DRIVES`].
struct RtkDrive {
    /// Spec the run was (or, for a lazily started drive, will be) built
    /// from. Kept after spawning for the output-cap lookup in poll and
    /// for the lazy-spawn fallback; dropped by that fallback when taken.
    spec: Option<RunSpec>,
    /// Outcome slot shared with the detached worker thread.
    outcome: OutcomeSlot,
    /// Precomputed validation error; when set, poll returns it as `Err`.
    error: Option<String>,
    /// Whether the worker thread has been spawned for this drive.
    started: bool,
}

impl RtkDrive {
    /// A drive that never runs: poll immediately returns `error` as `Err`.
    fn failed(message: String) -> Self {
        Self {
            spec: None,
            outcome: Arc::new(Mutex::new(None)),
            error: Some(message),
            started: true,
        }
    }

    /// A drive whose worker has not been spawned yet; the first poll
    /// that finds it unstarted spawns the worker (normally `execute`
    /// spawns immediately, so this is a fallback and a test seam).
    // Production paths spawn immediately in `execute`; this constructor
    // backs the lazy-spawn fallback in `poll` and is exercised by tests.
    #[allow(dead_code)]
    fn pending(spec: RunSpec) -> Self {
        Self {
            spec: Some(spec),
            outcome: Arc::new(Mutex::new(None)),
            error: None,
            started: false,
        }
    }
}

/// Registry of in-flight drives, keyed by opaque ABI handle.
static RTK_DRIVES: ToolHandles<RtkDrive> = ToolHandles::new();

/// Registers the `rtk` tool (and its prompt metadata, when the host
/// supports the slot) through `api`. Called from `lib.rs` after the
/// host `declare`. Returns the registration status code: `0` on
/// success, `-1` when the host offers no `register_tool` slot, or the
/// host's nonzero rejection code.
pub fn register(api: &PluginApi) -> i32 {
    let Some(register_tool) = api.register_tool else {
        return -1;
    };
    let schema = Box::new(StableToolSchema {
        name: StbString::from_string(TOOL_NAME.to_string()),
        description: StbString::from_string(TOOL_DESCRIPTION.to_string()),
        parameters: StbString::from_string(parameters_json()),
    });
    // The host copies/frees the schema strings via `plugin_free_string`
    // but takes no ownership of the schema struct itself, so the boxed
    // struct is intentionally leaked (tens of bytes, once per load).
    let schema_ptr: *const StableToolSchema = Box::leak(schema);
    let rc = register_tool(
        schema_ptr,
        rtk_execute,
        rtk_poll,
        rtk_cancel,
        rtk_destroy,
        callbacks::free_string,
    );
    if rc != 0 {
        return rc;
    }
    if let Some(register_tool_prompt) = api.register_tool_prompt {
        let metadata = prompt_metadata_json();
        let rc = register_tool_prompt(
            StbStringRef::from_str(TOOL_NAME),
            StbStringRef::from_str(&metadata),
        );
        if rc != 0 {
            return rc;
        }
    }
    0
}

/// JSON Schema for the tool's `parameters`.
fn parameters_json() -> String {
    json!({
        "type": "object",
        "properties": {
            "argv": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Arguments passed to the rtk binary, e.g. [\"git\", \"status\"] or [\"gain\"]. The first element is an rtk subcommand/flag, not the binary name."
            },
            "cwd": {
                "type": "string",
                "description": "Working directory for rtk (defaults to the session cwd)."
            },
            "timeoutSeconds": {
                "type": "number",
                "description": "Per-call timeout in seconds (default 120, clamped to max 600)."
            }
        },
        "required": ["argv"]
    })
    .to_string()
}

/// JSON metadata for `register_tool_prompt`.
fn prompt_metadata_json() -> String {
    json!({
        "promptSnippet": "Run RTK to compress command output",
        "promptGuidelines": [
            "Use rtk instead of bash for git, gh, cargo, ls, grep and similar commands to save context tokens",
            "Pass argv as an array; do not include the rtk binary name in argv"
        ]
    })
    .to_string()
}

/// Builds a [`RunSpec`] from the tool params JSON text.
fn build_spec_from_text(text: &str) -> Result<RunSpec, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|err| format!("rtk: invalid JSON params: {err}"))?;
    build_spec(&value)
}

/// Validates params and builds the [`RunSpec`].
///
/// Reads only `argv` (required, non-empty array of strings), `cwd`
/// (optional string; falls back to `__rpi.cwd` injected by the host),
/// and `timeoutSeconds` (optional number, must be > 0, clamped into
/// [1, 600]). Unknown top-level keys are ignored — importantly the
/// host-injected `__rpi` key, which this function partially consumes.
fn build_spec(params: &Value) -> Result<RunSpec, String> {
    let obj = params
        .as_object()
        .ok_or_else(|| "rtk: params must be a JSON object".to_string())?;

    let argv_value = obj.get("argv").ok_or_else(|| {
        "rtk: missing required `argv` (array of strings, e.g. [\"git\", \"status\"])".to_string()
    })?;
    let argv_array = argv_value
        .as_array()
        .ok_or_else(|| "rtk: `argv` must be an array of strings".to_string())?;
    if argv_array.is_empty() {
        return Err(
            "rtk: `argv` must not be empty; pass an rtk subcommand, e.g. [\"git\", \"status\"]"
                .to_string(),
        );
    }
    let mut argv = Vec::with_capacity(argv_array.len());
    for (index, element) in argv_array.iter().enumerate() {
        let arg = element
            .as_str()
            .ok_or_else(|| format!("rtk: `argv[{index}]` must be a string"))?;
        argv.push(arg.to_string());
    }

    let timeout = match obj.get("timeoutSeconds") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let seconds = value
                .as_f64()
                .ok_or_else(|| "rtk: `timeoutSeconds` must be a number".to_string())?;
            if seconds.is_nan() || seconds <= 0.0 {
                return Err("rtk: `timeoutSeconds` must be > 0".to_string());
            }
            Some(Duration::from_secs_f64(
                seconds.clamp(MIN_TIMEOUT_SECONDS, MAX_TIMEOUT_SECONDS),
            ))
        }
    };

    let cwd = match obj.get("cwd") {
        Some(Value::Null) | None => obj
            .get(HOST_CONTEXT_KEY)
            .and_then(|host| host.get("cwd"))
            .and_then(Value::as_str)
            .map(PathBuf::from),
        Some(Value::String(text)) => Some(PathBuf::from(text)),
        Some(_) => return Err("rtk: `cwd` must be a string".to_string()),
    };

    let mut spec = RunSpec::new(argv);
    if let Some(timeout) = timeout {
        spec = spec.with_timeout(timeout);
    }
    if let Some(cwd) = cwd {
        spec = spec.with_cwd(cwd);
    }
    if let Some(binary) = binary_override() {
        spec = spec.with_binary(binary);
    }
    Ok(spec)
}

/// Spawns the detached worker thread running [`runner::run`] for
/// `spec`, storing the outcome into `slot` when it finishes. The
/// `JoinHandle` is dropped on purpose: destroy must never block on (or
/// hang joining) a worker — `slot` is an `Arc`, so the thread can
/// safely finish into it after the drive is gone.
pub(crate) fn start_worker(spec: RunSpec, cancelled: Arc<AtomicBool>, slot: OutcomeSlot) {
    thread::spawn(move || {
        let outcome = runner::run(&spec, &cancelled);
        let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(outcome);
    });
}

/// Formats captured output for the model: stdout, then a `[stderr]`
/// section when non-empty, then a footer line, then a truncation
/// notice when the runner discarded output past the cap.
pub(crate) fn format_output(
    out: &Output,
    timed_out: bool,
    cancelled: bool,
    max_output_bytes: usize,
) -> String {
    let mut text = out.stdout.clone();
    if !out.stderr.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str("[stderr]\n");
        text.push_str(&out.stderr);
    }
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    if !text.is_empty() {
        text.push('\n');
    }
    let footer = if timed_out {
        "[rtk timed out]".to_string()
    } else if cancelled {
        "[rtk cancelled]".to_string()
    } else {
        match out.exit_code {
            Some(code) => format!("[rtk exit: {code}]"),
            None => "[rtk exited by signal]".to_string(),
        }
    };
    text.push_str(&footer);
    if out.truncated {
        text.push_str(&format!(
            "\n[output truncated at {max_output_bytes} bytes per stream]"
        ));
    }
    text
}

/// Builds the `AgentToolResult` JSON body for a finished run.
fn agent_result_json(
    out: &Output,
    timed_out: bool,
    cancelled: bool,
    max_output_bytes: usize,
) -> String {
    json!({
        "content": [
            { "type": "text", "text": format_output(out, timed_out, cancelled, max_output_bytes) }
        ],
        "details": {
            "exitCode": out.exit_code,
            "truncated": out.truncated,
            "timedOut": timed_out,
            "cancelled": cancelled
        }
    })
    .to_string()
}

/// Maps a runner outcome to the terminal [`StepResult`] for poll.
fn outcome_to_step(outcome: RunOutcome, max_output_bytes: usize) -> StepResult {
    match outcome {
        RunOutcome::SpawnFailed(message) => StepResult::err(StbString::from_string(message)),
        RunOutcome::Completed(out) => StepResult::done(StbString::from_string(agent_result_json(
            &out,
            false,
            false,
            max_output_bytes,
        ))),
        RunOutcome::TimedOut { partial } => StepResult::done(StbString::from_string(
            agent_result_json(&partial, true, false, max_output_bytes),
        )),
        RunOutcome::Cancelled { partial } => StepResult::done(StbString::from_string(
            agent_result_json(&partial, false, true, max_output_bytes),
        )),
    }
}

/// Poll logic against an explicit registry (the extern `rtk_poll`
/// passes the static one; tests pass a local one).
fn poll_in(handles: &ToolHandles<RtkDrive>, handle: StepHandle) -> StepResult {
    let Some(entry) = handles.get(handle) else {
        return StepResult::err(StbString::from_string(
            "unknown or retired rtk tool handle".to_string(),
        ));
    };

    enum Action {
        Err(String),
        Done(StepResult),
        Pending,
    }

    // Decide under the drive lock, but spawn/sleep outside it.
    let mut spawn: Option<(RunSpec, Arc<AtomicBool>, OutcomeSlot)> = None;
    let action = {
        let mut drive = entry.lock();
        // Take the outcome in its own statement so the slot's lock guard
        // is dropped before the branches below mutate the drive.
        let outcome = drive
            .outcome
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(error) = &drive.error {
            Action::Err(error.clone())
        } else if let Some(outcome) = outcome {
            let cap = drive
                .spec
                .as_ref()
                .map_or(DEFAULT_MAX_OUTPUT_BYTES, |spec| spec.max_output_bytes);
            Action::Done(outcome_to_step(outcome, cap))
        } else if !drive.started {
            drive.started = true;
            match drive.spec.take() {
                Some(spec) => {
                    spawn = Some((
                        spec,
                        Arc::clone(&entry.cancelled),
                        Arc::clone(&drive.outcome),
                    ));
                    Action::Pending
                }
                None => Action::Err("rtk drive has no spec, error, or result".to_string()),
            }
        } else {
            Action::Pending
        }
    };

    if let Some((spec, cancelled, slot)) = spawn {
        start_worker(spec, cancelled, slot);
    }

    match action {
        Action::Err(message) => StepResult::err(StbString::from_string(message)),
        Action::Done(result) => result,
        Action::Pending => {
            thread::sleep(POLL_INTERVAL);
            StepResult::pending(StbString::empty())
        }
    }
}

rpi_plugin_sdk::execute_handler! { fn rtk_execute(_id, params) {
    let text = params.to_string_lossy();
    match build_spec_from_text(&text) {
        Ok(spec) => {
            let cancelled = Arc::new(AtomicBool::new(false));
            let slot: OutcomeSlot = Arc::new(Mutex::new(None));
            let drive = RtkDrive {
                spec: Some(spec.clone()),
                outcome: Arc::clone(&slot),
                error: None,
                started: true,
            };
            let handle = RTK_DRIVES.insert_with_cancel(drive, Arc::clone(&cancelled));
            start_worker(spec, cancelled, slot);
            handle
        }
        Err(message) => RTK_DRIVES.insert(RtkDrive::failed(message)),
    }
} }

extern "C" fn rtk_poll(
    handle: StepHandle,
    _partial_cb: Option<ToolPartialCb>,
    _user_data: *mut c_void,
) -> StepResult {
    rpi_plugin_sdk::guard_or(
        StepResult::err(StbString::from_string("rtk poll panicked".to_string())),
        || poll_in(&RTK_DRIVES, handle),
    )
}

extern "C" fn rtk_cancel(handle: StepHandle) {
    rpi_plugin_sdk::guard_or((), || RTK_DRIVES.cancel(handle));
}

extern "C" fn rtk_destroy(handle: StepHandle) {
    // Removal cancels the drive. The worker thread is detached (see
    // `start_worker`), so dropping the returned `Arc` here never joins
    // or otherwise blocks on the subprocess.
    rpi_plugin_sdk::guard_or((), || {
        drop(RTK_DRIVES.remove(handle));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use rpi_plugin_sdk::callbacks::Step;
    #[cfg(unix)]
    use std::fs;
    use std::sync::MutexGuard;

    // ------------------------------------------------------------------
    // Helpers
    // ------------------------------------------------------------------

    // `BINARY_TEST_LOCK` is the module-level shared lock (see its
    // definition): the `rtk_rewrite` tests consult the same
    // `BINARY_OVERRIDE`, so one lock must serialize both suites.

    fn binary_lock() -> MutexGuard<'static, ()> {
        BINARY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Holds the binary lock and sets `BINARY_OVERRIDE` for the scope;
    /// clearing happens in `Drop`, before the lock is released.
    struct BinaryOverrideGuard {
        _lock: MutexGuard<'static, ()>,
    }

    impl BinaryOverrideGuard {
        fn set(path: PathBuf) -> Self {
            let lock = binary_lock();
            *BINARY_OVERRIDE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(path);
            Self { _lock: lock }
        }
    }

    impl Drop for BinaryOverrideGuard {
        fn drop(&mut self) {
            *BINARY_OVERRIDE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        }
    }

    /// Runs `rtk_execute` the way the host would, with SDK-produced
    /// params that the execute trampoline reclaims exactly once.
    fn execute_params(params: &str) -> StepHandle {
        rtk_execute(
            StbStringRef::from_str("test-call"),
            StbString::from_string(params.to_string()),
            Some(callbacks::free_string),
        )
    }

    /// One host poll, reclaimed through the SDK's step helpers.
    fn poll_step(handle: StepHandle) -> Step {
        rpi_plugin_sdk::take_step!(rtk_poll(handle, None, std::ptr::null_mut()))
    }

    /// Polls until a terminal step, bounded so a wedged drive fails
    /// the test instead of hanging the suite.
    fn poll_until_terminal(handle: StepHandle) -> Step {
        for _ in 0..300 {
            match poll_step(handle) {
                Step::Pending(_) => {}
                terminal => return terminal,
            }
        }
        panic!("rtk drive did not terminate within bounded polls");
    }

    /// Writes an executable `fake-rtk` shell script into a per-test
    /// temp directory (same collision-proof pattern as the runner
    /// tests: unique dir per call, since a just-written script can
    /// transiently fail exec with ETXTBSY).
    #[cfg(unix)]
    fn write_fake_rtk(test_name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicUsize, Ordering};

        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "rpi-rtk-tool-test-{}-{seq}-{nanos}-{test_name}",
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

    fn params(value: Value) -> String {
        value.to_string()
    }

    // ------------------------------------------------------------------
    // build_spec validation / mapping
    // ------------------------------------------------------------------

    #[test]
    fn build_spec_rejects_missing_argv() {
        let _lock = binary_lock();
        let err = build_spec_from_text("{}").unwrap_err();
        assert!(err.contains("argv"), "err: {err}");
    }

    #[test]
    fn build_spec_rejects_empty_argv() {
        let _lock = binary_lock();
        let err = build_spec_from_text(&params(json!({ "argv": [] }))).unwrap_err();
        assert!(err.contains("argv"), "err: {err}");
        assert!(err.contains("empty"), "err: {err}");
    }

    #[test]
    fn build_spec_rejects_non_array_argv() {
        let _lock = binary_lock();
        let err = build_spec_from_text(&params(json!({ "argv": "git status" }))).unwrap_err();
        assert!(err.contains("argv"), "err: {err}");
    }

    #[test]
    fn build_spec_rejects_non_string_argv_element() {
        let _lock = binary_lock();
        let err = build_spec_from_text(&params(json!({ "argv": ["git", 7] }))).unwrap_err();
        assert!(err.contains("argv[1]"), "err: {err}");
    }

    #[test]
    fn build_spec_rejects_non_object_and_invalid_json_params() {
        let _lock = binary_lock();
        let err = build_spec_from_text("[\"git\"] ").unwrap_err();
        assert!(err.contains("object"), "err: {err}");
        let err = build_spec_from_text("{not json").unwrap_err();
        assert!(err.contains("invalid JSON"), "err: {err}");
    }

    #[test]
    fn build_spec_rejects_zero_and_negative_timeout() {
        let _lock = binary_lock();
        for bad in [0, -5] {
            let err = build_spec_from_text(&params(json!({
                "argv": ["gain"],
                "timeoutSeconds": bad,
            })))
            .unwrap_err();
            assert!(err.contains("timeoutSeconds"), "err ({bad}): {err}");
        }
    }

    #[test]
    fn build_spec_rejects_non_number_timeout_and_non_string_cwd() {
        let _lock = binary_lock();
        let err = build_spec_from_text(&params(json!({
            "argv": ["gain"],
            "timeoutSeconds": "30",
        })))
        .unwrap_err();
        assert!(err.contains("timeoutSeconds"), "err: {err}");

        let err = build_spec_from_text(&params(json!({
            "argv": ["gain"],
            "cwd": 3,
        })))
        .unwrap_err();
        assert!(err.contains("cwd"), "err: {err}");
    }

    #[test]
    fn build_spec_defaults_timeout_and_uses_host_context_cwd() {
        let _lock = binary_lock();
        let spec = build_spec_from_text(&params(json!({
            "argv": ["git", "status"],
            "__rpi": { "cwd": "/host/session/cwd", "sessionId": "s-1" },
        })))
        .expect("valid spec");
        assert_eq!(spec.argv, ["git", "status"]);
        assert_eq!(spec.timeout, Duration::from_secs(120));
        assert_eq!(spec.cwd, Some(PathBuf::from("/host/session/cwd")));
        assert_eq!(spec.binary, PathBuf::from("rtk"));

        // An explicit cwd wins over the host-injected one.
        let spec = build_spec_from_text(&params(json!({
            "argv": ["gain"],
            "cwd": "/explicit",
            "__rpi": { "cwd": "/host/session/cwd" },
        })))
        .expect("valid spec");
        assert_eq!(spec.cwd, Some(PathBuf::from("/explicit")));
    }

    #[test]
    fn build_spec_clamps_timeout_into_range() {
        let _lock = binary_lock();
        let spec = build_spec_from_text(&params(json!({
            "argv": ["gain"],
            "timeoutSeconds": 99999,
        })))
        .expect("valid spec");
        assert_eq!(spec.timeout, Duration::from_secs(600));

        let spec = build_spec_from_text(&params(json!({
            "argv": ["gain"],
            "timeoutSeconds": 0.5,
        })))
        .expect("valid spec");
        assert_eq!(spec.timeout, Duration::from_secs(1));

        let spec = build_spec_from_text(&params(json!({
            "argv": ["gain"],
            "timeoutSeconds": 42,
        })))
        .expect("valid spec");
        assert_eq!(spec.timeout, Duration::from_secs(42));
    }

    #[test]
    fn build_spec_tolerates_unknown_keys() {
        let _lock = binary_lock();
        let spec = build_spec_from_text(
            "{\"argv\":[\"gain\"],\"__rpi\":{\"cwd\":\"/h\"},\"whatever\":[1,2,{\"x\":true}]}",
        )
        .expect("unknown keys (incl. __rpi) must be tolerated");
        assert_eq!(spec.argv, ["gain"]);
    }

    // ------------------------------------------------------------------
    // Output formatting
    // ------------------------------------------------------------------

    #[test]
    fn format_output_combines_streams_footer_and_truncation() {
        let out = Output {
            stdout: "hello".to_string(),
            stderr: "some-stderr".to_string(),
            exit_code: Some(7),
            truncated: false,
        };
        assert_eq!(
            format_output(&out, false, false, 200_000),
            "hello\n[stderr]\nsome-stderr\n\n[rtk exit: 7]"
        );

        let mut out = out;
        out.truncated = true;
        assert_eq!(
            format_output(&out, false, false, 200_000),
            "hello\n[stderr]\nsome-stderr\n\n[rtk exit: 7]\n\
             [output truncated at 200000 bytes per stream]"
        );

        let signalled = Output {
            stdout: String::new(),
            stderr: String::new(),
            exit_code: None,
            truncated: false,
        };
        assert_eq!(
            format_output(&signalled, false, false, 200_000),
            "[rtk exited by signal]"
        );
        assert_eq!(
            format_output(&signalled, true, false, 200_000),
            "[rtk timed out]"
        );
        assert_eq!(
            format_output(&signalled, false, true, 200_000),
            "[rtk cancelled]"
        );
    }

    // ------------------------------------------------------------------
    // Schema / prompt metadata
    // ------------------------------------------------------------------

    #[test]
    fn parameters_schema_shape() {
        assert_eq!(TOOL_NAME, "rtk");
        assert!(
            TOOL_DESCRIPTION.contains("RTK"),
            "description: {TOOL_DESCRIPTION}"
        );
        let schema: Value = serde_json::from_str(&parameters_json()).expect("schema is JSON");
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["required"], json!(["argv"]));
        assert_eq!(schema["properties"]["argv"]["type"], "array");
        assert_eq!(schema["properties"]["argv"]["items"]["type"], "string");
        assert_eq!(schema["properties"]["cwd"]["type"], "string");
        assert_eq!(schema["properties"]["timeoutSeconds"]["type"], "number");
        let timeout_desc = schema["properties"]["timeoutSeconds"]["description"]
            .as_str()
            .expect("timeout description");
        assert!(timeout_desc.contains("600"), "desc: {timeout_desc}");
    }

    #[test]
    fn prompt_metadata_shape() {
        let meta: Value = serde_json::from_str(&prompt_metadata_json()).expect("metadata JSON");
        let snippet = meta["promptSnippet"].as_str().expect("snippet");
        assert!(snippet.contains("RTK"), "snippet: {snippet}");
        let guidelines = meta["promptGuidelines"].as_array().expect("guidelines");
        assert_eq!(guidelines.len(), 2);
    }

    // ------------------------------------------------------------------
    // execute -> poll lifecycle: validation errors
    // ------------------------------------------------------------------

    #[test]
    fn empty_argv_poll_returns_err_mentioning_argv() {
        let handle = execute_params(&params(json!({ "argv": [] })));
        assert!(
            !handle.is_null(),
            "validation errors must still yield a handle"
        );
        match poll_until_terminal(handle) {
            Step::Err(message) => {
                assert!(message.contains("argv"), "message: {message}");
            }
            other => panic!("expected Err, got {other:?}"),
        }
        rtk_destroy(handle);
    }

    #[test]
    fn non_string_argv_poll_returns_err() {
        let handle = execute_params(&params(json!({ "argv": ["git", 7] })));
        match poll_until_terminal(handle) {
            Step::Err(message) => {
                assert!(message.contains("argv[1]"), "message: {message}");
            }
            other => panic!("expected Err, got {other:?}"),
        }
        rtk_destroy(handle);
    }

    #[test]
    fn zero_timeout_poll_returns_err() {
        let handle = execute_params(&params(json!({
            "argv": ["gain"],
            "timeoutSeconds": 0,
        })));
        match poll_until_terminal(handle) {
            Step::Err(message) => {
                assert!(message.contains("timeoutSeconds"), "message: {message}");
            }
            other => panic!("expected Err, got {other:?}"),
        }
        rtk_destroy(handle);
    }

    // ------------------------------------------------------------------
    // execute -> poll lifecycle: real (fake) binary
    // ------------------------------------------------------------------

    #[cfg(unix)]
    #[test]
    fn happy_path_fake_binary_done_with_details() {
        let binary = write_fake_rtk("printing-tool", PRINTING_SCRIPT);
        let _override = BinaryOverrideGuard::set(binary);

        let handle = execute_params(&params(json!({ "argv": ["anything"] })));
        let Step::Done(body) = poll_until_terminal(handle) else {
            panic!("expected Done");
        };
        rtk_destroy(handle);

        let result: Value = serde_json::from_str(&body).expect("result JSON");
        let text = result["content"][0]["text"].as_str().expect("text content");
        assert!(text.contains("hello-from-fake-rtk"), "text: {text}");
        assert!(text.contains("[stderr]"), "text: {text}");
        assert!(text.contains("some-stderr"), "text: {text}");
        assert!(text.contains("[rtk exit: 7]"), "text: {text}");
        assert_eq!(result["details"]["exitCode"], json!(7));
        assert_eq!(result["details"]["truncated"], json!(false));
        assert_eq!(result["details"]["timedOut"], json!(false));
        assert_eq!(result["details"]["cancelled"], json!(false));
    }

    #[cfg(unix)]
    #[test]
    fn cancel_terminates_with_cancelled_details() {
        let binary = write_fake_rtk("sleeping-tool", SLEEPING_SCRIPT);
        let _override = BinaryOverrideGuard::set(binary);

        let handle = execute_params(&params(json!({ "argv": ["sleep"] })));
        // Let the child start (and print) before cancelling, mirroring
        // the runner's own cancellation test.
        thread::sleep(Duration::from_millis(150));
        rtk_cancel(handle);

        let Step::Done(body) = poll_until_terminal(handle) else {
            panic!("expected Done after cancel");
        };
        rtk_destroy(handle);

        let result: Value = serde_json::from_str(&body).expect("result JSON");
        assert_eq!(result["details"]["cancelled"], json!(true));
        assert_eq!(result["details"]["timedOut"], json!(false));
        let text = result["content"][0]["text"].as_str().expect("text content");
        assert!(text.contains("[rtk cancelled]"), "text: {text}");
    }

    #[test]
    fn spawn_failure_poll_returns_err_with_install_hint() {
        let missing = std::env::temp_dir().join("rpi-rtk-definitely-missing-binary-xyz");
        let _override = BinaryOverrideGuard::set(missing);

        let handle = execute_params(&params(json!({ "argv": ["--version"] })));
        match poll_until_terminal(handle) {
            Step::Err(message) => {
                assert!(
                    message.contains("https://github.com/rtk-ai/rtk"),
                    "message: {message}"
                );
            }
            other => panic!("expected Err, got {other:?}"),
        }
        rtk_destroy(handle);
    }

    #[cfg(unix)]
    #[test]
    fn poll_starts_unstarted_drive_lazily() {
        let binary = write_fake_rtk("printing-lazy", PRINTING_SCRIPT);
        let handles = ToolHandles::new();
        let spec = RunSpec::new(vec!["anything".to_string()]).with_binary(binary);
        let handle = handles.insert(RtkDrive::pending(spec));

        let mut terminal = None;
        for _ in 0..300 {
            match rpi_plugin_sdk::take_step!(poll_in(&handles, handle)) {
                Step::Pending(_) => {}
                done => {
                    terminal = Some(done);
                    break;
                }
            }
        }
        let Step::Done(body) = terminal.expect("drive terminated") else {
            panic!("expected Done");
        };
        assert!(body.contains("hello-from-fake-rtk"), "body: {body}");
        drop(handles.remove(handle));
    }

    // ------------------------------------------------------------------
    // Handle hygiene
    // ------------------------------------------------------------------

    #[test]
    fn destroy_is_idempotent_and_handles_are_checked() {
        // Null / unknown handles: poll errs, cancel/destroy are no-ops.
        match poll_step(std::ptr::null_mut()) {
            Step::Err(message) => {
                assert!(message.contains("unknown"), "message: {message}");
            }
            other => panic!("expected Err for null handle, got {other:?}"),
        }
        rtk_cancel(std::ptr::null_mut());
        rtk_destroy(std::ptr::null_mut());

        let handle = execute_params(&params(json!({ "argv": [] })));
        assert!(matches!(poll_until_terminal(handle), Step::Err(_)));
        rtk_destroy(handle);
        rtk_destroy(handle); // idempotent: must not panic or double-free

        match poll_step(handle) {
            Step::Err(message) => {
                assert!(message.contains("unknown"), "message: {message}");
            }
            other => panic!("expected Err after destroy, got {other:?}"),
        }
    }
}
