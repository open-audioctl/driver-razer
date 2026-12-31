//! Razer V4 HID Feature Report (`0x02`) and BLE GATT (`52401524`/`52401525`) codec and
//! typed state readers/writers built strictly over [`open_audioctl_transport::HidTransport`],
//! [`open_audioctl_transport::BleGattTransport`], and [`open_audioctl_transport::Clock`].

mod codec;
mod read;
mod types;
mod write;

pub use codec::{
    V4Transport, decode_ble_v4, decode_eq_band_db, decode_feature_report, encode_ble_v4,
    encode_ble_v4_tlv_set, encode_eq_band_db, encode_feature_report, exchange_ble_batch,
    exchange_ble_tlv_set, exchange_hid_batch, format_fw_version_3, normalize_razer_version,
    parse_battery, parse_dongle_fw_version, parse_earbuds_fw_versions, parse_link_status,
    parse_wear_status, resolve_link_with_fallback,
};
pub use read::{
    DeviceInfoState, EqState, MetricsRead, NoiseState, OverviewState, RazerFirmwareVersions,
    SpeechState, probe_dongle_link_and_battery_hid, probe_dongle_link_hid, read_device_info_state,
    read_eq_state, read_firmware_versions_ble, read_firmware_versions_usb, read_metrics_state,
    read_noise_state, read_overview_state, read_speech_state,
};
pub use types::{
    AncMode, CachedEarbudBattery, EarbudBattery, EqPreset, InputSource, LinkAvailability,
    MicMuteState, RazerProtocolError, RazerRoute, V4Request, V4Response, WearSide, WearStatus,
};
pub use write::{RazerSettingWrite, Stuck24gOutcome, apply_setting, recover_stuck_24g_over_ble};

/// USB HID Feature Report ID for Razer V4 protocol frames.
pub const REPORT_ID: u8 = 0x02;

/// USB HID Feature Report byte length (report ID + 63-byte body).
pub const REPORT_LEN: usize = 64;

/// Maximum argument payload bytes inside one 64-byte HID V4 frame.
pub const MAX_ARGS_LEN: usize = 53;

/// V4 frame status byte for outbound requests.
pub const STATUS_REQUEST: u8 = 0x00;

/// V4 frame status byte indicating command success.
pub const STATUS_OK: u8 = 0x02;

/// V4 transaction-ID prefix targeting the earbuds.
pub const TX_EARBUDS: u8 = 0x60;

/// V4 transaction-ID prefix targeting the USB 2.4 GHz dongle directly.
pub const TX_DONGLE: u8 = 0xE0;

/// V4 command class for device info and firmware versions.
pub const CLS_INFO: u8 = 0x00;

/// V4 command class for power, battery, and standby settings.
pub const CLS_POWER: u8 = 0x07;

/// V4 command class for audio, ANC, EQ, gestures, and wireless routing.
pub const CLS_AUDIO: u8 = 0x18;

/// Get firmware version command (`0x00/0x87`).
pub const CMD_GET_FW_VERSION: u8 = 0x87;
/// Get left/right earbud battery command (`0x07/0x80`).
pub const CMD_GET_BATTERY: u8 = 0x80;
/// Set auto-standby timeout command (`0x07/0x03`).
pub const CMD_SET_AUTO_STANDBY: u8 = 0x03;
/// Get auto-standby timeout command (`0x07/0x83`).
pub const CMD_GET_AUTO_STANDBY: u8 = 0x83;
/// Set auto-sleep enable command (`0x07/0x08`).
pub const CMD_SET_AUTO_SLEEP: u8 = 0x08;
/// Get auto-sleep enable command (`0x07/0x88`).
pub const CMD_GET_AUTO_SLEEP: u8 = 0x88;

