use super::*;
use crate::model::virtual_workspace::WorkspaceTransferReason;

impl LayoutEngine {
    // A native desktop discovered in single-display mode can get a complete
    // set of defaults without ever receiving a layout. Once displays rejoin,
    // name normalization suffixes those copies. Never infer loss from names
    // alone or remove a partial set.
    fn unused_default_copy(&self, space: SpaceId, windows: &WindowStore) -> bool {
        let catalog = &self.workspaces;
        let count = catalog.settings.default_workspace_count;
        let ids = catalog.workspace_ids(space);
        if ids.is_empty()
            || ids.len() != count
            || catalog.catalog().take(count).any(|id| catalog[id].space == space)
        {
            return false;
        }
        let Some(copy) = catalog[ids[0]]
            .name
            .rsplit_once(" (")
            .and_then(|(_, n)| n.strip_suffix(')'))
            .and_then(|n| n.parse::<usize>().ok())
            .filter(|&n| n >= 2)
        else {
            return false;
        };
        ids.into_iter().enumerate().all(|(index, id)| {
            let entry = &catalog[id];
            let base = catalog.settings.workspace_name(index);
            entry.name == format!("{base} ({copy})")
                && entry.home_space == Some(space)
                && entry.preferred_display.is_none()
                && !entry.display_manually_selected
                && !entry.rule_overridden
                && entry.layout_mode() == catalog.resolve_layout_mode_for_workspace(index, &base)
                && entry.active_layout().is_none()
                && entry.last_focused().is_none()
                && windows.workspace_window_count(id) == 0
                && !self.persistence.pending.values().any(|saved| saved.workspace == id)
        })
    }

    /// Prove saved native Spaces against the authoritative inventory. A saved SpaceId is a
    /// historical name, so until this has run it is a destination for nothing.
    ///
    /// Each saved Space is one of: still in the inventory (kept, wherever macOS now shows it);
    /// renumbered on a connected display (remapped through the display identity saved in the file);
    /// on a display that is not connected, or that shows no current Space (kept unresolved, and
    /// revisited here on every snapshot); or gone. A gone Space is dropped in per-display mode. In
    /// shared mode its catalog entries survive and move to a live desktop, as they would for a
    /// display departure, keeping their home. An untouched duplicate of the configured defaults
    /// without a display has no state to migrate.
    ///
    /// Normal space switches never reach the body: a new current Space on a display is ordinarily
    /// a distinct layout, not a renamed old Space.
    pub fn resolve_saved_spaces(
        &mut self,
        window_store: &mut WindowStore,
        current_spaces: &[(SpaceId, String, CGSize)],
        expected_display_count: usize,
        inventory: &HashMap<String, Vec<SpaceId>>,
    ) {
        // The first forwarded snapshot can be empty or omit a display, and it disagrees with the
        // inventory while a display borrows a desktop. A display in native fullscreen has no
        // current Space, but its inventory still proves the Spaces it holds.
        if self.persistence.unresolved_spaces.is_empty()
            || expected_display_count == 0
            || inventory.values().filter(|spaces| !spaces.is_empty()).count()
                < expected_display_count
            || !current_spaces.iter().all(|(space, display, _)| {
                inventory.get(display).is_some_and(|spaces| spaces.contains(space))
                    && current_spaces.iter().filter(|(_, other, _)| other == display).count() == 1
                    && current_spaces.iter().filter(|(other, ..)| other == space).count() == 1
            })
        {
            return;
        }
        let saved = std::mem::take(&mut self.persistence.unresolved_spaces);
        let opened = std::mem::take(&mut self.persistence.awaiting_topology);
        let exists = |space: &SpaceId| inventory.values().any(|spaces| spaces.contains(space));

        let proposed: Vec<(SpaceId, SpaceId)> = current_spaces
            .iter()
            .filter_map(|(current, display, _)| {
                let old = *self.display_last_space.get(display)?;
                (old != *current && saved.contains(&old)).then_some((old, *current))
            })
            .collect();
        // Two displays claiming one Space prove nothing. A Space that still exists keeps its name
        // wherever macOS shows it: changing the main display moves desktops, windows and all,
        // between displays without renumbering them. Destinations are current, so they are distinct
        // and, having no saved state, never another remap's source.
        let remaps: Vec<_> = (proposed.iter().copied())
            .filter(|(old, new)| {
                proposed.iter().filter(|(other, _)| other == old).count() == 1
                    && !exists(old)
                    && !saved.contains(new)
            })
            .collect();
        for &(old, new) in &remaps {
            self.remap_space(window_store, old, new);
        }

        let shared = self.workspaces.settings.mode == WorkspaceMode::Global;
        let stayed_single_display = expected_display_count == 1
            && self.workspaces.effective_mode() == WorkspaceMode::PerDisplay;
        for space in saved {
            if remaps.iter().any(|(old, _)| *old == space) || exists(&space) {
                continue;
            }
            let display = self.display_uuid_for_space(space).map(str::to_owned).or_else(|| {
                self.workspaces
                    .workspaces_on(space)
                    .find_map(|id| self.workspaces[id].preferred_display.clone())
            });
            let live_display = display.as_ref().and_then(|display| {
                current_spaces.iter().find(|(_, current, _)| current == display)
            });
            // A desktop initialized while inactive may have no saved display.
            // When restoring a local catalog, that alone cannot prove a display departure.
            let local_loss = stayed_single_display
                && (live_display.is_some() || (display.is_none() && !current_spaces.is_empty()));
            // Only discard never-used copies once all displays are accounted
            // for and the saved desktop is absent from the native inventory.
            let unused_copy = shared
                && !local_loss
                && display.is_none()
                && current_spaces.len() == expected_display_count
                && self.unused_default_copy(space, window_store);
            if shared && !local_loss && !unused_copy {
                // A connected display with no current Space may yet show a renumbered successor.
                let connected = display.as_ref().is_some_and(|d| inventory.contains_key(d));
                let fallback = current_spaces.first().filter(|_| !connected);
                let Some(&(target, _, size)) = live_display.or(fallback) else {
                    self.persistence.unresolved_spaces.insert(space);
                    continue;
                };
                for id in self.workspaces.workspace_ids(space) {
                    let _ = self.transfer_workspace(
                        window_store,
                        id,
                        target,
                        size,
                        None,
                        WorkspaceTransferReason::DisplayDeparture,
                    );
                }
            } else if display.is_some() && live_display.is_none() {
                self.persistence.unresolved_spaces.insert(space);
            } else {
                for id in self.workspaces.remove_space(space) {
                    window_store.remap_workspace(id, None);
                    self.forget_workspace(id);
                }
                self.space_display_map.remove(&space);
                self.display_last_space.retain(|_, last| *last != space);
            }
        }
        if opened {
            self.settle_awaited_windows(window_store);
        }
    }
}
