//! The `rtk_rewrite` tool: rewrite a raw shell command to its RTK
//! equivalent (Stage 4).
//!
//! Lifecycle mirrors the `rtk` tool in [`crate::tool`] (this module
//! reuses its worker spawn, outcome slot, and binary-override seam):
//! `execute` validates params, inserts a drive sharing its cancellation
//! flag, and spawns a detached worker running the blocking runner;
//! `poll` never waits for the subprocess itself;
//! `destroy` detaches the worker instead of joining it. Validation
//! failures still produce a handle whose first poll returns the
//! precomputed error as `Err`.
//!
//! The run is always `rtk rewrite -- <command>` with a fixed 30-second
//! timeout (a rewrite is a pure string transform and should be
//! instant; it is deliberately not a parameter). The working directory
//! comes from an explicit `cwd` param or, failing that, the host's
//! `__rpi.cwd` context.
//!
//! Mapping of `rtk rewrite` exit codes to tool results:
//!
//! | exit | stdout | result |
//! |------|--------|--------|
//! | 0 or 3 | non-empty | `Done`, text = trimmed stdout (the rewritten command); `rewritten` = same, `rewrittenApplied` = (exit == 0) — exit 3 means RTK rewrote partially, so the model should still prefer the original |
//! | 0 or 3 | empty | `Err` (no rewritten command to act on) |
//! | 1 | any | `Done`, text and `rewritten` = the original command unchanged, `rewrittenApplied: false` — no rewrite exists; this is an expected outcome, not an error |
//! | 2 | any | `Err` with the stdout (or stderr) denial message, or `rtk rewrite denied the command` — a distinct tool error so the model does not run the denied command raw |
//! | other / signal | any | `Err` describing the failure and any captured output |
//! | timeout / cancelled | non-empty | `Done` with the partial (trimmed) stdout, `rewrittenApplied: false`, and a `timedOut`/`cancelled` flag in details |
//! | timeout / cancelled | empty | `Err` (`rtk rewrite timed out` / `rtk rewrite cancelled`) |
//! | spawn failed | — | `Err` with the runner's message (including the install hint) |

use crate::runner::{Output, RunOutcome, RunSpec};
use crate::tool::{binary_override, start_worker, OutcomeSlot};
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
pub const REWRITE_TOOL_NAME: &str = "rtk_rewrite";

/// Provider-facing description of the [`REWRITE_TOOL_NAME`] tool.
pub const REWRITE_TOOL_DESCRIPTION: &str = "Rewrite a raw shell command to its RTK (Rust Token Killer) equivalent using `rtk rewrite`. Call this BEFORE running a verbose command via bash: if rewrittenApplied is true, run the returned text instead of the original to save context tokens. If false, run the original command unchanged.";

/// Fixed timeout for a rewrite run: rewriting is a pure string
/// transform, so 30 s is generous and failures surface quickly instead
/// of stalling the model loop.
const REWRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// Pause inside a `Pending` poll so the host's blocking poll loop does
/// not busy-spin while the worker runs the subprocess.
const POLL_INTERVAL: Duration = Duration::from_millis(15);

/// One in-flight rewrite execution, owned by [`REWRITE_DRIVES`].
struct RewriteDrive {
    /// Spec the run was built from; kept for the lazy-spawn fallback
    /// and dropped by that fallback when taken.
    spec: Option<RunSpec>,
    /// The original command, echoed back unchanged when RTK reports
    /// "no rewrite" (exit 1).
    original: String,
    /// Outcome slot shared with the detached worker thread.
    outcome: OutcomeSlot,
    /// Precomputed validation error; when set, poll returns it as `Err`.
    error: Option<String>,
    /// Whether the worker thread has been spawned for this drive.
    started: bool,
}

