//! The adapter that enters the game process through a compatibility layer, or is loaded by PengVIn,
//! which runs the game natively on Linux.
//!
//! # Owns
//! `DllMain` plumbing, the worker thread, host profiles per layer, image discovery, the detour
//! engine, the tick carrier and thread election, the present hook, the input hook, the vectored
//! exception handler and the client status file (layering rule 3).
//!
//! # Must not
//! Be depended on by a crate under `crates/core/` (layering rule 1).
//! Know GTA VI natives, ids or offsets; that is `sixm-gta6` (layering rule 2).
//!
//! # Depends on
//! `sixm-client-core` for the sessions with the server, `sixm-common` (logging setup), `sixm-telemetry` (paths and the crash-record formatter),
//! `sixm-layers` (layer data for the host profiles), `sixm-ui` (composite frame and frame-source
//! types for the present hook), `retour` for the detours, `windows-sys` for the Win32
//! calls and `windows` for the D3D12/DXGI COM interfaces in the present hook. `tick`, `tour`,
//! `status` and `launch` work without Windows, so that their tests run everywhere; `pengvin` is for
//! Linux.
//!
//! # Entry points
//! `attach::worker_thread` (spawned by `sixm-client`'s `DllMain`), `attach::fault_mode`,
//! `crash::arm_crash_handling`, `crash::loader_window::{enter, exit, is_inside}`,
//! `crash::raise_access_violation`, `detour::install`,
//! `image::{discover, select_candidate}`, `pengvin::entry` (from `sixm-client-pengvin`),
//! `input::{install, capture, release, captured, subscribe, producer}`,
//! `present::{attach_frame_source, game_adapter, set_overlay_visible}`, `profile::{HostProfile, detect, active}` and
//! `session::{client_frame, join}` and `status::{ClientStatus, Phase, LoaderState}`. The spike modules are behind the default-on
//! `spike` cargo feature and are deleted at M1 exit (M1-013).

#[cfg(all(windows, feature = "spike"))]
pub mod attach;
#[cfg(all(windows, feature = "spike"))]
pub mod config;
#[cfg(all(windows, feature = "spike"))]
pub mod crash;
#[cfg(all(windows, feature = "spike"))]
pub mod detour;
#[cfg(feature = "spike")]
pub mod error;
#[cfg(all(
    any(windows, test, all(target_os = "linux", target_arch = "x86_64")),
    feature = "spike"
))]
mod event_queue;
#[cfg(all(windows, feature = "spike"))]
mod ffi;
#[cfg(all(
    any(windows, all(target_os = "linux", target_arch = "x86_64")),
    feature = "spike"
))]
mod game;
#[cfg(feature = "spike")]
pub mod image;
#[cfg(all(windows, feature = "spike"))]
pub mod input;
#[cfg(feature = "spike")]
pub mod launch;
#[cfg(all(windows, feature = "spike"))]
pub mod metrics;
#[cfg(all(target_os = "linux", target_arch = "x86_64", feature = "spike"))]
pub mod pengvin;
#[cfg(all(windows, feature = "spike"))]
pub mod present;
#[cfg(windows)]
pub mod profile;
#[cfg(all(windows, feature = "spike"))]
mod sampler;
#[cfg(all(windows, feature = "spike"))]
mod saves;
#[cfg(all(
    any(windows, all(target_os = "linux", target_arch = "x86_64")),
    feature = "spike"
))]
pub mod session;
#[cfg(feature = "spike")]
pub mod status;
#[cfg(feature = "spike")]
pub mod tick;
#[cfg(feature = "spike")]
pub mod tour;
#[cfg(all(
    any(windows, all(target_os = "linux", target_arch = "x86_64")),
    feature = "spike"
))]
mod work;

#[cfg(feature = "spike")]
pub use error::{Error, Result};

/// Whether a switch of ours is on in the environment: only for who asks for it.
#[cfg(any(
    windows,
    all(target_os = "linux", target_arch = "x86_64", feature = "dev-tools")
))]
fn is_on(variable: &str) -> bool {
    parse_switch(std::env::var(variable).ok().as_deref())
}

#[cfg(any(
    windows,
    all(target_os = "linux", target_arch = "x86_64", feature = "dev-tools")
))]
fn parse_switch(value: Option<&str>) -> bool {
    matches!(
        value.map(str::trim),
        Some(text) if matches!(text.to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes")
    )
}
