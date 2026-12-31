//! Background 2.4 GHz USB dongle link-recovery monitor task and manual recovery action.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use open_audioctl_contract::{
    ActionInput, ContractError, EventSink, MatchedDevice, ResolvedCatalog, RpcEvent,
};
use open_audioctl_driver_runtime::ProgressSink;
use open_audioctl_razer::{
    DONGLE_POLL_INTERVAL, DongleLinkProbe, EarbudBattery, RECOVERY_SETTLE, RazerRoute,
    RouteEndpoints, Stuck24gOutcome, probe_dongle_link_and_battery_hid, probe_dongle_link_hid,
    reconcile_route, recover_stuck_24g_over_ble,
};
use tokio::sync::Notify;

use crate::session::{RazerSession, SessionShared};
use crate::snapshots::map_protocol_error;
use crate::transports::{RazerTransportProvider, ResolvedEndpoints};

impl RazerSession {
    pub(crate) fn sync_background_monitor(&mut self) {
        if !self.enable_background_poll {
            return;
        }
        if self
            .monitor_task
            .as_ref()
            .is_some_and(tokio::task::JoinHandle::is_finished)
        {
            self.monitor_task = None;
            self.monitor_stop = None;
        }
        let has_dongle = self.endpoints().usb_endpoint_id.is_some();
        if has_dongle && self.monitor_task.is_none() {
            let stop = Arc::new(Notify::new());
            let stop_c = Arc::clone(&stop);
            let device_id = self.descriptor.id.clone();
            let matched = Arc::clone(&self.matched);
            let provider = Arc::clone(&self.provider);
            let events = self.events.clone();
            let shared = Arc::clone(&self.shared);
            let progress = self.progress.clone();
            let handle = tokio::spawn(async move {
                run_dongle_monitor_loop(
                    device_id, matched, provider, events, shared, progress, stop_c,
                )
                .await;
            });
            self.monitor_stop = Some(stop);
            self.monitor_task = Some(handle);
        } else if !has_dongle {
            self.stop_background_monitor();
        }
    }

    pub(crate) fn stop_background_monitor(&mut self) {
        if let Some(stop) = self.monitor_stop.take() {
            stop.notify_waiters();
        }
        if let Some(handle) = self.monitor_task.take() {
            handle.abort();
        }
    }

    pub(crate) async fn handle_recover_24g(
        &self,
        ep: &ResolvedEndpoints,
        args: &ActionInput,
        view: &ResolvedCatalog<'_>,
    ) -> Result<(), ContractError> {
        let Some(bt_mac) = ep.bt_mac.as_deref() else {
            return Err(ContractError::read_only("recover_24g"));
        };
        if ep.usb_endpoint_id.is_none() || self.progress.snapshot().state.is_active() {
            return Err(ContractError::read_only("recover_24g"));
        }
        if args.option.is_some() || args.local_file.is_some() {
            return Err(ContractError::invalid_args(
                "recover_24g accepts no arguments",
            ));
        }
        let mut ble = self
            .provider
            .open_v4_ble(bt_mac)
            .await
            .map_err(|err| map_protocol_error(&err, view))?;
        let outcome = recover_stuck_24g_over_ble(ble.as_mut(), self.provider.clock_ref())
            .await
            .map_err(|err| map_protocol_error(&err, view))?;
        if outcome == Stuck24gOutcome::Recovered {
            {
                let mut guard = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
                guard.tracker.clear_user_selected_bt();
                guard.tracker.note_dongle_linked();
                guard.tracker.last_route = Some(RazerRoute::UsbDongle);
            }
            if let Some(usb_ep) = ep.usb_endpoint_id.clone() {
                self.events.emit(RpcEvent::route_changed(
                    self.descriptor.id.clone(),
                    Some(usb_ep),
                ));
            }
        }
        self.events
            .emit(RpcEvent::overview_changed(self.descriptor.id.clone()));
        Ok(())
    }
}

async fn run_dongle_monitor_loop(
    device_id: String,
    matched: Arc<Mutex<MatchedDevice>>,
    provider: Arc<RazerTransportProvider>,
    events: EventSink,
    shared: Arc<Mutex<SessionShared>>,
    progress: ProgressSink,
    stop: Arc<Notify>,
) {
    let mut interval = tokio::time::interval(DONGLE_POLL_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // First tick completes immediately; wait one interval before starting periodic polling.
    interval.tick().await;

    loop {
        tokio::select! {
            () = stop.notified() => break,
            _ = interval.tick() => {
                if progress.snapshot().state.is_active() {
                    continue;
                }
                let ep = {
                    let guard = matched.lock().unwrap_or_else(PoisonError::into_inner);
                    ResolvedEndpoints::from_matched(&guard)
                };
                if ep.usb_endpoint_id.is_none() {
                    break;
                }
                poll_dongle_once(&device_id, &ep, &provider, &events, &shared).await;
            }
        }
    }
}

async fn poll_dongle_once(
    device_id: &str,
    ep: &ResolvedEndpoints,
    provider: &RazerTransportProvider,
    events: &EventSink,
    shared: &Arc<Mutex<SessionShared>>,
) {
    let now = Instant::now();
    let (mut tracker, poll_bat) = {
        let guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
        (
            guard.tracker.clone(),
            guard.tracker.should_poll_battery(now),
        )
    };
    let prev_link = tracker.last_dongle_link;
    let polled_bat = Arc::new(Mutex::new(None::<EarbudBattery>));
    let first_probe = Arc::new(std::sync::atomic::AtomicBool::new(true));

    let route_ep = RouteEndpoints {
        usb_endpoint_id: ep.usb_endpoint_id.as_deref(),
        bt_endpoint_id: ep
            .bt_connected
            .then_some(ep.bt_endpoint_id.as_deref())
            .flatten(),
        bt_mac: ep.bt_connected.then_some(ep.bt_mac.as_deref()).flatten(),
    };

    let outcome = reconcile_route(
        &mut tracker,
        provider.clock_ref(),
        route_ep,
        || {
            let with_bat = first_probe.swap(false, Ordering::Relaxed) && poll_bat;
            let bat_slot = Arc::clone(&polled_bat);
            async move {
                let Ok(mut hid) = provider.open_v4_hid().await else {
                    return DongleLinkProbe::Error;
                };
                if with_bat {
                    let (probe, bat) =
                        probe_dongle_link_and_battery_hid(hid.as_mut(), provider.clock_ref()).await;
                    if let Ok(mut g) = bat_slot.lock() {
                        *g = Some(bat);
                    }
                    probe
                } else {
                    probe_dongle_link_hid(hid.as_mut(), provider.clock_ref()).await
                }
            }
        },
        |mac| async move {
            let mut ble = provider.open_v4_ble(&mac).await?;
            recover_stuck_24g_over_ble(ble.as_mut(), provider.clock_ref()).await
        },
        Duration::from_millis(450),
        RECOVERY_SETTLE,
        now,
    )
    .await;

    let mut overview_dirty = prev_link != tracker.last_dongle_link;
    let fresh_bat = polled_bat
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    {
        let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
        guard.tracker = tracker;
        if let Some(bat) = fresh_bat {
            let (_, next_cache, changed) = bat.merge_with_cached(guard.battery_cache);
            guard.battery_cache = next_cache;
            guard.tracker.last_battery_poll = Some(now);
            overview_dirty |= changed;
        }
    }

    if let Some(target_ep) = outcome.route_changed {
        events.emit(RpcEvent::route_changed(device_id.to_owned(), target_ep));
    }
    if overview_dirty {
        events.emit(RpcEvent::overview_changed(device_id.to_owned()));
    }
}
