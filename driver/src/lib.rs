//! Out-of-process `open-audioctl` vendor driver for Razer Hammerhead V3 `HyperSpeed`.
//!
//! Provides:
//! - Multi-transport [`AudioDeviceDriver::probe_devices`] grouping unambiguously matched USB
//!   2.4 GHz dongle (`1532:0a61` if3), Bluetooth companion, and USB charging case (`1532:0a63`)
//!   with `background: true` whenever the USB dongle is attached
//! - Background 3-second link-recovery monitoring emitting `RpcEvent::route_changed` instead of
//!   calling `pactl`
//! - Pure-Rust Airoha RACE HID relay (`0x06`/`0x07` via `get_input_report`) and Charging Case
//!   firmware updates with separate confirm-gated headset vs charging-case targets
//! - Safe allowlisted local PNG lookup from `$XDG_DATA_HOME/open-audioctl/assets/razer/`

pub mod assets;
mod firmware_job;
pub mod fixture;
pub mod i18n;
mod monitor;
mod session;
pub mod snapshots;
pub mod transports;

use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use open_audioctl_contract::{
    AssetData, AssetProvider, AudioDeviceDriver, AudioDeviceSession, BoxFuture, ContractError,
    ContractErrorCode, DeviceBinding, DeviceDescriptor, DeviceVisual, DiscoveredDevice,
    DiscoveredTransport, EventSink, Locale, LocaleCatalog, MatchedDevice,
};
use open_audioctl_driver_runtime::{ActiveJobTracker, LocalPngAssetStore};
use open_audioctl_razer::{ModelSpec, RazerEndpointRole, classify_candidate};

use crate::fixture::{FixtureDeviceState, SharedFixtureState};
use crate::i18n::tr;
use crate::session::RazerSession;
use crate::snapshots::map_firmware_error;
use crate::transports::{BackendKind, RazerTransportProvider, ResolvedEndpoints};

/// Operating mode for [`RazerDriver`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RazerDriverMode {
    /// Real Linux `hidapi` / `BlueZ` / `bluer` / `reqwest` hardware transports.
    Live,
    /// Deterministic offline fixture playback (`--fixture-dir`).
    Fixture,
}

/// Razer vendor driver implementing [`AudioDeviceDriver`] and [`AssetProvider`].
#[derive(Clone)]
pub struct RazerDriver {
    catalog: Arc<LocaleCatalog>,
    assets: LocalPngAssetStore,
    backend: BackendKind,
    proxy: Option<String>,
    jobs: ActiveJobTracker,
    enable_background_poll: bool,
}

impl fmt::Debug for RazerDriver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RazerDriver")
            .field("mode", &self.mode())
            .field("has_proxy", &self.proxy.is_some())
            .field("enable_background_poll", &self.enable_background_poll)
            .finish_non_exhaustive()
    }
}

impl RazerDriver {
    fn build_descriptor(
        &self,
        spec: &'static ModelSpec,
        primary: &DiscoveredDevice,
    ) -> DeviceDescriptor {
        let address = candidate_address(primary);
        let token = sanitize_id_token(&primary.endpoint_id);
        DeviceDescriptor {
            id: format!("razer:{}:{token}", spec.slug),
            driver_id: "razer".to_owned(),
            kind: spec.kind,
            vendor: "razer".to_owned(),
            model: spec.slug.to_owned(),
            display_name: spec.display_name.to_owned(),
            address: address.to_owned(),
            visual: DeviceVisual {
                theme_icon: spec.theme_icon.to_owned(),
                asset_id: self.assets.asset_id_if_available(spec.asset_id),
            },
        }
    }

    /// Construct a live Linux [`RazerDriver`] with default job tracking and 3 s background monitor.
    ///
    /// # Errors
    ///
    /// Returns [`serde_json::Error`] if embedded i18n JSON catalogs fail to parse.
    pub fn live() -> Result<Self, serde_json::Error> {
        Self::live_with_tracker(ActiveJobTracker::new())
    }

    /// Construct a live Linux [`RazerDriver`] sharing an [`ActiveJobTracker`] with `serve_stdio`.
    ///
    /// # Errors
    ///
    /// Returns [`serde_json::Error`] if embedded i18n JSON catalogs fail to parse.
    pub fn live_with_tracker(jobs: ActiveJobTracker) -> Result<Self, serde_json::Error> {
        Self::live_with_proxy(jobs, None)
    }

