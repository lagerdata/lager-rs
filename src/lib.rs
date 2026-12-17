//! First-class Rust access to [Lager](https://lagerdata.com) nets, so
//! embedded developers can write their entire hardware-in-the-loop test
//! suite in Rust and run it with `cargo test` — no Python required.
//!
//! The crate is a pure HTTP/JSON client of the Lager box's API on port
//! 9000: power supplies, battery simulators, e-loads, solar simulators,
//! GPIO, ADC, DAC, thermocouples, bench multimeters, watt meters, energy analyzers, SPI, I2C,
//! USB hub ports, robot arms, webcams, microphones, routers, Bluetooth LE sniffers, and
//! (behind the `uart` feature) streaming UART. Box-level capabilities — the box's own BLE adapter
//! ([`LagerBox::ble`]), WiFi interface ([`LagerBox::wifi`]), and BluFi
//! ESP32 provisioning ([`LagerBox::blufi`]) — are exposed the same way.
//! Debug-probe nets ([`nets::debug::DebugNet`]) talk to the box's debug
//! service on port 8765 for flash/erase/reset/memory-read and RTT log
//! streaming; behind the `rtt` feature they also open bi-directional
//! (interactive) RTT sessions against boxes >= 0.35.0.
//!
//! # Quickstart
//!
//! ```toml
//! [dev-dependencies]
//! lager = { package = "lager-net", version = "0.17" }
//! ```
//!
//! ```no_run
//! # #[cfg(feature = "blocking")]
//! # mod demo {
//! use lager::{LagerBox, Level};
//!
//! #[test]
//! fn dut_boots_at_3v3() -> lager::Result<()> {
//!     let lager = LagerBox::from_env()?; // reads LAGER_BOX_HOST
//!     let supply = lager.supply("supply1");
//!     let boot_ok = lager.gpio("boot_ok");
//!
//!     supply.set_voltage(3.3)?;
//!     supply.enable()?;
//!     // Hardware-timed wait on the box; returns elapsed seconds.
//!     let t = boot_ok.wait_for_level(Level::High, 5.0)?;
//!     println!("booted in {t:.3}s");
//!     supply.disable()
//! }
//! # }
//! # fn main() {}
//! ```
//!
//! # Concurrency
//!
//! The box serializes access per physical instrument (a single-owner
//! hardware service with per-device locks), so parallel cargo tests can
//! never interleave I/O on one instrument. Tests sharing a *net* still
//! observe each other's state changes — partition nets across tests or run
//! `cargo test -- --test-threads=1` when that matters.
//!
//! # Boxes behind an authenticating gateway
//!
//! Boxes fronted by an authenticating reverse proxy (gateway) reject
//! unauthenticated traffic with 401 + an `X-Gateway-Auth-Url` header. The
//! crate handles this transparently: it reuses the session created by
//! `lager login <auth_url>` (the Lager CLI's token store in
//! `~/.lager_gateway_auth`), attaches `Authorization: Bearer` to every
//! request — including debug-service and UART Socket.IO traffic — and
//! refreshes expired access tokens automatically. For CI or machines
//! without a CLI login, pin a token with
//! [`LagerBoxBuilder::bearer_token`] or the `LAGER_GATEWAY_TOKEN`
//! environment variable. Plain (ungated) boxes are unaffected: no header
//! is sent and no code path runs. When no usable credential exists, calls
//! fail with [`Error::AuthRequired`] naming the auth server to log into.
//!
//! The raw-TCP debug ports (GDB, OpenOCD, RTT telnet) are not published on
//! a gated box; [`LagerBox::debug_tunnel`] reaches them through the
//! gateway, and connects directly on a plain box. For HTTP endpoints the
//! typed API does not cover yet, [`LagerBox::bearer_token`] returns the
//! token to attach.
//!
//! # Box service restarts
//!
//! The box HTTP server restarts itself (via its supervisor) when it detects
//! a wedged USB context; the port is down for a few seconds. A gateway in
//! front of the box answers that window with HTTP 502 and
//! `X-Gateway-Error: upstream_unavailable`. Requests that are safe to
//! repeat ([`is_retry_safe`]: reads, USB port enable/disable/state,
//! absolute setpoints, `/lock` GET, net listing, status) are retried with a
//! 1s/2s/3s backoff for up to 9s ([`RetryPolicy`], configurable via
//! [`LagerBoxBuilder::upstream_retry`]); each retry is logged at `warn`
//! through the `log` facade. Other requests, and exhausted retries, fail
//! with [`Error::BoxServiceUnavailable`]. A 502 without that header is not
//! retried and surfaces as [`Error::Box`] as before.
//!
//! # Features
//!
//! - `blocking` *(default)*: the [`LagerBox`] client on `ureq` — no tokio
//!   in the dependency tree.
//! - `async`: the [`AsyncLagerBox`] client on `reqwest`/tokio. Both clients
//!   share one wire layer ([`wire`]) so they cannot drift.
//! - `uart`: streaming UART sessions over Socket.IO ([`nets::uart::Uart`];
//!   with `async` too, `nets::uart::AsyncUart`).
//! - `rtt`: bi-directional RTT sessions over Socket.IO
//!   ([`nets::rtt::RttSession`], box >= 0.35.0; with `async` too,
//!   `nets::rtt::AsyncRttSession`). The one-way RTT log stream needs no
//!   feature on either client.
//! - `scope-trace`: scope waveform capture over the box's `/scope/<net>/ws`
//!   WebSocket (`Scope::capture` / `Scope::stream`; see
//!   [`nets::scope_trace`]).
//! - `admin`: box setup and management through `LagerBox::admin()`: saved
//!   nets, net and box metadata, the instrument list, the bench manifest,
//!   custom drivers, binaries, file download, custom-device assignment and
//!   diagnostics (see the `admin` module).
//!
//! # Not yet on the HTTP API
//!
//! A few things the box's Python API does have no box HTTP route yet: logic
//! analyzer, rotation and actuate nets, e-load enable/disable, battery ESR,
//! BLE GATT and WiFi disconnect among them. `MISSING_ENDPOINTS.md` in the
//! crate repository lists them, with what the box serves that the crate does
//! not wrap yet.

