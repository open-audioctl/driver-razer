//! Razer V4 HID Feature Report (`0x02`) and BLE GATT frame codec and wire exchange helpers.

use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use open_audioctl_transport::{
    BleGattTransport, BleWriteMode, Clock, HidTransport, TransportError,
};

use crate::models::{RAZER_V4_BLE_NOTIFY_UUID, RAZER_V4_BLE_WRITE_UUID};

use super::types::{
    EarbudBattery, LinkAvailability, RazerProtocolError, RazerRoute, V4Request, V4Response,
    WearSide, WearStatus,
};
use super::{MAX_ARGS_LEN, REPORT_ID, REPORT_LEN, STATUS_REQUEST, TX_DONGLE};

const INTER_CMD_DELAY: Duration = Duration::from_millis(15);
const FEATURE_POLL_DELAY: Duration = Duration::from_millis(24);
const FEATURE_ERR_RETRY_DELAY: Duration = Duration::from_millis(30);
const FEATURE_POLL_ATTEMPTS: usize = 8;
const HID_RETRY_BASE_MS: u64 = 45;

const BLE_CMD_TIMEOUT: Duration = Duration::from_millis(900);
const BLE_TLV_SET_OPCODE: u8 = 0x02;

static BLE_TX_SEQ: AtomicU8 = AtomicU8::new(1);

fn next_ble_tx() -> u8 {
    let prev = BLE_TX_SEQ.fetch_add(1, Ordering::Relaxed);
    0x60 | ((prev % 0x1E) + 1)
}

/// Active V4 wire transport borrowed by high-level read/write helpers.
pub enum V4Transport<'a> {
    /// USB 2.4 GHz dongle HID Feature Report `0x02` transport.
    Hid(&'a mut dyn HidTransport),
    /// Bluetooth LE GATT (`52401524`/`52401525`) transport.
    Ble(&'a mut dyn BleGattTransport),
}

impl V4Transport<'_> {
    /// Return the implied fallback route for this transport.
    #[must_use]
    pub const fn fallback_route(&self) -> RazerRoute {
        match self {
            Self::Hid(_) => RazerRoute::UsbDongle,
            Self::Ble(_) => RazerRoute::Bluetooth,
        }
    }

    /// Exchange a batch of V4 requests over this transport.
    ///
    /// # Errors
    ///
    /// Returns [`RazerProtocolError`] on encoding, transport, or timeout failures.
    pub async fn exchange_batch(
        &mut self,
        clock: &dyn Clock,
        reqs: &[V4Request],
    ) -> Result<Vec<V4Response>, RazerProtocolError> {
        match self {
            Self::Hid(hid) => exchange_hid_batch(*hid, clock, reqs).await,
            Self::Ble(ble) => exchange_ble_batch(*ble, clock, reqs).await,
        }
    }
}

pub(super) fn xor_crc(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0_u8, |acc, &b| acc ^ b)
}

/// Encode a single V4 command into the 64-byte HID Feature Report `0x02` frame.
///
/// # Errors
///
/// Returns [`RazerProtocolError::InvalidArgs`] if `req.args.len() > 53`.
pub fn encode_feature_report(req: &V4Request) -> Result<[u8; REPORT_LEN], RazerProtocolError> {
    if req.args.len() > MAX_ARGS_LEN {
        return Err(RazerProtocolError::InvalidArgs(format!(
            "v4 payload too large: {} bytes (max {MAX_ARGS_LEN})",
            req.args.len()
        )));
    }
    let mut buf = [0_u8; REPORT_LEN];
    buf[0] = REPORT_ID;
    buf[1] = STATUS_REQUEST;
    buf[2] = req.tx;
    buf[6] = u8::try_from(req.args.len()).unwrap_or(0);
    buf[7] = req.cls;
    buf[8] = req.cmd;
    buf[9..9 + req.args.len()].copy_from_slice(&req.args);
    buf[62] = xor_crc(&buf[3..62]);
    Ok(buf)
}

