//! Native delivery arbitration only. Physical recognition belongs to multitouch.
//! Dock whole-sequence arbitration follows Loop's #1162 fix.
use std::time::{Duration, Instant};

use objc2_core_foundation::CFRetained;
use objc2_core_graphics::{CGEvent, CGEventField, CGEventTapLocation, CGEventType};

pub const CGS_EVENT_GESTURE: u32 = 29;
pub const CGS_EVENT_DOCK_CONTROL: u32 = 30;
pub const EVENT_MASK: u64 = (1 << 29) | (1 << 30) | (1 << 22);
// Private CGS fields, shared with Loop's CGEventField extensions.
const HID_TYPE: CGEventField = CGEventField(110);
const MOTION: CGEventField = CGEventField(123);
const VELOCITY: CGEventField = CGEventField(129);
const PHASE: CGEventField = CGEventField(132);
const MOMENTUM_END: i64 = objc2_core_graphics::CGMomentumScrollPhase::End.0 as i64;
const HOLD_LIMIT: Duration = Duration::from_millis(60);
const REPOST: i64 = 0x5249465447455354;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Owner {
    Undecided,
    Rift,
    #[default]
    System,
}
#[derive(Clone, Copy, Debug, Default)]
pub struct Ownership {
    pub session: u64,
    pub owner: Owner,
    pub consume: [bool; 2],
    pub touching: bool,
    pub armed: [bool; 2],
    /// Dock delivery is irrevocable once its begin has been forwarded.
    pub dock_owner: [Option<Owner>; 2],
}
impl Ownership {
    pub fn clear_stroke(&mut self) {
        let armed = self.armed;
        *self = Self { armed, ..Self::default() };
    }