impl RewriteDrive {
    /// A drive that never runs: poll immediately returns `error` as `Err`.
    fn failed(message: String) -> Self {
        Self {
            spec: None,
            original: String::new(),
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
    fn pending(spec: RunSpec, original: String) -> Self {
        Self {
            spec: Some(spec),
            original,
            outcome: Arc::new(Mutex::new(None)),
            error: None,
            started: false,
        }
    }
}

/// Registry of in-flight drives, keyed by opaque ABI handle.
static REWRITE_DRIVES: ToolHandles<RewriteDrive> = ToolHandles::new();

/// Registers the `rtk_rewrite` tool (and its prompt metadata, when the
/// host supports the slot) through `api`. Called from `lib.rs` after
/// the `rtk` tool. Returns the registration status code: `0` on
/// success, `-1` when the host offers no `register_tool` slot, or the
/// host's nonzero rejection code.
pub fn register(api: &PluginApi) -> i32 {
    let Some(register_tool) = api.register_tool else {
        return -1;
    };
    let schema = Box::new(StableToolSchema {
        name: StbString::from_string(REWRITE_TOOL_NAME.to_string()),
        description: StbString::from_string(REWRITE_TOOL_DESCRIPTION.to_string()),
        parameters: StbString::from_string(parameters_json()),
    });
    // The host copies/frees the schema strings via `plugin_free_string`
    // but takes no ownership of the schema struct itself, so the boxed
    // struct is intentionally leaked (tens of bytes, once per load).
    let schema_ptr: *const StableToolSchema = Box::leak(schema);
    let rc = register_tool(
        schema_ptr,
        rewrite_execute,
        rewrite_poll,
        rewrite_cancel,
        rewrite_destroy,
        callbacks::free_string,
    );
    if rc != 0 {
        return rc;
    }
    if let Some(register_tool_prompt) = api.register_tool_prompt {
        let metadata = prompt_metadata_json();
        let rc = register_tool_prompt(
            StbStringRef::from_str(REWRITE_TOOL_NAME),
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
            "command": {
                "type": "string",
                "description": "Raw shell command to rewrite into its RTK equivalent, e.g. \"git status\" or \"cargo test && git log\"."
            }
        },
        "required": ["command"]
    })
    .to_string()
}

/// JSON metadata for `register_tool_prompt`.
fn prompt_metadata_json() -> String {
    json!({
        "promptSnippet": "Rewrite a command to its RTK equivalent",
        "promptGuidelines": [
            "Call rtk_rewrite before bash for git/gh/cargo/ls/grep-style commands; run the rewritten text when rewrittenApplied is true"
        ]
    })
    .to_string()
}

/// Builds the rewrite [`RunSpec`] and returns the original command
/// alongside it (the original is needed at poll time for the exit-1
/// mapping). Build failures are validation errors for the precomputed
/// error drive.
fn build_request_from_text(text: &str) -> Result<(RunSpec, String), String> {
    let value: Value = serde_json::from_str(text)
        .map_err(|err| format!("rtk_rewrite: invalid JSON params: {err}"))?;
    build_request(&value)
}

/// Validates params and builds the rewrite request.
///
/// Reads `command` (required, non-empty string), `cwd` (optional
/// string; falls back to `__rpi.cwd` injected by the host). Unknown
/// top-level keys are ignored — importantly the host-injected `__rpi`
/// key, which this function partially consumes.
fn build_request(params: &Value) -> Result<(RunSpec, String), String> {
    let obj = params
        .as_object()
        .ok_or_else(|| "rtk_rewrite: params must be a JSON object".to_string())?;

    let command = match obj.get("command") {
        None | Some(Value::Null) => {
            return Err(
                "rtk_rewrite: missing required `command` (string, e.g. \"git status\")".to_string(),
            );
        }
        Some(Value::String(text)) => text.clone(),
        Some(_) => return Err("rtk_rewrite: `command` must be a string".to_string()),
    };
    if command.trim().is_empty() {
        return Err("rtk_rewrite: `command` must not be empty".to_string());
    }

    let cwd = match obj.get("cwd") {
        Some(Value::Null) | None => obj
            .get(HOST_CONTEXT_KEY)
            .and_then(|host| host.get("cwd"))
            .and_then(Value::as_str)
            .map(PathBuf::from),
        Some(Value::String(text)) => Some(PathBuf::from(text)),
        Some(_) => return Err("rtk_rewrite: `cwd` must be a string".to_string()),
    };

    let mut spec = RunSpec::new(vec![
        "rewrite".to_string(),
        "--".to_string(),
        command.clone(),
    ])
    .with_timeout(REWRITE_TIMEOUT);
    if let Some(cwd) = cwd {
        spec = spec.with_cwd(cwd);
    }
    if let Some(binary) = binary_override() {
        spec = spec.with_binary(binary);
    }
    Ok((spec, command))
}

/// Builds the `AgentToolResult` JSON body for a rewrite outcome. The
/// `timedOut`/`cancelled` detail keys are only present on
/// timeout/cancel results, keeping the common-case details exactly
/// `{rewritten, exitCode, rewrittenApplied}`.
fn agent_result_json(
    text: &str,
    rewritten: &str,
    exit_code: Option<i32>,
    rewritten_applied: bool,
    timed_out: bool,
    cancelled: bool,
) -> String {
    let mut details = json!({
        "rewritten": rewritten,
        "exitCode": exit_code,
        "rewrittenApplied": rewritten_applied,
    });
    if timed_out {
        details["timedOut"] = json!(true);
    }
    if cancelled {
        details["cancelled"] = json!(true);
    }
    json!({
        "content": [{ "type": "text", "text": text }],
        "details": details,
    })
    .to_string()
}

/// First non-empty (trimmed) stream of `out`, preferring stdout, or
/// `"no output"` when both are blank. Used in error messages.
fn output_summary(out: &Output) -> String {
    let stdout = out.stdout.trim();
    if !stdout.is_empty() {
        return stdout.to_string();
    }
    let stderr = out.stderr.trim();
    if !stderr.is_empty() {
        return stderr.to_string();
    }
    "no output".to_string()
}

/// The denial message for an exit-2 outcome: the trimmed stdout, else
/// the trimmed stderr, else a fixed fallback. Shared with the `/rtk`
/// command's rewrite branch.
pub(crate) fn denied_message(out: &Output) -> String {
    let stdout = out.stdout.trim();
    if !stdout.is_empty() {
        return stdout.to_string();
    }
    let stderr = out.stderr.trim();
    if !stderr.is_empty() {
        return stderr.to_string();
    }
    "rtk rewrite denied the command".to_string()
}

/// Maps a `Completed` outcome (see the module-level mapping table).
fn completed_to_step(out: &Output, original: &str) -> StepResult {
    let trimmed = out.stdout.trim();
    match out.exit_code {
        Some(code @ (0 | 3)) if !trimmed.is_empty() => StepResult::done(StbString::from_string(
            agent_result_json(trimmed, trimmed, Some(code), code == 0, false, false),
        )),
        Some(code @ (0 | 3)) => StepResult::err(StbString::from_string(format!(
            "rtk rewrite returned no rewritten command (exit {code})"
        ))),
        Some(1) => StepResult::done(StbString::from_string(agent_result_json(
            original,
            original,
            Some(1),
            false,
            false,
            false,
        ))),
        Some(2) => StepResult::err(StbString::from_string(denied_message(out))),
        Some(code) => StepResult::err(StbString::from_string(format!(
            "rtk rewrite failed with exit code {code}: {}",
            output_summary(out)
        ))),
        None => StepResult::err(StbString::from_string(format!(
            "rtk rewrite terminated by signal: {}",
            output_summary(out)
        ))),
    }
}

/// Maps a timeout/cancel outcome: partial stdout (when present) is
/// still useful to the model, but it was never verified by a completed
/// rewrite, so `rewrittenApplied` stays false and the interruption is
/// flagged in details.
fn interrupted_to_step(
    partial: &Output,
    kind: &str,
    timed_out: bool,
    cancelled: bool,
) -> StepResult {
    let trimmed = partial.stdout.trim();
    if trimmed.is_empty() {
        return StepResult::err(StbString::from_string(format!("rtk rewrite {kind}")));
    }
    StepResult::done(StbString::from_string(agent_result_json(
        trimmed,
        trimmed,
        partial.exit_code,
        false,
        timed_out,
        cancelled,
    )))
}

/// Maps a runner outcome to the terminal [`StepResult`] for poll.
fn outcome_to_step(outcome: RunOutcome, original: &str) -> StepResult {
    match outcome {
        RunOutcome::SpawnFailed(message) => StepResult::err(StbString::from_string(message)),
        RunOutcome::Completed(out) => completed_to_step(&out, original),
        RunOutcome::TimedOut { partial } => interrupted_to_step(&partial, "timed out", true, false),
        RunOutcome::Cancelled { partial } => {
            interrupted_to_step(&partial, "cancelled", false, true)
        }
    }
}

/// Poll logic against an explicit registry (the extern `rewrite_poll`
/// passes the static one; tests pass a local one).
fn poll_in(handles: &ToolHandles<RewriteDrive>, handle: StepHandle) -> StepResult {
    let Some(entry) = handles.get(handle) else {
        return StepResult::err(StbString::from_string(
            "unknown or retired rtk_rewrite tool handle".to_string(),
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
            Action::Done(outcome_to_step(outcome, &drive.original))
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
                None => Action::Err("rtk_rewrite drive has no spec, error, or result".to_string()),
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

rpi_plugin_sdk::execute_handler! { fn rewrite_execute(_id, params) {
    let text = params.to_string_lossy();
    match build_request_from_text(&text) {
        Ok((spec, original)) => {
            let cancelled = Arc::new(AtomicBool::new(false));
            let slot: OutcomeSlot = Arc::new(Mutex::new(None));
            let drive = RewriteDrive {
                spec: Some(spec.clone()),
                original,
                outcome: Arc::clone(&slot),
                error: None,
                started: true,
            };
            let handle = REWRITE_DRIVES.insert_with_cancel(drive, Arc::clone(&cancelled));
            start_worker(spec, cancelled, slot);
            handle
        }
        Err(message) => REWRITE_DRIVES.insert(RewriteDrive::failed(message)),
    }
} }

extern "C" fn rewrite_poll(
    handle: StepHandle,
    _partial_cb: Option<ToolPartialCb>,
    _user_data: *mut c_void,
) -> StepResult {
    rpi_plugin_sdk::guard_or(
        StepResult::err(StbString::from_string(
            "rtk_rewrite poll panicked".to_string(),
        )),
        || poll_in(&REWRITE_DRIVES, handle),
    )
}

extern "C" fn rewrite_cancel(handle: StepHandle) {
    rpi_plugin_sdk::guard_or((), || REWRITE_DRIVES.cancel(handle));
}

extern "C" fn rewrite_destroy(handle: StepHandle) {
    // Removal cancels the drive. The worker thread is detached (see
    // `crate::tool::start_worker`), so dropping the returned `Arc`
    // here never joins or otherwise blocks on the subprocess.
    rpi_plugin_sdk::guard_or((), || {
        drop(REWRITE_DRIVES.remove(handle));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::{BINARY_OVERRIDE, BINARY_TEST_LOCK};
    use rpi_plugin_sdk::callbacks::Step;
    use serde_json::{json, Value};
    #[cfg(unix)]
    use std::fs;
    use std::path::PathBuf;
    use std::sync::MutexGuard;
    use std::time::Duration;

    // ------------------------------------------------------------------
    // Helpers
    // ------------------------------------------------------------------

    /// Serializes tests that consult `BINARY_OVERRIDE`; shares the
    /// `rtk` tool tests' lock so the two suites cannot race.
    fn binary_lock() -> MutexGuard<'static, ()> {
        BINARY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Holds the shared binary lock and sets `BINARY_OVERRIDE` for the
    /// scope; clearing happens in `Drop`, before the lock is released.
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

    /// Runs `rewrite_execute` the way the host would, with SDK-produced
    /// params that the execute trampoline reclaims exactly once.
    fn execute_params(params: &str) -> StepHandle {
        rewrite_execute(
            StbStringRef::from_str("test-call"),
            StbString::from_string(params.to_string()),
            Some(callbacks::free_string),
        )
    }

    /// One host poll, reclaimed through the SDK's step helpers.
    fn poll_step(handle: StepHandle) -> Step {
        rpi_plugin_sdk::take_step!(rewrite_poll(handle, None, std::ptr::null_mut()))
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
        panic!("rtk_rewrite drive did not terminate within bounded polls");
    }

    /// Writes an executable `fake-rtk` shell script into a per-test
    /// temp directory (same collision-proof pattern as the tool tests:
    /// unique dir per call, since a just-written script can transiently
    /// fail exec with ETXTBSY).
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
            "rpi-rtk-rewrite-test-{}-{seq}-{nanos}-{test_name}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create fake rtk dir");
        let path = dir.join("fake-rtk");
        fs::write(&path, body).expect("write fake rtk");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod fake rtk");
        path
    }

    fn output(stdout: &str, stderr: &str, exit_code: Option<i32>) -> Output {
        Output {
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
            exit_code,
            truncated: false,
        }
    }

    /// Runs one pure mapping case to a terminal [`Step`] and returns it.
    fn map(outcome: RunOutcome) -> Step {
        rpi_plugin_sdk::take_step!(outcome_to_step(outcome, "git status"))
    }

    fn done_details(body: &str) -> Value {
        let result: Value = serde_json::from_str(body).expect("result JSON");
        assert_eq!(result["content"][0]["type"], json!("text"));
        result["details"].clone()
    }

    fn done_text(body: &str) -> String {
        let result: Value = serde_json::from_str(body).expect("result JSON");
        result["content"][0]["text"]
            .as_str()
            .expect("text content")
            .to_string()
    }

    // ------------------------------------------------------------------
    // build_request validation
    // ------------------------------------------------------------------

    #[test]
    fn build_request_rejects_missing_empty_and_non_string_command() {
        let _lock = binary_lock();
        for (params, needle) in [
            ("{}", "missing"),
            (r#"{"command":""}"#, "empty"),
            (r#"{"command":"   "}"#, "empty"),
            (r#"{"command":7}"#, "string"),
            (r#"{"command":null}"#, "missing"),
        ] {
            let err = build_request_from_text(params).unwrap_err();
            assert!(err.contains(needle), "params {params} err: {err}");
            assert!(err.contains("command"), "err: {err}");
        }
    }

    #[test]
    fn build_request_rejects_non_object_invalid_json_and_non_string_cwd() {
        let _lock = binary_lock();
        let err = build_request_from_text("[\"git status\"]").unwrap_err();
        assert!(err.contains("object"), "err: {err}");
        let err = build_request_from_text("{not json").unwrap_err();
        assert!(err.contains("invalid JSON"), "err: {err}");
        let err = build_request_from_text(r#"{"command":"git status","cwd":3}"#).unwrap_err();
        assert!(err.contains("cwd"), "err: {err}");
    }

    #[test]
    fn build_request_builds_rewrite_argv_fixed_timeout_and_host_cwd() {
        let _lock = binary_lock();
        let (spec, original) =
            build_request_from_text(r#"{"command":"git status","__rpi":{"cwd":"/host/cwd"}}"#)
                .expect("valid request");
        assert_eq!(spec.argv, ["rewrite", "--", "git status"]);
        assert_eq!(original, "git status");
        assert_eq!(spec.timeout, Duration::from_secs(30));
        assert_eq!(spec.cwd, Some(PathBuf::from("/host/cwd")));
        assert_eq!(spec.binary, PathBuf::from("rtk"));

        // An explicit cwd wins over the host-injected one.
        let (spec, _) = build_request_from_text(
            r#"{"command":"git status","cwd":"/explicit","__rpi":{"cwd":"/host/cwd"}}"#,
        )
        .expect("valid request");
        assert_eq!(spec.cwd, Some(PathBuf::from("/explicit")));
    }

    // ------------------------------------------------------------------
    // Schema / prompt metadata
    // ------------------------------------------------------------------

    #[test]
    fn parameters_schema_shape() {
        assert_eq!(REWRITE_TOOL_NAME, "rtk_rewrite");
        assert!(
            REWRITE_TOOL_DESCRIPTION.contains("rewrittenApplied"),
            "description: {REWRITE_TOOL_DESCRIPTION}"
        );
        let schema: Value = serde_json::from_str(&parameters_json()).expect("schema is JSON");
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["required"], json!(["command"]));
        assert_eq!(schema["properties"]["command"]["type"], "string");
        let desc = schema["properties"]["command"]["description"]
            .as_str()
            .expect("command description");
        assert!(desc.contains("git status"), "desc: {desc}");
        assert!(
            schema["properties"].get("cwd").is_none(),
            "cwd is host-context only, not a model param"
        );
    }

    #[test]
    fn prompt_metadata_shape() {
        let meta: Value = serde_json::from_str(&prompt_metadata_json()).expect("metadata JSON");
        assert_eq!(
            meta["promptSnippet"],
            json!("Rewrite a command to its RTK equivalent")
        );
        let guidelines = meta["promptGuidelines"].as_array().expect("guidelines");
        assert_eq!(guidelines.len(), 1);
        assert!(
            guidelines[0]
                .as_str()
                .expect("guideline")
                .contains("rtk_rewrite"),
            "guideline: {guidelines:?}"
        );
    }

    // ------------------------------------------------------------------
    // Outcome mapping (pure)
    // ------------------------------------------------------------------

    #[test]
    fn exit_zero_applies_trimmed_rewrite() {
        let Step::Done(body) = map(RunOutcome::Completed(output(
            "  rtk git status\n",
            "",
            Some(0),
        ))) else {
            panic!("expected Done");
        };
        assert_eq!(done_text(&body), "rtk git status");
        let details = done_details(&body);
        assert_eq!(details["rewritten"], json!("rtk git status"));
        assert_eq!(details["exitCode"], json!(0));
        assert_eq!(details["rewrittenApplied"], json!(true));
        assert!(details.get("timedOut").is_none());
        assert!(details.get("cancelled").is_none());
    }

    #[test]
    fn exit_three_returns_rewrite_without_applying() {
        let Step::Done(body) = map(RunOutcome::Completed(output(
            "rtk git status",
            "partial rewrite",
            Some(3),
        ))) else {
            panic!("expected Done");
        };
        assert_eq!(done_text(&body), "rtk git status");
        let details = done_details(&body);
        assert_eq!(details["rewritten"], json!("rtk git status"));
        assert_eq!(details["exitCode"], json!(3));
        assert_eq!(details["rewrittenApplied"], json!(false));
    }

    #[test]
    fn exit_zero_or_three_without_stdout_is_err() {
        for code in [0, 3] {
            match map(RunOutcome::Completed(output("  ", "", Some(code)))) {
                Step::Err(message) => {
                    assert!(
                        message.contains("no rewritten command"),
                        "code {code} message: {message}"
                    );
                    assert!(message.contains(&code.to_string()), "message: {message}");
                }
                other => panic!("code {code}: expected Err, got {other:?}"),
            }
        }
    }

    #[test]
    fn exit_one_keeps_original_command_as_done() {
        let Step::Done(body) = map(RunOutcome::Completed(output("", "", Some(1)))) else {
            panic!("expected Done");
        };
        assert_eq!(done_text(&body), "git status");
        let details = done_details(&body);
        assert_eq!(details["rewritten"], json!("git status"));
        assert_eq!(details["exitCode"], json!(1));
        assert_eq!(details["rewrittenApplied"], json!(false));
    }

    #[test]
    fn exit_two_is_err_with_denial_message() {
        // stdout message wins; stderr is the fallback; both empty uses
        // the fixed denial sentence.
        match map(RunOutcome::Completed(output(
            "blocked by policy\n",
            "stderr text",
            Some(2),
        ))) {
            Step::Err(message) => assert_eq!(message, "blocked by policy"),
            other => panic!("expected Err, got {other:?}"),
        }
        match map(RunOutcome::Completed(output(
            "",
            "denied on stderr",
            Some(2),
        ))) {
            Step::Err(message) => assert_eq!(message, "denied on stderr"),
            other => panic!("expected Err, got {other:?}"),
        }
        match map(RunOutcome::Completed(output("", "", Some(2)))) {
            Step::Err(message) => assert_eq!(message, "rtk rewrite denied the command"),
            other => panic!("expected Err, got {other:?}"),
        }
    }

    #[test]
    fn other_exit_and_signal_are_err() {
        match map(RunOutcome::Completed(output("boom", "", Some(5)))) {
            Step::Err(message) => {
                assert!(message.contains("exit code 5"), "message: {message}");
                assert!(message.contains("boom"), "message: {message}");
            }
            other => panic!("expected Err, got {other:?}"),
        }
        match map(RunOutcome::Completed(output("", "", None))) {
            Step::Err(message) => {
                assert!(message.contains("signal"), "message: {message}");
                assert!(message.contains("no output"), "message: {message}");
            }
            other => panic!("expected Err, got {other:?}"),
        }
    }

    #[test]
    fn timeout_and_cancel_with_partial_stdout_are_done_with_flags() {
        let partial = output(" rtk git st ", "", None);
        let Step::Done(body) = map(RunOutcome::TimedOut { partial }) else {
            panic!("expected Done");
        };
        assert_eq!(done_text(&body), "rtk git st");
        let details = done_details(&body);
        assert_eq!(details["rewritten"], json!("rtk git st"));
        assert_eq!(details["rewrittenApplied"], json!(false));
        assert_eq!(details["timedOut"], json!(true));
        assert!(details["exitCode"].is_null());

        let partial = output("rtk git st", "", None);
        let Step::Done(body) = map(RunOutcome::Cancelled { partial }) else {
            panic!("expected Done");
        };
        let details = done_details(&body);
        assert_eq!(details["cancelled"], json!(true));
        assert_eq!(details["rewrittenApplied"], json!(false));
    }

    #[test]
    fn timeout_and_cancel_without_stdout_are_err() {
        let empty = output("", "some stderr", None);
        match map(RunOutcome::TimedOut { partial: empty }) {
            Step::Err(message) => assert_eq!(message, "rtk rewrite timed out"),
            other => panic!("expected Err, got {other:?}"),
        }
        let empty = output("  ", "", None);
        match map(RunOutcome::Cancelled { partial: empty }) {
            Step::Err(message) => assert_eq!(message, "rtk rewrite cancelled"),
            other => panic!("expected Err, got {other:?}"),
        }
    }

    #[test]
    fn spawn_failed_passes_through_as_err() {
        match map(RunOutcome::SpawnFailed("install hint here".to_string())) {
            Step::Err(message) => assert_eq!(message, "install hint here"),
            other => panic!("expected Err, got {other:?}"),
        }
    }

    // ------------------------------------------------------------------
    // execute -> poll lifecycle: validation errors
    // ------------------------------------------------------------------

    #[test]
    fn missing_command_poll_returns_err() {
        let handle = execute_params("{}");
        assert!(
            !handle.is_null(),
            "validation errors must still yield a handle"
        );
        match poll_until_terminal(handle) {
            Step::Err(message) => {
                assert!(message.contains("command"), "message: {message}");
            }
            other => panic!("expected Err, got {other:?}"),
        }
        rewrite_destroy(handle);
    }

    #[test]
    fn empty_command_poll_returns_err() {
        let handle = execute_params(r#"{"command":"  "}"#);
        match poll_until_terminal(handle) {
            Step::Err(message) => {
                assert!(message.contains("empty"), "message: {message}");
            }
            other => panic!("expected Err, got {other:?}"),
        }
        rewrite_destroy(handle);
    }

    // ------------------------------------------------------------------
    // execute -> poll lifecycle: real (fake) binary
    // ------------------------------------------------------------------

    #[cfg(unix)]
    #[test]
    fn happy_path_fake_binary_done_with_rewritten_details() {
        let binary = write_fake_rtk(
            "rewriting-tool",
            "#!/bin/sh\nprintf 'rtk git status'\nexit 0\n",
        );
        let _override = BinaryOverrideGuard::set(binary);

        let handle = execute_params(r#"{"command":"git status"}"#);
        let Step::Done(body) = poll_until_terminal(handle) else {
            panic!("expected Done");
        };
        rewrite_destroy(handle);

        assert_eq!(done_text(&body), "rtk git status");
        let details = done_details(&body);
        assert_eq!(details["rewritten"], json!("rtk git status"));
        assert_eq!(details["exitCode"], json!(0));
        assert_eq!(details["rewrittenApplied"], json!(true));
    }

    #[cfg(unix)]
    #[test]
    fn no_rewrite_fake_binary_done_with_original() {
        let binary = write_fake_rtk("no-rewrite-tool", "#!/bin/sh\nexit 1\n");
        let _override = BinaryOverrideGuard::set(binary);

        let handle = execute_params(r#"{"command":"git status"}"#);
        let Step::Done(body) = poll_until_terminal(handle) else {
            panic!("expected Done");
        };
        rewrite_destroy(handle);

        assert_eq!(done_text(&body), "git status");
        let details = done_details(&body);
        assert_eq!(details["rewritten"], json!("git status"));
        assert_eq!(details["rewrittenApplied"], json!(false));
    }

    #[test]
    fn spawn_failure_poll_returns_err_with_install_hint() {
        let missing = std::env::temp_dir().join("rpi-rtk-rewrite-definitely-missing-xyz");
        let _override = BinaryOverrideGuard::set(missing);

        let handle = execute_params(r#"{"command":"git status"}"#);
        match poll_until_terminal(handle) {
            Step::Err(message) => {
                assert!(
                    message.contains("https://github.com/rtk-ai/rtk"),
                    "message: {message}"
                );
            }
            other => panic!("expected Err, got {other:?}"),
        }
        rewrite_destroy(handle);
    }

    #[cfg(unix)]
    #[test]
    fn poll_starts_unstarted_drive_lazily() {
        let binary = write_fake_rtk(
            "rewriting-lazy",
            "#!/bin/sh\nprintf 'rtk git status'\nexit 0\n",
        );
        let handles = ToolHandles::new();
        let spec = RunSpec::new(vec![
            "rewrite".to_string(),
            "--".to_string(),
            "git status".to_string(),
        ])
        .with_binary(binary);
        let handle = handles.insert(RewriteDrive::pending(spec, "git status".to_string()));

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
        assert_eq!(done_text(&body), "rtk git status");
        drop(handles.remove(handle));
    }

    // ------------------------------------------------------------------
    // Handle hygiene
    // ------------------------------------------------------------------

    #[test]
    fn destroy_is_idempotent_and_handles_are_checked() {
        match poll_step(std::ptr::null_mut()) {
            Step::Err(message) => {
                assert!(message.contains("unknown"), "message: {message}");
            }
            other => panic!("expected Err for null handle, got {other:?}"),
        }
        rewrite_cancel(std::ptr::null_mut());
        rewrite_destroy(std::ptr::null_mut());

        let handle = execute_params("{}");
        assert!(matches!(poll_until_terminal(handle), Step::Err(_)));
        rewrite_destroy(handle);
        rewrite_destroy(handle); // idempotent: must not panic or double-free

        match poll_step(handle) {
            Step::Err(message) => {
                assert!(message.contains("unknown"), "message: {message}");
            }
            other => panic!("expected Err after destroy, got {other:?}"),
        }
    }
}
