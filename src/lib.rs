//! rpi-rtk: thin rpi adapter for RTK (Rust Token Killer).
//!
//! This cdylib registers an optional host `declare` (priority 60,
//! linux/macos/windows) and the `rtk` tool: an argv passthrough to the
//! `rtk` binary on `PATH`, run through the pure subprocess runner in
//! [`runner`] with timeout, cancellation, and a per-stream output cap.
//! The `/rtk` command arrives in a later stage.

#![deny(unsafe_code)]

/// Plugin name, used in the `declare` payload and tests.
pub fn plugin_name() -> &'static str {
    "rpi-rtk"
}

/// Pure `rtk` subprocess runner (timeout, cancellation, output cap).
/// No plugin ABI wiring yet; tools and commands arrive in later stages.
pub mod runner;

/// The `rtk` tool (argv passthrough to the `rtk` binary).
pub mod tool;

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
    tool::register(api)
});

#[cfg(test)]
mod tests {
    use super::plugin_name;

    #[test]
    fn plugin_name_is_rpi_rtk() {
        assert_eq!(plugin_name(), "rpi-rtk");
    }
}
