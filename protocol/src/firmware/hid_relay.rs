//! Razer USB HID Airoha RACE transport (`0x06` Output / `0x07` Input via `get_input_report`)
//! implementing [`open_audioctl_airoha::RaceLink`], plus Dual-TWS HID-Relay FOTA orchestration.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use open_audioctl_airoha::{
    AirohaError, EXT_READ_PART_LEN, FotaMode, PAGE_SIZE, PRE_POLL_WINDOW, PageProgramConfig,
    RACE_BLUETOOTH_IS_AGENT_RIGHT, RACE_BLUETOOTH_TWS_GET_BATTERY, RACE_FOTA_DUAL_COMMIT,
    RACE_FOTA_DUAL_PARTITION_INFO, RACE_FOTA_DUAL_QUERY_STATE, RACE_FOTA_GET_VERSION,
    RACE_FOTA_START, RACE_FOTA_START_BYTE, RACE_FOTA_STOP, RACE_FOTA_WRITE_STATE,
    RACE_LEA_SET_LINK_TYPE, RACE_RELAY_GET_DST, RACE_RELAY_PASS_TO_DST, RACE_START_BYTE,
    RACE_STORAGE_GET_4K_ERASED_STATUS, RACE_STORAGE_PAGE_PROGRAM, RACE_TYPE_CMD_EXPECT_RESP,
    RACE_TYPE_IND, RACE_TYPE_RESP, RaceChannelMode, RaceLink, STATE_SINGLE_PROGRAMMING,
    STATE_SINGLE_READY, TaggedRaceFrame, align_4k, build_page_program_payload, check_race_status,
    collect_non_blank_pages, encode_race_with_channel, exchange_ind, exchange_resp,
    parse_fota_version_ind, program_pages_direct, send_fota_cancel, should_tolerate_tail_timeout,
    take_race_frame_any, wait_frame,
};
use open_audioctl_transport::{BoxFuture, Clock, HidTransport, TransportError};

use crate::firmware::cloud::is_newer_version;
use crate::firmware::hid_relay_prep::{
    CMD_TIMEOUT, SHORT_TIMEOUT, exchange_resp_optional_ind, run_integrity_check,
    run_post_erase_sha_prep, write_dual_u16_state,
};
use crate::firmware::{
    RazerComponentKind, RazerFirmwareError, RazerFirmwarePhase, RazerFirmwareProgress,
    RazerFirmwareProgressFn,
};

/// HID Output Report ID (`0x06`) carrying outbound Airoha RACE chunks on the Razer USB dongle.
pub const HID_RACE_REPORT_OUT: u8 = 0x06;

/// HID Input Report ID (`0x07`) polled via `get_input_report` (`HIDIOCGINPUT`) for inbound RACE.
pub const HID_RACE_REPORT_IN: u8 = 0x07;

/// Fixed byte length of Razer USB HID RACE reports (`0x06` and `0x07`).
pub const HID_RACE_REPORT_LEN: usize = 62;

/// Maximum RACE payload bytes carried per 62-byte HID report (`62 - 3 = 59`).
pub const HID_RACE_MAX_CHUNK: usize = 59;

const HID_POLL_IDLE_SLEEP: Duration = Duration::from_millis(2);
const STARTUP_DRAIN_POLLS: usize = 128;

/// Pure-Rust [`RaceLink`] implementation for Razer USB dongle HID RACE (`0x06`/`0x07`).
///
/// Uses [`HidTransport::write_report`] for `0x06` output chunks and
/// [`HidTransport::get_input_report`] for `0x07` input polling — zero external bridge process.
pub struct RazerHidRaceLink<H> {
    hid: H,
    recipient: u8,
    mode: RaceChannelMode,
    queues: [Vec<u8>; 5],
    pending_frames: [VecDeque<TaggedRaceFrame>; 5],
}

impl<H: HidTransport> RazerHidRaceLink<H> {
    /// Wrap `hid` in a [`RazerHidRaceLink`] starting at dongle recipient `0x00` and normal channel.
    #[must_use]
    pub fn new(hid: H) -> Self {
        Self {
            hid,
            recipient: 0x00,
            mode: RaceChannelMode::Normal,
            queues: std::array::from_fn(|_| Vec::with_capacity(1024)),
            pending_frames: std::array::from_fn(|_| VecDeque::new()),
        }
    }