#![deny(missing_docs)]

#[cfg(feature = "admin")]
pub mod admin;
mod auth;
#[cfg(any(feature = "blocking", feature = "async"))]
mod chunked;
mod error;
pub mod nets;
mod retry;
#[cfg(any(feature = "blocking", feature = "async"))]
mod tunnel;
pub mod wire;

#[cfg(feature = "async")]
mod async_client;
#[cfg(feature = "blocking")]
mod client;

pub use error::{Error, Result};
pub use retry::{is_retry_safe, RetryPolicy};

#[cfg(all(feature = "admin", feature = "blocking"))]
pub use admin::Admin;
#[cfg(all(feature = "admin", feature = "async"))]
pub use admin::AsyncAdmin;
#[cfg(feature = "admin")]
pub use admin::{
    BenchManifest, BinaryAdded, BinaryEntry, BinaryList, BoxMetadata, CableId, CatalogDevice,
    CustomDevices, DeviceAssigned, DeviceAssignment, DeviceRemoval, DriverDeps, DriverEntry,
    DriverInstall, DriverRemoval, Instrument, JlinkDiagnosis, NetMetadata, NetMetadataFields,
    NetMetadataUpdate, PowerUpDevice, PowerUpLevel, PowerUpPin, PowerUpReport, PowerUpSet,
    SerialCable, UsbDiagnosis, UsbHubDiagnosis, VisaDiagnosis,
};

/// Environment variable read by `from_env` constructors (`LAGER_BOX_HOST`).
pub const BOX_HOST_ENV: &str = "LAGER_BOX_HOST";

