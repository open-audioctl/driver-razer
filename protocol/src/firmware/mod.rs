//! OS-agnostic Razer Hammerhead V3 `HyperSpeed` firmware check, verification, and flash
//! orchestration built strictly over [`open_audioctl_transport`] and [`open_audioctl_airoha`].

mod bundle;
pub mod case;
pub mod cloud;
mod earbuds;
pub mod hid_relay;
mod hid_relay_prep;
pub mod sfx;
mod usb;

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use open_audioctl_airoha::{AirohaError, FotaPhase, FotaProgressUpdate, FotaSide};
use open_audioctl_transport::{
    BleGattTransport, BoxFuture, Clock, HidTransport, HttpClient, RfcommConnector, TransportError,
};

use crate::protocol::{
    RazerFirmwareVersions, RazerProtocolError, read_firmware_versions_ble,
    read_firmware_versions_usb,
};

pub use self::bundle::{is_raw_single_bin, validate_airoha_image, validate_case_image};
use self::bundle::{load_razer_bundle, require_image};
use self::case::read_case_fw_version;
use self::cloud::{FlashAccess, LiveHardwareProbe, build_update_info, fetch_razer_cloud_info};
use self::earbuds::{flash_earbuds_best_transport, flash_earbuds_hid_relay, flash_earbuds_spp};
use self::sfx::RazerFirmwareBundle;
use self::usb::{flash_case_usb, flash_dongle_usb};

/// Minimum earbud battery percentage required to start or commit firmware flashing.
pub const MIN_EARBUD_BATTERY_PCT: u8 = 20;

/// Expected Airoha TLV `0x0021` image type for Hammerhead V3 earbuds.
pub const EXPECTED_EARBUDS_IMAGE_TYPE: &str = "earbuds_ref_design";

/// Expected Airoha TLV `0x0021` image type for Hammerhead V3 USB 2.4 GHz dongle.
pub const EXPECTED_DONGLE_IMAGE_TYPE: &str = "dongle_ref_design";

/// Individual hardware component of a Razer Hammerhead V3 `HyperSpeed` system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RazerComponentKind {
    /// Combined earbuds target.
    Earbuds,
    /// Left earbud.
    EarbudLeft,
    /// Right earbud.
    EarbudRight,
    /// USB 2.4 GHz wireless dongle (`1532:0a61`).
    Dongle,
    /// USB charging case (`1532:0a63`).
    ChargingCase,
}

/// Selectable firmware update target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RazerFlashTarget {
    /// Automatic update: over USB updates BOTH earbuds first then dongle (NEVER charging case);
    /// over Bluetooth updates ONLY earbuds.
    Auto,
    /// Earbuds only (via USB HID relay when linked to dongle, else Bluetooth Classic SPP).
    Earbuds,
    /// USB 2.4 GHz dongle only.
    Dongle,
    /// Charging case over USB (`1532:0a63`) — ONLY updated when explicitly selected.
    ChargingCase,
}

impl RazerFlashTarget {
    /// Wire option identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Earbuds => "earbuds",
            Self::Dongle => "dongle",
            Self::ChargingCase => "case",
        }
    }

    /// Parse a wire option identifier.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(Self::Auto),
            "earbuds" => Some(Self::Earbuds),
            "dongle" => Some(Self::Dongle),
            "case" => Some(Self::ChargingCase),
            _ => None,
        }
    }
}

/// High-level lifecycle phase emitted by Razer firmware update orchestration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RazerFirmwarePhase {
    /// Downloading remote firmware bundle.
    Downloading,
    /// Verifying archive structure, SHA-256, and target image type.
    Verifying,
    /// Preparing target hardware and link.
    Preparing,
    /// Erasing target flash partitions.
    Erasing,
    /// Transferring firmware pages/chunks.
    Transferring,
    /// Verifying flashed image integrity on device.
    VerifyingDevice,
    /// Performing TWS role handover (SPP path).
    RoleSwitching,
    /// Committing staged firmware (point of no return).
    Committing,
    /// Waiting for device reboot and verifying updated version.
    Rebooting,
    /// Update completed cleanly.
    Completed,
}

