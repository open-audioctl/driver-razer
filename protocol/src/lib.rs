//! OS- and runtime-agnostic Razer V4 HID/BLE protocol, route-recovery state machine, and
//! Airoha / Charging Case firmware library for `open-audioctl`.
//!
//! This crate depends exclusively on `open-audioctl-contract`, `open-audioctl-transport`,
//! `open-audioctl-airoha`, and pure data parsing crates (`serde`, `serde_json`, `zip`), with
//! zero Linux platform, `tokio` runtime, or daemon dependencies.

pub mod firmware;
pub mod models;
pub mod protocol;

pub use firmware::{
    EXPECTED_DONGLE_IMAGE_TYPE, EXPECTED_EARBUDS_IMAGE_TYPE, MIN_EARBUD_BATTERY_PCT,
    RazerComponentKind, RazerComponentStatus, RazerFirmwareError, RazerFirmwarePhase,
    RazerFirmwareProgress, RazerFirmwareProgressFn, RazerFirmwareTransports, RazerFlashTarget,
    RazerUpdateInfo, check_razer_update, ensure_earbud_battery, flash_razer_firmware,
    merge_ble_earbud_versions, validate_airoha_image, validate_case_image,
};
pub use models::{
    HAMMERHEAD_V3_ASSET_ID, HAMMERHEAD_V3_CASE_PID, HAMMERHEAD_V3_DONGLE_INTERFACE,
    HAMMERHEAD_V3_DONGLE_PID, HAMMERHEAD_V3_HYPERSPEED, MODELS, ModelSpec,
    RAZER_SPP_FALLBACK_CHANNEL, RAZER_SPP_UUID, RAZER_USB_VID, RAZER_V4_BLE_NOTIFY_UUID,
    RAZER_V4_BLE_SERVICE_UUID, RAZER_V4_BLE_WRITE_UUID, RazerEndpointRole, classify_candidate,
    find_by_slug,
};
pub use protocol::{
    AncMode, BACKGROUND_BATTERY_INTERVAL, CachedEarbudBattery, DONGLE_POLL_INTERVAL,
    DeviceInfoState, DongleLinkProbe, EQ_BAND_FREQS_HZ, EarbudBattery, EqPreset, EqState,
    InputSource, LinkAvailability, MAX_TRANSIENT_RETRIES, MetricsRead, MicMuteState, NoiseState,
    OverviewState, RECOVERY_COOLDOWN, RECOVERY_SETTLE, REPORT_ID, REPORT_LEN,
    RazerFirmwareVersions, RazerProtocolError, RazerRecoveryState, RazerRoute, RazerRouteTracker,
    RazerSettingWrite, RouteEndpoints, RouteReconcileOutcome, SpeechState, Stuck24gOutcome,
    TRANSIENT_RETRY_COOLDOWN, UserBtSelection, V4Request, V4Response, V4Transport,
    VALID_STANDBY_SECS, WearSide, WearStatus, apply_setting, decode_ble_v4, decode_eq_band_db,
    decode_feature_report, encode_ble_v4, encode_ble_v4_tlv_set, encode_eq_band_db,
    encode_feature_report, exchange_ble_batch, exchange_ble_tlv_set, exchange_hid_batch,
    format_fw_version_3, maybe_recover_stuck_24g, normalize_razer_version, parse_battery,
    parse_dongle_fw_version, parse_earbuds_fw_versions, parse_link_status, parse_wear_status,
    probe_dongle_link_and_battery_hid, probe_dongle_link_hid, read_device_info_state,
    read_eq_state, read_firmware_versions_ble, read_firmware_versions_usb, read_metrics_state,
    read_noise_state, read_overview_state, read_speech_state, reconcile_route,
    recover_stuck_24g_over_ble, resolve_link_with_fallback,
};
