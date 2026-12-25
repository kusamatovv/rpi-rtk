//! rpi-rtk-kusamatovv: silent RTK output compression for rpi.
//!
//! This cdylib registers an optional host `declare` (priority 60,
//! linux/macos/windows) and one `tool_result` transform
//! ([`intercept`]). After a `bash` tool call finishes, the transform
//! pipes its output through an `rtk pipe -f <filter>` filter and —
//! when the result is strictly smaller — replaces the text the model
//! reads with the compressed form. There are deliberately **no
//! tools and no slash command**: install it and forget it.
//!
//! What the transform will never do:
//!
//! - rewrite or re-run the command (impossible pre-exec for cdylib
//!   plugins today; upstream issue
//!   <https://github.com/bigfish1913/pi-rust/issues/783>);
//! - touch error results, small outputs, host-truncated outputs, or
//!   compound commands (see [`intercept`] for the full rule list);
//! - emit anything but a strictly smaller, non-empty compression
//!   (fail-open: any doubt leaves the original result untouched).
//!
//! Set `RPI_RTK_NO_INTERCEPT` (any value) to disable interception
//! entirely; the plugin then registers nothing.

#![deny(unsafe_code)]

/// Plugin name, used in the `declare` payload and tests.
pub fn plugin_name() -> &'static str {
    "rpi-rtk-kusamatovv"
}

/// Pure `rtk` subprocess runner (timeout, cancellation, output cap,
/// optional stdin). Kept generic; the intercept drives it with
/// `rtk pipe -f <filter>` plus the finished bash output on stdin.
pub mod runner;

/// The silent `tool_result` transform that compresses finished
/// `bash` output via `rtk pipe` filters before the model sees it.
pub mod intercept;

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
    intercept::register(api)
});

#[cfg(test)]
mod tests {
    use super::plugin_name;

    #[test]
    fn plugin_name_is_rpi_rtk() {
        assert_eq!(plugin_name(), "rpi-rtk-kusamatovv");
    }
}
