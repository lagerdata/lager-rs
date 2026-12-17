//! Sans-io wire layer: request builders and response parsers for the Lager
//! box HTTP API on port 9000.
//!
//! Everything in this module is pure data-in/data-out. Both the blocking
//! client ([`crate::LagerBox`]) and the async client run the exact same
//! builders and parsers, so the two transports cannot drift apart.

use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::error::{Error, Result};

/// Default port of the box HTTP server (`box_http_server.py`).
pub const DEFAULT_PORT: u16 = 9000;

/// Port of the box debug service (`lager.debug.service`), published on the
/// box host. Debug nets talk here rather than to the port-9000 server.
pub const DEBUG_SERVICE_PORT: u16 = 8765;

/// Default HTTP timeout for quick net commands, matching the Lager CLI's
/// 10-second budget.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// HTTP method of a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// HTTP GET.
    Get,
    /// HTTP POST with a JSON body.
    Post,
    /// HTTP PUT with a JSON body (`/nets/<name>/safety-limits`).
    Put,
    /// HTTP DELETE (`/uart/sessions/<net>`).
    Delete,
}

/// Client-side timeout policy for one request.
///
/// Mirrors the Lager CLI's budgets: quick commands get the 10s default,
/// while actions that block on the box for a caller-controlled duration
/// (watt/energy integration windows, `wait_for_level`) widen or drop the
/// client timeout so a healthy request is never aborted mid-measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timeout {
    /// Use the client's configured default (10s unless overridden).
    Default,
    /// Use this specific timeout.
    After(Duration),
    /// No client-side timeout at all (e.g. an unbounded `wait_for_level`).
    Unbounded,
}

/// One fully-described HTTP request to the box, transport-agnostic.
#[derive(Debug, Clone)]
pub struct HttpRequest {
    /// HTTP method.
    pub method: Method,
    /// Path relative to the box base URL, e.g. `"/net/command"`.
    pub path: String,
    /// JSON body for POST requests.
    pub body: Option<Value>,
    /// Client-side timeout policy.
    pub timeout: Timeout,
}

/// A request whose body, and answer, are bytes rather than JSON: uploads
/// and file downloads (admin routes and `BleSniffer::download`).
#[derive(Debug, Clone)]
pub(crate) struct RawRequest {
    pub(crate) method: Method,
    pub(crate) path: String,
    pub(crate) body: Option<RawBody>,
    pub(crate) timeout: Timeout,
}

/// A request body and its media type.
#[derive(Debug, Clone)]
pub(crate) struct RawBody {
    pub(crate) content_type: String,
    pub(crate) bytes: Vec<u8>,
}

#[cfg(feature = "admin")]
impl RawBody {
    /// A JSON body.
    pub(crate) fn json(value: &Value) -> Self {
        RawBody {
            content_type: "application/json".to_string(),
            bytes: serde_json::to_vec(value).unwrap_or_default(),
        }
    }
}

/// One part of a `multipart/form-data` body: a form field, or a file when
/// `filename` is set.
#[cfg(feature = "admin")]
pub(crate) struct FormPart<'a> {
    pub(crate) name: &'a str,
    pub(crate) filename: Option<&'a str>,
    pub(crate) content_type: Option<&'a str>,
    pub(crate) data: &'a [u8],
}

/// Encode a `multipart/form-data` body (RFC 7578). The boundary is chosen so
/// that it occurs in no part, which keeps the encoding deterministic for a
/// given input.
#[cfg(feature = "admin")]
pub(crate) fn multipart(parts: &[FormPart<'_>]) -> RawBody {
    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }
    let mut n = 0u32;
    let boundary = loop {
        let candidate = format!("lager-net-boundary-{n}");
        if !parts.iter().any(|p| contains(p.data, candidate.as_bytes())) {
            break candidate;
        }
        n += 1;
    };
    // Header values are quoted; a quote or line break in one would end it.
    let quote = |s: &str| s.replace(['"', '\r', '\n'], "_");
    let mut bytes = Vec::new();
    for part in parts {
        bytes.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        let mut disposition = format!(
            "Content-Disposition: form-data; name=\"{}\"",
            quote(part.name)
        );
        if let Some(filename) = part.filename {
            disposition.push_str(&format!("; filename=\"{}\"", quote(filename)));
        }
        bytes.extend_from_slice(disposition.as_bytes());
        bytes.extend_from_slice(b"\r\n");
        if let Some(content_type) = part.content_type {
            bytes.extend_from_slice(format!("Content-Type: {content_type}\r\n").as_bytes());
        }
        bytes.extend_from_slice(b"\r\n");
        bytes.extend_from_slice(part.data);
        bytes.extend_from_slice(b"\r\n");
    }
    bytes.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    RawBody {
        content_type: format!("multipart/form-data; boundary={boundary}"),
        bytes,
    }
}

/// A complete operation: the request to send plus the parser that turns the
/// box's response envelope into a typed value. Net handles build these; the
/// sync/async clients only execute them.
pub struct Op<T> {
    /// The request to send.
    pub req: HttpRequest,
    /// Parser applied to the successful response envelope.
    pub parse: fn(CommandResponse) -> Result<T>,
}

// ---------------------------------------------------------------------------
// Response envelope
// ---------------------------------------------------------------------------

