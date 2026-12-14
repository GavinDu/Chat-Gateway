//! Shared per-command V8 watchdog for the CDP server.
//!
//! One long-lived watchdog thread bounds every in-flight V8 command with a
//! deadline, instead of spawning and joining a thread per command (which adds
//! ~240us per command on the hot dispatch path). `arm` and `disarm` are a mutex
//! plus a condvar notify, in the low microseconds.
//!
//! With the thread-per-connection server (issue #430) several connections can
//! have a command armed at the same time (one isolate per connection, each on
//! its own OS thread), so a single global slot would let one connection's arm
//! overwrite another's and leave that command unbounded. The watchdog therefore
//! tracks a set of armed slots keyed by a monotonic generation, fires whichever
//! have overrun, and terminates each through its thread-safe `IsolateHandle`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::runtime::IsolateHandle;

struct Slot {
    deadline: Instant,
    handle: IsolateHandle,
    fired: Arc<AtomicBool>,
}

struct Shared {
    // (armed slots keyed by generation, monotonic generation counter)
    state: Mutex<(HashMap<u64, Slot>, u64)>,
    cv: Condvar,
}

static SHARED: OnceLock<Arc<Shared>> = OnceLock::new();

fn shared() -> &'static Arc<Shared> {
    SHARED.get_or_init(|| {
        let s = Arc::new(Shared {
            state: Mutex::new((HashMap::new(), 0)),
            cv: Condvar::new(),
        });
        let worker = s.clone();
        std::thread::Builder::new()
            .name("cdp-watchdog".into())
            .spawn(move || watchdog_loop(worker))
            .expect("spawn cdp watchdog");
        s
    })
}

fn watchdog_loop(s: Arc<Shared>) {
    let mut guard = s.state.lock().unwrap();
    loop {
        let now = Instant::now();
        // Terminate every slot that has overrun its deadline. The dispatcher's
        // `disarm` will observe `fired` and clear the V8 termination flag before
        // that isolate runs its next command.
        let expired: Vec<u64> = guard
            .0
            .iter()
            .filter(|(_, slot)| slot.deadline <= now)
            .map(|(gen, _)| *gen)
            .collect();
        for gen in expired {
            if let Some(slot) = guard.0.remove(&gen) {
                slot.fired.store(true, Ordering::SeqCst);
                // A native op does not service V8 interrupts, so the stack
                // capture below cannot run until it returns. Record which
                // synchronous op (if any) is executing right now.
                if let Some((op, started)) = current_native_op() {
                    tracing::warn!(
                        op,
                        op_elapsed_ms = started.elapsed().as_millis() as u64,
                        "V8 watchdog overrun inside a native op"
                    );
                }
                // Record which script frames were running before the task is
                // killed, so an overrun can be attributed. The interrupt runs
                // on the isolate's own thread at its next interrupt check;
                // give it a brief window before termination pre-empts it.
                STACK_CAPTURE_PENDING.store(true, Ordering::SeqCst);
                if slot
                    .handle
                    .request_interrupt(log_overrun_stack, std::ptr::null_mut())
                {
                    std::thread::sleep(OVERRUN_STACK_WINDOW);
                }
                // An interrupt that only runs after termination (the task was
                // inside a native op) would capture whatever runs next, not
                // the overrun; close the window so it logs nothing (#1878).
                STACK_CAPTURE_PENDING.store(false, Ordering::SeqCst);
                slot.handle.terminate_execution();
            }
        }
        // Sleep until the nearest remaining deadline, or until arm/disarm wakes
        // us. The worker holds the lock until it waits, so a notify cannot be
        // lost into the void.
        let next = guard
            .0
            .values()
            .map(|slot| slot.deadline.saturating_duration_since(now))
            .min();
        guard = match next {
            None => s.cv.wait(guard).unwrap(),
            Some(dur) => s.cv.wait_timeout(guard, dur).unwrap().0,
        };
    }
}

/// Handle to an armed command; pass to [`disarm`].
pub struct Armed {
    gen: u64,
    fired: Arc<AtomicBool>,
}

