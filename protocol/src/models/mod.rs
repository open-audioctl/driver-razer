//! Supported Razer hardware model specifications and discovery matching rules.

use open_audioctl_contract::{DeviceKind, DiscoveredDevice, DiscoveredTransport};

/// Razer USB Vendor ID (`0x1532`).
pub const RAZER_USB_VID: u16 = 0x1532;

/// USB Product ID for the Razer Hammerhead V3 `HyperSpeed` 2.4 GHz dongle (`0x0a61`).
pub const HAMMERHEAD_V3_DONGLE_PID: u16 = 0x0a61;

/// Required USB HID interface number on the Hammerhead V3 `HyperSpeed` 2.4 GHz dongle.
pub const HAMMERHEAD_V3_DONGLE_INTERFACE: u8 = 3;

/// USB Product ID for the Razer Hammerhead V3 `HyperSpeed` charging case (`0x0a63`).
pub const HAMMERHEAD_V3_CASE_PID: u16 = 0x0a63;

/// Razer V4 BLE GATT primary service UUID.
pub const RAZER_V4_BLE_SERVICE_UUID: &str = "52401523-f97c-7f90-0e7f-6c6f4e36db1c";

// Audio Sink, Hands-Free and Headset services advertised by Bluetooth Classic endpoints.
const AUDIO_SERVICE_UUIDS: [&str; 3] = [
    "0000110b-0000-1000-8000-00805f9b34fb",
    "0000111e-0000-1000-8000-00805f9b34fb",
    "00001108-0000-1000-8000-00805f9b34fb",
];

/// Razer V4 BLE GATT write characteristic UUID.
pub const RAZER_V4_BLE_WRITE_UUID: &str = "52401524-f97c-7f90-0e7f-6c6f4e36db1c";

/// Razer V4 BLE GATT notify characteristic UUID.
pub const RAZER_V4_BLE_NOTIFY_UUID: &str = "52401525-f97c-7f90-0e7f-6c6f4e36db1c";

/// Airoha RACE RFCOMM/SPP service UUID used for Bluetooth FOTA on Razer earbuds.
pub const RAZER_SPP_UUID: &str = "00000000-0000-0000-0099-AABBCCDDEEFF";

/// Fallback RFCOMM channel when SDP channel lookup for [`RAZER_SPP_UUID`] is unavailable.
pub const RAZER_SPP_FALLBACK_CHANNEL: u8 = 21;

/// Asset identifier for optional local Hammerhead V3 `HyperSpeed` artwork (`image/png`).
pub const HAMMERHEAD_V3_ASSET_ID: &str = "razer/hammerhead-v3-hyperspeed";

/// Hardware role of a matched Razer discovery endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RazerEndpointRole {
    /// USB 2.4 GHz wireless dongle (`1532:0a61`, interface 3).
    UsbDongle,
    /// Bluetooth Classic/BLE earbuds companion.
    Bluetooth,
    /// USB charging case (`1532:0a63`).
    ChargingCase,
}

/// Static hardware capabilities and identification profile for a supported Razer audio model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelSpec {
    /// Canonical lowercase model slug (`"hammerhead-v3-hyperspeed"`).
    pub slug: &'static str,
    /// Human-readable product name.
    pub display_name: &'static str,
    /// Contract device form factor.
    pub kind: DeviceKind,
    /// Freedesktop theme icon name fallback.
    pub theme_icon: &'static str,
    /// Allowlisted asset identifier served when local artwork exists.
    pub asset_id: &'static str,
    /// USB 2.4 GHz dongle Product ID.
    pub dongle_pid: u16,
    /// Required USB HID interface number on the 2.4 GHz dongle.
    pub dongle_interface: u8,
    /// USB charging case Product ID.
    pub case_pid: u16,
    /// Razer V4 BLE GATT service UUID.
    pub ble_service_uuid: &'static str,
    /// Manifest prefixes that must match the complete advertised name during probe.
    pub bt_name_prefixes: &'static [&'static str],
    /// Whether offline `mode-dry-run` frame synthesis is supported.
    pub mode_dry_run: bool,
    /// Supported noise-control mode values.
    pub modes: &'static [&'static str],
}

/// Profile for the Razer Hammerhead V3 `HyperSpeed` true wireless gaming earbuds.
pub const HAMMERHEAD_V3_HYPERSPEED: ModelSpec = ModelSpec {
    slug: "hammerhead-v3-hyperspeed",
    display_name: "Razer Hammerhead V3 HyperSpeed",
    kind: DeviceKind::Earbuds,
    theme_icon: "audio-headphones",
    asset_id: HAMMERHEAD_V3_ASSET_ID,
    dongle_pid: HAMMERHEAD_V3_DONGLE_PID,
    dongle_interface: HAMMERHEAD_V3_DONGLE_INTERFACE,
    case_pid: HAMMERHEAD_V3_CASE_PID,
    ble_service_uuid: RAZER_V4_BLE_SERVICE_UUID,
    bt_name_prefixes: &["Razer Hammerhead V3 HyperSpeed", "RZR HHV3"],
    mode_dry_run: false,
    modes: &["anc", "ambient", "off"],
};

/// All Razer audio models supported by `open-audioctl-razer`.
pub const MODELS: &[ModelSpec] = &[HAMMERHEAD_V3_HYPERSPEED];

/// Look up a supported Razer [`ModelSpec`] by canonical slug.
#[must_use]
pub fn find_by_slug(slug: &str) -> Option<&'static ModelSpec> {
    MODELS
        .iter()
        .find(|spec| spec.slug.eq_ignore_ascii_case(slug))
}