/// Decode a 64-byte HID Feature Report `0x02` reply.
///
/// # Errors
///
/// Returns [`RazerProtocolError::Protocol`] if report ID, class/command, or XOR checksum fails.
pub fn decode_feature_report(
    raw: &[u8; REPORT_LEN],
    expected_cls: u8,
    expected_cmd: u8,
) -> Result<V4Response, RazerProtocolError> {
    if raw[0] != REPORT_ID {
        return Err(RazerProtocolError::Protocol(format!(
            "unexpected report id 0x{:02x}",
            raw[0]
        )));
    }
    if raw[7] != expected_cls || raw[8] != expected_cmd {
        return Err(RazerProtocolError::Protocol(format!(
            "command mismatch: got {:02x}/{:02x}, expected {expected_cls:02x}/{expected_cmd:02x}",
            raw[7], raw[8]
        )));
    }
    let crc = xor_crc(&raw[3..62]);
    if raw[62] != crc {
        return Err(RazerProtocolError::Protocol(format!(
            "checksum mismatch: got 0x{:02x}, computed 0x{crc:02x}",
            raw[62]
        )));
    }
    let len = usize::from(raw[6]).min(MAX_ARGS_LEN);
    Ok(V4Response {
        status: raw[1],
        args: raw[9..9 + len].to_vec(),
    })
}

/// Encode one Razer V4 request into the BLE GATT write payload format:
/// `[0x00, tx, 0x00, 0x00, 0x00, len, cls, cmd, args..., xor_crc, 0x00]`.
#[must_use]
pub fn encode_ble_v4(tx: u8, req: &V4Request) -> Vec<u8> {
    let mut buf = Vec::with_capacity(10 + req.args.len());
    buf.push(0x00);
    buf.push(tx);
    buf.push(0x00);
    buf.push(0x00);
    buf.push(0x00);
    buf.push(u8::try_from(req.args.len()).unwrap_or(0));
    buf.push(req.cls);
    buf.push(req.cmd);
    buf.extend_from_slice(&req.args);
    let crc = xor_crc(&buf[2..]);
    buf.push(crc);
    buf.push(0x00);
    buf
}

/// Encode one Razer V4 SET request as an `opcode=0x02` TLV SET frame bypassing the single-bud
/// TWS filter enforced on `opcode=0x00` frames over BLE.
///
/// Wire layout:
/// `[0x02, tx, 0x00, 0x00, len_hi, len_lo, cmd, cls, arg_len_lo, arg_len_hi, args..., pad..., xor_crc, 0x00]`
/// where `len = (2 + args.len()).max(4)`.
#[must_use]
pub fn encode_ble_v4_tlv_set(tx: u8, req: &V4Request) -> Vec<u8> {
    let arg_len = req.args.len();
    let tlv_tail_len = (2 + arg_len).max(4);
    let len_be = u16::try_from(tlv_tail_len)
        .unwrap_or(u16::MAX)
        .to_be_bytes();
    let arg_len_le = u16::try_from(arg_len).unwrap_or(u16::MAX).to_le_bytes();

    let mut buf = Vec::with_capacity(8 + tlv_tail_len + 2);
    buf.push(BLE_TLV_SET_OPCODE);
    buf.push(tx);
    buf.push(0x00);
    buf.push(0x00);
    buf.push(len_be[0]);
    buf.push(len_be[1]);
    buf.push(req.cmd);
    buf.push(req.cls);
    buf.push(arg_len_le[0]);
    buf.push(arg_len_le[1]);
    buf.extend_from_slice(&req.args);
    while buf.len() < 8 + tlv_tail_len {
        buf.push(0x00);
    }
    let crc = xor_crc(&buf[2..]);
    buf.push(crc);
    buf.push(0x00);
    buf
}

/// Decode one Razer V4 BLE GATT notification into `(tx, cls, cmd, V4Response)`.
#[must_use]
pub fn decode_ble_v4(data: &[u8]) -> Option<(u8, u8, u8, V4Response)> {
    if data.len() < 10 {
        return None;
    }
    let status = data[0];
    let tx = data[1];
    let len = usize::from(data[5]);
    let cls = data[6];
    let cmd = data[7];
    if data.len() < 8 + len + 1 {
        return None;
    }
    let args = data[8..8 + len].to_vec();
    Some((tx, cls, cmd, V4Response { status, args }))
}

/// Decode one Razer V4 sign-magnitude EQ gain byte into `-6..=6` dB.
#[must_use]
pub fn decode_eq_band_db(byte: u8) -> i64 {
    match byte {
        0..=6 => i64::from(byte),
        0x81..=0x86 => -i64::from(byte & 0x7F),
        _ => 0,
    }
}

