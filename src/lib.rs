//! rpi-rtk: thin rpi adapter for RTK (Rust Token Killer).
//!
//! Stage 1 scaffold: this cdylib registers nothing yet except an optional
//! host `declare` (priority 60, linux/macos/windows). Tools, the `/rtk`
//! command, and the `rtk` subprocess runner arrive in later stages.

#![deny(unsafe_code)]

/// Plugin name, used in the `declare` payload and tests.
pub fn plugin_name() -> &'static str {
    "rpi-rtk"
}

/// Pure `rtk` subprocess runner (timeout, cancellation, output cap).
/// No plugin ABI wiring yet; tools and commands arrive in later stages.
pub mod runner;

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
    0
});

#[cfg(test)]
mod tests {
    use super::plugin_name;

    #[test]
    fn plugin_name_is_rpi_rtk() {
        assert_eq!(plugin_name(), "rpi-rtk");
    }
}
