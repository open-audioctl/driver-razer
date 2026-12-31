//! Deterministic in-memory fixture backend for `--fixture-dir` integration tests and
//! hardware-free conformance testing (zero `BlueZ`, USB, or network access).

use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use open_audioctl_razer::firmware::case::{
    CASE_REPORT_ID, CASE_REPORT_LEN, CMD_CONTROL, SUBCMD_ENTER_UPGRADE, SUBCMD_EXIT_UPGRADE,
    SUBCMD_GET_FW_VERSION,
};
use open_audioctl_razer::protocol::{
    ANC_BYTE_AMBIENT, CLS_AUDIO, CLS_INFO, CLS_POWER, CMD_GET_ANC, CMD_GET_AUDIO_PROMPTS,
    CMD_GET_AUTO_PAUSE, CMD_GET_AUTO_SLEEP, CMD_GET_AUTO_STANDBY, CMD_GET_BATTERY, CMD_GET_DND,
    CMD_GET_EQ_BANDS, CMD_GET_EQ_PRESET, CMD_GET_FW_VERSION, CMD_GET_GAMING_MODE,
    CMD_GET_INPUT_SOURCE, CMD_GET_LINK_STATUS, CMD_GET_MIC_MUTE, CMD_GET_TOUCH_GESTURES,
    CMD_GET_WEAR_STATUS, CMD_SET_ANC, CMD_SET_AUDIO_PROMPTS, CMD_SET_AUTO_PAUSE,
    CMD_SET_AUTO_SLEEP, CMD_SET_AUTO_STANDBY, CMD_SET_DND, CMD_SET_EQ_BANDS, CMD_SET_EQ_PRESET,
    CMD_SET_GAMING_MODE, CMD_SET_INPUT_SOURCE, CMD_SET_TOUCH_GESTURES, EQ_PRESET_CUSTOM,
    INPUT_SOURCE_USB, REPORT_ID, REPORT_LEN, STATUS_OK, TX_DONGLE, decode_ble_v4,
    decode_feature_report,
};
use open_audioctl_transport::{
    BleGattTransport, BleWriteMode, BoxFuture, ByteStream, HidTransport, HttpClient,
    HttpProgressCallback, HttpRequest, HttpResponse, RfcommConnector, TransportError,
};
use serde::Deserialize;

/// Stateful in-memory simulation of a Razer Hammerhead V3 `HyperSpeed` system.
#[expect(
    clippy::struct_excessive_bools,
    reason = "simulated device register table mirrors hardware toggle flags"
)]
#[derive(Debug, Clone)]
pub struct FixtureDeviceState {
    /// Dongle link mask (`0..=3`, default `3` = both earbuds).
    pub dongle_link: u8,
    /// Bluetooth link mask (`0..=3`, default `0`).
    pub bt_link: u8,
    /// Left earbud charge (`0..=100`, `255` = absent).
    pub battery_left: u8,
    /// Right earbud charge (`0..=100`, `255` = absent).
    pub battery_right: u8,
    /// Active ANC mode wire byte (`0x00` off, `0x01` anc, `0x50` ambient).
    pub anc_byte: u8,
    /// Active EQ preset ID (`0x01`, `0x02`, `0x03`, `0x1F`).
    pub eq_preset: u8,
    /// 10-band EQ gains encoded as sign-magnitude bytes.
    pub eq_bands: [u8; 10],
    /// Bluetooth call DND flag.
    pub dnd: bool,
    /// Wear-sensor auto-pause flag.
    pub auto_pause: bool,
    /// Touch gestures enabled flag.
    pub touch_gestures: bool,
    /// Voice prompts enabled flag.
    pub audio_prompts: bool,
    /// Headset mic muted flag.
    pub mic_muted: bool,
    /// Auto-sleep enabled flag.
    pub auto_sleep: bool,
    /// Auto-standby timeout in seconds.
    pub auto_standby_secs: u16,
    /// Bluetooth gaming mode flag.
    pub gaming_mode: bool,
    /// Active wireless input source (`0x01` USB, `0x00` Bluetooth).
    pub input_source: u8,
    /// In-ear wear flags `[left, right]`.
    pub wear: [u8; 2],
    /// Dongle firmware version bytes `[major, minor, patch, 0]`.
    pub dongle_fw: [u8; 4],
    /// Left earbud firmware version bytes.
    pub earbud_left_fw: [u8; 4],
    /// Right earbud firmware version bytes.
    pub earbud_right_fw: [u8; 4],
    /// Charging case firmware version bytes `[major, minor, patch]`.
    pub case_fw: [u8; 3],
    /// Latest cloud firmware version returned by the mock HTTP client.
    pub cloud_latest_version: String,
    /// Recorded outbound V4 `(cls, cmd, args)` commands for assertions.
    pub written_commands: Vec<(u8, u8, Vec<u8>)>,
    /// Total V4 HID transport open calls (`open_v4_hid`) recorded in fixture mode.
    pub v4_hid_opens: usize,
    /// Total V4 commands (GET and SET) handled in fixture mode.
    pub v4_command_count: usize,
}

