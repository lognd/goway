//! The host component's plan: its content, and the round trip over a model machine in which
//! any subset of the targets already exists.

use std::path::{Path, PathBuf};

use goway_journal::{
    Change, ModelSystem, Outcome, Prior, ResourceKind, apply, revert, still_applied,
};
use goway_setup::app::{self, Retry};
use goway_setup::host::{
    self, DEFAULT_PORT, HostFacts, HostParams, HostSettings, Keepalive, NetworkMode, host_plan,
};
use goway_setup::layout::Layout;
use proptest::prelude::*;
use proptest::test_runner::{Config, TestRunner};

const HOME: &str = "/home/u";

fn layout(profile: &str) -> Layout {
    Layout::new(Path::new("/Local"), Path::new("/ProgramData"), profile).unwrap()
}

fn params(port: u16, keepalive: Keepalive, harden: bool) -> HostParams {
    HostParams {
        port,
        distro: "Ubuntu".into(),
        keepalive,
        harden,
        allow_from: Vec::new(),
        home: PathBuf::from(HOME),
        network: NetworkMode::Mirrored,
    }
}

fn kinds(plan: &[Change], kind: ResourceKind) -> Vec<&str> {
    plan.iter()
        .filter_map(|c| match c {
            Change::EnsureResource { kind: k, name, .. } if *k == kind => Some(name.as_str()),
            _ => None,
        })
        .collect()
}

// frob:tests crates/goway-setup/src/host.rs::host_plan
// frob:tests crates/goway-setup/src/host.rs::firewall_rule_name
// frob:tests crates/goway-setup/src/host.rs::hyperv_rule_name
// frob:tests crates/goway-setup/src/host.rs::task_name
#[test]
fn the_default_profile_reuses_the_names_of_the_hand_made_setup() {
    let plan = host_plan(
        &layout("goway"),
        &params(2222, Keepalive::Logon, false),
        &HostFacts::assumed(),
    );
    assert_eq!(kinds(&plan, ResourceKind::FirewallRule), ["WSL SSH 2222"]);
    assert_eq!(
        kinds(&plan, ResourceKind::HyperVFirewallRule),
        ["WSL SSH 2222 (Hyper-V)"]
    );
    assert_eq!(kinds(&plan, ResourceKind::ScheduledTask), ["WSL Keepalive"]);
    assert_eq!(kinds(&plan, ResourceKind::WslPackage), ["openssh-server"]);
    assert_eq!(
        kinds(&plan, ResourceKind::WslUnit),
        ["ssh.socket", "ssh.service", "fstrim.timer"]
    );
    assert!(
        plan.iter().any(|c| matches!(c, Change::SetIniKey { path, section, key, value }
        if path == Path::new("/home/u/.wslconfig") && section == "wsl2" && key == "networkingMode" && value == "mirrored"))
    );
}

// frob:ticket 01M4WB91QMTXFBW34MT9SC8EN4
// frob:tests crates/goway-setup/src/host.rs::host_plan
#[test]
fn the_plan_enables_the_trim_timer_but_leaves_the_sparse_disk_to_tune() {
    // WSL changes the disk only while the distro is stopped, and the install needs it running.
    for facts in [
        HostFacts::assumed(),
        HostFacts {
            wsl_sparse_supported: false,
            ..HostFacts::assumed()
        },
    ] {
        let plan = host_plan(
            &layout("goway"),
            &params(2222, Keepalive::Logon, false),
            &facts,
        );
        assert!(kinds(&plan, ResourceKind::WslSparseVhd).is_empty());
        assert!(kinds(&plan, ResourceKind::WslUnit).contains(&"fstrim.timer"));
    }
}

