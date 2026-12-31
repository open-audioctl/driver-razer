//! Per-device [`AudioDeviceSession`] implementation for Razer Hammerhead V3 `HyperSpeed`.

use std::sync::{Arc, Mutex, PoisonError};

use open_audioctl_contract::{
    ActionInput, AudioDeviceSession, BoxFuture, Confirmation, ContractError, ContractErrorCode,
    Control, ControlValue, DeviceDescriptor, DeviceSnapshot, EventSink, Locale, LocaleCatalog,
    MatchedDevice, Metric, ResolvedCatalog, RpcEvent, SectionSnapshot, Snapshot, validate,
};
use open_audioctl_driver_runtime::{
    ActiveJobTracker, CancelFlag, FirmwareCheckCache, ProgressSink,
};
use open_audioctl_razer::{
    AncMode, CachedEarbudBattery, DeviceInfoState, EQ_BAND_FREQS_HZ, EarbudBattery, EqPreset,
    EqState, InputSource, LinkAvailability, MicMuteState, NoiseState, OverviewState,
    RazerRouteTracker, RazerSettingWrite, RazerUpdateInfo, SpeechState,
};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::i18n::tr;
use crate::snapshots::{
    SnapshotContext, build_battery_metrics, build_device_section, build_eq_section,
    build_firmware_section, build_noise_section, build_overview_snapshot, build_speech_section,
    map_protocol_error,
};
use crate::transports::{RazerTransportProvider, ResolvedEndpoints};

const READ_ONLY_CONTROLS: &[&str] = &[
    "mic_mute_status",
    "link_status",
    "wear_status",
    "firmware_version",
    "fw_earbud_left",
    "fw_earbud_right",
    "fw_dongle",
    "fw_case",
    "fw_latest",
    "fw_progress",
];
const ACTION_CONTROLS: &[&str] = &["recover_24g", "fw_check", "fw_install", "fw_install_case"];
const WRITABLE_CONTROLS: &[&str] = &[
    "mode",
    "eq_preset",
    "eq_curve",
    "do_not_disturb",
    "playback_by_wearing",
    "touch_gestures",
    "audio_prompts",
    "auto_sleep",
    "auto_standby",
    "input_source",
    "gaming_mode",
];

pub(crate) struct SessionShared {
    pub(crate) tracker: RazerRouteTracker,
    pub(crate) battery_cache: CachedEarbudBattery,
    pub(crate) last_noise: Option<NoiseState>,
    pub(crate) last_eq: Option<EqState>,
    pub(crate) last_speech: Option<SpeechState>,
    pub(crate) last_device_info: Option<DeviceInfoState>,
    pub(crate) last_overview: Option<OverviewState>,
    pub(crate) active_cancel: Option<CancelFlag>,
}

pub(crate) struct RazerSession {
    pub(crate) descriptor: DeviceDescriptor,
    pub(crate) catalog: Arc<LocaleCatalog>,
    pub(crate) matched: Arc<Mutex<MatchedDevice>>,
    pub(crate) provider: Arc<RazerTransportProvider>,
    pub(crate) events: EventSink,
    pub(crate) jobs: ActiveJobTracker,
    pub(crate) fw_cache: FirmwareCheckCache<RazerUpdateInfo>,
    pub(crate) progress: ProgressSink,
    pub(crate) shared: Arc<Mutex<SessionShared>>,
    pub(crate) enable_background_poll: bool,
    pub(crate) monitor_stop: Option<Arc<Notify>>,
    pub(crate) monitor_task: Option<JoinHandle<()>>,
}

impl RazerSession {
    pub(crate) fn new(
        descriptor: DeviceDescriptor,
        matched: Arc<Mutex<MatchedDevice>>,
        catalog: Arc<LocaleCatalog>,
        provider: Arc<RazerTransportProvider>,
        events: EventSink,
        jobs: ActiveJobTracker,
        enable_background_poll: bool,
    ) -> Self {
        let progress = ProgressSink::new(descriptor.id.clone(), "firmware", events.clone());
        let shared = Arc::new(Mutex::new(SessionShared {
            tracker: RazerRouteTracker::default(),
            battery_cache: CachedEarbudBattery::default(),
            last_noise: None,
            last_eq: None,
            last_speech: None,
            last_device_info: None,
            last_overview: None,
            active_cancel: None,
        }));
        let mut session = Self {
            descriptor,
            catalog,
            matched,
            provider,
            events,
            jobs,
            fw_cache: FirmwareCheckCache::new(),
            progress,
            shared,
            enable_background_poll,
            monitor_stop: None,
            monitor_task: None,
        };
        session.sync_background_monitor();
        session
    }

