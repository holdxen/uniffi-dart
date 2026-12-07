//! Hand-written prototype for the async callback bridge (Phase 1).
//!
//! Rust never calls the Dart callback pointer from a foreign thread. It enqueues
//! a request, wakes the owning isolate through a `NativeCallable.listener`, and
//! waits for `ab_complete` from Dart. Calls already on the owning isolate thread
//! invoke the isolate-local pointer directly instead of going through the queue.
//!
//! This fixture is deliberately standalone (no uniffi, no generator changes). It
//! exists only to prove the mechanism before Phase 3 teaches the generator to
//! emit it.

use std::collections::{HashMap, VecDeque};
use std::ffi::{c_char, c_void};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
use std::thread;
use std::time::{Duration, Instant};

const MAX_QUEUE: usize = 1024;

/// Wire request. Kept flat so Dart can read it through a plain FFI struct.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct AbRequest {
    pub call_id: u64,
    pub handle: u64,
    pub method: u32,
    pub flags: u32,
    pub arg: u64,
}

/// Cross-thread waker (Dart `NativeCallable.listener`).
type Wake = extern "C" fn();
/// Isolate-local callback (Dart `NativeCallable.isolateLocal`). Only legal on the
/// registering isolate's thread.
type Direct = extern "C" fn(u64, u64) -> u64;
type CurrentIsolate = unsafe extern "C" fn() -> *mut c_void;

#[repr(C)]
struct DartApiEntry {
    name: *const c_char,
    function: *const (),
}
#[repr(C)]
struct DartApi {
    major: i32,
    minor: i32,
    functions: *const DartApiEntry,
}

/// Pull `Dart_CurrentIsolate` out of the VM API table, mirroring the existing
/// dispatcher runtime. Returns `None` when the VM does not expose the check.
unsafe fn current_isolate_api(data: *const DartApi) -> Option<CurrentIsolate> {
    if data.is_null() || (*data).major != 2 {
        return None;
    }
    let mut entry = (*data).functions;
    while !(*entry).name.is_null() {
        if std::ffi::CStr::from_ptr((*entry).name).to_bytes() == b"Dart_CurrentIsolate" {
            return Some(std::mem::transmute::<*const (), CurrentIsolate>((*entry).function));
        }
        entry = entry.add(1);
    }
    None
}

struct Slot {
    result: Option<Result<u64, i32>>,
    waker: Option<Waker>,
}

type SlotRef = Arc<(Mutex<Slot>, Condvar)>;

