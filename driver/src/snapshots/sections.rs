//! Noise, equalizer, speech/prompts, and device/connectivity section snapshot builders.

use open_audioctl_contract::{
    ActionEmphasis, ChoiceOption, ChoicePresentation, ConfirmPrompt, ContractError, Control,
    ControlGroup, ControlPayload, CurveBand, ResolvedCatalog, SectionSnapshot, Severity,
};
use open_audioctl_razer::{
    DeviceInfoState, EQ_BAND_FREQS_HZ, EqPreset, EqState, InputSource, LinkAvailability,
    MicMuteState, NoiseState, RazerRoute, SpeechState, VALID_STANDBY_SECS, WearSide,
};

use crate::i18n::tr;

use super::overview::build_mode_control;
use super::{SnapshotContext, add_link_notice, build_toggle, disabled_reason_opt, text_control};

/// Build the `"noise"` [`SectionSnapshot`].
///
/// # Errors
///
/// Returns [`open_audioctl_contract::ContractErrorCode::InternalError`] if a translation key is missing.
pub fn build_noise_section(
    view: &ResolvedCatalog<'_>,
    ctx: &SnapshotContext<'_>,
    state: &NoiseState,
) -> Result<SectionSnapshot, ContractError> {
    let fw_busy = ctx.fw_progress.state.is_active();
    let mut snap = SectionSnapshot::v1(view.locale_tag(), &ctx.descriptor.id, "noise");
    add_link_notice(view, state.link, &mut snap.notices)?;
    snap.groups.push(ControlGroup {
        id: "noise".to_owned(),
        title: Some(tr(view, "group.noise.title")?.to_owned()),
        controls: vec![build_mode_control(view, state.mode, state.link, fw_busy)?],
    });
    Ok(snap)
}

/// Build the `"eq"` [`SectionSnapshot`] with preset choice and 10-band revision-checked curve.
///
/// # Errors
///
/// Returns [`open_audioctl_contract::ContractErrorCode::InternalError`] if a translation key is missing.
#[expect(
    clippy::too_many_lines,
    reason = "assembles EQ preset choice options and 10-band frequency curve metadata together"
)]
pub fn build_eq_section(
    view: &ResolvedCatalog<'_>,
    ctx: &SnapshotContext<'_>,
    state: &EqState,
) -> Result<SectionSnapshot, ContractError> {
    let fw_busy = ctx.fw_progress.state.is_active();
    let can_write = state.link.can_write() && !fw_busy;
    let hz_unit = tr(view, "unit.hz")?;
    let khz_unit = tr(view, "unit.khz")?;

    let preset_disabled = if fw_busy {
        Some(tr(view, "disabled.fw_busy")?.to_owned())
    } else if !state.link.can_write() {
        Some(tr(view, "disabled.require_both_buds")?.to_owned())
    } else {
        None
    };

    let preset_ctrl = Control {
        id: "eq_preset".to_owned(),
        label: tr(view, "control.eq_preset.label")?.to_owned(),
        hint: Some(tr(view, "control.eq_preset.hint")?.to_owned()),
        writable: can_write,
        disabled_reason: preset_disabled,
        confirm: None,
        expects_reconnect: None,
        payload: ControlPayload::Choice {
            value: state.preset.as_str().to_owned(),
            presentation: ChoicePresentation::Dropdown,
            options: vec![
                ChoiceOption {
                    value: EqPreset::Game.as_str().to_owned(),
                    label: tr(view, "option.eq_preset.game")?.to_owned(),
                    hint: None,
                    icon: None,
                    confirm: None,
                },
                ChoiceOption {
                    value: EqPreset::Music.as_str().to_owned(),
                    label: tr(view, "option.eq_preset.music")?.to_owned(),
                    hint: None,
                    icon: None,
                    confirm: None,
                },
                ChoiceOption {
                    value: EqPreset::Movie.as_str().to_owned(),
                    label: tr(view, "option.eq_preset.movie")?.to_owned(),
                    hint: None,
                    icon: None,
                    confirm: None,
                },
                ChoiceOption {
                    value: EqPreset::Custom.as_str().to_owned(),
                    label: tr(view, "option.eq_preset.custom")?.to_owned(),
                    hint: None,
                    icon: None,
                    confirm: None,
                },
            ],
        },
    };

    let bands: Vec<CurveBand> = EQ_BAND_FREQS_HZ
        .iter()
        .enumerate()
        .map(|(idx, &hz)| {
            let (short_label, full_label) = if hz >= 1000 {
                let k = hz / 1000;
                (format!("{k}k"), format!("{k} {khz_unit}"))
            } else {
                (hz.to_string(), format!("{hz} {hz_unit}"))
            };
            CurveBand {
                id: hz.to_string(),
                short_label,
                full_label,
                value: state.bands[idx],
            }
        })
        .collect();

    let curve_writable = can_write && state.preset == EqPreset::Custom;
    let curve_disabled = if fw_busy {
        Some(tr(view, "disabled.fw_busy")?.to_owned())
    } else if !state.link.can_write() {
        Some(tr(view, "disabled.require_both_buds")?.to_owned())
    } else if state.preset != EqPreset::Custom {
        Some(tr(view, "control.eq_curve.select_custom")?.to_owned())
    } else {
        None
    };

    let curve_ctrl = Control {
        id: "eq_curve".to_owned(),
        label: tr(view, "control.eq_curve.label")?.to_owned(),
        hint: Some(tr(view, "control.eq_curve.hint")?.to_owned()),
        writable: curve_writable,
        disabled_reason: curve_disabled,
        confirm: None,
        expects_reconnect: None,
        payload: ControlPayload::Curve {
            revision: state.revision(),
            bands,
            min: -6,
            max: 6,
            step: 1,
            unit: tr(view, "unit.db")?.to_owned(),
            extra_sliders: None,
            apply_label: tr(view, "control.eq_curve.apply")?.to_owned(),
            cancel_label: tr(view, "control.eq_curve.cancel")?.to_owned(),
        },
    };

    let mut snap = SectionSnapshot::v1(view.locale_tag(), &ctx.descriptor.id, "eq");
    add_link_notice(view, state.link, &mut snap.notices)?;
    snap.groups.push(ControlGroup {
        id: "eq".to_owned(),
        title: Some(tr(view, "group.eq.title")?.to_owned()),
        controls: vec![preset_ctrl, curve_ctrl],
    });
    Ok(snap)
}

