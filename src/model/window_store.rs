use rift_protocol::WindowClaimFlags;

use crate::actor::app::WindowId;
use crate::common::collections::{HashMap, HashSet};
use crate::model::VirtualWorkspaceId;
use crate::model::reactor::WindowState;
use crate::sys::screen::SpaceId;
use crate::sys::window_server::{WindowServerId, WindowServerInfo};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WindowVisibility {
    #[default]
    Unknown,
    Visible,
    Hidden,
    Minimized,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferStatus {
    Pending,
    Deferred,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PendingWindowTransfer {
    pub generation: u64,
    pub requested_frame: Option<objc2_core_foundation::CGRect>,
    pub requested_space: SpaceId,
    pub(crate) last_revision: Option<u64>,
    started_revision: u64,
    pub(crate) attempts: u8,
    pub status: TransferStatus,
}

/// Unsolicited frame observed before Rift re-parked a hidden window; corroborates
/// the next complete native inventory rather than requesting a transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingExternalMove {
    source_workspace: VirtualWorkspaceId,
    observed_space: SpaceId,
}

/// The complete reactor-owned state for one AX window identity.
#[derive(Debug, Default)]
pub struct WindowRecord {
    state: Option<WindowState>,
    window_server_id: Option<WindowServerId>,
    workspace: Option<VirtualWorkspaceId>,
    visibility: WindowVisibility,
    // AX invalidation retains ownership until fresh AX evidence or confirmed retirement.
    ax_invalidated: bool,
    pending_transfer: Option<PendingWindowTransfer>,
    rule_floating: bool,
    rule_suppresses_ffm: bool,
    placed: bool,
    floating_display_geometry: Option<FloatingDisplayGeometry>,
    claim: Option<WindowClaim>,
}

/// The Mach client port (session) holding external claims.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClaimOwner(pub u32);

/// Temporary exclusion of a tracked window from Rift management.
///
/// The claim holds the window's workspace assignment outside the workspace
/// index, so enumeration, hiding, rebuilds and projection never see a claimed
/// window while native identity, visibility and fullscreen tracking continue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowClaim {
    pub owner: ClaimOwner,
    pub flags: WindowClaimFlags,
    /// The id the owner claimed; release accepts it across AX identity changes.
    original: WindowId,
    workspace: Option<VirtualWorkspaceId>,
}

impl WindowClaim {
    pub fn workspace(&self) -> Option<VirtualWorkspaceId> { self.workspace }
}

/// Only retained while display projection differs from the user's geometry.
/// Lives with the window identity, never in the persisted layout.
#[derive(Debug, Clone, Copy)]
struct FloatingDisplayGeometry {
    intended: objc2_core_foundation::CGRect,
    viewport: objc2_core_foundation::CGRect,
}

impl WindowRecord {
    /// Latest frame accepted by the reactor, including its own completed writes.
    pub fn frame(&self) -> Option<objc2_core_foundation::CGRect> {
        self.state.as_ref().map(|state| state.frame_monotonic)
    }

    pub fn window_server_id(&self) -> Option<WindowServerId> { self.window_server_id }

    pub fn visibility(&self) -> WindowVisibility { self.visibility }