/// The common response envelope every box command endpoint returns:
/// `{"success": bool, "action": ..., "message": ..., "value": ..., "state": ...}`.
#[derive(Debug, Clone, Deserialize)]
pub struct CommandResponse {
    /// Whether the box executed the command.
    #[serde(default)]
    pub success: bool,
    /// Echo of the action that ran.
    #[serde(default)]
    pub action: Option<String>,
    /// Human-readable result message (what the CLI prints).
    #[serde(default)]
    pub message: Option<String>,
    /// Structured result value, shape depends on the action.
    #[serde(default)]
    pub value: Option<Value>,
    /// Structured state object (supply/battery `state`, usb port state).
    #[serde(default)]
    pub state: Option<Value>,
    /// Error message when `success` is false.
    #[serde(default)]
    pub error: Option<String>,
    /// Any endpoint-specific extra fields (e.g. SPI's top-level `word_size`).
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Interpret a raw `(status, body)` pair as the command envelope, applying
/// the box's error conventions:
///
/// - 200 + `success: true` is the only success shape.
/// - 501 means the box image predates the endpoint ([`Error::UnsupportedByBox`]).
/// - Everything else (including `success: false` with HTTP 200, which the box
///   uses for cross-role instrument conflicts) is [`Error::Box`].
pub fn parse_command(status: u16, body: Value) -> Result<CommandResponse> {
    let resp: CommandResponse = serde_json::from_value(body)
        .map_err(|e| Error::Decode(format!("invalid response envelope: {e}")))?;
    if status == 200 && resp.success {
        return Ok(resp);
    }
    let message = resp
        .error
        .or(resp.message)
        .unwrap_or_else(|| format!("HTTP {status}"));
    if status == 501 {
        return Err(Error::UnsupportedByBox { message });
    }
    Err(Error::Box { status, message })
}

// ---------------------------------------------------------------------------
// Generic request builders
// ---------------------------------------------------------------------------

/// Build a `POST /net/command` request (gpio, adc, dac, thermocouple,
/// watt-meter, eload, spi, i2c, energy-analyzer).
///
/// The `role` is sent as a hint; the box resolves the authoritative role from
/// its `saved_nets.json` and verifies the hint, so a typo'd net name or a
/// role mismatch fails loudly instead of driving the wrong instrument.
///
/// `role: None` omits the hint entirely and defers fully to the box's
/// resolution. Used for roles with saved-record aliases (router nets may be
/// saved as `"router"` or the legacy `"mikrotik"`; the box dispatches both
/// to the same handler, but a hint must match the saved string exactly).
pub fn net_command(
    netname: &str,
    role: impl Into<Option<&'static str>>,
    action: &str,
    params: Value,
    timeout: Timeout,
) -> HttpRequest {
    let mut body = json!({
        "netname": netname,
        "action": action,
        "params": params,
    });
    if let Some(role) = role.into() {
        body["role"] = json!(role);
    }
    HttpRequest {
        method: Method::Post,
        path: "/net/command".to_string(),
        body: Some(body),
        timeout,
    }
}

/// Build a `POST /supply/command` request.
pub fn supply_command(netname: &str, action: &str, params: Value) -> HttpRequest {
    HttpRequest {
        method: Method::Post,
        path: "/supply/command".to_string(),
        body: Some(json!({
            "netname": netname,
            "action": action,
            "params": params,
        })),
        timeout: Timeout::Default,
    }
}

/// Build a `POST /battery/command` request.
pub fn battery_command(netname: &str, action: &str, params: Value) -> HttpRequest {
    HttpRequest {
        method: Method::Post,
        path: "/battery/command".to_string(),
        body: Some(json!({
            "netname": netname,
            "action": action,
            "params": params,
        })),
        timeout: Timeout::Default,
    }
}

/// Build a `POST /usb/command` request (no `params` object on this endpoint).
pub fn usb_command(netname: &str, action: &str) -> HttpRequest {
    HttpRequest {
        method: Method::Post,
        path: "/usb/command".to_string(),
        body: Some(json!({
            "netname": netname,
            "action": action,
        })),
        timeout: Timeout::Default,
    }
}

/// Build a `POST /usb/command` cycle request (box >= 0.39.0). `off_time` is
/// the unpowered window in seconds (box default 1s, range 0.5-10); it rides
/// in the body only when set, so an older box that predates the key never
/// sees it. The client timeout is widened past the off window plus the
/// box-side re-enumeration watch, so a healthy slow cold boot is not
/// aborted mid-cycle.
pub fn usb_cycle(netname: &str, off_time: Option<f64>) -> HttpRequest {
    let mut body = json!({
        "netname": netname,
        "action": "cycle",
    });
    if let Some(secs) = off_time {
        body["off_time"] = json!(secs);
    }
    HttpRequest {
        method: Method::Post,
        path: "/usb/command".to_string(),
        body: Some(body),
        timeout: Timeout::After(Duration::from_secs_f64(30.0 + off_time.unwrap_or(1.0))),
    }
}

/// Build a box-level command request (`POST /ble/command`, `/wifi/command`,
/// `/blufi/command`). These endpoints drive the box's own hardware (its
/// Bluetooth adapter or wlan interface) rather than a saved net, so the body
/// carries only `{action, params}` — no `netname`.
pub fn box_command(path: &str, action: &str, params: Value, timeout: Timeout) -> HttpRequest {
    HttpRequest {
        method: Method::Post,
        path: path.to_string(),
        body: Some(json!({
            "action": action,
            "params": params,
        })),
        timeout,
    }
}

/// Build a plain GET request (discovery/health endpoints).
pub fn get(path: &str) -> HttpRequest {
    HttpRequest {
        method: Method::Get,
        path: path.to_string(),
        body: None,
        timeout: Timeout::Default,
    }
}

/// Normalize a user-supplied host string into a base URL.
///
/// Accepts a bare host/IP (`"192.168.1.42"`, `"mybox.tailnet.ts.net"`), a
/// `host:port` pair, or a full URL. The scheme defaults to `http` and the
/// port to [`DEFAULT_PORT`] (9000).
pub(crate) fn base_url(host: &str) -> Result<String> {
    base_url_with_port(host, DEFAULT_PORT)
}

/// Like [`base_url`] but uses `default_port` when the host has no explicit
/// port. Used for the debug-service URL, which defaults to 8765.
pub(crate) fn base_url_with_port(host: &str, default_port: u16) -> Result<String> {
    let input = host.trim();
    let (scheme, rest) = match input.split_once("://") {
        Some((scheme, rest)) => (scheme, rest),
        None => ("http", input),
    };
    let rest = rest.trim_end_matches('/');
    if scheme.is_empty() || rest.is_empty() {
        return Err(Error::Config(format!("invalid box host '{host}'")));
    }
    if rest.contains(':') {
        Ok(format!("{scheme}://{rest}"))
    } else {
        Ok(format!("{scheme}://{rest}:{default_port}"))
    }
}

/// Derive a sibling service base URL on the same host but a different port,
/// e.g. turn `http://192.168.1.42:9000` into `http://192.168.1.42:8765` for
/// the debug service. `base` is expected to be normalized by [`base_url`].
pub(crate) fn service_base(base: &str, port: u16) -> String {
    let (scheme, rest) = base.split_once("://").unwrap_or(("http", base));
    let host = rest.rsplit_once(':').map(|(h, _)| h).unwrap_or(rest);
    format!("{scheme}://{host}:{port}")
}

// ---------------------------------------------------------------------------
// Debug service (:8765) — separate protocol from the :9000 command envelope
// ---------------------------------------------------------------------------

/// Build a `POST /debug/<op>` request for the debug service.
pub fn debug_request(path: &str, body: Value, timeout: Timeout) -> HttpRequest {
    HttpRequest {
        method: Method::Post,
        path: path.to_string(),
        body: Some(body),
        timeout,
    }
}

/// Interpret a debug-service `(status, body)` pair. The debug service does
/// not use the `success` envelope: 200 is success, and errors arrive as
/// `{"error": msg, "status": "error"}` with a 4xx/5xx code.
pub fn parse_debug(status: u16, body: Value) -> Result<Value> {
    if status == 200 {
        return Ok(body);
    }
    let message = body
        .get("error")
        .and_then(Value::as_str)
        .or_else(|| body.get("message").and_then(Value::as_str))
        .unwrap_or("debug service request failed")
        .to_string();
    Err(match status {
        // The service's per-probe lock gave up waiting (box >= 0.51.0).
        503 if message.contains("busy") => Error::ProbeBusy { message },
        // The net's safety settings refused a flash or erase.
        403 => Error::SafetyRefused { message },
        _ => Error::Box { status, message },
    })
}

/// `GET /health` on the debug service.
pub fn debug_health_request() -> HttpRequest {
    get("/health")
}

/// Response of the debug service's `GET /health`.
#[derive(Debug, Clone, Deserialize)]
#[non_exhaustive]
pub struct DebugHealth {
    /// `"healthy"` when the service is up.
    #[serde(default)]
    pub status: String,
    /// Service version string.
    #[serde(default)]
    pub version: Option<String>,
    /// What the service can do beyond its original request shapes, such as
    /// `"erase_range"` (box >= 0.50.0) and `"halt"`. Empty on a box that
    /// predates the list.
    #[serde(default)]
    pub features: Vec<String>,
}

impl DebugHealth {
    /// Whether the service lists `feature`.
    pub fn supports(&self, feature: &str) -> bool {
        self.features.iter().any(|f| f == feature)
    }
}

/// `GET /health/detailed` on the debug service.
pub fn debug_health_detailed_request() -> HttpRequest {
    get("/health/detailed")
}

/// `GET /status` on the debug service.
pub fn debug_service_status_request() -> HttpRequest {
    get("/status")
}

/// Response of the debug service's `GET /health/detailed`: [`DebugHealth`]
/// plus the service's own operating state.
#[derive(Debug, Clone, Deserialize)]
#[non_exhaustive]
pub struct DebugHealthDetailed {
    /// `"healthy"` when the service is up.
    #[serde(default)]
    pub status: String,
    /// Service version string.
    #[serde(default)]
    pub version: Option<String>,
    /// What the service can do beyond its original request shapes.
    #[serde(default)]
    pub features: Vec<String>,
    /// Whether a J-Link GDB server process is running.
    #[serde(default, deserialize_with = "lenient::opt_bool")]
    pub jlink_gdbserver_running: Option<bool>,
    /// PID of that process.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub jlink_gdbserver_pid: Option<i64>,
    /// GDB controllers the service holds open.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub gdb_controllers_cached: Option<i64>,
    /// Highest use count among those controllers.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub gdb_max_use_count: Option<i64>,
    /// Seconds since the service started.
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub service_uptime_seconds: Option<f64>,
    /// Number of debug connections the service is tracking.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub active_connections: Option<i64>,
    /// Operational warnings, such as a service up for more than 7 days or
    /// a GDB controller near its refresh threshold. Empty when none.
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Response of the debug service's `GET /status`: every connection it is
/// tracking, across all debug nets.
#[derive(Debug, Clone, Deserialize)]
#[non_exhaustive]
pub struct DebugServiceStatus {
    /// Connection ids, `"<net>:<device>"`.
    #[serde(default)]
    pub active_connections: Vec<String>,
    /// The J-Link GDB server process state, as the service reports it.
    #[serde(default)]
    pub jlink_gdbserver: Option<Value>,
}

/// What a debug `reset` or `halt` printed.
#[derive(Debug, Clone, Deserialize)]
#[non_exhaustive]
pub struct DebugOutput {
    /// The backend's output, one entry per line or step. Often empty on
    /// OpenOCD, which prints nothing for a plain reset or halt.
    #[serde(default)]
    pub output: Vec<String>,
    /// Debug backend (`"jlink"` or `"openocd"`).
    #[serde(default)]
    pub backend: Option<String>,
}

/// Interpret the debug service's `/health`, and refuse unless it lists
/// `feature`. `since` names the box versions that have it (`">= 0.50.0"`).
pub fn require_debug_feature(status: u16, body: Value, feature: &str, since: &str) -> Result<()> {
    let health: DebugHealth = serde_json::from_value(parse_debug(status, body)?)?;
    if health.supports(feature) {
        Ok(())
    } else {
        Err(Error::UnsupportedByBox {
            message: format!(
                "the box debug service does not support '{feature}' (box software {since})"
            ),
        })
    }
}

/// The flash range a debug `erase` covered, as the box reports it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub struct EraseRange {
    /// First erased address.
    pub start: u64,
    /// Last erased address (inclusive).
    pub end: u64,
    /// Number of bytes erased.
    pub length: u64,
    /// Where the range came from: `"request"` (the caller), `"script"` (a
    /// `LAGER_ERASE_RANGE` line in the net's J-Link script) or `"default"`
    /// (the part family's default).
    pub source: String,
    /// The range as text, e.g. `"0x16000000-0x160FFFFF (1024 KiB)"`.
    #[serde(default)]
    pub text: String,
}

/// Result of a debug `erase`.
#[derive(Debug, Clone, Deserialize)]
#[non_exhaustive]
pub struct EraseReport {
    /// The backend's output.
    #[serde(default)]
    pub output: String,
    /// Debug backend (`"jlink"` or `"openocd"`); `None` from a box before
    /// 0.50.0.
    #[serde(default)]
    pub backend: Option<String>,
    /// The range erased. `None` for a full-chip erase, and from a box before
    /// 0.50.0.
    #[serde(default)]
    pub erase_range: Option<EraseRange>,
}

/// Result of a debug `flash` that programmed the target.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct FlashReport {
    /// The backend's output, one entry per line or step.
    pub output: Vec<String>,
    /// Debug backend (`"jlink"` or `"openocd"`), when the box reports it.
    pub backend: Option<String>,
    /// The box's verdict: `Some(true)` from box >= 0.51.0, `None` from an
    /// older box, which reports no verdict. A `false` verdict is never
    /// returned here; it is [`Error::FlashFailed`].
    pub programmed: Option<bool>,
}

/// The `output` of a debug response: a list of lines, or one string.
fn output_lines(body: &Value) -> Vec<String> {
    match body.get("output") {
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .collect(),
        Some(Value::String(s)) => s.lines().map(str::to_string).collect(),
        _ => Vec::new(),
    }
}

/// Interpret a successful `/debug/flash` body. The box answers 200 even when
/// a J-Link flash programmed nothing, and says so in `programmed` / `error`
/// (box >= 0.51.0); that is turned into [`Error::FlashFailed`].
pub fn parse_flash(body: Value) -> Result<FlashReport> {
    let output = output_lines(&body);
    let programmed = body.get("programmed").and_then(Value::as_bool);
    if programmed == Some(false) {
        let error = body
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("the probe reported that nothing was programmed")
            .to_string();
        return Err(Error::FlashFailed { error, output });
    }
    Ok(FlashReport {
        output,
        backend: body
            .get("backend")
            .and_then(Value::as_str)
            .map(str::to_string),
        programmed,
    })
}

/// GDB-server sub-object of a [`DebugConnection`].
#[derive(Debug, Clone, Deserialize)]
pub struct GdbServer {
    /// Server state, e.g. `"started"` or `"already_running"`.
    #[serde(default)]
    pub status: Option<String>,
    /// GDB protocol port.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub gdb_port: Option<i64>,
    /// SWO output port (J-Link only).
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub swo_port: Option<i64>,
    /// Telnet I/O port.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub telnet_port: Option<i64>,
    /// TCL/RPC port (OpenOCD only).
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub tcl_port: Option<i64>,
    /// RTT telnet port.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub rtt_telnet_port: Option<i64>,
    /// Server process id.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub pid: Option<i64>,
}

/// Result of a debug `connect`.
#[derive(Debug, Clone, Deserialize)]
pub struct DebugConnection {
    /// Connection status, e.g. `"connected"`.
    #[serde(default)]
    pub status: Option<String>,
    /// Resolved device/target type.
    #[serde(default)]
    pub device: Option<String>,
    /// Probe instrument name.
    #[serde(default)]
    pub probe: Option<String>,
    /// Probe serial.
    #[serde(default)]
    pub serial: Option<String>,
    /// Debug backend that started (`"jlink"` or `"openocd"`).
    #[serde(default)]
    pub backend: Option<String>,
    /// Transport the backend runs (`"SWD"` or `"JTAG"`); `None` from a box
    /// older than 0.62.0, which always ran SWD.
    #[serde(default)]
    pub transport: Option<String>,
    /// Human-readable message.
    #[serde(default)]
    pub message: Option<String>,
    /// Backend process id.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub pid: Option<i64>,
    /// GDB-server details, if a server was started.
    #[serde(default)]
    pub gdb_server: Option<GdbServer>,
}

/// Result of a debug `info` query.
#[derive(Debug, Clone, Deserialize)]
#[non_exhaustive]
pub struct DebugInfo {
    /// Net name.
    #[serde(default)]
    pub net_name: Option<String>,
    /// Resolved device/target type.
    #[serde(default)]
    pub device: Option<String>,
    /// Target architecture.
    #[serde(default)]
    pub arch: Option<String>,
    /// Probe instrument name.
    #[serde(default)]
    pub probe: Option<String>,
    /// Probe serial.
    #[serde(default)]
    pub serial: Option<String>,
    /// Debug backend (`"jlink"` or `"openocd"`).
    #[serde(default)]
    pub backend: Option<String>,
    /// Whether a gdbserver/daemon is currently running for this probe.
    /// Deprecated by the box in favor of [`DebugInfo::gdbserver_running`],
    /// and kept with this meaning.
    #[serde(default)]
    pub connected: bool,
    /// Whether a gdbserver/daemon is running (box >= 0.44.0; `None` before).
    #[serde(default, deserialize_with = "lenient::opt_bool")]
    pub gdbserver_running: Option<bool>,
    /// Whether the target answers through the probe (box >= 0.44.0).
    /// `Some(false)` is definite: no server, or its log shows the attach
    /// failed. `None` means not checked; [`crate::DebugNet::info_probed`]
    /// reads the target to settle it.
    #[serde(default, deserialize_with = "lenient::opt_bool")]
    pub target_attached: Option<bool>,
}

