//! Overview snapshot, battery metrics, quick mode control, and section descriptor builders.

use open_audioctl_contract::{
    ChoiceOption, ChoicePresentation, ContractError, Control, ControlPayload, DeviceSnapshot,
    Metric, MetricKind, MetricState, Notice, NoticeAction, NoticeCategory, ResolvedCatalog,
    SectionDescriptor, Severity,
};
use open_audioctl_driver_runtime::{FirmwareJobState, FirmwareProgressSnapshot};
use open_audioctl_razer::{AncMode, EarbudBattery, LinkAvailability, OverviewState, RazerRoute};

use crate::i18n::tr;
use crate::transports::ResolvedEndpoints;

use super::SnapshotContext;

/// Build localized TWS left, right, and charging-case [`Metric`] entries.
///
/// # Errors
///
/// Returns [`open_audioctl_contract::ContractErrorCode::InternalError`] if a translation key is missing.
pub fn build_battery_metrics(
    view: &ResolvedCatalog<'_>,
    battery: EarbudBattery,
) -> Result<Vec<Metric>, ContractError> {
    let left = build_cell_metric(
        view,
        "battery_left",
        "metric.battery_left.short",
        "metric.battery_left.label",
        battery.left,
        battery.left_live,
        battery.left_charging,
        false,
    )?;
    let right = build_cell_metric(
        view,
        "battery_right",
        "metric.battery_right.short",
        "metric.battery_right.label",
        battery.right,
        battery.right_live,
        battery.right_charging,
        false,
    )?;
    let case = build_cell_metric(
        view,
        "battery_case",
        "metric.battery_case.short",
        "metric.battery_case.label",
        battery.case,
        battery.case_live,
        battery.case_charging,
        true,
    )?;
    Ok(vec![left, right, case])
}

#[expect(
    clippy::too_many_arguments,
    reason = "cell metric helper takes explicit id, i18n keys, percent, live, and charging flags"
)]
fn build_cell_metric(
    view: &ResolvedCatalog<'_>,
    id: &str,
    short_key: &str,
    label_key: &str,
    percent: Option<u8>,
    live: bool,
    charging: bool,
    is_case: bool,
) -> Result<Metric, ContractError> {
    let short_label = tr(view, short_key)?.to_owned();
    let label = tr(view, label_key)?.to_owned();
    let unavail = tr(view, "metric.battery.unavailable")?;

    let (value_text, state, charging_opt, tooltip) = match percent {
        Some(pct) if live && charging => (
            format!("{pct}%"),
            MetricState::Charging,
            Some(true),
            format!("{label}: {pct}% ({})", tr(view, "metric.battery.charging")?),
        ),
        Some(pct) if live && pct <= 20 => (
            format!("{pct}%"),
            MetricState::Low,
            Some(false),
            format!("{label}: {pct}%"),
        ),
        Some(pct) if live => (
            format!("{pct}%"),
            MetricState::Normal,
            Some(false),
            format!("{label}: {pct}%"),
        ),
        Some(pct) => (
            format!("{pct}%"),
            MetricState::Cached,
            Some(charging),
            format!("{label}: {pct}% ({})", tr(view, "metric.battery.cached")?),
        ),
        None => {
            let tip = if is_case {
                tr(view, "metric.battery.case_unavailable_hint")?.to_owned()
            } else {
                format!("{label}: {unavail}")
            };
            (unavail.to_owned(), MetricState::Unavailable, None, tip)
        }
    };

    Ok(Metric {
        id: id.to_owned(),
        kind: MetricKind::Battery,
        short_label,
        label,
        value_text,
        percent,
        state,
        charging: charging_opt,
        tooltip,
    })
}

