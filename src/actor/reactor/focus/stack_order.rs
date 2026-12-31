use std::time::{Duration, Instant};

use super::{
    FOCUS_LIFETIME, FocusAuthority, FocusState, Reactor, Request, STACK_BUDGET, SpaceId, WindowId,
};
use crate::actor::reactor::Event;
use crate::common::collections::{HashMap, HashSet};
use crate::common::config::LayoutMode;
use crate::layout_engine::systems::{LayoutSystem, WindowQuery};
use crate::model::{VirtualWorkspaceId, WindowStore};
use crate::sys::app::pid_t;
use crate::sys::geometry::CGRectExt;
use crate::sys::window_server::{self, WindowServerId};

const MAX_STALLED_RAISES: usize = 2;
const ORDER_RECHECK_DELAYS: [Duration; 4] = [
    Duration::from_millis(16),
    Duration::from_millis(32),
    Duration::from_millis(64),
    Duration::from_millis(128),
];

pub(super) struct Sample {
    generation: u64,
    resample: bool,
}

pub(super) struct Query {
    space: SpaceId,
    focused: WindowId,
    members: Vec<WindowId>,
    focused_index: usize,
    sampled_reorder: bool,
    stalled: HashSet<WindowId>,
    recheck_at: Option<Instant>,
    rechecks: usize,
    blocker: Option<(WindowServerId, usize)>,
    attempted: HashSet<WindowId>,
    retried: bool,
    repair: Option<Repair>,
}

struct Repair {
    window: WindowId,
    authority: FocusAuthority,
}

impl Drop for Repair {
    fn drop(&mut self) { self.authority.revoke(); }
}

fn blocks_raise(
    windows: &WindowStore,
    id: WindowServerId,
    workspace: Option<VirtualWorkspaceId>,
) -> bool {
    let info = windows.get_window_server_info(id);
    if !windows.is_window_visible(id) || info.is_some_and(|info| info.layer != 0) {
        return false;
    }

    let Some(window) = windows.tracked_window_id(id) else {
        return info.is_some_and(|info| {
            info.pid != std::process::id() as pid_t
                && info.attributes.parent.is_none()
                && !info.attributes.ignores_events()
        });
    };

    windows
        .workspace_for_window(window)
        .is_none_or(|owner| Some(owner) == workspace)
        && windows
            .window(window)
            .is_some_and(|state| !state.info.is_minimized && !state.info.ignores_mouse_events)
}

impl FocusState {
    pub(in crate::actor::reactor) fn stack_space(&self) -> Option<SpaceId> {
        self.stack_query.as_ref().map(|query| query.space)
    }

    pub(in crate::actor::reactor) fn stack_blocked_by(&self, id: WindowServerId) -> bool {
        self.stack_query
            .as_ref()
            .and_then(|query| query.blocker)
            .is_some_and(|(window, _)| window == id)
    }

    pub(super) fn stack_order_deadline(&self) -> Option<Instant> {
        let query = self.stack_query.as_ref()?;

        query
            .repair
            .as_ref()
            .map(|repair| repair.authority.deadline)
            .or(query.recheck_at)
    }

    fn revoke_stack_raise(&mut self) {
        if let Some(repair) = self.stack_query.as_mut().and_then(|query| query.repair.take())
            && repair.authority.revoke()
        {
            self.remember(repair.window, repair.authority.deadline + FOCUS_LIFETIME, false);
        }
    }

    pub(in crate::actor::reactor) fn cancel_stack_order(&mut self) {
        self.revoke_stack_raise();
        self.stack_reordered |= self.stack_query.take().is_some();
    }

    pub(in crate::actor::reactor) fn retire_stack_raise(
        &mut self,
        generation: u64,
    ) -> Option<WindowId> {
        let query = self.stack_query.as_mut()?;
        let repair = query.repair.take_if(|repair| repair.authority.generation == generation)?;

        Some(repair.window)
    }

    pub(in crate::actor::reactor) fn stack_raise_skipped(&mut self, generation: u64) {
        if let Some(window) = self.retire_stack_raise(generation)
            && let Some(query) = &mut self.stack_query
        {
            query.attempted.remove(&window);
            self.stack_reordered = true;
        }
    }
}

