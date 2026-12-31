//! Firmware transfers to the USB dongle and charging case.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use open_audioctl_airoha::{FotaMode, FotaProgressUpdate, SingleFotaConfig, run_single_fota};
use open_audioctl_transport::{BoxFuture, HidTransport};

use super::case::flash_charging_case;
use super::hid_relay::RazerHidRaceLink;
use super::{
    RazerComponentKind, RazerFirmwareError, RazerFirmwareProgressFn, RazerFirmwareTransports,
    map_airoha_progress,
};

pub(super) async fn flash_dongle_usb(
    transports: &dyn RazerFirmwareTransports,
    image: &[u8],
    cancel: &AtomicBool,
    on_progress: &mut RazerFirmwareProgressFn<'_>,
) -> Result<(), RazerFirmwareError> {
    let hid = transports.open_dongle_race_hid().await?;
    let mut link = RazerHidRaceLink::new(hid);
    link.drain_stale_device_reports().await;
    link.set_recipient(0x00);
    let cfg = SingleFotaConfig {
        fota_mode: FotaMode::Active,
        pages_per_packet: 2,
        window_size: 4,
        pacing_ms: 0,
        resumable: false,
        run_sdk_probe: true,
        commit_expects_cmd_type: false,
        commit_payload: Vec::new(),
        cancel_payload: Vec::new(),
        min_battery_pct: None,
    };
    let mut mapped = |u: FotaProgressUpdate| {
        on_progress(map_airoha_progress(u, RazerComponentKind::Dongle, 1));
    };
    run_single_fota(
        &mut link,
        transports.clock(),
        image,
        &cfg,
        cancel,
        &mut mapped,
    )
    .await?;
    Ok(())
}

pub(super) async fn flash_case_usb(
    transports: Arc<dyn RazerFirmwareTransports>,
    image: &[u8],
    cancel: &AtomicBool,
    on_progress: &mut RazerFirmwareProgressFn<'_>,
) -> Result<(), RazerFirmwareError> {
    if !transports.has_case() {
        return Err(RazerFirmwareError::Precondition(
            "charging case not connected over usb".to_owned(),
        ));
    }
    let t_open = Arc::clone(&transports);
    let mut opener = move || {
        let t = Arc::clone(&t_open);
        Box::pin(async move { t.open_case_hid().await })
            as BoxFuture<'static, Result<Box<dyn HidTransport>, RazerFirmwareError>>
    };
    flash_charging_case(&mut opener, transports.clock(), image, cancel, on_progress).await?;
    transports.clock().sleep(Duration::from_secs(2)).await;
    Ok(())
}
