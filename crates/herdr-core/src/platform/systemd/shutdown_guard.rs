use std::path::Path;

// The guard stays active across core upgrades. On shutdown, reversing the
// holder -> guard -> core start order saves the core before shells can exit.
pub(super) fn shutdown_guard(log: &Path) -> String {
    let hash = log
        .parent()
        .unwrap_or(log)
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf29ce484222325u64, |hash, byte| (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3));
    format!("hc-shutdown-{hash:016x}.service")
}