/// Build the `"speech"` [`SectionSnapshot`] (DND, wear pause, touch gestures, voice prompts, mic).
///
/// # Errors
///
/// Returns [`open_audioctl_contract::ContractErrorCode::InternalError`] if a translation key is missing.
pub fn build_speech_section(
    view: &ResolvedCatalog<'_>,
    ctx: &SnapshotContext<'_>,
    state: &SpeechState,
) -> Result<SectionSnapshot, ContractError> {
    let fw_busy = ctx.fw_progress.state.is_active();
    let mic_value = match state.mic_mute {
        MicMuteState::Muted => tr(view, "value.mic.muted")?,
        MicMuteState::Unmuted => tr(view, "value.mic.unmuted")?,
        MicMuteState::Unknown => tr(view, "value.unknown")?,
    };

    let mut snap = SectionSnapshot::v1(view.locale_tag(), &ctx.descriptor.id, "speech");
    add_link_notice(view, state.link, &mut snap.notices)?;
    snap.groups.push(ControlGroup {
        id: "speech".to_owned(),
        title: Some(tr(view, "group.speech.title")?.to_owned()),
        controls: vec![
            build_toggle(
                view,
                "do_not_disturb",
                "control.dnd.label",
                "control.dnd.hint",
                state.do_not_disturb,
                state.link,
                fw_busy,
            )?,
            build_toggle(
                view,
                "playback_by_wearing",
                "control.wearing.label",
                "control.wearing.hint",
                state.playback_by_wearing,
                state.link,
                fw_busy,
            )?,
            build_toggle(
                view,
                "touch_gestures",
                "control.gestures.label",
                "control.gestures.hint",
                state.touch_gestures,
                state.link,
                fw_busy,
            )?,
            build_toggle(
                view,
                "audio_prompts",
                "control.prompts.label",
                "control.prompts.hint",
                state.audio_prompts,
                state.link,
                fw_busy,
            )?,
            Control {
                id: "mic_mute_status".to_owned(),
                label: tr(view, "control.mic_mute.label")?.to_owned(),
                hint: Some(tr(view, "control.mic_mute.hint")?.to_owned()),
                writable: false,
                disabled_reason: None,
                confirm: None,
                expects_reconnect: None,
                payload: ControlPayload::Text {
                    value: mic_value.to_owned(),
                    monospace: None,
                    url: None,
                },
            },
        ],
    });
    Ok(snap)
}

