//! Typed Razer V4 state snapshots and live HID/BLE readers.

use open_audioctl_transport::{BleGattTransport, Clock, HidTransport};

use crate::protocol::route::DongleLinkProbe;

use super::codec::{
    V4Transport, decode_eq_band_db, exchange_ble_batch, exchange_hid_batch, parse_battery,
    parse_dongle_fw_version, parse_earbuds_fw_versions, parse_link_status, parse_wear_status,
    resolve_link_with_fallback,
};
use super::types::{
    AncMode, EarbudBattery, EqPreset, InputSource, LinkAvailability, MicMuteState,
    RazerProtocolError, RazerRoute, V4Request, WearStatus,
};
use super::{
    CLS_AUDIO, CLS_INFO, CLS_POWER, CMD_GET_ANC, CMD_GET_AUDIO_PROMPTS, CMD_GET_AUTO_PAUSE,
    CMD_GET_AUTO_SLEEP, CMD_GET_AUTO_STANDBY, CMD_GET_BATTERY, CMD_GET_DND, CMD_GET_EQ_BANDS,
    CMD_GET_EQ_PRESET, CMD_GET_FW_VERSION, CMD_GET_GAMING_MODE, CMD_GET_INPUT_SOURCE,
    CMD_GET_LINK_STATUS, CMD_GET_MIC_MUTE, CMD_GET_TOUCH_GESTURES, CMD_GET_WEAR_STATUS,
    EQ_PRESET_CUSTOM,
};

/// Live firmware versions (3-component format), battery levels, and dongle link bitmask.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RazerFirmwareVersions {
    /// USB 2.4 GHz dongle firmware version (3 components, e.g. `"1.6.0"`).
    pub dongle: Option<String>,
    /// Left earbud firmware version (3 components).
    pub earbud_left: Option<String>,
    /// Right earbud firmware version (3 components).
    pub earbud_right: Option<String>,
    /// Live left earbud battery percentage.
    pub battery_left: Option<u8>,
    /// Live right earbud battery percentage.
    pub battery_right: Option<u8>,
    /// Live dongle RF link bitmask (`0..=3`).
    pub dongle_link: Option<u8>,
}

/// Result of lightweight metrics polling (`read_metrics`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetricsRead {
    /// Raw 2.4 GHz dongle link bitmask (`0..=3`).
    pub dongle_link: u8,
    /// Raw Bluetooth link bitmask (`0..=3`).
    pub bt_link: u8,
    /// Resolved link availability.
    pub link: LinkAvailability,
    /// Resolved active wireless route.
    pub route: Option<RazerRoute>,
    /// Live earbud battery reading.
    pub battery: EarbudBattery,
}

/// Decoded overview snapshot data (`18/9A`, `07/80`, `18/86`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverviewState {
    /// Raw 2.4 GHz dongle link bitmask.
    pub dongle_link: u8,
    /// Raw Bluetooth link bitmask.
    pub bt_link: u8,
    /// Resolved link availability.
    pub link: LinkAvailability,
    /// Resolved active wireless route.
    pub route: Option<RazerRoute>,
    /// Live earbud battery reading.
    pub battery: EarbudBattery,
    /// Active noise control mode.
    pub mode: Option<AncMode>,
}

/// Decoded noise-control section state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoiseState {
    /// Resolved link availability.
    pub link: LinkAvailability,
    /// Resolved active wireless route.
    pub route: Option<RazerRoute>,
    /// Active noise control mode.
    pub mode: Option<AncMode>,
}

/// Decoded equalizer section state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EqState {
    /// Resolved link availability.
    pub link: LinkAvailability,
    /// Resolved active wireless route.
    pub route: Option<RazerRoute>,
    /// Active equalizer preset.
    pub preset: EqPreset,
    /// 10-band custom equalizer gains in `-6..=6` dB.
    pub bands: [i64; 10],
}

impl EqState {
    /// Compute an opaque deterministic revision token that changes whenever the preset or any
    /// band gain changes.
    #[must_use]
    pub fn revision(&self) -> String {
        let mut rev = String::with_capacity(48);
        rev.push_str(self.preset.as_str());
        for g in self.bands {
            rev.push(':');
            rev.push_str(&g.to_string());
        }
        rev
    }
}

