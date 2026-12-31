//! Background firmware update job orchestration, bounded local-file loading, and progress mapping.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use open_audioctl_contract::{
    ActionInput, Confirmation, ContractError, ContractErrorCode, Locale, ResolvedCatalog, RpcEvent,
    SectionSnapshot, validate,
};
use open_audioctl_driver_runtime::{CancelFlag, FirmwareJobState, read_bounded_regular_file};
use open_audioctl_razer::firmware::is_raw_single_bin;
use open_audioctl_razer::firmware::sfx::parse_local_razer_package;
use open_audioctl_razer::{
    RazerFirmwareError, RazerFirmwarePhase, RazerFirmwareProgress, RazerFirmwareTransports,
    RazerFlashTarget, check_razer_update, flash_razer_firmware,
};

use crate::i18n::tr;
use crate::session::{RazerSession, SessionShared, find_control_in_section};
use crate::snapshots::{
    SnapshotContext, build_firmware_section, firmware_error_key, map_firmware_error,
};
use crate::transports::ResolvedEndpoints;

/// Maximum local firmware image / archive size permitted on disk (64 MiB).
pub const MAX_FIRMWARE_IMAGE_BYTES: usize = 64 * 1024 * 1024;

impl RazerSession {
    pub(crate) fn hardware_fingerprint(ep: &ResolvedEndpoints) -> String {
        format!(
            "usb={}:bt={}:case={}",
            ep.usb_endpoint_id.as_deref().unwrap_or(""),
            ep.bt_mac.as_deref().unwrap_or(""),
            ep.case_endpoint_id.as_deref().unwrap_or("")
        )
    }

    pub(crate) fn cached_fw_info(
        &self,
        ep: &ResolvedEndpoints,
    ) -> Option<open_audioctl_razer::RazerUpdateInfo> {
        let fp = Self::hardware_fingerprint(ep);
        self.fw_cache.get(&self.descriptor.id, &fp, Instant::now())
    }

    pub(crate) async fn handle_fw_check(
        &self,
        ep: &ResolvedEndpoints,
        args: &ActionInput,
        locale: &Locale,
    ) -> Result<SectionSnapshot, ContractError> {
        if self.progress.snapshot().state.is_active() {
            return Err(ContractError::read_only("fw_check"));
        }
        if args.option.is_some() || args.local_file.is_some() {
            return Err(ContractError::invalid_args("fw_check accepts no arguments"));
        }
        let info = check_razer_update(self.provider.as_ref(), ep.bt_mac.as_deref()).await;
        let fp = Self::hardware_fingerprint(ep);
        self.fw_cache
            .insert(self.descriptor.id.clone(), fp, info, Instant::now());
        self.events
            .emit(RpcEvent::overview_changed(self.descriptor.id.clone()));
        self.events.emit(RpcEvent::section_changed(
            self.descriptor.id.clone(),
            "firmware",
        ));
        self.build_firmware_snapshot(ep, locale)
    }

    pub(crate) async fn handle_fw_install(
        &self,
        ep: &ResolvedEndpoints,
        ctx: &SnapshotContext<'_>,
        args: ActionInput,
        confirmation: Confirmation,
        view: &ResolvedCatalog<'_>,
        locale: &Locale,
    ) -> Result<SectionSnapshot, ContractError> {
        let fw_sec = build_firmware_section(view, ctx)?;
        let ctrl = find_control_in_section(&fw_sec, "fw_install")?;
        validate::validate_action_input(ctrl, &args)?;
        if !confirmation.is_confirmed() {
            return Err(ContractError::confirmation_required("fw_install"));
        }
        let target = match args.option.as_deref() {
            Some(raw) => RazerFlashTarget::parse(raw)
                .ok_or_else(|| ContractError::invalid_args(format!("unknown target {raw:?}")))?,
            None => {
                if ep.usb_endpoint_id.is_some() {
                    RazerFlashTarget::Auto
                } else {
                    RazerFlashTarget::Earbuds
                }
            }
        };
        if target == RazerFlashTarget::ChargingCase {
            return Err(ContractError::invalid_args(
                "charging case must be flashed via fw_install_case",
            ));
        }
        self.start_firmware_flash_job(ep, target, args.local_file, view)
            .await?;
        self.build_firmware_snapshot(ep, locale)
    }

    pub(crate) async fn handle_fw_install_case(
        &self,
        ep: &ResolvedEndpoints,
        ctx: &SnapshotContext<'_>,
        args: ActionInput,
        confirmation: Confirmation,
        view: &ResolvedCatalog<'_>,
        locale: &Locale,
    ) -> Result<SectionSnapshot, ContractError> {
        let fw_sec = build_firmware_section(view, ctx)?;
        let ctrl = find_control_in_section(&fw_sec, "fw_install_case")?;
        validate::validate_action_input(ctrl, &args)?;
        if !confirmation.is_confirmed() {
            return Err(ContractError::confirmation_required("fw_install_case"));
        }
        self.start_firmware_flash_job(ep, RazerFlashTarget::ChargingCase, args.local_file, view)
            .await?;
        self.build_firmware_snapshot(ep, locale)
    }

