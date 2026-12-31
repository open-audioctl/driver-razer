//! Pure-Rust parser for Razer Windows CFU SFX `.exe` bundles, `.NET` `ResourceReader` v2
//! (`CFU.resources`) payloads, and mobile OTA `.zip` packages.

use std::collections::HashMap;
use std::io::{Cursor, Read};

use open_audioctl_airoha::verify_airoha_fota_image;
use zip::ZipArchive;

use crate::firmware::{RazerFirmwareError, RazerFlashTarget};
use crate::protocol::normalize_razer_version;

/// ASCII marker embedded in Razer Customer Firmware Updater SFX executables.
pub const SFX_MARKER: &[u8] = b"Razer Customer Firmware Updater";

const DOTNET_RESOURCE_MAGIC: u32 = 0xBEEF_CACE;
const MAX_RESOURCE_COUNT: usize = 1_000_000;
const MAX_TYPE_COUNT: usize = 10_000;
const MAX_RESOURCE_BYTES: usize = 64 * 1024 * 1024;
const INITIAL_SECTOR_CAP: usize = 64 * 1024;

/// Extracted Razer Hammerhead V3 firmware images and normalized 3-component versions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RazerFirmwareBundle {
    /// USB dongle firmware version (3 components).
    pub dongle_version: Option<String>,
    /// Earbuds firmware version (3 components).
    pub earbuds_version: Option<String>,
    /// Charging case firmware version (3 components).
    pub charging_case_version: Option<String>,
    /// Raw Airoha FOTA image bytes for the USB dongle.
    pub dongle_image: Option<Vec<u8>>,
    /// Raw Airoha FOTA image bytes for the earbuds.
    pub earbuds_image: Option<Vec<u8>>,
    /// Raw firmware image bytes for the charging case.
    pub charging_case_image: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ResourceValue {
    String(String),
    Int64(i64),
    Bytes(Vec<u8>),
    Other,
}

/// Extract firmware images and versions from a Razer Windows CFU SFX `.exe`.
///
/// # Errors
///
/// Returns [`RazerFirmwareError::Verification`] if the SFX marker, embedded ZIP bounds,
/// or inner `CFU.resources` / `FW/*.bin` entries are missing or malformed.
pub fn extract_sfx_bundle(exe_bytes: &[u8]) -> Result<RazerFirmwareBundle, RazerFirmwareError> {
    let marker_pos = exe_bytes
        .windows(SFX_MARKER.len())
        .position(|w| w == SFX_MARKER)
        .ok_or_else(|| {
            RazerFirmwareError::Verification(
                "razer customer firmware updater marker not found".to_owned(),
            )
        })?;

    let mut pos = marker_pos + SFX_MARKER.len();
    let name_size = usize::try_from(read_u32_le(exe_bytes, &mut pos)?).map_err(|_| {
        RazerFirmwareError::Verification("invalid embedded filename size in sfx".to_owned())
    })?;
    pos = pos
        .checked_add(name_size)
        .filter(|&end| end <= exe_bytes.len())
        .ok_or_else(|| {
            RazerFirmwareError::Verification("sfx filename exceeds archive bounds".to_owned())
        })?;

    let zip_len_u64 = read_u64_le(exe_bytes, &mut pos)?;
    let zip_len = usize::try_from(zip_len_u64).map_err(|_| {
        RazerFirmwareError::Verification("invalid embedded zip size in sfx".to_owned())
    })?;
    let zip_end = pos
        .checked_add(zip_len)
        .filter(|&end| end <= exe_bytes.len())
        .ok_or_else(|| {
            RazerFirmwareError::Verification(format!(
                "embedded sfx zip truncated (offset={pos}, len={zip_len}, total={})",
                exe_bytes.len()
            ))
        })?;

    extract_zip_bundle(&exe_bytes[pos..zip_end])
}