/// Decoded speech/controls/prompts section state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeechState {
    /// Resolved link availability.
    pub link: LinkAvailability,
    /// Resolved active wireless route.
    pub route: Option<RazerRoute>,
    /// Block incoming Bluetooth calls while on USB 2.4 GHz.
    pub do_not_disturb: Option<bool>,
    /// Auto-pause playback when removing an earbud.
    pub playback_by_wearing: Option<bool>,
    /// Enable touch gestures on earbuds.
    pub touch_gestures: Option<bool>,
    /// Enable earbud voice prompts.
    pub audio_prompts: Option<bool>,
    /// Current headset microphone mute state.
    pub mic_mute: MicMuteState,
}

/// Decoded power, connectivity, and device-info section state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfoState {
    /// Raw 2.4 GHz dongle link bitmask.
    pub dongle_link: u8,
    /// Raw Bluetooth link bitmask.
    pub bt_link: u8,
    /// Resolved link availability.
    pub link: LinkAvailability,
    /// Resolved active wireless route.
    pub route: Option<RazerRoute>,
    /// Live earbud battery reading.
    pub battery: EarbudBattery,
    /// Whether `inputSource` can be written over single-bud BLE TLV SET.
    pub single_bud_ble_input_switch: bool,
    /// Auto-sleep enabled flag.
    pub auto_sleep: Option<bool>,
    /// Auto-standby timeout in seconds (`0`, `300`, `900`, `1800`, `2700`, `3600`).
    pub auto_standby_secs: Option<u16>,
    /// Active wireless input source (`usb` or `bluetooth`).
    pub input_source: Option<InputSource>,
    /// Bluetooth low-latency gaming mode.
    pub gaming_mode: Option<bool>,
    /// In-ear wear sensor status.
    pub wear_status: Option<WearStatus>,
    /// Dongle firmware version (3 components).
    pub dongle_fw: Option<String>,
    /// Left earbud firmware version (3 components).
    pub earbud_left_fw: Option<String>,
    /// Right earbud firmware version (3 components).
    pub earbud_right_fw: Option<String>,
}

/// Probe USB dongle link status (`18/9A`), distinguishing transport/protocol errors from a
/// confirmed zero link (`0`).
pub async fn probe_dongle_link_hid(
    hid: &mut dyn HidTransport,
    clock: &dyn Clock,
) -> DongleLinkProbe {
    let Ok(resps) = exchange_hid_batch(
        hid,
        clock,
        &[V4Request::earbuds(CLS_AUDIO, CMD_GET_LINK_STATUS, &[0x01])],
    )
    .await
    else {
        return DongleLinkProbe::Error;
    };
    let Some(resp) = resps.first() else {
        return DongleLinkProbe::Error;
    };
    if !resp.is_ok() || resp.args.len() < 3 {
        return DongleLinkProbe::Error;
    }
    let (dongle_link, _) = parse_link_status(resp);
    if dongle_link == 0 {
        DongleLinkProbe::ConfirmedZero
    } else {
        DongleLinkProbe::Linked(dongle_link)
    }
}

/// Probe USB dongle link status (`18/9A`) and earbud battery (`07/80`) in one HID batch,
/// distinguishing probe errors from a confirmed zero link.
pub async fn probe_dongle_link_and_battery_hid(
    hid: &mut dyn HidTransport,
    clock: &dyn Clock,
) -> (DongleLinkProbe, EarbudBattery) {
    let Ok(resps) = exchange_hid_batch(
        hid,
        clock,
        &[
            V4Request::earbuds(CLS_AUDIO, CMD_GET_LINK_STATUS, &[0x01]),
            V4Request::earbuds(CLS_POWER, CMD_GET_BATTERY, &[]),
        ],
    )
    .await
    else {
        return (DongleLinkProbe::Error, EarbudBattery::empty());
    };
    if resps.len() < 2 || !resps[0].is_ok() || resps[0].args.len() < 3 {
        return (DongleLinkProbe::Error, EarbudBattery::empty());
    }
    let (dongle_link, _) = parse_link_status(&resps[0]);
    let probe = if dongle_link == 0 {
        DongleLinkProbe::ConfirmedZero
    } else {
        DongleLinkProbe::Linked(dongle_link)
    };
    let battery = parse_battery(&resps[1]);
    (probe, battery)
}

