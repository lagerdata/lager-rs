//! Blocking client for the Lager box HTTP API (default feature).

use std::time::{Duration, Instant};

use serde_json::Value;

use crate::auth::{self, GatewayAuth};
use crate::chunked::ChunkedReader;
use crate::error::{Error, Result};
use crate::nets::adc::Adc;
use crate::nets::arm::Arm;
use crate::nets::audio::Audio;
use crate::nets::battery::Battery;
use crate::nets::ble::Ble;
use crate::nets::ble_sniffer::BleSniffer;
use crate::nets::blufi::Blufi;
use crate::nets::custom::CustomNet;
use crate::nets::dac::Dac;
use crate::nets::debug::DebugNet;
use crate::nets::dfu::Dfu;
use crate::nets::dmm::Dmm;
use crate::nets::eload::Eload;
use crate::nets::energy::EnergyAnalyzer;
use crate::nets::gpio::Gpio;
use crate::nets::hsm::Hsm;
use crate::nets::i2c::I2c;
use crate::nets::router::Router;
use crate::nets::scope::Scope;
use crate::nets::solar::Solar;
use crate::nets::spi::Spi;
use crate::nets::supply::Supply;
use crate::nets::thermocouple::Thermocouple;
use crate::nets::usb::UsbPort;
use crate::nets::watt::WattMeter;
use crate::nets::webcam::Webcam;
use crate::nets::wifi::Wifi;
use crate::retry::{self, RetryPolicy, Step};
use crate::wire::{
    self, BoxLock, BoxStatus, DebugHealth, DebugHealthDetailed, DebugServiceStatus, Health,
    HttpRequest, Method, NetRecord, NetState, Op, SafetyLimits, Timeout, UartSession,
    UsbDeviceFilter, UsbDeviceInfo,
};
use crate::BOX_HOST_ENV;

/// A connection to one Lager box, over blocking HTTP.
///
/// Cheap to construct: no network traffic happens until the first call.
/// Net handles borrow the client, so a typical test creates one `LagerBox`
/// and any number of handles from it.
///
/// ```no_run
/// use lager::LagerBox;
///
/// fn main() -> lager::Result<()> {
///     let lager = LagerBox::connect("192.168.1.42")?;
///     let supply = lager.supply("supply1");
///     supply.set_voltage(3.3)?;
///     supply.enable()?;
///     let v = lager.adc("vbat_sense").read()?;
///     assert!((v - 3.3).abs() < 0.1);
///     supply.disable()
/// }
/// ```
pub struct LagerBox {
    base: String,
    debug_base: String,
    agent: ureq::Agent,
    default_timeout: Duration,
    auth: GatewayAuth,
    retry: RetryPolicy,
}

/// Builder for [`LagerBox`], for overriding the default timeout, the
/// debug-service URL, and gateway auth.
pub struct LagerBoxBuilder {
    host: String,
    debug_url: Option<String>,
    default_timeout: Duration,
    bearer_token: Option<String>,
    retry: RetryPolicy,
}

impl LagerBoxBuilder {
    /// Override the default HTTP timeout for quick commands (10s unless
    /// changed). Long-running actions (watt/energy windows,
    /// `wait_for_level`) still compute their own wider budgets.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.default_timeout = timeout;
        self
    }

    /// Override the debug-service base URL (default: the box host on port
    /// 8765). Use this when the debug service is reached through an SSH
    /// tunnel (e.g. `http://127.0.0.1:8765`). Also settable via the
    /// `LAGER_DEBUG_SERVICE_URL` environment variable.
    pub fn debug_service_url(mut self, url: impl Into<String>) -> Self {
        self.debug_url = Some(url.into());
        self
    }

    /// Attach `Authorization: Bearer <token>` to every request, for boxes
    /// behind an authenticating gateway. Also settable via the
    /// `LAGER_GATEWAY_TOKEN` environment variable.
    ///
    /// Without this, the crate reuses the Lager CLI's session
    /// (`lager login <auth_url>`, stored in `~/.lager_gateway_auth`)
    /// automatically when a gateway asks for auth, including transparent
    /// refresh of expired access tokens. Plain (ungated) boxes are
    /// unaffected either way.
    pub fn bearer_token(mut self, token: impl Into<String>) -> Self {
        self.bearer_token = Some(token.into());
        self
    }

    /// How long to ride out a restart of the box service behind a gateway
    /// (HTTP 502 + `X-Gateway-Error: upstream_unavailable`). Default: retry
    /// safe-to-repeat requests with a 1s/2s/3s... backoff for up to 9s;
    /// [`RetryPolicy::disabled`] fails on the first such response. Requests
    /// that are not safe to repeat ([`crate::is_retry_safe`]) are never
    /// retried.
    pub fn upstream_retry(mut self, policy: RetryPolicy) -> Self {
        self.retry = policy;
        self
    }

    /// Build the client.
    pub fn build(self) -> Result<LagerBox> {
        let base = wire::base_url(&self.host)?;
        let debug_base = match self.debug_url {
            Some(url) => wire::base_url_with_port(&url, wire::DEBUG_SERVICE_PORT)?,
            None => wire::service_base(&base, wire::DEBUG_SERVICE_PORT),
        };
        let auth = GatewayAuth::new(&base, self.bearer_token);
        Ok(LagerBox {
            base,
            debug_base,
            agent: http_agent(),
            default_timeout: self.default_timeout,
            auth,
            retry: self.retry,
        })
    }
}

impl LagerBox {
    /// Connect to a box by host name, IP, `host:port`, or full URL.
    /// The port defaults to 9000 (the box HTTP server).
    pub fn connect(host: impl Into<String>) -> Result<Self> {
        Self::builder(host).build()
    }

    /// Connect to the box named by the `LAGER_BOX_HOST` environment
    /// variable.
    pub fn from_env() -> Result<Self> {
        let host = std::env::var(BOX_HOST_ENV)
            .map_err(|_| Error::Config(format!("{BOX_HOST_ENV} is not set")))?;
        Self::connect(host)
    }