/// Extract firmware images and versions from a Razer CFU ZIP archive containing
/// `CFU.resources` and/or `FW/{dongle,earbuds,chargingcase}.bin`.
///
/// Prefers `CFU.resources` when present over bundled `FW/*.bin`.
///
/// # Errors
///
/// Returns [`RazerFirmwareError::Verification`] if the ZIP is invalid or contains no firmware images.
pub fn extract_zip_bundle(zip_bytes: &[u8]) -> Result<RazerFirmwareBundle, RazerFirmwareError> {
    let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).map_err(|e| {
        RazerFirmwareError::Verification(format!("failed to open zip archive: {e}"))
    })?;

    let mut bundle = RazerFirmwareBundle::default();

    if let Some(res_bytes) = read_zip_entry_ci(&mut archive, &["cfu.resources"])? {
        let resources = parse_dotnet_resources(&res_bytes)?;
        bundle.dongle_version =
            get_string(&resources, "Dongle FW Version").and_then(|v| normalize_razer_version(&v));
        bundle.earbuds_version =
            get_string(&resources, "Earbuds FW Version").and_then(|v| normalize_razer_version(&v));
        bundle.charging_case_version = get_string(&resources, "Charging Case FW Version")
            .and_then(|v| normalize_razer_version(&v));
        bundle.dongle_image = reassemble_sectors(&resources, "DongleFW_Size", "DongleFW_Sector_")?;
        bundle.earbuds_image =
            reassemble_sectors(&resources, "EarbudsFW_Size", "EarbudsFW_Sector_")?;
        bundle.charging_case_image =
            reassemble_sectors(&resources, "ChargingCaseFW_Size", "ChargingCaseFW_Sector_")?;
    }

    if bundle.dongle_image.is_none() {
        bundle.dongle_image = read_zip_entry_ci(&mut archive, &["fw/dongle.bin"])?;
    }
    if bundle.earbuds_image.is_none() {
        bundle.earbuds_image = read_zip_entry_ci(&mut archive, &["fw/earbuds.bin"])?;
    }
    if bundle.charging_case_image.is_none() {
        bundle.charging_case_image = read_zip_entry_ci(&mut archive, &["fw/chargingcase.bin"])?;
    }

    if bundle.dongle_image.is_none()
        && bundle.earbuds_image.is_none()
        && bundle.charging_case_image.is_none()
    {
        return Err(RazerFirmwareError::Verification(
            "no firmware images found in razer archive".to_owned(),
        ));
    }

    Ok(bundle)
}

/// Extract the earbuds Airoha FOTA image from a Razer mobile OTA `.zip` package
/// (`firmware.bin`, `firmware_EN.bin`, or `firmware.dfu`).
///
/// # Errors
///
/// Returns [`RazerFirmwareError::Verification`] if the ZIP is invalid or no earbud image is found.
pub fn extract_mobile_zip_earbuds(zip_bytes: &[u8]) -> Result<Vec<u8>, RazerFirmwareError> {
    let mut archive = ZipArchive::new(Cursor::new(zip_bytes))
        .map_err(|e| RazerFirmwareError::Verification(format!("failed to open ota zip: {e}")))?;

    let preferred = ["firmware.bin", "firmware_en.bin", "firmware.dfu"];
    for target in preferred {
        for idx in 0..archive.len() {
            let file = archive.by_index(idx).map_err(|e| {
                RazerFirmwareError::Verification(format!("zip entry #{idx} read error: {e}"))
            })?;
            if file.is_dir() {
                continue;
            }
            let base = file
                .name()
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(file.name())
                .to_owned();
            if base.eq_ignore_ascii_case(target) {
                return read_bounded_zip_entry(file, &base, MAX_RESOURCE_BYTES);
            }
        }
    }

    Err(RazerFirmwareError::Verification(
        "mobile ota zip missing firmware.bin / firmware_EN.bin / firmware.dfu".to_owned(),
    ))
}