/// Result of a debug `status` query.
#[derive(Debug, Clone, Deserialize)]
#[non_exhaustive]
pub struct DebugStatus {
    /// Whether a gdbserver/daemon is currently running for this probe.
    /// Deprecated by the box in favor of
    /// [`DebugStatus::gdbserver_running`], and kept with this meaning.
    #[serde(default)]
    pub connected: bool,
    /// Whether a gdbserver/daemon is running (box >= 0.44.0; `None` before).
    #[serde(default, deserialize_with = "lenient::opt_bool")]
    pub gdbserver_running: Option<bool>,
    /// Whether the target answers through the probe (box >= 0.44.0).
    /// `Some(false)` is definite: no server, or its log shows the attach
    /// failed. `None` means not checked; [`crate::DebugNet::status_probed`]
    /// reads the target to settle it.
    #[serde(default, deserialize_with = "lenient::opt_bool")]
    pub target_attached: Option<bool>,
    /// Backend process id, when connected.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub pid: Option<i64>,
    /// Probe serial.
    #[serde(default)]
    pub serial: Option<String>,
    /// Debug backend (`"jlink"` or `"openocd"`).
    #[serde(default)]
    pub backend: Option<String>,
}

/// Extract the hex `data` field from a `/debug/memrd` response into bytes.
pub fn debug_memory_bytes(body: &Value) -> Result<Vec<u8>> {
    let hex = body
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Decode("memrd response missing 'data'".to_string()))?;
    hex_decode(hex)
}

// ---------------------------------------------------------------------------
// Lenient deserialization helpers
// ---------------------------------------------------------------------------
//
// Instrument drivers occasionally hand numbers back as strings (SCPI query
// results). These helpers accept a JSON number, a numeric string, or null.

pub(crate) fn as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

pub(crate) fn as_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s
            .trim()
            .parse::<i64>()
            .ok()
            .or_else(|| s.trim().parse::<f64>().ok().map(|f| f as i64)),
        Value::Bool(b) => Some(i64::from(*b)),
        _ => None,
    }
}

pub(crate) fn as_bool(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_f64().map(|f| f != 0.0),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "on" | "1" | "yes" | "enabled" => Some(true),
            "false" | "off" | "0" | "no" | "disabled" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

pub(crate) mod lenient {
    //! `deserialize_with` adapters for fields that may arrive as numbers,
    //! numeric strings, or null.

    use serde::{Deserialize, Deserializer};
    use serde_json::Value;

    pub fn opt_f64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
        let v = Option::<Value>::deserialize(d)?;
        Ok(v.as_ref().and_then(super::as_f64))
    }

    pub fn opt_i64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
        let v = Option::<Value>::deserialize(d)?;
        Ok(v.as_ref().and_then(super::as_i64))
    }

    pub fn opt_bool<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
        let v = Option::<Value>::deserialize(d)?;
        Ok(v.as_ref().and_then(super::as_bool))
    }

    /// A string, or a number written as one (a serial a driver reports as
    /// an integer); `None` for null or anything else.
    #[allow(dead_code)] // used only with the `admin` feature
    pub fn opt_string<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
        let v = Option::<Value>::deserialize(d)?;
        Ok(match v {
            Some(Value::String(s)) => Some(s),
            Some(Value::Number(n)) => Some(n.to_string()),
            _ => None,
        })
    }
}

// ---------------------------------------------------------------------------
// Typed extraction from the envelope
// ---------------------------------------------------------------------------

/// Extract the `value` field as an `f64` (accepting numeric strings).
pub fn value_f64(resp: CommandResponse) -> Result<f64> {
    resp.value
        .as_ref()
        .and_then(as_f64)
        .ok_or_else(|| Error::Decode(format!("expected numeric 'value', got {:?}", resp.value)))
}

/// Extract the `value` field as an `f64`, or `None` when the box sent a
/// non-numeric reading in its place (such as the solar driver's `"n/a"`).
pub fn value_opt_f64(resp: CommandResponse) -> Result<Option<f64>> {
    match resp.value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => Ok(n.as_f64()),
        Some(Value::String(s)) => Ok(s.trim().parse().ok()),
        other => Err(Error::Decode(format!(
            "expected numeric 'value' or a non-numeric reading, got {other:?}"
        ))),
    }
}

/// Extract the `value` field as an `i64` (accepting numeric strings).
pub fn value_i64(resp: CommandResponse) -> Result<i64> {
    resp.value
        .as_ref()
        .and_then(as_i64)
        .ok_or_else(|| Error::Decode(format!("expected integer 'value', got {:?}", resp.value)))
}

/// Extract the `value` field as a list of integers (I2C bytes/addresses,
/// SPI words).
pub fn value_int_list(resp: CommandResponse) -> Result<Vec<u32>> {
    let arr = resp
        .value
        .as_ref()
        .and_then(Value::as_array)
        .ok_or_else(|| Error::Decode(format!("expected list 'value', got {:?}", resp.value)))?;
    arr.iter()
        .map(|v| {
            as_i64(v)
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| Error::Decode(format!("non-integer element in 'value': {v:?}")))
        })
        .collect()
}

/// Deserialize the `value` field into a typed struct.
pub fn value_as<T: DeserializeOwned>(resp: CommandResponse) -> Result<T> {
    let v = resp
        .value
        .ok_or_else(|| Error::Decode("response has no 'value' field".to_string()))?;
    serde_json::from_value(v).map_err(|e| Error::Decode(format!("invalid 'value' shape: {e}")))
}

/// The `warnings` a box attaches to a successful command (box >= 0.49.0;
/// empty when it has nothing to say).
pub fn warnings(resp: &CommandResponse) -> Vec<String> {
    match resp.extra.get("warnings") {
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Reclassify the 400 an older box answers for an action it does not know
/// (`Unknown action '<action>' for <role>`) as [`Error::UnsupportedByBox`],
/// naming the box version that added it.
pub(crate) fn unknown_action_compat(err: Error, action: &str, since: &str) -> Error {
    match err {
        Error::Box {
            status: 400,
            ref message,
        } if message.contains(&format!("Unknown action '{action}'")) => Error::UnsupportedByBox {
            message: format!("the '{action}' action requires box software {since}"),
        },
        other => other,
    }
}

/// Reclassify an older box's refusal of an action it does not know as
/// [`Error::UnsupportedByBox`], naming the box version that added it.
/// Endpoints word that refusal three ways, and all three are recognized:
///
/// - `/net/command`: `Unknown action '<action>' for <role>`
/// - `/supply/command`, `/battery/command`: `Unknown action: <action>`
/// - `/wifi|ble|blufi/command`: `action (<a>|<b>|...) is required`, a list
///   that does not include `<action>`
pub(crate) fn action_compat(err: Error, action: &str, since: &str) -> Error {
    let refused = match &err {
        Error::Box {
            status: 400,
            message,
        } => {
            message.contains(&format!("Unknown action '{action}'"))
                || message.trim_end() == format!("Unknown action: {action}")
                || message
                    .strip_prefix("action (")
                    .and_then(|rest| rest.split_once(") is required"))
                    .is_some_and(|(list, _)| !list.split('|').any(|a| a == action))
        }
        _ => false,
    };
    if refused {
        Error::UnsupportedByBox {
            message: format!("the '{action}' action requires box software {since}"),
        }
    } else {
        err
    }
}

/// Decode a lowercase or uppercase hex string, as the box sends memory reads
/// and GATT and BluFi data. Non-ASCII input is refused before slicing, which
/// could otherwise split a character and panic.
pub(crate) fn hex_decode(s: &str) -> Result<Vec<u8>> {
    let s = s.trim();
    let bad = || Error::Decode(format!("invalid hex data from the box: '{s}'"));
    if s.len() % 2 != 0 || !s.is_ascii() {
        return Err(bad());
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| bad()))
        .collect()
}

/// Encode bytes as lowercase hex, as the box expects GATT and BluFi data.
pub(crate) fn hex_encode(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

/// Notifications collected by [`crate::Ble::notify`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BleNotifications {
    /// Each notification's payload, in arrival order.
    pub messages: Vec<Vec<u8>>,
    /// `true` when the window ended before `max_messages` arrived.
    pub timed_out: bool,
}

/// Result of [`crate::Blufi::set_mode`]: the mode asked for, and the WiFi
/// state the device reports afterwards. The two can differ: a SoftAP mode
/// can need more setup before the device shows it, so a mismatch is not an
/// error.
#[derive(Debug, Clone, Deserialize)]
#[non_exhaustive]
pub struct BlufiModeReport {
    /// The op-mode code sent (0 NULL, 1 STA, 2 SoftAP, 3 STA+SoftAP).
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub requested: Option<i64>,
    /// WiFi state the device reports after the change.
    #[serde(flatten)]
    pub status: BlufiStatus,
}

/// Result of [`crate::Blufi::send_custom_data`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BlufiCustomDataReply {
    /// Bytes sent.
    pub sent: usize,
    /// Custom data the device sent back within the reply window, one entry
    /// per frame. Empty with no reply window.
    pub replies: Vec<Vec<u8>>,
}

/// Deserialize the `state` field into a typed struct.
pub fn state_as<T: DeserializeOwned>(resp: CommandResponse) -> Result<T> {
    let v = resp
        .state
        .ok_or_else(|| Error::Decode("response has no 'state' field".to_string()))?;
    serde_json::from_value(v).map_err(|e| Error::Decode(format!("invalid 'state' shape: {e}")))
}

/// Deserialize a top-level envelope field other than `value` / `state`
/// (such as the battery `models` / `model` payloads), which the envelope
/// keeps in [`CommandResponse::extra`].
pub fn extra_as<T: DeserializeOwned>(mut resp: CommandResponse, key: &str) -> Result<T> {
    let v = resp
        .extra
        .remove(key)
        .ok_or_else(|| Error::Decode(format!("response has no '{key}' field")))?;
    serde_json::from_value(v).map_err(|e| Error::Decode(format!("invalid '{key}' shape: {e}")))
}

/// Interpret a nets-list body into raw JSON values. `/nets/list` returns a
/// bare array; the older `/uart/nets/list` wraps it in `{"nets": [...]}`.
pub(crate) fn nets_list_values(body: Value) -> Vec<Value> {
    match body {
        Value::Array(a) => a,
        Value::Object(mut o) => match o.remove("nets") {
            Some(Value::Array(a)) => a,
            _ => vec![],
        },
        _ => vec![],
    }
}

/// Interpret a nets-list body into typed [`NetRecord`]s.
pub(crate) fn nets_from_body(body: Value) -> Result<Vec<NetRecord>> {
    let list = Value::Array(nets_list_values(body));
    serde_json::from_value(list).map_err(|e| Error::Decode(format!("invalid nets list: {e}")))
}

/// Discard the payload, keeping only success/failure.
pub fn unit(_resp: CommandResponse) -> Result<()> {
    Ok(())
}