impl Default for FixtureDeviceState {
    fn default() -> Self {
        Self {
            dongle_link: 3,
            bt_link: 0,
            battery_left: 95,
            battery_right: 100,
            anc_byte: ANC_BYTE_AMBIENT,
            eq_preset: EQ_PRESET_CUSTOM,
            eq_bands: [6, 6, 6, 4, 2, 1, 0, 0, 0x81, 0x82],
            dnd: false,
            auto_pause: true,
            touch_gestures: true,
            audio_prompts: true,
            mic_muted: false,
            auto_sleep: false,
            auto_standby_secs: 300,
            gaming_mode: false,
            input_source: INPUT_SOURCE_USB,
            wear: [1, 1],
            dongle_fw: [1, 6, 0, 0],
            earbud_left_fw: [1, 6, 0, 0],
            earbud_right_fw: [1, 6, 0, 0],
            case_fw: [1, 6, 0],
            cloud_latest_version: "1.6.0".to_owned(),
            written_commands: Vec::new(),
            v4_hid_opens: 0,
            v4_command_count: 0,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FixtureConfigFile {
    dongle_link: Option<u8>,
    bt_link: Option<u8>,
    battery_left: Option<u8>,
    battery_right: Option<u8>,
    anc_byte: Option<u8>,
    eq_preset: Option<u8>,
    input_source: Option<u8>,
    cloud_latest_version: Option<String>,
}

impl FixtureDeviceState {
    /// Load optional overrides from `<fixture_dir>/razer.json`, falling back to defaults when absent.
    #[must_use]
    pub fn load_from_dir(dir: Option<&Path>) -> Self {
        let mut state = Self::default();
        let Some(dir) = dir else {
            return state;
        };
        let path = dir.join("razer.json");
        let Ok(raw) = fs::read_to_string(path) else {
            return state;
        };
        let Ok(cfg) = serde_json::from_str::<FixtureConfigFile>(&raw) else {
            return state;
        };
        if let Some(v) = cfg.dongle_link {
            state.dongle_link = v;
        }
        if let Some(v) = cfg.bt_link {
            state.bt_link = v;
        }
        if let Some(v) = cfg.battery_left {
            state.battery_left = v;
        }
        if let Some(v) = cfg.battery_right {
            state.battery_right = v;
        }
        if let Some(v) = cfg.anc_byte {
            state.anc_byte = v;
        }
        if let Some(v) = cfg.eq_preset {
            state.eq_preset = v;
        }
        if let Some(v) = cfg.input_source {
            state.input_source = v;
        }
        if let Some(v) = cfg.cloud_latest_version {
            state.cloud_latest_version = v;
        }
        state
    }

    fn handle_v4_command(&mut self, tx: u8, cls: u8, cmd: u8, args: &[u8]) -> (u8, Vec<u8>) {
        self.v4_command_count += 1;
        // Record SET commands (cmd < 0x80).
        if cmd < 0x80 {
            self.written_commands.push((cls, cmd, args.to_vec()));
        }
        match (tx, cls, cmd) {
            (TX_DONGLE, CLS_INFO, CMD_GET_FW_VERSION) => (STATUS_OK, self.dongle_fw.to_vec()),
            (_, CLS_INFO, CMD_GET_FW_VERSION) => {
                let mut out = Vec::with_capacity(8);
                out.extend_from_slice(&self.earbud_left_fw);
                out.extend_from_slice(&self.earbud_right_fw);
                (STATUS_OK, out)
            }
            (_, CLS_AUDIO, CMD_GET_LINK_STATUS) => {
                (STATUS_OK, vec![0x01, self.dongle_link, self.bt_link])
            }
            (_, CLS_POWER, CMD_GET_BATTERY) => {
                (STATUS_OK, vec![self.battery_left, self.battery_right])
            }
            (_, CLS_AUDIO, CMD_GET_ANC) => (STATUS_OK, vec![0x00, self.anc_byte, 0x00]),
            (_, CLS_AUDIO, CMD_SET_ANC) if args.len() >= 2 => {
                self.anc_byte = args[1];
                (STATUS_OK, args.to_vec())
            }
            (_, CLS_AUDIO, CMD_GET_EQ_PRESET) => {
                (STATUS_OK, vec![0x01, 0x01, 0x01, self.eq_preset])
            }
            (_, CLS_AUDIO, CMD_SET_EQ_PRESET) if args.len() >= 4 => {
                self.eq_preset = args[3];
                (STATUS_OK, args.to_vec())
            }
            (_, CLS_AUDIO, CMD_GET_EQ_BANDS) => {
                let mut out = Vec::with_capacity(12);
                out.extend_from_slice(&[0x01, 0x01]);
                out.extend_from_slice(&self.eq_bands);
                (STATUS_OK, out)
            }
            (_, CLS_AUDIO, CMD_SET_EQ_BANDS) if args.len() >= 12 => {
                self.eq_bands.copy_from_slice(&args[2..12]);
                (STATUS_OK, args.to_vec())
            }
            (_, CLS_AUDIO, CMD_GET_DND) => (STATUS_OK, vec![0x01, u8::from(self.dnd)]),
            (_, CLS_AUDIO, CMD_SET_DND) if args.len() >= 2 => {
                self.dnd = args[1] != 0;
                (STATUS_OK, args.to_vec())
            }
            (_, CLS_AUDIO, CMD_GET_AUTO_PAUSE) => {
                (STATUS_OK, vec![0x01, u8::from(self.auto_pause)])
            }
            (_, CLS_AUDIO, CMD_SET_AUTO_PAUSE) if args.len() >= 2 => {
                self.auto_pause = args[1] != 0;
                (STATUS_OK, args.to_vec())
            }
            (_, CLS_AUDIO, CMD_GET_TOUCH_GESTURES) => {
                (STATUS_OK, vec![0x01, u8::from(self.touch_gestures)])
            }
            (_, CLS_AUDIO, CMD_SET_TOUCH_GESTURES) if args.len() >= 2 => {
                self.touch_gestures = args[1] != 0;
                (STATUS_OK, args.to_vec())
            }
            (_, CLS_AUDIO, CMD_GET_AUDIO_PROMPTS) => {
                (STATUS_OK, vec![0x01, 0xFF, u8::from(self.audio_prompts)])
            }
            (_, CLS_AUDIO, CMD_SET_AUDIO_PROMPTS) if args.len() >= 3 => {
                self.audio_prompts = args[2] != 0;
                (STATUS_OK, args.to_vec())
            }
            (_, CLS_AUDIO, CMD_GET_MIC_MUTE) => {
                (STATUS_OK, vec![0x01, 0x02, u8::from(self.mic_muted)])
            }
            (_, CLS_POWER, CMD_GET_AUTO_SLEEP) => {
                (STATUS_OK, vec![0x01, u8::from(self.auto_sleep)])
            }
            (_, CLS_POWER, CMD_SET_AUTO_SLEEP) if args.len() >= 2 => {
                self.auto_sleep = args[1] != 0;
                (STATUS_OK, args.to_vec())
            }
            (_, CLS_POWER, CMD_GET_AUTO_STANDBY) => {
                (STATUS_OK, self.auto_standby_secs.to_be_bytes().to_vec())
            }
            (_, CLS_POWER, CMD_SET_AUTO_STANDBY) if args.len() >= 2 => {
                self.auto_standby_secs = u16::from_be_bytes([args[0], args[1]]);
                (STATUS_OK, args.to_vec())
            }
            (_, CLS_AUDIO, CMD_GET_GAMING_MODE) => {
                (STATUS_OK, vec![0x01, u8::from(self.gaming_mode)])
            }
            (_, CLS_AUDIO, CMD_SET_GAMING_MODE) if args.len() >= 2 => {
                self.gaming_mode = args[1] != 0;
                (STATUS_OK, args.to_vec())
            }
            (_, CLS_AUDIO, CMD_GET_INPUT_SOURCE) => (STATUS_OK, vec![self.input_source]),
            (_, CLS_AUDIO, CMD_SET_INPUT_SOURCE) if !args.is_empty() => {
                self.input_source = args[0];
                (STATUS_OK, args.to_vec())
            }
            (_, CLS_AUDIO, CMD_GET_WEAR_STATUS) => (STATUS_OK, self.wear.to_vec()),
            _ => (0x05, Vec::new()),
        }
    }
}

/// Shared handle to [`FixtureDeviceState`].
pub type SharedFixtureState = Arc<Mutex<FixtureDeviceState>>;

/// In-memory USB HID transport implementing Razer V4 Feature Report `0x02` and Charging Case `0x02`.
pub struct FixtureHidTransport {
    state: SharedFixtureState,
    pending_feature: Option<[u8; REPORT_LEN]>,
    pending_reports: VecDeque<Vec<u8>>,
}

impl FixtureHidTransport {
    /// Construct a fixture HID transport backed by shared `state`.
    #[must_use]
    pub fn new(state: SharedFixtureState) -> Self {
        Self {
            state,
            pending_feature: None,
            pending_reports: VecDeque::new(),
        }
    }
}

impl HidTransport for FixtureHidTransport {
    fn write_report<'a>(
        &'a mut self,
        report: &'a [u8],
    ) -> BoxFuture<'a, Result<usize, TransportError>> {
        Box::pin(async move {
            if report.len() == CASE_REPORT_LEN
                && report[0] == CASE_REPORT_ID
                && report[1] == CMD_CONTROL
            {
                let subcmd = report[3];
                let mut reply = [0u8; CASE_REPORT_LEN];
                reply[0] = CASE_REPORT_ID;
                reply[1] = CMD_CONTROL;
                reply[3] = subcmd;
                match subcmd {
                    SUBCMD_ENTER_UPGRADE | SUBCMD_EXIT_UPGRADE => {
                        reply[2] = 0x04;
                    }
                    SUBCMD_GET_FW_VERSION => {
                        let fw = self
                            .state
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .case_fw;
                        reply[2] = 0x08;
                        reply[5..8].copy_from_slice(&fw);
                    }
                    _ => {}
                }
                self.pending_reports.push_back(reply.to_vec());
            }
            Ok(report.len())
        })
    }

    fn read_report<'a>(
        &'a mut self,
        buf: &'a mut [u8],
        _timeout: Duration,
    ) -> BoxFuture<'a, Result<usize, TransportError>> {
        Box::pin(async move {
            let Some(next) = self.pending_reports.pop_front() else {
                return Err(TransportError::Timeout(
                    "no fixture hid report queued".to_owned(),
                ));
            };
            let take = buf.len().min(next.len());
            buf[..take].copy_from_slice(&next[..take]);
            Ok(take)
        })
    }

    fn send_feature_report<'a>(
        &'a mut self,
        report: &'a [u8],
    ) -> BoxFuture<'a, Result<(), TransportError>> {
        Box::pin(async move {
            if report.len() != REPORT_LEN {
                return Err(TransportError::Protocol(
                    "invalid razer v4 feature report length".to_owned(),
                ));
            }
            let mut raw = [0u8; REPORT_LEN];
            raw.copy_from_slice(report);
            let cls = raw[7];
            let cmd = raw[8];
            let tx = raw[2];
            let req = decode_feature_report(&raw, cls, cmd)
                .map_err(|e| TransportError::Protocol(e.to_string()))?;
            let (status, args) = {
                let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                guard.handle_v4_command(tx, cls, cmd, &req.args)
            };
            let mut reply = [0u8; REPORT_LEN];
            reply[0] = REPORT_ID;
            reply[1] = status;
            reply[2] = tx;
            let len = args.len().min(53);
            reply[6] = u8::try_from(len).unwrap_or(0);
            reply[7] = cls;
            reply[8] = cmd;
            reply[9..9 + len].copy_from_slice(&args[..len]);
            reply[62] = reply[3..62].iter().fold(0u8, |acc, &b| acc ^ b);
            self.pending_feature = Some(reply);
            Ok(())
        })
    }

    fn get_feature_report<'a>(
        &'a mut self,
        buf: &'a mut [u8],
    ) -> BoxFuture<'a, Result<usize, TransportError>> {
        Box::pin(async move {
            let Some(reply) = self.pending_feature.take() else {
                return Err(TransportError::Timeout(
                    "no fixture feature response pending".to_owned(),
                ));
            };
            let take = buf.len().min(reply.len());
            buf[..take].copy_from_slice(&reply[..take]);
            Ok(take)
        })
    }

    fn get_input_report<'a>(
        &'a mut self,
        _buf: &'a mut [u8],
    ) -> BoxFuture<'a, Result<usize, TransportError>> {
        Box::pin(async { Err(TransportError::Timeout("idle fixture race poll".to_owned())) })
    }
}

