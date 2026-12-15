use std::ffi::{CStr, c_void};
use std::ops::Deref;
use std::ptr::NonNull;

use dispatchr::data::dispatch_release;
use dispatchr::queue::Unmanaged;
use dispatchr::source::{Unmanaged as Source, dispatch_source_type_t as DSrcTy};
use dispatchr::time::Time;
use nix::errno::Errno;
use nix::libc::pid_t;
use nix::sys::wait::waitpid;
use nix::unistd::Pid;
use once_cell::sync::OnceCell;

const DISPATCH_PROC_EXIT: usize = 0x8000_0000;

struct SerialQueue(*mut Unmanaged);

// Dispatch queues are thread-safe; each static owns its queue for the process lifetime.
unsafe impl Send for SerialQueue {}
unsafe impl Sync for SerialQueue {}

impl SerialQueue {
    fn new(label: &CStr, qos: u32) -> Self {
        let queue = unsafe {
            let attr = dispatch_queue_attr_make_with_qos_class(std::ptr::null_mut(), qos, 0);
            dispatch_queue_create(label.as_ptr(), attr)
        };
        assert!(!queue.is_null(), "dispatch queue creation failed");
        Self(queue)
    }
}

impl Deref for SerialQueue {
    type Target = Unmanaged;

    fn deref(&self) -> &Unmanaged { unsafe { &*self.0 } }
}

impl Drop for SerialQueue {
    fn drop(&mut self) { unsafe { dispatch_release(self.0.cast()) }; }
}

/// Elevates the current thread to `QOS_CLASS_USER_INTERACTIVE` so Apple Silicon
/// schedules animation presentation, display links, and AX dispatch on
/// Performance cores rather than Efficiency cores.
pub fn set_current_thread_user_interactive() {
    const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
    unsafe {
        pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
    }
}

/// Rare partial-lift deadlines, never per-frame recognition. Isolated from child reaping.
pub fn gesture_deadline_queue() -> &'static Unmanaged {
    static QUEUE: OnceCell<SerialQueue> = OnceCell::new();
    QUEUE.get_or_init(|| SerialQueue::new(c"rift.gesture-deadlines", 0x21)) // UserInteractive
}

fn reaper_queue() -> &'static Unmanaged {
    static QUEUE: OnceCell<SerialQueue> = OnceCell::new();
    QUEUE.get_or_init(|| SerialQueue::new(c"rift.child-reaper", 0x11)) // Utility
}

unsafe extern "C" {
    static _dispatch_source_type_proc: c_void;

    fn dispatch_after_f(
        when: Time,
        queue: *const Unmanaged,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );

    fn dispatch_set_context(object: *mut c_void, context: *mut c_void);

    fn dispatch_source_set_cancel_handler_f(
        source: *const Source,
        handler: extern "C" fn(*mut c_void),
    );

    fn dispatch_queue_attr_make_with_qos_class(
        attr: *mut c_void,
        qos: u32,
        relative_priority: i32,
    ) -> *mut c_void;

    fn dispatch_queue_create(label: *const i8, attr: *mut c_void) -> *mut Unmanaged;

    fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
}

#[inline]
fn dispatch_source_type_proc() -> DSrcTy {
    // SAFETY: dispatchr::source::dispatch_source_type_t is repr(transparent) over a pointer
    unsafe {
        let p = &_dispatch_source_type_proc as *const _ as *const c_void;
        std::mem::transmute::<*const c_void, DSrcTy>(p)
    }
}

pub trait DispatchExt {
    /// # Safety
    /// `context` must remain valid until `work` runs, and its use and destruction
    /// by `work` must be safe on this queue, including concurrent access elsewhere.
    unsafe fn after_f(&self, when: Time, context: *mut c_void, work: extern "C" fn(*mut c_void));
    fn after_f_s<T: Send + 'static>(&self, when: Time, context: T, work: fn(T));
}

