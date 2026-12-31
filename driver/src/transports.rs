//! Live Linux and fixture transport adapters wired into `open-audioctl-razer`.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use open_audioctl_contract::{DiscoveredTransport, MatchedDevice};
use open_audioctl_driver_runtime::TokioClock;
use open_audioctl_razer::firmware::case::CASE_REPORT_ID;
use open_audioctl_razer::firmware::hid_relay::{HID_RACE_REPORT_IN, HID_RACE_REPORT_OUT};
use open_audioctl_razer::{
    DeviceInfoState, DongleLinkProbe, EarbudBattery, EqPreset, EqState, HAMMERHEAD_V3_CASE_PID,
    HAMMERHEAD_V3_DONGLE_INTERFACE, HAMMERHEAD_V3_DONGLE_PID, LinkAvailability, MetricsRead,
    MicMuteState, NoiseState, OverviewState, RAZER_USB_VID, RAZER_V4_BLE_NOTIFY_UUID,
    RAZER_V4_BLE_WRITE_UUID, REPORT_ID, RazerFirmwareError, RazerFirmwareTransports,
    RazerProtocolError, RazerSettingWrite, SpeechState, V4Transport, apply_setting,
    probe_dongle_link_hid, read_device_info_state, read_eq_state, read_metrics_state,
    read_noise_state, read_overview_state, read_speech_state,
};
use open_audioctl_transport::{
    BleGattTransport, BoxFuture, Clock, HidTransport, HttpClient, RfcommConnector, TransportError,
};
use open_audioctl_transport_linux::{
    HidReportKind, LinuxBleGattTransport, LinuxHttpClient, LinuxRfcommConnector,
    find_hidraw_with_reports, open_path_async, read_sysfs_hid_reports, resolve_configured_proxy,
};

use crate::fixture::{
    FixtureBleTransport, FixtureHidTransport, FixtureHttpClient, FixtureRfcommConnector,
    SharedFixtureState,
};

/// Operating backend for [`RazerTransportProvider`].
#[derive(Clone)]
pub enum BackendKind {
    /// Real Linux `hidapi` / `BlueZ` / `bluer` / `reqwest` adapters.
    Live,
    /// Deterministic offline fixture state (`--fixture-dir` or unit tests).
    Fixture(SharedFixtureState),
}

/// Extracted Razer endpoint metadata derived from the active [`MatchedDevice`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedEndpoints {
    /// Matched USB 2.4 GHz dongle candidate (`1532:0a61`, interface 3).
    pub usb_endpoint_id: Option<String>,
    /// Matched Bluetooth candidate `endpointId`.
    pub bt_endpoint_id: Option<String>,
    /// Matched Bluetooth MAC address (`AA:BB:CC:DD:EE:FF`) when connected or paired.
    pub bt_mac: Option<String>,
    /// Whether the Bluetooth candidate currently reports `connected == true`.
    pub bt_connected: bool,
    /// BlueZ-reported single/fallback battery percentage when present.
    pub bt_battery_percent: Option<u8>,
    /// Matched USB charging case candidate (`1532:0a63`).
    pub case_endpoint_id: Option<String>,
}

impl ResolvedEndpoints {
    /// Extract USB dongle, Bluetooth companion, and USB charging case endpoints from `matched`.
    #[must_use]
    pub fn from_matched(matched: &MatchedDevice) -> Self {
        let mut out = Self::default();
        for cand in &matched.candidates {
            match &cand.transport {
                DiscoveredTransport::UsbHid {
                    vid,
                    pid,
                    interface_number,
                    ..
                } if *vid == RAZER_USB_VID
                    && *pid == HAMMERHEAD_V3_DONGLE_PID
                    && *interface_number == Some(HAMMERHEAD_V3_DONGLE_INTERFACE)
                    && out.usb_endpoint_id.is_none() =>
                {
                    out.usb_endpoint_id = Some(cand.endpoint_id.clone());
                }
                DiscoveredTransport::UsbHid { vid, pid, .. }
                    if *vid == RAZER_USB_VID
                        && *pid == HAMMERHEAD_V3_CASE_PID
                        && out.case_endpoint_id.is_none() =>
                {
                    out.case_endpoint_id = Some(cand.endpoint_id.clone());
                }
                DiscoveredTransport::Bluetooth {
                    address,
                    connected,
                    battery_percent,
                    ..
                } if out.bt_mac.is_none() => {
                    out.bt_endpoint_id = Some(cand.endpoint_id.clone());
                    out.bt_mac = Some(address.clone());
                    out.bt_connected = *connected;
                    out.bt_battery_percent = *battery_percent;
                }
                _ => {}
            }
        }
        out
    }
}

