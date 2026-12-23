use objc2_core_foundation::{CGRect, CGSize};
use serde::{Deserialize, Serialize};
use slotmap::{Key, SlotMap, new_key_type};
use tracing::{error, warn};

use crate::actor::app::WindowId;
use crate::common::collections::{HashMap, HashSet};
#[cfg(test)]
use crate::common::config::AppWorkspaceRule;
use crate::common::config::{
    LayoutMode, LayoutSettings, MAX_WORKSPACES, VirtualWorkspaceSettings, WorkspaceLayoutRule,
    WorkspaceMode, WorkspaceSelector,
};
use crate::common::log::trace_misc;
use crate::layout_engine::systems::{self, LayoutSystemKind};
use crate::layout_engine::workspaces::WorkspaceLayoutState;
use crate::layout_engine::{Direction, LayoutId};
use crate::model::WindowStore;
use crate::model::app_rules::{AppRuleDecision, AppRuleEffects, AppRuleRejection, AppRuleResult};
use crate::sys::screen::SpaceId;

new_key_type! {
    pub struct VirtualWorkspaceId;
}

/// Resolution consumes accepted Reactor topology, never the full native inventory.
#[derive(Clone, Copy)]
pub(crate) struct WorkspaceContext<'a> {
    pub space: SpaceId,
    pub visible: &'a [SpaceId],
}

impl From<SpaceId> for WorkspaceContext<'_> {
    fn from(space: SpaceId) -> Self { Self { space, visible: &[] } }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WorkspaceTarget {
    pub id: VirtualWorkspaceId,
    pub space: SpaceId,
}

/// Start with contiguous blocks, then balance any uneven loads the pins forced
/// into separate blocks. Pins are hard constraints throughout.
fn distribute(displays: usize, pins: Vec<Option<usize>>) -> Vec<usize> {
    if pins.iter().all(Option::is_none) {
        let (share, extra) = (pins.len() / displays, pins.len() % displays);
        return (0..displays)
            .flat_map(|owner| std::iter::repeat_n(owner, share + usize::from(owner < extra)))
            .collect();
    }
    let mut pinned = vec![0; displays];
    pins.iter().flatten().for_each(|&d| pinned[d] += 1);
    let bare: Vec<_> = (0..displays)
        .filter(|&d| pinned[d] == 0)
        .take(pins.iter().filter(|pin| pin.is_none()).count())
        .collect();

    // (number of runs, balance penalty, owners); tuple ordering supplies a stable
    // physical left-to-right tie break without reordering workspace identities.
    type Allocation = (usize, usize, Vec<usize>);
    struct Allocator<'a> {
        pins: &'a [Option<usize>],
        pinned: &'a [usize],
        bare: &'a [usize],
        memo: HashMap<(usize, usize, usize), Option<Allocation>>,
    }
    impl Allocator<'_> {
        fn solve(&mut self, start: usize, used: usize, previous: usize) -> Option<Allocation> {
            if start == self.pins.len() {
                return (used == self.bare.len()).then(|| (0, 0, Vec::new()));
            }
            let key = (start, used, previous);
            if let Some(result) = self.memo.get(&key) {
                return result.clone();
            }
            let mut best = None;
            for owner in 0..self.pinned.len() {
                if owner == previous {
                    continue;
                }
                let unpinned = self.pinned[owner] == 0;
                if unpinned && self.bare.get(used) != Some(&owner) {
                    continue;
                }
                let mut pins_in_run = 0;
                for end in start..self.pins.len() {
                    if self.pins[end].is_some_and(|pin| pin != owner) {
                        break;
                    }
                    pins_in_run += usize::from(self.pins[end].is_some());
                    let Some((runs, balance, tail)) =
                        self.solve(end + 1, used + usize::from(unpinned), owner)
                    else {
                        continue;
                    };
                    let len = end + 1 - start;
                    let mut owners = Vec::with_capacity(len + tail.len());
                    owners.resize(len, owner);
                    owners.extend(tail);
                    let candidate = (
                        runs + 1,
                        balance + len * len + 2 * len * (self.pinned[owner] - pins_in_run),
                        owners,
                    );
                    if best.as_ref().is_none_or(|best| &candidate < best) {
                        best = Some(candidate);
                    }
                }
            }
            self.memo.insert(key, best.clone());
            best
        }
    }
    let owners = Allocator {
        pins: &pins,
        pinned: &pinned,
        bare: &bare,
        memo: HashMap::default(),
    }
    .solve(0, 0, displays)
    .expect("pins and available unassigned workspaces admit a distribution")
    .2;

    balance_owners(displays, &pins, owners)
}

/// Each move strictly reduces squared load and moves only an unpinned workspace.
fn balance_owners(displays: usize, pins: &[Option<usize>], mut owners: Vec<usize>) -> Vec<usize> {
    let mut counts = vec![0; displays];
    for &owner in &owners {
        counts[owner] += 1;
    }
    let mut movable = vec![0; displays];
    for (&owner, pin) in owners.iter().zip(pins) {
        movable[owner] += usize::from(pin.is_none());
    }
    loop {
        let Some(target) = (0..displays).min_by_key(|&display| counts[display]) else {
            break;
        };
        let Some(source) = (0..displays)
            .filter(|&display| movable[display] > 0 && counts[display] > counts[target] + 1)
            .max_by_key(|&display| counts[display])
        else {
            break;
        };
        let mut eligible =
            (0..owners.len()).filter(|&index| owners[index] == source && pins[index].is_none());
        let index = if source < target {
            eligible.next_back()
        } else {
            eligible.next()
        };
        owners[index.expect("source has a movable workspace")] = target;
        counts[source] -= 1;
        counts[target] += 1;
        movable[source] -= 1;
        movable[target] += 1;
    }
    owners
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkspaceTransferReason {
    Explicit,
    DisplayArrival,
    DisplayDeparture,
    Restoration,
}

impl VirtualWorkspaceId {
    pub(crate) fn protocol_id(self) -> rift_protocol::WorkspaceId {
        // Slotmap packs the version in the upper half and the index in the lower half.
        let value = self.data().as_ffi();
        rift_protocol::WorkspaceId {
            idx: value as u32,
            version: (value >> 32) as u32,
        }
    }

    /// The historical decimal projection joins index and version without a separator.
    /// It can collide across keys and overflow, so it is only for display and diagnostics.
    pub(crate) fn legacy_number(self) -> Option<u64> {
        if self.is_null() {
            return None;
        }
        let rift_protocol::WorkspaceId { idx, version } = self.protocol_id();
        u64::from(idx)
            .checked_mul(10_u64.pow(version.ilog10() + 1))?
            .checked_add(u64::from(version))
    }
}

impl std::fmt::Display for VirtualWorkspaceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.legacy_number() {
            Some(number) => write!(f, "{number:08}"),
            None => std::fmt::Debug::fmt(self, f),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceError {
    NoWorkspacesAvailable,
    AssignmentFailed,
    InvalidWorkspaceId(VirtualWorkspaceId),
    InvalidWorkspaceIndex(usize),
    InconsistentState(String),
}

/// Workspace-local configuration and layout state.
///
/// This intentionally does not own the set of member windows. Window-to-
/// workspace assignment is authoritative in `WindowStore`; the layout system
/// here is only the arrangement for the windows currently projected into this
/// workspace.
#[derive(Debug, Serialize, Deserialize)]
pub struct VirtualWorkspace {
    pub name: String,
    pub space: SpaceId,
    #[serde(default)]
    pub preferred_display: Option<String>,
    #[serde(default)]
    pub home_space: Option<SpaceId>,
    /// Explicit display moves keep their destination during automatic balancing.
    #[serde(default)]
    pub(crate) display_manually_selected: bool,
    /// An explicit move away from a display rule suspends that rule until the
    /// workspace returns to the rule's display or the rule is (re)activated.
    #[serde(default)]
    pub rule_overridden: bool,
    last_focused: Option<WindowId>,
    #[serde(default = "default_layout_system_kind")]
    pub layout_system: LayoutSystemKind,
    #[serde(default)]
    pub layout_mode: LayoutMode,
    #[serde(default)]
    pub(crate) layout_state: WorkspaceLayoutState,
}

fn default_layout_system_kind() -> LayoutSystemKind {
    VirtualWorkspace::create_layout_system(LayoutMode::default(), &LayoutSettings::default())
}

impl VirtualWorkspace {
    fn new(name: String, space: SpaceId, mode: LayoutMode, settings: &LayoutSettings) -> Self {
        let layout_system = Self::create_layout_system(mode, settings);
        Self {
            name,
            space,
            preferred_display: None,
            home_space: None,
            display_manually_selected: false,
            rule_overridden: false,
            last_focused: None,
            layout_system,
            layout_mode: mode,
            layout_state: WorkspaceLayoutState::default(),
        }
    }

    pub(crate) fn active_layout(&self) -> Option<LayoutId> { self.layout_state.active() }

    pub(crate) fn ensure_layout_for_size(&mut self, size: CGSize) {
        self.layout_state.ensure_active(size, &mut self.layout_system);
    }

    pub(crate) fn replace_layout_mode(
        &mut self,
        mode: LayoutMode,
        settings: &LayoutSettings,
        display: Option<&str>,
        display_frame: Option<CGRect>,
    ) -> LayoutId {
        self.layout_mode = mode;
        self.layout_system = Self::create_layout_system(mode, settings);
        Self::configure_layout_system(
            &mut self.layout_system,
            mode,
            settings,
            display,
            display_frame,
        );
        self.layout_state.replace(&mut self.layout_system)
    }

    pub fn layout_mode(&self) -> LayoutMode { self.layout_mode }

    pub fn create_layout_system(mode: LayoutMode, settings: &LayoutSettings) -> LayoutSystemKind {
        let mut system = match mode {
            LayoutMode::Traditional => systems::TraditionalLayoutSystem::default().into(),
            LayoutMode::Floating => systems::FloatingLayoutSystem::default().into(),
            LayoutMode::Bsp => systems::BspLayoutSystem::default().into(),
            LayoutMode::Stack => systems::StackLayoutSystem::default().into(),
            LayoutMode::MasterStack => systems::MasterStackLayoutSystem::default().into(),
            LayoutMode::Scrolling => systems::ScrollingLayoutSystem::default().into(),
        };
        Self::configure_layout_system(&mut system, mode, settings, None, None);
        system
    }

    pub(crate) fn apply_layout_settings(
        &mut self,
        settings: &LayoutSettings,
        display: Option<&str>,
        display_frame: Option<CGRect>,
    ) {
        Self::configure_layout_system(
            &mut self.layout_system,
            self.layout_mode,
            settings,
            display,
            display_frame,
        );
    }

    fn configure_layout_system(
        system: &mut LayoutSystemKind,
        mode: LayoutMode,
        settings: &LayoutSettings,
        display: Option<&str>,
        display_frame: Option<CGRect>,
    ) {
        let insertion_point = settings.window_insertion_point_for(mode);
        match system {
            LayoutSystemKind::Traditional(system) => {
                system.set_window_insertion_point(insertion_point);
                system.set_equalize_nodes(settings.traditional.equalize_nodes);
            }
            LayoutSystemKind::Floating(system) => {
                system.set_window_insertion_point(insertion_point);
            }
            LayoutSystemKind::Bsp(system) => {
                system.set_window_insertion_point(insertion_point);
                system.set_single_window_aspect_ratio(settings.bsp.single_window_aspect_ratio);
                system.set_split_by_aspect_ratio(settings.bsp.split_by_aspect_ratio);
            }
            LayoutSystemKind::Stack(system) => {
                system.update_settings(settings.stack.default_orientation, insertion_point);
            }
            LayoutSystemKind::MasterStack(system) => {
                let mut mode_settings = settings.master_stack.clone();
                mode_settings.base = settings.resolved_base_for(mode);
                system.update_settings(mode_settings);
            }
            LayoutSystemKind::Scrolling(system) => {
                let mut mode_settings =
                    settings.scrolling.effective_for_display(display, display_frame);
                mode_settings.base = settings.resolved_base_for(mode);
                system.update_settings(&mode_settings);
            }
        }
    }

    /// A restore replaces layout contents, not the workspace's identity: name, native owner and
    /// home are current-session state that an old snapshot must not overwrite.
    pub(crate) fn restore_contents(&mut self, saved: Self) {
        let size = self.layout_state.active_size();
        self.last_focused = saved.last_focused;
        self.layout_system = saved.layout_system;
        self.layout_mode = saved.layout_mode;
        self.layout_state = saved.layout_state;
        if self.layout_mode == LayoutMode::Bsp
            && let Some(saved_size) = self.layout_state.active_size()
        {
            self.ensure_layout_for_size(size.unwrap_or(saved_size));
        }
    }

    pub fn set_last_focused(&mut self, window_id: Option<WindowId>) {
        self.last_focused = window_id;
    }

    pub fn last_focused(&self) -> Option<WindowId> { self.last_focused }
}

/// Current ownership is never inferred from home intent. A departed display can
/// remember its presentation without keeping a foreign workspace in its active slot.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct SpaceActivation {
    pub current: Option<VirtualWorkspaceId>,
    /// Navigation history; global mode can return to a workspace on another display.
    pub previous: Option<VirtualWorkspaceId>,
    pub remembered: Option<VirtualWorkspaceId>,
}

impl SpaceActivation {
    fn showing(id: VirtualWorkspaceId) -> Self {
        Self {
            current: Some(id),
            ..Self::default()
        }
    }
}

fn deserialize_activations<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<HashMap<SpaceId, SpaceActivation>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Snapshot {
        Current(SpaceActivation),
        Legacy(Option<VirtualWorkspaceId>, VirtualWorkspaceId),
    }
    Ok(HashMap::<SpaceId, Snapshot>::deserialize(deserializer)?
        .into_iter()
        .map(|(space, saved)| {
            let activation = match saved {
                Snapshot::Current(activation) => activation,
                Snapshot::Legacy(previous, current) => SpaceActivation {
                    current: Some(current),
                    previous,
                    remembered: None,
                },
            };
            (space, activation)
        })
        .collect())
}