/// Environment variable that overrides the debug-service base URL
/// (`LAGER_DEBUG_SERVICE_URL`), e.g. `http://127.0.0.1:8765` when tunneling.
pub const DEBUG_SERVICE_URL_ENV: &str = "LAGER_DEBUG_SERVICE_URL";

/// Environment variable holding a bearer token for boxes behind an
/// authenticating gateway (`LAGER_GATEWAY_TOKEN`). When set, every request
/// carries `Authorization: Bearer <token>`. Equivalent to
/// `LagerBoxBuilder::bearer_token`.
pub const GATEWAY_TOKEN_ENV: &str = "LAGER_GATEWAY_TOKEN";

/// Environment variable that overrides the path of the Lager CLI's gateway
/// token store (`LAGER_GATEWAY_AUTH_FILE`; default `~/.lager_gateway_auth`).
/// The crate reads sessions created by `lager login` from this file, so the
/// same name/semantics as the CLI are honored.
pub const GATEWAY_AUTH_FILE_ENV: &str = "LAGER_GATEWAY_AUTH_FILE";

#[cfg(feature = "blocking")]
pub use client::{BoxLockGuard, LagerBox, LagerBoxBuilder};

#[cfg(feature = "async")]
pub use async_client::{AsyncLagerBox, AsyncLagerBoxBuilder};

// Net handle types and their vocabularies, re-exported at the crate root
// for ergonomic imports (`use lager::{LagerBox, Level, EloadMode};`).
pub use nets::audio::{
    AudioDetection, AudioLevel, AudioRecording, AudioWait, NoiseFloor, Threshold, AUDIO_SINCE,
};
pub use nets::battery::BatteryMode;
#[cfg(feature = "async")]
pub use nets::ble::AsyncBleSession;
#[cfg(feature = "blocking")]
pub use nets::ble::BleSession;
pub use nets::ble::{
    BleSessionMessage, BleSessionNotifications, BleSessionOptions, GattChar, SESSION_SINCE,
};
pub use nets::ble_sniffer::{
    AddressType, SnifferCapture, SnifferErrorKind, SnifferJob, SnifferJobState, SnifferOptions,
    SnifferResult, SnifferStatus, SnifferStop, BLE_SNIFFER_SINCE,
};
pub use nets::blufi::BlufiOpMode;
pub use nets::debug::{
    ConnectOptions, EraseOptions, FirmwareKind, FlashOptions, RttOptions, Transport,
};
pub use nets::dfu::DfuOptions;
pub use nets::dmm::{DmmFunction, DmmOptions, DmmReading};
pub use nets::eload::{CurrentRange, EloadMode, EloadRange, EloadVon, ELOAD_RANGE_VON_SINCE};
pub use nets::gpio::{Level, WaitForLevelOptions};
pub use nets::hsm::{GenerateKey, GeneratedKey, HsmAuth, HsmInfo, HsmObject};
pub use nets::router::{AccessListEntry, RouterBaseline, SecurityProfile};
pub use nets::scope::{
    Acquisition, AcquisitionMode, CursorMeasurement, CursorReadings, CursorSettings, Cursors,
    DisplaySettings, EdgeTrigger, FftOptions, FftPane, FftWindow, MathTrace, Measurement,
    Measurements, Persistence, Roll, RollMode, ScopeCapabilities, ScopeChannelState, ScopeState,
    ScopeTimebase, ScopeTriggerState, SpectralPeak, Spectrum, TriggerMode, TriggerSettings, Zoom,
};
pub use nets::scope_trace::{ScopeCapture, TraceChannel, TraceCoupling};
pub use nets::spi::{BitOrder, CsActive, CsMode, SpiConfig, SpiOptions, SpiTransfer};
pub use nets::supply::ProtectionLimits;
pub use nets::webcam::{
    CameraMode, CameraModes, FrameSize, RecordOptions, RecordedVideo, Rotation, SnapshotFrame,
    SnapshotOptions, ViewChange, WebcamRecording, WebcamRegion, WebcamSnapshot, WebcamStreamDetail,
    WebcamView, WEBCAM_VIEW_SINCE,
};

