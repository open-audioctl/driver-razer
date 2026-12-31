use super::*;

use open_audioctl_contract::{
    AudioDeviceDriver, ControlPayload, DiscoveredDevice, DiscoveredTransport, MetricState,
    ProgressState,
};
use open_audioctl_driver_runtime::FirmwareJobState;
use open_audioctl_razer::RAZER_V4_BLE_SERVICE_UUID;

use crate::RazerDriver;
use crate::fixture::FixtureDeviceState;
use crate::i18n::load_catalog;
use crate::transports::BackendKind;

fn sample_candidates() -> Vec<DiscoveredDevice> {
    vec![
        DiscoveredDevice {
            endpoint_id: "usb:1532:0a61:1-1:if3".to_owned(),
            transport: DiscoveredTransport::UsbHid {
                address: "usb:1532:0a61".to_owned(),
                vid: 0x1532,
                pid: 0x0a61,
                serial: None,
                sysfs_port: Some("1-1".to_owned()),
                interface_number: Some(3),
                usage_pages: vec![0xFF14],
                product: Some("Razer Hammerhead V3 HyperSpeed".to_owned()),
                path: None,
            },
        },
        DiscoveredDevice {
            endpoint_id: "bt:00:11:22:33:44:55".to_owned(),
            transport: DiscoveredTransport::Bluetooth {
                address: "00:11:22:33:44:55".to_owned(),
                name: "RZR HHV3".to_owned(),
                alias: Some("Razer Hammerhead V3 HyperSpeed".to_owned()),
                modalias: Some("bluetooth:v0094p0004d0100".to_owned()),
                uuids: vec![RAZER_V4_BLE_SERVICE_UUID.to_owned()],
                company_ids: Vec::new(),
                connected: true,
                paired: true,
                blocked: false,
                battery_percent: Some(95),
            },
        },
        DiscoveredDevice {
            endpoint_id: "usb:1532:0a63:1-2:if0".to_owned(),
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
        },
    ]
}

fn make_session(
    candidates: Vec<DiscoveredDevice>,
    events: EventSink,
    enable_background_poll: bool,
) -> (RazerSession, Arc<Mutex<FixtureDeviceState>>, MatchedDevice) {
    let state = Arc::new(Mutex::new(FixtureDeviceState::default()));
    let driver = RazerDriver::with_fixture_state(Arc::clone(&state), ActiveJobTracker::new())
        .expect("fixture driver");
    let bindings = driver.probe_devices(&candidates);
    let matched = MatchedDevice {
        binding: bindings[0].clone(),
        candidates,
    };
    let matched_arc = Arc::new(Mutex::new(matched.clone()));
    let provider = Arc::new(RazerTransportProvider::new(
        BackendKind::Fixture(Arc::clone(&state)),
        Arc::clone(&matched_arc),
    ));
    let catalog = Arc::new(load_catalog().expect("catalog"));
    let session = RazerSession::new(
        matched.binding.descriptor.clone(),
        matched_arc,
        catalog,
        provider,
        events,
        ActiveJobTracker::new(),
        enable_background_poll,
    );
    (session, state, matched)
}

#[tokio::test]
async fn fw_cancel_signals_flag_without_clearing_active_progress_until_task_exits() {
    let (mut session, _state, _matched) =
        make_session(sample_candidates(), EventSink::noop(), false);
    let en = Locale::english();

    // Simulate an active, cancellable FOTA task holding the RACE HID device.
    let cancel_flag = CancelFlag::new();
    session.shared_lock().active_cancel = Some(cancel_flag.clone());
    session
        .progress
        .update(FirmwareJobState::Transferring, 45, "transferring", None);

    // Request cancellation via invoke_action.
    let snap = session
        .invoke_action(
            "fw_cancel",
            ActionInput::default(),
            Confirmation::Unconfirmed,
            &en,
        )
        .await
        .expect("fw_cancel succeeds while cancellable");
    assert!(
        cancel_flag.is_cancelled(),
        "fw_cancel must signal CancelFlag"
    );
    assert!(
        session.progress.snapshot().state.is_active(),
        "progress must remain active until background flash task observes cancel and exits"
    );
    assert_eq!(
        session.progress.snapshot().state,
        FirmwareJobState::Transferring
    );
    assert!(matches!(snap, Snapshot::Section(s) if s.section_id == "firmware"));

    // Concurrent set_control and fw_install remain blocked with Busy until the flash task exits.
    let set_err = session
        .set_control(
            "mode",
            ControlValue::String("anc".to_owned()),
            Confirmation::Unconfirmed,
            &en,
        )
        .await
        .expect_err("set_control must remain Busy while flash task is exiting");
    assert_eq!(set_err.code, ContractErrorCode::Busy);

    let install_err = session
        .invoke_action(
            "fw_install",
            ActionInput {
                option: Some("auto".to_owned()),
                local_file: None,
            },
            Confirmation::Confirmed,
            &en,
        )
        .await
        .expect_err("concurrent fw_install must remain blocked until flash task exits");
    assert!(
        matches!(
            install_err.code,
            ContractErrorCode::Busy | ContractErrorCode::ReadOnly
        ),
        "unexpected error code: {:?}",
        install_err.code
    );

    // Once the background flash task finishes cleanup, it transitions progress to Cancelled.
    session.progress.cancel();
    assert_eq!(
        session.progress.snapshot().state,
        FirmwareJobState::Cancelled
    );
    assert!(!session.progress.snapshot().state.is_active());

    session.close().await;
}

