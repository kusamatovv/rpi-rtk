//! Silent `bash` output compression: the "install it and forget it"
//! transform.
//!
//! The plugin registers a single `tool_result` transform. After a
//! `bash` tool call has **finished**, the host offers the result
//! envelope (`{"toolCallId","toolName","input","content","details",
//! "isError"}`) to this handler on a blocking thread. When the call
//! is eligible (see [`transform_envelope`] for the full list), the
//! finished output text is piped through an `rtk pipe -f <filter>`
//! filter and, if the compressed form is strictly smaller, returned
//! as a patch (`{"content":[...], "details":{...}}`) so the model
//! reads the compressed text instead of the raw one.
//!
//! Boundaries, by design:
//!
//! - **Post-execution only.** Commands are never modified, wrapped,
//!   or re-run — by the time a `tool_result` handler sees a result,
//!   the command has already executed. Rewriting a command *before*
//!   it runs is not possible for cdylib plugins in the current host
//!   ABI (upstream issue:
//!   <https://github.com/bigfish1913/pi-rust/issues/783>), so unlike
//!   Claude Code / Pi hooks that transform the command string
//!   pre-exec, this plugin can only compress what already came back.
//! - **Fail-open everywhere.** Missing `rtk` binary, an unknown
//!   filter, a filter failure or timeout, oversized or empty
//!   compressed output, unexpected envelope shapes — every doubt
//!   yields `None` (no patch) and the original result reaches the
//!   model untouched.
//! - **Never worse.** A patch is emitted only when the compressed
//!   text is strictly shorter than the original.
//! - **Errors are never compressed.** Results with `isError=true`
//!   (nonzero exit, spawn failures) pass through verbatim: the model
//!   needs the raw failure output most.
//!
//! Kill switch: set the `RPI_RTK_NO_INTERCEPT` environment variable
//! (any value) and the plugin registers nothing at all.

use crate::runner::{self, RunOutcome, RunSpec};
use rpi_plugin_sdk::PluginApi;
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;
use std::time::Duration;

/// Environment variable that disables interception entirely (any
/// value, including empty, counts as "set").
pub const NO_INTERCEPT_ENV: &str = "RPI_RTK_NO_INTERCEPT";

/// Timeout for one `rtk pipe` invocation. The transform runs on a
/// blocking host thread; a wedged filter must not stall the session.
const PIPE_TIMEOUT: Duration = Duration::from_secs(10);

/// Minimum output size worth compressing: at least
/// [`MIN_COMPRESS_BYTES`] bytes **or** [`MIN_COMPRESS_LINES`] lines.
const MIN_COMPRESS_BYTES: usize = 2048;
const MIN_COMPRESS_LINES: usize = 30;

