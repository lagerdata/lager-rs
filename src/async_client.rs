//! Async client for the Lager box HTTP API (feature `async`).
//!
//! Runs the exact same request builders and response parsers as the
//! blocking client — only the transport differs.

use std::time::{Duration, Instant};

use serde_json::Value;

use crate::auth::{self, GatewayAuth};
use crate::error::{Error, Result};
use crate::nets::adc::AsyncAdc;
use crate::nets::arm::AsyncArm;
use crate::nets::audio::AsyncAudio;
use crate::nets::battery::AsyncBattery;
use crate::nets::ble::AsyncBle;
use crate::nets::ble_sniffer::AsyncBleSniffer;
use crate::nets::blufi::AsyncBlufi;
use crate::nets::custom::AsyncCustomNet;
use crate::nets::dac::AsyncDac;
use crate::nets::debug::AsyncDebugNet;
use crate::nets::dfu::AsyncDfu;
use crate::nets::dmm::AsyncDmm;
use crate::nets::eload::AsyncEload;
use crate::nets::energy::AsyncEnergyAnalyzer;
use crate::nets::gpio::AsyncGpio;
use crate::nets::hsm::AsyncHsm;
use crate::nets::i2c::AsyncI2c;
use crate::nets::router::AsyncRouter;
use crate::nets::scope::AsyncScope;
use crate::nets::solar::AsyncSolar;
use crate::nets::spi::AsyncSpi;
use crate::nets::supply::AsyncSupply;
use crate::nets::thermocouple::AsyncThermocouple;
use crate::nets::usb::AsyncUsbPort;
use crate::nets::watt::AsyncWattMeter;
use crate::nets::webcam::AsyncWebcam;
use crate::nets::wifi::AsyncWifi;
use crate::retry::{self, RetryPolicy, Step};
use crate::wire::{
    self, BoxLock, BoxStatus, DebugHealth, DebugHealthDetailed, DebugServiceStatus, Health,
    HttpRequest, Method, NetRecord, NetState, Op, SafetyLimits, Timeout, UartSession,
    UsbDeviceFilter, UsbDeviceInfo,
};

/// A connection to one Lager box, over async HTTP (reqwest/tokio).
///
/// ```no_run
/// use lager::AsyncLagerBox;
///
/// #[tokio::main]
/// async fn main() -> lager::Result<()> {
///     let lager = AsyncLagerBox::connect("192.168.1.42")?;
///     let supply = lager.supply("supply1");
///     supply.set_voltage(3.3).await?;
///     supply.enable().await?;
///     let v = lager.adc("vbat_sense").read().await?;
///     assert!((v - 3.3).abs() < 0.1);
///     supply.disable().await
/// }
/// ```
pub struct AsyncLagerBox {
    base: String,
    debug_base: String,
    http: reqwest::Client,
    default_timeout: Duration,
    auth: GatewayAuth,
    retry: RetryPolicy,
}

/// Builder for [`AsyncLagerBox`], for overriding the default timeout, the
/// debug-service URL, and gateway auth.
pub struct AsyncLagerBoxBuilder {
    host: String,
    debug_url: Option<String>,
    default_timeout: Duration,
    bearer_token: Option<String>,
    retry: RetryPolicy,
}

impl AsyncLagerBoxBuilder {
    /// Override the default HTTP timeout for quick commands (10s unless
    /// changed). Long-running actions still compute their own wider budgets.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.default_timeout = timeout;
        self
    }

    /// Override the debug-service base URL (default: the box host on port
    /// 8765). Also settable via `LAGER_DEBUG_SERVICE_URL`.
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
    /// (HTTP 502 + `X-Gateway-Error: upstream_unavailable`). Same policy
    /// and allowlist as the blocking client's `upstream_retry`.
    pub fn upstream_retry(mut self, policy: RetryPolicy) -> Self {
        self.retry = policy;
        self
    }

    /// Build the client.
    pub fn build(self) -> Result<AsyncLagerBox> {
        let base = wire::base_url(&self.host)?;
        let debug_base = match self.debug_url {
            Some(url) => wire::base_url_with_port(&url, wire::DEBUG_SERVICE_PORT)?,
            None => wire::service_base(&base, wire::DEBUG_SERVICE_PORT),
        };
        let auth = GatewayAuth::new(&base, self.bearer_token);
        Ok(AsyncLagerBox {
            base,
            debug_base,
            http: reqwest::Client::new(),
            default_timeout: self.default_timeout,
            auth,
            retry: self.retry,
        })
    }
}

impl AsyncLagerBox {
    /// Connect to a box by host name, IP, `host:port`, or full URL.
    /// The port defaults to 9000 (the box HTTP server).
    pub fn connect(host: impl Into<String>) -> Result<Self> {
        Self::builder(host).build()
    }

    /// Connect to the box named by the `LAGER_BOX_HOST` environment
    /// variable.
    pub fn from_env() -> Result<Self> {
        let host = std::env::var(crate::BOX_HOST_ENV)
            .map_err(|_| Error::Config(format!("{} is not set", crate::BOX_HOST_ENV)))?;
        Self::connect(host)
    }

