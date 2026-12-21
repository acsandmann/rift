use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::marker::PhantomData;
use std::ptr::{self, NonNull};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicUsize, Ordering};

use block2::RcBlock;
use objc2_application_services::{AXError, AXObserver, AXUIElement as RawAXUIElement};
use objc2_core_foundation::{
    CFAbsoluteTimeGetCurrent, CFRetained, CFRunLoop, CFRunLoopMode, CFRunLoopTimer, CFString,
    kCFRunLoopCommonModes,
};

use crate::sys::app::pid_t;
use crate::sys::axuielement::{AXUIElement, Error as AxError};

/// An observer for accessibility events.
pub struct Observer {
    callback: Callback,
    observer: Rc<CFRetained<AXObserver>>,
    subscriptions: Rc<RefCell<Subscriptions>>,
}

static_assertions::assert_not_impl_any!(Observer: Send);

/// Helper type for building an [`Observer`].
pub struct ObserverBuilder<F>(CFRetained<AXObserver>, PhantomData<F>);

type NotificationKey = (AXUIElement, &'static str);
type Subscriptions = HashMap<NotificationKey, Rc<SubscriptionContext>>;

thread_local! {
    static CALLBACKS: RefCell<HashMap<usize, Weak<SubscriptionContext>>> =
        RefCell::new(HashMap::new());
}
static NEXT_TOKEN: AtomicUsize = AtomicUsize::new(1);

struct SubscriptionContext {
    token: usize,
    registered: Cell<bool>,
    callback: Callback,
    data: Cell<usize>,
    notification: &'static str,
    generation: Cell<u64>,
}

impl SubscriptionContext {
    fn new(callback: Callback, notification: &'static str) -> Rc<Self> {
        let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        assert_ne!(token, 0, "AX callback tokens exhausted");
        let context = Rc::new(Self {
            token,
            registered: Cell::new(false),
            callback,
            data: Cell::new(0),
            notification,
            generation: Cell::new(0),
        });
        CALLBACKS.with(|callbacks| {
            callbacks.borrow_mut().insert(token, Rc::downgrade(&context));
        });
        context
    }

    fn invalidate_retry(&self) { self.generation.set(self.generation.get().wrapping_add(1)); }
}

impl Drop for SubscriptionContext {
    fn drop(&mut self) {
        let _ = CALLBACKS.try_with(|callbacks| callbacks.borrow_mut().remove(&self.token));
    }
}

#[derive(Clone)]
enum Callback {
    Data(Rc<dyn Fn(AXUIElement, usize)>),
    Notification(Rc<dyn Fn(AXUIElement, &'static str)>),
}

impl Observer {
    /// Creates a new observer for an app, given its `pid`.
    ///
    /// Note that you must call [`ObserverBuilder::install`] on the result of
    /// this function and supply a callback for the observer to have any effect.
    pub fn new<F: Fn(AXUIElement, usize) + 'static>(
        pid: pid_t,
    ) -> Result<ObserverBuilder<F>, AxError> {
        let mut observer_ptr: *mut AXObserver = ptr::null_mut();
        let status = unsafe {
            AXObserver::create(pid, Some(internal_callback), NonNull::from(&mut observer_ptr))
        };
        make_result(status)?;
        // SAFETY: AXObserverCreate transfers ownership of a non-null result.
        let observer =
            unsafe { CFRetained::from_raw(NonNull::new(observer_ptr).ok_or(AxError::NotFound)?) };
        Ok(ObserverBuilder(observer, PhantomData))
    }

    /// Creates an observer whose callback receives the notification name.
    ///
    /// This is useful for APIs such as Dock's expose notifications where the
    /// notification itself is the event payload rather than an opaque callback
    /// value supplied at registration time.
    pub fn new_with_notification<F: Fn(AXUIElement, &'static str) + 'static>(
        pid: pid_t,
    ) -> Result<ObserverBuilder<F>, AxError> {
        let mut observer_ptr: *mut AXObserver = ptr::null_mut();
        let status = unsafe {
            AXObserver::create(pid, Some(internal_callback), NonNull::from(&mut observer_ptr))
        };
        make_result(status)?;
        // SAFETY: AXObserverCreate transfers ownership of a non-null result.
        let observer =
            unsafe { CFRetained::from_raw(NonNull::new(observer_ptr).ok_or(AxError::NotFound)?) };
        Ok(ObserverBuilder(observer, PhantomData))
    }
}

impl<F: Fn(AXUIElement, usize) + 'static> ObserverBuilder<F> {
    /// Installs the observer with the supplied callback into the current
    /// thread's run loop.
    pub fn install(self, callback: F) -> Observer {
        self.install_inner(Callback::Data(Rc::new(callback)))
    }
}

impl<F: Fn(AXUIElement, &'static str) + 'static> ObserverBuilder<F> {
    /// Installs a callback that receives the registered notification name.
    pub fn install_with_notification(self, callback: F) -> Observer {
        self.install_inner(Callback::Notification(Rc::new(callback)))
    }
}

impl<F> ObserverBuilder<F> {
    fn install_inner(self, callback: Callback) -> Observer {
        let run_loop_source = unsafe { self.0.run_loop_source() };
        if let Some(run_loop) = CFRunLoop::current() {
            let mode: &CFRunLoopMode =
                unsafe { kCFRunLoopCommonModes.expect("kCFRunLoopCommonModes") };
            run_loop.add_source(Some(run_loop_source.as_ref()), Some(mode));
        }
        Observer {
            callback,
            observer: Rc::new(self.0),
            subscriptions: Rc::default(),
        }
    }
}

impl Observer {
    pub fn add_notification(
        &self,
        elem: &AXUIElement,
        notification: &'static str,
    ) -> Result<(), AxError> {
        self.add_notification_with_data(elem, notification, 0)
    }

    pub fn try_add_notification_with_data(
        &self,
        elem: &AXUIElement,
        notification: &'static str,
        data: usize,
    ) -> Result<(), AxError> {
        self.add_notification_inner(elem, notification, data, false)
    }

    pub fn add_notification_with_data(
        &self,
        elem: &AXUIElement,
        notification: &'static str,
        data: usize,
    ) -> Result<(), AxError> {
        self.add_notification_inner(elem, notification, data, true)
    }

    fn add_notification_inner(
        &self,
        elem: &AXUIElement,
        notification: &'static str,
        data: usize,
        retry_async: bool,
    ) -> Result<(), AxError> {
        let key = (elem.clone(), notification);
        let context = self
            .subscriptions
            .borrow_mut()
            .entry(key.clone())
            .or_insert_with(|| SubscriptionContext::new(self.callback.clone(), notification))
            .clone();
        context.data.set(data);
        context.invalidate_retry();
        let notification_cf = CFString::from_static_str(notification);
        let first = register(&self.observer, elem, &notification_cf, &context);
        if retry_async
            && first == AXError::CannotComplete
            && let Some(run_loop) = CFRunLoop::current()
        {
            let observer = Rc::downgrade(&self.observer);
            let subscriptions = Rc::downgrade(&self.subscriptions);
            let generation = context.generation.get();
            let context = Rc::downgrade(&context);
            let key = key.clone();
            let retry = RcBlock::new(move |_: *mut CFRunLoopTimer| {
                let (Some(observer), Some(subscriptions), Some(context)) =
                    (observer.upgrade(), subscriptions.upgrade(), context.upgrade())
                else {
                    return;
                };
                if context.generation.get() != generation {
                    return;
                }
                let status = register(&observer, &key.0, &notification_cf, &context);
                if status != AXError::Success && status != AXError::NotificationAlreadyRegistered {
                    tracing::debug!(?status, notification, "AX notification retry failed");
                    if !context.registered.get() {
                        subscriptions.borrow_mut().remove(&key);
                    }
                }
            });
            // Both the timer and the observer's callbacks run on the owner run loop.
            if let Some(timer) = unsafe {
                CFRunLoopTimer::with_handler(
                    None,
                    CFAbsoluteTimeGetCurrent() + 0.01,
                    0.,
                    0,
                    0,
                    Some(&retry),
                )
            } {
                run_loop.add_timer(Some(&timer), unsafe { kCFRunLoopCommonModes });
                return Ok(());
            }
        }
        if !context.registered.get() {
            self.subscriptions.borrow_mut().remove(&key);
        }
        make_result(first)
    }

    pub fn remove_notification(
        &self,
        elem: &AXUIElement,
        notification: &'static str,
    ) -> Result<(), AxError> {
        self.remove_notification_inner(elem, notification, false)
    }

    /// Retires a closed or superseded element even if its app no longer answers AX.
    pub fn retire_notification(
        &self,
        elem: &AXUIElement,
        notification: &'static str,
    ) -> Result<(), AxError> {
        self.remove_notification_inner(elem, notification, true)
    }

    fn remove_notification_inner(
        &self,
        elem: &AXUIElement,
        notification: &'static str,
        retire: bool,
    ) -> Result<(), AxError> {
        let key = (elem.clone(), notification);
        let Some(context) = self.subscriptions.borrow().get(&key).cloned() else {
            return Ok(());
        };
        context.invalidate_retry();
        let notification_cf = CFString::from_static_str(notification);
        let status = unsafe {
            self.observer.remove_notification(elem.as_concrete_TypeRef(), &notification_cf)
        };
        if retire
            || !context.registered.get()
            || matches!(
                status,
                AXError::Success
                    | AXError::NotificationNotRegistered
                    | AXError::InvalidUIElement
                    | AXError::InvalidUIElementObserver
            )
        {
            self.subscriptions.borrow_mut().remove(&key);
        }
        make_result(status)
    }
}

fn register(
    observer: &AXObserver,
    elem: &AXUIElement,
    notification: &CFString,
    context: &SubscriptionContext,
) -> AXError {
    let elem = elem.as_concrete_TypeRef();
    let data = ptr::without_provenance_mut(context.token);
    let mut status = unsafe { observer.add_notification(elem, notification, data) };
    if status == AXError::NotificationAlreadyRegistered && !context.registered.get() {
        // A failed native teardown may have left a retired token installed.
        // Replace it before treating this registration as active.
        status = unsafe { observer.remove_notification(elem, notification) };
        if matches!(status, AXError::Success | AXError::NotificationNotRegistered) {
            status = unsafe { observer.add_notification(elem, notification, data) };
        }
        if status == AXError::NotificationAlreadyRegistered {
            return AXError::CannotComplete;
        }
    }
    if status == AXError::Success {
        context.registered.set(true);
    }
    status
}

fn context_for_callback(data: *mut c_void) -> Option<Rc<SubscriptionContext>> {
    // AX can deliver a queued notification after unregistering. The refcon is
    // an opaque token, so a retired notification never touches freed memory.
    CALLBACKS
        .try_with(|callbacks| callbacks.borrow().get(&data.addr())?.upgrade())
        .ok()
        .flatten()
}

unsafe extern "C-unwind" fn internal_callback(
    _observer: NonNull<AXObserver>,
    elem: NonNull<RawAXUIElement>,
    _notif: NonNull<CFString>,
    data: *mut c_void,
) {
    let Some(ctx) = context_for_callback(data) else {
        return;
    };
    let elem = unsafe { AXUIElement::from_get_rule(elem.as_ptr()) };
    match &ctx.callback {
        Callback::Data(callback) => callback(elem, ctx.data.get()),
        Callback::Notification(callback) => callback(elem, ctx.notification),
    }
}

fn make_result(err: AXError) -> Result<(), AxError> {
    if err == AXError::Success {
        Ok(())
    } else {
        Err(AxError::Ax(err))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_callback_cannot_reach_a_replacement_subscription() {
        let received = Rc::new(Cell::new(None));
        let callback = Callback::Data(Rc::new({
            let received = received.clone();
            move |_, data| received.set(Some(data))
        }));
        let elem = AXUIElement::application(std::process::id() as pid_t);
        let name = "AXWindowCreated";
        let notification = CFString::from_static_str(name);
        let deliver = |token| unsafe {
            // The callback never reads the native observer pointer.
            internal_callback(
                NonNull::dangling(),
                elem.raw_ptr(),
                CFRetained::as_ptr(&notification),
                ptr::without_provenance_mut(token),
            )
        };

        let first = SubscriptionContext::new(callback.clone(), name);
        first.data.set(1);
        let old_token = first.token;
        deliver(old_token);
        assert_eq!(received.take(), Some(1));
        drop(first);

        let replacement = SubscriptionContext::new(callback, name);
        replacement.data.set(2);
        deliver(old_token);
        assert_eq!(received.take(), None);
        deliver(replacement.token);
        assert_eq!(received.take(), Some(2));
    }
}
