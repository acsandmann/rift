pub use std::collections::{BTreeMap, BTreeSet, hash_map};
use std::num::NonZeroU32;
use std::ops::RangeInclusive;

// We don't need or want the random state of the default std collections.
// We also don't need cryptographic hashing, and these are faster.
pub use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

use crate::actor::app::WindowId;
use crate::sys::app::pid_t;

pub trait BTreeExt {
    fn remove_all_for_pid(&mut self, pid: pid_t) -> Self;
}

impl BTreeExt for BTreeSet<WindowId> {
    fn remove_all_for_pid(&mut self, pid: pid_t) -> Self {
        self.extract_if(window_ids_for_pid(pid), |_| true).collect()
    }
}

impl<V> BTreeExt for BTreeMap<WindowId, V> {
    fn remove_all_for_pid(&mut self, pid: pid_t) -> Self {
        self.extract_if(window_ids_for_pid(pid), |_, _| true).collect()
    }
}

fn window_ids_for_pid(pid: pid_t) -> RangeInclusive<WindowId> {
    // WindowId orders by PID first and then by its nonzero index.
    WindowId { pid, idx: NonZeroU32::MIN }..=WindowId { pid, idx: NonZeroU32::MAX }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_only_the_requested_pid_at_the_limits_of_window_id_ordering() {
        let first = WindowId {
            pid: pid_t::MIN,
            idx: NonZeroU32::MIN,
        };
        let adjacent = WindowId {
            pid: pid_t::MAX - 1,
            idx: NonZeroU32::MAX,
        };
        let last_app_first = WindowId {
            pid: pid_t::MAX,
            idx: NonZeroU32::MIN,
        };
        let last_app_last = WindowId {
            pid: pid_t::MAX,
            idx: NonZeroU32::MAX,
        };
        let entries = [
            (first, "first"),
            (adjacent, "adjacent"),
            (last_app_first, "one"),
            (last_app_last, "two"),
        ];
        let mut map = BTreeMap::from(entries);
        let mut set = entries.into_iter().map(|(id, _)| id).collect::<BTreeSet<_>>();

        assert_eq!(
            map.remove_all_for_pid(pid_t::MAX).into_iter().collect::<Vec<_>>(),
            entries[2..]
        );
        assert_eq!(
            set.remove_all_for_pid(pid_t::MAX).into_iter().collect::<Vec<_>>(),
            [last_app_first, last_app_last]
        );
        assert!(map.remove_all_for_pid(pid_t::MAX).is_empty());
        assert!(set.remove_all_for_pid(pid_t::MAX).is_empty());
        assert_eq!(map.remove_all_for_pid(pid_t::MIN), BTreeMap::from([entries[0]]));
        assert_eq!(set.remove_all_for_pid(pid_t::MIN), BTreeSet::from([first]));
        assert_eq!(map, BTreeMap::from([entries[1]]));
        assert_eq!(set, BTreeSet::from([adjacent]));
    }
}