impl Reactor {
    pub(in crate::actor::reactor) fn stack_click_on_focus(
        &self,
        target: Option<WindowServerId>,
        point: objc2_core_foundation::CGPoint,
    ) -> bool {
        let Some(focused) = self.main_window_tracker.window_server_focus() else {
            return false;
        };
        if self.focus.stack_query.is_none()
            && self.focus.pending().is_none_or(|intent| intent.window != focused)
        {
            return false;
        }
        if let Some(id) = target {
            return self.windows.tracked_window_id(id) == Some(focused);
        }

        self.focus.stack_query.as_ref().is_none_or(|query| query.blocker.is_none())
            && self.windows.window(focused).is_some_and(|w| w.frame_monotonic.contains(point))
    }

    pub(in crate::actor::reactor) fn note_stack_reorder(&mut self, id: WindowServerId) {
        let Some(query) = &mut self.focus.stack_query else {
            return;
        };
        let window = self.windows.tracked_window_id(id);
        if query.repair.as_ref().is_some_and(|repair| Some(repair.window) == window) {
            query.sampled_reorder = true;
            self.sample_stack_order();
        } else if window.is_some_and(|w| query.members.contains(&w)) {
            self.focus.stack_reordered = true;
        } else if self.stack_blocker_changed(id) {
            self.sample_stack_order();
        }
    }

    pub(in crate::actor::reactor) fn stack_blocker_changed(&mut self, id: WindowServerId) -> bool {
        let known = self.focus.stack_blocked_by(id);
        let Some(query) = &mut self.focus.stack_query else {
            return false;
        };
        if !known {
            if query.repair.is_none() && self.focus.stack_sample.is_none() {
                return false;
            }
            if self.windows.tracked_window_id(id).is_some_and(|w| query.members.contains(&w))
                || !blocks_raise(
                    &self.windows,
                    id,
                    self.windows.workspace_for_window(query.focused),
                )
            {
                return false;
            }
        }

        if let Some(repair) = &query.repair
            && repair.authority.revoke_queued()
        {
            query.attempted.remove(&repair.window);
            query.repair = None;
        }

        true
    }

    pub(in crate::actor::reactor) fn is_stack_reorder_sample(
        &self,
        window: WindowId,
        space: SpaceId,
    ) -> bool {
        self.focus.stack_query.as_ref().is_some_and(|q| {
            (self.focus.stack_reordered || q.sampled_reorder)
                && q.space == space
                && q.focused == window
        }) && self.main_window_tracker.native_focus_at(window, Some(space))
            && self.layout_manager.layout_engine.focused_window() == Some(window)
            && self.space_state.command_space == Some(space)
            && self.space_state.menu_bar_space.is_none_or(|menu| menu == space)
            && !self.window_needs_inventory(window)
    }

    pub(in crate::actor::reactor) fn confirm_stack_reorder(&mut self) {
        if let Some(query) = &mut self.focus.stack_query {
            query.sampled_reorder = false;
        }
        if self.focus.stack_reordered {
            self.sample_stack_order();
        }
    }

    pub(super) fn expire_stack_order(&mut self) {
        if let Some(query) = &mut self.focus.stack_query
            && let Some(repair) = &query.repair
        {
            query.stalled.insert(repair.window);
            if !query.retried && repair.authority.raise_acknowledged() {
                query.attempted.remove(&repair.window);
                query.retried = true;
            }
        }

        self.focus.revoke_stack_raise();
        self.sample_stack_order();
    }

    pub(in crate::actor::reactor) fn check_stack_order(&mut self) {
        let native_change = std::mem::take(&mut self.focus.check_stack_order);
        let Some(query) = self.stack_query() else {
            self.focus.cancel_stack_order();
            return;
        };

        if let Some(previous) = &self.focus.stack_query
            && previous.space == query.space
            && previous.focused == query.focused
            && previous.members == query.members
        {
            if !native_change
                && previous.blocker.is_none_or(|(id, _)| {
                    blocks_raise(
                        &self.windows,
                        id,
                        self.windows.workspace_for_window(query.focused),
                    )
                })
            {
                return;
            }
        } else {
            self.focus.revoke_stack_raise();
            self.focus.stack_query = Some(query);
        }

        self.sample_stack_order();
    }

