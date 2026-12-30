// SPDX-License-Identifier: GPL-2.0-only
//! Runtime marker for the custom LAN-sharing-only install.
//!
//! `installer/install.ps1 -LanSharingOnly` writes `lan-share-only` beside the
//! client and does not install any AirDrop radio, proxy driver, TAP adapter or
//! NekoDropService. In this mode the LAN sharing modules keep running on
//! Windows' own Wi-Fi driver; UI and workers that belong to AirDrop are omitted.

use std::path::Path;
use std::sync::OnceLock;

/// Name of the marker file in the installation directory.
pub const MARKER: &str = "lan-share-only";

/// True when `dir` is a LAN-sharing-only installation directory.
pub fn from_dir(dir: &Path) -> bool {
    dir.join(MARKER).is_file()
}

/// True when the running client was installed by the LAN-only setup.
pub fn active() -> bool {
    static ACTIVE: OnceLock<bool> = OnceLock::new();
    *ACTIVE.get_or_init(|| {
        std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(from_dir))
            .unwrap_or(false)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_is_read_from_the_install_directory() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!from_dir(dir.path()));
        std::fs::write(dir.path().join(MARKER), b"LAN sharing only").unwrap();
        assert!(from_dir(dir.path()));
    }
}
