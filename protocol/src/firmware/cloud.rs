//! Razer cloud firmware metadata fetchers, version comparison, and target planning
//! implemented strictly over [`HttpClient`].

use std::cmp::Ordering;

use open_audioctl_transport::{HttpClient, HttpRequest};
use serde::Deserialize;

use crate::firmware::{
    RazerComponentKind, RazerComponentStatus, RazerFirmwareError, RazerFlashTarget, RazerUpdateInfo,
};
use crate::protocol::{RazerFirmwareVersions, normalize_razer_version};

/// Razer Android audio-app device manifest JSON URL for Hammerhead V3 `HyperSpeed`.
pub const RAZER_DEVICE_JSON_URL: &str =
    "https://audioapp-assets.razerzone.com/Audio/android/prod/devices/hammerhead_tws_t2v3.json";

/// Razer CFU firmware catalog JSON URL.
pub const RAZER_CFU_JSON_URL: &str =
    "https://audioapp-assets.razerzone.com/Audio/Common/Features/CFU/JSON/cfu_firmware.json";

/// Razer short redirect URL pointing to the official Windows CFU SFX `.exe` bundle.
pub const RAZER_SFX_SHORT_URL: &str = "https://rzr.to/5gg1jn";

const RAZER_CFU_DEVICE_ID: u64 = 9_000_300;
const MAX_JSON_BYTES: u64 = 2 * 1024 * 1024;

/// Whether a hardware component is reachable for flashing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FlashAccess {
    /// Component is connected and flashable.
    Available,
    /// Component is absent or unreachable.
    #[default]
    Blocked,
}

/// Live hardware probe snapshot assembled before merging with cloud release data.
#[derive(Debug, Clone, Default)]
pub struct LiveHardwareProbe {
    /// Live dongle + earbud firmware versions, link mask, and battery.
    pub versions: RazerFirmwareVersions,
    /// Live charging case firmware version (3 components) when plugged in over USB.
    pub case_version: Option<String>,
    /// Whether the USB 2.4 GHz dongle is reachable for flashing.
    pub dongle: FlashAccess,
    /// Whether the earbuds are reachable for flashing (dongle or Bluetooth).
    pub earbuds: FlashAccess,
    /// Whether the charging case is reachable for flashing over USB.
    pub case: FlashAccess,
}

/// Aggregated cloud release information from mobile manifest, CFU JSON, and SFX redirect.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RazerCloudInfo {
    /// Highest advertised firmware version normalized to 3 components (`a.b.c`).
    pub latest_version: Option<String>,
    /// Resolved Windows CFU SFX `.exe` download URL.
    pub sfx_url: Option<String>,
    /// Resolved mobile OTA `.zip` URL (earbuds only).
    pub mobile_zip_url: Option<String>,
    /// Resolved CFU update URL.
    pub cfu_url: Option<String>,
    /// Optional release notes text.
    pub release_notes: Option<String>,
    /// Non-fatal errors encountered while querying individual cloud endpoints.
    pub errors: Vec<String>,
}

#[derive(Deserialize)]
struct DeviceManifestRoot {
    firmware: Option<DeviceFirmwareSection>,
}

#[derive(Deserialize)]
struct DeviceFirmwareSection {
    manifest_url: Option<String>,
}

#[derive(Deserialize)]
struct MobileFirmwareManifest {
    #[serde(alias = "firmwareVersion")]
    firmware_version: Option<String>,
    url: Option<String>,
    changes: Option<String>,
}

#[derive(Deserialize)]
struct CfuFirmwareRoot {
    #[serde(default)]
    cfu_devices: Vec<CfuDeviceEntry>,
}

#[derive(Deserialize)]
struct CfuDeviceEntry {
    device_id: u64,
    cfu_version: Option<String>,
    update_url: Option<String>,
}

/// Compare two dotted numeric version strings component-by-component.
#[must_use]
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    let parse = |s: &str| -> Vec<u32> {
        s.trim()
            .trim_start_matches(['v', 'V'])
            .split('.')
            .map(|part| {
                let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
                digits.parse::<u32>().unwrap_or(0)
            })
            .collect()
    };
    let va = parse(a);
    let vb = parse(b);
    let max_len = va.len().max(vb.len());
    for i in 0..max_len {
        let ca = va.get(i).copied().unwrap_or(0);
        let cb = vb.get(i).copied().unwrap_or(0);
        match ca.cmp(&cb) {
            Ordering::Equal => {}
            ord => return ord,
        }
    }
    Ordering::Equal
}

