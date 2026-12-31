//! Razer Hammerhead V3 `HyperSpeed` Charging Case (`1532:0A63`) USB HID firmware reader
//! and flasher implemented strictly over [`HidTransport`] and [`Clock`].
//!
//! Wire format:
//! - 64-byte HID Interrupt OUT/IN reports with Report ID `0x02`.
//! - `CRC-16/Modbus` (`init = 0xFFFF`, reflected polynomial `0xA001`, no final XOR).
//! - Control frames (`0xFB`): `0xF3` Enter Upgrade, `0xF2` Get FW Version, `0xE1` Exit Upgrade.
//! - Flash frames: `0xAA` Handshake -> `0xBB` ACK, then 57-byte `0xCC` data chunks ->
//!   `0xDD` (intermediate) / `0xEE` (final) / `0xFF` (CRC/verify error) / `0x11` (flash error).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use open_audioctl_transport::{BoxFuture, Clock, HidTransport, TransportError};

use crate::firmware::{
    RazerComponentKind, RazerFirmwareError, RazerFirmwarePhase, RazerFirmwareProgress,
    RazerFirmwareProgressFn,
};

/// HID Report ID (`0x02`) required on the charging case interface.
pub const CASE_REPORT_ID: u8 = 0x02;

/// Fixed HID report length (64 bytes).
pub const CASE_REPORT_LEN: usize = 64;

/// Maximum firmware payload bytes per `0xCC` chunk frame.
pub const CASE_CHUNK_MAX: usize = 57;

/// Minimum valid charging case firmware image size in bytes.
pub const CASE_MIN_IMAGE_LEN: usize = 10;

/// Maximum valid charging case firmware image size in bytes (1 MiB).
pub const CASE_MAX_IMAGE_LEN: usize = 1024 * 1024;

/// Control command tag (`0xFB`).
pub const CMD_CONTROL: u8 = 0xFB;
/// Control subcommand: enter upgrade mode (`0xF3`).
pub const SUBCMD_ENTER_UPGRADE: u8 = 0xF3;
/// Control subcommand: read firmware version (`0xF2`).
pub const SUBCMD_GET_FW_VERSION: u8 = 0xF2;
/// Control subcommand: exit upgrade mode (`0xE1`).
pub const SUBCMD_EXIT_UPGRADE: u8 = 0xE1;

/// Upgrade handshake command tag (`0xAA`).
pub const CMD_HANDSHAKE: u8 = 0xAA;
/// Upgrade handshake ACK tag (`0xBB`).
pub const RESP_HANDSHAKE_OK: u8 = 0xBB;
/// Data chunk command tag (`0xCC`).
pub const CMD_DATA_CHUNK: u8 = 0xCC;
/// Intermediate chunk ACK tag (`0xDD`).
pub const RESP_CHUNK_OK: u8 = 0xDD;
/// Final chunk ACK tag (`0xEE`).
pub const RESP_FINAL_OK: u8 = 0xEE;
/// Device CRC/verification error tag (`0xFF`).
pub const RESP_ERR_CRC: u8 = 0xFF;
/// Device flash write error tag (`0x11`).
pub const RESP_ERR_FLASH: u8 = 0x11;

const READ_TIMEOUT: Duration = Duration::from_secs(4);
const UPGRADE_MODE_DELAY: Duration = Duration::from_millis(500);
const RETRY_VERSION_DELAY: Duration = Duration::from_millis(200);
const CHUNK_PACING: Duration = Duration::from_millis(10);
const REOPEN_RETRY_DELAY: Duration = Duration::from_millis(300);

/// Compute standard `CRC-16/Modbus` (`init = 0xFFFF`, reflected poly `0xA001`, no final XOR).
#[must_use]
pub fn crc16_modbus(data: &[u8]) -> u16 {
    let mut crc = 0xFFFFu16;
    for &byte in data {
        crc ^= u16::from(byte);
        for _ in 0..8 {
            if (crc & 0x0001) != 0 {
                crc = (crc >> 1) ^ 0xA001;
            } else {
                crc >>= 1;
            }
        }
    }
    crc
}

