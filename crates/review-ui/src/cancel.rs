use pdfium_wasm::CancelToken;

/// Cancellation of a preview job, shared by the model and its worker.
#[derive(Clone, Debug, Default)]
pub(crate) struct Cancellation(CancelToken);

impl Cancellation {
    /// Whether the job's result is still wanted.
    pub(crate) fn wanted(&self) -> bool {
        !self.0.is_cancelled()
    }

    /// Ends the job and interrupts any PDF call it has started.
    pub(crate) fn cancel(&self) {
        self.0.cancel();
    }

    /// The token to open a PDF with while the job's result is still wanted.
    pub(crate) fn token(&self) -> Option<CancelToken> {
        self.wanted().then(|| self.0.clone())
    }
}