    /// Select the USB HID relay recipient (`0x00` dongle, `0x80..=0x83` earbuds).
    pub fn set_recipient(&mut self, recipient: u8) {
        self.recipient = recipient;
    }

    /// Return the currently selected HID relay recipient byte.
    #[must_use]
    pub const fn recipient(&self) -> u8 {
        self.recipient
    }

    /// Drain stale inbound `0x07` reports queued in the dongle before starting a FOTA sequence.
    pub async fn drain_stale_device_reports(&mut self) {
        let mut rep = [0u8; HID_RACE_REPORT_LEN];
        for _ in 0..STARTUP_DRAIN_POLLS {
            rep.fill(0);
            rep[0] = HID_RACE_REPORT_IN;
            match self.hid.get_input_report(&mut rep).await {
                Ok(n) if n >= 3 && rep[0] == HID_RACE_REPORT_IN && (1..=59).contains(&rep[1]) => {}
                _ => break,
            }
        }
        for q in &mut self.queues {
            q.clear();
        }
        for p in &mut self.pending_frames {
            p.clear();
        }
    }

    fn queue_index(recipient: u8) -> Option<usize> {
        match recipient {
            0x00 => Some(0),
            0x80..=0x83 => Some(usize::from(recipient - 0x80) + 1),
            _ => None,
        }
    }

    fn ingest(&mut self, recipient: u8, chunk: &[u8]) {
        if let Some(idx) = Self::queue_index(recipient) {
            self.queues[idx].extend_from_slice(chunk);
            while let Some(tagged) = take_race_frame_any(&mut self.queues[idx]) {
                self.pending_frames[idx].push_back(tagged);
            }
        }
    }
}

impl<H: HidTransport> RaceLink for RazerHidRaceLink<H> {
    fn set_channel_mode(&mut self, mode: RaceChannelMode) {
        self.mode = mode;
    }

    fn channel_byte(&self) -> u8 {
        self.mode.channel_byte()
    }

    fn prefers_tail_timeout_tolerance(&self) -> bool {
        true
    }

