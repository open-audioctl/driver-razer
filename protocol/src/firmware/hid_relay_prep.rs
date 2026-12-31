//! Post-erase preparation and integrity verification helpers for Razer HID-Relay Dual-TWS
//! Airoha RACE FOTA.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use open_audioctl_airoha::{
    RACE_FOTA_DUAL_START_TRANSACTION, RACE_FOTA_DUAL_WRITE_STATE, RACE_FOTA_INTEGRITY_CHECK,
    RACE_FOTA_START_BYTE, RACE_STORAGE_DUAL_PARTITION_ERASE, RACE_STORAGE_GET_PARTITION_SHA256,
    RACE_TYPE_IND, RACE_TYPE_RESP, RaceLink, SECTOR_SIZE, STATE_SINGLE_ERASED,
    STATE_SINGLE_ERASING, exchange_resp, wait_frame,
};
use open_audioctl_transport::Clock;

use crate::firmware::{
    RazerComponentKind, RazerFirmwareError, RazerFirmwarePhase, RazerFirmwareProgress,
    RazerFirmwareProgressFn,
};

pub(super) const CMD_TIMEOUT: Duration = Duration::from_secs(9);
pub(super) const INTEGRITY_TIMEOUT: Duration = Duration::from_secs(90);
pub(super) const SHORT_TIMEOUT: Duration = Duration::from_secs(3);

fn check_cancelled(cancel: &AtomicBool) -> Result<(), RazerFirmwareError> {
    if cancel.load(Ordering::Acquire) {
        return Err(RazerFirmwareError::Cancelled(
            "operation cancelled".to_owned(),
        ));
    }
    Ok(())
}

/// Run the post-erase SHA-256 probe + dual 4 KiB erase sequence:
/// `0x0431` probes on banks 0 and 1 -> `0x1C10` -> `0x1C13(0x0200)` -> `0x0432` per 4 KiB
/// sector -> `0x1C13(0x0201)`.
pub(super) async fn run_post_erase_sha_prep(
    link: &mut dyn RaceLink,
    clock: &dyn Clock,
    storage_type: u8,
    part_addr: u32,
    aligned_len: usize,
    cancel: &AtomicBool,
    on_progress: &mut RazerFirmwareProgressFn<'_>,
) -> Result<(), RazerFirmwareError> {
    const SHA_CHUNK: usize = 0x4_0000;
    let ind_timeout = Duration::from_millis(500);
    for bank in [0x00u8, 0x01u8] {
        check_cancelled(cancel)?;
        let last_addr = part_addr
            .saturating_add(u32::try_from(aligned_len.saturating_sub(SECTOR_SIZE)).unwrap_or(0));
        send_sha_probe_0431(
            link,
            clock,
            storage_type,
            bank,
            last_addr,
            0x10,
            ind_timeout,
        )
        .await?;

        let mut done = 0usize;
        let mut cursor = SHA_CHUNK;
        while cursor < aligned_len {
            check_cancelled(cancel)?;
            let addr = part_addr.saturating_add(u32::try_from(cursor - SHA_CHUNK).unwrap_or(0));
            send_sha_probe_0431(link, clock, storage_type, bank, addr, 0x400, ind_timeout).await?;
            cursor += SHA_CHUNK;
            done += SHA_CHUNK;
        }
        let rem_pages = aligned_len.saturating_sub(done).saturating_sub(SECTOR_SIZE) >> 8;
        let tail_len = if rem_pages == 0 { 0x400 } else { rem_pages };
        let tail_addr = part_addr.saturating_add(u32::try_from(done).unwrap_or(0));
        send_sha_probe_0431(
            link,
            clock,
            storage_type,
            bank,
            tail_addr,
            u32::try_from(tail_len).unwrap_or(0x400),
            ind_timeout,
        )
        .await?;
    }

    exchange_resp(
        link,
        clock,
        RACE_FOTA_START_BYTE,
        RACE_FOTA_DUAL_START_TRANSACTION,
        &[],
        CMD_TIMEOUT,
    )
    .await?;
    write_dual_u16_state(link, clock, STATE_SINGLE_ERASING).await?;

    let total_sectors = aligned_len.div_ceil(SECTOR_SIZE).max(1);
    let mut off = 0usize;
    let mut sec_idx = 0usize;
    while off < aligned_len {
        check_cancelled(cancel)?;
        let blk_addr = part_addr.saturating_add(u32::try_from(off).unwrap_or(u32::MAX));
        let mut payload = Vec::with_capacity(18);
        payload.push(storage_type);
        payload.extend_from_slice(&(u32::try_from(SECTOR_SIZE).unwrap_or(4096)).to_le_bytes());
        payload.extend_from_slice(&blk_addr.to_le_bytes());
        payload.push(storage_type);
        payload.extend_from_slice(&(u32::try_from(SECTOR_SIZE).unwrap_or(4096)).to_le_bytes());
        payload.extend_from_slice(&blk_addr.to_le_bytes());
        exchange_resp_optional_ind(
            link,
            clock,
            RACE_STORAGE_DUAL_PARTITION_ERASE,
            &payload,
            CMD_TIMEOUT,
            ind_timeout,
        )
        .await?;
        off += SECTOR_SIZE;
        sec_idx += 1;
        if sec_idx.is_multiple_of(16) || sec_idx == total_sectors {
            let pct = 12 + u8::try_from((sec_idx * 6) / total_sectors).unwrap_or(6);
            on_progress(RazerFirmwareProgress {
                component: Some(RazerComponentKind::Earbuds),
                phase: RazerFirmwarePhase::Erasing,
                percent: pct,
                stage_index: 1,
                stage_total: 2,
                done: Some(sec_idx),
                total: Some(total_sectors),
            });
        }
    }
    write_dual_u16_state(link, clock, STATE_SINGLE_ERASED).await
}