/// Set EQ preset command (`0x18/0x00`).
pub const CMD_SET_EQ_PRESET: u8 = 0x00;
/// Get EQ preset command (`0x18/0x80`).
pub const CMD_GET_EQ_PRESET: u8 = 0x80;
/// Set 10-band custom EQ gains command (`0x18/0x01`).
pub const CMD_SET_EQ_BANDS: u8 = 0x01;
/// Get 10-band custom EQ gains command (`0x18/0x81`).
pub const CMD_GET_EQ_BANDS: u8 = 0x81;
/// Get microphone mute status command (`0x18/0x84`).
pub const CMD_GET_MIC_MUTE: u8 = 0x84;
/// Set Bluetooth call do-not-disturb command (`0x18/0x05`).
pub const CMD_SET_DND: u8 = 0x05;
/// Get Bluetooth call do-not-disturb command (`0x18/0x85`).
pub const CMD_GET_DND: u8 = 0x85;
/// Set ANC/ambient mode command (`0x18/0x06`).
pub const CMD_SET_ANC: u8 = 0x06;
/// Get ANC/ambient mode command (`0x18/0x86`).
pub const CMD_GET_ANC: u8 = 0x86;
/// Set Bluetooth gaming mode command (`0x18/0x09`).
pub const CMD_SET_GAMING_MODE: u8 = 0x09;
/// Get Bluetooth gaming mode command (`0x18/0x89`).
pub const CMD_GET_GAMING_MODE: u8 = 0x89;
/// Set voice/audio prompts command (`0x18/0x10`).
pub const CMD_SET_AUDIO_PROMPTS: u8 = 0x10;
/// Get voice/audio prompts command (`0x18/0x90`).
pub const CMD_GET_AUDIO_PROMPTS: u8 = 0x90;
/// Get active 2.4 GHz and Bluetooth link bitmasks (`0x18/0x9A`).
pub const CMD_GET_LINK_STATUS: u8 = 0x9A;
/// Set active wireless input source (`0x18/0x1D`).
pub const CMD_SET_INPUT_SOURCE: u8 = 0x1D;
/// Get active wireless input source (`0x18/0x9D`).
pub const CMD_GET_INPUT_SOURCE: u8 = 0x9D;
/// Wire value for Bluetooth input source.
pub const INPUT_SOURCE_BLUETOOTH: u8 = 0x00;
/// Wire value for USB 2.4 GHz dongle input source.
pub const INPUT_SOURCE_USB: u8 = 0x01;
/// Set playback-by-wearing auto-pause command (`0x18/0x1E`).
pub const CMD_SET_AUTO_PAUSE: u8 = 0x1E;
/// Get playback-by-wearing auto-pause command (`0x18/0x9E`).
pub const CMD_GET_AUTO_PAUSE: u8 = 0x9E;
/// Get in-ear wear sensor status command (`0x18/0x9F`).
pub const CMD_GET_WEAR_STATUS: u8 = 0x9F;
/// Set touch gesture enable command (`0x18/0x22`).
pub const CMD_SET_TOUCH_GESTURES: u8 = 0x22;
/// Get touch gesture enable command (`0x18/0xA2`).
pub const CMD_GET_TOUCH_GESTURES: u8 = 0xA2;

/// Wire byte for noise control off.
pub const ANC_BYTE_OFF: u8 = 0x00;
/// Wire byte for active noise cancellation.
pub const ANC_BYTE_ANC: u8 = 0x01;
/// Wire byte for ambient / quick attention transparency mode.
pub const ANC_BYTE_AMBIENT: u8 = 0x50;

/// Wire ID for the Game EQ preset.
pub const EQ_PRESET_GAME: u8 = 0x01;
/// Wire ID for the Music EQ preset.
pub const EQ_PRESET_MUSIC: u8 = 0x02;
/// Wire ID for the Movie EQ preset.
pub const EQ_PRESET_MOVIE: u8 = 0x03;
/// Wire ID for the Custom 10-band EQ preset.
pub const EQ_PRESET_CUSTOM: u8 = 0x1F;