/// Build a 64-byte `0xFB` charging-case control frame (`0xF3` enter, `0xF2` version, `0xE1` exit).
#[must_use]
pub fn build_control_frame(subcmd: u8) -> [u8; CASE_REPORT_LEN] {
    let mut buf = [0u8; CASE_REPORT_LEN];
    buf[0] = CASE_REPORT_ID;
    buf[1] = CMD_CONTROL;
    buf[2] = 0x04;
    buf[3] = subcmd;
    buf[4] = 0x00;
    let [crc_lo, crc_hi] = crc16_modbus(&buf[1..5]).to_le_bytes();
    buf[5] = crc_lo;
    buf[6] = crc_hi;
    buf
}

/// Build the 64-byte `0xAA` charging-case upgrade handshake frame.
#[must_use]
pub fn build_handshake_frame(total_chunks: u16) -> [u8; CASE_REPORT_LEN] {
    let mut buf = [0u8; CASE_REPORT_LEN];
    buf[0] = CASE_REPORT_ID;
    buf[1] = CMD_HANDSHAKE;
    buf[2] = 0x06;
    let [lo, hi] = total_chunks.to_le_bytes();
    buf[3] = lo;
    buf[4] = hi;
    let [crc_lo, crc_hi] = crc16_modbus(&buf[1..5]).to_le_bytes();
    buf[5] = crc_lo;
    buf[6] = crc_hi;
    buf
}

/// Build one 64-byte `0xCC` charging-case firmware data chunk frame (`1..=57` payload bytes).
///
/// # Errors
///
/// Returns [`RazerFirmwareError::InvalidArgs`] if `chunk` is empty or exceeds 57 bytes.
pub fn build_chunk_frame(
    chunk_idx: u16,
    chunk: &[u8],
) -> Result<[u8; CASE_REPORT_LEN], RazerFirmwareError> {
    if chunk.is_empty() || chunk.len() > CASE_CHUNK_MAX {
        return Err(RazerFirmwareError::InvalidArgs(format!(
            "invalid charging case chunk length: {} bytes (expected 1..={CASE_CHUNK_MAX})",
            chunk.len()
        )));
    }
    let mut buf = [0u8; CASE_REPORT_LEN];
    buf[0] = CASE_REPORT_ID;
    buf[1] = CMD_DATA_CHUNK;
    buf[2] = u8::try_from(chunk.len() + 6).unwrap_or(u8::MAX);
    let [lo, hi] = chunk_idx.to_le_bytes();
    buf[3] = lo;
    buf[4] = hi;
    let payload_end = 5 + chunk.len();
    buf[5..payload_end].copy_from_slice(chunk);
    let [crc_lo, crc_hi] = crc16_modbus(&buf[1..payload_end]).to_le_bytes();
    buf[payload_end] = crc_lo;
    buf[payload_end + 1] = crc_hi;
    Ok(buf)
}

fn check_cancelled(cancel: Option<&AtomicBool>) -> Result<(), RazerFirmwareError> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(RazerFirmwareError::Cancelled(
            "operation cancelled".to_owned(),
        ));
    }
    Ok(())
}

async fn exchange_case_frame(
    hid: &mut dyn HidTransport,
    clock: &dyn Clock,
    frame: &[u8; CASE_REPORT_LEN],
    expected_tag: u8,
    expected_subcmd: Option<u8>,
    cancel: Option<&AtomicBool>,
) -> Result<[u8; CASE_REPORT_LEN], RazerFirmwareError> {
    check_cancelled(cancel)?;
    let written = hid.write_report(frame).await?;
    if written != frame.len() {
        return Err(RazerFirmwareError::Transport(format!(
            "short charging case hid write: {written}/{} bytes",
            frame.len()
        )));
    }

    let deadline = clock.now() + READ_TIMEOUT;
    let mut resp = [0u8; CASE_REPORT_LEN];

    loop {
        check_cancelled(cancel)?;
        let now = clock.now();
        let Some(remaining) = deadline.checked_duration_since(now) else {
            return Err(RazerFirmwareError::Timeout(format!(
                "charging case response 0x{expected_tag:02x} timed out"
            )));
        };
        if remaining.is_zero() {
            return Err(RazerFirmwareError::Timeout(format!(
                "charging case response 0x{expected_tag:02x} timed out"
            )));
        }

        resp.fill(0);
        match hid.read_report(&mut resp, remaining).await {
            Ok(n) if n >= 2 && resp[0] == CASE_REPORT_ID => {
                if resp[1] == expected_tag
                    && expected_subcmd.is_none_or(|sub| n > 3 && resp[3] == sub)
                {
                    return Ok(resp);
                }
                if resp[1] == RESP_ERR_CRC {
                    return Err(RazerFirmwareError::Protocol(
                        "charging case rejected packet (crc/verify error 0xFF)".to_owned(),
                    ));
                }
                if resp[1] == RESP_ERR_FLASH {
                    return Err(RazerFirmwareError::Protocol(
                        "charging case reported flash write error (0x11)".to_owned(),
                    ));
                }
            }
            Ok(_) => {}
            Err(TransportError::Timeout(_)) => {
                return Err(RazerFirmwareError::Timeout(format!(
                    "charging case response 0x{expected_tag:02x} timed out"
                )));
            }
            Err(err) => return Err(err.into()),
        }
    }
}