/// Auto-detect a local Razer firmware file (`.exe` SFX, `.zip` CFU/OTA, or raw `.bin`)
/// and return a [`RazerFirmwareBundle`].
///
/// # Errors
///
/// Returns [`RazerFirmwareError`] if the package format is invalid or incompatible with `target`.
pub fn parse_local_razer_package(
    bytes: &[u8],
    target: RazerFlashTarget,
) -> Result<RazerFirmwareBundle, RazerFirmwareError> {
    if bytes.windows(SFX_MARKER.len()).any(|w| w == SFX_MARKER) {
        return extract_sfx_bundle(bytes);
    }
    if bytes.starts_with(b"PK\x03\x04") {
        if let Ok(bundle) = extract_zip_bundle(bytes) {
            return Ok(bundle);
        }
        return Ok(RazerFirmwareBundle {
            earbuds_image: Some(extract_mobile_zip_earbuds(bytes)?),
            ..RazerFirmwareBundle::default()
        });
    }
    let mut bundle = RazerFirmwareBundle::default();
    match target {
        RazerFlashTarget::ChargingCase => bundle.charging_case_image = Some(bytes.to_vec()),
        RazerFlashTarget::Dongle => bundle.dongle_image = Some(bytes.to_vec()),
        RazerFlashTarget::Earbuds => bundle.earbuds_image = Some(bytes.to_vec()),
        RazerFlashTarget::Auto => {
            let info = verify_airoha_fota_image(bytes).map_err(RazerFirmwareError::from)?;
            match info.image_type.as_deref() {
                Some("earbuds_ref_design") => bundle.earbuds_image = Some(bytes.to_vec()),
                Some("dongle_ref_design") => bundle.dongle_image = Some(bytes.to_vec()),
                other => {
                    return Err(RazerFirmwareError::InvalidArgs(format!(
                        "single raw image ({other:?}) requires an explicit target or .exe/.zip bundle"
                    )));
                }
            }
        }
    }
    Ok(bundle)
}