/// Build the `"device"` [`SectionSnapshot`] (power, connectivity, recovery, device info).
///
/// # Errors
///
/// Returns [`open_audioctl_contract::ContractErrorCode::InternalError`] if a translation key is missing.
#[expect(
    clippy::too_many_lines,
    reason = "assembles power, connectivity, recovery action, and device info control groups"
)]
pub fn build_device_section(
    view: &ResolvedCatalog<'_>,
    ctx: &SnapshotContext<'_>,
    state: &DeviceInfoState,
) -> Result<SectionSnapshot, ContractError> {
    let fw_busy = ctx.fw_progress.state.is_active();
    let standby_writable = state.link.can_write() && state.auto_standby_secs.is_some() && !fw_busy;
    let standby_disabled =
        disabled_reason_opt(view, state.link, state.auto_standby_secs.is_some(), fw_busy)?;
    let standby_val = state
        .auto_standby_secs
        .filter(|s| VALID_STANDBY_SECS.contains(s))
        .unwrap_or(0)
        .to_string();

    let mut standby_options = Vec::with_capacity(VALID_STANDBY_SECS.len());
    for secs in VALID_STANDBY_SECS {
        let key = format!("option.standby.{secs}");
        standby_options.push(ChoiceOption {
            value: secs.to_string(),
            label: tr(view, &key)?.to_owned(),
            hint: None,
            icon: None,
            confirm: None,
        });
    }

    let auto_standby_ctrl = Control {
        id: "auto_standby".to_owned(),
        label: tr(view, "control.auto_standby.label")?.to_owned(),
        hint: Some(tr(view, "control.auto_standby.hint")?.to_owned()),
        writable: standby_writable,
        disabled_reason: standby_disabled,
        confirm: None,
        expects_reconnect: None,
        payload: ControlPayload::Choice {
            value: standby_val,
            presentation: ChoicePresentation::Dropdown,
            options: standby_options,
        },
    };

    let input_writable = (state.link.can_write() || state.single_bud_ble_input_switch)
        && state.input_source.is_some()
        && !fw_busy;
    let input_disabled = if fw_busy {
        Some(tr(view, "disabled.fw_busy")?.to_owned())
    } else if state.input_source.is_none() {
        Some(tr(view, "disabled.read_failed")?.to_owned())
    } else if !state.link.can_write() && !state.single_bud_ble_input_switch {
        Some(tr(view, "disabled.require_both_buds")?.to_owned())
    } else {
        None
    };

    let input_source_ctrl = Control {
        id: "input_source".to_owned(),
        label: tr(view, "control.input_source.label")?.to_owned(),
        hint: Some(tr(view, "control.input_source.hint")?.to_owned()),
        writable: input_writable,
        disabled_reason: input_disabled,
        confirm: Some(ConfirmPrompt {
            severity: Severity::Warning,
            text: tr(view, "confirm.input_source.text")?.to_owned(),
            confirm_label: tr(view, "confirm.input_source.ok")?.to_owned(),
            cancel_label: tr(view, "confirm.cancel")?.to_owned(),
        }),
        expects_reconnect: Some(true),
        payload: ControlPayload::Choice {
            value: state
                .input_source
                .unwrap_or(InputSource::Usb)
                .as_str()
                .to_owned(),
            presentation: ChoicePresentation::Segmented,
            options: vec![
                ChoiceOption {
                    value: InputSource::Usb.as_str().to_owned(),
                    label: tr(view, "option.input_source.usb")?.to_owned(),
                    hint: None,
                    icon: None,
                    confirm: None,
                },
                ChoiceOption {
                    value: InputSource::Bluetooth.as_str().to_owned(),
                    label: tr(view, "option.input_source.bluetooth")?.to_owned(),
                    hint: None,
                    icon: None,
                    confirm: None,
                },
            ],
        },
    };

    let can_recover =
        ctx.endpoints.usb_endpoint_id.is_some() && ctx.endpoints.bt_mac.is_some() && !fw_busy;
    let recover_ctrl = Control {
        id: "recover_24g".to_owned(),
        label: tr(view, "control.recover_24g.label")?.to_owned(),
        hint: Some(tr(view, "control.recover_24g.hint")?.to_owned()),
        writable: can_recover,
        disabled_reason: (!can_recover).then(|| {
            if fw_busy {
                tr(view, "disabled.fw_busy")
            } else {
                tr(view, "control.recover_24g.unavailable")
            }
            .unwrap_or("unavailable")
            .to_owned()
        }),
        confirm: None,
        expects_reconnect: Some(true),
        payload: ControlPayload::Action {
            button_label: tr(view, "control.recover_24g.button")?.to_owned(),
            icon: Some("view-refresh".to_owned()),
            emphasis: ActionEmphasis::Normal,
            options: None,
            accepts_local_file: None,
        },
    };

    let mut snap = SectionSnapshot::v1(view.locale_tag(), &ctx.descriptor.id, "device");
    add_link_notice(view, state.link, &mut snap.notices)?;

    snap.groups.push(ControlGroup {
        id: "power".to_owned(),
        title: Some(tr(view, "group.power.title")?.to_owned()),
        controls: vec![
            build_toggle(
                view,
                "auto_sleep",
                "control.auto_sleep.label",
                "control.auto_sleep.hint",
                state.auto_sleep,
                state.link,
                fw_busy,
            )?,
            auto_standby_ctrl,
        ],
    });
    snap.groups.push(ControlGroup {
        id: "connectivity".to_owned(),
        title: Some(tr(view, "group.connectivity.title")?.to_owned()),
        controls: vec![
            input_source_ctrl,
            build_toggle(
                view,
                "gaming_mode",
                "control.gaming_mode.label",
                "control.gaming_mode.hint",
                state.gaming_mode,
                state.link,
                fw_busy,
            )?,
            recover_ctrl,
        ],
    });
    snap.groups.push(ControlGroup {
        id: "info".to_owned(),
        title: Some(tr(view, "group.info.title")?.to_owned()),
        controls: vec![
            text_control(
                "link_status",
                tr(view, "control.link_status.label")?,
                format_link_label(
                    view,
                    state.dongle_link,
                    state.bt_link,
                    state.link,
                    state.route,
                )?,
                None,
            ),
            text_control(
                "wear_status",
                tr(view, "control.wear_status.label")?,
                format_wear_label(view, state.wear_status)?,
                None,
            ),
            text_control(
                "firmware_version",
                tr(view, "control.fw_summary.label")?,
                format_fw_summary(
                    view,
                    state.dongle_fw.as_deref(),
                    state.earbud_left_fw.as_deref(),
                    state.earbud_right_fw.as_deref(),
                )?,
                Some(true),
            ),
        ],
    });

    Ok(snap)
}