pub(crate) struct WorkspaceSettingsPlan {
    names: Vec<(VirtualWorkspaceId, String)>,
    additions: Vec<(SpaceId, String)>,
}

/// Owns virtual workspace topology and workspace-scoped layout configurations.
///
/// Membership is single-source-of-truth in `WindowStore`. Any code that
/// needs to answer "which workspace owns this window?" or "which windows belong
/// to this workspace?" must go through the store-backed helpers on this
/// manager. Keeping the mapping out of `VirtualWorkspace` prevents stale
/// duplicated membership from surviving topology churn or discovery refreshes.
#[derive(Debug, Serialize, Deserialize)]
pub struct WorkspaceStore {
    pub(crate) workspaces: SlotMap<VirtualWorkspaceId, VirtualWorkspace>,
    #[serde(
        alias = "workspaces_by_space",
        deserialize_with = "deserialize_workspace_order"
    )]
    order: Vec<VirtualWorkspaceId>,
    /// Last accepted physical topology also scopes configuration during restore.
    #[serde(default)]
    single_display: bool,
    /// Desktops that held the shared catalog when its displays merged into one.
    #[serde(skip)]
    shared_catalog_desktops: HashSet<SpaceId>,
    #[serde(deserialize_with = "deserialize_activations")]
    pub active_workspace_per_space: HashMap<SpaceId, SpaceActivation>,
    #[serde(skip)]
    pub(crate) settings: VirtualWorkspaceSettings,
    #[serde(skip)]
    pub layout_settings: LayoutSettings,
}

/// A rule's `display` only applies in global mode; say so rather than ignore it silently.
fn warn_on_ignored_display_rules(config: &VirtualWorkspaceSettings) {
    if config.mode == WorkspaceMode::Global {
        return;
    }
    for (index, rule) in config.workspace_rules.iter().enumerate() {
        if rule.display.as_deref().is_some_and(|display| !display.is_empty()) {
            warn!(
                index,
                "Workspace rule display only applies with mode = \"global\""
            );
        }
    }
}

fn selector_matches(selector: &WorkspaceSelector, index: usize, name: &str) -> bool {
    match selector {
        WorkspaceSelector::Index(i) => *i == index,
        WorkspaceSelector::Name(n) => n == name,
    }
}

// Schema 4 uses one ordered catalog. Older snapshots group IDs by native Space;
// migrate deterministically, preserving the legacy ordinal contract.
fn deserialize_workspace_order<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<VirtualWorkspaceId>, D::Error> {
    struct Visitor;
    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = Vec<VirtualWorkspaceId>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("workspace catalog or legacy Space index")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
            Vec::deserialize(serde::de::value::SeqAccessDeserializer::new(seq))
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
            let spaces =
                std::collections::BTreeMap::<SpaceId, Vec<VirtualWorkspaceId>>::deserialize(
                    serde::de::value::MapAccessDeserializer::new(map),
                )?;
            Ok(spaces.into_values().flatten().collect())
        }
    }
    deserializer.deserialize_any(Visitor)
}

impl std::ops::Index<VirtualWorkspaceId> for WorkspaceStore {
    type Output = VirtualWorkspace;

    fn index(&self, id: VirtualWorkspaceId) -> &Self::Output { &self.workspaces[id] }
}

impl std::ops::IndexMut<VirtualWorkspaceId> for WorkspaceStore {
    fn index_mut(&mut self, id: VirtualWorkspaceId) -> &mut Self::Output {
        &mut self.workspaces[id]
    }
}

impl Default for WorkspaceStore {
    fn default() -> Self { Self::new() }
}

impl WorkspaceStore {
    pub(crate) fn effective_mode(&self) -> WorkspaceMode {
        if self.single_display {
            WorkspaceMode::PerDisplay
        } else {
            self.settings.mode
        }
    }

    fn namespace(&self, mode: WorkspaceMode, space: SpaceId) -> Option<SpaceId> {
        (mode != WorkspaceMode::Global || self.single_display).then_some(space)
    }

    pub(crate) fn workspace_space(&self, id: VirtualWorkspaceId) -> Option<SpaceId> {
        self.workspaces.get(id).map(|workspace| workspace.space)
    }

    pub(crate) fn active_layout(
        &self,
        space: SpaceId,
        workspace: VirtualWorkspaceId,
    ) -> Option<LayoutId> {
        self.workspace_info(space, workspace)?.active_layout()
    }

    pub(crate) fn active_layout_for_space(
        &self,
        space: SpaceId,
    ) -> Option<(VirtualWorkspaceId, LayoutId)> {
        let id = self.active_workspace(space)?;
        Some((id, self.workspaces.get(id)?.active_layout()?))
    }

    pub(crate) fn workspace_id_at(
        &mut self,
        space: SpaceId,
        index: Option<usize>,
    ) -> Option<VirtualWorkspaceId> {
        if let Some(index) = index {
            self.ensure_space_initialized(space);
            self.workspaces_on(space).nth(index)
        } else {
            self.active_workspace(space)
        }
    }