/// Transport opener supporting both live Linux hardware and offline fixture mode.
pub struct RazerTransportProvider {
    backend: BackendKind,
    matched: Arc<Mutex<MatchedDevice>>,
    clock: TokioClock,
    live_http: LinuxHttpClient,
    live_rfcomm: LinuxRfcommConnector,
    fixture_http: Option<FixtureHttpClient>,
    fixture_rfcomm: FixtureRfcommConnector,
}

impl RazerTransportProvider {
    /// Construct a provider bound to `matched` using `backend` and environment proxy defaults.
    #[must_use]
    pub fn new(backend: BackendKind, matched: Arc<Mutex<MatchedDevice>>) -> Self {
        Self::with_proxy(backend, matched, None)
    }

    /// Construct a provider bound to `matched` using `backend` and an optional explicit proxy URL.
    #[must_use]
    pub fn with_proxy(
        backend: BackendKind,
        matched: Arc<Mutex<MatchedDevice>>,
        proxy: Option<&str>,
    ) -> Self {
        let fixture_http = match &backend {
            BackendKind::Fixture(state) => Some(FixtureHttpClient::new(Arc::clone(state))),
            BackendKind::Live => None,
        };
        let configured_proxy = resolve_configured_proxy(proxy);
        Self {
            backend,
            matched,
            clock: TokioClock::new(),
            live_http: LinuxHttpClient::new().with_default_proxy(configured_proxy),
            live_rfcomm: LinuxRfcommConnector::new(),
            fixture_http,
            fixture_rfcomm: FixtureRfcommConnector,
        }
    }

