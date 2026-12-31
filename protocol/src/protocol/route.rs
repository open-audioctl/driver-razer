//! Razer 2.4 GHz / Bluetooth route tracking and stuck-2.4 GHz BLE recovery state machine.
//!
//! Instead of invoking `pactl` directly, [`reconcile_route`] emits a target endpoint ID for
//! `RpcEvent::route_changed` whenever the confirmed wireless link transitions between the USB
//! dongle, Bluetooth companion, and disconnected state.

use std::time::{Duration, Instant};

use open_audioctl_transport::Clock;

use crate::protocol::v4::{RazerProtocolError, RazerRoute, Stuck24gOutcome};

/// Cooldown after a completed recovery attempt (`Recovered` or `NotStuck`).
pub const RECOVERY_COOLDOWN: Duration = Duration::from_secs(30);

/// Shorter retry cooldown after a transient BLE GATT error (e.g. while `BlueZ` resolves services).
pub const TRANSIENT_RETRY_COOLDOWN: Duration = Duration::from_secs(6);

/// Maximum transient BLE errors per BT session before backing off until reconnect/resume.
pub const MAX_TRANSIENT_RETRIES: u8 = 3;

/// Settle delay after a BLE 2.4 GHz bounce before re-probing the USB dongle.
pub const RECOVERY_SETTLE: Duration = Duration::from_millis(650);

/// Background dongle link polling cadence while a USB 2.4 GHz dongle is attached.
pub const DONGLE_POLL_INTERVAL: Duration = Duration::from_secs(3);

/// Background battery polling cadence while a USB 2.4 GHz dongle is attached.
pub const BACKGROUND_BATTERY_INTERVAL: Duration = Duration::from_secs(30);

/// Outcome of probing the USB 2.4 GHz dongle link (`18/9A`).
///
/// Explicitly separates a confirmed zero link from a transient HID read/transport error so
/// transport hiccups never trigger bogus route drops or stuck-2.4 GHz recovery bounces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DongleLinkProbe {
    /// At least one earbud is confirmed linked to the 2.4 GHz dongle (`1`=L, `2`=R, `3`=both).
    Linked(u8),
    /// The dongle answered cleanly and confirmed zero earbuds are linked (`0`).
    ConfirmedZero,
    /// Probing the dongle failed due to HID I/O or protocol timeout/error.
    Error,
}

impl DongleLinkProbe {
    /// Return the confirmed link mask (`Some(0..=3)`) or `None` on probe error.
    #[must_use]
    pub const fn confirmed_mask(self) -> Option<u8> {
        match self {
            Self::Linked(mask) => Some(mask),
            Self::ConfirmedZero => Some(0),
            Self::Error => None,
        }
    }

    /// Return `true` when at least one earbud is linked to the dongle.
    #[must_use]
    pub const fn is_linked(self) -> bool {
        matches!(self, Self::Linked(_))
    }
}

/// Tracks whether the user intentionally switched the earbuds to Bluetooth so automatic
/// stuck-2.4 GHz recovery does not fight the user across the handover gap.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum UserBtSelection {
    /// User has not explicitly selected Bluetooth.
    #[default]
    None,
    /// User just requested `inputSource = bluetooth`; Bluetooth may not be connected yet.
    PendingConnect,
    /// Bluetooth was observed connected following the user's explicit switch.
    Connected,
}

/// Recovery guard state scoped to the active Bluetooth connection session.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RazerRecoveryState {
    /// Whether recovery already succeeded or concluded `NotStuck` in this BT session.
    pub attempted_for_current_bt_session: bool,
    /// Consecutive transient BLE errors in this BT session.
    pub failed_attempts_in_session: u8,
    /// Monotonic timestamp of the most recent recovery attempt.
    pub last_attempt_at: Option<Instant>,
    /// Whether the most recent recovery attempt ended in a transient error.
    pub last_attempt_failed: bool,
    /// Intentional user Bluetooth selection guard.
    pub user_bt: UserBtSelection,
}

