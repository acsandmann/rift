//! Where Rift is published. `cgs::updates` does the rest.
use std::sync::LazyLock;

use cgs::updates::App;
pub use cgs::updates::{Operation, Progress, Release, Status, Updates};

use super::service::SERVICE;

pub const APP: App = App {
    name: "Rift",
    version: env!("CARGO_PKG_VERSION"),
    repository: "acsandmann/rift",
    archive: "rift-app-universal-macos-{version}.tar.gz",
    formula: "acsandmann/tap/rift",
    executable: "Rift.app/Contents/MacOS/rift",
    service: SERVICE,
    restart: &["service", "restart"],
};

/// Forced at launch, while it still finds the version that is running.
pub static UPDATES: LazyLock<Updates> = LazyLock::new(|| Updates::new(APP));
