//! End-to-end `DriverRpc v1` stdio integration tests for `open-audioctl-driver-razer`.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use open_audioctl_conformance::{
    validate_device_snapshot_json, validate_metrics_json, validate_rpc_event_json,
    validate_rpc_response_json, validate_section_snapshot_json,
};
use open_audioctl_contract::{
    ContractErrorCode, DiscoveredDevice, DiscoveredTransport, DriverModelSummary, RpcEvent,
    RpcMethod, RpcResponse, RpcResult,
};
use open_audioctl_razer::RAZER_V4_BLE_SERVICE_UUID;
use serde_json::{Value, json};

fn spawn_razer_bin(args: &[&str]) -> std::process::Child {
    let bin = env!("CARGO_BIN_EXE_open-audioctl-driver-razer");
    Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn open-audioctl-driver-razer")
}

fn call_rpc(
    stdin: &mut impl Write,
    reader: &mut impl BufRead,
    req: &Value,
) -> (RpcResponse, Vec<RpcEvent>) {
    writeln!(stdin, "{req}").expect("write rpc request");
    stdin.flush().expect("flush rpc stdin");

    let mut events = Vec::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).expect("read rpc stdout");
        assert!(n > 0, "driver closed stdout before replying to {req}");
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: Value = serde_json::from_str(trimmed).expect("valid json line");
        if val.get("event").is_some() {
            let ev = validate_rpc_event_json(&val).expect("valid RpcEvent");
            events.push(ev);
            continue;
        }
        let resp = validate_rpc_response_json(&val).expect("valid RpcResponse");
        return (resp, events);
    }
}

fn dongle_candidate() -> DiscoveredDevice {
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
    }
}

fn bt_candidate() -> DiscoveredDevice {
    DiscoveredDevice {
        endpoint_id: "bt:00:11:22:33:44:55".to_owned(),
        transport: DiscoveredTransport::Bluetooth {
            address: "00:11:22:33:44:55".to_owned(),
            name: "RZR HHV3".to_owned(),
            alias: None,
            modalias: None,
            uuids: vec![RAZER_V4_BLE_SERVICE_UUID.to_owned()],
            company_ids: Vec::new(),
            connected: true,
            paired: true,
            blocked: false,
            battery_percent: Some(95),
        },
    }
}

