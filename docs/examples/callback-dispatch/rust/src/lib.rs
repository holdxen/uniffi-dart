//! Minimal user-facing example: a Dart-implemented trait that Rust calls from a
//! long-lived background thread.
//!
//! Key points:
//! * Async methods need the legacy `callback_interface` form plus `#[async_trait]`.
//!   `#[uniffi::export(foreign)]` traits cannot carry async methods in uniffi 0.33.
//! * Generate with `[defaults.bindings.dart] callback_dispatch = true` so the
//!   callback never invokes an isolate-local pointer from a worker thread.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

static SAVED: Mutex<Option<Box<dyn Greeter>>> = Mutex::new(None);
static RESULT: AtomicU64 = AtomicU64::new(0);

#[uniffi::export(callback_interface)]
#[async_trait::async_trait]
pub trait Greeter: Send + Sync {
    fn greet(&self, name: String) -> String;
    async fn greet_async(&self, name: String) -> String;
}

/// Hand the Dart implementation to Rust.
#[uniffi::export]
pub fn register(greeter: Box<dyn Greeter>) {
    *SAVED.lock().unwrap() = Some(greeter);
}

/// Long-lived Rust thread: calls the Dart trait repeatedly, not driven by Dart.
#[uniffi::export]
pub fn start_background() {
    let greeter = SAVED.lock().unwrap().take().unwrap();
    std::thread::spawn(move || {
        let mut total = 0u64;
        for i in 0..3 {
            let sync = greeter.greet(format!("sync-{i}"));
            let asynchronous =
                futures::executor::block_on(greeter.greet_async(format!("async-{i}")));
            total = (sync.len() + asynchronous.len()) as u64;
            RESULT.store(total, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(50));
        }
    });
}

#[uniffi::export]
pub fn result() -> u64 {
    RESULT.load(Ordering::SeqCst)
}

uniffi::setup_scaffolding!();