/// Read lightweight link and battery metrics (`18/9A`, `07/80`) without probing firmware or other sections.
///
/// # Errors
///
/// Returns [`RazerProtocolError`] if transport communication fails.
pub async fn read_metrics_state(
    transport: &mut V4Transport<'_>,
    clock: &dyn Clock,
) -> Result<MetricsRead, RazerProtocolError> {
    let fallback = Some(transport.fallback_route());
    let resps = transport
        .exchange_batch(
            clock,
            &[
                V4Request::earbuds(CLS_AUDIO, CMD_GET_LINK_STATUS, &[0x01]),
                V4Request::earbuds(CLS_POWER, CMD_GET_BATTERY, &[]),
            ],
        )
        .await?;
    let (dongle_link, bt_link, link, route) =
        resolve_link_with_fallback(fallback, &resps[0], Some(&resps[1]), &[&resps[1]]);
    let battery = parse_battery(&resps[1]);
    Ok(MetricsRead {
        dongle_link,
        bt_link,
        link,
        route,
        battery,
    })
}

/// Read overview state (`18/9A`, `07/80`, `18/86`).
///
/// # Errors
///
/// Returns [`RazerProtocolError`] if transport communication fails.
pub async fn read_overview_state(
    transport: &mut V4Transport<'_>,
    clock: &dyn Clock,
) -> Result<OverviewState, RazerProtocolError> {
    let fallback = Some(transport.fallback_route());
    let resps = transport
        .exchange_batch(
            clock,
            &[
                V4Request::earbuds(CLS_AUDIO, CMD_GET_LINK_STATUS, &[0x01]),
                V4Request::earbuds(CLS_POWER, CMD_GET_BATTERY, &[]),
                V4Request::earbuds(CLS_AUDIO, CMD_GET_ANC, &[0x00]),
            ],
        )
        .await?;
    let (dongle_link, bt_link, link, route) = resolve_link_with_fallback(
        fallback,
        &resps[0],
        Some(&resps[1]),
        &[&resps[1], &resps[2]],
    );
    let battery = parse_battery(&resps[1]);
    let mode = if resps[2].is_ok() && resps[2].args.len() >= 2 {
        AncMode::from_wire_byte(resps[2].args[1])
    } else {
        None
    };
    Ok(OverviewState {
        dongle_link,
        bt_link,
        link,
        route,
        battery,
        mode,
    })
}

/// Read noise-control section state (`18/9A`, `18/86`).
///
/// # Errors
///
/// Returns [`RazerProtocolError`] if transport communication fails.
pub async fn read_noise_state(
    transport: &mut V4Transport<'_>,
    clock: &dyn Clock,
) -> Result<NoiseState, RazerProtocolError> {
    let fallback = Some(transport.fallback_route());
    let resps = transport
        .exchange_batch(
            clock,
            &[
                V4Request::earbuds(CLS_AUDIO, CMD_GET_LINK_STATUS, &[0x01]),
                V4Request::earbuds(CLS_AUDIO, CMD_GET_ANC, &[0x00]),
            ],
        )
        .await?;
    let (_, _, link, route) = resolve_link_with_fallback(fallback, &resps[0], None, &[&resps[1]]);
    let mode = if resps[1].is_ok() && resps[1].args.len() >= 2 {
        AncMode::from_wire_byte(resps[1].args[1])
    } else {
        None
    };
    Ok(NoiseState { link, route, mode })
}

/// Read equalizer section state (`18/9A`, `18/80`, `18/81`).
///
/// # Errors
///
/// Returns [`RazerProtocolError`] if transport communication fails.
pub async fn read_eq_state(
    transport: &mut V4Transport<'_>,
    clock: &dyn Clock,
) -> Result<EqState, RazerProtocolError> {
    let fallback = Some(transport.fallback_route());
    let resps = transport
        .exchange_batch(
            clock,
            &[
                V4Request::earbuds(CLS_AUDIO, CMD_GET_LINK_STATUS, &[0x01]),
                V4Request::earbuds(CLS_AUDIO, CMD_GET_EQ_PRESET, &[0x00, 0x01]),
                V4Request::earbuds(CLS_AUDIO, CMD_GET_EQ_BANDS, &[0x01, 0x01]),
            ],
        )
        .await?;
    let (_, _, link, route) =
        resolve_link_with_fallback(fallback, &resps[0], None, &[&resps[1], &resps[2]]);
    let preset_id = if resps[1].is_ok() && resps[1].args.len() >= 4 {
        resps[1].args[3]
    } else {
        EQ_PRESET_CUSTOM
    };
    let preset = EqPreset::from_wire_id(preset_id);
    let bands_ok = resps[2].is_ok() && resps[2].args.len() >= 12;
    let mut bands = [0i64; 10];
    if bands_ok {
        for (idx, slot) in bands.iter_mut().enumerate() {
            *slot = decode_eq_band_db(resps[2].args[2 + idx]);
        }
    }
    Ok(EqState {
        link,
        route,
        preset,
        bands,
    })
}

