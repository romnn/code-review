use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Cancellation of a preview job, shared by the model and its worker.
#[derive(Clone, Debug, Default)]
pub(crate) struct Cancellation(Arc<AtomicBool>);

impl Cancellation {
    /// Whether the job's result is still wanted.
    pub(crate) fn wanted(&self) -> bool {
        !self.0.load(Ordering::Relaxed)
    }

    /// Ends the job at its next cancellation check.
    pub(crate) fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
}