/// Build the `mode` segmented choice control (shared identically between `quickControls` and `noise`).
///
/// # Errors
///
/// Returns [`open_audioctl_contract::ContractErrorCode::InternalError`] if a translation key is missing.
pub fn build_mode_control(
    view: &ResolvedCatalog<'_>,
    mode: Option<AncMode>,
    link: LinkAvailability,
    fw_busy: bool,
) -> Result<Control, ContractError> {
    let writable = link.can_write() && !fw_busy;
    let disabled_reason = if fw_busy {
        Some(tr(view, "disabled.fw_busy")?.to_owned())
    } else if !link.can_write() {
        Some(tr(view, "disabled.require_both_buds")?.to_owned())
    } else {
        None
    };

    Ok(Control {
        id: "mode".to_owned(),
        label: tr(view, "control.mode.label")?.to_owned(),
        hint: Some(tr(view, "control.mode.hint")?.to_owned()),
        writable,
        disabled_reason,
        confirm: None,
        expects_reconnect: None,
        payload: ControlPayload::Choice {
            value: mode.unwrap_or(AncMode::Off).as_str().to_owned(),
            presentation: ChoicePresentation::Segmented,
            options: vec![
                ChoiceOption {
                    value: AncMode::Anc.as_str().to_owned(),
                    label: tr(view, "option.mode.anc")?.to_owned(),
                    hint: Some(tr(view, "option.mode.anc.hint")?.to_owned()),
                    icon: Some("audio-volume-muted".to_owned()),
                    confirm: None,
                },
                ChoiceOption {
                    value: AncMode::Ambient.as_str().to_owned(),
                    label: tr(view, "option.mode.ambient")?.to_owned(),
                    hint: Some(tr(view, "option.mode.ambient.hint")?.to_owned()),
                    icon: Some("audio-input-microphone".to_owned()),
                    confirm: None,
                },
                ChoiceOption {
                    value: AncMode::Off.as_str().to_owned(),
                    label: tr(view, "option.mode.off")?.to_owned(),
                    hint: Some(tr(view, "option.mode.off.hint")?.to_owned()),
                    icon: Some("audio-volume-medium".to_owned()),
                    confirm: None,
                },
            ],
        },
    })
}

/// Build the top-level `v1.0` [`DeviceSnapshot`].
///
/// # Errors
///
/// Returns [`open_audioctl_contract::ContractErrorCode::InternalError`] if a translation key is missing.
pub fn build_overview_snapshot(
    view: &ResolvedCatalog<'_>,
    ctx: &SnapshotContext<'_>,
    state: &OverviewState,
    battery: EarbudBattery,
) -> Result<DeviceSnapshot, ContractError> {
    let fw_busy = ctx.fw_progress.state.is_active();
    let update_available = ctx.fw_info.is_some_and(|i| i.update_available);

    let mut snap = DeviceSnapshot::v1(view.locale_tag(), ctx.descriptor.clone());
    snap.connected = ctx.endpoints.usb_endpoint_id.is_some()
        || ctx.endpoints.bt_connected
        || ctx.endpoints.case_endpoint_id.is_some();
    snap.writable = state.link.can_write() && !fw_busy;
    snap.subtitle = Some(build_subtitle(view, ctx.endpoints, state.route)?);
    snap.subtitle_section_id = Some("device".to_owned());
    snap.primary_choice_id = Some("mode".to_owned());
    snap.metrics = build_battery_metrics(view, battery)?;
    snap.quick_controls
        .push(build_mode_control(view, state.mode, state.link, fw_busy)?);

    // Link / recovery notices
    if state.link == LinkAvailability::Disconnected && ctx.endpoints.usb_endpoint_id.is_some() {
        let mut actions = Vec::new();
        if ctx.endpoints.bt_mac.is_some() {
            actions.push(NoticeAction {
                action_id: Some("recover_24g".to_owned()),
                section_id: None,
                label: tr(view, "notice.recover_24g.button")?.to_owned(),
                icon: Some("view-refresh".to_owned()),
                confirm: None,
            });
        }
        snap.notices.push(Notice {
            id: "dongle_disconnected".to_owned(),
            severity: Severity::Warning,
            category: None,
            text: tr(view, "notice.dongle_disconnected")?.to_owned(),
            actions,
        });
    } else if state.link == LinkAvailability::SingleEarbud {
        snap.notices.push(Notice {
            id: "single_earbud".to_owned(),
            severity: Severity::Info,
            category: None,
            text: tr(view, "notice.single_earbud")?.to_owned(),
            actions: Vec::new(),
        });
    }

    if let Some(op_notice) = build_fw_operation_notice(view, ctx.fw_progress)? {
        snap.notices.push(op_notice);
    } else if update_available {
        let latest = ctx
            .fw_info
            .and_then(|i| i.latest_version.as_deref())
            .unwrap_or("");
        let base = tr(view, "notice.fw_update_available")?;
        let text = if latest.is_empty() {
            base.to_owned()
        } else {
            format!("{base}: {latest}")
        };
        snap.notices.push(Notice {
            id: "firmware_update_available".to_owned(),
            severity: Severity::Positive,
            category: Some(NoticeCategory::UpdateAvailable),
            text,
            actions: vec![NoticeAction::open_section(
                "firmware",
                tr(view, "notice.fw_open_section")?,
            )],
        });
    }

    snap.sections = build_section_descriptors(view, update_available)?;

    Ok(snap)
}

