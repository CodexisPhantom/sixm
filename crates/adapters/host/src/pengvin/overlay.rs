//! The developer overlay (ui.md §9) on the plain overlay of PengVIn: every metric of the client, as
//! text at the top left. Nothing in it takes input.

use std::sync::{Mutex, PoisonError};

use sixm_common::logging::LoggingGuard;
use sixm_telemetry::metrics::export;

use super::abi::{Overlay, Utf8};

/// The metrics as they were last.
static TEXT: Mutex<String> = Mutex::new(String::new());

/// Takes the metrics of now, from a thread that is not one of the game's.
pub(super) fn refresh(log: &LoggingGuard) {
    let mut samples = Vec::new();
    log.metrics_snapshot(&mut samples);
    let table = export::table(&samples);
    *TEXT.lock().unwrap_or_else(PoisonError::into_inner) = format!("sixm dev-tools\n{table}");
}

/// PengVIn's overlay callback, on its thread that draws over the game.
pub(super) unsafe extern "C" fn draw(_: usize, surface: *const Overlay) {
    // Who writes is not waited for: a frame shows nothing then.
    let Ok(text) = TEXT.try_lock() else {
        return;
    };
    // SAFETY: PengVIn's table, lent for the call, whose size says how long it is.
    let Some(surface) = (unsafe { surface.as_ref() })
        .filter(|it| it.size as usize >= std::mem::size_of::<Overlay>())
    else {
        return;
    };
    let (mut width, mut height) = (0.0, 0.0);
    // SAFETY: PengVIn's own functions with its own context, texts that live for the call, and two
    // numbers to write to.
    unsafe {
        (surface.measure)(surface.ctx, Utf8::new("M"), 1.0, &mut width, &mut height);
        for (line, y) in text.lines().zip((0_u16..).map(f32::from)) {
            let (x, y) = (8.0, 8.0 + y * height);
            (surface.text)(
                surface.ctx,
                x,
                y,
                Utf8::new(line),
                1.0,
                1.0,
                1.0,
                1.0,
                1.0,
                0,
            );
        }
    }
}