/// Neutral progress event reported during Razer firmware flashing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RazerFirmwareProgress {
    /// Target component currently being updated, if specific.
    pub component: Option<RazerComponentKind>,
    /// Current lifecycle phase.
    pub phase: RazerFirmwarePhase,
    /// Overall percentage (`0..=100`).
    pub percent: u8,
    /// 1-based stage index.
    pub stage_index: u8,
    /// Total stage count.
    pub stage_total: u8,
    /// Optional completed unit count (bytes, sectors, pages, chunks).
    pub done: Option<usize>,
    /// Optional total unit count.
    pub total: Option<usize>,
}

/// Callback receiving [`RazerFirmwareProgress`] updates.
pub type RazerFirmwareProgressFn<'a> = dyn FnMut(RazerFirmwareProgress) + Send + 'a;

/// Per-component version and update status returned by [`check_razer_update`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RazerComponentStatus {
    /// Hardware component kind.
    pub component: RazerComponentKind,
    /// Current firmware version in 3-component form (`a.b.c`), or `None` if unreachable.
    pub current_version: Option<String>,
    /// Latest available firmware version in 3-component form (`a.b.c`).
    pub latest_version: Option<String>,
    /// Whether `latest_version > current_version`.
    pub update_available: bool,
    /// Whether this component can currently be flashed.
    pub can_flash: bool,
}

/// Aggregated firmware check result for a Razer Hammerhead V3 `HyperSpeed` device.
#[expect(
    clippy::struct_excessive_bools,
    reason = "flat firmware update summary DTO holding independent hardware presence and version flags"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RazerUpdateInfo {
    /// Whether any connected component has a newer firmware version available.
    pub update_available: bool,
    /// Whether at least one component's current version could not be read.
    pub any_unknown_version: bool,
    /// Ordered component statuses (`EarbudLeft`, `EarbudRight`, `Dongle`, `ChargingCase`).
    pub components: Vec<RazerComponentStatus>,
    /// Highest latest firmware version (3 components).
    pub latest_version: Option<String>,
    /// Optional cloud release notes.
    pub release_notes: Option<String>,
    /// Preferred download URL when available.
    pub download_url: Option<String>,
    /// Recommended flash targets in priority order.
    pub targets: Vec<RazerFlashTarget>,
    /// Cloud lookup error summary when no cloud version could be resolved.
    pub check_error: Option<String>,
    /// Whether the USB charging case (`1532:0a63`) is currently detected.
    pub case_connected: bool,
    /// Whether the USB 2.4 GHz dongle (`1532:0a61`) is currently detected.
    pub dongle_connected: bool,
}

/// Error returned by Razer firmware operations.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RazerFirmwareError {
    /// Invalid target or arguments.
    InvalidArgs(String),
    /// Device precondition failed (missing hardware, single earbud, battery < 20%).
    Precondition(String),
    /// Firmware archive or image verification rejected the payload.
    Verification(String),
    /// Cloud download or HTTP redirect failure.
    Network(String),
    /// Underlying HID, BLE, or RFCOMM transport error.
    Transport(String),
    /// Protocol framing or device rejection error.
    Protocol(String),
    /// Operation timed out waiting for device response.
    Timeout(String),
    /// Operation cancelled by caller before commit.
    Cancelled(String),
}

