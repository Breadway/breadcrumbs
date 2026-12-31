use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use crate::config::{Config, NetworkDef};
use crate::nm;
use crate::notify::{log, notify, Urgency};
use crate::status::internet_ok;
use crate::tailscale::{self, TsHealth};
use crate::util::boot_secs;

#[derive(Debug)]
pub enum Outcome {
    /// Connected to `ssid`; `note` carries any caveat (e.g. on bootstrap only).
    Connected {
        ssid: String,
        note: Option<String>,
    },
    /// Tailscale required but unhealthy; left on `ssid` (bootstrap if available).
    TailscaleError {
        ssid: Option<String>,
        health: TsHealth,
    },
    InvalidDns {
        ssid: String,
        error: String,
    },
    NoInterface,
    NoNetworks,
    UnknownProfile(String),
}

impl Outcome {
    pub fn ok(&self) -> bool {
        matches!(self, Outcome::Connected { .. })
    }
}

/// Resolve a profile's priority list to concrete network definitions.
///
/// Returns owned clones rather than borrows of `cfg`: small structs, and it
/// decouples the result's lifetime from `cfg` so callers (namely [`run`]) can
/// still mutate `cfg` (to clear a used password and persist it) while a
/// candidate from this list is being acted on.
fn resolve_candidates(cfg: &Config, p: &crate::config::Profile) -> Vec<NetworkDef> {
    let mut out: Vec<NetworkDef> = Vec::new();
    for ssid in &p.networks {
        if let Some(def) = cfg.network(ssid) {
            if !out.iter().any(|d| d.ssid == def.ssid) {
                out.push(def.clone());
            }
        }
    }
    if p.include_all_known {
        for def in &cfg.networks {
            if !out.iter().any(|d| d.ssid == def.ssid) {
                out.push(def.clone());
            }
        }
    }
    out
}

/// A network was just connected to using a local password, and NetworkManager
/// now durably holds that secret: either in a freshly created connection
/// profile (`AddAndActivateConnection2`) or an existing one whose secret we
/// just updated (`Update2`). Either way breadcrumbs no longer needs its own
/// plaintext copy: clear it in memory and persist immediately (through the
/// locked [`Config::update`], so a concurrent command's change is not
/// lost) so it doesn't sit on disk any longer than necessary. A no-op (no
/// save) if the network has no local password to begin with.
pub(crate) fn clear_password_if_used(cfg: &mut Config, ssid: &str) {
    let Some(def) = cfg.networks.iter_mut().find(|n| n.ssid == ssid) else {
        return;
    };
    if def.password.is_none() {
        return;
    }
    def.password = None;
    let res = Config::update(|disk| {
        if let Some(n) = disk.networks.iter_mut().find(|n| n.ssid == ssid) {
            n.password = None;
        }
        Ok(())
    });
    if let Err(e) = res {
        log(&format!(
            "failed to persist cleared password for {ssid}: {e}"
        ));
    }
}

/// Opt-in learning (`profiles.<name>.learn = true`): remember the SSIDs a
/// profile successfully connects to so `breadcrumbs detect` improves without
/// hand-editing. Bounded to keep the list sane; never touches an existing
/// marker.
fn learn_ssid(cfg: &mut Config, profile: &str, ssid: &str) {
    fn learn(p: &mut crate::config::Profile, ssid: &str) -> bool {
        if !p.learn || p.detect_ssids.len() >= 8 || p.detect_ssids.iter().any(|s| s == ssid) {
            return false;
        }
        p.detect_ssids.push(ssid.to_string());
        true
    }
    let Some(p) = cfg.profiles.get_mut(profile) else {
        return;
    };
    if !learn(p, ssid) {
        return;
    }
    let res = Config::update(|disk| {
        if let Some(p) = disk.profiles.get_mut(profile) {
            learn(p, ssid);
        }
        Ok(())
    });
    if let Err(e) = res {
        log(&format!(
            "failed to persist learned SSID {ssid} for {profile}: {e}"
        ));
    }
}