    fn scope_ids(&self, space: SpaceId) -> impl Iterator<Item = VirtualWorkspaceId> + '_ {
        let namespace = self.namespace(self.settings.mode, space);
        self.order
            .iter()
            .copied()
            .filter(move |id| self.namespace(self.settings.mode, self[*id].space) == namespace)
    }

    fn eligible(&self, context: WorkspaceContext<'_>, id: VirtualWorkspaceId) -> bool {
        let space = self[id].space;
        if self.effective_mode() == WorkspaceMode::PerDisplay {
            space == context.space
        } else {
            context.visible.contains(&space)
                || (context.visible.is_empty() && space == context.space)
        }
    }

    /// Navigation history, validated like any target. Unreachable history is kept.
    pub(crate) fn previous_target(&self, context: WorkspaceContext<'_>) -> Option<WorkspaceTarget> {
        let id = self.last_workspace(context.space)?;
        let space = self.workspaces.get(id)?.space;
        self.eligible(context, id).then_some(WorkspaceTarget { id, space })
    }

    pub(crate) fn resolve_workspace<'a>(
        &self,
        context: impl Into<WorkspaceContext<'a>>,
        selector: &WorkspaceSelector,
    ) -> Option<WorkspaceTarget> {
        let context = context.into();
        let mut ids = self.scope_ids(context.space);
        let id = match selector {
            WorkspaceSelector::Index(index) => ids.nth(*index)?,
            WorkspaceSelector::Name(name) => ids.find(|id| self[*id].name == *name)?,
        };
        self.eligible(context, id)
            .then_some(WorkspaceTarget { id, space: self[id].space })
    }

    pub(crate) fn workspace_index(&self, space: SpaceId, id: VirtualWorkspaceId) -> Option<usize> {
        self.scope_ids(space).position(|candidate| candidate == id)
    }

    pub(crate) fn workspace_view<'a>(
        &'a self,
        context: WorkspaceContext<'a>,
    ) -> impl Iterator<Item = (usize, VirtualWorkspaceId)> + 'a {
        self.scope_ids(context.space)
            .enumerate()
            .filter(move |(_, id)| self.eligible(context, *id))
    }

    pub(crate) fn catalog(&self) -> impl Iterator<Item = VirtualWorkspaceId> + '_ {
        self.order.iter().copied()
    }

    /// Balance visible workspaces around explicit placements and display rules.
    pub(crate) fn plan_display_balance(
        &self,
        displays: &[SpaceId],
        restored: &HashSet<VirtualWorkspaceId>,
    ) -> Vec<(VirtualWorkspaceId, SpaceId)> {
        if displays.len() < 2 {
            return Vec::new();
        }
        let mut visible = Vec::new();
        let pins: Vec<_> = self
            .catalog()
            .enumerate()
            .filter_map(|(index, id)| {
                let workspace = &self[id];
                let owner = displays.iter().position(|&space| space == workspace.space)?;
                visible.push((id, owner));
                let fixed = restored.contains(&id)
                    || workspace.display_manually_selected
                    || workspace.rule_overridden
                    || workspace.home_space.is_some_and(|home| home != workspace.space)
                    || self
                        .matching_rules(index, &workspace.name)
                        .any(|rule| rule.display.is_some());
                Some(fixed.then_some(owner))
            })
            .collect();
        // Start from current ownership so an improved load does not reshuffle
        // workspaces just to recreate the initial contiguous distribution.
        let owners = visible.iter().map(|&(_, owner)| owner).collect();
        let allocation = balance_owners(displays.len(), &pins, owners);
        visible
            .into_iter()
            .zip(allocation)
            .filter_map(|((id, source), target)| {
                (source != target).then_some((id, displays[target]))
            })
            .collect()
    }

    /// Ownership changes leave the workspace object, layout and focus history intact.
    pub(crate) fn transfer_workspace(
        &mut self,
        id: VirtualWorkspaceId,
        target: SpaceId,
        display: Option<&str>,
        reason: WorkspaceTransferReason,
    ) -> bool {
        let Some(workspace) = self.workspaces.get(id) else {
            return false;
        };
        let source = workspace.space;
        if reason == WorkspaceTransferReason::Explicit
            && let Some(home) = workspace.home_space
            && let Some(activation) = self.active_workspace_per_space.get_mut(&home)
            && activation.remembered == Some(id)
        {
            activation.remembered = None;
        }
        if source == target {
            if reason != WorkspaceTransferReason::Explicit {
                return false;
            }
            let workspace = &mut self[id];
            let changed = !workspace.display_manually_selected
                || workspace.home_space != Some(target)
                || workspace.preferred_display.as_deref() != display;
            workspace.display_manually_selected = true;
            workspace.home_space = Some(target);
            workspace.preferred_display = display.map(str::to_owned);
            return changed;
        }
        if reason == WorkspaceTransferReason::DisplayDeparture {
            let activation = self.active_workspace_per_space.entry(source).or_default();
            if activation.current == Some(id) && activation.remembered.is_none() {
                activation.remembered = Some(id);
            }
        }
        let workspace = &mut self[id];
        if matches!(
            reason,
            WorkspaceTransferReason::Explicit | WorkspaceTransferReason::DisplayArrival
        ) {
            workspace.preferred_display = display.map(str::to_owned);
            workspace.home_space = Some(target);
        }
        workspace.space = target;
        // Remembered presentation becomes active again only when ownership returns.
        if reason == WorkspaceTransferReason::Explicit {
            self[id].display_manually_selected = true;
            self.set_active_workspace(target, id);
        } else if self.active_workspace(target).is_none()
            || self
                .active_workspace_per_space
                .get(&target)
                .is_some_and(|activation| activation.remembered == Some(id))
        {
            self.set_active_workspace(target, id);
            self.active_workspace_per_space.get_mut(&target).unwrap().remembered = None;
        }
        self.repair_activation(source);
        self.repair_activation(target);
        true
    }

    /// Old snapshots may contain duplicate local names. Keep every identity and
    /// disambiguate only at load; live configuration conflicts are rejected.
    pub(crate) fn normalize_loaded_names(&mut self) { self.normalize_names(false); }

    fn normalize_names(&mut self, shared: bool) {
        for (index, &id) in self.order.iter().enumerate() {
            let workspace = &self[id];
            let duplicate = self.order[..index].iter().any(|&other| {
                (shared || self[other].space == workspace.space)
                    && self[other].name == workspace.name
            });
            if workspace.name.is_empty() || duplicate {
                let base = if workspace.name.is_empty() {
                    format!("Workspace {}", index + 1)
                } else {
                    workspace.name.clone()
                };
                let name = self.available_name(workspace.space, base);
                self.workspaces[id].name = name;
            }
        }
    }

    pub(crate) fn migrate_legacy_activation(&mut self) {
        for (&space, activation) in &mut self.active_workspace_per_space {
            if let Some(id) = activation.current
                && self.workspaces.get(id).is_some_and(|workspace| {
                    workspace.space != space && workspace.home_space == Some(space)
                })
            {
                activation.remembered = Some(id);
                activation.current =
                    self.order.iter().copied().find(|id| self.workspaces[*id].space == space);
            }
            if activation.previous == activation.current {
                activation.previous = None;
            }
        }
    }

    fn repair_activation(&mut self, space: SpaceId) {
        let owned = |id| self.workspaces.get(id).is_some_and(|workspace| workspace.space == space);
        let mut activation =
            self.active_workspace_per_space.get(&space).copied().unwrap_or_default();
        if !activation.current.is_some_and(owned) {
            activation.current = activation
                .previous
                .filter(|&id| owned(id))
                .or_else(|| self.workspaces_on(space).next());
        }
        activation.previous = activation.previous.filter(|&id| {
            self.workspaces.contains_key(id)
                && Some(id) != activation.current
                && (self.effective_mode() == WorkspaceMode::Global || owned(id))
        });
        self.active_workspace_per_space.insert(space, activation);
    }

    pub(crate) fn ensure_layouts_for_size(&mut self, space: SpaceId, size: CGSize) {
        self.ensure_space_initialized(space);
        for workspace in self.workspaces.values_mut().filter(|workspace| workspace.space == space) {
            workspace.ensure_layout_for_size(size);
        }
    }

    pub(crate) fn layout_spaces(&self) -> crate::common::collections::BTreeSet<SpaceId> {
        self.workspaces
            .values()
            .filter(|workspace| workspace.active_layout().is_some())
            .map(|workspace| workspace.space)
            .collect()
    }

    pub(crate) fn validate_layouts(&self) -> Result<(), String> {
        for (id, workspace) in &self.workspaces {
            workspace
                .layout_state
                .validate(&workspace.layout_system)
                .map_err(|error| format!("workspace {id:?} {error}"))?;
        }
        Ok(())
    }

    pub fn new() -> Self {
        Self::new_with_config(&VirtualWorkspaceSettings::default(), &LayoutSettings::default())
    }

    pub fn new_with_config(
        config: &VirtualWorkspaceSettings,
        layout_settings: &LayoutSettings,
    ) -> Self {
        warn_on_ignored_display_rules(config);
        Self {
            workspaces: SlotMap::default(),
            order: Vec::new(),
            single_display: false,
            shared_catalog_desktops: HashSet::default(),
            active_workspace_per_space: HashMap::default(),
            settings: config.clone(),
            layout_settings: layout_settings.clone(),
        }
    }

    /// Validate the projected namespace before mutating configuration or layout trees.
    pub(crate) fn plan_settings(
        &self,
        config: &VirtualWorkspaceSettings,
    ) -> Result<WorkspaceSettingsPlan, String> {
        self.plan_settings_names(config, false)
    }

    pub(crate) fn plan_settings_names(
        &self,
        config: &VirtualWorkspaceSettings,
        restoring: bool,
    ) -> Result<WorkspaceSettingsPlan, String> {
        self.validate_persisted_topology()?;
        let issues = config.validate();
        if !issues.is_empty() {
            return Err(issues.join("; "));
        }
        let mode_changed = !restoring && self.settings.mode != config.mode;
        let mut plan = WorkspaceSettingsPlan {
            names: Vec::new(),
            additions: Vec::new(),
        };
        let mut seen = HashSet::default();
        let namespace = |space| self.namespace(config.mode, space);
        let scope_ids =
            |space| self.catalog().filter(move |id| namespace(self[*id].space) == namespace(space));
        for space in self.initialized_spaces() {
            // Legacy catalogs may exceed the limit because earlier versions appended
            // workspaces for empty displays. Keep those catalogs valid on reload.
            if scope_ids(space).count() > MAX_WORKSPACES
                && (mode_changed || config.mode != WorkspaceMode::Global)
            {
                return Err(format!("workspace scope exceeds {MAX_WORKSPACES} workspaces"));
            }
        }
        // Configuration owns the initial names on restore. Reserve them before
        // repairing legacy/custom extras so saved names cannot shadow them.
        if restoring {
            for space in self.initialized_spaces() {
                let count = scope_ids(space).count();
                for index in 0..config.default_workspace_count {
                    if index < config.workspace_names.len() || index >= count {
                        seen.insert((namespace(space), config.workspace_name(index)));
                    }
                }
            }
        }
        for id in self.catalog() {
            let workspace = &self[id];
            let index = scope_ids(workspace.space).position(|candidate| candidate == id).unwrap();
            let configured = restoring && index < config.workspace_names.len();
            let mut name = if mode_changed {
                workspace.name.clone()
            } else {
                config
                    .workspace_names
                    .get(index)
                    .map(|_| config.workspace_name(index))
                    .unwrap_or_else(|| workspace.name.clone())
            };
            if (restoring && !configured) || (mode_changed && config.mode == WorkspaceMode::Global)
            {
                let base = name.clone();
                let mut suffix = 2;
                while seen.contains(&(namespace(workspace.space), name.clone())) {
                    name = format!("{base} ({suffix})");
                    suffix += 1;
                }
            }
            if !configured && !seen.insert((namespace(workspace.space), name.clone())) {
                return Err(format!(
                    "Duplicate workspace name {name:?}. Workspace names must be unique."
                ));
            }
            if name != workspace.name {
                plan.names.push((id, name));
            }
        }
        let mut planned = HashMap::default();
        for space in self.initialized_spaces() {
            let count = self.workspaces_on(space).count();
            if count == 0 {
                continue;
            } // Empty global contexts remain empty.
            let total = planned.entry(namespace(space)).or_insert_with(|| scope_ids(space).count());
            let missing = config.default_workspace_count.saturating_sub(*total);
            for index in *total..*total + missing {
                let mut name = config.workspace_name(index);
                let scope = namespace(space);
                if !restoring && config.workspace_names.get(index).is_none_or(String::is_empty) {
                    let base = name.clone();
                    let mut suffix = 2;
                    while seen.contains(&(scope, name.clone())) {
                        name = format!("{base} ({suffix})");
                        suffix += 1;
                    }
                }
                if !restoring && !seen.insert((scope, name.clone())) {
                    return Err(format!(
                        "Duplicate workspace name {name:?}. Workspace names must be unique."
                    ));
                }
                plan.additions.push((space, name));
                *total += 1;
            }
        }
        Ok(plan)
    }

    pub(crate) fn apply_settings(
        &mut self,
        config: &VirtualWorkspaceSettings,
        layout_settings: &LayoutSettings,
        plan: WorkspaceSettingsPlan,
    ) {
        warn_on_ignored_display_rules(config);
        self.settings = config.clone();
        self.layout_settings = layout_settings.clone();
        for (id, name) in plan.names {
            self[id].name = name;
        }
        for (space, name) in plan.additions {
            let index = self.scope_ids(space).count();
            let mode = self.resolve_layout_mode_for_workspace(index, &name);
            self.insert_workspace(space, name, mode);
        }
        for space in self.initialized_spaces() {
            self.repair_activation(space);
        }
    }

    /// Adds a workspace to an already-initialized space. If the space has been
    /// shown, the new workspace gets a layout for the space's current size so
    /// it can accept windows immediately instead of waiting for the next
    /// `SpaceExposed`.
    fn insert_workspace(
        &mut self,
        space: SpaceId,
        name: String,
        mode: LayoutMode,
    ) -> VirtualWorkspaceId {
        let size = self
            .workspaces_on(space)
            .find_map(|id| self.workspaces[id].layout_state.active_size());
        let mut workspace = VirtualWorkspace::new(name, space, mode, &self.layout_settings);
        workspace.preferred_display = self
            .workspaces
            .values()
            .find(|workspace| {
                workspace.home_space == Some(space) && workspace.preferred_display.is_some()
            })
            .and_then(|workspace| workspace.preferred_display.clone());
        workspace.home_space = Some(space);
        if let Some(size) = size {
            workspace.ensure_layout_for_size(size);
        }
        let id = self.workspaces.insert(workspace);
        self.order.push(id);
        id
    }

    fn name_exists(&self, space: SpaceId, name: &str) -> bool {
        self.scope_ids(space).any(|id| self[id].name == name)
    }

    fn available_name(&self, space: SpaceId, base: String) -> String {
        if !self.name_exists(space, &base) {
            return base;
        }
        let mut suffix = 2;
        loop {
            let name = format!("{base} ({suffix})");
            if !self.name_exists(space, &name) {
                return name;
            }
            suffix += 1;
        }
    }

    fn append_default_workspace(&mut self, space: SpaceId) -> VirtualWorkspaceId {
        let index = self.scope_ids(space).count();
        let name = self.available_name(space, self.settings.workspace_name(index));
        let mode = self.resolve_layout_mode_for_workspace(index, &name);
        self.insert_workspace(space, name, mode)
    }

    /// Update scope before display placement rules run, without creating workspaces.
    pub(crate) fn update_display_count(&mut self, display_count: usize) {
        let was_single = self.single_display;
        self.single_display = display_count == 1;
        if !self.single_display {
            self.shared_catalog_desktops.clear();
        } else if !was_single && self.settings.mode == WorkspaceMode::Global {
            self.shared_catalog_desktops =
                self.workspaces.values().map(|workspace| workspace.space).collect();
        }
        if was_single && self.effective_mode() == WorkspaceMode::Global {
            // Independent native desktops may have used the same names.
            self.normalize_names(true);
        }
    }

    /// Losing such a desktop is a display departure, not a local desktop closing.
    pub(crate) fn holds_shared_catalog(&self, space: SpaceId) -> bool {
        self.shared_catalog_desktops.contains(&space)
    }

    /// Allocate the configured global catalog in contiguous blocks across visible managed
    /// desktops. Existing catalogs retain their placement as desktops are exposed.
    /// `rule_space` resolves a workspace rule's display to one of `spaces`.
    pub(crate) fn ensure_visible_spaces(
        &mut self,
        spaces: &[SpaceId],
        display_count: usize,
        rule_space: impl Fn(&[String]) -> Option<SpaceId>,
    ) {
        if spaces.is_empty() {
            return;
        }
        self.update_display_count(display_count);
        if self.effective_mode() == WorkspaceMode::Global
            && self.scope_ids(spaces[0]).next().is_none()
        {
            let count = self.settings.default_workspace_count.clamp(1, MAX_WORKSPACES);
            let pins: Vec<_> = (0..count)
                .map(|index| {
                    let name = self.settings.workspace_name(index);
                    let space = self
                        .matching_rules(index, &name)
                        .find_map(|rule| rule.display.as_deref())
                        .and_then(&rule_space)?;
                    spaces.iter().position(|candidate| *candidate == space)
                })
                .collect();
            for (index, owner) in distribute(spaces.len(), pins).into_iter().enumerate() {
                let space = spaces[owner];
                let id = self.append_default_workspace(space);
                if index == self.settings.default_workspace
                    || !self.active_workspace_per_space.contains_key(&space)
                {
                    self.active_workspace_per_space.insert(space, SpaceActivation::showing(id));
                }
            }
        } else {
            for &space in spaces {
                self.ensure_space_initialized(space);
            }
        }
    }

    pub(crate) fn ensure_space_initialized(&mut self, space: SpaceId) {
        if self.active_workspace(space).is_some() {
            return;
        }
        let first = self.workspaces_on(space).next();
        if let Some(id) = first {
            self.set_active_workspace(space, id);
            return;
        }
        if self.effective_mode() == WorkspaceMode::Global && self.scope_ids(space).next().is_some()
        {
            self.repair_activation(space);
            return;
        }
        let count = self.settings.default_workspace_count.clamp(1, MAX_WORKSPACES);
        let selected = self.settings.default_workspace.min(count - 1);
        for index in 0..count {
            let id = self.append_default_workspace(space);
            if index == selected {
                self.active_workspace_per_space.insert(space, SpaceActivation::showing(id));
            }
        }
    }

    /// Resolve each property independently, with the last matching rule winning.
    pub(crate) fn matching_rules<'a>(
        &'a self,
        index: usize,
        name: &'a str,
    ) -> impl Iterator<Item = &'a WorkspaceLayoutRule> {
        self.settings
            .workspace_rules
            .iter()
            .rev()
            .filter(move |rule| selector_matches(&rule.workspace, index, name))
    }

    pub(crate) fn resolve_layout_mode_for_workspace(&self, index: usize, name: &str) -> LayoutMode {
        self.matching_rules(index, name)
            .find_map(|rule| rule.layout)
            .unwrap_or(self.layout_settings.mode)
    }

    /// Global-mode display assignments from workspace rules (last matching rule wins).
    /// Empty unless global mode is active and some rule names a display.
    pub(crate) fn rule_displays(&self) -> impl Iterator<Item = (VirtualWorkspaceId, &[String])> {
        let order = if self.effective_mode() == WorkspaceMode::Global
            && self.settings.workspace_rules.iter().any(|rule| rule.display.is_some())
        {
            self.order.as_slice()
        } else {
            &[]
        };
        order.iter().filter_map(|&id| {
            let index = self.workspace_index(self[id].space, id)?;
            let display = self
                .matching_rules(index, &self[id].name)
                .find_map(|rule| rule.display.as_deref())?;
            Some((id, display))
        })
    }

    pub fn initialized_spaces(&self) -> Vec<SpaceId> {
        let mut spaces = self.active_workspace_per_space.keys().copied().collect::<Vec<_>>();
        spaces.sort_unstable();
        spaces
    }

    /// Validate the serialized workspace graph before layout code indexes into slotmaps.
    ///
    /// Persistence files are user-visible and may be old, truncated, or manually edited. Loading
    /// malformed topology must return a useful error instead of panicking later through indexing.
    pub(crate) fn validate_persisted_topology(&self) -> Result<(), String> {
        let mut indexed = HashSet::default();
        for &workspace in &self.order {
            if !self.workspaces.contains_key(workspace) || !indexed.insert(workspace) {
                return Err(format!(
                    "invalid or duplicate workspace {workspace:?} in catalog"
                ));
            }
        }
        for (&space, activation) in &self.active_workspace_per_space {
            for (kind, id) in [
                ("active", activation.current),
                ("previous", activation.previous),
            ] {
                if id.is_some_and(|id| {
                    !self.workspaces.contains_key(id)
                        || (kind == "active" && self.workspace_space(id) != Some(space))
                        || (kind == "previous" && Some(id) == activation.current)
                }) {
                    return Err(format!(
                        "native space {} has an invalid {kind} workspace",
                        space.get()
                    ));
                }
            }
            if activation.remembered.is_some_and(|id| !self.workspaces.contains_key(id)) {
                return Err(format!(
                    "native space {} remembers a missing workspace",
                    space.get()
                ));
            }
        }

        for (workspace, entry) in &self.workspaces {
            if !indexed.contains(&workspace)
                || !self.active_workspace_per_space.contains_key(&entry.space)
            {
                return Err(format!(
                    "workspace {workspace:?} for native space {} is not indexed",
                    entry.space.get()
                ));
            }
        }
        Ok(())
    }

    /// Moves `old_space`'s workspaces onto `new_space` and returns the workspaces that were
    /// auto-created there and deleted to make room, so callers can drop state keyed by them.
    pub fn remap_space(
        &mut self,
        window_store: &mut WindowStore,
        old_space: SpaceId,
        new_space: SpaceId,
    ) -> Vec<VirtualWorkspaceId> {
        for workspace in self.workspaces.values_mut() {
            if workspace.home_space == Some(old_space) {
                workspace.home_space = Some(new_space);
            }
        }
        if self.shared_catalog_desktops.remove(&old_space) {
            self.shared_catalog_desktops.insert(new_space);
        }
        if old_space == new_space || !self.active_workspace_per_space.contains_key(&old_space) {
            return Vec::new();
        }

        let deleted_target_workspace_ids = if self.effective_mode() == WorkspaceMode::PerDisplay
            && self.workspaces_on(old_space).next().is_some()
        {
            self.remove_space(new_space)
        } else {
            Vec::new()
        };
        for workspace in
            self.workspaces.values_mut().filter(|workspace| workspace.space == old_space)
        {
            workspace.space = new_space;
        }
        if let Some(activation) = self.active_workspace_per_space.remove(&old_space) {
            self.active_workspace_per_space.insert(new_space, activation);
        }
        window_store.remap_space(old_space, new_space);

        // The window server puts windows on a desktop before rift is told it replaced
        // another, so some are already assigned to the workspaces just deleted. Dropping
        // those assignments leaves the window on no workspace, which also loses which
        // workspace of the desktop it was on. Each moves to the migrated workspace in the
        // same position instead.
        if !deleted_target_workspace_ids.is_empty() {
            let ids = self.workspace_ids(new_space);
            for (ordinal, &deleted) in deleted_target_workspace_ids.iter().enumerate() {
                window_store
                    .remap_workspace(deleted, ids.get(ordinal).or_else(|| ids.last()).copied());
            }
        }

        deleted_target_workspace_ids
    }

    /// Delete a native Space that no longer exists, returning the workspaces it took with it.
    pub(crate) fn remove_space(&mut self, space: SpaceId) -> Vec<VirtualWorkspaceId> {
        let removed = self.workspace_ids(space);
        for id in &removed {
            self.workspaces.remove(*id);
        }
        self.order.retain(|id| !removed.contains(id));
        self.active_workspace_per_space.remove(&space);
        self.shared_catalog_desktops.remove(&space);
        for activation in self.active_workspace_per_space.values_mut() {
            for slot in [&mut activation.previous, &mut activation.remembered] {
                *slot = slot.filter(|id| !removed.contains(id));
            }
        }
        removed
    }

    pub fn create_workspace(
        &mut self,
        space: SpaceId,
        name: Option<String>,
    ) -> Result<VirtualWorkspaceId, WorkspaceError> {
        if self.effective_mode() == WorkspaceMode::PerDisplay {
            self.ensure_space_initialized(space);
        }
        let count = self.scope_ids(space).count();
        if count >= MAX_WORKSPACES {
            return Err(WorkspaceError::InconsistentState(format!(
                "Maximum workspace limit ({}) reached for space {:?}",
                MAX_WORKSPACES, space
            )));
        }

        let name = if let Some(name) = name.filter(|name| !name.is_empty()) {
            if self.name_exists(space, &name) {
                return Err(WorkspaceError::InconsistentState(format!(
                    "Workspace name {name:?} already exists. Workspace names must be unique."
                )));
            }
            name
        } else {
            (1..=MAX_WORKSPACES + 1)
                .map(|index| format!("Workspace {index}"))
                .find(|name| !self.name_exists(space, name))
                .expect("a bounded catalog always has an available generated name")
        };

        let mode = self.resolve_layout_mode_for_workspace(count, &name);

        let id = self.insert_workspace(space, name, mode);
        self.repair_activation(space);
        Ok(id)
    }

    pub fn last_workspace(&self, space: SpaceId) -> Option<VirtualWorkspaceId> {
        self.active_workspace_per_space.get(&space)?.previous
    }

    pub fn set_last_workspace(&mut self, space: SpaceId, previous: Option<VirtualWorkspaceId>) {
        if let Some(activation) = self.active_workspace_per_space.get_mut(&space) {
            activation.previous = previous;
        }
    }

    pub fn active_workspace(&self, space: SpaceId) -> Option<VirtualWorkspaceId> {
        self.active_workspace_per_space.get(&space)?.current
    }

    pub fn active_workspace_idx(&self, space: SpaceId) -> Option<u64> {
        self.workspace_index(space, self.active_workspace(space)?)
            .map(|index| index as u64)
    }

    /// Select a workspace and remember where navigation started, even when the
    /// destination is already visible on another display.
    pub fn set_active_workspace_from(
        &mut self,
        source: SpaceId,
        workspace_id: VirtualWorkspaceId,
    ) -> bool {
        let Some(target) = self.workspace_space(workspace_id) else {
            return false;
        };
        let previous = self.active_workspace(source);
        if !self.set_active_workspace(target, workspace_id) {
            return false;
        }
        if self.effective_mode() == WorkspaceMode::Global && source != target {
            self.active_workspace_per_space.get_mut(&target).unwrap().previous = previous;
        }
        true
    }

    pub fn set_active_workspace(
        &mut self,
        space: SpaceId,
        workspace_id: VirtualWorkspaceId,
    ) -> bool {
        trace_misc("set_active_workspace", || {
            if self.workspace_space(workspace_id) != Some(space) {
                error!(
                    ?workspace_id,
                    ?space,
                    "Attempted to activate a missing or foreign workspace"
                );
                return false;
            }
            let activation = self.active_workspace_per_space.entry(space).or_default();
            if activation.current != Some(workspace_id) {
                activation.previous = activation.current.replace(workspace_id);
            }
            true
        })
    }

    /// Per-display mode steps through `space`'s workspaces. Global mode steps through
    /// the whole visible catalog, so the target may live on another display.
    pub(crate) fn step_workspace<'a>(
        &self,
        window_store: &WindowStore,
        context: impl Into<WorkspaceContext<'a>>,
        current: VirtualWorkspaceId,
        skip_empty: Option<bool>,
        dir: Direction,
    ) -> Option<VirtualWorkspaceId> {
        let context = context.into();
        let eligible = |id| {
            self.eligible(context, id)
                && (self.effective_mode() == WorkspaceMode::Global
                    || self[id].space == context.space)
        };
        if !self.workspaces.contains_key(current) || !eligible(current) {
            return None;
        }
        let non_empty =
            |id| skip_empty != Some(true) || window_store.workspace_has_active_window(id);
        let mut crossed = false;
        let mut wrapped = None;
        let mut remaining = self.order.iter();
        loop {
            let id = match dir {
                Direction::Right => remaining.next(),
                Direction::Left => remaining.next_back(),
                _ => return None,
            };
            let Some(&id) = id else { break };
            if !eligible(id) {
                continue;
            }
            if id == current {
                crossed = true;
                if wrapped.is_none() && non_empty(id) {
                    wrapped = Some(id);
                }
            } else if non_empty(id) {
                if crossed {
                    return Some(id);
                }
                wrapped.get_or_insert(id);
            }
        }
        (!self.settings.prevent_wrapping).then_some(wrapped).flatten()
    }

    pub fn assign_window_to_workspace(
        &mut self,
        window_store: &mut WindowStore,
        space: SpaceId,
        window_id: WindowId,
        workspace_id: VirtualWorkspaceId,
    ) -> bool {
        trace_misc("assign_window_to_workspace", || {
            if !self.workspaces.contains_key(workspace_id)
                || self.workspaces.get(workspace_id).map(|w| w.space) != Some(space)
            {
                error!(
                    "Attempted to assign window to non-existent/foreign workspace {:?} for space {:?}",
                    workspace_id, space
                );
                return false;
            }

            let previous_assignment = window_store.workspace_for_window(window_id);
            window_store.assign_window_to_workspace(window_id, workspace_id);
            if let Some(previous_assignment) = previous_assignment
                && previous_assignment != workspace_id
                && let Some(previous_workspace) = self.workspaces.get_mut(previous_assignment)
                && previous_workspace.last_focused() == Some(window_id)
            {
                previous_workspace.set_last_focused(None);
            }
            true
        })
    }

    /// The workspace on `space` at the ordinal of the window's current workspace,
    /// for native-space identity churn: WindowServer can briefly report another
    /// space without a user moving the window to that space's active workspace.
    pub fn workspace_at_window_ordinal(
        &self,
        window_store: &WindowStore,
        space: SpaceId,
        window_id: WindowId,
    ) -> Option<VirtualWorkspaceId> {
        let existing = window_store.workspace_for_window(window_id)?;
        let source = self.workspace_space(existing)?;
        let ordinal = self.workspaces_on(source).position(|id| id == existing)?;
        self.workspaces_on(space).nth(ordinal)
    }

    pub fn remove_window(&mut self, window_store: &mut WindowStore, window_id: WindowId) {
        let _ = window_store.remove_window_assignment(window_id);
        window_store.clear_rule_floating(window_id);
    }

    /// Gets all windows in the active virtual workspace for a given native space.
    pub fn windows_in_active_workspace(
        &self,
        window_store: &WindowStore,
        space: SpaceId,
    ) -> Vec<WindowId> {
        if let Some(workspace_id) = self.active_workspace(space) {
            return window_store.workspace_windows(workspace_id);
        }
        Vec::new()
    }

    pub fn is_window_in_active_workspace(
        &self,
        window_store: &WindowStore,
        space: SpaceId,
        window_id: WindowId,
    ) -> bool {
        if let Some(active_workspace_id) = self.active_workspace(space) {
            if let Some(window_workspace_id) =
                self.workspace_for_window(window_store, space, window_id)
            {
                return window_workspace_id == active_workspace_id;
            }
        }
        true
    }

    pub fn windows_in_inactive_workspaces(
        &self,
        window_store: &WindowStore,
        space: SpaceId,
    ) -> Vec<WindowId> {
        let active_workspace_id = self.active_workspace(space);

        self.workspaces
            .iter()
            .filter(|(id, workspace)| workspace.space == space && Some(*id) != active_workspace_id)
            .flat_map(|(id, _)| window_store.workspace_windows(id))
            .collect()
    }

    /// Resolve an index in the command Space, then other visible Spaces,
    /// then retained workspaces. A tie in the best matching scope is ambiguous.
    pub(crate) fn resolve_window_index(
        &self,
        windows: &WindowStore,
        command_space: Option<SpaceId>,
        is_visible: impl Fn(SpaceId) -> bool,
        index: u32,
    ) -> Option<WindowId> {
        let mut best_rank = 0;
        let mut resolved = None;
        for (window, workspace) in windows.iter_workspace_assignments() {
            if window.idx.get() != index {
                continue;
            }
            let Some(space) = self.workspace_space(workspace) else {
                continue;
            };
            let rank = if Some(space) == command_space {
                3
            } else if is_visible(space) {
                2
            } else {
                1
            };
            if rank > best_rank {
                best_rank = rank;
                resolved = Some(window);
            } else if rank == best_rank {
                resolved = None;
            }
        }
        resolved
    }

    pub fn find_window_in_workspace_by_idx(
        &self,
        window_store: &WindowStore,
        space: SpaceId,
        workspace_id: VirtualWorkspaceId,
        idx: u32,
    ) -> Option<WindowId> {
        if self.workspaces.get(workspace_id).map(|w| w.space) != Some(space) {
            return None;
        }

        self.workspaces.get(workspace_id).and_then(|_| {
            window_store
                .workspace_windows(workspace_id)
                .into_iter()
                .find(|wid| wid.idx.get() == idx)
        })
    }

    pub fn set_last_focused_window(
        &mut self,
        space: SpaceId,
        workspace_id: VirtualWorkspaceId,
        window_id: Option<WindowId>,
    ) {
        if self.workspaces.get(workspace_id).map(|w| w.space) == Some(space) {
            if let Some(workspace) = self.workspaces.get_mut(workspace_id) {
                workspace.set_last_focused(window_id);
            }
        }
    }

    pub fn last_focused_window(
        &self,
        space: SpaceId,
        workspace_id: VirtualWorkspaceId,
    ) -> Option<WindowId> {
        if self.workspaces.get(workspace_id).map(|w| w.space) == Some(space) {
            self.workspaces.get(workspace_id)?.last_focused()
        } else {
            None
        }
    }

    pub fn workspace_info(
        &self,
        space: SpaceId,
        workspace_id: VirtualWorkspaceId,
    ) -> Option<&VirtualWorkspace> {
        self.workspaces.get(workspace_id).filter(|workspace| workspace.space == space)
    }

    pub fn transfer_window_identity(&mut self, from: WindowId, to: WindowId) {
        if from == to {
            return;
        }
        for workspace in self.workspaces.values_mut() {
            let contained_from = workspace.last_focused() == Some(from);
            if workspace.last_focused() == Some(to) {
                workspace.set_last_focused(None);
            }
            if contained_from {
                workspace.set_last_focused(Some(to));
            }
        }
    }

    pub fn list_workspaces(&mut self, space: SpaceId) -> Vec<(VirtualWorkspaceId, String)> {
        self.ensure_space_initialized(space);
        self.existing_workspaces(space)
    }

    /// Read workspace topology without creating missing state. Validation and restore planning
    /// must use this accessor so a failed transaction cannot initialize part of the live engine.
    pub(crate) fn existing_workspaces(&self, space: SpaceId) -> Vec<(VirtualWorkspaceId, String)> {
        self.workspaces_on(space)
            .filter_map(|id| self.workspaces.get(id).map(|ws| (id, ws.name.clone())))
            .collect()
    }

    /// Workspace IDs are kept in canonical ordinal order, including when loading older files.
    pub(crate) fn workspace_ids(&self, space: SpaceId) -> Vec<VirtualWorkspaceId> {
        self.workspaces_on(space).collect()
    }

    pub(crate) fn workspaces_on(
        &self,
        space: SpaceId,
    ) -> impl Iterator<Item = VirtualWorkspaceId> + '_ {
        self.order.iter().copied().filter(move |id| self[*id].space == space)
    }

    pub fn rename_workspace(
        &mut self,
        space: SpaceId,
        workspace_id: VirtualWorkspaceId,
        new_name: String,
    ) -> bool {
        if self.workspaces.get(workspace_id).map(|w| w.space) != Some(space) {
            return false;
        }
        if new_name.is_empty()
            || self.scope_ids(space).any(|id| id != workspace_id && self[id].name == new_name)
        {
            return false;
        }
        self[workspace_id].name = new_name;
        true
    }

    pub fn workspace_for_window(
        &self,
        windows: &WindowStore,
        space: SpaceId,
        window: WindowId,
    ) -> Option<VirtualWorkspaceId> {
        windows.workspace_for_window(window).filter(|assignment| {
            self.workspaces
                .get(*assignment)
                .is_some_and(|workspace| workspace.space == space)
        })
    }

    pub(crate) fn apply_app_rule_decision<'a>(
        &mut self,
        window_store: &mut WindowStore,
        window_id: WindowId,
        context: impl Into<WorkspaceContext<'a>>,
        rule_decision: Option<AppRuleDecision>,
        preserve_existing: bool,
    ) -> Result<AppRuleResult, WorkspaceError> {
        let context = context.into();
        let space = context.space;
        self.ensure_space_initialized(space);

        let existing_assignment = if self.effective_mode() == WorkspaceMode::Global {
            window_store
                .workspace_for_window(window_id)
                .filter(|id| self.workspaces.contains_key(*id))
        } else {
            self.workspace_for_window(window_store, space, window_id)
        };

        let rule_override = rule_decision.as_ref().and_then(|decision| decision.manage);
        let rule_suppresses_ffm = rule_decision
            .as_ref()
            .is_some_and(|decision| decision.disable_focus_follows_mouse == Some(true));
        let admitted = window_store
            .window(window_id)
            .map(|window| window.is_admitted_with_override(rule_override))
            // Assignment tests and restore paths may not yet have an AX
            // snapshot. In that case only an explicit rejection can deny it.
            .unwrap_or(rule_override != Some(false));
        if let Some(window) = window_store.window_mut(window_id) {
            window.manage_override = rule_override;
        }
        window_store.replace_rule_suppresses_ffm(
            window_id,
            rule_suppresses_ffm && (admitted || rule_override == Some(false)),
        );
        if !admitted {
            if !window_store.is_temporarily_unavailable(window_id) || rule_override == Some(false) {
                window_store.clear_rule_floating(window_id);
            }
            return Ok(AppRuleResult::Rejected(if rule_override == Some(false) {
                AppRuleRejection::ExplicitRule
            } else {
                AppRuleRejection::Heuristic
            }));
        }

        let (workspace, floating, position, size, focus) =
            rule_decision.map_or((None, None, None, None, false), |decision| {
                (
                    decision.workspace,
                    decision.floating,
                    decision.position,
                    decision.size,
                    decision.focus,
                )
            });
        let selected = workspace
            .as_ref()
            .and_then(|selector| self.resolve_workspace(context, selector))
            .map(|target| target.id);
        if workspace.is_some() && selected.is_none() {
            warn!(
                ?space,
                ?workspace,
                "App rule workspace was not found; preserving assignment"
            );
        }
        let workspace_id = if preserve_existing {
            existing_assignment.or(selected)
        } else {
            selected.or(existing_assignment)
        }
        .map(Ok)
        .unwrap_or_else(|| self.get_default_workspace(context))?;
        let prior_assignment = window_store.workspace_for_window(window_id);
        let workspace_changed = prior_assignment != Some(workspace_id);
        if !self.assign_window_to_workspace(
            window_store,
            self[workspace_id].space,
            window_id,
            workspace_id,
        ) {
            error!("Failed to apply window workspace assignment");
            return Err(WorkspaceError::AssignmentFailed);
        }
        let rule_floating = floating == Some(true);
        let was_rule_floating = window_store.replace_rule_floating(window_id, rule_floating);
        // Focus is a placement side effect, not persistent state. Rediscovery may
        // reapply the same rule repeatedly, so only emit it for a real transition.
        let focus = focus && (workspace_changed || was_rule_floating != rule_floating);
        Ok(AppRuleResult::Managed(AppRuleEffects {
            source_workspace: prior_assignment,
            names_workspace: workspace.is_some(),
            workspace_id,
            floating,
            position,
            size,
            focus,
            was_rule_floating,
        }))
    }

    #[cfg(test)]
    fn assign_window_with_app_info(
        &mut self,
        window_store: &mut WindowStore,
        window_id: WindowId,
        space: SpaceId,
        app_bundle_id: Option<&str>,
        app_name: Option<&str>,
        window_title: Option<&str>,
        ax_role: Option<&str>,
        ax_subrole: Option<&str>,
    ) -> Result<AppRuleResult, WorkspaceError> {
        let decision = crate::model::AppRuleEngine::new(&self.settings.app_rules).evaluate(
            crate::model::WindowRuleContext {
                app_bundle_id,
                app_name,
                window_title,
                ax_role,
                ax_subrole,
                is_resizable: None,
                window_tags: None,
                initial_size: None,
            },
        );
        self.apply_app_rule_decision(window_store, window_id, space, decision, false)
    }

    fn get_default_workspace<'a>(
        &mut self,
        context: impl Into<WorkspaceContext<'a>>,
    ) -> Result<VirtualWorkspaceId, WorkspaceError> {
        let context = context.into();
        let space = context.space;
        self.ensure_space_initialized(space);
        self.active_workspace(space)
            .or_else(|| {
                (self.effective_mode() == WorkspaceMode::Global)
                    .then(|| self.scope_ids(space).find(|id| self.eligible(context, *id)))
                    .flatten()
            })
            .ok_or(WorkspaceError::NoWorkspacesAvailable)
    }

    pub(crate) fn window_counts<'a>(
        &'a self,
        windows: &'a WindowStore,
    ) -> impl Iterator<Item = (VirtualWorkspaceId, usize)> + 'a {
        self.catalog().map(|id| (id, windows.workspace_window_count(id)))
    }
}