    pub(in crate::actor::reactor) fn sample_stack_order(&mut self) {
        self.focus.stack_reordered = false;
        let Some(query) = &mut self.focus.stack_query else {
            return;
        };
        query.recheck_at = None;
        if let Some(sample) = &mut self.focus.stack_sample {
            sample.resample = true;
            return;
        }

        self.focus.generation += 1;
        let (generation, space) = (self.focus.generation, query.space);
        self.focus.stack_sample = Some(Sample { generation, resample: false });

        let sample = move || {
            let start = Instant::now();
            let order = window_server::space_window_order(space).unwrap_or_default();
            tracing::trace!(generation, elapsed = ?start.elapsed(), "Sampled stack order");

            Event::StackOrderSample(generation, order)
        };

        #[cfg(test)]
        match &self.channels.events_tx {
            Some(tx) => tx.send(sample()),
            None => self.handle_loop_event(sample()),
        }

        #[cfg(not(test))]
        {
            use dispatchr::qos::QoS;
            use dispatchr::time::Time;

            use crate::sys::dispatch::DispatchExt;

            if let Some(tx) = &self.channels.events_tx
                && let Some(queue) = dispatchr::queue::global(QoS::UserInitiated)
            {
                queue.after_f_s(Time::NOW, (tx.clone(), sample), |(tx, sample)| tx.send(sample()));
            } else {
                self.focus.stack_sample = None;
            }
        }
    }

    fn stack_query(&self) -> Option<Query> {
        if self.focus.pending().is_some()
            || self.focus.stacking.is_some()
            || self.refreshes_blocked()
            || self.is_mission_control_active()
            || self.is_in_drag()
            || self.config.settings.layout.stack.stack_offset <= 0.0
        {
            return None;
        }

        let focused = self.main_window_tracker.window_server_focus()?;
        let space = self.assigned_space_for_window_id(focused)?;
        if !self.is_space_active(space)
            || !self.main_window_tracker.native_focus_at(focused, Some(space))
        {
            return None;
        }

        let workspaces = self.layout_manager.layout_engine.workspaces();
        let (workspace, layout) = workspaces.active_layout_for_space(space)?;
        let workspace = &workspaces[workspace];
        let system = &workspace.layout_system;
        if workspace.layout_mode != LayoutMode::Stack
            || system.selected_window(layout) != Some(focused)
            || system.has_any_fullscreen_node(layout)
        {
            return None;
        }

        let mut members = system.windows(layout, WindowQuery::All);
        members.retain(|&window| system.window_participates(window));
        let index = members.iter().position(|&id| id == focused)?;
        let left = members[..index].iter().skip(1).any(|w| w.pid != focused.pid);
        let right = members[index + 1..].iter().rev().skip(1).any(|w| w.pid != focused.pid);
        if !left && !right {
            return None;
        }

        Some(Query::new(space, index, members))
    }

