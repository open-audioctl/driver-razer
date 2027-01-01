//! Strict Draft 2020-12 v1 conformance, multi-transport binding, hotplug, and pre-I/O
//! safety gate tests for `open-audioctl-driver-razer`.

use std::sync::{Arc, Mutex};

use open_audioctl_conformance::{validate_manifest_toml, verify_driver_conformance};
use std::time::Instant;

use open_audioctl_airoha::HEADER_SIZE;
use open_audioctl_contract::{
    ActionInput, AudioDeviceDriver, Confirmation, ContractErrorCode, ControlPayload, ControlValue,
    CurveEdit, CurveValueItem, DiscoveredDevice, DiscoveredTransport, EventSink, Locale,
    MatchedDevice, RpcEvent,
};
use open_audioctl_driver_razer::RazerDriver;
use open_audioctl_driver_razer::fixture::FixtureDeviceState;
use open_audioctl_driver_razer::i18n::load_catalog;
use open_audioctl_driver_razer::snapshots::{SnapshotContext, build_firmware_section};
use open_audioctl_driver_razer::transports::ResolvedEndpoints;
use open_audioctl_driver_runtime::{ActiveJobTracker, FirmwareJobState, FirmwareProgressSnapshot};
use open_audioctl_razer::{EQ_BAND_FREQS_HZ, RAZER_V4_BLE_SERVICE_UUID};
use sha2::{Digest, Sha256};

const MANIFEST_TOML: &str = include_str!("../../manifest.toml");

fn dongle_candidate(endpoint_id: &str, interface_number: u8) -> DiscoveredDevice {
    DiscoveredDevice {
        endpoint_id: endpoint_id.to_owned(),
        transport: DiscoveredTransport::UsbHid {
            address: "usb:1532:0a61".to_owned(),
            vid: 0x1532,
            pid: 0x0a61,
            serial: None,
            sysfs_port: Some("1-1".to_owned()),
            interface_number: Some(interface_number),
            usage_pages: vec![0xFF14],
            product: Some("Razer Hammerhead V3 HyperSpeed".to_owned()),
            path: None,
        },
    }
}

fn bt_candidate(endpoint_id: &str, address: &str, connected: bool) -> DiscoveredDevice {
    DiscoveredDevice {
        endpoint_id: endpoint_id.to_owned(),
        transport: DiscoveredTransport::Bluetooth {
            address: address.to_owned(),
            name: "RZR HHV3".to_owned(),
            alias: Some("Razer Hammerhead V3 HyperSpeed".to_owned()),
            modalias: Some("bluetooth:v0094p0004d0100".to_owned()),
            uuids: vec![RAZER_V4_BLE_SERVICE_UUID.to_owned()],
            company_ids: Vec::new(),
            connected,
            paired: true,
            blocked: false,
            battery_percent: Some(95),
        },
    }
}

fn case_candidate(endpoint_id: &str) -> DiscoveredDevice {
    DiscoveredDevice {
        endpoint_id: endpoint_id.to_owned(),
        transport: DiscoveredTransport::UsbHid {
            address: "usb:1532:0a63".to_owned(),
            vid: 0x1532,
            pid: 0x0a63,
            serial: None,
            sysfs_port: Some("1-2".to_owned()),
            interface_number: Some(0),
            usage_pages: vec![0xFF00],
            product: Some("Razer Hammerhead V3 Charging Case".to_owned()),
            path: None,
        },
    }
}

#[tokio::test]
async fn razer_driver_passes_strict_v1_conformance_with_real_manifest() {
    let driver = RazerDriver::fixture(None).expect("fixture driver");
    let candidates = vec![
        dongle_candidate("usb:1532:0a61:1-1:if3", 3),
        bt_candidate("bt:00:11:22:33:44:55", "00:11:22:33:44:55", true),
        case_candidate("usb:1532:0a63:1-2:if0"),
    ];

    verify_driver_conformance(&driver, MANIFEST_TOML, &candidates)
        .await
        .expect("razer driver must pass strict Draft 2020-12 v1 conformance");
}

