//! Core data types and enums for the Razer V4 HID/BLE protocol.

use std::fmt;

use open_audioctl_transport::TransportError;

use super::{
    ANC_BYTE_AMBIENT, ANC_BYTE_ANC, ANC_BYTE_OFF, EQ_PRESET_CUSTOM, EQ_PRESET_GAME,
    EQ_PRESET_MOVIE, EQ_PRESET_MUSIC, INPUT_SOURCE_BLUETOOTH, INPUT_SOURCE_USB, STATUS_OK,
    TX_DONGLE, TX_EARBUDS,
};

/// One Razer V4 command request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V4Request {
    /// Transaction ID / target prefix (`0x60` earbuds, `0xE0` dongle).
    pub tx: u8,
    /// Command class byte.
    pub cls: u8,
    /// Command opcode byte.
    pub cmd: u8,
    /// Command argument bytes (`0..=53`).
    pub args: Vec<u8>,
}

impl V4Request {
    /// Construct a V4 request addressed to the earbuds (`tx = 0x60`).
    #[must_use]
    pub fn earbuds(cls: u8, cmd: u8, args: &[u8]) -> Self {
        Self {
            tx: TX_EARBUDS,
            cls,
            cmd,
            args: args.to_vec(),
        }
    }

    /// Construct a V4 request addressed directly to the USB 2.4 GHz dongle (`tx = 0xE0`).
    #[must_use]
    pub fn dongle(cls: u8, cmd: u8, args: &[u8]) -> Self {
        Self {
            tx: TX_DONGLE,
            cls,
            cmd,
            args: args.to_vec(),
        }
    }
}

/// Decoded Razer V4 command response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V4Response {
    /// Response status byte (`0x02` = OK, `0x03` = command failed/rejected, `0x04` = timeout, `0x05` = unsupported).
    pub status: u8,
    /// Decoded argument bytes.
    pub args: Vec<u8>,
}

impl V4Response {
    /// Return `true` when the device accepted the command (`status == 0x02`).
    #[must_use]
    pub const fn is_ok(&self) -> bool {
        self.status == STATUS_OK
    }
}

/// Error returned by Razer V4 protocol operations.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RazerProtocolError {
    /// Target endpoint or device was not found.
    NotFound(String),
    /// Caller supplied an out-of-range or unsupported setting value.
    InvalidArgs(String),
    /// Underlying HID or BLE transport failure.
    Transport(String),
    /// Device rejected the command or returned malformed framing.
    Protocol(String),
    /// Device rejected the command with status `0x03` (typically requires both earbuds connected).
    RejectedSingleBud(String),
    /// Command exchange exceeded its deadline.
    Timeout(String),
}

impl fmt::Display for RazerProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(msg)
            | Self::InvalidArgs(msg)
            | Self::Transport(msg)
            | Self::Protocol(msg)
            | Self::RejectedSingleBud(msg)
            | Self::Timeout(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for RazerProtocolError {}

impl From<TransportError> for RazerProtocolError {
    fn from(err: TransportError) -> Self {
        match err {
            TransportError::NotFound(msg) => Self::NotFound(msg),
            TransportError::Timeout(msg) => Self::Timeout(msg),
            TransportError::Protocol(msg) => Self::Protocol(msg),
            other => Self::Transport(other.to_string()),
        }
    }
}

/// Active wireless audio route between host and Razer Hammerhead V3 earbuds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RazerRoute {
    /// 2.4 GHz `HyperSpeed` USB dongle link.
    UsbDongle,
    /// Bluetooth Classic / BLE link.
    Bluetooth,
}

impl RazerRoute {
    /// Wire identifier for this route.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UsbDongle => "usb",
            Self::Bluetooth => "bluetooth",
        }
    }
}

/// High-level earbud link availability derived from `18/9A` and fallback probes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LinkAvailability {
    /// Both left and right earbuds are connected (`mask == 3`).
    BothConnected,
    /// Only one earbud is connected (`mask == 1` or `2`, or single-bud partner over BLE).
    SingleEarbud,
    /// No earbuds are connected.
    Disconnected,
}