impl fmt::Display for RazerFirmwareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidArgs(m)
            | Self::Precondition(m)
            | Self::Verification(m)
            | Self::Network(m)
            | Self::Transport(m)
            | Self::Protocol(m)
            | Self::Timeout(m)
            | Self::Cancelled(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for RazerFirmwareError {}

impl From<TransportError> for RazerFirmwareError {
    fn from(err: TransportError) -> Self {
        match err {
            TransportError::Cancelled(m) => Self::Cancelled(m),
            TransportError::Timeout(m) => Self::Timeout(m),
            TransportError::Protocol(m) => Self::Protocol(m),
            other => Self::Transport(other.to_string()),
        }
    }
}

impl From<AirohaError> for RazerFirmwareError {
    fn from(err: AirohaError) -> Self {
        match err {
            AirohaError::InvalidArgs(m) => Self::InvalidArgs(m),
            AirohaError::Precondition(m) => Self::Precondition(m),
            AirohaError::Verification(m) => Self::Verification(m),
            AirohaError::Transport(m) => Self::Transport(m),
            AirohaError::Protocol(m) => Self::Protocol(m),
            AirohaError::Timeout(m) => Self::Timeout(m),
            AirohaError::Cancelled(m) => Self::Cancelled(m),
            other => Self::Protocol(other.to_string()),
        }
    }
}

impl From<RazerProtocolError> for RazerFirmwareError {
    fn from(err: RazerProtocolError) -> Self {
        match err {
            RazerProtocolError::NotFound(m) => Self::Precondition(m),
            RazerProtocolError::InvalidArgs(m) => Self::InvalidArgs(m),
            RazerProtocolError::Transport(m) => Self::Transport(m),
            RazerProtocolError::Protocol(m) | RazerProtocolError::RejectedSingleBud(m) => {
                Self::Protocol(m)
            }
            RazerProtocolError::Timeout(m) => Self::Timeout(m),
        }
    }
}

/// Abstract hardware transport opener supplied by the OS-specific driver crate (or mock tests).
pub trait RazerFirmwareTransports: Send + Sync {
    /// Open the USB 2.4 GHz dongle V4 HID endpoint (Report ID `0x02` feature).
    fn open_dongle_v4_hid(
        &self,
    ) -> BoxFuture<'_, Result<Box<dyn HidTransport>, RazerFirmwareError>>;

    /// Open the USB 2.4 GHz dongle Airoha RACE HID endpoint (Reports `0x06`/`0x07`).
    fn open_dongle_race_hid(
        &self,
    ) -> BoxFuture<'_, Result<Box<dyn HidTransport>, RazerFirmwareError>>;

    /// Open the USB charging case HID endpoint (`1532:0a63`, Report ID `0x02` output/input).
    fn open_case_hid(&self) -> BoxFuture<'_, Result<Box<dyn HidTransport>, RazerFirmwareError>>;

    /// Open a Razer V4 BLE GATT transport to `bt_address`.
    fn open_ble<'a>(
        &'a self,
        bt_address: &'a str,
    ) -> BoxFuture<'a, Result<Box<dyn BleGattTransport>, RazerFirmwareError>>;

    /// Borrow the RFCOMM/SPP connector for Bluetooth FOTA.
    fn rfcomm(&self) -> &dyn RfcommConnector;

    /// Borrow the HTTP client for cloud checks and bundle downloads.
    fn http(&self) -> &dyn HttpClient;

    /// Borrow the monotonic clock.
    fn clock(&self) -> &dyn Clock;

    /// Whether the USB 2.4 GHz dongle is currently attached.
    fn has_dongle(&self) -> bool;

    /// Whether the USB charging case is currently attached.
    fn has_case(&self) -> bool;
}

/// Merge BLE earbud versions and batteries into a USB probe when the dongle reports no RF link.
pub fn merge_ble_earbud_versions(usb: &mut RazerFirmwareVersions, ble: RazerFirmwareVersions) {
    if usb.earbud_left.is_none() {
        usb.earbud_left = ble.earbud_left;
    }
    if usb.earbud_right.is_none() {
        usb.earbud_right = ble.earbud_right;
    }
    if usb.battery_left.is_none() {
        usb.battery_left = ble.battery_left;
    }
    if usb.battery_right.is_none() {
        usb.battery_right = ble.battery_right;
    }
}

