//! OS-agnostic Razer V4 HID/BLE wire protocol and route-recovery state machine.

pub mod route;
pub mod v4;

pub use route::{
    BACKGROUND_BATTERY_INTERVAL, DONGLE_POLL_INTERVAL, DongleLinkProbe, MAX_TRANSIENT_RETRIES,
    RECOVERY_COOLDOWN, RECOVERY_SETTLE, RazerRecoveryState, RazerRouteTracker, RouteEndpoints,
    RouteReconcileOutcome, TRANSIENT_RETRY_COOLDOWN, UserBtSelection, maybe_recover_stuck_24g,
    reconcile_route,
};
pub use v4::{
    ANC_BYTE_AMBIENT, ANC_BYTE_ANC, ANC_BYTE_OFF, AncMode, CLS_AUDIO, CLS_INFO, CLS_POWER,
    CMD_GET_ANC, CMD_GET_AUDIO_PROMPTS, CMD_GET_AUTO_PAUSE, CMD_GET_AUTO_SLEEP,
    CMD_GET_AUTO_STANDBY, CMD_GET_BATTERY, CMD_GET_DND, CMD_GET_EQ_BANDS, CMD_GET_EQ_PRESET,
    CMD_GET_FW_VERSION, CMD_GET_GAMING_MODE, CMD_GET_INPUT_SOURCE, CMD_GET_LINK_STATUS,
    CMD_GET_MIC_MUTE, CMD_GET_TOUCH_GESTURES, CMD_GET_WEAR_STATUS, CMD_SET_ANC,
    CMD_SET_AUDIO_PROMPTS, CMD_SET_AUTO_PAUSE, CMD_SET_AUTO_SLEEP, CMD_SET_AUTO_STANDBY,
    CMD_SET_DND, CMD_SET_EQ_BANDS, CMD_SET_EQ_PRESET, CMD_SET_GAMING_MODE, CMD_SET_INPUT_SOURCE,
    CMD_SET_TOUCH_GESTURES, CachedEarbudBattery, DeviceInfoState, EQ_BAND_FREQS_HZ,
    EQ_PRESET_CUSTOM, EQ_PRESET_GAME, EQ_PRESET_MOVIE, EQ_PRESET_MUSIC, EarbudBattery, EqPreset,
    EqState, INPUT_SOURCE_BLUETOOTH, INPUT_SOURCE_USB, InputSource, LinkAvailability, MAX_ARGS_LEN,
    MetricsRead, MicMuteState, NoiseState, OverviewState, REPORT_ID, REPORT_LEN,
    RazerFirmwareVersions, RazerProtocolError, RazerRoute, RazerSettingWrite, STATUS_OK,
    STATUS_REQUEST, SpeechState, Stuck24gOutcome, TX_DONGLE, TX_EARBUDS, V4Request, V4Response,
    V4Transport, VALID_STANDBY_SECS, WearSide, WearStatus, apply_setting, decode_ble_v4,
    decode_eq_band_db, decode_feature_report, encode_ble_v4, encode_ble_v4_tlv_set,
    encode_eq_band_db, encode_feature_report, exchange_ble_batch, exchange_ble_tlv_set,
    exchange_hid_batch, format_fw_version_3, normalize_razer_version, parse_battery,
    parse_dongle_fw_version, parse_earbuds_fw_versions, parse_link_status, parse_wear_status,
    probe_dongle_link_and_battery_hid, probe_dongle_link_hid, read_device_info_state,
    read_eq_state, read_firmware_versions_ble, read_firmware_versions_usb, read_metrics_state,
    read_noise_state, read_overview_state, read_speech_state, recover_stuck_24g_over_ble,
    resolve_link_with_fallback,
};
