use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use dashmap::DashMap;
use objc2_core_foundation::CGRect;
use serde::{Deserialize, Serialize};

use crate::sys::geometry::SameAs;
use crate::sys::window_server::WindowServerId;

/// A per-window counter that tracks the last time the reactor sent a request to
/// change the window frame.
#[derive(Default, Debug, Copy, Clone, PartialEq, Serialize, Deserialize)]
pub struct TransactionId(u32);

impl TransactionId {
    pub(crate) fn new(id: u32) -> Self { Self(id) }
}

#[derive(Clone, Copy, Debug, Default)]
enum FrameWrite {
    #[default]
    Idle,
    Pending(CGRect, bool),
    InteractiveResize(CGRect),
    Failed,
    Settled {
        target: CGRect,
        observed: CGRect,
    },
}

#[derive(Clone, Copy, Debug, Default)]
pub struct TxRecord {
    pub txid: TransactionId,
    write: FrameWrite,
}

impl TxRecord {
    pub fn target(self) -> Option<CGRect> {
        match self.write {
            FrameWrite::Pending(frame, _) | FrameWrite::InteractiveResize(frame) => Some(frame),
            _ => None,
        }
    }

    pub fn covers(self, desired: CGRect, current: CGRect) -> bool {
        match self.write {
            FrameWrite::Idle => current.same_as(desired),
            FrameWrite::Pending(target, _) => target.same_as(desired),
            FrameWrite::InteractiveResize(_) | FrameWrite::Failed => false,
            FrameWrite::Settled { target, observed } => {
                target.same_as(desired) && observed.same_as(current)
            }
        }
    }

    pub fn covers_size(
        self,
        desired: objc2_core_foundation::CGSize,
        current: objc2_core_foundation::CGSize,
    ) -> bool {
        match self.write {
            FrameWrite::Idle => current.same_as(desired),
            FrameWrite::Pending(target, pos_only) => pos_only && target.size.same_as(desired),
            FrameWrite::InteractiveResize(_) | FrameWrite::Failed => false,
            FrameWrite::Settled { target, observed } => {
                target.size.same_as(desired) && observed.size.same_as(current)
            }
        }
    }

    pub fn needs_full_retry(self) -> bool { matches!(self.write, FrameWrite::Failed) }

    pub fn is_interactive_resize(self) -> bool {
        matches!(self.write, FrameWrite::InteractiveResize(_))
    }

    pub fn refused(self, desired: CGRect, current: CGRect) -> bool {
        matches!(self.write, FrameWrite::Settled { target, observed }
            if !target.same_as(observed) && self.covers(desired, current))
    }
}

#[derive(Debug, Default)]
struct Transactions {
    records: DashMap<WindowServerId, TxRecord>,
    sequence: AtomicU32,
}

/// Shared frame-write state. A batch may share an ID across windows.
#[derive(Clone, Default, Debug)]
pub struct WindowTxStore(Arc<Transactions>);

impl WindowTxStore {
    pub fn new() -> Self { Self::default() }

    pub fn next_id(&self) -> TransactionId {
        // Zero is reserved for writes to windows with no server identity.
        let id = self.0.sequence.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        TransactionId::new(if id == 0 {
            self.0.sequence.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
        } else {
            id
        })
    }

    pub fn begin(&self, id: WindowServerId, target: Option<CGRect>) -> TransactionId {
        self.begin_write(
            id,
            target.map_or(FrameWrite::Idle, |t| FrameWrite::Pending(t, false)),
        )
    }

    /// Drag samples have no AX readback and cannot satisfy a layout write.
    pub fn begin_interactive_resize(&self, id: WindowServerId, target: CGRect) -> TransactionId {
        self.begin_write(id, FrameWrite::InteractiveResize(target))
    }

    fn begin_write(&self, id: WindowServerId, write: FrameWrite) -> TransactionId {
        let mut record = self.0.records.entry(id).or_default();
        let txid = self.next_id();
        *record = TxRecord { txid, write };
        txid
    }

    pub fn insert(&self, id: WindowServerId, txid: TransactionId, target: CGRect) {
        self.0.records.insert(id, TxRecord {
            txid,
            write: FrameWrite::Pending(target, false),
        });
    }

    pub fn insert_position(&self, id: WindowServerId, txid: TransactionId, target: CGRect) {
        self.0.records.insert(id, TxRecord {
            txid,
            write: FrameWrite::Pending(target, true),
        });
    }

    pub fn get(&self, id: &WindowServerId) -> Option<TxRecord> {
        self.0.records.get(id).map(|entry| *entry)
    }

    pub fn remove(&self, id: &WindowServerId) { self.0.records.remove(id); }

    pub fn clear_target(&self, id: &WindowServerId) {
        if let Some(mut record) = self.0.records.get_mut(id)
            && !record.needs_full_retry()
        {
            record.write = FrameWrite::Idle;
        }
    }

    pub fn clear_target_if_current(&self, id: &WindowServerId, txid: TransactionId) {
        if let Some(mut record) = self.0.records.get_mut(id)
            && record.txid == txid
            && !record.needs_full_retry()
        {
            record.write = FrameWrite::Idle;
        }
    }

    pub fn fail(&self, id: WindowServerId, txid: TransactionId) {
        if let Some(mut record) = self.0.records.get_mut(&id)
            && record.txid == txid
        {
            record.write = FrameWrite::Failed;
        }
    }

    pub fn acknowledge(&self, id: WindowServerId, txid: TransactionId, observed: CGRect) {
        if let Some(mut record) = self.0.records.get_mut(&id)
            && record.txid == txid
            && let FrameWrite::Pending(target, _) | FrameWrite::Settled { target, .. } =
                record.write
        {
            record.write = FrameWrite::Settled { target, observed };
        }
    }
}

#[cfg(test)]
mod tests {
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};

    use super::*;

    #[test]
    fn clear_target_keeps_last_txid_and_fences_retired_presentations() {
        let store = WindowTxStore::new();
        let wsid = WindowServerId::new(1);
        let target = CGRect::new(CGPoint::new(10.0, 20.0), CGSize::new(30.0, 40.0));
        let txid = store.begin(wsid, Some(target));
        assert_eq!(txid, TransactionId::new(1));
        assert_eq!(store.get(&wsid).unwrap().target(), Some(target));

        store.clear_target(&wsid);

        let record = store.get(&wsid).expect("tx record should exist");
        assert_eq!(record.txid, txid);
        assert_eq!(record.target(), None);

        let newer = store.begin(wsid, Some(target));
        assert_eq!(newer, TransactionId::new(2));
        store.clear_target_if_current(&wsid, txid);
        assert_eq!(
            store.get(&wsid).unwrap().target(),
            Some(target),
            "late retirement must preserve the new target"
        );
        store.clear_target_if_current(&wsid, newer);
        let record = store.get(&wsid).unwrap();
        assert_eq!(record.target(), None);
        assert_eq!(record.txid, newer);
    }

    #[test]
    fn beginning_without_target_retires_the_pending_frame() {
        let store = WindowTxStore::new();
        let wsid = WindowServerId::new(3);
        let target = CGRect::new(CGPoint::new(5.0, 6.0), CGSize::new(7.0, 8.0));
        let previous = store.begin(wsid, Some(target));

        let fence = store.begin(wsid, None);

        let record = store.get(&wsid).expect("tx record should exist");
        assert_ne!(fence, previous);
        assert_eq!(record.txid, fence);
        assert_eq!(record.target(), None);
    }
}