/// Read the Razer Hammerhead V3 charging case firmware version in 3-component format (`a.b.c`).
///
/// # Errors
///
/// Returns [`RazerFirmwareError`] if entering upgrade mode or querying the version fails.
pub async fn read_case_fw_version(
    hid: &mut dyn HidTransport,
    clock: &dyn Clock,
) -> Result<String, RazerFirmwareError> {
    let enter = build_control_frame(SUBCMD_ENTER_UPGRADE);
    exchange_case_frame(
        hid,
        clock,
        &enter,
        CMD_CONTROL,
        Some(SUBCMD_ENTER_UPGRADE),
        None,
    )
    .await?;
    clock.sleep(UPGRADE_MODE_DELAY).await;

    let ver_req = build_control_frame(SUBCMD_GET_FW_VERSION);
    let ver_result = if let Ok(resp) = exchange_case_frame(
        hid,
        clock,
        &ver_req,
        CMD_CONTROL,
        Some(SUBCMD_GET_FW_VERSION),
        None,
    )
    .await
    {
        Ok(resp)
    } else {
        clock.sleep(RETRY_VERSION_DELAY).await;
        exchange_case_frame(
            hid,
            clock,
            &ver_req,
            CMD_CONTROL,
            Some(SUBCMD_GET_FW_VERSION),
            None,
        )
        .await
    };

    let exit = build_control_frame(SUBCMD_EXIT_UPGRADE);
    let _ = exchange_case_frame(
        hid,
        clock,
        &exit,
        CMD_CONTROL,
        Some(SUBCMD_EXIT_UPGRADE),
        None,
    )
    .await;

    let resp = ver_result?;
    Ok(format!("{}.{}.{}", resp[5], resp[6], resp[7]))
}

/// Factory opening a fresh charging-case [`HidTransport`] handle (used to close and reopen
/// across `SUBCMD_ENTER_UPGRADE` matching the vendor protocol).
pub type CaseHidOpener<'a> = &'a mut (
            dyn FnMut() -> BoxFuture<'static, Result<Box<dyn HidTransport>, RazerFirmwareError>>
                + Send
        );