fn read_bounded_zip_entry(
    file: impl Read,
    name: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, RazerFirmwareError> {
    let limit = u64::try_from(max_bytes)
        .unwrap_or(u64::MAX - 1)
        .saturating_add(1);
    let mut out = Vec::new();
    file.take(limit)
        .read_to_end(&mut out)
        .map_err(|e| RazerFirmwareError::Verification(format!("failed to extract {name}: {e}")))?;
    if out.len() > max_bytes {
        return Err(RazerFirmwareError::Verification(format!(
            "zip entry {name} exceeds maximum allowed size ({max_bytes} bytes)"
        )));
    }
    Ok(out)
}

fn read_zip_entry_ci(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    candidates: &[&str],
) -> Result<Option<Vec<u8>>, RazerFirmwareError> {
    for idx in 0..archive.len() {
        let file = archive.by_index(idx).map_err(|e| {
            RazerFirmwareError::Verification(format!("zip entry #{idx} read error: {e}"))
        })?;
        if file.is_dir() {
            continue;
        }
        let entry_name = file.name().to_owned();
        let normalized = entry_name.replace('\\', "/").to_ascii_lowercase();
        let trimmed = normalized.trim_start_matches("./");
        if candidates.contains(&trimmed) {
            return Ok(Some(read_bounded_zip_entry(
                file,
                &entry_name,
                MAX_RESOURCE_BYTES,
            )?));
        }
    }
    Ok(None)
}

struct DotnetHeader {
    name_offsets: Vec<usize>,
    name_section_offset: usize,
    data_section_offset: usize,
}

fn checked_advance(
    pos: usize,
    delta: usize,
    limit: usize,
    ctx: &str,
) -> Result<usize, RazerFirmwareError> {
    pos.checked_add(delta)
        .filter(|&end| end <= limit)
        .ok_or_else(|| {
            RazerFirmwareError::Verification(format!("truncated cfu.resources at {ctx}"))
        })
}

fn u32_to_usize(v: u32, label: &str) -> Result<usize, RazerFirmwareError> {
    usize::try_from(v)
        .map_err(|_| RazerFirmwareError::Verification(format!("invalid {label}: {v}")))
}

fn parse_dotnet_header(data: &[u8]) -> Result<DotnetHeader, RazerFirmwareError> {
    let mut pos = 0usize;
    let magic = read_u32_le(data, &mut pos)?;
    if magic != DOTNET_RESOURCE_MAGIC {
        return Err(RazerFirmwareError::Verification(format!(
            "invalid cfu.resources magic: 0x{magic:08x}"
        )));
    }
    let _res_mgr_ver = read_u32_le(data, &mut pos)?;
    let hdr_size = u32_to_usize(read_u32_le(data, &mut pos)?, "hdr_size")?;
    pos = checked_advance(pos, hdr_size, data.len(), "header")?;

    let version = read_u32_le(data, &mut pos)?;
    if version != 2 {
        return Err(RazerFirmwareError::Verification(format!(
            "unsupported resourcereader version {version}, expected 2"
        )));
    }
    let num_resources = u32_to_usize(read_u32_le(data, &mut pos)?, "num_resources")?;
    let num_types = u32_to_usize(read_u32_le(data, &mut pos)?, "num_types")?;
    if num_resources > MAX_RESOURCE_COUNT || num_types > MAX_TYPE_COUNT {
        return Err(RazerFirmwareError::Verification(
            "cfu.resources table exceeds safety bounds".to_owned(),
        ));
    }

    for _ in 0..num_types {
        let len = read_7bit_usize(data, &mut pos)?;
        pos = checked_advance(pos, len, data.len(), "type_table")?;
    }

    let pad = (8 - (pos % 8)) % 8;
    pos = checked_advance(pos, pad, data.len(), "padding")?;
    let hashes_bytes = num_resources
        .checked_mul(4)
        .ok_or_else(|| RazerFirmwareError::Verification("hash table size overflow".to_owned()))?;
    pos = checked_advance(pos, hashes_bytes, data.len(), "hashes")?;

    let mut name_offsets = Vec::with_capacity(num_resources);
    for _ in 0..num_resources {
        name_offsets.push(u32_to_usize(read_u32_le(data, &mut pos)?, "name_offset")?);
    }
    let data_section_offset = u32_to_usize(read_u32_le(data, &mut pos)?, "data_section_offset")?;
    Ok(DotnetHeader {
        name_offsets,
        name_section_offset: pos,
        data_section_offset,
    })
}

fn parse_dotnet_resources(
    data: &[u8],
) -> Result<HashMap<String, ResourceValue>, RazerFirmwareError> {
    let hdr = parse_dotnet_header(data)?;
    let mut map = HashMap::with_capacity(hdr.name_offsets.len());
    for name_off in hdr.name_offsets {
        let mut np = checked_advance(hdr.name_section_offset, name_off, data.len(), "name_off")?;
        let name_byte_len = read_7bit_usize(data, &mut np)?;
        let name_end = checked_advance(np, name_byte_len, data.len(), "name")?;
        let name = decode_utf16_le(&data[np..name_end])?;
        np = name_end;

        let data_rel_i32 = read_i32_le(data, &mut np)?;
        let data_rel = usize::try_from(data_rel_i32).map_err(|_| {
            RazerFirmwareError::Verification(format!(
                "negative resource offset for {name:?}: {data_rel_i32}"
            ))
        })?;
        let mut dp = checked_advance(hdr.data_section_offset, data_rel, data.len(), &name)?;
        map.insert(name, parse_resource_value(data, &mut dp)?);
    }
    Ok(map)
}

fn parse_resource_value(data: &[u8], pos: &mut usize) -> Result<ResourceValue, RazerFirmwareError> {
    let type_code = read_7bit_usize(data, pos)?;
    match type_code {
        0x01 => {
            let len = read_7bit_usize(data, pos)?;
            let end = checked_advance(*pos, len, data.len(), "string")?;
            let text = std::str::from_utf8(&data[*pos..end])
                .map_err(|e| {
                    RazerFirmwareError::Verification(format!("invalid utf-8 resource: {e}"))
                })?
                .to_owned();
            *pos = end;
            Ok(ResourceValue::String(text))
        }
        0x08 => Ok(ResourceValue::Int64(i64::from(read_i32_le(data, pos)?))),
        0x09 => Ok(ResourceValue::Int64(i64::from(read_u32_le(data, pos)?))),
        0x0A => Ok(ResourceValue::Int64(read_i64_le(data, pos)?)),
        0x0B => {
            let raw = read_u64_le(data, pos)?;
            let val = i64::try_from(raw).map_err(|_| {
                RazerFirmwareError::Verification("uint64 overflow in cfu.resources".to_owned())
            })?;
            Ok(ResourceValue::Int64(val))
        }
        0x20 | 0x21 => {
            let len = u32_to_usize(read_u32_le(data, pos)?, "byte_array_len")?;
            let end = checked_advance(*pos, len, data.len(), "byte_array")?;
            let bytes = data[*pos..end].to_vec();
            *pos = end;
            Ok(ResourceValue::Bytes(bytes))
        }
        _ => Ok(ResourceValue::Other),
    }
}

fn get_string(map: &HashMap<String, ResourceValue>, key: &str) -> Option<String> {
    match map.get(key) {
        Some(ResourceValue::String(s)) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        _ => None,
    }
}

fn reassemble_sectors(
    map: &HashMap<String, ResourceValue>,
    size_key: &str,
    sector_prefix: &str,
) -> Result<Option<Vec<u8>>, RazerFirmwareError> {
    let Some(size_val) = map.get(size_key) else {
        return Ok(None);
    };
    let expected_size = match size_val {
        ResourceValue::Int64(v) if *v > 0 => usize::try_from(*v)
            .map_err(|_| RazerFirmwareError::Verification(format!("invalid {size_key}: {v}")))?,
        ResourceValue::String(s) => s
            .trim()
            .parse::<usize>()
            .map_err(|_| RazerFirmwareError::Verification(format!("invalid {size_key}: {s}")))?,
        _ => return Ok(None),
    };
    if expected_size == 0 {
        return Ok(None);
    }
    if expected_size > MAX_RESOURCE_BYTES {
        return Err(RazerFirmwareError::Verification(format!(
            "{size_key} ({expected_size} bytes) exceeds maximum allowed size ({MAX_RESOURCE_BYTES} bytes)"
        )));
    }

    let mut out = Vec::with_capacity(expected_size.min(INITIAL_SECTOR_CAP));
    let mut sector_idx = 0usize;
    while out.len() < expected_size {
        let key = format!("{sector_prefix}{sector_idx}");
        let Some(ResourceValue::Bytes(chunk)) = map.get(&key) else {
            return Err(RazerFirmwareError::Verification(format!(
                "missing sector {key} in cfu.resources (assembled {} of {expected_size} bytes)",
                out.len()
            )));
        };
        if chunk.is_empty() {
            return Err(RazerFirmwareError::Verification(format!(
                "empty sector {key} in cfu.resources"
            )));
        }
        let remaining = expected_size - out.len();
        let take = chunk.len().min(remaining);
        out.extend_from_slice(&chunk[..take]);
        sector_idx += 1;
    }
    Ok(Some(out))
}

fn decode_utf16_le(bytes: &[u8]) -> Result<String, RazerFirmwareError> {
    if !bytes.len().is_multiple_of(2) {
        return Err(RazerFirmwareError::Verification(
            "odd utf-16le name length in cfu.resources".to_owned(),
        ));
    }
    let units = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair));
    char::decode_utf16(units)
        .collect::<Result<String, _>>()
        .map_err(|e| RazerFirmwareError::Verification(format!("invalid utf-16le string: {e}")))
}

