//! The `/rtk` slash command: run `rtk` directly from the prompt
//! (Stage 4).
//!
//! Unlike the tools, a command handler ([`CommandHandlerFn`]) is a
//! synchronous callback: it receives the `{"args": "...", ...}`
//! envelope and must return the output JSON before it returns. The
//! handler therefore runs the blocking [`runner::run`] inline, which
//! blocks the invoking host thread for the duration of the run. That
//! is acceptable here — `/rtk` is an explicit user command, like
//! `/gain` in a shell — and the run is capped at a fixed 60-second
//! timeout ([`COMMAND_TIMEOUT`]) so a wedged `rtk` cannot stall the
//! host indefinitely.
//!
//! Behavior by args:
//!
//! - empty: a static usage/version message; no binary is spawned, so
//!   `/rtk` with no args is instant (use `/rtk --version` for RTK's
//!   own version string).
//! - `rewrite <command...>`: runs `rtk rewrite -- <command>` and
//!   formats the outcome like the `rtk_rewrite` tool — the rewritten
//!   command on exit 0/3, `no RTK rewrite for: ...` on exit 1, a
//!   blocked message on exit 2.
//! - anything else: the tokenized args are passed through as `rtk`
//!   argv and the captured output (stdout, stderr section, exit
//!   footer) is shown verbatim.
//!
//! The handler is registered only when the host offers the
//! `register_command` slot. The `rtk`/`rtk_rewrite` tools remain fully
//! functional without it, so a `None` slot degrades gracefully (no
//! `/rtk` command) instead of failing the whole plugin load on older
//! hosts.

use crate::rewrite::denied_message;
use crate::runner::{self, Output, RunOutcome, RunSpec};
use crate::tool::{binary_override, format_output};
use rpi_plugin_sdk::{PluginApi, StbStringRef};
use serde_json::{json, Value};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

/// Name of the registered slash command (the host shows it as `/rtk`).
pub const COMMAND_NAME: &str = "rtk";

/// Description shown by the host next to the command.
pub const COMMAND_DESCRIPTION: &str = "Run RTK directly: /rtk <args...> runs `rtk <args...>`, /rtk gain shows savings, /rtk rewrite <command> rewrites a command. With no args shows version and usage.";

/// Fixed timeout for interactive `/rtk` runs. The handler is
/// synchronous (see the module docs), so this bounds how long an
/// explicit user command can block the host thread.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

/// Registers the `/rtk` command through `api` when the host offers the
/// slot; a missing slot is skipped silently (graceful degradation —
/// the tools still work). Called from `lib.rs` last, and its own
/// degradation means it effectively always returns `0` unless the host
/// rejects the registration itself.
pub fn register(api: &PluginApi) -> i32 {
    let Some(register_command) = api.register_command else {
        return 0;
    };
    register_command(
        StbStringRef::from_str(COMMAND_NAME),
        StbStringRef::from_str(COMMAND_DESCRIPTION),
        rtk_command,
    )
}

rpi_plugin_sdk::string_handler! { fn rtk_command(input, output, _data) {
    let args = extract_args(input);
    // Synchronous by contract (see module docs): run inline with no
    // cancellation flag, bounded by COMMAND_TIMEOUT in the spec.
    let text = handle_args(&args, &|spec: &RunSpec| {
        runner::run(spec, &AtomicBool::new(false))
    });
    i32::from(!output.write(json!({ "kind": "message", "text": text }).to_string()))
} }

