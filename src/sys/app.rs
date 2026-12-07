use std::ffi::c_void;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;

pub use nix::libc::pid_t;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{AnyThread, DefinedClass, define_class, exception, msg_send};
use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication, NSWorkspace};
use objc2_application_services::AXError;
use objc2_core_foundation::{CGRect, CGSize};
use objc2_foundation::{NSObject, NSObjectProtocol, NSString, ns_string};
use serde::{Deserialize, Serialize};

use super::geometry::CGRectDef;
use super::window_server::{WindowServerId, WindowServerInfo, window_snapshot};
use crate::sys::axuielement::{
    AX_STANDARD_WINDOW_SUBROLE, AX_WINDOW_ROLE, AXUIElement, Error as AxError,
};

const NS_KEY_VALUE_OBSERVING_OPTION_INITIAL: usize = 1 << 2;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LaunchProperty {
    ActivationPolicy,
    FinishedLaunching,
}

impl LaunchProperty {
    fn key(self) -> &'static NSString {
        match self {
            Self::ActivationPolicy => ns_string!("activationPolicy"),
            Self::FinishedLaunching => ns_string!("finishedLaunching"),
        }
    }

    fn is_ready(self, app: &NSRunningApplication) -> bool {
        match self {
            Self::ActivationPolicy => {
                app.activationPolicy() == NSApplicationActivationPolicy::Regular
            }
            Self::FinishedLaunching => app.isFinishedLaunching(),
        }
    }
}

struct ApplicationObserverIvars {
    app: Retained<NSRunningApplication>,
    property: LaunchProperty,
    ready: Box<dyn Fn() + Send + Sync>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = ApplicationObserverIvars]
    struct ApplicationObserver;

    impl ApplicationObserver {
        #[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
        fn observe_value(
            &self,
            _key_path: Option<&NSString>,
            _object: Option<&AnyObject>,
            _change: Option<&AnyObject>,
            _context: *mut c_void,
        ) {
            let ivars = self.ivars();
            if ivars.property.is_ready(&ivars.app) {
                (ivars.ready)();
            }
        }
    }

    unsafe impl NSObjectProtocol for ApplicationObserver {}
);

/// Observes one launch prerequisite until the controller advances or discards the launch.
pub(crate) struct ApplicationObservation(Retained<ApplicationObserver>);

impl ApplicationObservation {
    pub(crate) fn new(
        app: Retained<NSRunningApplication>,
        property: LaunchProperty,
        ready: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let observer = ApplicationObserver::alloc().set_ivars(ApplicationObserverIvars {
            app,
            property,
            ready: Box::new(ready),
        });
        let observer: Retained<ApplicationObserver> = unsafe { msg_send![super(observer), init] };
        let ivars = observer.ivars();
        unsafe {
            let _: () = msg_send![
                &*ivars.app,
                addObserver: &*observer,
                forKeyPath: property.key(),
                options: NS_KEY_VALUE_OBSERVING_OPTION_INITIAL,
                context: std::ptr::null_mut::<c_void>()
            ];
        }
        Self(observer)
    }
}

impl Drop for ApplicationObservation {
    fn drop(&mut self) {
        let ivars = self.0.ivars();
        let _ = exception::catch(AssertUnwindSafe(|| unsafe {
            let _: () = msg_send![
                &*ivars.app,
                removeObserver: &*self.0,
                forKeyPath: ivars.property.key(),
                context: std::ptr::null_mut::<c_void>()
            ];
        }));
    }
}

pub fn running_apps(bundle: Option<String>) -> impl Iterator<Item = (pid_t, AppInfo)> {
    NSWorkspace::sharedWorkspace()
        .runningApplications()
        .into_iter()
        .filter_map(move |app| {
            let pid = app.pid();
            if pid <= 0 {
                return None;
            }
            let info = AppInfo::from(&*app);
            if let Some(filter) = &bundle
                && !info.bundle_id.as_deref().is_some_and(|id| id.contains(filter))
            {
                return None;
            }
            if app.activationPolicy() != NSApplicationActivationPolicy::Regular
                && info.bundle_id.as_deref() != Some("com.apple.loginwindow")
            {
                return None;
            }
            Some((pid, info))
        })
}