    #[cfg(test)]
    pub fn claimed_vertical() -> Self {
        Self {
            session: 7,
            owner: Owner::Rift,
            consume: [false, true],
            touching: true,
            ..Self::default()
        }
    }
}
pub const HORIZONTAL: usize = 0;
pub const VERTICAL: usize = 1;
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Sequence {
    #[default]
    Passing,
    Holding,
    Provisional,
    Dropping,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decision {
    Forward,
    Drop,
    Hold,
    Replay,
    Cancel,
}
#[derive(Default)]
struct Arbitration {
    sequence: Sequence,
    session: u64,
    began: Option<Instant>,
    awaiting_touch: bool,
}
impl Arbitration {
    fn hold_expired(&self, now: Instant) -> bool {
        self.began.is_some_and(|t| now.duration_since(t) >= HOLD_LIMIT)
    }

    fn decide_dock(
        &mut self,
        phase: i64,
        owner: &mut Ownership,
        axis: usize,
        now: Instant,
    ) -> Decision {
        let consume = owner.consume[axis];
        let armed = owner.armed[axis];
        if phase == 1 {
            self.began = Some(now);
            self.session = owner.session;
            self.awaiting_touch = !owner.touching && armed;
            self.sequence = match (owner.touching, owner.owner) {
                (true, Owner::Rift) if consume => Sequence::Dropping,
                (true, Owner::Undecided) if consume => Sequence::Holding,
                (false, _) if armed => Sequence::Holding,
                _ => Sequence::Passing,
            };
        } else if self.awaiting_touch && owner.touching {
            self.session = owner.session;
            self.awaiting_touch = false;
        }
        let end = phase & 12 != 0;
        let current = owner.touching && owner.session == self.session;
        let yield_native = current && (owner.owner == Owner::System || !consume)
            || !owner.touching && (!armed || self.hold_expired(now));
        let decision = match self.sequence {
            Sequence::Holding if yield_native => {
                self.sequence = Sequence::Passing;
                Decision::Replay
            }
            Sequence::Holding if end || current && owner.owner == Owner::Rift => {
                self.sequence = Sequence::Dropping;
                Decision::Drop
            }
            Sequence::Holding => Decision::Hold,
            Sequence::Dropping => Decision::Drop,
            _ => Decision::Forward,
        };
        owner.dock_owner[axis] = match self.sequence {
            Sequence::Passing => Some(Owner::System),
            Sequence::Dropping => Some(Owner::Rift),
            _ => None,
        };
        if owner.dock_owner[axis] == Some(Owner::System)
            && consume
            && owner.touching
            && owner.owner != Owner::Rift
            && self.began.is_some()
        {
            owner.owner = Owner::System;
        }
        if end {
            self.sequence = Sequence::Passing;
            self.began = None;
            self.awaiting_touch = false;
            owner.dock_owner[axis] = None;
        }
        decision
    }

    fn decide(&mut self, phase: i64, owner: Ownership, consume: bool, now: Instant) -> Decision {
        if phase == 1 {
            self.session = owner.session;
            self.began = Some(now);
            let (sequence, decision) = match owner.owner {
                Owner::Rift if consume && owner.touching => (Sequence::Dropping, Decision::Drop),
                Owner::Undecided if consume && owner.touching => {
                    (Sequence::Holding, Decision::Hold)
                }
                _ => (Sequence::Passing, Decision::Forward),
            };
            self.sequence = sequence;
            return decision;
        }
        let owns = owner.session == self.session && consume && owner.owner == Owner::Rift;
        let decision = match self.sequence {
            // Native begin can precede physical acquisition. Late ownership
            // cancels delivery instead of leaving Dock with a partial stroke.
            Sequence::Passing if owner.touching && consume && owner.owner != Owner::System => {
                self.session = owner.session;
                self.sequence = Sequence::Provisional;
                if owner.owner == Owner::Rift {
                    self.sequence = Sequence::Dropping;
                    Decision::Cancel
                } else {
                    Decision::Forward
                }
            }
            Sequence::Dropping => Decision::Drop, // survives physical lift/momentum
            Sequence::Provisional if owns => {
                self.sequence = Sequence::Dropping;
                Decision::Cancel
            }
            Sequence::Passing | Sequence::Provisional => Decision::Forward,
            Sequence::Holding if owns => {
                self.sequence = Sequence::Dropping;
                Decision::Drop
            }
            Sequence::Holding => {
                if owner.session != self.session
                    || owner.owner == Owner::System
                    || !consume
                    || !owner.touching
                    || phase & 12 != 0
                    || self.hold_expired(now)
                {
                    self.sequence = Sequence::Provisional;
                    Decision::Replay
                } else {
                    Decision::Hold
                }
            }
        };
        if phase & 12 != 0 {
            self.sequence = Sequence::Passing;
            self.began = None;
        }
        decision
    }
}

#[derive(Default)]
struct NativeSequence {
    arbitration: Arbitration,
    held: Vec<CFRetained<CGEvent>>,
}
#[derive(Default)]
pub struct Filter {
    dock: [NativeSequence; 2],
    app: [NativeSequence; 2],
    scroll: NativeSequence,
    claimed_scroll: bool,
}

/// Dock and navigation swipes only; digitizer, zoom and rotate never enter the filter.
fn native_axis(ty: CGEventType, event: &CGEvent) -> Option<usize> {
    let field = |f| CGEvent::integer_value_field(Some(event), f);
    if !matches!(
        (ty.0, field(HID_TYPE)),
        (CGS_EVENT_GESTURE, 16 | 23) | (CGS_EVENT_DOCK_CONTROL, 23)
    ) {
        return None;
    }
    [1, 2].iter().position(|&motion| motion == field(MOTION))
}
fn scroll_phases(event: &CGEvent) -> (i64, i64) {
    let field = |f| CGEvent::integer_value_field(Some(event), f);
    (
        field(CGEventField::ScrollWheelEventScrollPhase),
        field(CGEventField::ScrollWheelEventMomentumPhase),
    )
}
impl Filter {
    /// Withholds the rest of the sequence even if the pointer leaves or Overview closes.
    /// Returns whether the event belongs to a claimed scroll.
    pub fn suppress(&mut self, ty: CGEventType, event: &CGEvent, owner: Ownership) -> bool {
        let (sequence, ended, claimed) = if ty == CGEventType::ScrollWheel {
            let (phase, momentum) = scroll_phases(event);
            if phase == 0 && momentum == 0 {
                return false;
            }
            let claimed = self.track_scroll(phase, momentum, owner);
            let ended = momentum == MOMENTUM_END || phase & 8 != 0;
            (&mut self.scroll, ended, claimed)
        } else if let Some(axis) = native_axis(ty, event) {
            let phase = CGEvent::integer_value_field(Some(event), PHASE);
            (self.native_sequence(ty, axis), phase & 12 != 0, false)
        } else {
            return false;
        };
        *sequence = NativeSequence::default();
        sequence.arbitration.session = if owner.touching { owner.session } else { 0 };
        if !ended {
            sequence.arbitration.sequence = Sequence::Dropping;
        }
        claimed
    }

    fn native_sequence(&mut self, ty: CGEventType, axis: usize) -> &mut NativeSequence {
        let dock = ty.0 == CGS_EVENT_DOCK_CONTROL;
        let sequences = if dock { &mut self.dock } else { &mut self.app };
        &mut sequences[axis]
    }

    fn track_scroll(&mut self, phase: i64, momentum: i64, owner: Ownership) -> bool {
        let owned = owner.owner == Owner::Rift;
        let same_session = owner.session != 0 && owner.session == self.scroll.arbitration.session;
        let claimed =
            owned && owner.touching || phase != 1 && (self.claimed_scroll || owned && same_session);
        self.claimed_scroll = claimed && momentum != MOMENTUM_END && phase & 8 == 0;
        claimed
    }

    /// No copies/allocations on the normal forward/drop path. Sequence state
    /// stays on the tap thread; only Ownership is read from the worker.
    pub fn forward<O: std::ops::DerefMut<Target = Ownership>>(
        &mut self,
        ty: CGEventType,
        event: &CGEvent,
        ownership: impl FnOnce() -> O,
        mut post: impl FnMut(&CGEvent),
    ) -> bool {
        let mut post = |held: &CGEvent| {
            CGEvent::set_integer_value_field(Some(held), CGEventField::EventSourceUserData, REPOST);
            post(held);
        };
        if CGEvent::integer_value_field(Some(event), CGEventField::EventSourceUserData) == REPOST {
            return true;
        }
        let dock = ty.0 == CGS_EVENT_DOCK_CONTROL;
        if dock {
            let pid =
                CGEvent::integer_value_field(Some(event), CGEventField::EventSourceUnixProcessID);
            if pid != 0 && pid != i64::from(std::process::id()) {
                return true;
            }
        }
        let (sequence, phase, decision) = if ty == CGEventType::ScrollWheel {
            let (phase, momentum) = scroll_phases(event);
            // Mouse wheels have neither phase. They must pass even while an
            // earlier owned trackpad sequence is waiting for momentum to end.
            if phase == 0 && momentum == 0 {
                return true;
            }
            if phase != 1
                && self.scroll.arbitration.began.is_none()
                && self.scroll.arbitration.sequence == Sequence::Passing
            {
                return true;
            }
            let owner = *ownership();
            self.track_scroll(phase, momentum, owner);
            // Scroll end precedes native momentum; retain ownership through it.
            let unclaimed = self.scroll.arbitration.sequence != Sequence::Dropping;
            let ended = phase & 4 != 0 && unclaimed && owner.owner != Owner::Rift;
            let phase = match phase {
                _ if ended || momentum == MOMENTUM_END => 4,
                _ if phase & 8 != 0 => 8,
                1 => 1,
                _ => 2,
            };
            let consume = owner.consume.contains(&true);
            let decision = self.scroll.arbitration.decide(phase, owner, consume, Instant::now());
            (&mut self.scroll, phase, decision)
        } else if let Some(axis) = native_axis(ty, event) {
            let sequence = self.native_sequence(ty, axis);
            let phase = CGEvent::integer_value_field(Some(event), PHASE);
            let mut owner = ownership();
            let decision = if dock {
                sequence.arbitration.decide_dock(phase, &mut owner, axis, Instant::now())
            } else {
                sequence.arbitration.decide(phase, *owner, owner.consume[axis], Instant::now())
            };
            (sequence, phase, decision)
        } else {
            return true;
        };
        if phase == 1 {
            for held in sequence.held.drain(..) {
                // A new Dock begin abandons an unfinished held sequence.
                if !dock {
                    post(&held);
                }
            }
        }
        match decision {
            Decision::Forward => true,
            Decision::Drop => {
                sequence.held.clear();
                false
            }
            Decision::Hold => {
                if let Some(copy) = CGEvent::new_copy(Some(event)) {
                    sequence.held.push(copy);
                } else {
                    // Never replay a suffix if its begin could not be copied.
                    sequence.held.clear();
                    sequence.arbitration.sequence = Sequence::Dropping;
                }
                false
            }
            Decision::Replay => {
                for held in sequence.held.drain(..) {
                    post(&held);
                }
                true
            }
            Decision::Cancel => {
                if let Some(cancel) = cancelled_event(event, ty) {
                    post(&cancel);
                }
                false
            }
        }
    }

    pub fn hold_deadline(&self) -> Option<Instant> {
        // Dock replay needs the current tap proxy; it resolves on the next
        // event rather than posting an unfinished begin outside a callback.
        self.app
            .iter()
            .chain([&self.scroll])
            .filter(|s| s.arbitration.sequence == Sequence::Holding)
            .filter_map(|s| s.arbitration.began.map(|t| t + HOLD_LIMIT))
            .min()
    }

    pub fn release_expired(&mut self, owner: Ownership) {
        let now = Instant::now();
        let scroll = (&mut self.scroll, owner.consume.contains(&true));
        for (s, consume) in self.app.iter_mut().zip(owner.consume).chain([scroll]) {
            if s.arbitration.sequence == Sequence::Holding && s.arbitration.hold_expired(now) {
                if owner.session == s.arbitration.session && owner.owner == Owner::Rift && consume {
                    s.held.clear();
                    s.arbitration.sequence = Sequence::Dropping;
                    continue;
                }
                for held in s.held.drain(..) {
                    repost(&held);
                }
                // Bound native latency without putting a deadline on physical
                // intent. A later horizontal claim cancels native delivery.
                s.arbitration.sequence = Sequence::Provisional;
            }
        }
    }

    pub fn reset(&mut self) {
        for dock in &mut self.dock {
            dock.held.clear();
            dock.arbitration.began = None;
            if dock.arbitration.sequence == Sequence::Holding {
                dock.arbitration.sequence = Sequence::Dropping;
            }
        }
        // A held begin has never reached the system. Releasing it on reset
        // preserves native delivery; subsequent events pass normally.
        for sequence in self.app.iter_mut().chain([&mut self.scroll]) {
            if sequence.arbitration.sequence == Sequence::Dropping {
                continue;
            }
            for held in sequence.held.drain(..) {
                repost(&held);
            }
            *sequence = NativeSequence::default();
        }
    }
}
fn cancelled_event(event: &CGEvent, ty: CGEventType) -> Option<CFRetained<CGEvent>> {
    let cancel = CGEvent::new_copy(Some(event))?;
    let set = |field, value| CGEvent::set_integer_value_field(Some(&cancel), field, value);
    set(PHASE, 8);
    CGEvent::set_double_value_field(Some(&cancel), VELOCITY, 0.0);
    if ty == CGEventType::ScrollWheel {
        set(CGEventField::ScrollWheelEventScrollPhase, 8);
        set(CGEventField::ScrollWheelEventMomentumPhase, 0);
    }
    Some(cancel)
}
fn repost(event: &CGEvent) {
    CGEvent::set_integer_value_field(Some(event), CGEventField::EventSourceUserData, REPOST);
    CGEvent::post(CGEventTapLocation::SessionEventTap, Some(event));
}

#[cfg(test)]
mod tests {
    use objc2_core_graphics::{CGEventSource, CGEventSourceStateID};

    use super::*;

    fn test_event_source() -> CFRetained<CGEventSource> {
        CGEventSource::new(CGEventSourceStateID::Private).unwrap()
    }
    fn dock_event(ty: CGEventType, phase: i64) -> CFRetained<CGEvent> {
        let event = CGEvent::new(Some(&test_event_source())).unwrap();
        for (field, value) in [
            (CGEventField(55), ty.0 as i64),
            (HID_TYPE, 23),
            (MOTION, 2),
            (PHASE, phase),
            (CGEventField::EventSourceUnixProcessID, 0),
        ] {
            CGEvent::set_integer_value_field(Some(&event), field, value);
        }
        event
    }
    fn scroll_event(phase: i64, momentum: i64) -> CFRetained<CGEvent> {
        let event = CGEvent::new_scroll_wheel_event2(
            Some(&test_event_source()),
            objc2_core_graphics::CGScrollEventUnit::Pixel,
            2,
            1,
            1,
            0,
        )
        .unwrap();
        for (field, value) in [
            (CGEventField::ScrollWheelEventScrollPhase, phase),
            (CGEventField::ScrollWheelEventMomentumPhase, momentum),
        ] {
            CGEvent::set_integer_value_field(Some(&event), field, value);
        }
        event
    }
    #[test]
    fn ownership_transitions_preserve_native_sequences() {
        use Decision::*;
        use Owner::*;
        let now = Instant::now();
        let mut a = Arbitration::default();
        for (phase, session, owner, touching, consume, ms, expected) in [
            (1, 7, Undecided, true, true, 0, Hold),
            (2, 7, Rift, true, true, 0, Drop),
            (4, 7, Rift, false, true, 0, Drop),
            (1, 0, System, false, true, 0, Forward),
            (2, 8, Undecided, true, true, 0, Forward),
            (2, 8, Rift, true, true, 0, Cancel),
            (8, 8, Rift, true, true, 0, Drop),
            (1, 8, Undecided, true, true, 0, Hold),
            (2, 8, System, true, true, 0, Replay),
            (4, 8, System, true, true, 0, Forward),
            (1, 8, Undecided, true, true, 0, Hold),
            (2, 8, Undecided, true, true, 61, Replay),
            (1, 8, Rift, true, false, 0, Forward),
            (2, 8, Rift, true, false, 0, Forward),
        ] {
            let o = Ownership {
                session,
                owner,
                touching,
                ..Default::default()
            };
            let decision = a.decide(phase, o, consume, now + Duration::from_millis(ms));
            assert_eq!(decision, expected, "{phase} {o:?}");
        }
    }
    #[test]
    fn dock_arbitrates_pending_contacts_and_both_axes() {
        use Decision::*;
        use Owner::*;
        let now = Instant::now();
        let mut a = Arbitration::default();
        let mut o = Ownership {
            armed: [true, false],
            ..Default::default()
        };
        for (axis, phase, ms, owner, session, expected, awaiting) in [
            (VERTICAL, 1, 0, Rift, 0, Forward, false),
            (VERTICAL, 4, 0, Rift, 0, Forward, false),
            (HORIZONTAL, 1, 0, Rift, 0, Hold, true),
            (HORIZONTAL, 4, 0, Rift, 0, Drop, false),
            (HORIZONTAL, 1, 0, Rift, 0, Hold, true),
            (HORIZONTAL, 2, 60, Rift, 0, Replay, true),
            (HORIZONTAL, 1, 0, Rift, 0, Hold, true),
            (HORIZONTAL, 2, 100, Undecided, 42, Hold, false),
            (HORIZONTAL, 4, 110, System, 42, Replay, false),
            (HORIZONTAL, 1, 0, Undecided, 42, Hold, false),
            (HORIZONTAL, 4, 0, Undecided, 42, Drop, false),
            (HORIZONTAL, 1, 0, Rift, 42, Drop, false),
            (VERTICAL, 1, 0, Undecided, 42, Hold, false),
            (VERTICAL, 4, 0, Undecided, 42, Drop, false),
            (VERTICAL, 1, 0, Rift, 42, Drop, false),
        ] {
            o.touching = session != 0;
            o.consume = [o.touching, true];
            (o.owner, o.session) = (owner, session);
            let decision = a.decide_dock(phase, &mut o, axis, now + Duration::from_millis(ms));
            assert_eq!(
                (decision, a.awaiting_touch, a.session),
                (expected, awaiting, session)
            );
        }
        assert_eq!((o.owner, o.dock_owner), (Rift, [Some(Rift); 2]));
    }
    #[test]
    fn vertical_replay_and_suppression_across_reset() {
        use Owner::*;
        let dock = CGEventType(CGS_EVENT_DOCK_CONTROL);
        let mut filter = Filter::default();
        let mut replay = vec![];
        for (phase, owner, vertical, forwarded) in [
            (1, Undecided, false, true),
            (4, Undecided, false, true),
            (1, Undecided, true, false),
            (2, Undecided, true, false),
            (2, System, true, true),
            (4, System, false, true),
            (1, Undecided, true, false),
            (2, Rift, true, false),
            (4, System, false, false),
        ] {
            let mut o = Ownership {
                owner,
                touching: true,
                consume: [true, vertical],
                ..Default::default()
            };
            let post = |e: &CGEvent| replay.push(CGEvent::integer_value_field(Some(e), PHASE));
            let event = dock_event(dock, phase);
            assert_eq!(filter.forward(dock, &event, || &mut o, post), forwarded);
        }
        assert_eq!(replay, [1, 2]);
        for ty in [dock, CGEventType(CGS_EVENT_GESTURE)] {
            let mut o = Ownership::default();
            filter.suppress(ty, &dock_event(ty, 1), o);
            filter.reset();
            for (phase, forwarded) in [(2, false), (4, false), (1, true)] {
                let event = dock_event(ty, phase);
                assert_eq!(filter.forward(ty, &event, || &mut o, |_| panic!()), forwarded);
            }
        }
    }
    #[test]
    fn unrelated_and_reposted_events_pass() {
        let event = dock_event(CGEventType(30), 1);
        let mut f = Filter::default();
        let mut o = Ownership::claimed_vertical();
        let other_process = i64::from(std::process::id()) + 1;
        for (ty, field, value, forwarded) in [
            (29, HID_TYPE, 11, true),
            (30, HID_TYPE, 23, false),
            (30, CGEventField::EventSourceUnixProcessID, other_process, true),
            (30, CGEventField::EventSourceUnixProcessID, 0, false),
            (30, CGEventField::EventSourceUserData, REPOST, true),
        ] {
            CGEvent::set_integer_value_field(Some(&event), field, value);
            assert_eq!(f.forward(CGEventType(ty), &event, || &mut o, |_| {}), forwarded);
        }
    }
    #[test]
    fn cancellation_clears_native_velocity_and_scroll_momentum() {
        let event = dock_event(CGEventType(30), 2);
        CGEvent::set_double_value_field(Some(&event), VELOCITY, 42.0);
        let cancel = cancelled_event(&event, CGEventType(CGS_EVENT_DOCK_CONTROL)).unwrap();
        for (event, phase, velocity) in [(cancel, 8, 0.0), (event, 2, 42.0)] {
            assert_eq!(CGEvent::integer_value_field(Some(&event), PHASE), phase);
            assert_eq!(CGEvent::double_value_field(Some(&event), VELOCITY), velocity);
        }
        let cancel = cancelled_event(&scroll_event(2, 1), CGEventType::ScrollWheel).unwrap();
        assert_eq!(scroll_phases(&cancel), (8, 0));
    }
    #[test]
    fn claimed_trackpad_sequence_does_not_swallow_a_mouse_wheel_after_lift() {
        let ty = CGEventType::ScrollWheel;
        let mut filter = Filter::default();
        for overview in [false, true] {
            let mut owner = Ownership::claimed_vertical();
            for (phase, momentum, inside) in [
                (1, 0, false),
                (2, 0, true),
                (4, 0, true),
                (0, 0, false),
                (0, 1, false),
                (0, 2, true),
                (0, 3, false),
            ] {
                let event = scroll_event(phase, momentum);
                if overview && inside {
                    assert!(filter.suppress(ty, &event, owner));
                } else {
                    let forwarded = filter.forward(ty, &event, || &mut owner, |_| panic!());
                    assert_eq!(forwarded, (phase, momentum) == (0, 0));
                }
                // Only the begin overlaps the claim; the rest outlives the touch.
                owner = Ownership::default();
            }
            assert_eq!(filter.scroll.arbitration.sequence, Sequence::Passing);
            assert!(!filter.claimed_scroll);
        }
    }
}