/// Encode an integer gain in `-6..=6` dB into a Razer V4 sign-magnitude byte.
///
/// # Errors
///
/// Returns [`RazerProtocolError::InvalidArgs`] if `gain` is outside `-6..=6`.
pub fn encode_eq_band_db(gain: i64) -> Result<u8, RazerProtocolError> {
    if !(-6..=6).contains(&gain) {
        return Err(RazerProtocolError::InvalidArgs(format!(
            "razer eq gain {gain} out of range -6..=6"
        )));
    }
    if gain >= 0 {
        Ok(u8::try_from(gain).unwrap_or(0))
    } else {
        Ok(0x80 | u8::try_from(-gain).unwrap_or(0))
    }
}

/// Parse left and right earbud charge percentages from a `07/80` response.
#[must_use]
pub fn parse_battery(resp: &V4Response) -> EarbudBattery {
    if !resp.is_ok() || resp.args.len() < 2 {
        return EarbudBattery::empty();
    }
    let left = (resp.args[0] <= 100).then_some(resp.args[0]);
    let right = (resp.args[1] <= 100).then_some(resp.args[1]);
    EarbudBattery {
        left,
        right,
        case: None,
        left_live: left.is_some(),
        right_live: right.is_some(),
        case_live: false,
        left_charging: false,
        right_charging: false,
        case_charging: false,
    }
}

/// Parse `(dongle_link, bt_link)` bitmasks from a `18/9A` response.
#[must_use]
pub fn parse_link_status(resp: &V4Response) -> (u8, u8) {
    if resp.is_ok() && resp.args.len() >= 3 {
        (resp.args[1], resp.args[2])
    } else {
        (0, 0)
    }
}

/// Parse paired left/right wear sensor states from a `18/9F` response.
#[must_use]
pub fn parse_wear_status(resp: &V4Response) -> Option<WearStatus> {
    if !resp.is_ok() || resp.args.len() < 2 {
        return None;
    }
    let side = |v: u8| {
        if v != 0 {
            WearSide::InEar
        } else {
            WearSide::Removed
        }
    };
    Some(WearStatus {
        left: side(resp.args[0]),
        right: side(resp.args[1]),
    })
}

/// Format a raw Razer binary firmware version slice strictly in **three components** (`a.b.c`).
///
/// Razer firmware versions are always three components even when 4 bytes appear on the wire.
/// Returns `None` when fewer than 3 bytes are present or all version bytes are zero.
#[must_use]
pub fn format_fw_version_3(slice: &[u8]) -> Option<String> {
    if slice.len() < 3 {
        return None;
    }
    if slice[0] == 0 && slice[1] == 0 && slice[2] == 0 {
        return None;
    }
    Some(format!("{}.{}.{}", slice[0], slice[1], slice[2]))
}

/// Normalize a Razer version string (e.g. `"v1.6.0.0"`, `"1.4.6"`, `"2.10.3.4"`) into
/// canonical **three-component** `major.minor.patch` form.
#[must_use]
pub fn normalize_razer_version(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    if trimmed.is_empty() {
        return None;
    }
    let mut nums = Vec::with_capacity(3);
    for seg in trimmed.split('.') {
        let digits: String = seg.chars().take_while(char::is_ascii_digit).collect();
        if digits.is_empty() {
            break;
        }
        let Ok(val) = digits.parse::<u32>() else {
            return None;
        };
        nums.push(val);
        if nums.len() == 3 {
            break;
        }
    }
    if nums.is_empty() {
        return None;
    }
    while nums.len() < 3 {
        nums.push(0);
    }
    if nums == [0, 0, 0] {
        return None;
    }
    Some(format!("{}.{}.{}", nums[0], nums[1], nums[2]))
}

/// Parse the USB dongle firmware version from a `tx=0xE0, 00/87` response in 3-component format.
#[must_use]
pub fn parse_dongle_fw_version(resp: &V4Response) -> Option<String> {
    if !resp.is_ok() {
        return None;
    }
    format_fw_version_3(&resp.args)
}

/// Parse left (`args[0..4]`) and right (`args[4..8]`) earbud firmware versions from `00/87`
/// in 3-component format.
#[must_use]
pub fn parse_earbuds_fw_versions(resp: &V4Response) -> (Option<String>, Option<String>) {
    if !resp.is_ok() {
        return (None, None);
    }
    let left = format_fw_version_3(&resp.args);
    let right = resp.args.get(4..8).and_then(format_fw_version_3);
    (left, right)
}