    /// Start building a client with non-default settings.
    pub fn builder(host: impl Into<String>) -> LagerBoxBuilder {
        LagerBoxBuilder {
            host: host.into(),
            debug_url: std::env::var(crate::DEBUG_SERVICE_URL_ENV).ok(),
            default_timeout: wire::DEFAULT_TIMEOUT,
            bearer_token: None,
            retry: RetryPolicy::default(),
        }
    }

    /// The base URL this client talks to, e.g. `http://192.168.1.42:9000`.
    pub fn base_url(&self) -> &str {
        &self.base
    }

    /// The per-request timeout this client was built with.
    #[cfg(feature = "scope-trace")]
    pub(crate) fn default_timeout(&self) -> Duration {
        self.default_timeout
    }

    // -- raw access --------------------------------------------------------

    /// Open a TCP stream to one of the box's debug ports: a GDB server
    /// (2331-2342), OpenOCD telnet (4444-4447) or TCL (6666-6669), or RTT
    /// telnet (9090-9097).
    ///
    /// On a box behind an authenticating gateway the ports are not
    /// published, so this asks the gateway for a tunnel: an HTTP `CONNECT`
    /// on the debug-service port, authorized with this client's own
    /// credential (the same pinned or refreshed token every other call
    /// carries, with the same single refresh-and-retry on a 401). The
    /// returned stream is then a plain byte pipe to that port, with
    /// `TCP_NODELAY` set and no timeouts.
    ///
    /// On a plain Lager box, whose own debug service answers the `CONNECT`
    /// with 501, it connects to the published port directly. Callers never
    /// need to know which kind of box they have.
    ///
    /// Start the debug server first ([`DebugNet::connect`]). A server that
    /// was just started can take a moment to open its port, so a 502
    /// (nothing listening) is retried every 250 ms for up to 5 s before it
    /// fails with [`Error::Box`] (status 502). No other refusal is retried. A
    /// gateway MAY close the tunnel when your access to the box is revoked,
    /// which the caller sees as the stream closing.
    ///
    /// ```no_run
    /// # fn main() -> lager::Result<()> {
    /// let lager_box = lager::LagerBox::connect("192.168.1.42")?;
    /// lager_box.debug("debug1").connect()?;
    /// let stream = lager_box.debug_tunnel(2331)?;
    /// // hand `stream` to any GDB remote-protocol client
    /// # drop(stream);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// [`DebugNet::connect`]: crate::nets::debug::DebugNet::connect
    pub fn debug_tunnel(&self, port: u16) -> Result<std::net::TcpStream> {
        use crate::tunnel::{self as tun, Refusal};

        // A debug server the box has only just started can take a moment
        // to open its port, and until it does the gateway answers 502. That
        // is the one refusal worth waiting out; every other one is final.
        let deadline = std::time::Instant::now() + tun::NOTHING_LISTENING_WAIT;
        let refusal = loop {
            match self.tunnel_authorized(port)? {
                Ok(stream) => return Ok(stream),
                Err(Refusal::NothingListening { .. })
                    if std::time::Instant::now() + tun::NOTHING_LISTENING_RETRY <= deadline =>
                {
                    std::thread::sleep(tun::NOTHING_LISTENING_RETRY);
                }
                Err(refusal) => break refusal,
            }
        };
        match refusal {
            Refusal::Unsupported { .. } => self.debug_port_direct(port, &refusal),
            other => Err(tun::refusal_error(&other, self.auth.box_host(), port)),
        }
    }

    /// One `CONNECT`, with the single refresh-and-retry after a 401 that
    /// every other call gets. A denial that stands becomes the error;
    /// any other refusal is handed back for the caller to act on.
    fn tunnel_authorized(
        &self,
        port: u16,
    ) -> Result<std::result::Result<std::net::TcpStream, crate::tunnel::Refusal>> {
        use crate::tunnel::Refusal;

        let token = self.current_token();
        let (status, auth_url) = match self.tunnel_once(port, token.as_deref())? {
            Err(Refusal::Denied { status, auth_url }) => (status, auth_url),
            other => return Ok(other),
        };
        self.auth.learn_auth_server(&auth_url);
        let fresh = if status == 401 && !self.auth.has_static_token() {
            self.auth
                .resolve_token_blocking(&auth_url, token.as_deref())
        } else {
            None
        };
        let Some(fresh) = fresh else {
            return Err(auth::denial_error(
                status,
                self.auth.box_host(),
                &auth_url,
                token.is_some(),
            ));
        };
        match self.tunnel_once(port, Some(&fresh))? {
            Err(Refusal::Denied { status, auth_url }) => Err(auth::denial_error(
                status,
                self.auth.box_host(),
                &auth_url,
                true,
            )),
            other => Ok(other),
        }
    }

    /// The bearer token this client attaches to the box, refreshed if it
    /// was near expiry, or `None` for a plain box that needs none.
    ///
    /// An escape hatch for raw HTTP calls the typed API does not cover
    /// yet: send it as `Authorization: Bearer <token>`. Prefer a typed
    /// method where one exists, since it also handles the refresh-and-retry
    /// after a 401. Tokens are short-lived, so call this again for each raw
    /// request rather than keeping the value.
    ///
    /// When the box has not been contacted yet, this makes one request
    /// (`GET /health`) to learn whether it is gated. A gated box with no
    /// usable session fails with [`Error::AuthRequired`].
    pub fn bearer_token(&self) -> Result<Option<String>> {
        if let Some(token) = self.current_token() {
            return Ok(Some(token));
        }
        if self.auth.auth_url().is_none() {
            // A gated box denies this and the crate learns its auth server,
            // retrying with a stored session; a plain box just answers.
            self.health()?;
            if let Some(token) = self.current_token() {
                return Ok(Some(token));
            }
        }
        match self.auth.auth_url() {
            None => Ok(None),
            Some(auth_url) => Err(Error::AuthRequired {
                box_host: self.auth.box_host().to_string(),
                message: format!("box {} requires sign-in", self.auth.box_host()),
                auth_url,
            }),
        }
    }