/// Debug-service response types.
pub use wire::{
    DebugConnection, DebugHealth, DebugHealthDetailed, DebugInfo, DebugOutput, DebugServiceStatus,
    DebugStatus, EraseRange, EraseReport, FlashReport, GdbServer,
};

#[cfg(feature = "blocking")]
pub use nets::{
    adc::Adc, arm::Arm, audio::Audio, battery::Battery, ble::Ble, ble_sniffer::BleSniffer,
    blufi::Blufi, custom::CustomNet, dac::Dac, debug::DebugNet, debug::RttStream, dfu::Dfu,
    dmm::Dmm, eload::Eload, energy::EnergyAnalyzer, gpio::Gpio, hsm::Hsm, i2c::I2c, router::Router,
    scope::Scope, solar::Solar, spi::Spi, supply::Supply, thermocouple::Thermocouple, usb::UsbPort,
    watt::WattMeter, webcam::Webcam, wifi::Wifi,
};

#[cfg(feature = "async")]
pub use nets::{
    adc::AsyncAdc, arm::AsyncArm, audio::AsyncAudio, battery::AsyncBattery, ble::AsyncBle,
    ble_sniffer::AsyncBleSniffer, blufi::AsyncBlufi, custom::AsyncCustomNet, dac::AsyncDac,
    debug::AsyncDebugNet, dfu::AsyncDfu, dmm::AsyncDmm, eload::AsyncEload,
    energy::AsyncEnergyAnalyzer, gpio::AsyncGpio, hsm::AsyncHsm, i2c::AsyncI2c,
    router::AsyncRouter, scope::AsyncScope, solar::AsyncSolar, spi::AsyncSpi, supply::AsyncSupply,
    thermocouple::AsyncThermocouple, usb::AsyncUsbPort, watt::AsyncWattMeter, webcam::AsyncWebcam,
    wifi::AsyncWifi,
};

#[cfg(feature = "uart")]
pub use nets::uart::{Parity, StopBits, Uart, UartConfig};

#[cfg(feature = "rtt")]
pub use nets::rtt::RttSession;

#[cfg(feature = "async")]
pub use nets::debug::AsyncRttStream;

#[cfg(all(feature = "uart", feature = "async"))]
pub use nets::uart::AsyncUart;

#[cfg(all(feature = "rtt", feature = "async"))]
pub use nets::rtt::AsyncRttSession;

#[cfg(feature = "scope-trace")]
pub use nets::scope_trace::ScopeStream;

// Structured result types, re-exported from the wire layer.
pub use nets::arm::ArmAcceleration;
pub use nets::i2c::I2cEffectiveConfig;
pub use nets::spi::SpiEffectiveConfig;
pub use nets::usb::{UsbCycleOutcome, UsbCycleReport, UsbRecoverReport};
pub use wire::{
    ArmPosition, BatteryModel, BatteryModelEntry, BatteryModelPoint, BatteryState,
    BleCharacteristic, BleDevice, BleDeviceInfo, BleNotifications, BleService,
    BlufiCustomDataReply, BlufiDeviceInfo, BlufiModeReport, BlufiNetwork, BlufiProvisionResult,
    BlufiStatus, BoxCapabilities, BoxLock, BoxStatus, DfuDevice, DfuOutput, EloadState,
    EnergyReading, EnergyStats, Health, NetRecord, NetState, NetSummary, RouterSystemInfo,
    SafetyLimits, StatSummary, SupplyState, UartSession, UsbDeviceFilter, UsbDeviceInfo,
    WattReading, WebcamStatus, WebcamStream, WifiAccessPoint, WifiConnection, WifiInterface,
};
