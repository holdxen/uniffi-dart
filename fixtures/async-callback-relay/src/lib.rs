//! Real uniffi fixture for Phase 4: a legacy `callback_interface` with both a
//! sync and an async method, invoked from a long-lived Rust thread. uniffi 0.33
//! only supports async on `callback_interface` (not `export(foreign)`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

static SAVED: Mutex<Option<Box<dyn AsyncSink>>> = Mutex::new(None);
static RESULT: AtomicU64 = AtomicU64::new(0);
static SYNC_RESULT: AtomicU64 = AtomicU64::new(0);

#[uniffi::export(callback_interface)]
#[async_trait::async_trait]
pub trait AsyncSink: Send + Sync {
    async fn delayed(&self, value: u64) -> u64;
    fn bytes(&self, value: Vec<u8>) -> u64;
}

#[uniffi::export]
pub fn save_sink(sink: Box<dyn AsyncSink>) -> bool {
    *SAVED.lock().unwrap() = Some(sink);
    true
}

/// Long-lived Rust thread calling the async method. The future is driven to
/// completion here; the Dart `async` body completes through the callback.
#[uniffi::export]
pub fn fire_async_background() {
    RESULT.store(0, Ordering::SeqCst);
    let sink = SAVED.lock().unwrap().take().unwrap();
    std::thread::spawn(move || {
        let value = futures::executor::block_on(sink.delayed(7));
        RESULT.store(value, Ordering::SeqCst);
    });
}

/// Long-lived Rust thread calling the sync method.
#[uniffi::export]
pub fn fire_sync_background() {
    SYNC_RESULT.store(0, Ordering::SeqCst);
    let sink = SAVED.lock().unwrap().take().unwrap();
    std::thread::spawn(move || {
        let value = sink.bytes(vec![9]);
        SYNC_RESULT.store(value, Ordering::SeqCst);
    });
}

#[uniffi::export]
pub fn relay_async_result() -> u64 {
    RESULT.load(Ordering::SeqCst)
}

#[uniffi::export]
pub fn relay_sync_result() -> u64 {
    SYNC_RESULT.load(Ordering::SeqCst)
}

uniffi::setup_scaffolding!();