    /// Start building a client with non-default settings.
    pub fn builder(host: impl Into<String>) -> AsyncLagerBoxBuilder {
        AsyncLagerBoxBuilder {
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

    /// A copy with its own connection pool, for work that outlives the
    /// caller's runtime (a pool is bound to the runtime that built it).
    pub(crate) fn detached(&self) -> AsyncLagerBox {
        AsyncLagerBox {
            base: self.base.clone(),
            debug_base: self.debug_base.clone(),
            http: reqwest::Client::new(),
            default_timeout: self.default_timeout,
            auth: self.auth.snapshot(),
            retry: self.retry,
        }
    }

    // -- raw access --------------------------------------------------------

    /// Async twin of [`LagerBox::debug_tunnel`](crate::LagerBox::debug_tunnel):
    /// a TCP stream to one of the box's debug ports, tunnelled through the
    /// box's gateway when it has one and connected directly on a plain box.
    ///
    /// ```no_run
    /// # async fn demo() -> lager::Result<()> {
    /// let lager_box = lager::AsyncLagerBox::connect("192.168.1.42")?;
    /// lager_box.debug("debug1").connect().await?;
    /// let stream = lager_box.debug_tunnel(2331).await?;
    /// # drop(stream);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn debug_tunnel(&self, port: u16) -> Result<tokio::net::TcpStream> {
        use crate::tunnel::{self as tun, Refusal};

        // Wait out a 502 from a server that is still opening its port; see
        // the blocking client. No other refusal is retried.
        let deadline = std::time::Instant::now() + tun::NOTHING_LISTENING_WAIT;
        let refusal = loop {
            match self.tunnel_authorized(port).await? {
                Ok(stream) => return Ok(stream),
                Err(Refusal::NothingListening { .. })
                    if std::time::Instant::now() + tun::NOTHING_LISTENING_RETRY <= deadline =>
                {
                    tokio::time::sleep(tun::NOTHING_LISTENING_RETRY).await;
                }
                Err(refusal) => break refusal,
            }
        };
        match refusal {
            Refusal::Unsupported { .. } => self.debug_port_direct(port, &refusal).await,
            other => Err(tun::refusal_error(&other, self.auth.box_host(), port)),
        }
    }

    /// One `CONNECT` with the single refresh-and-retry after a 401; see
    /// the blocking client's `tunnel_authorized`.
    async fn tunnel_authorized(
        &self,
        port: u16,
    ) -> Result<std::result::Result<tokio::net::TcpStream, crate::tunnel::Refusal>> {
        use crate::tunnel::Refusal;

        let token = self.current_token().await;
        let (status, auth_url) = match self.tunnel_once(port, token.as_deref()).await? {
            Err(Refusal::Denied { status, auth_url }) => (status, auth_url),
            other => return Ok(other),
        };
        self.auth.learn_auth_server(&auth_url);
        let fresh = if status == 401 && !self.auth.has_static_token() {
            self.auth
                .resolve_token_async(&auth_url, token.as_deref())
                .await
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
        match self.tunnel_once(port, Some(&fresh)).await? {
            Err(Refusal::Denied { status, auth_url }) => Err(auth::denial_error(
                status,
                self.auth.box_host(),
                &auth_url,
                true,
            )),
            other => Ok(other),
        }
    }

    /// Async twin of [`LagerBox::bearer_token`](crate::LagerBox::bearer_token):
    /// the bearer token this client attaches, or `None` for a plain box. An
    /// escape hatch for raw HTTP calls the typed API does not cover yet.
    pub async fn bearer_token(&self) -> Result<Option<String>> {
        if let Some(token) = self.current_token().await {
            return Ok(Some(token));
        }
        if self.auth.auth_url().is_none() {
            self.health().await?;
            if let Some(token) = self.current_token().await {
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

    /// One `CONNECT` round trip; see the blocking client's `tunnel_once`.
    async fn tunnel_once(
        &self,
        port: u16,
        token: Option<&str>,
    ) -> Result<std::result::Result<tokio::net::TcpStream, crate::tunnel::Refusal>> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        use crate::tunnel::{self as tun, Refusal};

        let (host, service_port) = tun::host_port(&self.debug_base)?;
        let context = format!("debug tunnel via {host}:{service_port}");
        let mut stream = connect_tcp(&host, service_port, self.default_timeout).await?;
        let handshake = async {
            stream
                .write_all(&tun::connect_request(port, self.auth.box_host(), token))
                .await?;
            // One byte at a time, so no tunnel byte past the blank line is
            // taken out of the socket.
            let mut head = Vec::with_capacity(256);
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if head.len() >= tun::MAX_HEAD_BYTES || stream.read(&mut byte).await? == 0 {
                    return Ok(None);
                }
                head.push(byte[0]);
            }
            let Some(head) = tun::parse_head(&head) else {
                return Ok(None);
            };
            let mut body = vec![0u8; head.content_length.min(tun::MAX_BODY_BYTES)];
            let got = if head.status == 200 {
                0
            } else {
                stream.read(&mut body).await.unwrap_or(0)
            };
            let body = String::from_utf8_lossy(&body[..got]).trim().to_string();
            Ok::<_, std::io::Error>(Some((head, body)))
        };
        let answer = tokio::time::timeout(self.default_timeout, handshake)
            .await
            .map_err(|_| Error::Timeout(format!("{context}: no answer")))?
            .map_err(|e| tun::io_error(&context, e))?;
        let Some((head, body)) = answer else {
            return Ok(Err(Refusal::Unsupported { status: None }));
        };
        if head.status == 200 {
            stream
                .set_nodelay(true)
                .map_err(|e| tun::io_error(&context, e))?;
            return Ok(Ok(stream));
        }
        Ok(Err(tun::classify(&head, body)))
    }

    /// No tunnel: connect to the published port, as on a plain box.
    async fn debug_port_direct(
        &self,
        port: u16,
        refusal: &crate::tunnel::Refusal,
    ) -> Result<tokio::net::TcpStream> {
        let host = self.auth.box_host();
        match connect_tcp(host, port, self.default_timeout).await {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                Ok(stream)
            }
            // As in the blocking client: a token on the CONNECT (known-gated
            // box, or a pinned token) means a gateway was in front.
            Err(_) if self.auth.has_static_token() || self.auth.auth_url().is_some() => {
                Err(crate::tunnel::refusal_error(refusal, host, port))
            }
            Err(e) => Err(e),
        }
    }

    // -- transport ---------------------------------------------------------

    /// Send one request against the port-9000 server.
    pub(crate) async fn execute(&self, req: &HttpRequest) -> Result<(u16, Value)> {
        self.execute_at(&self.base, req).await
    }

    /// Send one request against the debug service (port 8765).
    pub(crate) async fn execute_debug(&self, req: &HttpRequest) -> Result<(u16, Value)> {
        self.execute_at(&self.debug_base, req).await
    }

    /// Send one request against an arbitrary base URL. Attaches gateway
    /// auth when known, and handles a gateway denial by resolving
    /// credentials (CLI session store, with transparent refresh) and
    /// retrying once. Mirrors the blocking client exactly.
    async fn execute_at(&self, base: &str, req: &HttpRequest) -> Result<(u16, Value)> {
        self.with_gateway_auth(|token| async move {
            self.send_retrying(base, req, token.as_deref()).await
        })
        .await
    }

    /// Send one request with a raw body (or none) and return `(status, raw
    /// response body)`, with the same gateway handling as
    /// [`AsyncLagerBox::execute`]. Used for uploads and file downloads.
    pub(crate) async fn execute_raw(&self, req: &wire::RawRequest) -> Result<(u16, Vec<u8>)> {
        self.with_gateway_auth(
            |token| async move { self.send_raw_once(req, token.as_deref()).await },
        )
        .await
    }

    /// Run `send` with the current credential. On a gateway denial, learn
    /// the box→auth-server mapping (like the CLI) and retry once with a
    /// credential the gateway has not just seen.
    async fn with_gateway_auth<T, F, Fut>(&self, send: F) -> Result<(u16, T)>
    where
        F: Fn(Option<String>) -> Fut,
        Fut: std::future::Future<Output = Result<(u16, Option<String>, T)>>,
    {
        let token = self.current_token().await;
        let (status, gateway, resp_body) = send(token.clone()).await?;

        let Some(auth_url) = gateway else {
            return Ok((status, resp_body));
        };
        // Gateway denial: learn the box→auth-server mapping (like the CLI),
        // then retry once with a credential the gateway has not just seen.
        self.auth.learn_auth_server(&auth_url);
        if status == 401 && !self.auth.has_static_token() {
            if let Some(fresh) = self
                .auth
                .resolve_token_async(&auth_url, token.as_deref())
                .await
            {
                let (status, gateway, resp_body) = send(Some(fresh)).await?;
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
    pub(crate) async fn current_token(&self) -> Option<String> {
        if let Some(token) = self.auth.cached_token() {
            return Some(token);
        }
        if self.auth.wants_store_token() {
            let auth_url = self.auth.auth_url()?;
            return self.auth.resolve_token_async(&auth_url, None).await;
        }
        None
    }

    /// [`Self::send_once`], riding out a box-service restart behind the
    /// gateway for requests that are safe to repeat.
    async fn send_retrying(
        &self,
        base: &str,
        req: &HttpRequest,
        token: Option<&str>,
    ) -> Result<(u16, Option<String>, Value)> {
        let started = Instant::now();
        let mut attempt = 1;
        loop {
            let outcome = self.send_once(base, req, token).await;
            match retry::step(&self.retry, req, attempt, started.elapsed(), outcome) {
                Step::Return(result) => return result,
                Step::Retry(delay) => {
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
            }
        }
    }

    /// One HTTP round-trip. Returns `(status, gateway_denial_auth_url,
    /// body)`; the auth URL is `Some` only for a gateway denial (401/403/
    /// 503 carrying the discovery header). A gateway's 502
    /// `upstream_unavailable` is [`Error::BoxServiceUnavailable`].
    async fn send_once(
        &self,
        base: &str,
        req: &HttpRequest,
        token: Option<&str>,
    ) -> Result<(u16, Option<String>, Value)> {
        let mut r = self.open(
            &req.method,
            &format!("{}{}", base, req.path),
            &req.timeout,
            token,
        );
        if let Some(body) = &req.body {
            r = r.json(body);
        }
        let resp = r.send().await.map_err(transport_error)?;
        let status = resp.status().as_u16();
        let header = |name: &str| {
            resp.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        if retry::is_upstream_unavailable(status, header(retry::GATEWAY_ERROR_HEADER).as_deref()) {
            let upstream = header(retry::GATEWAY_UPSTREAM_HEADER);
            let body = resp.text().await.unwrap_or_default();
            return Err(retry::upstream_error(self.auth.box_host(), upstream, &body));
        }
        let gateway = gateway_denial(&resp);
        let body: Value = match resp.json().await {
            Ok(body) => body,
            Err(e) if e.is_timeout() => return Err(Error::Timeout(e.to_string())),
            Err(e) if status < 400 => return Err(Error::Decode(format!("non-JSON response: {e}"))),
            // Error responses (incl. gateway denials) may have no JSON body.
            Err(_) => Value::Null,
        };
        // As the blocking client does: an error with no JSON body (Flask's
        // default page for a route this box does not serve) is reported
        // here, so `map_route_missing` can recognize it.
        if gateway.is_none() && status >= 400 && body.is_null() {
            return Err(Error::Box {
                status,
                message: format!("HTTP {status} (non-JSON body)"),
            });
        }
        Ok((status, gateway, body))
    }

    /// One raw-body round-trip against the box API; see
    /// [`AsyncLagerBox::execute_raw`].
    async fn send_raw_once(
        &self,
        req: &wire::RawRequest,
        token: Option<&str>,
    ) -> Result<(u16, Option<String>, Vec<u8>)> {
        let mut r = self.open(
            &req.method,
            &format!("{}{}", self.base, req.path),
            &req.timeout,
            token,
        );
        if let Some(body) = &req.body {
            r = r
                .header("Content-Type", body.content_type.as_str())
                .body(body.bytes.clone());
        }
        let resp = r.send().await.map_err(transport_error)?;
        let status = resp.status().as_u16();
        let gateway = gateway_denial(&resp);
        let bytes = resp.bytes().await.map_err(transport_error)?;
        Ok((status, gateway, bytes.to_vec()))
    }

    /// Start a request with the method, timeout policy and credential set.
    fn open(
        &self,
        method: &Method,
        url: &str,
        timeout: &Timeout,
        token: Option<&str>,
    ) -> reqwest::RequestBuilder {
        let mut r = match method {
            Method::Get => self.http.get(url),
            Method::Post => self.http.post(url),
            Method::Put => self.http.put(url),
            Method::Delete => self.http.delete(url),
        };
        match timeout {
            Timeout::Default => r = r.timeout(self.default_timeout),
            Timeout::After(d) => r = r.timeout(*d),
            Timeout::Unbounded => {}
        }
        if let Some(token) = token {
            r = r.header("Authorization", format!("Bearer {token}"));
        }
        r
    }

    /// Open the debug service's RTT stream (`POST /debug/rtt`), with the
    /// same single refresh-and-retry after a gateway 401 as every request.
    pub(crate) async fn stream_debug(
        &self,
        req: &HttpRequest,
    ) -> Result<crate::nets::debug::AsyncRttStream> {
        let token = self.current_token().await;
        match self.stream_debug_once(req, token.as_deref()).await {
            Err(Error::AuthRequired {
                box_host,
                auth_url,
                message,
            }) if !self.auth.has_static_token() => {
                match self
                    .auth
                    .resolve_token_async(&auth_url, token.as_deref())
                    .await
                {
                    Some(fresh) => self.stream_debug_once(req, Some(&fresh)).await,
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

    /// One `POST /debug/rtt` on a socket of its own. reqwest cannot read
    /// this response: the service sends `Transfer-Encoding: chunked` under
    /// an HTTP/1.0 status line, which hyper rejects (see `crate::chunked`).
    async fn stream_debug_once(
        &self,
        req: &HttpRequest,
        token: Option<&str>,
    ) -> Result<crate::nets::debug::AsyncRttStream> {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

        use crate::chunked::AsyncBody;
        use crate::tunnel as tun;

        let Some(authority) = self.debug_base.strip_prefix("http://") else {
            return Err(Error::Config(format!(
                "the async RTT stream needs a plain http:// debug-service address, not '{}'",
                self.debug_base
            )));
        };
        let (host, port) = tun::host_port(&self.debug_base)?;
        let context = format!("RTT stream via {host}:{port}");
        let stream = connect_tcp(&host, port, self.default_timeout).await?;
        let _ = stream.set_nodelay(true);

        let body = req.body.as_ref().map(Value::to_string).unwrap_or_default();
        let mut head = format!(
            "POST {} HTTP/1.1\r\nHost: {authority}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n",
            req.path,
            body.len()
        );
        if let Some(token) = token {
            head.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        head.push_str("\r\n");

        let mut reader = tokio::io::BufReader::new(stream);
        let exchange = async {
            reader.get_mut().write_all(head.as_bytes()).await?;
            reader.get_mut().write_all(body.as_bytes()).await?;
            let mut raw = Vec::with_capacity(256);
            while !raw.ends_with(b"\r\n\r\n") {
                if raw.len() >= tun::MAX_HEAD_BYTES
                    || reader.read_until(b'\n', &mut raw).await? == 0
                {
                    return Ok(None);
                }
            }
            Ok::<_, std::io::Error>(Some(raw))
        };
        let limit = match req.timeout {
            Timeout::Default => Some(self.default_timeout),
            Timeout::After(d) => Some(d),
            Timeout::Unbounded => None,
        };
        let raw = match limit {
            Some(limit) => tokio::time::timeout(limit, exchange)
                .await
                .map_err(|_| Error::Timeout(format!("{context}: no answer")))?,
            None => exchange.await,
        }
        .map_err(|e| tun::io_error(&context, e))?
        .ok_or_else(|| Error::Connection(format!("{context}: closed before answering")))?;
        let head = tun::parse_head(&raw)
            .ok_or_else(|| Error::Decode(format!("{context}: not an HTTP response")))?;
        let length = head
            .has_content_length
            .then_some(head.content_length as u64);

        if head.status == 200 {
            let body = AsyncBody::new(reader, head.chunked, length);
            return Ok(crate::nets::debug::AsyncRttStream::new(body));
        }
        if auth::is_denial(head.status) {
            if let Some(auth_url) = &head.discovery {
                self.auth.learn_auth_server(auth_url);
                return Err(auth::denial_error(
                    head.status,
                    self.auth.box_host(),
                    auth_url,
                    token.is_some(),
                ));
            }
        }
        let mut refusal = Vec::new();
        let mut body =
            AsyncBody::new(reader, head.chunked, length).take(tun::MAX_BODY_BYTES as u64);
        let _ = tokio::time::timeout(self.default_timeout, body.read_to_end(&mut refusal)).await;
        let refusal: Value = serde_json::from_slice(&refusal).unwrap_or(Value::Null);
        Err(match wire::parse_debug(head.status, refusal) {
            Err(e) => e,
            Ok(_) => Error::Box {
                status: head.status,
                message: "RTT stream refused".to_string(),
            },
        })
    }

    /// Execute one admin operation (feature `admin`).
    #[cfg(feature = "admin")]
    pub(crate) async fn run_admin<T>(&self, op: crate::admin::AdminOp<T>) -> Result<T> {
        self.execute_raw(&op.req)
            .await
            .and_then(|(status, bytes)| op.parse.complete(status, bytes))
            .map_err(|e| crate::admin::route_missing(e, op.unsupported))
    }

    /// Execute one typed operation against a command endpoint.
    pub(crate) async fn run<T>(&self, op: Op<T>) -> Result<T> {
        let (status, body) = self.execute(&op.req).await?;
        let resp = wire::parse_command(status, body)?;
        (op.parse)(resp)
    }

    /// Resolve a debug net's full saved record for the debug service.
    pub(crate) async fn debug_net_record(&self, name: &str) -> Result<Value> {
        let records = self.nets_raw().await?;
        crate::nets::debug::find_debug_record(records, name)
    }

    /// Raw saved-net records (untyped), with the `/nets/list` ->
    /// `/uart/nets/list` fallback.
    async fn nets_raw(&self) -> Result<Vec<Value>> {
        let body = match self.get_json("/nets/list").await {
            Ok(body) => body,
            Err(primary) => self
                .get_json("/uart/nets/list")
                .await
                .map_err(|_| primary)?,
        };
        Ok(wire::nets_list_values(body))
    }

    async fn get_json(&self, path: &str) -> Result<Value> {
        let (status, body) = self.execute(&wire::get(path)).await?;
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
    pub async fn nets(&self) -> Result<Vec<NetRecord>> {
        match self.get_json("/nets/list").await {
            Ok(body) => wire::nets_from_body(body),
            Err(primary) => match self.get_json("/uart/nets/list").await {
                Ok(body) => wire::nets_from_body(body),
                Err(_) => Err(primary),
            },
        }
    }

    /// Check that the box HTTP server is up.
    pub async fn health(&self) -> Result<Health> {
        let body = self.get_json("/health").await?;
        serde_json::from_value(body).map_err(Into::into)
    }

    /// Box status: version, configured nets, and endpoint capabilities.
    pub async fn status(&self) -> Result<BoxStatus> {
        let body = self.get_json("/status").await?;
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
    pub async fn usb_devices(&self) -> Result<Vec<UsbDeviceInfo>> {
        self.usb_devices_matching(&UsbDeviceFilter::default()).await
    }

    /// Like [`AsyncLagerBox::usb_devices`], with box-side vid/pid/serial
    /// filters.
    pub async fn usb_devices_matching(
        &self,
        filter: &UsbDeviceFilter,
    ) -> Result<Vec<UsbDeviceInfo>> {
        self.execute(&wire::usb_devices(filter))
            .await
            .and_then(|(status, body)| wire::parse_usb_devices(status, body))
            .map_err(|e| wire::map_route_missing(e, wire::usb_devices_unsupported))
    }

    // -- box lock / reservation ----------------------------------------------

    async fn lock_call(&self, req: &HttpRequest) -> Result<BoxLock> {
        self.execute(req)
            .await
            .and_then(|(status, body)| wire::parse_lock(status, body))
            .map_err(|e| wire::map_route_missing(e, wire::lock_unsupported))
    }

    /// Current box lock state (`GET /lock`); `locked: false` when free.
    pub async fn lock_status(&self) -> Result<BoxLock> {
        self.lock_call(&wire::lock_status()).await
    }

    /// Claim the box for `user` (an eternal `holder_type: "user"` lock,
    /// exactly like `lager boxes lock`). Re-acquiring your own lock
    /// refreshes it; a box held by someone else fails with
    /// [`Error::Box`] (HTTP 409) naming the holder.
    pub async fn lock(&self, user: &str) -> Result<BoxLock> {
        self.lock_call(&wire::lock_acquire(user, "user", None))
            .await
    }

    /// Claim the box with an explicit holder type and TTL.
    /// `ttl_seconds: None` means the lock never auto-expires; with a TTL,
    /// keep the lock alive via [`AsyncLagerBox::lock_heartbeat`].
    pub async fn lock_with(
        &self,
        user: &str,
        holder_type: &str,
        ttl_seconds: Option<u64>,
    ) -> Result<BoxLock> {
        self.lock_call(&wire::lock_acquire(user, holder_type, ttl_seconds))
            .await
    }

    /// Refresh a TTL lock's heartbeat. Fails with [`Error::Box`] when the
    /// box is not locked (HTTP 404) or held by someone else (HTTP 403).
    pub async fn lock_heartbeat(&self, user: &str) -> Result<BoxLock> {
        self.lock_call(&wire::lock_heartbeat(user)).await
    }

    /// Release `user`'s box lock. Releasing an already-unlocked box
    /// succeeds; a box held by someone else fails with [`Error::Box`]
    /// (HTTP 403).
    pub async fn unlock(&self, user: &str) -> Result<()> {
        self.lock_call(&wire::unlock(user, false)).await.map(|_| ())
    }

    /// Release the box lock even when held by another user
    /// (`lager boxes unlock --force`).
    pub async fn unlock_force(&self, user: &str) -> Result<()> {
        self.lock_call(&wire::unlock(user, true)).await.map(|_| ())
    }

    // -- per-net safety limits ------------------------------------------------

    /// Set the safety limits on a saved net (`PUT /nets/<name>/safety-limits`,
    /// box >= 0.35.0). Returns the limits the box applied.
    ///
    /// The PUT **replaces** the net's whole limits record: fields left `None`
    /// in `limits` are removed from the net, not preserved. Read the current
    /// limits first ([`AsyncLagerBox::safety_limits`]) if you mean to change
    /// one ceiling and keep the rest. An all-`None` `limits` clears the
    /// record, same as [`AsyncLagerBox::clear_safety_limits`].
    ///
    /// The ceilings are enforced by the box's hardware service, out of reach
    /// of test scripts; a setpoint (or inline `ovp=`/`ocp=` trip) above a
    /// ceiling is refused before it touches the instrument. Older boxes fail
    /// with [`Error::UnsupportedByBox`]; validation refusals (`max_power`,
    /// non-positive ceilings) and an unknown net come back as [`Error::Box`].
    pub async fn set_safety_limits(
        &self,
        name: &str,
        limits: &SafetyLimits,
    ) -> Result<Option<SafetyLimits>> {
        self.execute(&wire::safety_limits_set(name, limits))
            .await
            .and_then(|(status, body)| wire::parse_safety_limits(status, body))
            .map_err(|e| wire::map_route_missing(e, wire::safety_limits_unsupported))
    }

    /// Remove a net's safety limits, returning it to unrestricted.
    pub async fn clear_safety_limits(&self, name: &str) -> Result<()> {
        self.set_safety_limits(name, &SafetyLimits::default())
            .await
            .map(|_| ())
    }

    /// Brief live state for every saved net (`GET /nets/state`,
    /// box >= 0.34.0): what `lager nets state` shows. One entry per saved
    /// net; an instrument that is slow, wedged or absent yields
    /// `state: None` with a reason rather than failing the request, so this
    /// is safe to call as a bench health check. Older boxes fail with
    /// [`Error::UnsupportedByBox`].
    pub async fn nets_state(&self) -> Result<Vec<NetState>> {
        self.execute(&wire::nets_state())
            .await
            .and_then(|(status, body)| wire::parse_nets_state(status, body))
            .map_err(|e| wire::map_route_missing(e, wire::nets_state_unsupported))
    }

    /// The debug service's health (port 8765, or the debug-service URL):
    /// its version and the features it supports, such as `"erase_range"`
    /// and `"halt"`.
    pub async fn debug_service_health(&self) -> Result<DebugHealth> {
        let (status, body) = self.execute_debug(&wire::debug_health_request()).await?;
        serde_json::from_value(wire::parse_debug(status, body)?).map_err(Into::into)
    }

    /// [`Self::debug_service_health`] plus the service's operating state:
    /// GDB server process, cached GDB controllers, uptime, and warnings
    /// such as a service that has run for more than 7 days.
    pub async fn debug_service_health_detailed(&self) -> Result<DebugHealthDetailed> {
        let (status, body) = self
            .execute_debug(&wire::debug_health_detailed_request())
            .await?;
        serde_json::from_value(wire::parse_debug(status, body)?).map_err(Into::into)
    }

    /// Every debug connection the debug service is tracking, across all
    /// debug nets on the box.
    pub async fn debug_service_status(&self) -> Result<DebugServiceStatus> {
        let (status, body) = self
            .execute_debug(&wire::debug_service_status_request())
            .await?;
        serde_json::from_value(wire::parse_debug(status, body)?).map_err(Into::into)
    }

    /// The UART sessions currently holding a net (`GET /uart/sessions`,
    /// box >= 0.46.0), with liveness detail to tell a live session from one
    /// that should be gone. Read-only.
    pub async fn uart_sessions(&self) -> Result<Vec<UartSession>> {
        self.execute(&wire::uart_sessions())
            .await
            .and_then(|(status, body)| wire::parse_uart_sessions(status, body))
            .map_err(|e| wire::map_route_missing(e, wire::uart_sessions_unsupported))
    }

    /// Force-release the UART session holding `name`
    /// (`DELETE /uart/sessions/<name>`, box >= 0.46.0) and return the
    /// released session ids. The holder loses the port at once, so use this
    /// for a session that should be gone, such as one left by a crashed
    /// test. Fails with [`Error::Box`] status 404 when no session holds the
    /// net.
    pub async fn release_uart_session(&self, name: &str) -> Result<Vec<String>> {
        self.execute(&wire::release_uart_session(name))
            .await
            .and_then(|(status, body)| wire::parse_release_uart_session(status, body))
            .map_err(|e| wire::map_route_missing(e, wire::uart_sessions_unsupported))
    }

    /// Read the safety limits configured on a saved net, via `/nets/list`.
    /// `Ok(None)` means the net exists and is unrestricted; a missing net is
    /// an [`Error::Box`] with status 404.
    pub async fn safety_limits(&self, name: &str) -> Result<Option<SafetyLimits>> {
        let nets = self.nets().await?;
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
    pub fn supply(&self, name: impl Into<String>) -> AsyncSupply<'_> {
        AsyncSupply {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a battery-simulator net.
    pub fn battery(&self, name: impl Into<String>) -> AsyncBattery<'_> {
        AsyncBattery {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for an electronic-load net.
    pub fn eload(&self, name: impl Into<String>) -> AsyncEload<'_> {
        AsyncEload {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a solar-simulator net (EA PSB photovoltaic mode).
    pub fn solar(&self, name: impl Into<String>) -> AsyncSolar<'_> {
        AsyncSolar {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a GPIO net.
    pub fn gpio(&self, name: impl Into<String>) -> AsyncGpio<'_> {
        AsyncGpio {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for an ADC net.
    pub fn adc(&self, name: impl Into<String>) -> AsyncAdc<'_> {
        AsyncAdc {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a DAC net.
    pub fn dac(&self, name: impl Into<String>) -> AsyncDac<'_> {
        AsyncDac {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a thermocouple net.
    pub fn thermocouple(&self, name: impl Into<String>) -> AsyncThermocouple<'_> {
        AsyncThermocouple {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a Bluetooth LE sniffer net (box >= 0.65.0). See
    /// [`crate::nets::ble_sniffer`].
    pub fn ble_sniffer(&self, name: impl Into<String>) -> AsyncBleSniffer<'_> {
        AsyncBleSniffer {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for an audio (microphone) net (box >= 0.69.0). See
    /// [`crate::nets::audio`].
    pub fn audio(&self, name: impl Into<String>) -> AsyncAudio<'_> {
        AsyncAudio {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a bench multimeter (DMM) net (box >= 0.62.0).
    pub fn dmm(&self, name: impl Into<String>) -> AsyncDmm<'_> {
        AsyncDmm {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a watt-meter net.
    pub fn watt_meter(&self, name: impl Into<String>) -> AsyncWattMeter<'_> {
        AsyncWattMeter {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for an energy-analyzer net.
    pub fn energy_analyzer(&self, name: impl Into<String>) -> AsyncEnergyAnalyzer<'_> {
        AsyncEnergyAnalyzer {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for an SPI bus net.
    pub fn spi(&self, name: impl Into<String>) -> AsyncSpi<'_> {
        AsyncSpi {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for an I2C bus net.
    pub fn i2c(&self, name: impl Into<String>) -> AsyncI2c<'_> {
        AsyncI2c {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a USB hub port net.
    pub fn usb(&self, name: impl Into<String>) -> AsyncUsbPort<'_> {
        AsyncUsbPort {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a robot-arm net (Rotrics Dexarm).
    pub fn arm(&self, name: impl Into<String>) -> AsyncArm<'_> {
        AsyncArm {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a webcam net (MJPEG streaming).
    pub fn webcam(&self, name: impl Into<String>) -> AsyncWebcam<'_> {
        AsyncWebcam {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a net driven by a custom driver installed on the box
    /// (box >= 0.59.0). See [`crate::nets::custom`].
    pub fn custom(&self, name: impl Into<String>) -> AsyncCustomNet<'_> {
        AsyncCustomNet {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a router net (MikroTik RouterOS).
    pub fn router(&self, name: impl Into<String>) -> AsyncRouter<'_> {
        AsyncRouter {
            client: self,
            name: name.into(),
        }
    }

    /// Box setup and management: saved nets, metadata, instruments and the
    /// bench manifest (feature `admin`). See [`crate::admin`].
    #[cfg(feature = "admin")]
    pub fn admin(&self) -> crate::admin::AsyncAdmin<'_> {
        crate::admin::AsyncAdmin { client: self }
    }

    /// Handle for the box's BLE adapter (box-level, not a saved net).
    pub fn ble(&self) -> AsyncBle<'_> {
        AsyncBle { client: self }
    }

    /// Handle for the box's WiFi interface (box-level, not a saved net).
    pub fn wifi(&self) -> AsyncWifi<'_> {
        AsyncWifi { client: self }
    }

    /// Handle for BluFi (ESP32 WiFi provisioning over BLE; box-level).
    pub fn blufi(&self) -> AsyncBlufi<'_> {
        AsyncBlufi { client: self }
    }

    /// Handle for box-side DFU via dfu-util (box-level, not a saved net).
    pub fn dfu(&self) -> AsyncDfu<'_> {
        AsyncDfu { client: self }
    }

    /// Open a streaming UART session on a UART net (feature `uart`); the
    /// async twin of [`crate::LagerBox::uart`]. Only one session per net or
    /// serial device (box-enforced): a second opener gets
    /// [`Error::UartInUse`] naming the holder, which
    /// [`AsyncLagerBox::release_uart_session`] can free.
    #[cfg(feature = "uart")]
    pub async fn uart(&self, name: impl Into<String>) -> Result<crate::nets::uart::AsyncUart> {
        self.uart_with(name, &crate::nets::uart::UartConfig::default())
            .await
    }

    /// Like [`AsyncLagerBox::uart`], with serial settings for this session
    /// only. Fields left `None` keep the net's saved settings, and the saved
    /// net is never changed.
    #[cfg(feature = "uart")]
    pub async fn uart_with(
        &self,
        name: impl Into<String>,
        config: &crate::nets::uart::UartConfig,
    ) -> Result<crate::nets::uart::AsyncUart> {
        crate::nets::uart::AsyncUart::open(
            self.base.clone(),
            name.into(),
            *config,
            self.current_token().await,
        )
        .await
    }

    /// Handle for a debug-probe net (flash/erase/reset/read_memory).
    /// Talks to the box debug service on port 8765.
    pub fn debug(&self, name: impl Into<String>) -> AsyncDebugNet<'_> {
        AsyncDebugNet {
            client: self,
            name: name.into(),
            record: Default::default(),
        }
    }

    /// Handle for an oscilloscope net, the instrument or one of its
    /// channels (box >= 0.55.0). See [`crate::nets::scope`].
    pub fn scope(&self, name: impl Into<String>) -> AsyncScope<'_> {
        AsyncScope {
            client: self,
            name: name.into(),
        }
    }

    /// Handle for a YubiHSM 2 net (box >= 0.59.0). See [`crate::nets::hsm`].
    pub fn hsm(&self, name: impl Into<String>) -> AsyncHsm<'_> {
        AsyncHsm {
            client: self,
            name: name.into(),
        }
    }
}

/// TCP connect with a timeout (tokio tries every resolved address).
async fn connect_tcp(host: &str, port: u16, timeout: Duration) -> Result<tokio::net::TcpStream> {
    let context = format!("{host}:{port}");
    match tokio::time::timeout(timeout, tokio::net::TcpStream::connect((host, port))).await {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(e)) => Err(crate::tunnel::io_error(&context, e)),
        Err(_) => Err(Error::Timeout(format!("{context}: connect timed out"))),
    }
}

/// A transport failure as a timeout or a connection error.
fn transport_error(e: reqwest::Error) -> Error {
    if e.is_timeout() {
        Error::Timeout(e.to_string())
    } else {
        Error::Connection(e.to_string())
    }
}

/// The auth-server URL a gateway denial (401/403/503 with the discovery
/// header) carries, or `None`.
fn gateway_denial(resp: &reqwest::Response) -> Option<String> {
    if auth::is_denial(resp.status().as_u16()) {
        resp.headers()
            .get(auth::DISCOVERY_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    } else {
        None
    }
}
