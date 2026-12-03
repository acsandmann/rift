use crate::common::collections::HashMap;
use crate::sys::app::{WindowInfo, is_ax_transient, pid_t};
use crate::sys::screen::SpaceId;
use crate::sys::window_server::WindowServerId;

#[derive(Default)]
pub(super) struct TransientFocusGuard {
    pub windows: HashMap<WindowServerId, Transient>,
}

pub(super) struct Transient {
    pub pid: pid_t,
    pub space: SpaceId,
    pub visible: bool,
    // AX recovery may supplement native evidence, but must not erase it.
    pub native: bool,
}

impl TransientFocusGuard {
    pub fn native(&mut self, id: WindowServerId, pid: pid_t, space: SpaceId, transient: bool) {
        if transient {
            self.windows.insert(id, Transient {
                pid,
                space,
                visible: true,
                native: true,
            });
        } else {
            self.windows.remove(&id);
        }
    }

    /// `ignores_events` reports whether pointer events pass through the window. It
    /// is only asked about a window whose AX role would otherwise guard focus: an
    /// app's click-through overlay can carry a dialog subrole without being one.
    /// Like the native tags, the answer is a snapshot: a later change is seen
    /// only when the window is next classified.
    pub fn ax(
        &mut self,
        id: WindowServerId,
        pid: pid_t,
        info: &WindowInfo,
        space: SpaceId,
        ignores_events: impl FnOnce() -> bool,
    ) {
        if self.windows.get(&id).is_some_and(|t| t.native && t.pid == pid) {
            return;
        }
        if is_ax_transient(info)
            && matches!(
                info.ax_role.as_deref(),
                Some("AXWindow" | "AXSheet" | "AXPopover" | "AXMenu")
            )
            && !ignores_events()
        {
            self.windows.insert(id, Transient {
                pid,
                space,
                visible: !info.is_minimized,
                native: false,
            });
        } else {
            self.windows.remove(&id);
        }
    }

    pub fn visibility(&mut self, id: WindowServerId, visible: bool) {
        if let Some(t) = self.windows.get_mut(&id) {
            t.visible = visible;
        }
    }

    pub fn depart(&mut self, id: WindowServerId, departed: SpaceId, resolved: Option<SpaceId>) {
        if let Some(t) = self.windows.get_mut(&id) {
            if let Some(space) = resolved.filter(|space| *space != departed) {
                t.space = space;
                t.visible = true;
            } else if t.space == departed {
                t.visible = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use objc2_core_foundation::{CGPoint, CGRect, CGSize};

    use super::*;

    fn window(subrole: &str) -> WindowInfo {
        WindowInfo {
            has_native_tabs: false,
            is_standard: true,
            is_root: true,
            is_minimized: false,
            is_resizable: true,
            title: "Window".into(),
            frame: CGRect::new(CGPoint::ZERO, CGSize::new(800.0, 600.0)),
            min_size: None,
            max_size: None,
            sys_id: None,
            bundle_id: None,
            path: None,
            ax_role: Some("AXWindow".into()),
            ax_subrole: Some(subrole.into()),
        }
    }

    #[test]
    fn click_through_window_with_a_dialog_subrole_is_not_guarded() {
        let (id, space) = (WindowServerId::new(7), SpaceId::new(1));
        let mut guard = TransientFocusGuard::default();
        let dialog = window("AXSystemDialog");

        guard.ax(id, 1, &dialog, space, || false);
        assert!(guard.windows.get(&id).is_some_and(|t| t.visible && !t.native));

        // The same window later observed as click-through loses its entry.
        guard.ax(id, 1, &dialog, space, || true);
        assert!(guard.windows.is_empty());

        // Nor does it gain one when there is nothing to remove.
        guard.ax(id, 1, &dialog, space, || true);
        assert!(guard.windows.is_empty());
    }

    #[test]
    fn event_transparency_is_only_queried_for_ax_transients() {
        let (id, space) = (WindowServerId::new(7), SpaceId::new(1));
        let mut guard = TransientFocusGuard::default();
        let asked = Cell::new(0);
        let ignores_events = || {
            asked.set(asked.get() + 1);
            true
        };

        guard.ax(id, 1, &window("AXStandardWindow"), space, ignores_events);
        assert_eq!(asked.get(), 0);

        // Native evidence stands on its own tags and is left untouched.
        guard.native(id, 1, space, true);
        guard.ax(id, 1, &window("AXSystemDialog"), space, ignores_events);
        assert_eq!(asked.get(), 0);
        assert!(guard.windows[&id].native);

        guard.native(id, 1, space, false);
        guard.ax(id, 1, &window("AXSystemDialog"), space, ignores_events);
        assert_eq!(asked.get(), 1);
        assert!(guard.windows.is_empty());
    }
}
