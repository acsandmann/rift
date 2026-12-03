use objc2_core_foundation::CGRect;

pub use crate::model::tx_store::TransactionId;
use crate::model::tx_store::WindowTxStore;
use crate::sys::window_server::WindowServerId;

/// Compatibility adapter for direct Rust callers. Reactor uses `WindowTxStore` directly.
#[derive(Debug)]
pub struct TransactionManager {
    pub store: WindowTxStore,
}

impl TransactionManager {
    pub fn new(store: WindowTxStore) -> Self { Self { store } }

    /// Stores a transaction ID for a window with its target frame.
    pub fn store_txid(&self, wsid: WindowServerId, txid: TransactionId, target: CGRect) {
        self.store.insert(wsid, txid, target);
    }

    /// Removes the transaction ID entry for a window.
    pub fn remove_for_window(&self, wsid: WindowServerId) { self.store.remove(&wsid); }

    /// Clears the pending target for a window while preserving its last txid.
    pub fn clear_target_for_window(&self, wsid: WindowServerId) { self.store.clear_target(&wsid); }

    pub fn begin(&self, wsid: WindowServerId, target: CGRect) -> TransactionId {
        self.store.begin(wsid, Some(target))
    }

    pub fn invalidate_for_window(&self, wsid: WindowServerId) { self.store.begin(wsid, None); }

    /// Gets the target frame for a window's transaction, if it exists.
    pub fn get_target_frame(&self, wsid: WindowServerId) -> Option<CGRect> {
        self.store.get(&wsid)?.target()
    }
}