/// Center frequencies (Hz) of the 10-band Razer equalizer.
pub const EQ_BAND_FREQS_HZ: [u32; 10] = [31, 63, 125, 250, 500, 1000, 2000, 4000, 8000, 16000];

/// Valid auto-standby durations in seconds.
pub const VALID_STANDBY_SECS: [u16; 6] = [0, 300, 900, 1800, 2700, 3600];

#[cfg(test)]
mod tests {
    use open_audioctl_transport::mock::{MockBleGattTransport, MockClock, MockHidTransport};

    use crate::models::RAZER_V4_BLE_NOTIFY_UUID;
    use crate::protocol::route::DongleLinkProbe;

    use super::codec::xor_crc;
    use super::*;

    #[test]
    fn encodes_and_decodes_v4_feature_report_with_xor_crc() {
        let req = V4Request::earbuds(CLS_AUDIO, CMD_GET_ANC, &[0x00]);
        let mut frame = encode_feature_report(&req).expect("encoded");
        assert_eq!(frame[0], 0x02);
        assert_eq!(frame[2], 0x60);
        assert_eq!(frame[6], 1);
        assert_eq!(frame[7], 0x18);
        assert_eq!(frame[8], 0x86);
        assert_eq!(frame[9], 0x00);
        assert_eq!(frame[62], 1 ^ 0x18 ^ 0x86);

        frame[1] = 0x02;
        frame[6] = 3;
        frame[9] = 0x00;
        frame[10] = 0x50;
        frame[11] = 0x00;
        frame[62] = xor_crc(&frame[3..62]);

        let decoded = decode_feature_report(&frame, CLS_AUDIO, CMD_GET_ANC).expect("decoded");
        assert!(decoded.is_ok());
        assert_eq!(decoded.args, vec![0x00, 0x50, 0x00]);
    }

    #[test]
    fn eq_band_sign_magnitude_round_trip() {
        for gain in -6..=6 {
            let encoded = encode_eq_band_db(gain).expect("valid gain");
            assert_eq!(decode_eq_band_db(encoded), gain);
        }
        assert_eq!(encode_eq_band_db(-1).expect("neg1"), 0x81);
        assert_eq!(encode_eq_band_db(-6).expect("neg6"), 0x86);
        assert_eq!(encode_eq_band_db(0).expect("zero"), 0x00);
        assert_eq!(encode_eq_band_db(6).expect("pos6"), 0x06);
        assert!(encode_eq_band_db(7).is_err());
        assert!(encode_eq_band_db(-7).is_err());
    }

    #[test]
    fn formats_razer_firmware_versions_strictly_in_three_components() {
        let buds_both = V4Response {
            status: STATUS_OK,
            args: vec![1, 4, 6, 0, 1, 6, 0, 9],
        };
        assert_eq!(
            parse_earbuds_fw_versions(&buds_both),
            (Some("1.4.6".to_owned()), Some("1.6.0".to_owned()))
        );

        let buds_right_only = V4Response {
            status: STATUS_OK,
            args: vec![0, 0, 0, 0, 1, 6, 0, 0],
        };
        assert_eq!(
            parse_earbuds_fw_versions(&buds_right_only),
            (None, Some("1.6.0".to_owned()))
        );

        let dongle_nonzero_fourth = V4Response {
            status: STATUS_OK,
            args: vec![1, 2, 3, 4],
        };
        assert_eq!(
            parse_dongle_fw_version(&dongle_nonzero_fourth).as_deref(),
            Some("1.2.3")
        );

        assert_eq!(
            normalize_razer_version("v1.6.0.0").as_deref(),
            Some("1.6.0")
        );
        assert_eq!(
            normalize_razer_version("2.10.3.4").as_deref(),
            Some("2.10.3")
        );
        assert_eq!(normalize_razer_version("1.4").as_deref(), Some("1.4.0"));
        assert_eq!(normalize_razer_version("0.0.0"), None);
    }

