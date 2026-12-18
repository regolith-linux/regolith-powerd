//! The GeoClue location agent of the Regolith sway session.
//!
//! It runs apart from regolith-powerd, from its own user unit
//! (`regolith-geoclue-agent.service`), so users who do not want it can turn
//! it off with `systemctl --user mask --now regolith-geoclue-agent`.

use glib::g_log;
use std::process::ExitCode;

mod location;

fn main() -> ExitCode {
    let context = glib::MainContext::default();
    match context.block_on(location::run()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            g_log!(
                glib::LogLevel::Warning,
                "The location agent is unavailable: {e}"
            );
            ExitCode::FAILURE
        }
    }
}