/// Return `true` when `candidate` is strictly newer than `current`.
#[must_use]
pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    compare_versions(candidate, current) == Ordering::Greater
}

/// Parse the firmware version from a Razer `rzr.to` SFX redirect filename and normalize it to
/// **three components** (e.g. `..._v1.6.0_r1.exe` -> `"1.6.0"`, `..._V2.10.3.4_r2.exe` -> `"2.10.3"`).
#[must_use]
pub fn parse_sfx_redirect_version(url: &str) -> Option<String> {
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    let filename = without_query.rsplit('/').next().unwrap_or(without_query);
    let bytes = filename.as_bytes();
    for idx in 0..bytes.len().saturating_sub(2) {
        if bytes[idx] == b'_'
            && bytes[idx + 1].eq_ignore_ascii_case(&b'v')
            && bytes[idx + 2].is_ascii_digit()
        {
            let ver: String = filename[idx + 2..]
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect();
            let trimmed = ver.trim_end_matches('.');
            if !trimmed.is_empty() && trimmed.contains('.') {
                return normalize_razer_version(trimmed);
            }
        }
    }
    None
}

/// Resolve a `3xx` `Location` header from `url` via an HTTP `HEAD` request with redirects disabled.
///
/// # Errors
///
/// Returns [`RazerFirmwareError::Network`] if the HTTP request fails or lacks a redirect `Location`.
pub async fn resolve_redirect_location(
    http: &dyn HttpClient,
    url: &str,
) -> Result<String, RazerFirmwareError> {
    let req = HttpRequest::head_no_redirect(url);
    let resp = http.get(&req).await?;
    if !(300..400).contains(&resp.status) {
        return Err(RazerFirmwareError::Network(format!(
            "expected redirect status for sfx url, got http {}",
            resp.status
        )));
    }
    let loc = resp
        .header("location")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            RazerFirmwareError::Network("redirect response missing location header".to_owned())
        })?;
    Ok(loc.to_owned())
}

/// Query Razer mobile OTA manifest, CFU catalog, and SFX redirect via [`HttpClient`].
pub async fn fetch_razer_cloud_info(http: &dyn HttpClient) -> RazerCloudInfo {
    let mut info = RazerCloudInfo::default();
    let non_empty = |opt: Option<String>| opt.filter(|s| !s.trim().is_empty());

    match fetch_mobile_manifest(http).await {
        Ok(Some(m)) => {
            if let Some(ver) = non_empty(m.firmware_version) {
                update_max_version(&mut info.latest_version, &ver);
            }
            info.mobile_zip_url = non_empty(m.url);
            info.release_notes = non_empty(m.changes);
        }
        Ok(None) => {}
        Err(e) => info.errors.push(format!("mobile ota: {e}")),
    }

    match fetch_cfu_manifest(http).await {
        Ok(Some(entry)) => {
            if let Some(ver) = non_empty(entry.cfu_version) {
                update_max_version(&mut info.latest_version, &ver);
            }
            info.cfu_url = non_empty(entry.update_url);
        }
        Ok(None) => {}
        Err(e) => info.errors.push(format!("cfu json: {e}")),
    }

    match resolve_redirect_location(http, RAZER_SFX_SHORT_URL).await {
        Ok(loc) => {
            if let Some(ver) = parse_sfx_redirect_version(&loc) {
                update_max_version(&mut info.latest_version, &ver);
            }
            info.sfx_url = Some(loc);
        }
        Err(e) => info.errors.push(format!("sfx redirect: {e}")),
    }

    info
}

async fn fetch_json<T: serde::de::DeserializeOwned>(
    http: &dyn HttpClient,
    url: &str,
    label: &str,
) -> Result<T, RazerFirmwareError> {
    let mut req = HttpRequest::get(url);
    req.max_bytes = Some(MAX_JSON_BYTES);
    let resp = http.get(&req).await?;
    if !(200..300).contains(&resp.status) {
        return Err(RazerFirmwareError::Network(format!(
            "{label} http {}",
            resp.status
        )));
    }
    serde_json::from_slice(&resp.body)
        .map_err(|e| RazerFirmwareError::Protocol(format!("{label} json parse: {e}")))
}

