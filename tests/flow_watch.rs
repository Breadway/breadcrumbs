//! In-process tests for the actual state machine (`flow::run`) and the watch
//! loop's health classification (`watch::classify`). NetworkManager is a real
//! fake NM D-Bus service on a private bus (see `tests/common::fake_nm`), so
//! every `nm` call is exercised over genuine D-Bus marshalling. Everything
//! else (tailscale, curl/ping, notify) is faked through a
//! `breadcrumbs::util::Runner` (see `tests/common`). This complements
//! `tests/cli.rs`'s black-box coverage (which spawns the real binary) with
//! fast, precise coverage of the logic itself: candidate priority order, the
//! bootstrap+Tailscale gate, and every `watch::Health` transition.

mod common;

use std::collections::BTreeMap;
use std::net::Ipv6Addr;

use bread_utils::bread_client::BreadEvent;
use breadcrumbs::bread_events;
use breadcrumbs::config::{Config, NetworkDef, Profile, Settings};
use breadcrumbs::flow;
use breadcrumbs::state::{self, State};
use breadcrumbs::util::with_runner;
use breadcrumbs::watch::{classify, Health};

use common::fake_nm::{self, Security, SharedNm};
use common::{fail, ok, EnvSandbox, FakeRunner};

fn net(ssid: &str, password: Option<&str>) -> NetworkDef {
    NetworkDef {
        ssid: ssid.to_string(),
        password: password.map(str::to_string),
        dns: None,
        eap: None,
        identity: None,
        ca_cert: None,
        hidden: false,
        ..Default::default()
    }
}

fn hidden_net(ssid: &str, password: Option<&str>) -> NetworkDef {
    NetworkDef {
        ssid: ssid.to_string(),
        password: password.map(str::to_string),
        dns: None,
        eap: None,
        identity: None,
        ca_cert: None,
        hidden: true,
        ..Default::default()
    }
}

fn base_config() -> Config {
    Config {
        settings: Settings::default(),
        networks: Vec::new(),
        profiles: BTreeMap::new(),
    }
}

/// Reset the shared fake-NM bus and put a Wi-Fi device on it with one AP per
/// SSID at the given signal strength. Returns the bus guard (held for the
/// whole test so tests serialize) and the device path.
fn setup_wifi(ssids: &[(&str, u8)]) -> (SharedNm, String) {
    let nm = fake_nm::shared();
    nm.reset();
    let dev = nm.add_wifi_device("wlan0", 100);
    for (ssid, strength) in ssids {
        nm.add_ap(&dev, ssid, *strength, Security::Wpa2);
    }
    (nm, dev)
}

/// A runner that fakes the non-NM subprocesses a successful `flow::run`
/// needs: curl (internet check) and nothing else.
fn healthy_runner() -> FakeRunner {
    FakeRunner::new()
        .with_command("curl")
        .on(|prog, _| prog == "curl", ok("204"))
}

/// The runner used by `classify` tests: internet check + optional tailscale.
fn classify_runner(curl: &str, tailscale_status: Option<&str>) -> FakeRunner {
    let mut r = FakeRunner::new()
        .with_command("curl")
        .on(|p, _| p == "curl", ok(curl));
    if let Some(json) = tailscale_status {
        r = r.with_command("tailscale").on(
            |p, args| p == "tailscale" && args.contains(&"status"),
            ok(json),
        );
    }
    r
}

/// Make the device report being associated with `ssid` (for classify tests).
fn associate(nm: &SharedNm, dev: &str, ssid: &str) {
    let ap = nm.add_ap(dev, ssid, 80, Security::Wpa2);
    nm.set_active_ap(dev, &ap);
}

fn tailscale_json_ok(exit_node: &str) -> String {
    format!(
        r#"{{"BackendState":"Running","Peer":{{"k1":{{"HostName":"{exit_node}","DNSName":"{exit_node}.ts.net.","Online":true,"ExitNode":true,"ExitNodeOption":true}}}}}}"#
    )
}

fn tailscale_json_missing() -> &'static str {
    r#"{"BackendState":"Running","Peer":{}}"#
}

// ---------------------------------------------------------------------
// flow::run: candidate priority (pass 1 / pass 2)
// ---------------------------------------------------------------------

#[test]
fn flow_run_connects_to_first_visible_candidate_in_priority_order() {
    let _env = EnvSandbox::new();
    let (nm, _dev) = setup_wifi(&[("First", 80), ("Second", 80)]);

    let mut cfg = base_config();
    cfg.networks = vec![net("First", Some("pw1")), net("Second", Some("pw2"))];
    cfg.profiles.insert(
        "home".into(),
        Profile {
            networks: vec!["First".into(), "Second".into()],
            ..Default::default()
        },
    );

    let outcome = with_runner(healthy_runner(), || flow::run(&mut cfg, "home"));

    match outcome {
        flow::Outcome::Connected { ssid, note } => {
            assert_eq!(ssid, "First");
            assert_eq!(note, None);
        }
        other => panic!("expected Connected, got {other:?}"),
    }

    // Priority order actually mattered: "Second" was never activated even
    // though it was visible and would have succeeded too.
    assert_eq!(
        nm.activated_ssids(),
        vec!["First".to_string()],
        "Second must not be dialed when First wins"
    );

    // The password used for the winning connect is now NM's problem, not
    // breadcrumbs': cleared and (via clear_password_if_used) persisted.
    assert_eq!(cfg.network("First").unwrap().password, None);
    // Never touched, so its password is untouched too.
    assert_eq!(
        cfg.network("Second").unwrap().password,
        Some("pw2".to_string())
    );
}

#[test]
fn flow_run_pass2_falls_back_to_hidden_candidate_not_in_scan() {
    let _env = EnvSandbox::new();
    // Nothing is visible; connecting creates the AP on the fly (hidden
    // networks appear only after association).
    let (nm, _dev) = setup_wifi(&[]);
    nm.set_connect_any(true);

    let mut cfg = base_config();
    // "Ghost" is neither visible nor hidden, so pass 1 *and* pass 2 both
    // skip it outright: it should never be dialed.
    cfg.networks = vec![
        net("Ghost", Some("pw-ghost")),
        hidden_net("Shadow", Some("pw-shadow")),
    ];
    cfg.profiles.insert(
        "away".into(),
        Profile {
            networks: vec!["Ghost".into(), "Shadow".into()],
            ..Default::default()
        },
    );

    let outcome = with_runner(healthy_runner(), || flow::run(&mut cfg, "away"));

    match outcome {
        flow::Outcome::Connected { ssid, .. } => assert_eq!(ssid, "Shadow"),
        other => panic!("expected Connected to Shadow, got {other:?}"),
    }
    assert_eq!(
        nm.activated_ssids(),
        vec!["Shadow".to_string()],
        "Ghost must never have been dialed"
    );
}

#[test]
fn flow_run_unknown_profile_short_circuits_before_touching_nm() {
    let _env = EnvSandbox::new();
    let nm = fake_nm::shared();
    nm.reset();
    let mut cfg = base_config();

    let runner = FakeRunner::new(); // no rules at all

    let outcome = with_runner(runner, || flow::run(&mut cfg, "does-not-exist"));

    assert!(matches!(outcome, flow::Outcome::UnknownProfile(p) if p == "does-not-exist"));
    // The fake NetworkManager must never be touched for a profile that
    // doesn't exist (no devices, no scans, no activations).
    assert!(
        nm.calls().is_empty(),
        "unknown-profile path should never call NetworkManager: {:?}",
        nm.calls()
    );
}

#[test]
fn flow_rejects_invalid_dns_before_touching_fake_networkmanager() {
    let _env = EnvSandbox::new();
    let nm = fake_nm::shared();
    nm.reset();
    let mut cfg = base_config();
    cfg.settings.dns = "1.1.1.1, invalid".into();
    cfg.networks.push(net("CafeWifi", None));
    cfg.profiles.insert(
        "home".into(),
        Profile {
            networks: vec!["CafeWifi".into()],
            ..Default::default()
        },
    );

    let runner = FakeRunner::new();
    let outcome = with_runner(runner, || flow::run(&mut cfg, "home"));

    assert!(matches!(outcome, flow::Outcome::InvalidDns { ssid, .. } if ssid == "CafeWifi"));
    assert!(
        nm.calls().is_empty(),
        "invalid DNS must be rejected before NM: {:?}",
        nm.calls()
    );
}