/// Arm the shared watchdog for the current command. If the isolate is still
/// executing `budget` later, it is terminated. O(1), no thread spawn. Safe to
/// call concurrently from several connections: each command gets its own slot.
pub fn arm(handle: IsolateHandle, budget: Duration) -> Armed {
    let s = shared();
    let mut guard = s.state.lock().unwrap();
    guard.1 += 1;
    let gen = guard.1;
    let fired = Arc::new(AtomicBool::new(false));
    guard.0.insert(
        gen,
        Slot {
            deadline: Instant::now() + budget,
            handle,
            fired: fired.clone(),
        },
    );
    s.cv.notify_one();
    Armed { gen, fired }
}

/// Disarm the command's watchdog. Returns true if it had already fired
/// (terminated the isolate), in which case the caller must clear the V8
/// termination flag before the next command runs.
pub fn disarm(armed: Armed) -> bool {
    let s = shared();
    let mut guard = s.state.lock().unwrap();
    guard.0.remove(&armed.gen);
    // Wake the worker so it recomputes its sleep if we removed the nearest slot.
    s.cv.notify_one();
    armed.fired.load(Ordering::SeqCst)
}

/// Set while a stack-capture interrupt may still describe the overrunning
/// task; the interrupt only logs if it runs inside that window.
static STACK_CAPTURE_PENDING: AtomicBool = AtomicBool::new(false);

/// How long the watchdog waits for the stack-capture interrupt to run.
const OVERRUN_STACK_WINDOW: Duration = Duration::from_millis(150);
/// Frames recorded per overrun.
const OVERRUN_STACK_FRAMES: usize = 12;

/// Log the currently executing JavaScript frames of an overrunning task:
/// function name, script file name (path tail, no query or fragment) and
/// line:column. Never script source, arguments or page content.
extern "C" fn log_overrun_stack(
    isolate: deno_core::v8::UnsafeRawIsolatePtr,
    _data: *mut std::ffi::c_void,
) {
    if !STACK_CAPTURE_PENDING.swap(false, Ordering::SeqCst) {
        return;
    }
    match current_frames(isolate) {
        Some(frames) => tracing::warn!(frames = %frames, "V8 watchdog overrun stack"),
        None => tracing::warn!("V8 watchdog overrun: no JavaScript stack available"),
    }
}

/// Bounded, content-free description of the isolate's executing frames.
/// Must run on the isolate's own thread (inside an interrupt callback).
fn current_frames(isolate: deno_core::v8::UnsafeRawIsolatePtr) -> Option<String> {
    use deno_core::v8;
    let mut isolate = unsafe { v8::Isolate::from_raw_isolate_ptr(isolate) };
    v8::scope!(let handle_scope, &mut isolate);
    // SAFETY: `HandleScope<()>` and `HandleScope<Context>` differ only in a
    // phantom context parameter (the binding asserts identical layout). The
    // calls below use only the isolate pointer (stack trace, frames, string
    // conversion) and never read the scope's context.
    let scope: &v8::PinScope<'_, '_> = unsafe { std::mem::transmute(&*handle_scope) };
    let stack = v8::StackTrace::current_stack_trace(scope, OVERRUN_STACK_FRAMES)?;
    let mut frames = Vec::new();
    for index in 0..stack.get_frame_count() {
        let Some(frame) = stack.get_frame(scope, index) else {
            continue;
        };
        let function = frame
            .get_function_name(scope)
            .map(|name| name.to_rust_string_lossy(scope))
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "<anonymous>".to_owned());
        let script = frame
            .get_script_name_or_source_url(scope)
            .map(|name| script_tail(&name.to_rust_string_lossy(scope)))
            .unwrap_or_else(|| "<unknown>".to_owned());
        frames.push(format!(
            "{}@{}:{}:{}",
            truncate(&function, 48),
            script,
            frame.get_line_number(),
            frame.get_column()
        ));
    }
    if frames.is_empty() {
        return None;
    }
    Some(frames.join(" < "))
}

/// Isolates a host-side stall sampler may ask for their stack (#1912).
/// Handles of disposed isolates are dropped when an interrupt request fails.
/// Each handle is kept with the thread that created (and runs) its isolate.
static STALL_ISOLATES: Mutex<Vec<(std::thread::ThreadId, IsolateHandle)>> = Mutex::new(Vec::new());
/// Open only while a stall snapshot waits for the executing isolate.
static STALL_CAPTURE_PENDING: AtomicBool = AtomicBool::new(false);

/// Register a runtime's isolate, owned by the calling thread, for
/// [`log_stall_snapshot`].
pub fn register_stall_isolate(handle: IsolateHandle) {
    if let Ok(mut isolates) = STALL_ISOLATES.lock() {
        isolates.push((std::thread::current().id(), handle));
    }
}

