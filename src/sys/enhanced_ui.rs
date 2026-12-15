use std::time::{Duration, Instant};

use objc2_application_services::AXError;
use tracing::debug;

use crate::sys::axuielement::{AXUIElement, Error as AxError};

const ATTRIBUTE: &str = "AXEnhancedUserInterface";
/// Short TTL for an observed `false` value: skips redundant synchronous AX
/// probes across animation frames and rapid consecutive bursts while still
/// noticing if assistive tech turns Enhanced UI on shortly afterward.
const CONFIRMED_OFF_TTL: Duration = Duration::from_millis(500);

#[derive(Debug, Default)]
pub struct EnhancedUi {
    depth: usize,
    suppression: Suppression,
    confirmed_off_until: Option<Instant>,
    unsupported: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
enum Suppression {
    #[default]
    Inactive,
    /// Confirmed disabled by the app for the active lease burst; no restore needed.
    ConfirmedOff,
    Disabled,
    RestorePending,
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

impl EnhancedUi {
    /// Apps can publish EUI when they open a window. Recheck support on the
    /// next write without disturbing any active suppression.
    pub fn invalidate_support_cache(&mut self) {
        self.unsupported = false;
        self.confirmed_off_until = None;
    }

    /// Check once per write burst while support or suppression is uncertain.
    pub fn acquire(&mut self, app: &AXUIElement) { self.acquire_target(app, Instant::now()); }

    fn acquire_target(&mut self, app: &impl EnhancedUiTarget, now: Instant) {
        self.depth += 1;
        if self.unsupported
            || matches!(
                self.suppression,
                Suppression::Disabled | Suppression::ConfirmedOff
            )
        {
            return;
        }
        if self.suppression == Suppression::Inactive
            && self.confirmed_off_until.is_some_and(|until| now < until)
        {
            self.suppression = Suppression::ConfirmedOff;
            return;
        }

        match app.bool_attribute(ATTRIBUTE) {
            Ok(true) => {
                self.confirmed_off_until = None;
                match set_enabled(app, false) {
                    Ok(()) => self.suppression = Suppression::Disabled,
                    Err(AxError::Ax(AXError::AttributeUnsupported)) => self.unsupported = true,
                    Err(AxError::NotFound) => {}
                    Err(err) => {
                        // An AX setter can apply its change despite an error.
                        self.suppression = Suppression::RestorePending;
                        debug!(?err, "Could not confirm Enhanced UI was disabled");
                    }
                }
            }
            Ok(false) if self.suppression == Suppression::RestorePending => {
                self.confirmed_off_until = None;
                self.suppression = Suppression::Disabled;
            }
            Ok(false) => {
                self.suppression = Suppression::ConfirmedOff;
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
    }

    pub fn release(&mut self, app: &AXUIElement) { self.release_target(app); }

    fn release_target(&mut self, app: &impl EnhancedUiTarget) {
        if self.depth == 0 {
            return;
        }

        self.depth -= 1;
        if self.depth == 0 {
            self.try_restore(app);
        }
    }

    pub fn restore_if_needed(&mut self, app: &AXUIElement) {
        self.depth = 0;
        self.try_restore(app);
    }

    fn try_restore(&mut self, app: &impl EnhancedUiTarget) {
        match self.suppression {
            Suppression::Inactive => return,
            Suppression::ConfirmedOff => {
                self.suppression = Suppression::Inactive;
                return;
            }
            Suppression::Disabled | Suppression::RestorePending => {}
        }

        match set_enabled(app, true) {
            Ok(()) => {
                self.suppression = Suppression::Inactive;
                self.unsupported = false;
            }
            Err(AxError::Ax(AXError::AttributeUnsupported)) => {
                self.suppression = Suppression::Inactive;
                self.unsupported = true;
            }
            Err(AxError::NotFound) => self.suppression = Suppression::Inactive,
            Err(err) => {
                self.suppression = Suppression::RestorePending;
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
        reads: Cell<usize>,
        writes: RefCell<Vec<bool>>,
    }

    impl FakeApp {
        fn new(enabled: Result<bool, AxError>) -> Self {
            Self {
                enabled: RefCell::new(enabled),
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
            *self.enabled.borrow_mut() = Ok(value);
            Ok(())
        }
    }

    #[test]
    fn confirmed_off_is_not_requeried_during_an_animation_burst_or_short_ttl() {
        let app = FakeApp::new(Ok(false));
        let mut eui = EnhancedUi::default();
        let t0 = Instant::now();

        eui.acquire_target(&app, t0);
        eui.retain();
        eui.release_target(&app);
        assert_eq!(app.reads.get(), 1);
        assert!(app.writes.borrow().is_empty());

        for _ in 0..10 {
            eui.acquire_target(&app, t0 + Duration::from_millis(8));
            eui.release_target(&app);
        }
        assert_eq!(app.reads.get(), 1);
        assert!(app.writes.borrow().is_empty());

        eui.release_target(&app);
        assert!(app.writes.borrow().is_empty());

        // A rapid consecutive burst within the short TTL reuses ConfirmedOff without reading.
        eui.acquire_target(&app, t0 + Duration::from_millis(200));
        eui.release_target(&app);
        assert_eq!(app.reads.get(), 1);

        // Once the TTL expires, a later burst re-checks once in case the app enabled EUI.
        *app.enabled.borrow_mut() = Ok(true);
        eui.acquire_target(&app, t0 + CONFIRMED_OFF_TTL + Duration::from_millis(1));
        assert_eq!(app.reads.get(), 2);
        assert_eq!(*app.writes.borrow(), vec![false]);
        eui.release_target(&app);
        assert_eq!(*app.writes.borrow(), vec![false, true]);
    }

    #[test]
    fn transient_read_errors_retry_on_subsequent_frames() {
        let app = FakeApp::new(Err(AxError::Ax(AXError::CannotComplete)));
        let mut eui = EnhancedUi::default();
        let t0 = Instant::now();

        eui.acquire_target(&app, t0);
        eui.retain();
        eui.release_target(&app);
        assert_eq!(app.reads.get(), 1);

        *app.enabled.borrow_mut() = Ok(true);
        eui.acquire_target(&app, t0 + Duration::from_millis(8));
        assert_eq!(app.reads.get(), 2);
        assert_eq!(*app.writes.borrow(), vec![false]);
        eui.release_target(&app);
        eui.release_target(&app);
        assert_eq!(*app.writes.borrow(), vec![false, true]);
    }
}