// frob:tests crates/goway-setup/src/host.rs::host_plan
// frob:tests crates/goway-setup/src/host.rs::port_dropin_path
// frob:tests crates/goway-setup/src/host.rs::hardening_dropin_path
// frob:tests crates/goway-setup/src/host.rs::port_dropin
// frob:tests crates/goway-setup/src/host.rs::hardening_dropin
#[test]
fn a_test_profile_gets_its_own_names_and_files() {
    let plan = host_plan(
        &layout("goway-test"),
        &params(2299, Keepalive::Boot, true),
        &HostFacts::assumed(),
    );
    assert_eq!(
        kinds(&plan, ResourceKind::FirewallRule),
        ["goway-test WSL SSH 2299"]
    );
    assert_eq!(
        kinds(&plan, ResourceKind::ScheduledTask),
        ["goway-test WSL Keepalive (boot)"]
    );
    let written: Vec<String> = plan
        .iter()
        .filter_map(|c| match c {
            Change::WriteFile { path, contents } => Some(format!(
                "{}: {}",
                path.display(),
                contents.lines().last().unwrap()
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        written,
        [
            "/etc/ssh/sshd_config.d/20-goway-test-port.conf: Port 2299",
            "/etc/ssh/sshd_config.d/10-goway-test-hardening.conf: PasswordAuthentication no",
        ]
    );
}

// frob:tests crates/goway-setup/src/host.rs::host_plan
#[test]
fn optional_steps_follow_the_probed_facts() {
    let l = layout("goway");
    let p = params(2222, Keepalive::Logon, true);
    let none = HostFacts {
        hyperv_firewall: false,
        sshd_ports: vec![2222],
        authorized_keys: false,
        ..HostFacts::assumed()
    };
    let plan = host_plan(&l, &p, &none);
    assert!(kinds(&plan, ResourceKind::HyperVFirewallRule).is_empty());
    assert!(
        !plan.iter().any(|c| matches!(c, Change::WriteFile { .. })),
        "the port is already configured and no key is authorized, so no drop-in at all"
    );
}

// frob:tests crates/goway-setup/src/host.rs::validate_distro
#[test]
fn distro_names_are_restricted_to_safe_characters() {
    for ok in ["Ubuntu", "Ubuntu-24.04", "my_distro"] {
        host::validate_distro(ok).unwrap();
    }
    for bad in ["", "a b", "a'b", "a\"b", "a;b", "\u{e9}"] {
        assert!(host::validate_distro(bad).is_err(), "{bad:?}");
    }
}

fn base_machine() -> ModelSystem {
    let mut m = ModelSystem::new();
    for d in ["/home", HOME, "/etc"] {
        m.dirs.insert(d.into());
    }
    m
}

/// A machine as the two test laptops are: everything the plan wants is already there.
fn laptop() -> ModelSystem {
    let mut m = base_machine();
    m.files.insert(
        "/home/u/.wslconfig".into(),
        "[wsl2]\r\ndnsTunneling = false\r\nnetworkingMode = mirrored".into(),
    );
    m.files.insert(
        "/etc/wsl.conf".into(),
        "[boot]\nsystemd=true\n[user]\ndefault=u\n".into(),
    );
    m.dirs.insert("/etc/ssh".into());
    m.dirs.insert("/etc/ssh/sshd_config.d".into());
    m.files.insert(
        "/etc/ssh/sshd_config.d/port.conf".into(),
        "Port 2222\n".into(),
    );
    let p = params(2222, Keepalive::Logon, false);
    for c in host_plan(&layout("goway"), &p, &HostFacts::assumed()) {
        if let Change::EnsureResource { kind, name, spec } = c {
            m.resources.insert((kind, name), spec);
        }
    }
    m
}

// frob:tests crates/goway-setup/src/host.rs::host_plan
#[test]
fn on_a_machine_set_up_by_hand_the_default_install_changes_nothing_and_uninstall_keeps_it_all() {
    let mut sys = laptop();
    let before = sys.clone();
    let facts = HostFacts {
        hyperv_firewall: false,
        sshd_ports: vec![2222],
        authorized_keys: true,
        ..HostFacts::assumed()
    };
    let plan = host_plan(
        &layout("goway"),
        &params(2222, Keepalive::Logon, false),
        &facts,
    );
    let mut journal = apply(&plan, &mut sys).unwrap();
    // The one thing a host install always adds is its own Add/Remove Programs entry.
    let is_arp = |c: &Change| {
        matches!(
            c,
            Change::EnsureRegKey { .. } | Change::SetRegistryValue { .. }
        )
    };
    assert!(
        journal
            .entries
            .iter()
            .filter(|e| !is_arp(&e.change))
            .all(|e| e.prior == Prior::Noop)
    );
    assert!(sys.reg_keys.contains(&layout("goway").host_uninstall_key));
    assert!(!host::sshd_changed(&journal));
    assert!(host::created_tasks(&journal).is_empty());
    assert!(host::restart_notices(&journal).is_empty());
    assert!(host::restart_need(&journal).is_none());
    let report = revert(&mut journal, &mut sys).unwrap();
    assert!(
        report
            .outcomes
            .iter()
            .all(|(i, o)| { *o == Outcome::Noop || is_arp(&journal.entries[*i].change) })
    );
    assert_eq!(sys, before);
}

// frob:tests crates/goway-setup/src/host.rs::sshd_changed
// frob:tests crates/goway-setup/src/host.rs::created_tasks
// frob:tests crates/goway-setup/src/host.rs::restart_notices
// frob:tests crates/goway-setup/src/host.rs::dropin_in_journal
// frob:tests crates/goway-setup/src/host.rs::needs_admin
#[test]
fn a_new_port_on_a_set_up_machine_is_a_pure_addition_that_uninstall_removes() {
    let mut sys = laptop();
    let before = sys.clone();
    let p = params(2299, Keepalive::Logon, true);
    let facts = HostFacts {
        hyperv_firewall: true,
        sshd_ports: vec![2222],
        authorized_keys: true,
        ..HostFacts::assumed()
    };
    let plan = host_plan(&layout("goway-test"), &p, &facts);
    let mut journal = apply(&plan, &mut sys).unwrap();
    assert_ne!(sys, before);
    assert!(host::sshd_changed(&journal));
    assert_eq!(host::created_tasks(&journal), ["goway-test WSL Keepalive"]);
    assert!(
        host::restart_notices(&journal).is_empty(),
        "mirrored and systemd were already set"
    );
    assert!(host::dropin_in_journal(&journal, "goway-test"));
    assert!(!host::dropin_in_journal(&journal, "other"));
    assert!(host::needs_admin(&journal));
    assert!(
        sys.files
            .contains_key(Path::new("/etc/ssh/sshd_config.d/20-goway-test-port.conf"))
    );
    revert(&mut journal, &mut sys).unwrap();
    assert_eq!(sys, before);
    assert!(!host::needs_admin(&journal), "everything is reverted");
}

// frob:tests crates/goway-setup/src/host.rs::restart_notices
#[test]
fn changing_wsl_settings_asks_for_a_restart() {
    let mut sys = base_machine();
    let plan = host_plan(
        &layout("goway-test"),
        &params(2299, Keepalive::Logon, false),
        &HostFacts::assumed(),
    );
    let journal = apply(&plan, &mut sys).unwrap();
    let notes = host::restart_notices(&journal);
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert!(notes[0].contains("wsl --shutdown"));
    assert!(notes[1].contains("wsl.conf"));
}

// ----- the round-trip property -----

#[derive(Debug, Clone)]
struct Scenario {
    wslconfig: Option<&'static str>,
    wsl_conf: Option<&'static str>,
    ssh_dir: u8, // 0 none, 1 /etc/ssh only, 2 with sshd_config.d
    existing: [bool; 6],
    port_dropin: Option<&'static str>,
    facts: HostFacts,
    params: HostParams,
    profile: &'static str,
}

fn scenario() -> impl Strategy<Value = Scenario> {
    let wslconfig = proptest::option::of(proptest::sample::select(vec![
        "",
        "[wsl2]",
        "[wsl2]\nnetworkingMode=mirrored\n",
        "[wsl2]\r\ndnsTunneling = false\r\nnetworkingMode = mirrored",
        "[wsl2]\nnetworkingMode=nat\n",
        "[experimental]\nx=1\n",
        "[wsl2]\nmemory=4GB",
    ]));
    let wsl_conf = proptest::option::of(proptest::sample::select(vec![
        "[boot]\nsystemd=true\n",
        "[boot]\nsystemd=false\n[user]\ndefault=u",
        "[user]\ndefault=u\n",
        "",
    ]));
    (
        wslconfig,
        wsl_conf,
        0u8..3,
        proptest::array::uniform6(any::<bool>()),
        proptest::option::of(proptest::sample::select(vec![
            "Port 2299\n",
            "Port 1\n",
            "other\n",
        ])),
        (any::<bool>(), any::<bool>(), any::<bool>()),
        (
            proptest::sample::select(vec![2222u16, 2299]),
            prop_oneof![Just(Keepalive::Logon), Just(Keepalive::Boot)],
            any::<bool>(),
            proptest::sample::select(vec!["goway", "goway-test"]),
        ),
    )
        .prop_map(
            |(
                wslconfig,
                wsl_conf,
                ssh_dir,
                existing,
                port_dropin,
                f,
                (port, ka, harden, profile),
            )| {
                Scenario {
                    wslconfig,
                    wsl_conf,
                    ssh_dir,
                    existing,
                    port_dropin,
                    facts: HostFacts {
                        hyperv_firewall: f.0,
                        sshd_ports: if f.1 { vec![2222] } else { vec![] },
                        authorized_keys: f.2,
                        ..HostFacts::assumed()
                    },
                    params: params(port, ka, harden),
                    profile,
                }
            },
        )
}

fn machine_of(s: &Scenario) -> (ModelSystem, Vec<Change>) {
    let mut m = base_machine();
    if let Some(t) = s.wslconfig {
        m.files.insert("/home/u/.wslconfig".into(), t.into());
    }
    if let Some(t) = s.wsl_conf {
        m.files.insert("/etc/wsl.conf".into(), t.into());
    }
    if s.ssh_dir >= 1 {
        m.dirs.insert("/etc/ssh".into());
    }
    if s.ssh_dir == 2 {
        m.dirs.insert("/etc/ssh/sshd_config.d".into());
        if let Some(t) = s.port_dropin {
            m.files
                .insert(host::port_dropin_path(s.profile).into(), t.into());
        }
    }
    let plan = host_plan(&layout(s.profile), &s.params, &s.facts);
    let resources: Vec<(ResourceKind, String, String)> = plan
        .iter()
        .filter_map(|c| match c {
            Change::EnsureResource { kind, name, spec } => {
                Some((*kind, name.clone(), spec.clone()))
            }
            _ => None,
        })
        .collect();
    for (i, (k, n, sp)) in resources.into_iter().enumerate() {
        if s.existing[i % 6] {
            m.resources.insert((k, n), sp);
        }
    }
    (m, plan)
}

// frob:tests crates/goway-setup/src/host.rs::host_plan
#[test]
fn reverting_the_host_plan_restores_any_machine_including_ones_where_parts_pre_exist() {
    let mut runner = TestRunner::new(Config::with_cases(400));
    runner
        .run(&scenario(), |s| {
            let (initial, plan) = machine_of(&s);
            let mut sys = initial.clone();
            let mut journal =
                apply(&plan, &mut sys).map_err(|e| TestCaseError::fail(e.to_string()))?;
            // Everything wanted is in place after the install.
            for c in &plan {
                prop_assert!(still_applied(c, &sys).unwrap(), "not satisfied: {c:?}");
            }
            // Re-applying is a no-op.
            let installed = sys.clone();
            let again = apply(&plan, &mut sys).unwrap();
            prop_assert!(again.entries.iter().all(|e| e.prior == Prior::Noop));
            prop_assert_eq!(&sys, &installed);
            // Reverting restores the start exactly; pre-existing things were never removed.
            let report = revert(&mut journal, &mut sys).unwrap();
            prop_assert!(
                report
                    .outcomes
                    .iter()
                    .all(|(_, o)| matches!(o, Outcome::Restored | Outcome::Noop))
            );
            prop_assert_eq!(&sys, &initial);
            Ok(())
        })
        .unwrap();
}

// frob:tests crates/goway-setup/src/host.rs::host_plan
#[test]
fn a_user_change_after_install_is_left_alone_and_reported() {
    let mut sys = base_machine();
    let plan = host_plan(
        &layout("goway-test"),
        &params(2299, Keepalive::Logon, false),
        &HostFacts::assumed(),
    );
    let mut journal = apply(&plan, &mut sys).unwrap();
    let dropin: PathBuf = host::port_dropin_path("goway-test").into();
    sys.files
        .insert(dropin.clone(), "Port 2299\nPort 4000\n".into());
    sys.resources.remove(&(
        ResourceKind::ScheduledTask,
        "goway-test WSL Keepalive".into(),
    ));
    let report = revert(&mut journal, &mut sys).unwrap();
    let left: Vec<_> = report
        .outcomes
        .iter()
        .filter(|(_, o)| matches!(o, Outcome::LeftAlone(_)))
        .collect();
    assert_eq!(left.len(), 2, "{report:?}");
    assert_eq!(sys.files[&dropin], "Port 2299\nPort 4000\n");
}

// frob:tests crates/goway-setup/src/app.rs::save_settings
// frob:tests crates/goway-setup/src/app.rs::load_settings
// frob:tests crates/goway-setup/src/app.rs::remove_settings
// frob:tests crates/goway-setup/src/layout.rs::Layout.host_view
// frob:tests crates/goway-setup/src/app.rs::ensure_not_installed
#[test]
fn the_host_journal_and_settings_live_in_the_admin_dir_apart_from_the_client_journal_and_are_cleaned_up()
 {
    let tmp = tempfile::tempdir().unwrap();
    let mut l = layout("p");
    l.state_dir = tmp.path().join("state");
    l.journal_path = l.state_dir.join("install-journal.json");
    // The real ProgramData always exists; only the goway directories below it are created.
    std::fs::create_dir_all(tmp.path().join("ProgramData")).unwrap();
    l.admin_root = tmp.path().join("ProgramData").join("goway");
    l.admin_dir = l.admin_root.join("p");
    l.host_journal_path = l.admin_dir.join("host-journal.json");
    l.host_settings_path = l.admin_dir.join("host-settings.json");
    let view = l.host_view();
    assert_eq!(view.journal_path, l.host_journal_path);
    assert_eq!(
        view.state_dir, l.admin_dir,
        "host state is administrator-only"
    );
    assert!(view.admin_only && !l.admin_only);

    assert!(app::load_settings(&l).unwrap().is_none());
    let settings = HostSettings {
        distro: "Ubuntu".into(),
        port: DEFAULT_PORT,
        allow_from: Vec::new(),
        network: NetworkMode::Mirrored,
        native: None,
    };
    app::save_settings(&l, &settings).unwrap();
    assert_eq!(app::load_settings(&l).unwrap(), Some(settings));

    let mut sys = base_machine();
    let plan = host_plan(
        &l,
        &params(2299, Keepalive::Logon, false),
        &HostFacts::assumed(),
    );
    app::install(&mut sys, &view, &plan).unwrap();
    assert!(l.host_journal_path.exists());
    assert!(!l.journal_path.exists(), "the client journal is separate");
    assert!(app::ensure_not_installed(&view).is_err());
    let report = app::uninstall(&mut sys, &view, Retry::ONCE)
        .unwrap()
        .unwrap();
    assert!(!report.outcomes.is_empty());
    assert!(!l.host_journal_path.exists());
    app::remove_settings(&l);
    assert!(!l.admin_dir.exists(), "empty admin dir is removed");
    assert!(!l.admin_root.exists(), "empty admin root is removed");
    assert_eq!(sys, base_machine());
}

// frob:tests crates/goway-setup/src/host.rs::Scope.new
// frob:tests crates/goway-setup/src/host.rs::host_plan
#[test]
fn firewall_rules_default_to_private_and_domain_on_the_local_subnet() {
    let spec_of = |plan: &[Change], kind| {
        plan.iter()
            .find_map(|c| match c {
                Change::EnsureResource { kind: k, spec, .. } if *k == kind => Some(spec.clone()),
                _ => None,
            })
            .unwrap()
    };
    let plan = host_plan(
        &layout("p"),
        &params(2299, Keepalive::Logon, true),
        &HostFacts::assumed(),
    );
    for kind in [ResourceKind::FirewallRule, ResourceKind::HyperVFirewallRule] {
        let v: serde_json::Value = serde_json::from_str(&spec_of(&plan, kind)).unwrap();
        assert_eq!(v["profiles"], "Private,Domain", "{kind:?}");
        assert_eq!(
            v["remote_addresses"],
            serde_json::json!(["LocalSubnet"]),
            "{kind:?}"
        );
    }
    let mut wide = params(2299, Keepalive::Logon, true);
    wide.allow_from = vec![
        "100.64.0.0/10".into(),
        "100.64.0.0/10".into(),
        "fd7a:115c:a1e0::/48".into(),
    ];
    let plan = host_plan(&layout("p"), &wide, &HostFacts::assumed());
    let v: serde_json::Value =
        serde_json::from_str(&spec_of(&plan, ResourceKind::FirewallRule)).unwrap();
    assert_eq!(
        v["remote_addresses"],
        serde_json::json!(["LocalSubnet", "100.64.0.0/10", "fd7a:115c:a1e0::/48"])
    );
}

// frob:tests crates/goway-setup/src/host.rs::validate_allow_from
#[test]
fn allow_from_accepts_addresses_and_cidrs_and_refuses_everything_else() {
    for ok in [
        "100.64.0.0/10",
        "192.168.1.7",
        "10.0.0.0/8",
        "fd7a:115c:a1e0::/48",
        "::1",
    ] {
        assert!(host::validate_allow_from(ok).is_ok(), "{ok}");
    }
    for bad in [
        "",
        "Any",
        "LocalSubnet",
        "0.0.0.0/0",
        "::/0",
        "10.0.0.0/33",
        "fd00::/129",
        "10.0.0.0/",
        "10.0.0.0/x",
        "10.0.0/8",
        "10.0.0.0/8,10.1.0.0/16",
        "1.2.3.4'; calc",
        "example.com",
    ] {
        assert!(
            host::validate_allow_from(bad).is_err(),
            "{bad:?} must be refused"
        );
    }
    let settings = HostSettings {
        distro: "Ubuntu".into(),
        port: 2222,
        allow_from: vec!["0.0.0.0/0".into()],
        network: NetworkMode::Mirrored,
        native: None,
    };
    assert!(settings.validate(Path::new("s.json")).is_err());
}

// frob:tests crates/goway-setup/src/host.rs::validate_journal
// frob:tests crates/goway-setup/src/host.rs::expected_changes
#[test]
fn a_journal_from_before_scoping_can_still_be_uninstalled() {
    let l = layout("p");
    let settings = HostSettings {
        distro: "Ubuntu".into(),
        port: 2299,
        allow_from: Vec::new(),
        network: NetworkMode::Mirrored,
        native: None,
    };
    let legacy_fw = Change::EnsureResource {
        kind: ResourceKind::FirewallRule,
        name: "p WSL SSH 2299".into(),
        spec: r#"{"port":2299,"description":"WSL sshd; goway-setup profile p"}"#.into(),
    };
    let mut j = goway_journal::Journal::new("t");
    j.entries.push(goway_journal::Entry {
        change: legacy_fw,
        prior: goway_journal::Prior::ResourceCreated,
        reverted: false,
    });
    host::validate_journal(&j, &l, &settings, Path::new(HOME)).unwrap();
    // A rule with a different description or an extra field is not what goway wrote.
    j.entries[0].change = Change::EnsureResource {
        kind: ResourceKind::FirewallRule,
        name: "p WSL SSH 2299".into(),
        spec: r#"{"port":2299,"description":"WSL sshd; goway-setup profile p","x":1}"#.into(),
    };
    assert!(host::validate_journal(&j, &l, &settings, Path::new(HOME)).is_err());
}

// frob:tests crates/goway-setup/src/entry.rs::host_uninstall_values
// frob:tests crates/goway-setup/src/entry.rs::host_uninstall_string
// frob:tests crates/goway-setup/src/entry.rs::host_display_name
// frob:tests crates/goway-setup/src/host.rs::host_plan
#[test]
fn the_host_plan_registers_its_own_add_remove_programs_entry_running_the_protected_copy() {
    use goway_journal::RegValue;
    let l = layout("goway-test");
    let plan = host_plan(
        &l,
        &params(2299, Keepalive::Logon, true),
        &HostFacts::assumed(),
    );
    assert_eq!(
        l.host_uninstall_key,
        r"HKLM\Software\Microsoft\Windows\CurrentVersion\Uninstall\goway-test-host"
    );
    assert!(matches!(&plan[0], Change::EnsureRegKey { key } if *key == l.host_uninstall_key));
    let value = |name: &str| {
        plan.iter().find_map(|c| match c {
            Change::SetRegistryValue {
                key,
                name: n,
                value,
            } if *key == l.host_uninstall_key && n == name => Some(value.clone()),
            _ => None,
        })
    };
    assert_eq!(
        value("DisplayName"),
        Some(RegValue::String(
            "goway helper (host, profile goway-test)".into()
        ))
    );
    let RegValue::String(uninstall) = value("UninstallString").unwrap() else {
        panic!("UninstallString is a string");
    };
    let protected = goway_setup::admin::protected_exe(&l.admin_dir);
    assert_eq!(
        uninstall,
        format!(
            "\"{}\" uninstall --host --profile goway-test",
            protected.display()
        )
    );
    assert!(
        !uninstall.contains("Programs"),
        "never the user-writable client copy"
    );
    assert_eq!(value("NoModify"), Some(RegValue::Dword(1)));
    let default = layout("goway");
    assert_eq!(
        goway_setup::entry::host_display_name(&default.profile),
        "goway helper (host)"
    );
}

// frob:tests crates/goway-setup/src/host.rs::validate_allow_from_with
#[test]
fn allow_from_refuses_wide_and_any_like_ranges_unless_allow_wide_and_never_any() {
    use host::validate_allow_from_with as v;
    for wide_bad in [
        "0.0.0.0/1",
        "128.0.0.0/1",
        "64.0.0.0/2",
        "10.0.0.0/7",
        "2000::/3",
        "fc00::/7",
        "fd00::/15",
    ] {
        assert!(v(wide_bad, false).is_err(), "{wide_bad} needs --allow-wide");
    }
    for wide_ok in [
        "128.0.0.0/1",
        "64.0.0.0/2",
        "10.0.0.0/7",
        "2000::/3",
        "fc00::/7",
    ] {
        assert!(v(wide_ok, true).is_ok(), "{wide_ok} with --allow-wide");
    }
    for never in [
        "0.0.0.0",
        "0.0.0.0/1",
        "0.0.0.0/8",
        "0.1.2.3",
        "0.0.0.0/0",
        "::",
        "::/16",
        "::/1",
        "224.0.0.0/4",
        "239.1.1.1",
        "240.0.0.0/4",
        "255.255.255.255",
    ] {
        assert!(v(never, true).is_err(), "{never} is never accepted");
        assert!(v(never, false).is_err(), "{never} is never accepted");
    }
    for fine in [
        "10.0.0.0/8",
        "172.16.0.0/12",
        "192.168.0.0/16",
        "100.64.0.0/10",
        "fd00::/16",
        "fd7a:115c:a1e0::/48",
        "8.8.8.8",
    ] {
        assert!(v(fine, false).is_ok(), "{fine}");
    }
    // Replaying saved settings accepts a deliberately wide range but not an any-range.
    let mut settings = HostSettings {
        distro: "Ubuntu".into(),
        port: 2222,
        allow_from: vec!["128.0.0.0/1".into()],
        network: NetworkMode::Mirrored,
        native: None,
    };
    assert!(settings.validate(Path::new("s.json")).is_ok());
    settings.allow_from = vec!["0.0.0.0/1".into()];
    assert!(settings.validate(Path::new("s.json")).is_err());
}

// frob:tests crates/goway-setup/src/host.rs::validate_distro
#[test]
fn a_distro_name_may_not_look_like_a_wsl_option() {
    for bad in ["-d", "--shutdown", "-", "-x"] {
        assert!(host::validate_distro(bad).is_err(), "{bad}");
    }
    for ok in ["Ubuntu", "Ubuntu-22.04", "a-b", "x_y.z"] {
        assert!(host::validate_distro(ok).is_ok(), "{ok}");
    }
}

// frob:tests crates/goway-setup/src/host.rs::check_boot_keepalive
#[test]
fn boot_keepalive_on_an_administrator_needs_interop_off_or_an_explicit_flag() {
    use goway_setup::error::SetupError;
    use goway_setup::host::{HostFacts, Keepalive, check_boot_keepalive};
    let admin = HostFacts {
        admin_account: true,
        ..HostFacts::assumed()
    };
    assert!(matches!(
        check_boot_keepalive(Keepalive::Boot, &admin, false),
        Err(SetupError::ElevatedWslRefused)
    ));
    assert!(check_boot_keepalive(Keepalive::Boot, &admin, true).is_ok());
    assert!(check_boot_keepalive(Keepalive::Logon, &admin, false).is_ok());
    let off = HostFacts {
        interop_disabled: true,
        ..admin.clone()
    };
    assert!(check_boot_keepalive(Keepalive::Boot, &off, false).is_ok());
    let user = HostFacts::assumed();
    assert!(check_boot_keepalive(Keepalive::Boot, &user, false).is_ok());
}

// frob:tests crates/goway-setup/src/host.rs::host_plan
#[test]
fn an_old_boot_only_keepalive_is_replaced_through_the_journal_and_undo_restores_it() {
    let mut sys = base_machine();
    let task = (
        ResourceKind::ScheduledTask,
        "goway-test WSL Keepalive".to_owned(),
    );
    sys.resources.insert(task.clone(), "boot-only xml".into());
    sys.outdated.insert(task.clone());
    let before = sys.clone();
    let plan = host_plan(
        &layout("goway-test"),
        &params(2299, Keepalive::Logon, false),
        &HostFacts::assumed(),
    );
    let mut journal = apply(&plan, &mut sys).unwrap();
    let replaced: Vec<_> = journal
        .entries
        .iter()
        .filter(|e| {
            matches!(&e.prior, Prior::ResourceReplaced { previous } if previous == "boot-only xml")
        })
        .collect();
    assert_eq!(replaced.len(), 1, "the replacement is journaled");
    assert_ne!(sys.resources[&task], "boot-only xml");
    assert!(!sys.outdated.contains(&task));
    revert(&mut journal, &mut sys).unwrap();
    assert_eq!(sys.resources[&task], "boot-only xml");
    assert_eq!(sys.resources.get(&task), before.resources.get(&task));
}

// frob:tests crates/goway-setup/src/host.rs::pick_distro
#[test]
fn the_distro_is_wsls_default_or_the_only_candidate_never_a_guess() {
    let v = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
    let pick = |names: &[&str]| host::pick_distro(&v(names));
    assert_eq!(pick(&["Ubuntu-24.04"]), Ok(Some("Ubuntu-24.04".to_owned())));
    assert_eq!(
        pick(&["docker-desktop", "Debian"]),
        Ok(Some("Debian".to_owned()))
    );
    assert_eq!(
        pick(&["Debian", "Ubuntu"]),
        Ok(Some("Debian".to_owned())),
        "the default is listed first"
    );
    assert_eq!(pick(&["docker-desktop"]), Ok(None));
    assert_eq!(pick(&[]), Ok(None));
    assert_eq!(
        pick(&["docker-desktop", "Ubuntu", "Debian"]),
        Err(host::DistroPick::Ambiguous(v(&["Ubuntu", "Debian"])))
    );
}

// frob:tests crates/goway-setup/src/host.rs::validate_journal
#[test]
fn the_journaled_goway_wrapper_is_accepted_by_the_elevated_uninstall() {
    use goway_setup::hostsys::{goway_wrapper, legacy_goway_wrapper};
    let layout = layout("p");
    let settings = HostSettings {
        distro: "Ubuntu".into(),
        port: DEFAULT_PORT,
        allow_from: Vec::new(),
        network: NetworkMode::Mirrored,
        native: None,
    };
    let target = format!(
        "/mnt{}",
        layout.goway_exe.display().to_string().replace('\\', "/")
    );
    let check = |contents: String, prior: Option<String>, path: &str| {
        let mut journal = goway_journal::Journal::new("t");
        for (change, prior) in [
            (
                Change::WriteFile {
                    path: path.into(),
                    contents,
                },
                Prior::File { contents: prior },
            ),
            (
                Change::SetUnixMode {
                    path: path.into(),
                    mode: 0o755,
                },
                Prior::Mode { mode: 0o644 },
            ),
        ] {
            journal.entries.push(goway_journal::Entry {
                change,
                prior,
                reverted: false,
            });
        }
        host::validate_journal(&journal, &layout, &settings, Path::new(HOME)).is_ok()
    };
    let link = "/usr/local/bin/goway";
    let wrapper = goway_wrapper(&target);
    let old = legacy_goway_wrapper(&target);
    assert!(check(wrapper.clone(), None, link));
    assert!(check(old.clone(), None, link), "a journal from 0.2.x");
    assert!(
        check(wrapper.clone(), Some(old), link),
        "an upgraded wrapper"
    );
    assert!(!check(wrapper.clone(), None, "/etc/passwd"));
    assert!(!check(goway_wrapper("/tmp/evil"), None, link));
    assert!(!check(
        goway_wrapper(&format!("/tmp/../{target}")),
        None,
        link
    ));
    assert!(!check("#!/bin/sh\nrm -rf /\n".into(), None, link));
    assert!(!check(wrapper, Some("#!/bin/sh\nrm -rf /\n".into()), link));
}
