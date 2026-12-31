//! Direct `v1.0` contract snapshot, control, metric, notice, and firmware-view builders.

mod firmware;
mod overview;
mod sections;

use open_audioctl_contract::{
    ContractError, ContractErrorCode, Control, ControlPayload, DeviceDescriptor, Notice,
    ResolvedCatalog, Severity,
};
use open_audioctl_driver_runtime::FirmwareProgressSnapshot;
use open_audioctl_razer::{
    LinkAvailability, RazerFirmwareError, RazerProtocolError, RazerUpdateInfo,
};

use crate::i18n::tr;
use crate::transports::ResolvedEndpoints;

pub use firmware::build_firmware_section;
pub use overview::{build_battery_metrics, build_mode_control, build_overview_snapshot};
pub use sections::{
    build_device_section, build_eq_section, build_noise_section, build_speech_section,
};

/// Context shared across overview and section snapshot builders.
pub struct SnapshotContext<'a> {
    /// Device descriptor.
    pub descriptor: &'a DeviceDescriptor,
    /// Current bound hardware endpoints.
    pub endpoints: &'a ResolvedEndpoints,
    /// Latest cached firmware update check result, if available.
    pub fw_info: Option<&'a RazerUpdateInfo>,
    /// Latest firmware job progress snapshot.
    pub fw_progress: &'a FirmwareProgressSnapshot,
}

pub(crate) fn build_toggle(
    view: &ResolvedCatalog<'_>,
    id: &str,
    label_key: &str,
    hint_key: &str,
    value: Option<bool>,
    link: LinkAvailability,
    fw_busy: bool,
) -> Result<Control, ContractError> {
    let writable = link.can_write() && value.is_some() && !fw_busy;
    let disabled_reason = disabled_reason_opt(view, link, value.is_some(), fw_busy)?;
    Ok(Control {
        id: id.to_owned(),
        label: tr(view, label_key)?.to_owned(),
        hint: Some(tr(view, hint_key)?.to_owned()),
        writable,
        disabled_reason,
        confirm: None,
        expects_reconnect: None,
        payload: ControlPayload::Toggle {
            value: value.unwrap_or(false),
        },
    })
}

pub(crate) fn disabled_reason_opt(
    view: &ResolvedCatalog<'_>,
    link: LinkAvailability,
    has_value: bool,
    fw_busy: bool,
) -> Result<Option<String>, ContractError> {
    if fw_busy {
        Ok(Some(tr(view, "disabled.fw_busy")?.to_owned()))
    } else if !link.can_write() {
        Ok(Some(tr(view, "disabled.require_both_buds")?.to_owned()))
    } else if !has_value {
        Ok(Some(tr(view, "disabled.read_failed")?.to_owned()))
    } else {
        Ok(None)
    }
}

pub(crate) fn text_control(
    id: &str,
    label: &str,
    value: String,
    monospace: Option<bool>,
) -> Control {
    Control {
        id: id.to_owned(),
        label: label.to_owned(),
        hint: None,
        writable: false,
        disabled_reason: None,
        confirm: None,
        expects_reconnect: None,
        payload: ControlPayload::Text {
            value,
            monospace,
            url: None,
        },
    }
}

pub(crate) fn add_link_notice(
    view: &ResolvedCatalog<'_>,
    link: LinkAvailability,
    notices: &mut Vec<Notice>,
) -> Result<(), ContractError> {
    match link {
        LinkAvailability::SingleEarbud => notices.push(Notice {
            id: "single_earbud".to_owned(),
            severity: Severity::Info,
            category: None,
            text: tr(view, "notice.single_earbud")?.to_owned(),
            actions: Vec::new(),
        }),
        LinkAvailability::Disconnected => notices.push(Notice {
            id: "dongle_disconnected".to_owned(),
            severity: Severity::Warning,
            category: None,
            text: tr(view, "notice.dongle_disconnected")?.to_owned(),
            actions: Vec::new(),
        }),
        LinkAvailability::BothConnected | _ => {}
    }
    Ok(())
}