    pub fn pending_transfer(&self) -> Option<PendingWindowTransfer> { self.pending_transfer }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeFullscreenTransition {
    EnterRequested,
    Suspended,
    ExitRequested,
    /// Native exit is confirmed; identity/admission recovery still owns suspension.
    ExitObserved(Option<SpaceId>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NativeFullscreenRecord {
    pub original_window_id: WindowId,
    pub current_window_id: WindowId,
    pub window_server_id: Option<WindowServerId>,
    pub workspace: Option<VirtualWorkspaceId>,
    pub last_known_user_space: Option<SpaceId>,
    pub fullscreen_space: SpaceId,
    pub transition: NativeFullscreenTransition,
    // An AX destruction during fullscreen drops the snapshot before a replacement arrives.
    initial_size: Option<objc2_core_foundation::CGSize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingNativeFullscreenRecord {
    pub pid: i32,
    pub window_server_id: WindowServerId,
    pub last_known_user_space: Option<SpaceId>,
    pub fullscreen_space: SpaceId,
    pub transition: NativeFullscreenTransition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingNativeFullscreenState {
    pid: i32,
    last_known_user_space: Option<SpaceId>,
    fullscreen_space: SpaceId,
    transition: NativeFullscreenTransition,
}

#[derive(Debug, Default)]
struct WindowServerRecord {
    window_id: Option<WindowId>,
    visible: bool,
    observed: bool,
    space: Option<SpaceId>,
    info: Option<WindowServerInfo>,
    pending_native_fullscreen: Option<PendingNativeFullscreenState>,
}

impl WindowServerRecord {
    fn is_empty(&self) -> bool {
        self.window_id.is_none()
            && !self.visible
            && !self.observed
            && self.space.is_none()
            && self.info.is_none()
            && self.pending_native_fullscreen.is_none()
    }
}

/// Authoritative per-window metadata tracked by Rift.
///
/// Workspace ownership lives here, not inside `VirtualWorkspace`. Layout trees
/// retain canonical topology; geometry projects their participating members. Keeping the
/// assignment index here avoids the old class of bugs where a window could be
/// present in multiple workspace-owned sets after sleep/wake or same-space
/// workspace moves, which then leaked into queries and layout recovery.
#[derive(Debug, Default)]
pub struct WindowStore {
    topology_revision: u64,
    operation_generation: u64,
    windows: HashMap<WindowId, WindowRecord>,
    app_windows: HashMap<i32, HashSet<WindowId>>,
    window_servers: HashMap<WindowServerId, WindowServerRecord>,
    workspace_windows: HashMap<VirtualWorkspaceId, HashSet<WindowId>>,
    pending_external_moves: HashMap<WindowId, PendingExternalMove>,
    native_fullscreen_records_by_original_window: HashMap<WindowId, NativeFullscreenRecord>,
    native_fullscreen_original_window_by_current_window: HashMap<WindowId, WindowId>,
    native_fullscreen_original_window_by_window_server: HashMap<WindowServerId, WindowId>,
    claims: HashMap<ClaimOwner, Vec<WindowId>>,
}

/// Restored native lifecycle facts; placement and actor effects remain external.
pub(crate) struct NativeFullscreenRestoration {
    pub(crate) record: NativeFullscreenRecord,
    pub(crate) window: Option<WindowId>,
    pub(crate) previous_assignment: Option<WindowId>,
}

/// Native facts supplementing a successful AX inventory omission. Unknown
/// fields carry no negative authority; an omission alone never retires identity.
#[derive(Debug)]
pub(crate) struct InventoryWindowObservation {
    pub(crate) info: Option<WindowServerInfo>,
    pub(crate) suitable: Option<bool>,
    pub(crate) ordered_in: Option<bool>,
}

/// A user-Space departure can be a move, a close, or temporary ordering out.
#[derive(Debug)]
pub(crate) enum NativeDeparture {
    Moved(Option<WindowId>, SpaceId),
    Closed(WindowId),
    Hidden(Option<WindowId>),
}

impl WindowStore {
    pub(crate) fn accept_topology_revision(&mut self, revision: u64) {
        self.topology_revision = self.topology_revision.max(revision);
    }

    pub(crate) fn observe_external_move(&mut self, wid: WindowId, target: Option<SpaceId>) {
        if let Some(observed_space) = target
            && let Some(source_workspace) = self.workspace_for_window(wid)
        {
            self.pending_external_moves.insert(wid, PendingExternalMove {
                source_workspace,
                observed_space,
            });
        } else {
            self.pending_external_moves.remove(&wid);
        }
    }

    pub(crate) fn matches_external_move(&self, wid: WindowId, space: SpaceId) -> bool {
        self.pending_external_moves.get(&wid).is_some_and(|pending| {
            pending.observed_space == space
                && self.workspace_for_window(wid) == Some(pending.source_workspace)
        })
    }

    pub(crate) fn has_pending_external_moves(&self) -> bool {
        !self.pending_external_moves.is_empty()
    }

    pub(crate) fn clear_pending_external_moves(&mut self) { self.pending_external_moves.clear(); }

    /// Direct topology, live membership, and pending moves have different authority.
    /// A live conflict can supersede a pending move; otherwise its target wins
    /// over a stale direct observation. Unknown live membership retains prior facts.
    pub(crate) fn resolve_native_space(
        &self,
        wsid: WindowServerId,
        observation: Option<SpaceId>,
        pending: Option<SpaceId>,
        live: Option<SpaceId>,
    ) -> Option<SpaceId> {
        match (observation, pending) {
            (Some(observed), Some(target)) if observed != target => {
                Some(if live == Some(observed) {
                    observed
                } else {
                    target
                })
            }
            (Some(observed), _) => Some(observed),
            (None, _) => live.or(pending).or(self.window_server_space(wsid)),
        }
    }

    /// Rift manages a valid AX window when admission passes and no external owner holds it.
    pub(crate) fn is_admitted(&self, wid: WindowId) -> bool {
        self.record(wid).is_some_and(|record| {
            !record.ax_invalidated
                && record.claim.is_none()
                && record.state.as_ref().is_some_and(WindowState::is_admitted)
        })
    }

    /// An explicit move can change retained ownership independently of placement.
    pub(crate) fn can_move_assigned_window(&self, wid: WindowId) -> bool {
        self.record(wid).is_some_and(|record| {
            !record.ax_invalidated
                && record.claim.is_none()
                && record.workspace.is_some()
                && record.state.as_ref().is_some_and(|w| w.allows_management(w.manage_override))
        })
    }

    /// Rules and admission are reconciled only for windows Rift may manage.
    pub(crate) fn can_reconcile_admission(&self, wid: WindowId) -> bool {
        self.record(wid).is_some_and(|record| {
            !record.ax_invalidated
                && record.claim.is_none()
                && record.state.as_ref().is_some_and(|window| !window.info.is_minimized)
        })
    }

    pub fn claim(&self, wid: WindowId) -> Option<WindowClaim> {
        self.record(wid).and_then(|record| record.claim)
    }

    pub fn is_claimed(&self, wid: WindowId) -> bool {
        self.record(wid).is_some_and(|record| record.claim.is_some())
    }

    pub fn claimed_windows(&self) -> impl Iterator<Item = WindowId> + '_ {
        self.claims.values().flatten().copied()
    }

    pub fn owner_claims(&self, owner: ClaimOwner) -> &[WindowId] {
        self.claims.get(&owner).map_or(&[], Vec::as_slice)
    }

    pub fn suppresses_focus_follows_mouse(&self, wid: Option<WindowId>) -> bool {
        wid.and_then(|wid| self.record(wid)).is_some_and(|record| {
            record.rule_suppresses_ffm
                || record.claim.is_some_and(|claim| {
                    claim.flags.contains(WindowClaimFlags::SUPPRESS_FOCUS_FOLLOWS_MOUSE)
                })
        })
    }

    /// The window `owner` means by `wid`: its own claim by current, then original, id (an
    /// id reused after a rekey still reaches the claim), otherwise the window tracked as `wid`.
    pub fn resolve_claim_target(&self, owner: ClaimOwner, wid: WindowId) -> Option<WindowId> {
        let owned = self.owner_claims(owner);
        if owned.contains(&wid) {
            return Some(wid);
        }
        let original = owned
            .iter()
            .copied()
            .find(|current| self.claim(*current).is_some_and(|claim| claim.original == wid));
        original.or_else(|| self.contains_window(wid).then_some(wid))
    }

    /// Claim a tracked window, holding its assignment until release.
    pub fn insert_claim(&mut self, wid: WindowId, owner: ClaimOwner, flags: WindowClaimFlags) {
        debug_assert!(self.contains_window(wid) && !self.is_claimed(wid));
        let workspace = self.take_assignment(wid);
        self.windows.get_mut(&wid).unwrap().claim = Some(WindowClaim {
            owner,
            flags,
            original: wid,
            workspace,
        });
        self.claims.entry(owner).or_default().push(wid);
    }

    pub fn set_claim_flags(&mut self, wid: WindowId, flags: WindowClaimFlags) {
        if let Some(claim) = self.windows.get_mut(&wid).and_then(|record| record.claim.as_mut()) {
            claim.flags = flags;
        }
    }

    /// End a claim. The caller restores the returned assignment if it is still valid.
    pub fn remove_claim(&mut self, wid: WindowId) -> Option<WindowClaim> {
        let claim = self.windows.get_mut(&wid)?.claim.take()?;
        self.unindex_claim(claim.owner, wid);
        self.prune_window_record(wid);
        Some(claim)
    }

    fn unindex_claim(&mut self, owner: ClaimOwner, wid: WindowId) {
        if let Some(windows) = self.claims.get_mut(&owner) {
            windows.retain(|window| *window != wid);
            if windows.is_empty() {
                self.claims.remove(&owner);
            }
        }
    }

    fn take_assignment(&mut self, wid: WindowId) -> Option<VirtualWorkspaceId> {
        let assignment = self.windows.get_mut(&wid)?.workspace.take()?;
        self.remove_window_from_workspace_index(wid, assignment);
        Some(assignment)
    }

    pub(crate) fn invalidate_ax_identity(&mut self, wid: WindowId) -> bool {
        self.windows
            .get_mut(&wid)
            .is_some_and(|record| !std::mem::replace(&mut record.ax_invalidated, true))
    }

    /// Only a fresh AX observation validates an invalidated identity.
    pub(crate) fn validate_ax_identity(&mut self, wid: WindowId) -> bool {
        self.windows
            .get_mut(&wid)
            .is_some_and(|r| std::mem::take(&mut r.ax_invalidated))
    }

    /// Live windows can lose heuristic admission as their AX/native metadata
    /// changes. Suspend their layout participation without forgetting ownership;
    /// only an explicit exclusion or retirement should discard that ownership.
    pub(crate) fn is_temporarily_unavailable(&self, wid: WindowId) -> bool {
        self.record(wid).is_some_and(|r| r.ax_invalidated)
            || self.window(wid).is_some_and(|w| {
                w.info.is_minimized || (w.manage_override != Some(false) && !w.is_admitted())
            })
            || self.is_window_native_fullscreen_suspended(wid)
    }

    pub(crate) fn is_visible_admitted(&self, wid: WindowId) -> bool {
        self.is_admitted(wid)
            && self
                .record(wid)
                .and_then(WindowRecord::window_server_id)
                .is_some_and(|wsid| self.is_window_visible(wsid))
    }

    /// Restore identity for native presence or a return to the recorded user Space.
    pub(crate) fn restore_native_identity(
        &self,
        wsid: Option<WindowServerId>,
        original: WindowId,
    ) -> Option<NativeFullscreenRestoration> {
        let record = wsid
            .and_then(|wsid| self.native_fullscreen_record_for_window_server_id(wsid))
            .or_else(|| self.native_fullscreen_record_for_window(original))?;
        if !matches!(record.transition, NativeFullscreenTransition::ExitObserved(_)) {
            return None;
        }
        let bound = record.window_server_id.and_then(|id| self.tracked_window_id(id));
        // A specific appearance follows the record's current AX identity first;
        // a Space return follows its surviving native binding first.
        let window = [
            wsid.map(|_| record.current_window_id),
            bound,
            Some(record.current_window_id),
            wsid.and_then(|id| self.tracked_window_id(id)),
            wsid.map(|_| original),
        ]
        .into_iter()
        .flatten()
        .find(|wid| self.is_admitted(*wid));
        let previous_assignment = window
            .is_some_and(|wid| wid != original && self.workspace_for_window(original).is_some())
            .then_some(original);
        Some(NativeFullscreenRestoration {
            record,
            window,
            previous_assignment,
        })
    }

    /// Native fullscreen suspends admission while retaining identity and ownership.
    /// Only positive entry/discovery evidence may establish this suspension.
    pub(crate) fn observe_native_fullscreen(
        &mut self,
        wsid: WindowServerId,
        space: SpaceId,
        fallback_user_space: Option<SpaceId>,
        pid: Option<i32>,
    ) -> Option<WindowId> {
        let lifecycle = self
            .native_fullscreen_record_for_window_server_id(wsid)
            .map(|record| (record.fullscreen_space, record.transition))
            .or_else(|| {
                self.pending_native_fullscreen_record_for_window_server_id(wsid)
                    .map(|record| (record.fullscreen_space, record.transition))
            });
        if lifecycle.is_some_and(|(fullscreen, transition)| {
            fullscreen == space && matches!(transition, NativeFullscreenTransition::ExitObserved(_))
        }) {
            return None;
        }
        self.set_window_server_space(wsid, Some(space));
        if let Some(wid) = self.tracked_window_id(wsid) {
            let assignment = self.workspace_for_window(wid);
            self.suspend_window_to_native_fullscreen(
                wid,
                Some(wsid),
                fallback_user_space,
                space,
                NativeFullscreenTransition::Suspended,
            );
            assignment.map(|_| wid)
        } else {
            if let Some(pid) =
                pid.or_else(|| self.get_window_server_info(wsid).map(|info| info.pid))
            {
                self.suspend_window_server_to_native_fullscreen(
                    pid,
                    wsid,
                    fallback_user_space,
                    space,
                    NativeFullscreenTransition::Suspended,
                );
            }
            None
        }
    }

    pub(crate) fn observe_native_departure(
        &mut self,
        wsid: WindowServerId,
        reported_space: SpaceId,
        resolved_space: Option<SpaceId>,
        active_spaces: &HashSet<SpaceId>,
        ordered_in: Option<bool>,
        suitable: Option<bool>,
    ) -> NativeDeparture {
        if let Some(space) = resolved_space.filter(|space| *space != reported_space) {
            return NativeDeparture::Moved(
                self.observe_native_space(wsid, space, active_spaces.contains(&space)),
                space,
            );
        }
        let window = self.tracked_window_id(wsid);
        // Ordering out precedes fullscreen entry too. Only retire when the
        // independent native inventory also rejects this window identity.
        if let Some(wid) = window {
            if ordered_in == Some(false)
                && suitable == Some(false)
                && self.native_fullscreen_record_for_window(wid).is_none()
            {
                return NativeDeparture::Closed(wid);
            }
        }
        self.observe_native_space(wsid, reported_space, false);
        NativeDeparture::Hidden(window)
    }

    /// Bind a positive AX observation to its stable native identity. Persistent
    /// membership survives AX replacement; only projection rekeying is external.
    pub(crate) fn reconcile_ax_identity(
        &mut self,
        wid: WindowId,
        wsid: Option<WindowServerId>,
    ) -> Option<WindowId> {
        if let Some(old) = self.record(wid).and_then(WindowRecord::window_server_id)
            && Some(old) != wsid
        {
            self.remove_window_server_state(old);
            self.windows.get_mut(&wid).unwrap().pending_transfer = None;
        }
        let wsid = wsid?;
        let pending = self
            .tracked_window_id(wsid)
            .filter(|old| *old != wid)
            .and_then(|old| self.pending_external_moves.remove(&old));
        let previous = self.track_window_server_id(wsid, wid).filter(|old| *old != wid);
        if let Some(old) = previous {
            if !self.contains_window(wid) {
                let state = self.windows.get_mut(&old).and_then(|record| record.state.take());
                if let Some(state) = state {
                    self.insert_window(wid, state);
                }
            }
            self.replace_window_identity(old, wid);
            if let Some(pending) = pending
                && self.workspace_for_window(wid) == Some(pending.source_workspace)
            {
                self.pending_external_moves.insert(wid, pending);
            }
        }
        self.clear_window_server_observed(wsid);
        previous
    }

    pub(crate) fn observe_native_space(
        &mut self,
        wsid: WindowServerId,
        space: SpaceId,
        visible: bool,
    ) -> Option<WindowId> {
        self.set_window_server_space(wsid, Some(space));
        self.set_native_visibility(wsid, visible);
        let wid = self.tracked_window_id(wsid);
        if wid.is_some() {
            self.clear_window_server_observed(wsid);
        }
        wid
    }

    pub(crate) fn set_minimized_visibility(&mut self, wid: WindowId, minimized: bool) {
        if let Some(wsid) = self.record(wid).and_then(WindowRecord::window_server_id) {
            self.set_native_visibility(wsid, !minimized);
        }
        if let Some(record) = self.windows.get_mut(&wid) {
            record.visibility = if minimized {
                WindowVisibility::Minimized
            } else {
                WindowVisibility::Visible
            };
        }
    }

    /// Hidden is visibility evidence, never destruction. Return the owning PID
    /// for a targeted, coalesced AX refresh (including pending native identity).
    pub(crate) fn observe_native_visibility(
        &mut self,
        wsid: WindowServerId,
        visible: bool,
    ) -> Option<i32> {
        if !self.set_native_visibility(wsid, visible) {
            return None;
        }
        self.tracked_window_id(wsid)
            .map(|wid| wid.pid)
            .or_else(|| self.get_window_server_info(wsid).map(|info| info.pid))
    }

    /// A current successful AX omission is destructive only with native negative evidence.
    pub(crate) fn inventory_retirements(
        &self,
        pid: i32,
        observed: impl IntoIterator<Item = WindowId>,
        mut inactive: impl FnMut(WindowId) -> bool,
        mut observe: impl FnMut(WindowServerId, Option<WindowServerInfo>) -> InventoryWindowObservation,
    ) -> Vec<WindowId> {
        let observed: HashSet<_> = observed.into_iter().collect();
        self.window_ids_for_pid(pid)
            .filter_map(|wid| {
                let record = self.record(wid)?;
                if observed.contains(&wid)
                    || record.state.as_ref()?.info.is_minimized
                    || self.native_fullscreen_record_for_window(wid).is_some()
                    || inactive(wid)
                {
                    return None;
                }
                let wsid = record.window_server_id?;
                let observation = observe(wsid, self.get_window_server_info(wsid));
                if observation.suitable == Some(true)
                    && observation.ordered_in == Some(false)
                    && !record.ax_invalidated
                {
                    // AX omission can be caused by native ordering. After AX
                    // invalidation, omission plus ordering out confirms retirement;
                    // native suitability describes type, not AX liveness.
                    return None;
                }
                (observation.suitable == Some(false)
                    || observation.ordered_in == Some(false)
                    || observation.info.is_some_and(|info| {
                        info.layer != 0
                            || info.frame.size.width.abs() < 2.0
                            || info.frame.size.height.abs() < 2.0
                    }))
                .then_some(wid)
            })
            .collect()
    }

    /// Apply native presence and visibility, returning only affected logical
    /// ownership requiring location confirmation. Unmapped/inactive windows
    /// can become hidden without an unnecessary native membership query.
    pub(crate) fn reconcile_native_snapshot(
        &mut self,
        workspaces: &crate::model::virtual_workspace::WorkspaceStore,
        observed: &[(WindowServerId, Option<SpaceId>)],
        active_spaces: &HashSet<SpaceId>,
    ) -> HashSet<WindowServerId> {
        let observed_ids: HashSet<_> = observed.iter().map(|(wsid, _)| *wsid).collect();
        let hidden: Vec<_> = self
            .iter_visible_window_server_ids()
            .filter(|wsid| !observed_ids.contains(wsid))
            .collect();
        for wsid in hidden {
            self.mark_window_hidden(wsid);
        }
        for &(wsid, space) in observed {
            if let Some(space) = space {
                self.observe_native_space(wsid, space, true);
            } else {
                self.mark_window_visible(wsid);
            }
        }
        self.workspace_windows
            .values()
            .flat_map(|windows| windows.iter())
            .filter_map(|wid| {
                let record = self.record(*wid)?;
                let wsid = record.window_server_id?;
                (record.workspace.is_some_and(|assignment| {
                    workspaces
                        .workspaces
                        .get(assignment)
                        .is_some_and(|workspace| active_spaces.contains(&workspace.space))
                }) && self.native_fullscreen_record_for_window(*wid).is_none()
                    && !observed_ids.contains(&wsid))
                .then_some(wsid)
            })
            .collect()
    }

    /// Native absence may reflect ordering rather than an AX lifecycle change.
    /// Confirmed moves reconcile location; a live AX window keeps its ownership.
    pub(crate) fn reconcile_native_absence(
        &mut self,
        workspaces: &crate::model::virtual_workspace::WorkspaceStore,
        wsid: WindowServerId,
        active_spaces: &HashSet<SpaceId>,
        inactive_target: Option<SpaceId>,
        preserve_assignment: bool,
    ) -> Option<(WindowId, Option<SpaceId>)> {
        self.mark_window_hidden(wsid);
        let wid = self.tracked_window_id(wsid)?;
        let record = self.record(wid)?;
        // Hiding, minimizing and fullscreen all retain ownership while suspended.
        if self.is_temporarily_unavailable(wid)
            || !record.workspace.is_some_and(|assignment| {
                workspaces
                    .workspaces
                    .get(assignment)
                    .is_some_and(|workspace| active_spaces.contains(&workspace.space))
            })
        {
            return None;
        }
        if let Some(space) = inactive_target {
            self.set_window_server_space(wsid, Some(space));
            return Some((wid, Some(space)));
        }
        if preserve_assignment || self.is_admitted(wid) {
            return None;
        }
        Some((wid, None))
    }

    fn native_fullscreen_original_window(&self, window_id: WindowId) -> Option<WindowId> {
        if self.native_fullscreen_records_by_original_window.contains_key(&window_id) {
            Some(window_id)
        } else {
            self.native_fullscreen_original_window_by_current_window
                .get(&window_id)
                .copied()
        }
    }

    fn upsert_native_fullscreen_record(
        &mut self,
        record: NativeFullscreenRecord,
    ) -> NativeFullscreenRecord {
        if let Some(previous) = self
            .native_fullscreen_records_by_original_window
            .insert(record.original_window_id, record)
        {
            self.native_fullscreen_original_window_by_current_window
                .remove(&previous.current_window_id);
            if let Some(previous_wsid) = previous.window_server_id {
                self.native_fullscreen_original_window_by_window_server.remove(&previous_wsid);
            }
        }

        self.native_fullscreen_original_window_by_current_window
            .insert(record.current_window_id, record.original_window_id);
        if let Some(wsid) = record.window_server_id {
            self.native_fullscreen_original_window_by_window_server
                .insert(wsid, record.original_window_id);
        }

        record
    }

    fn remove_native_fullscreen_record_by_original_window(
        &mut self,
        original_window_id: WindowId,
    ) -> Option<NativeFullscreenRecord> {
        let record =
            self.native_fullscreen_records_by_original_window.remove(&original_window_id)?;
        self.native_fullscreen_original_window_by_current_window
            .remove(&record.current_window_id);
        if let Some(wsid) = record.window_server_id {
            self.native_fullscreen_original_window_by_window_server.remove(&wsid);
        }
        Some(record)
    }

    fn remove_window_from_workspace_index(
        &mut self,
        window_id: WindowId,
        assignment: VirtualWorkspaceId,
    ) {
        self.pending_external_moves.remove(&window_id);
        let should_prune = if let Some(windows) = self.workspace_windows.get_mut(&assignment) {
            windows.remove(&window_id);
            windows.is_empty()
        } else {
            false
        };
        if should_prune {
            self.workspace_windows.remove(&assignment);
        }
    }

    fn add_window_to_workspace_index(
        &mut self,
        window_id: WindowId,
        assignment: VirtualWorkspaceId,
    ) {
        self.workspace_windows.entry(assignment).or_default().insert(window_id);
    }

    pub(crate) fn window(&self, window_id: WindowId) -> Option<&WindowState> {
        self.windows.get(&window_id).and_then(|record| record.state.as_ref())
    }

    pub(crate) fn window_mut(&mut self, window_id: WindowId) -> Option<&mut WindowState> {
        self.windows.get_mut(&window_id).and_then(|record| record.state.as_mut())
    }

    pub(crate) fn insert_window(&mut self, window_id: WindowId, mut window: WindowState) {
        if let Some(size) = self
            .native_fullscreen_record_for_window(window_id)
            .and_then(|record| record.initial_size)
        {
            window.info.frame.size = size;
        }
        let wsid = window.info.sys_id;
        let retained_workspace = {
            let record = self.windows.entry(window_id).or_default();
            record.state = Some(window);
            record.ax_invalidated = false;
            record.workspace
        };
        self.app_windows.entry(window_id.pid).or_default().insert(window_id);
        if let Some(workspace) = retained_workspace {
            self.add_window_to_workspace_index(window_id, workspace);
        }
        if let Some(wsid) = wsid {
            self.track_window_server_id(wsid, window_id);
        }
    }

    pub(crate) fn project_floating_frame(
        &mut self,
        window: WindowId,
        frame: objc2_core_foundation::CGRect,
        source: Option<objc2_core_foundation::CGRect>,
        target: objc2_core_foundation::CGRect,
    ) -> objc2_core_foundation::CGRect {
        let Some(record) = self.windows.get_mut(&window) else {
            return frame;
        };
        let retained = record.floating_display_geometry;
        let (intended, viewport) = retained.map_or((frame, source), |intent| {
            (intent.intended, Some(intent.viewport))
        });
        let minimum = record.state.as_ref().map_or_else(Default::default, |state| {
            if state.info.is_resizable {
                state.info.min_size.unwrap_or_default()
            } else {
                intended.size
            }
        });
        let projected = crate::sys::geometry::frame_on_display(intended, viewport, target, minimum);
        record.floating_display_geometry = viewport
            .filter(|_| projected != intended)
            .map(|viewport| FloatingDisplayGeometry { intended, viewport });
        projected
    }

    /// Accepted user geometry supersedes any temporary display projection.
    pub(crate) fn clear_floating_display_geometry(&mut self, window: WindowId) {
        if let Some(record) = self.windows.get_mut(&window) {
            record.floating_display_geometry = None;
        }
    }

    pub fn record(&self, window_id: WindowId) -> Option<&WindowRecord> {
        self.windows.get(&window_id)
    }

    pub fn contains_window(&self, window_id: WindowId) -> bool { self.window(window_id).is_some() }

    pub fn tracked_window_count(&self) -> usize {
        self.windows.values().filter(|record| record.state.is_some()).count()
    }

    pub(crate) fn iter_windows(&self) -> impl Iterator<Item = (WindowId, &WindowState)> + '_ {
        self.windows.iter().filter_map(|(&window_id, record)| {
            record.state.as_ref().map(|state| (window_id, state))
        })
    }

    pub fn window_ids_for_pid(&self, pid: i32) -> impl Iterator<Item = WindowId> + '_ {
        self.app_windows
            .get(&pid)
            .into_iter()
            .flat_map(|windows| windows.iter().copied())
    }

    pub fn iter_window_server_ids(&self) -> impl Iterator<Item = WindowServerId> + '_ {
        self.window_servers.keys().copied()
    }

    pub fn iter_tracked_window_server_ids(&self) -> impl Iterator<Item = WindowServerId> + '_ {
        self.window_servers
            .iter()
            .filter_map(|(&wsid, record)| record.window_id.map(|_| wsid))
    }