///
/// # Errors
///
/// Returns [`RazerFirmwareError::Precondition`] if either reported earbud is below 20%.
pub fn ensure_earbud_battery(live: &RazerFirmwareVersions) -> Result<(), RazerFirmwareError> {
    let min_batt = match (live.battery_left, live.battery_right) {
        (Some(l), Some(r)) => Some(l.min(r)),
        (Some(v), None) | (None, Some(v)) => Some(v),
        (None, None) => None,
    };
    if let Some(level) = min_batt
        && level < MIN_EARBUD_BATTERY_PCT
    {
        return Err(RazerFirmwareError::Precondition(format!(
            "earbud battery ({level}%) below minimum {MIN_EARBUD_BATTERY_PCT}%"
        )));
    }
    Ok(())
}

/// Check live component versions and cloud updates for Razer Hammerhead V3 `HyperSpeed`.
pub async fn check_razer_update(
    transports: &dyn RazerFirmwareTransports,
    bt_address: Option<&str>,
) -> RazerUpdateInfo {
    let clock = transports.clock();
    let (mut versions, dongle) = if transports.has_dongle() {
        match transports.open_dongle_v4_hid().await {
            Ok(mut hid) => match read_firmware_versions_usb(hid.as_mut(), clock).await {
                Ok(ver) => (ver, FlashAccess::Available),
                Err(_) => (RazerFirmwareVersions::default(), FlashAccess::Available),
            },
            Err(_) => (RazerFirmwareVersions::default(), FlashAccess::Blocked),
        }
    } else {
        (RazerFirmwareVersions::default(), FlashAccess::Blocked)
    };

    if (versions.earbud_left.is_none() || versions.earbud_right.is_none())
        && let Some(bt) = bt_address
        && let Ok(mut ble) = transports.open_ble(bt).await
        && let Ok(ble_ver) = read_firmware_versions_ble(ble.as_mut(), clock).await
    {
        merge_ble_earbud_versions(&mut versions, ble_ver);
    }

    let (case, case_version) = if transports.has_case() {
        match transports.open_case_hid().await {
            Ok(mut hid) => {
                let ver = read_case_fw_version(hid.as_mut(), clock).await.ok();
                (FlashAccess::Available, ver)
            }
            Err(_) => (FlashAccess::Blocked, None),
        }
    } else {
        (FlashAccess::Blocked, None)
    };

    let earbuds = if dongle == FlashAccess::Available || bt_address.is_some() {
        FlashAccess::Available
    } else {
        FlashAccess::Blocked
    };

    let probe = LiveHardwareProbe {
        versions,
        case_version,
        dongle,
        earbuds,
        case,
    };
    let cloud = fetch_razer_cloud_info(transports.http()).await;
    build_update_info(probe, cloud)
}

/// Download (or parse `local_bytes`), verify, and flash Razer Hammerhead V3 `HyperSpeed` firmware.
///
/// Key safety invariants:
/// - USB `Auto`: verifies BOTH earbuds AND dongle images BEFORE any write; flashes BOTH earbuds
///   first, then dongle; NEVER touches the charging case!
/// - Bluetooth `Auto`: updates ONLY earbuds.
/// - Charging case is ONLY flashed when `target == RazerFlashTarget::ChargingCase`.
///
/// # Errors
///
/// Returns [`RazerFirmwareError`] on precondition, verification, cancellation, or flash failure.
pub async fn flash_razer_firmware(
    transports: Arc<dyn RazerFirmwareTransports>,
    bt_address: Option<&str>,
    target: RazerFlashTarget,
    local_bytes: Option<&[u8]>,
    cancel: &AtomicBool,
    on_progress: &mut RazerFirmwareProgressFn<'_>,
) -> Result<RazerUpdateInfo, RazerFirmwareError> {
    if cancel.load(Ordering::Acquire) {
        return Err(RazerFirmwareError::Cancelled(
            "operation cancelled".to_owned(),
        ));
    }

    let is_raw_single_image = local_bytes.is_some_and(is_raw_single_bin);
    let bundle = load_razer_bundle(
        transports.as_ref(),
        target,
        local_bytes,
        cancel,
        on_progress,
    )
    .await?;

    match target {
        RazerFlashTarget::Auto => {
            flash_target_auto(
                Arc::clone(&transports),
                bt_address,
                &bundle,
                is_raw_single_image,
                cancel,
                on_progress,
            )
            .await?;
        }
        RazerFlashTarget::Earbuds => {
            let img = require_image(bundle.earbuds_image.as_deref(), "earbuds")?;
            let info = validate_airoha_image(img, EXPECTED_EARBUDS_IMAGE_TYPE)?;
            flash_earbuds_best_transport(
                Arc::clone(&transports),
                bt_address,
                img,
                &info,
                cancel,
                on_progress,
            )
            .await?;
        }
        RazerFlashTarget::Dongle => {
            let img = require_image(bundle.dongle_image.as_deref(), "dongle")?;
            validate_airoha_image(img, EXPECTED_DONGLE_IMAGE_TYPE)?;
            flash_dongle_usb(transports.as_ref(), img, cancel, on_progress).await?;
        }
        RazerFlashTarget::ChargingCase => {
            let img = require_image(bundle.charging_case_image.as_deref(), "charging_case")?;
            validate_case_image(img)?;
            flash_case_usb(Arc::clone(&transports), img, cancel, on_progress).await?;
        }
    }

    on_progress(RazerFirmwareProgress {
        component: None,
        phase: RazerFirmwarePhase::Completed,
        percent: 100,
        stage_index: 1,
        stage_total: 1,
        done: None,
        total: None,
    });

    Ok(check_razer_update(transports.as_ref(), bt_address).await)
}