async fn fetch_mobile_manifest(
    http: &dyn HttpClient,
) -> Result<Option<MobileFirmwareManifest>, RazerFirmwareError> {
    let root: DeviceManifestRoot = fetch_json(http, RAZER_DEVICE_JSON_URL, "device json").await?;
    let Some(url) = root
        .firmware
        .and_then(|f| f.manifest_url)
        .filter(|u| !u.trim().is_empty())
    else {
        return Ok(None);
    };
    Ok(Some(fetch_json(http, &url, "manifest").await?))
}

async fn fetch_cfu_manifest(
    http: &dyn HttpClient,
) -> Result<Option<CfuDeviceEntry>, RazerFirmwareError> {
    let root: CfuFirmwareRoot = fetch_json(http, RAZER_CFU_JSON_URL, "cfu json").await?;
    Ok(root
        .cfu_devices
        .into_iter()
        .find(|d| d.device_id == RAZER_CFU_DEVICE_ID))
}

fn update_max_version(slot: &mut Option<String>, candidate: &str) {
    let Some(norm) = normalize_razer_version(candidate) else {
        return;
    };
    if slot
        .as_deref()
        .is_none_or(|cur| compare_versions(&norm, cur) == Ordering::Greater)
    {
        *slot = Some(norm);
    }
}

fn build_component(
    component: RazerComponentKind,
    current_version: Option<String>,
    latest_version: Option<&str>,
    access: FlashAccess,
) -> RazerComponentStatus {
    let current = current_version.and_then(|v| normalize_razer_version(&v));
    let update_available = current
        .as_deref()
        .zip(latest_version)
        .is_some_and(|(c, l)| is_newer_version(c, l));
    RazerComponentStatus {
        component,
        current_version: current,
        latest_version: latest_version.map(str::to_owned),
        update_available,
        can_flash: access == FlashAccess::Available,
    }
}

/// Build an OS-agnostic, unlocalized [`RazerUpdateInfo`] summary from live probe and cloud data.
///
/// Unknown earbud versions are never marked up to date, and charging-case updates are exposed
/// strictly as an explicit [`RazerFlashTarget::ChargingCase`] option (never bundled into `Auto`).
#[must_use]
pub fn build_update_info(probe: LiveHardwareProbe, cloud: RazerCloudInfo) -> RazerUpdateInfo {
    let latest_ref = cloud.latest_version.as_deref();
    let left_known = probe.versions.earbud_left.is_some();
    let right_known = probe.versions.earbud_right.is_some();
    let access_if_known = |known: bool| {
        if known {
            probe.earbuds
        } else {
            FlashAccess::Blocked
        }
    };

    let components = vec![
        build_component(
            RazerComponentKind::EarbudLeft,
            probe.versions.earbud_left,
            latest_ref,
            access_if_known(left_known),
        ),
        build_component(
            RazerComponentKind::EarbudRight,
            probe.versions.earbud_right,
            latest_ref,
            access_if_known(right_known),
        ),
        build_component(
            RazerComponentKind::Dongle,
            probe.versions.dongle,
            latest_ref,
            probe.dongle,
        ),
        build_component(
            RazerComponentKind::ChargingCase,
            probe.case_version,
            latest_ref,
            probe.case,
        ),
    ];

    let earbuds_ready = access_if_known(left_known && right_known);
    let targets = plan_flash_targets(&components, earbuds_ready, probe.dongle, probe.case);
    let update_available = components.iter().any(|c| c.update_available);
    let any_unknown_version = components.iter().any(|c| c.current_version.is_none());
    let check_error = (cloud.latest_version.is_none() && !cloud.errors.is_empty())
        .then(|| cloud.errors.join("; "));

    RazerUpdateInfo {
        update_available,
        any_unknown_version,
        components,
        latest_version: cloud.latest_version,
        release_notes: cloud.release_notes,
        download_url: cloud.sfx_url.or(cloud.cfu_url).or(cloud.mobile_zip_url),
        targets,
        check_error,
        case_connected: probe.case == FlashAccess::Available,
        dongle_connected: probe.dongle == FlashAccess::Available,
    }
}