/// A listed network whose signal is below this (0 to 100) is tried only after
/// every listed network that is above it, so a network that is barely in range
/// does not win over one that can hold a connection. If none is above it, the
/// weak ones are still tried.
const MIN_SIGNAL: i32 = 30;

/// Per-SSID failure backoff for hidden networks. A hidden network can't be
/// seen in a scan, so every recovery run used to dial it blind (up to
/// `connect_wait` seconds each, interrupting whatever the radio was doing)
/// even when it had failed every previous time. After a failure it is
/// skipped for `60s * 2^(failures-1)`, capped at 30 minutes; a success
/// clears it. Process-local: a fresh `breadcrumbs init` always tries.
struct HiddenBackoff {
    failures: u32,
    last: f64,
}

fn hidden_backoff() -> &'static Mutex<HashMap<String, HiddenBackoff>> {
    static B: OnceLock<Mutex<HashMap<String, HiddenBackoff>>> = OnceLock::new();
    B.get_or_init(|| Mutex::new(HashMap::new()))
}

fn backoff_secs(failures: u32) -> f64 {
    (60.0 * 2f64.powi(failures.saturating_sub(1).min(5) as i32)).min(1800.0)
}

fn hidden_due(ssid: &str) -> bool {
    let map = hidden_backoff().lock().unwrap_or_else(|e| e.into_inner());
    match map.get(ssid) {
        None => true,
        Some(b) => boot_secs() - b.last >= backoff_secs(b.failures),
    }
}

fn record_hidden(ssid: &str, ok: bool) {
    let mut map = hidden_backoff().lock().unwrap_or_else(|e| e.into_inner());
    if ok {
        map.remove(ssid);
    } else {
        let e = map.entry(ssid.to_string()).or_insert(HiddenBackoff {
            failures: 0,
            last: 0.0,
        });
        e.failures = e.failures.saturating_add(1);
        e.last = boot_secs();
    }
}