    pub(crate) fn endpoints(&self) -> ResolvedEndpoints {
        let guard = self.matched.lock().unwrap_or_else(PoisonError::into_inner);
        ResolvedEndpoints::from_matched(&guard)
    }

    fn merge_battery(&self, live: EarbudBattery) -> EarbudBattery {
        let mut guard = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        let (merged, next_cache, _) = live.merge_with_cached(guard.battery_cache);
        guard.battery_cache = next_cache;
        merged
    }

    fn cached_battery(&self) -> EarbudBattery {
        let guard = self.shared_lock();
        let (cached, _, _) = EarbudBattery::empty().merge_with_cached(guard.battery_cache);
        cached
    }

    fn cached_overview_state(&self) -> OverviewState {
        self.shared_lock()
            .last_overview
            .clone()
            .unwrap_or(OverviewState {
                dongle_link: 0,
                bt_link: 0,
                link: LinkAvailability::Disconnected,
                route: None,
                battery: EarbudBattery::empty(),
                mode: None,
            })
    }

    fn cached_noise_state(&self) -> NoiseState {
        let guard = self.shared_lock();
        if let Some(noise) = &guard.last_noise {
            return noise.clone();
        }
        if let Some(ov) = &guard.last_overview {
            return NoiseState {
                link: ov.link,
                route: ov.route,
                mode: ov.mode,
            };
        }
        NoiseState {
            link: LinkAvailability::Disconnected,
            route: None,
            mode: None,
        }
    }

    fn cached_eq_state(&self) -> EqState {
        self.shared_lock().last_eq.clone().unwrap_or(EqState {
            link: LinkAvailability::Disconnected,
            route: None,
            preset: EqPreset::Custom,
            bands: [0; 10],
        })
    }

    fn cached_speech_state(&self) -> SpeechState {
        self.shared_lock()
            .last_speech
            .clone()
            .unwrap_or(SpeechState {
                link: LinkAvailability::Disconnected,
                route: None,
                do_not_disturb: None,
                playback_by_wearing: None,
                touch_gestures: None,
                audio_prompts: None,
                mic_mute: MicMuteState::Unknown,
            })
    }

    fn cached_device_info_state(&self) -> DeviceInfoState {
        self.shared_lock()
            .last_device_info
            .clone()
            .unwrap_or(DeviceInfoState {
                dongle_link: 0,
                bt_link: 0,
                link: LinkAvailability::Disconnected,
                route: None,
                battery: EarbudBattery::empty(),
                single_bud_ble_input_switch: false,
                auto_sleep: None,
                auto_standby_secs: None,
                input_source: None,
                gaming_mode: None,
                wear_status: None,
                dongle_fw: None,
                earbud_left_fw: None,
                earbud_right_fw: None,
            })
    }