#[tokio::test]
async fn active_fota_guards_v4_hid_on_reads_and_returns_busy_on_set_control() {
    let (mut session, state, _matched) =
        make_session(sample_candidates(), EventSink::noop(), false);
    let en = Locale::english();

    // Warm caches while idle.
    let _ = session.read_overview(&en).await.expect("initial overview");
    let _ = session
        .read_section("noise", &en)
        .await
        .expect("initial noise");
    let _ = session.read_section("eq", &en).await.expect("initial eq");
    let _ = session
        .read_section("speech", &en)
        .await
        .expect("initial speech");
    let _ = session
        .read_section("device", &en)
        .await
        .expect("initial device");

    let (opens_before, cmds_before) = {
        let g = state.lock().expect("lock");
        assert!(g.v4_hid_opens > 0);
        assert!(g.v4_command_count > 0);
        (g.v4_hid_opens, g.v4_command_count)
    };

    // Mark FOTA active (simulating RACE HID flashing over /dev/hidraw3).
    session
        .progress
        .update(FirmwareJobState::Transferring, 50, "transferring", None);

    let ov = session
        .read_overview(&en)
        .await
        .expect("cached overview during active FOTA");
    assert!(!ov.writable);
    assert!(ov.notices.iter().any(|n| n.id == "firmware_operation"));
    assert!(
        ov.metrics
            .iter()
            .any(|m| m.id == "battery_left" && m.state == MetricState::Cached)
    );

    let metrics = session
        .read_metrics(&en)
        .await
        .expect("cached metrics during active FOTA");
    assert_eq!(metrics.len(), 3);
    assert_eq!(metrics[0].state, MetricState::Cached);

    let noise = session
        .read_section("noise", &en)
        .await
        .expect("cached noise section during active FOTA");
    assert!(!noise.groups[0].controls[0].writable);

    let _ = session
        .read_section("eq", &en)
        .await
        .expect("cached eq section");
    let _ = session
        .read_section("speech", &en)
        .await
        .expect("cached speech section");
    let _ = session
        .read_section("device", &en)
        .await
        .expect("cached device section");

    let fw = session
        .read_section("firmware", &en)
        .await
        .expect("live firmware progress section");
    let prog_pct = fw
        .groups
        .iter()
        .flat_map(|g| g.controls.iter())
        .find_map(|c| match &c.payload {
            ControlPayload::Progress { state, percent, .. } if c.id == "fw_progress" => {
                assert_eq!(*state, ProgressState::Running);
                Some(*percent)
            }
            _ => None,
        })
        .expect("fw_progress present");
    assert_eq!(prog_pct, 50);

    // set_control must reject with Busy (not ReadOnly) and touch zero HID transports.
    let err = session
        .set_control(
            "mode",
            ControlValue::String("anc".to_owned()),
            Confirmation::Unconfirmed,
            &en,
        )
        .await
        .expect_err("set_control must fail with Busy during active FOTA");
    assert_eq!(err.code, ContractErrorCode::Busy);

    let (opens_after, cmds_after) = {
        let g = state.lock().expect("lock");
        (g.v4_hid_opens, g.v4_command_count)
    };
    assert_eq!(
        opens_after, opens_before,
        "active FOTA must perform ZERO V4 HID opens"
    );
    assert_eq!(
        cmds_after, cmds_before,
        "active FOTA must perform ZERO V4 HID commands"
    );

    session.close().await;
}

#[tokio::test]
async fn update_endpoints_dedups_unchanged_probes_and_emits_on_real_change() {
    let events = Arc::new(Mutex::new(Vec::<RpcEvent>::new()));
    let events_c = Arc::clone(&events);
    let sink = EventSink::new(move |ev| events_c.lock().expect("lock").push(ev));

    let candidates = sample_candidates();
    let (mut session, _state, matched) = make_session(candidates.clone(), sink, false);

    // Identical MatchedDevice (no-op probe cycle) -> zero overview_changed events.
    session
        .update_endpoints(&matched)
        .await
        .expect("no-op update_endpoints");
    assert!(
        events.lock().expect("lock").is_empty(),
        "unchanged endpoints must not emit redundant overview_changed"
    );

    // Reordered identical candidates/endpoint_ids -> still no-op.
    let mut reordered = matched.clone();
    reordered.binding.endpoint_ids.reverse();
    reordered.candidates.reverse();
    session
        .update_endpoints(&reordered)
        .await
        .expect("reordered no-op update_endpoints");
    assert!(
        events.lock().expect("lock").is_empty(),
        "reordered identical endpoints must not emit overview_changed"
    );

    // Removing charging case -> real change -> emits overview_changed.
    let driver = RazerDriver::fixture(None).expect("driver");
    let without_case = MatchedDevice {
        binding: driver.probe_devices(&candidates[..2])[0].clone(),
        candidates: candidates[..2].to_vec(),
    };
    session
        .update_endpoints(&without_case)
        .await
        .expect("real update_endpoints");
    assert_eq!(
        events
            .lock()
            .expect("lock")
            .iter()
            .filter(|ev| matches!(ev, RpcEvent::OverviewChanged { .. }))
            .count(),
        1
    );

    session.close().await;
}

#[tokio::test]
async fn sync_background_monitor_replaces_finished_join_handle() {
    let (mut session, _state, _matched) =
        make_session(sample_candidates(), EventSink::noop(), true);
    session.stop_background_monitor();

    // Install an already-finished task handle to simulate a prior monitor exit.
    let finished_handle = tokio::spawn(async {});
    while !finished_handle.is_finished() {
        tokio::task::yield_now().await;
    }
    session.monitor_task = Some(finished_handle);

    // sync_background_monitor must clear the finished handle and spawn a live monitor.
    session.sync_background_monitor();
    assert!(
        session
            .monitor_task
            .as_ref()
            .is_some_and(|h| !h.is_finished()),
        "sync_background_monitor must replace a finished monitor JoinHandle"
    );
    assert!(session.monitor_stop.is_some());

    session.close().await;
    assert!(session.monitor_task.is_none());
}