    #[test]
    fn encodes_and_decodes_ble_v4_and_tlv_set_frames() {
        let req = V4Request::earbuds(0x18, 0x9A, &[0x01]);
        let frame = encode_ble_v4(0x61, &req);
        assert_eq!(
            frame,
            vec![
                0x00, 0x61, 0x00, 0x00, 0x00, 0x01, 0x18, 0x9A, 0x01, 0x82, 0x00
            ]
        );

        let notify = [
            0x02, 0x61, 0x00, 0x00, 0x00, 0x03, 0x18, 0x9A, 0x01, 0x00, 0x03, 0x83, 0x00,
        ];
        let (tx, cls, cmd, resp) = decode_ble_v4(&notify).expect("valid ble notify");
        assert_eq!((tx, cls, cmd), (0x61, 0x18, 0x9A));
        assert_eq!(resp.status, 0x02);
        assert_eq!(resp.args, vec![0x01, 0x00, 0x03]);

        let usb_req = V4Request::earbuds(CLS_AUDIO, CMD_SET_INPUT_SOURCE, &[INPUT_SOURCE_USB]);
        let usb_frame = encode_ble_v4_tlv_set(0x61, &usb_req);
        assert_eq!(
            usb_frame,
            vec![
                0x02, 0x61, 0x00, 0x00, 0x00, 0x04, 0x1D, 0x18, 0x01, 0x00, 0x01, 0x00, 0x01, 0x00
            ]
        );

        let bt_req = V4Request::earbuds(CLS_AUDIO, CMD_SET_INPUT_SOURCE, &[INPUT_SOURCE_BLUETOOTH]);
        let bt_frame = encode_ble_v4_tlv_set(0x62, &bt_req);
        assert_eq!(
            bt_frame,
            vec![
                0x02, 0x62, 0x00, 0x00, 0x00, 0x04, 0x1D, 0x18, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00
            ]
        );

        let three_arg_req = V4Request::earbuds(CLS_AUDIO, 0x06, &[0x00, 0x50, 0x00]);
        let three_arg_frame = encode_ble_v4_tlv_set(0x63, &three_arg_req);
        assert_eq!(
            &three_arg_frame[..13],
            &[
                0x02, 0x63, 0x00, 0x00, 0x00, 0x05, 0x06, 0x18, 0x03, 0x00, 0x00, 0x50, 0x00
            ]
        );
        assert_eq!(three_arg_frame.len(), 15);
    }

    #[test]
    fn builds_exact_set_payloads_matching_captured_protocol() {
        let (req, sec) = RazerSettingWrite::Mode(AncMode::Ambient)
            .build_request()
            .expect("mode");
        assert_eq!(sec, "noise");
        assert_eq!(
            (req.tx, req.cls, req.cmd, req.args),
            (0x60, 0x18, 0x06, vec![0x00, 0x50, 0x00])
        );

        let (req, sec) = RazerSettingWrite::EqPreset(EqPreset::Game)
            .build_request()
            .expect("preset");
        assert_eq!(sec, "eq");
        assert_eq!(
            (req.tx, req.cls, req.cmd, req.args),
            (0x60, 0x18, 0x00, vec![0x01, 0x01, 0x00, 0x01])
        );

        let (req, sec) = RazerSettingWrite::EqBands([6, 3, 0, -1, -6, 0, 1, 2, -2, 0])
            .build_request()
            .expect("eq bands");
        assert_eq!(sec, "eq");
        assert_eq!(
            req.args,
            vec![
                0x01, 0x01, 0x06, 0x03, 0x00, 0x81, 0x86, 0x00, 0x01, 0x02, 0x82, 0x00
            ]
        );

        let (req, sec) = RazerSettingWrite::GamingMode(true)
            .build_request()
            .expect("gaming");
        assert_eq!(sec, "device");
        assert_eq!((req.cls, req.cmd, req.args), (0x18, 0x09, vec![0x00, 0x01]));

        let (req, sec) = RazerSettingWrite::AutoStandby(900)
            .build_request()
            .expect("standby");
        assert_eq!(sec, "device");
        assert_eq!((req.cls, req.cmd, req.args), (0x07, 0x03, vec![0x03, 0x84]));

        let (req, sec) = RazerSettingWrite::AudioPrompts(false)
            .build_request()
            .expect("prompts");
        assert_eq!(sec, "speech");
        assert_eq!(
            (req.cls, req.cmd, req.args),
            (0x18, 0x10, vec![0x01, 0xFF, 0x00])
        );

        let (req_usb, sec_usb) = RazerSettingWrite::InputSource(InputSource::Usb)
            .build_request()
            .expect("usb");
        assert_eq!(sec_usb, "device");
        assert_eq!(
            (req_usb.cls, req_usb.cmd, req_usb.args),
            (0x18, 0x1D, vec![0x01])
        );

        let (req_bt, sec_bt) = RazerSettingWrite::InputSource(InputSource::Bluetooth)
            .build_request()
            .expect("bt");
        assert_eq!(sec_bt, "device");
        assert_eq!(
            (req_bt.cls, req_bt.cmd, req_bt.args),
            (0x18, 0x1D, vec![0x00])
        );
    }