#[test]
fn bluetooth_probe_requires_a_live_endpoint_and_consistent_model_evidence() {
    const FULL: &str = "Razer Hammerhead V3 HyperSpeed";
    const A2DP: &str = "0000110B-0000-1000-8000-00805F9B34FB";
    const HFP: &str = "0000111e-0000-1000-8000-00805f9b34fb";
    const HSP: &str = "00001108-0000-1000-8000-00805f9b34fb";
    const V4: &str = "52401523-F97C-7F90-0E7F-6C6F4E36DB1C";
    let driver = RazerDriver::fixture(None).expect("fixture driver");
    let manifest = validate_manifest_toml(MANIFEST_TOML).expect("manifest");

    let candidate = |original: &str, services: &[&str], nickname: &str| {
        let mut device = bt_candidate("bt:00:11:22:33:44:55", "00:11:22:33:44:55", true);
        let DiscoveredTransport::Bluetooth {
            name, alias, uuids, ..
        } = &mut device.transport
        else {
            unreachable!()
        };
        original.clone_into(name);
        *alias = Some(nickname.to_owned());
        *uuids = services.iter().copied().map(str::to_owned).collect();
        device
    };

    for (name, uuid) in [(FULL, A2DP), ("rzr hhv3", HFP), ("RZR HHV3", HSP), ("", V4)] {
        let device = candidate(name, &[uuid], "My earbuds");
        assert!(manifest.matches(&device), "prefilter: {device:?}");
        let bindings = driver.probe_devices(&[device]);
        assert_eq!(bindings.len(), 1, "{name} / {uuid}");
        assert_eq!(bindings[0].descriptor.model, "hammerhead-v3-hyperspeed");
    }

    assert!(!manifest.matches(&candidate("Razer Hammerhead V2", &[A2DP], "My earbuds")));
    assert!(!manifest.matches(&candidate(FULL, &[], FULL)));

    let mut blocked = candidate(FULL, &[V4], FULL);
    if let DiscoveredTransport::Bluetooth { blocked, .. } = &mut blocked.transport {
        *blocked = true;
    }
    for device in [
        candidate("Razer Hammerhead", &[A2DP], FULL),
        candidate("Razer Hammerhead V2", &[V4, HFP], FULL),
        candidate("Razer Hammerhead V3 HyperSpeed Pro", &[A2DP], FULL),
        candidate("RZR HHV30", &[HFP], FULL),
        candidate("Unknown", &[A2DP], FULL),
        candidate("", &[HSP], FULL),
        candidate(FULL, &[], FULL),
        candidate(FULL, &["110b"], FULL),
        bt_candidate("bt:00:11:22:33:44:55", "00:11:22:33:44:55", false),
        blocked,
    ] {
        let bindings = driver.probe_devices(std::slice::from_ref(&device));
        assert!(bindings.is_empty(), "{device:?}");
    }
}

#[test]
fn probe_distinguishes_composite_dongles_and_standalone_charging_case() {
    let driver = RazerDriver::fixture(None).expect("fixture driver");
    let manifest = validate_manifest_toml(MANIFEST_TOML).expect("manifest");
    let mut second = dongle_candidate("usb:1532:0a61:1-3:if3", 3);
    if let DiscoveredTransport::UsbHid { sysfs_port, .. } = &mut second.transport {
        *sysfs_port = Some("1-3".to_owned());
    }
    let composite = dongle_candidate("usb:1532:0a61:1-1:if0", 0);
    let mut unknown = dongle_candidate("usb:1532:0a61:1-1:unknown", 3);
    if let DiscoveredTransport::UsbHid {
        interface_number, ..
    } = &mut unknown.transport
    {
        *interface_number = None;
    }
    let first = dongle_candidate("usb:1532:0a61:1-1:if3", 3);
    assert!(!manifest.matches(&composite));
    assert!(!manifest.matches(&unknown));
    assert!(manifest.matches(&first));
    let bindings = driver.probe_devices(&[composite, first, unknown, second]);
    assert_eq!(bindings.len(), 2);
    assert_ne!(bindings[0].descriptor.id, bindings[1].descriptor.id);
    for id in ["usb:1532:0a61:1-1:if3", "usb:1532:0a61:1-3:if3"] {
        assert!(
            bindings
                .iter()
                .any(|b| b.background && b.endpoint_ids == [id])
        );
    }

    let case = case_candidate("usb:1532:0a63:1-2:if0");
    assert!(manifest.matches(&case));
    let bindings = driver.probe_devices(std::slice::from_ref(&case));
    assert_eq!(bindings.len(), 1);
    assert!(!bindings[0].background);
    let endpoints = ResolvedEndpoints::from_matched(&MatchedDevice {
        binding: bindings.into_iter().next().expect("case binding"),
        candidates: vec![case],
    });
    assert_eq!(
        endpoints.case_endpoint_id.as_deref(),
        Some("usb:1532:0a63:1-2:if0")
    );
    assert!(endpoints.usb_endpoint_id.is_none());
    assert!(endpoints.bt_mac.is_none());
}

