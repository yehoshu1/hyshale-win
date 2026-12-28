//! Optional Everything SDK, shared with the shell (winrust-common::everything).
//! Folder sizes, dates and, when the user turns it on, file search.
use std::sync::atomic::{AtomicBool, Ordering};

pub use winrust_common::everything::{query, Results};

static ENABLED: AtomicBool = AtomicBool::new(false);

pub(crate) fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}
pub(crate) fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}
