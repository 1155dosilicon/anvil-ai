//! Automatic offline mode for Cargo.
//!
//! When crates.io cannot be reached, Cargo is run with `CARGO_NET_OFFLINE=true` so it
//! resolves from the offline crates cache that `anvil install` merged into
//! `CARGO_HOME` instead of failing on the index update. The probe (DNS + TCP connect
//! to `index.crates.io:443`, at most ~2 s) is cached for a minute in
//! `ANVIL_HOME\cache\net-status` so builds do not pay for it on every call.
//!
//! `ANVIL_OFFLINE=1` forces offline mode, `ANVIL_OFFLINE=0` disables the detection,
//! and an explicit `CARGO_NET_OFFLINE` or `--offline` always wins.

use std::ffi::OsString;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anvil_core::InstallLayout;

pub const OFFLINE_OVERRIDE_ENV: &str = "ANVIL_OFFLINE";
const PROBE_HOST: &str = "index.crates.io:443";
const PROBE_TIMEOUT: Duration = Duration::from_millis(2000);
const CACHE_TTL_SECS: u64 = 60;

fn status_file(layout: &InstallLayout) -> PathBuf {
    layout.root().join("cache").join("net-status")
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `Some(online)` from a fresh cache entry (`online <unix-secs>` / `offline <unix-secs>`).
fn read_cached(path: &Path, now: u64) -> Option<bool> {
    let text = std::fs::read_to_string(path).ok()?;
    let (state, ts) = text.trim().split_once(' ')?;
    let ts: u64 = ts.parse().ok()?;
    if ts > now || now - ts > CACHE_TTL_SECS {
        return None;
    }
    match state {
        "online" => Some(true),
        "offline" => Some(false),
        _ => None,
    }
}

/// DNS + TCP connect to crates.io, bounded by [`PROBE_TIMEOUT`] even when DNS hangs.
///
/// Tries IPv4 addresses before IPv6 so IPv4-only networks with `AAAA` records do not
/// waste the probe budget on an unreachable IPv6 route.
pub fn probe_crates_io() -> bool {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + PROBE_TIMEOUT;
        let mut addrs: Vec<_> = PROBE_HOST.to_socket_addrs().map(Iterator::collect).unwrap_or_default();
        addrs.sort_by_key(|a| a.is_ipv6());
        let ok = addrs.into_iter().take(4).any(|addr| {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            !left.is_zero() && TcpStream::connect_timeout(&addr, left).is_ok()
        });
        let _ = tx.send(ok);
    });
    rx.recv_timeout(PROBE_TIMEOUT + Duration::from_millis(200))
        .unwrap_or(false)
}

/// Whether crates.io is reachable (cached probe).
pub fn crates_io_reachable(layout: &InstallLayout) -> bool {
    let path = status_file(layout);
    let now = now_secs();
    if let Some(cached) = read_cached(&path, now) {
        return cached;
    }
    let online = probe_crates_io();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&path, format!("{} {now}", if online { "online" } else { "offline" }));
    online
}

/// `CARGO_NET_OFFLINE=true` when Cargo should run offline, honouring explicit choices:
/// `--offline`/`--frozen` in `args`, a set `CARGO_NET_OFFLINE`, and [`OFFLINE_OVERRIDE_ENV`].
pub fn cargo_offline_env(layout: &InstallLayout, args: &[OsString]) -> Option<(String, OsString)> {
    if args.iter().any(|a| a == "--offline" || a == "--frozen") || std::env::var_os("CARGO_NET_OFFLINE").is_some() {
        return None;
    }
    // Invocations that never touch the network: no probe, no message.
    let first = args.first().and_then(|a| a.to_str()).unwrap_or("");
    if matches!(
        first,
        "" | "-V" | "--version" | "-vV" | "help" | "--help" | "-h" | "--list" | "fmt" | "locate-project"
    ) {
        return None;
    }
    let offline = match std::env::var(OFFLINE_OVERRIDE_ENV).ok().as_deref().map(str::trim) {
        Some("1" | "true" | "yes") => true,
        Some("0" | "false" | "no") => false,
        _ => !crates_io_reachable(layout),
    };
    offline.then(|| ("CARGO_NET_OFFLINE".to_string(), OsString::from("true")))
}

/// Cargo output that means "could not reach the registry" (retry offline).
pub fn is_network_failure(stderr: &str) -> bool {
    const NEEDLES: &[&str] = &[
        "Couldn't resolve host",
        "failed to query replaced source registry",
        "download of config.json failed",
        "failed to download from",
        "network failure seems to have happened",
        "spurious network error",
        "failed to connect to",
        "Could not resolve host",
        "SSL connect error",
        "Timeout was reached",
    ];
    NEEDLES.iter().any(|n| stderr.contains(n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_entries_expire_and_parse() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("net-status");
        assert_eq!(read_cached(&f, 100), None);
        std::fs::write(&f, "offline 100").unwrap();
        assert_eq!(read_cached(&f, 130), Some(false));
        assert_eq!(read_cached(&f, 100 + CACHE_TTL_SECS + 1), None);
        assert_eq!(
            read_cached(&f, 50),
            None,
            "future timestamp after clock rollback expires"
        );
        std::fs::write(&f, "online 100\n").unwrap();
        assert_eq!(read_cached(&f, 100), Some(true));
        std::fs::write(&f, "garbage").unwrap();
        assert_eq!(read_cached(&f, 100), None);
    }

    #[test]
    fn explicit_offline_flags_skip_detection() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = InstallLayout::new(tmp.path());
        let args = [OsString::from("build"), OsString::from("--offline")];
        assert_eq!(cargo_offline_env(&layout, &args), None);
        assert!(!status_file(&layout).exists(), "no probe when the caller chose");
    }

    #[test]
    fn cached_offline_status_turns_cargo_offline() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = InstallLayout::new(tmp.path());
        let f = status_file(&layout);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(&f, format!("offline {}", now_secs())).unwrap();
        if std::env::var_os("CARGO_NET_OFFLINE").is_none() && std::env::var_os(OFFLINE_OVERRIDE_ENV).is_none() {
            let env = cargo_offline_env(&layout, &[OsString::from("build")]);
            assert_eq!(env, Some(("CARGO_NET_OFFLINE".into(), OsString::from("true"))));
        }
        std::fs::write(&f, format!("online {}", now_secs())).unwrap();
        if std::env::var_os(OFFLINE_OVERRIDE_ENV).is_none() {
            assert_eq!(cargo_offline_env(&layout, &[OsString::from("build")]), None);
        }
    }

    #[test]
    fn recognizes_cargo_network_errors() {
        assert!(is_network_failure(
            "error: failed to get `serde` as a dependency\nCaused by:\n  download of config.json failed\n  [6] Couldn't resolve host name"
        ));
        assert!(!is_network_failure("error[E0308]: mismatched types"));
    }
}