/// In-memory BLE GATT transport implementing Razer V4 standard and TLV SET frames.
pub struct FixtureBleTransport {
    state: SharedFixtureState,
    notifications: VecDeque<Vec<u8>>,
}

impl FixtureBleTransport {
    /// Construct a fixture BLE GATT transport backed by shared `state`.
    #[must_use]
    pub fn new(state: SharedFixtureState) -> Self {
        Self {
            state,
            notifications: VecDeque::new(),
        }
    }
}

impl BleGattTransport for FixtureBleTransport {
    fn subscribe<'a>(
        &'a mut self,
        _char_uuid: &'a str,
    ) -> BoxFuture<'a, Result<(), TransportError>> {
        Box::pin(async { Ok(()) })
    }

    fn read_char<'a>(
        &'a mut self,
        _char_uuid: &'a str,
    ) -> BoxFuture<'a, Result<Vec<u8>, TransportError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn write_char<'a>(
        &'a mut self,
        _char_uuid: &'a str,
        data: &'a [u8],
        _mode: BleWriteMode,
    ) -> BoxFuture<'a, Result<(), TransportError>> {
        Box::pin(async move {
            if data.len() >= 10 && data[0] == 0x02 {
                // Opcode 0x02 TLV SET frame
                let tx = data[1];
                let cmd = data[6];
                let cls = data[7];
                let arg_len = usize::from(u16::from_le_bytes([data[8], data[9]]));
                let args = data.get(10..10 + arg_len).unwrap_or(&[]);
                let (status, resp_args) = {
                    let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                    guard.handle_v4_command(tx, cls, cmd, args)
                };
                self.notifications
                    .push_back(encode_ble_notify(status, tx, cls, cmd, &resp_args));
                return Ok(());
            }
            if let Some((tx, cls, cmd, req)) = decode_ble_v4(data) {
                let (status, resp_args) = {
                    let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                    guard.handle_v4_command(tx, cls, cmd, &req.args)
                };
                self.notifications
                    .push_back(encode_ble_notify(status, tx, cls, cmd, &resp_args));
            }
            Ok(())
        })
    }

    fn next_notification<'a>(
        &'a mut self,
        _char_uuid: &'a str,
        _timeout: Duration,
    ) -> BoxFuture<'a, Result<Vec<u8>, TransportError>> {
        Box::pin(async move {
            self.notifications
                .pop_front()
                .ok_or_else(|| TransportError::Timeout("no fixture ble notification".to_owned()))
        })
    }
}

