//! rpi-rtk: thin rpi adapter for RTK (Rust Token Killer).
//!
//! This cdylib registers an optional host `declare` (priority 60,
//! linux/macos/windows) and three entry points, all driving the
//! `rtk` binary on `PATH` through the pure subprocess runner in
//! [`runner`] (timeout, cancellation, per-stream output cap):
//!
//! - the `rtk` tool ([`tool`]): argv passthrough with formatted
//!   output and exit-code details;
//! - the `rtk_rewrite` tool ([`rewrite`]): rewrites a raw shell
//!   command to its RTK equivalent before the model runs it;
//! - the `/rtk` slash command ([`command`]): the same capabilities
//!   for the human at the prompt (synchronous, 60 s cap; skipped
//!   silently on hosts without a command-registration slot).

#![deny(unsafe_code)]

/// Plugin name, used in the `declare` payload and tests.
pub fn plugin_name() -> &'static str {
    "rpi-rtk"
}

/// Pure `rtk` subprocess runner (timeout, cancellation, output cap).
/// No plugin ABI wiring; tools and the command call it.
pub mod runner;

/// The `rtk` tool (argv passthrough to the `rtk` binary).
pub mod tool;

/// The `rtk_rewrite` tool (raw command → RTK equivalent).
pub mod rewrite;

/// The `/rtk` slash command (run `rtk` directly from the prompt).
pub mod command;

rpi_plugin_sdk::export_plugin!(|api| {
    if let Some(declare) = api.declare {
        let payload = serde_json::json!({
            "name": plugin_name(),
            "priority": 60,
            "platforms": ["linux", "macos", "windows"],
        });
        let text = payload.to_string();
        declare(rpi_plugin_sdk::StbStringRef::from_str(&text));
    }
    let rc = tool::register(api);
    if rc != 0 {
        return rc;
    }
    let rc = rewrite::register(api);
    if rc != 0 {
        return rc;
    }
    command::register(api)
});

#[cfg(test)]
mod tests {
    use super::plugin_name;

    #[test]
    fn plugin_name_is_rpi_rtk() {
        assert_eq!(plugin_name(), "rpi-rtk");
    }
}