fn format_link_label(
    view: &ResolvedCatalog<'_>,
    dongle_link: u8,
    bt_link: u8,
    link: LinkAvailability,
    route: Option<RazerRoute>,
) -> Result<String, ContractError> {
    if dongle_link != 0 {
        let base_key = match dongle_link {
            3 => "value.link.both_24g",
            1 => "value.link.left_24g",
            2 => "value.link.right_24g",
            _ => "value.link.24g",
        };
        let base = tr(view, base_key)?;
        if bt_link != 0 {
            Ok(format!("{base} · {}", tr(view, "value.link.bt")?))
        } else {
            Ok(base.to_owned())
        }
    } else if bt_link != 0 {
        let key = match bt_link {
            3 => "value.link.both_bt",
            1 => "value.link.left_bt",
            2 => "value.link.right_bt",
            _ => "value.link.bt",
        };
        Ok(tr(view, key)?.to_owned())
    } else if link == LinkAvailability::SingleEarbud {
        let key = match route {
            Some(RazerRoute::Bluetooth) => "value.link.single_bt",
            Some(RazerRoute::UsbDongle) => "value.link.single_24g",
            None | Some(_) => "value.link.single",
        };
        Ok(tr(view, key)?.to_owned())
    } else {
        Ok(tr(view, "value.link.disconnected")?.to_owned())
    }
}

fn format_wear_label(
    view: &ResolvedCatalog<'_>,
    wear: Option<open_audioctl_razer::WearStatus>,
) -> Result<String, ContractError> {
    let Some(w) = wear else {
        return Ok(tr(view, "value.unknown")?.to_owned());
    };
    let in_ear = tr(view, "value.wear.in_ear")?;
    let removed = tr(view, "value.wear.removed")?;
    let l_short = tr(view, "metric.battery_left.short")?;
    let r_short = tr(view, "metric.battery_right.short")?;
    let side = |s: WearSide| match s {
        WearSide::InEar => in_ear,
        WearSide::Removed => removed,
    };
    Ok(format!(
        "{l_short}: {} · {r_short}: {}",
        side(w.left),
        side(w.right)
    ))
}

fn format_fw_summary(
    view: &ResolvedCatalog<'_>,
    dongle: Option<&str>,
    left: Option<&str>,
    right: Option<&str>,
) -> Result<String, ContractError> {
    let mut parts = Vec::new();
    let earbuds_lbl = tr(view, "value.fw.earbuds")?;
    let l_short = tr(view, "metric.battery_left.short")?;
    let r_short = tr(view, "metric.battery_right.short")?;
    match (left, right) {
        (Some(l), Some(r)) if l != r => {
            parts.push(format!("{earbuds_lbl} {l_short} {l} / {r_short} {r}"));
        }
        (Some(ver), _) | (None, Some(ver)) => parts.push(format!("{earbuds_lbl} {ver}")),
        (None, None) => {}
    }
    if let Some(ver) = dongle {
        parts.push(format!("{} {ver}", tr(view, "value.fw.dongle")?));
    }
    if parts.is_empty() {
        Ok(tr(view, "value.unknown")?.to_owned())
    } else {
        Ok(parts.join(" · "))
    }
}