    #[test]
    fn resolve_link_handles_timeout_fallback_and_partner_ble_single_earbud() {
        let timeout = V4Response {
            status: 0x04,
            args: Vec::new(),
        };
        let ok_reply = V4Response {
            status: 0x02,
            args: vec![98, 99],
        };
        assert_eq!(
            resolve_link_with_fallback(Some(RazerRoute::Bluetooth), &timeout, None, &[&ok_reply]),
            (
                0,
                3,
                LinkAvailability::BothConnected,
                Some(RazerRoute::Bluetooth)
            )
        );
        assert_eq!(
            resolve_link_with_fallback(Some(RazerRoute::UsbDongle), &timeout, None, &[&ok_reply]),
            (
                3,
                0,
                LinkAvailability::BothConnected,
                Some(RazerRoute::UsbDongle)
            )
        );
        assert_eq!(
            resolve_link_with_fallback(Some(RazerRoute::Bluetooth), &timeout, None, &[&timeout]),
            (0, 0, LinkAvailability::Disconnected, None)
        );

        let partner_zero = V4Response {
            status: 0x02,
            args: vec![0x01, 0x00, 0x00],
        };
        let left_only = V4Response {
            status: 0x02,
            args: vec![95, 0xFF],
        };
        let right_only = V4Response {
            status: 0x02,
            args: vec![0xFF, 88],
        };
        let other_ok = V4Response {
            status: 0x02,
            args: vec![0x01],
        };
        assert_eq!(
            resolve_link_with_fallback(
                Some(RazerRoute::Bluetooth),
                &partner_zero,
                Some(&left_only),
                &[&left_only],
            ),
            (
                0,
                1,
                LinkAvailability::SingleEarbud,
                Some(RazerRoute::Bluetooth)
            )
        );
        assert_eq!(
            resolve_link_with_fallback(
                Some(RazerRoute::Bluetooth),
                &partner_zero,
                Some(&right_only),
                &[&right_only],
            ),
            (
                0,
                2,
                LinkAvailability::SingleEarbud,
                Some(RazerRoute::Bluetooth)
            )
        );
        assert_eq!(
            resolve_link_with_fallback(
                Some(RazerRoute::Bluetooth),
                &partner_zero,
                None,
                &[&other_ok],
            ),
            (
                0,
                0,
                LinkAvailability::SingleEarbud,
                Some(RazerRoute::Bluetooth)
            )
        );
    }