/// Classify a [`DiscoveredDevice`] candidate against supported Razer models without I/O.
///
/// A connected, unblocked Bluetooth endpoint must advertise a compatible service and
/// an exact model name. Only the V4 service can identify an unnamed endpoint.
#[must_use]
pub fn classify_candidate(
    candidate: &DiscoveredDevice,
) -> Option<(&'static ModelSpec, RazerEndpointRole)> {
    match &candidate.transport {
        DiscoveredTransport::UsbHid {
            vid,
            pid,
            interface_number,
            ..
        } => {
            if *vid != RAZER_USB_VID {
                return None;
            }
            for spec in MODELS {
                if *pid == spec.dongle_pid && *interface_number == Some(spec.dongle_interface) {
                    return Some((spec, RazerEndpointRole::UsbDongle));
                }
                if *pid == spec.case_pid {
                    return Some((spec, RazerEndpointRole::ChargingCase));
                }
            }
            None
        }
        DiscoveredTransport::Bluetooth {
            name,
            uuids,
            connected: true,
            blocked: false,
            ..
        } => {
            let name = name.trim();
            for spec in MODELS {
                if !name.is_empty()
                    && !spec
                        .bt_name_prefixes
                        .iter()
                        .any(|model| name.eq_ignore_ascii_case(model))
                {
                    continue;
                }
                if uuids.iter().any(|uuid| {
                    uuid.eq_ignore_ascii_case(spec.ble_service_uuid)
                        || (!name.is_empty()
                            && AUDIO_SERVICE_UUIDS
                                .iter()
                                .any(|audio| uuid.eq_ignore_ascii_case(audio)))
                }) {
                    return Some((spec, RazerEndpointRole::Bluetooth));
                }
            }
            None
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bt_candidate(name: &str, uuids: Vec<&str>, modalias: Option<&str>) -> DiscoveredDevice {
        DiscoveredDevice {
            endpoint_id: "bt:AA:BB:CC:DD:EE:FF".to_owned(),
            transport: DiscoveredTransport::Bluetooth {
                address: "AA:BB:CC:DD:EE:FF".to_owned(),
                name: name.to_owned(),
                alias: None,
                modalias: modalias.map(str::to_owned),
                uuids: uuids.into_iter().map(str::to_owned).collect(),
                company_ids: Vec::new(),
                connected: true,
                paired: true,
                blocked: false,
                battery_percent: None,
            },
        }
    }

    #[test]
    fn classifies_dongle_case_and_bluetooth_candidates_strictly() {
        let dongle_ok = DiscoveredDevice {
            endpoint_id: "usb:1532:0a61:1-1:if3".to_owned(),
            transport: DiscoveredTransport::UsbHid {
                address: "usb:1532:0a61".to_owned(),
                vid: 0x1532,
                pid: 0x0a61,
                serial: None,
                sysfs_port: Some("1-1".to_owned()),
                interface_number: Some(3),
                usage_pages: vec![0xFF14],
                product: Some("Razer Hammerhead V3 HyperSpeed".to_owned()),
                path: None,
            },
        };
        assert_eq!(
            classify_candidate(&dongle_ok).map(|(s, r)| (s.slug, r)),
            Some(("hammerhead-v3-hyperspeed", RazerEndpointRole::UsbDongle))
        );

        let dongle_wrong_iface = DiscoveredDevice {
            endpoint_id: "usb:1532:0a61:1-1:if2".to_owned(),
            transport: DiscoveredTransport::UsbHid {
                address: "usb:1532:0a61".to_owned(),
                vid: 0x1532,
                pid: 0x0a61,
                serial: None,
                sysfs_port: Some("1-1".to_owned()),
                interface_number: Some(2),
                usage_pages: Vec::new(),
                product: None,
                path: None,
            },
        };
        assert!(classify_candidate(&dongle_wrong_iface).is_none());

        let case_ok = DiscoveredDevice {
            endpoint_id: "usb:1532:0a63:1-2:if0".to_owned(),
            transport: DiscoveredTransport::UsbHid {
                address: "usb:1532:0a63".to_owned(),
                vid: 0x1532,
                pid: 0x0a63,
                serial: None,
                sysfs_port: Some("1-2".to_owned()),
                interface_number: Some(0),
                usage_pages: Vec::new(),
                product: None,
                path: None,
            },
        };
        assert_eq!(
            classify_candidate(&case_ok).map(|(s, r)| (s.slug, r)),
            Some(("hammerhead-v3-hyperspeed", RazerEndpointRole::ChargingCase))
        );

        let bt_short_name = bt_candidate(
            "  rzr hhV3 ",
            vec!["0000110b-0000-1000-8000-00805f9b34fb"],
            Some("bluetooth:v0094p0004d0100"),
        );
        assert_eq!(
            classify_candidate(&bt_short_name).map(|(s, r)| (s.slug, r)),
            Some(("hammerhead-v3-hyperspeed", RazerEndpointRole::Bluetooth))
        );

        let bt_uuid_only = bt_candidate(" ", vec![RAZER_V4_BLE_SERVICE_UUID], None);
        assert_eq!(
            classify_candidate(&bt_uuid_only).map(|(s, r)| (s.slug, r)),
            Some(("hammerhead-v3-hyperspeed", RazerEndpointRole::Bluetooth))
        );

        let generic_airoha = bt_candidate(
            "Generic Airoha Earbuds",
            Vec::new(),
            Some("bluetooth:v0094p0004d0100"),
        );
        assert!(classify_candidate(&generic_airoha).is_none());
    }
}
