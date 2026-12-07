//! Compile-only check: can a legacy `callback_interface` carry an `async` method
//! in uniffi 0.33? The newer `foreign` trait path cannot (no async_trait support).

#[uniffi::export(callback_interface)]
#[async_trait::async_trait]
pub trait AsyncSink: Send + Sync {
    async fn delayed(&self, value: u64) -> u64;
}

#[uniffi::export]
pub fn use_sink(sink: Box<dyn AsyncSink>) -> u64 {
    let _ = sink;
    0
}

uniffi::setup_scaffolding!();