impl LinkAvailability {
    /// Derive [`LinkAvailability`] and active [`RazerRoute`] from `(dongle_link, bt_link)` bitmasks.
    #[must_use]
    pub const fn from_links(dongle_link: u8, bt_link: u8) -> (Self, Option<RazerRoute>) {
        let (active, route) = if dongle_link != 0 {
            (dongle_link, Some(RazerRoute::UsbDongle))
        } else if bt_link != 0 {
            (bt_link, Some(RazerRoute::Bluetooth))
        } else {
            (0, None)
        };
        let avail = match active {
            3 => Self::BothConnected,
            1 | 2 => Self::SingleEarbud,
            _ => Self::Disconnected,
        };
        (avail, route)
    }

    /// Return `true` when full bidirectional settings writes are permitted.
    #[must_use]
    pub const fn can_write(self) -> bool {
        matches!(self, Self::BothConnected)
    }
}

/// Noise-control mode supported by Razer Hammerhead V3 `HyperSpeed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AncMode {
    /// Active Noise Cancellation.
    Anc,
    /// Ambient / Quick Attention transparency.
    Ambient,
    /// Noise control disabled.
    Off,
}

impl AncMode {
    /// Stable wire string value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Anc => "anc",
            Self::Ambient => "ambient",
            Self::Off => "off",
        }
    }

    /// Wire byte sent in `18/06` / read in `18/86`.
    #[must_use]
    pub const fn to_wire_byte(self) -> u8 {
        match self {
            Self::Anc => ANC_BYTE_ANC,
            Self::Ambient => ANC_BYTE_AMBIENT,
            Self::Off => ANC_BYTE_OFF,
        }
    }

    /// Decode a wire byte into [`AncMode`].
    #[must_use]
    pub const fn from_wire_byte(byte: u8) -> Option<Self> {
        match byte {
            ANC_BYTE_OFF => Some(Self::Off),
            ANC_BYTE_ANC => Some(Self::Anc),
            ANC_BYTE_AMBIENT => Some(Self::Ambient),
            _ => None,
        }
    }

    /// Parse a stable wire string (`"anc"`, `"ambient"`, `"off"`).
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "anc" => Some(Self::Anc),
            "ambient" => Some(Self::Ambient),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}

/// Built-in and custom equalizer presets on Razer Hammerhead V3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum EqPreset {
    /// Game preset (`0x01`).
    Game,
    /// Music preset (`0x02`).
    Music,
    /// Movie preset (`0x03`).
    Movie,
    /// Custom 10-band user curve (`0x1F`).
    Custom,
}

impl EqPreset {
    /// Stable wire string key.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Game => "game",
            Self::Music => "music",
            Self::Movie => "movie",
            Self::Custom => "custom",
        }
    }

    /// Wire preset ID byte.
    #[must_use]
    pub const fn to_wire_id(self) -> u8 {
        match self {
            Self::Game => EQ_PRESET_GAME,
            Self::Music => EQ_PRESET_MUSIC,
            Self::Movie => EQ_PRESET_MOVIE,
            Self::Custom => EQ_PRESET_CUSTOM,
        }
    }

    /// Decode a wire preset ID byte.
    #[must_use]
    pub const fn from_wire_id(id: u8) -> Self {
        match id {
            EQ_PRESET_GAME => Self::Game,
            EQ_PRESET_MUSIC => Self::Music,
            EQ_PRESET_MOVIE => Self::Movie,
            _ => Self::Custom,
        }
    }

    /// Parse a stable wire string (`"game"`, `"music"`, `"movie"`, `"custom"`).
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "game" => Some(Self::Game),
            "music" => Some(Self::Music),
            "movie" => Some(Self::Movie),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }
}

/// Active wireless input source selector (`18/1D` / `18/9D`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum InputSource {
    /// 2.4 GHz `HyperSpeed` USB dongle (`0x01`).
    Usb,
    /// Bluetooth (`0x00`).
    Bluetooth,
}

impl InputSource {
    /// Stable wire string value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Usb => "usb",
            Self::Bluetooth => "bluetooth",
        }
    }

    /// Wire byte (`0x01` USB, `0x00` Bluetooth).
    #[must_use]
    pub const fn to_wire_byte(self) -> u8 {
        match self {
            Self::Usb => INPUT_SOURCE_USB,
            Self::Bluetooth => INPUT_SOURCE_BLUETOOTH,
        }
    }

    /// Decode a wire byte.
    #[must_use]
    pub const fn from_wire_byte(byte: u8) -> Option<Self> {
        match byte {
            INPUT_SOURCE_USB => Some(Self::Usb),
            INPUT_SOURCE_BLUETOOTH => Some(Self::Bluetooth),
            _ => None,
        }
    }

    /// Parse a stable wire string (`"usb"`, `"bluetooth"`).
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "usb" => Some(Self::Usb),
            "bluetooth" => Some(Self::Bluetooth),
            _ => None,
        }
    }
}

