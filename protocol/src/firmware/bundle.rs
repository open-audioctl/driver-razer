//! Firmware bundle acquisition and image validation.

use std::sync::atomic::AtomicBool;

use open_audioctl_airoha::{AirohaImageInfo, verify_airoha_fota_image};
use open_audioctl_transport::{HttpClient, HttpRequest};

use super::case::{CASE_MAX_IMAGE_LEN, CASE_MIN_IMAGE_LEN};
use super::cloud::{RAZER_SFX_SHORT_URL, fetch_razer_cloud_info, resolve_redirect_location};
use super::sfx::{
    RazerFirmwareBundle, SFX_MARKER, extract_mobile_zip_earbuds, extract_sfx_bundle,
    parse_local_razer_package,
};
use super::{
    RazerFirmwareError, RazerFirmwarePhase, RazerFirmwareProgress, RazerFirmwareProgressFn,
    RazerFirmwareTransports, RazerFlashTarget,
};

const MAX_FIRMWARE_DOWNLOAD_BYTES: u64 = 64 * 1024 * 1024;

/// Validate an Airoha FOTA image header, SHA-256 checksum, and expected TLV `0x0021` image type.
///
/// # Errors
///
/// Returns [`RazerFirmwareError::Verification`] if the checksum or image type does not match.
pub fn validate_airoha_image(
    image: &[u8],
    expected_type: &str,
) -> Result<AirohaImageInfo, RazerFirmwareError> {
    let info = verify_airoha_fota_image(image)?;
    if info.image_type.as_deref() != Some(expected_type) {
        return Err(RazerFirmwareError::Verification(format!(
            "unexpected airoha image type {:?}, expected {expected_type:?}",
            info.image_type
        )));
    }
    Ok(info)
}

/// Validate a charging case binary image, rejecting out-of-range sizes and Airoha FOTA images.
///
/// # Errors
///
/// Returns [`RazerFirmwareError::Verification`] if the size is invalid or the image is an Airoha FOTA image.
pub fn validate_case_image(image: &[u8]) -> Result<(), RazerFirmwareError> {
    if !(CASE_MIN_IMAGE_LEN..=CASE_MAX_IMAGE_LEN).contains(&image.len()) {
        return Err(RazerFirmwareError::Verification(format!(
            "invalid charging case image size: {} bytes",
            image.len()
        )));
    }
    if verify_airoha_fota_image(image).is_ok() {
        return Err(RazerFirmwareError::Verification(
            "selected an airoha earbuds/dongle image instead of charging case firmware".to_owned(),
        ));
    }
    Ok(())
}

/// Verify earbud battery levels meet [`MIN_EARBUD_BATTERY_PCT`] when reported.
/// Return `true` if `bytes` looks like a raw single-component `.bin` image rather than a
/// Razer SFX `.exe` or `.zip` archive.
#[must_use]
pub fn is_raw_single_bin(bytes: &[u8]) -> bool {
    !bytes.starts_with(b"PK\x03\x04") && !bytes.windows(SFX_MARKER.len()).any(|w| w == SFX_MARKER)
}

pub(super) fn require_image<'a>(
    img: Option<&'a [u8]>,
    label: &str,
) -> Result<&'a [u8], RazerFirmwareError> {
    img.ok_or_else(|| {
        RazerFirmwareError::Verification(format!("firmware bundle missing {label} image"))
    })
}