    fn send_raw<'a>(
        &'a mut self,
        channel: u8,
        pkt_type: u8,
        race_id: u16,
        payload: &'a [u8],
    ) -> BoxFuture<'a, Result<(), AirohaError>> {
        let packet = encode_race_with_channel(channel, pkt_type, race_id, payload);
        let recipient = self.recipient;
        Box::pin(async move {
            for chunk in packet.chunks(HID_RACE_MAX_CHUNK) {
                let mut frame = [0u8; HID_RACE_REPORT_LEN];
                frame[0] = HID_RACE_REPORT_OUT;
                frame[1] = u8::try_from(chunk.len()).unwrap_or(0);
                frame[2] = recipient;
                frame[3..3 + chunk.len()].copy_from_slice(chunk);
                let written = self.hid.write_report(&frame).await?;
                if written != HID_RACE_REPORT_LEN {
                    return Err(AirohaError::Transport(format!(
                        "short hid race report 0x06 write: {written}/{HID_RACE_REPORT_LEN} bytes"
                    )));
                }
            }
            Ok(())
        })
    }

    fn read_next<'a>(
        &'a mut self,
        clock: &'a dyn Clock,
        deadline: Instant,
    ) -> BoxFuture<'a, Result<TaggedRaceFrame, AirohaError>> {
        Box::pin(async move {
            let idx = Self::queue_index(self.recipient).ok_or_else(|| {
                AirohaError::InvalidArgs(format!("invalid hid recipient 0x{:02x}", self.recipient))
            })?;
            let mut rep = [0u8; HID_RACE_REPORT_LEN];
            loop {
                if let Some(frame) = self.pending_frames[idx].pop_front() {
                    return Ok(frame);
                }
                if clock.now() >= deadline {
                    return Err(AirohaError::Timeout(
                        "hid race response timed out".to_owned(),
                    ));
                }

                rep.fill(0);
                rep[0] = HID_RACE_REPORT_IN;
                match self.hid.get_input_report(&mut rep).await {
                    Ok(n) if n >= 3 && rep[0] == HID_RACE_REPORT_IN => {
                        let clen = usize::from(rep[1]);
                        if clen > 0 && clen <= HID_RACE_MAX_CHUNK && 3 + clen <= n {
                            let rec = rep[2];
                            self.ingest(rec, &rep[3..3 + clen]);
                            continue;
                        }
                        clock.sleep(HID_POLL_IDLE_SLEEP).await;
                    }
                    Ok(_) | Err(TransportError::Timeout(_)) => {
                        clock.sleep(HID_POLL_IDLE_SLEEP).await;
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        })
    }

    fn drain_rx(&mut self) {
        if let Some(idx) = Self::queue_index(self.recipient) {
            self.queues[idx].clear();
            self.pending_frames[idx].clear();
        }
    }
}

fn check_cancelled(cancel: &AtomicBool) -> Result<(), RazerFirmwareError> {
    if cancel.load(Ordering::Acquire) {
        return Err(RazerFirmwareError::Cancelled(
            "operation cancelled".to_owned(),
        ));
    }
    Ok(())
}

/// Run the Razer USB Dongle HID-Relay Dual-TWS RACE FOTA:
/// `0x2CB3` -> scan `0x80..=0x83` with `0x0D00` -> `0x1C08` -> `0x1C14` -> `0x0433` ->
/// optional post-erase prep -> Agent `0x0402` -> Partner `0x0D01(0x0402)` ->
/// Agent+Partner `0x1C01` -> `0x1C11([0x00])` joint commit.
///
/// Partner programming failure aborts immediately WITHOUT sending `0x1C11` commit.
///
/// # Errors
///
/// Returns [`RazerFirmwareError`] if earbuds are unreachable on the 2.4 GHz RF link or any phase fails.
pub async fn run_hid_relay_tws_fota<H: HidTransport>(
    link: &mut RazerHidRaceLink<H>,
    clock: &dyn Clock,
    image: &[u8],
    target_sdk_ver: Option<&str>,
    min_battery_pct: u8,
    cancel: &AtomicBool,
    on_progress: &mut RazerFirmwareProgressFn<'_>,
) -> Result<(), RazerFirmwareError> {
    let result = run_hid_relay_inner(
        link,
        clock,
        image,
        target_sdk_ver,
        min_battery_pct,
        cancel,
        on_progress,
    )
    .await;
    if result.is_err() && link.channel_byte() == RACE_FOTA_START_BYTE {
        send_fota_cancel(link, clock, &[]).await;
        send_fota_cancel(link, clock, &[0x01]).await;
    }
    link.set_recipient(0x00);
    result
}

#[expect(
    clippy::too_many_lines,
    reason = "sequential Razer HID-relay Dual-TWS FOTA state machine (discover, erase, agent, partner, integrity, commit)"
)]
async fn run_hid_relay_inner<H: HidTransport>(
    link: &mut RazerHidRaceLink<H>,
    clock: &dyn Clock,
    image: &[u8],
    target_sdk_ver: Option<&str>,
    min_battery_pct: u8,
    cancel: &AtomicBool,
    on_progress: &mut RazerFirmwareProgressFn<'_>,
) -> Result<(), RazerFirmwareError> {
    check_cancelled(cancel)?;
    on_progress(RazerFirmwareProgress {
        component: Some(RazerComponentKind::Earbuds),
        phase: RazerFirmwarePhase::Preparing,
        percent: 4,
        stage_index: 1,
        stage_total: 2,
        done: None,
        total: None,
    });

    // 1. Link Init on recipient 0x00
    link.set_recipient(0x00);
    link.set_channel_mode(RaceChannelMode::Normal);
    let _ = exchange_resp(
        link,
        clock,
        RACE_START_BYTE,
        RACE_LEA_SET_LINK_TYPE,
        &[],
        SHORT_TIMEOUT,
    )
    .await;

    // 2. Scan relay recipients 0x80..=0x83 with RACE 0x0D00 and resolve L/R side via 0x0CD4
    let (relay_recipient, partner_dst) = discover_relay_channel(link, clock).await?;
    link.set_recipient(relay_recipient);
    let (agent_comp, partner_comp) = query_agent_partner_sides(link, clock).await;

    // 3. Enter Dual FOTA (up to 8 retries with 500 ms backoff)
    link.set_channel_mode(RaceChannelMode::Fota);
    start_dual_fota_with_retry(link, clock, cancel).await?;

    // 4. Query Dual Partition Info (0x1C14)
    let ind = exchange_ind(
        link,
        clock,
        RACE_START_BYTE,
        RACE_FOTA_DUAL_PARTITION_INFO,
        &[0x00],
        SHORT_TIMEOUT,
        CMD_TIMEOUT,
    )
    .await?;
    if ind.len() < 11 {
        return Err(RazerFirmwareError::Protocol(
            "razer dual partition query truncated".to_owned(),
        ));
    }
    let storage_type = ind[2];
    let part_addr = u32::from_le_bytes([ind[3], ind[4], ind[5], ind[6]]);
    let part_len = u32::from_le_bytes([ind[7], ind[8], ind[9], ind[10]]) as usize;
    let aligned_len = align_4k(image.len());
    if aligned_len > part_len {
        return Err(RazerFirmwareError::Verification(format!(
            "earbuds image ({aligned_len} bytes) exceeds partition ({part_len} bytes)"
        )));
    }

    // 5. Compare Airoha SDK version (0x1C07 vs TLV 0x0013) to decide post-erase SHA prep
    let current_sdk_ver = exchange_ind(
        link,
        clock,
        RACE_START_BYTE,
        RACE_FOTA_GET_VERSION,
        &[0x00],
        SHORT_TIMEOUT,
        SHORT_TIMEOUT,
    )
    .await
    .ok()
    .and_then(|v| parse_fota_version_ind(&v));
    let need_sha_prep = match (current_sdk_ver.as_deref(), target_sdk_ver) {
        (Some(cur), Some(tgt)) => is_newer_version(cur, tgt),
        _ => true,
    };
    clock.sleep(Duration::from_millis(150)).await;
    link.drain_rx();

    // 6. Dual Erase (0x0433) on bank 0 and bank 1 in 512 KiB chunks
    on_progress(RazerFirmwareProgress {
        component: Some(RazerComponentKind::Earbuds),
        phase: RazerFirmwarePhase::Erasing,
        percent: 10,
        stage_index: 1,
        stage_total: 2,
        done: None,
        total: None,
    });
    for bank in [0x00u8, 0x01u8] {
        let mut off = 0usize;
        while off < aligned_len {
            check_cancelled(cancel)?;
            let chunk_len = (aligned_len - off).min(EXT_READ_PART_LEN);
            let addr = part_addr.saturating_add(u32::try_from(off).unwrap_or(u32::MAX));
            let mut payload = Vec::with_capacity(10);
            payload.push(storage_type);
            payload.push(bank);
            payload.extend_from_slice(&addr.to_le_bytes());
            payload
                .extend_from_slice(&(u32::try_from(chunk_len).unwrap_or(u32::MAX)).to_le_bytes());
            exchange_resp_optional_ind(
                link,
                clock,
                RACE_STORAGE_GET_4K_ERASED_STATUS,
                &payload,
                CMD_TIMEOUT,
                CMD_TIMEOUT,
            )
            .await?;
            off += chunk_len;
        }
    }

    // 7. Optional Post-Erase SHA Prep
    if need_sha_prep {
        run_post_erase_sha_prep(
            link,
            clock,
            storage_type,
            part_addr,
            aligned_len,
            cancel,
            on_progress,
        )
        .await?;
    }

    // 8. Mark Programming state (0x0210 / 0x0210)
    write_dual_u16_state(link, clock, STATE_SINGLE_PROGRAMMING).await?;

    let pages = collect_non_blank_pages(image, part_addr, None);

    // 9. Program Agent directly (0x0402)
    program_pages_direct(
        link,
        clock,
        &pages,
        PageProgramConfig {
            storage_type,
            pages_per_pkt: 2,
            window: PRE_POLL_WINDOW,
            pacing_ms: 0,
            tolerate_tail_timeout: true,
        },
        cancel,
        |done, total| {
            let pct = 18 + u8::try_from((done * 36) / total.max(1)).unwrap_or(36);
            on_progress(RazerFirmwareProgress {
                component: Some(agent_comp),
                phase: RazerFirmwarePhase::Transferring,
                percent: pct,
                stage_index: 1,
                stage_total: 2,
                done: Some(done),
                total: Some(total),
            });
        },
    )
    .await?;

    // 10. Program Partner via RACE 0x0D01 relay (abort immediately without commit on failure!)
    program_pages_relayed(
        link,
        clock,
        storage_type,
        partner_dst,
        &pages,
        cancel,
        |done, total| {
            let pct = 54 + u8::try_from((done * 36) / total.max(1)).unwrap_or(36);
            on_progress(RazerFirmwareProgress {
                component: Some(partner_comp),
                phase: RazerFirmwarePhase::Transferring,
                percent: pct,
                stage_index: 2,
                stage_total: 2,
                done: Some(done),
                total: Some(total),
            });
        },
    )
    .await?;

    // 11. Integrity Check (Agent + 0x1C06 marker + Partner + Dual State 0x0211)
    on_progress(RazerFirmwareProgress {
        component: Some(agent_comp),
        phase: RazerFirmwarePhase::VerifyingDevice,
        percent: 91,
        stage_index: 1,
        stage_total: 2,
        done: None,
        total: None,
    });
    run_integrity_check(link, clock, 0x00, storage_type).await?;
    exchange_resp(
        link,
        clock,
        RACE_FOTA_START_BYTE,
        RACE_FOTA_WRITE_STATE,
        &STATE_SINGLE_READY.to_le_bytes(),
        CMD_TIMEOUT,
    )
    .await?;

    on_progress(RazerFirmwareProgress {
        component: Some(partner_comp),
        phase: RazerFirmwarePhase::VerifyingDevice,
        percent: 94,
        stage_index: 2,
        stage_total: 2,
        done: None,
        total: None,
    });
    run_integrity_check(link, clock, 0x01, storage_type).await?;
    write_dual_u16_state(link, clock, STATE_SINGLE_READY).await?;

    // 12. Verify dual state & battery (>= min_battery_pct)
    let _ = exchange_ind(
        link,
        clock,
        RACE_FOTA_START_BYTE,
        RACE_FOTA_DUAL_QUERY_STATE,
        &[],
        SHORT_TIMEOUT,
        SHORT_TIMEOUT,
    )
    .await;

    for role in [0x00u8, 0x01u8] {
        if let Ok(ind) = exchange_ind(
            link,
            clock,
            RACE_START_BYTE,
            RACE_BLUETOOTH_TWS_GET_BATTERY,
            &[role],
            SHORT_TIMEOUT,
            CMD_TIMEOUT,
        )
        .await
            && let Some(&lvl) = ind.get(2)
            && lvl < min_battery_pct
        {
            return Err(RazerFirmwareError::Precondition(format!(
                "earbud battery ({lvl}%) below minimum {min_battery_pct}%"
            )));
        }
    }

    // 13. Joint Commit & Reboot (0x1C11, payload [0x00])
    on_progress(RazerFirmwareProgress {
        component: Some(RazerComponentKind::Earbuds),
        phase: RazerFirmwarePhase::Committing,
        percent: 97,
        stage_index: 2,
        stage_total: 2,
        done: None,
        total: None,
    });
    match exchange_resp(
        link,
        clock,
        RACE_FOTA_START_BYTE,
        RACE_FOTA_DUAL_COMMIT,
        &[0x00],
        SHORT_TIMEOUT,
    )
    .await
    {
        Ok(_) | Err(AirohaError::Transport(_)) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

async fn query_agent_partner_sides(
    link: &mut dyn RaceLink,
    clock: &dyn Clock,
) -> (RazerComponentKind, RazerComponentKind) {
    match exchange_resp(
        link,
        clock,
        RACE_START_BYTE,
        RACE_BLUETOOTH_IS_AGENT_RIGHT,
        &[],
        SHORT_TIMEOUT,
    )
    .await
    {
        Ok(resp) if resp.len() >= 2 && resp[0] == 0 => {
            if resp[1] == 1 {
                (
                    RazerComponentKind::EarbudRight,
                    RazerComponentKind::EarbudLeft,
                )
            } else {
                (
                    RazerComponentKind::EarbudLeft,
                    RazerComponentKind::EarbudRight,
                )
            }
        }
        _ => (RazerComponentKind::Earbuds, RazerComponentKind::Earbuds),
    }
}

async fn discover_relay_channel<H: HidTransport>(
    link: &mut RazerHidRaceLink<H>,
    clock: &dyn Clock,
) -> Result<(u8, u16), RazerFirmwareError> {
    for rec in 0x80u8..=0x83u8 {
        link.set_recipient(rec);
        link.drain_rx();
        if link
            .send_raw(
                RACE_START_BYTE,
                RACE_TYPE_CMD_EXPECT_RESP,
                RACE_RELAY_GET_DST,
                &[0x00],
            )
            .await
            .is_err()
        {
            continue;
        }
        if let Ok(payload) = wait_frame(
            link,
            clock,
            RACE_TYPE_RESP,
            RACE_RELAY_GET_DST,
            SHORT_TIMEOUT,
        )
        .await
            && payload.len() >= 2
        {
            let dst = u16::from_le_bytes([payload[0], payload[1]]);
            if dst != 0 {
                return Ok((rec, dst));
            }
        }
    }
    Err(RazerFirmwareError::Precondition(
        "earbuds not connected to 2.4 GHz dongle rf link".to_owned(),
    ))
}

async fn start_dual_fota_with_retry(
    link: &mut dyn RaceLink,
    clock: &dyn Clock,
    cancel: &AtomicBool,
) -> Result<(), RazerFirmwareError> {
    let mut last_err = None;
    for _ in 0..8u8 {
        check_cancelled(cancel)?;
        match exchange_resp(
            link,
            clock,
            RACE_FOTA_START_BYTE,
            RACE_FOTA_START,
            &[0x03, FotaMode::Active as u8],
            CMD_TIMEOUT,
        )
        .await
        {
            Ok(_) => return Ok(()),
            Err(err) => {
                last_err = Some(RazerFirmwareError::from(err));
                link.drain_rx();
                clock.sleep(Duration::from_millis(500)).await;
            }
        }
    }
    Err(last_err
        .unwrap_or_else(|| RazerFirmwareError::Protocol("failed to start dual fota".to_owned())))
}

async fn program_pages_relayed<F>(
    link: &mut dyn RaceLink,
    clock: &dyn Clock,
    storage_type: u8,
    partner_dst: u16,
    pages: &[(u32, [u8; PAGE_SIZE])],
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<(), RazerFirmwareError>
where
    F: FnMut(usize, usize),
{
    let batches: Vec<&[(u32, [u8; PAGE_SIZE])]> = pages.chunks(2).collect();
    let total_pages = pages.len();
    let mut acked = 0usize;
    let mut sent = 0usize;
    let mut retries = 0u8;

    while acked < batches.len() {
        check_cancelled(cancel)?;
        while sent < batches.len() && (sent - acked) < PRE_POLL_WINDOW {
            let inner_payload = build_page_program_payload(storage_type, batches[sent]);
            let inner_pkt = encode_race_with_channel(
                RACE_FOTA_START_BYTE,
                RACE_TYPE_CMD_EXPECT_RESP,
                RACE_STORAGE_PAGE_PROGRAM,
                &inner_payload,
            );
            let mut relay_payload = Vec::with_capacity(2 + inner_pkt.len());
            relay_payload.extend_from_slice(&partner_dst.to_le_bytes());
            relay_payload.extend_from_slice(&inner_pkt);
            link.send_raw(
                RACE_FOTA_START_BYTE,
                RACE_TYPE_CMD_EXPECT_RESP,
                RACE_RELAY_PASS_TO_DST,
                &relay_payload,
            )
            .await?;
            sent += 1;
        }

        match wait_relayed_page_ack(link, clock, CMD_TIMEOUT).await {
            Ok(()) => {
                acked += 1;
                retries = 0;
                on_progress((acked * 2).min(total_pages), total_pages);
            }
            Err(RazerFirmwareError::Timeout(msg)) => {
                if should_tolerate_tail_timeout(sent, acked, batches.len(), PRE_POLL_WINDOW) {
                    on_progress(total_pages, total_pages);
                    break;
                }
                retries += 1;
                if retries > 5 {
                    return Err(RazerFirmwareError::Protocol(format!(
                        "partner relayed transfer failed ({acked}/{}, {msg}) — aborted without commit",
                        batches.len()
                    )));
                }
                clock
                    .sleep(Duration::from_millis(200 * u64::from(retries)))
                    .await;
                link.drain_rx();
                sent = acked;
            }
            Err(RazerFirmwareError::Protocol(msg)) => {
                retries += 1;
                if retries > 5 {
                    return Err(RazerFirmwareError::Protocol(format!(
                        "partner relayed transfer protocol error ({acked}/{}, {msg}) — aborted without commit",
                        batches.len()
                    )));
                }
                clock
                    .sleep(Duration::from_millis(200 * u64::from(retries)))
                    .await;
                link.drain_rx();
                sent = acked;
            }
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Wait for a relayed `0x0D01` page-program ACK (`0x5B`), checking any interleaved `0x5D`
/// indications for non-zero inner status.
///
/// # Errors
///
/// Returns [`RazerFirmwareError`] on timeout, device cancel (`0x1C03`), or non-zero inner status.
pub async fn wait_relayed_page_ack(
    link: &mut dyn RaceLink,
    clock: &dyn Clock,
    timeout: Duration,
) -> Result<(), RazerFirmwareError> {
    let deadline = clock.now() + timeout;
    loop {
        let tagged = link.read_next(clock, deadline).await?;
        if tagged.frame.pkt_type == RACE_TYPE_CMD_EXPECT_RESP
            && tagged.frame.race_id == RACE_FOTA_STOP
        {
            let ch = tagged.channel;
            let _ = link
                .send_raw(ch, RACE_TYPE_RESP, RACE_FOTA_STOP, &[0x00])
                .await;
            return Err(RazerFirmwareError::Protocol(
                "device aborted partner firmware update".to_owned(),
            ));
        }
        if tagged.frame.race_id != RACE_RELAY_PASS_TO_DST {
            continue;
        }
        match tagged.frame.pkt_type {
            RACE_TYPE_RESP => {
                if !tagged.frame.payload.is_empty() {
                    check_race_status(&tagged.frame.payload, RACE_RELAY_PASS_TO_DST)?;
                }
                return Ok(());
            }
            RACE_TYPE_IND => {
                check_relayed_page_ind(&tagged.frame.payload)?;
            }
            _ => {}
        }
    }
}

/// Inspect a `0x0D01` indication payload wrapping an inner RACE frame for `0x0402` failure status.
///
/// # Errors
///
/// Returns [`RazerFirmwareError::Protocol`] when an inner `0x0402` response carries a non-zero status.
pub fn check_relayed_page_ind(ind: &[u8]) -> Result<(), RazerFirmwareError> {
    if ind.len() < 9 {
        return Ok(());
    }
    let valid_inner_hdr =
        (ind[2] == RACE_START_BYTE || ind[2] == RACE_FOTA_START_BYTE) && ind[3] == RACE_TYPE_RESP;
    if !valid_inner_hdr {
        return Ok(());
    }
    let inner_id = [ind[6], ind[7]];
    if inner_id != [0x02, 0x04] && inner_id != [0x04, 0x02] {
        return Ok(());
    }
    let status = ind[8] & 0x7F;
    if status != 0 {
        return Err(RazerFirmwareError::Protocol(format!(
            "relayed page program failed with status 0x{status:02x}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use open_audioctl_airoha::SppRaceLink;
    use open_audioctl_transport::mock::{MockByteStream, MockClock, MockHidTransport};

    use super::*;

    #[tokio::test]
    async fn relayed_page_ack_accepts_resp_and_rejects_failed_ind() {
        let clock = MockClock::new();
        let ok_ind = encode_race_with_channel(
            RACE_FOTA_START_BYTE,
            RACE_TYPE_IND,
            RACE_RELAY_PASS_TO_DST,
            &[0x05, 0x06, 0x15, 0x5B, 0x05, 0x00, 0x02, 0x04, 0x00],
        );
        let ok_resp = encode_race_with_channel(
            RACE_FOTA_START_BYTE,
            RACE_TYPE_RESP,
            RACE_RELAY_PASS_TO_DST,
            &[0x00],
        );
        let err_ind = encode_race_with_channel(
            RACE_FOTA_START_BYTE,
            RACE_TYPE_IND,
            RACE_RELAY_PASS_TO_DST,
            &[0x05, 0x06, 0x15, 0x5B, 0x05, 0x00, 0x02, 0x04, 0x03],
        );
        let stream = MockByteStream::with_inbound([ok_ind, ok_resp, err_ind]);
        let mut link = SppRaceLink::new(stream);

        wait_relayed_page_ack(&mut link, &clock, Duration::from_secs(2))
            .await
            .expect("ok ind + ok resp");
        assert!(
            wait_relayed_page_ack(&mut link, &clock, Duration::from_secs(2))
                .await
                .is_err()
        );
    }

    #[test]
    fn relayed_page_ind_ignores_unrelated_inner_frames() {
        let unrelated = [
            0x05, 0x06, 0x05, 0x5D, 0x06, 0x00, 0xD6, 0x0C, 0x00, 0x02, 0x04, 0x05,
        ];
        assert!(check_relayed_page_ind(&unrelated).is_ok());

        let ok = [
            0x05, 0x06, 0x15, 0x5B, 0x05, 0x00, 0x02, 0x04, 0x00, 0x00, 0x02,
        ];
        let fail = [
            0x05, 0x06, 0x15, 0x5B, 0x05, 0x00, 0x02, 0x04, 0x03, 0x00, 0x00,
        ];
        assert!(check_relayed_page_ind(&ok).is_ok());
        assert!(check_relayed_page_ind(&fail).is_err());
    }

    #[test]
    fn tail_timeout_tolerance_matches_window_boundary() {
        assert!(should_tolerate_tail_timeout(100, 96, 100, PRE_POLL_WINDOW));
        assert!(should_tolerate_tail_timeout(100, 99, 100, PRE_POLL_WINDOW));
        assert!(!should_tolerate_tail_timeout(100, 95, 100, PRE_POLL_WINDOW));
        assert!(!should_tolerate_tail_timeout(99, 96, 100, PRE_POLL_WINDOW));
    }

    #[tokio::test]
    async fn hid_race_link_chunks_report_06_and_reassembles_report_07_by_recipient() {
        let clock = MockClock::new();
        let mut hid = MockHidTransport::default();

        // Queue a response on recipient 0x80 and an unrelated one on 0x00.
        let race_reply = encode_race_with_channel(
            RACE_START_BYTE,
            RACE_TYPE_RESP,
            RACE_RELAY_GET_DST,
            &[0x05, 0x06],
        );
        let mut rep_other = [0u8; HID_RACE_REPORT_LEN];
        rep_other[0] = HID_RACE_REPORT_IN;
        rep_other[1] = 2;
        rep_other[2] = 0x00;
        rep_other[3..5].copy_from_slice(&[0x05, 0x5B]);
        hid.push_input_report(rep_other.to_vec());

        let mut rep_target = [0u8; HID_RACE_REPORT_LEN];
        rep_target[0] = HID_RACE_REPORT_IN;
        rep_target[1] = u8::try_from(race_reply.len()).expect("len");
        rep_target[2] = 0x80;
        rep_target[3..3 + race_reply.len()].copy_from_slice(&race_reply);
        hid.push_input_report(rep_target.to_vec());

        let mut link = RazerHidRaceLink::new(hid);
        assert!(link.prefers_tail_timeout_tolerance());
        link.set_recipient(0x80);
        link.send_raw(
            RACE_START_BYTE,
            RACE_TYPE_CMD_EXPECT_RESP,
            RACE_RELAY_GET_DST,
            &[0x00],
        )
        .await
        .expect("send");

        let frame = link
            .read_next(&clock, clock.now() + Duration::from_secs(2))
            .await
            .expect("recv");
        assert_eq!(frame.frame.race_id, RACE_RELAY_GET_DST);
        assert_eq!(frame.frame.payload, vec![0x05, 0x06]);
    }
}