#[test]
fn probe_devices_binds_unambiguous_multi_transport_with_background_and_separates_ambiguous() {
    let driver = RazerDriver::fixture(None).expect("fixture driver");

    // Unambiguous dongle + BT + case -> single binding with background = true.
    let unified = driver.probe_devices(&[
        dongle_candidate("usb:1532:0a61:1-1:if3", 3),
        bt_candidate("bt:00:11:22:33:44:55", "00:11:22:33:44:55", true),
        case_candidate("usb:1532:0a63:1-2:if0"),
    ]);
    assert_eq!(unified.len(), 1);
    assert!(unified[0].background);
    assert_eq!(unified[0].endpoint_ids.len(), 3);

    // BT-only -> single binding with background = false.
    let bt_only = driver.probe_devices(&[bt_candidate(
        "bt:00:11:22:33:44:55",
        "00:11:22:33:44:55",
        true,
    )]);
    assert_eq!(bt_only.len(), 1);
    assert!(!bt_only[0].background);

    // Wrong dongle interface -> zero bindings.
    assert_eq!(
        driver
            .probe_devices(&[dongle_candidate("usb:1532:0a61:1-1:if2", 2)])
            .len(),
        0
    );

    // Ambiguous (1 dongle + 2 BT headsets) -> kept strictly separate with distinct device IDs.
    let ambiguous = driver.probe_devices(&[
        dongle_candidate("usb:1532:0a61:1-1:if3", 3),
        bt_candidate("bt:00:11:22:33:44:55", "00:11:22:33:44:55", true),
        bt_candidate("bt:00:11:22:33:44:66", "00:11:22:33:44:66", true),
    ]);
    assert_eq!(ambiguous.len(), 3);
    assert_ne!(ambiguous[0].descriptor.id, ambiguous[1].descriptor.id);
    assert_ne!(ambiguous[1].descriptor.id, ambiguous[2].descriptor.id);
    assert!(ambiguous[0].background);
    assert!(!ambiguous[1].background);
    assert!(!ambiguous[2].background);
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end pre-I/O safety gate, curve edit, route_changed, and hotplug verification"
)]
async fn pre_io_safety_gates_emit_zero_writes_and_input_source_emits_route_changed() {
    let state = Arc::new(Mutex::new(FixtureDeviceState::default()));
    let driver = RazerDriver::with_fixture_state(Arc::clone(&state), ActiveJobTracker::new())
        .expect("fixture driver");
    let candidates = vec![
        dongle_candidate("usb:1532:0a61:1-1:if3", 3),
        bt_candidate("bt:00:11:22:33:44:55", "00:11:22:33:44:55", true),
        case_candidate("usb:1532:0a63:1-2:if0"),
    ];
    let bindings = driver.probe_devices(&candidates);
    let matched = MatchedDevice {
        binding: bindings[0].clone(),
        candidates: candidates.clone(),
    };

    let events_seen = Arc::new(Mutex::new(Vec::<RpcEvent>::new()));
    let events_c = Arc::clone(&events_seen);
    let sink = EventSink::new(move |ev| events_c.lock().expect("lock").push(ev));

    let mut session = driver.open_session(&matched, sink).await.expect("session");
    let en = Locale::english();

    // Stale EQ curve revision -> PreconditionFailed, zero writes.
    let stale_curve = ControlValue::Curve(CurveEdit {
        revision: "stale-rev".to_owned(),
        bands: EQ_BAND_FREQS_HZ
            .iter()
            .map(|hz| CurveValueItem {
                id: hz.to_string(),
                value: 0,
            })
            .collect(),
        extra_sliders: Vec::new(),
    });
    let err = session
        .set_control("eq_curve", stale_curve, Confirmation::Confirmed, &en)
        .await
        .expect_err("stale revision must fail");
    assert_eq!(err.code, ContractErrorCode::PreconditionFailed);
    assert_eq!(state.lock().expect("lock").written_commands.len(), 0);

    // Unconfirmed fw_install and fw_install_case -> ConfirmationRequired, zero writes.
    let err = session
        .invoke_action(
            "fw_install",
            ActionInput {
                option: Some("auto".to_owned()),
                local_file: None,
            },
            Confirmation::Unconfirmed,
            &en,
        )
        .await
        .expect_err("unconfirmed fw_install must fail");
    assert_eq!(err.code, ContractErrorCode::ConfirmationRequired);

    let err = session
        .invoke_action(
            "fw_install_case",
            ActionInput {
                option: Some("case".to_owned()),
                local_file: None,
            },
            Confirmation::Unconfirmed,
            &en,
        )
        .await
        .expect_err("unconfirmed fw_install_case must fail");
    assert_eq!(err.code, ContractErrorCode::ConfirmationRequired);

    // Reject selecting "case" under fw_install -> InvalidArgs.
    let err = session
        .invoke_action(
            "fw_install",
            ActionInput {
                option: Some("case".to_owned()),
                local_file: None,
            },
            Confirmation::Confirmed,
            &en,
        )
        .await
        .expect_err("case option under fw_install must fail");
    assert_eq!(err.code, ContractErrorCode::InvalidArgs);
    assert_eq!(state.lock().expect("lock").written_commands.len(), 0);

    // Read EQ section and verify valid revision write works.
    let eq_sec = session.read_section("eq", &en).await.expect("eq section");
    let rev = eq_sec
        .groups
        .iter()
        .flat_map(|g| g.controls.iter())
        .find_map(|c| match &c.payload {
            ControlPayload::Curve { revision, .. } if c.id == "eq_curve" => Some(revision.clone()),
            _ => None,
        })
        .expect("eq_curve revision");
    let valid_curve = ControlValue::Curve(CurveEdit {
        revision: rev,
        bands: EQ_BAND_FREQS_HZ
            .iter()
            .map(|hz| CurveValueItem {
                id: hz.to_string(),
                value: 2,
            })
            .collect(),
        extra_sliders: Vec::new(),
    });
    session
        .set_control("eq_curve", valid_curve, Confirmation::Unconfirmed, &en)
        .await
        .expect("valid eq_curve write");
    assert_eq!(state.lock().expect("lock").written_commands.len(), 1);

    // Switching input_source without confirmation -> ConfirmationRequired, zero new writes.
    let writes_before_unconf = state.lock().expect("lock").written_commands.len();
    let err = session
        .set_control(
            "input_source",
            ControlValue::String("bluetooth".to_owned()),
            Confirmation::Unconfirmed,
            &en,
        )
        .await
        .expect_err("unconfirmed input_source switch must fail");
    assert_eq!(err.code, ContractErrorCode::ConfirmationRequired);
    assert_eq!(
        state.lock().expect("lock").written_commands.len(),
        writes_before_unconf
    );

    // Confirmed input_source switch succeeds and emits RpcEvent::RouteChanged to BT endpoint.
    session
        .set_control(
            "input_source",
            ControlValue::String("bluetooth".to_owned()),
            Confirmation::Confirmed,
            &en,
        )
        .await
        .expect("confirmed switch to bt");
    assert!(events_seen.lock().expect("lock").iter().any(|ev| matches!(
        ev,
        RpcEvent::RouteChanged { endpoint_id, .. }
            if endpoint_id.as_deref() == Some("bt:00:11:22:33:44:55")
    )));

    // Hotplug update_endpoints removing case cleanly refreshes session.
    let without_case = MatchedDevice {
        binding: driver.probe_devices(&candidates[..2])[0].clone(),
        candidates: candidates[..2].to_vec(),
    };
    session
        .update_endpoints(&without_case)
        .await
        .expect("update_endpoints");
    let fw_sec = session
        .read_section("firmware", &en)
        .await
        .expect("fw section");
    let case_ctrl = fw_sec
        .groups
        .iter()
        .flat_map(|g| g.controls.iter())
        .find(|c| c.id == "fw_install_case")
        .expect("fw_install_case");
    assert!(!case_ctrl.writable);

    session.close().await;
}

