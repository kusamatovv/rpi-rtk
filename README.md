# rpi-rtk-kusamatovv

A silent [rpi](https://github.com/bigfish1913/pi-rust) native extension that
compresses `bash` tool output with
[RTK (Rust Token Killer)](https://github.com/rtk-ai/rtk) filters before the
model reads it — **install it and forget it**. It registers no tools and no
commands: the model keeps calling ordinary `bash` commands exactly as before.
This extension does **not** bundle `rtk` itself.

## How it works

The extension registers one `tool_result` transform. After each `bash` call
finishes, the host offers the finished result to the transform, which pipes
the output text through the matching `rtk pipe -f <filter>` filter and — only
when the result is strictly smaller — hands the compressed text to the model
instead. The command itself is **never modified and never re-run**.

Filters are chosen by the command's first tokens (leading `KEY=value`
environment assignments are skipped), e.g. `cargo test` → `cargo-test`,
`git log`/`git diff`/`git status` → `git-log`/`git-diff`/`git-status`,
`grep`/`rg`/`find`/`fd`, `pytest` (also `python3 -m pytest`), `go test`/
`go build`, `ctest`, `tsc`, `vitest`, `mypy`, `ruff check`/`ruff format`,
`sqlfluff lint`, `prettier`, `phpunit`, `pest`, `phpstan`, `pint`, `ecs`.
Commands without a known pipe filter (e.g. `ls`, `cargo build`, `jest`) pass
through untouched. A merged `rtkCompressed` key in the result details
records the filter used and the original/compressed byte counts.

### What is skipped (fail-open)

The original output is delivered untouched when any of these is true:

- the result is an error (`isError`, e.g. nonzero exit) — failure output is
  never compressed;
- the output is small (under 2 KiB **and** under 30 lines);
- the command is compound or shell-shaped (`&&`, `||`, `;`, `|`, `$(…)`,
  backticks, redirects) — a per-command filter cannot describe such output;
- the command already starts with `rtk ` (already compressed);
- the host truncated the output (`details.truncation` is present, or the text
  carries a `[Showing lines … Full output: …]` suffix — compressing that
  would corrupt the notice and its file path);
- no pipe filter is known for the command;
- the result contains non-text blocks (e.g. images) or malformed envelopes;
- `details` is present but not a JSON object (nothing safe to merge into);
- `rtk` is missing, the filter fails or times out, or the compressed form is
  empty or not strictly smaller than the original (**never worse**).

### Kill switch

Set `RPI_RTK_NO_INTERCEPT` (any value) in the environment and the extension
registers nothing at all.

## Limitation: no pre-execution rewrite (yet)

In Claude Code, Pi and OpenCode, RTK rewrites the command *before* it runs
(`git status` → `rtk git status`) via a PreToolUse hook / mutation of the
tool-call input, which also enables full fidelity filters. rpi plugins
cannot do this today: the host's internal `before_tool_call` hook can
replace arguments, but the plugin bridge for `ToolCall` events only honors
veto/continue and discards replacement arguments. Until that changes, this
extension performs **post-execution compression only** with the smaller
`rtk pipe` filter set. Note that `rtk pipe` is a pure post-processor: unlike
pre-exec `rtk <cmd>` runs, its output carries no `rtk recall` recovery
pointer for elided lines, which is another reason thresholds and the
never-worse rule above are conservative.

Tracking issue: <https://github.com/bigfish1913/pi-rust/issues/783>
("Plugin ABI: allow ToolCall handlers to replace tool arguments"). When it
lands, rpi-rtk-kusamatovv will switch to pre-execution rewriting like the Claude Code
and Pi integrations.

## Requirements

Install `rtk` first, from the [RTK repository](https://github.com/rtk-ai/rtk)
(see its releases / install documentation), and make sure `rtk` is on your
`PATH`. Verify with:

```sh
rtk --version
```

The extension only *reads* from `rtk` (`pipe` mode); if `rtk` is not found,
bash results are delivered uncompressed (fail-open, same as before installing
the extension).

## Install

Prebuilt (downloads the release archive for your platform):

```sh
rpi install rpi-rtk-kusamatovv --github kusamatovv/rpi-rtk
```

From source (clone, then install from the local path; `--locked` uses the
committed `Cargo.lock`):

```sh
git clone https://github.com/kusamatovv/rpi-rtk
cd rpi-rtk-kusamatovv
rpi install --path . --locked
```

Restart rpi after installing. There is nothing to configure and nothing new
to call: run any session as usual.

## Uninstall

```sh
rpi uninstall rpi-rtk-kusamatovv
```

## Behavior / permissions

- The extension executes the local `rtk` binary (found on `PATH`) with the
  current user's privileges — the same trust level as the `bash` tool itself.
- It makes no network calls itself; `rtk pipe` filters are purely local text
  transforms. (RTK subcommands you run through `bash` behave as they always
  did.)
- It writes no files, keeps no state, and reads no configuration beyond the
  `RPI_RTK_NO_INTERCEPT` kill switch.

## Development

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

Local debugging: build the crate and load the cdylib explicitly, e.g.
`rpi --mode rpc --local-only --extension target/debug/librpi_rtk.so`, or use
`rpi dev-local` inside the repository.

## License

MIT