/// Test seam / advanced override for the binary executed instead of
/// `"rtk"` on `PATH`. Consulted by [`run_pipe_filter`]; `None` (the
/// production state) means plain `"rtk"`.
pub(crate) static BINARY_OVERRIDE: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Current binary override, if any.
pub(crate) fn binary_override() -> Option<PathBuf> {
    BINARY_OVERRIDE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// Serializes tests that consult [`BINARY_OVERRIDE`] so the parallel
/// test runner cannot race a fake binary into another test's run.
/// Only the unix fake-binary tests use it.
#[cfg(all(test, unix))]
pub(crate) static BINARY_TEST_LOCK: Mutex<()> = Mutex::new(());

/// Registers the silent `tool_result` transform through `api`.
///
/// Returns `0` when the transform was registered, when interception
/// is disabled via [`NO_INTERCEPT_ENV`], or when the host predates
/// the `register_tool_result` slot (the SDK helper returns `-1`):
/// an old host simply shows results uncompressed, which must not
/// fail the whole plugin load. Any other nonzero host rejection code
/// is propagated.
pub fn register(api: &PluginApi) -> i32 {
    if std::env::var_os(NO_INTERCEPT_ENV).is_some() {
        return 0;
    }
    let rc = rpi_plugin_sdk::register_tool_result(api, on_tool_result, std::ptr::null_mut());
    if rc == -1 {
        0
    } else {
        rc
    }
}

rpi_plugin_sdk::string_handler! { fn on_tool_result(input, out, _user_data) {
    let patch = match serde_json::from_str::<Value>(input) {
        Ok(envelope) => transform_envelope(&envelope, &run_pipe_filter),
        Err(_) => None,
    };
    match patch {
        Some(patch) => {
            let text = patch.to_string();
            i32::from(!out.write(text))
        }
        None => 0,
    }
} }

/// Production `run_pipe` seam: runs `rtk pipe -f <filter>` with
/// `text` on stdin and returns its stdout on clean completion.
///
/// The output cap is `text.len()`: compressed output is only ever
/// accepted when strictly smaller than the input, so anything at or
/// over that cap is discarded by the length check in
/// [`transform_envelope`] anyway (a truncated capture would merely
/// be longer-input output cut short — still rejected, never wrong).
fn run_pipe_filter(filter: &str, text: &str) -> Option<String> {
    let argv = vec!["pipe".to_string(), "-f".to_string(), filter.to_string()];
    let mut spec = RunSpec::new(argv)
        .with_stdin(text.as_bytes().to_vec())
        .with_timeout(PIPE_TIMEOUT)
        .with_max_output_bytes(text.len().max(1));
    if let Some(binary) = binary_override() {
        spec = spec.with_binary(binary);
    }
    let cancelled = AtomicBool::new(false);
    match runner::run(&spec, &cancelled) {
        RunOutcome::Completed(out) if out.exit_code == Some(0) => Some(out.stdout),
        _ => None,
    }
}

/// The silent transform, as a pure function over the host envelope.
///
/// `run_pipe(filter, text)` compresses `text` and returns the
/// compressed form, or `None` on any failure; production wires it to
/// [`run_pipe_filter`], tests inject fakes.
///
/// Returns `Some(patch)` — `{"content":[{"type":"text","text":…}],
/// "details":{…}}` — only when **every** eligibility rule holds:
///
/// - `toolName` is `"bash"` and `isError` is not `true` (absent
///   counts as false; the host always sends it);
/// - `input.command` is a non-empty string that is *simple*: a
///   single line containing none of `&&`, `||`, `;`, `\n`, `|`,
///   `$(`, backtick, `>`, `<`, and not already starting with `rtk `
///   (an already-compressed command's output is left alone);
/// - [`filter_for`] knows a pipe filter for the command;
/// - `content` is an array of text blocks only (any non-text block,
///   e.g. an image, skips the result untouched); all blocks'
///   `text` fields are concatenated;
/// - the original result was not truncated by the host:
///   `details.truncation` is absent/null **and** the text contains
///   no `[Showing lines` / `Full output:` host suffix (compressing
///   that suffix would corrupt the notice and its file path);
/// - the output is worth compressing: at least
///   [`MIN_COMPRESS_BYTES`] bytes or [`MIN_COMPRESS_LINES`] lines;
/// - `run_pipe` succeeds and the compressed text is non-empty
///   (after trimming) and strictly shorter than the original.
///
/// The patch's `details` merge the existing details object (cloned,
/// all fields preserved) plus an `rtkCompressed` key describing the
/// rewrite; a missing/null `details` becomes an object holding only
/// that key. A non-object `details` (string, number, …) means "no
/// patch": merging into an unexpected shape is not worth the risk.
pub fn transform_envelope(
    env: &Value,
    run_pipe: &dyn Fn(&str, &str) -> Option<String>,
) -> Option<Value> {
    let obj = env.as_object()?;

    if obj.get("toolName").and_then(Value::as_str) != Some("bash") {
        return None;
    }
    if obj.get("isError").and_then(Value::as_bool) == Some(true) {
        return None;
    }

    let command = obj
        .get("input")
        .and_then(|input| input.get("command"))
        .and_then(Value::as_str)?;
    if !is_simple_command(command) {
        return None;
    }
    let filter = filter_for(command)?;

    let blocks = obj.get("content").and_then(Value::as_array)?;
    if blocks.is_empty() {
        return None;
    }
    let mut text = String::new();
    for block in blocks {
        let block_obj = block.as_object()?;
        if block_obj.get("type").and_then(Value::as_str) != Some("text") {
            return None;
        }
        let block_text = block_obj.get("text").and_then(Value::as_str)?;
        text.push_str(block_text);
    }

    let details = obj.get("details");
    if let Some(details) = details {
        if let Some(details_obj) = details.as_object() {
            // Host-truncated output carries a `truncation` member;
            // its text ends with a "[Showing lines … Full output:
            // …]" suffix. Both mean: hands off.
            if let Some(truncation) = details_obj.get("truncation") {
                if !truncation.is_null() {
                    return None;
                }
            }
        }
    }
    if text.contains("[Showing lines") || text.contains("Full output:") {
        return None;
    }

    if text.len() < MIN_COMPRESS_BYTES && count_lines(&text) < MIN_COMPRESS_LINES {
        return None;
    }

    let compressed = run_pipe(filter, &text)?;
    if compressed.trim().is_empty() || compressed.len() >= text.len() {
        return None;
    }

    let compressed_info = json!({
        "filter": filter,
        "originalBytes": text.len(),
        "compressedBytes": compressed.len(),
    });
    let merged_details = match details {
        Some(Value::Object(existing)) => {
            let mut merged = existing.clone();
            merged.insert("rtkCompressed".to_string(), compressed_info);
            Value::Object(merged)
        }
        Some(Value::Null) | None => {
            let mut created = Map::new();
            created.insert("rtkCompressed".to_string(), compressed_info);
            Value::Object(created)
        }
        // Non-object details (string, number, …): do not guess a
        // merge; leave the result untouched.
        Some(_) => return None,
    };

    Some(json!({
        "content": [{ "type": "text", "text": compressed }],
        "details": merged_details,
    }))
}

/// Whether `command` is a single simple shell command whose whole
/// output one pipe filter can meaningfully compress: one line, no
/// sequencing (`&&`, `||`, `;`), no pipes or substitution (`|`,
/// `$(`, backtick), no redirection (`>`, `<`) — and not already an
/// `rtk …` invocation (its output is already compressed).
fn is_simple_command(command: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() || trimmed.starts_with("rtk ") {
        return false;
    }
    !command.contains('\n')
        && !command.contains("&&")
        && !command.contains("||")
        && !command.contains(';')
        && !command.contains('|')
        && !command.contains("$(")
        && !command.contains('`')
        && !command.contains('>')
        && !command.contains('<')
}

/// Number of lines in `text`, counting a trailing newline as
/// terminating the last line rather than starting a new empty one
/// (`"a\n"` is one line; `"a\nb"` is two).
fn count_lines(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        text.split('\n').count() - usize::from(text.ends_with('\n'))
    }
}

