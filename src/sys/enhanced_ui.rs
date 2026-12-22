use std::time::{Duration, Instant};

use objc2_app_kit::NSWorkspace;
use objc2_application_services::AXError;
use tracing::debug;

use crate::sys::axuielement::{AXUIElement, Error as AxError};

const ATTRIBUTE: &str = "AXEnhancedUserInterface";
/// Short TTL for an observed `false` value: skips redundant synchronous AX
/// probes across animation frames and rapid consecutive bursts. Cache hits do
/// not extend it.
const CONFIRMED_OFF_TTL: Duration = Duration::from_millis(500);
/// Idle time before restoring `AXEnhancedUserInterface = true` after the last
/// active write/animation lease ends. Prevents Chromium/Gecko/Electron from
/// tearing down and rebuilding their accessibility trees between window
/// commands a second or two apart.
const DEFERRED_RESTORE_DELAY: Duration = Duration::from_secs(3);

#[derive(Debug, Default)]
pub struct EnhancedUi {
    depth: usize,
    suppression: Suppression,
    confirmed_off_until: Option<Instant>,
    restore_at: Option<Instant>,
    restore_retried: bool,
    // Survives lease bursts so a pending restore is never forgotten.
    disabled_by_us: bool,
    unsupported: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
enum Suppression {
    #[default]
    Inactive,
    Active,
    Uncertain,
}

trait EnhancedUiTarget {
    fn bool_attribute(&self, name: &'static str) -> Result<bool, AxError>;
    fn set_bool_attribute(&self, name: &'static str, value: bool) -> Result<(), AxError>;
}

impl EnhancedUiTarget for AXUIElement {
    fn bool_attribute(&self, name: &'static str) -> Result<bool, AxError> {
        AXUIElement::bool_attribute(self, name)
    }

    fn set_bool_attribute(&self, name: &'static str, value: bool) -> Result<(), AxError> {
        AXUIElement::set_bool_attribute(self, name, value)
    }
}

fn assistive_technology_active() -> bool {
    if cfg!(test) {
        return false;
    }
    let workspace = NSWorkspace::sharedWorkspace();
    workspace.isVoiceOverEnabled() || workspace.isSwitchControlEnabled()
}

impl EnhancedUi {
    /// Apps can publish EUI when they open a window. Recheck support on the
    /// next write without disturbing any active suppression.
    pub fn invalidate_support_cache(&mut self) {
        self.unsupported = false;
        self.confirmed_off_until = None;
    }

    /// Check once per write burst while support or suppression is uncertain.
    pub fn acquire(&mut self, app: &AXUIElement) {
        self.acquire_target(app, Instant::now(), assistive_technology_active);
    }

    fn acquire_target(
        &mut self,
        app: &impl EnhancedUiTarget,
        now: Instant,
        assistive_technology_active: impl FnOnce() -> bool,
    ) {
        self.depth += 1;
        self.restore_at = None;
        self.restore_retried = false;
        if self.depth > 1 && self.suppression == Suppression::Active {
            return;
        }

        if assistive_technology_active() {
            self.try_restore(app);
            return;
        }

        if self.unsupported {
            return;
        }

        if self.suppression == Suppression::Inactive
            && self.confirmed_off_until.is_some_and(|until| now < until)
        {
            self.suppression = Suppression::Active;
            return;
        }

        match app.bool_attribute(ATTRIBUTE) {
            Ok(true) => {
                self.confirmed_off_until = None;
                match set_enabled(app, false) {
                    Ok(()) => {
                        self.suppression = Suppression::Active;
                        self.disabled_by_us = true;
                        self.confirmed_off_until = Some(now + CONFIRMED_OFF_TTL);
                    }
                    Err(AxError::Ax(AXError::AttributeUnsupported)) => self.unsupported = true,
                    Err(AxError::NotFound) => {}
                    Err(err) => {
                        self.suppression = Suppression::Uncertain;
                        self.disabled_by_us = true;
                        debug!(?err, "Could not confirm Enhanced UI was disabled");
                    }
                }
            }
            Ok(false) => {
                self.suppression = Suppression::Active;
                self.confirmed_off_until = Some(now + CONFIRMED_OFF_TTL);
            }
            Err(AxError::Ax(AXError::AttributeUnsupported)) => {
                self.confirmed_off_until = None;
                self.unsupported = true;
            }
            Err(AxError::NotFound) => {}
            Err(err) => debug!(?err, "Could not read Enhanced UI"),
        }
    }

    /// Keep the current batch's suppression alive across animation samples.
    pub fn retain(&mut self) {
        debug_assert!(self.depth > 0);
        self.depth += 1;
        self.restore_at = None;
    }

    /// Immediately restores EUI once the last lease is released.
    pub fn release(&mut self, app: &AXUIElement) { self.release_target(app); }

    /// Releases a lease and schedules EUI restoration after `DEFERRED_RESTORE_DELAY`
    /// so back-to-back window operations don't thrash browser/Electron AX trees.
    pub fn release_deferred(&mut self) { self.release_deferred_at(Instant::now()); }

    fn release_deferred_at(&mut self, now: Instant) {
        if self.depth == 0 {
            return;
        }

        self.depth -= 1;
        if self.depth == 0 {
            self.suppression = Suppression::Inactive;
            if self.disabled_by_us {
                self.restore_at = Some(now + DEFERRED_RESTORE_DELAY);
            }
        }
    }

    pub fn restore_deadline(&self) -> Option<Instant> {
        (self.depth == 0).then_some(self.restore_at).flatten()
    }

    pub fn flush_deferred_restore(&mut self, app: &AXUIElement, now: Instant) {
        self.flush_deferred_restore_target(app, now);
    }

    fn flush_deferred_restore_target(&mut self, app: &impl EnhancedUiTarget, now: Instant) {
        if self.depth == 0 && self.restore_at.is_some_and(|at| now >= at) {
            self.restore_at = None;
            self.try_restore(app);
            // A transient AX error left EUI off. Retry once; an unresponsive app must
            // not keep the timer running.
            if self.disabled_by_us && !self.restore_retried {
                self.restore_retried = true;
                self.restore_at = Some(now + DEFERRED_RESTORE_DELAY);
            }
        }
    }

    fn release_target(&mut self, app: &impl EnhancedUiTarget) {
        if self.depth == 0 {
            return;
        }

        self.depth -= 1;
        if self.depth == 0 {
            self.restore_at = None;
            self.try_restore(app);
        }
    }

    pub fn restore_if_needed(&mut self, app: &AXUIElement) {
        self.depth = 0;
        self.restore_at = None;
        self.try_restore(app);
    }

    fn try_restore(&mut self, app: &impl EnhancedUiTarget) {
        if !self.disabled_by_us {
            self.suppression = Suppression::Inactive;
            return;
        }

        self.confirmed_off_until = None;
        match set_enabled(app, true) {
            Ok(()) => {
                self.suppression = Suppression::Inactive;
                self.disabled_by_us = false;
                self.unsupported = false;
            }
            Err(AxError::Ax(AXError::AttributeUnsupported)) => {
                self.suppression = Suppression::Inactive;
                self.disabled_by_us = false;
                self.unsupported = true;
            }
            Err(AxError::NotFound) => {
                self.suppression = Suppression::Inactive;
                self.disabled_by_us = false;
            }
            Err(err) => {
                self.suppression = Suppression::Uncertain;
                debug!(?err, "Could not confirm Enhanced UI was restored");
            }
        }
    }
}

fn set_enabled(app: &impl EnhancedUiTarget, enabled: bool) -> Result<(), AxError> {
    match app.set_bool_attribute(ATTRIBUTE, enabled) {
        // Firefox can apply the change while returning NotImplemented.
        Err(AxError::Ax(AXError::NotImplemented))
            if app.bool_attribute(ATTRIBUTE).is_ok_and(|actual| actual == enabled) =>
        {
            Ok(())
        }
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;

    struct FakeApp {
        enabled: RefCell<Result<bool, AxError>>,
        write_error: RefCell<Option<AxError>>,
        reads: Cell<usize>,
        writes: RefCell<Vec<bool>>,
    }

    impl FakeApp {
        fn new(enabled: Result<bool, AxError>) -> Self {
            Self {
                enabled: RefCell::new(enabled),
                write_error: RefCell::new(None),
                reads: Cell::new(0),
                writes: RefCell::new(Vec::new()),
            }
        }
    }

    impl EnhancedUiTarget for FakeApp {
        fn bool_attribute(&self, _name: &'static str) -> Result<bool, AxError> {
            self.reads.set(self.reads.get() + 1);
            self.enabled.borrow().clone()
        }

        fn set_bool_attribute(&self, _name: &'static str, value: bool) -> Result<(), AxError> {
            self.writes.borrow_mut().push(value);
            if let Some(err) = self.write_error.borrow().clone() {
                return Err(err);
            }
            *self.enabled.borrow_mut() = Ok(value);
            Ok(())
        }
    }

    #[test]
    fn confirmed_off_is_not_requeried_during_an_animation_burst_or_short_ttl() {
        let app = FakeApp::new(Ok(false));
        let mut eui = EnhancedUi::default();
        let t0 = Instant::now();

        eui.acquire_target(&app, t0, || false);
        eui.retain();
        eui.release_target(&app);
        assert_eq!(app.reads.get(), 1);
        assert!(app.writes.borrow().is_empty());

        for _ in 0..10 {
            eui.acquire_target(&app, t0 + Duration::from_millis(8), || {
                unreachable!("nested leases must not recheck assistive technology")
            });
            eui.release_target(&app);
        }
        assert_eq!(app.reads.get(), 1);
        assert!(app.writes.borrow().is_empty());

        eui.release_target(&app);
        assert!(app.writes.borrow().is_empty());

        // Rapid bursts within the TTL reuse the confirmed value without extending it.
        for ms in [200, 400] {
            eui.acquire_target(&app, t0 + Duration::from_millis(ms), || false);
            eui.release_target(&app);
        }
        assert_eq!(app.reads.get(), 1);

        // Once the TTL expires, a later burst re-checks once in case the app enabled EUI.
        *app.enabled.borrow_mut() = Ok(true);
        eui.acquire_target(&app, t0 + CONFIRMED_OFF_TTL + Duration::from_millis(1), || false);
        assert_eq!(app.reads.get(), 2);
        assert_eq!(*app.writes.borrow(), vec![false]);
        eui.release_target(&app);
        assert_eq!(*app.writes.borrow(), vec![false, true]);
    }

    #[test]
    fn deferred_restore_coalesces_back_to_back_bursts_and_restores_after_cooldown() {
        let app = FakeApp::new(Ok(true));
        let mut eui = EnhancedUi::default();
        let t0 = Instant::now();

        // First burst disables EUI and schedules a deferred restore.
        eui.acquire_target(&app, t0, || false);
        eui.release_deferred_at(t0);
        assert_eq!(app.reads.get(), 1);
        assert_eq!(*app.writes.borrow(), vec![false]);
        assert_eq!(eui.restore_deadline(), Some(t0 + DEFERRED_RESTORE_DELAY));

        // Second burst arriving 100 ms later cancels the restore and avoids toggling EUI.
        let t1 = t0 + Duration::from_millis(100);
        eui.acquire_target(&app, t1, || false);
        assert_eq!(eui.restore_deadline(), None);
        assert_eq!(app.reads.get(), 1);
        assert_eq!(*app.writes.borrow(), vec![false]);
        eui.release_deferred_at(t1);
        assert_eq!(eui.restore_deadline(), Some(t1 + DEFERRED_RESTORE_DELAY));

        // Early flush does nothing; once the cooldown elapses, EUI restores cleanly.
        eui.flush_deferred_restore_target(&app, t1 + Duration::from_millis(100));
        assert_eq!(*app.writes.borrow(), vec![false]);
        eui.flush_deferred_restore_target(&app, t1 + DEFERRED_RESTORE_DELAY);
        assert_eq!(*app.writes.borrow(), vec![false, true]);
        assert_eq!(eui.restore_deadline(), None);
    }

    #[test]
    fn assistive_technology_restores_eui_despite_a_cached_off_value() {
        let app = FakeApp::new(Ok(true));
        let mut eui = EnhancedUi::default();
        let t0 = Instant::now();

        eui.acquire_target(&app, t0, || false);
        eui.release_deferred_at(t0);
        assert_eq!(*app.writes.borrow(), vec![false]);

        let t1 = t0 + Duration::from_millis(20);
        eui.acquire_target(&app, t1, || true);
        eui.release_deferred_at(t1);
        assert_eq!(*app.writes.borrow(), vec![false, true]);
        assert_eq!(eui.restore_deadline(), None);

        // The earlier confirmation is stale once EUI is back on.
        eui.acquire_target(&app, t1 + Duration::from_millis(10), || false);
        assert_eq!(*app.writes.borrow(), vec![false, true, false]);
    }

    #[test]
    fn transient_read_errors_retry_on_subsequent_frames() {
        let app = FakeApp::new(Err(AxError::Ax(AXError::CannotComplete)));
        let mut eui = EnhancedUi::default();
        let t0 = Instant::now();

        eui.acquire_target(&app, t0, || false);
        eui.retain();
        eui.release_target(&app);
        assert_eq!(app.reads.get(), 1);

        *app.enabled.borrow_mut() = Ok(true);
        eui.acquire_target(&app, t0 + Duration::from_millis(8), || false);
        assert_eq!(app.reads.get(), 2);
        assert_eq!(*app.writes.borrow(), vec![false]);
        eui.release_target(&app);
        eui.release_target(&app);
        assert_eq!(*app.writes.borrow(), vec![false, true]);
    }

    #[test]
    fn failed_deferred_restore_retries_once_until_the_next_burst() {
        let app = FakeApp::new(Ok(true));
        let mut eui = EnhancedUi::default();
        let t0 = Instant::now();

        eui.acquire_target(&app, t0, || false);
        eui.release_deferred_at(t0);

        *app.write_error.borrow_mut() = Some(AxError::Ax(AXError::CannotComplete));
        let retry = t0 + DEFERRED_RESTORE_DELAY * 2;
        eui.flush_deferred_restore_target(&app, t0 + DEFERRED_RESTORE_DELAY);
        assert_eq!(eui.restore_deadline(), Some(retry));
        eui.flush_deferred_restore_target(&app, retry);
        assert_eq!(eui.restore_deadline(), None);

        // The next burst still remembers that Rift turned EUI off.
        *app.write_error.borrow_mut() = None;
        eui.acquire_target(&app, retry, || false);
        eui.release_deferred_at(retry);
        eui.flush_deferred_restore_target(&app, retry + DEFERRED_RESTORE_DELAY);
        assert_eq!(*app.writes.borrow(), vec![false, true, true, true]);
        assert_eq!(eui.restore_deadline(), None);
    }
}