#[tokio::test]
async fn eq_curve_refreshes_live_hardware_state_and_rejects_out_of_band_stale_revision() {
    let state = Arc::new(Mutex::new(FixtureDeviceState::default()));
    let driver = RazerDriver::with_fixture_state(Arc::clone(&state), ActiveJobTracker::new())
        .expect("fixture driver");
    let candidates = vec![dongle_candidate("usb:1532:0a61:1-1:if3", 3)];
    let bindings = driver.probe_devices(&candidates);
    let matched = MatchedDevice {
        binding: bindings[0].clone(),
        candidates,
    };
    let mut session = driver
        .open_session(&matched, EventSink::noop())
        .await
        .expect("session");
    let en = Locale::english();

    // Populate session cache by reading EQ section.
    let eq_sec = session.read_section("eq", &en).await.expect("eq section");
    let old_rev = eq_sec
        .groups
        .iter()
        .flat_map(|g| g.controls.iter())
        .find_map(|c| match &c.payload {
            ControlPayload::Curve { revision, .. } if c.id == "eq_curve" => Some(revision.clone()),
            _ => None,
        })
        .expect("eq_curve revision");

    // Mutate hardware EQ bands out-of-band (e.g. from mobile app) without calling read_section.
    state.lock().expect("lock").eq_bands[0] = 0x86;

    let stale_edit = ControlValue::Curve(CurveEdit {
        revision: old_rev,
        bands: EQ_BAND_FREQS_HZ
            .iter()
            .map(|hz| CurveValueItem {
                id: hz.to_string(),
                value: 1,
            })
            .collect(),
        extra_sliders: Vec::new(),
    });
    let err = session
        .set_control("eq_curve", stale_edit, Confirmation::Unconfirmed, &en)
        .await
        .expect_err("stale revision after out-of-band hardware change must fail");
    assert_eq!(err.code, ContractErrorCode::PreconditionFailed);
    assert_eq!(state.lock().expect("lock").written_commands.len(), 0);

    session.close().await;
}

