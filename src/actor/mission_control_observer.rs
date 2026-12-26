use nix::libc::pid_t;
use objc2_app_kit::NSRunningApplication;
use objc2_foundation::ns_string;
use tracing::{error, info, instrument, warn};

use crate::actor::reactor::{self, Event};
use crate::sys::axuielement::AXUIElement;
use crate::sys::observer::Observer;

const K_AX_EXPOSE_SHOW_ALL_WINDOWS: &str = "AXExposeShowAllWindows";
const K_AX_EXPOSE_SHOW_FRONT_WINDOWS: &str = "AXExposeShowFrontWindows";
const K_AX_EXPOSE_SHOW_DESKTOP: &str = "AXExposeShowDesktop";
const K_AX_EXPOSE_EXIT: &str = "AXExposeExit";

const NOTIFICATIONS: &[&str] = &[
    K_AX_EXPOSE_EXIT,
    K_AX_EXPOSE_SHOW_ALL_WINDOWS,
    K_AX_EXPOSE_SHOW_FRONT_WINDOWS,
    K_AX_EXPOSE_SHOW_DESKTOP,
];

pub struct NativeMissionControl {
    observer: Option<Observer>,
    app_elem: Option<AXUIElement>,
    events_tx: reactor::Sender,
}

impl NativeMissionControl {
    pub fn new(events_tx: reactor::Sender) -> Self {
        Self {
            observer: None,
            app_elem: None,
            events_tx,
        }
    }

    #[instrument(skip(self))]
    pub async fn run(mut self) {
        info!("Starting native mission-control monitor (must run on main thread)");
        self.observe();
        std::future::pending().await
    }

    fn observe(&mut self) {
        if self.observer.is_some() {
            return;
        }

        let Some(pid) = find_dock_pid() else {
            warn!("Could not find the Dock process; Mission Control observer disabled");
            return;
        };

        let builder = match Observer::new(pid) {
            Ok(builder) => builder,
            Err(err) => {
                warn!(?err, pid, "Could not create Dock accessibility observer");
                return;
            }
        };

        let events_tx = self.events_tx.clone();
        let Some(observer) = builder.install_with_notification(move |_elem, notification| {
            handle_notification(&events_tx, notification);
        }) else {
            warn!(pid, "No current run loop for accessibility observer");
            return;
        };

        let elem = AXUIElement::application(pid);
        for notification in NOTIFICATIONS {
            if let Err(err) = observer.add_notification(&elem, notification) {
                warn!(?err, notification, "Could not observe Dock notification");
            }
        }

        self.observer = Some(observer);
        self.app_elem = Some(elem);
    }
}

impl Drop for NativeMissionControl {
    fn drop(&mut self) {
        if let (Some(observer), Some(elem)) = (self.observer.as_ref(), self.app_elem.as_ref()) {
            for notification in NOTIFICATIONS {
                let _ = observer.remove_notification(elem, notification);
            }
        }
    }
}

#[instrument(skip(events_tx))]
fn handle_notification(events_tx: &reactor::Sender, notification: &'static str) {
    match notification {
        K_AX_EXPOSE_SHOW_ALL_WINDOWS
        | K_AX_EXPOSE_SHOW_FRONT_WINDOWS
        | K_AX_EXPOSE_SHOW_DESKTOP => events_tx.send(Event::MissionControlNativeEntered),
        K_AX_EXPOSE_EXIT => events_tx.send(Event::MissionControlNativeExited),
        _ => error!(?notification, "Unhandled notification from Dock"),
    }
}

fn find_dock_pid() -> Option<pid_t> {
    let apps =
        NSRunningApplication::runningApplicationsWithBundleIdentifier(ns_string!("com.apple.dock"))
            .to_vec();
    let [app] = apps.as_slice() else {
        return None;
    };
    Some(app.processIdentifier())
}