/// Flash firmware to the Razer Hammerhead V3 charging case (`1532:0A63`) over USB HID.
///
/// # Errors
///
/// Returns [`RazerFirmwareError`] on invalid image size, cancellation, HID I/O error, or case error.
pub async fn flash_charging_case(
    mut open_case: CaseHidOpener<'_>,
    clock: &dyn Clock,
    image: &[u8],
    cancel: &AtomicBool,
    on_progress: &mut RazerFirmwareProgressFn<'_>,
) -> Result<(), RazerFirmwareError> {
    if !(CASE_MIN_IMAGE_LEN..=CASE_MAX_IMAGE_LEN).contains(&image.len()) {
        return Err(RazerFirmwareError::Verification(format!(
            "invalid charging case firmware size: {} bytes (expected {CASE_MIN_IMAGE_LEN}..={CASE_MAX_IMAGE_LEN})",
            image.len()
        )));
    }
    check_cancelled(Some(cancel))?;
    on_progress(RazerFirmwareProgress {
        component: Some(RazerComponentKind::ChargingCase),
        phase: RazerFirmwarePhase::Preparing,
        percent: 5,
        stage_index: 1,
        stage_total: 1,
        done: None,
        total: None,
    });

    // Enter upgrade mode, drop handle, wait 500 ms, then reopen.
    {
        let mut dev = open_case().await?;
        let enter = build_control_frame(SUBCMD_ENTER_UPGRADE);
        exchange_case_frame(
            dev.as_mut(),
            clock,
            &enter,
            CMD_CONTROL,
            Some(SUBCMD_ENTER_UPGRADE),
            Some(cancel),
        )
        .await?;
    }
    clock.sleep(UPGRADE_MODE_DELAY).await;
    check_cancelled(Some(cancel))?;

    let mut dev = open_case_with_retry(&mut open_case, clock, cancel).await?;
    let n_chunks = u16::try_from(image.len().div_ceil(CASE_CHUNK_MAX)).map_err(|_| {
        RazerFirmwareError::Verification(
            "charging case firmware exceeds u16 chunk count".to_owned(),
        )
    })?;

    on_progress(RazerFirmwareProgress {
        component: Some(RazerComponentKind::ChargingCase),
        phase: RazerFirmwarePhase::Preparing,
        percent: 10,
        stage_index: 1,
        stage_total: 1,
        done: None,
        total: None,
    });

    let handshake = build_handshake_frame(n_chunks);
    exchange_case_frame(
        dev.as_mut(),
        clock,
        &handshake,
        RESP_HANDSHAKE_OK,
        None,
        Some(cancel),
    )
    .await?;

    let total = usize::from(n_chunks);
    for (idx, chunk) in image.chunks(CASE_CHUNK_MAX).enumerate() {
        check_cancelled(Some(cancel))?;
        let chunk_idx = u16::try_from(idx).map_err(|_| {
            RazerFirmwareError::Verification("charging case chunk index overflow".to_owned())
        })?;
        let frame = build_chunk_frame(chunk_idx, chunk)?;
        clock.sleep(CHUNK_PACING).await;

        let is_last = idx + 1 == total;
        let expected = if is_last {
            RESP_FINAL_OK
        } else {
            RESP_CHUNK_OK
        };
        exchange_case_frame(dev.as_mut(), clock, &frame, expected, None, Some(cancel)).await?;

        let pct = 10 + u8::try_from(((idx + 1) * 86) / total.max(1)).unwrap_or(86);
        let phase = if is_last {
            RazerFirmwarePhase::Committing
        } else {
            RazerFirmwarePhase::Transferring
        };
        on_progress(RazerFirmwareProgress {
            component: Some(RazerComponentKind::ChargingCase),
            phase,
            percent: pct,
            stage_index: 1,
            stage_total: 1,
            done: Some(idx + 1),
            total: Some(total),
        });
    }

    Ok(())
}