#[test]
fn firmware_progress_errors_resolve_localized_messages_in_en_and_ru() {
    let catalog = load_catalog().expect("catalog");
    let en = catalog.for_locale(&Locale::english());
    let ru = catalog.for_locale(&Locale::parse("ru_RU.UTF-8"));
    let driver = RazerDriver::fixture(None).expect("driver");
    let candidates = vec![dongle_candidate("usb:1532:0a61:1-1:if3", 3)];
    let bindings = driver.probe_devices(&candidates);
    let matched = MatchedDevice {
        binding: bindings[0].clone(),
        candidates,
    };
    let ep = ResolvedEndpoints::from_matched(&matched);

    let failed_progress = FirmwareProgressSnapshot::new(
        FirmwareJobState::Failed,
        15,
        "failed",
        None,
        Some("fw.error.verification".to_owned()),
        Instant::now(),
    );
    let ctx = SnapshotContext {
        descriptor: &matched.binding.descriptor,
        endpoints: &ep,
        fw_info: None,
        fw_progress: &failed_progress,
    };

    let en_sec = build_firmware_section(&en, &ctx).expect("en fw section");
    let ru_sec = build_firmware_section(&ru, &ctx).expect("ru fw section");
    let extract_err = |sec: &open_audioctl_contract::SectionSnapshot| -> String {
        sec.groups
            .iter()
            .flat_map(|g| g.controls.iter())
            .find_map(|c| match &c.payload {
                ControlPayload::Progress { error, .. } if c.id == "fw_progress" => error.clone(),
                _ => None,
            })
            .expect("progress error present")
    };
    let en_err = extract_err(&en_sec);
    let ru_err = extract_err(&ru_sec);
    assert_ne!(en_err, "fw.error.verification");
    assert_ne!(ru_err, "fw.error.verification");
    assert_ne!(en_err, ru_err);
    assert!(en_err.contains("verification"));
    assert!(ru_err.contains("Проверка"));
}