pub(super) async fn load_razer_bundle(
    transports: &dyn RazerFirmwareTransports,
    target: RazerFlashTarget,
    local_bytes: Option<&[u8]>,
    cancel: &AtomicBool,
    on_progress: &mut RazerFirmwareProgressFn<'_>,
) -> Result<RazerFirmwareBundle, RazerFirmwareError> {
    if let Some(bytes) = local_bytes {
        on_progress(RazerFirmwareProgress {
            component: None,
            phase: RazerFirmwarePhase::Verifying,
            percent: 3,
            stage_index: 1,
            stage_total: 1,
            done: None,
            total: None,
        });
        return parse_local_razer_package(bytes, target);
    }

    on_progress(RazerFirmwareProgress {
        component: None,
        phase: RazerFirmwarePhase::Downloading,
        percent: 2,
        stage_index: 1,
        stage_total: 1,
        done: None,
        total: None,
    });

    let http = transports.http();
    if let Ok(sfx_url) = resolve_redirect_location(http, RAZER_SFX_SHORT_URL).await {
        let bytes = download_bundle(http, &sfx_url, cancel).await?;
        on_progress(RazerFirmwareProgress {
            component: None,
            phase: RazerFirmwarePhase::Verifying,
            percent: 15,
            stage_index: 1,
            stage_total: 1,
            done: None,
            total: None,
        });
        return extract_sfx_bundle(&bytes);
    }

    if target == RazerFlashTarget::Earbuds
        && let Some(zip_url) = fetch_razer_cloud_info(http).await.mobile_zip_url
    {
        let bytes = download_bundle(http, &zip_url, cancel).await?;
        return Ok(RazerFirmwareBundle {
            earbuds_image: Some(extract_mobile_zip_earbuds(&bytes)?),
            ..RazerFirmwareBundle::default()
        });
    }

    Err(RazerFirmwareError::Network(
        "failed to resolve razer firmware download url".to_owned(),
    ))
}

async fn download_bundle(
    http: &dyn HttpClient,
    url: &str,
    cancel: &AtomicBool,
) -> Result<Vec<u8>, RazerFirmwareError> {
    let mut req = HttpRequest::get(url);
    req.max_bytes = Some(MAX_FIRMWARE_DOWNLOAD_BYTES);
    let resp = http.send(&req, Some(cancel), None).await?;
    if !(200..300).contains(&resp.status) {
        return Err(RazerFirmwareError::Network(format!(
            "firmware download failed with http {}",
            resp.status
        )));
    }
    Ok(resp.body)
}

#[cfg(test)]
mod tests {
    use open_audioctl_airoha::HEADER_SIZE;
    use sha2::{Digest, Sha256};

    use super::*;
    use crate::firmware::{EXPECTED_DONGLE_IMAGE_TYPE, EXPECTED_EARBUDS_IMAGE_TYPE};

    fn synthetic_airoha_image(image_type: &str) -> Vec<u8> {
        let mut img = vec![0xFFu8; 0x1100];
        let t_bytes = image_type.as_bytes();
        img[HEADER_SIZE..HEADER_SIZE + 2].copy_from_slice(&0x0021u16.to_le_bytes());
        img[HEADER_SIZE + 2..HEADER_SIZE + 4]
            .copy_from_slice(&u16::try_from(t_bytes.len()).expect("len").to_le_bytes());
        let end = HEADER_SIZE + 4 + t_bytes.len();
        img[HEADER_SIZE + 4..end].copy_from_slice(t_bytes);
        img[end..end + 4].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
        let digest = Sha256::digest(&img[HEADER_SIZE..]);
        img[0..32].copy_from_slice(&digest);
        img
    }

    #[test]
    fn rejects_mismatched_airoha_image_types_and_case_confusion() {
        let buds = synthetic_airoha_image("earbuds_ref_design");
        let dongle = synthetic_airoha_image("dongle_ref_design");
        assert!(validate_airoha_image(&buds, EXPECTED_EARBUDS_IMAGE_TYPE).is_ok());
        assert!(validate_airoha_image(&dongle, EXPECTED_EARBUDS_IMAGE_TYPE).is_err());
        assert!(validate_airoha_image(&dongle, EXPECTED_DONGLE_IMAGE_TYPE).is_ok());
        assert!(validate_airoha_image(&buds, EXPECTED_DONGLE_IMAGE_TYPE).is_err());
        assert!(validate_case_image(&buds).is_err());
        assert!(validate_case_image(&[0x68u8; 64]).is_ok());
    }
}