/// Read speech, gesture, and prompt controls (`18/9A`, `18/85`, `18/9E`, `18/A2`, `18/90`, `18/84`).
///
/// # Errors
///
/// Returns [`RazerProtocolError`] if transport communication fails.
pub async fn read_speech_state(
    transport: &mut V4Transport<'_>,
    clock: &dyn Clock,
) -> Result<SpeechState, RazerProtocolError> {
    let fallback = Some(transport.fallback_route());
    let resps = transport
        .exchange_batch(
            clock,
            &[
                V4Request::earbuds(CLS_AUDIO, CMD_GET_LINK_STATUS, &[0x01]),
                V4Request::earbuds(CLS_AUDIO, CMD_GET_DND, &[0x00]),
                V4Request::earbuds(CLS_AUDIO, CMD_GET_AUTO_PAUSE, &[0x00]),
                V4Request::earbuds(CLS_AUDIO, CMD_GET_TOUCH_GESTURES, &[0x01]),
                V4Request::earbuds(CLS_AUDIO, CMD_GET_AUDIO_PROMPTS, &[0x01, 0xFF]),
                V4Request::earbuds(CLS_AUDIO, CMD_GET_MIC_MUTE, &[0x00, 0x02]),
            ],
        )
        .await?;
    let (_, _, link, route) = resolve_link_with_fallback(
        fallback,
        &resps[0],
        None,
        &[&resps[1], &resps[2], &resps[3], &resps[4], &resps[5]],
    );
    let do_not_disturb =
        (resps[1].is_ok() && resps[1].args.len() >= 2).then(|| resps[1].args[1] != 0);
    let playback_by_wearing =
        (resps[2].is_ok() && resps[2].args.len() >= 2).then(|| resps[2].args[1] != 0);
    let touch_gestures =
        (resps[3].is_ok() && resps[3].args.len() >= 2).then(|| resps[3].args[1] != 0);
    let audio_prompts =
        (resps[4].is_ok() && resps[4].args.len() >= 3).then(|| resps[4].args[2] != 0);
    let mic_mute = if resps[5].is_ok() && resps[5].args.len() >= 3 {
        if resps[5].args[2] != 0 {
            MicMuteState::Muted
        } else {
            MicMuteState::Unmuted
        }
    } else {
        MicMuteState::Unknown
    };
    Ok(SpeechState {
        link,
        route,
        do_not_disturb,
        playback_by_wearing,
        touch_gestures,
        audio_prompts,
        mic_mute,
    })
}