/// Extracts the raw args string from a command-handler envelope:
/// `{"args": "...", "command": "/rtk"}`. Selector/editor/input
/// submissions carry an additional `action` field but keep the same
/// `args` field, so they are handled identically. A missing or
/// non-string `args` (or a non-JSON envelope) means "no args".
fn extract_args(input: &str) -> String {
    let Ok(value) = serde_json::from_str::<Value>(input) else {
        return String::new();
    };
    value
        .get("args")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// The pure core of the command: tokenizes `args`, decides what (if
/// anything) to run, executes it through the injected `run` closure,
/// and formats the outcome as the message text. Production wires
/// `run` to [`runner::run`] with a never-cancelled flag; tests inject
/// fakes. No runner call happens for empty args or a bare `rewrite`.
fn handle_args(args: &str, run: &dyn Fn(&RunSpec) -> RunOutcome) -> String {
    let tokens = tokenize(args);
    let Some((first, rest)) = tokens.split_first() else {
        return usage_text();
    };
    if first == "rewrite" {
        if rest.is_empty() {
            return "Usage: /rtk rewrite <command> — e.g. /rtk rewrite git status".to_string();
        }
        let original = rest.join(" ");
        let spec = command_spec(vec![
            "rewrite".to_string(),
            "--".to_string(),
            original.clone(),
        ]);
        let cap = spec.max_output_bytes;
        return format_rewrite_outcome(run(&spec), &original, cap);
    }
    let spec = command_spec(tokens);
    let cap = spec.max_output_bytes;
    format_run_outcome(run(&spec), cap)
}

/// Builds the spec for one interactive run: fixed [`COMMAND_TIMEOUT`],
/// plus the shared binary-override seam when set.
fn command_spec(argv: Vec<String>) -> RunSpec {
    let mut spec = RunSpec::new(argv).with_timeout(COMMAND_TIMEOUT);
    if let Some(binary) = binary_override() {
        spec = spec.with_binary(binary);
    }
    spec
}

/// Static no-args message (plugin version + usage). Deliberately does
/// not spawn `rtk --version`: the empty-args path stays instant and
/// works even when RTK is not installed yet.
fn usage_text() -> String {
    format!(
        "rpi-rtk {}: wraps the `rtk` binary from PATH (https://github.com/rtk-ai/rtk).\n\
         Usage: /rtk <args...> runs `rtk <args...>` (e.g. /rtk gain, /rtk --version); \
         /rtk rewrite <command> rewrites a command to its RTK equivalent.",
        env!("CARGO_PKG_VERSION")
    )
}

/// Formats a plain passthrough outcome exactly like the `rtk` tool
/// (stdout, `[stderr]` section, `[rtk exit: N]` footer) via the shared
/// [`format_output`]. Spawn failures surface the runner's message
/// (with the install hint).
fn format_run_outcome(outcome: RunOutcome, max_output_bytes: usize) -> String {
    match outcome {
        RunOutcome::SpawnFailed(message) => message,
        RunOutcome::Completed(out) => format_output(&out, false, false, max_output_bytes),
        RunOutcome::TimedOut { partial } => format_output(&partial, true, false, max_output_bytes),
        RunOutcome::Cancelled { partial } => format_output(&partial, false, true, max_output_bytes),
    }
}

/// Formats a `rewrite` outcome as user-facing text, mirroring the
/// `rtk_rewrite` tool mapping: the rewritten command alone on
/// exit 0/3, an explanatory line otherwise.
fn format_rewrite_outcome(outcome: RunOutcome, original: &str, max_output_bytes: usize) -> String {
    match outcome {
        RunOutcome::SpawnFailed(message) => message,
        RunOutcome::Completed(out) => {
            let trimmed = out.stdout.trim();
            match out.exit_code {
                Some(0 | 3) if !trimmed.is_empty() => trimmed.to_string(),
                Some(code @ (0 | 3)) => {
                    format!("rtk rewrite returned no rewritten command (exit {code})")
                }
                Some(1) => format!("no RTK rewrite for: {original}"),
                Some(2) => format!("blocked by RTK rewrite: {}", denied_message(&out)),
                _ => format_output(&out, false, false, max_output_bytes),
            }
        }
        RunOutcome::TimedOut { partial } => interrupted_text(&partial, "rtk rewrite timed out"),
        RunOutcome::Cancelled { partial } => interrupted_text(&partial, "rtk rewrite cancelled"),
    }
}

/// Partial-stdout text for an interrupted rewrite, or the fixed
/// fallback line when nothing was captured.
fn interrupted_text(partial: &Output, fallback: &str) -> String {
    let trimmed = partial.stdout.trim();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        format!("{trimmed}\n[{fallback}]")
    }
}