    pub fn iter_visible_window_server_ids(&self) -> impl Iterator<Item = WindowServerId> + '_ {
        self.window_servers
            .iter()
            .filter_map(|(&wsid, record)| record.visible.then_some(wsid))
    }

    pub fn window_server_info_count(&self) -> usize {
        self.window_servers.values().filter(|record| record.info.is_some()).count()
    }

    pub fn visible_window_server_count(&self) -> usize {
        self.window_servers.values().filter(|record| record.visible).count()
    }

    fn server_record_mut(&mut self, wsid: WindowServerId) -> &mut WindowServerRecord {
        self.window_servers.entry(wsid).or_default()
    }

    fn prune_window_record(&mut self, window_id: WindowId) {
        let should_remove = self.windows.get(&window_id).is_some_and(|record| {
            record.state.is_none()
                && record.window_server_id.is_none()
                && record.workspace.is_none()
                && !record.rule_floating
                && !record.rule_suppresses_ffm
                && record.claim.is_none()
        });
        if should_remove {
            self.windows.remove(&window_id);
            if let Some(windows) = self.app_windows.get_mut(&window_id.pid) {
                windows.remove(&window_id);
                if windows.is_empty() {
                    self.app_windows.remove(&window_id.pid);
                }
            }
        }
    }

    fn prune_window_server_record(&mut self, wsid: WindowServerId) {
        let should_remove =
            self.window_servers.get(&wsid).is_some_and(WindowServerRecord::is_empty);
        if should_remove {
            self.window_servers.remove(&wsid);
        }
    }

    pub fn tracked_window_id(&self, wsid: WindowServerId) -> Option<WindowId> {
        self.window_servers.get(&wsid).and_then(|record| record.window_id)
    }

    pub fn track_window_server_id(
        &mut self,
        wsid: WindowServerId,
        window_id: WindowId,
    ) -> Option<WindowId> {
        let (old, pending_record) = {
            let record = self.server_record_mut(wsid);
            let old = record.window_id;
            record.window_id = Some(window_id);
            let pending = record.pending_native_fullscreen.take();
            (old, pending)
        };
        if let Some(old) = old.filter(|old| *old != window_id)
            && let Some(record) = self.windows.get_mut(&old)
        {
            record.window_server_id = None;
            self.pending_external_moves.remove(&old);
        }
        if let Some(previous_wsid) = self
            .windows
            .get(&window_id)
            .and_then(|record| record.window_server_id)
            .filter(|previous| *previous != wsid)
        {
            self.pending_external_moves.remove(&window_id);
            if let Some(record) = self.window_servers.get_mut(&previous_wsid) {
                record.window_id = None;
                self.prune_window_server_record(previous_wsid);
            }
        }
        let window = self.windows.entry(window_id).or_default();
        window.window_server_id = Some(wsid);
        self.app_windows.entry(window_id.pid).or_default().insert(window_id);
        if let Some(pending_record) = pending_record {
            if pending_record.pid != window_id.pid {
                self.prune_window_server_record(wsid);
                return old;
            }
            let _ = self.suspend_window_to_native_fullscreen(
                window_id,
                Some(wsid),
                pending_record.last_known_user_space,
                pending_record.fullscreen_space,
                pending_record.transition,
            );
        } else if let Some(original_window_id) = self.native_fullscreen_original_window(window_id)
            && let Some(mut native_record) =
                self.remove_native_fullscreen_record_by_original_window(original_window_id)
        {
            native_record.window_server_id = Some(wsid);
            self.upsert_native_fullscreen_record(native_record);
        }
        self.prune_window_server_record(wsid);
        old
    }

    pub fn track_window_server_info(&mut self, info: WindowServerInfo) -> Option<WindowServerInfo> {
        let record = self.server_record_mut(info.id);
        let old = record.info;
        record.info = Some(info);
        old
    }

    pub fn get_window_server_info(&self, wsid: WindowServerId) -> Option<WindowServerInfo> {
        self.window_servers.get(&wsid).and_then(|record| record.info)
    }

    pub fn knows_window_server_id(&self, wsid: WindowServerId) -> bool {
        self.window_servers.get(&wsid).is_some_and(|record| record.info.is_some())
    }

    fn set_native_visibility(&mut self, wsid: WindowServerId, visible: bool) -> bool {
        let record = if visible {
            self.server_record_mut(wsid)
        } else if let Some(record) = self.window_servers.get_mut(&wsid) {
            record
        } else {
            return false;
        };
        let mut changed = std::mem::replace(&mut record.visible, visible) != visible;
        if let Some(wid) = record.window_id {
            let visibility = if visible {
                WindowVisibility::Visible
            } else {
                WindowVisibility::Hidden
            };
            let window = self.windows.entry(wid).or_default();
            changed |= std::mem::replace(&mut window.visibility, visibility) != visibility;
        } else if !visible {
            record.observed = false;
        }
        self.prune_window_server_record(wsid);
        changed
    }

    pub fn mark_window_visible(&mut self, wsid: WindowServerId) -> bool {
        self.set_native_visibility(wsid, true)
    }

    pub fn mark_window_hidden(&mut self, wsid: WindowServerId) -> bool {
        self.set_native_visibility(wsid, false)
    }

    pub fn clear_visible_windows(&mut self) {
        for record in self.window_servers.values_mut() {
            record.visible = false;
            if let Some(wid) = record.window_id {
                self.windows.entry(wid).or_default().visibility = WindowVisibility::Hidden;
            }
        }
        self.window_servers.retain(|_, record| !record.is_empty());
    }

    pub(crate) fn observe_native_window(&mut self, info: WindowServerInfo) -> Option<WindowId> {
        self.track_window_server_info(info);
        self.mark_window_visible(info.id);
        let wid = self.tracked_window_id(info.id)?;
        self.clear_window_server_observed(info.id);
        let window = self.window_mut(wid)?;
        if info.layer == 0 {
            window.frame_monotonic = info.frame;
        }
        Some(wid)
    }

    pub fn is_window_visible(&self, wsid: WindowServerId) -> bool {
        self.window_servers.get(&wsid).is_some_and(|record| record.visible)
    }

    pub fn mark_window_server_observed(&mut self, wsid: WindowServerId) -> bool {
        let record = self.server_record_mut(wsid);
        let changed = !record.observed;
        record.observed = true;
        changed
    }

    pub fn clear_window_server_observed(&mut self, wsid: WindowServerId) -> bool {
        let changed = self.window_servers.get(&wsid).is_some_and(|record| record.observed);
        if let Some(record) = self.window_servers.get_mut(&wsid) {
            record.observed = false;
        }
        self.prune_window_server_record(wsid);
        changed
    }

    pub fn is_window_server_observed(&self, wsid: WindowServerId) -> bool {
        self.window_servers.get(&wsid).is_some_and(|record| record.observed)
    }

    pub fn has_pending_window_for_pid(&self, pid: i32) -> bool {
        self.window_servers.values().any(|record| {
            record.observed
                && record.visible
                && record.window_id.is_none()
                && record.info.is_some_and(|info| info.pid == pid)
        })
    }

    pub fn set_window_server_space(&mut self, wsid: WindowServerId, space: Option<SpaceId>) {
        let record = self.server_record_mut(wsid);
        record.space = space;
        self.prune_window_server_record(wsid);
    }

    pub fn window_server_space(&self, wsid: WindowServerId) -> Option<SpaceId> {
        self.window_servers.get(&wsid).and_then(|record| record.space)
    }

    pub fn remove_window_server_state(&mut self, wsid: WindowServerId) -> Option<WindowId> {
        let wid = self.tracked_window_id(wsid);
        if let Some(record) = self.window_servers.get_mut(&wsid) {
            record.window_id = None;
            record.visible = false;
            record.observed = false;
            record.space = None;
            record.info = None;
            record.pending_native_fullscreen = None;
        }
        if let Some(wid) = wid
            && let Some(record) = self.windows.get_mut(&wid)
        {
            record.window_server_id = None;
            self.pending_external_moves.remove(&wid);
        }
        self.prune_window_server_record(wsid);
        wid
    }

    pub fn suspend_window_to_native_fullscreen(
        &mut self,
        window_id: WindowId,
        window_server_id: Option<WindowServerId>,
        fallback_last_known_user_space: Option<SpaceId>,
        fullscreen_space: SpaceId,
        transition: NativeFullscreenTransition,
    ) -> NativeFullscreenRecord {
        let original_window_id =
            self.native_fullscreen_original_window(window_id).unwrap_or(window_id);
        let existing = self
            .native_fullscreen_records_by_original_window
            .get(&original_window_id)
            .copied();
        let workspace = self.workspace_for_window(window_id);
        let record = NativeFullscreenRecord {
            original_window_id,
            current_window_id: window_id,
            window_server_id: window_server_id
                .or_else(|| existing.and_then(|record| record.window_server_id)),
            workspace: workspace.or_else(|| existing.and_then(|record| record.workspace)),
            last_known_user_space: fallback_last_known_user_space
                .or_else(|| existing.and_then(|record| record.last_known_user_space)),
            fullscreen_space,
            transition,
            initial_size: existing.and_then(|record| record.initial_size),
        };
        self.windows.entry(window_id).or_default();
        self.app_windows.entry(window_id.pid).or_default().insert(window_id);
        self.upsert_native_fullscreen_record(record)
    }

    pub fn suspend_window_server_to_native_fullscreen(
        &mut self,
        pid: i32,
        window_server_id: WindowServerId,
        fallback_last_known_user_space: Option<SpaceId>,
        fullscreen_space: SpaceId,
        transition: NativeFullscreenTransition,
    ) -> PendingNativeFullscreenRecord {
        let state = {
            let existing = self
                .window_servers
                .get(&window_server_id)
                .and_then(|record| record.pending_native_fullscreen);
            PendingNativeFullscreenState {
                pid,
                last_known_user_space: fallback_last_known_user_space
                    .or_else(|| existing.and_then(|record| record.last_known_user_space)),
                fullscreen_space,
                transition,
            }
        };
        self.server_record_mut(window_server_id).pending_native_fullscreen = Some(state);
        PendingNativeFullscreenRecord {
            pid: state.pid,
            window_server_id,
            last_known_user_space: state.last_known_user_space,
            fullscreen_space: state.fullscreen_space,
            transition: state.transition,
        }
    }

    pub fn native_fullscreen_record_for_window(
        &self,
        window_id: WindowId,
    ) -> Option<NativeFullscreenRecord> {
        let original_window_id = self.native_fullscreen_original_window(window_id)?;
        self.native_fullscreen_records_by_original_window
            .get(&original_window_id)
            .copied()
    }

    pub fn native_fullscreen_record_for_window_server_id(
        &self,
        wsid: WindowServerId,
    ) -> Option<NativeFullscreenRecord> {
        let original_window_id =
            self.native_fullscreen_original_window_by_window_server.get(&wsid).copied()?;
        self.native_fullscreen_records_by_original_window
            .get(&original_window_id)
            .copied()
    }

    pub fn pending_native_fullscreen_record_for_window_server_id(
        &self,
        wsid: WindowServerId,
    ) -> Option<PendingNativeFullscreenRecord> {
        self.window_servers
            .get(&wsid)
            .and_then(|record| record.pending_native_fullscreen)
            .map(|record| PendingNativeFullscreenRecord {
                pid: record.pid,
                window_server_id: wsid,
                last_known_user_space: record.last_known_user_space,
                fullscreen_space: record.fullscreen_space,
                transition: record.transition,
            })
    }

    pub fn iter_native_fullscreen_records(
        &self,
    ) -> impl Iterator<Item = NativeFullscreenRecord> + '_ {
        self.native_fullscreen_records_by_original_window.values().copied()
    }

    /// Absence is inconclusive. Exit evidence is positive user membership or a
    /// corroborated destruction, and either counts only once the fullscreen Space
    /// is gone: a window listed beside its live fullscreen Space is transitional.
    pub(crate) fn note_fullscreen_exits(
        &mut self,
        existing: &HashSet<SpaceId>,
        destroyed: &HashSet<SpaceId>,
        membership: &HashMap<WindowServerId, SpaceId>,
    ) {
        let exited = |wsid: Option<WindowServerId>, space: SpaceId| {
            !existing.contains(&space)
                && (wsid.is_some_and(|id| membership.contains_key(&id))
                    || destroyed.contains(&space))
        };
        for record in self.native_fullscreen_records_by_original_window.values_mut() {
            if exited(record.window_server_id, record.fullscreen_space) {
                let observed = record.window_server_id.and_then(|id| membership.get(&id).copied());
                record.transition = NativeFullscreenTransition::ExitObserved(observed.or(
                    match record.transition {
                        NativeFullscreenTransition::ExitObserved(space) => space,
                        _ => None,
                    },
                ));
            }
        }
        for (&id, server) in &mut self.window_servers {
            if let Some(record) = server.pending_native_fullscreen.as_mut()
                && exited(Some(id), record.fullscreen_space)
            {
                record.transition =
                    NativeFullscreenTransition::ExitObserved(membership.get(&id).copied());
            }
        }
    }

    pub(crate) fn note_window_server_fullscreen_exit(
        &mut self,
        wsid: WindowServerId,
        space: SpaceId,
    ) {
        if let Some(record) = self.native_fullscreen_record_for_window_server_id(wsid) {
            self.note_fullscreen_exit(record.current_window_id, space);
        }
        if let Some(record) = self
            .window_servers
            .get_mut(&wsid)
            .and_then(|server| server.pending_native_fullscreen.as_mut())
        {
            record.transition = NativeFullscreenTransition::ExitObserved(Some(space));
        }
    }

    /// AX destruction during native fullscreen can be an identity replacement.
    /// Retain ownership, classification, transfer intent and the native binding.
    pub(crate) fn suspend_fullscreen_ax_identity(&mut self, window: WindowId) -> bool {
        let Some(original) = self.native_fullscreen_original_window(window) else {
            return false;
        };
        if let Some(state) = self.windows.get_mut(&window).and_then(|record| record.state.take()) {
            let record =
                self.native_fullscreen_records_by_original_window.get_mut(&original).unwrap();
            record.initial_size.get_or_insert(state.info.frame.size);
        }
        true
    }

    pub(crate) fn note_fullscreen_exit(&mut self, window: WindowId, space: SpaceId) {
        if let Some(original) = self.native_fullscreen_original_window(window) {
            self.native_fullscreen_records_by_original_window
                .get_mut(&original)
                .unwrap()
                .transition = NativeFullscreenTransition::ExitObserved(Some(space));
        }
    }

    pub fn restore_window_from_native_fullscreen(
        &mut self,
        window_id: WindowId,
    ) -> Option<NativeFullscreenRecord> {
        let original_window_id = self.native_fullscreen_original_window(window_id)?;
        let record = self.remove_native_fullscreen_record_by_original_window(original_window_id)?;
        Some(record)
    }

    pub fn is_window_native_fullscreen_suspended(&self, window_id: WindowId) -> bool {
        self.native_fullscreen_record_for_window(window_id).is_some_and(|record| {
            matches!(
                record.transition,
                NativeFullscreenTransition::Suspended | NativeFullscreenTransition::ExitObserved(_)
            )
        })
    }

    pub fn is_window_server_id_native_fullscreen_suspended(&self, wsid: WindowServerId) -> bool {
        self.native_fullscreen_record_for_window_server_id(wsid).is_some_and(|record| {
            matches!(
                record.transition,
                NativeFullscreenTransition::Suspended | NativeFullscreenTransition::ExitObserved(_)
            )
        })
    }

    pub fn pending_native_fullscreen_pid_for_window_server_id(
        &self,
        wsid: WindowServerId,
    ) -> Option<i32> {
        self.pending_native_fullscreen_record_for_window_server_id(wsid)
            .map(|record| record.pid)
    }

    pub fn assign_window_to_workspace(
        &mut self,
        window_id: WindowId,
        assignment: VirtualWorkspaceId,
    ) -> Option<VirtualWorkspaceId> {
        // A claimed window never enters the index; any placement updates its destination.
        if let Some(claim) = self.windows.get_mut(&window_id).and_then(|r| r.claim.as_mut()) {
            return claim.workspace.replace(assignment);
        }
        let old = self.windows.get(&window_id).and_then(|record| record.workspace);
        if old == Some(assignment) {
            return old;
        }
        if let Some(old_assignment) = old {
            self.remove_window_from_workspace_index(window_id, old_assignment);
        }
        self.windows.entry(window_id).or_default().workspace = Some(assignment);
        self.app_windows.entry(window_id.pid).or_default().insert(window_id);
        self.add_window_to_workspace_index(window_id, assignment);
        if let Some(original_window_id) = self.native_fullscreen_original_window(window_id)
            && let Some(mut record) =
                self.remove_native_fullscreen_record_by_original_window(original_window_id)
        {
            record.workspace = Some(assignment);
            self.upsert_native_fullscreen_record(record);
        }
        old
    }

    pub fn workspace_for_window(&self, window_id: WindowId) -> Option<VirtualWorkspaceId> {
        self.windows.get(&window_id).and_then(|record| record.workspace)
    }

    pub fn workspace_windows(&self, workspace_id: VirtualWorkspaceId) -> Vec<WindowId> {
        let mut windows: Vec<_> = self
            .workspace_windows
            .get(&workspace_id)
            .into_iter()
            .flat_map(|windows| windows.iter().copied())
            .collect();
        windows.sort_unstable_by_key(|wid| (wid.pid, wid.idx.get()));
        windows
    }

    pub fn workspace_window_count(&self, workspace_id: VirtualWorkspaceId) -> usize {
        self.workspace_windows.get(&workspace_id).map_or(0, HashSet::len)
    }

    /// Whether activating this workspace would have a window Rift can place.
    pub(crate) fn workspace_has_active_window(&self, workspace_id: VirtualWorkspaceId) -> bool {
        self.workspace_windows
            .get(&workspace_id)
            .is_some_and(|windows| windows.iter().any(|&wid| self.can_place_window(wid)))
    }

    pub fn remove_window_assignment(&mut self, window_id: WindowId) -> Option<VirtualWorkspaceId> {
        // A claim keeps its saved workspace until release; only workspace removal clears it.
        let old = self.windows.get_mut(&window_id).and_then(|record| {
            record.pending_transfer = None;
            record.workspace.take()
        });
        if let Some(old_assignment) = old {
            self.remove_window_from_workspace_index(window_id, old_assignment);
        }
        self.prune_window_record(window_id);
        old
    }

    /// Move workspace/rule metadata from an old AX window id to a new one when
    /// macOS rekeys the same WindowServer window across sleep/wake or similar
    /// churn. The caller remains responsible for replacing any layout/window
    /// state that still references `from`.
    pub(crate) fn replace_window_identity(&mut self, from: WindowId, to: WindowId) {
        if let Some(size) = self
            .window(from)
            .map(|window| window.info.frame.size)
            .or_else(|| self.native_fullscreen_record_for_window(from).and_then(|r| r.initial_size))
            && let Some(window) = self.window_mut(to)
        {
            window.info.frame.size = size;
        }
        self.transfer_persistent_window_metadata(from, to);
        self.remove_window(from);
    }

    fn transfer_persistent_window_metadata(&mut self, from: WindowId, to: WindowId) {
        if from == to {
            return;
        }

        let (workspace, rule_floating, rule_suppresses_ffm, placed, visibility, pending, geom) =
            match self.windows.get(&from) {
                Some(record) => (
                    record.workspace,
                    record.rule_floating,
                    record.rule_suppresses_ffm,
                    record.placed,
                    record.visibility,
                    record.pending_transfer,
                    record.floating_display_geometry,
                ),
                None => return,
            };

        let ax_invalidated = self.windows[&from].ax_invalidated;

        let target_workspace = self.windows.get(&to).and_then(|record| record.workspace);

        if let Some(assignment) = workspace {
            self.remove_window_from_workspace_index(from, assignment);
            if let Some(target_assignment) = target_workspace {
                self.remove_window_from_workspace_index(to, target_assignment);
            }
            self.add_window_to_workspace_index(to, assignment);
        }

        let target = self.windows.entry(to).or_default();
        if workspace.is_some() {
            target.workspace = workspace;
        }
        target.ax_invalidated |= ax_invalidated;
        target.rule_floating |= rule_floating;
        target.rule_suppresses_ffm |= rule_suppresses_ffm;
        target.placed |= placed;
        target.visibility = visibility;
        target.pending_transfer = pending;
        target.floating_display_geometry = geom;
        self.app_windows.entry(to.pid).or_default().insert(to);

        if let Some(source) = self.windows.get_mut(&from) {
            source.workspace = None;
            source.ax_invalidated = false;
            source.rule_floating = false;
            source.rule_suppresses_ffm = false;
            source.placed = false;
            source.pending_transfer = None;
            source.floating_display_geometry = None;
        }
        if let Some(mut claim) = self.windows.get_mut(&from).and_then(|r| r.claim.take()) {
            self.unindex_claim(claim.owner, from);
            // The recognized identity's claim wins. A claim taken on the provisional
            // replacement ends; its owner's requests then resolve to the surviving claim.
            if let Some(displaced) = self.windows.get_mut(&to).and_then(|r| r.claim.take()) {
                self.unindex_claim(displaced.owner, to);
                claim.workspace = claim.workspace.or(displaced.workspace);
                if displaced.owner != claim.owner {
                    tracing::warn!(
                        ?from,
                        ?to,
                        ?displaced,
                        "Identity merge ended a conflicting claim"
                    );
                }
            }
            self.windows.get_mut(&to).unwrap().claim = Some(claim);
            self.claims.entry(claim.owner).or_default().push(to);
        }
        // A replacement admitted before its predecessor was recognized yields to the claim.
        if self.is_claimed(to) {
            let replacement = self.take_assignment(to);
            let claim = self.windows.get_mut(&to).and_then(|r| r.claim.as_mut()).unwrap();
            claim.workspace = claim.workspace.or(replacement);
        }

        if let Some(original_window_id) = self.native_fullscreen_original_window(from)
            && let Some(mut record) =
                self.remove_native_fullscreen_record_by_original_window(original_window_id)
        {
            if record.current_window_id == from {
                record.current_window_id = to;
            }
            if record.workspace.is_none() {
                record.workspace = workspace;
            }
            if record.last_known_user_space.is_none() {
                record.last_known_user_space = self.native_space(to);
            }
            self.upsert_native_fullscreen_record(record);
        }

        self.prune_window_record(from);
    }

    /// Initial-placement defaults apply only until a window first enters a layout.
    pub fn mark_placed(&mut self, window_id: WindowId) {
        if let Some(record) = self.windows.get_mut(&window_id) {
            record.placed = true;
        }
    }

    pub fn is_placed(&self, window_id: WindowId) -> bool {
        self.windows.get(&window_id).is_some_and(|record| record.placed)
    }

    pub fn replace_rule_floating(&mut self, window_id: WindowId, value: bool) -> bool {
        let record = self.windows.entry(window_id).or_default();
        let previous = std::mem::replace(&mut record.rule_floating, value);
        self.prune_window_record(window_id);
        previous
    }

    pub fn clear_rule_floating(&mut self, window_id: WindowId) {
        if let Some(record) = self.windows.get_mut(&window_id) {
            record.rule_floating = false;
        }
        self.prune_window_record(window_id);
    }

    pub fn replace_rule_suppresses_ffm(&mut self, window_id: WindowId, value: bool) {
        if value {
            self.windows.entry(window_id).or_default().rule_suppresses_ffm = true;
        } else if let Some(record) = self.windows.get_mut(&window_id) {
            record.rule_suppresses_ffm = false;
            self.prune_window_record(window_id);
        }
    }

    pub fn rule_floating(&self, window_id: WindowId) -> bool {
        self.windows.get(&window_id).is_some_and(|record| record.rule_floating)
    }

    pub(crate) fn retire_window(&mut self, window: WindowId) {
        self.restore_window_from_native_fullscreen(window);
        self.remove_window(window);
    }

    pub fn remove_window(&mut self, window_id: WindowId) -> Option<WindowRecord> {
        let Some(record) = self.windows.remove(&window_id) else {
            return None;
        };
        if let Some(claim) = record.claim {
            self.unindex_claim(claim.owner, window_id);
        }
        if let Some(assignment) = record.workspace {
            self.remove_window_from_workspace_index(window_id, assignment);
        }
        if let Some(wsid) = record.window_server_id {
            self.remove_window_server_state(wsid);
        }
        if let Some(windows) = self.app_windows.get_mut(&window_id.pid) {
            windows.remove(&window_id);
            if windows.is_empty() {
                self.app_windows.remove(&window_id.pid);
            }
        }
        Some(record)
    }

    pub fn remove_windows_for_app(&mut self, pid: i32) {
        for window_id in self.app_windows.remove(&pid).into_iter().flatten() {
            self.remove_window(window_id);
        }

        let fullscreen_keys: Vec<_> = self
            .native_fullscreen_records_by_original_window
            .keys()
            .copied()
            .filter(|window_id| window_id.pid == pid)
            .collect();
        for original_window_id in fullscreen_keys {
            let _ = self.remove_native_fullscreen_record_by_original_window(original_window_id);
        }

        self.window_servers.retain(|_, record| {
            if record.info.is_some_and(|info| info.pid == pid) {
                return false;
            }
            if record.pending_native_fullscreen.is_some_and(|pending| pending.pid == pid) {
                record.pending_native_fullscreen = None;
            }
            !record.is_empty()
        });
    }

    pub fn iter_workspace_assignments(
        &self,
    ) -> impl Iterator<Item = (WindowId, VirtualWorkspaceId)> + '_ {
        self.windows.iter().filter_map(|(&window_id, record)| {
            record.workspace.map(|workspace| (window_id, workspace))
        })
    }

    pub fn workspace_assignment_count(&self) -> usize {
        self.windows.values().filter(|record| record.workspace.is_some()).count()
    }

    /// Native desktop replacement retires a catalog identity, including history
    /// whose AX window is currently suspended in native fullscreen.
    pub(crate) fn remap_workspace(
        &mut self,
        old: VirtualWorkspaceId,
        replacement: Option<VirtualWorkspaceId>,
    ) {
        for window in self.workspace_windows(old) {
            if let Some(id) = replacement {
                self.assign_window_to_workspace(window, id);
            } else {
                self.remove_window_assignment(window);
            }
        }
        for record in self.native_fullscreen_records_by_original_window.values_mut() {
            if record.workspace == Some(old) {
                record.workspace = replacement;
            }
        }
        for wid in self.claims.values().flatten() {
            if let Some(claim) = self.windows.get_mut(wid).and_then(|r| r.claim.as_mut())
                && claim.workspace == Some(old)
            {
                claim.workspace = replacement;
            }
        }
    }

    pub fn remap_space(&mut self, old_space: SpaceId, new_space: SpaceId) {
        if old_space == new_space {
            return;
        }

        for record in self.windows.values_mut() {
            if let Some(operation) = record.pending_transfer.as_mut()
                && operation.requested_space == old_space
            {
                operation.requested_space = new_space;
            }
        }
        for record in self.native_fullscreen_records_by_original_window.values_mut() {
            if let NativeFullscreenTransition::ExitObserved(Some(space)) = &mut record.transition
                && *space == old_space
            {
                *space = new_space;
            }
            if record.last_known_user_space == Some(old_space) {
                record.last_known_user_space = Some(new_space);
            }
        }
        for record in self.window_servers.values_mut() {
            if let Some(pending) = record.pending_native_fullscreen.as_mut() {
                if pending.last_known_user_space == Some(old_space) {
                    pending.last_known_user_space = Some(new_space);
                }
                if let NativeFullscreenTransition::ExitObserved(Some(space)) =
                    &mut pending.transition
                    && *space == old_space
                {
                    *space = new_space;
                }
            }
            if record.space == Some(old_space) {
                record.space = Some(new_space);
            }
        }
    }

    pub fn native_space(&self, window: WindowId) -> Option<SpaceId> {
        self.window_server_space(self.record(window)?.window_server_id?)
    }

    pub(crate) fn can_place_window(&self, window: WindowId) -> bool {
        self.record(window).is_none_or(|record| {
            !record.ax_invalidated
                && record.claim.is_none()
                && record.state.as_ref().is_none_or(WindowState::is_admitted)
                && !matches!(
                    record.visibility,
                    WindowVisibility::Hidden | WindowVisibility::Minimized
                )
        }) && self.native_fullscreen_record_for_window(window).is_none()
    }

    /// Coalesce repeated intent; only a new destination or newly available
    /// lifecycle context can start physical work. Exhaustion preserves intent.
    pub(crate) fn request_transfer(
        &mut self,
        window: WindowId,
        frame: Option<objc2_core_foundation::CGRect>,
        target: SpaceId,
        available: bool,
    ) -> bool {
        let available = available && self.can_place_window(window);
        self.pending_external_moves.remove(&window);
        let record = self.windows.entry(window).or_default();
        if let Some(operation) = record.pending_transfer.as_mut()
            && operation.requested_space == target
        {
            use crate::sys::geometry::SameAs;
            let resumed = available && operation.status == TransferStatus::Unavailable;
            // Newer geometry supersedes stale frames without resetting the budget.
            let new_frame = frame.is_some_and(|frame| {
                operation.requested_frame.is_none_or(|requested| !requested.same_as(frame))
            });
            if new_frame {
                operation.requested_frame = frame;
            }
            if !available {
                operation.status = TransferStatus::Unavailable;
            } else if resumed {
                operation.status = TransferStatus::Pending;
                operation.attempts = 0;
            }
            let write = available && operation.requested_frame.is_some() && (resumed || new_frame);
            if write {
                operation.last_revision = Some(self.topology_revision);
            }
            return write;
        }
        self.operation_generation = self.operation_generation.wrapping_add(1);
        let write = available && frame.is_some();
        record.pending_transfer = Some(PendingWindowTransfer {
            generation: self.operation_generation,
            requested_frame: frame,
            requested_space: target,
            started_revision: self.topology_revision,
            last_revision: write.then_some(self.topology_revision),
            attempts: 0,
            status: if available {
                TransferStatus::Pending
            } else {
                TransferStatus::Unavailable
            },
        });
        self.app_windows.entry(window.pid).or_default().insert(window);
        write
    }

    /// Retry only on accepted, complete topology revisions, with a fixed budget.
    /// Exhaustion keeps the logical intent; a frame acknowledgement never confirms Space membership.
    pub(crate) fn advance_transfer(
        &mut self,
        window: WindowId,
        revision: u64,
        available: bool,
    ) -> Option<PendingWindowTransfer> {
        let available = available && self.can_place_window(window);
        let record = self.windows.get_mut(&window)?;
        let frame = record.frame();
        let operation = record.pending_transfer.as_mut()?;
        if !available {
            operation.status = TransferStatus::Unavailable;
            return None;
        }
        if operation.status == TransferStatus::Unavailable {
            operation.status = TransferStatus::Pending;
            operation.attempts = 0;
            operation.last_revision = None;
        }
        operation.requested_frame = operation.requested_frame.or(frame);
        if operation.status != TransferStatus::Pending
            || operation.requested_frame.is_none()
            || operation.last_revision.is_some_and(|previous| revision <= previous)
        {
            return None;
        }
        operation.last_revision = Some(revision);
        if operation.attempts >= 2 {
            // Exhaustion changes retry authority, never accepted frame authority.
            operation.status = TransferStatus::Deferred;
            return None;
        }
        operation.attempts += 1;
        Some(*operation)
    }

    /// A new display set or Space identity is a new chance; unchanged topology never is.
    pub(crate) fn resume_deferred_transfers(&mut self) {
        for operation in self.windows.values_mut().filter_map(|r| r.pending_transfer.as_mut()) {
            if operation.status == TransferStatus::Deferred {
                operation.status = TransferStatus::Pending;
                operation.attempts = 0;
            }
        }
    }

    pub(crate) fn cancel_transfer(&mut self, window: WindowId) {
        if let Some(record) = self.windows.get_mut(&window) {
            record.pending_transfer = None;
        }
    }

    /// Only an accepted native membership snapshot can complete a transfer.
    pub(crate) fn confirm_transfer(
        &mut self,
        window_id: WindowId,
        generation: u64,
        revision: u64,
        observed: Option<SpaceId>,
    ) -> bool {
        let Some(record) = self.windows.get_mut(&window_id) else {
            return false;
        };
        if record.pending_transfer.is_some_and(|operation| {
            operation.generation == generation
                && revision >= self.topology_revision
                && revision >= operation.started_revision
                && Some(operation.requested_space) == observed
                && operation.last_revision.is_none_or(|last| revision >= last)
        }) {
            record.pending_transfer = None;
            true
        } else {
            false
        }
    }

    #[cfg(any(test, debug_assertions))]
    pub fn debug_assert_invariants(&self) {
        for (&wid, record) in &self.windows {
            debug_assert!(self.app_windows.get(&wid.pid).is_some_and(|ids| ids.contains(&wid)));
            if let Some(wsid) = record.window_server_id {
                debug_assert_eq!(self.tracked_window_id(wsid), Some(wid));
            }
            if let Some(workspace) = record.workspace {
                let indexed =
                    self.workspace_windows.get(&workspace).is_some_and(|ids| ids.contains(&wid));
                debug_assert!(indexed);
            }
            if let Some(claim) = record.claim {
                debug_assert!(record.workspace.is_none());
                debug_assert!(self.owner_claims(claim.owner).contains(&wid));
            }
        }
        for (&wid, pending) in &self.pending_external_moves {
            debug_assert_eq!(self.workspace_for_window(wid), Some(pending.source_workspace));
        }
        for (&owner, ids) in &self.claims {
            debug_assert!(!ids.is_empty());
            debug_assert!(ids.iter().all(|wid| self.claim(*wid).is_some_and(|c| c.owner == owner)));
        }
        for (&pid, ids) in &self.app_windows {
            debug_assert!(ids.iter().all(|wid| wid.pid == pid && self.windows.contains_key(wid)));
        }
        for (&wsid, server) in &self.window_servers {
            if let Some(wid) = server.window_id {
                debug_assert_eq!(
                    self.windows.get(&wid).and_then(|record| record.window_server_id),
                    Some(wsid)
                );
            }
        }
        for (workspace, ids) in &self.workspace_windows {
            debug_assert!(ids.iter().all(|wid| {
                self.windows.get(wid).is_some_and(|record| {
                    record.workspace.is_some_and(|assignment| assignment == *workspace)
                })
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::virtual_workspace::WorkspaceStore;

    #[test]
    fn transfer_budget_deferral_supersession_and_authoritative_confirmation() {
        let mut store = WindowStore::default();
        let window = WindowId::new(42, 1);
        let (a, b) = (SpaceId::new(1), SpaceId::new(2));
        let frame = Some(objc2_core_foundation::CGRect::ZERO);
        store.accept_topology_revision(10);
        assert!(store.request_transfer(window, frame, a, true));
        let first = store.record(window).unwrap().pending_transfer().unwrap();
        assert!(!store.request_transfer(window, frame, a, true));
        for (revision, observed) in [(9, Some(a)), (11, None), (11, Some(b))] {
            assert!(!store.confirm_transfer(window, first.generation, revision, observed));
        }
        for (revision, writes) in [
            (11, true),
            (11, false),
            (12, true),
            (13, false),
            (14, false),
        ] {
            assert_eq!(store.advance_transfer(window, revision, true).is_some(), writes);
        }
        assert_eq!(
            store.record(window).unwrap().pending_transfer().unwrap().status,
            TransferStatus::Deferred
        );
        assert!(!store.request_transfer(window, frame, a, true));
        assert!(!store.request_transfer(window, frame, b, false));
        let second = store.record(window).unwrap().pending_transfer().unwrap();
        assert!(second.generation > first.generation);
        assert!(!store.confirm_transfer(window, first.generation, 15, Some(a)));
        assert!(store.advance_transfer(window, 15, true).is_some());
        assert!(!store.confirm_transfer(window, second.generation, 14, Some(b)));
        assert!(store.confirm_transfer(window, second.generation, 16, Some(b)));
        assert!(store.record(window).unwrap().pending_transfer().is_none());
        store.accept_topology_revision(20);
        store.request_transfer(window, frame, a, true);
        let current = store.record(window).unwrap().pending_transfer().unwrap();
        assert!(!store.confirm_transfer(window, current.generation, 19, Some(a)));
        assert!(store.confirm_transfer(window, current.generation, 20, Some(a)));
    }

    #[test]
    fn app_termination_clears_stale_pending_fullscreen_without_erasing_another_pid() {
        let mut store = WindowStore::default();
        let wsid = WindowServerId::new(42);
        store.track_window_server_info(WindowServerInfo {
            id: wsid,
            pid: 8,
            layer: 0,
            frame: Default::default(),
            min_frame: Default::default(),
            max_frame: Default::default(),
            attributes: Default::default(),
        });
        store.suspend_window_server_to_native_fullscreen(
            7,
            wsid,
            Some(SpaceId::new(1)),
            SpaceId::new(99),
            NativeFullscreenTransition::Suspended,
        );
        store.remove_windows_for_app(7);
        assert_eq!(store.get_window_server_info(wsid).unwrap().pid, 8);
        assert!(store.pending_native_fullscreen_record_for_window_server_id(wsid).is_none());
        store.debug_assert_invariants();
    }

    #[test]
    fn pending_registration_requires_visible_unmapped_window_for_pid() {
        let mut store = WindowStore::default();
        let wsid = WindowServerId::new(77);
        store.track_window_server_info(WindowServerInfo {
            id: wsid,
            pid: 2,
            layer: 0,
            frame: Default::default(),
            min_frame: Default::default(),
            max_frame: Default::default(),
            attributes: Default::default(),
        });
        store.mark_window_server_observed(wsid);
        assert!(!store.has_pending_window_for_pid(2));
        store.mark_window_visible(wsid);
        assert!(store.has_pending_window_for_pid(2));
        assert!(!store.has_pending_window_for_pid(3));
        store.track_window_server_id(wsid, WindowId::new(2, 1));
        assert!(!store.has_pending_window_for_pid(2));
    }

    #[test]
    fn authoritative_space_only_record_is_not_pruned() {
        let mut window_store = WindowStore::default();
        let wsid = WindowServerId::new(77);
        let space = SpaceId::new(9);

        window_store.set_window_server_space(wsid, Some(space));

        assert_eq!(window_store.window_server_space(wsid), Some(space));
        assert_eq!(window_store.iter_window_server_ids().collect::<Vec<_>>(), vec![
            wsid
        ]);
    }

    #[test]
    fn authoritative_space_record_is_pruned_when_space_is_cleared() {
        let mut window_store = WindowStore::default();
        let wsid = WindowServerId::new(78);

        window_store.set_window_server_space(wsid, Some(SpaceId::new(10)));
        window_store.set_window_server_space(wsid, None);

        assert_eq!(window_store.window_server_space(wsid), None);
        assert!(window_store.iter_window_server_ids().next().is_none());
    }

    fn admitted(wid: WindowId, wsid: WindowServerId) -> WindowState {
        let mut state = WindowState::from(crate::sys::app::WindowInfo {
            has_native_tabs: false,
            is_standard: true,
            is_root: true,
            is_minimized: false,
            is_resizable: true,
            lacks_fullscreen_button: false,
            min_size: None,
            max_size: None,
            title: format!("{wid:?}"),
            frame: objc2_core_foundation::CGRect::ZERO,
            sys_id: Some(wsid),
            bundle_id: None,
            path: None,
            ax_role: None,
            ax_subrole: None,
            ignores_mouse_events: false,
        });
        state.is_manageable = true;
        state
    }

    #[test]
    fn minimized_membership_survives_reconciliation_until_permanent_removal() {
        let mut store = WindowStore::default();
        let mut workspaces = WorkspaceStore::new();
        let home = workspaces.create_workspace(SpaceId::new(10), None).unwrap();
        let wid = WindowId::new(1, 1);
        store.insert_window(wid, admitted(wid, WindowServerId::new(1)));
        store.assign_window_to_workspace(wid, home);

        for _ in 0..2 {
            store.window_mut(wid).unwrap().info.is_minimized = true;
            store.set_minimized_visibility(wid, true);
            assert!(!store.is_admitted(wid));
            assert_eq!(store.workspace_for_window(wid), Some(home));
            assert_eq!(store.workspace_windows(home), vec![wid]);
            store.debug_assert_invariants();
        }

        store.insert_window(wid, admitted(wid, WindowServerId::new(1)));
        assert!(store.is_admitted(wid));
        assert_eq!(store.workspace_for_window(wid), Some(home));
        store.remove_window(wid);
        assert_eq!(store.workspace_for_window(wid), None);
        assert!(store.workspace_windows(home).is_empty());
    }

    #[test]
    fn claims_hold_assignment_outside_the_index_and_follow_identity() {
        let mut store = WindowStore::default();
        let space = SpaceId::new(10);
        let mut workspaces = WorkspaceStore::new();
        let [home, moved, replaced] = ["Home", "Moved", "Replaced"]
            .map(|name| workspaces.create_workspace(space, Some(name.into())).unwrap());
        let (owner, other) = (ClaimOwner(7), ClaimOwner(8));
        let (wid, rekeyed, sibling) =
            (WindowId::new(1, 1), WindowId::new(1, 2), WindowId::new(1, 3));
        store.insert_window(wid, admitted(wid, WindowServerId::new(1)));
        store.insert_window(sibling, admitted(sibling, WindowServerId::new(3)));
        store.assign_window_to_workspace(wid, home);
        store.assign_window_to_workspace(sibling, home);

        store.insert_claim(wid, owner, WindowClaimFlags::empty());
        assert!(!store.is_admitted(wid) && !store.can_reconcile_admission(wid));
        assert!(
            store.window(wid).unwrap().is_admitted(),
            "native admission is untouched"
        );
        assert_eq!(store.workspace_for_window(wid), None);
        assert_eq!(store.workspace_windows(home), vec![sibling]);
        assert_eq!(store.iter_workspace_assignments().count(), 1);
        // Placement while claimed only updates the destination.
        assert_eq!(store.assign_window_to_workspace(wid, moved), Some(home));
        assert!(store.workspace_windows(moved).is_empty());
        store.remap_workspace(moved, Some(replaced));
        assert_eq!(store.claim(wid).unwrap().workspace(), Some(replaced));
        store.debug_assert_invariants();

        // An AX rekey carries the claim; a replacement assignment folds into it.
        store.insert_window(rekeyed, admitted(rekeyed, WindowServerId::new(2)));
        store.assign_window_to_workspace(rekeyed, home);
        assert_eq!(
            store.reconcile_ax_identity(rekeyed, Some(WindowServerId::new(1))),
            Some(wid)
        );
        assert_eq!(store.owner_claims(owner), &[rekeyed]);
        assert_eq!(store.claim(rekeyed).unwrap().workspace(), Some(replaced));
        assert_eq!(store.workspace_windows(home), vec![sibling]);
        assert_eq!(store.resolve_claim_target(owner, wid), Some(rekeyed));
        assert_eq!(store.resolve_claim_target(other, wid), None);
        store.debug_assert_invariants();

        let claim = store.remove_claim(rekeyed).unwrap();
        assert_eq!((claim.owner, claim.workspace()), (owner, Some(replaced)));
        assert!(store.is_admitted(rekeyed) && store.owner_claims(owner).is_empty());
    }

    #[test]
    fn claims_survive_id_reuse_and_merged_identities() {
        let mut store = WindowStore::default();
        let space = SpaceId::new(10);
        let mut workspaces = WorkspaceStore::new();
        let [home, provisional] = ["Home", "Provisional"]
            .map(|name| workspaces.create_workspace(space, Some(name.into())).unwrap());
        let (a, b, c) = (ClaimOwner(1), ClaimOwner(2), ClaimOwner(3));
        let id = |idx| WindowId::new(1, idx);
        let wsid = WindowServerId::new;
        let add = |store: &mut WindowStore, idx: u32, server: u32, workspace| {
            store.insert_window(id(idx), admitted(id(idx), wsid(server)));
            store.assign_window_to_workspace(id(idx), workspace);
        };
        let flags = WindowClaimFlags::empty();

        // A's window is rekeyed and its old id reused by an unrelated window B claims.
        add(&mut store, 1, 1, home);
        store.insert_claim(id(1), a, flags);
        add(&mut store, 2, 2, provisional);
        store.reconcile_ax_identity(id(2), Some(wsid(1)));
        add(&mut store, 1, 9, home);
        assert_eq!(store.resolve_claim_target(a, id(1)), Some(id(2)));
        assert_eq!(store.resolve_claim_target(c, id(1)), Some(id(1)));
        store.insert_claim(id(1), b, flags);
        assert_eq!(store.resolve_claim_target(a, id(1)), Some(id(2)));
        assert_eq!(store.resolve_claim_target(b, id(1)), Some(id(1)));
        assert_eq!(store.resolve_claim_target(a, id(2)), Some(id(2)));
        assert_eq!(store.claim(id(2)).unwrap().workspace(), Some(home));
        store.debug_assert_invariants();

        // Both identities of one window claimed by different owners: the recognized
        // identity's claim survives with its original id and workspace; the other ends.
        add(&mut store, 3, 3, provisional);
        store.insert_claim(id(3), a, flags);
        store.reconcile_ax_identity(id(3), Some(wsid(9)));
        let merged = store.claim(id(3)).unwrap();
        assert_eq!((merged.owner, merged.workspace()), (b, Some(home)));
        assert_eq!(store.owner_claims(a), &[id(2)]);
        assert_eq!(store.owner_claims(b), &[id(3)]);
        assert_eq!(store.resolve_claim_target(b, id(1)), Some(id(3)));
        assert_eq!(
            store.resolve_claim_target(a, id(3)),
            Some(id(3)),
            "B's, so rejected"
        );
        store.debug_assert_invariants();

        // The same owner on both identities keeps one claim reachable by either id.
        add(&mut store, 4, 4, provisional);
        store.insert_claim(id(4), a, WindowClaimFlags::SUPPRESS_FOCUS_FOLLOWS_MOUSE);
        store.reconcile_ax_identity(id(4), Some(wsid(1)));
        assert_eq!(store.owner_claims(a), &[id(4)]);
        assert_eq!(store.claim(id(4)).unwrap().flags, flags);
        for requested in [id(1), id(4)] {
            assert_eq!(store.resolve_claim_target(a, requested), Some(id(4)));
        }
        assert_eq!(
            store.resolve_claim_target(a, id(2)),
            None,
            "retired, never claimed"
        );
        store.debug_assert_invariants();

        // A deleted workspace leaves claims to be rehomed on release.
        store.remap_workspace(home, None);
        assert_eq!(store.claim(id(3)).unwrap().workspace(), None);
        assert_eq!(store.claim(id(4)).unwrap().workspace(), None);

        // Destruction ends a claim and its original-id mapping.
        store.remove_window(id(3));
        assert!(store.owner_claims(b).is_empty());
        assert_eq!(store.resolve_claim_target(b, id(1)), None);
        store.debug_assert_invariants();
    }

    #[test]
    fn transfer_persistent_metadata_replaces_existing_target_workspace_assignment() {
        let mut window_store = WindowStore::default();
        let space = SpaceId::new(10);
        let mut workspaces = WorkspaceStore::new();
        let source_workspace = workspaces
            .create_workspace(space, Some("Source".to_string()))
            .expect("source workspace");
        let target_workspace = workspaces
            .create_workspace(space, Some("Target".to_string()))
            .expect("target workspace");
        let from = WindowId::new(1, 1);
        let to = WindowId::new(1, 2);

        window_store.assign_window_to_workspace(from, source_workspace);
        window_store.assign_window_to_workspace(to, target_workspace);

        window_store.transfer_persistent_window_metadata(from, to);

        assert_eq!(window_store.workspace_for_window(to), Some(source_workspace));
        assert!(window_store.workspace_windows(target_workspace).is_empty());
        assert_eq!(window_store.workspace_windows(source_workspace), vec![to]);
    }

    #[test]
    fn transfer_persistent_metadata_moves_placement() {
        let mut window_store = WindowStore::default();
        let (from, to) = (WindowId::new(1, 1), WindowId::new(1, 2));
        window_store.insert_window(from, admitted(from, WindowServerId::new(80)));
        window_store.mark_placed(from);

        window_store.transfer_persistent_window_metadata(from, to);

        assert!(window_store.is_placed(to));
        assert!(!window_store.is_placed(from));
    }

    #[test]
    fn transfer_persistent_metadata_rekeys_native_fullscreen_record() {
        let mut window_store = WindowStore::default();
        let space = SpaceId::new(10);
        let fullscreen_space = SpaceId::new(0x400000000 + space.get());
        let mut workspaces = WorkspaceStore::new();
        let workspace_id = workspaces
            .create_workspace(space, Some("Fullscreen".to_string()))
            .expect("workspace");
        let from = WindowId::new(1, 1);
        let to = WindowId::new(1, 2);
        let wsid = WindowServerId::new(77);

        window_store.assign_window_to_workspace(from, workspace_id);
        let _ = window_store.suspend_window_to_native_fullscreen(
            from,
            Some(wsid),
            Some(space),
            fullscreen_space,
            NativeFullscreenTransition::Suspended,
        );

        window_store.transfer_persistent_window_metadata(from, to);

        let record = window_store
            .native_fullscreen_record_for_window(to)
            .expect("fullscreen record should follow rekey");
        assert_eq!(record.current_window_id, to);
        assert_eq!(record.window_server_id, Some(wsid));
        assert_eq!(record.workspace, Some(workspace_id));
        assert_eq!(
            window_store
                .native_fullscreen_record_for_window(from)
                .expect("original key should still resolve the lifecycle")
                .current_window_id,
            to
        );
    }

    #[test]
    fn native_fullscreen_record_preserves_explicit_fallback_user_space_without_assignment() {
        let mut window_store = WindowStore::default();
        let wid = WindowId::new(1, 1);
        let wsid = WindowServerId::new(91);
        let user_space = SpaceId::new(11);
        let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());

        let record = window_store.suspend_window_to_native_fullscreen(
            wid,
            Some(wsid),
            Some(user_space),
            fullscreen_space,
            NativeFullscreenTransition::Suspended,
        );

        assert_eq!(record.workspace, None);
        assert_eq!(record.last_known_user_space, Some(user_space));
        assert_eq!(
            window_store
                .native_fullscreen_record_for_window_server_id(wsid)
                .expect("record should be discoverable by wsid")
                .last_known_user_space,
            Some(user_space)
        );
        window_store.replace_rule_floating(wid, true);
        assert!(
            !window_store.request_transfer(
                wid,
                Some(objc2_core_foundation::CGRect::ZERO),
                user_space,
                true
            ),
            "rule reapplication must not override native fullscreen suspension"
        );
        window_store.restore_window_from_native_fullscreen(wid).unwrap();
        assert!(window_store.request_transfer(
            wid,
            Some(objc2_core_foundation::CGRect::ZERO),
            user_space,
            true
        ));
    }

    #[test]
    fn remove_window_preserves_native_fullscreen_record_until_app_cleanup() {
        let mut window_store = WindowStore::default();
        let wid = WindowId::new(7, 1);
        let wsid = WindowServerId::new(92);
        let user_space = SpaceId::new(12);
        let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());

        let frame = objc2_core_foundation::CGRect::new(
            objc2_core_foundation::CGPoint::new(0.0, 0.0),
            objc2_core_foundation::CGSize::new(100.0, 100.0),
        );
        window_store.insert_window(
            wid,
            WindowState::from(crate::sys::app::WindowInfo {
                has_native_tabs: false,
                is_standard: true,
                is_root: true,
                is_minimized: false,
                is_resizable: true,
                lacks_fullscreen_button: false,
                min_size: None,
                max_size: None,
                title: "Window".to_string(),
                frame,
                sys_id: Some(wsid),
                bundle_id: None,
                path: None,
                ax_role: None,
                ax_subrole: None,
                ignores_mouse_events: false,
            }),
        );
        let _ = window_store.suspend_window_to_native_fullscreen(
            wid,
            Some(wsid),
            Some(user_space),
            fullscreen_space,
            NativeFullscreenTransition::Suspended,
        );

        window_store.remove_window(wid);

        assert!(
            window_store.native_fullscreen_record_for_window(wid).is_some(),
            "transient AX removal should not drop the fullscreen lifecycle record"
        );

        window_store.remove_windows_for_app(wid.pid);

        assert!(
            window_store.native_fullscreen_record_for_window(wid).is_none(),
            "app cleanup should retire the fullscreen lifecycle record"
        );
    }

    #[test]
    fn track_window_server_id_binds_pending_native_fullscreen_record() {
        let mut window_store = WindowStore::default();
        let wid = WindowId::new(8, 1);
        let wsid = WindowServerId::new(93);
        let user_space = SpaceId::new(13);
        let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());

        let pending = window_store.suspend_window_server_to_native_fullscreen(
            wid.pid,
            wsid,
            Some(user_space),
            fullscreen_space,
            NativeFullscreenTransition::Suspended,
        );
        assert_eq!(pending.pid, wid.pid);

        window_store.track_window_server_id(wsid, wid);

        assert!(
            window_store
                .pending_native_fullscreen_record_for_window_server_id(wsid)
                .is_none(),
            "binding AX identity should consume the pending fullscreen record"
        );
        assert_eq!(
            window_store
                .native_fullscreen_record_for_window_server_id(wsid)
                .expect("resolved record should be indexed by wsid")
                .current_window_id,
            wid
        );
    }

    #[test]
    fn track_window_server_id_discards_stale_pending_native_fullscreen_record_on_pid_mismatch() {
        let mut window_store = WindowStore::default();
        let pending_wid = WindowId::new(8, 1);
        let rebound_wid = WindowId::new(9, 1);
        let wsid = WindowServerId::new(94);
        let user_space = SpaceId::new(14);
        let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());

        let pending = window_store.suspend_window_server_to_native_fullscreen(
            pending_wid.pid,
            wsid,
            Some(user_space),
            fullscreen_space,
            NativeFullscreenTransition::Suspended,
        );
        assert_eq!(pending.pid, pending_wid.pid);

        window_store.track_window_server_id(wsid, rebound_wid);

        assert!(
            window_store
                .pending_native_fullscreen_record_for_window_server_id(wsid)
                .is_none(),
            "binding a different app to the wsid should discard stale pending fullscreen state"
        );
        assert!(
            window_store.native_fullscreen_record_for_window_server_id(wsid).is_none(),
            "stale pending fullscreen state must not be rebound onto a different app"
        );
    }

    #[test]
    fn rebinding_server_identity_keeps_both_indexes_unique() {
        let mut store = WindowStore::default();
        let first = WindowId::new(1, 1);
        let second = WindowId::new(1, 2);
        let wsid = WindowServerId::new(44);

        store.track_window_server_id(wsid, first);
        assert_eq!(store.track_window_server_id(wsid, second), Some(first));

        assert_eq!(
            store.record(first).and_then(WindowRecord::window_server_id),
            None
        );
        assert_eq!(
            store.record(second).and_then(WindowRecord::window_server_id),
            Some(wsid)
        );
        assert_eq!(store.tracked_window_id(wsid), Some(second));
        store.debug_assert_invariants();
    }

    #[test]
    fn native_identity_change_retires_transfer_but_ax_rekey_preserves_it() {
        let mut store = WindowStore::default();
        let (old, replacement) = (WindowId::new(30, 1), WindowId::new(30, 2));
        let server = WindowServerId::new(70);
        let mut workspaces = WorkspaceStore::new();
        let workspace = workspaces.create_workspace(SpaceId::new(8), None).unwrap();
        store.assign_window_to_workspace(old, workspace);
        store.replace_rule_floating(old, true);
        store.track_window_server_id(server, old);
        store.request_transfer(old, None, SpaceId::new(8), true);
        let pending = store.record(old).unwrap().pending_transfer().unwrap();
        assert_eq!(store.reconcile_ax_identity(replacement, Some(server)), Some(old));
        assert_eq!(
            store.record(replacement).unwrap().pending_transfer(),
            Some(pending)
        );
        assert!(store.rule_floating(replacement));
        assert_eq!(store.workspace_windows(workspace), vec![replacement]);
        store.reconcile_ax_identity(replacement, Some(WindowServerId::new(71)));
        assert!(store.record(replacement).unwrap().pending_transfer().is_none());
        store.debug_assert_invariants();
    }

    #[test]
    fn app_cleanup_removes_all_indexes_and_pending_transfers() {
        let mut store = WindowStore::default();
        let wid = WindowId::new(4, 1);
        let wsid = WindowServerId::new(55);
        let mut workspaces = WorkspaceStore::new();
        let workspace_id = workspaces
            .create_workspace(SpaceId::new(9), Some("Cleanup".to_string()))
            .expect("workspace");
        store.track_window_server_id(wsid, wid);
        store.assign_window_to_workspace(wid, workspace_id);
        store.request_transfer(wid, None, SpaceId::new(9), true);

        store.remove_windows_for_app(wid.pid);

        assert!(store.record(wid).is_none());
        assert_eq!(store.tracked_window_id(wsid), None);
        assert!(store.window_ids_for_pid(wid.pid).next().is_none());
        store.debug_assert_invariants();
    }

    #[test]
    fn remap_space_merges_into_windows_already_on_the_new_space() {
        let mut store = WindowStore::default();
        let (old, new) = (SpaceId::new(1), SpaceId::new(2));
        let mut workspaces = WorkspaceStore::new();
        let workspace_id = workspaces.create_workspace(old, Some("Shared".to_string())).unwrap();
        let (moved, present) = (WindowId::new(5, 1), WindowId::new(5, 2));
        store.assign_window_to_workspace(moved, workspace_id);
        // The window server placed this one on the incoming id before rift heard of it.
        store.assign_window_to_workspace(present, workspace_id);

        store.suspend_window_to_native_fullscreen(
            moved,
            None,
            Some(old),
            SpaceId::new(99),
            NativeFullscreenTransition::ExitObserved(Some(old)),
        );
        store.suspend_window_server_to_native_fullscreen(
            6,
            WindowServerId::new(43),
            Some(old),
            SpaceId::new(100),
            NativeFullscreenTransition::ExitObserved(Some(old)),
        );
        store.remap_space(old, new);

        assert_eq!(store.workspace_for_window(moved), Some(workspace_id));
        assert_eq!(store.workspace_for_window(present), Some(workspace_id));
        let bound = store.native_fullscreen_record_for_window(moved).unwrap();
        let pending = store
            .pending_native_fullscreen_record_for_window_server_id(WindowServerId::new(43))
            .unwrap();
        for (home, transition) in [
            (bound.last_known_user_space, bound.transition),
            (pending.last_known_user_space, pending.transition),
        ] {
            assert_eq!(
                (home, transition),
                (Some(new), NativeFullscreenTransition::ExitObserved(Some(new)))
            );
        }
        assert_eq!(store.workspace_window_count(workspace_id), 2);
    }

    #[test]
    fn external_move_evidence_tracks_workspace_and_native_identity() {
        let mut store = WindowStore::default();
        let mut workspaces = WorkspaceStore::new();
        let (home, target) = (SpaceId::new(1), SpaceId::new(2));
        let a = workspaces.create_workspace(home, None).unwrap();
        let b = workspaces.create_workspace(home, None).unwrap();
        let (old, new) = (WindowId::new(42, 1), WindowId::new(42, 2));
        let server = WindowServerId::new(70);

        store.track_window_server_id(server, old);
        store.assign_window_to_workspace(old, a);
        store.observe_external_move(old, Some(target));
        assert!(store.matches_external_move(old, target));
        assert!(!store.matches_external_move(old, home));

        // Preserved across AX rekey for the same native window, dropped on new wsid.
        assert_eq!(store.reconcile_ax_identity(new, Some(server)), Some(old));
        assert!(!store.matches_external_move(old, target));
        assert!(store.matches_external_move(new, target));
        store.reconcile_ax_identity(new, Some(WindowServerId::new(71)));
        assert!(!store.has_pending_external_moves());

        // Cleared by workspace reassignment, explicit clear, transfer, and app removal.
        store.observe_external_move(new, Some(target));
        store.assign_window_to_workspace(new, b);
        store.assign_window_to_workspace(new, a);
        assert!(!store.has_pending_external_moves());

        store.observe_external_move(new, Some(target));
        store.observe_external_move(new, None);
        assert!(!store.has_pending_external_moves());

        store.observe_external_move(new, Some(target));
        store.request_transfer(new, None, home, true);
        assert!(!store.has_pending_external_moves());

        store.observe_external_move(new, Some(target));
        store.remove_windows_for_app(new.pid);
        assert!(!store.has_pending_external_moves());
        store.debug_assert_invariants();
    }
}