fn plan_flash_targets(
    components: &[RazerComponentStatus],
    earbuds_access: FlashAccess,
    dongle_access: FlashAccess,
    case_access: FlashAccess,
) -> Vec<RazerFlashTarget> {
    let needs = |kind: RazerComponentKind| {
        components
            .iter()
            .any(|c| c.component == kind && c.update_available && c.can_flash)
    };
    let earbuds_need =
        needs(RazerComponentKind::EarbudLeft) || needs(RazerComponentKind::EarbudRight);
    let dongle_need = needs(RazerComponentKind::Dongle);
    let case_need = needs(RazerComponentKind::ChargingCase);

    if earbuds_need || dongle_need || case_need {
        let mut out = Vec::new();
        if earbuds_need && dongle_need {
            out.push(RazerFlashTarget::Auto);
        } else if earbuds_need {
            out.push(RazerFlashTarget::Earbuds);
        } else if dongle_need {
            out.push(RazerFlashTarget::Dongle);
        }
        if case_need {
            out.push(RazerFlashTarget::ChargingCase);
        }
        return out;
    }

    let mut out = Vec::new();
    if earbuds_access == FlashAccess::Available && dongle_access == FlashAccess::Available {
        out.push(RazerFlashTarget::Auto);
    }
    if earbuds_access == FlashAccess::Available {
        out.push(RazerFlashTarget::Earbuds);
    }
    if dongle_access == FlashAccess::Available {
        out.push(RazerFlashTarget::Dongle);
    }
    if case_access == FlashAccess::Available {
        out.push(RazerFlashTarget::ChargingCase);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_narrow_to_only_outdated_connected_components() {
        let probe = LiveHardwareProbe {
            versions: RazerFirmwareVersions {
                earbud_left: Some("1.6.0".to_owned()),
                earbud_right: Some("1.6.0".to_owned()),
                dongle: Some("1.6.0".to_owned()),
                dongle_link: Some(3),
                battery_left: Some(80),
                battery_right: Some(85),
            },
            case_version: Some("1.2.21".to_owned()),
            dongle: FlashAccess::Available,
            earbuds: FlashAccess::Available,
            case: FlashAccess::Available,
        };
        let cloud = RazerCloudInfo {
            latest_version: Some("1.6.0".to_owned()),
            ..RazerCloudInfo::default()
        };
        let info = build_update_info(probe, cloud);
        assert_eq!(info.targets, vec![RazerFlashTarget::ChargingCase]);
    }

    #[test]
    fn unknown_earbud_version_is_never_reported_as_up_to_date() {
        let probe = LiveHardwareProbe {
            versions: RazerFirmwareVersions {
                earbud_left: Some("1.6.0".to_owned()),
                earbud_right: None,
                dongle: Some("1.6.0".to_owned()),
                dongle_link: Some(1),
                battery_left: Some(80),
                battery_right: None,
            },
            case_version: Some("1.6.0".to_owned()),
            dongle: FlashAccess::Available,
            earbuds: FlashAccess::Available,
            case: FlashAccess::Available,
        };
        let cloud = RazerCloudInfo {
            latest_version: Some("1.6.0".to_owned()),
            ..RazerCloudInfo::default()
        };
        let info = build_update_info(probe, cloud);
        assert!(!info.update_available);
        assert!(info.any_unknown_version);
        let right = info
            .components
            .iter()
            .find(|c| c.component == RazerComponentKind::EarbudRight)
            .expect("right");
        assert!(!right.can_flash);
        assert!(right.current_version.is_none());
    }

    #[test]
    fn parses_rzr_to_redirect_sfx_filename_versions_in_three_components() {
        assert_eq!(
            parse_sfx_redirect_version(
                "https://dl.razerzone.com/RazerHammerheadV3HyperSpeed_0A610A63_FirmwareUpdater_v1.6.0_r1.exe"
            )
            .as_deref(),
            Some("1.6.0")
        );
        assert_eq!(
            parse_sfx_redirect_version("https://example.com/Updater_V2.10.3.4_r2.exe?token=abc")
                .as_deref(),
            Some("2.10.3")
        );
        assert_eq!(
            parse_sfx_redirect_version("https://example.com/no_version.exe"),
            None
        );
    }

    #[test]
    fn numeric_version_comparison_handles_multi_digit_segments() {
        assert!(is_newer_version("1.4.6", "1.6.0"));
        assert!(is_newer_version("1.6.0", "1.10.0"));
        assert!(!is_newer_version("1.6.0", "1.6.0"));
        assert!(!is_newer_version("1.6.0", "1.4.6"));
    }
}
