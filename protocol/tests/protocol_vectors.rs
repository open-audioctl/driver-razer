//! Integration protocol vector tests for `open-audioctl-razer`.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use open_audioctl_airoha::HEADER_SIZE;
use open_audioctl_razer::firmware::{
    EXPECTED_DONGLE_IMAGE_TYPE, EXPECTED_EARBUDS_IMAGE_TYPE, RazerFirmwareError,
    RazerFirmwareTransports, RazerFlashTarget, flash_razer_firmware,
};
use open_audioctl_razer::protocol::{
    CLS_AUDIO, CLS_INFO, CLS_POWER, CMD_GET_BATTERY, CMD_GET_FW_VERSION, CMD_GET_LINK_STATUS,
    REPORT_ID, REPORT_LEN, STATUS_OK, TX_DONGLE, TX_EARBUDS,
};
use open_audioctl_transport::mock::{
    MockBleGattTransport, MockClock, MockHidTransport, MockHttpClient, MockRfcommConnector,
};
use open_audioctl_transport::{
    BleGattTransport, BoxFuture, Clock, HidTransport, HttpClient, RfcommConnector,
};
use sha2::{Digest, Sha256};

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

fn feature_reply(tx: u8, cls: u8, cmd: u8, status: u8, args: &[u8]) -> Vec<u8> {
    let mut buf = [0u8; REPORT_LEN];
    buf[0] = REPORT_ID;
    buf[1] = status;
    buf[2] = tx;
    buf[6] = u8::try_from(args.len()).expect("len");
    buf[7] = cls;
    buf[8] = cmd;
    buf[9..9 + args.len()].copy_from_slice(args);
    buf[62] = buf[3..62].iter().fold(0u8, |acc, &b| acc ^ b);
    buf.to_vec()
}

struct StubFirmwareTransports {
    has_dongle: bool,
    has_case: bool,
    dongle_link: u8,
    battery: [u8; 2],
    race_opened: Arc<std::sync::atomic::AtomicUsize>,
    case_opened: Arc<std::sync::atomic::AtomicUsize>,
    clock: MockClock,
    http: MockHttpClient,
    rfcomm: MockRfcommConnector,
}

impl RazerFirmwareTransports for StubFirmwareTransports {
    fn open_dongle_v4_hid(
        &self,
    ) -> BoxFuture<'_, Result<Box<dyn HidTransport>, RazerFirmwareError>> {
        let link = self.dongle_link;
        let bat = self.battery;
        Box::pin(async move {
            let mut hid = MockHidTransport::default();
            hid.push_in(feature_reply(
                TX_DONGLE,
                CLS_INFO,
                CMD_GET_FW_VERSION,
                STATUS_OK,
                &[1, 4, 6, 0],
            ));
            hid.push_in(feature_reply(
                TX_EARBUDS,
                CLS_AUDIO,
                CMD_GET_LINK_STATUS,
                STATUS_OK,
                &[0x01, link, 0x00],
            ));
            hid.push_in(feature_reply(
                TX_EARBUDS,
                CLS_INFO,
                CMD_GET_FW_VERSION,
                STATUS_OK,
                &[1, 4, 6, 0, 1, 4, 6, 0],
            ));
            hid.push_in(feature_reply(
                TX_EARBUDS,
                CLS_POWER,
                CMD_GET_BATTERY,
                STATUS_OK,
                &bat,
            ));
            Ok(Box::new(hid) as Box<dyn HidTransport>)
        })
    }

    fn open_dongle_race_hid(
        &self,
    ) -> BoxFuture<'_, Result<Box<dyn HidTransport>, RazerFirmwareError>> {
        self.race_opened
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async {
            Err(RazerFirmwareError::Transport(
                "stub race hid not expected to open before verification".to_owned(),
            ))
        })
    }

    fn open_case_hid(&self) -> BoxFuture<'_, Result<Box<dyn HidTransport>, RazerFirmwareError>> {
        self.case_opened
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async {
            Err(RazerFirmwareError::Transport(
                "stub case hid must never open in auto mode".to_owned(),
            ))
        })
    }

    fn open_ble<'a>(
        &'a self,
        _bt_address: &'a str,
    ) -> BoxFuture<'a, Result<Box<dyn BleGattTransport>, RazerFirmwareError>> {
        Box::pin(async {
            Ok(Box::new(MockBleGattTransport::default()) as Box<dyn BleGattTransport>)
        })
    }

    fn rfcomm(&self) -> &dyn RfcommConnector {
        &self.rfcomm
    }

    fn http(&self) -> &dyn HttpClient {
        &self.http
    }

    fn clock(&self) -> &dyn Clock {
        &self.clock
    }

    fn has_dongle(&self) -> bool {
        self.has_dongle
    }

    fn has_case(&self) -> bool {
        self.has_case
    }
}