/// Splits a command-line args string into tokens. Whitespace separates
/// tokens; double quotes group (and are removed, so `"hello world"`
/// is one token, `""` is an empty token); a backslash escapes the
/// next character literally (so `\"` inside quotes does not end the
/// quoted segment). An unterminated quote consumes the rest of the
/// input. This is intentionally minimal — no `$VAR`, glob, or pipe
/// handling: the tokens go to `rtk` as argv, never through a shell.
fn tokenize(args: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current: Option<String> = None;
    let mut in_quotes = false;
    let mut chars = args.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => match chars.next() {
                Some(escaped) => current.get_or_insert_with(String::new).push(escaped),
                None => current.get_or_insert_with(String::new).push('\\'),
            },
            '"' => {
                in_quotes = !in_quotes;
                current.get_or_insert_with(String::new);
            }
            ch if ch.is_whitespace() && !in_quotes => {
                if let Some(token) = current.take() {
                    tokens.push(token);
                }
            }
            ch => current.get_or_insert_with(String::new).push(ch),
        }
    }
    if let Some(token) = current.take() {
        tokens.push(token);
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::Output;
    use rpi_plugin_sdk::{StbString, StbStringRef};
    use serde_json::json;
    use serde_json::Value;
    use std::cell::RefCell;

    fn completed(stdout: &str, stderr: &str, exit_code: i32) -> RunOutcome {
        RunOutcome::Completed(Output {
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
            exit_code: Some(exit_code),
            truncated: false,
        })
    }

    /// A runner fake that panics when called — proves a code path
    /// never spawns the binary.
    fn panic_runner() -> impl Fn(&RunSpec) -> RunOutcome {
        |_spec: &RunSpec| panic!("runner must not be called")
    }

    // ------------------------------------------------------------------
    // tokenize
    // ------------------------------------------------------------------

    #[test]
    fn tokenize_splits_on_whitespace() {
        assert_eq!(tokenize("git status"), ["git", "status"]);
        assert_eq!(tokenize("  git   status  "), ["git", "status"]);
        assert_eq!(tokenize("gain"), ["gain"]);
    }

    #[test]
    fn tokenize_empty_input_yields_no_tokens() {
        assert!(tokenize("").is_empty());
        assert!(tokenize("   ").is_empty());
    }

    #[test]
    fn tokenize_double_quotes_group_and_are_removed() {
        assert_eq!(
            tokenize(r#"commit -m "hello world""#),
            ["commit", "-m", "hello world"]
        );
        // Quotes adjacent to bare text join into one token.
        assert_eq!(tokenize(r#"a"b c"d"#), ["ab cd"]);
        // An empty quoted segment is an empty token, not dropped.
        assert_eq!(tokenize(r#"echo """#), ["echo", ""]);
    }

    #[test]
    fn tokenize_backslash_escapes_quote_and_backslash() {
        assert_eq!(tokenize(r#"say "a \"b\" c""#), ["say", r#"a "b" c"#]);
        assert_eq!(tokenize(r"path C:\\tmp"), ["path", r"C:\tmp"]);
        // A trailing backslash is kept literally.
        assert_eq!(tokenize("trail\\"), ["trail\\"]);
    }

    #[test]
    fn tokenize_unterminated_quote_consumes_rest() {
        assert_eq!(
            tokenize(r#"commit -m "hello world"#),
            ["commit", "-m", "hello world"]
        );
    }

    // ------------------------------------------------------------------
    // handle_args: usage paths (no runner call)
    // ------------------------------------------------------------------

    #[test]
    fn empty_args_shows_usage_without_running() {
        let text = handle_args("", &panic_runner());
        assert!(text.contains("rpi-rtk"), "text: {text}");
        assert!(text.contains("wraps the `rtk` binary"), "text: {text}");
        assert!(text.contains("Usage: /rtk"), "text: {text}");
        assert!(text.contains(env!("CARGO_PKG_VERSION")), "text: {text}");
    }

    #[test]
    fn whitespace_only_args_show_usage_without_running() {
        let text = handle_args("   ", &panic_runner());
        assert!(text.contains("Usage: /rtk"), "text: {text}");
    }

    #[test]
    fn bare_rewrite_shows_usage_without_running() {
        let text = handle_args("rewrite", &panic_runner());
        assert!(text.contains("/rtk rewrite <command>"), "text: {text}");
    }

    // ------------------------------------------------------------------
    // handle_args: passthrough branch
    // ------------------------------------------------------------------

    #[test]
    fn passthrough_argv_and_formatted_output() {
        let captured: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let run = |spec: &RunSpec| -> RunOutcome {
            *captured.borrow_mut() = spec.argv.clone();
            assert_eq!(spec.timeout, Duration::from_secs(60));
            completed("On branch main\n", "", 0)
        };
        let text = handle_args("git status", &run);
        assert_eq!(
            captured.borrow().as_slice(),
            ["git", "status"],
            "argv must be the tokenized args"
        );
        assert!(text.contains("On branch main"), "text: {text}");
        assert!(text.contains("[rtk exit: 0]"), "text: {text}");
    }

    #[test]
    fn passthrough_tokenizes_quotes_before_running() {
        let captured: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let run = |spec: &RunSpec| -> RunOutcome {
            *captured.borrow_mut() = spec.argv.clone();
            completed("", "", 0)
        };
        handle_args(r#"commit -m "hello world""#, &run);
        assert_eq!(
            captured.borrow().as_slice(),
            ["commit", "-m", "hello world"]
        );
    }

    #[test]
    fn spawn_failure_surfaces_install_hint() {
        let hint = "failed to spawn `rtk`: No such file or directory (os error 2). \
                    Install RTK from https://github.com/rtk-ai/rtk and make sure it is on PATH."
            .to_string();
        let run = |_spec: &RunSpec| RunOutcome::SpawnFailed(hint.clone());
        let text = handle_args("gain", &run);
        assert!(
            text.contains("https://github.com/rtk-ai/rtk"),
            "text: {text}"
        );
    }

    #[test]
    fn timeout_shows_partial_output_with_notice() {
        let run = |_spec: &RunSpec| RunOutcome::TimedOut {
            partial: Output {
                stdout: "partial gains".to_string(),
                stderr: String::new(),
                exit_code: None,
                truncated: false,
            },
        };
        let text = handle_args("gain", &run);
        assert!(text.contains("partial gains"), "text: {text}");
        assert!(text.contains("[rtk timed out]"), "text: {text}");
    }

    // ------------------------------------------------------------------
    // handle_args: rewrite branch
    // ------------------------------------------------------------------

    #[test]
    fn rewrite_branch_argv_and_rewritten_text() {
        let captured: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let run = |spec: &RunSpec| -> RunOutcome {
            *captured.borrow_mut() = spec.argv.clone();
            completed("rtk git status\n", "", 0)
        };
        let text = handle_args("rewrite git status", &run);
        assert_eq!(
            captured.borrow().as_slice(),
            ["rewrite", "--", "git status"],
            "rewrite must receive the joined remainder as one argument after --"
        );
        assert_eq!(text, "rtk git status");
    }

    #[test]
    fn rewrite_branch_no_rewrite_message() {
        let run = |_spec: &RunSpec| completed("", "", 1);
        let text = handle_args("rewrite frobnicate --deep", &run);
        assert_eq!(text, "no RTK rewrite for: frobnicate --deep");
    }

    #[test]
    fn rewrite_branch_blocked_message() {
        let run = |_spec: &RunSpec| completed("denied by policy", "", 2);
        let text = handle_args("rewrite rm -rf /", &run);
        assert!(text.contains("blocked"), "text: {text}");
        assert!(text.contains("denied by policy"), "text: {text}");
    }

    #[test]
    fn rewrite_branch_spawn_failure_surfaces_hint() {
        let run = |_spec: &RunSpec| {
            RunOutcome::SpawnFailed("install RTK from https://github.com/rtk-ai/rtk".to_string())
        };
        let text = handle_args("rewrite git status", &run);
        assert!(
            text.contains("https://github.com/rtk-ai/rtk"),
            "text: {text}"
        );
    }

    #[test]
    fn rewrite_branch_timeout_shows_partial() {
        let run = |_spec: &RunSpec| RunOutcome::TimedOut {
            partial: Output {
                stdout: "rtk git".to_string(),
                stderr: String::new(),
                exit_code: None,
                truncated: false,
            },
        };
        let text = handle_args("rewrite git status", &run);
        assert!(text.contains("rtk git"), "text: {text}");
        assert!(text.contains("timed out"), "text: {text}");
    }

    // ------------------------------------------------------------------
    // extract_args envelope parsing
    // ------------------------------------------------------------------

    #[test]
    fn extract_args_reads_args_field() {
        assert_eq!(extract_args(r#"{"args":"gain","command":"/rtk"}"#), "gain");
        // Selector/editor/input submissions add an action field but
        // keep the same args field.
        assert_eq!(
            extract_args(r#"{"action":"submit","args":"git status","command":"/rtk"}"#),
            "git status"
        );
    }

    #[test]
    fn extract_args_defaults_to_empty() {
        assert_eq!(extract_args("{}"), "");
        assert_eq!(extract_args(r#"{"args":3}"#), "");
        assert_eq!(extract_args("not json"), "");
        assert_eq!(extract_args(""), "");
    }

    // ------------------------------------------------------------------
    // The ABI handler itself
    // ------------------------------------------------------------------

    #[test]
    fn handler_empty_args_returns_message_envelope() {
        let mut out = StbString::empty();
        let rc = rtk_command(
            StbStringRef::from_str(r#"{"args":"","command":"/rtk"}"#),
            &mut out,
            std::ptr::null_mut(),
        );
        assert_eq!(rc, 0);
        // Copy the text out and reclaim the plugin-owned allocation
        // exactly once through the plugin's own `free_string`, as the
        // host would after the handler returns.
        let text = rpi_plugin_sdk::stb_take!(out, Some(rpi_plugin_sdk::callbacks::free_string));
        let envelope: Value = serde_json::from_str(&text).expect("envelope JSON");
        assert_eq!(envelope["kind"], json!("message"));
        let message = envelope["text"].as_str().expect("message text");
        assert!(message.contains("Usage: /rtk"), "message: {message}");
    }

    #[test]
    fn handler_without_output_slot_returns_one() {
        let rc = rtk_command(
            StbStringRef::from_str(r#"{"args":"","command":"/rtk"}"#),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        assert_eq!(rc, 1);
    }
}