/// Forget all hidden-network backoff state (tests, and a manual `init`
/// that wants every network tried).
pub fn reset_hidden_backoff() {
    hidden_backoff()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

/// Try to connect + confirm the device actually landed on the *requested*
/// SSID. Returns Ok(()) on success, Err(reason) on failure.
pub(crate) fn connect_and_verify(
    iface: &str,
    def: &NetworkDef,
    cfg: &Config,
) -> Result<(), String> {
    nm::connect_verbose(
        iface,
        def,
        cfg.settings.connect_wait,
        def.effective_dns(&cfg.settings.dns),
    )?;
    // Confirm the SSID, not just "device connected": NM autoconnect can win
    // a race and leave the device on a different network, and the wifi list
    // can lag activation by a moment, so poll briefly before giving up.
    for _ in 0..8 {
        match nm::active_ssid(iface) {
            // Explicitly on the requested network: success.
            Some(active) if active == def.ssid => return Ok(()),
            // Associated with a *different* network: the failure this
            // check exists to catch.
            Some(_) => break,
            // Scan list stale right after activation: keep polling while
            // the device is at least connected.
            None => {
                if !nm::device_connected(iface) {
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(250));
    }
    Err(format!("not associated with '{}' after connect", def.ssid))
}

/// Run the connection state machine for `profile_name`, with desktop
/// notifications enabled. See [`run_quiet`] for the daemon-facing variant.
pub fn run(cfg: &mut Config, profile_name: &str) -> Outcome {
    run_inner(cfg, profile_name, true)
}

/// Same state machine, but suppresses desktop notifications. Used by the
/// watch loop, which does its own transition-gated notifications: without
/// this, a persistent failure (e.g. a stopped Tailscale daemon) would
/// re-notify on every recovery retry instead of once per state change.
pub fn run_quiet(cfg: &mut Config, profile_name: &str) -> Outcome {
    run_inner(cfg, profile_name, false)
}

/// Run the connection state machine for `profile_name`.
///
/// Takes `cfg` mutably: a successful connect that used a local password
/// clears that network's `password` field and persists the config
/// immediately (see [`clear_password_if_used`]); this is the only way that
/// clearing happens for the `init` / `profile set --apply` / `detect --apply`
/// commands and the watch loop, all of which route through here.
fn run_inner(cfg: &mut Config, profile_name: &str, notify_user: bool) -> Outcome {
    let profile = match cfg.profile(profile_name) {
        Some(p) => p.clone(),
        None => {
            if notify_user {
                notify(
                    "breadcrumbs: unknown profile",
                    &format!("'{profile_name}' is not defined in breadcrumbs.toml"),
                    Urgency::Critical,
                );
            }
            return Outcome::UnknownProfile(profile_name.to_string());
        }
    };

    // Validate every effective DNS setting before Wi-Fi or NetworkManager
    // operations. An invalid non-empty setting must never reach the NM
    // boundary where an empty parsed list could be interpreted as unpin.
    let mut candidate_networks = resolve_candidates(cfg, &profile);
    if let Some(bootstrap) = profile.bootstrap.as_deref().and_then(|b| cfg.network(b)) {
        if !candidate_networks
            .iter()
            .any(|network| network.ssid == bootstrap.ssid)
        {
            candidate_networks.push(bootstrap.clone());
        }
    }
    if let Some((ssid, error)) = candidate_networks.iter().find_map(|network| {
        let dns = network.effective_dns(&cfg.settings.dns);
        crate::dns::validate(dns)
            .err()
            .map(|error| (network.ssid.clone(), error))
    }) {
        log(&format!(
            "flow rejected invalid DNS config for {ssid}: {error}"
        ));
        return Outcome::InvalidDns { ssid, error };
    }

    let iface = match nm::wifi_interface_preferred(cfg.settings.interface.as_deref()) {
        Some(i) => i,
        None => {
            if notify_user {
                notify(
                    "breadcrumbs: no Wi-Fi adapter",
                    "Hardware issue: Wi-Fi device not found. Manual check needed.",
                    Urgency::Critical,
                );
            }
            return Outcome::NoInterface;
        }
    };
    nm::radio_on();

    let exit_nodes = cfg.exit_nodes_for(profile_name);
    let exit_node = exit_nodes.first().cloned().unwrap_or_default();
    let candidates = resolve_candidates(cfg, &profile);

    log(&format!(
        "flow start: profile={profile_name} iface={iface} tailscale={} candidates=[{}]",
        profile.tailscale,
        candidates
            .iter()
            .map(|c| c.ssid.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    ));

    // Pre-scan. Only hidden networks get directed probe requests: a probe
    // broadcasts the SSID over the air, so probing every known network
    // would announce the names of home/work networks wherever the laptop
    // goes. Visible networks turn up in the passive scan anyway.
    let mut scan_targets: Vec<String> = candidates
        .iter()
        .filter(|c| c.hidden)
        .map(|c| c.ssid.clone())
        .collect();
    if let Some(bs) = profile.bootstrap.as_deref().and_then(|b| cfg.network(b)) {
        if bs.hidden && !scan_targets.contains(&bs.ssid) {
            scan_targets.push(bs.ssid.clone());
        }
    }
    nm::rescan(&iface, &scan_targets);
    let visible = nm::visible_ssids(&iface);

    // ---- Tailscale-gated profiles (e.g. school) -------------------------
    let mut on_bootstrap = false;
    if profile.tailscale {
        if let Some(bs_ssid) = profile.bootstrap.clone() {
            // Owned clone (not a borrow of `cfg`) so we're free to mutate
            // `cfg` below on a successful connect.
            match cfg.network(&bs_ssid).cloned() {
                Some(bdef) => {
                    if visible.contains(&bdef.ssid) || bdef.hidden {
                        match connect_and_verify(&iface, &bdef, cfg) {
                            Ok(()) => {
                                on_bootstrap = true;
                                log(&format!("bootstrap connected: {}", bdef.ssid));
                                clear_password_if_used(cfg, &bdef.ssid);
                            }
                            Err(e) => {
                                log(&format!("bootstrap connect failed: {} ({e})", bdef.ssid))
                            }
                        }
                    } else {
                        log(&format!("bootstrap not in range: {}", bdef.ssid));
                    }
                }
                None => log(&format!(
                    "bootstrap SSID '{bs_ssid}' has no credentials in config"
                )),
            }
        }

        let ts = tailscale::ensure_exit_node(&exit_nodes);
        if !ts.is_ok() {
            let ssid = nm::active_ssid(&iface).or_else(|| profile.bootstrap.clone());
            if notify_user {
                notify(
                    "Tailscale Error",
                    &format!(
                        "{}: staying on {}",
                        ts.describe(),
                        ssid.clone().unwrap_or_else(|| "Wi-Fi".into())
                    ),
                    Urgency::Critical,
                );
            }
            return Outcome::TailscaleError { ssid, health: ts };
        }
        log(&format!("tailscale healthy via exit node {exit_node}"));
        // Refresh visibility before moving to the target network.
        nm::rescan(&iface, &scan_targets);
    }

    // Signals are re-read after the Tailscale gate so a network that is in
    // range can be told from one that is barely there.
    let visible_sig = nm::visible_signals(&iface);

    // ---- Connect to the priority list ----------------------------------
    // The order in the profile is the order tried. A network listed further
    // down is skipped only when its signal is too weak to hold, and one that
    // is too weak is still tried after the rest.
    let mut visible_candidates: Vec<&NetworkDef> = candidates
        .iter()
        .filter(|d| visible_sig.contains_key(&d.ssid))
        .collect();
    visible_candidates.sort_by_key(|d| {
        let listed = candidates
            .iter()
            .position(|c| c.ssid == d.ssid)
            .unwrap_or(usize::MAX);
        let weak = visible_sig.get(&d.ssid).copied().unwrap_or(0) < MIN_SIGNAL;
        (weak, listed)
    });
    let mut any_attempted = false;
    for def in &visible_candidates {
        any_attempted = true;
        match connect_and_verify(&iface, def, cfg) {
            Ok(()) => {
                clear_password_if_used(cfg, &def.ssid);
                learn_ssid(cfg, profile_name, &def.ssid);
                let note = if internet_ok(cfg) {
                    None
                } else {
                    Some("associated but no internet yet".to_string())
                };
                finish_connected(&def.ssid, profile_name, &note, notify_user);
                return Outcome::Connected {
                    ssid: def.ssid.clone(),
                    note,
                };
            }
            Err(e) => log(&format!("connect failed (visible): {} ({e})", def.ssid)),
        }
    }
    // Pass 2: hidden networks we couldn't see in the scan.
    for def in &candidates {
        if def.hidden && !visible.contains(&def.ssid) {
            if !hidden_due(&def.ssid) {
                log(&format!(
                    "skipping hidden {} (backing off after repeated failures)",
                    def.ssid
                ));
                continue;
            }
            any_attempted = true;
            let res = connect_and_verify(&iface, def, cfg);
            record_hidden(&def.ssid, res.is_ok());
            match res {
                Ok(()) => {
                    clear_password_if_used(cfg, &def.ssid);
                    learn_ssid(cfg, profile_name, &def.ssid);
                    let note = if internet_ok(cfg) {
                        None
                    } else {
                        Some("associated but no internet yet".to_string())
                    };
                    finish_connected(&def.ssid, profile_name, &note, notify_user);
                    return Outcome::Connected {
                        ssid: def.ssid.clone(),
                        note,
                    };
                }
                Err(e) => log(&format!("connect failed (hidden): {} ({e})", def.ssid)),
            }
        }
    }

    // ---- Nothing in the priority list connected ------------------------
    if on_bootstrap {
        // The failed candidate connect attempt disconnected us from bootstrap.
        // Re-establish it before returning so the claimed state is real.
        let bs_ssid = profile
            .bootstrap
            .clone()
            .unwrap_or_else(|| "bootstrap".into());
        // Being associated is not enough: autoconnect can land on a third
        // network while the device still reports activated. Only claim
        // bootstrap when the active SSID is actually bootstrap.
        if !bootstrap_still_active(nm::active_ssid(&iface).as_deref(), &bs_ssid) {
            // Owned clone (not a borrow of `cfg`) so a successful reconnect
            // is free to mutate `cfg` to clear the used password.
            if let Some(bdef) = profile
                .bootstrap
                .as_deref()
                .and_then(|s| cfg.network(s).cloned())
            {
                match connect_and_verify(&iface, &bdef, cfg) {
                    Ok(()) => {
                        log(&format!("bootstrap reconnected: {}", bdef.ssid));
                        clear_password_if_used(cfg, &bdef.ssid);
                    }
                    Err(e) => {
                        log(&format!("bootstrap reconnect failed: {} ({e})", bdef.ssid));
                        on_bootstrap = false;
                    }
                }
            }
        }
        if on_bootstrap {
            let reason = if any_attempted {
                format!("target network connect failed: staying on {bs_ssid} (Tailscale OK)")
            } else {
                format!("target network not in range: staying on {bs_ssid} (Tailscale OK)")
            };
            if notify_user {
                notify("breadcrumbs: using bootstrap", &reason, Urgency::Normal);
            }
            log(&format!("flow end: on bootstrap {bs_ssid}; {reason}"));
            return Outcome::Connected {
                ssid: bs_ssid,
                note: Some(reason),
            };
        }
    }

    let names = candidates
        .iter()
        .map(|c| c.ssid.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let msg = if candidates.is_empty() {
        format!("profile '{profile_name}' has no networks configured")
    } else {
        format!("profile '{profile_name}': none of [{names}] are in range")
    };
    if notify_user {
        notify("breadcrumbs: no known networks", &msg, Urgency::Critical);
    }
    log(&format!(
        "flow end: no networks connected (profile={profile_name})"
    ));
    Outcome::NoNetworks
}

/// Whether the fallback may claim `Connected { ssid: bootstrap }`.
///
/// `device_connected` only means the radio is activated, so an autoconnect
/// onto a different SSID must not count. A missing reading is not bootstrap
/// either: the claim has to name the network that is actually up.
pub(crate) fn bootstrap_still_active(active: Option<&str>, bootstrap: &str) -> bool {
    active == Some(bootstrap)
}

fn finish_connected(ssid: &str, profile: &str, note: &Option<String>, notify_user: bool) {
    match note {
        None => {
            if notify_user {
                notify(
                    "breadcrumbs: connected",
                    &format!("{ssid} ({profile})"),
                    Urgency::Low,
                );
            }
            log(&format!("flow end: connected {ssid} (profile={profile})"));
        }
        Some(n) => {
            if notify_user {
                notify(
                    "breadcrumbs: connected (degraded)",
                    &format!("{ssid} ({profile}): {n}"),
                    Urgency::Normal,
                );
            }
            log(&format!(
                "flow end: connected {ssid} (profile={profile}) note={n}"
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Profile, Settings};
    use std::collections::BTreeMap;

    #[test]
    fn bootstrap_claim_requires_the_active_ssid() {
        assert!(bootstrap_still_active(Some("school"), "school"));
        // Autoconnect landed somewhere else while the device stayed up.
        assert!(!bootstrap_still_active(Some("OtherWifi"), "school"));
        // No reading at all is not evidence of being on bootstrap.
        assert!(!bootstrap_still_active(None, "school"));
    }

    fn net(ssid: &str) -> NetworkDef {
        NetworkDef {
            ssid: ssid.into(),
            password: Some("x".into()),
            dns: None,
            eap: None,
            identity: None,
            ca_cert: None,
            hidden: false,
            ..Default::default()
        }
    }

    fn cfg() -> Config {
        Config {
            settings: Settings::default(),
            networks: vec![
                net("HomeWifi"),
                net("WorkNet"),
                net("CafeWifi"),
                net("FallbackNet"),
            ],
            profiles: BTreeMap::new(),
        }
    }

    #[test]
    fn candidates_follow_priority_order() {
        let c = cfg();
        let p = Profile {
            networks: vec!["FallbackNet".into(), "HomeWifi".into()],
            ..Default::default()
        };
        let candidates = resolve_candidates(&c, &p);
        let got: Vec<&str> = candidates.iter().map(|n| n.ssid.as_str()).collect();
        assert_eq!(got, vec!["FallbackNet", "HomeWifi"]);
    }

    #[test]
    fn include_all_known_appends_remaining_without_dupes() {
        let c = cfg();
        let p = Profile {
            networks: vec!["HomeWifi".into()],
            include_all_known: true,
            ..Default::default()
        };
        let candidates = resolve_candidates(&c, &p);
        let got: Vec<&str> = candidates.iter().map(|n| n.ssid.as_str()).collect();
        assert_eq!(got[0], "HomeWifi");
        assert_eq!(got.len(), 4);
        assert!(got.contains(&"WorkNet"));
        // No duplicate of the explicitly-listed network.
        assert_eq!(got.iter().filter(|s| **s == "HomeWifi").count(), 1);
    }

    #[test]
    fn unknown_ssids_in_profile_are_skipped() {
        let c = cfg();
        let p = Profile {
            networks: vec!["Ghost".into(), "WorkNet".into()],
            ..Default::default()
        };
        let candidates = resolve_candidates(&c, &p);
        let got: Vec<&str> = candidates.iter().map(|n| n.ssid.as_str()).collect();
        assert_eq!(got, vec!["WorkNet"]);
    }

    #[test]
    fn empty_profile_network_list_yields_no_candidates() {
        let c = cfg();
        let p = Profile::default();
        assert!(resolve_candidates(&c, &p).is_empty());
    }

    #[test]
    fn duplicate_ssids_within_profile_list_are_deduped() {
        let c = cfg();
        let p = Profile {
            networks: vec!["HomeWifi".into(), "HomeWifi".into(), "WorkNet".into()],
            ..Default::default()
        };
        let candidates = resolve_candidates(&c, &p);
        let got: Vec<&str> = candidates.iter().map(|n| n.ssid.as_str()).collect();
        assert_eq!(got, vec!["HomeWifi", "WorkNet"]);
    }

    #[test]
    fn include_all_known_with_full_priority_list_appends_nothing_new() {
        let c = cfg();
        let p = Profile {
            networks: vec![
                "HomeWifi".into(),
                "WorkNet".into(),
                "CafeWifi".into(),
                "FallbackNet".into(),
            ],
            include_all_known: true,
            ..Default::default()
        };
        let got = resolve_candidates(&c, &p);
        assert_eq!(got.len(), 4);
    }

    #[test]
    fn include_all_known_on_empty_priority_list_returns_all_networks() {
        let c = cfg();
        let p = Profile {
            include_all_known: true,
            ..Default::default()
        };
        assert_eq!(resolve_candidates(&c, &p).len(), 4);
    }

    #[test]
    fn outcome_ok_is_true_only_for_connected() {
        assert!(Outcome::Connected {
            ssid: "x".into(),
            note: None
        }
        .ok());
        assert!(!Outcome::NoInterface.ok());
        assert!(!Outcome::NoNetworks.ok());
        assert!(!Outcome::InvalidDns {
            ssid: "home".into(),
            error: "bad DNS".into()
        }
        .ok());
        assert!(!Outcome::UnknownProfile("ghost".into()).ok());
        assert!(!Outcome::TailscaleError {
            ssid: None,
            health: crate::tailscale::TsHealth::NotInstalled
        }
        .ok());
    }
}