async fn flash_target_auto(
    transports: Arc<dyn RazerFirmwareTransports>,
    bt_address: Option<&str>,
    bundle: &RazerFirmwareBundle,
    is_raw_single_image: bool,
    cancel: &AtomicBool,
    on_progress: &mut RazerFirmwareProgressFn<'_>,
) -> Result<(), RazerFirmwareError> {
    if is_raw_single_image {
        match (
            bundle.earbuds_image.as_deref(),
            bundle.dongle_image.as_deref(),
        ) {
            (Some(earbuds_img), None) => {
                let info = validate_airoha_image(earbuds_img, EXPECTED_EARBUDS_IMAGE_TYPE)?;
                return flash_earbuds_best_transport(
                    transports,
                    bt_address,
                    earbuds_img,
                    &info,
                    cancel,
                    on_progress,
                )
                .await;
            }
            (None, Some(dongle_img)) => {
                if !transports.has_dongle() {
                    return Err(RazerFirmwareError::InvalidArgs(
                        "dongle firmware image requires the USB 2.4 GHz dongle".to_owned(),
                    ));
                }
                validate_airoha_image(dongle_img, EXPECTED_DONGLE_IMAGE_TYPE)?;
                return flash_dongle_usb(transports.as_ref(), dongle_img, cancel, on_progress)
                    .await;
            }
            _ => {}
        }
    }

    if transports.has_dongle() {
        let clock = transports.clock();
        let live = {
            let mut hid = transports.open_dongle_v4_hid().await?;
            read_firmware_versions_usb(hid.as_mut(), clock).await?
        };
        if live.dongle_link != Some(3) {
            return Err(RazerFirmwareError::Precondition(
                "both earbuds must be connected to the 2.4 GHz dongle".to_owned(),
            ));
        }
        ensure_earbud_battery(&live)?;

        // Verify BOTH earbuds and dongle images BEFORE the first write!
        let earbuds_img = require_image(bundle.earbuds_image.as_deref(), "earbuds")?;
        let dongle_img = require_image(bundle.dongle_image.as_deref(), "dongle")?;
        let earbuds_info = validate_airoha_image(earbuds_img, EXPECTED_EARBUDS_IMAGE_TYPE)?;
        validate_airoha_image(dongle_img, EXPECTED_DONGLE_IMAGE_TYPE)?;

        // Stage 1-2 of 3: Earbuds FIRST (never charging case).
        {
            let mut mapped = |mut p: RazerFirmwareProgress| {
                p.percent = u8::try_from((usize::from(p.percent) * 66) / 100).unwrap_or(66);
                p.stage_total = 3;
                on_progress(p);
            };
            flash_earbuds_hid_relay(
                transports.as_ref(),
                earbuds_img,
                &earbuds_info,
                cancel,
                &mut mapped,
            )
            .await?;
        }

        on_progress(RazerFirmwareProgress {
            component: Some(RazerComponentKind::Earbuds),
            phase: RazerFirmwarePhase::Rebooting,
            percent: 66,
            stage_index: 2,
            stage_total: 3,
            done: None,
            total: None,
        });
        clock.sleep(Duration::from_secs(4)).await;
        if cancel.load(Ordering::Acquire) {
            return Err(RazerFirmwareError::Cancelled(
                "operation cancelled".to_owned(),
            ));
        }

        // Stage 3 of 3: Dongle SECOND.
        {
            let mut mapped = |mut p: RazerFirmwareProgress| {
                p.percent = 67 + u8::try_from((usize::from(p.percent) * 32) / 100).unwrap_or(32);
                p.stage_index = 3;
                p.stage_total = 3;
                on_progress(p);
            };
            flash_dongle_usb(transports.as_ref(), dongle_img, cancel, &mut mapped).await?;
        }
        clock.sleep(Duration::from_secs(3)).await;
        return Ok(());
    }

    // Over Bluetooth, Auto updates ONLY earbuds.
    let Some(bt) = bt_address else {
        return Err(RazerFirmwareError::Precondition(
            "connect usb 2.4 GHz dongle or earbuds over bluetooth".to_owned(),
        ));
    };
    let earbuds_img = require_image(bundle.earbuds_image.as_deref(), "earbuds")?;
    validate_airoha_image(earbuds_img, EXPECTED_EARBUDS_IMAGE_TYPE)?;
    flash_earbuds_spp(transports, bt, earbuds_img, cancel, on_progress).await
}