    /// Construct a live Linux [`RazerDriver`] with an optional explicit proxy URL override.
    ///
    /// Falls back to `OPEN_AUDIOCTL_PROXY`, `HTTPS_PROXY`, or `ALL_PROXY` when `proxy` is `None`.
    ///
    /// # Errors
    ///
    /// Returns [`serde_json::Error`] if embedded i18n JSON catalogs fail to parse.
    pub fn live_with_proxy(
        jobs: ActiveJobTracker,
        proxy: Option<String>,
    ) -> Result<Self, serde_json::Error> {
        Ok(Self {
            catalog: Arc::new(i18n::load_catalog()?),
            assets: assets::default_asset_store(),
            backend: BackendKind::Live,
            proxy,
            jobs,
            enable_background_poll: true,
        })
    }

    /// Construct an offline fixture [`RazerDriver`] optionally loading `<dir>/razer.json`.
    ///
    /// Never accesses `BlueZ`, `/dev/hidraw*`, or the network.
    ///
    /// # Errors
    ///
    /// Returns [`serde_json::Error`] if embedded i18n JSON catalogs fail to parse.
    pub fn fixture(dir: Option<&Path>) -> Result<Self, serde_json::Error> {
        Self::fixture_with_tracker(dir, ActiveJobTracker::new())
    }

    /// Construct an offline fixture [`RazerDriver`] sharing an [`ActiveJobTracker`] with `serve_stdio`.
    ///
    /// # Errors
    ///
    /// Returns [`serde_json::Error`] if embedded i18n JSON catalogs fail to parse.
    pub fn fixture_with_tracker(
        dir: Option<&Path>,
        jobs: ActiveJobTracker,
    ) -> Result<Self, serde_json::Error> {
        let state = Arc::new(Mutex::new(FixtureDeviceState::load_from_dir(dir)));
        Self::with_fixture_state(state, jobs)
    }

    /// Construct an offline fixture [`RazerDriver`] backed by caller-owned shared fixture state.
    ///
    /// # Errors
    ///
    /// Returns [`serde_json::Error`] if embedded i18n JSON catalogs fail to parse.
    pub fn with_fixture_state(
        state: SharedFixtureState,
        jobs: ActiveJobTracker,
    ) -> Result<Self, serde_json::Error> {
        Ok(Self {
            catalog: Arc::new(i18n::load_catalog()?),
            assets: assets::default_asset_store(),
            backend: BackendKind::Fixture(state),
            proxy: None,
            jobs,
            enable_background_poll: false,
        })
    }

    /// Return the configured [`RazerDriverMode`].
    #[must_use]
    pub const fn mode(&self) -> RazerDriverMode {
        match self.backend {
            BackendKind::Live => RazerDriverMode::Live,
            BackendKind::Fixture(_) => RazerDriverMode::Fixture,
        }
    }

    /// Borrow the driver's [`ActiveJobTracker`].
    #[must_use]
    pub const fn job_tracker(&self) -> &ActiveJobTracker {
        &self.jobs
    }
}

impl AssetProvider for RazerDriver {
    fn get_asset(&self, asset_id: &str) -> Option<AssetData> {
        self.assets.get_asset(asset_id)
    }
}

fn candidate_address(candidate: &DiscoveredDevice) -> &str {
    match &candidate.transport {
        DiscoveredTransport::Bluetooth { address, .. }
        | DiscoveredTransport::UsbHid { address, .. }
        | DiscoveredTransport::UsbControl { address, .. } => address.as_str(),
        _ => candidate.endpoint_id.as_str(),
    }
}

fn sanitize_id_token(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "default".to_owned()
    } else {
        trimmed.to_owned()
    }
}