#[cfg(test)]
mod tests {
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};

    use super::*;
    use crate::actor::app::WindowId;
    use crate::model::{HiddenWindowPlacement, HideCorner};
    use crate::sys::screen::SpaceId;

    #[test]
    fn workspace_id_keeps_legacy_text_when_a_slot_is_reused() {
        let mut slots = SlotMap::<VirtualWorkspaceId, ()>::with_key();
        let first = slots.insert(());
        slots.remove(first).unwrap();
        let reused = slots.insert(());
        assert_eq!(first.to_string(), "00000011");
        assert_eq!(reused.to_string(), "00000013");
        assert_eq!(reused.protocol_id(), rift_protocol::WorkspaceId {
            idx: 1,
            version: 3
        });

        let overflow: VirtualWorkspaceId =
            serde_json::from_str(r#"{"idx":4294967294,"version":4294967295}"#).unwrap();
        assert_eq!(overflow.to_string(), "VirtualWorkspaceId(4294967294v4294967295)");
        assert_eq!(
            VirtualWorkspaceId::null().to_string(),
            "VirtualWorkspaceId(null)"
        );
    }

    fn expect_managed(result: Result<AppRuleResult, WorkspaceError>) -> AppRuleEffects {
        match result {
            Ok(AppRuleResult::Managed(decision)) => decision,
            Ok(AppRuleResult::Rejected(reason)) => {
                panic!("Window was unexpectedly rejected: {reason:?}")
            }
            Err(e) => panic!("assign_window_with_app_info failed: {:?}", e),
        }
    }

    fn assign(
        manager: &mut WorkspaceStore,
        window_store: &mut WindowStore,
        window_id: WindowId,
        space: SpaceId,
        app_id: Option<&str>,
        app_name: Option<&str>,
        window_title: Option<&str>,
        ax_role: Option<&str>,
        ax_subrole: Option<&str>,
    ) -> AppRuleEffects {
        expect_managed(manager.assign_window_with_app_info(
            window_store,
            window_id,
            space,
            app_id,
            app_name,
            window_title,
            ax_role,
            ax_subrole,
        ))
    }

    #[test]
    fn global_single_display_isolates_native_spaces_and_rejoins_displays() {
        let (a, b, other) = (SpaceId::new(801), SpaceId::new(802), SpaceId::new(803));
        let settings = VirtualWorkspaceSettings {
            mode: WorkspaceMode::Global,
            default_workspace_count: 2,
            workspace_names: vec!["Code".into(), "Web".into()],
            ..Default::default()
        };
        let mut store = WorkspaceStore::new_with_config(&settings, &LayoutSettings::default());
        let mut windows = WindowStore::default();
        store.ensure_visible_spaces(&[a], 1, |_| None);
        let original = store.workspace_ids(a);
        store.set_active_workspace(a, original[1]);
        store.ensure_visible_spaces(&[b], 1, |_| None);
        let independent = store.workspace_ids(b);
        assert_eq!(independent.len(), 2);
        let context = WorkspaceContext { space: b, visible: &[b] };
        let window = WindowId::new(80, 1);
        let assigned = expect_managed(store.apply_app_rule_decision(
            &mut windows,
            window,
            context,
            None,
            false,
        ))
        .workspace_id;
        assert_eq!(store.workspace_space(assigned), Some(b));
        for (index, &id) in independent.iter().enumerate() {
            assert_eq!(store[id].name, settings.workspace_names[index]);
            assert_eq!(
                store.resolve_workspace(context, &WorkspaceSelector::Index(index)).unwrap().id,
                id
            );
            assert_eq!(
                store
                    .resolve_workspace(
                        context,
                        &WorkspaceSelector::Name(settings.workspace_names[index].clone())
                    )
                    .unwrap()
                    .id,
                id
            );
        }
        let plan = store.plan_settings(&settings).unwrap();
        store.apply_settings(&settings, &LayoutSettings::default(), plan);
        // Loading before the first screen snapshot must preserve independent names.
        let saved = serde_json::to_string(&store).unwrap();
        let mut loaded: WorkspaceStore = serde_json::from_str(&saved).unwrap();
        let plan = loaded.plan_settings_names(&settings, true).unwrap();
        loaded.apply_settings(&settings, &LayoutSettings::default(), plan);
        assert_eq!(loaded[independent[0]].name, "Code");
        assert_eq!(loaded[original[0]].name, "Code");
        store.ensure_visible_spaces(&[a], 1, |_| None);
        assert_eq!(store.workspace_ids(a), original);
        assert_eq!(store.active_workspace(a), Some(original[1]));
        assert_eq!(windows.workspace_for_window(window), Some(assigned));
        // Connecting a display restores shared navigation without replacing
        // either native desktop's workspace identities.
        store.ensure_visible_spaces(&[a, b], 2, |_| None);
        let shared = WorkspaceContext { space: a, visible: &[a, b] };
        assert_eq!(store.workspace_view(shared).count(), 4);
        assert_eq!(
            store.resolve_workspace(shared, &WorkspaceSelector::Index(2)).unwrap().id,
            independent[0]
        );
        store.plan_settings(&settings).unwrap();
        store.ensure_visible_spaces(&[a, other], 2, |_| None);
        assert_eq!(
            store
                .workspace_view(WorkspaceContext { space: a, visible: &[a, other] })
                .count(),
            2
        );
        store.ensure_visible_spaces(&[b], 1, |_| None);
        assert_eq!(store.workspace_ids(b), independent);
        assert_eq!(store.workspace_index(b, assigned), Some(0));
        store.validate_persisted_topology().unwrap();
    }

    #[test]
    fn moving_the_last_global_workspace_preserves_the_catalog() {
        let (a, b) = (SpaceId::new(901), SpaceId::new(902));
        let settings = VirtualWorkspaceSettings {
            mode: WorkspaceMode::Global,
            default_workspace_count: 1,
            workspace_names: vec![],
            ..Default::default()
        };
        let mut store = WorkspaceStore::new_with_config(&settings, &LayoutSettings::default());
        let original = store.create_workspace(a, None).unwrap();
        store.ensure_visible_spaces(&[a, b], 2, |_| None);
        assert_eq!(store.active_workspace(b), None);
        while store.catalog().count() < MAX_WORKSPACES {
            store.create_workspace(b, None).unwrap();
        }
        let catalog: Vec<_> = store.catalog().collect();
        assert!(store.transfer_workspace(original, b, None, WorkspaceTransferReason::Explicit));
        assert_eq!(store.active_workspace(a), None);
        assert_eq!(store.active_workspace(b), Some(original));
        // Rediscovery must retain a non-default assignment even on another display.
        let assigned = catalog[1];
        let mut windows = WindowStore::default();
        let window = WindowId::new(90, 1);
        store.assign_window_to_workspace(&mut windows, b, window, assigned);
        assert_eq!(
            expect_managed(store.apply_app_rule_decision(&mut windows, window, a, None, true))
                .workspace_id,
            assigned
        );
        assert_eq!(store.catalog().collect::<Vec<_>>(), catalog);
        store.validate_persisted_topology().unwrap();
    }

    #[test]
    fn workspace_mode_wrap_empty_and_dormant_policy_matrix() {
        let (a, b, dormant) = (SpaceId::new(101), SpaceId::new(201), SpaceId::new(301));
        // mode, visible displays, current index, direction, skip empty, no wrap, target
        use Direction::{Left, Right};
        use WorkspaceMode::{Global, PerDisplay};
        #[rustfmt::skip]
        let cases = [
            (PerDisplay,  true,  0, Right, false, false, Some(1)),
            (PerDisplay,  true,  1, Left,  false, false, Some(0)),
            (PerDisplay,  true,  1, Right, false, false, Some(0)),
            (Global,      false, 1, Right, false, false, Some(0)),
            (Global,      true,  1, Right, false, false, Some(2)),
            (Global,      true,  0, Left,  false, false, Some(3)),
            (Global,      true,  3, Right, false, false, Some(0)),
            (Global,      true,  3, Right, false, true,  None),
            (Global,      true,  0, Left,  false, true,  None),
            (Global,      true,  0, Right, true,  false, Some(3)),
            (Global,      true,  0, Right, true,  true,  Some(3)),
            (Global,      true,  3, Right, true,  true,  None),
            (Global,      false, 0, Right, true,  false, None),
        ];
        for (mode, both, current, direction, skip, prevent_wrapping, expected) in cases {
            let settings = VirtualWorkspaceSettings {
                mode,
                default_workspace_count: 2,
                prevent_wrapping,
                ..Default::default()
            };
            let mut store = WorkspaceStore::new_with_config(&settings, &LayoutSettings::default());
            // Initialize separately so both modes have two workspaces per native Space.
            for space in [a, b, dormant] {
                store.ensure_space_initialized(space);
                while store.workspace_ids(space).len() < 2 {
                    store.create_workspace(space, None).unwrap();
                }
            }
            let ids: Vec<_> = store.catalog().collect();
            let mut windows = WindowStore::default();
            let hidden = WindowId::new(90, 3);
            let hidden_server_id = crate::sys::window_server::WindowServerId::new(3);
            windows.assign_window_to_workspace(hidden, ids[1]);
            windows.track_window_server_id(hidden_server_id, hidden);
            windows.mark_window_hidden(hidden_server_id);
            let minimized = WindowId::new(90, 4);
            windows.assign_window_to_workspace(minimized, ids[2]);
            windows.set_minimized_visibility(minimized, true);
            windows.assign_window_to_workspace(WindowId::new(90, 1), ids[3]);
            windows.assign_window_to_workspace(WindowId::new(90, 2), ids[4]);
            let context = WorkspaceContext {
                space: a,
                visible: if both { &[a, b] } else { &[a] },
            };
            assert_eq!(
                store.step_workspace(&windows, context, ids[current], Some(skip), direction),
                expected.map(|index| ids[index]),
                "{mode:?} {current} {direction:?}"
            );
        }
    }

    #[test]
    fn shared_initial_count_stays_fixed_across_topology_changes() {
        let (a, b, c) = (SpaceId::new(51), SpaceId::new(52), SpaceId::new(53));
        for (count, pin_all) in [
            (1, false),
            (6, false),
            (MAX_WORKSPACES, false),
            (MAX_WORKSPACES, true),
        ] {
            let settings = VirtualWorkspaceSettings {
                mode: WorkspaceMode::Global,
                default_workspace_count: count,
                workspace_names: vec![],
                workspace_rules: if pin_all {
                    (0..count)
                        .map(|index| WorkspaceLayoutRule {
                            workspace: WorkspaceSelector::Index(index),
                            layout: None,
                            display: Some(vec!["a".into()]),
                        })
                        .collect()
                } else {
                    vec![]
                },
                ..Default::default()
            };
            let mut store = WorkspaceStore::new_with_config(&settings, &LayoutSettings::default());
            store.ensure_visible_spaces(&[a, b], 2, |_| pin_all.then_some(a));
            let catalog: Vec<_> = store.catalog().collect();
            assert_eq!(catalog.len(), count);
            for (index, &id) in catalog.iter().enumerate() {
                let boundary = if pin_all || count == 1 {
                    count
                } else {
                    count / 2
                };
                assert_eq!(store[id].space, if index < boundary { a } else { b });
            }
            store.ensure_visible_spaces(&[a, b, c], 3, |_| None);
            assert_eq!(store.active_workspace(c), None);
            assert_eq!(store.catalog().collect::<Vec<_>>(), catalog);
            let placement: Vec<_> = store.catalog().map(|id| (id, store[id].space)).collect();
            let active = [a, b, c].map(|space| store.active_workspace(space));
            // Display loss, return, and physical reordering must not run the initial
            // allocator again. Departure fallback/restoration is owned by the Reactor.
            for (visible, display_count) in [
                (vec![a], 1),
                (vec![a, b, c], 3),
                (vec![c, b, a], 3),
                (vec![a, b, c], 3),
            ] {
                store.ensure_visible_spaces(&visible, display_count, |_| pin_all.then_some(a));
                assert_eq!(
                    store.catalog().map(|id| (id, store[id].space)).collect::<Vec<_>>(),
                    placement,
                    "exposure must preserve catalog order and ownership"
                );
                assert_eq!([a, b, c].map(|space| store.active_workspace(space)), active);
            }
            store.validate_persisted_topology().unwrap();
            store
                .plan_settings(&settings)
                .expect("the existing catalog must allow configuration reload");
        }
    }

    #[test]
    fn initial_distribution_is_contiguous_balanced_and_pins_win() {
        // (displays, workspaces, 1-based pins (workspace, display)) -> owner per workspace.
        let cases: &[(usize, usize, &[(usize, usize)], &[usize])] = &[
            (2, 6, &[], &[0, 0, 0, 1, 1, 1]),
            (2, 10, &[(3, 0), (8, 1)], &[0, 0, 0, 0, 0, 1, 1, 1, 1, 1]),
            (3, 9, &[], &[0, 0, 0, 1, 1, 1, 2, 2, 2]),
            (2, 6, &[(2, 1)], &[1, 1, 1, 0, 0, 0]),
            (3, 6, &[(1, 2)], &[2, 2, 0, 0, 1, 1]),
            (2, 6, &[(1, 0), (2, 0), (3, 0), (4, 0)], &[0, 0, 0, 0, 1, 1]),
            (2, 4, &[(1, 0), (2, 1), (3, 0), (4, 1)], &[0, 1, 0, 1]),
            (3, 2, &[(1, 0), (2, 0)], &[0, 0]),
        ];
        for &(displays, count, pinned, expected) in cases {
            let mut pins = vec![None; count];
            for &(workspace, display) in pinned {
                pins[workspace - 1] = Some(display);
            }
            assert_eq!(
                distribute(displays, pins),
                expected,
                "{displays} displays {pinned:?}"
            );
        }
    }

    #[test]
    fn native_remap_preserves_shared_catalog_and_remaps_a_temporarily_away_home() {
        let settings = VirtualWorkspaceSettings {
            default_workspace_count: 1,
            mode: WorkspaceMode::Global,
            ..Default::default()
        };
        let mut store = WorkspaceStore::new_with_config(&settings, &LayoutSettings::default());
        let mut windows = WindowStore::default();
        let (old, fallback, new) = (SpaceId::new(41), SpaceId::new(42), SpaceId::new(43));
        let id = store.list_workspaces(old)[0].0;
        store[id].home_space = Some(old);
        store.list_workspaces(fallback);
        store.transfer_workspace(
            id,
            fallback,
            Some("fallback"),
            WorkspaceTransferReason::DisplayDeparture,
        );
        let catalog: Vec<_> = store.catalog().collect();
        store.remap_space(&mut windows, old, new);
        assert_eq!(store[id].home_space, Some(new));
        assert_eq!(store[id].space, fallback);
        store.transfer_workspace(id, new, Some("home"), WorkspaceTransferReason::Restoration);
        assert_eq!(store.active_workspace(new), Some(id));
        assert_eq!(store.catalog().collect::<Vec<_>>(), catalog);
    }

    #[test]
    fn shared_catalog_resolution_retains_dormant_positions_and_unique_names() {
        let (a, b, dormant) = (SpaceId::new(11), SpaceId::new(21), SpaceId::new(12));
        let settings = VirtualWorkspaceSettings {
            default_workspace_count: 2,
            mode: WorkspaceMode::Global,
            ..Default::default()
        };
        let mut store = WorkspaceStore::new_with_config(&settings, &LayoutSettings::default());
        store.ensure_visible_spaces(&[a, b], 2, |_| None);
        let ids: Vec<_> = store.catalog().collect();
        assert!(!store.rename_workspace(b, ids[1], store[ids[0]].name.clone()));
        let context = WorkspaceContext { space: a, visible: &[a, b] };
        assert_eq!(
            store.resolve_workspace(context, &WorkspaceSelector::Name(store[ids[0]].name.clone())),
            Some(WorkspaceTarget { id: ids[0], space: a })
        );
        store.ensure_space_initialized(dormant);
        let switched = WorkspaceContext {
            space: dormant,
            visible: &[dormant, b],
            ..context
        };
        assert_eq!(
            store.resolve_workspace(switched, &WorkspaceSelector::Index(0)),
            None
        );
        assert_eq!(
            store.resolve_workspace(switched, &WorkspaceSelector::Index(1)),
            Some(WorkspaceTarget { id: ids[1], space: b })
        );
        assert_eq!(
            store.workspace_view(switched).map(|(index, _)| index).collect::<Vec<_>>(),
            [1]
        );
        assert_eq!(store.active_workspace(a), Some(ids[0]));
    }

    #[test]
    fn workspace_transfer_preserves_identity_membership_layout_and_explicit_home() {
        let source = SpaceId::new(31);
        let target = SpaceId::new(32);
        let mut store = WorkspaceStore::new();
        let mut windows = WindowStore::default();
        let id = store.list_workspaces(source)[0].0;
        store[id].ensure_layout_for_size(CGSize::new(1200.0, 800.0));
        let window = WindowId::new(5, 1);
        store.assign_window_to_workspace(&mut windows, source, window, id);
        store[id].set_last_focused(Some(window));
        store[id].preferred_display = Some("external".into());
        store[id].home_space = Some(source);
        let layout = store[id].active_layout();
        assert!(store.transfer_workspace(
            id,
            target,
            Some("builtin"),
            WorkspaceTransferReason::DisplayDeparture
        ));
        assert_eq!(windows.workspace_for_window(window).unwrap(), id);
        assert_eq!(store[id].active_layout(), layout);
        assert_eq!(store[id].last_focused(), Some(window));
        assert_eq!(store[id].preferred_display.as_deref(), Some("external"));
        assert_eq!(store[id].home_space, Some(source));
        assert!(store.transfer_workspace(
            id,
            target,
            Some("builtin"),
            WorkspaceTransferReason::Explicit
        ));
        assert_eq!(store[id].home_space, Some(target));
        assert_eq!(store[id].preferred_display.as_deref(), Some("builtin"));
        assert_eq!(store.active_workspace(target), Some(id));
        store.validate_persisted_topology().unwrap();
    }

    #[test]
    fn test_virtual_workspace_creation() {
        let mut manager = WorkspaceStore::new();

        let space = SpaceId::new(1);
        assert_eq!(
            manager.list_workspaces(space).len(),
            manager.workspace_ids(space).len()
        );

        let ws_id = manager.create_workspace(space, Some("Workspace 1".to_string())).unwrap();
        assert!(
            manager
                .list_workspaces(space)
                .iter()
                .any(|(id, name)| *id == ws_id && name == "Workspace 1")
        );

        let workspace = manager.workspace_info(space, ws_id).unwrap();
        assert_eq!(workspace.name, "Workspace 1");
        assert!(manager.create_workspace(space, Some("Workspace 1".into())).is_err());
        let generated = manager.create_workspace(space, None).unwrap();
        let name = manager[generated].name.clone();
        assert_ne!(name, "Workspace 1");
        assert!(!manager.rename_workspace(space, generated, "Workspace 1".into()));
        assert_eq!(manager[generated].name, name);
    }

    #[test]
    fn test_window_assignment() {
        let mut window_store = WindowStore::default();
        let mut manager = WorkspaceStore::new();
        let space = SpaceId::new(1);
        let ws1_id = manager.create_workspace(space, Some("WS1".to_string())).unwrap();
        let ws2_id = manager.create_workspace(space, Some("WS2".to_string())).unwrap();

        let window1 = WindowId::new(1, 1);
        let window2 = WindowId::new(1, 2);

        assert!(manager.assign_window_to_workspace(&mut window_store, space, window1, ws1_id));
        assert!(manager.assign_window_to_workspace(&mut window_store, space, window2, ws2_id));

        assert_eq!(
            manager.workspace_for_window(&window_store, space, window1),
            Some(ws1_id)
        );
        assert_eq!(
            manager.workspace_for_window(&window_store, space, window2),
            Some(ws2_id)
        );

        assert_eq!(window_store.workspace_windows(ws1_id), vec![window1]);
        assert_eq!(window_store.workspace_windows(ws2_id), vec![window2]);
    }

    #[test]
    fn reassignment_updates_authoritative_workspace_index() {
        let mut window_store = WindowStore::default();
        let mut manager = WorkspaceStore::new();
        let space = SpaceId::new(1);
        let ws1_id = manager.create_workspace(space, Some("WS1".to_string())).unwrap();
        let ws2_id = manager.create_workspace(space, Some("WS2".to_string())).unwrap();
        let window = WindowId::new(9, 1);

        assert!(manager.assign_window_to_workspace(&mut window_store, space, window, ws1_id));
        assert_eq!(
            manager.workspace_for_window(&window_store, space, window),
            Some(ws1_id)
        );
        assert_eq!(window_store.workspace_windows(ws1_id), vec![window]);

        assert!(manager.assign_window_to_workspace(&mut window_store, space, window, ws2_id));
        assert_eq!(
            manager.workspace_for_window(&window_store, space, window),
            Some(ws2_id)
        );
        assert!(window_store.workspace_windows(ws1_id).is_empty());
        assert_eq!(window_store.workspace_windows(ws2_id), vec![window]);
    }

    #[test]
    fn reassignment_clears_stale_last_focused_on_source_workspace() {
        let mut window_store = WindowStore::default();
        let mut manager = WorkspaceStore::new();
        let space = SpaceId::new(1);
        let ws1_id = manager.create_workspace(space, Some("WS1".to_string())).unwrap();
        let ws2_id = manager.create_workspace(space, Some("WS2".to_string())).unwrap();
        let window = WindowId::new(9, 1);

        assert!(manager.assign_window_to_workspace(&mut window_store, space, window, ws1_id));
        manager.set_last_focused_window(space, ws1_id, Some(window));

        assert!(manager.assign_window_to_workspace(&mut window_store, space, window, ws2_id));

        assert_eq!(manager.last_focused_window(space, ws1_id), None);
        assert_eq!(
            manager.workspace_for_window(&window_store, space, window),
            Some(ws2_id)
        );
    }

    #[test]
    fn remap_space_migrates_workspaces_and_rehomes_deleted_target_windows() {
        let mut window_store = WindowStore::default();
        let mut manager = WorkspaceStore::new();
        let old_space = SpaceId::new(1);
        let new_space = SpaceId::new(2);
        let migrated_ws = manager.create_workspace(old_space, Some("Old".to_string())).unwrap();
        let transient_ws =
            manager.create_workspace(new_space, Some("Transient".to_string())).unwrap();
        let migrated_window = WindowId::new(10, 1);
        let transient_window = WindowId::new(11, 1);

        assert!(manager.assign_window_to_workspace(
            &mut window_store,
            old_space,
            migrated_window,
            migrated_ws
        ));
        assert!(manager.assign_window_to_workspace(
            &mut window_store,
            new_space,
            transient_window,
            transient_ws
        ));

        manager[migrated_ws].replace_layout_mode(
            LayoutMode::Stack,
            &LayoutSettings::default(),
            None,
            None,
        );
        manager[migrated_ws].ensure_layout_for_size(CGSize::new(1200.0, 800.0));
        let first = manager[migrated_ws].active_layout();
        manager[migrated_ws].ensure_layout_for_size(CGSize::new(1600.0, 1000.0));
        manager[migrated_ws].set_last_focused(Some(migrated_window));
        let configurations = ron::ser::to_string(&manager[migrated_ws].layout_state).unwrap();
        manager.remap_space(&mut window_store, old_space, new_space);

        assert_eq!(manager[migrated_ws].space, new_space);
        assert_eq!(manager[migrated_ws].layout_mode, LayoutMode::Stack);
        assert_eq!(manager[migrated_ws].last_focused(), Some(migrated_window));
        assert_eq!(
            ron::ser::to_string(&manager[migrated_ws].layout_state).unwrap(),
            configurations
        );
        manager[migrated_ws].ensure_layout_for_size(CGSize::new(1200.0, 800.0));
        assert_eq!(manager[migrated_ws].active_layout(), first);
        assert!(!manager.layout_spaces().contains(&old_space));

        assert_eq!(
            manager.workspace_for_window(&window_store, new_space, migrated_window),
            Some(migrated_ws)
        );
        let mut on_migrated = window_store.workspace_windows(migrated_ws);
        on_migrated.sort();
        assert_eq!(on_migrated, vec![migrated_window, transient_window]);
        // The window the window server had already placed keeps a workspace.
        assert_eq!(
            manager.workspace_for_window(&window_store, new_space, transient_window),
            Some(migrated_ws)
        );
        assert!(window_store.workspace_windows(transient_ws).is_empty());
        assert!(manager.workspace_info(new_space, transient_ws).is_none());
    }

    #[test]
    fn remap_space_rehomes_windows_of_deleted_target_workspaces_by_ordinal() {
        let mut window_store = WindowStore::default();
        let mut manager = WorkspaceStore::new();
        let old_space = SpaceId::new(1);
        let new_space = SpaceId::new(2);
        let migrated: Vec<_> =
            manager.list_workspaces(old_space).into_iter().map(|(id, _)| id).collect();
        // One more than the migrated space has, so its last position has no counterpart.
        manager.create_workspace(new_space, Some("Extra".to_string())).unwrap();
        let transient: Vec<_> =
            manager.list_workspaces(new_space).into_iter().map(|(id, _)| id).collect();
        assert_eq!(transient.len(), migrated.len() + 1);
        let positions = [0, 1, transient.len() - 1];
        let windows: Vec<_> = (1..=3).map(|idx| WindowId::new(20, idx)).collect();
        for (window, &position) in windows.iter().zip(&positions) {
            assert!(manager.assign_window_to_workspace(
                &mut window_store,
                new_space,
                *window,
                transient[position]
            ));
        }

        let fullscreen = WindowId::new(21, 1);
        manager.assign_window_to_workspace(&mut window_store, new_space, fullscreen, transient[1]);
        window_store.suspend_window_to_native_fullscreen(
            fullscreen,
            None,
            Some(new_space),
            SpaceId::new(99),
            crate::model::window_store::NativeFullscreenTransition::Suspended,
        );
        window_store.remove_window(fullscreen);
        let deleted = manager.remap_space(&mut window_store, old_space, new_space);

        assert_eq!(
            window_store.native_fullscreen_record_for_window(fullscreen).unwrap().workspace,
            Some(migrated[1])
        );
        assert_eq!(deleted, transient, "callers are told every workspace that went");
        let landed: Vec<_> = windows
            .iter()
            .map(|w| manager.workspace_for_window(&window_store, new_space, *w))
            .collect();
        assert_eq!(landed, vec![
            Some(migrated[0]),
            Some(migrated[1]),
            Some(*migrated.last().unwrap())
        ]);
    }

    #[test]
    fn generic_assignment_does_not_infer_space_id_churn_from_empty_target() {
        let mut window_store = WindowStore::default();
        let mut settings = VirtualWorkspaceSettings::default();
        settings.default_workspace_count = 3;
        let mut manager = WorkspaceStore::new_with_config(&settings, &LayoutSettings::default());
        let old_space = SpaceId::new(1);
        let new_space = SpaceId::new(2);
        let window = WindowId::new(12, 1);

        let old_workspaces = manager.list_workspaces(old_space);
        let new_workspaces = manager.list_workspaces(new_space);
        let preserved_workspace = old_workspaces[2].0;
        let expected_target_workspace = new_workspaces[0].0;

        assert!(manager.assign_window_to_workspace(
            &mut window_store,
            old_space,
            window,
            preserved_workspace
        ));

        let assignment = assign(
            &mut manager,
            &mut window_store,
            window,
            new_space,
            None,
            None,
            None,
            None,
            None,
        );

        assert_eq!(assignment.workspace_id, expected_target_workspace);
        assert_eq!(
            window_store.workspace_for_window(window),
            Some(expected_target_workspace)
        );
    }

    #[test]
    fn does_not_preserve_workspace_ordinal_when_target_space_already_has_assignments() {
        let mut window_store = WindowStore::default();
        let mut settings = VirtualWorkspaceSettings::default();
        settings.default_workspace_count = 3;
        let mut manager = WorkspaceStore::new_with_config(&settings, &LayoutSettings::default());
        let old_space = SpaceId::new(1);
        let new_space = SpaceId::new(2);
        let moved_window = WindowId::new(13, 1);
        let existing_window = WindowId::new(14, 1);

        let old_workspaces = manager.list_workspaces(old_space);
        let new_workspaces = manager.list_workspaces(new_space);

        assert!(manager.assign_window_to_workspace(
            &mut window_store,
            old_space,
            moved_window,
            old_workspaces[2].0
        ));
        assert!(manager.assign_window_to_workspace(
            &mut window_store,
            new_space,
            existing_window,
            new_workspaces[1].0
        ));

        let assignment = assign(
            &mut manager,
            &mut window_store,
            moved_window,
            new_space,
            None,
            None,
            None,
            None,
            None,
        );

        assert_eq!(assignment.workspace_id, new_workspaces[0].0);
        assert_eq!(
            window_store.workspace_for_window(moved_window),
            Some(new_workspaces[0].0)
        );
    }

    #[test]
    fn topology_reassignment_preserves_workspace_ordinal_with_destination_assignments() {
        let mut window_store = WindowStore::default();
        let mut settings = VirtualWorkspaceSettings::default();
        settings.default_workspace_count = 3;
        let mut manager = WorkspaceStore::new_with_config(&settings, &LayoutSettings::default());
        let source_space = SpaceId::new(1);
        let destination_space = SpaceId::new(2);
        let moved_window = WindowId::new(15, 1);
        let destination_window = WindowId::new(16, 1);

        let source_workspaces = manager.list_workspaces(source_space);
        let destination_workspaces = manager.list_workspaces(destination_space);
        assert!(manager.assign_window_to_workspace(
            &mut window_store,
            source_space,
            moved_window,
            source_workspaces[2].0
        ));
        assert!(manager.assign_window_to_workspace(
            &mut window_store,
            destination_space,
            destination_window,
            destination_workspaces[0].0
        ));

        assert_eq!(
            manager.workspace_at_window_ordinal(&window_store, destination_space, moved_window),
            Some(destination_workspaces[2].0)
        );
    }

    #[test]
    fn unmanaged_rule_does_not_reassign_window_during_transient_space_id_churn() {
        let mut window_store = WindowStore::default();
        let mut settings = VirtualWorkspaceSettings::default();
        settings.default_workspace_count = 3;
        settings.app_rules = vec![AppWorkspaceRule {
            app_id: Some("com.example.unmanaged".into()),
            manage: Some(false),
            ..Default::default()
        }];
        let mut manager = WorkspaceStore::new_with_config(&settings, &LayoutSettings::default());
        let old_space = SpaceId::new(1);
        let new_space = SpaceId::new(2);
        let window = WindowId::new(15, 1);

        let old_workspaces = manager.list_workspaces(old_space);
        let old_assignment = old_workspaces[2].0;
        assert!(manager.assign_window_to_workspace(
            &mut window_store,
            old_space,
            window,
            old_assignment
        ));

        let result = manager.assign_window_with_app_info(
            &mut window_store,
            window,
            new_space,
            Some("com.example.unmanaged"),
            None,
            None,
            None,
            None,
        );

        assert!(matches!(
            result,
            Ok(AppRuleResult::Rejected(AppRuleRejection::ExplicitRule))
        ));
        assert_eq!(
            manager.workspace_for_window(&window_store, new_space, window),
            None
        );
        assert_eq!(window_store.workspace_for_window(window), Some(old_assignment));
    }

    #[test]
    fn test_active_workspace_switching() {
        let mut manager = WorkspaceStore::new();
        let space = SpaceId::new(1);
        let ws1_id = manager.create_workspace(space, Some("WS1".to_string())).unwrap();
        let ws2_id = manager.create_workspace(space, Some("WS2".to_string())).unwrap();

        assert!(manager.set_active_workspace(space, ws1_id));
        assert_eq!(manager.active_workspace(space), Some(ws1_id));

        assert!(manager.set_active_workspace(space, ws2_id));
        assert_eq!(manager.active_workspace(space), Some(ws2_id));
    }

    #[test]
    fn test_window_visibility() {
        let mut window_store = WindowStore::default();
        fn is_window_visible(
            wm: &WorkspaceStore,
            window_store: &WindowStore,
            window_id: WindowId,
            space: SpaceId,
        ) -> bool {
            let window_workspace = wm.workspace_for_window(window_store, space, window_id);
            let active_workspace = wm.active_workspace(space);

            match (window_workspace, active_workspace) {
                (Some(window_ws), Some(active_ws)) => window_ws == active_ws,
                _ => true,
            }
        }
        let mut manager = WorkspaceStore::new();
        let space = SpaceId::new(1);
        let ws1_id = manager.create_workspace(space, Some("WS1".to_string())).unwrap();
        let ws2_id = manager.create_workspace(space, Some("WS2".to_string())).unwrap();
        let window1 = WindowId::new(1, 1);
        let window2 = WindowId::new(1, 2);

        manager.set_active_workspace(space, ws1_id);
        manager.assign_window_to_workspace(&mut window_store, space, window1, ws1_id);
        manager.assign_window_to_workspace(&mut window_store, space, window2, ws2_id);

        assert!(is_window_visible(&manager, &window_store, window1, space));
        assert!(!is_window_visible(&manager, &window_store, window2, space));

        manager.set_active_workspace(space, ws2_id);
        assert!(!is_window_visible(&manager, &window_store, window1, space));
        assert!(is_window_visible(&manager, &window_store, window2, space));
    }

    #[test]
    fn default_workspace_setting_applied() {
        let mut settings = VirtualWorkspaceSettings::default();
        settings.default_workspace_count = 5;
        settings.default_workspace = 3;

        let mut manager = WorkspaceStore::new_with_config(&settings, &LayoutSettings::default());

        let space = SpaceId::new(42);
        let workspaces = manager.list_workspaces(space);
        let expected_ws = workspaces.get(settings.default_workspace).unwrap().0;

        assert_eq!(manager.active_workspace(space), Some(expected_ws));
    }

    #[test]
    fn legacy_catalog_preserves_custom_ordinal_order() {
        let settings = VirtualWorkspaceSettings {
            default_workspace_count: 3,
            workspace_names: vec!["A".into(), "B".into(), "C".into()],
            ..Default::default()
        };
        let mut store = WorkspaceStore::new_with_config(&settings, &LayoutSettings::default());
        let space = SpaceId::new(2);
        let ids = store.list_workspaces(space);
        let mut reversed = store.workspace_ids(space);
        reversed.reverse();
        let serialized = ron::ser::to_string(&store).unwrap();
        let current = format!("order:{}", ron::ser::to_string(&store.order).unwrap());
        let legacy = format!(
            "workspaces_by_space:{}",
            ron::ser::to_string(&HashMap::from_iter([(space, reversed.clone())])).unwrap()
        );
        let restored: WorkspaceStore =
            ron::from_str(&serialized.replace(&current, &legacy)).unwrap();
        assert_eq!(restored.workspace_ids(space), reversed);
        assert_eq!(restored.catalog().collect::<Vec<_>>(), reversed);
        assert_eq!(restored[ids[0].0].name, ids[0].1);
    }

    #[test]
    fn prevent_wrapping_updates_on_config_reload() {
        let window_store = WindowStore::default();
        let mut settings = VirtualWorkspaceSettings {
            default_workspace_count: 2,
            ..VirtualWorkspaceSettings::default()
        };
        let mut manager = WorkspaceStore::new_with_config(&settings, &LayoutSettings::default());
        let space = SpaceId::new(1);
        let workspaces = manager.list_workspaces(space).to_vec();

        assert_eq!(
            manager.step_workspace(&window_store, space, workspaces[1].0, None, Direction::Right),
            Some(workspaces[0].0)
        );

        settings.resize(2);
        settings.prevent_wrapping = true;
        let plan = manager.plan_settings(&settings).unwrap();
        manager.apply_settings(&settings, &LayoutSettings::default(), plan);
        assert_eq!(
            manager.step_workspace(&window_store, space, workspaces[1].0, None, Direction::Right),
            None
        );
    }

    #[test]
    fn app_rules() {
        let mut window_store = WindowStore::default();
        let space1 = SpaceId::new(1);
        let space2 = SpaceId::new(2);

        let mut settings = VirtualWorkspaceSettings::default();

        if settings.workspace_names.len() < 4 {
            while settings.workspace_names.len() < 4 {
                settings
                    .workspace_names
                    .push(format!("Workspace {}", settings.workspace_names.len() + 1));
            }
        }
        settings.workspace_names[1] = "coding".to_string();

        settings.app_rules = vec![
            // Floating by app_id
            AppWorkspaceRule {
                app_id: Some("com.example.test".into()),
                floating: Some(true),
                manage: Some(true),
                ..Default::default()
            },
            // Match by app_name -> workspace 1
            AppWorkspaceRule {
                workspace: Some(WorkspaceSelector::Index(1)),
                manage: Some(true),
                app_name: Some("Calendar".into()),
                ..Default::default()
            },
            // Title substring -> workspace 0
            AppWorkspaceRule {
                app_id: Some("com.example.foo".into()),
                workspace: Some(WorkspaceSelector::Index(0)),
                manage: Some(true),
                title_substring: Some("Preferences".into()),
                ..Default::default()
            },
            // Title regex -> workspace 2
            AppWorkspaceRule {
                app_id: Some("com.example.foo".into()),
                workspace: Some(WorkspaceSelector::Index(2)),
                manage: Some(true),
                title_regex: Some(r"Dialog\s+\d+".into()),
                ..Default::default()
            },
            // AX role + subrole floating
            AppWorkspaceRule {
                app_id: Some("com.example.special".into()),
                floating: Some(true),
                manage: Some(true),
                ax_role: Some("AXWindow".into()),
                ax_subrole: Some("AXDialog".into()),
                ..Default::default()
            },
            // Workspace by name
            AppWorkspaceRule {
                app_id: Some("com.example.name".into()),
                workspace: Some(WorkspaceSelector::Name("coding".into())),
                manage: Some(true),
                ..Default::default()
            },
            // A title-specific rule can replace an existing assignment.
            AppWorkspaceRule {
                app_id: Some("app.zen-browser.zen".into()),
                workspace: Some(WorkspaceSelector::Index(2)),
                manage: Some(true),
                ..Default::default()
            },
            AppWorkspaceRule {
                app_id: Some("app.zen-browser.zen".into()),
                workspace: Some(WorkspaceSelector::Index(3)),
                floating: Some(true),
                manage: Some(true),
                title_substring: Some("bitwarden".into()),
                ..Default::default()
            },
        ];

        let mut manager = WorkspaceStore::new_with_config(&settings, &LayoutSettings::default());

        // 1. Floating persistence via app_id (case-insensitive)
        let w_float = WindowId::new(10, 1);
        let assignment = assign(
            &mut manager,
            &mut window_store,
            w_float,
            space1,
            Some("COM.EXAMPLE.Test"),
            None,
            None,
            None,
            None,
        );
        assert_eq!(assignment.floating, Some(true));

        manager.remove_window(&mut window_store, w_float);

        // After removal, reassign should still float.
        let assignment_again = assign(
            &mut manager,
            &mut window_store,
            w_float,
            space1,
            Some("com.example.test"),
            None,
            None,
            None,
            None,
        );
        assert_eq!(assignment_again.floating, Some(true));

        // 2. Match by app_name
        let w_name = WindowId::new(20, 2);
        let ws_name = assign(
            &mut manager,
            &mut window_store,
            w_name,
            space1,
            None,
            Some("MyCalendarApp"),
            None,
            None,
            None,
        )
        .workspace_id;
        let coding_idx = 1; // Calendar rule points to workspace index 1
        let expected_ws_name = manager.list_workspaces(space1).get(coding_idx).unwrap().0;
        assert_eq!(ws_name, expected_ws_name);

        // 3. Title substring and regex for same app
        let w_pref = WindowId::new(30, 3);
        let w_dialog = WindowId::new(30, 4);
        let ws_pref = assign(
            &mut manager,
            &mut window_store,
            w_pref,
            space1,
            Some("com.example.foo"),
            None,
            Some("App Preferences"),
            None,
            None,
        )
        .workspace_id;
        let ws_dialog = assign(
            &mut manager,
            &mut window_store,
            w_dialog,
            space1,
            Some("com.example.foo"),
            None,
            Some("Dialog 42"),
            None,
            None,
        )
        .workspace_id;
        let expected_pref = manager.list_workspaces(space1).get(0).unwrap().0;
        let expected_dialog = manager.list_workspaces(space1).get(2).unwrap().0;
        assert_eq!(ws_pref, expected_pref);
        assert_eq!(ws_dialog, expected_dialog);

        // 4. AX role + subrole floating
        let w_ax = WindowId::new(40, 5);
        let ax_assignment = assign(
            &mut manager,
            &mut window_store,
            w_ax,
            space1,
            Some("com.example.special"),
            None,
            None,
            Some("AXWindow"),
            Some("AXDialog"),
        );
        assert_eq!(ax_assignment.floating, Some(true));

        // 5. Workspace name resolution
        let w_named = WindowId::new(50, 6);
        let ws_named = assign(
            &mut manager,
            &mut window_store,
            w_named,
            space1,
            Some("com.example.name"),
            None,
            None,
            None,
            None,
        )
        .workspace_id;
        let coding_ws =
            manager.list_workspaces(space1).iter().find(|(_, n)| n == "coding").unwrap().0;
        assert_eq!(ws_named, coding_ws);

        // 6. Reapplication updates both workspace and floating state.
        let w_bw2 = WindowId::new(80, 9);
        let bw2_initial_assignment = assign(
            &mut manager,
            &mut window_store,
            w_bw2,
            space2,
            Some("app.zen-browser.zen"),
            None,
            None,
            None,
            None,
        );
        assert_eq!(bw2_initial_assignment.floating, None);
        let bw2_updated_assignment = assign(
            &mut manager,
            &mut window_store,
            w_bw2,
            space2,
            Some("app.zen-browser.zen"),
            None,
            Some("Bitwarden Vault"),
            None,
            None,
        );
        let expected_initial = manager.list_workspaces(space2).get(2).unwrap().0; // workspace index 1
        let expected_updated = manager.list_workspaces(space2).get(3).unwrap().0;
        assert_eq!(bw2_initial_assignment.workspace_id, expected_initial);
        assert_eq!(bw2_updated_assignment.workspace_id, expected_updated);
        assert_eq!(bw2_updated_assignment.floating, Some(true));
    }

    #[test]
    fn hidden_position_uses_corner_anchor_while_hiding_offscreen() {
        let screen = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(100.0, 100.0));
        let frame = CGRect::new(CGPoint::new(20.0, 37.0), CGSize::new(30.0, 20.0));

        let (hidden, _) =
            HiddenWindowPlacement::calculate(screen, frame, HideCorner::BottomRight, &[]);

        assert_eq!(hidden.origin.y, screen.max().y - 1.0);
        assert_eq!(hidden.origin.x, screen.max().x - 1.0);
    }

    #[test]
    fn hidden_position_flips_sides_to_avoid_neighboring_monitor_overlap() {
        let primary = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(100.0, 100.0));
        let right_neighbor = CGRect::new(CGPoint::new(100.0, 0.0), CGSize::new(100.0, 100.0));
        let frame = CGRect::new(CGPoint::new(20.0, 25.0), CGSize::new(30.0, 20.0));

        let (hidden, _) =
            HiddenWindowPlacement::calculate(primary, frame, HideCorner::BottomRight, &[
                right_neighbor,
            ]);

        assert_eq!(hidden.origin.y, primary.max().y - 1.0);
        assert_eq!(hidden.origin.x, primary.origin.x - frame.size.width + 1.0);
    }
}