fn read_7bit_usize(data: &[u8], pos: &mut usize) -> Result<usize, RazerFirmwareError> {
    let mut value = 0usize;
    let mut shift = 0u32;
    loop {
        let &byte = data.get(*pos).ok_or_else(|| {
            RazerFirmwareError::Verification("truncated 7-bit integer".to_owned())
        })?;
        *pos += 1;
        if shift >= usize::BITS {
            return Err(RazerFirmwareError::Verification(
                "7-bit integer overflow in cfu.resources".to_owned(),
            ));
        }
        value |= usize::from(byte & 0x7F) << shift;
        if (byte & 0x80) == 0 {
            return Ok(value);
        }
        shift += 7;
    }
}

fn read_u32_le(data: &[u8], pos: &mut usize) -> Result<u32, RazerFirmwareError> {
    let slice = data
        .get(*pos..*pos + 4)
        .ok_or_else(|| RazerFirmwareError::Verification("unexpected eof reading u32".to_owned()))?;
    *pos += 4;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_i32_le(data: &[u8], pos: &mut usize) -> Result<i32, RazerFirmwareError> {
    let slice = data
        .get(*pos..*pos + 4)
        .ok_or_else(|| RazerFirmwareError::Verification("unexpected eof reading i32".to_owned()))?;
    *pos += 4;
    Ok(i32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64_le(data: &[u8], pos: &mut usize) -> Result<u64, RazerFirmwareError> {
    let slice = data
        .get(*pos..*pos + 8)
        .ok_or_else(|| RazerFirmwareError::Verification("unexpected eof reading u64".to_owned()))?;
    *pos += 8;
    Ok(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn read_i64_le(data: &[u8], pos: &mut usize) -> Result<i64, RazerFirmwareError> {
    let slice = data
        .get(*pos..*pos + 8)
        .ok_or_else(|| RazerFirmwareError::Verification("unexpected eof reading i64".to_owned()))?;
    *pos += 8;
    Ok(i64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    use super::*;

    fn write_7bit(out: &mut Vec<u8>, mut v: usize) {
        loop {
            let mut b = u8::try_from(v & 0x7F).expect("7bit");
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }

    fn build_synthetic_dotnet_resources(entries: &[(&str, ResourceValue)]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&DOTNET_RESOURCE_MAGIC.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        let hdr = b"TestReaderHeader";
        out.extend_from_slice(&u32::try_from(hdr.len()).expect("hdr").to_le_bytes());
        out.extend_from_slice(hdr);
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&u32::try_from(entries.len()).expect("len").to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        let pad = (8 - (out.len() % 8)) % 8;
        out.resize(out.len() + pad, b'P');
        for _ in entries {
            out.extend_from_slice(&0u32.to_le_bytes());
        }

        let mut name_section = Vec::new();
        let mut data_section = Vec::new();
        let mut name_offsets = Vec::with_capacity(entries.len());
        for (name, val) in entries {
            name_offsets.push(u32::try_from(name_section.len()).expect("name_off"));
            let utf16: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
            write_7bit(&mut name_section, utf16.len());
            name_section.extend_from_slice(&utf16);
            let data_rel = i32::try_from(data_section.len()).expect("data_rel");
            name_section.extend_from_slice(&data_rel.to_le_bytes());
            match val {
                ResourceValue::String(s) => {
                    write_7bit(&mut data_section, 0x01);
                    write_7bit(&mut data_section, s.len());
                    data_section.extend_from_slice(s.as_bytes());
                }
                ResourceValue::Int64(v) => {
                    write_7bit(&mut data_section, 0x0A);
                    data_section.extend_from_slice(&v.to_le_bytes());
                }
                ResourceValue::Bytes(b) => {
                    write_7bit(&mut data_section, 0x20);
                    data_section
                        .extend_from_slice(&u32::try_from(b.len()).expect("b").to_le_bytes());
                    data_section.extend_from_slice(b);
                }
                ResourceValue::Other => {
                    write_7bit(&mut data_section, 0x02);
                    data_section.push(0);
                }
            }
        }

        for off in name_offsets {
            out.extend_from_slice(&off.to_le_bytes());
        }
        let data_off = u32::try_from(out.len() + 4 + name_section.len()).expect("data_off");
        out.extend_from_slice(&data_off.to_le_bytes());
        out.extend_from_slice(&name_section);
        out.extend_from_slice(&data_section);
        out
    }

    fn build_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zw = ZipWriter::new(&mut cursor);
            let opts = SimpleFileOptions::default();
            for (name, data) in files {
                zw.start_file(*name, opts).expect("start_file");
                zw.write_all(data).expect("write");
            }
            zw.finish().expect("finish");
        }
        cursor.into_inner()
    }

    #[test]
    fn synthetic_sfx_and_dotnet_resources_round_trip() {
        let dongle_expected = b"DONGLE_IMAGE_PAYLOAD_12345".to_vec();
        let earbuds_expected = b"EARBUDS_MULTI_SECTOR_PAYLOAD_ABCDEF".to_vec();
        let case_expected = b"CASE_BIN_0123456789".to_vec();

        let resources = build_synthetic_dotnet_resources(&[
            (
                "Dongle FW Version",
                ResourceValue::String("1.6.0.0".to_owned()),
            ),
            (
                "Earbuds FW Version",
                ResourceValue::String("1.6.0".to_owned()),
            ),
            (
                "Charging Case FW Version",
                ResourceValue::String("1.6.0.0".to_owned()),
            ),
            (
                "DongleFW_Size",
                ResourceValue::Int64(i64::try_from(dongle_expected.len()).expect("len")),
            ),
            (
                "DongleFW_Sector_0",
                ResourceValue::Bytes(dongle_expected.clone()),
            ),
            (
                "EarbudsFW_Size",
                ResourceValue::Int64(i64::try_from(earbuds_expected.len()).expect("len")),
            ),
            (
                "EarbudsFW_Sector_0",
                ResourceValue::Bytes(earbuds_expected[..16].to_vec()),
            ),
            (
                "EarbudsFW_Sector_1",
                ResourceValue::Bytes([&earbuds_expected[16..], &[0xFF, 0xFF, 0xFF]].concat()),
            ),
            (
                "ChargingCaseFW_Size",
                ResourceValue::Int64(i64::try_from(case_expected.len()).expect("len")),
            ),
            (
                "ChargingCaseFW_Sector_0",
                ResourceValue::Bytes(case_expected.clone()),
            ),
        ]);

        let zip_bytes = build_zip(&[("CFU.resources", &resources)]);
        let mut exe = vec![0x4D, 0x5A, 0x90, 0x00];
        exe.extend_from_slice(SFX_MARKER);
        let exe_name = b"HammerheadUpdater.exe";
        exe.extend_from_slice(&u32::try_from(exe_name.len()).expect("name").to_le_bytes());
        exe.extend_from_slice(exe_name);
        exe.extend_from_slice(&u64::try_from(zip_bytes.len()).expect("zip").to_le_bytes());
        exe.extend_from_slice(&zip_bytes);
        exe.extend_from_slice(b"TRAILING_CERT_BYTES");

        let bundle = extract_sfx_bundle(&exe).expect("extract sfx");
        assert_eq!(bundle.dongle_version.as_deref(), Some("1.6.0"));
        assert_eq!(bundle.earbuds_version.as_deref(), Some("1.6.0"));
        assert_eq!(bundle.charging_case_version.as_deref(), Some("1.6.0"));
        assert_eq!(
            bundle.dongle_image.as_deref(),
            Some(dongle_expected.as_slice())
        );
        assert_eq!(
            bundle.earbuds_image.as_deref(),
            Some(earbuds_expected.as_slice())
        );
        assert_eq!(
            bundle.charging_case_image.as_deref(),
            Some(case_expected.as_slice())
        );
    }

    #[test]
    fn extracts_mobile_ota_zip_earbuds_and_fallback_fw_bin_zip() {
        let mobile = build_zip(&[
            ("manifest.json", b"{}"),
            ("nested/firmware_EN.bin", b"AIROHA_BIN_DATA"),
        ]);
        assert_eq!(
            extract_mobile_zip_earbuds(&mobile).expect("mobile"),
            b"AIROHA_BIN_DATA"
        );

        let fallback = build_zip(&[
            ("FW/dongle.bin", b"DONGLE_FW"),
            ("FW/earbuds.bin", b"EARBUDS_FW"),
            ("FW/chargingcase.bin", b"CASE_FW"),
        ]);
        let bundle = extract_zip_bundle(&fallback).expect("fallback zip");
        assert_eq!(
            bundle.dongle_image.as_deref(),
            Some(b"DONGLE_FW".as_slice())
        );
        assert_eq!(
            bundle.earbuds_image.as_deref(),
            Some(b"EARBUDS_FW".as_slice())
        );
        assert_eq!(
            bundle.charging_case_image.as_deref(),
            Some(b"CASE_FW".as_slice())
        );
    }

    #[test]
    fn rejects_crafted_huge_expected_size_in_cfu_resources() {
        let huge_resources = build_synthetic_dotnet_resources(&[
            ("DongleFW_Size", ResourceValue::Int64(i64::MAX)),
            ("DongleFW_Sector_0", ResourceValue::Bytes(vec![0xAA; 16])),
        ]);
        let huge_zip = build_zip(&[("CFU.resources", &huge_resources)]);
        let err = extract_zip_bundle(&huge_zip)
            .expect_err("crafted huge expected_size must fail without OOM");
        assert!(matches!(err, RazerFirmwareError::Verification(_)));

        let capped_missing_sectors = build_synthetic_dotnet_resources(&[
            (
                "DongleFW_Size",
                ResourceValue::Int64(i64::try_from(MAX_RESOURCE_BYTES).expect("fits")),
            ),
            ("DongleFW_Sector_0", ResourceValue::Bytes(vec![0xBB; 16])),
        ]);
        let missing_zip = build_zip(&[("CFU.resources", &capped_missing_sectors)]);
        let err = extract_zip_bundle(&missing_zip)
            .expect_err("missing sectors must fail cleanly with incremental allocation");
        assert!(matches!(err, RazerFirmwareError::Verification(_)));
    }

    #[test]
    fn rejects_oversized_zip_entry_without_unbounded_decompression() {
        fn build_oversized_zip(entry_name: &str, total_len: usize) -> Vec<u8> {
            let mut cursor = Cursor::new(Vec::new());
            {
                let mut zw = ZipWriter::new(&mut cursor);
                let opts = SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated);
                zw.start_file(entry_name, opts).expect("start_file");
                let chunk = [0u8; 8 * 1024];
                let mut remaining = total_len;
                while remaining > 0 {
                    let n = remaining.min(chunk.len());
                    zw.write_all(&chunk[..n]).expect("write");
                    remaining -= n;
                }
                zw.finish().expect("finish");
            }
            cursor.into_inner()
        }

        let oversized_len = MAX_RESOURCE_BYTES + 1;
        let cfu_zip = build_oversized_zip("FW/earbuds.bin", oversized_len);
        let err = extract_zip_bundle(&cfu_zip)
            .expect_err("oversized zip entry must fail cleanly before unbounded decompression");
        assert!(
            matches!(&err, RazerFirmwareError::Verification(msg) if msg.contains("exceeds maximum allowed size")),
            "unexpected error: {err:?}"
        );

        let ota_zip = build_oversized_zip("firmware.bin", oversized_len);
        let err = extract_mobile_zip_earbuds(&ota_zip)
            .expect_err("oversized mobile ota zip entry must fail cleanly");
        assert!(
            matches!(&err, RazerFirmwareError::Verification(msg) if msg.contains("exceeds maximum allowed size")),
            "unexpected error: {err:?}"
        );
    }
}