/// Stable translation key (`fw.error.*`) identifying a [`RazerFirmwareError`] category.
#[must_use]
pub const fn firmware_error_key(err: &RazerFirmwareError) -> &'static str {
    match err {
        RazerFirmwareError::InvalidArgs(_) => "fw.error.invalid_args",
        RazerFirmwareError::Precondition(_) => "fw.error.precondition",
        RazerFirmwareError::Verification(_) => "fw.error.verification",
        RazerFirmwareError::Network(_) => "fw.error.network",
        RazerFirmwareError::Transport(_) => "fw.error.transport",
        RazerFirmwareError::Protocol(_) => "fw.error.protocol",
        RazerFirmwareError::Timeout(_) => "fw.error.timeout",
        RazerFirmwareError::Cancelled(_) => "fw.error.cancelled",
        _ => "fw.error.generic",
    }
}

/// Map a [`RazerProtocolError`] into a localized [`ContractError`] without leaking OS paths.
#[must_use]
pub fn map_protocol_error(err: &RazerProtocolError, view: &ResolvedCatalog<'_>) -> ContractError {
    match err {
        RazerProtocolError::NotFound(_) => ContractError::new(
            ContractErrorCode::UnknownDevice,
            tr(view, "error.unknown_device").unwrap_or("device not found"),
        ),
        RazerProtocolError::InvalidArgs(msg) => ContractError::invalid_args(msg.clone()),
        RazerProtocolError::RejectedSingleBud(_) => ContractError::new(
            ContractErrorCode::PreconditionFailed,
            tr(view, "error.single_bud_rejected").unwrap_or("both earbuds required"),
        ),
        RazerProtocolError::Timeout(_) => ContractError::new(
            ContractErrorCode::Timeout,
            tr(view, "error.timeout").unwrap_or("timed out"),
        ),
        RazerProtocolError::Protocol(_) => ContractError::new(
            ContractErrorCode::ProtocolError,
            tr(view, "error.protocol").unwrap_or("protocol error"),
        ),
        RazerProtocolError::Transport(msg) => {
            if msg.to_ascii_lowercase().contains("permission denied") {
                ContractError::new(
                    ContractErrorCode::TransportError,
                    tr(view, "error.permission_denied").unwrap_or("permission denied"),
                )
            } else {
                ContractError::new(
                    ContractErrorCode::TransportError,
                    tr(view, "error.transport").unwrap_or("transport error"),
                )
            }
        }
        _ => ContractError::new(
            ContractErrorCode::TransportError,
            tr(view, "error.transport").unwrap_or("transport error"),
        ),
    }
}

/// Map a [`RazerFirmwareError`] into a localized [`ContractError`].
#[must_use]
pub fn map_firmware_error(err: &RazerFirmwareError, view: &ResolvedCatalog<'_>) -> ContractError {
    let key = firmware_error_key(err);
    let msg = view
        .get(key)
        .or_else(|| view.get("fw.error.generic"))
        .unwrap_or("firmware update failed")
        .to_owned();
    let code = match err {
        RazerFirmwareError::InvalidArgs(_) => ContractErrorCode::InvalidArgs,
        RazerFirmwareError::Precondition(_) | RazerFirmwareError::Verification(_) => {
            ContractErrorCode::PreconditionFailed
        }
        RazerFirmwareError::Cancelled(_) => ContractErrorCode::Cancelled,
        RazerFirmwareError::Timeout(_) => ContractErrorCode::Timeout,
        RazerFirmwareError::Protocol(_) => ContractErrorCode::ProtocolError,
        RazerFirmwareError::Network(_) | RazerFirmwareError::Transport(_) => {
            ContractErrorCode::TransportError
        }
        _ => ContractErrorCode::InternalError,
    };
    ContractError::new(code, msg)
}