struct State {
    queue: VecDeque<AbRequest>,
    pending: HashMap<u64, SlotRef>,
    wake: Option<Wake>,
    direct: Option<Direct>,
    current_isolate: Option<CurrentIsolate>,
    owner_isolate: usize,
    timeout: Duration,
    closed: bool,
    ok: u64,
    err: u64,
    timeouts: u64,
    direct_hits: u64,
    queue_full: u64,
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static WORKER_STOP: AtomicBool = AtomicBool::new(false);

thread_local! {
    static IN_OWNER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn state() -> &'static Mutex<State> {
    STATE.get_or_init(|| {
        Mutex::new(State {
            queue: VecDeque::new(),
            pending: HashMap::new(),
            wake: None,
            direct: None,
            current_isolate: None,
            owner_isolate: 0,
            timeout: Duration::from_millis(2000),
            closed: false,
            ok: 0,
            err: 0,
            timeouts: 0,
            direct_hits: 0,
            queue_full: 0,
        })
    })
}

/// `true` when the caller is already on the owning isolate: either an explicit
/// in-owner marker or `Dart_CurrentIsolate() == owner_isolate`.
fn in_owner_context() -> bool {
    if IN_OWNER.with(|c| c.get()) {
        return true;
    }
    let (current, owner) = {
        let s = state().lock().unwrap();
        (s.current_isolate, s.owner_isolate)
    };
    match current {
        Some(f) if owner != 0 => unsafe { f() as usize == owner },
        _ => false,
    }
}

/// Create the endpoint. `api` is Dart's `NativeApi.initializeApiDLData`.
/// Returns 1 on success, 0 when the VM cannot report isolate ownership.
#[no_mangle]
pub unsafe extern "C" fn ab_create(wake: Option<Wake>, api: *mut c_void) -> u64 {
    let current = current_isolate_api(api as *const DartApi);
    let owner = current.map(|f| f() as usize).unwrap_or(0);
    let mut s = state().lock().unwrap();
    s.wake = wake;
    s.current_isolate = current;
    s.owner_isolate = owner;
    if current.is_none() || owner == 0 {
        0
    } else {
        1
    }
}

#[no_mangle]
pub extern "C" fn ab_set_direct(f: Option<Direct>) {
    state().lock().unwrap().direct = f;
}

#[no_mangle]
pub extern "C" fn ab_set_timeout_ms(ms: u64) {
    state().lock().unwrap().timeout = Duration::from_millis(ms);
}

/// Drain one queued request. Returns 1 when a request was written, 0 when empty.
#[no_mangle]
pub unsafe extern "C" fn ab_poll(out: *mut AbRequest) -> i32 {
    let mut s = state().lock().unwrap();
    match s.queue.pop_front() {
        Some(req) => {
            out.write(req);
            1
        }
        None => 0,
    }
}

/// Deliver a result from the owning isolate.
#[no_mangle]
pub extern "C" fn ab_complete(call_id: u64, status: i32, value: u64) {
    let slot = state().lock().unwrap().pending.remove(&call_id);
    if let Some(slot) = slot {
        let (m, cv) = &*slot;
        let mut g = m.lock().unwrap();
        g.result = Some(if status == 0 { Ok(value) } else { Err(status) });
        if let Some(w) = g.waker.take() {
            w.wake();
        }
        drop(g);
        cv.notify_all();
    }
}

fn enqueue(handle: u64, method: u32, arg: u64) -> Result<(u64, SlotRef), i32> {
    let call_id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    let slot: SlotRef = Arc::new((Mutex::new(Slot { result: None, waker: None }), Condvar::new()));
    let wake = {
        let mut s = state().lock().unwrap();
        if s.closed {
            return Err(5);
        }
        if s.queue.len() >= MAX_QUEUE {
            s.queue_full += 1;
            return Err(3);
        }
        s.pending.insert(call_id, slot.clone());
        s.queue.push_back(AbRequest { call_id, handle, method, flags: 0, arg });
        s.wake
    };
    if let Some(w) = wake {
        w();
    }
    Ok((call_id, slot))
}

fn wait_slot(call_id: u64, slot: &SlotRef, timeout: Duration) -> Result<u64, i32> {
    let (m, cv) = &**slot;
    let mut g = m.lock().unwrap();
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(r) = g.result.take() {
            return r;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            drop(g);
            state().lock().unwrap().pending.remove(&call_id);
            state().lock().unwrap().timeouts += 1;
            return Err(4);
        }
        let (next, waited) = cv.wait_timeout(g, remaining).unwrap();
        g = next;
        if waited.timed_out() && g.result.is_none() {
            drop(g);
            state().lock().unwrap().pending.remove(&call_id);
            state().lock().unwrap().timeouts += 1;
            return Err(4);
        }
    }
}

/// Synchronous invocation. Inline on the owning isolate, bridge everywhere else.
fn invoke_sync(handle: u64, method: u32, arg: u64) -> Result<u64, i32> {
    if in_owner_context() {
        let direct = state().lock().unwrap().direct;
        if let Some(f) = direct {
            let value = f(handle, arg);
            state().lock().unwrap().direct_hits += 1;
            return Ok(value);
        }
    }
    let timeout = state().lock().unwrap().timeout;
    let (call_id, slot) = enqueue(handle, method, arg)?;
    wait_slot(call_id, &slot, timeout)
}

struct PendingFuture {
    slot: SlotRef,
    timeout: Duration,
    started: Instant,
}

impl Future for PendingFuture {
    type Output = Result<u64, i32>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut g = self.slot.0.lock().unwrap();
        if let Some(r) = g.result.take() {
            return Poll::Ready(r);
        }
        if Instant::now().saturating_duration_since(self.started) >= self.timeout {
            drop(g);
            state().lock().unwrap().timeouts += 1;
            return Poll::Ready(Err(4));
        }
        g.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

/// Asynchronous invocation. Prototype keeps async on the bridge only (the inline
/// async entry is Phase 4 work).
fn invoke_async(handle: u64, method: u32, arg: u64) -> Result<PendingFuture, i32> {
    let timeout = state().lock().unwrap().timeout;
    let (_, slot) = enqueue(handle, method, arg)?;
    Ok(PendingFuture { slot, timeout, started: Instant::now() })
}

fn block_on<F: Future>(fut: F) -> F::Output {
    unsafe fn clone(_: *const ()) -> RawWaker {
        noop_raw()
    }
    unsafe fn noop(_: *const ()) {}
    fn noop_raw() -> RawWaker {
        static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
        RawWaker::new(std::ptr::null(), &VTABLE)
    }

    let waker = unsafe { Waker::from_raw(noop_raw()) };
    let mut cx = Context::from_waker(&waker);
    let mut fut = std::pin::pin!(fut);
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(v) => return v,
            // The no-op waker does not unpark us; poll on a short interval.
            Poll::Pending => thread::park_timeout(Duration::from_millis(2)),
        }
    }
}