/// Per-device route and stuck-2.4 GHz recovery tracker.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RazerRouteTracker {
    /// Most recently confirmed wireless route.
    pub last_route: Option<RazerRoute>,
    /// Most recently observed Bluetooth companion MAC address.
    pub last_bt_mac: Option<String>,
    /// Most recently confirmed dongle link bitmask (`0..=3`).
    pub last_dongle_link: Option<u8>,
    /// Timestamp of the last background battery poll.
    pub last_battery_poll: Option<Instant>,
    /// Automatic 2.4 GHz recovery guard state.
    pub recovery: RazerRecoveryState,
}

impl RazerRouteTracker {
    /// Record an explicit user switch to Bluetooth; survives the USB->BT handover gap.
    pub fn mark_user_selected_bt(&mut self) {
        self.recovery.user_bt = UserBtSelection::PendingConnect;
    }

    /// Clear the explicit user Bluetooth selection guard.
    pub fn clear_user_selected_bt(&mut self) {
        self.recovery.user_bt = UserBtSelection::None;
    }

    /// Record that the USB 2.4 GHz dongle link is active (`mask != 0`).
    ///
    /// Preserves [`UserBtSelection::PendingConnect`] during the brief USB->BT handover while the
    /// residual dongle link drops; clears it only on a genuine `0 -> non-zero` dongle reconnect.
    pub fn note_dongle_linked(&mut self) {
        let real_reconnect = self.last_dongle_link == Some(0);
        self.recovery.attempted_for_current_bt_session = false;
        self.recovery.failed_attempts_in_session = 0;
        self.recovery.last_attempt_failed = false;
        if real_reconnect {
            self.clear_user_selected_bt();
        }
    }

    /// Record that the Bluetooth companion is disconnected.
    ///
    /// Preserves [`UserBtSelection::PendingConnect`] across the gap before Bluetooth finishes
    /// connecting; clears once Bluetooth was actually observed [`UserBtSelection::Connected`].
    pub fn note_bt_disconnected(&mut self) {
        self.recovery.attempted_for_current_bt_session = false;
        self.recovery.failed_attempts_in_session = 0;
        self.recovery.last_attempt_failed = false;
        if self.recovery.user_bt == UserBtSelection::Connected {
            self.clear_user_selected_bt();
        }
    }

    /// Reset recovery cooldowns and battery poll timestamp after system suspend/resume.
    pub fn note_system_resume(&mut self) {
        self.recovery.attempted_for_current_bt_session = false;
        self.recovery.failed_attempts_in_session = 0;
        self.recovery.last_attempt_at = None;
        self.recovery.last_attempt_failed = false;
        self.last_battery_poll = None;
    }

    /// Return `true` when enough time has elapsed for a background battery refresh.
    #[must_use]
    pub fn should_poll_battery(&self, now: Instant) -> bool {
        self.last_battery_poll
            .is_none_or(|prev| now.saturating_duration_since(prev) >= BACKGROUND_BATTERY_INTERVAL)
    }

    /// Return `true` when automatic BLE recovery of a stuck 2.4 GHz earbud is permitted at `now`.
    #[must_use]
    pub fn should_attempt_24g_recovery(&self, now: Instant) -> bool {
        if self.recovery.user_bt != UserBtSelection::None
            || self.recovery.attempted_for_current_bt_session
        {
            return false;
        }
        let cooldown = if self.recovery.last_attempt_failed {
            TRANSIENT_RETRY_COOLDOWN
        } else {
            RECOVERY_COOLDOWN
        };
        self.recovery
            .last_attempt_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= cooldown)
    }

    /// Record the outcome of one BLE stuck-2.4 GHz recovery attempt at `now`.
    pub fn record_recovery_outcome(
        &mut self,
        now: Instant,
        result: &Result<Stuck24gOutcome, RazerProtocolError>,
    ) {
        self.recovery.last_attempt_at = Some(now);
        match result {
            Ok(Stuck24gOutcome::Recovered | Stuck24gOutcome::NotStuck) => {
                self.recovery.attempted_for_current_bt_session = true;
                self.recovery.failed_attempts_in_session = 0;
                self.recovery.last_attempt_failed = false;
            }
            Err(_) => {
                self.recovery.failed_attempts_in_session =
                    self.recovery.failed_attempts_in_session.saturating_add(1);
                self.recovery.last_attempt_failed = true;
                if self.recovery.failed_attempts_in_session >= MAX_TRANSIENT_RETRIES {
                    self.recovery.attempted_for_current_bt_session = true;
                }
            }
        }
    }
}

