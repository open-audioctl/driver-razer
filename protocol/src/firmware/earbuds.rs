//! Earbud firmware transfers over USB HID relay or Bluetooth SPP.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use open_audioctl_airoha::{
    AirohaError, AirohaImageInfo, FotaProgressUpdate, RaceLink, ReconnectLinkFn, SppRaceLink,
    TwsRhoFotaConfig, run_tws_rho_fota,
};
use open_audioctl_transport::RfcommConnector;

use crate::models::{RAZER_SPP_FALLBACK_CHANNEL, RAZER_SPP_UUID};
use crate::protocol::read_firmware_versions_usb;

use super::hid_relay::{RazerHidRaceLink, run_hid_relay_tws_fota};
use super::{
    MIN_EARBUD_BATTERY_PCT, RazerComponentKind, RazerFirmwareError, RazerFirmwareProgressFn,
    RazerFirmwareTransports, ensure_earbud_battery, map_airoha_progress,
};

pub(super) async fn flash_earbuds_best_transport(
    transports: Arc<dyn RazerFirmwareTransports>,
    bt_address: Option<&str>,
    image: &[u8],
    info: &AirohaImageInfo,
    cancel: &AtomicBool,
    on_progress: &mut RazerFirmwareProgressFn<'_>,
) -> Result<(), RazerFirmwareError> {
    if transports.has_dongle()
        && let Ok(mut hid) = transports.open_dongle_v4_hid().await
        && let Ok(live) = read_firmware_versions_usb(hid.as_mut(), transports.clock()).await
        && live.dongle_link == Some(3)
    {
        ensure_earbud_battery(&live)?;
        return flash_earbuds_hid_relay(transports.as_ref(), image, info, cancel, on_progress)
            .await;
    }
    if let Some(bt) = bt_address {
        return flash_earbuds_spp(transports, bt, image, cancel, on_progress).await;
    }
    Err(RazerFirmwareError::Precondition(
        "connect both earbuds to 2.4 GHz dongle or over bluetooth".to_owned(),
    ))
}

pub(super) async fn flash_earbuds_hid_relay(
    transports: &dyn RazerFirmwareTransports,
    image: &[u8],
    info: &AirohaImageInfo,
    cancel: &AtomicBool,
    on_progress: &mut RazerFirmwareProgressFn<'_>,
) -> Result<(), RazerFirmwareError> {
    let hid = transports.open_dongle_race_hid().await?;
    let mut link = RazerHidRaceLink::new(hid);
    link.drain_stale_device_reports().await;
    run_hid_relay_tws_fota(
        &mut link,
        transports.clock(),
        image,
        info.sdk_version.as_deref(),
        MIN_EARBUD_BATTERY_PCT,
        cancel,
        on_progress,
    )
    .await
}

async fn connect_razer_spp(
    rfcomm: &dyn RfcommConnector,
    bt_address: &str,
) -> Result<Box<dyn RaceLink>, AirohaError> {
    let channel = rfcomm
        .resolve_channel(bt_address, RAZER_SPP_UUID)
        .await
        .unwrap_or(RAZER_SPP_FALLBACK_CHANNEL);
    let stream = rfcomm.connect(bt_address, channel).await?;
    Ok(Box::new(SppRaceLink::from_boxed(stream)))
}

pub(super) async fn flash_earbuds_spp(
    transports: Arc<dyn RazerFirmwareTransports>,
    bt_address: &str,
    image: &[u8],
    cancel: &AtomicBool,
    on_progress: &mut RazerFirmwareProgressFn<'_>,
) -> Result<(), RazerFirmwareError> {
    let link = connect_razer_spp(transports.rfcomm(), bt_address).await?;
    let t_reconnect = Arc::clone(&transports);
    let bt_owned = bt_address.to_owned();
    let reconnect: ReconnectLinkFn = Box::new(move || {
        let t = Arc::clone(&t_reconnect);
        let addr = bt_owned.clone();
        Box::pin(async move {
            t.clock().sleep(Duration::from_secs(3)).await;
            connect_razer_spp(t.rfcomm(), &addr).await
        })
    });
    let cfg = TwsRhoFotaConfig {
        min_transfer_battery_pct: MIN_EARBUD_BATTERY_PCT,
        min_commit_battery_pct: MIN_EARBUD_BATTERY_PCT,
        pages_per_packet: 2,
    };
    let mut mapped = |u: FotaProgressUpdate| {
        on_progress(map_airoha_progress(u, RazerComponentKind::Earbuds, 2));
    };
    run_tws_rho_fota(
        link,
        transports.clock(),
        image,
        &cfg,
        reconnect,
        cancel,
        &mut mapped,
    )
    .await?;
    Ok(())
}