fn record(r: Result<u64, i32>) {
    let mut s = state().lock().unwrap();
    match r {
        Ok(_) => s.ok += 1,
        Err(_) => s.err += 1,
    }
}

/// Long-lived worker: calls the callback repeatedly from a non-isolate thread.
/// `method` 0 = sync, 1 = async. `arg` 0 makes the Dart side throw.
#[no_mangle]
pub extern "C" fn ab_start_worker(method: u32, iterations: u64, arg: u64) -> i32 {
    WORKER_STOP.store(false, Ordering::SeqCst);
    thread::spawn(move || {
        for _ in 0..iterations {
            if WORKER_STOP.load(Ordering::SeqCst) {
                break;
            }
            let r = if method == 0 {
                invoke_sync(1, 0, arg)
            } else {
                match invoke_async(1, 1, arg) {
                    Ok(fut) => block_on(fut),
                    Err(e) => Err(e),
                }
            };
            record(r);
        }
    });
    0
}

/// Several worker threads at once, to catch lost or duplicated completions.
#[no_mangle]
pub extern "C" fn ab_start_parallel(threads: u64, iterations: u64) -> i32 {
    for _ in 0..threads {
        thread::spawn(move || {
            for _ in 0..iterations {
                record(invoke_sync(1, 0, 5));
            }
        });
    }
    0
}

#[no_mangle]
pub extern "C" fn ab_stop_worker() {
    WORKER_STOP.store(true, Ordering::SeqCst);
}

/// Called directly from Dart on the owning isolate: must take the inline path.
#[no_mangle]
pub extern "C" fn ab_call_on_owner(handle: u64, arg: u64, out_status: *mut i32) -> u64 {
    IN_OWNER.with(|c| c.set(true));
    let result = invoke_sync(handle, 0, arg);
    IN_OWNER.with(|c| c.set(false));
    match result {
        Ok(v) => {
            unsafe { out_status.write(0) };
            v
        }
        Err(e) => {
            unsafe { out_status.write(e) };
            0
        }
    }
}

/// Force the bridge even on the owning isolate, to exercise timeout handling.
#[no_mangle]
pub extern "C" fn ab_invoke_forced(handle: u64, arg: u64, out_status: *mut i32) -> u64 {
    let timeout = state().lock().unwrap().timeout;
    let result = match enqueue(handle, 0, arg) {
        Ok((call_id, slot)) => wait_slot(call_id, &slot, timeout),
        Err(e) => Err(e),
    };
    match result {
        Ok(v) => {
            unsafe { out_status.write(0) };
            v
        }
        Err(e) => {
            unsafe { out_status.write(e) };
            0
        }
    }
}

/// Called from a Dart method to re-enter Rust: the nested invoke must stay
/// inline because we are still on the owning isolate.
#[no_mangle]
pub extern "C" fn ab_reenter(handle: u64, arg: u64, out_status: *mut i32) -> u64 {
    match invoke_sync(handle, 0, arg) {
        Ok(v) => {
            unsafe { out_status.write(0) };
            v
        }
        Err(e) => {
            unsafe { out_status.write(e) };
            0
        }
    }
}

/// The section-2 deadlock shape: a synchronous FFI call spawns a worker that
/// invokes a synchronous Dart callback, then joins. Because the caller isolates
/// itself, the callback cannot be pumped; with a timeout it returns `Err(4)`
/// instead of hanging forever.
#[no_mangle]
pub extern "C" fn ab_deadlock_shape(arg: u64, out_status: *mut i32) -> u64 {
    let worker = thread::spawn(move || invoke_sync(1, 0, arg));
    let result = worker.join().unwrap_or(Err(6));
    match result {
        Ok(v) => {
            unsafe { out_status.write(0) };
            v
        }
        Err(e) => {
            unsafe { out_status.write(e) };
            0
        }
    }
}

#[no_mangle]
pub extern "C" fn ab_ok() -> u64 {
    state().lock().unwrap().ok
}
#[no_mangle]
pub extern "C" fn ab_err() -> u64 {
    state().lock().unwrap().err
}
#[no_mangle]
pub extern "C" fn ab_timeouts() -> u64 {
    state().lock().unwrap().timeouts
}
#[no_mangle]
pub extern "C" fn ab_direct_hits() -> u64 {
    state().lock().unwrap().direct_hits
}
#[no_mangle]
pub extern "C" fn ab_queue_full() -> u64 {
    state().lock().unwrap().queue_full
}