/// Confirmed endpoint identifiers bound to the active Razer device instance.
#[derive(Debug, Clone, Copy, Default)]
pub struct RouteEndpoints<'a> {
    /// Confirmed USB 2.4 GHz dongle `endpointId` when attached.
    pub usb_endpoint_id: Option<&'a str>,
    /// Confirmed Bluetooth `endpointId` when connected.
    pub bt_endpoint_id: Option<&'a str>,
    /// Connected Bluetooth MAC address for BLE stuck-2.4 GHz recovery.
    pub bt_mac: Option<&'a str>,
}

/// Outcome returned by [`reconcile_route`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteReconcileOutcome {
    /// Final dongle link probe status after any settle or recovery step.
    pub link_probe: DongleLinkProbe,
    /// Current active wireless route (unchanged when `link_probe == DongleLinkProbe::Error`).
    pub route: Option<RazerRoute>,
    /// When `Some(target)`, the driver should emit `RpcEvent::route_changed(device_id, target)`.
    pub route_changed: Option<Option<String>>,
    /// Whether BLE stuck-2.4 GHz recovery triggered and bounced the earbuds.
    pub recovered: bool,
}

/// Attempt automatic BLE recovery when the dongle reports [`DongleLinkProbe::ConfirmedZero`]
/// while the earbuds are connected over Bluetooth.
///
/// Never runs on [`DongleLinkProbe::Error`], never overrides [`UserBtSelection::PendingConnect`]
/// or [`UserBtSelection::Connected`], and honors [`RECOVERY_COOLDOWN`] / [`TRANSIENT_RETRY_COOLDOWN`].
#[expect(
    clippy::too_many_arguments,
    reason = "dependency-injected probes, clock, and settle duration for deterministic async tests"
)]
pub async fn maybe_recover_stuck_24g<FProbe, FutProbe, FRecover, FutRecover>(
    tracker: &mut RazerRouteTracker,
    clock: &dyn Clock,
    probe: DongleLinkProbe,
    bt_mac: Option<&str>,
    probe_dongle_link: &mut FProbe,
    recover_stuck_24g: &mut FRecover,
    recovery_settle: Duration,
    now: Instant,
) -> (DongleLinkProbe, bool)
where
    FProbe: FnMut() -> FutProbe,
    FutProbe: Future<Output = DongleLinkProbe>,
    FRecover: FnMut(String) -> FutRecover,
    FutRecover: Future<Output = Result<Stuck24gOutcome, RazerProtocolError>>,
{
    match probe {
        DongleLinkProbe::Linked(mask) => {
            tracker.note_dongle_linked();
            return (DongleLinkProbe::Linked(mask), false);
        }
        DongleLinkProbe::Error => {
            return (DongleLinkProbe::Error, false);
        }
        DongleLinkProbe::ConfirmedZero => {}
    }

    let Some(mac) = bt_mac else {
        tracker.note_bt_disconnected();
        return (DongleLinkProbe::ConfirmedZero, false);
    };

    if tracker.recovery.user_bt == UserBtSelection::PendingConnect {
        tracker.recovery.user_bt = UserBtSelection::Connected;
    }

    if tracker.should_attempt_24g_recovery(now) {
        let outcome = recover_stuck_24g(mac.to_owned()).await;
        tracker.record_recovery_outcome(now, &outcome);
        if matches!(outcome, Ok(Stuck24gOutcome::Recovered)) {
            if !recovery_settle.is_zero() {
                clock.sleep(recovery_settle).await;
            }
            let after = probe_dongle_link().await;
            if after.is_linked() {
                tracker.note_dongle_linked();
            }
            return (after, true);
        }
    }

    (DongleLinkProbe::ConfirmedZero, false)
}

