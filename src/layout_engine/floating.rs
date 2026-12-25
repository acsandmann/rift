use serde::{Deserialize, Serialize};

use crate::actor::app::{WindowId, pid_t};
use crate::common::collections::{BTreeExt, BTreeSet, HashMap};

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FloatingFullscreenKind {
    Full,
    WithinGaps,
}

#[derive(Serialize, Deserialize, Default)]
pub(crate) struct FloatingManager {
    floating_windows: BTreeSet<WindowId>,
    last_floating_focus: Option<WindowId>,
    #[serde(skip)]
    fullscreen_windows: HashMap<WindowId, FloatingFullscreenKind>,
}

impl FloatingManager {
    pub(crate) fn new() -> Self { Self::default() }

    pub(crate) fn is_floating(&self, window_id: WindowId) -> bool {
        self.floating_windows.contains(&window_id)
    }

    /// Saved floating windows leave the live marker set: they exist as restoration candidates
    /// until they match a window.
    pub(crate) fn take_persisted_windows(&mut self) -> BTreeSet<WindowId> {
        std::mem::take(&mut self.floating_windows)
    }

    /// The serialized view of `windows`, which are live and pending floating windows alike.
    pub(crate) fn persisted_view(&self, windows: impl Iterator<Item = WindowId>) -> Self {
        let floating_windows: BTreeSet<_> = windows.collect();
        Self {
            last_floating_focus: self
                .last_floating_focus
                .filter(|focus| floating_windows.contains(focus)),
            floating_windows,
            ..Self::default()
        }
    }

    pub(crate) fn add_floating(&mut self, window_id: WindowId) {
        self.floating_windows.insert(window_id);
    }

    pub(crate) fn remove_floating(&mut self, window_id: WindowId) {
        self.floating_windows.remove(&window_id);
        self.fullscreen_windows.remove(&window_id);
        if self.last_floating_focus == Some(window_id) {
            self.last_floating_focus = None;
        }
    }

    pub(crate) fn set_fullscreen(
        &mut self,
        window_id: WindowId,
        kind: Option<FloatingFullscreenKind>,
    ) {
        match kind {
            Some(k) => {
                self.fullscreen_windows.insert(window_id, k);
            }
            None => {
                self.fullscreen_windows.remove(&window_id);
            }
        }
    }

    pub(crate) fn fullscreen_kind(&self, window_id: WindowId) -> Option<FloatingFullscreenKind> {
        self.fullscreen_windows.get(&window_id).copied()
    }

    pub(crate) fn transfer_window_identity(&mut self, from: WindowId, to: WindowId) {
        if from == to {
            return;
        }

        // Identity transfer is replacement, not union. `to` may already have provisional live
        // state while `from` carries restored state. Keeping both lets stale floating/fullscreen
        // flags survive reconciliation and disagree with the restored workspace tree.
        let was_floating = self.floating_windows.remove(&from);
        self.floating_windows.remove(&to);
        if was_floating {
            self.floating_windows.insert(to);
        }

        let fullscreen = self.fullscreen_windows.remove(&from);
        self.fullscreen_windows.remove(&to);
        if let Some(k) = fullscreen {
            self.fullscreen_windows.insert(to, k);
        }

        if was_floating && self.last_floating_focus == Some(from) {
            self.last_floating_focus = Some(to);
        } else if self.last_floating_focus == Some(from) || self.last_floating_focus == Some(to) {
            self.last_floating_focus = None;
        }
    }

    pub(crate) fn set_last_focus(&mut self, wid: Option<WindowId>) {
        self.last_floating_focus = wid;
    }

    pub(crate) fn last_focus(&self) -> Option<WindowId> { self.last_floating_focus }

    pub(crate) fn remove_all_for_pid(&mut self, pid: pid_t) {
        let _ = self.floating_windows.remove_all_for_pid(pid);
        self.fullscreen_windows.retain(|w, _| w.pid != pid);
        if self.last_floating_focus.is_some_and(|focus| focus.pid == pid) {
            self.last_floating_focus = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_transfer_replaces_provisional_target_state() {
        let mut floating = FloatingManager::new();
        let restored_tiled = WindowId::new(1, 1);
        let provisional_live = WindowId::new(2, 2);

        floating.add_floating(provisional_live);
        floating.set_fullscreen(provisional_live, Some(FloatingFullscreenKind::Full));
        floating.set_last_focus(Some(provisional_live));

        floating.transfer_window_identity(restored_tiled, provisional_live);

        assert!(!floating.is_floating(provisional_live));
        assert_eq!(floating.fullscreen_kind(provisional_live), None);
        assert_eq!(floating.last_focus(), None);
    }
}