fn build_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::{Cursor, Write};
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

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

#[tokio::test]
async fn usb_auto_verifies_both_images_before_first_write_and_never_touches_case() {
    let buds_img = synthetic_airoha_image(EXPECTED_EARBUDS_IMAGE_TYPE);
    // Corrupt dongle image type (give it earbuds image instead!) -> MUST fail BEFORE opening RACE HID!
    let bad_dongle_zip = build_zip(&[
        ("FW/earbuds.bin", &buds_img),
        ("FW/dongle.bin", &buds_img),
        ("FW/chargingcase.bin", &[0x68u8; 64]),
    ]);

    let race_opened = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let case_opened = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let transports = Arc::new(StubFirmwareTransports {
        has_dongle: true,
        has_case: true,
        dongle_link: 3,
        battery: [80, 85],
        race_opened: Arc::clone(&race_opened),
        case_opened: Arc::clone(&case_opened),
        clock: MockClock::new(),
        http: MockHttpClient::default(),
        rfcomm: MockRfcommConnector::default(),
    });

    let cancel = AtomicBool::new(false);
    let mut cb = |_| {};
    let err = flash_razer_firmware(
        transports,
        None,
        RazerFlashTarget::Auto,
        Some(&bad_dongle_zip),
        &cancel,
        &mut cb,
    )
    .await
    .expect_err("mismatched dongle image must fail before any write");

    assert!(matches!(err, RazerFirmwareError::Verification(_)));
    assert_eq!(
        race_opened.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "RACE HID transport must NOT open before BOTH earbuds and dongle images verify"
    );
    assert_eq!(
        case_opened.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "USB Auto must NEVER touch the charging case"
    );
}

