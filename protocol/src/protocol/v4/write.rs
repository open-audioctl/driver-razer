//! Typed Razer V4 setting writes and BLE stuck-2.4 GHz link recovery.

use std::time::Duration;

use open_audioctl_transport::{BleGattTransport, Clock};

use crate::models::RAZER_V4_BLE_NOTIFY_UUID;

use super::codec::{
    BleFrameMode, V4Transport, encode_eq_band_db, exchange_ble_one, exchange_ble_tlv_set,
};
use super::types::{AncMode, EqPreset, InputSource, RazerProtocolError, V4Request};
use super::{
    CLS_AUDIO, CLS_POWER, CMD_GET_INPUT_SOURCE, CMD_SET_ANC, CMD_SET_AUDIO_PROMPTS,
    CMD_SET_AUTO_PAUSE, CMD_SET_AUTO_SLEEP, CMD_SET_AUTO_STANDBY, CMD_SET_DND, CMD_SET_EQ_BANDS,
    CMD_SET_EQ_PRESET, CMD_SET_GAMING_MODE, CMD_SET_INPUT_SOURCE, CMD_SET_TOUCH_GESTURES,
    INPUT_SOURCE_BLUETOOTH, INPUT_SOURCE_USB, VALID_STANDBY_SECS,
};

const BOUNCE_POLL_ATTEMPTS: usize = 7;
const BOUNCE_POLL_INTERVAL: Duration = Duration::from_millis(350);

/// Result of checking/recovering an earbud connected over BLE while stuck in 2.4 GHz mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stuck24gOutcome {
    /// Earbud was stuck in 2.4 GHz mode (`18/9D == 1`) with no ULL2 ADV; bounced BT -> 2.4 GHz.
    Recovered,
    /// Earbud is intentionally in Bluetooth mode (`18/9D == 0`) or did not report stuck 2.4 GHz.
    NotStuck,
}

/// Strictly typed Razer V4 setting write request.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RazerSettingWrite {
    /// Set ANC/ambient mode (`18/06`).
    Mode(AncMode),
    /// Set EQ preset (`18/00`).
    EqPreset(EqPreset),
    /// Write 10-band custom EQ curve gains in `-6..=6` dB (`18/01`).
    EqBands([i64; 10]),
    /// Set Bluetooth call DND (`18/05`).
    DoNotDisturb(bool),
    /// Set wear-sensor auto-pause (`18/1E`).
    PlaybackByWearing(bool),
    /// Set touch gestures (`18/22`).
    TouchGestures(bool),
    /// Set voice prompts (`18/10`).
    AudioPrompts(bool),
    /// Set auto-standby timeout in seconds (`07/03`).
    AutoStandby(u16),
    /// Set auto-sleep enable (`07/08`).
    AutoSleep(bool),
    /// Set Bluetooth gaming mode (`18/09`).
    GamingMode(bool),
    /// Set active wireless input source (`18/1D`).
    InputSource(InputSource),
}

impl RazerSettingWrite {
    /// Encode this typed write into a [`V4Request`] and its owning section identifier.
    ///
    /// # Errors
    ///
    /// Returns [`RazerProtocolError::InvalidArgs`] if an EQ band gain or standby duration is
    /// outside the hardware-supported range.
    pub fn build_request(&self) -> Result<(V4Request, &'static str), RazerProtocolError> {
        match *self {
            Self::Mode(mode) => Ok((
                V4Request::earbuds(CLS_AUDIO, CMD_SET_ANC, &[0x00, mode.to_wire_byte(), 0x00]),
                "noise",
            )),
            Self::EqPreset(preset) => Ok((
                V4Request::earbuds(
                    CLS_AUDIO,
                    CMD_SET_EQ_PRESET,
                    &[0x01, 0x01, 0x00, preset.to_wire_id()],
                ),
                "eq",
            )),
            Self::EqBands(bands) => {
                let mut args = Vec::with_capacity(12);
                args.push(0x01);
                args.push(0x01);
                for gain in bands {
                    args.push(encode_eq_band_db(gain)?);
                }
                Ok((V4Request::earbuds(CLS_AUDIO, CMD_SET_EQ_BANDS, &args), "eq"))
            }
            Self::DoNotDisturb(enabled) => Ok((
                V4Request::earbuds(CLS_AUDIO, CMD_SET_DND, &[0x00, u8::from(enabled)]),
                "speech",
            )),
            Self::PlaybackByWearing(enabled) => Ok((
                V4Request::earbuds(CLS_AUDIO, CMD_SET_AUTO_PAUSE, &[0x00, u8::from(enabled)]),
                "speech",
            )),
            Self::TouchGestures(enabled) => Ok((
                V4Request::earbuds(
                    CLS_AUDIO,
                    CMD_SET_TOUCH_GESTURES,
                    &[0x01, u8::from(enabled)],
                ),
                "speech",
            )),
            Self::AudioPrompts(enabled) => Ok((
                V4Request::earbuds(
                    CLS_AUDIO,
                    CMD_SET_AUDIO_PROMPTS,
                    &[0x01, 0xFF, u8::from(enabled)],
                ),
                "speech",
            )),
            Self::AutoStandby(secs) => {
                if !VALID_STANDBY_SECS.contains(&secs) {
                    return Err(RazerProtocolError::InvalidArgs(format!(
                        "unsupported auto_standby seconds: {secs}"
                    )));
                }
                let bytes = secs.to_be_bytes();
                Ok((
                    V4Request::earbuds(CLS_POWER, CMD_SET_AUTO_STANDBY, &bytes),
                    "device",
                ))
            }
            Self::AutoSleep(enabled) => Ok((
                V4Request::earbuds(CLS_POWER, CMD_SET_AUTO_SLEEP, &[0x00, u8::from(enabled)]),
                "device",
            )),
            Self::GamingMode(enabled) => Ok((
                V4Request::earbuds(CLS_AUDIO, CMD_SET_GAMING_MODE, &[0x00, u8::from(enabled)]),
                "device",
            )),
            Self::InputSource(source) => Ok((
                V4Request::earbuds(CLS_AUDIO, CMD_SET_INPUT_SOURCE, &[source.to_wire_byte()]),
                "device",
            )),
        }
    }
}