async fn send_sha_probe_0431(
    link: &mut dyn RaceLink,
    clock: &dyn Clock,
    storage_type: u8,
    bank: u8,
    addr: u32,
    len: u32,
    ind_timeout: Duration,
) -> Result<(), RazerFirmwareError> {
    let mut p = Vec::with_capacity(10);
    p.push(storage_type);
    p.push(bank);
    p.extend_from_slice(&addr.to_le_bytes());
    p.extend_from_slice(&len.to_le_bytes());
    exchange_resp_optional_ind(
        link,
        clock,
        RACE_STORAGE_GET_PARTITION_SHA256,
        &p,
        CMD_TIMEOUT,
        ind_timeout,
    )
    .await
}

/// Send a FOTA-channel command requiring a valid `0x5B` response (`status == 0`), then wait up to
/// `ind_timeout` for its matching `0x5D` indication (tolerating `0x5D` timeout).
pub(super) async fn exchange_resp_optional_ind(
    link: &mut dyn RaceLink,
    clock: &dyn Clock,
    race_id: u16,
    payload: &[u8],
    resp_timeout: Duration,
    ind_timeout: Duration,
) -> Result<(), RazerFirmwareError> {
    exchange_resp(
        link,
        clock,
        RACE_FOTA_START_BYTE,
        race_id,
        payload,
        resp_timeout,
    )
    .await?;
    let _ = wait_frame(link, clock, RACE_TYPE_IND, race_id, ind_timeout).await;
    Ok(())
}

/// Write a symmetric `u16` state value to both Agent and Partner via `RACE 0x1C13`.
pub(super) async fn write_dual_u16_state(
    link: &mut dyn RaceLink,
    clock: &dyn Clock,
    state: u16,
) -> Result<(), RazerFirmwareError> {
    let mut payload = [0u8; 4];
    payload[0..2].copy_from_slice(&state.to_le_bytes());
    payload[2..4].copy_from_slice(&state.to_le_bytes());
    exchange_resp(
        link,
        clock,
        RACE_FOTA_START_BYTE,
        RACE_FOTA_DUAL_WRITE_STATE,
        &payload,
        CMD_TIMEOUT,
    )
    .await?;
    Ok(())
}

/// Run `RACE 0x1C01` integrity check for `recipient` (`0=Agent`, `1=Partner`), accepting either
/// `0x5D` or `0x5B` completion on `0x1C01` (or `0x0000`).
pub(super) async fn run_integrity_check(
    link: &mut dyn RaceLink,
    clock: &dyn Clock,
    recipient: u8,
    storage_type: u8,
) -> Result<(), RazerFirmwareError> {
    exchange_resp(
        link,
        clock,
        RACE_FOTA_START_BYTE,
        RACE_FOTA_INTEGRITY_CHECK,
        &[0x01, recipient, storage_type],
        CMD_TIMEOUT,
    )
    .await?;
    let deadline = clock.now() + INTEGRITY_TIMEOUT;
    loop {
        let tagged = link.read_next(clock, deadline).await?;
        let id_ok = tagged.frame.race_id == RACE_FOTA_INTEGRITY_CHECK || tagged.frame.race_id == 0;
        let type_ok =
            tagged.frame.pkt_type == RACE_TYPE_IND || tagged.frame.pkt_type == RACE_TYPE_RESP;
        if id_ok && type_ok && !tagged.frame.payload.is_empty() {
            if tagged.frame.payload[0] == 0 {
                return Ok(());
            }
            return Err(RazerFirmwareError::Verification(format!(
                "earbud integrity check ({recipient}) failed with status 0x{:02x}",
                tagged.frame.payload[0]
            )));
        }
    }
}