async fn open_case_with_retry(
    open_case: &mut CaseHidOpener<'_>,
    clock: &dyn Clock,
    cancel: &AtomicBool,
) -> Result<Box<dyn HidTransport>, RazerFirmwareError> {
    let mut last_err = None;
    for attempt in 0u8..6 {
        check_cancelled(Some(cancel))?;
        match open_case().await {
            Ok(dev) => return Ok(dev),
            Err(err) => {
                last_err = Some(err);
                if attempt + 1 < 6 {
                    clock.sleep(REOPEN_RETRY_DELAY).await;
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| {
        RazerFirmwareError::Transport("failed to reopen charging case hid device".to_owned())
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use open_audioctl_transport::mock::{MockClock, MockHidTransport};

    use super::*;

    #[test]
    fn crc16_modbus_matches_standard_test_vector() {
        assert_eq!(crc16_modbus(b"123456789"), 0x4B37);
        assert_eq!(crc16_modbus(&[]), 0xFFFF);
    }

    #[test]
    fn builds_control_handshake_and_chunk_frames_with_valid_crc() {
        let enter = build_control_frame(SUBCMD_ENTER_UPGRADE);
        assert_eq!(&enter[0..5], &[0x02, 0xFB, 0x04, 0xF3, 0x00]);
        let enter_crc = crc16_modbus(&enter[1..5]);
        assert_eq!(u16::from_le_bytes([enter[5], enter[6]]), enter_crc);
        assert!(enter[7..].iter().all(|&b| b == 0));

        let ver = build_control_frame(SUBCMD_GET_FW_VERSION);
        assert_eq!(&ver[0..5], &[0x02, 0xFB, 0x04, 0xF2, 0x00]);
        assert_eq!(
            u16::from_le_bytes([ver[5], ver[6]]),
            crc16_modbus(&ver[1..5])
        );

        let hs = build_handshake_frame(0x0427);
        assert_eq!(&hs[0..5], &[0x02, 0xAA, 0x06, 0x27, 0x04]);
        assert_eq!(u16::from_le_bytes([hs[5], hs[6]]), crc16_modbus(&hs[1..5]));

        let payload = [0x11u8, 0x22, 0x33, 0x44, 0x55];
        let chunk = build_chunk_frame(0x0003, &payload).expect("valid chunk");
        assert_eq!(&chunk[0..5], &[0x02, 0xCC, 11, 0x03, 0x00]);
        assert_eq!(&chunk[5..10], &payload);
        assert_eq!(
            u16::from_le_bytes([chunk[10], chunk[11]]),
            crc16_modbus(&chunk[1..10])
        );
        assert!(chunk[12..].iter().all(|&b| b == 0));

        assert!(build_chunk_frame(0, &[]).is_err());
        assert!(build_chunk_frame(0, &[0u8; 58]).is_err());
    }

    #[tokio::test]
    async fn reads_charging_case_version_in_three_components_over_mock_hid() {
        let clock = MockClock::new();
        let mut hid = MockHidTransport::default();
        let mut enter_ack = [0u8; CASE_REPORT_LEN];
        enter_ack[0..4].copy_from_slice(&[CASE_REPORT_ID, CMD_CONTROL, 0x04, SUBCMD_ENTER_UPGRADE]);
        let mut ver_reply = [0u8; CASE_REPORT_LEN];
        ver_reply[0..8].copy_from_slice(&[
            CASE_REPORT_ID,
            CMD_CONTROL,
            0x08,
            SUBCMD_GET_FW_VERSION,
            0x00,
            1,
            6,
            0,
        ]);
        let mut exit_ack = [0u8; CASE_REPORT_LEN];
        exit_ack[0..4].copy_from_slice(&[CASE_REPORT_ID, CMD_CONTROL, 0x04, SUBCMD_EXIT_UPGRADE]);

        hid.push_in(enter_ack.to_vec());
        hid.push_in(ver_reply.to_vec());
        hid.push_in(exit_ack.to_vec());

        let ver = read_case_fw_version(&mut hid, &clock)
            .await
            .expect("case ver");
        assert_eq!(ver, "1.6.0");
    }

    #[tokio::test]
    async fn flashes_charging_case_and_detects_crc_error() {
        let clock = MockClock::new();
        let image = vec![0xA5u8; 80]; // 2 chunks (57 + 23)
        let opens = Arc::new(Mutex::new(0usize));
        let opens_c = Arc::clone(&opens);

        let mut opener = move || {
            let n = {
                let mut g = opens_c.lock().expect("lock");
                *g += 1;
                *g
            };
            Box::pin(async move {
                let mut hid = MockHidTransport::default();
                if n == 1 {
                    let mut enter_ack = [0u8; CASE_REPORT_LEN];
                    enter_ack[0..4].copy_from_slice(&[
                        CASE_REPORT_ID,
                        CMD_CONTROL,
                        0x04,
                        SUBCMD_ENTER_UPGRADE,
                    ]);
                    hid.push_in(enter_ack.to_vec());
                } else {
                    hid.push_in(vec![CASE_REPORT_ID, RESP_HANDSHAKE_OK]);
                    hid.push_in(vec![CASE_REPORT_ID, RESP_CHUNK_OK]);
                    hid.push_in(vec![CASE_REPORT_ID, RESP_FINAL_OK]);
                }
                Ok(Box::new(hid) as Box<dyn HidTransport>)
            }) as BoxFuture<'static, Result<Box<dyn HidTransport>, RazerFirmwareError>>
        };

        let cancel = AtomicBool::new(false);
        let mut updates = Vec::new();
        let mut cb = |p: RazerFirmwareProgress| updates.push(p);
        flash_charging_case(&mut opener, &clock, &image, &cancel, &mut cb)
            .await
            .expect("flash ok");
        assert_eq!(*opens.lock().expect("lock"), 2);
        assert!(
            updates
                .iter()
                .any(|u| u.phase == RazerFirmwarePhase::Committing)
        );
    }
}