/// Check over BLE whether an earbud is stuck in 2.4 GHz mode (`18/9D == 1`) with no active
/// ULL2 advertising and, if so, bounce `inputSource` (`BT -> 2.4 GHz`) via `opcode=0x02` TLV SET
/// so the firmware restarts ULL2 advertising even for a single Partner earbud.
///
/// # Errors
///
/// Returns [`RazerProtocolError`] if BLE GATT communication fails or the device rejects the bounce.
pub async fn recover_stuck_24g_over_ble(
    ble: &mut dyn BleGattTransport,
    clock: &dyn Clock,
) -> Result<Stuck24gOutcome, RazerProtocolError> {
    ble.subscribe(RAZER_V4_BLE_NOTIFY_UUID).await?;
    let get_src = V4Request::earbuds(CLS_AUDIO, CMD_GET_INPUT_SOURCE, &[]);
    let initial = exchange_ble_one(ble, clock, &get_src, BleFrameMode::Standard).await?;
    if !initial.is_ok() || initial.args.first().copied() != Some(INPUT_SOURCE_USB) {
        return Ok(Stuck24gOutcome::NotStuck);
    }

    let to_bt = V4Request::earbuds(CLS_AUDIO, CMD_SET_INPUT_SOURCE, &[INPUT_SOURCE_BLUETOOTH]);
    let bt_resp = exchange_ble_one(ble, clock, &to_bt, BleFrameMode::TlvSet).await?;
    if !bt_resp.is_ok() {
        return Err(RazerProtocolError::Protocol(format!(
            "ble tlv set inputSource=bluetooth rejected (status=0x{:02x})",
            bt_resp.status
        )));
    }

    for _ in 0..BOUNCE_POLL_ATTEMPTS {
        clock.sleep(BOUNCE_POLL_INTERVAL).await;
        if let Ok(cur) = exchange_ble_one(ble, clock, &get_src, BleFrameMode::Standard).await
            && cur.is_ok()
            && cur.args.first().copied() == Some(INPUT_SOURCE_BLUETOOTH)
        {
            break;
        }
    }

    let to_usb = V4Request::earbuds(CLS_AUDIO, CMD_SET_INPUT_SOURCE, &[INPUT_SOURCE_USB]);
    let usb_resp = exchange_ble_one(ble, clock, &to_usb, BleFrameMode::TlvSet).await?;
    if !usb_resp.is_ok() {
        return Err(RazerProtocolError::Protocol(format!(
            "ble tlv set inputSource=usb rejected (status=0x{:02x})",
            usb_resp.status
        )));
    }

    Ok(Stuck24gOutcome::Recovered)
}

/// Apply one typed Razer V4 setting write over HID or BLE, returning the affected section ID.
///
/// Over BLE, switching `inputSource` to USB checks for a stuck 2.4 GHz earbud via
/// [`recover_stuck_24g_over_ble`] first and retries `status == 0x03` rejections using
/// `opcode=0x02` TLV SET.
///
/// # Errors
///
/// Returns [`RazerProtocolError`] on invalid values, transport failures, or device rejections.
pub async fn apply_setting(
    transport: &mut V4Transport<'_>,
    clock: &dyn Clock,
    write: &RazerSettingWrite,
) -> Result<&'static str, RazerProtocolError> {
    let (req, section) = write.build_request()?;

    if matches!(write, RazerSettingWrite::InputSource(InputSource::Usb))
        && let V4Transport::Ble(ble) = transport
        && matches!(
            recover_stuck_24g_over_ble(*ble, clock).await,
            Ok(Stuck24gOutcome::Recovered)
        )
    {
        return Ok(section);
    }

    let resps = transport
        .exchange_batch(clock, std::slice::from_ref(&req))
        .await?;
    let mut final_resp = resps.into_iter().next().ok_or_else(|| {
        RazerProtocolError::Protocol("empty response for setting write".to_owned())
    })?;

    if matches!(write, RazerSettingWrite::InputSource(_))
        && final_resp.status == 0x03
        && let V4Transport::Ble(ble) = transport
    {
        final_resp = exchange_ble_tlv_set(*ble, clock, &req).await?;
    }

    if !final_resp.is_ok() {
        if final_resp.status == 0x03 {
            return Err(RazerProtocolError::RejectedSingleBud(format!(
                "device rejected {:02x}/{:02x} with status 0x03",
                req.cls, req.cmd
            )));
        }
        return Err(RazerProtocolError::Protocol(format!(
            "device rejected {:02x}/{:02x} (status=0x{:02x})",
            req.cls, req.cmd, final_resp.status
        )));
    }
    Ok(section)
}
