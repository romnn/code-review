use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Cancellation of a preview job, shared by the model and its worker.
#[derive(Clone, Debug, Default)]
pub(crate) struct Cancellation(Arc<State>);

#[derive(Debug, Default)]
struct State {
    superseded: AtomicBool,
    #[cfg(feature = "pdf")]
    token: pdfium_wasm::CancelToken,
}

impl Cancellation {
    /// Whether the job's result is still wanted.
    pub(crate) fn wanted(&self) -> bool {
        !self.0.superseded.load(Ordering::Relaxed)
    }

    /// Ends the job and interrupts any PDF call it has started.
    pub(crate) fn cancel(&self) {
        self.0.superseded.store(true, Ordering::Relaxed);
        #[cfg(feature = "pdf")]
        self.0.token.cancel();
    }

    /// The token to open a PDF with while the job's result is still wanted.
    #[cfg(feature = "pdf")]
    pub(crate) fn token(&self) -> Option<pdfium_wasm::CancelToken> {
        self.wanted().then(|| self.0.token.clone())
    }
}