/// Check one bundle identity without producing a process inventory.
///
/// Persistence uses this only to decide whether a stale saved window still has a running
/// application whose AX discovery may provide a fuzzy match.
pub fn is_bundle_running(bundle_id: &str) -> bool {
    !NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(bundle_id))
        .is_empty()
}

pub trait NSRunningApplicationExt {
    fn with_process_id(pid: pid_t) -> Option<Retained<Self>>;
    fn pid(&self) -> pid_t;
    fn bundle_id(&self) -> Option<Retained<NSString>>;
    fn localized_name(&self) -> Option<Retained<NSString>>;
}

impl NSRunningApplicationExt for NSRunningApplication {
    fn with_process_id(pid: pid_t) -> Option<Retained<Self>> {
        NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
    }

    fn pid(&self) -> pid_t { self.processIdentifier() }

    fn bundle_id(&self) -> Option<Retained<NSString>> { self.bundleIdentifier() }

    fn localized_name(&self) -> Option<Retained<NSString>> { self.localizedName() }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct AppInfo {
    pub bundle_id: Option<String>,
    pub localized_name: Option<String>,
}

impl From<&NSRunningApplication> for AppInfo {
    fn from(app: &NSRunningApplication) -> Self {
        AppInfo {
            bundle_id: app.bundle_id().as_deref().map(ToString::to_string),
            localized_name: app.localized_name().as_deref().map(ToString::to_string),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct WindowInfo {
    #[serde(default)]
    pub has_native_tabs: bool,
    pub is_standard: bool,
    #[serde(default)]
    pub is_root: bool,
    #[serde(default)]
    pub is_minimized: bool,
    #[serde(default)]
    pub is_resizable: bool,
    #[serde(default)]
    pub lacks_fullscreen_button: bool,
    pub title: String,
    #[serde(with = "CGRectDef")]
    pub frame: CGRect,
    #[serde(skip)]
    pub min_size: Option<CGSize>,
    #[serde(skip)]
    pub max_size: Option<CGSize>,
    pub sys_id: Option<WindowServerId>,
    pub bundle_id: Option<String>,
    pub path: Option<PathBuf>,
    pub ax_role: Option<String>,
    pub ax_subrole: Option<String>,
    #[serde(default)]
    pub(crate) ignores_mouse_events: bool,
}

pub(crate) struct AxWindowObservation {
    pub info: WindowInfo,
    pub server_info: Option<WindowServerInfo>,
    pub parent_id: Option<WindowServerId>,
}

/// A successful native identity shared only while processing one owned AX element.
/// Failures remain retryable, including within the same inventory transaction.
#[derive(Default)]
pub(crate) struct NativeWindowIdentity(Option<WindowServerId>);

impl NativeWindowIdentity {
    pub(crate) fn resolve(
        &mut self,
        query: impl FnOnce() -> Option<WindowServerId>,
    ) -> Option<WindowServerId> {
        if let Some(id) = self.0 {
            return Some(id);
        }
        let resolved = query();
        // Zero is not cached: the element is not registered without a native
        // id, and a later lookup may still acquire one.
        self.0 = resolved.filter(|id| id.as_nonzero().is_some());
        resolved
    }
}

// AXSize can be settable even when SkyLight fixes one or both dimensions.
fn has_fixed_axis(min: CGSize, max: CGSize) -> bool {
    (min.width > 0.0 && min.width == max.width) || (min.height > 0.0 && min.height == max.height)
}

impl WindowInfo {
    pub fn from_ax_element(
        element: &AXUIElement,
        server_info_hint: Option<WindowServerInfo>,
    ) -> Result<(Self, Option<WindowServerInfo>), AxError> {
        let observation = Self::from_ax_element_with_identity(
            element,
            server_info_hint,
            &mut NativeWindowIdentity::default(),
        )?;
        Ok((observation.info, observation.server_info))
    }

    pub(crate) fn from_ax_element_with_identity(
        element: &AXUIElement,
        server_info_hint: Option<WindowServerInfo>,
        identity: &mut NativeWindowIdentity,
    ) -> Result<AxWindowObservation, AxError> {
        let super::axuielement::WindowAttributes {
            frame,
            role,
            subrole,
            minimized: is_minimized,
            title,
        } = element.window_attributes()?;
        let is_window = role == AX_WINDOW_ROLE;
        let is_standard = is_window && subrole == AX_STANDARD_WINDOW_SUBROLE;

        let ax_role = Some(role);
        let ax_subrole = Some(subrole);

        let server_info_hint = server_info_hint.filter(|info| info.id.as_nonzero().is_some());
        let id = server_info_hint
            .map(|info| info.id)
            .or_else(|| identity.resolve(|| WindowServerId::try_from(element).ok()));

        let (snapshot, attributes) = server_info_hint
            .map(|info| (Some(info), info.attributes))
            .or_else(|| id.and_then(window_snapshot))
            .unwrap_or_default();
        // Non-window AX elements still require a peer supplied by the caller.
        let server_info = if is_window {
            snapshot
        } else {
            server_info_hint
        };
        let is_resizable = element.can_resize().unwrap_or(true)
            && !server_info.is_some_and(|info| has_fixed_axis(info.min_frame, info.max_frame));
        let (bundle_id, path) = if is_window && let Some(info) = server_info {
            bundle_info_for_pid(info.pid)
        } else {
            (None, None)
        };
        let info = WindowInfo {
            has_native_tabs: is_standard && element.has_native_tabs(),
            is_standard,
            is_root: attributes.parent.is_none(),
            is_minimized,
            is_resizable,
            lacks_fullscreen_button: false,
            min_size: server_info.map(|info| info.min_frame),
            max_size: server_info.map(|info| info.max_frame),
            title,
            frame,
            sys_id: id,
            bundle_id,
            path,
            ax_role,
            ax_subrole,
            ignores_mouse_events: attributes.ignores_events(),
        };

        Ok(AxWindowObservation {
            info,
            server_info,
            parent_id: attributes.parent,
        })
    }
}

impl TryFrom<&AXUIElement> for WindowInfo {
    type Error = AxError;

    fn try_from(element: &AXUIElement) -> Result<Self, AxError> {
        WindowInfo::from_ax_element(element, None).map(|(info, _)| info)
    }
}

/// AeroSpace's dialog heuristic: a missing or disabled fullscreen button means the
/// window is not meant to be big. A fullscreen window never counts, because
/// fullscreen transitions toggle titlebar buttons.
pub(crate) fn lacks_fullscreen_button(
    button_enabled: Result<bool, AxError>,
    fullscreen: impl FnOnce() -> Result<bool, AxError>,
) -> bool {
    let lacks = match button_enabled {
        Ok(enabled) => !enabled,
        Err(AxError::NotFound | AxError::Ax(AXError::AttributeUnsupported)) => true,
        Err(_) => false,
    };
    lacks && !matches!(fullscreen(), Ok(true))
}

pub(crate) fn bundle_info_for_pid(pid: pid_t) -> (Option<String>, Option<PathBuf>) {
    NSRunningApplication::with_process_id(pid)
        .map(|app| {
            let bundle_id = app.bundle_id().as_deref().map(|b| b.to_string());
            let path = app.bundleURL().as_ref().and_then(|url| {
                let abs_str = url.absoluteString();
                abs_str.as_deref().map(|s| PathBuf::from(s.to_string()))
            });
            (bundle_id, path)
        })
        .unwrap_or((None, None))
}

#[cfg(test)]
mod resize_tests {
    use super::*;

    #[test]
    fn either_fixed_dimension_prevents_resizing() {
        let min = CGSize::new(404.0, 88.0);
        assert!(has_fixed_axis(min, min));
        assert!(has_fixed_axis(min, CGSize::new(404.0, 600.0)));
        assert!(has_fixed_axis(min, CGSize::new(800.0, 88.0)));
    }

    #[test]
    fn unknown_or_variable_dimensions_are_not_fixed() {
        assert!(!has_fixed_axis(CGSize::ZERO, CGSize::ZERO));
        assert!(!has_fixed_axis(CGSize::new(0.0, 88.0), CGSize::new(0.0, 600.0)));
        assert!(!has_fixed_axis(
            CGSize::new(404.0, 88.0),
            CGSize::new(800.0, 600.0)
        ));
    }
}

#[cfg(test)]
mod native_identity_tests {
    use super::*;

    #[test]
    fn inventory_identity_queries_success_once_and_new_pass_queries_again() {
        let mut calls = 0;
        for _ in 0..2 {
            let mut identity = NativeWindowIdentity::default();
            for _ in 0..4 {
                assert_eq!(
                    identity.resolve(|| {
                        calls += 1;
                        Some(WindowServerId::new(42))
                    }),
                    Some(WindowServerId::new(42))
                );
            }
        }
        assert_eq!(calls, 2);
    }

    #[test]
    fn inventory_identity_retries_failure_and_zero_before_sharing_success() {
        let mut identity = NativeWindowIdentity::default();
        let mut responses = [
            None,
            Some(WindowServerId::new(0)),
            Some(WindowServerId::new(42)),
        ]
        .into_iter();
        assert_eq!(identity.resolve(|| responses.next().unwrap()), None);
        assert_eq!(
            identity.resolve(|| responses.next().unwrap()),
            Some(WindowServerId::new(0))
        );
        assert_eq!(
            identity.resolve(|| responses.next().unwrap()),
            Some(WindowServerId::new(42))
        );
        assert_eq!(
            identity.resolve(|| panic!("successful identity must be reused")),
            Some(WindowServerId::new(42))
        );
        assert!(responses.next().is_none());
    }
}

#[cfg(test)]
mod fullscreen_button_tests {
    use super::*;

    fn lacks(button: Result<bool, AxError>, fullscreen: Result<bool, AxError>) -> bool {
        lacks_fullscreen_button(button, || fullscreen)
    }

    #[test]
    fn missing_or_disabled_fullscreen_button_counts() {
        assert!(lacks(Err(AxError::NotFound), Ok(false)));
        assert!(lacks(Err(AxError::Ax(AXError::AttributeUnsupported)), Ok(false)));
        assert!(lacks(Ok(false), Ok(false)));
    }

    #[test]
    fn enabled_or_unreadable_fullscreen_button_does_not_count() {
        assert!(!lacks(Ok(true), Ok(false)));
        assert!(!lacks(Err(AxError::Ax(AXError::Failure)), Ok(false)));
        assert!(!lacks(Err(AxError::Ax(AXError::CannotComplete)), Ok(false)));
    }

    #[test]
    fn fullscreen_window_never_counts() {
        assert!(!lacks(Ok(false), Ok(true)));
        assert!(lacks(Ok(false), Err(AxError::Ax(AXError::AttributeUnsupported))));
    }
}

/// Self-targeted AppKit windows have reliable local focus state even when
/// process activation notifications lag. A sheet belongs to its parent target.
pub(crate) fn is_own_window_focused(window: crate::actor::app::WindowId) -> bool {
    if window.pid != std::process::id() as crate::actor::app::pid_t {
        return false;
    }
    let Some(main_thread) = objc2::MainThreadMarker::new() else {
        return false;
    };
    let app = objc2_app_kit::NSApplication::sharedApplication(main_thread);
    if !app.isActive() {
        return false;
    }
    let Some(key) = app.keyWindow() else {
        return false;
    };
    key.windowNumber() == window.idx.get() as isize
        || key
            .sheetParent()
            .is_some_and(|parent| parent.windowNumber() == window.idx.get() as isize)
}

pub(crate) fn is_ax_transient(info: &WindowInfo) -> bool {
    info.ax_role.as_deref().is_some_and(|role| role != "AXWindow")
        || (matches!(
            info.ax_subrole.as_deref(),
            Some("AXDialog" | "AXSystemDialog" | "AXSheet")
        ) && !is_ibkr_desktop_dialog(info))
}

pub(crate) fn is_ibkr_desktop_dialog(info: &WindowInfo) -> bool {
    let max = info.max_size.unwrap_or(info.frame.size);
    let min = info.min_size.unwrap_or(info.frame.size);
    info.ax_role.as_deref() == Some("AXWindow")
        && info.ax_subrole.as_deref() == Some("AXDialog")
        && info
            .bundle_id
            .as_deref()
            .is_some_and(|id| id.starts_with("com.install4j.") || id == "com.azul.zulu.java")
        && info.path.as_ref().and_then(|p| p.to_str()).is_some_and(|p| {
            p.as_bytes().windows(14).any(|s| s.eq_ignore_ascii_case(b"ibkr%20desktop"))
                || p.as_bytes().windows(12).any(|s| s.eq_ignore_ascii_case(b"ibkr desktop"))
        })
        && (max.width >= 1200.0
            || max.height >= 900.0
            || min.width >= 1000.0
            || info.frame.size.width >= 1200.0
            || info.frame.size.height >= 900.0)
}