#[test]
fn cli_models_json_and_mode_dry_run_work_offline() {
    let bin = env!("CARGO_BIN_EXE_open-audioctl-driver-razer");

    let models_out = Command::new(bin)
        .args(["models", "--json"])
        .output()
        .expect("run models --json");
    assert!(models_out.status.success());
    let models: Vec<DriverModelSummary> =
        serde_json::from_slice(&models_out.stdout).expect("valid DriverModelSummary list");
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].driver_id, "razer");
    assert_eq!(models[0].vendor, "razer");
    assert_eq!(models[0].slug, "hammerhead-v3-hyperspeed");
    assert!(!models[0].supports_mode_dry_run);
    assert_eq!(models[0].transports, vec!["usb_hid", "bluetooth"]);
    assert_eq!(models[0].modes, vec!["anc", "ambient", "off"]);

    let dry_run = Command::new(bin)
        .args(["mode-dry-run", "anc", "--json"])
        .output()
        .expect("run mode-dry-run");
    assert_eq!(dry_run.status.code(), Some(2));
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "sequential end-to-end DriverRpc v1 stdio session test"
)]
fn driver_binary_speaks_driver_rpc_v1_in_fixture_dir_mode() {
    let fixture_dir = std::env::temp_dir().join(format!(
        "open-audioctl-razer-fixture-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&fixture_dir).expect("mkdir fixture dir");

    let mut child = spawn_razer_bin(&[
        "--fixture-dir",
        fixture_dir.to_str().expect("utf8 tmp path"),
    ]);
    let mut stdin = child.stdin.take().expect("stdin");
    let mut reader = BufReader::new(child.stdout.take().expect("stdout"));

    // 1. hello
    let (hello_resp, _) = call_rpc(
        &mut stdin,
        &mut reader,
        &json!({"rpcVersion": "1.0", "id": 1, "method": "hello", "params": {}}),
    );
    let RpcResult::Hello(hello) = hello_resp
        .into_result_for(RpcMethod::Hello)
        .expect("hello ok")
    else {
        panic!("expected HelloResult");
    };
    assert_eq!(hello.driver_id, "razer");
    assert_eq!(hello.contract_version, "1.0");
    assert_eq!(hello.rpc_version, "1.0");

    // 2. probe dongle + BT -> 1 binding with background = true
    let (probe_resp, _) = call_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "rpcVersion": "1.0",
            "id": 2,
            "method": "probe",
            "params": {"candidates": [dongle_candidate(), bt_candidate()]}
        }),
    );
    let RpcResult::Probe(probed) = probe_resp
        .into_result_for(RpcMethod::Probe)
        .expect("probe ok")
    else {
        panic!("expected ProbeResult");
    };
    assert_eq!(probed.devices.len(), 1);
    assert!(probed.devices[0].background);
    let dev_id = probed.devices[0].descriptor.id.clone();

    // 3. get_overview in ru_RU.UTF-8 -> ru and zz_ZZ -> en
    let (ov_ru_resp, _) = call_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "rpcVersion": "1.0",
            "id": 3,
            "method": "get_overview",
            "params": {"deviceId": dev_id, "locale": "ru_RU.UTF-8"}
        }),
    );
    let ov_ru = validate_device_snapshot_json(ov_ru_resp.result.as_ref().expect("ru overview"))
        .expect("valid ru overview");
    assert_eq!(ov_ru.locale, "ru");
    assert_eq!(ov_ru.primary_choice_id.as_deref(), Some("mode"));

    let (ov_zz_resp, _) = call_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "rpcVersion": "1.0",
            "id": 4,
            "method": "get_overview",
            "params": {"deviceId": dev_id, "locale": "zz_ZZ"}
        }),
    );
    let ov_zz = validate_device_snapshot_json(ov_zz_resp.result.as_ref().expect("zz overview"))
        .expect("valid zz overview");
    assert_eq!(ov_zz.locale, "en");

    // 4. read_metrics
    let (metrics_resp, _) = call_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "rpcVersion": "1.0",
            "id": 5,
            "method": "read_metrics",
            "params": {"deviceId": dev_id, "locale": "en"}
        }),
    );
    let metrics = validate_metrics_json(&metrics_resp.result.as_ref().expect("metrics")["metrics"])
        .expect("valid metrics");
    assert_eq!(metrics.len(), 3);

    // 5. set_control mode -> anc
    let (set_resp, _) = call_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "rpcVersion": "1.0",
            "id": 6,
            "method": "set_control",
            "params": {
                "deviceId": dev_id,
                "locale": "en",
                "confirmed": false,
                "controlId": "mode",
                "value": "anc"
            }
        }),
    );
    let updated_ov =
        validate_device_snapshot_json(set_resp.result.as_ref().expect("updated overview"))
            .expect("valid updated overview");
    assert_eq!(updated_ov.quick_controls[0].id, "mode");

    // 6. invoke_action fw_check -> populates 3-component versions in firmware section
    let (fw_check_resp, _) = call_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "rpcVersion": "1.0",
            "id": 7,
            "method": "invoke_action",
            "params": {
                "deviceId": dev_id,
                "locale": "en",
                "confirmed": false,
                "actionId": "fw_check",
                "args": {}
            }
        }),
    );
    let fw_sec = validate_section_snapshot_json(fw_check_resp.result.as_ref().expect("fw section"))
        .expect("valid fw section");
    assert_eq!(fw_sec.section_id, "firmware");

    // 7. unconfirmed fw_install -> CONFIRMATION_REQUIRED
    let (fw_unconf_resp, _) = call_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "rpcVersion": "1.0",
            "id": 8,
            "method": "invoke_action",
            "params": {
                "deviceId": dev_id,
                "locale": "en",
                "confirmed": false,
                "actionId": "fw_install",
                "args": {"option": "auto"}
            }
        }),
    );
    assert_eq!(
        fw_unconf_resp.error.as_ref().expect("err").code,
        ContractErrorCode::ConfirmationRequired
    );

    // 8. close_session + shutdown
    let (close_resp, _) = call_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "rpcVersion": "1.0",
            "id": 9,
            "method": "close_session",
            "params": {"deviceId": dev_id}
        }),
    );
    assert!(close_resp.error.is_none());

    let (bye_resp, _) = call_rpc(
        &mut stdin,
        &mut reader,
        &json!({"rpcVersion": "1.0", "id": 10, "method": "shutdown", "params": {}}),
    );
    assert!(bye_resp.error.is_none());

    drop(stdin);
    let status = child.wait().expect("wait driver exit");
    assert!(status.success());

    let _ = std::fs::remove_dir_all(&fixture_dir);
}