fn battery_side_mask(battery_resp: Option<&V4Response>) -> u8 {
    let Some(resp) = battery_resp else {
        return 0;
    };
    let bat = parse_battery(resp);
    u8::from(bat.left.is_some()) | (u8::from(bat.right.is_some()) << 1)
}

/// Resolve `(dongle_link, bt_link, LinkAvailability, Option<RazerRoute>)` handling both
/// `18/9A` timeout fallbacks and single-bud Partner BLE `[0x01, 0x00, 0x00]` replies.
#[must_use]
pub fn resolve_link_with_fallback(
    fallback_route: Option<RazerRoute>,
    link_resp: &V4Response,
    battery_resp: Option<&V4Response>,
    earbud_resps: &[&V4Response],
) -> (u8, u8, LinkAvailability, Option<RazerRoute>) {
    let (mut dongle_link, mut bt_link) = parse_link_status(link_resp);
    if dongle_link == 0 && bt_link == 0 && earbud_resps.iter().any(|r| r.is_ok()) {
        let side_mask = battery_side_mask(battery_resp);
        if link_resp.is_ok() {
            // Firmware `18/9A` returns `[0x01, 0x00, 0x00]` when a single Partner earbud answers
            // over BLE. Never promote that to `BothConnected` unless live battery confirms both.
            if side_mask != 0 {
                match fallback_route {
                    Some(RazerRoute::Bluetooth) => bt_link = side_mask,
                    Some(RazerRoute::UsbDongle) => dongle_link = side_mask,
                    None => {}
                }
            } else if fallback_route.is_some() {
                return (0, 0, LinkAvailability::SingleEarbud, fallback_route);
            }
        } else {
            let inferred = if side_mask != 0 { side_mask } else { 3 };
            match fallback_route {
                Some(RazerRoute::Bluetooth) => bt_link = inferred,
                Some(RazerRoute::UsbDongle) => dongle_link = inferred,
                None => {}
            }
        }
    }
    let (link, route) = LinkAvailability::from_links(dongle_link, bt_link);
    (dongle_link, bt_link, link, route)
}

async fn send_feature_with_retry(
    hid: &mut dyn HidTransport,
    clock: &dyn Clock,
    buf: &[u8; REPORT_LEN],
    max_attempts: usize,
) -> Result<(), TransportError> {
    let limit = max_attempts.max(1);
    let mut attempt = 0;
    loop {
        match hid.send_feature_report(buf).await {
            Ok(()) => return Ok(()),
            Err(err) if attempt + 1 >= limit => return Err(err),
            Err(_) => {
                attempt += 1;
                let backoff = HID_RETRY_BASE_MS.saturating_mul(u64::try_from(attempt).unwrap_or(1));
                clock.sleep(Duration::from_millis(backoff)).await;
            }
        }
    }
}

async fn get_feature_with_retry(
    hid: &mut dyn HidTransport,
    clock: &dyn Clock,
    buf: &mut [u8; REPORT_LEN],
    max_attempts: usize,
) -> Result<usize, TransportError> {
    let limit = max_attempts.max(1);
    let mut attempt = 0;
    loop {
        buf.fill(0);
        buf[0] = REPORT_ID;
        match hid.get_feature_report(buf).await {
            Ok(n) => return Ok(n),
            Err(err) if attempt + 1 >= limit => return Err(err),
            Err(_) => {
                attempt += 1;
                let backoff = HID_RETRY_BASE_MS.saturating_mul(u64::try_from(attempt).unwrap_or(1));
                clock.sleep(Duration::from_millis(backoff)).await;
            }
        }
    }
}