impl AudioDeviceDriver for RazerDriver {
    fn driver_id(&self) -> &'static str {
        "razer"
    }

    fn probe(&self, candidate: &DiscoveredDevice) -> Option<DeviceDescriptor> {
        let (spec, _role) = classify_candidate(candidate)?;
        Some(self.build_descriptor(spec, candidate))
    }

    fn probe_devices(&self, candidates: &[DiscoveredDevice]) -> Vec<DeviceBinding> {
        let mut dongles: Vec<(&'static ModelSpec, &DiscoveredDevice)> = Vec::new();
        let mut bt_devices: Vec<(&'static ModelSpec, &DiscoveredDevice)> = Vec::new();
        let mut cases: Vec<(&'static ModelSpec, &DiscoveredDevice)> = Vec::new();

        for candidate in candidates {
            let Some((spec, role)) = classify_candidate(candidate) else {
                continue;
            };
            match role {
                RazerEndpointRole::UsbDongle => dongles.push((spec, candidate)),
                RazerEndpointRole::Bluetooth => bt_devices.push((spec, candidate)),
                RazerEndpointRole::ChargingCase => cases.push((spec, candidate)),
                _ => {}
            }
        }

        if dongles.is_empty() && bt_devices.is_empty() && cases.is_empty() {
            return Vec::new();
        }

        let unambiguous = dongles.len() <= 1 && bt_devices.len() <= 1 && cases.len() <= 1;
        if unambiguous
            && let Some((spec, primary)) = dongles
                .first()
                .or_else(|| bt_devices.first())
                .or_else(|| cases.first())
                .copied()
        {
            let mut endpoint_ids = Vec::with_capacity(3);
            if let Some((_, d)) = dongles.first() {
                endpoint_ids.push(d.endpoint_id.clone());
            }
            if let Some((_, b)) = bt_devices.first() {
                endpoint_ids.push(b.endpoint_id.clone());
            }
            if let Some((_, c)) = cases.first() {
                endpoint_ids.push(c.endpoint_id.clone());
            }
            return vec![DeviceBinding {
                descriptor: self.build_descriptor(spec, primary),
                endpoint_ids,
                background: !dongles.is_empty(),
            }];
        }

        // Ambiguous multi-instance topology: keep every matched endpoint separate rather than
        // guessing cross-transport ownership.
        let mut bindings = Vec::with_capacity(dongles.len() + bt_devices.len() + cases.len());
        for (spec, d) in dongles {
            bindings.push(DeviceBinding {
                descriptor: self.build_descriptor(spec, d),
                endpoint_ids: vec![d.endpoint_id.clone()],
                background: true,
            });
        }
        for (spec, b) in bt_devices {
            bindings.push(DeviceBinding {
                descriptor: self.build_descriptor(spec, b),
                endpoint_ids: vec![b.endpoint_id.clone()],
                background: false,
            });
        }
        for (spec, c) in cases {
            bindings.push(DeviceBinding {
                descriptor: self.build_descriptor(spec, c),
                endpoint_ids: vec![c.endpoint_id.clone()],
                background: false,
            });
        }
        bindings
    }

    fn open_session<'a>(
        &'a self,
        device: &'a MatchedDevice,
        events: EventSink,
    ) -> BoxFuture<'a, Result<Box<dyn AudioDeviceSession>, ContractError>> {
        Box::pin(async move {
            let endpoints = ResolvedEndpoints::from_matched(device);
            if endpoints.usb_endpoint_id.is_none()
                && endpoints.bt_mac.is_none()
                && endpoints.case_endpoint_id.is_none()
            {
                let en = Locale::english();
                let view = self.catalog.for_locale(&en);
                return Err(ContractError::new(
                    ContractErrorCode::UnknownDevice,
                    tr(&view, "error.unknown_device")?,
                ));
            }

            let matched_arc = Arc::new(Mutex::new(device.clone()));
            let provider = Arc::new(RazerTransportProvider::with_proxy(
                self.backend.clone(),
                Arc::clone(&matched_arc),
                self.proxy.as_deref(),
            ));
            let session = RazerSession::new(
                device.binding.descriptor.clone(),
                matched_arc,
                Arc::clone(&self.catalog),
                provider,
                events,
                self.jobs.clone(),
                self.enable_background_poll,
            );
            Ok(Box::new(session) as Box<dyn AudioDeviceSession>)
        })
    }
}

/// Expose localized firmware error mapping helper for unit/integration tests.
#[must_use]
pub fn map_firmware_err_for_locale(
    err: &open_audioctl_razer::RazerFirmwareError,
    catalog: &LocaleCatalog,
    locale: &Locale,
) -> ContractError {
    let view = catalog.for_locale(locale);
    map_firmware_error(err, &view)
}
