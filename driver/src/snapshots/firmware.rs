//! Firmware section snapshot, target option, and localized progress control builders.

use open_audioctl_contract::{
    ActionEmphasis, ChoiceOption, ConfirmPrompt, ContractError, Control, ControlGroup,
    ControlPayload, ProgressState, ResolvedCatalog, SectionSnapshot, Severity,
};
use open_audioctl_driver_runtime::{FirmwareJobState, FirmwareProgressSnapshot};
use open_audioctl_razer::{RazerComponentKind, RazerFlashTarget};

use crate::i18n::tr;

use super::{SnapshotContext, text_control};

/// Build the `"firmware"` [`SectionSnapshot`] with separate confirm-gated headset/dongle vs
/// charging-case update actions and live `Progress` + cancel.
///
/// # Errors
///
/// Returns [`open_audioctl_contract::ContractErrorCode::InternalError`] if a translation key is missing.
#[expect(
    clippy::too_many_lines,
    reason = "builds version rows, separate confirm-gated headset/case actions, and progress block"
)]
pub fn build_firmware_section(
    view: &ResolvedCatalog<'_>,
    ctx: &SnapshotContext<'_>,
) -> Result<SectionSnapshot, ContractError> {
    let fw_busy = ctx.fw_progress.state.is_active();
    let unknown = tr(view, "value.unknown")?;

    let comp_ver = |kind: RazerComponentKind| -> String {
        ctx.fw_info
            .and_then(|info| info.components.iter().find(|c| c.component == kind))
            .and_then(|c| c.current_version.clone())
            .unwrap_or_else(|| unknown.to_owned())
    };
    let latest = ctx
        .fw_info
        .and_then(|i| i.latest_version.clone())
        .unwrap_or_else(|| unknown.to_owned());

    let check_ctrl = Control {
        id: "fw_check".to_owned(),
        label: tr(view, "control.fw_check.label")?.to_owned(),
        hint: None,
        writable: !fw_busy,
        disabled_reason: fw_busy.then(|| tr(view, "disabled.fw_busy").unwrap_or("busy").to_owned()),
        confirm: None,
        expects_reconnect: None,
        payload: ControlPayload::Action {
            button_label: tr(view, "control.fw_check.button")?.to_owned(),
            icon: Some("view-refresh".to_owned()),
            emphasis: ActionEmphasis::Normal,
            options: None,
            accepts_local_file: None,
        },
    };

    // Build non-case targets (earbuds / dongle / auto — NEVER includes case).
    let mut headset_options = Vec::new();
    let has_dongle = ctx.endpoints.usb_endpoint_id.is_some();
    let has_bt = ctx.endpoints.bt_mac.is_some();
    if let Some(info) = ctx.fw_info {
        for &target in &info.targets {
            if target != RazerFlashTarget::ChargingCase {
                headset_options.push(build_target_option(view, target)?);
            }
        }
    } else if has_dongle {
        headset_options.push(build_target_option(view, RazerFlashTarget::Auto)?);
        headset_options.push(build_target_option(view, RazerFlashTarget::Earbuds)?);
        headset_options.push(build_target_option(view, RazerFlashTarget::Dongle)?);
    } else if has_bt {
        headset_options.push(build_target_option(view, RazerFlashTarget::Earbuds)?);
    }

    let can_install_headset = !headset_options.is_empty() && !fw_busy;
    let headset_install_ctrl = Control {
        id: "fw_install".to_owned(),
        label: tr(view, "control.fw_install.label")?.to_owned(),
        hint: Some(tr(view, "control.fw_install.hint")?.to_owned()),
        writable: can_install_headset,
        disabled_reason: (!can_install_headset).then(|| {
            if fw_busy {
                tr(view, "disabled.fw_busy")
            } else {
                tr(view, "control.fw_install.disabled")
            }
            .unwrap_or("disabled")
            .to_owned()
        }),
        confirm: Some(ConfirmPrompt {
            severity: Severity::Warning,
            text: tr(view, "confirm.fw_install.text")?.to_owned(),
            confirm_label: tr(view, "confirm.fw_install.ok")?.to_owned(),
            cancel_label: tr(view, "confirm.cancel")?.to_owned(),
        }),
        expects_reconnect: Some(true),
        payload: ControlPayload::Action {
            button_label: tr(view, "control.fw_install.button")?.to_owned(),
            icon: Some("system-software-update".to_owned()),
            emphasis: ActionEmphasis::Primary,
            options: (!headset_options.is_empty()).then_some(headset_options),
            accepts_local_file: Some(true),
        },
    };

    // Separate confirm-gated Charging Case action (NEVER bundled into Auto).
    let case_connected =
        ctx.endpoints.case_endpoint_id.is_some() || ctx.fw_info.is_some_and(|i| i.case_connected);
    let can_install_case = case_connected && !fw_busy;
    let case_install_ctrl = Control {
        id: "fw_install_case".to_owned(),
        label: tr(view, "control.fw_install_case.label")?.to_owned(),
        hint: Some(tr(view, "control.fw_install_case.hint")?.to_owned()),
        writable: can_install_case,
        disabled_reason: (!can_install_case).then(|| {
            if fw_busy {
                tr(view, "disabled.fw_busy")
            } else {
                tr(view, "control.fw_install_case.disabled")
            }
            .unwrap_or("disabled")
            .to_owned()
        }),
        confirm: Some(ConfirmPrompt {
            severity: Severity::Warning,
            text: tr(view, "confirm.fw_case.text")?.to_owned(),
            confirm_label: tr(view, "confirm.fw_case.ok")?.to_owned(),
            cancel_label: tr(view, "confirm.cancel")?.to_owned(),
        }),
        expects_reconnect: Some(true),
        payload: ControlPayload::Action {
            button_label: tr(view, "control.fw_install_case.button")?.to_owned(),
            icon: Some("system-software-update".to_owned()),
            emphasis: ActionEmphasis::Primary,
            options: Some(vec![build_target_option(
                view,
                RazerFlashTarget::ChargingCase,
            )?]),
            accepts_local_file: Some(true),
        },
    };

    let progress_ctrl = build_progress_control(view, ctx.fw_progress)?;

    let mut snap = SectionSnapshot::v1(view.locale_tag(), &ctx.descriptor.id, "firmware");
    snap.groups.push(ControlGroup {
        id: "fw_versions".to_owned(),
        title: Some(tr(view, "group.fw_versions.title")?.to_owned()),
        controls: vec![
            text_control(
                "fw_earbud_left",
                tr(view, "control.fw_left.label")?,
                comp_ver(RazerComponentKind::EarbudLeft),
                Some(true),
            ),
            text_control(
                "fw_earbud_right",
                tr(view, "control.fw_right.label")?,
                comp_ver(RazerComponentKind::EarbudRight),
                Some(true),
            ),
            text_control(
                "fw_dongle",
                tr(view, "control.fw_dongle.label")?,
                comp_ver(RazerComponentKind::Dongle),
                Some(true),
            ),
            text_control(
                "fw_case",
                tr(view, "control.fw_case.label")?,
                comp_ver(RazerComponentKind::ChargingCase),
                Some(true),
            ),
            text_control(
                "fw_latest",
                tr(view, "control.fw_latest.label")?,
                latest,
                Some(true),
            ),
            check_ctrl,
        ],
    });
    snap.groups.push(ControlGroup {
        id: "fw_update_headset".to_owned(),
        title: Some(tr(view, "group.fw_update_headset.title")?.to_owned()),
        controls: vec![headset_install_ctrl],
    });
    snap.groups.push(ControlGroup {
        id: "fw_update_case".to_owned(),
        title: Some(tr(view, "group.fw_update_case.title")?.to_owned()),
        controls: vec![case_install_ctrl],
    });
    snap.groups.push(ControlGroup {
        id: "fw_progress_group".to_owned(),
        title: Some(tr(view, "group.fw_progress.title")?.to_owned()),
        controls: vec![progress_ctrl],
    });

    Ok(snap)
}