    fn snapshot_matched(&self) -> MatchedDevice {
        self.matched
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn candidate_paths_for_pid(
        matched: &MatchedDevice,
        target_pid: u16,
        required_interface: Option<u8>,
    ) -> (bool, Vec<PathBuf>) {
        let mut has_match = false;
        let mut paths = Vec::new();
        for cand in &matched.candidates {
            let DiscoveredTransport::UsbHid {
                vid,
                pid,
                interface_number,
                path,
                ..
            } = &cand.transport
            else {
                continue;
            };
            if *vid != RAZER_USB_VID || *pid != target_pid {
                continue;
            }
            if let Some(req_if) = required_interface
                && let Some(iface) = interface_number
                && *iface != req_if
            {
                continue;
            }
            has_match = true;
            if let Some(raw_path) = path {
                let p = PathBuf::from(raw_path);
                if !paths.contains(&p) {
                    paths.push(p);
                }
            }
        }
        (has_match, paths)
    }

    async fn resolve_and_open_hid(
        matched: MatchedDevice,
        target_pid: u16,
        required_interface: Option<u8>,
        required_reports: &'static [(HidReportKind, u8)],
        not_found_msg: &'static str,
    ) -> Result<Box<dyn HidTransport>, TransportError> {
        let (has_match, explicit_paths) =
            Self::candidate_paths_for_pid(&matched, target_pid, required_interface);
        if !has_match {
            return Err(TransportError::NotFound(not_found_msg.to_owned()));
        }

        let resolved_path =
            tokio::task::spawn_blocking(move || -> Result<Option<PathBuf>, TransportError> {
                for path in explicit_paths {
                    if read_sysfs_hid_reports(&path)
                        .is_ok_and(|summary| summary.has_all_reports(required_reports))
                    {
                        return Ok(Some(path));
                    }
                }
                find_hidraw_with_reports(RAZER_USB_VID, target_pid, required_reports)
            })
            .await
            .map_err(|err| TransportError::Io(format!("hid scan task failed: {err}")))??
            .ok_or_else(|| TransportError::NotFound(not_found_msg.to_owned()))?;

        let hid = open_path_async(&resolved_path).await?;
        Ok(Box::new(hid))
    }

    /// Asynchronously open a V4 USB HID transport for the 2.4 GHz dongle (verifying interface 3
    /// and Feature Report `0x02`).
    ///
    /// # Errors
    ///
    /// Returns [`RazerProtocolError`] if no dongle endpoint exists or cannot be opened.
    pub async fn open_v4_hid(&self) -> Result<Box<dyn HidTransport>, RazerProtocolError> {
        match &self.backend {
            BackendKind::Fixture(state) => {
                state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .v4_hid_opens += 1;
                Ok(Box::new(FixtureHidTransport::new(Arc::clone(state))))
            }
            BackendKind::Live => {
                const V4_REPORTS: &[(HidReportKind, u8)] = &[(HidReportKind::Feature, REPORT_ID)];
                let hid = Self::resolve_and_open_hid(
                    self.snapshot_matched(),
                    HAMMERHEAD_V3_DONGLE_PID,
                    Some(HAMMERHEAD_V3_DONGLE_INTERFACE),
                    V4_REPORTS,
                    "no razer 2.4 GHz dongle hidraw node exposes V4 feature report 0x02",
                )
                .await?;
                Ok(hid)
            }
        }
    }

    /// Open a Razer V4 BLE GATT transport to `bt_address`.
    ///
    /// # Errors
    ///
    /// Returns [`RazerProtocolError`] if GATT connection or characteristic resolution fails.
    pub async fn open_v4_ble(
        &self,
        bt_address: &str,
    ) -> Result<Box<dyn BleGattTransport>, RazerProtocolError> {
        match &self.backend {
            BackendKind::Fixture(state) => {
                Ok(Box::new(FixtureBleTransport::new(Arc::clone(state))))
            }
            BackendKind::Live => {
                let ble = LinuxBleGattTransport::connect(
                    bt_address,
                    &[RAZER_V4_BLE_WRITE_UUID, RAZER_V4_BLE_NOTIFY_UUID],
                )
                .await?;
                Ok(Box::new(ble))
            }
        }
    }

    /// Asynchronously open the USB charging case HID transport (`1532:0a63`), strictly validating
    /// Report ID `0x02` Output presence in the HID descriptor before any write.
    ///
    /// # Errors
    ///
    /// Returns [`TransportError`] if the charging case or its Report ID `0x02` interface is absent.
    pub async fn open_case_hid_raw(&self) -> Result<Box<dyn HidTransport>, TransportError> {
        match &self.backend {
            BackendKind::Fixture(state) => {
                Ok(Box::new(FixtureHidTransport::new(Arc::clone(state))))
            }
            BackendKind::Live => {
                const CASE_REPORTS: &[(HidReportKind, u8)] =
                    &[(HidReportKind::Output, CASE_REPORT_ID)];
                // Case USB interface is unverified: require Report ID 0x02 Output descriptor
                // match before opening/writing to prevent touching any wrong HID interface.
                Self::resolve_and_open_hid(
                    self.snapshot_matched(),
                    HAMMERHEAD_V3_CASE_PID,
                    None,
                    CASE_REPORTS,
                    "no razer charging case hidraw node exposes output report 0x02",
                )
                .await
            }
        }
    }

    /// Asynchronously open the USB dongle Airoha RACE HID transport, strictly requiring a single
    /// `/dev/hidraw*` node exposing BOTH Report ID `0x06` Output and Report ID `0x07` Input.
    ///
    /// # Errors
    ///
    /// Returns [`TransportError`] if no dongle hidraw node exposes both RACE reports.
    pub async fn open_race_hid_raw(&self) -> Result<Box<dyn HidTransport>, TransportError> {
        match &self.backend {
            BackendKind::Fixture(state) => {
                Ok(Box::new(FixtureHidTransport::new(Arc::clone(state))))
            }
            BackendKind::Live => {
                const RACE_REPORTS: &[(HidReportKind, u8)] = &[
                    (HidReportKind::Output, HID_RACE_REPORT_OUT),
                    (HidReportKind::Input, HID_RACE_REPORT_IN),
                ];
                let (has_dongle, _) = Self::candidate_paths_for_pid(
                    &self.snapshot_matched(),
                    HAMMERHEAD_V3_DONGLE_PID,
                    None,
                );
                if !has_dongle {
                    return Err(TransportError::NotFound(
                        "razer 2.4 GHz dongle is not connected".to_owned(),
                    ));
                }
                let path = tokio::task::spawn_blocking(|| {
                    find_hidraw_with_reports(RAZER_USB_VID, HAMMERHEAD_V3_DONGLE_PID, RACE_REPORTS)
                })
                .await
                .map_err(|err| TransportError::Io(format!("hid scan task failed: {err}")))??
                .ok_or_else(|| {
                    TransportError::NotFound(
                        "no razer dongle hidraw node exposes both RACE output 0x06 and input 0x07"
                            .to_owned(),
                    )
                })?;
                let hid = open_path_async(&path).await?;
                Ok(Box::new(hid))
            }
        }
    }

    /// Return the monotonic clock used by protocol routines.
    #[must_use]
    pub fn clock_ref(&self) -> &dyn Clock {
        &self.clock
    }

    async fn read_with_fallback<T, F, HasRoute>(
        &self,
        ep: &ResolvedEndpoints,
        read_fn: F,
        has_route: HasRoute,
        disconnected_default: T,
    ) -> Result<T, RazerProtocolError>
    where
        F: for<'t> Fn(
            &'t mut V4Transport<'_>,
            &'t dyn Clock,
        ) -> BoxFuture<'t, Result<T, RazerProtocolError>>,
        HasRoute: Fn(&T) -> bool,
    {
        let clock = self.clock_ref();
        if ep.usb_endpoint_id.is_some() {
            let mut hid = self.open_v4_hid().await?;
            let mut transport = V4Transport::Hid(hid.as_mut());
            let usb_state = read_fn(&mut transport, clock).await?;
            if has_route(&usb_state) || !ep.bt_connected {
                return Ok(usb_state);
            }
            if let Some(bt_mac) = ep.bt_mac.as_deref()
                && let Ok(mut ble) = self.open_v4_ble(bt_mac).await
            {
                let mut ble_t = V4Transport::Ble(ble.as_mut());
                if let Ok(ble_state) = read_fn(&mut ble_t, clock).await {
                    return Ok(ble_state);
                }
            }
            return Ok(usb_state);
        }
        if let Some(bt_mac) = ep.bt_mac.as_deref() {
            let mut ble = self.open_v4_ble(bt_mac).await?;
            let mut ble_t = V4Transport::Ble(ble.as_mut());
            return read_fn(&mut ble_t, clock).await;
        }
        Ok(disconnected_default)
    }