    /// One `CONNECT` round trip. `Ok(Ok(stream))` is an open tunnel;
    /// `Ok(Err(refusal))` is an answer other than 200.
    fn tunnel_once(
        &self,
        port: u16,
        token: Option<&str>,
    ) -> Result<std::result::Result<std::net::TcpStream, crate::tunnel::Refusal>> {
        use std::io::{Read, Write};

        use crate::tunnel::{self as tun, Refusal};

        let (host, service_port) = tun::host_port(&self.debug_base)?;
        let context = format!("debug tunnel via {host}:{service_port}");
        let mut stream = connect_tcp(&host, service_port, self.default_timeout)?;
        let io = |e| tun::io_error(&context, e);
        stream
            .set_read_timeout(Some(self.default_timeout))
            .map_err(io)?;
        stream
            .set_write_timeout(Some(self.default_timeout))
            .map_err(io)?;
        stream
            .write_all(&tun::connect_request(port, self.auth.box_host(), token))
            .map_err(io)?;

        // One byte at a time, so not a single tunnel byte past the blank
        // line is taken out of the socket: a GDB server may speak first.
        let mut head = Vec::with_capacity(256);
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if head.len() >= tun::MAX_HEAD_BYTES {
                return Ok(Err(Refusal::Unsupported { status: None }));
            }
            match stream.read(&mut byte) {
                // A peer that hangs up mid-head does not do CONNECT.
                Ok(0) => return Ok(Err(Refusal::Unsupported { status: None })),
                Ok(_) => head.push(byte[0]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(io(e)),
            }
        }
        let Some(head) = tun::parse_head(&head) else {
            return Ok(Err(Refusal::Unsupported { status: None }));
        };
        if head.status == 200 {
            stream.set_read_timeout(None).map_err(io)?;
            stream.set_write_timeout(None).map_err(io)?;
            stream.set_nodelay(true).map_err(io)?;
            return Ok(Ok(stream));
        }
        let mut body = vec![0u8; head.content_length.min(tun::MAX_BODY_BYTES)];
        let got = stream.read(&mut body).unwrap_or(0);
        let body = String::from_utf8_lossy(&body[..got]).trim().to_string();
        Ok(Err(tun::classify(&head, body)))
    }