fn build_section_descriptors(
    view: &ResolvedCatalog<'_>,
    update_available: bool,
) -> Result<Vec<SectionDescriptor>, ContractError> {
    Ok(vec![
        SectionDescriptor {
            id: "noise".to_owned(),
            title: tr(view, "section.noise.title")?.to_owned(),
            subtitle: tr(view, "section.noise.subtitle")?.to_owned(),
            icon: "audio-headphones".to_owned(),
            badge: false,
            refresh_action_id: None,
        },
        SectionDescriptor {
            id: "eq".to_owned(),
            title: tr(view, "section.eq.title")?.to_owned(),
            subtitle: tr(view, "section.eq.subtitle")?.to_owned(),
            icon: "view-media-equalizer".to_owned(),
            badge: false,
            refresh_action_id: None,
        },
        SectionDescriptor {
            id: "speech".to_owned(),
            title: tr(view, "section.speech.title")?.to_owned(),
            subtitle: tr(view, "section.speech.subtitle")?.to_owned(),
            icon: "audio-input-microphone".to_owned(),
            badge: false,
            refresh_action_id: None,
        },
        SectionDescriptor {
            id: "device".to_owned(),
            title: tr(view, "section.device.title")?.to_owned(),
            subtitle: tr(view, "section.device.subtitle")?.to_owned(),
            icon: "configure".to_owned(),
            badge: false,
            refresh_action_id: None,
        },
        SectionDescriptor {
            id: "firmware".to_owned(),
            title: tr(view, "section.firmware.title")?.to_owned(),
            subtitle: tr(view, "section.firmware.subtitle")?.to_owned(),
            icon: "system-software-update".to_owned(),
            badge: update_available,
            refresh_action_id: Some("fw_check".to_owned()),
        },
    ])
}

fn build_subtitle(
    view: &ResolvedCatalog<'_>,
    endpoints: &ResolvedEndpoints,
    route: Option<RazerRoute>,
) -> Result<String, ContractError> {
    let key = match (
        endpoints.usb_endpoint_id.is_some(),
        endpoints.bt_connected,
        endpoints.case_endpoint_id.is_some(),
        route,
    ) {
        (true, true, _, _) => "subtitle.usb_bt",
        (true, false, _, _) => "subtitle.usb",
        (false, true, _, _) | (_, _, _, Some(RazerRoute::Bluetooth)) => "subtitle.bluetooth",
        (false, false, true, _) => "subtitle.case_only",
        _ => "subtitle.disconnected",
    };
    Ok(tr(view, key)?.to_owned())
}

fn build_fw_operation_notice(
    view: &ResolvedCatalog<'_>,
    progress: &FirmwareProgressSnapshot,
) -> Result<Option<Notice>, ContractError> {
    let (severity, key) = match progress.state {
        FirmwareJobState::Idle | FirmwareJobState::Cancelled => return Ok(None),
        FirmwareJobState::Completed => (Severity::Positive, "notice.fw_completed"),
        FirmwareJobState::Failed => (Severity::Error, "notice.fw_failed"),
        _ => (Severity::Info, "notice.fw_running"),
    };
    let text = if progress.state.is_active() {
        format!("{} ({}%)", tr(view, key)?, progress.percent)
    } else {
        tr(view, key)?.to_owned()
    };
    Ok(Some(Notice {
        id: "firmware_operation".to_owned(),
        severity,
        category: Some(NoticeCategory::Operation),
        text,
        actions: vec![NoticeAction::open_section(
            "firmware",
            tr(view, "notice.fw_open_section")?,
        )],
    }))
}