/// Describe what a stalled isolate thread is doing, without stopping it.
/// Call from another thread while `thread` is blocked. Logs the
/// synchronous native op in progress (if any) and asks every isolate owned by
/// `thread` for its current frames: only an isolate that is executing
/// JavaScript services the interrupt inside the window, so the logged stack
/// is the blocking one. Names only: function, script path tail, line:column.
pub fn log_stall_snapshot(thread: std::thread::ThreadId, stalled_for: Duration) {
    let stalled_ms = stalled_for.as_millis() as u64;
    if let Some((op, started)) = current_native_op() {
        tracing::warn!(
            op,
            op_elapsed_ms = started.elapsed().as_millis() as u64,
            stalled_ms,
            "browser stall inside a native op"
        );
    }
    STALL_CAPTURE_PENDING.store(true, Ordering::SeqCst);
    if let Ok(mut isolates) = STALL_ISOLATES.lock() {
        // Interrupting a disposed isolate fails; that prunes its handle.
        isolates.retain(|(owner, handle)| {
            *owner != thread || handle.request_interrupt(log_stall_stack, std::ptr::null_mut())
        });
    }
    std::thread::sleep(OVERRUN_STACK_WINDOW);
    if STALL_CAPTURE_PENDING.swap(false, Ordering::SeqCst) {
        tracing::warn!(stalled_ms, "browser stall: no JavaScript executing (native or host code)");
    }
}

extern "C" fn log_stall_stack(
    isolate: deno_core::v8::UnsafeRawIsolatePtr,
    _data: *mut std::ffi::c_void,
) {
    if !STALL_CAPTURE_PENDING.swap(false, Ordering::SeqCst) {
        return;
    }
    match current_frames(isolate) {
        Some(frames) => tracing::warn!(frames = %frames, "browser stall stack"),
        None => tracing::warn!("browser stall: isolate interrupted outside JavaScript"),
    }
}

/// Last path segment of a script URL, without query or fragment. Inline
/// and eval scripts keep a bounded marker.
fn script_tail(url: &str) -> String {
    let without_suffix = url.split(['?', '#']).next().unwrap_or_default();
    if without_suffix.starts_with("data:") {
        return "<data-url>".to_owned();
    }
    let tail = without_suffix
        .rsplit('/')
        .find(|segment| !segment.is_empty())
        .unwrap_or("<inline>");
    truncate(tail, 64)
}

fn truncate(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

#[cfg(test)]
mod overrun_stack_tests {
    use super::script_tail;

    #[test]
    fn script_names_keep_only_a_bounded_path_tail() {
        assert_eq!(
            script_tail("https://cdn.example/assets/app.123.js?token=secret#x"),
            "app.123.js"
        );
        assert_eq!(script_tail("data:text/javascript,alert(1)"), "<data-url>");
        assert_eq!(script_tail(""), "<inline>");
        assert_eq!(script_tail("https://chatgpt.com/"), "chatgpt.com");
    }
}

/// Stack of synchronous native ops currently executing (an op can call back
/// into JavaScript that calls another op). Names are static op identifiers.
static NATIVE_OPS: Mutex<Vec<(&'static str, Instant)>> = Mutex::new(Vec::new());

/// Op-metrics factory recording entry and exit of synchronous ops, so a
/// watchdog overrun inside native code can be attributed. Async ops never
/// block the isolate and are not tracked.
pub fn native_op_tracker() -> deno_core::OpMetricsFactoryFn {
    Box::new(|_id, _count, decl| {
        if decl.is_async {
            return None;
        }
        let name = decl.name;
        Some(std::rc::Rc::new(
            move |_ctx, event, _source| match event {
                deno_core::OpMetricsEvent::Dispatched => {
                    if let Ok(mut ops) = NATIVE_OPS.lock() {
                        ops.push((name, Instant::now()));
                    }
                }
                deno_core::OpMetricsEvent::Completed | deno_core::OpMetricsEvent::Error => {
                    if let Ok(mut ops) = NATIVE_OPS.lock() {
                        ops.pop();
                    }
                }
                _ => {}
            },
        ))
    })
}

fn current_native_op() -> Option<(&'static str, Instant)> {
    NATIVE_OPS.lock().ok()?.last().copied()
}