impl DispatchExt for Unmanaged {
    unsafe fn after_f(&self, when: Time, context: *mut c_void, work: extern "C" fn(*mut c_void)) {
        unsafe { dispatch_after_f(when, self, context, work) }
    }

    fn after_f_s<T: Send + 'static>(&self, when: Time, context: T, work: fn(T)) {
        extern "C" fn trampoline<T>(ctx: *mut c_void) {
            let ctx = unsafe { Box::from_raw(ctx as *mut (T, fn(T))) };
            let (context, work) = *ctx;
            work(context);
        }
        let ctx = Box::into_raw(Box::new((context, work))) as *mut c_void;
        // The owned Send + 'static context is reclaimed exactly once by GCD.
        unsafe { self.after_f(when, ctx, trampoline::<T>) };
    }
}

/// Ownership of a kernel process-exit watch. Dropping it cancels the watch.
#[must_use = "dropping the watch cancels process-exit notifications"]
pub struct ProcessExitWatch(NonNull<Source>);

impl Drop for ProcessExitWatch {
    fn drop(&mut self) {
        unsafe {
            self.0.as_ref().cancel();
            dispatch_release(self.0.as_ptr().cast());
        }
    }
}

/// Runs `exited` once on the reaper queue, including when the process is already gone.
pub fn on_proc_exit<F: FnOnce() + Send + 'static>(pid: pid_t, exited: F) -> ProcessExitWatch {
    ProcessExitWatch(process_exit_source(pid, exited, false))
}

pub(crate) fn reap_on_exit_proc(pid: pid_t) {
    process_exit_source(
        pid,
        move || loop {
            match waitpid(Pid::from_raw(pid), None) {
                Ok(_) | Err(Errno::ECHILD) => break,
                Err(Errno::EINTR) => continue,
                Err(error) => {
                    tracing::warn!(pid, %error, "Could not reap child process");
                    break;
                }
            }
        },
        true,
    );
}

fn process_exit_source<F: FnOnce() + Send + 'static>(
    pid: pid_t,
    exited: F,
    detached: bool,
) -> NonNull<Source> {
    struct Context<F> {
        source: NonNull<Source>,
        exited: Option<F>,
        detached: bool,
    }

    extern "C" fn handle_exit<F: FnOnce()>(ctx: *mut c_void) {
        let ctx = unsafe { &mut *ctx.cast::<Context<F>>() };
        // GCD runs cancellation cleanup on the same queue after this handler returns.
        unsafe { ctx.source.as_ref().cancel() };
        if let Some(exited) = ctx.exited.take() {
            exited();
        }
    }

    extern "C" fn release_context<F>(ctx: *mut c_void) {
        let ctx = unsafe { Box::from_raw(ctx.cast::<Context<F>>()) };
        if ctx.detached {
            // Detached child reapers give the cancel handler the source's creation reference.
            unsafe { dispatch_release(ctx.source.as_ptr().cast()) };
        }
    }

    assert!(pid > 0);
    let source = NonNull::new(Source::create(
        dispatch_source_type_proc(),
        pid as _,
        DISPATCH_PROC_EXIT,
        reaper_queue(),
    ))
    .expect("create process exit source");
    let ctx = Box::into_raw(Box::new(Context {
        source,
        exited: Some(exited),
        detached,
    }))
    .cast();
    unsafe {
        dispatch_set_context(source.as_ptr().cast(), ctx);
        dispatch_source_set_cancel_handler_f(source.as_ptr(), release_context::<F>);
        source.as_ref().set_event_handler_f(handle_exit::<F>);
        source.as_ref().resume();
    }
    source
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::Duration;

    use super::*;

    #[test]
    fn cancelling_process_exit_watch_releases_callback() {
        let (exited, events) = mpsc::channel();
        let watch = on_proc_exit(std::process::id() as pid_t, move || {
            _ = exited.send(());
        });
        drop(watch);
        assert_eq!(
            events.recv_timeout(Duration::from_secs(2)),
            Err(RecvTimeoutError::Disconnected)
        );
    }
}