    fn shared_lock(&self) -> std::sync::MutexGuard<'_, SessionShared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn snapshot_ctx<'a>(
        &'a self,
        endpoints: &'a ResolvedEndpoints,
        fw_info: Option<&'a RazerUpdateInfo>,
        fw_progress: &'a open_audioctl_driver_runtime::FirmwareProgressSnapshot,
    ) -> SnapshotContext<'a> {
        SnapshotContext {
            descriptor: &self.descriptor,
            endpoints,
            fw_info,
            fw_progress,
        }
    }

    async fn validate_and_build_write(
        &self,
        control_id: &str,
        value: &ControlValue,
        confirmation: Confirmation,
        ep: &ResolvedEndpoints,
        view: &ResolvedCatalog<'_>,
    ) -> Result<RazerSettingWrite, ContractError> {
        let fw_info = self.cached_fw_info(ep);
        let fw_progress = self.progress.snapshot();
        let ctx = self.snapshot_ctx(ep, fw_info.as_ref(), &fw_progress);

        match control_id {
            "mode" => {
                self.build_mode_write(value, confirmation, ep, view, &ctx)
                    .await
            }
            "eq_preset" | "eq_curve" => {
                self.build_eq_write(control_id, value, confirmation, ep, view, &ctx)
                    .await
            }
            "do_not_disturb" | "playback_by_wearing" | "touch_gestures" | "audio_prompts" => {
                self.build_speech_write(control_id, value, confirmation, ep, view, &ctx)
                    .await
            }
            "auto_sleep" | "auto_standby" | "input_source" | "gaming_mode" => {
                self.build_device_write(control_id, value, confirmation, ep, view, &ctx)
                    .await
            }
            _ => Err(ContractError::new(
                ContractErrorCode::UnknownControl,
                format!("unknown control {control_id:?}"),
            )),
        }
    }

    async fn build_mode_write(
        &self,
        value: &ControlValue,
        confirmation: Confirmation,
        ep: &ResolvedEndpoints,
        view: &ResolvedCatalog<'_>,
        ctx: &SnapshotContext<'_>,
    ) -> Result<RazerSettingWrite, ContractError> {
        let cached = self.shared_lock().last_overview.clone();
        let state = match cached {
            Some(ov) => NoiseState {
                link: ov.link,
                route: ov.route,
                mode: ov.mode,
            },
            None => self
                .provider
                .read_noise_live(ep)
                .await
                .map_err(|err| map_protocol_error(&err, view))?,
        };
        let sec = build_noise_section(view, ctx, &state)?;
        validate_section_control(&sec, "mode", value, confirmation)?;
        let ControlValue::String(raw) = value else {
            return Err(ContractError::invalid_args("mode must be string"));
        };
        AncMode::parse(raw)
            .map(RazerSettingWrite::Mode)
            .ok_or_else(|| ContractError::invalid_args(format!("unsupported mode {raw:?}")))
    }

    async fn build_eq_write(
        &self,
        control_id: &str,
        value: &ControlValue,
        confirmation: Confirmation,
        ep: &ResolvedEndpoints,
        view: &ResolvedCatalog<'_>,
        ctx: &SnapshotContext<'_>,
    ) -> Result<RazerSettingWrite, ContractError> {
        // Always refresh live EQ state for eq_curve so out-of-band hardware changes reject stale
        // CurveEdit.revision tokens with PRECONDITION_FAILED.
        let state = if control_id == "eq_curve" {
            let live = self
                .provider
                .read_eq_live(ep)
                .await
                .map_err(|err| map_protocol_error(&err, view))?;
            self.shared_lock().last_eq = Some(live.clone());
            live
        } else {
            let cached = self.shared_lock().last_eq.clone();
            match cached {
                Some(eq) => eq,
                None => self
                    .provider
                    .read_eq_live(ep)
                    .await
                    .map_err(|err| map_protocol_error(&err, view))?,
            }
        };
        let sec = build_eq_section(view, ctx, &state)?;
        validate_section_control(&sec, control_id, value, confirmation)?;
        if control_id == "eq_preset" {
            let ControlValue::String(raw) = value else {
                return Err(ContractError::invalid_args("eq_preset must be string"));
            };
            return EqPreset::parse(raw)
                .map(RazerSettingWrite::EqPreset)
                .ok_or_else(|| {
                    ContractError::invalid_args(format!("unsupported eq_preset {raw:?}"))
                });
        }
        let ControlValue::Curve(edit) = value else {
            return Err(ContractError::invalid_args("eq_curve must be CurveEdit"));
        };
        let mut bands = [0i64; 10];
        for (idx, hz) in EQ_BAND_FREQS_HZ.iter().enumerate() {
            let id = hz.to_string();
            let item = edit
                .bands
                .iter()
                .find(|b| b.id == id)
                .ok_or_else(|| ContractError::invalid_args(format!("missing band {id}")))?;
            bands[idx] = item.value;
        }
        Ok(RazerSettingWrite::EqBands(bands))
    }

    async fn build_speech_write(
        &self,
        control_id: &str,
        value: &ControlValue,
        confirmation: Confirmation,
        ep: &ResolvedEndpoints,
        view: &ResolvedCatalog<'_>,
        ctx: &SnapshotContext<'_>,
    ) -> Result<RazerSettingWrite, ContractError> {
        let cached = self.shared_lock().last_speech.clone();
        let state = match cached {
            Some(sp) => sp,
            None => self
                .provider
                .read_speech_live(ep)
                .await
                .map_err(|err| map_protocol_error(&err, view))?,
        };
        let sec = build_speech_section(view, ctx, &state)?;
        validate_section_control(&sec, control_id, value, confirmation)?;
        let ControlValue::Bool(enabled) = *value else {
            return Err(ContractError::invalid_args(format!(
                "{control_id} must be boolean"
            )));
        };
        Ok(match control_id {
            "do_not_disturb" => RazerSettingWrite::DoNotDisturb(enabled),
            "playback_by_wearing" => RazerSettingWrite::PlaybackByWearing(enabled),
            "touch_gestures" => RazerSettingWrite::TouchGestures(enabled),
            _ => RazerSettingWrite::AudioPrompts(enabled),
        })
    }

    async fn build_device_write(
        &self,
        control_id: &str,
        value: &ControlValue,
        confirmation: Confirmation,
        ep: &ResolvedEndpoints,
        view: &ResolvedCatalog<'_>,
        ctx: &SnapshotContext<'_>,
    ) -> Result<RazerSettingWrite, ContractError> {
        // Always refresh live device state for input_source so link/writability gates stay current.
        let state = if control_id == "input_source" {
            let live = self
                .provider
                .read_device_live(ep)
                .await
                .map_err(|err| map_protocol_error(&err, view))?;
            self.shared_lock().last_device_info = Some(live.clone());
            live
        } else {
            let cached = self.shared_lock().last_device_info.clone();
            match cached {
                Some(info) => info,
                None => self
                    .provider
                    .read_device_live(ep)
                    .await
                    .map_err(|err| map_protocol_error(&err, view))?,
            }
        };
        let sec = build_device_section(view, ctx, &state)?;
        validate_section_control(&sec, control_id, value, confirmation)?;
        match (control_id, value) {
            ("auto_sleep", ControlValue::Bool(b)) => Ok(RazerSettingWrite::AutoSleep(*b)),
            ("gaming_mode", ControlValue::Bool(b)) => Ok(RazerSettingWrite::GamingMode(*b)),
            ("auto_standby", ControlValue::String(raw)) => raw
                .parse::<u16>()
                .map(RazerSettingWrite::AutoStandby)
                .map_err(|_| ContractError::invalid_args(format!("invalid auto_standby {raw:?}"))),
            ("input_source", ControlValue::String(raw)) => InputSource::parse(raw)
                .map(RazerSettingWrite::InputSource)
                .ok_or_else(|| {
                    ContractError::invalid_args(format!("invalid input_source {raw:?}"))
                }),
            _ => Err(ContractError::invalid_args(format!(
                "invalid value for {control_id}"
            ))),
        }
    }
}