/// Read power, connectivity, wear status, and firmware info section state.
///
/// # Errors
///
/// Returns [`RazerProtocolError`] if transport communication fails.
pub async fn read_device_info_state(
    transport: &mut V4Transport<'_>,
    clock: &dyn Clock,
) -> Result<DeviceInfoState, RazerProtocolError> {
    let is_ble = matches!(transport, V4Transport::Ble(_));
    let fallback = Some(transport.fallback_route());
    let resps = transport
        .exchange_batch(
            clock,
            &[
                V4Request::earbuds(CLS_AUDIO, CMD_GET_LINK_STATUS, &[0x01]),
                V4Request::earbuds(CLS_POWER, CMD_GET_BATTERY, &[]),
                V4Request::earbuds(CLS_AUDIO, CMD_GET_WEAR_STATUS, &[]),
                V4Request::earbuds(CLS_POWER, CMD_GET_AUTO_STANDBY, &[]),
                V4Request::earbuds(CLS_POWER, CMD_GET_AUTO_SLEEP, &[0x00]),
                V4Request::dongle(CLS_INFO, CMD_GET_FW_VERSION, &[]),
                V4Request::earbuds(CLS_INFO, CMD_GET_FW_VERSION, &[]),
                V4Request::earbuds(CLS_AUDIO, CMD_GET_GAMING_MODE, &[]),
                V4Request::earbuds(CLS_AUDIO, CMD_GET_INPUT_SOURCE, &[]),
            ],
        )
        .await?;
    let earbud_resps = [
        &resps[1], &resps[2], &resps[3], &resps[4], &resps[6], &resps[7], &resps[8],
    ];
    let (dongle_link, bt_link, link, route) =
        resolve_link_with_fallback(fallback, &resps[0], Some(&resps[1]), &earbud_resps);
    let battery = parse_battery(&resps[1]);
    let auto_standby_secs = if resps[3].is_ok() && resps[3].args.len() >= 2 {
        Some(u16::from_be_bytes([resps[3].args[0], resps[3].args[1]]))
    } else {
        None
    };
    let auto_sleep = (resps[4].is_ok() && resps[4].args.len() >= 2).then(|| resps[4].args[1] != 0);
    let gaming_mode = (resps[7].is_ok() && resps[7].args.len() >= 2).then(|| resps[7].args[1] != 0);
    let input_source = resps[8]
        .is_ok()
        .then(|| resps[8].args.first().copied())
        .flatten()
        .and_then(InputSource::from_wire_byte);
    let dongle_fw = parse_dongle_fw_version(&resps[5]);
    let (earbud_left_fw, earbud_right_fw) = parse_earbuds_fw_versions(&resps[6]);

    Ok(DeviceInfoState {
        dongle_link,
        bt_link,
        link,
        route,
        battery,
        single_bud_ble_input_switch: is_ble && link == LinkAvailability::SingleEarbud,
        auto_sleep,
        auto_standby_secs,
        input_source,
        gaming_mode,
        wear_status: parse_wear_status(&resps[2]),
        dongle_fw,
        earbud_left_fw,
        earbud_right_fw,
    })
}

/// Read dongle firmware, earbud L/R firmware, link state, and battery over the USB dongle HID.
///
/// # Errors
///
/// Returns [`RazerProtocolError`] if the HID exchange fails.
pub async fn read_firmware_versions_usb(
    hid: &mut dyn HidTransport,
    clock: &dyn Clock,
) -> Result<RazerFirmwareVersions, RazerProtocolError> {
    let reqs = [
        V4Request::dongle(CLS_INFO, CMD_GET_FW_VERSION, &[]),
        V4Request::earbuds(CLS_AUDIO, CMD_GET_LINK_STATUS, &[0x01]),
        V4Request::earbuds(CLS_INFO, CMD_GET_FW_VERSION, &[]),
        V4Request::earbuds(CLS_POWER, CMD_GET_BATTERY, &[]),
    ];
    let resps = exchange_hid_batch(hid, clock, &reqs).await?;
    let dongle = parse_dongle_fw_version(&resps[0]);
    let dongle_link =
        (resps[1].is_ok() && resps[1].args.len() >= 3).then(|| parse_link_status(&resps[1]).0);
    let (earbud_left, earbud_right) = parse_earbuds_fw_versions(&resps[2]);
    let battery = parse_battery(&resps[3]);
    Ok(RazerFirmwareVersions {
        dongle,
        earbud_left,
        earbud_right,
        battery_left: battery.left,
        battery_right: battery.right,
        dongle_link,
    })
}

/// Read left/right earbud firmware and battery levels over Razer V4 BLE GATT.
///
/// # Errors
///
/// Returns [`RazerProtocolError`] if the BLE GATT exchange fails.
pub async fn read_firmware_versions_ble(
    ble: &mut dyn BleGattTransport,
    clock: &dyn Clock,
) -> Result<RazerFirmwareVersions, RazerProtocolError> {
    let reqs = [
        V4Request::earbuds(CLS_INFO, CMD_GET_FW_VERSION, &[]),
        V4Request::earbuds(CLS_POWER, CMD_GET_BATTERY, &[]),
    ];
    let resps = exchange_ble_batch(ble, clock, &reqs).await?;
    let (earbud_left, earbud_right) = parse_earbuds_fw_versions(&resps[0]);
    let battery = parse_battery(&resps[1]);
    Ok(RazerFirmwareVersions {
        dongle: None,
        earbud_left,
        earbud_right,
        battery_left: battery.left,
        battery_right: battery.right,
        dongle_link: None,
    })
}