    #[test]
    fn earbud_battery_cache_preserves_last_known_value_when_bud_in_case() {
        let live_both = EarbudBattery {
            left: Some(88),
            right: Some(92),
            case: None,
            left_live: true,
            right_live: true,
            case_live: false,
            left_charging: false,
            right_charging: false,
            case_charging: false,
        };
        let (merged1, cache1, changed1) =
            live_both.merge_with_cached(CachedEarbudBattery::default());
        assert!(changed1);
        assert_eq!(merged1.left, Some(88));
        assert!(merged1.left_live);
        assert_eq!(merged1.right, Some(92));
        assert!(merged1.right_live);

        let left_in_case = EarbudBattery {
            left: None,
            right: Some(90),
            case: None,
            left_live: false,
            right_live: true,
            case_live: false,
            left_charging: false,
            right_charging: false,
            case_charging: false,
        };
        let (merged2, cache2, changed2) = left_in_case.merge_with_cached(cache1);
        assert!(changed2);
        assert_eq!(merged2.left, Some(88));
        assert!(!merged2.left_live);
        assert_eq!(merged2.right, Some(90));
        assert!(merged2.right_live);
        assert_eq!(merged2.min_percent(), Some(90));
        assert_eq!(cache2.left, Some(88));
        assert_eq!(cache2.right, Some(90));
    }

    fn feature_reply(tx: u8, cls: u8, cmd: u8, status: u8, args: &[u8]) -> Vec<u8> {
        let mut buf = [0u8; REPORT_LEN];
        buf[0] = REPORT_ID;
        buf[1] = status;
        buf[2] = tx;
        buf[6] = u8::try_from(args.len()).expect("len");
        buf[7] = cls;
        buf[8] = cmd;
        buf[9..9 + args.len()].copy_from_slice(args);
        buf[62] = xor_crc(&buf[3..62]);
        buf.to_vec()
    }

    #[tokio::test]
    async fn probe_dongle_link_distinguishes_error_from_confirmed_zero_and_linked() {
        let clock = MockClock::new();

        let mut hid_err = MockHidTransport::default();
        assert_eq!(
            probe_dongle_link_hid(&mut hid_err, &clock).await,
            DongleLinkProbe::Error
        );

        let mut hid_zero = MockHidTransport::default();
        hid_zero.push_in(feature_reply(
            TX_EARBUDS,
            CLS_AUDIO,
            CMD_GET_LINK_STATUS,
            STATUS_OK,
            &[0x01, 0x00, 0x00],
        ));
        assert_eq!(
            probe_dongle_link_hid(&mut hid_zero, &clock).await,
            DongleLinkProbe::ConfirmedZero
        );

        let mut hid_linked = MockHidTransport::default();
        hid_linked.push_in(feature_reply(
            TX_EARBUDS,
            CLS_AUDIO,
            CMD_GET_LINK_STATUS,
            STATUS_OK,
            &[0x01, 0x03, 0x00],
        ));
        assert_eq!(
            probe_dongle_link_hid(&mut hid_linked, &clock).await,
            DongleLinkProbe::Linked(3)
        );
    }

    #[tokio::test]
    async fn recover_stuck_24g_over_ble_bounces_via_tlv_set() {
        let clock = MockClock::new();
        let mut ble = MockBleGattTransport::default();
        ble.push_notification(vec![
            0x02, 0x61, 0x00, 0x00, 0x00, 0x01, 0x18, 0x9D, 0x01, 0x00, 0x00,
        ]);
        ble.push_notification(vec![
            0x02, 0x62, 0x00, 0x00, 0x00, 0x00, 0x18, 0x1D, 0x00, 0x00,
        ]);
        ble.push_notification(vec![
            0x02, 0x63, 0x00, 0x00, 0x00, 0x01, 0x18, 0x9D, 0x00, 0x00, 0x00,
        ]);
        ble.push_notification(vec![
            0x02, 0x64, 0x00, 0x00, 0x00, 0x00, 0x18, 0x1D, 0x00, 0x00,
        ]);

        let outcome = recover_stuck_24g_over_ble(&mut ble, &clock)
            .await
            .expect("recovered");
        assert_eq!(outcome, Stuck24gOutcome::Recovered);
        assert_eq!(ble.subscribed(), &[RAZER_V4_BLE_NOTIFY_UUID.to_owned()]);
    }
}