fn build_target_option(
    view: &ResolvedCatalog<'_>,
    target: RazerFlashTarget,
) -> Result<ChoiceOption, ContractError> {
    let key = target.as_str();
    Ok(ChoiceOption {
        value: key.to_owned(),
        label: tr(view, &format!("option.fw_target.{key}"))?.to_owned(),
        hint: Some(tr(view, &format!("option.fw_target.{key}.hint"))?.to_owned()),
        icon: None,
        confirm: None,
    })
}

fn build_progress_control(
    view: &ResolvedCatalog<'_>,
    progress: &FirmwareProgressSnapshot,
) -> Result<Control, ContractError> {
    let stage_key = format!("stage.{}", progress.state.as_str());
    let step_text = tr(view, &stage_key)?.to_owned();
    let cancellable = progress.cancellable;
    let cancel_action_id = cancellable.then(|| "fw_cancel".to_owned());
    let cancel_label = if cancellable {
        Some(tr(view, "control.fw_progress.cancel")?.to_owned())
    } else {
        None
    };
    let error = if progress.state == FirmwareJobState::Failed {
        let key = progress.error.as_deref().unwrap_or("fw.error.generic");
        let localized = view
            .get(key)
            .unwrap_or(tr(view, "fw.error.generic")?)
            .to_owned();
        Some(localized)
    } else {
        None
    };
    let state = progress.state.to_progress_state();
    let stage_title = (state != ProgressState::Idle).then(|| step_text.clone());

    Ok(Control {
        id: "fw_progress".to_owned(),
        label: tr(view, "control.fw_progress.label")?.to_owned(),
        hint: None,
        writable: false,
        disabled_reason: None,
        confirm: None,
        expects_reconnect: None,
        payload: ControlPayload::Progress {
            state,
            stage_title,
            step_text,
            percent: progress.percent.min(100),
            detail: progress.detail.clone(),
            cancellable,
            cancel_action_id,
            cancel_label,
            error,
        },
    })
}