/// Reconcile the Razer USB 2.4 GHz dongle and Bluetooth companion state and compute any
/// `RpcEvent::route_changed` notification to emit to `open-audioctld`.
///
/// A [`DongleLinkProbe::Error`] leaves `last_route` and `last_dongle_link` untouched and emits
/// no `route_changed` event so transient HID timeouts never drop audio routing.
#[expect(
    clippy::too_many_arguments,
    reason = "dependency-injected probes, clock, and settle durations for deterministic async tests"
)]
pub async fn reconcile_route<FProbe, FutProbe, FRecover, FutRecover>(
    tracker: &mut RazerRouteTracker,
    clock: &dyn Clock,
    endpoints: RouteEndpoints<'_>,
    mut probe_dongle_link: FProbe,
    mut recover_stuck_24g: FRecover,
    bt_disconnect_settle: Duration,
    recovery_settle: Duration,
    now: Instant,
) -> RouteReconcileOutcome
where
    FProbe: FnMut() -> FutProbe,
    FutProbe: Future<Output = DongleLinkProbe>,
    FRecover: FnMut(String) -> FutRecover,
    FutRecover: Future<Output = Result<Stuck24gOutcome, RazerProtocolError>>,
{
    if let Some(mac) = endpoints.bt_mac {
        tracker.last_bt_mac = Some(mac.to_owned());
    }
    let prev_route = tracker.last_route;

    let mut link_probe = probe_dongle_link().await;
    if link_probe == DongleLinkProbe::ConfirmedZero
        && endpoints.bt_mac.is_none()
        && prev_route == Some(RazerRoute::Bluetooth)
    {
        if !bt_disconnect_settle.is_zero() {
            clock.sleep(bt_disconnect_settle).await;
        }
        link_probe = probe_dongle_link().await;
    }

    let (link_probe, recovered) = maybe_recover_stuck_24g(
        tracker,
        clock,
        link_probe,
        endpoints.bt_mac,
        &mut probe_dongle_link,
        &mut recover_stuck_24g,
        recovery_settle,
        now,
    )
    .await;

    match link_probe {
        DongleLinkProbe::Error => RouteReconcileOutcome {
            link_probe,
            route: tracker.last_route,
            route_changed: None,
            recovered,
        },
        DongleLinkProbe::Linked(mask) => {
            let new_route = Some(RazerRoute::UsbDongle);
            let route_changed = if prev_route == new_route {
                None
            } else {
                endpoints.usb_endpoint_id.map(|ep| Some(ep.to_owned()))
            };
            tracker.last_route = new_route;
            tracker.last_dongle_link = Some(mask);
            RouteReconcileOutcome {
                link_probe,
                route: new_route,
                route_changed,
                recovered,
            }
        }
        DongleLinkProbe::ConfirmedZero => {
            let (new_route, target_ep) = if endpoints.bt_mac.is_some() {
                (
                    Some(RazerRoute::Bluetooth),
                    endpoints.bt_endpoint_id.map(str::to_owned),
                )
            } else {
                (None, None)
            };
            let route_changed = if prev_route == new_route {
                None
            } else if new_route.is_some() {
                target_ep.map(Some)
            } else {
                Some(None)
            };
            tracker.last_route = new_route;
            tracker.last_dongle_link = Some(0);
            RouteReconcileOutcome {
                link_probe,
                route: new_route,
                route_changed,
                recovered,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use open_audioctl_transport::mock::MockClock;

    use super::*;

    const USB_EP: &str = "usb:1532:0a61:1-1:if3";
    const BT_EP: &str = "bt:00:11:22:33:44:55";
    const BT_MAC: &str = "00:11:22:33:44:55";

    fn dual_endpoints() -> RouteEndpoints<'static> {
        RouteEndpoints {
            usb_endpoint_id: Some(USB_EP),
            bt_endpoint_id: Some(BT_EP),
            bt_mac: Some(BT_MAC),
        }
    }

    fn usb_only_endpoints() -> RouteEndpoints<'static> {
        RouteEndpoints {
            usb_endpoint_id: Some(USB_EP),
            bt_endpoint_id: None,
            bt_mac: None,
        }
    }

    #[tokio::test]
    async fn probe_error_is_distinct_from_confirmed_zero_and_never_drops_route() {
        let clock = MockClock::new();
        let mut tracker = RazerRouteTracker {
            last_route: Some(RazerRoute::UsbDongle),
            last_dongle_link: Some(3),
            ..Default::default()
        };
        let recover_calls = Arc::new(Mutex::new(0usize));
        let rc = Arc::clone(&recover_calls);

        let err_out = reconcile_route(
            &mut tracker,
            &clock,
            dual_endpoints(),
            || async { DongleLinkProbe::Error },
            move |_| {
                *rc.lock().expect("lock") += 1;
                async { Ok(Stuck24gOutcome::Recovered) }
            },
            Duration::ZERO,
            Duration::ZERO,
            clock.now(),
        )
        .await;

        assert_eq!(err_out.link_probe, DongleLinkProbe::Error);
        assert_eq!(err_out.route, Some(RazerRoute::UsbDongle));
        assert_eq!(err_out.route_changed, None);
        assert_eq!(*recover_calls.lock().expect("lock"), 0);
        assert_eq!(tracker.last_dongle_link, Some(3));

        // ConfirmedZero when no BT emits RouteChanged(None).
        let zero_out = reconcile_route(
            &mut tracker,
            &clock,
            usb_only_endpoints(),
            || async { DongleLinkProbe::ConfirmedZero },
            |_| async { Ok(Stuck24gOutcome::NotStuck) },
            Duration::ZERO,
            Duration::ZERO,
            clock.now(),
        )
        .await;
        assert_eq!(zero_out.link_probe, DongleLinkProbe::ConfirmedZero);
        assert_eq!(zero_out.route, None);
        assert_eq!(zero_out.route_changed, Some(None));
        assert_eq!(tracker.last_dongle_link, Some(0));
    }

    #[tokio::test]
    async fn switches_usb_to_bt_and_back_with_route_changed_events() {
        let clock = MockClock::new();
        let mut tracker = RazerRouteTracker {
            last_route: Some(RazerRoute::UsbDongle),
            last_dongle_link: Some(3),
            ..Default::default()
        };

        let to_bt = reconcile_route(
            &mut tracker,
            &clock,
            dual_endpoints(),
            || async { DongleLinkProbe::ConfirmedZero },
            |_| async { Ok(Stuck24gOutcome::NotStuck) },
            Duration::ZERO,
            Duration::ZERO,
            clock.now(),
        )
        .await;
        assert_eq!(to_bt.route, Some(RazerRoute::Bluetooth));
        assert_eq!(to_bt.route_changed, Some(Some(BT_EP.to_owned())));

        // Repeating same state emits no duplicate route_changed event.
        let same_bt = reconcile_route(
            &mut tracker,
            &clock,
            dual_endpoints(),
            || async { DongleLinkProbe::ConfirmedZero },
            |_| async { Ok(Stuck24gOutcome::NotStuck) },
            Duration::ZERO,
            Duration::ZERO,
            clock.now(),
        )
        .await;
        assert_eq!(same_bt.route_changed, None);

        // Returning to USB emits route_changed to USB endpoint.
        let to_usb = reconcile_route(
            &mut tracker,
            &clock,
            dual_endpoints(),
            || async { DongleLinkProbe::Linked(3) },
            |_| async { Ok(Stuck24gOutcome::NotStuck) },
            Duration::ZERO,
            Duration::ZERO,
            clock.now(),
        )
        .await;
        assert_eq!(to_usb.route, Some(RazerRoute::UsbDongle));
        assert_eq!(to_usb.route_changed, Some(Some(USB_EP.to_owned())));
    }

    #[tokio::test]
    async fn recovers_stuck_24g_bud_once_and_respects_intentional_bt() {
        let clock = MockClock::new();
        let mut tracker = RazerRouteTracker::default();
        let t0 = clock.now();

        let probes = Arc::new(Mutex::new(vec![
            DongleLinkProbe::Linked(1),
            DongleLinkProbe::ConfirmedZero,
        ]));
        let recover_calls = Arc::new(Mutex::new(0usize));
        let probes_c = Arc::clone(&probes);
        let recover_c = Arc::clone(&recover_calls);

        let res = reconcile_route(
            &mut tracker,
            &clock,
            dual_endpoints(),
            move || {
                let v = probes_c
                    .lock()
                    .expect("lock")
                    .pop()
                    .unwrap_or(DongleLinkProbe::ConfirmedZero);
                async move { v }
            },
            move |_| {
                *recover_c.lock().expect("lock") += 1;
                async { Ok(Stuck24gOutcome::Recovered) }
            },
            Duration::ZERO,
            Duration::ZERO,
            t0,
        )
        .await;
        assert_eq!(*recover_calls.lock().expect("lock"), 1);
        assert!(res.recovered);
        assert_eq!(res.route, Some(RazerRoute::UsbDongle));
        assert_eq!(res.route_changed, Some(Some(USB_EP.to_owned())));

        let t1 = t0 + RECOVERY_COOLDOWN + Duration::from_secs(1);
        let recover_calls2 = Arc::new(Mutex::new(0usize));
        for step in 0..3 {
            let rc = Arc::clone(&recover_calls2);
            reconcile_route(
                &mut tracker,
                &clock,
                dual_endpoints(),
                || async { DongleLinkProbe::ConfirmedZero },
                move |_| {
                    *rc.lock().expect("lock") += 1;
                    async { Ok(Stuck24gOutcome::NotStuck) }
                },
                Duration::ZERO,
                Duration::ZERO,
                t1 + Duration::from_secs(step * 40),
            )
            .await;
        }
        assert_eq!(*recover_calls2.lock().expect("lock"), 1);
        assert_eq!(tracker.last_route, Some(RazerRoute::Bluetooth));

        tracker.note_bt_disconnected();
        tracker.mark_user_selected_bt();
        let recover_calls3 = Arc::new(Mutex::new(0usize));
        let rc3 = Arc::clone(&recover_calls3);
        reconcile_route(
            &mut tracker,
            &clock,
            dual_endpoints(),
            || async { DongleLinkProbe::ConfirmedZero },
            move |_| {
                *rc3.lock().expect("lock") += 1;
                async { Ok(Stuck24gOutcome::Recovered) }
            },
            Duration::ZERO,
            Duration::ZERO,
            t1 + Duration::from_secs(200),
        )
        .await;
        assert_eq!(*recover_calls3.lock().expect("lock"), 0);
    }

    #[tokio::test]
    async fn retries_transient_ble_errors_up_to_cap_and_resets_on_resume() {
        let clock = MockClock::new();
        let mut tracker = RazerRouteTracker::default();
        let t0 = clock.now();
        let calls = Arc::new(Mutex::new(0usize));

        let c1 = Arc::clone(&calls);
        reconcile_route(
            &mut tracker,
            &clock,
            dual_endpoints(),
            || async { DongleLinkProbe::ConfirmedZero },
            move |_| {
                *c1.lock().expect("lock") += 1;
                async { Err(RazerProtocolError::Timeout("gatt resolving".to_owned())) }
            },
            Duration::ZERO,
            Duration::ZERO,
            t0,
        )
        .await;
        assert_eq!(*calls.lock().expect("lock"), 1);

        // Within transient cooldown (2s < 6s): skipped.
        let c2 = Arc::clone(&calls);
        reconcile_route(
            &mut tracker,
            &clock,
            dual_endpoints(),
            || async { DongleLinkProbe::ConfirmedZero },
            move |_| {
                *c2.lock().expect("lock") += 1;
                async { Err(RazerProtocolError::Timeout("gatt resolving".to_owned())) }
            },
            Duration::ZERO,
            Duration::ZERO,
            t0 + Duration::from_secs(2),
        )
        .await;
        assert_eq!(*calls.lock().expect("lock"), 1);

        // Retries 2 and 3 hit MAX_TRANSIENT_RETRIES, then 4th is capped.
        for step in 1..=3 {
            let cs = Arc::clone(&calls);
            reconcile_route(
                &mut tracker,
                &clock,
                dual_endpoints(),
                || async { DongleLinkProbe::ConfirmedZero },
                move |_| {
                    *cs.lock().expect("lock") += 1;
                    async { Err(RazerProtocolError::Timeout("gatt resolving".to_owned())) }
                },
                Duration::ZERO,
                Duration::ZERO,
                t0 + TRANSIENT_RETRY_COOLDOWN * step,
            )
            .await;
        }
        assert_eq!(
            *calls.lock().expect("lock"),
            usize::from(MAX_TRANSIENT_RETRIES)
        );

        // After host resume from suspend, recovery guard resets cleanly.
        tracker.note_system_resume();
        let c_resume = Arc::clone(&calls);
        reconcile_route(
            &mut tracker,
            &clock,
            dual_endpoints(),
            || async { DongleLinkProbe::ConfirmedZero },
            move |_| {
                *c_resume.lock().expect("lock") += 1;
                async { Ok(Stuck24gOutcome::NotStuck) }
            },
            Duration::ZERO,
            Duration::ZERO,
            t0 + Duration::from_secs(25),
        )
        .await;
        assert_eq!(
            *calls.lock().expect("lock"),
            usize::from(MAX_TRANSIENT_RETRIES) + 1
        );
    }

    #[tokio::test]
    async fn user_selected_bt_survives_handover_gap_and_clears_after_bt_disconnect_or_real_reconnect()
     {
        let clock = MockClock::new();
        let mut tracker = RazerRouteTracker {
            last_dongle_link: Some(3),
            ..Default::default()
        };
        tracker.mark_user_selected_bt();
        let t0 = clock.now();
        let calls = Arc::new(Mutex::new(0usize));

        // 1. Residual dongle link during USB->BT handover does not clear user BT selection.
        let c1 = Arc::clone(&calls);
        reconcile_route(
            &mut tracker,
            &clock,
            usb_only_endpoints(),
            || async { DongleLinkProbe::Linked(3) },
            move |_| {
                *c1.lock().expect("lock") += 1;
                async { Ok(Stuck24gOutcome::Recovered) }
            },
            Duration::ZERO,
            Duration::ZERO,
            t0,
        )
        .await;
        assert_eq!(tracker.recovery.user_bt, UserBtSelection::PendingConnect);

        // 2. Dongle dropped, BT not yet connected: still preserved.
        reconcile_route(
            &mut tracker,
            &clock,
            usb_only_endpoints(),
            || async { DongleLinkProbe::ConfirmedZero },
            |_| async { Ok(Stuck24gOutcome::Recovered) },
            Duration::ZERO,
            Duration::ZERO,
            t0 + Duration::from_secs(1),
        )
        .await;
        assert_eq!(tracker.recovery.user_bt, UserBtSelection::PendingConnect);

        // 3. BT connects: recovery must NOT fire, and BT connection is recorded.
        let c3 = Arc::clone(&calls);
        reconcile_route(
            &mut tracker,
            &clock,
            dual_endpoints(),
            || async { DongleLinkProbe::ConfirmedZero },
            move |_| {
                *c3.lock().expect("lock") += 1;
                async { Ok(Stuck24gOutcome::Recovered) }
            },
            Duration::ZERO,
            Duration::ZERO,
            t0 + Duration::from_secs(2),
        )
        .await;
        assert_eq!(*calls.lock().expect("lock"), 0);
        assert_eq!(tracker.recovery.user_bt, UserBtSelection::Connected);

        // 4. Subsequent real BT disconnect clears user BT selection.
        reconcile_route(
            &mut tracker,
            &clock,
            usb_only_endpoints(),
            || async { DongleLinkProbe::ConfirmedZero },
            |_| async { Ok(Stuck24gOutcome::Recovered) },
            Duration::ZERO,
            Duration::ZERO,
            t0 + Duration::from_secs(3),
        )
        .await;
        assert_eq!(tracker.recovery.user_bt, UserBtSelection::None);

        // 5. Real 0 -> 3 dongle reconnect also clears user BT selection.
        tracker.mark_user_selected_bt();
        reconcile_route(
            &mut tracker,
            &clock,
            usb_only_endpoints(),
            || async { DongleLinkProbe::Linked(3) },
            |_| async { Ok(Stuck24gOutcome::Recovered) },
            Duration::ZERO,
            Duration::ZERO,
            t0 + Duration::from_secs(4),
        )
        .await;
        assert_eq!(tracker.recovery.user_bt, UserBtSelection::None);
    }
}