#[tokio::test]
async fn usb_auto_rejects_low_battery_and_single_earbud_before_writing() {
    let buds_img = synthetic_airoha_image(EXPECTED_EARBUDS_IMAGE_TYPE);
    let dongle_img = synthetic_airoha_image(EXPECTED_DONGLE_IMAGE_TYPE);
    let good_zip = build_zip(&[
        ("FW/earbuds.bin", &buds_img),
        ("FW/dongle.bin", &dongle_img),
    ]);

    let race_opened = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let low_batt = Arc::new(StubFirmwareTransports {
        has_dongle: true,
        has_case: false,
        dongle_link: 3,
        battery: [15, 90],
        race_opened: Arc::clone(&race_opened),
        case_opened: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        clock: MockClock::new(),
        http: MockHttpClient::default(),
        rfcomm: MockRfcommConnector::default(),
    });
    let cancel = AtomicBool::new(false);
    let mut cb = |_| {};
    let err = flash_razer_firmware(
        low_batt,
        None,
        RazerFlashTarget::Auto,
        Some(&good_zip),
        &cancel,
        &mut cb,
    )
    .await
    .expect_err("battery < 20% must fail precondition");
    assert!(matches!(err, RazerFirmwareError::Precondition(_)));
    assert_eq!(race_opened.load(std::sync::atomic::Ordering::SeqCst), 0);

    let single_bud = Arc::new(StubFirmwareTransports {
        has_dongle: true,
        has_case: false,
        dongle_link: 1,
        battery: [80, 255],
        race_opened: Arc::clone(&race_opened),
        case_opened: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        clock: MockClock::new(),
        http: MockHttpClient::default(),
        rfcomm: MockRfcommConnector::default(),
    });
    let err = flash_razer_firmware(
        single_bud,
        None,
        RazerFlashTarget::Auto,
        Some(&good_zip),
        &cancel,
        &mut cb,
    )
    .await
    .expect_err("single earbud must fail precondition");
    assert!(matches!(err, RazerFirmwareError::Precondition(_)));
    assert_eq!(race_opened.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn bluetooth_auto_updates_only_earbuds_without_requiring_dongle_image() {
    let buds_img = synthetic_airoha_image(EXPECTED_EARBUDS_IMAGE_TYPE);
    let buds_only_zip = build_zip(&[("FW/earbuds.bin", &buds_img)]);

    let transports = Arc::new(StubFirmwareTransports {
        has_dongle: false,
        has_case: true,
        dongle_link: 0,
        battery: [90, 90],
        race_opened: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        case_opened: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        clock: MockClock::new(),
        http: MockHttpClient::default(),
        rfcomm: MockRfcommConnector::default(),
    });

    let cancel = AtomicBool::new(false);
    let mut cb = |_| {};
    // Should reach RFCOMM connect (which fails in stub because no stream queued) rather than
    // failing on missing dongle image or opening case!
    let case_opened = Arc::clone(&transports.case_opened);
    let err = flash_razer_firmware(
        transports,
        Some("00:11:22:33:44:55"),
        RazerFlashTarget::Auto,
        Some(&buds_only_zip),
        &cancel,
        &mut cb,
    )
    .await
    .expect_err("stub rfcomm has no stream");
    assert!(matches!(err, RazerFirmwareError::Transport(_)));
    assert_eq!(case_opened.load(std::sync::atomic::Ordering::SeqCst), 0);
    let _ = Duration::from_secs(0);
}

#[tokio::test]
async fn auto_with_single_local_bin_flashes_identified_component_or_rejects_mismatched_hardware() {
    let buds_img = synthetic_airoha_image(EXPECTED_EARBUDS_IMAGE_TYPE);
    let dongle_img = synthetic_airoha_image(EXPECTED_DONGLE_IMAGE_TYPE);
    let cancel = AtomicBool::new(false);
    let mut cb = |_| {};

    // Single dongle .bin + Auto with USB dongle attached -> dispatches directly to dongle flash
    // (opens RACE HID rather than failing mid-job demanding earbuds image).
    let race_opened = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let case_opened = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let transports = Arc::new(StubFirmwareTransports {
        has_dongle: true,
        has_case: true,
        dongle_link: 0,
        battery: [80, 85],
        race_opened: Arc::clone(&race_opened),
        case_opened: Arc::clone(&case_opened),
        clock: MockClock::new(),
        http: MockHttpClient::default(),
        rfcomm: MockRfcommConnector::default(),
    });
    let err = flash_razer_firmware(
        transports,
        None,
        RazerFlashTarget::Auto,
        Some(&dongle_img),
        &cancel,
        &mut cb,
    )
    .await
    .expect_err("stub race hid returns transport error");
    assert!(matches!(err, RazerFirmwareError::Transport(_)));
    assert_eq!(race_opened.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(case_opened.load(std::sync::atomic::Ordering::SeqCst), 0);

    // Single earbuds .bin + Auto with USB dongle attached and both buds linked -> dispatches
    // directly to earbuds HID relay (opens RACE HID without demanding dongle image).
    let race_opened = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let transports = Arc::new(StubFirmwareTransports {
        has_dongle: true,
        has_case: true,
        dongle_link: 3,
        battery: [80, 85],
        race_opened: Arc::clone(&race_opened),
        case_opened: Arc::clone(&case_opened),
        clock: MockClock::new(),
        http: MockHttpClient::default(),
        rfcomm: MockRfcommConnector::default(),
    });
    let err = flash_razer_firmware(
        transports,
        None,
        RazerFlashTarget::Auto,
        Some(&buds_img),
        &cancel,
        &mut cb,
    )
    .await
    .expect_err("stub race hid returns transport error");
    assert!(matches!(err, RazerFirmwareError::Transport(_)));
    assert_eq!(race_opened.load(std::sync::atomic::Ordering::SeqCst), 1);

    // Single dongle .bin + Auto without USB dongle -> rejects with InvalidArgs and zero opens.
    let race_opened = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let bt_only = Arc::new(StubFirmwareTransports {
        has_dongle: false,
        has_case: false,
        dongle_link: 0,
        battery: [90, 90],
        race_opened: Arc::clone(&race_opened),
        case_opened: Arc::clone(&case_opened),
        clock: MockClock::new(),
        http: MockHttpClient::default(),
        rfcomm: MockRfcommConnector::default(),
    });
    let err = flash_razer_firmware(
        bt_only,
        Some("00:11:22:33:44:55"),
        RazerFlashTarget::Auto,
        Some(&dongle_img),
        &cancel,
        &mut cb,
    )
    .await
    .expect_err("dongle image without usb dongle must fail with InvalidArgs");
    assert!(matches!(err, RazerFirmwareError::InvalidArgs(_)));
    assert_eq!(race_opened.load(std::sync::atomic::Ordering::SeqCst), 0);
}