/// Keep the whole envelope (for callers that want `message` etc.).
pub fn envelope(resp: CommandResponse) -> Result<CommandResponse> {
    Ok(resp)
}

// ---------------------------------------------------------------------------
// Shared response types
// ---------------------------------------------------------------------------

/// One saved-net record from `GET /nets/list` (the box's `saved_nets.json`).
/// With the `admin` feature, the same type saves a net
/// (`Admin::save_net`), so a record read here can be changed and saved back.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct NetRecord {
    /// Net name, e.g. `"supply1"`.
    #[serde(default)]
    pub name: String,
    /// Role string, e.g. `"power-supply"`, `"gpio"`, `"adc"`.
    #[serde(default)]
    pub role: String,
    /// Instrument backing this net, e.g. `"Rigol DP832"`, `"LabJack T7"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instrument: Option<String>,
    /// Pin / channel identifier (number or string depending on role).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<Value>,
    /// Channel (multi-channel instruments).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<Value>,
    /// VISA or device address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// Role-specific saved parameters (SPI mode, UART baudrate, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Map<String, Value>>,
    /// Safety ceilings the box enforces on this net (box >= 0.35.0).
    /// `None` means unrestricted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safety_limits: Option<SafetyLimits>,
    /// Everything else in the record (mappings, scope_points, ...).
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Response of `GET /health`.
#[derive(Debug, Clone, Deserialize)]
pub struct Health {
    /// `"healthy"` when the box HTTP server is up.
    #[serde(default)]
    pub status: String,
    /// Service identifier.
    #[serde(default)]
    pub service: Option<String>,
    /// Service version string.
    #[serde(default)]
    pub version: Option<String>,
}

/// One net summary inside [`BoxStatus`].
#[derive(Debug, Clone, Deserialize)]
pub struct NetSummary {
    /// Net name.
    #[serde(default)]
    pub name: String,
    /// Net type name (e.g. `"PowerSupply"`, `"GPIO"`).
    #[serde(default, rename = "type")]
    pub net_type: String,
}

/// Capabilities advertised by the box in `GET /status`.
#[derive(Debug, Clone, Default, Deserialize)]
#[non_exhaustive]
pub struct BoxCapabilities {
    /// Whether the box serves `POST /net/command` (Tier-1 nets over HTTP).
    /// When false the box software predates this crate's contract.
    #[serde(default, rename = "netCommand")]
    pub net_command: bool,
    /// Roles served by `POST /net/command` on this box. Empty on box images
    /// that predate role advertising (which still serve the original Tier-1
    /// roles when `net_command` is true).
    #[serde(default, rename = "netCommandRoles")]
    pub net_command_roles: Vec<String>,
    /// Whether the box serves `POST /ble/command`.
    #[serde(default, rename = "bleCommand")]
    pub ble_command: bool,
    /// Whether the box serves `POST /wifi/command`.
    #[serde(default, rename = "wifiCommand")]
    pub wifi_command: bool,
    /// Whether the box serves `POST /blufi/command`.
    #[serde(default, rename = "blufiCommand")]
    pub blufi_command: bool,
    /// Whether the box serves the `/custom-devices/*` endpoints (the
    /// `lager nets assign` backend). Not used by this crate; surfaced for
    /// callers probing box features.
    #[serde(default, rename = "customDevices")]
    pub custom_devices: bool,
    /// Whether the box serves `/binaries/*` and `/download-file`. Not used
    /// by this crate; surfaced for callers probing box features.
    #[serde(default)]
    pub binaries: bool,
    /// Whether the box serves `PUT /nets/<name>/safety-limits` (box >=
    /// 0.35.0). The flag mirrors route registration rather than the version
    /// string, so a box whose nets handler failed to import reads `false`
    /// here even if its version says otherwise.
    #[serde(default, rename = "safetyLimits")]
    pub safety_limits: bool,
    /// Whether `/net/command` runs custom driver roles, which are then
    /// listed in [`BoxCapabilities::net_command_roles`] (box >= 0.59.0).
    /// Drive them with [`crate::LagerBox::custom`].
    #[serde(default, rename = "customDrivers")]
    pub custom_drivers: bool,
    /// Whether a custom driver can declare Python packages for the box to
    /// install (box >= 0.60.0). Not used by this crate.
    #[serde(default, rename = "customDriverDeps")]
    pub custom_driver_deps: bool,
    /// Whether the box serves `GET|PUT /nets/<name>/metadata` (box >=
    /// 0.46.0). Not used by this crate.
    #[serde(default, rename = "netMetadataSync")]
    pub net_metadata_sync: bool,
    /// Whether the box serves `GET|PUT /box-metadata` (box >= 0.46.0). Not
    /// used by this crate.
    #[serde(default, rename = "boxMetadataSync")]
    pub box_metadata_sync: bool,
    /// Whether the box serves the `GET /bench` manifest (box >= 0.50.0). Not
    /// used by this crate.
    #[serde(default, rename = "benchManifest")]
    pub bench_manifest: bool,
    /// Whether `/nets/state` entries carry `enabled` (box >= 0.53.0); see
    /// [`NetState::enabled`].
    #[serde(default, rename = "netsStateEnabled")]
    pub nets_state_enabled: bool,
    /// Whether `/nets/state?stream=1` streams results as they arrive (box
    /// >= 0.58.0). Not used by this crate, which reads the whole answer.
    #[serde(default, rename = "netsStateStream")]
    pub nets_state_stream: bool,
    /// Whether an e-load net takes `enable` / `disable` (box >= 0.62.0); see
    /// [`crate::Eload::enable`].
    #[serde(default, rename = "eloadInputSwitch")]
    pub eload_input_switch: bool,
    /// Whether `/battery/command` takes `set_esr` (box >= 0.62.0); see
    /// [`crate::Battery::set_esr`].
    #[serde(default, rename = "batteryEsr")]
    pub battery_esr: bool,
    /// Whether `/supply/command` takes `disable_ocp` / `disable_ovp` (box
    /// >= 0.62.0); see [`crate::Supply::disable_ocp`].
    #[serde(default, rename = "supplyProtectionOff")]
    pub supply_protection_off: bool,
    /// Whether `/wifi/command` takes `disconnect` (box >= 0.62.0); see
    /// [`crate::Wifi::disconnect`].
    #[serde(default, rename = "wifiDisconnect")]
    pub wifi_disconnect: bool,
    /// Whether `/ble/command` takes the GATT actions `read`, `write`,
    /// `notify` and `pair` (box >= 0.62.0); see [`crate::Ble::read`].
    #[serde(default, rename = "bleGatt")]
    pub ble_gatt: bool,
    /// Whether `/ble/command` takes the `session_*` actions; see
    /// [`crate::Ble::session_open`]. Unlike [`crate::nets::ble::SESSION_SINCE`],
    /// this is reliable on fork builds whose version predates the feature.
    #[serde(default, rename = "bleSession")]
    pub ble_session: bool,
    /// Whether `/blufi/command` takes `set_mode` (box >= 0.62.0); see
    /// [`crate::Blufi::set_mode`].
    #[serde(default, rename = "blufiDeviceMode")]
    pub blufi_device_mode: bool,
    /// Whether `/blufi/command` takes `custom_data` (box >= 0.62.0); see
    /// [`crate::Blufi::send_custom_data`].
    #[serde(default, rename = "blufiCustomData")]
    pub blufi_custom_data: bool,
    /// Whether gpio nets can declare a power-up level and the box can write
    /// it to a LabJack (box >= 0.66.0). With the `admin` feature, see
    /// `Admin::set_power_up` and `Admin::apply_power_up`.
    #[serde(default, rename = "netPowerUp")]
    pub net_power_up: bool,
}

/// Response of `GET /status`.
#[derive(Debug, Clone, Deserialize)]
#[non_exhaustive]
pub struct BoxStatus {
    /// Whether the box reports itself healthy.
    #[serde(default)]
    pub healthy: bool,
    /// Box software version.
    #[serde(default)]
    pub version: String,
    /// Configured nets (name + type only; use `nets()` for full records).
    #[serde(default)]
    pub nets: Vec<NetSummary>,
    /// Endpoint capabilities.
    #[serde(default)]
    pub capabilities: BoxCapabilities,
}

/// Structured power-supply state from the `state` action on
/// `POST /supply/command`. Fields are `None` when the individual read failed
/// (the box returns a full-shaped dict even on a degraded read; `error`
/// carries the reason).
#[derive(Debug, Clone, Deserialize)]
pub struct SupplyState {
    /// Net name echo.
    #[serde(default)]
    pub netname: Option<String>,
    /// Instrument channel driving this net.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub channel: Option<i64>,
    /// Transport-level error when the whole state gather failed.
    #[serde(default)]
    pub error: Option<String>,
    /// Measured output voltage (V).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub voltage: Option<f64>,
    /// Measured output current (A).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub current: Option<f64>,
    /// Measured output power (W).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub power: Option<f64>,
    /// Whether the output is enabled.
    #[serde(default, deserialize_with = "lenient::opt_bool")]
    pub enabled: Option<bool>,
    /// Operating mode (e.g. `"CV"`, `"CC"`).
    #[serde(default)]
    pub mode: Option<String>,
    /// Voltage setpoint (V).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub voltage_set: Option<f64>,
    /// Current limit setpoint (A).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub current_set: Option<f64>,
    /// Hardware maximum voltage (V).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub voltage_max: Option<f64>,
    /// Hardware maximum current (A).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub current_max: Option<f64>,
    /// Over-current protection limit (A).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub ocp_limit: Option<f64>,
    /// Whether OCP has tripped.
    #[serde(default, deserialize_with = "lenient::opt_bool")]
    pub ocp_tripped: Option<bool>,
    /// Over-voltage protection limit (V).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub ovp_limit: Option<f64>,
    /// Whether OVP has tripped.
    #[serde(default, deserialize_with = "lenient::opt_bool")]
    pub ovp_tripped: Option<bool>,
}

/// Structured battery-simulator state from the `state` action on
/// `POST /battery/command`. Fields are `None` when the individual read
/// failed.
#[derive(Debug, Clone, Deserialize)]
pub struct BatteryState {
    /// Net name echo.
    #[serde(default)]
    pub netname: Option<String>,
    /// Instrument channel driving this net.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub channel: Option<i64>,
    /// Transport-level error when the whole state gather failed.
    #[serde(default)]
    pub error: Option<String>,
    /// Simulated terminal voltage (V).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub terminal_voltage: Option<f64>,
    /// Measured current (A).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub current: Option<f64>,
    /// Equivalent series resistance (ohm).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub esr: Option<f64>,
    /// State of charge (%).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub soc: Option<f64>,
    /// Open-circuit voltage (V).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub voc: Option<f64>,
    /// Whether the simulator output is enabled.
    #[serde(default, deserialize_with = "lenient::opt_bool")]
    pub enabled: Option<bool>,
    /// Simulation mode (`"static"` / `"dynamic"`).
    #[serde(default)]
    pub mode: Option<String>,
    /// Battery model / part number.
    #[serde(default)]
    pub model: Option<String>,
    /// Battery capacity (Ah).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub capacity: Option<f64>,
    /// Current limit (A).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub current_limit: Option<f64>,
    /// Over-current protection limit (A).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub ocp_limit: Option<f64>,
    /// Over-voltage protection limit (V).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub ovp_limit: Option<f64>,
    /// Voltage considered "full" (V).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub volt_full: Option<f64>,
    /// Voltage considered "empty" (V).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub volt_empty: Option<f64>,
    /// Whether OCP has tripped.
    #[serde(default, deserialize_with = "lenient::opt_bool")]
    pub ocp_tripped: Option<bool>,
    /// Whether OVP has tripped.
    #[serde(default, deserialize_with = "lenient::opt_bool")]
    pub ovp_tripped: Option<bool>,
}