#[tokio::test]
async fn local_file_fw_install_validates_confirmation_first_and_rejects_ambiguous_auto_bin() {
    let driver = RazerDriver::fixture(None).expect("driver");
    let bt_only_candidates = vec![bt_candidate(
        "bt:00:11:22:33:44:55",
        "00:11:22:33:44:55",
        true,
    )];
    let bindings = driver.probe_devices(&bt_only_candidates);
    let matched = MatchedDevice {
        binding: bindings[0].clone(),
        candidates: bt_only_candidates,
    };
    let mut session = driver
        .open_session(&matched, EventSink::noop())
        .await
        .expect("session");
    let en = Locale::english();

    // Unconfirmed fw_install with nonexistent local_file must fail ConfirmationRequired BEFORE fs access.
    let err = session
        .invoke_action(
            "fw_install",
            ActionInput {
                option: Some("earbuds".to_owned()),
                local_file: Some("/nonexistent/razer-fw-does-not-exist.bin".to_owned()),
            },
            Confirmation::Unconfirmed,
            &en,
        )
        .await
        .expect_err("unconfirmed must fail before touching filesystem");
    assert_eq!(err.code, ContractErrorCode::ConfirmationRequired);

    // Confirmed fw_install with nonexistent local_file returns localized InvalidArgs immediately.
    let err = session
        .invoke_action(
            "fw_install",
            ActionInput {
                option: Some("earbuds".to_owned()),
                local_file: Some("/nonexistent/razer-fw-does-not-exist.bin".to_owned()),
            },
            Confirmation::Confirmed,
            &en,
        )
        .await
        .expect_err("missing local file must return InvalidArgs");
    assert_eq!(err.code, ContractErrorCode::InvalidArgs);

    // Confirmed Auto with a dongle-only .bin on a BT-only session must reject with InvalidArgs
    // BEFORE launching any background job.
    let dongle_candidates = vec![dongle_candidate("usb:1532:0a61:1-1:if3", 3)];
    let d_bindings = driver.probe_devices(&dongle_candidates);
    let d_matched = MatchedDevice {
        binding: d_bindings[0].clone(),
        candidates: dongle_candidates,
    };
    let mut d_session = driver
        .open_session(&d_matched, EventSink::noop())
        .await
        .expect("dongle session");

    let tmp_bad = std::env::temp_dir().join(format!(
        "open-audioctl-razer-unknown-{}.bin",
        std::process::id()
    ));
    let mut img = vec![0xFFu8; 0x1100];
    let t_bytes = b"unknown_type";
    img[HEADER_SIZE..HEADER_SIZE + 2].copy_from_slice(&0x0021u16.to_le_bytes());
    img[HEADER_SIZE + 2..HEADER_SIZE + 4]
        .copy_from_slice(&u16::try_from(t_bytes.len()).expect("len").to_le_bytes());
    let end = HEADER_SIZE + 4 + t_bytes.len();
    img[HEADER_SIZE + 4..end].copy_from_slice(t_bytes);
    img[end..end + 4].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    let digest = Sha256::digest(&img[HEADER_SIZE..]);
    img[0..32].copy_from_slice(&digest);
    std::fs::write(&tmp_bad, &img).expect("write bad bin");

    let err = d_session
        .invoke_action(
            "fw_install",
            ActionInput {
                option: Some("auto".to_owned()),
                local_file: Some(tmp_bad.to_str().expect("utf8").to_owned()),
            },
            Confirmation::Confirmed,
            &en,
        )
        .await
        .expect_err("ambiguous raw .bin under Auto must return InvalidArgs before job launch");
    assert_eq!(err.code, ContractErrorCode::InvalidArgs);

    let fw_sec = d_session
        .read_section("firmware", &en)
        .await
        .expect("firmware section");
    let prog_state = fw_sec
        .groups
        .iter()
        .flat_map(|g| g.controls.iter())
        .find_map(|c| match &c.payload {
            ControlPayload::Progress { state, .. } if c.id == "fw_progress" => Some(*state),
            _ => None,
        })
        .expect("fw_progress control");
    assert_eq!(prog_state, open_audioctl_contract::ProgressState::Idle);

    let _ = std::fs::remove_file(&tmp_bad);
    d_session.close().await;
    session.close().await;
}
