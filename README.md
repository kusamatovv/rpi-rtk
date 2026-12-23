# rpi-rtk

Thin [rpi](https://github.com/bigfish1913/pi-rust) adapter for
[RTK (Rust Token Killer)](https://github.com/rtk-ai/rtk): runs the `rtk`
binary from `PATH` and exposes its token-saving output to the agent via the
rpi extension ABI. The extension itself is a small Rust cdylib built on
`rpi-plugin-sdk`; it does not vendor or reimplement RTK.

Status: scaffold — Stage 1 only. The crate compiles and loads as an rpi
extension declaring priority 60 on linux/macos/windows, but registers no
tools or commands yet. Later stages add the clean subprocess runner, the
`rtk` tool, the `rtk_rewrite` tool, and the `/rtk` command.