fn encode_ble_notify(status: u8, tx: u8, cls: u8, cmd: u8, args: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(10 + args.len());
    buf.push(status);
    buf.push(tx);
    buf.push(0x00);
    buf.push(0x00);
    buf.push(0x00);
    buf.push(u8::try_from(args.len()).unwrap_or(0));
    buf.push(cls);
    buf.push(cmd);
    buf.extend_from_slice(args);
    let crc = buf[2..].iter().fold(0u8, |acc, &b| acc ^ b);
    buf.push(crc);
    buf.push(0x00);
    buf
}

/// Offline fixture [`HttpClient`] answering Razer cloud JSON/SFX queries deterministically.
pub struct FixtureHttpClient {
    state: SharedFixtureState,
}

impl FixtureHttpClient {
    /// Construct a fixture HTTP client backed by shared `state`.
    #[must_use]
    pub fn new(state: SharedFixtureState) -> Self {
        Self { state }
    }
}

impl HttpClient for FixtureHttpClient {
    fn send<'a>(
        &'a self,
        request: &'a HttpRequest,
        _cancel: Option<&'a AtomicBool>,
        _on_progress: Option<HttpProgressCallback>,
    ) -> BoxFuture<'a, Result<HttpResponse, TransportError>> {
        let ver = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .cloud_latest_version
            .clone();
        Box::pin(async move {
            if request.url.contains("rzr.to") {
                return Ok(HttpResponse {
                    status: 302,
                    headers: vec![(
                        "location".to_owned(),
                        format!(
                            "https://fixture.invalid/RazerHammerheadV3HyperSpeed_0A610A63_FirmwareUpdater_v{ver}_r1.exe"
                        ),
                    )],
                    body: Vec::new(),
                });
            }
            if request.url.contains("cfu_firmware.json") {
                let body = format!(
                    r#"{{"cfu_devices":[{{"device_id":9000300,"cfu_version":"{ver}","update_url":"https://fixture.invalid/cfu.exe"}}]}}"#
                );
                return Ok(HttpResponse {
                    status: 200,
                    headers: Vec::new(),
                    body: body.into_bytes(),
                });
            }
            if request.url.contains("hammerhead_tws_t2v3.json") {
                return Ok(HttpResponse {
                    status: 200,
                    headers: Vec::new(),
                    body: br#"{"firmware":{"manifest_url":"https://fixture.invalid/mobile-manifest.json"}}"#
                        .to_vec(),
                });
            }
            if request.url.contains("mobile-manifest.json") {
                let body = format!(
                    r#"{{"firmwareVersion":"{ver}","url":"https://fixture.invalid/mobile.zip","changes":"Fixture release notes"}}"#
                );
                return Ok(HttpResponse {
                    status: 200,
                    headers: Vec::new(),
                    body: body.into_bytes(),
                });
            }
            Err(TransportError::NotFound(format!(
                "offline fixture http client has no mock for {}",
                request.url
            )))
        })
    }
}

/// Offline fixture [`RfcommConnector`] (never touches `BlueZ`).
pub struct FixtureRfcommConnector;

impl RfcommConnector for FixtureRfcommConnector {
    fn resolve_channel<'a>(
        &'a self,
        _address: &'a str,
        _service_uuid: &'a str,
    ) -> BoxFuture<'a, Result<u8, TransportError>> {
        Box::pin(async { Ok(21) })
    }

    fn connect<'a>(
        &'a self,
        _address: &'a str,
        _channel: u8,
    ) -> BoxFuture<'a, Result<Box<dyn ByteStream>, TransportError>> {
        Box::pin(async {
            Err(TransportError::Disconnected(
                "offline fixture rfcomm transport has no live stream".to_owned(),
            ))
        })
    }
}