/// Exchange a batch of Razer V4 commands over USB HID Feature Report `0x02`.
///
/// # Errors
///
/// Returns [`RazerProtocolError`] if encoding or sending a feature report fails.
pub async fn exchange_hid_batch(
    hid: &mut dyn HidTransport,
    clock: &dyn Clock,
    reqs: &[V4Request],
) -> Result<Vec<V4Response>, RazerProtocolError> {
    let mut responses = Vec::with_capacity(reqs.len());
    for (idx, req) in reqs.iter().enumerate() {
        if idx > 0 {
            clock.sleep(INTER_CMD_DELAY).await;
        }
        let req_buf = encode_feature_report(req)?;
        send_feature_with_retry(hid, clock, &req_buf, 4).await?;

        let mut matched: Option<[u8; REPORT_LEN]> = None;
        let mut rb = [0_u8; REPORT_LEN];
        for _ in 0..FEATURE_POLL_ATTEMPTS {
            clock.sleep(FEATURE_POLL_DELAY).await;
            if get_feature_with_retry(hid, clock, &mut rb, 2)
                .await
                .is_err()
            {
                clock.sleep(FEATURE_ERR_RETRY_DELAY).await;
                continue;
            }
            if rb[7] == req.cls && rb[8] == req.cmd && matches!(rb[1], 0x02..=0x05) {
                matched = Some(rb);
                break;
            }
            if req.cmd < 0x80 && rb[1] == 0x03 && rb[2] == req.tx && rb[7] == 0 && rb[8] == 0 {
                matched = Some(rb);
                break;
            }
        }
        match matched {
            Some(resp) => {
                let sz = usize::from(resp[6]).min(MAX_ARGS_LEN);
                responses.push(V4Response {
                    status: resp[1],
                    args: resp[9..9 + sz].to_vec(),
                });
            }
            None => responses.push(V4Response {
                status: 0x04,
                args: Vec::new(),
            }),
        }
    }
    Ok(responses)
}

#[derive(Clone, Copy)]
pub(super) enum BleFrameMode {
    Standard,
    TlvSet,
}

pub(super) async fn exchange_ble_one(
    ble: &mut dyn BleGattTransport,
    clock: &dyn Clock,
    req: &V4Request,
    mode: BleFrameMode,
) -> Result<V4Response, RazerProtocolError> {
    if req.tx == TX_DONGLE {
        return Ok(V4Response {
            status: 0x05,
            args: Vec::new(),
        });
    }
    let tx = next_ble_tx();
    let payload = match mode {
        BleFrameMode::Standard => encode_ble_v4(tx, req),
        BleFrameMode::TlvSet => encode_ble_v4_tlv_set(tx, req),
    };
    ble.write_char(
        RAZER_V4_BLE_WRITE_UUID,
        &payload,
        BleWriteMode::WithResponse,
    )
    .await?;

    let deadline = clock.now() + BLE_CMD_TIMEOUT;
    loop {
        let now = clock.now();
        let Some(remaining) = deadline.checked_duration_since(now) else {
            break;
        };
        if remaining.is_zero() {
            break;
        }
        match ble
            .next_notification(RAZER_V4_BLE_NOTIFY_UUID, remaining)
            .await
        {
            Ok(bytes) => {
                if let Some((r_tx, r_cls, r_cmd, resp)) = decode_ble_v4(&bytes) {
                    if r_cls == req.cls && r_cmd == req.cmd && matches!(resp.status, 0x02..=0x05) {
                        return Ok(resp);
                    }
                    if req.cmd < 0x80
                        && resp.status == 0x03
                        && r_tx == tx
                        && r_cls == 0
                        && r_cmd == 0
                    {
                        return Ok(resp);
                    }
                }
            }
            Err(TransportError::Timeout(_)) => break,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(V4Response {
        status: 0x04,
        args: Vec::new(),
    })
}

/// Exchange a batch of Razer V4 commands over Bluetooth LE GATT (`52401524` / `52401525`).
///
/// Subscribes to notifications before issuing the first write.
///
/// # Errors
///
/// Returns [`RazerProtocolError`] if subscribing, writing, or reading notifications fails.
pub async fn exchange_ble_batch(
    ble: &mut dyn BleGattTransport,
    clock: &dyn Clock,
    reqs: &[V4Request],
) -> Result<Vec<V4Response>, RazerProtocolError> {
    ble.subscribe(RAZER_V4_BLE_NOTIFY_UUID).await?;
    let mut responses = Vec::with_capacity(reqs.len());
    for req in reqs {
        responses.push(exchange_ble_one(ble, clock, req, BleFrameMode::Standard).await?);
    }
    Ok(responses)
}

/// Send one Razer V4 SET command using the `opcode=0x02` TLV SET frame over BLE GATT,
/// bypassing the single-bud TWS filter enforced on `opcode=0x00` frames.
///
/// # Errors
///
/// Returns [`RazerProtocolError`] on subscription or BLE write/notification failures.
pub async fn exchange_ble_tlv_set(
    ble: &mut dyn BleGattTransport,
    clock: &dyn Clock,
    req: &V4Request,
) -> Result<V4Response, RazerProtocolError> {
    ble.subscribe(RAZER_V4_BLE_NOTIFY_UUID).await?;
    exchange_ble_one(ble, clock, req, BleFrameMode::TlvSet).await
}