#[test]
fn flow_prevalidates_include_all_known_candidates_and_bootstrap_before_nm() {
    let _env = EnvSandbox::new();
    let nm = fake_nm::shared();
    nm.reset();
    nm.add_wifi_device("wlan0", 100);
    nm.state.lock().unwrap().wireless_enabled = false;
    let mut cfg = base_config();
    cfg.settings.dns = "1.1.1.x".into();
    let mut inherited = net("Inherited", None);
    inherited.hidden = true;
    let mut overridden = net("Override", None);
    overridden.dns = Some("9.9.9.9, invalid".into());
    cfg.networks = vec![inherited, overridden];
    cfg.profiles.insert(
        "home".into(),
        Profile {
            bootstrap: Some("Inherited".into()),
            include_all_known: true,
            ..Default::default()
        },
    );

    let runner = FakeRunner::new();
    let outcome = with_runner(runner, || flow::run(&mut cfg, "home"));

    assert!(
        matches!(outcome, flow::Outcome::InvalidDns { ssid, error } if ssid == "Inherited" && error.contains("1.1.1.x"))
    );
    assert!(
        nm.calls().is_empty(),
        "invalid effective DNS reached NM: {:?}",
        nm.calls()
    );
    assert!(
        !nm.state.lock().unwrap().wireless_enabled,
        "flow enabled Wi-Fi before DNS validation"
    );
}

#[test]
fn flow_prevalidates_include_all_known_dns_override_before_nm() {
    let _env = EnvSandbox::new();
    let nm = fake_nm::shared();
    nm.reset();
    nm.add_wifi_device("wlan0", 100);
    nm.state.lock().unwrap().wireless_enabled = false;
    let mut cfg = base_config();
    cfg.settings.dns = "9.9.9.9".into();
    let mut overridden = net("Override", None);
    overridden.dns = Some("1.1.1.1, invalid".into());
    cfg.networks.push(overridden);
    cfg.profiles.insert(
        "home".into(),
        Profile {
            include_all_known: true,
            ..Default::default()
        },
    );

    let outcome = with_runner(FakeRunner::new(), || flow::run(&mut cfg, "home"));

    assert!(
        matches!(outcome, flow::Outcome::InvalidDns { ssid, error } if ssid == "Override" && error.contains("invalid"))
    );
    assert!(
        nm.calls().is_empty(),
        "invalid override reached NM: {:?}",
        nm.calls()
    );
    assert!(!nm.state.lock().unwrap().wireless_enabled);
}

#[test]
fn separator_only_dns_rejection_preserves_existing_nm_pin() {
    let _env = EnvSandbox::new();
    let (nm, _dev) = setup_wifi(&[("Net", 80)]);
    let def = net("Net", Some("pw"));
    breadcrumbs::nm::connect_verbose("wlan0", &def, 5, "1.1.1.1").unwrap();
    let before = format!("{:?}", nm.state.lock().unwrap().connections);
    let before_calls = nm.calls();

    let error = breadcrumbs::nm::connect_verbose("wlan0", &def, 5, ", ; ,").unwrap_err();

    assert!(error.contains(", ; ,"), "error did not name input: {error}");
    assert_eq!(
        format!("{:?}", nm.state.lock().unwrap().connections),
        before
    );
    assert_eq!(nm.calls(), before_calls, "invalid DNS invoked NM");
}

// ---------------------------------------------------------------------
// flow::run: bootstrap + Tailscale gating
// ---------------------------------------------------------------------

#[test]
fn flow_run_moves_past_bootstrap_once_tailscale_is_healthy() {
    let _env = EnvSandbox::new();
    let (nm, _dev) = setup_wifi(&[("Guest", 80), ("Corp", 80)]);

    let mut cfg = base_config();
    cfg.settings.exit_node = "exitnode".into();
    cfg.networks = vec![net("Guest", Some("guest-pw")), net("Corp", Some("corp-pw"))];
    cfg.profiles.insert(
        "work".into(),
        Profile {
            bootstrap: Some("Guest".into()),
            networks: vec!["Corp".into()],
            tailscale: true,
            ..Default::default()
        },
    );

    let runner = healthy_runner()
        .with_command("tailscale")
        .on_contains("tailscale", "status", ok(&tailscale_json_ok("exitnode")))
        .on_contains("tailscale", "set", ok(""));

    let outcome = with_runner(runner, || flow::run(&mut cfg, "work"));

    match outcome {
        flow::Outcome::Connected { ssid, .. } => assert_eq!(ssid, "Corp"),
        other => panic!("expected Connected to Corp, got {other:?}"),
    }
    // Both the bootstrap and target connects used a local password, so both
    // should have been cleared once NetworkManager took over.
    assert_eq!(cfg.network("Guest").unwrap().password, None);
    assert_eq!(cfg.network("Corp").unwrap().password, None);

    assert_eq!(
        nm.activated_ssids(),
        vec!["Guest".to_string(), "Corp".to_string()],
        "bootstrap must be dialed before the target"
    );
}

#[test]
fn flow_run_stays_on_bootstrap_and_never_dials_target_when_tailscale_unhealthy() {
    let _env = EnvSandbox::new();
    let (nm, _dev) = setup_wifi(&[("Guest", 80), ("Corp", 80)]);

    let mut cfg = base_config();
    cfg.settings.exit_node = "exitnode".into();
    cfg.networks = vec![net("Guest", Some("guest-pw")), net("Corp", Some("corp-pw"))];
    cfg.profiles.insert(
        "work".into(),
        Profile {
            bootstrap: Some("Guest".into()),
            networks: vec!["Corp".into()],
            tailscale: true,
            ..Default::default()
        },
    );

    let runner = healthy_runner()
        .with_command("tailscale")
        .on(
            |p, args| p == "tailscale" && args.contains(&"status"),
            ok(tailscale_json_missing()),
        )
        .on(|p, args| p == "tailscale" && args.contains(&"set"), ok(""));

    let outcome = with_runner(runner, || flow::run(&mut cfg, "work"));

    match &outcome {
        flow::Outcome::TailscaleError { ssid, health } => {
            assert_eq!(ssid.as_deref(), Some("Guest"));
            assert_eq!(*health, breadcrumbs::tailscale::TsHealth::ExitNodeMissing);
        }
        other => panic!("expected TailscaleError, got {other:?}"),
    }

    assert_eq!(
        nm.activated_ssids(),
        vec!["Guest".to_string()],
        "target network must never be dialed while Tailscale is unhealthy"
    );
    // The bootstrap connect *did* use a password and succeeded, so it's
    // cleared even though the overall flow ends in an error.
    assert_eq!(cfg.network("Guest").unwrap().password, None);
}

// ---------------------------------------------------------------------
// watch::classify: health-state transitions
// ---------------------------------------------------------------------

#[test]
fn classify_reports_unknown_profile_without_touching_nm() {
    let _env = EnvSandbox::new();
    let nm = fake_nm::shared();
    nm.reset();
    let cfg = base_config(); // no profiles at all

    let runner = FakeRunner::new();
    let calls = runner.calls_handle();
    let class = with_runner(runner, || classify(&cfg, "ghost"));

    assert_eq!(class.health, Health::UnknownProfile);
    assert_eq!(class.ssid, None);
    assert!(calls.borrow().is_empty());
    assert!(
        nm.calls().is_empty(),
        "unknown-profile classify must not touch NetworkManager"
    );
}

#[test]
fn classify_reports_no_adapter_when_wifi_interface_absent() {
    let _env = EnvSandbox::new();
    let nm = fake_nm::shared();
    nm.reset(); // no devices at all
    let mut cfg = base_config();
    cfg.profiles.insert("away".into(), Profile::default());

    let class = with_runner(FakeRunner::new(), || classify(&cfg, "away"));
    assert_eq!(class.health, Health::NoAdapter);
}

#[test]
fn classify_reports_down_no_net_when_internet_check_fails() {
    let _env = EnvSandbox::new();
    let (nm, dev) = setup_wifi(&[]);
    associate(&nm, &dev, "HomeWifi");
    let mut cfg = base_config();
    cfg.profiles.insert("away".into(), Profile::default());

    let runner = FakeRunner::new().on(|prog, _| prog == "curl" || prog == "ping", fail(""));
    let class = with_runner(runner, || classify(&cfg, "away"));

    assert_eq!(class.health, Health::DownNoNet);
    assert_eq!(class.ssid, Some("HomeWifi".to_string()));
}