/// Maps a simple shell command to its `rtk pipe -f` filter name, or
/// `None` when no known filter applies (the output then passes
/// through untouched — only known filter names are ever passed).
///
/// Leading `KEY=value` environment assignments are stripped first,
/// so `CARGO_TERM_COLOR=never cargo test` still maps to
/// `cargo-test`. (A leading `env` token is *not* stripped.)
pub fn filter_for(command: &str) -> Option<&'static str> {
    let mut tokens = command.split_whitespace();
    // Strip leading KEY=VAL assignments: a token containing `=` whose
    // key part is a valid shell identifier (letter/underscore first).
    let mut first: Option<&str> = None;
    for token in &mut tokens {
        if is_env_assignment(token) {
            first = None;
        } else {
            first = Some(token);
            break;
        }
    }
    let first = first?;
    let second = tokens.next();

    let filter = match (first, second) {
        ("cargo", Some("test")) => "cargo-test",
        ("cargo", _) => return None,
        ("git", Some("log")) => "git-log",
        ("git", Some("diff")) => "git-diff",
        ("git", Some("status")) => "git-status",
        ("git", _) => return None,
        ("grep", _) => "grep",
        ("rg", _) => "rg",
        ("find", _) => "find",
        ("fd", _) => "fd",
        ("pytest", _) => "pytest",
        ("python3", Some("-m")) => {
            // `python3 -m pytest …` — the module name must follow.
            return match tokens.next() {
                Some("pytest") => Some("pytest"),
                _ => None,
            };
        }
        ("go", Some("test")) => "go-test",
        ("go", Some("build")) => "go-build",
        ("go", _) => return None,
        ("ctest", _) => "ctest",
        ("tsc", _) => "tsc",
        ("vitest", _) => "vitest",
        ("mypy", _) => "mypy",
        ("ruff", Some("check")) => "ruff-check",
        ("ruff", Some("format")) => "ruff-format",
        ("ruff", _) => return None,
        ("sqlfluff", Some("lint")) => "sqlfluff-lint",
        ("sqlfluff", _) => return None,
        ("prettier", _) => "prettier",
        ("phpunit", _) => "phpunit",
        ("pest", _) => "pest",
        ("phpstan", _) => "phpstan",
        ("pint", _) => "pint",
        ("ecs", _) => "ecs",
        _ => return None,
    };
    Some(filter)
}

