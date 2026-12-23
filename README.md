# rpi-rtk

A thin [rpi](https://github.com/pi-rust/rpi) native extension that wraps the
[RTK](https://github.com/rtk-ai/rtk) (Rust Token Killer) binary. RTK compresses
command output so that LLM agents consume fewer context tokens. This extension
exposes that binary to an rpi session as tools and a slash command — it does
**not** bundle `rtk` itself.

## What it is

- A Rust `cdylib` extension built against `rpi-plugin-sdk` 1.4.0.
- It spawns the locally installed `rtk` binary found on your `PATH` and returns
  its output to the agent (or to you at the prompt).
- It does **not** intercept or rewrite your other tool calls automatically —
  rewriting is opt-in through the `rtk_rewrite` tool / `/rtk rewrite` command.
- It writes no files of its own, keeps no state, and has no configuration.

## Requirements

Install `rtk` first, from the [RTK repository](https://github.com/rtk-ai/rtk)
(see its releases / install documentation), and make sure `rtk` is on your
`PATH`. Verify with:

```sh
rtk --version
```

## Install

Prebuilt (downloads the release archive for your platform):

```sh
rpi install rpi-rtk --github Vildanio/rpi-rtk
```

From source (clone, then install from the local path; `--locked` uses the
committed `Cargo.lock`):

```sh
git clone https://github.com/Vildanio/rpi-rtk
cd rpi-rtk
rpi install --path . --locked
```

## Tools

### `rtk`

Runs `rtk` with an explicit argv array — no shell involved.

Parameters:

- `argv` (array of strings, required): arguments passed to `rtk`, e.g.
  `["ls", "-la"]` runs `rtk ls -la`.
- `cwd` (string, optional): working directory for the child process.
- `timeoutSeconds` (number, optional): clamped to 1–600 seconds, default 120.
- Output is capped at 200 KB per stream (stdout and stderr separately); output
  beyond the cap is truncated.

Result details include `exitCode`, `truncated`, `timedOut`, and `cancelled`.
If `rtk` cannot be found on `PATH`, the tool returns an error explaining that
`rtk` is not installed and how to install it.

### `rtk_rewrite`

Takes a shell `command` string and returns the rewritten command produced by
`rtk rewrite`. Typical usage: ask the agent to rewrite a command with
`rtk_rewrite` **before** running it through a shell tool, then run the
rewritten command.

Exit-code mapping from `rtk rewrite`:

- `0` / `3`: rewritten — details include `rewritten` and `rewrittenApplied`.
- `1`: unchanged — the command needs no rewrite.
- `2`: denied — reported as a tool error.

## Command

- `/rtk <args...>` — run `rtk` with the given arguments and show the output.
- `/rtk gain` — show RTK token-savings statistics (`rtk gain`).
- `/rtk rewrite <command>` — print the rewritten form of a shell command.
- `/rtk` with no arguments — show usage help.

The interactive command is synchronous and capped at a fixed 60-second
timeout. Arguments are tokenized with quote awareness, so
`/rtk git commit -m "hello world"` keeps `hello world` as one argument.

## Behavior, permissions, and security

- The extension executes the local `rtk` binary with **your** user privileges —
  the same trust level as the built-in shell/bash tool. Only install and run
  extensions whose behavior you trust; review the source before enabling.
- The extension itself makes no network requests. Note that `rtk` subcommands
  may perform their own network calls (for example `rtk gh ...` or `rtk wget ...`)
  exactly as running them in a shell would.
- The extension writes no files; any files created are a side effect of the
  `rtk` subcommand you/your agent invoked.
- There is no persistence, configuration file, or background activity. Each
  call is a short-lived child process that is killed on timeout or cancellation.

### Uninstall

```sh
rpi uninstall rpi-rtk
```

## Development

```sh
cargo fmt --check
cargo clippy --locked --all-targets --no-deps -- -D warnings
cargo test --locked
```

For a local smoke test inside rpi, use the development loader (`rpi dev-local`)
pointed at the built library / this repository, then try `/rtk gain` and a
`rtk_rewrite` call.

## License

MIT — see [LICENSE](LICENSE).