    /// No tunnel: connect to the published port, as on a plain box. When
    /// that fails and the `CONNECT` carried a token -- the box is known to
    /// be gated, or a token is pinned -- the answer is the "gateway predates
    /// tunnels" error rather than a bare connection failure. A pinned token
    /// never teaches the client the box's auth server (no denial happens),
    /// so without this a pinned caller behind an old gateway saw only a
    /// connect timeout.
    fn debug_port_direct(
        &self,
        port: u16,
        refusal: &crate::tunnel::Refusal,
    ) -> Result<std::net::TcpStream> {
        let host = self.auth.box_host();
        match connect_tcp(host, port, self.default_timeout) {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                Ok(stream)
            }
            Err(_) if self.auth.has_static_token() || self.auth.auth_url().is_some() => {
                Err(crate::tunnel::refusal_error(refusal, host, port))
            }
            Err(e) => Err(e),
        }
    }

    // -- transport ---------------------------------------------------------

    /// Send one request against the port-9000 server.
    pub(crate) fn execute(&self, req: &HttpRequest) -> Result<(u16, Value)> {
        self.execute_at(&self.base, req)
    }

    /// Send one request against the debug service (port 8765).
    pub(crate) fn execute_debug(&self, req: &HttpRequest) -> Result<(u16, Value)> {
        self.execute_at(&self.debug_base, req)
    }

    /// Send one request against an arbitrary base URL and return
    /// `(status, parsed JSON body)`. Attaches gateway auth when known, and
    /// handles a gateway denial by resolving credentials (CLI session
    /// store, with transparent refresh) and retrying once.
    fn execute_at(&self, base: &str, req: &HttpRequest) -> Result<(u16, Value)> {
        self.with_gateway_auth(|token| self.send_retrying(base, req, token))
    }

    /// Send one request with a raw body (or none) and return `(status, raw
    /// response body)`, with the same gateway handling as
    /// [`LagerBox::execute`]. Used for uploads and file downloads.
    pub(crate) fn execute_raw(&self, req: &wire::RawRequest) -> Result<(u16, Vec<u8>)> {
        self.with_gateway_auth(|token| self.send_raw_once(req, token))
    }

    /// Run `send` with the current credential. On a gateway denial, learn
    /// the box→auth-server mapping (like the CLI) and retry once with a
    /// credential the gateway has not just seen.
    fn with_gateway_auth<T>(
        &self,
        send: impl Fn(Option<&str>) -> Result<(u16, Option<String>, T)>,
    ) -> Result<(u16, T)> {
        let token = self.current_token();
        let (status, gateway, resp_body) = send(token.as_deref())?;

        let Some(auth_url) = gateway else {
            return Ok((status, resp_body));
        };
        // Gateway denial: learn the box→auth-server mapping (like the CLI),
        // then retry once with a credential the gateway has not just seen.
        self.auth.learn_auth_server(&auth_url);
        if status == 401 && !self.auth.has_static_token() {
            if let Some(fresh) = self
                .auth
                .resolve_token_blocking(&auth_url, token.as_deref())
            {
                let (status, gateway, resp_body) = send(Some(&fresh))?;
                let Some(auth_url) = gateway else {
                    return Ok((status, resp_body));
                };
                return Err(auth::denial_error(
                    status,
                    self.auth.box_host(),
                    &auth_url,
                    true,
                ));
            }
        }
        Err(auth::denial_error(
            status,
            self.auth.box_host(),
            &auth_url,
            token.is_some(),
        ))
    }

    /// Token to attach right now: builder/env token, cached session token,
    /// or a store lookup when the box is already known to be gated.
    /// `pub(crate)`: the Socket.IO session openers (uart, rtt) attach it to
    /// their handshake too.
    pub(crate) fn current_token(&self) -> Option<String> {
        if let Some(token) = self.auth.cached_token() {
            return Some(token);
        }
        if self.auth.wants_store_token() {
            let auth_url = self.auth.auth_url()?;
            return self.auth.resolve_token_blocking(&auth_url, None);
        }
        None
    }

    /// [`Self::send_once`], riding out a box-service restart behind the
    /// gateway for requests that are safe to repeat.
    fn send_retrying(
        &self,
        base: &str,
        req: &HttpRequest,
        token: Option<&str>,
    ) -> Result<(u16, Option<String>, Value)> {
        let started = Instant::now();
        let mut attempt = 1;
        loop {
            let outcome = self.send_once(base, req, token);
            match retry::step(&self.retry, req, attempt, started.elapsed(), outcome) {
                Step::Return(result) => return result,
                Step::Retry(delay) => {
                    std::thread::sleep(delay);
                    attempt += 1;
                }
            }
        }
    }

    /// One HTTP round-trip. Returns `(status, gateway_denial_auth_url,
    /// body)`; the auth URL is `Some` only for a gateway denial (401/403/
    /// 503 carrying the discovery header). A gateway's 502
    /// `upstream_unavailable` is [`Error::BoxServiceUnavailable`].
    fn send_once(
        &self,
        base: &str,
        req: &HttpRequest,
        token: Option<&str>,
    ) -> Result<(u16, Option<String>, Value)> {
        let r = self.open(&req.method, &format!("{}{}", base, req.path), token);
        let resp = match (&req.method, &req.body) {
            (Method::Post | Method::Put, Some(body)) => {
                self.send(json_request(r, body)?, &req.timeout)?
            }
            _ => self.send(empty_request(r)?, &req.timeout)?,
        };
        let status = resp.status().as_u16();
        let header = |name: &str| {
            resp.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        if retry::is_upstream_unavailable(status, header(retry::GATEWAY_ERROR_HEADER).as_deref()) {
            let upstream = header(retry::GATEWAY_UPSTREAM_HEADER);
            let mut body = String::new();
            let _ = std::io::Read::read_to_string(&mut resp.into_body().into_reader(), &mut body);
            return Err(retry::upstream_error(self.auth.box_host(), upstream, &body));
        }
        let gateway = Self::gateway_denial(&resp);
        // Read the whole body before parsing it, so a read that times out
        // is reported as a timeout rather than as malformed JSON.
        use std::io::Read;
        let mut bytes = Vec::new();
        let parsed = match resp.into_body().into_reader().read_to_end(&mut bytes) {
            Ok(_) => serde_json::from_slice::<Value>(&bytes).map_err(|e| e.to_string()),
            Err(e) if is_timeout(&e) => {
                return Err(Error::Timeout(format!(
                    "reading the response timed out: {e}"
                )))
            }
            Err(e) => Err(e.to_string()),
        };
        let body: Value = match parsed {
            Ok(body) => body,
            Err(e) if status < 400 => return Err(Error::Decode(format!("non-JSON response: {e}"))),
            // Error responses (incl. gateway denials) may have no JSON body.
            Err(_) => Value::Null,
        };
        if gateway.is_none() && status >= 400 && body.is_null() {
            return Err(Error::Box {
                status,
                message: format!("HTTP {status} (non-JSON body)"),
            });
        }
        Ok((status, gateway, body))
    }

    /// One raw-body round-trip against the box API; see
    /// [`LagerBox::execute_raw`].
    fn send_raw_once(
        &self,
        req: &wire::RawRequest,
        token: Option<&str>,
    ) -> Result<(u16, Option<String>, Vec<u8>)> {
        use std::io::Read;

        let r = self.open(&req.method, &format!("{}{}", self.base, req.path), token);
        let resp = match &req.body {
            Some(body) => {
                let request = r
                    .header("Content-Type", &body.content_type)
                    .body(body.bytes.clone())
                    .map_err(|e| Error::Connection(e.to_string()))?;
                self.send(request, &req.timeout)?
            }
            None => self.send(empty_request(r)?, &req.timeout)?,
        };
        let status = resp.status().as_u16();
        let gateway = Self::gateway_denial(&resp);
        // As on the JSON path: a body that stalls past the deadline is a
        // timeout (the async client's reqwest reports it the same way); any
        // other read failure is a connection error.
        let mut bytes = Vec::new();
        resp.into_body()
            .into_reader()
            .read_to_end(&mut bytes)
            .map_err(|e| {
                if is_timeout(&e) {
                    Error::Timeout(format!("reading the response timed out: {e}"))
                } else {
                    Error::Connection(format!("reading the response failed: {e}"))
                }
            })?;
        Ok((status, gateway, bytes))
    }

    /// Start a request with the method and credential set.
    fn open(&self, method: &Method, url: &str, token: Option<&str>) -> RequestBuilder {
        let method = match method {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Delete => "DELETE",
        };
        let r = ureq::http::Request::builder().method(method).uri(url);
        match token {
            Some(token) => r.header("Authorization", format!("Bearer {token}")),
            None => r,
        }
    }

    /// Run a request under its timeout policy. Any status, 4xx/5xx
    /// included, is a response: the box sends an error body to surface.
    fn send<S: ureq::AsSendBody>(
        &self,
        request: ureq::http::Request<S>,
        timeout: &Timeout,
    ) -> Result<ureq::http::Response<ureq::Body>> {
        let timeout = match timeout {
            Timeout::Default => Some(self.default_timeout),
            Timeout::After(d) => Some(*d),
            Timeout::Unbounded => None,
        };
        // `timeout_global` bounds the whole exchange, response body
        // included; the agent's connect timeout applies either way.
        let request = self
            .agent
            .configure_request(request)
            .timeout_global(timeout)
            .build();
        self.agent.run(request).map_err(transport_error)
    }

    /// The auth-server URL a gateway denial (401/403/503 with the discovery
    /// header) carries, or `None`.
    fn gateway_denial<B>(resp: &ureq::http::Response<B>) -> Option<String> {
        if auth::is_denial(resp.status().as_u16()) {
            resp.headers()
                .get(auth::DISCOVERY_HEADER)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        } else {
            None
        }
    }

    /// Execute one admin operation (feature `admin`).
    #[cfg(feature = "admin")]
    pub(crate) fn run_admin<T>(&self, op: crate::admin::AdminOp<T>) -> Result<T> {
        self.execute_raw(&op.req)
            .and_then(|(status, bytes)| op.parse.complete(status, bytes))
            .map_err(|e| crate::admin::route_missing(e, op.unsupported))
    }

    /// Execute one typed operation against a command endpoint.
    pub(crate) fn run<T>(&self, op: Op<T>) -> Result<T> {
        let (status, body) = self.execute(&op.req)?;
        let resp = wire::parse_command(status, body)?;
        (op.parse)(resp)
    }

    /// Open a streaming response body against the debug service (used by
    /// RTT). Returns the raw byte reader.
    pub(crate) fn stream_debug(
        &self,
        req: &HttpRequest,
    ) -> Result<Box<dyn std::io::Read + Send + Sync>> {
        let token = self.current_token();
        match self.stream_debug_once(req, token.as_deref()) {
            // Gateway denial (only a 401 maps to AuthRequired): resolve
            // credentials from the CLI session store — avoiding the token
            // the gateway just rejected — and retry once, like execute_at.
            Err(Error::AuthRequired {
                box_host,
                auth_url,
                message,
            }) if !self.auth.has_static_token() => {
                match self
                    .auth
                    .resolve_token_blocking(&auth_url, token.as_deref())
                {
                    Some(fresh) => self.stream_debug_once(req, Some(&fresh)),
                    None => Err(Error::AuthRequired {
                        box_host,
                        auth_url,
                        message,
                    }),
                }
            }
            other => other,
        }
    }

    fn stream_debug_once(
        &self,
        req: &HttpRequest,
        token: Option<&str>,
    ) -> Result<Box<dyn std::io::Read + Send + Sync>> {
        let url = format!("{}{}", self.debug_base, req.path);
        let r = self.open(&Method::Post, &url, token);
        let outcome = match &req.body {
            Some(body) => self.send(json_request(r, body)?, &req.timeout),
            None => self.send(empty_request(r)?, &req.timeout),
        };
        // Any failure to get a response here is a connection error, the
        // stream's timeout included (RTT streams are unbounded).
        let resp = match outcome {
            Ok(resp) => resp,
            Err(Error::Timeout(message) | Error::Connection(message)) => {
                return Err(Error::Connection(message))
            }
            Err(other) => return Err(other),
        };
        let status = resp.status().as_u16();
        if status >= 400 {
            if let Some(auth_url) = Self::gateway_denial(&resp) {
                self.auth.learn_auth_server(&auth_url);
                return Err(auth::denial_error(
                    status,
                    self.auth.box_host(),
                    &auth_url,
                    token.is_some(),
                ));
            }
            let body: Value =
                serde_json::from_reader(resp.into_body().into_reader()).unwrap_or(Value::Null);
            return Err(wire::parse_debug(status, body).unwrap_err());
        }
        // The debug service frames its stream as chunked under an HTTP/1.0
        // status line, where ureq leaves the framing in the body; decode it
        // here. Over HTTP/1.1 ureq already has.
        let hand_framed = resp.version() == ureq::http::Version::HTTP_10
            && resp
                .headers()
                .get("transfer-encoding")
                .and_then(|te| te.to_str().ok())
                .is_some_and(|te| te.trim().eq_ignore_ascii_case("chunked"));
        let reader = resp.into_body().into_reader();
        Ok(if hand_framed {
            Box::new(ChunkedReader::new(reader))
        } else {
            Box::new(reader)
        })
    }

    /// Resolve a debug net's full saved record (needed by the debug service,
    /// which reads probe fields out of the record).
    pub(crate) fn debug_net_record(&self, name: &str) -> Result<Value> {
        let records = self.nets_raw()?;
        crate::nets::debug::find_debug_record(records, name)
    }

    /// Raw saved-net records (untyped), with the same `/nets/list` ->
    /// `/uart/nets/list` fallback as [`LagerBox::nets`].
    fn nets_raw(&self) -> Result<Vec<Value>> {
        let body = match self.get_json("/nets/list") {
            Ok(body) => body,
            Err(primary) => self.get_json("/uart/nets/list").map_err(|_| primary)?,
        };
        Ok(wire::nets_list_values(body))
    }

    fn get_json(&self, path: &str) -> Result<Value> {
        let (status, body) = self.execute(&wire::get(path))?;
        if status != 200 {
            return Err(Error::Box {
                status,
                message: body
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("request failed")
                    .to_string(),
            });
        }
        Ok(body)
    }

    // -- box-level queries --------------------------------------------------

    /// List every net configured on the box (full saved records).
    ///
    /// Falls back to the older `/uart/nets/list` shape for box images that
    /// predate `/nets/list`, like the Lager CLI does.
    pub fn nets(&self) -> Result<Vec<NetRecord>> {
        match self.get_json("/nets/list") {
            Ok(body) => wire::nets_from_body(body),
            Err(primary) => match self.get_json("/uart/nets/list") {
                Ok(body) => wire::nets_from_body(body),
                Err(_) => Err(primary),
            },
        }
    }

    /// Check that the box HTTP server is up.
    pub fn health(&self) -> Result<Health> {
        let body = self.get_json("/health")?;
        serde_json::from_value(body).map_err(Into::into)
    }

    /// Box status: version, configured nets, and endpoint capabilities.
    pub fn status(&self) -> Result<BoxStatus> {
        let body = self.get_json("/status")?;
        serde_json::from_value(body).map_err(Into::into)
    }

    /// Enumerate USB devices on the box's bus from sysfs (lsusb-like).
    ///
    /// A few milliseconds per call with no exclusive device access, so it
    /// is safe to poll frequently — e.g. reading the DUT's iSerial to see
    /// what it re-enumerated as after a hub power-cycle or DFU detach.
    ///
    /// Requires box software >= 0.33.0; older boxes fail with
    /// [`Error::UnsupportedByBox`].
    pub fn usb_devices(&self) -> Result<Vec<UsbDeviceInfo>> {
        self.usb_devices_matching(&UsbDeviceFilter::default())
    }

    /// Like [`LagerBox::usb_devices`], with box-side vid/pid/serial
    /// filters.
    pub fn usb_devices_matching(&self, filter: &UsbDeviceFilter) -> Result<Vec<UsbDeviceInfo>> {
        self.execute(&wire::usb_devices(filter))
            .and_then(|(status, body)| wire::parse_usb_devices(status, body))
            .map_err(|e| wire::map_route_missing(e, wire::usb_devices_unsupported))
    }

    // -- box lock / reservation ----------------------------------------------

    fn lock_call(&self, req: &HttpRequest) -> Result<BoxLock> {
        self.execute(req)
            .and_then(|(status, body)| wire::parse_lock(status, body))
            .map_err(|e| wire::map_route_missing(e, wire::lock_unsupported))
    }

    /// Current box lock state (`GET /lock`); `locked: false` when free.
    pub fn lock_status(&self) -> Result<BoxLock> {
        self.lock_call(&wire::lock_status())
    }

    /// Claim the box for `user` (an eternal `holder_type: "user"` lock,
    /// exactly like `lager boxes lock`). Re-acquiring your own lock
    /// refreshes it; a box held by someone else fails with
    /// [`Error::Box`] (HTTP 409) naming the holder.
    pub fn lock(&self, user: &str) -> Result<BoxLock> {
        self.lock_call(&wire::lock_acquire(user, "user", None))
    }

    /// Claim the box with an explicit holder type and TTL.
    /// `ttl_seconds: None` means the lock never auto-expires; with a TTL,
    /// keep the lock alive via [`LagerBox::lock_heartbeat`].
    pub fn lock_with(
        &self,
        user: &str,
        holder_type: &str,
        ttl_seconds: Option<u64>,
    ) -> Result<BoxLock> {
        self.lock_call(&wire::lock_acquire(user, holder_type, ttl_seconds))
    }

    /// Refresh a TTL lock's heartbeat. Fails with [`Error::Box`] when the
    /// box is not locked (HTTP 404) or held by someone else (HTTP 403).
    pub fn lock_heartbeat(&self, user: &str) -> Result<BoxLock> {
        self.lock_call(&wire::lock_heartbeat(user))
    }

    /// Release `user`'s box lock. Releasing an already-unlocked box
    /// succeeds; a box held by someone else fails with [`Error::Box`]
    /// (HTTP 403).
    pub fn unlock(&self, user: &str) -> Result<()> {
        self.lock_call(&wire::unlock(user, false)).map(|_| ())
    }

    /// Release the box lock even when held by another user
    /// (`lager boxes unlock --force`).
    pub fn unlock_force(&self, user: &str) -> Result<()> {
        self.lock_call(&wire::unlock(user, true)).map(|_| ())
    }

    /// Claim the box for `user` and release the claim when the returned
    /// guard drops (best-effort; call [`BoxLockGuard::unlock`] to surface
    /// release errors).
    pub fn lock_guard(&self, user: impl Into<String>) -> Result<BoxLockGuard<'_>> {
        let user = user.into();
        self.lock(&user)?;
        Ok(BoxLockGuard {
            client: self,
            user,
            released: false,
        })
    }

    // -- per-net safety limits ------------------------------------------------

    /// Set the safety limits on a saved net (`PUT /nets/<name>/safety-limits`,
    /// box >= 0.35.0). Returns the limits the box applied.
    ///
    /// The PUT **replaces** the net's whole limits record: fields left `None`
    /// in `limits` are removed from the net, not preserved. Read the current
    /// limits first ([`LagerBox::safety_limits`]) if you mean to change one
    /// ceiling and keep the rest. An all-`None` `limits` clears the record,
    /// same as [`LagerBox::clear_safety_limits`].
    ///
    /// The ceilings are enforced by the box's hardware service, out of reach
    /// of test scripts; a setpoint (or inline `ovp=`/`ocp=` trip) above a
    /// ceiling is refused before it touches the instrument. Older boxes fail
    /// with [`Error::UnsupportedByBox`]; validation refusals (`max_power`,
    /// non-positive ceilings) and an unknown net come back as [`Error::Box`].
    pub fn set_safety_limits(
        &self,
        name: &str,
        limits: &SafetyLimits,
    ) -> Result<Option<SafetyLimits>> {
        self.execute(&wire::safety_limits_set(name, limits))
            .and_then(|(status, body)| wire::parse_safety_limits(status, body))
            .map_err(|e| wire::map_route_missing(e, wire::safety_limits_unsupported))
    }

    /// Remove a net's safety limits, returning it to unrestricted.
    pub fn clear_safety_limits(&self, name: &str) -> Result<()> {
        self.set_safety_limits(name, &SafetyLimits::default())
            .map(|_| ())
    }

    /// Brief live state for every saved net (`GET /nets/state`,
    /// box >= 0.34.0): what `lager nets state` shows. One entry per saved
    /// net; an instrument that is slow, wedged or absent yields
    /// `state: None` with a reason rather than failing the request, so this
    /// is safe to call as a bench health check. Older boxes fail with
    /// [`Error::UnsupportedByBox`].
    pub fn nets_state(&self) -> Result<Vec<NetState>> {
        self.execute(&wire::nets_state())
            .and_then(|(status, body)| wire::parse_nets_state(status, body))
            .map_err(|e| wire::map_route_missing(e, wire::nets_state_unsupported))
    }

    /// The debug service's health (port 8765, or the debug-service URL):
    /// its version and the features it supports, such as `"erase_range"`
    /// and `"halt"`.
    pub fn debug_service_health(&self) -> Result<DebugHealth> {
        let (status, body) = self.execute_debug(&wire::debug_health_request())?;
        serde_json::from_value(wire::parse_debug(status, body)?).map_err(Into::into)
    }

    /// [`Self::debug_service_health`] plus the service's operating state:
    /// GDB server process, cached GDB controllers, uptime, and warnings
    /// such as a service that has run for more than 7 days.
    pub fn debug_service_health_detailed(&self) -> Result<DebugHealthDetailed> {
        let (status, body) = self.execute_debug(&wire::debug_health_detailed_request())?;
        serde_json::from_value(wire::parse_debug(status, body)?).map_err(Into::into)
    }

    /// Every debug connection the debug service is tracking, across all
    /// debug nets on the box.
    pub fn debug_service_status(&self) -> Result<DebugServiceStatus> {
        let (status, body) = self.execute_debug(&wire::debug_service_status_request())?;
        serde_json::from_value(wire::parse_debug(status, body)?).map_err(Into::into)
    }

    /// The UART sessions currently holding a net (`GET /uart/sessions`,
    /// box >= 0.46.0), with liveness detail to tell a live session from one
    /// that should be gone. Read-only.
    pub fn uart_sessions(&self) -> Result<Vec<UartSession>> {
        self.execute(&wire::uart_sessions())
            .and_then(|(status, body)| wire::parse_uart_sessions(status, body))
            .map_err(|e| wire::map_route_missing(e, wire::uart_sessions_unsupported))
    }

    /// Force-release the UART session holding `name`
    /// (`DELETE /uart/sessions/<name>`, box >= 0.46.0) and return the
    /// released session ids. The holder loses the port at once, so use this
    /// for a session that should be gone, such as one left by a crashed
    /// test. Fails with [`Error::Box`] status 404 when no session holds the
    /// net.
    pub fn release_uart_session(&self, name: &str) -> Result<Vec<String>> {
        self.execute(&wire::release_uart_session(name))
            .and_then(|(status, body)| wire::parse_release_uart_session(status, body))
            .map_err(|e| wire::map_route_missing(e, wire::uart_sessions_unsupported))
    }

    /// Read the safety limits configured on a saved net, via `/nets/list`.
    /// `Ok(None)` means the net exists and is unrestricted; a missing net is
    /// an [`Error::Box`] with status 404.
    pub fn safety_limits(&self, name: &str) -> Result<Option<SafetyLimits>> {
        let nets = self.nets()?;
        nets.iter()
            .find(|rec| rec.name == name)
            .map(|rec| rec.safety_limits)
            .ok_or_else(|| Error::Box {
                status: 404,
                message: format!("no saved net named '{name}' on this box"),
            })
    }

    // -- net handle constructors ---------------------------------------------

    /// Handle for a power-supply net.
    pub fn supply(&self, name: impl Into<String>) -> Supply<'_> {
        Supply {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a battery-simulator net.
    pub fn battery(&self, name: impl Into<String>) -> Battery<'_> {
        Battery {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for an electronic-load net.
    pub fn eload(&self, name: impl Into<String>) -> Eload<'_> {
        Eload {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a solar-simulator net (EA PSB photovoltaic mode).
    pub fn solar(&self, name: impl Into<String>) -> Solar<'_> {
        Solar {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a GPIO net.
    pub fn gpio(&self, name: impl Into<String>) -> Gpio<'_> {
        Gpio {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for an ADC net.
    pub fn adc(&self, name: impl Into<String>) -> Adc<'_> {
        Adc {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a DAC net.
    pub fn dac(&self, name: impl Into<String>) -> Dac<'_> {
        Dac {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a thermocouple net.
    pub fn thermocouple(&self, name: impl Into<String>) -> Thermocouple<'_> {
        Thermocouple {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a Bluetooth LE sniffer net (box >= 0.65.0). See
    /// [`crate::nets::ble_sniffer`].
    pub fn ble_sniffer(&self, name: impl Into<String>) -> BleSniffer<'_> {
        BleSniffer {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for an audio (microphone) net (box >= 0.69.0). See
    /// [`crate::nets::audio`].
    pub fn audio(&self, name: impl Into<String>) -> Audio<'_> {
        Audio {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a bench multimeter (DMM) net (box >= 0.62.0).
    pub fn dmm(&self, name: impl Into<String>) -> Dmm<'_> {
        Dmm {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a watt-meter net.
    pub fn watt_meter(&self, name: impl Into<String>) -> WattMeter<'_> {
        WattMeter {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for an energy-analyzer net.
    pub fn energy_analyzer(&self, name: impl Into<String>) -> EnergyAnalyzer<'_> {
        EnergyAnalyzer {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for an SPI bus net.
    pub fn spi(&self, name: impl Into<String>) -> Spi<'_> {
        Spi {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for an I2C bus net.
    pub fn i2c(&self, name: impl Into<String>) -> I2c<'_> {
        I2c {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a USB hub port net.
    pub fn usb(&self, name: impl Into<String>) -> UsbPort<'_> {
        UsbPort {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a robot-arm net (Rotrics Dexarm).
    pub fn arm(&self, name: impl Into<String>) -> Arm<'_> {
        Arm {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a webcam net (MJPEG streaming).
    pub fn webcam(&self, name: impl Into<String>) -> Webcam<'_> {
        Webcam {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a net driven by a custom driver installed on the box
    /// (box >= 0.59.0). See [`crate::nets::custom`].
    pub fn custom(&self, name: impl Into<String>) -> CustomNet<'_> {
        CustomNet {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a router net (MikroTik RouterOS).
    pub fn router(&self, name: impl Into<String>) -> Router<'_> {
        Router {
            client: self,
            name: name.into(),
        }
    }

    /// Box setup and management: saved nets, metadata, instruments and the
    /// bench manifest (feature `admin`). See [`crate::admin`].
    #[cfg(feature = "admin")]
    pub fn admin(&self) -> crate::admin::Admin<'_> {
        crate::admin::Admin { client: self }
    }

    /// Handle for the box's BLE adapter (box-level, not a saved net).
    pub fn ble(&self) -> Ble<'_> {
        Ble { client: self }
    }

    /// Handle for the box's WiFi interface (box-level, not a saved net).
    pub fn wifi(&self) -> Wifi<'_> {
        Wifi { client: self }
    }

    /// Handle for BluFi (ESP32 WiFi provisioning over BLE; box-level).
    pub fn blufi(&self) -> Blufi<'_> {
        Blufi { client: self }
    }

    /// Handle for box-side DFU via dfu-util (box-level, not a saved net).
    pub fn dfu(&self) -> Dfu<'_> {
        Dfu { client: self }
    }

    /// Handle for a debug-probe net (flash/erase/reset/read_memory/RTT).
    /// Talks to the box debug service on port 8765.
    pub fn debug(&self, name: impl Into<String>) -> DebugNet<'_> {
        DebugNet {
            client: self,
            name: name.into(),
            record: Default::default(),
        }
    }

    /// Handle for an oscilloscope net, the instrument or one of its
    /// channels (box >= 0.55.0). See [`crate::nets::scope`].
    pub fn scope(&self, name: impl Into<String>) -> Scope<'_> {
        Scope {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a YubiHSM 2 net (box >= 0.59.0). See [`crate::nets::hsm`].
    pub fn hsm(&self, name: impl Into<String>) -> Hsm<'_> {
        Hsm {
            client: self,
            name: name.into(),
        }
    }

    /// Open a streaming UART session on a UART net.
    ///
    /// Connects a Socket.IO session to the box's `/uart` namespace and
    /// starts streaming. Only one session per net or serial device
    /// (box-enforced): a second opener gets [`Error::UartInUse`] naming the
    /// holder, which [`LagerBox::release_uart_session`] can free.
    #[cfg(feature = "uart")]
    pub fn uart(&self, name: impl Into<String>) -> Result<crate::nets::uart::Uart> {
        self.uart_with(name, &crate::nets::uart::UartConfig::default())
    }

    /// Like [`LagerBox::uart`], with serial settings for this session only
    /// (baud rate, framing, flow control). Fields left `None` keep the
    /// net's saved settings, and the saved net is never changed.
    #[cfg(feature = "uart")]
    pub fn uart_with(
        &self,
        name: impl Into<String>,
        config: &crate::nets::uart::UartConfig,
    ) -> Result<crate::nets::uart::Uart> {
        crate::nets::uart::Uart::open(&self.base, name.into(), config, self.current_token())
    }
}

/// RAII box-lock claim from [`LagerBox::lock_guard`]: releases the lock on
/// drop (best-effort — a drop cannot surface errors, so tests that must
/// know the release worked should call [`BoxLockGuard::unlock`]).
pub struct BoxLockGuard<'a> {
    client: &'a LagerBox,
    user: String,
    released: bool,
}

impl BoxLockGuard<'_> {
    /// The user holding this claim.
    pub fn user(&self) -> &str {
        &self.user
    }

    /// Release the lock now, surfacing any error.
    pub fn unlock(mut self) -> Result<()> {
        self.released = true;
        self.client.unlock(&self.user)
    }
}

impl Drop for BoxLockGuard<'_> {
    fn drop(&mut self) {
        if !self.released {
            let _ = self.client.unlock(&self.user);
        }
    }
}

type RequestBuilder = ureq::http::request::Builder;

/// The agent every blocking HTTP request goes through.
///
/// The settings keep the behavior this crate has always had, where ureq's
/// defaults differ from it.
pub(crate) fn http_agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        // A 4xx/5xx is a response, not an error: the box's error body is
        // what gets surfaced.
        .http_status_as_error(false)
        // Talk to the box directly. A bench machine's *_PROXY variables
        // are for internet traffic, not the box on the LAN.
        .proxy(None)
        // Bounded even for calls with no overall timeout (RTT streams,
        // unbounded downloads), so an unreachable host cannot hang forever.
        .timeout_connect(Some(Duration::from_secs(30)))
        .max_redirects(5)
        .build();
    ureq::Agent::new_with_config(config)
}

/// Finish a request with a JSON body.
fn json_request(r: RequestBuilder, body: &Value) -> Result<ureq::http::Request<Vec<u8>>> {
    let bytes = serde_json::to_vec(body).map_err(|e| Error::Decode(e.to_string()))?;
    r.header("Content-Type", "application/json")
        .body(bytes)
        .map_err(|e| Error::Connection(e.to_string()))
}

/// Finish a request with no body.
fn empty_request(r: RequestBuilder) -> Result<ureq::http::Request<()>> {
    r.body(()).map_err(|e| Error::Connection(e.to_string()))
}

/// A failure to get a response: a timeout when ureq says so, otherwise a
/// connection error.
fn transport_error(e: ureq::Error) -> Error {
    let message = e.to_string();
    let lower = message.to_ascii_lowercase();
    if matches!(e, ureq::Error::Timeout(_))
        || lower.contains("timed out")
        || lower.contains("timeout")
    {
        Error::Timeout(message)
    } else {
        Error::Connection(message)
    }
}

/// Whether a body read failed because a timeout ran out. ureq reports its
/// own timeouts as an `io::Error` wrapping `ureq::Error::Timeout`.
fn is_timeout(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    ) || e
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<ureq::Error>())
        .is_some_and(|inner| matches!(inner, ureq::Error::Timeout(_)))
}

/// TCP connect with a timeout, trying every address the host resolves to.
pub(crate) fn connect_tcp(host: &str, port: u16, timeout: Duration) -> Result<std::net::TcpStream> {
    use std::net::ToSocketAddrs;

    let context = format!("{host}:{port}");
    let addrs = (host, port)
        .to_socket_addrs()
        .map_err(|e| Error::Connection(format!("{context}: {e}")))?;
    let mut last = None;
    for addr in addrs {
        match std::net::TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => return Ok(stream),
            Err(e) => last = Some(e),
        }
    }
    Err(match last {
        Some(e) => crate::tunnel::io_error(&context, e),
        None => Error::Connection(format!("{context}: no address")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_agent_keeps_the_crate_transport_defaults() {
        let agent = http_agent();
        let config = agent.config();
        assert!(!config.http_status_as_error());
        assert!(config.proxy().is_none());
        assert_eq!(config.max_redirects(), 5);
        let timeouts = config.timeouts();
        assert_eq!(timeouts.connect, Some(Duration::from_secs(30)));
        // Per-request budgets set the overall timeout; the agent has none.
        assert_eq!(timeouts.global, None);
    }
}