    pub(crate) async fn read_overview_live(
        &self,
        ep: &ResolvedEndpoints,
    ) -> Result<OverviewState, RazerProtocolError> {
        self.read_with_fallback(
            ep,
            |t, c| Box::pin(read_overview_state(t, c)),
            |s| s.route.is_some(),
            OverviewState {
                dongle_link: 0,
                bt_link: 0,
                link: LinkAvailability::Disconnected,
                route: None,
                battery: EarbudBattery::empty(),
                mode: None,
            },
        )
        .await
    }

    pub(crate) async fn read_metrics_live(
        &self,
        ep: &ResolvedEndpoints,
    ) -> Result<EarbudBattery, RazerProtocolError> {
        let m = self
            .read_with_fallback(
                ep,
                |t, c| Box::pin(read_metrics_state(t, c)),
                |s| s.route.is_some(),
                MetricsRead {
                    dongle_link: 0,
                    bt_link: 0,
                    link: LinkAvailability::Disconnected,
                    route: None,
                    battery: EarbudBattery::empty(),
                },
            )
            .await?;
        Ok(m.battery)
    }

    pub(crate) async fn read_noise_live(
        &self,
        ep: &ResolvedEndpoints,
    ) -> Result<NoiseState, RazerProtocolError> {
        self.read_with_fallback(
            ep,
            |t, c| Box::pin(read_noise_state(t, c)),
            |s| s.route.is_some(),
            NoiseState {
                link: LinkAvailability::Disconnected,
                route: None,
                mode: None,
            },
        )
        .await
    }

    pub(crate) async fn read_eq_live(
        &self,
        ep: &ResolvedEndpoints,
    ) -> Result<EqState, RazerProtocolError> {
        self.read_with_fallback(
            ep,
            |t, c| Box::pin(read_eq_state(t, c)),
            |s| s.route.is_some(),
            EqState {
                link: LinkAvailability::Disconnected,
                route: None,
                preset: EqPreset::Custom,
                bands: [0; 10],
            },
        )
        .await
    }

    pub(crate) async fn read_speech_live(
        &self,
        ep: &ResolvedEndpoints,
    ) -> Result<SpeechState, RazerProtocolError> {
        self.read_with_fallback(
            ep,
            |t, c| Box::pin(read_speech_state(t, c)),
            |s| s.route.is_some(),
            SpeechState {
                link: LinkAvailability::Disconnected,
                route: None,
                do_not_disturb: None,
                playback_by_wearing: None,
                touch_gestures: None,
                audio_prompts: None,
                mic_mute: MicMuteState::Unknown,
            },
        )
        .await
    }