    pub(in crate::actor::reactor) fn apply_stack_order(
        &mut self,
        generation: u64,
        order: Vec<u32>,
    ) {
        let Some(sample) = self.focus.stack_sample.take_if(|s| s.generation == generation) else {
            return;
        };
        if self.refreshes_blocked() || self.is_mission_control_active() || self.is_in_drag() {
            self.focus.cancel_stack_order();
            return;
        }
        let Some(query) = &mut self.focus.stack_query else {
            return;
        };
        if sample.resample {
            self.sample_stack_order();
            return;
        }

        let mut ranks = HashMap::default();
        ranks.reserve(query.members.len());
        if !order.is_empty() {
            query.blocker = None;
        }
        let workspace = self.windows.workspace_for_window(query.focused);
        for (rank, id) in order.into_iter().enumerate() {
            let id = WindowServerId::new(id);
            if let Some(window) = self.windows.tracked_window_id(id)
                && query.members.contains(&window)
            {
                ranks.insert(window, rank);
                if ranks.len() == query.members.len() {
                    break;
                }
            } else if query.blocker.is_none() && blocks_raise(&self.windows, id, workspace) {
                query.blocker = Some((id, rank));
            }
        }

        let still_covered = |window: &WindowId| {
            let Some(&rank) = ranks.get(window) else {
                return true;
            };
            let Some(index) = query.members.iter().position(|w| w == window) else {
                return false;
            };
            let outer = if index < query.focused_index {
                &query.members[..index]
            } else {
                &query.members[index + 1..]
            };

            outer.iter().any(|w| ranks.get(w).is_none_or(|&r| r < rank))
        };
        query.stalled.retain(still_covered);
        if query.repair.as_ref().is_some_and(|repair| still_covered(&repair.window)) {
            return;
        }

        loop {
            let step = query.next_step(&ranks);
            tracing::trace!(generation, ?step, focused = ?query.focused, rechecks = query.rechecks, retried = query.retried, "Evaluated stack order");
            if step != Step::Wait {
                query.rechecks = 0;
                query.repair = None;
            }

            let window = match step {
                Step::Wait => {
                    if query.repair.is_none()
                        && let Some(&delay) = ORDER_RECHECK_DELAYS.get(query.rechecks)
                    {
                        query.recheck_at = Some(Instant::now() + delay);
                        query.rechecks += 1;
                    }
                    return;
                }
                Step::Settled => {
                    query.attempted.clear();
                    query.stalled.clear();
                    query.retried = false;
                    return;
                }
                Step::Raise(window) => window,
                Step::Blocked => {
                    query.attempted.retain(still_covered);
                    return;
                }
            };

            if query.stalled.len() >= MAX_STALLED_RAISES {
                return;
            }
            query.attempted.insert(window);
            let Some(app) = self.apps.get(&window.pid) else {
                continue;
            };
            let authority = FocusAuthority::new(generation, Instant::now() + STACK_BUDGET);
            let request = Request::RaiseBehind {
                window,
                focused: query.focused,
                space: query.space,
                authority: authority.clone(),
            };
            if app.handle.send(request).is_ok() {
                query.repair = Some(Repair { window, authority });
                return;
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Step {
    Wait,
    Settled,
    Blocked,
    Raise(WindowId),
}

impl Query {
    fn new(space: SpaceId, focused_index: usize, members: Vec<WindowId>) -> Self {
        Self {
            space,
            focused: members[focused_index],
            members,
            focused_index,
            sampled_reorder: false,
            stalled: HashSet::default(),
            recheck_at: None,
            rechecks: 0,
            blocker: None,
            attempted: HashSet::default(),
            retried: false,
            repair: None,
        }
    }

    fn next_step(&self, ranks: &HashMap<WindowId, usize>) -> Step {
        let Some(&front) = ranks.get(&self.focused) else {
            return Step::Wait;
        };
        if self.members.iter().any(|id| ranks.get(id).is_some_and(|&rank| rank < front)) {
            return Step::Wait;
        }

        let index = self.focused_index;
        let left = self.first_covered(self.members[..index].iter().copied(), ranks);
        let right = self.first_covered(self.members[index + 1..].iter().rev().copied(), ranks);
        match (left, right) {
            (Step::Raise(window), _) | (_, Step::Raise(window)) => Step::Raise(window),
            (Step::Settled, Step::Settled) => Step::Settled,
            _ => Step::Blocked,
        }
    }

    fn first_covered(
        &self,
        outer_to_inner: impl Iterator<Item = WindowId>,
        ranks: &HashMap<WindowId, usize>,
    ) -> Step {
        let mut frontmost = usize::MAX;
        let mut step = Step::Settled;
        for window in outer_to_inner {
            let Some(&rank) = ranks.get(&window) else {
                if step == Step::Settled {
                    step = Step::Blocked;
                }
                continue;
            };
            let covered = rank > frontmost;

            if window.pid == self.focused.pid
                || self.attempted.contains(&window)
                || self.blocker.is_some_and(|(_, above)| above < rank)
            {
                if let Step::Raise(candidate) = step
                    && ranks[&candidate] < rank
                {
                    continue;
                }
                if covered || step != Step::Settled {
                    step = Step::Blocked;
                }
            } else if covered && !matches!(step, Step::Raise(_)) {
                step = Step::Raise(window);
            }

            frontmost = frontmost.min(rank);
        }

        step
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ranks(order: &[WindowId]) -> HashMap<WindowId, usize> {
        order.iter().enumerate().map(|(i, &id)| (id, i)).collect()
    }

    fn next_raise(
        members: &[WindowId],
        focused: WindowId,
        ranks: &HashMap<WindowId, usize>,
    ) -> Option<WindowId> {
        let index = members.iter().position(|&id| id == focused).unwrap();
        let query = Query::new(SpaceId::new(1), index, members.to_vec());
        match query.next_step(ranks) {
            Step::Raise(window) => Some(window),
            _ => None,
        }
    }

    #[test]
    fn repairs_each_side_without_raising_a_sibling_of_the_key_window() {
        let [a, b, c, d, e] = [1, 2, 3, 4, 5].map(|pid| WindowId::new(pid, 1));
        let stack = [a, b, c, d, e];
        assert_eq!(next_raise(&stack, c, &ranks(&[c, b, d, e, a])), None);
        assert_eq!(next_raise(&stack, c, &ranks(&[a, c, b, e, d])), None);
        assert_eq!(next_raise(&stack, c, &ranks(&[c, a, b, d])), Some(b));
        assert_eq!(next_raise(&stack, c, &ranks(&[c, a, d])), None);
        assert_eq!(next_raise(&stack, e, &ranks(&[e, a, b, d])), Some(b));

        let sibling = WindowId::new(c.pid, 2);
        let stack = [a, sibling, c, d, e];
        assert_eq!(next_raise(&stack, c, &ranks(&[c, a, sibling, e, d])), Some(d));
        assert_eq!(next_raise(&stack, c, &ranks(&[c, d, a, sibling, e])), None);
        assert_eq!(
            next_raise(&[a, sibling, b, d, c], c, &ranks(&[c, a, b, sibling, d])),
            Some(b)
        );
    }

    #[test]
    fn a_protected_inner_window_only_vetoes_raises_that_cross_it() {
        let [a, b, d, e] = [1, 2, 4, 5].map(|pid| WindowId::new(pid, 1));
        let sibling = WindowId::new(e.pid, 2);
        let members = [a, b, sibling, d, e];
        assert_eq!(next_raise(&members, e, &ranks(&[e, a, b, sibling, d])), Some(b));
        assert_eq!(next_raise(&members, e, &ranks(&[e, sibling, a, b, d])), Some(d));
        assert_eq!(
            next_raise(&[a, b, d, sibling, e], e, &ranks(&[e, sibling, a, b])),
            None
        );

        let mut query = Query::new(SpaceId::new(1), 3, vec![a, b, d, e]);
        query.blocker = Some((WindowServerId::new(88), 3));
        let order = ranks(&[e, a, b, sibling, d]);
        assert_eq!(query.next_step(&order), Step::Raise(b));
    }

    #[test]
    fn focus_jumps_raise_only_the_skipped_windows_in_order() {
        let stack = [1, 2, 3, 4, 5, 6].map(|pid| WindowId::new(pid, 1));
        for from in 0..stack.len() {
            for (to, &focus) in stack.iter().enumerate() {
                let mut order = stack;
                order.sort_by_key(|w| w.pid.abs_diff(stack[from].pid));
                let at = order.iter().position(|&w| w == focus).unwrap();
                order[..=at].rotate_right(1);

                for step in 1..from.abs_diff(to) {
                    let expected = if from < to { from + step } else { from - step };
                    let raise = next_raise(&stack, focus, &ranks(&order));
                    assert_eq!(raise, Some(stack[expected]), "{from} -> {to}: {order:?}");

                    let at = order.iter().position(|&w| w == stack[expected]).unwrap();
                    order[1..=at].rotate_right(1);
                }

                assert_eq!(next_raise(&stack, focus, &ranks(&order)), None);
            }
        }
    }
}