fn map_airoha_progress(
    u: FotaProgressUpdate,
    default_comp: RazerComponentKind,
    stage_total: u8,
) -> RazerFirmwareProgress {
    let component = match u.side {
        FotaSide::Left => RazerComponentKind::EarbudLeft,
        FotaSide::Right => RazerComponentKind::EarbudRight,
        _ => default_comp,
    };
    let phase = match u.phase {
        FotaPhase::Preparing => RazerFirmwarePhase::Preparing,
        FotaPhase::Erasing => RazerFirmwarePhase::Erasing,
        FotaPhase::Transferring => RazerFirmwarePhase::Transferring,
        FotaPhase::VerifyingDevice => RazerFirmwarePhase::VerifyingDevice,
        FotaPhase::RoleSwitching => RazerFirmwarePhase::RoleSwitching,
        FotaPhase::Committing => RazerFirmwarePhase::Committing,
        _ => RazerFirmwarePhase::Rebooting,
    };
    RazerFirmwareProgress {
        component: Some(component),
        phase,
        percent: u.percent,
        stage_index: u.stage_index,
        stage_total,
        done: u.done,
        total: u.total,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_ble_earbud_versions_when_usb_dongle_reports_no_earbud_link() {
        let mut usb = RazerFirmwareVersions {
            dongle: Some("1.6.0".to_owned()),
            earbud_left: None,
            earbud_right: None,
            battery_left: None,
            battery_right: None,
            dongle_link: Some(0),
        };
        let ble = RazerFirmwareVersions {
            dongle: None,
            earbud_left: Some("1.6.0".to_owned()),
            earbud_right: Some("1.6.0".to_owned()),
            battery_left: Some(98),
            battery_right: Some(99),
            dongle_link: None,
        };
        merge_ble_earbud_versions(&mut usb, ble);
        assert_eq!(usb.dongle.as_deref(), Some("1.6.0"));
        assert_eq!(usb.dongle_link, Some(0));
        assert_eq!(usb.earbud_left.as_deref(), Some("1.6.0"));
        assert_eq!(usb.earbud_right.as_deref(), Some("1.6.0"));
        assert_eq!((usb.battery_left, usb.battery_right), (Some(98), Some(99)));
    }
}