#[test]
fn classify_reports_up_when_healthy_and_tailscale_not_required() {
    let _env = EnvSandbox::new();
    let (nm, dev) = setup_wifi(&[]);
    associate(&nm, &dev, "HomeWifi");
    let mut cfg = base_config();
    cfg.profiles.insert("home".into(), Profile::default()); // tailscale: false

    let class = with_runner(healthy_runner(), || classify(&cfg, "home"));

    assert_eq!(class.health, Health::Up);
    assert_eq!(class.ssid, Some("HomeWifi".to_string()));
}

#[test]
fn classify_reports_down_tailscale_manual_when_not_installed() {
    let _env = EnvSandbox::new();
    let (nm, dev) = setup_wifi(&[]);
    associate(&nm, &dev, "CorpWifi");
    let mut cfg = base_config();
    cfg.profiles.insert(
        "work".into(),
        Profile {
            tailscale: true,
            ..Default::default()
        },
    );

    // No `with_command("tailscale")`, so `tailscale::installed()` is false.
    let class = with_runner(healthy_runner(), || classify(&cfg, "work"));

    assert_eq!(class.health, Health::DownTailscaleManual);
}

#[test]
fn classify_reports_down_tailscale_manual_when_needs_login() {
    let _env = EnvSandbox::new();
    let (nm, dev) = setup_wifi(&[]);
    associate(&nm, &dev, "CorpWifi");
    let mut cfg = base_config();
    cfg.profiles.insert(
        "work".into(),
        Profile {
            tailscale: true,
            ..Default::default()
        },
    );

    let runner = classify_runner("204", Some(r#"{"BackendState":"NeedsLogin"}"#));
    let class = with_runner(runner, || classify(&cfg, "work"));

    assert_eq!(class.health, Health::DownTailscaleManual);
}

#[test]
fn classify_reports_down_tailscale_other_when_exit_node_offline() {
    let _env = EnvSandbox::new();
    let (nm, dev) = setup_wifi(&[]);
    associate(&nm, &dev, "CorpWifi");
    let mut cfg = base_config();
    cfg.settings.exit_node = "exitnode".into();
    cfg.profiles.insert(
        "work".into(),
        Profile {
            tailscale: true,
            ..Default::default()
        },
    );

    let json = r#"{"BackendState":"Running","Peer":{"k1":{"HostName":"exitnode","Online":false,"ExitNode":false,"ExitNodeOption":true}}}"#;
    let runner = classify_runner("204", Some(json));
    let class = with_runner(runner, || classify(&cfg, "work"));

    assert_eq!(class.health, Health::DownTailscaleOther);
}

#[test]
fn classify_reports_up_when_tailscale_healthy() {
    let _env = EnvSandbox::new();
    let (nm, dev) = setup_wifi(&[]);
    associate(&nm, &dev, "CorpWifi");
    let mut cfg = base_config();
    cfg.settings.exit_node = "exitnode".into();
    cfg.profiles.insert(
        "work".into(),
        Profile {
            tailscale: true,
            ..Default::default()
        },
    );

    let runner = classify_runner("204", Some(&tailscale_json_ok("exitnode")));
    let class = with_runner(runner, || classify(&cfg, "work"));

    assert_eq!(class.health, Health::Up);
}

// ---------------------------------------------------------------------
// bread.command.crumbs.set_profile: persists via the same path as the
// CLI, and must not depend on breadd being reachable (`emit` is
// fire-and-forget).
// ---------------------------------------------------------------------

fn command_event(event: &str, data: serde_json::Value) -> BreadEvent {
    BreadEvent {
        event: event.to_string(),
        timestamp: 0,
        data,
    }
}

#[test]
fn set_profile_command_persists_even_with_no_daemon_reachable() {
    let _env = EnvSandbox::new();
    let cfg = Config::load().expect("fresh config");
    state::set_profile(&cfg, "away").unwrap();
    assert_eq!(State::load("away").profile, "away");

    // handle_command only parses/validates (no file I/O on the subscription
    // thread); the loop thread then applies the action.
    let action = bread_events::handle_command(&command_event(
        "bread.command.crumbs.set_profile",
        serde_json::json!({ "profile": "home" }),
    ));
    assert!(
        matches!(action, bread_events::CommandAction::SetProfile(n) if n == "home"),
        "a known profile must yield a SetProfile action"
    );
    bread_events::apply_set_profile("home");
    assert_eq!(State::load("away").profile, "home");
}

#[test]
fn set_profile_command_falls_back_to_trimmed_name_when_applying() {
    let _env = EnvSandbox::new();
    let cfg = Config::load().expect("fresh config");
    state::set_profile(&cfg, "away").unwrap();

    // The payload is forwarded untrimmed so an exact key can match; the
    // trimmed name is only the fallback, applied on the loop thread.
    let action = bread_events::handle_command(&command_event(
        "bread.command.crumbs.set_profile",
        serde_json::json!({ "profile": "  home \t" }),
    ));
    assert_eq!(
        action,
        bread_events::CommandAction::SetProfile("  home \t".to_string())
    );

    if let bread_events::CommandAction::SetProfile(name) = action {
        bread_events::apply_set_profile(&name);
    } else {
        panic!("valid profile payload should be queued");
    }
    assert_eq!(State::load("away").profile, "home");
}

#[test]
fn set_profile_command_rejects_unknown_profile() {
    let _env = EnvSandbox::new();
    let cfg = Config::load().expect("fresh config");
    state::set_profile(&cfg, "away").unwrap();

    let action = bread_events::handle_command(&command_event(
        "bread.command.crumbs.set_profile",
        serde_json::json!({ "profile": "bogus" }),
    ));
    assert!(matches!(action, bread_events::CommandAction::SetProfile(n) if n == "bogus"));
    // The rejection happens when the loop thread applies it: state is
    // untouched and the failure event is emitted (a no-op without breadd).
    bread_events::apply_set_profile("bogus");
    assert_eq!(
        State::load("away").profile,
        "away",
        "a rejected set_profile must not touch state"
    );
}

#[test]
fn set_profile_command_rejects_missing_profile_field() {
    let _env = EnvSandbox::new();
    let cfg = Config::load().expect("fresh config");
    state::set_profile(&cfg, "away").unwrap();

    let action = bread_events::handle_command(&command_event(
        "bread.command.crumbs.set_profile",
        serde_json::json!({}),
    ));
    assert!(matches!(action, bread_events::CommandAction::Ignore));
    assert_eq!(State::load("away").profile, "away");
}

#[test]
fn set_profile_command_rejects_empty_or_non_string_profile() {
    let _env = EnvSandbox::new();
    let cfg = Config::load().expect("fresh config");
    state::set_profile(&cfg, "away").unwrap();

    for profile in [serde_json::json!(" \t "), serde_json::json!(42)] {
        let action = bread_events::handle_command(&command_event(
            "bread.command.crumbs.set_profile",
            serde_json::json!({ "profile": profile }),
        ));
        assert!(matches!(action, bread_events::CommandAction::Ignore));
        assert_eq!(State::load("away").profile, "away");
    }
}

#[test]
fn handle_command_ignores_unrecognized_verb() {
    let _env = EnvSandbox::new();
    let cfg = Config::load().expect("fresh config");
    state::set_profile(&cfg, "away").unwrap();

    let action = bread_events::handle_command(&command_event(
        "bread.command.crumbs.pin",
        serde_json::json!({}),
    ));
    assert!(matches!(action, bread_events::CommandAction::Ignore));
    assert_eq!(
        State::load("away").profile,
        "away",
        "an unrecognized verb must not touch state"
    );
}

#[test]
fn handle_command_ignores_events_outside_its_own_command_namespace() {
    let _env = EnvSandbox::new();
    let cfg = Config::load().expect("fresh config");
    state::set_profile(&cfg, "away").unwrap();

    assert!(matches!(
        bread_events::handle_command(&command_event(
            "bread.command.clip.clear",
            serde_json::json!({}),
        )),
        bread_events::CommandAction::Ignore
    ));
    assert!(matches!(
        bread_events::handle_command(&command_event(
            "bread.crumbs.profile.changed",
            serde_json::json!({ "from": "away", "to": "home" }),
        )),
        bread_events::CommandAction::Ignore
    ));
    assert_eq!(State::load("away").profile, "away");
}

// ---------------------------------------------------------------------
// Regression tests for the audit fixes.
// ---------------------------------------------------------------------

#[test]
fn flow_run_reports_no_exit_node_and_never_clears_selection() {
    // A tailscale profile with no exit node configured must report
    // TsHealth::NoExitNode, and must never run `tailscale set --exit-node=`
    // with an empty value, which would clear the user's current selection.
    let _env = EnvSandbox::new();
    let (nm, _dev) = setup_wifi(&[("Corp", 80)]);

    let mut cfg = base_config();
    cfg.networks = vec![net("Corp", Some("corp-pw"))];
    cfg.profiles.insert(
        "work".into(),
        Profile {
            networks: vec!["Corp".into()],
            tailscale: true,
            ..Default::default()
        },
    );

    let runner = FakeRunner::new().with_command("tailscale");
    let calls = runner.calls_handle();
    let outcome = with_runner(runner, || flow::run(&mut cfg, "work"));

    match &outcome {
        flow::Outcome::TailscaleError { health, .. } => {
            assert_eq!(*health, breadcrumbs::tailscale::TsHealth::NoExitNode);
        }
        other => panic!("expected TailscaleError(NoExitNode), got {other:?}"),
    }
    assert!(
        !calls.borrow().iter().any(|c| c.prog == "tailscale"),
        "with no exit node configured, tailscale must not be touched: {:?}",
        calls.borrow()
    );
    assert!(
        nm.activated_ssids().is_empty(),
        "with no exit node configured, no network must be dialed: {:?}",
        nm.activated_ssids()
    );
}

#[test]
fn classify_reports_down_tailscale_manual_when_no_exit_node_configured() {
    // An unset exit node needs human action (config edit), so it must
    // classify as DownTailscaleManual, not DownTailscaleOther, which would
    // make the watcher spin auto-recovery forever.
    let _env = EnvSandbox::new();
    let (nm, dev) = setup_wifi(&[]);
    associate(&nm, &dev, "CorpWifi");
    let mut cfg = base_config();
    cfg.profiles.insert(
        "work".into(),
        Profile {
            tailscale: true,
            ..Default::default()
        },
    );

    let runner = classify_runner("204", None).with_command("tailscale");
    let class = with_runner(runner, || classify(&cfg, "work"));

    assert_eq!(class.health, Health::DownTailscaleManual);
    assert_eq!(class.ssid, Some("CorpWifi".to_string()));
}

#[test]
fn ensure_exit_node_attempts_to_start_unreachable_daemon() {
    // `tailscale status --json` with empty stdout is the "daemon not
    // running" signature (the error goes to stderr). ensure_exit_node must
    // try `tailscale up` and re-read instead of bailing out with an opaque
    // error: the old dead-code path that made the Stopped recovery
    // unreachable.
    let _env = EnvSandbox::new();
    let runner = FakeRunner::new()
        .with_command("tailscale")
        .on(
            |p, args| p == "tailscale" && args.contains(&"status"),
            ok(""),
        )
        .on(|p, args| p == "tailscale" && args.contains(&"up"), ok(""));
    let calls = runner.calls_handle();
    let health = with_runner(runner, || {
        breadcrumbs::tailscale::ensure_exit_node(&["exitnode".to_string()])
    });
    assert!(
        matches!(health, breadcrumbs::tailscale::TsHealth::Error(_)),
        "daemon still unreachable after `up` → Error, got {health:?}"
    );
    let tailscale_calls: Vec<String> = calls
        .borrow()
        .iter()
        .filter(|c| c.prog == "tailscale")
        .map(|c| c.args.join(" "))
        .collect();
    assert!(
        tailscale_calls.iter().any(|c| c.starts_with("up")),
        "must attempt `tailscale up` when the daemon is unreachable: {tailscale_calls:?}"
    );
}

#[test]
fn flow_run_fails_when_device_lands_on_wrong_ssid() {
    // NM autoconnect race: the connect succeeds but the device ends up on a
    // *different* network than requested. flow must not report Connected to
    // the requested SSID, and must not clear its password.
    let _env = EnvSandbox::new();
    let (nm, _dev) = setup_wifi(&[("First", 80), ("OtherNet", 90)]);
    nm.set_land_on(Some("OtherNet"));

    let mut cfg = base_config();
    cfg.networks = vec![net("First", Some("pw1"))];
    cfg.profiles.insert(
        "home".into(),
        Profile {
            networks: vec!["First".into()],
            ..Default::default()
        },
    );

    let outcome = with_runner(healthy_runner(), || flow::run(&mut cfg, "home"));

    assert!(
        !matches!(outcome, flow::Outcome::Connected { .. }),
        "must not report Connected when the device is on a different SSID: {outcome:?}"
    );
    assert_eq!(
        cfg.network("First").unwrap().password,
        Some("pw1".to_string()),
        "password must not be cleared for a network that was never joined"
    );
}

#[test]
fn run_quiet_suppresses_notifications_that_run_emits() {
    // The watch loop calls flow::run_quiet so a persistent failure doesn't
    // re-notify on every retry; the CLI keeps flow::run's notifications.
    let _env = EnvSandbox::new();
    let nm = fake_nm::shared();
    nm.reset();
    let mut cfg = base_config(); // no profiles → UnknownProfile path notifies

    let runner = FakeRunner::new().with_command("notify-send");
    let calls = runner.calls_handle();
    with_runner(runner, || flow::run_quiet(&mut cfg, "ghost"));
    assert!(
        !calls.borrow().iter().any(|c| c.prog == "notify-send"),
        "run_quiet must not fire desktop notifications: {:?}",
        calls.borrow()
    );

    let runner = FakeRunner::new().with_command("notify-send");
    let calls = runner.calls_handle();
    with_runner(runner, || flow::run(&mut cfg, "ghost"));
    assert!(
        calls.borrow().iter().any(|c| c.prog == "notify-send"),
        "run (CLI path) must still notify: {:?}",
        calls.borrow()
    );
}

#[test]
fn internet_ok_requires_204_and_falls_back_to_ping() {
    // Only 204 counts as internet: captive/guest portals answer 200/301/302
    // with a login page or redirect, so those must not report healthy.
    let _env = EnvSandbox::new();
    let cfg = base_config();

    let r = FakeRunner::new()
        .with_command("curl")
        .on(|p, _| p == "curl", ok("204"));
    assert!(with_runner(r, || breadcrumbs::status::internet_ok(&cfg)));

    for code in ["200", "301", "302"] {
        let r = FakeRunner::new()
            .with_command("curl")
            .on(|p, _| p == "curl", ok(code))
            .on(|p, _| p == "ping", fail(""));
        assert!(
            !with_runner(r, || breadcrumbs::status::internet_ok(&cfg)),
            "{code} must not count as internet"
        );
    }

    // curl absent → the ping fallback decides.
    let r = FakeRunner::new()
        .with_command("ping")
        .on(|p, _| p == "ping", ok(""));
    assert!(with_runner(r, || breadcrumbs::status::internet_ok(&cfg)));
}

#[test]
fn scan_list_dedups_by_ssid_keeping_strongest_signal() {
    // One entry per SSID, at its strongest signal (not the first, possibly
    // weak, listing). Hidden (empty-SSID) APs are skipped.
    let _env = EnvSandbox::new();
    let (nm, dev) = setup_wifi(&[]);
    nm.add_ap(&dev, "Cafe", 40, Security::Wpa2);
    nm.add_ap(&dev, "Cafe", 80, Security::Wpa2);
    nm.add_ap(&dev, "Office", 60, Security::Wpa3);
    nm.add_ap(&dev, "Cafe", 90, Security::Wpa2);

    let list = breadcrumbs::nm::scan_list("wlan0");
    assert_eq!(list.len(), 2, "dedup by SSID: {list:?}");
    let cafe = list.iter().find(|e| e.ssid == "Cafe").unwrap();
    assert_eq!(cafe.signal, "90", "strongest signal wins");
    let office = list.iter().find(|e| e.ssid == "Office").unwrap();
    assert_eq!(office.signal, "60");
    assert_eq!(office.security, "WPA3");
}

// ---------------------------------------------------------------------
// New features: signal-aware selection, per-network DNS, learning,
// captive portals, exit-node failover, preferred interface, enterprise
// (802.1x) connect.
// ---------------------------------------------------------------------

#[test]
fn flow_run_follows_priority_order_over_signal() {
    let _env = EnvSandbox::new();
    // The second network has the stronger signal, but the profile lists the
    // first one first: the list is what the user asked for.
    let (nm, _dev) = setup_wifi(&[("First", 40), ("Second", 90)]);

    let mut cfg = base_config();
    cfg.networks = vec![net("First", Some("pw1")), net("Second", Some("pw2"))];
    cfg.profiles.insert(
        "home".into(),
        Profile {
            networks: vec!["First".into(), "Second".into()],
            ..Default::default()
        },
    );

    let outcome = with_runner(healthy_runner(), || flow::run(&mut cfg, "home"));
    match &outcome {
        flow::Outcome::Connected { ssid, .. } => assert_eq!(ssid, "First"),
        other => panic!("expected Connected to First, got {other:?}"),
    }

    assert_eq!(
        nm.activated_ssids(),
        vec!["First".to_string()],
        "only the first listed network must be dialed"
    );
}

#[test]
fn flow_run_skips_a_listed_network_with_too_weak_a_signal() {
    let _env = EnvSandbox::new();
    // The first listed network is barely visible, so the next one that can
    // hold a connection is chosen instead.
    let (nm, _dev) = setup_wifi(&[("Weak", 8), ("Good", 70)]);

    let mut cfg = base_config();
    cfg.networks = vec![net("Weak", Some("pw1")), net("Good", Some("pw2"))];
    cfg.profiles.insert(
        "home".into(),
        Profile {
            networks: vec!["Weak".into(), "Good".into()],
            ..Default::default()
        },
    );

    let outcome = with_runner(healthy_runner(), || flow::run(&mut cfg, "home"));
    match &outcome {
        flow::Outcome::Connected { ssid, .. } => assert_eq!(ssid, "Good"),
        other => panic!("expected Connected to Good, got {other:?}"),
    }
    assert_eq!(nm.activated_ssids(), vec!["Good".to_string()]);
}

#[test]
fn flow_run_tries_a_weak_network_when_nothing_better_is_listed() {
    let _env = EnvSandbox::new();
    let (nm, _dev) = setup_wifi(&[("Weak", 8)]);

    let mut cfg = base_config();
    cfg.networks = vec![net("Weak", Some("pw1")), net("Good", Some("pw2"))];
    cfg.profiles.insert(
        "home".into(),
        Profile {
            networks: vec!["Weak".into(), "Good".into()],
            ..Default::default()
        },
    );

    let outcome = with_runner(healthy_runner(), || flow::run(&mut cfg, "home"));
    assert!(
        matches!(outcome, flow::Outcome::Connected { .. }),
        "{outcome:?}"
    );
    assert_eq!(nm.activated_ssids(), vec!["Weak".to_string()]);
}

#[test]
fn flow_run_pins_per_network_dns_override() {
    let _env = EnvSandbox::new();
    let (nm, _dev) = setup_wifi(&[("Home", 80)]);

    let mut cfg = base_config();
    cfg.settings.dns = "1.1.1.1".into();
    let mut def = net("Home", Some("pw"));
    def.dns = Some("9.9.9.9".into());
    cfg.networks = vec![def];
    cfg.profiles.insert(
        "home".into(),
        Profile {
            networks: vec!["Home".into()],
            ..Default::default()
        },
    );

    let outcome = with_runner(healthy_runner(), || flow::run(&mut cfg, "home"));
    assert!(matches!(outcome, flow::Outcome::Connected { .. }));

    // The DNS-pinned profile must carry the per-network override, not the
    // global 1.1.1.1.
    let st = nm.state.lock().unwrap();
    let conn = st.connections.values().next().expect("a profile was saved");
    // `ipv4.dns` is `au` on the wire (network byte order), which every
    // NetworkManager version accepts.
    let dns = conn
        .get("ipv4")
        .and_then(|m| m.get("dns"))
        .and_then(fake_nm::value_u32_list);
    assert_eq!(dns, Some(vec![u32::from_ne_bytes([9, 9, 9, 9])]));
}

#[test]
fn flow_run_appends_learned_ssid_to_detect_ssids() {
    let _env = EnvSandbox::new();
    let (_nm, _dev) = setup_wifi(&[("Home", 80)]);

    let mut cfg = base_config();
    cfg.networks = vec![net("Home", Some("pw"))];
    cfg.profiles.insert(
        "home".into(),
        Profile {
            networks: vec!["Home".into()],
            learn: true,
            ..Default::default()
        },
    );

    let outcome = with_runner(healthy_runner(), || flow::run(&mut cfg, "home"));
    assert!(matches!(outcome, flow::Outcome::Connected { .. }));

    assert_eq!(
        cfg.profile("home").unwrap().detect_ssids,
        vec!["Home".to_string()],
        "a successful connect on a learn=true profile must record the SSID"
    );
}

#[test]
fn classify_reports_captive_portal_when_connectivity_returns_200() {
    let _env = EnvSandbox::new();
    let (nm, dev) = setup_wifi(&[]);
    associate(&nm, &dev, "HomeWifi");
    let mut cfg = base_config();
    cfg.profiles.insert("home".into(), Profile::default());

    let runner = classify_runner("200", None);
    let class = with_runner(runner, || classify(&cfg, "home"));

    assert_eq!(class.health, Health::CaptivePortal);
    assert_eq!(class.ssid, Some("HomeWifi".to_string()));
}

fn tailscale_sets(calls: &std::cell::RefCell<Vec<common::RecordedCall>>) -> Vec<String> {
    calls
        .borrow()
        .iter()
        .filter(|c| c.prog == "tailscale" && c.args.iter().any(|a| a == "set"))
        .map(|c| c.args.join(" "))
        .collect()
}

#[test]
fn ensure_exit_node_keeps_a_healthy_selection_without_touching_it() {
    // nodeB is already selected and online, and the higher-priority nodeA
    // is not in the tailnet: nothing to do, so no `tailscale set` churn.
    let _env = EnvSandbox::new();
    let json = r#"{"BackendState":"Running","Peer":{"k1":{"HostName":"nodeB","DNSName":"nodeB.ts.net.","Online":true,"ExitNode":true,"ExitNodeOption":true}}}"#;
    let runner = FakeRunner::new()
        .with_command("tailscale")
        .on_contains("tailscale", "status", ok(json))
        .on(|p, args| p == "tailscale" && args.contains(&"set"), ok(""));
    let calls = runner.calls_handle();

    let health = with_runner(runner, || {
        breadcrumbs::tailscale::ensure_exit_node(&["nodeA".into(), "nodeB".into()])
    });
    assert_eq!(health, breadcrumbs::tailscale::TsHealth::Ok);
    assert!(
        tailscale_sets(&calls).is_empty(),
        "{:?}",
        tailscale_sets(&calls)
    );
}

#[test]
fn ensure_exit_node_skips_an_offline_primary_instead_of_selecting_it() {
    // nodeA is offline, nodeB online but unselected: select nodeB only.
    // Selecting the dead primary first would blackhole traffic.
    let _env = EnvSandbox::new();
    let before = r#"{"BackendState":"Running","Peer":{"a":{"HostName":"nodeA","Online":false,"ExitNode":false,"ExitNodeOption":true},"b":{"HostName":"nodeB","Online":true,"ExitNode":false,"ExitNodeOption":true}}}"#;
    let after = r#"{"BackendState":"Running","Peer":{"a":{"HostName":"nodeA","Online":false,"ExitNode":false,"ExitNodeOption":true},"b":{"HostName":"nodeB","Online":true,"ExitNode":true,"ExitNodeOption":true}}}"#;
    let selected = std::rc::Rc::new(std::cell::Cell::new(false));
    let (sel_set, sel_status) = (selected.clone(), selected.clone());
    let runner = FakeRunner::new()
        .with_command("tailscale")
        .on_dynamic(
            |p, args| p == "tailscale" && args.contains(&"set"),
            move |_, _| {
                sel_set.set(true);
                ok("")
            },
        )
        .on_dynamic(
            |p, args| p == "tailscale" && args.contains(&"status"),
            move |_, _| ok(if sel_status.get() { after } else { before }),
        );
    let calls = runner.calls_handle();

    let health = with_runner(runner, || {
        breadcrumbs::tailscale::ensure_exit_node(&["nodeA".into(), "nodeB".into()])
    });
    assert_eq!(health, breadcrumbs::tailscale::TsHealth::Ok);
    assert_eq!(
        tailscale_sets(&calls),
        vec!["set --exit-node=nodeB".to_string()],
        "the offline primary must be skipped, not selected"
    );
}

#[test]
fn ensure_exit_node_falls_back_to_sudo_when_set_is_refused() {
    // CRUMB-22: with no Tailscale operator, `tailscale set` is refused
    // ("Access denied"). ensure_exit_node must retry via `sudo -n` instead
    // of reporting "exit node not selected" forever while the watch holds
    // the Wi-Fi on the bootstrap network.
    let _env = EnvSandbox::new();
    let before = r#"{"BackendState":"Running","Peer":{"b":{"HostName":"nodeB","DNSName":"nodeB.ts.net.","Online":true,"ExitNode":false,"ExitNodeOption":true}}}"#;
    let after = r#"{"BackendState":"Running","Peer":{"b":{"HostName":"nodeB","DNSName":"nodeB.ts.net.","Online":true,"ExitNode":true,"ExitNodeOption":true}}}"#;
    let selected = std::rc::Rc::new(std::cell::Cell::new(false));
    let (sel_set, sel_status) = (selected.clone(), selected.clone());
    let runner = FakeRunner::new()
        .with_command("tailscale")
        .on(
            |p, args| p == "tailscale" && args.contains(&"set"),
            fail("Access denied: checkprefs access denied"),
        )
        .on_dynamic(
            |p, args| p == "sudo" && args.contains(&"set"),
            move |_, _| {
                sel_set.set(true);
                ok("")
            },
        )
        .on_dynamic(
            |p, args| p == "tailscale" && args.contains(&"status"),
            move |_, _| ok(if sel_status.get() { after } else { before }),
        );
    let calls = runner.calls_handle();

    let health = with_runner(runner, || {
        breadcrumbs::tailscale::ensure_exit_node(&["nodeB".into()])
    });
    assert_eq!(health, breadcrumbs::tailscale::TsHealth::Ok);
    let sudo_sets: Vec<String> = calls
        .borrow()
        .iter()
        .filter(|c| c.prog == "sudo" && c.args.iter().any(|a| a == "set"))
        .map(|c| c.args.join(" "))
        .collect();
    assert_eq!(
        sudo_sets,
        vec!["-n tailscale set --exit-node=nodeB".to_string()],
        "a refused set must be retried via sudo -n"
    );
}

fn autoconnect_of(s: &common::fake_nm::SettingsMap) -> Option<bool> {
    s.get("connection")?
        .get("autoconnect")?
        .downcast_ref::<bool>()
        .ok()
}

#[test]
fn connect_disables_autoconnect_on_duplicate_profiles_for_same_ssid() {
    // CRUMB-23: two saved profiles for one SSID (desktop-GUI numbered-dupe
    // sprawl). Connecting must silence exactly one spare's autoconnect so it
    // can't win a later activation race, while leaving the used profile's
    // connection section alone.
    let _env = EnvSandbox::new();
    let (nm, _dev) = setup_wifi(&[("NCC", 80)]);
    // Same SSID, different profile name: the desktop-GUI numbered-dupe shape.
    let first = nm.save_connection("NCC", Some("pw"));
    let second = nm.save_profile(
        "NCC 1",
        "NCC",
        "802-11-wireless",
        "infrastructure",
        Some("pw"),
    );

    let mut cfg = base_config();
    cfg.networks = vec![net("NCC", Some("pw"))];
    cfg.profiles.insert(
        "school".into(),
        Profile {
            networks: vec!["NCC".into()],
            ..Default::default()
        },
    );

    let outcome = with_runner(healthy_runner(), || flow::run(&mut cfg, "school"));
    assert!(outcome.ok(), "expected Connected, got {outcome:?}");
    assert_eq!(nm.activated_ssids(), vec!["NCC".to_string()]);

    let flags = [
        autoconnect_of(&nm.profile_settings(&first).expect("first profile")),
        autoconnect_of(&nm.profile_settings(&second).expect("second profile")),
    ];
    assert_eq!(
        flags.iter().filter(|f| **f == Some(false)).count(),
        1,
        "exactly one spare profile must be silenced: {flags:?}"
    );
    assert!(
        !flags.contains(&Some(true)),
        "nothing may be left auto-connecting: {flags:?}"
    );
}

#[test]
fn exit_node_can_be_configured_by_tailscale_ip() {
    let _env = EnvSandbox::new();
    let json = r#"{"BackendState":"Running","Peer":{"k1":{"HostName":"hestia","TailscaleIPs":["100.66.238.26"],"Online":true,"ExitNode":true,"ExitNodeOption":true}}}"#;
    let runner =
        FakeRunner::new()
            .with_command("tailscale")
            .on_contains("tailscale", "status", ok(json));
    let health = with_runner(runner, || {
        breadcrumbs::tailscale::check(&["100.66.238.26".into()])
    });
    assert_eq!(health, breadcrumbs::tailscale::TsHealth::Ok);
}

#[test]
fn wifi_interface_preferred_picks_named_device_over_first_wifi() {
    let _env = EnvSandbox::new();
    let nm = fake_nm::shared();
    nm.reset();
    nm.add_wifi_device("wlan0", 100);
    nm.add_wifi_device("wlan1", 100);

    assert_eq!(
        breadcrumbs::nm::wifi_interface_preferred(Some("wlan1")).as_deref(),
        Some("wlan1")
    );
}

#[test]
fn wifi_interface_preferred_falls_back_to_first_wifi_when_pref_missing() {
    let _env = EnvSandbox::new();
    let nm = fake_nm::shared();
    nm.reset();
    nm.add_wifi_device("wlan0", 100);
    nm.add_wifi_device("wlan1", 100);

    assert_eq!(
        breadcrumbs::nm::wifi_interface_preferred(Some("wlan9")).as_deref(),
        Some("wlan0")
    );
}

#[test]
fn wifi_interface_preferred_skips_broken_device_instead_of_aborting_scan() {
    // CRUMB-4 regression: a per-device D-Bus hiccup on one device (property
    // fetch fails) must not abort the whole scan via `?`, it should just be
    // skipped, leaving the real Wi-Fi device discoverable.
    let _env = EnvSandbox::new();
    let nm = fake_nm::shared();
    nm.reset();
    nm.add_broken_device();
    nm.add_wifi_device("wlan0", 100);
    nm.add_broken_device();

    assert_eq!(
        breadcrumbs::nm::wifi_interface_preferred(None).as_deref(),
        Some("wlan0"),
        "a broken device elsewhere in GetDevices() must not make the scan return None"
    );
}

#[test]
fn device_connected_skips_broken_device_ahead_of_real_one() {
    // CRUMB-4 regression: `device_path` (used by the public `device_connected`)
    // must skip a broken device instead of propagating its error out of the
    // whole lookup, even when the broken device sorts ahead of the real one
    // in GetDevices()'s order.
    let _env = EnvSandbox::new();
    let nm = fake_nm::shared();
    nm.reset();
    nm.add_broken_device();
    // 100 == NM_DEVICE_STATE_ACTIVATED.
    nm.add_wifi_device("wlan0", 100);

    assert!(
        breadcrumbs::nm::device_connected("wlan0"),
        "a broken device ahead of the real one must not hide it from device_connected"
    );
}

#[test]
fn visible_signals_dedups_by_strongest_signal() {
    let _env = EnvSandbox::new();
    let (nm, dev) = setup_wifi(&[]);
    nm.add_ap(&dev, "Cafe", 40, Security::Wpa2);
    nm.add_ap(&dev, "Cafe", 85, Security::Wpa2);
    nm.add_ap(&dev, "Office", 60, Security::Wpa2);

    let map = breadcrumbs::nm::visible_signals("wlan0");
    assert_eq!(map.get("Cafe"), Some(&85));
    assert_eq!(map.get("Office"), Some(&60));
}

#[test]
fn connect_verbose_enterprise_creates_8021x_profile() {
    let _env = EnvSandbox::new();
    let (nm, dev) = setup_wifi(&[]);
    nm.add_ap(&dev, "Corp", 80, Security::Enterprise);

    let mut def = net("Corp", Some("pw"));
    def.eap = Some("peap".into());
    def.identity = Some("user@corp".into());
    def.ca_cert = Some("/etc/ca.pem".into());

    let res = breadcrumbs::nm::connect_verbose("wlan0", &def, 8, "1.1.1.1");
    assert!(res.is_ok(), "enterprise connect should succeed: {res:?}");

    let st = nm.state.lock().unwrap();
    let (_, settings) = st.connections.iter().next().expect("a profile was saved");
    let x1 = settings.get("802-1x").expect("802-1x section");
    assert_eq!(
        x1.get("identity")
            .and_then(|v| v.downcast_ref::<String>().ok())
            .as_deref(),
        Some("user@corp")
    );
    let eap = x1.get("eap").and_then(fake_nm::value_str_list);
    assert_eq!(eap.as_deref(), Some(&["peap".to_string()][..]));
    // ca-cert is a GBytes (`ay`) holding the conventional `file://` URI for
    // a filesystem path, NUL-terminated (how NM tells a path from an inline
    // certificate blob), never a bare string.
    let ca = x1.get("ca-cert").and_then(fake_nm::value_bytes);
    assert_eq!(ca.as_deref(), Some(b"file:///etc/ca.pem\0".as_slice()));
    // PEAP tunnels an inner method; NM rejects the profile without one.
    assert_eq!(
        x1.get("phase2-auth")
            .and_then(|v| v.downcast_ref::<String>().ok())
            .as_deref(),
        Some("mschapv2")
    );
    let sec = settings
        .get("802-11-wireless-security")
        .expect("security section");
    assert_eq!(
        sec.get("key-mgmt")
            .and_then(|v| v.downcast_ref::<String>().ok())
            .as_deref(),
        Some("wpa-eap")
    );
}

// ---------------------------------------------------------------------
// Regression tests for the 2026-09 audit fixes.
// ---------------------------------------------------------------------

fn setting_string(s: &fake_nm::SettingsMap, section: &str, key: &str) -> Option<String> {
    s.get(section)
        .and_then(|m| m.get(key))
        .and_then(|v| v.downcast_ref::<String>().ok())
}

#[test]
fn flow_run_does_not_reactivate_a_network_it_is_already_on() {
    // The recovery loop that dropped working links: already associated with
    // the best candidate, a second flow run must not re-activate it.
    let _env = EnvSandbox::new();
    let (nm, _dev) = setup_wifi(&[("Home", 80)]);
    let mut cfg = base_config();
    cfg.networks = vec![net("Home", Some("pw"))];
    cfg.profiles.insert(
        "home".into(),
        Profile {
            networks: vec!["Home".into()],
            ..Default::default()
        },
    );

    let first = with_runner(healthy_runner(), || flow::run(&mut cfg, "home"));
    assert!(first.ok());
    assert_eq!(nm.activated_ssids(), vec!["Home".to_string()]);

    let again = with_runner(healthy_runner(), || flow::run_quiet(&mut cfg, "home"));
    assert!(again.ok(), "{again:?}");
    assert_eq!(
        nm.activated_ssids(),
        vec!["Home".to_string()],
        "an already-connected network must not be re-activated"
    );
}

#[test]
fn connect_waits_for_the_new_connection_not_the_old_device_state() {
    // Mid-switch the device still reports ACTIVATED for the network it is
    // leaving; the connect must wait for the new active connection.
    let _env = EnvSandbox::new();
    let (nm, dev) = setup_wifi(&[("New", 80)]);
    associate(&nm, &dev, "Old");
    nm.set_activation_polls(5);

    let res = breadcrumbs::nm::connect_verbose("wlan0", &net("New", Some("pw")), 5, "");
    assert!(res.is_ok(), "{res:?}");
    assert_eq!(nm.active_ssid(&dev).as_deref(), Some("New"));
}

#[test]
fn connect_timeout_cancels_the_pending_activation() {
    let _env = EnvSandbox::new();
    let (nm, _dev) = setup_wifi(&[("Slow", 80)]);
    nm.set_activation_polls(u32::MAX);

    let res = breadcrumbs::nm::connect_verbose("wlan0", &net("Slow", Some("pw")), 1, "");
    let err = res.expect_err("never-completing activation must time out");
    assert!(err.contains("timed out"), "{err}");
    assert!(
        nm.calls().iter().any(|c| c.starts_with("deactivate ")),
        "the pending activation must be cancelled: {:?}",
        nm.calls()
    );
}

#[test]
fn failing_hidden_network_is_backed_off_across_flow_runs() {
    let _env = EnvSandbox::new();
    flow::reset_hidden_backoff();
    let (nm, _dev) = setup_wifi(&[]);
    nm.fail_next_activations(100);
    let mut cfg = base_config();
    cfg.networks = vec![hidden_net("Backoff-Shadow", Some("pw"))];
    cfg.profiles.insert(
        "away".into(),
        Profile {
            networks: vec!["Backoff-Shadow".into()],
            ..Default::default()
        },
    );

    let activations = |nm: &SharedNm| {
        nm.calls()
            .iter()
            .filter(|c| c == &"AddAndActivateConnection2")
            .count()
    };
    let first = with_runner(healthy_runner(), || flow::run_quiet(&mut cfg, "away"));
    assert!(!first.ok());
    let after_first = activations(&nm);

    let second = with_runner(healthy_runner(), || flow::run_quiet(&mut cfg, "away"));
    assert!(!second.ok());
    assert_eq!(
        activations(&nm),
        after_first,
        "a hidden network that just failed must be skipped on the next run"
    );
    flow::reset_hidden_backoff();
}

#[test]
fn flow_run_only_probes_hidden_networks_by_name() {
    // Directed probes broadcast the SSID: visible networks must not be
    // named in the scan request, only hidden ones.
    let _env = EnvSandbox::new();
    flow::reset_hidden_backoff();
    let (nm, _dev) = setup_wifi(&[("HomeVisible", 80)]);
    let mut cfg = base_config();
    cfg.networks = vec![
        net("HomeVisible", Some("pw")),
        hidden_net("SecretHidden", Some("pw")),
    ];
    cfg.profiles.insert(
        "home".into(),
        Profile {
            networks: vec!["HomeVisible".into(), "SecretHidden".into()],
            ..Default::default()
        },
    );

    with_runner(healthy_runner(), || flow::run(&mut cfg, "home"));
    let scans: Vec<String> = nm
        .calls()
        .into_iter()
        .filter(|c| c.starts_with("RequestScan"))
        .collect();
    assert!(!scans.is_empty());
    for scan in &scans {
        assert!(!scan.contains("HomeVisible"), "visible SSID probed: {scan}");
    }
    assert!(
        scans.iter().any(|s| s.contains("SecretHidden")),
        "{scans:?}"
    );
}

#[test]
fn wpa3_only_network_is_created_with_sae() {
    let _env = EnvSandbox::new();
    let (nm, dev) = setup_wifi(&[]);
    nm.add_ap(&dev, "W3", 80, Security::Wpa3);

    let res = breadcrumbs::nm::connect_verbose("wlan0", &net("W3", Some("pw")), 5, "");
    assert!(res.is_ok(), "{res:?}");
    let st = nm.state.lock().unwrap_or_else(|e| e.into_inner());
    let (_, s) = st.connections.iter().next().expect("profile created");
    assert_eq!(
        setting_string(s, "802-11-wireless-security", "key-mgmt").as_deref(),
        Some("sae")
    );
}

#[test]
fn hidden_open_network_with_existing_profile_reconnects() {
    // Updating an open network's profile must not add an empty security
    // section, which NetworkManager rejects for lacking key-mgmt.
    let _env = EnvSandbox::new();
    let (nm, _dev) = setup_wifi(&[]);
    nm.set_connect_any(true);
    nm.save_connection("OpenHidden", None);

    let res = breadcrumbs::nm::connect_verbose("wlan0", &hidden_net("OpenHidden", None), 5, "");
    assert!(res.is_ok(), "{res:?}");
}

#[test]
fn ipv4_address_reads_address_data() {
    let _env = EnvSandbox::new();
    let (_nm, _dev) = setup_wifi(&[]);
    assert_eq!(
        breadcrumbs::nm::ipv4_address("wlan0").as_deref(),
        Some("192.168.1.42")
    );
}

#[test]
fn deleting_by_ssid_never_touches_wired_or_hotspot_profiles() {
    let _env = EnvSandbox::new();
    let (nm, _dev) = setup_wifi(&[]);
    let wired = nm.save_profile("Cafe", "Cafe", "802-3-ethernet", "", None);
    let hotspot = nm.save_profile("Cafe-hotspot", "Cafe", "802-11-wireless", "ap", None);
    let client = nm.save_connection("Cafe", None);

    assert!(breadcrumbs::nm::delete_connections_for_ssid("Cafe"));
    assert!(
        nm.has_profile(&wired),
        "wired profile sharing the name deleted"
    );
    assert!(nm.has_profile(&hotspot), "hotspot profile deleted");
    assert!(!nm.has_profile(&client), "the Wi-Fi client profile must go");

    let listed = breadcrumbs::nm::wireless_profiles();
    assert!(
        listed.iter().all(|(name, _)| name != "Cafe-hotspot"),
        "prune must never see hotspot profiles: {listed:?}"
    );
}

#[test]
fn empty_dns_removes_only_a_pin_breadcrumbs_made() {
    let _env = EnvSandbox::new();
    let (nm, _dev) = setup_wifi(&[("Net", 80)]);
    let mut def = net("Net", Some("pw"));

    breadcrumbs::nm::connect_verbose("wlan0", &def, 5, "1.1.1.1").unwrap();
    def.password = None;
    breadcrumbs::nm::connect_verbose("wlan0", &def, 5, "").unwrap();

    let st = nm.state.lock().unwrap_or_else(|e| e.into_inner());
    let (_, s) = st.connections.iter().next().expect("profile");
    let ignore = s["ipv4"]["ignore-auto-dns"].downcast_ref::<bool>().unwrap();
    assert!(!ignore, "the pin must be undone");
    let dns = fake_nm::value_u32_list(&s["ipv4"]["dns"]).unwrap();
    assert!(dns.is_empty());
}

#[test]
fn connect_pins_both_families_when_ipv6_method_accepts_dns() {
    let _env = EnvSandbox::new();
    let (nm, _dev) = setup_wifi(&[("Net", 80)]);
    let path = nm.save_connection("Net", None);
    // No ipv6 section yet: apply_dns creates one with method auto.
    let def = net("Net", None);

    breadcrumbs::nm::connect_verbose("wlan0", &def, 5, "10.0.0.1, 2606:4700:4700::1111")
        .expect("an auto ipv6 method accepts the pin");

    let s = nm.profile_settings(&path).expect("profile");
    assert_eq!(
        fake_nm::value_u32_list(&s["ipv4"]["dns"]),
        Some(vec![u32::from_ne_bytes([10, 0, 0, 1])])
    );
    let v6: Vec<Vec<u8>> = s["ipv6"]["dns"]
        .try_clone()
        .unwrap()
        .try_into()
        .expect("ipv6.dns is aay");
    assert_eq!(
        v6,
        vec!["2606:4700:4700::1111"
            .parse::<Ipv6Addr>()
            .unwrap()
            .octets()
            .to_vec()]
    );
    assert_eq!(
        s["ipv6"]["method"].downcast_ref::<String>().unwrap(),
        "auto"
    );
}

#[test]
fn connect_skips_ipv6_dns_when_method_rejects_it() {
    let _env = EnvSandbox::new();
    let (nm, _dev) = setup_wifi(&[("Net", 80)]);
    let path = nm.save_connection("Net", None);
    nm.set_ip_method(&path, "ipv6", "ignore");
    let def = net("Net", None);

    // libnm rejects ipv6.dns on method=ignore, which used to fail the whole
    // Update2 and lose the IPv4 half of the pin too.
    breadcrumbs::nm::connect_verbose("wlan0", &def, 5, "10.0.0.1, 2606:4700:4700::1111")
        .expect("the mixed-family pin must persist through Update2");

    let s = nm.profile_settings(&path).expect("profile");
    assert_eq!(
        fake_nm::value_u32_list(&s["ipv4"]["dns"]),
        Some(vec![u32::from_ne_bytes([10, 0, 0, 1])]),
        "the IPv4 pin must still be written"
    );
    assert!(s["ipv4"]["ignore-auto-dns"].downcast_ref::<bool>().unwrap());
    assert_eq!(
        s["ipv6"]["method"].downcast_ref::<String>().unwrap(),
        "ignore",
        "the profile's method must be left alone"
    );
    assert!(
        !s["ipv6"].contains_key("dns"),
        "ipv6.dns must not be written on a method that rejects it"
    );
}

#[test]
fn connect_skips_ipv4_dns_when_method_rejects_it() {
    let _env = EnvSandbox::new();
    let (nm, _dev) = setup_wifi(&[("Net", 80)]);
    let path = nm.save_connection("Net", None);
    // libnm rejects ipv4.dns on shared, link-local and disabled. Shared is
    // the family-specific case: ipv6.method=shared accepts the property.
    nm.set_ip_method(&path, "ipv4", "shared");
    let def = net("Net", None);

    // If apply_dns wrote ipv4.dns here, the fake's libnm rule would reject
    // the whole Update2 and this call would log a failure instead.
    breadcrumbs::nm::connect_verbose("wlan0", &def, 5, "10.0.0.1, 2606:4700:4700::1111")
        .expect("the mixed-family pin must persist through Update2");

    let s = nm.profile_settings(&path).expect("profile");
    assert_eq!(
        s["ipv4"]["method"].downcast_ref::<String>().unwrap(),
        "shared",
        "the profile's method must be left alone"
    );
    assert!(
        !s["ipv4"].contains_key("dns"),
        "ipv4.dns must not be written on a method that rejects it"
    );
    assert!(
        !s["ipv4"].contains_key("ignore-auto-dns"),
        "the rejected IPv4 section must be left untouched"
    );
    let v6: Vec<Vec<u8>> = s["ipv6"]["dns"]
        .try_clone()
        .unwrap()
        .try_into()
        .expect("ipv6.dns is aay");
    assert_eq!(
        v6,
        vec!["2606:4700:4700::1111"
            .parse::<Ipv6Addr>()
            .unwrap()
            .octets()
            .to_vec()],
        "the IPv6 half must still be written"
    );
}

#[test]
fn unpin_clears_dns_on_a_method_that_rejects_nonempty_lists() {
    let _env = EnvSandbox::new();
    let (nm, _dev) = setup_wifi(&[("Net", 80)]);
    let path = nm.save_connection("Net", None);
    let def = net("Net", None);

    // Pin on an accepting method, so breadcrumbs owns the marker.
    breadcrumbs::nm::connect_verbose("wlan0", &def, 5, "10.0.0.1").unwrap();
    // Another tool then switches IPv4 to a method that rejects servers.
    nm.set_ip_method(&path, "ipv4", "shared");

    breadcrumbs::nm::connect_verbose("wlan0", &def, 5, "")
        .expect("libnm accepts a present but empty dns list on every method");

    let s = nm.profile_settings(&path).expect("profile");
    assert_eq!(
        s["ipv4"]["method"].downcast_ref::<String>().unwrap(),
        "shared",
        "the unpin must not rewrite the method"
    );
    assert_eq!(
        fake_nm::value_u32_list(&s["ipv4"]["dns"]),
        Some(vec![]),
        "the stale list must be cleared, not left behind"
    );
    assert!(!s["ipv4"]["ignore-auto-dns"].downcast_ref::<bool>().unwrap());
}

// ---------------------------------------------------------------------
// status::connectivity: HTTP answer versus ICMP fallback
// ---------------------------------------------------------------------

/// A runner where curl's HTTP probe answers with `http_code` and ping
/// succeeds or fails as `ping_ok` says.
fn connectivity_runner(http_code: &'static str, ping_ok: bool) -> FakeRunner {
    let ping = if ping_ok { ok("") } else { fail("") };
    FakeRunner::new()
        .with_command("curl")
        .on(|prog, _| prog == "curl", ok(http_code))
        .on(move |prog, _| prog == "ping", ping)
}

#[test]
fn connectivity_403_with_ping_blocked_is_portal() {
    for code in ["403", "404"] {
        let cfg = base_config();
        let verdict = with_runner(connectivity_runner(code, false), || {
            breadcrumbs::status::connectivity(&cfg)
        });
        assert_eq!(
            verdict,
            breadcrumbs::status::Connectivity::Portal,
            "HTTP {code}"
        );
    }
}

#[test]
fn connectivity_no_http_answer_or_5xx_with_ping_blocked_is_no_net() {
    for code in ["000", "500"] {
        let cfg = base_config();
        let verdict = with_runner(connectivity_runner(code, false), || {
            breadcrumbs::status::connectivity(&cfg)
        });
        assert_eq!(
            verdict,
            breadcrumbs::status::Connectivity::NoNet,
            "HTTP {code}"
        );
    }
}

#[test]
fn connectivity_403_with_ping_working_is_online() {
    let cfg = base_config();
    let verdict = with_runner(connectivity_runner("403", true), || {
        breadcrumbs::status::connectivity(&cfg)
    });
    assert_eq!(verdict, breadcrumbs::status::Connectivity::Online);
}

#[test]
fn device_transitioning_only_while_nm_is_changing_the_link() {
    let _env = EnvSandbox::new();
    for (state, expected) in [
        (30, false),
        (50, true),
        (100, false),
        (110, true),
        (120, false),
    ] {
        let nm = fake_nm::shared();
        nm.reset();
        nm.add_wifi_device("wlan0", state);
        assert_eq!(
            breadcrumbs::nm::device_transitioning("wlan0"),
            expected,
            "state {state}"
        );
    }
}