/// Single earbud in-ear wear sensor reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WearSide {
    /// Earbud is seated in ear.
    InEar,
    /// Earbud is removed.
    Removed,
}

/// Paired left/right wear sensor readings from `18/9F`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WearStatus {
    /// Left earbud wear state.
    pub left: WearSide,
    /// Right earbud wear state.
    pub right: WearSide,
}

/// Microphone mute state reported by `18/84`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicMuteState {
    /// Microphone is muted.
    Muted,
    /// Microphone is active/unmuted.
    Unmuted,
    /// Reading unavailable.
    Unknown,
}

/// Last-known cached charge levels across left, right, and charging case cells.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CachedEarbudBattery {
    /// Cached left earbud percentage (`0..=100`).
    pub left: Option<u8>,
    /// Cached right earbud percentage (`0..=100`).
    pub right: Option<u8>,
    /// Cached charging case percentage (`0..=100`).
    pub case: Option<u8>,
}

/// Live + cached True Wireless Stereo battery state for Razer earbuds and case.
#[expect(
    clippy::struct_excessive_bools,
    reason = "flat DTO storing live/charging state for left, right, and case battery cells"
)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EarbudBattery {
    /// Left earbud charge (`0..=100`).
    pub left: Option<u8>,
    /// Right earbud charge (`0..=100`).
    pub right: Option<u8>,
    /// Charging case charge (`0..=100`).
    pub case: Option<u8>,
    /// Whether `left` was observed live on the current poll.
    pub left_live: bool,
    /// Whether `right` was observed live on the current poll.
    pub right_live: bool,
    /// Whether `case` was observed live on the current poll.
    pub case_live: bool,
    /// Whether the left earbud is charging.
    pub left_charging: bool,
    /// Whether the right earbud is charging.
    pub right_charging: bool,
    /// Whether the charging case is charging.
    pub case_charging: bool,
}

impl EarbudBattery {
    /// Construct an empty battery reading with no known cells.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            left: None,
            right: None,
            case: None,
            left_live: false,
            right_live: false,
            case_live: false,
            left_charging: false,
            right_charging: false,
            case_charging: false,
        }
    }

    /// Return the lowest live earbud percentage, falling back to cached earbud percentages.
    #[must_use]
    pub fn min_percent(self) -> Option<u8> {
        let live_min = match (
            self.left_live.then_some(self.left).flatten(),
            self.right_live.then_some(self.right).flatten(),
        ) {
            (Some(l), Some(r)) => Some(l.min(r)),
            (Some(l), None) => Some(l),
            (None, Some(r)) => Some(r),
            (None, None) => None,
        };
        if live_min.is_some() {
            return live_min;
        }
        match (self.left, self.right) {
            (Some(l), Some(r)) => Some(l.min(r)),
            (Some(l), None) => Some(l),
            (None, Some(r)) => Some(r),
            (None, None) => None,
        }
    }

    /// Merge fresh live readings with previously cached values so earbuds resting in the case
    /// keep reporting their last-known level with `*_live = false`.
    #[must_use]
    pub fn merge_with_cached(
        self,
        cached: CachedEarbudBattery,
    ) -> (Self, CachedEarbudBattery, bool) {
        let mut next_cache = cached;
        let mut changed = false;

        let (left, left_live) =
            merge_cell(self.left, cached.left, &mut next_cache.left, &mut changed);
        let (right, right_live) = merge_cell(
            self.right,
            cached.right,
            &mut next_cache.right,
            &mut changed,
        );
        let (case, case_live) =
            merge_cell(self.case, cached.case, &mut next_cache.case, &mut changed);

        (
            Self {
                left,
                right,
                case,
                left_live,
                right_live,
                case_live,
                left_charging: self.left_charging && left_live,
                right_charging: self.right_charging && right_live,
                case_charging: self.case_charging && case_live,
            },
            next_cache,
            changed,
        )
    }
}

fn merge_cell(
    live: Option<u8>,
    cached: Option<u8>,
    slot: &mut Option<u8>,
    changed: &mut bool,
) -> (Option<u8>, bool) {
    match live {
        Some(v) => {
            if *slot != Some(v) {
                *slot = Some(v);
                *changed = true;
            }
            (Some(v), true)
        }
        None => (cached, false),
    }
}