    pub(crate) fn handle_fw_cancel(
        &self,
        ep: &ResolvedEndpoints,
        view: &ResolvedCatalog<'_>,
        locale: &Locale,
    ) -> Result<SectionSnapshot, ContractError> {
        if !self.progress.snapshot().state.is_cancellable() {
            return Err(ContractError::new(
                ContractErrorCode::PreconditionFailed,
                tr(view, "error.not_cancellable")?,
            ));
        }
        let cancel_opt = {
            let guard = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
            guard.active_cancel.clone()
        };
        if let Some(flag) = cancel_opt {
            flag.cancel();
        }
        self.build_firmware_snapshot(ep, locale)
    }

    fn build_firmware_snapshot(
        &self,
        ep: &ResolvedEndpoints,
        locale: &Locale,
    ) -> Result<SectionSnapshot, ContractError> {
        let view = self.catalog.for_locale(locale);
        let fw_info = self.cached_fw_info(ep);
        let fw_progress = self.progress.snapshot();
        let ctx = SnapshotContext {
            descriptor: &self.descriptor,
            endpoints: ep,
            fw_info: fw_info.as_ref(),
            fw_progress: &fw_progress,
        };
        build_firmware_section(&view, &ctx)
    }

    async fn start_firmware_flash_job(
        &self,
        ep: &ResolvedEndpoints,
        target: RazerFlashTarget,
        local_file: Option<String>,
        view: &ResolvedCatalog<'_>,
    ) -> Result<(), ContractError> {
        if self.progress.snapshot().state.is_active() {
            return Err(ContractError::new(
                ContractErrorCode::Busy,
                tr(view, "error.busy")?,
            ));
        }

        // Caller already verified explicit confirmation before calling into this function.
        // Read bounded regular file and pre-validate package compatibility BEFORE spawning.
        let local_bytes = if let Some(path) = local_file {
            let bytes = read_bounded_regular_file(Path::new(&path), MAX_FIRMWARE_IMAGE_BYTES)
                .await
                .map_err(|_| {
                    ContractError::new(
                        ContractErrorCode::InvalidArgs,
                        tr(view, "fw.error.local_file_read")
                            .unwrap_or("failed to read local firmware file"),
                    )
                })?;
            let bundle = parse_local_razer_package(&bytes, target)
                .map_err(|err| map_firmware_error(&err, view))?;
            if target == RazerFlashTarget::Auto
                && is_raw_single_bin(&bytes)
                && bundle.dongle_image.is_some()
                && bundle.earbuds_image.is_none()
                && !self.provider.has_dongle()
            {
                return Err(ContractError::new(
                    ContractErrorCode::InvalidArgs,
                    tr(view, "fw.error.invalid_args")?,
                ));
            }
            Some(bytes)
        } else {
            None
        };

        let cancel = CancelFlag::new();
        {
            let mut guard = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
            guard.active_cancel = Some(cancel.clone());
        }

        self.progress
            .update(FirmwareJobState::Preparing, 1, "preparing", None);

        let guard = self.jobs.begin_for_device(self.descriptor.id.clone());
        let provider = Arc::clone(&self.provider);
        let bt_mac = ep.bt_mac.clone();
        let progress = self.progress.clone();
        let fw_cache = self.fw_cache.clone();
        let device_id = self.descriptor.id.clone();
        let fp = Self::hardware_fingerprint(ep);
        let events = self.events.clone();
        let shared = Arc::clone(&self.shared);

        tokio::spawn(async move {
            let _job_guard = guard;
            let progress_cb = progress.clone();
            let mut cb = |p: RazerFirmwareProgress| {
                let job_state = map_razer_phase(p.phase);
                let detail = match (p.done, p.total) {
                    (Some(d), Some(t)) => Some(format!("{d}/{t}")),
                    _ => None,
                };
                progress_cb.update(job_state, p.percent, job_state.as_str(), detail);
            };

            let result = flash_razer_firmware(
                provider,
                bt_mac.as_deref(),
                target,
                local_bytes.as_deref(),
                cancel.as_atomic(),
                &mut cb,
            )
            .await;

            match result {
                Ok(updated_info) => {
                    fw_cache.insert(device_id.clone(), fp, updated_info, Instant::now());
                    progress.complete(None);
                }
                Err(RazerFirmwareError::Cancelled(_)) => {
                    progress.cancel();
                }
                Err(err) => {
                    progress.fail(firmware_error_key(&err));
                }
            }
            clear_active_cancel(&shared);
            events.emit(RpcEvent::overview_changed(device_id));
        });

        Ok(())
    }
}

fn clear_active_cancel(shared: &Arc<Mutex<SessionShared>>) {
    let mut guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
    guard.active_cancel = None;
}

const fn map_razer_phase(phase: RazerFirmwarePhase) -> FirmwareJobState {
    match phase {
        RazerFirmwarePhase::Downloading => FirmwareJobState::Downloading,
        RazerFirmwarePhase::Verifying => FirmwareJobState::Verifying,
        RazerFirmwarePhase::Erasing => FirmwareJobState::Erasing,
        RazerFirmwarePhase::Transferring => FirmwareJobState::Transferring,
        RazerFirmwarePhase::VerifyingDevice => FirmwareJobState::VerifyingDevice,
        RazerFirmwarePhase::RoleSwitching => FirmwareJobState::RoleSwitching,
        RazerFirmwarePhase::Committing => FirmwareJobState::Committing,
        RazerFirmwarePhase::Rebooting => FirmwareJobState::Rebooting,
        RazerFirmwarePhase::Completed => FirmwareJobState::Completed,
        _ => FirmwareJobState::Preparing,
    }
}