/// One model in a battery simulator's catalog, from
/// [`Battery::models`](crate::Battery::models).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub struct BatteryModelEntry {
    /// Memory slot (1-9) holding a saved model, or `None` for one of the
    /// instrument's built-in models.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub slot: Option<i64>,
    /// Model name. Built-in models have one; saved slots do not, because
    /// the instrument stores them by index only.
    #[serde(default)]
    pub name: Option<String>,
}

/// One point of a battery model curve, indexed by state of charge.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[non_exhaustive]
pub struct BatteryModelPoint {
    /// Open-circuit voltage at this point (V).
    pub voc: f64,
    /// Internal resistance at this point (ohm).
    pub resistance: f64,
}

/// A saved battery model, from
/// [`Battery::export_model`](crate::Battery::export_model).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[non_exhaustive]
pub struct BatteryModel {
    /// Memory slot the model was read from.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub slot: Option<i64>,
    /// Curve points in state-of-charge order (index 0 = empty).
    #[serde(default)]
    pub points: Vec<BatteryModelPoint>,
}

/// Structured e-load state from the `state` action on `POST /net/command`.
#[derive(Debug, Clone, Deserialize)]
pub struct EloadState {
    /// Active mode as the box reports it, upper case: `"CC"`, `"CV"`,
    /// `"CR"`, and `"CW"` (not `"CP"`) for constant power.
    #[serde(default)]
    pub mode: Option<String>,
    /// Whether the load input is enabled.
    #[serde(default, deserialize_with = "lenient::opt_bool")]
    pub input_enabled: Option<bool>,
    /// Measured voltage (V).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub measured_voltage: Option<f64>,
    /// Measured current (A).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub measured_current: Option<f64>,
    /// Measured power (W).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub measured_power: Option<f64>,
    /// Constant-current setpoint (A). Sent only in CC mode.
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub current_setting: Option<f64>,
    /// Constant-voltage setpoint (V). Sent only in CV mode.
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub voltage_setting: Option<f64>,
    /// Constant-resistance setpoint (ohm). Sent only in CR mode.
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub resistance_setting: Option<f64>,
    /// Constant-power setpoint (W). Sent only in CP mode.
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub power_setting: Option<f64>,
    /// Von (V), the input voltage at which the load starts to sink. Sent by
    /// a GW Instek PEL-3000 only (box >= 0.71.0).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub von: Option<f64>,
    /// Whether the load keeps sinking after the input falls back below Von.
    /// Sent by a PEL-3000 only (box >= 0.71.0).
    #[serde(default, deserialize_with = "lenient::opt_bool")]
    pub von_latch: Option<bool>,
    /// The current range as the load names it, such as `"HIGH"` or `"LOW"`.
    /// Sent by a PEL-3000 only (box >= 0.71.0).
    #[serde(default)]
    pub current_range: Option<String>,
    /// The protection or fault conditions active now, such as `["OV"]`;
    /// empty when clear. A condition is listed only while it lasts. Sent by
    /// a PEL-3000 only (box >= 0.71.0); `None` from any other load.
    #[serde(default)]
    pub protection: Option<Vec<String>>,
    /// Any extra driver-specific fields.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Combined current/voltage/power reading from a watt-meter `all` action.
#[derive(Debug, Clone, Deserialize)]
pub struct WattReading {
    /// Mean current over the window (A).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub current: Option<f64>,
    /// Mean voltage over the window (V).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub voltage: Option<f64>,
    /// Mean power over the window (W).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub power: Option<f64>,
    /// Measurement window (s).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub duration_s: Option<f64>,
}

/// Integrated energy reading from an energy-analyzer `read_energy` action.
#[derive(Debug, Clone, Deserialize)]
pub struct EnergyReading {
    /// Integrated energy (J).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub energy_j: Option<f64>,
    /// Integrated energy (Wh): `energy_j / 3600`.
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub energy_wh: Option<f64>,
    /// Integrated charge (C).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub charge_c: Option<f64>,
    /// Integrated charge (Ah): `charge_c / 3600`.
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub charge_ah: Option<f64>,
    /// Actual integration window (s).
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub duration_s: Option<f64>,
    /// Any extra analyzer-specific fields.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Statistical summary of one signal inside [`EnergyStats`].
#[derive(Debug, Clone, Default, Deserialize)]
pub struct StatSummary {
    /// Mean value.
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub mean: Option<f64>,
    /// Minimum value.
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub min: Option<f64>,
    /// Maximum value.
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub max: Option<f64>,
    /// Standard deviation.
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub std: Option<f64>,
    /// Any extra analyzer-specific fields.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Statistics from an energy-analyzer `read_stats` action.
#[derive(Debug, Clone, Deserialize)]
pub struct EnergyStats {
    /// Current statistics (A).
    #[serde(default)]
    pub current: Option<StatSummary>,
    /// Voltage statistics (V).
    #[serde(default)]
    pub voltage: Option<StatSummary>,
    /// Power statistics (W).
    #[serde(default)]
    pub power: Option<StatSummary>,
    /// Any extra analyzer-specific fields.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

// ---------------------------------------------------------------------------
// Arm / webcam / router / BLE / WiFi / BluFi response types
// ---------------------------------------------------------------------------

/// Cartesian position of a robot arm's end effector (mm), from the `value:
/// [x, y, z]` list the arm actions return.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ArmPosition {
    /// X coordinate (mm).
    pub x: f64,
    /// Y coordinate (mm).
    pub y: f64,
    /// Z coordinate (mm).
    pub z: f64,
}

/// Parse an arm response's `value: [x, y, z]` into an [`ArmPosition`].
pub fn value_arm_position(resp: CommandResponse) -> Result<ArmPosition> {
    let arr = resp
        .value
        .as_ref()
        .and_then(Value::as_array)
        .ok_or_else(|| {
            Error::Decode(format!("expected [x, y, z] 'value', got {:?}", resp.value))
        })?;
    match arr.as_slice() {
        [x, y, z] => match (as_f64(x), as_f64(y), as_f64(z)) {
            (Some(x), Some(y), Some(z)) => Ok(ArmPosition { x, y, z }),
            _ => Err(Error::Decode(format!("non-numeric arm position: {arr:?}"))),
        },
        _ => Err(Error::Decode(format!(
            "expected 3-element arm position, got {} elements",
            arr.len()
        ))),
    }
}

/// Result of starting a webcam stream (`start` action).
#[derive(Debug, Clone, Deserialize)]
#[non_exhaustive]
pub struct WebcamStream {
    /// MJPEG stream URL viewers should open.
    #[serde(default)]
    pub url: String,
    /// TCP port the stream is served on.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub port: Option<i64>,
    /// `true` when a stream was already up and the box reused it.
    #[serde(default)]
    pub already_running: bool,
}

/// Current state of a webcam stream (`status`/`url` actions).
#[derive(Debug, Clone, Deserialize)]
#[non_exhaustive]
pub struct WebcamStatus {
    /// Whether a stream is currently running for this net.
    #[serde(default)]
    pub running: bool,
    /// Stream URL, when running.
    #[serde(default)]
    pub url: Option<String>,
    /// Stream TCP port, when running.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub port: Option<i64>,
    /// Backing video device (e.g. `/dev/video0`), when running.
    #[serde(default)]
    pub video_device: Option<String>,
    /// Which surface started the stream (`"cli"`, or what a client passed
    /// as `source`), when running (box >= 0.47.0).
    #[serde(default)]
    pub source: Option<String>,
    /// Who the starter said it was, when it said (box >= 0.47.0).
    #[serde(default)]
    pub started_by: Option<String>,
    /// What the running stream says about its picture: filled by
    /// [`Webcam::status_detail`](crate::Webcam::status_detail) only, and
    /// `None` there on a box older than 0.70.0 or for a stream started
    /// before the box was updated.
    #[serde(default)]
    pub stream: Option<crate::nets::webcam::WebcamStreamDetail>,
}

/// System information for a router net (`system_info` action).
#[derive(Debug, Clone, Deserialize)]
pub struct RouterSystemInfo {
    /// Router identity name.
    #[serde(default)]
    pub name: Option<String>,
    /// RouterOS version.
    #[serde(default)]
    pub version: Option<String>,
    /// Board model, e.g. `"hAP ac^2"`.
    #[serde(default)]
    pub board: Option<String>,
    /// CPU architecture.
    #[serde(default)]
    pub architecture: Option<String>,
    /// Uptime string, e.g. `"1w2d3h"`.
    #[serde(default)]
    pub uptime: Option<String>,
    /// CPU load (%).
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub cpu_load: Option<i64>,
    /// Free RAM (bytes).
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub free_memory: Option<i64>,
    /// Total RAM (bytes).
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub total_memory: Option<i64>,
    /// Free storage (bytes).
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub free_hdd_space: Option<i64>,
    /// Any extra fields.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// One device found by a BLE or BluFi scan.
#[derive(Debug, Clone, Deserialize)]
pub struct BleDevice {
    /// Advertised name (falls back to the address when unnamed).
    #[serde(default)]
    pub name: String,
    /// BLE MAC address, `XX:XX:XX:XX:XX:XX`.
    #[serde(default)]
    pub address: String,
    /// Signal strength (dBm).
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub rssi: Option<i64>,
    /// Advertised service UUIDs.
    #[serde(default)]
    pub uuids: Vec<String>,
}

/// One GATT characteristic inside a [`BleService`].
#[derive(Debug, Clone, Deserialize)]
pub struct BleCharacteristic {
    /// Characteristic UUID.
    #[serde(default)]
    pub uuid: String,
    /// Human-readable description, when known.
    #[serde(default)]
    pub description: Option<String>,
    /// Supported operations, e.g. `["read", "notify"]`.
    #[serde(default)]
    pub properties: Vec<String>,
}

/// One GATT service enumerated from a connected BLE device.
#[derive(Debug, Clone, Deserialize)]
pub struct BleService {
    /// Service UUID.
    #[serde(default)]
    pub uuid: String,
    /// Human-readable description, when known.
    #[serde(default)]
    pub description: Option<String>,
    /// Characteristics under this service.
    #[serde(default)]
    pub characteristics: Vec<BleCharacteristic>,
}

/// Result of a BLE `info`/`connect`: the device's GATT database.
#[derive(Debug, Clone, Deserialize)]
pub struct BleDeviceInfo {
    /// Device address.
    #[serde(default)]
    pub address: String,
    /// Whether the box reached the device.
    #[serde(default)]
    pub connected: bool,
    /// Enumerated GATT services.
    #[serde(default)]
    pub services: Vec<BleService>,
}

/// Status of one wireless interface on the box (`wifi status`).
#[derive(Debug, Clone, Deserialize)]
pub struct WifiInterface {
    /// Interface name, e.g. `"wlan0"`.
    #[serde(default)]
    pub interface: String,
    /// Connected SSID, or a placeholder like `"Not Connected"`.
    #[serde(default)]
    pub ssid: String,
    /// Connection state, e.g. `"Connected"` / `"Disconnected"`.
    #[serde(default)]
    pub state: String,
}

/// One access point found by a box-side WiFi scan.
#[derive(Debug, Clone, Deserialize)]
pub struct WifiAccessPoint {
    /// Network SSID (`"Hidden"` for hidden networks).
    #[serde(default)]
    pub ssid: Option<String>,
    /// BSSID / AP MAC address.
    #[serde(default)]
    pub address: Option<String>,
    /// Signal strength (approximate %, 0-100).
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub strength: Option<i64>,
    /// `"Open"` or `"Secured"`.
    #[serde(default)]
    pub security: Option<String>,
}

/// Result of connecting the box to a WiFi network.
#[derive(Debug, Clone, Deserialize)]
pub struct WifiConnection {
    /// SSID the box joined.
    #[serde(default)]
    pub ssid: String,
    /// Whether the connection succeeded (always true in a success envelope).
    #[serde(default)]
    pub connected: bool,
    /// Interface used, e.g. `"wlan0"`.
    #[serde(default)]
    pub interface: Option<String>,
    /// Connection method, e.g. `"nmcli"` or `"wpa_supplicant"`.
    #[serde(default)]
    pub method: Option<String>,
}

/// WiFi state reported by a BluFi target device (`status`, and embedded in
/// `connect`). Codes follow the ESP32 BluFi protocol.
#[derive(Debug, Clone, Deserialize)]
pub struct BlufiStatus {
    /// Target device name echo.
    #[serde(default)]
    pub device_name: Option<String>,
    /// Operation mode code (0 NULL, 1 STA, 2 SoftAP, 3 STA+SoftAP).
    #[serde(default, rename = "opMode", deserialize_with = "lenient::opt_i64")]
    pub op_mode: Option<i64>,
    /// Human-readable operation mode.
    #[serde(default, rename = "opModeName")]
    pub op_mode_name: Option<String>,
    /// Station connection code (0 connected, 1 failed, 2 connecting, 3 no IP).
    #[serde(default, rename = "staConn", deserialize_with = "lenient::opt_i64")]
    pub sta_conn: Option<i64>,
    /// Human-readable station connection state.
    #[serde(default, rename = "staConnName")]
    pub sta_conn_name: Option<String>,
    /// SoftAP connection count/state code.
    #[serde(default, rename = "softAPConn", deserialize_with = "lenient::opt_i64")]
    pub soft_ap_conn: Option<i64>,
}

/// Result of a BluFi `connect`: firmware version plus WiFi state.
#[derive(Debug, Clone, Deserialize)]
pub struct BlufiDeviceInfo {
    /// Target firmware version, when the device reports one.
    #[serde(default)]
    pub version: Option<String>,
    /// WiFi state of the target.
    #[serde(flatten)]
    pub status: BlufiStatus,
}

/// Result of a BluFi `provision`.
#[derive(Debug, Clone, Deserialize)]
pub struct BlufiProvisionResult {
    /// Target device name echo.
    #[serde(default)]
    pub device_name: Option<String>,
    /// SSID the target was provisioned onto.
    #[serde(default)]
    pub ssid: String,
    /// Station connection code after provisioning (0 = connected).
    #[serde(default, rename = "staConn", deserialize_with = "lenient::opt_i64")]
    pub sta_conn: Option<i64>,
    /// Human-readable station connection state.
    #[serde(default, rename = "staConnName")]
    pub sta_conn_name: Option<String>,
}

/// One network seen by a BluFi target's own WiFi scan (`wifi_scan`).
#[derive(Debug, Clone, Deserialize)]
pub struct BlufiNetwork {
    /// Network SSID.
    #[serde(default)]
    pub ssid: String,
    /// Signal strength at the target (dBm).
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub rssi: Option<i64>,
}

/// Extract a named list field out of the `value` object (e.g. `devices`
/// from a BLE scan, `access_points` from a WiFi scan).
pub(crate) fn value_list_field<T: DeserializeOwned>(
    resp: CommandResponse,
    field: &str,
) -> Result<Vec<T>> {
    let list = resp
        .value
        .as_ref()
        .and_then(|v| v.get(field))
        .cloned()
        .ok_or_else(|| Error::Decode(format!("response 'value' has no '{field}' list")))?;
    serde_json::from_value(list).map_err(|e| Error::Decode(format!("invalid '{field}' shape: {e}")))
}

// ---------------------------------------------------------------------------
// USB bus enumeration (GET /usb/devices)
// ---------------------------------------------------------------------------

/// Optional filters for [`crate::LagerBox::usb_devices_matching`], applied
/// box-side. `vid`/`pid` are hex strings (with or without `0x`); `serial`
/// is an exact iSerial match. An empty filter returns every device.
#[derive(Debug, Clone, Default)]
pub struct UsbDeviceFilter {
    /// USB vendor id, hex (e.g. `"0483"`).
    pub vid: Option<String>,
    /// USB product id, hex (e.g. `"df11"`).
    pub pid: Option<String>,
    /// Exact iSerial string.
    pub serial: Option<String>,
}

/// One USB device on the box's bus, read from sysfs by `GET /usb/devices`.
/// String fields are `None` when the device does not expose the descriptor
/// (e.g. `serial` on devices with no iSerial).
#[derive(Debug, Clone, Deserialize)]
pub struct UsbDeviceInfo {
    /// sysfs entry name, e.g. `"1-1.4"`.
    #[serde(default)]
    pub sysfs_name: String,
    /// Vendor id, lowercase hex (e.g. `"0483"`).
    #[serde(default)]
    pub vid: Option<String>,
    /// Product id, lowercase hex (e.g. `"df11"`).
    #[serde(default)]
    pub pid: Option<String>,
    /// iSerial descriptor.
    #[serde(default)]
    pub serial: Option<String>,
    /// Product descriptor string.
    #[serde(default)]
    pub product: Option<String>,
    /// Manufacturer descriptor string.
    #[serde(default)]
    pub manufacturer: Option<String>,
    /// Bus number.
    #[serde(default)]
    pub busnum: Option<String>,
    /// Device number on the bus (changes on re-enumeration).
    #[serde(default)]
    pub devnum: Option<String>,
    /// Hub port path, e.g. `"1.4"`.
    #[serde(default)]
    pub devpath: Option<String>,
    /// bDeviceClass, hex.
    #[serde(default)]
    pub device_class: Option<String>,
    /// Negotiated speed in Mbps (`"1.5"`, `"12"`, `"480"`, ...).
    #[serde(default)]
    pub speed: Option<String>,
}

/// Percent-encode one query-string value (RFC 3986 unreserved set).
pub(crate) fn encode_query_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Build a `GET /usb/devices` request with optional box-side filters.
pub fn usb_devices(filter: &UsbDeviceFilter) -> HttpRequest {
    let mut query = Vec::new();
    for (key, value) in [
        ("vid", &filter.vid),
        ("pid", &filter.pid),
        ("serial", &filter.serial),
    ] {
        if let Some(value) = value {
            query.push(format!("{key}={}", encode_query_value(value)));
        }
    }
    let path = if query.is_empty() {
        "/usb/devices".to_string()
    } else {
        format!("/usb/devices?{}", query.join("&"))
    };
    HttpRequest {
        method: Method::Get,
        path,
        body: None,
        timeout: Timeout::Default,
    }
}

/// Parse a `GET /usb/devices` response into device records.
pub fn parse_usb_devices(status: u16, body: Value) -> Result<Vec<UsbDeviceInfo>> {
    if status == 404 {
        return Err(usb_devices_unsupported());
    }
    let resp = parse_command(status, body)?;
    let devices = resp
        .extra
        .get("devices")
        .cloned()
        .ok_or_else(|| Error::Decode("response has no 'devices' list".to_string()))?;
    serde_json::from_value(devices)
        .map_err(|e| Error::Decode(format!("invalid 'devices' shape: {e}")))
}

pub(crate) fn usb_devices_unsupported() -> Error {
    Error::UnsupportedByBox {
        message: "this box does not serve GET /usb/devices (requires box software >= 0.33.0)"
            .to_string(),
    }
}

/// Whether `err` is a box saying it does not serve the route at all, rather
/// than a route refusing the request. The box's global 404 handler answers
/// an unknown path with `{"error": "Not found", ...}`; a route's own 404
/// always names what it did not find. A known path asked with the wrong
/// method gets Flask's non-JSON 405 page.
pub(crate) fn is_route_missing(err: &Error) -> bool {
    match err {
        Error::Box {
            status: 404 | 405,
            message,
        } => message == "Not found" || message.contains("non-JSON"),
        _ => false,
    }
}

/// Map a route this box does not serve (see [`is_route_missing`]) to
/// [`Error::UnsupportedByBox`] with an endpoint-specific message. A route's
/// own refusals pass through untouched.
pub(crate) fn map_route_missing(err: Error, unsupported: fn() -> Error) -> Error {
    if is_route_missing(&err) {
        unsupported()
    } else {
        err
    }
}

// ---------------------------------------------------------------------------
// DFU (POST /usb/dfu)
// ---------------------------------------------------------------------------

/// One device reported by `dfu-util -l` (via [`crate::nets::dfu::Dfu::list`]).
#[derive(Debug, Clone, Deserialize)]
pub struct DfuDevice {
    /// `"DFU"` (in DFU mode) or `"Runtime"` (app running, DFU-capable).
    #[serde(default)]
    pub mode: String,
    /// Vendor id, lowercase hex.
    #[serde(default)]
    pub vid: String,
    /// Product id, lowercase hex.
    #[serde(default)]
    pub pid: String,
    /// Device number on the bus.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub devnum: Option<i64>,
    /// Configuration index.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub cfg: Option<i64>,
    /// Interface index.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub intf: Option<i64>,
    /// Alternate setting index.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub alt: Option<i64>,
    /// Interface name (e.g. `"@Internal Flash /0x08000000/..."`).
    #[serde(default)]
    pub name: Option<String>,
    /// Device serial.
    #[serde(default)]
    pub serial: Option<String>,
    /// Hub port path, e.g. `"1-1.4"`.
    #[serde(default)]
    pub path: Option<String>,
}

/// Captured output of one box-side `dfu-util` run.
#[derive(Debug, Clone, Deserialize)]
pub struct DfuOutput {
    /// dfu-util exit code (0 on the success envelope).
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub exit_code: Option<i64>,
    /// Captured stdout (progress, and a raw download's device status).
    #[serde(default)]
    pub stdout: String,
    /// Captured stderr (warnings, and a DfuSe download's device status).
    #[serde(default)]
    pub stderr: String,
}

/// Interpret a `POST /usb/dfu` response. A run that reached dfu-util and
/// exited non-zero (the failure envelope still carries its output in
/// `value`) is [`Error::DfuFailed`] with both streams; everything else,
/// including a box with no dfu-util and a timeout, goes through
/// [`parse_command`] unchanged.
pub fn parse_dfu(status: u16, body: Value) -> Result<CommandResponse> {
    let failed = !(status == 200 && body.get("success").and_then(Value::as_bool) == Some(true));
    if failed {
        if let Some(output) = body
            .get("value")
            .and_then(|v| serde_json::from_value::<DfuOutput>(v.clone()).ok())
            .filter(|o| o.exit_code.is_some())
        {
            return Err(Error::DfuFailed {
                status,
                exit_code: output.exit_code,
                stdout: output.stdout,
                stderr: output.stderr,
            });
        }
    }
    parse_command(status, body)
}

pub(crate) fn dfu_unsupported() -> Error {
    Error::UnsupportedByBox {
        message: "this box does not serve POST /usb/dfu (requires box software >= 0.33.0)"
            .to_string(),
    }
}

// ---------------------------------------------------------------------------
// Box lock / reservation (GET/POST /lock, /lock/heartbeat, /unlock)
// ---------------------------------------------------------------------------

/// Box lock state, as returned by the `/lock` family of endpoints (the same
/// ones `lager boxes lock` uses). `locked: false` with everything else
/// `None` means the box is free.
#[derive(Debug, Clone, Deserialize)]
pub struct BoxLock {
    /// Whether the box is currently locked.
    #[serde(default)]
    pub locked: bool,
    /// Lock holder.
    #[serde(default)]
    pub user: Option<String>,
    /// Holder classification (`"user"`, `"ci"`, `"ephemeral"`, or another
    /// service's reservation origin).
    #[serde(default)]
    pub holder_type: Option<String>,
    /// When the lock was acquired (ISO 8601 UTC).
    #[serde(default)]
    pub locked_at: Option<String>,
    /// Last heartbeat (ISO 8601 UTC).
    #[serde(default)]
    pub last_heartbeat: Option<String>,
    /// Lock TTL in seconds; `None` means the lock never auto-expires.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    pub ttl_seconds: Option<i64>,
    /// On acquire: the holder before this call (`None` when the box was
    /// free). Distinguishes "just acquired" from "already held it".
    #[serde(default)]
    pub previous_user: Option<String>,
}

/// Build a `GET /lock` request.
pub fn lock_status() -> HttpRequest {
    get("/lock")
}

/// Build a `POST /lock` request. `ttl_seconds: None` sends JSON `null`
/// (an eternal lock, matching `lager boxes lock`).
pub fn lock_acquire(user: &str, holder_type: &str, ttl_seconds: Option<u64>) -> HttpRequest {
    HttpRequest {
        method: Method::Post,
        path: "/lock".to_string(),
        body: Some(json!({
            "user": user,
            "holder_type": holder_type,
            "ttl_seconds": ttl_seconds,
        })),
        timeout: Timeout::Default,
    }
}

/// Build a `POST /lock/heartbeat` request.
pub fn lock_heartbeat(user: &str) -> HttpRequest {
    HttpRequest {
        method: Method::Post,
        path: "/lock/heartbeat".to_string(),
        body: Some(json!({ "user": user })),
        timeout: Timeout::Default,
    }
}

/// Build a `POST /unlock` request.
pub fn unlock(user: &str, force: bool) -> HttpRequest {
    HttpRequest {
        method: Method::Post,
        path: "/unlock".to_string(),
        body: Some(json!({ "user": user, "force": force })),
        timeout: Timeout::Default,
    }
}

/// Parse a `/lock` family response. These endpoints return the raw lock
/// dict on 200 and `{"error": ..., "lock": {...}}` on contention
/// (409 acquire, 403 heartbeat/unlock, 404 heartbeat on an unlocked box).
pub fn parse_lock(status: u16, body: Value) -> Result<BoxLock> {
    if status == 200 {
        return serde_json::from_value(body)
            .map_err(|e| Error::Decode(format!("invalid lock state: {e}")));
    }
    let message = body
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("lock request failed")
        .to_string();
    Err(Error::Box { status, message })
}

pub(crate) fn lock_unsupported() -> Error {
    Error::UnsupportedByBox {
        message: "this box does not serve the /lock endpoints on port 9000; \
                  update the box software"
            .to_string(),
    }
}

// ---------------------------------------------------------------------------
// Per-net safety limits (PUT /nets/<name>/safety-limits, box >= 0.35.0)
// ---------------------------------------------------------------------------

/// Voltage/current ceilings and the destructive-op switch enforced by the
/// box on a saved net.
///
/// A `PUT` **replaces** the net's whole limits record with the fields set
/// here: a `None` field is *removed* from the net, not preserved. Read the
/// current limits first (they ride along on `/nets/list` records as
/// [`NetRecord::safety_limits`]) if you mean to change one ceiling and keep
/// the others.
///
/// There is deliberately no `max_power`: one setter call establishes either
/// voltage or current, never both, so the box cannot evaluate a power
/// ceiling honestly and refuses the key rather than storing something
/// nothing enforces.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct SafetyLimits {
    /// Voltage ceiling in volts. Must be positive; also caps inline `ovp=`
    /// trip settings, which would otherwise lift the instrument's own guard
    /// above the net ceiling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_voltage: Option<f64>,
    /// Current ceiling in amps. Must be positive; also caps inline `ocp=`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_current: Option<f64>,
    /// `Some(false)` makes the box refuse erase and flash on this net.
    /// Absent means allowed (the box treats a missing key as unrestricted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_destructive: Option<bool>,
}

impl SafetyLimits {
    /// True when no field is set — as a PUT body this clears the net's
    /// limits, returning it to unrestricted.
    pub fn is_empty(&self) -> bool {
        self.max_voltage.is_none() && self.max_current.is_none() && self.allow_destructive.is_none()
    }
}

/// Build a `PUT /nets/<name>/safety-limits` request. An empty `limits`
/// serialises to `{}`, the box's documented "back to unrestricted" body.
pub fn safety_limits_set(name: &str, limits: &SafetyLimits) -> HttpRequest {
    HttpRequest {
        method: Method::Put,
        path: format!("/nets/{name}/safety-limits"),
        body: Some(serde_json::to_value(limits).unwrap_or_else(|_| json!({}))),
        timeout: Timeout::Default,
    }
}

/// Parse a `PUT /nets/<name>/safety-limits` response into the applied
/// limits (`None` when the body cleared them). Validation refusals (unknown
/// key, `max_power`, non-positive ceiling) and a missing net come back as
/// [`Error::Box`] carrying the box's message.
pub fn parse_safety_limits(status: u16, body: Value) -> Result<Option<SafetyLimits>> {
    if status == 200 {
        return match body.get("safety_limits") {
            None | Some(Value::Null) => Ok(None),
            Some(limits) => serde_json::from_value(limits.clone())
                .map(Some)
                .map_err(|e| Error::Decode(format!("invalid safety_limits shape: {e}"))),
        };
    }
    let message = body
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("safety-limits request failed")
        .to_string();
    Err(Error::Box { status, message })
}

pub(crate) fn safety_limits_unsupported() -> Error {
    Error::UnsupportedByBox {
        message: "this box does not serve PUT /nets/<name>/safety-limits \
                  (requires box software >= 0.35.0)"
            .to_string(),
    }
}

// ---------------------------------------------------------------------------
// Live net state (GET /nets/state, box >= 0.34.0)
// ---------------------------------------------------------------------------

/// Brief live state of one saved net, from `GET /nets/state`.
///
/// The box probes each physical instrument in parallel under a shared
/// whole-request budget (8s), so a slow, wedged or absent instrument comes
/// back with `state: None` and a [`NetState::reason`] instead of failing or
/// delaying the rest of the bench.
#[derive(Debug, Clone, Deserialize)]
#[non_exhaustive]
pub struct NetState {
    /// Net name.
    pub name: String,
    /// Net role (`"usb"`, `"power-supply"`, ...).
    #[serde(default)]
    pub role: String,
    /// Live state (e.g. `"enabled"`, `"3.300V"`), or `None` when the box
    /// could not read one — see [`NetState::reason`] for why.
    #[serde(default)]
    pub state: Option<String>,
    /// Attached only when `state` is `None`: `"deadline"` (the shared
    /// budget ran out before this net's instrument answered — not
    /// necessarily this instrument's fault), `"no probe for role"` (uart,
    /// spi, i2c, ... have no live-state probe), or `"unreadable: <detail>"`.
    #[serde(default)]
    pub reason: Option<String>,
    /// Stable machine-readable token alongside `reason`, when the box
    /// classified the fault: for example `"hub-skipped"`,
    /// `"instrument-absent"`, `"instrument-timeout"`, `"probe-cooldown"` or
    /// `"device-busy"` (box >= 0.58.0 for the last four). The human `reason`
    /// is always complete on its own.
    #[serde(default)]
    pub reason_code: Option<String>,
    /// Whether the net's output is on, for nets that have one (box >=
    /// 0.53.0; `None` from older boxes, for nets without an output, and
    /// when the box could not read it).
    #[serde(default, deserialize_with = "lenient::opt_bool")]
    pub enabled: Option<bool>,
    /// Any further keys a newer box attaches.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Build a `GET /nets/state` request. The client timeout is widened past
/// the box's own 8s probe budget so a fully-consumed budget still yields
/// the (partial) answer rather than a client-side abort.
pub fn nets_state() -> HttpRequest {
    HttpRequest {
        method: Method::Get,
        path: "/nets/state".to_string(),
        body: None,
        timeout: Timeout::After(Duration::from_secs(15)),
    }
}

/// Parse a `GET /nets/state` response (always 200 with one entry per saved
/// net on boxes that serve it).
pub fn parse_nets_state(status: u16, body: Value) -> Result<Vec<NetState>> {
    if status != 200 {
        let message = body
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("nets/state request failed")
            .to_string();
        return Err(Error::Box { status, message });
    }
    serde_json::from_value(body)
        .map_err(|e| Error::Decode(format!("invalid nets/state shape: {e}")))
}

pub(crate) fn nets_state_unsupported() -> Error {
    Error::UnsupportedByBox {
        message: "this box does not serve GET /nets/state (requires box software >= 0.34.0)"
            .to_string(),
    }
}

// ---------------------------------------------------------------------------
// UART sessions (GET /uart/sessions, DELETE /uart/sessions/<net>)
// ---------------------------------------------------------------------------

/// A UART session holding a net, from
/// [`LagerBox::uart_sessions`](crate::LagerBox::uart_sessions).
#[derive(Debug, Clone, Deserialize)]
#[non_exhaustive]
pub struct UartSession {
    /// The net the session holds.
    #[serde(default)]
    pub netname: Option<String>,
    /// Serial device on the box (e.g. `/dev/ttyACM1`).
    #[serde(default)]
    pub device_path: Option<String>,
    /// The box's Socket.IO session id.
    #[serde(default)]
    pub sid: Option<String>,
    /// Seconds since the session's read loop last made progress.
    #[serde(default, deserialize_with = "lenient::opt_f64")]
    pub heartbeat_age_seconds: Option<f64>,
    /// Whether the client behind the session is still connected; `None`
    /// when the box cannot tell.
    #[serde(default, deserialize_with = "lenient::opt_bool")]
    pub client_connected: Option<bool>,
    /// Whether the session's read loop is alive; `None` while the session is
    /// still starting.
    #[serde(default, deserialize_with = "lenient::opt_bool")]
    pub reader_alive: Option<bool>,
}

/// Percent-encode one URL path segment (a net name), leaving only RFC 3986
/// unreserved characters bare.
pub(crate) fn path_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Build a `GET /uart/sessions` request.
pub fn uart_sessions() -> HttpRequest {
    get("/uart/sessions")
}

/// Build a `DELETE /uart/sessions/<net>` request.
pub fn release_uart_session(netname: &str) -> HttpRequest {
    HttpRequest {
        method: Method::Delete,
        path: format!("/uart/sessions/{}", path_segment(netname)),
        body: None,
        timeout: Timeout::Default,
    }
}

fn body_error(status: u16, body: &Value, fallback: &str) -> Error {
    let message = body
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or(fallback)
        .to_string();
    Error::Box { status, message }
}

/// Parse a `GET /uart/sessions` response.
pub fn parse_uart_sessions(status: u16, mut body: Value) -> Result<Vec<UartSession>> {
    if status != 200 {
        return Err(body_error(status, &body, "uart/sessions request failed"));
    }
    let sessions = body
        .get_mut("sessions")
        .map(Value::take)
        .unwrap_or(Value::Null);
    serde_json::from_value(sessions)
        .map_err(|e| Error::Decode(format!("invalid uart/sessions shape: {e}")))
}

/// Parse a `DELETE /uart/sessions/<net>` response into the released session
/// ids. The box answers 404 with a JSON error when nothing holds the net.
pub fn parse_release_uart_session(status: u16, mut body: Value) -> Result<Vec<String>> {
    if status != 200 {
        return Err(body_error(status, &body, "uart session release failed"));
    }
    let released = body
        .get_mut("released")
        .map(Value::take)
        .unwrap_or(Value::Null);
    serde_json::from_value(released)
        .map_err(|e| Error::Decode(format!("invalid uart session release shape: {e}")))
}

pub(crate) fn uart_sessions_unsupported() -> Error {
    Error::UnsupportedByBox {
        message: "this box does not serve /uart/sessions (requires box software >= 0.46.0)"
            .to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_success_envelope() {
        let resp = parse_command(
            200,
            json!({"success": true, "action": "read", "message": "1.5 V", "value": 1.5}),
        )
        .unwrap();
        assert_eq!(resp.value.as_ref().and_then(as_f64), Some(1.5));
    }

    #[test]
    fn parse_failure_with_http_200_is_box_error() {
        // Cross-role conflicts are reported as success=false with HTTP 200.
        let err = parse_command(200, json!({"success": false, "error": "conflict"})).unwrap_err();
        match err {
            Error::Box { status, message } => {
                assert_eq!(status, 200);
                assert_eq!(message, "conflict");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn parse_501_is_unsupported() {
        let err = parse_command(
            501,
            json!({"success": false, "error": "Role 'gpio' is not supported"}),
        )
        .unwrap_err();
        assert!(matches!(err, Error::UnsupportedByBox { .. }));
    }

    #[test]
    fn base_url_normalization() {
        assert_eq!(
            base_url("192.168.1.42").unwrap(),
            "http://192.168.1.42:9000"
        );
        assert_eq!(base_url("mybox.local/").unwrap(), "http://mybox.local:9000");
        assert_eq!(
            base_url("192.168.1.42:8080").unwrap(),
            "http://192.168.1.42:8080"
        );
        assert_eq!(base_url("http://box:9000").unwrap(), "http://box:9000");
        assert!(base_url("").is_err());
        assert!(base_url("http://").is_err());
    }

    #[test]
    fn lenient_numbers() {
        assert_eq!(as_f64(&json!("3.3")), Some(3.3));
        assert_eq!(as_f64(&json!(3.3)), Some(3.3));
        assert_eq!(as_bool(&json!("ON")), Some(true));
        assert_eq!(as_bool(&json!(0)), Some(false));
        assert_eq!(as_i64(&json!("42")), Some(42));
    }

    #[test]
    fn supply_state_tolerates_nulls_and_strings() {
        let state: SupplyState = serde_json::from_value(json!({
            "netname": "supply1", "channel": "1", "error": null,
            "voltage": "3.3", "current": null, "enabled": 1,
        }))
        .unwrap();
        assert_eq!(state.channel, Some(1));
        assert_eq!(state.voltage, Some(3.3));
        assert_eq!(state.current, None);
        assert_eq!(state.enabled, Some(true));
    }

    #[test]
    fn safety_limits_body_omits_unset_fields() {
        // The box refuses unknown keys and treats an explicit null as "do
        // not store this key", so unset fields must vanish from the body
        // entirely rather than ride along as nulls.
        let req = safety_limits_set(
            "supply1",
            &SafetyLimits {
                max_voltage: Some(5.0),
                ..Default::default()
            },
        );
        assert_eq!(req.method, Method::Put);
        assert_eq!(req.path, "/nets/supply1/safety-limits");
        assert_eq!(req.body, Some(json!({ "max_voltage": 5.0 })));

        let clear = safety_limits_set("supply1", &SafetyLimits::default());
        assert_eq!(clear.body, Some(json!({})));
        assert!(SafetyLimits::default().is_empty());
    }

    #[test]
    fn parse_safety_limits_roundtrip_and_clear() {
        let applied = parse_safety_limits(
            200,
            json!({"ok": true, "name": "supply1",
                   "safety_limits": {"max_voltage": 5.0, "allow_destructive": false}}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(applied.max_voltage, Some(5.0));
        assert_eq!(applied.max_current, None);
        assert_eq!(applied.allow_destructive, Some(false));

        // A clearing PUT echoes `safety_limits: null`.
        let cleared = parse_safety_limits(200, json!({"ok": true, "safety_limits": null})).unwrap();
        assert!(cleared.is_none());
    }

    #[test]
    fn parse_safety_limits_surfaces_box_refusals() {
        let err = parse_safety_limits(400, json!({"error": "max_power is not supported: ..."}))
            .unwrap_err();
        match err {
            Error::Box { status, message } => {
                assert_eq!(status, 400);
                assert!(message.contains("max_power"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn net_record_carries_safety_limits() {
        let rec: NetRecord = serde_json::from_value(json!({
            "name": "supply1", "role": "power-supply",
            "safety_limits": {"max_voltage": 12.0, "max_current": 2.5},
        }))
        .unwrap();
        let limits = rec.safety_limits.unwrap();
        assert_eq!(limits.max_voltage, Some(12.0));
        assert_eq!(limits.max_current, Some(2.5));
        assert_eq!(limits.allow_destructive, None);

        // Absent key means unrestricted, not an error.
        let rec: NetRecord =
            serde_json::from_value(json!({"name": "gpio1", "role": "gpio"})).unwrap();
        assert!(rec.safety_limits.is_none());
    }

    #[test]
    fn capabilities_parse_safety_limits_flag() {
        let caps: BoxCapabilities =
            serde_json::from_value(json!({"netCommand": true, "safetyLimits": true})).unwrap();
        assert!(caps.safety_limits);
        // A box predating the flag omits the key, which reads as false.
        let caps: BoxCapabilities = serde_json::from_value(json!({"netCommand": true})).unwrap();
        assert!(!caps.safety_limits);
    }
    fn refusal(message: &str) -> Error {
        Error::Box {
            status: 400,
            message: message.to_string(),
        }
    }

    #[test]
    fn action_compat_reads_all_three_refusals() {
        for message in [
            "Unknown action 'enable' for eload",
            "Unknown action: enable",
            "action (scan|info|connect|disconnect) is required",
        ] {
            let err = action_compat(refusal(message), "enable", ">= 0.62.0");
            match err {
                Error::UnsupportedByBox { message } => {
                    assert!(message.contains("'enable'"), "{message}");
                    assert!(message.contains(">= 0.62.0"), "{message}");
                }
                other => panic!("{message}: {other:?}"),
            }
        }
    }

    #[test]
    fn action_compat_leaves_other_errors_alone() {
        // The action is in the box's list: some other problem, not an old box.
        assert!(matches!(
            action_compat(
                refusal("action (status|scan|connect|disconnect|delete) is required"),
                "disconnect",
                ">= 0.62.0"
            ),
            Error::Box { status: 400, .. }
        ));
        for message in [
            // Another action's name, and a name that only starts the same.
            "Unknown action: disable",
            "Unknown action: enable_all",
            "Unknown action 'disable' for eload",
            "EA PSB cannot turn OCP off",
        ] {
            assert!(
                matches!(
                    action_compat(refusal(message), "enable", ">= 0.62.0"),
                    Error::Box { status: 400, .. }
                ),
                "{message}"
            );
        }
        // Only a 400 is a refusal.
        let err = Error::Box {
            status: 502,
            message: "Unknown action: enable".to_string(),
        };
        assert!(matches!(
            action_compat(err, "enable", ">= 0.62.0"),
            Error::Box { status: 502, .. }
        ));
    }

    #[cfg(feature = "admin")]
    #[test]
    fn multipart_picks_a_boundary_absent_from_every_part() {
        let data = b"--lager-net-boundary-0\r\nlager-net-boundary-1";
        let body = multipart(&[FormPart {
            name: "f",
            filename: None,
            content_type: None,
            data,
        }]);
        assert_eq!(
            body.content_type,
            "multipart/form-data; boundary=lager-net-boundary-2"
        );
        let text = String::from_utf8(body.bytes).unwrap();
        assert!(text.starts_with("--lager-net-boundary-2\r\n"), "{text}");
        assert!(text.ends_with("\r\n--lager-net-boundary-2--\r\n"), "{text}");
    }

    #[cfg(feature = "admin")]
    #[test]
    fn multipart_header_values_cannot_break_out_of_their_quotes() {
        let body = multipart(&[FormPart {
            name: "binary",
            filename: Some("a\"b\r\nX-Injected: 1"),
            content_type: Some("application/octet-stream"),
            data: b"",
        }]);
        let text = String::from_utf8(body.bytes).unwrap();
        assert!(
            text.contains("filename=\"a_b__X-Injected: 1\"\r\n"),
            "{text}"
        );
        assert!(!text.contains("\r\nX-Injected"), "{text}");
    }

    #[test]
    fn hex_round_trips_and_rejects_bad_input() {
        assert_eq!(hex_decode("00ff10").unwrap(), vec![0x00, 0xff, 0x10]);
        assert_eq!(hex_decode("ABcd").unwrap(), vec![0xab, 0xcd]);
        assert_eq!(hex_decode("").unwrap(), Vec::<u8>::new());
        assert_eq!(hex_encode(&[0x01, 0xab]), "01ab");
        for bad in ["0", "zz", "0g", "\u{e9}e", "a\u{e9}a"] {
            assert!(matches!(hex_decode(bad), Err(Error::Decode(_))), "{bad}");
        }
    }

    #[test]
    fn capabilities_parse_the_0_62_action_flags() {
        let caps: BoxCapabilities = serde_json::from_value(json!({
            "eloadInputSwitch": true, "batteryEsr": true, "supplyProtectionOff": true,
            "wifiDisconnect": true, "bleGatt": true, "blufiDeviceMode": true,
            "blufiCustomData": true
        }))
        .unwrap();
        assert!(caps.eload_input_switch && caps.battery_esr && caps.supply_protection_off);
        assert!(caps.wifi_disconnect && caps.ble_gatt);
        assert!(caps.blufi_device_mode && caps.blufi_custom_data);
        let caps: BoxCapabilities = serde_json::from_value(json!({})).unwrap();
        assert!(!caps.eload_input_switch && !caps.ble_gatt && !caps.blufi_custom_data);
    }

    #[test]
    fn capabilities_parse_the_ble_session_flag() {
        let caps: BoxCapabilities = serde_json::from_value(json!({ "bleSession": true })).unwrap();
        assert!(caps.ble_session);
        let caps: BoxCapabilities = serde_json::from_value(json!({})).unwrap();
        assert!(!caps.ble_session);
    }

    #[test]
    fn path_segment_encodes_reserved_bytes() {
        assert_eq!(path_segment("uart1"), "uart1");
        assert_eq!(path_segment("dut uart/2"), "dut%20uart%2F2");
        assert_eq!(path_segment("a.b_c-d~"), "a.b_c-d~");
    }
}