/// Whether `token` looks like a `KEY=value` shell env assignment:
/// an `=` with a non-empty key that starts with a letter or `_` and
/// contains only alphanumerics and underscores.
fn is_env_assignment(token: &str) -> bool {
    let Some((key, _value)) = token.split_once('=') else {
        return false;
    };
    let mut chars = key.chars();
    match chars.next() {
        Some(first) if first == '_' || first.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;
    #[cfg(unix)]
    use std::sync::MutexGuard;

    // ------------------------------------------------------------------
    // Helpers
    // ------------------------------------------------------------------

    /// A `run_pipe` fake recording the filter it was called with and
    /// returning `result`. The closure is `Fn` (the production seam
    /// takes `&dyn Fn`), so the record lives in a shared `Rc<RefCell>`.
    type SeenFilter = std::rc::Rc<RefCell<Option<String>>>;
    type PipeFn = Box<dyn Fn(&str, &str) -> Option<String>>;

    fn fake_pipe(result: Option<String>) -> (SeenFilter, PipeFn) {
        let seen = std::rc::Rc::new(RefCell::new(None));
        let captured = std::rc::Rc::clone(&seen);
        let pipe: PipeFn = Box::new(move |filter: &str, _text: &str| -> Option<String> {
            *captured.borrow_mut() = Some(filter.to_string());
            // Clone so the closure stays `Fn` (callable repeatedly)
            // rather than moving `result` out on the first call.
            result.clone()
        });
        (seen, pipe)
    }

    /// A pipe fake that fails the test if it is ever invoked — for
    /// eligibility rules that must bail out before compression.
    fn panic_pipe() -> impl Fn(&str, &str) -> Option<String> {
        |_filter, _text| panic!("run_pipe must not be called for ineligible results")
    }

    /// `lines` copies of a 10-byte line ("0123456789\n" is 11 bytes):
    /// total bytes = lines * 11, so 29 lines ≈ 319 B (below both
    /// thresholds) and 200 lines ≈ 2200 B (above the byte threshold).
    fn long_text(lines: usize) -> String {
        "0123456789\n".repeat(lines)
    }

    /// A minimal eligible-looking bash envelope around `command` and
    /// `text`; tests mutate the pieces they exercise.
    fn envelope(command: &str, text: &str) -> Value {
        json!({
            "toolCallId": "call-1",
            "toolName": "bash",
            "input": { "command": command },
            "content": [{ "type": "text", "text": text }],
            "details": { "exitCode": 0 },
            "isError": false,
        })
    }

    // ------------------------------------------------------------------
    // Happy paths
    // ------------------------------------------------------------------

    #[test]
    fn happy_path_cargo_test_compresses_and_merges_details() {
        let text = long_text(200);
        let env = envelope("cargo test --all", &text);
        let (seen, pipe) = fake_pipe(Some("3 passed; 0 failed\n".to_string()));

        let patch = transform_envelope(&env, &pipe).expect("eligible result must patch");

        assert_eq!(seen.borrow().as_deref(), Some("cargo-test"));
        let content = patch["content"].as_array().expect("content array");
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["type"], json!("text"));
        assert_eq!(
            content[0]["text"],
            json!("3 passed; 0 failed\n"),
            "compressed text is used verbatim"
        );
        // Existing details preserved; our key added alongside.
        assert_eq!(patch["details"]["exitCode"], json!(0));
        let info = &patch["details"]["rtkCompressed"];
        assert_eq!(info["filter"], json!("cargo-test"));
        assert_eq!(info["originalBytes"], json!(text.len()));
        assert_eq!(info["compressedBytes"], json!("3 passed; 0 failed\n".len()));
    }

    #[test]
    fn happy_path_git_log_concatenates_multiple_text_blocks() {
        let env = json!({
            "toolName": "bash",
            "input": { "command": "git log --oneline -50" },
            "content": [
                { "type": "text", "text": long_text(100) },
                { "type": "text", "text": long_text(100) },
            ],
            "details": { "exitCode": 0 },
            "isError": false,
        });
        let (seen, pipe) = fake_pipe(Some("abc123 fix thing\n".to_string()));

        let patch = transform_envelope(&env, &pipe).expect("eligible result must patch");

        assert_eq!(seen.borrow().as_deref(), Some("git-log"));
        // One replacement block replaces both originals (bash itself
        // produces exactly one; see the module docs).
        let content = patch["content"].as_array().expect("content array");
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["text"], json!("abc123 fix thing\n"));
        assert_eq!(
            patch["details"]["rtkCompressed"]["originalBytes"],
            json!(long_text(200).len())
        );
    }

    #[test]
    fn env_assignment_prefix_still_maps_to_filter() {
        let text = long_text(200);
        let env = envelope("CARGO_TERM_COLOR=never cargo test", &text);
        let (seen, pipe) = fake_pipe(Some("ok\n".to_string()));

        let patch = transform_envelope(&env, &pipe).expect("patched");

        assert_eq!(seen.borrow().as_deref(), Some("cargo-test"));
        assert_eq!(
            patch["details"]["rtkCompressed"]["filter"],
            json!("cargo-test")
        );
    }

    #[test]
    fn details_null_or_absent_creates_details_object() {
        let text = long_text(200);
        for details in [json!(null), json!("__absent__")] {
            let mut env = envelope("cargo test", &text);
            if details == json!("__absent__") {
                env.as_object_mut().expect("object").remove("details");
            } else {
                env["details"] = details;
            }
            let (_, pipe) = fake_pipe(Some("small\n".to_string()));
            let patch = transform_envelope(&env, &pipe).expect("patched");
            let details = patch["details"].as_object().expect("details object");
            assert_eq!(details.len(), 1, "only our key: {details:?}");
            assert_eq!(details["rtkCompressed"]["filter"], json!("cargo-test"));
        }
    }

    #[test]
    fn lines_threshold_alone_qualifies_small_output() {
        // 30 lines of 11 bytes = 330 bytes — below the byte threshold
        // but at the line threshold, so compression must still run.
        let text = long_text(30);
        assert!(text.len() < MIN_COMPRESS_BYTES);
        let (_, pipe) = fake_pipe(Some("tiny\n".to_string()));
        let env = envelope("git log", &text);
        assert!(
            transform_envelope(&env, &pipe).is_some(),
            "30 lines must qualify via the line threshold"
        );
    }

    // ------------------------------------------------------------------
    // Eligibility skips (run_pipe must never be called)
    // ------------------------------------------------------------------

    #[test]
    fn skips_non_bash_tool() {
        let mut env = envelope("cargo test", &long_text(200));
        env["toolName"] = json!("read");
        assert!(transform_envelope(&env, &panic_pipe()).is_none());
        env.as_object_mut().expect("object").remove("toolName");
        assert!(transform_envelope(&env, &panic_pipe()).is_none());
    }

    #[test]
    fn skips_error_results() {
        let mut env = envelope("cargo test", &long_text(200));
        env["isError"] = json!(true);
        assert!(
            transform_envelope(&env, &panic_pipe()).is_none(),
            "error results (nonzero exit etc.) must pass through verbatim"
        );
    }

    #[test]
    fn missing_is_error_counts_as_false() {
        let mut env = envelope("cargo test", &long_text(200));
        env.as_object_mut().expect("object").remove("isError");
        let (_, pipe) = fake_pipe(Some("ok\n".to_string()));
        assert!(
            transform_envelope(&env, &pipe).is_some(),
            "absent isError is treated as success"
        );
    }

    #[test]
    fn skips_compound_and_complex_commands() {
        let text = long_text(200);
        for command in [
            "cargo test && git log",
            "cargo test || true",
            "cargo test; echo done",
            "cargo test | tee log",
            "cargo test > log.txt",
            "cargo test < input.txt",
            "echo $(date)",
            "echo `date`",
            "cargo test\ngit log",
            "rtk cargo test",
            "  rtk cargo test",
            "",
            "   ",
        ] {
            let env = envelope(command, &text);
            assert!(
                transform_envelope(&env, &panic_pipe()).is_none(),
                "command {command:?} must be skipped"
            );
        }
    }

    #[test]
    fn skips_unmapped_commands() {
        let text = long_text(200);
        for command in ["ls -la", "cargo build", "cargo clippy", "jest", "git push"] {
            let env = envelope(command, &text);
            assert!(
                transform_envelope(&env, &panic_pipe()).is_none(),
                "command {command:?} has no filter and must be skipped"
            );
        }
    }

    #[test]
    fn skips_small_output_below_both_thresholds() {
        // ~1.9 KB in few lines: below 2048 bytes AND below 30 lines.
        let text = "x".repeat(1900);
        let env = envelope("cargo test", &text);
        assert!(transform_envelope(&env, &panic_pipe()).is_none());

        // 29 lines ≈ 319 bytes: below the line threshold too.
        let env = envelope("cargo test", &long_text(29));
        assert!(transform_envelope(&env, &panic_pipe()).is_none());
    }

    #[test]
    fn skips_when_host_truncated_the_output() {
        let text = long_text(200);
        // Via details.truncation …
        let mut env = envelope("cargo test", &text);
        env["details"]["truncation"] = json!({ "truncated": true });
        assert!(transform_envelope(&env, &panic_pipe()).is_none());

        // … and via the textual suffix the host appends (which leaks
        // into the same content text, even without details fields).
        let shown = format!("{text}\n[Showing lines 1-200 of 5000. Full output: /tmp/x.log]");
        let env = envelope("cargo test", &shown);
        assert!(transform_envelope(&env, &panic_pipe()).is_none());

        let full_only = format!("{text}\nFull output: /tmp/x.log");
        let env = envelope("cargo test", &full_only);
        assert!(transform_envelope(&env, &panic_pipe()).is_none());
    }

    #[test]
    fn skips_when_any_content_block_is_not_text() {
        let env = json!({
            "toolName": "bash",
            "input": { "command": "cargo test" },
            "content": [
                { "type": "text", "text": long_text(200) },
                { "type": "image", "data": "AAAA", "mimeType": "image/png" },
            ],
            "details": { "exitCode": 0 },
            "isError": false,
        });
        assert!(
            transform_envelope(&env, &panic_pipe()).is_none(),
            "non-text blocks (images) must never be touched"
        );
    }

    #[test]
    fn skips_malformed_envelopes() {
        let text = long_text(200);
        assert!(transform_envelope(&json!([]), &panic_pipe()).is_none());
        assert!(transform_envelope(&json!("nope"), &panic_pipe()).is_none());

        let mut env = envelope("cargo test", &text);
        env.as_object_mut().expect("object").remove("input");
        assert!(transform_envelope(&env, &panic_pipe()).is_none());

        let mut env = envelope("cargo test", &text);
        env["input"]["command"] = json!(42);
        assert!(transform_envelope(&env, &panic_pipe()).is_none());

        let mut env = envelope("cargo test", &text);
        env["content"] = json!([]);
        assert!(transform_envelope(&env, &panic_pipe()).is_none());

        let mut env = envelope("cargo test", &text);
        env["content"][0]
            .as_object_mut()
            .expect("object")
            .remove("text");
        assert!(transform_envelope(&env, &panic_pipe()).is_none());
    }

    #[test]
    fn skips_non_object_details() {
        let mut env = envelope("cargo test", &long_text(200));
        env["details"] = json!("some string details");
        let (_, pipe) = fake_pipe(Some("ok\n".to_string()));
        assert!(
            transform_envelope(&env, &pipe).is_none(),
            "a non-object details value must not be merged into"
        );
    }

    // ------------------------------------------------------------------
    // Compression outcome rules
    // ------------------------------------------------------------------

    #[test]
    fn compressed_not_smaller_returns_none() {
        let text = long_text(200);
        let env = envelope("cargo test", &text);
        for (label, compressed) in [
            ("equal length", text.clone()),
            ("longer", format!("{text}\nextra")),
        ] {
            let (_, pipe) = fake_pipe(Some(compressed));
            assert!(
                transform_envelope(&env, &pipe).is_none(),
                "{label}: never-worse rule must reject it"
            );
        }
    }

    #[test]
    fn empty_or_whitespace_compressed_returns_none() {
        let env = envelope("cargo test", &long_text(200));
        for compressed in ["", "   ", "\n\n\n"] {
            let (_, pipe) = fake_pipe(Some(compressed.to_string()));
            assert!(
                transform_envelope(&env, &pipe).is_none(),
                "compressed {compressed:?} is total loss and must be rejected"
            );
        }
    }

    #[test]
    fn run_pipe_failure_returns_none() {
        let env = envelope("cargo test", &long_text(200));
        let (_, pipe) = fake_pipe(None);
        assert!(transform_envelope(&env, &pipe).is_none());
    }

    // ------------------------------------------------------------------
    // filter_for mapping
    // ------------------------------------------------------------------

    #[test]
    fn filter_for_maps_every_known_command() {
        let cases: &[(&str, Option<&'static str>)] = &[
            ("cargo test", Some("cargo-test")),
            ("cargo test --all -- --nocapture", Some("cargo-test")),
            ("cargo clippy", None),
            ("cargo build", None),
            ("cargo", None),
            ("git log --oneline -20", Some("git-log")),
            ("git diff HEAD~1", Some("git-diff")),
            ("git diff --stat", Some("git-diff")),
            ("git status --porcelain", Some("git-status")),
            ("git push", None),
            ("git commit -m x", None),
            ("grep -rn foo src/", Some("grep")),
            ("rg --files", Some("rg")),
            ("find . -name '*.rs'", Some("find")),
            ("fd -e rs", Some("fd")),
            ("pytest -q tests/", Some("pytest")),
            ("python3 -m pytest tests/", Some("pytest")),
            ("python3 -m py_compile x.py", None),
            ("python3 script.py", None),
            ("go test ./...", Some("go-test")),
            ("go build ./cmd/app", Some("go-build")),
            ("go vet ./...", None),
            ("ctest --test-dir build", Some("ctest")),
            ("tsc --noEmit", Some("tsc")),
            ("vitest run", Some("vitest")),
            ("jest", None),
            ("mypy src/", Some("mypy")),
            ("ruff check .", Some("ruff-check")),
            ("ruff format --check .", Some("ruff-format")),
            ("ruff --version", None),
            ("sqlfluff lint .", Some("sqlfluff-lint")),
            ("sqlfluff format .", None),
            ("prettier --check .", Some("prettier")),
            ("phpunit --testsuite unit", Some("phpunit")),
            ("pest --parallel", Some("pest")),
            ("phpstan analyse", Some("phpstan")),
            ("pint --test", Some("pint")),
            ("ecs check", Some("ecs")),
            ("ls -la", None),
            ("echo hello", None),
            ("", None),
            ("   ", None),
        ];
        for (command, expected) in cases {
            assert_eq!(
                filter_for(command),
                *expected,
                "command {command:?} mapped wrong"
            );
        }
    }

    #[test]
    fn filter_for_strips_env_assignments() {
        assert_eq!(
            filter_for("CARGO_TERM_COLOR=never cargo test"),
            Some("cargo-test")
        );
        assert_eq!(
            filter_for("FOO=1 BAR=two git log -5"),
            Some("git-log"),
            "multiple assignments strip in sequence"
        );
        assert_eq!(filter_for("_A=1 rg foo"), Some("rg"));
        // Not assignments: key starting with a digit, or a flag
        // containing `=` — the first token stays the command.
        assert_eq!(filter_for("1FOO=1 cargo test"), None);
        assert_eq!(filter_for("--opt=val cargo test"), None);
        // Assignments only, no command left.
        assert_eq!(filter_for("FOO=1"), None);
        // `env` is deliberately not stripped.
        assert_eq!(filter_for("env FOO=1 cargo test"), None);
    }

    #[test]
    fn count_lines_trims_trailing_newline() {
        assert_eq!(count_lines(""), 0);
        assert_eq!(count_lines("a"), 1);
        assert_eq!(count_lines("a\n"), 1);
        assert_eq!(count_lines("a\nb"), 2);
        assert_eq!(count_lines("a\nb\n"), 2);
        assert_eq!(count_lines("\n"), 1);
    }

    // ------------------------------------------------------------------
    // Handler + registration seams
    // ------------------------------------------------------------------

    #[test]
    fn handler_writes_no_patch_for_ineligible_envelope() {
        let env = envelope("cargo test", "tiny output");
        let mut out = rpi_plugin_sdk::StbString::empty();
        let rc = on_tool_result(
            rpi_plugin_sdk::StbStringRef::from_str(&env.to_string()),
            &mut out,
            std::ptr::null_mut(),
        );
        assert_eq!(rc, 0, "ineligible envelopes return 0 (no change)");
        // Nothing was written: out still holds the empty string and
        // must be reclaimed exactly once through free_string.
        let text = rpi_plugin_sdk::stb_take!(out, Some(rpi_plugin_sdk::callbacks::free_string));
        assert_eq!(text, "");
    }

    #[test]
    fn handler_tolerates_non_json_input() {
        let mut out = rpi_plugin_sdk::StbString::empty();
        let rc = on_tool_result(
            rpi_plugin_sdk::StbStringRef::from_str("not json at all"),
            &mut out,
            std::ptr::null_mut(),
        );
        assert_eq!(rc, 0);
        let text = rpi_plugin_sdk::stb_take!(out, Some(rpi_plugin_sdk::callbacks::free_string));
        assert_eq!(text, "");
    }

    #[test]
    fn register_degrades_gracefully_on_pre_slot_host() {
        // Point register() at a pre-slot host: `struct_size` too
        // small for the register_tool_result slot. The SDK helper
        // returns -1 there and register() must map it to 0
        // (graceful skip, not a load failure). Build the vtable
        // from MaybeUninit without ever materializing zeroed fn
        // pointers: only the header fields register() reads
        // (struct_size) are initialized; slots stay untouched.
        let mut storage = std::mem::MaybeUninit::<rpi_plugin_sdk::PluginApi>::uninit();
        // SAFETY: we only write the two leading u32 header fields
        // through the raw pointer; register() reads struct_size
        // before touching any slot, and the size check rejects
        // before any slot read. The remaining bytes stay
        // uninitialized and are never read. Test-only.
        let ptr = storage.as_mut_ptr();
        #[allow(unsafe_code)]
        unsafe {
            (*ptr).abi_version = rpi_plugin_sdk::RPI_PLUGIN_ABI_VERSION_UNIFIED;
            (*ptr).struct_size = 0;
            let api = &*ptr;
            assert_eq!(register(api), 0);
        }
    }

    /// Serializes tests that consult `BINARY_OVERRIDE`.
    #[cfg(unix)]
    fn binary_lock() -> MutexGuard<'static, ()> {
        BINARY_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Holds the binary lock and sets `BINARY_OVERRIDE` for the
    /// scope; clearing happens in `Drop`, before the lock is released.
    #[cfg(unix)]
    struct BinaryOverrideGuard {
        _lock: MutexGuard<'static, ()>,
    }

    #[cfg(unix)]
    impl BinaryOverrideGuard {
        fn set(path: PathBuf) -> Self {
            let lock = binary_lock();
            *BINARY_OVERRIDE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(path);
            Self { _lock: lock }
        }
    }

    #[cfg(unix)]
    impl Drop for BinaryOverrideGuard {
        fn drop(&mut self) {
            *BINARY_OVERRIDE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        }
    }

    /// Writes an executable fake-rtk script with `body` into a
    /// per-test temp directory (collision-proof pattern from the
    /// runner tests).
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
            "rpi-rtk-kusamatovv-intercept-test-{}-{seq}-{nanos}-{test_name}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create fake rtk dir");
        let path = dir.join("fake-rtk");
        std::fs::write(&path, body).expect("write fake rtk");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake rtk");
        path
    }

    #[cfg(unix)]
    #[test]
    fn run_pipe_filter_pipes_stdin_through_fake_binary() {
        // The fake implements `pipe -f <filter>` by echoing the
        // filter name and keeping only the first stdin line — proof
        // that both the argv (`pipe -f cargo-test`) and the stdin
        // payload arrive, and that stdout comes back compressed.
        let binary = write_fake_rtk(
            "pipe-fake",
            "#!/bin/sh\n\
             if [ \"$1\" != \"pipe\" ] || [ \"$2\" != \"-f\" ]; then exit 3; fi\n\
             printf 'filter=%s\\n' \"$3\"\n\
             IFS= read -r first_line || exit 4\n\
             printf '%s\\n' \"$first_line\"\n",
        );
        let _override = BinaryOverrideGuard::set(binary);

        let text = long_text(200);
        let compressed = run_pipe_filter("cargo-test", &text).expect("fake pipe must succeed");
        assert_eq!(compressed, "filter=cargo-test\n0123456789\n");
        assert!(compressed.len() < text.len());
    }

    #[cfg(unix)]
    #[test]
    fn run_pipe_filter_returns_none_on_nonzero_exit() {
        let binary = write_fake_rtk("pipe-fail", "#!/bin/sh\nexit 1\n");
        let _override = BinaryOverrideGuard::set(binary);
        assert!(run_pipe_filter("cargo-test", &long_text(200)).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn handler_end_to_end_with_fake_pipe_binary() {
        // Full path: envelope in → handler spawns the fake `rtk pipe`
        // → patch JSON out with compressed content + merged details.
        let binary = write_fake_rtk("handler-fake", "#!/bin/sh\nhead -c 20\n");
        let _override = BinaryOverrideGuard::set(binary);

        let env = envelope("cargo test", &long_text(200));
        let mut out = rpi_plugin_sdk::StbString::empty();
        let rc = on_tool_result(
            rpi_plugin_sdk::StbStringRef::from_str(&env.to_string()),
            &mut out,
            std::ptr::null_mut(),
        );
        assert_eq!(rc, 0);
        let text = rpi_plugin_sdk::stb_take!(out, Some(rpi_plugin_sdk::callbacks::free_string));
        let patch: Value = serde_json::from_str(&text).expect("patch JSON");
        assert_eq!(patch["content"][0]["type"], json!("text"));
        let compressed = patch["content"][0]["text"].as_str().expect("text");
        assert_eq!(compressed.len(), 20);
        assert_eq!(
            patch["details"]["exitCode"],
            json!(0),
            "host fields preserved"
        );
        let info = &patch["details"]["rtkCompressed"];
        assert_eq!(info["filter"], json!("cargo-test"));
        assert_eq!(info["compressedBytes"], json!(20));
    }
}