impl Drop for RazerSession {
    fn drop(&mut self) {
        self.stop_background_monitor();
    }
}

impl AudioDeviceSession for RazerSession {
    fn descriptor(&self) -> &DeviceDescriptor {
        &self.descriptor
    }

    fn read_overview<'a>(
        &'a mut self,
        locale: &'a Locale,
    ) -> BoxFuture<'a, Result<DeviceSnapshot, ContractError>> {
        Box::pin(async move {
            let view = self.catalog.for_locale(locale);
            let ep = self.endpoints();
            let fw_info = self.cached_fw_info(&ep);
            let fw_progress = self.progress.snapshot();
            if fw_progress.state.is_active() {
                let state = self.cached_overview_state();
                let battery = self.cached_battery();
                let ctx = self.snapshot_ctx(&ep, fw_info.as_ref(), &fw_progress);
                return build_overview_snapshot(&view, &ctx, &state, battery);
            }
            let state = self
                .provider
                .read_overview_live(&ep)
                .await
                .map_err(|err| map_protocol_error(&err, &view))?;
            let battery = self.merge_battery(state.battery);
            self.shared_lock().last_overview = Some(state.clone());
            let fw_progress = self.progress.snapshot();
            let ctx = self.snapshot_ctx(&ep, fw_info.as_ref(), &fw_progress);
            build_overview_snapshot(&view, &ctx, &state, battery)
        })
    }

    fn read_metrics<'a>(
        &'a mut self,
        locale: &'a Locale,
    ) -> BoxFuture<'a, Result<Vec<Metric>, ContractError>> {
        Box::pin(async move {
            let view = self.catalog.for_locale(locale);
            if self.progress.snapshot().state.is_active() {
                return build_battery_metrics(&view, self.cached_battery());
            }
            let ep = self.endpoints();
            let live_bat = self
                .provider
                .read_metrics_live(&ep)
                .await
                .map_err(|err| map_protocol_error(&err, &view))?;
            build_battery_metrics(&view, self.merge_battery(live_bat))
        })
    }

    fn read_section<'a>(
        &'a mut self,
        section_id: &'a str,
        locale: &'a Locale,
    ) -> BoxFuture<'a, Result<SectionSnapshot, ContractError>> {
        Box::pin(async move {
            let view = self.catalog.for_locale(locale);
            let ep = self.endpoints();
            let fw_info = self.cached_fw_info(&ep);
            let fw_progress = self.progress.snapshot();
            let fw_busy = fw_progress.state.is_active();
            let ctx = self.snapshot_ctx(&ep, fw_info.as_ref(), &fw_progress);

            match section_id {
                "noise" => {
                    let state = if fw_busy {
                        self.cached_noise_state()
                    } else {
                        let live = self
                            .provider
                            .read_noise_live(&ep)
                            .await
                            .map_err(|err| map_protocol_error(&err, &view))?;
                        self.shared_lock().last_noise = Some(live.clone());
                        live
                    };
                    build_noise_section(&view, &ctx, &state)
                }
                "eq" => {
                    let state = if fw_busy {
                        self.cached_eq_state()
                    } else {
                        let live = self
                            .provider
                            .read_eq_live(&ep)
                            .await
                            .map_err(|err| map_protocol_error(&err, &view))?;
                        self.shared_lock().last_eq = Some(live.clone());
                        live
                    };
                    build_eq_section(&view, &ctx, &state)
                }
                "speech" => {
                    let state = if fw_busy {
                        self.cached_speech_state()
                    } else {
                        let live = self
                            .provider
                            .read_speech_live(&ep)
                            .await
                            .map_err(|err| map_protocol_error(&err, &view))?;
                        self.shared_lock().last_speech = Some(live.clone());
                        live
                    };
                    build_speech_section(&view, &ctx, &state)
                }
                "device" => {
                    let state = if fw_busy {
                        self.cached_device_info_state()
                    } else {
                        let live = self
                            .provider
                            .read_device_live(&ep)
                            .await
                            .map_err(|err| map_protocol_error(&err, &view))?;
                        self.shared_lock().last_device_info = Some(live.clone());
                        live
                    };
                    build_device_section(&view, &ctx, &state)
                }
                "firmware" => build_firmware_section(&view, &ctx),
                _ => Err(ContractError::new(
                    ContractErrorCode::UnknownSection,
                    tr(&view, "error.unknown_section")?,
                )),
            }
        })
    }

    fn set_control<'a>(
        &'a mut self,
        control_id: &'a str,
        value: ControlValue,
        confirmation: Confirmation,
        locale: &'a Locale,
    ) -> BoxFuture<'a, Result<Snapshot, ContractError>> {
        Box::pin(async move {
            let view = self.catalog.for_locale(locale);
            if READ_ONLY_CONTROLS.contains(&control_id) {
                return Err(ContractError::read_only(control_id));
            }
            if ACTION_CONTROLS.contains(&control_id) {
                return Err(ContractError::invalid_args(format!(
                    "control {control_id:?} is an action; use invoke_action"
                )));
            }
            if !WRITABLE_CONTROLS.contains(&control_id) {
                return Err(ContractError::new(
                    ContractErrorCode::UnknownControl,
                    format!("unknown control {control_id:?}"),
                ));
            }
            if self.progress.snapshot().state.is_active() {
                return Err(ContractError::new(
                    ContractErrorCode::Busy,
                    tr(&view, "error.busy")?,
                ));
            }

            let ep = self.endpoints();
            let write = self
                .validate_and_build_write(control_id, &value, confirmation, &ep, &view)
                .await?;

            // Preserve intentional BT selection BEFORE issuing the wire switch.
            if matches!(
                write,
                RazerSettingWrite::InputSource(InputSource::Bluetooth)
            ) {
                self.shared_lock().tracker.mark_user_selected_bt();
            } else if matches!(write, RazerSettingWrite::InputSource(InputSource::Usb)) {
                self.shared_lock().tracker.clear_user_selected_bt();
            }

            let section_id = self
                .provider
                .apply_write_on_best_transport(&ep, &write)
                .await
                .map_err(|err| map_protocol_error(&err, &view))?;

            if let RazerSettingWrite::InputSource(src) = &write {
                let target_ep = match src {
                    InputSource::Usb => ep.usb_endpoint_id.clone(),
                    InputSource::Bluetooth => ep.bt_endpoint_id.clone(),
                    _ => None,
                };
                if target_ep.is_some() {
                    self.events.emit(RpcEvent::route_changed(
                        self.descriptor.id.clone(),
                        target_ep,
                    ));
                }
            }

            if control_id == "mode" {
                self.events
                    .emit(RpcEvent::overview_changed(self.descriptor.id.clone()));
                Ok(Snapshot::Overview(Box::new(
                    self.read_overview(locale).await?,
                )))
            } else {
                self.events.emit(RpcEvent::section_changed(
                    self.descriptor.id.clone(),
                    section_id.to_owned(),
                ));
                Ok(Snapshot::Section(
                    self.read_section(section_id, locale).await?,
                ))
            }
        })
    }

    fn invoke_action<'a>(
        &'a mut self,
        action_id: &'a str,
        args: ActionInput,
        confirmation: Confirmation,
        locale: &'a Locale,
    ) -> BoxFuture<'a, Result<Snapshot, ContractError>> {
        Box::pin(async move {
            let view = self.catalog.for_locale(locale);
            let ep = self.endpoints();
            let fw_info = self.cached_fw_info(&ep);
            let fw_progress = self.progress.snapshot();
            let ctx = self.snapshot_ctx(&ep, fw_info.as_ref(), &fw_progress);

            match action_id {
                "recover_24g" => {
                    self.handle_recover_24g(&ep, &args, &view).await?;
                    Ok(Snapshot::Overview(Box::new(
                        self.read_overview(locale).await?,
                    )))
                }
                "fw_check" => Ok(Snapshot::Section(
                    self.handle_fw_check(&ep, &args, locale).await?,
                )),
                "fw_install" => Ok(Snapshot::Section(
                    self.handle_fw_install(&ep, &ctx, args, confirmation, &view, locale)
                        .await?,
                )),
                "fw_install_case" => Ok(Snapshot::Section(
                    self.handle_fw_install_case(&ep, &ctx, args, confirmation, &view, locale)
                        .await?,
                )),
                "fw_cancel" => Ok(Snapshot::Section(
                    self.handle_fw_cancel(&ep, &view, locale)?,
                )),
                _ => Err(ContractError::new(
                    ContractErrorCode::UnknownControl,
                    tr(&view, "error.unknown_control")?,
                )),
            }
        })
    }

    fn update_endpoints<'a>(
        &'a mut self,
        device: &'a MatchedDevice,
    ) -> BoxFuture<'a, Result<(), ContractError>> {
        Box::pin(async move {
            let prev_matched = {
                let mut guard = self.matched.lock().unwrap_or_else(PoisonError::into_inner);
                std::mem::replace(&mut *guard, device.clone())
            };
            let prev_ep = ResolvedEndpoints::from_matched(&prev_matched);
            let next_ep = ResolvedEndpoints::from_matched(device);
            let endpoints_changed = prev_ep != next_ep
                || !same_unordered(
                    &prev_matched.binding.endpoint_ids,
                    &device.binding.endpoint_ids,
                )
                || !same_unordered(&prev_matched.candidates, &device.candidates);
            if prev_ep.bt_connected && !next_ep.bt_connected {
                self.shared_lock().tracker.note_bt_disconnected();
            }
            if prev_ep.usb_endpoint_id != next_ep.usb_endpoint_id
                || prev_ep.case_endpoint_id != next_ep.case_endpoint_id
            {
                self.fw_cache.invalidate(&self.descriptor.id);
            }
            self.sync_background_monitor();
            if endpoints_changed {
                self.events
                    .emit(RpcEvent::overview_changed(self.descriptor.id.clone()));
            }
            Ok(())
        })
    }

    fn close(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.stop_background_monitor();
        })
    }
}

fn validate_section_control(
    section: &SectionSnapshot,
    control_id: &str,
    value: &ControlValue,
    confirmation: Confirmation,
) -> Result<(), ContractError> {
    let ctrl = find_control_in_section(section, control_id)?;
    validate::validate_control_write(ctrl, value)?;
    if ctrl.confirm.is_some() && !confirmation.is_confirmed() {
        return Err(ContractError::confirmation_required(&ctrl.id));
    }
    Ok(())
}

fn same_unordered<T: PartialEq>(a: &[T], b: &[T]) -> bool {
    a.len() == b.len()
        && a.iter().all(|item| b.contains(item))
        && b.iter().all(|item| a.contains(item))
}

pub(crate) fn find_control_in_section<'a>(
    section: &'a SectionSnapshot,
    control_id: &str,
) -> Result<&'a Control, ContractError> {
    section
        .groups
        .iter()
        .flat_map(|g| g.controls.iter())
        .find(|c| c.id == control_id)
        .ok_or_else(|| {
            ContractError::new(
                ContractErrorCode::UnknownControl,
                format!("control {control_id:?} not found in section"),
            )
        })
}

#[cfg(test)]
mod tests;