    pub(crate) async fn read_device_live(
        &self,
        ep: &ResolvedEndpoints,
    ) -> Result<DeviceInfoState, RazerProtocolError> {
        self.read_with_fallback(
            ep,
            |t, c| Box::pin(read_device_info_state(t, c)),
            |s| s.route.is_some(),
            DeviceInfoState {
                dongle_link: 0,
                bt_link: 0,
                link: LinkAvailability::Disconnected,
                route: None,
                battery: EarbudBattery::empty(),
                single_bud_ble_input_switch: false,
                auto_sleep: None,
                auto_standby_secs: None,
                input_source: None,
                gaming_mode: None,
                wear_status: None,
                dongle_fw: None,
                earbud_left_fw: None,
                earbud_right_fw: None,
            },
        )
        .await
    }

    pub(crate) async fn apply_write_on_best_transport(
        &self,
        ep: &ResolvedEndpoints,
        write: &RazerSettingWrite,
    ) -> Result<&'static str, RazerProtocolError> {
        let clock = self.clock_ref();
        if ep.usb_endpoint_id.is_some() {
            let mut hid = self.open_v4_hid().await?;
            if ep.bt_connected
                && let Some(bt_mac) = ep.bt_mac.as_deref()
                && probe_dongle_link_hid(hid.as_mut(), clock).await
                    == DongleLinkProbe::ConfirmedZero
            {
                let mut ble = self.open_v4_ble(bt_mac).await?;
                let mut t = V4Transport::Ble(ble.as_mut());
                return apply_setting(&mut t, clock, write).await;
            }
            let mut t = V4Transport::Hid(hid.as_mut());
            return apply_setting(&mut t, clock, write).await;
        }
        if let Some(bt_mac) = ep.bt_mac.as_deref() {
            let mut ble = self.open_v4_ble(bt_mac).await?;
            let mut t = V4Transport::Ble(ble.as_mut());
            return apply_setting(&mut t, clock, write).await;
        }
        Err(RazerProtocolError::NotFound(
            "no active razer transport available".to_owned(),
        ))
    }
}

impl RazerFirmwareTransports for RazerTransportProvider {
    fn open_dongle_v4_hid(
        &self,
    ) -> BoxFuture<'_, Result<Box<dyn HidTransport>, RazerFirmwareError>> {
        Box::pin(async move { self.open_v4_hid().await.map_err(RazerFirmwareError::from) })
    }

    fn open_dongle_race_hid(
        &self,
    ) -> BoxFuture<'_, Result<Box<dyn HidTransport>, RazerFirmwareError>> {
        Box::pin(async move {
            self.open_race_hid_raw()
                .await
                .map_err(RazerFirmwareError::from)
        })
    }

    fn open_case_hid(&self) -> BoxFuture<'_, Result<Box<dyn HidTransport>, RazerFirmwareError>> {
        Box::pin(async move {
            self.open_case_hid_raw()
                .await
                .map_err(RazerFirmwareError::from)
        })
    }

    fn open_ble<'a>(
        &'a self,
        bt_address: &'a str,
    ) -> BoxFuture<'a, Result<Box<dyn BleGattTransport>, RazerFirmwareError>> {
        Box::pin(async move {
            self.open_v4_ble(bt_address)
                .await
                .map_err(RazerFirmwareError::from)
        })
    }

    fn rfcomm(&self) -> &dyn RfcommConnector {
        match &self.backend {
            BackendKind::Live => &self.live_rfcomm,
            BackendKind::Fixture(_) => &self.fixture_rfcomm,
        }
    }

    fn http(&self) -> &dyn HttpClient {
        self.fixture_http
            .as_ref()
            .map_or(&self.live_http as &dyn HttpClient, |f| f as &dyn HttpClient)
    }

    fn clock(&self) -> &dyn Clock {
        &self.clock
    }

    fn has_dongle(&self) -> bool {
        ResolvedEndpoints::from_matched(&self.snapshot_matched())
            .usb_endpoint_id
            .is_some()
    }

    fn has_case(&self) -> bool {
        ResolvedEndpoints::from_matched(&self.snapshot_matched())
            .case_endpoint_id
            .is_some()
    }
}
