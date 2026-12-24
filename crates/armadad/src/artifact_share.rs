//! Read-only artifact sharing over Tailscale Serve: static sanitized HTML rendering from
//! `rune-markdown` + inline static SVG Mermaid diagrams via `rune-mermaid`, served from a
//! loopback HTTP listener backed by an immutable `Arc<RwLock<HashMap<token, html>>>` cache,
//! with a serialized, timeout-guarded Tailscale Serve worker.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use armada_proto::{ArtifactSnapshot, ArtifactStorage, CommentAnchor, CommentAuthor};
use rune_markdown::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use rune_mermaid::DiagramStyle;
use serde_json::Value;

use crate::Inbox;

/// Default loopback port for serving shared read-only artifact HTML to Tailscale Serve.
pub(crate) const DEFAULT_SHARE_PORT: u16 = 7743;
/// Tailscale Serve mount path.
pub(crate) const SHARE_PATH_PREFIX: &str = "/a";
/// Strict Content-Security-Policy: zero JS, inline CSS only, inline data images only.
const SHARE_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; img-src data:;";
/// Hard byte cap on an entire HTTP request header block (prevents unbounded allocations).
const MAX_HTTP_REQ_BYTES: u64 = 8 * 1024;
/// Maximum simultaneous loopback HTTP connections handled by the share server.
const MAX_CONCURRENT_CONNS: usize = 32;
/// Maximum total wall-clock time for reading an HTTP request and writing its response.
const HTTP_DEADLINE: Duration = Duration::from_secs(5);
/// Hard timeout for each `tailscale` CLI invocation so interactive prompts never hang shutdown.
const TAILSCALE_TIMEOUT: Duration = Duration::from_secs(15);
/// Standard macOS Tailscale app bundle CLI fallback when `tailscale` is not on `PATH`.
const MACOS_TAILSCALE_APP_BIN: &str = "/Applications/Tailscale.app/Contents/MacOS/Tailscale";

/// Runs Tailscale Serve CLI operations one at a time on a dedicated worker thread, coalescing
/// rapid enable/disable toggles to the latest numbered request `(seq, enable)`.
pub(crate) struct TailscaleWorker {
    tx: Option<mpsc::Sender<(u64, bool)>>,
    join: Option<JoinHandle<()>>,
}

impl TailscaleWorker {
    pub(crate) fn spawn(port: u16, inbox: nanocode_sync::mpsc::UnboundedSender<Inbox>) -> Self {
        let (tx, rx) = mpsc::channel::<(u64, bool)>();
        let join = std::thread::Builder::new()
            .name("armada-tailscale-serve".into())
            .spawn(move || {
                while let Ok(mut next) = rx.recv() {
                    // Coalesce burst toggles to the latest requested state.
                    while let Ok(newer) = rx.try_recv() {
                        next = newer;
                    }
                    let (seq, enable) = next;
                    if enable {
                        let result = enable_tailscale_serve(port);
                        let _ = inbox.send(Inbox::TailscaleShareReady { seq, result });
                    } else {
                        disable_tailscale_serve(port);
                    }
                }
            })
            .ok();
        Self { tx: Some(tx), join }
    }

    pub(crate) fn request(&self, seq: u64, enable: bool) {
        if let Some(tx) = &self.tx {
            let _ = tx.send((seq, enable));
        }
    }

    /// Closes the command channel and waits for any in-flight or queued disable to finish.
    pub(crate) fn shut_down(&mut self) {
        self.tx.take();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// Holds the immutable shared-HTML cache (read directly by the HTTP server thread without
/// touching `DaemonState`) and tracks Tailscale Serve configuration.
pub(crate) struct ShareHub {
    port: u16,
    cache: Arc<RwLock<HashMap<String, String>>>,
    listener_started: bool,
    dns_name: Option<String>,
    serve_active: bool,
    last_error: Option<String>,
    seq: u64,
    worker: Option<TailscaleWorker>,
}

impl ShareHub {
    pub(crate) fn new(
        allow_tailscale: bool,
        inbox: nanocode_sync::mpsc::UnboundedSender<Inbox>,
    ) -> Self {
        let port = std::env::var("ARMADA_SHARE_PORT")
            .ok()
            .and_then(|s| s.parse::<u16>().ok())
            .filter(|&p| p > 0)
            .unwrap_or(DEFAULT_SHARE_PORT);
        let worker = allow_tailscale.then(|| TailscaleWorker::spawn(port, inbox));
        Self {
            port,
            cache: Arc::new(RwLock::new(HashMap::new())),
            listener_started: false,
            dns_name: None,
            serve_active: false,
            last_error: None,
            seq: 0,
            worker,
        }
    }

    pub(crate) const fn serve_active(&self) -> bool {
        self.serve_active
    }

    pub(crate) const fn tailscale_enabled(&self) -> bool {
        self.worker.is_some()
    }

    pub(crate) fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub(crate) fn set_error(&mut self, err: Option<String>) {
        self.last_error = err;
    }

    /// Applies an enable result if `seq` matches the latest request (ignoring outdated results).
    pub(crate) fn apply_ready(&mut self, seq: u64, result: Result<String, String>) -> bool {
        if seq != self.seq || self.active_count() == 0 {
            return false;
        }
        match result {
            Ok(dns_name) => {
                self.dns_name = Some(dns_name);
                self.serve_active = true;
                self.last_error = None;
            }
            Err(err) => {
                self.serve_active = false;
                self.last_error = Some(err);
            }
        }
        true
    }

    pub(crate) fn request_enable(&mut self) {
        self.seq = self.seq.wrapping_add(1);
        self.last_error = None;
        if let Some(worker) = &self.worker {
            worker.request(self.seq, true);
        }
    }

    pub(crate) fn request_disable(&mut self) {
        self.seq = self.seq.wrapping_add(1);
        self.serve_active = false;
        self.last_error = None;
        if let Some(worker) = &self.worker {
            worker.request(self.seq, false);
        }
    }

    pub(crate) fn shut_down(&mut self) {
        if let Some(worker) = &mut self.worker {
            worker.shut_down();
        }
    }

    /// Confirmed tailnet URL for `token`. Returns `None` until Tailscale Serve has confirmed the
    /// route and MagicDNS hostname (never falls back to an unreachable `127.0.0.1` URL).
    pub(crate) fn url_for(&self, token: &str) -> Option<String> {
        let dns = self.dns_name.as_deref().filter(|_| self.serve_active)?;
        Some(format!("https://{dns}{SHARE_PATH_PREFIX}/{token}"))
    }

    /// Updates or inserts the rendered HTML for `token` in the shared cache.
    pub(crate) fn put(&self, token: &str, snapshot: &ArtifactSnapshot, include_comments: bool) {
        let html = render_html(snapshot, include_comments);
        if let Ok(mut map) = self.cache.write() {
            map.insert(token.to_owned(), html);
        }
    }

    /// Immediately revokes `token` so subsequent HTTP requests return `404`.
    pub(crate) fn remove(&self, token: &str) {
        if let Ok(mut map) = self.cache.write() {
            map.remove(token);
        }
    }

    pub(crate) fn active_count(&self) -> usize {
        self.cache.read().map_or(0, |m| m.len())
    }

    /// Starts the loopback HTTP listener once on first share. Fails explicitly if the port is
    /// already occupied so we never expose another process's server via Tailscale Serve.
    pub(crate) fn ensure_listener(&mut self) -> Result<(), String> {
        if self.listener_started {
            return Ok(());
        }
        let addr = format!("127.0.0.1:{}", self.port);
        let listener = TcpListener::bind(&addr).map_err(|err| {
            format!(
                "Could not bind artifact share server on {addr} (is another process using port \
                 {}? Set ARMADA_SHARE_PORT to choose another port): {err}",
                self.port
            )
        })?;
        let cache = Arc::clone(&self.cache);
        let active_conns = Arc::new(AtomicUsize::new(0));
        std::thread::Builder::new()
            .name("armada-share-http".into())
            .spawn(move || {
                for stream in listener.incoming().flatten() {
                    if active_conns.fetch_add(1, Ordering::AcqRel) >= MAX_CONCURRENT_CONNS {
                        active_conns.fetch_sub(1, Ordering::AcqRel);
                        drop(stream);
                        continue;
                    }
                    let cache = Arc::clone(&cache);
                    let conns = Arc::clone(&active_conns);
                    let _ = std::thread::spawn(move || {
                        serve_connection(stream, &cache);
                        conns.fetch_sub(1, Ordering::AcqRel);
                    });
                }
            })
            .map_err(|err| format!("Could not spawn artifact share HTTP thread: {err}"))?;
        self.listener_started = true;
        Ok(())
    }
}

/// Wraps a `TcpStream` with a single overall deadline so slow-drip clients cannot extend
/// a connection indefinitely across multiple reads.
struct DeadlineReader<'a> {
    stream: &'a TcpStream,
    deadline: Instant,
}

impl Read for DeadlineReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let Some(remaining) = self.deadline.checked_duration_since(Instant::now()) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "request deadline exceeded",
            ));
        };
        let _ = self.stream.set_read_timeout(Some(remaining));
        (&*self.stream).read(buf)
    }
}

/// Handles one HTTP/1.1 connection on the loopback share server within strict byte and wall-clock caps.
fn serve_connection(mut stream: TcpStream, cache: &RwLock<HashMap<String, String>>) {
    let deadline = Instant::now() + HTTP_DEADLINE;
    let response = {
        let limited = DeadlineReader {
            stream: &stream,
            deadline,
        }
        .take(MAX_HTTP_REQ_BYTES);
        let mut reader = BufReader::new(limited);
        handle_http_request(&mut reader, cache)
    };
    if let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        let _ = stream.set_write_timeout(Some(remaining));
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    }
}

/// Reads an HTTP/1.1 request line + headers up to the blank line within [`MAX_HTTP_REQ_BYTES`],
/// preventing unbounded memory growth and ensuring unread headers don't cause TCP RST truncation.
fn handle_http_request<R: BufRead>(
    reader: &mut R,
    cache: &RwLock<HashMap<String, String>>,
) -> String {
    let mut request_line = String::new();
    match reader.read_line(&mut request_line) {
        Ok(0) => return http_error(400, "Bad Request", "Empty request"),
        Err(_) => return http_error(400, "Bad Request", "Could not read request"),
        Ok(_) => {}
    }
    if !request_line.ends_with('\n') {
        return http_error(
            431,
            "Request Header Fields Too Large",
            "Request line exceeds limit",
        );
    }
    // Drain header lines up to the terminating blank line so the client receives the full body.
    let mut header_line = String::new();
    loop {
        header_line.clear();
        match reader.read_line(&mut header_line) {
            Ok(0) => {
                // Hit EOF (either client closed or the 8 KiB take() cap was reached before \r\n).
                return http_error(
                    431,
                    "Request Header Fields Too Large",
                    "Request headers exceed limit or were truncated",
                );
            }
            Err(_) => return http_error(400, "Bad Request", "Malformed headers"),
            Ok(_) => {
                if header_line == "\r\n" || header_line == "\n" {
                    break;
                }
            }
        }
    }
    handle_http_request_line(&request_line, cache)
}

/// Builds an HTTP/1.1 response for a single request line (`GET /a/<token>` or `GET /<token>`).
fn handle_http_request_line(
    request_line: &str,
    cache: &RwLock<HashMap<String, String>>,
) -> String {
    let mut parts = request_line.split_whitespace();
    let Some(method) = parts.next() else {
        return http_error(400, "Bad Request", "Malformed request");
    };
    let Some(raw_target) = parts.next() else {
        return http_error(400, "Bad Request", "Malformed request");
    };
    if method != "GET" && method != "HEAD" {
        return http_error(405, "Method Not Allowed", "Only GET is allowed");
    }
    let path = raw_target.split('?').next().unwrap_or(raw_target);
    let token = path
        .strip_prefix("/a/")
        .or_else(|| path.strip_prefix('/'))
        .unwrap_or_default()
        .trim_end_matches('/');
    if !is_share_token(token) {
        return http_error(404, "Not Found", "Artifact share not found");
    }
    let html = cache.read().ok().and_then(|map| map.get(token).cloned());
    match html {
        Some(body) => {
            let len = body.len();
            let head = format!(
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: text/html; charset=utf-8\r\n\
                 Content-Length: {len}\r\n\
                 Content-Security-Policy: {SHARE_CSP}\r\n\
                 X-Content-Type-Options: nosniff\r\n\
                 Referrer-Policy: no-referrer\r\n\
                 Cache-Control: no-store\r\n\
                 Connection: close\r\n\r\n"
            );
            if method == "HEAD" {
                head
            } else {
                format!("{head}{body}")
            }
        }
        None => http_error(404, "Not Found", "Artifact share not found or revoked"),
    }
}

fn http_error(status: u16, reason: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Content-Security-Policy: default-src 'none'\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n\
         {body}",
        body.len()
    )
}

fn is_share_token(token: &str) -> bool {
    (8..=128).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Locates the `tailscale` binary: `$ARMADA_TAILSCALE_BIN`, `PATH`, or the macOS Tailscale app.
pub(crate) fn tailscale_bin() -> Result<PathBuf, String> {
    if let Ok(explicit) = std::env::var("ARMADA_TAILSCALE_BIN")
        && !explicit.trim().is_empty()
    {
        return Ok(PathBuf::from(explicit));
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let cand = dir.join("tailscale");
            if cand.is_file() {
                return Ok(cand);
            }
        }
    }
    let macos = Path::new(MACOS_TAILSCALE_APP_BIN);
    if macos.is_file() {
        return Ok(macos.to_path_buf());
    }
    Err(format!(
        "Tailscale CLI not found on PATH or at {MACOS_TAILSCALE_APP_BIN}. Install Tailscale to \
         share artifacts on your tailnet."
    ))
}

/// Runs a `tailscale` subprocess with a hard [`TAILSCALE_TIMEOUT`], reading stdout and stderr
/// concurrently on background threads so large outputs (e.g. big tailnets) never deadlock the pipe,
/// and setting `TAILSCALE_BE_CLI=1` so the macOS Tailscale app binary runs in CLI mode.
fn run_tailscale(bin: &Path, args: &[&str]) -> Result<(bool, String, String), String> {
    let mut child = Command::new(bin)
        .args(args)
        .env("TAILSCALE_BE_CLI", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("Could not start `{} {}`: {err}", bin.display(), args.join(" ")))?;
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = stdout_pipe.take() {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = stderr_pipe.take() {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + TAILSCALE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_reader.join();
                let _ = err_reader.join();
                return Err(format!(
                    "`tailscale {}` timed out after {}s (Serve may need to be enabled for your \
                     tailnet in the Tailscale admin console)",
                    args.join(" "),
                    TAILSCALE_TIMEOUT.as_secs()
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_reader.join();
                let _ = err_reader.join();
                return Err(format!("Waiting on tailscale: {err}"));
            }
        }
    };
    let stdout = String::from_utf8_lossy(&out_reader.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&err_reader.join().unwrap_or_default()).into_owned();
    Ok((status.success(), stdout, stderr))
}

fn format_cli_detail(stdout: &str, stderr: &str) -> String {
    let out = stdout.trim();
    let err = stderr.trim();
    match (out.is_empty(), err.is_empty()) {
        (true, true) => "command exited with an error".into(),
        (false, true) => out.to_owned(),
        (true, false) => err.to_owned(),
        (false, false) => format!("{err} ({out})"),
    }
}

/// Inspects `tailscale serve status --json` and returns `Ok(has_our_route)`:
/// - Fails on unreadable/malformed non-empty JSON (never treats parse errors as "no conflict").
/// - When `reject_funnel` is true, refuses if Funnel (`AllowFunnel`) is enabled on `:443`.
/// - Refuses if `/a` on `:443` is mapped to any handler other than our exact `expected_target`.
pub(crate) fn inspect_serve_route(
    status_json: &str,
    expected_target: &str,
    reject_funnel: bool,
) -> Result<bool, String> {
    let trimmed = status_json.trim();
    if trimmed.is_empty() || trimmed == "{}" || trimmed == "null" {
        return Ok(false);
    }
    let val: Value = serde_json::from_str(trimmed).map_err(|err| {
        format!(
            "Could not parse `tailscale serve status --json` ({err}); refusing to modify \
             Tailscale Serve configuration"
        )
    })?;
    if reject_funnel
        && let Some(funnel) = val.get("AllowFunnel").and_then(Value::as_object)
    {
        for (host_port, enabled) in funnel {
            if enabled.as_bool() == Some(true) && host_port.ends_with(":443") {
                return Err(format!(
                    "Tailscale Funnel is enabled on `{host_port}`. Armada won't expose private \
                     artifacts publicly or modify Funnel settings."
                ));
            }
        }
    }
    let mut found_ours = false;
    if let Some(web) = val.get("Web").and_then(Value::as_object) {
        for (host_port, host_cfg) in web {
            if !host_port.ends_with(":443") {
                continue;
            }
            let Some(handlers) = host_cfg.get("Handlers").and_then(Value::as_object) else {
                continue;
            };
            let Some(existing) = handlers.get(SHARE_PATH_PREFIX) else {
                continue;
            };
            let Some(obj) = existing.as_object() else {
                return Err(format!(
                    "Tailscale Serve path `{SHARE_PATH_PREFIX}` on `{host_port}` has an \
                     unrecognized handler; Armada won't overwrite it."
                ));
            };
            let proxy = obj.get("Proxy").and_then(Value::as_str);
            let only_our_proxy = obj.len() == 1
                && proxy.is_some_and(|p| {
                    p.trim_end_matches('/') == expected_target.trim_end_matches('/')
                });
            if !only_our_proxy {
                return Err(format!(
                    "Tailscale Serve path `{SHARE_PATH_PREFIX}` on `{host_port}` is already \
                     configured ({existing}). Armada won't overwrite it; clear it first or run: \
                     tailscale serve --bg --set-path {SHARE_PATH_PREFIX} {expected_target}"
                ));
            }
            found_ours = true;
        }
    }
    Ok(found_ours)
}

#[cfg(test)]
pub(crate) fn parse_serve_safety(status_json: &str, expected_target: &str) -> Result<(), String> {
    inspect_serve_route(status_json, expected_target, true).map(|_| ())
}

/// Extracts a verified online MagicDNS hostname from `tailscale status --json`, rejecting
/// logged-out or stopped Tailscale states.
pub(crate) fn parse_online_dns_name(status_json: &str) -> Result<String, String> {
    let val: Value = serde_json::from_str(status_json)
        .map_err(|err| format!("Could not parse `tailscale status --json`: {err}"))?;
    let backend = val
        .get("BackendState")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if backend != "Running" {
        return Err(format!(
            "Tailscale is not connected (state: {}). Sign in and connect to your tailnet first.",
            if backend.is_empty() { "unknown" } else { backend }
        ));
    }
    let dns = val
        .pointer("/Self/DNSName")
        .and_then(Value::as_str)
        .map(|s| s.trim().trim_end_matches('.'))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "Tailscale MagicDNS hostname is unavailable (`Self.DNSName` is empty). Enable \
             MagicDNS on your tailnet to share artifacts."
                .to_owned()
        })?;
    Ok(dns.to_owned())
}

/// Configures Tailscale Serve for `/a -> http://127.0.0.1:<port>/a` (restoring the `/a` prefix
/// stripped by Serve), verifies the route actually appeared in `serve status`, and returns the
/// node's confirmed MagicDNS hostname.
pub(crate) fn enable_tailscale_serve(port: u16) -> Result<String, String> {
    let bin = tailscale_bin()?;
    let target = format!("http://127.0.0.1:{port}{SHARE_PATH_PREFIX}");

    let (ok, stdout, stderr) = run_tailscale(&bin, &["status", "--json", "--peers=false"])?;
    if !ok {
        return Err(format!(
            "Tailscale is not ready: {}",
            format_cli_detail(&stdout, &stderr)
        ));
    }
    let dns_name = parse_online_dns_name(&stdout)?;

    let (serve_ok, serve_out, serve_err) = run_tailscale(&bin, &["serve", "status", "--json"])?;
    if !serve_ok {
        return Err(format!(
            "Could not inspect Tailscale Serve status: {}",
            format_cli_detail(&serve_out, &serve_err)
        ));
    }
    inspect_serve_route(&serve_out, &target, true)?;

    let (en_ok, en_out, en_err) = run_tailscale(
        &bin,
        &["serve", "--bg", "--set-path", SHARE_PATH_PREFIX, &target],
    )?;
    if !en_ok {
        return Err(format!(
            "Could not enable Tailscale Serve on `{SHARE_PATH_PREFIX}`: {}",
            format_cli_detail(&en_out, &en_err)
        ));
    }

    // Confirm the route is actually registered (Tailscale may exit 0 while printing an
    // admin-console URL to enable Serve on the tailnet).
    let (verify_ok, verify_out, verify_err) = run_tailscale(&bin, &["serve", "status", "--json"])?;
    if !verify_ok {
        return Err(format!(
            "Could not verify Tailscale Serve route: {}",
            format_cli_detail(&verify_out, &verify_err)
        ));
    }
    let active = inspect_serve_route(&verify_out, &target, true)?;
    if !active {
        let detail = format_cli_detail(&en_out, &en_err);
        return Err(format!(
            "Tailscale Serve did not activate `{SHARE_PATH_PREFIX}`: {detail}"
        ));
    }
    Ok(dns_name)
}

/// Tears down Armada's `/a` Tailscale Serve handler once no shared artifacts remain, checking
/// ownership only (even if Funnel is enabled, Armada should still remove its own route).
pub(crate) fn disable_tailscale_serve(port: u16) {
    let Ok(bin) = tailscale_bin() else {
        return;
    };
    let target = format!("http://127.0.0.1:{port}{SHARE_PATH_PREFIX}");
    let Ok((ok, stdout, _)) = run_tailscale(&bin, &["serve", "status", "--json"]) else {
        return;
    };
    if !ok || !matches!(inspect_serve_route(&stdout, &target, false), Ok(true)) {
        return;
    }
    let _ = run_tailscale(&bin, &["serve", "--set-path", SHARE_PATH_PREFIX, "off"]);
}

/// Renders an artifact snapshot into a self-contained, zero-JS, sanitized HTML document with
/// static inline SVG Mermaid diagrams.
pub(crate) fn render_html(snapshot: &ArtifactSnapshot, include_comments: bool) -> String {
    let title = escape_html(&snapshot.summary.title);
    let storage = match &snapshot.summary.storage {
        ArtifactStorage::Global => "Global artifact".to_owned(),
        ArtifactStorage::Repo { path } => escape_html(path),
    };
    let tasks = (snapshot.summary.tasks.total > 0).then(|| {
        format!(
            "{}/{} tasks",
            snapshot.summary.tasks.done, snapshot.summary.tasks.total
        )
    });
    let body_html = render_markdown_body(&snapshot.content);
    let comments_html = if include_comments {
        render_comments_section(snapshot)
    } else {
        String::new()
    };

    let mut meta = format!(
        "<span>{storage}</span><span>rev {}</span>",
        snapshot.summary.revision
    );
    if let Some(t) = tasks {
        let _ = write!(meta, "<span>{t}</span>");
    }

    format!(
        "<!doctype html>\n\
<html lang=\"en\">\n\
<head>\n\
<meta charset=\"utf-8\">\n\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
<title>{title} — Armada</title>\n\
<style>\n\
:root {{ --bg:#fcfbf6; --shell:#f4f3ee; --card:#f0efeb; --border:#e1e1dc; --ink:#0a0d12; --muted:#4f5057; --faint:#838386; --accent:#c15f3c; }}\n\
@media (prefers-color-scheme: dark) {{ :root {{ --bg:#191916; --shell:#11110f; --card:#24241f; --border:#2a2a25; --ink:#f3f2ec; --muted:#aaa9a2; --faint:#7f7f79; --accent:#e08a68; }} }}\n\
* {{ box-sizing:border-box; }}\n\
body {{ margin:0; padding:32px 20px 64px; background:var(--bg); color:var(--ink); font:15px/1.6 -apple-system,BlinkMacSystemFont,'Segoe UI',Inter,sans-serif; }}\n\
main {{ max-width:760px; margin:0 auto; }}\n\
header {{ border-bottom:1px solid var(--border); padding-bottom:14px; margin-bottom:24px; }}\n\
header h1 {{ margin:0 0 6px; font-size:26px; line-height:1.25; }}\n\
.meta {{ display:flex; flex-wrap:wrap; gap:12px; font-size:12px; color:var(--faint); }}\n\
article h1,article h2,article h3,article h4 {{ line-height:1.3; margin-top:1.5em; }}\n\
article a {{ color:var(--ink); font-weight:600; text-decoration:underline; text-decoration-color:var(--accent); text-underline-offset:3px; }}\n\
article code {{ font-family:ui-monospace,SFMono-Regular,Menlo,monospace; font-size:0.9em; background:var(--card); padding:1px 5px; border-radius:4px; }}\n\
article pre {{ background:var(--card); border:1px solid var(--border); border-radius:8px; padding:14px; overflow-x:auto; }}\n\
article pre code {{ background:none; padding:0; }}\n\
article blockquote {{ margin:14px 0; padding:2px 14px; border-left:3px solid var(--border); color:var(--muted); }}\n\
article table {{ border-collapse:collapse; width:100%; margin:16px 0; }}\n\
article th,article td {{ border:1px solid var(--border); padding:8px 10px; text-align:left; }}\n\
article th {{ background:var(--card); }}\n\
.task-item {{ list-style:none; margin-left:-1.3em; }}\n\
.task-box {{ display:inline-block; width:14px; height:14px; line-height:12px; text-align:center; border:1px solid var(--muted); border-radius:3px; margin-right:7px; font-size:11px; vertical-align:middle; }}\n\
.task-box.done {{ background:var(--ink); color:var(--bg); border-color:var(--ink); }}\n\
.task-box.active {{ border-color:var(--accent); color:var(--accent); }}\n\
.diagram {{ margin:18px 0; overflow-x:auto; }}\n\
.diagram svg {{ max-width:100%; height:auto; display:block; }}\n\
.comments {{ margin-top:40px; padding-top:20px; border-top:1px solid var(--border); }}\n\
.comments h2 {{ font-size:16px; margin:0 0 12px; }}\n\
.comment-card {{ background:var(--card); border:1px solid var(--border); border-radius:8px; padding:12px 14px; margin-bottom:10px; }}\n\
.comment-quote {{ font-size:12px; color:var(--muted); border-left:2px solid var(--accent); padding-left:8px; margin-bottom:8px; }}\n\
.comment-msg {{ margin-top:6px; }}\n\
.comment-author {{ font-size:11px; font-weight:600; color:var(--faint); text-transform:uppercase; letter-spacing:0.04em; }}\n\
</style>\n\
</head>\n\
<body>\n\
<main>\n\
<header><h1>{title}</h1><div class=\"meta\">{meta}</div></header>\n\
<article>{body_html}</article>\n\
{comments_html}\n\
</main>\n\
</body>\n\
</html>\n"
    )
}

fn render_markdown_body(src: &str) -> String {
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut out = String::with_capacity(src.len() + 256);
    let mut in_mermaid = false;
    let mut mermaid_buf = String::new();
    let mut link_open_stack: Vec<bool> = Vec::new();
    // Buffers image alt text (safe `data:image/*` src if allowed, accumulated plain alt text)
    // so nested links/tags inside image alt text can never break out of the `alt="..."` attribute.
    let mut image_alt: Option<(Option<String>, String)> = None;
    let mut in_table_head = false;
    // `(buf, had_paragraph)` handles both tight lists (`<li>...`) and loose lists (`<li><p>...`)
    // where `[~] ` may be split across multiple `Event::Text` tokens.
    let mut pending_li: Option<(String, bool)> = None;

    for event in Parser::new_ext(src, opts) {
        if in_mermaid {
            match event {
                Event::Text(t) | Event::Code(t) => mermaid_buf.push_str(&t),
                Event::End(TagEnd::CodeBlock) => {
                    in_mermaid = false;
                    let diagram = std::mem::take(&mut mermaid_buf);
                    if let Some(svg) =
                        rune_mermaid::render_svg(&diagram, &DiagramStyle::neutral(false))
                    {
                        let _ = write!(out, "<div class=\"diagram\">{svg}</div>");
                    } else {
                        let _ = write!(
                            out,
                            "<pre><code class=\"language-mermaid\">{}</code></pre>",
                            escape_html(&diagram)
                        );
                    }
                }
                _ => {}
            }
            continue;
        }

        if let Some((ref safe_src, ref mut alt_buf)) = image_alt {
            match event {
                Event::Text(t) | Event::Code(t) => alt_buf.push_str(&t),
                Event::SoftBreak | Event::HardBreak => alt_buf.push(' '),
                Event::End(TagEnd::Image) => {
                    let alt = escape_html(alt_buf);
                    if let Some(src_url) = safe_src {
                        let _ = write!(
                            out,
                            "<img src=\"{}\" alt=\"{alt}\">",
                            escape_html(src_url)
                        );
                    } else {
                        out.push_str(&alt);
                    }
                    image_alt = None;
                }
                _ => {}
            }
            continue;
        }

        // Handle GFM task markers and Rune's `[~] ` in-progress task items (including loose lists
        // where `Start(Tag::Paragraph)` precedes the first text token).
        if let Some((mut buf, had_p)) = pending_li.take() {
            match &event {
                Event::Start(Tag::Paragraph) if buf.is_empty() && !had_p => {
                    pending_li = Some((buf, true));
                    continue;
                }
                Event::TaskListMarker(checked) if buf.is_empty() => {
                    let (cls, mark) = if *checked {
                        ("task-box done", "&#10003;")
                    } else {
                        ("task-box", "&nbsp;")
                    };
                    let p = if had_p { "<p>" } else { "" };
                    let _ = write!(
                        out,
                        "<li class=\"task-item\">{p}<span class=\"{cls}\">{mark}</span>"
                    );
                    continue;
                }
                Event::Text(t) => {
                    buf.push_str(t);
                    if let Some(rest) = buf.strip_prefix("[~] ") {
                        let p = if had_p { "<p>" } else { "" };
                        let _ = write!(
                            out,
                            "<li class=\"task-item\">{p}<span class=\"task-box active\">&#9679;</span>"
                        );
                        out.push_str(&escape_html(rest));
                        continue;
                    }
                    if "[~] ".starts_with(&buf) {
                        pending_li = Some((buf, had_p));
                        continue;
                    }
                    out.push_str(if had_p { "<li><p>" } else { "<li>" });
                    out.push_str(&escape_html(&buf));
                    continue;
                }
                _ => {
                    out.push_str(if had_p { "<li><p>" } else { "<li>" });
                    if !buf.is_empty() {
                        out.push_str(&escape_html(&buf));
                    }
                }
            }
        }

        match event {
            Event::Start(tag) => match tag {
                Tag::Paragraph => out.push_str("<p>"),
                Tag::Heading { level, .. } => {
                    let n = heading_num(level);
                    let _ = write!(out, "<h{n}>");
                }
                Tag::BlockQuote(_) => out.push_str("<blockquote>"),
                Tag::CodeBlock(kind) => {
                    let lang = match kind {
                        CodeBlockKind::Fenced(info) => {
                            info.split_whitespace().next().unwrap_or_default().to_owned()
                        }
                        CodeBlockKind::Indented => String::new(),
                    };
                    if lang.eq_ignore_ascii_case("mermaid") {
                        in_mermaid = true;
                        mermaid_buf.clear();
                    } else if !lang.is_empty() {
                        let _ = write!(
                            out,
                            "<pre><code class=\"language-{}\">",
                            escape_html(&lang)
                        );
                    } else {
                        out.push_str("<pre><code>");
                    }
                }
                Tag::List(None) => out.push_str("<ul>"),
                Tag::List(Some(1)) => out.push_str("<ol>"),
                Tag::List(Some(start)) => {
                    let _ = write!(out, "<ol start=\"{start}\">");
                }
                Tag::Item => {
                    pending_li = Some((String::new(), false));
                }
                Tag::Table(_) => out.push_str("<table>"),
                Tag::TableHead => {
                    in_table_head = true;
                    out.push_str("<thead><tr>");
                }
                Tag::TableRow => out.push_str("<tr>"),
                Tag::TableCell => out.push_str(if in_table_head { "<th>" } else { "<td>" }),
                Tag::Emphasis => out.push_str("<em>"),
                Tag::Strong => out.push_str("<strong>"),
                Tag::Strikethrough => out.push_str("<del>"),
                Tag::Link { dest_url, .. } => {
                    if let Some(safe) = safe_href(&dest_url) {
                        let _ = write!(
                            out,
                            "<a href=\"{}\" rel=\"noopener noreferrer\">",
                            escape_html(safe)
                        );
                        link_open_stack.push(true);
                    } else {
                        link_open_stack.push(false);
                    }
                }
                Tag::Image { dest_url, .. } => {
                    image_alt = Some((safe_data_img(&dest_url).map(str::to_owned), String::new()));
                }
                _ => {}
            },
            Event::End(end) => match end {
                TagEnd::Paragraph => out.push_str("</p>\n"),
                TagEnd::Heading(level) => {
                    let n = heading_num(level);
                    let _ = writeln!(out, "</h{n}>");
                }
                TagEnd::BlockQuote(_) => out.push_str("</blockquote>\n"),
                TagEnd::CodeBlock => out.push_str("</code></pre>\n"),
                TagEnd::List(ordered) => out.push_str(if ordered { "</ol>\n" } else { "</ul>\n" }),
                TagEnd::Item => out.push_str("</li>\n"),
                TagEnd::Table => out.push_str("</tbody></table>\n"),
                TagEnd::TableHead => {
                    in_table_head = false;
                    out.push_str("</tr></thead><tbody>\n");
                }
                TagEnd::TableRow => out.push_str("</tr>\n"),
                TagEnd::TableCell => out.push_str(if in_table_head { "</th>" } else { "</td>" }),
                TagEnd::Emphasis => out.push_str("</em>"),
                TagEnd::Strong => out.push_str("</strong>"),
                TagEnd::Strikethrough => out.push_str("</del>"),
                TagEnd::Link if link_open_stack.pop().unwrap_or(false) => {
                    out.push_str("</a>");
                }
                _ => {}
            },
            Event::Text(t) => out.push_str(&escape_html(&t)),
            Event::Code(t) => {
                let _ = write!(out, "<code>{}</code>", escape_html(&t));
            }
            // Escape raw HTML unconditionally to eliminate XSS vectors.
            Event::Html(h) | Event::InlineHtml(h) => out.push_str(&escape_html(&h)),
            Event::SoftBreak => out.push('\n'),
            Event::HardBreak => out.push_str("<br>\n"),
            Event::Rule => out.push_str("<hr>\n"),
            Event::TaskListMarker(checked) => {
                let (cls, mark) = if checked {
                    ("task-box done", "&#10003;")
                } else {
                    ("task-box", "&nbsp;")
                };
                let _ = write!(out, "<span class=\"{cls}\">{mark}</span>");
            }
            _ => {}
        }
    }
    out
}

fn render_comments_section(snapshot: &ArtifactSnapshot) -> String {
    let mut cards = String::new();
    for thread in &snapshot.comments {
        if thread.resolved {
            continue;
        }
        // Never leak unsent user draft comments into shared read-only HTML.
        let sent_messages: Vec<_> = thread.messages.iter().filter(|m| !m.is_unsent()).collect();
        if sent_messages.is_empty() {
            continue;
        }
        cards.push_str("<div class=\"comment-card\">");
        if let CommentAnchor::Quote {
            display_quote,
            detached,
            ..
        } = &thread.anchor
        {
            let tag = if *detached { " (detached)" } else { "" };
            let _ = write!(
                cards,
                "<div class=\"comment-quote\">&ldquo;{}&rdquo;{tag}</div>",
                escape_html(display_quote.trim())
            );
        }
        for msg in sent_messages {
            let who = match &msg.author {
                CommentAuthor::User => "User",
                CommentAuthor::Agent { .. } => "Agent",
            };
            let _ = write!(
                cards,
                "<div class=\"comment-msg\"><div class=\"comment-author\">{who}</div><div>{}</div></div>",
                escape_html(msg.body.trim()).replace('\n', "<br>")
            );
        }
        cards.push_str("</div>\n");
    }
    if cards.is_empty() {
        return String::new();
    }
    format!("<aside class=\"comments\"><h2>Comments</h2>{cards}</aside>")
}

fn heading_num(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn safe_href(url: &str) -> Option<&str> {
    let u = url.trim();
    let lower = u.to_ascii_lowercase();
    if lower.starts_with("https://")
        || lower.starts_with("http://")
        || lower.starts_with("mailto:")
        || u.starts_with('#')
    {
        Some(u)
    } else {
        None
    }
}

fn safe_data_img(url: &str) -> Option<&str> {
    let u = url.trim();
    let lower = u.to_ascii_lowercase();
    if lower.starts_with("data:image/png;")
        || lower.starts_with("data:image/jpeg;")
        || lower.starts_with("data:image/gif;")
        || lower.starts_with("data:image/webp;")
    {
        Some(u)
    } else {
        None
    }
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use armada_proto::{ArtifactSummary, CommentMessage, CommentThread, TaskCounts};

    fn sample_snapshot(body: &str, comments: Vec<CommentThread>) -> ArtifactSnapshot {
        ArtifactSnapshot {
            summary: ArtifactSummary {
                id: armada_proto::new_id(),
                thread_id: Some("t-1".into()),
                workspace: "/work/armada".into(),
                title: "Design <Spec>".into(),
                storage: ArtifactStorage::Repo {
                    path: "plans/ARTIFACTS.md".into(),
                },
                revision: 3,
                tasks: TaskCounts {
                    total: 2,
                    done: 1,
                    active: 1,
                },
                open_comments: comments.len() as u32,
                unsent_messages: 0,
                queued_messages: 0,
                shared: true,
                updated_at: 1_700_000_000,
            },
            content: body.into(),
            missing_on_disk: false,
            comments,
            share_url: None,
            share_error: None,
            share_include_comments: false,
        }
    }

    #[test]
    fn renders_mermaid_svg_and_sanitizes_html_local_links_and_image_alt() {
        let md = "\
# Plan

<script>alert('xss')</script>

See [docs](https://example.com), [local](file:///etc/passwd), [rel](./secret.md), \
[art](artifact:01948b00-0000-7000-8000-000000000001), ![pic](/tmp/a.png), \
and ![[x](https://evil.test \"style=position:fixed\")](data:image/png;base64,AAAA).

- [x] Done
- [~] In progress
- [ ] Todo

```mermaid
flowchart TD
    A[Client] --> B[Daemon]
```
";
        let html = render_html(&sample_snapshot(md, Vec::new()), false);
        assert!(html.contains("&lt;script&gt;alert(&#39;xss&#39;)&lt;/script&gt;"));
        assert!(!html.contains("<script>"));
        assert!(html.contains("<a href=\"https://example.com\" rel=\"noopener noreferrer\">docs</a>"));
        assert!(!html.contains("file:///etc/passwd"));
        assert!(!html.contains("./secret.md"));
        assert!(!html.contains("artifact:01948b00"));
        // Nested link inside image alt text MUST NOT escape the alt attribute.
        assert!(html.contains("<img src=\"data:image/png;base64,AAAA\" alt=\"x\">"));
        assert!(!html.contains("evil.test"));
        assert!(html.contains("<svg"), "Mermaid fence should render static inline SVG");
        assert!(html.contains("task-box done"));
        assert!(html.contains("task-box active"));

        // Loose list items (separated by blank lines) also render `[~]` as an active checkbox.
        let loose = "- [~] Loose active\n\n- [ ] Loose open\n";
        let loose_html = render_html(&sample_snapshot(loose, Vec::new()), false);
        assert!(loose_html.contains("task-box active"));
        assert!(!loose_html.contains("[~]"));
    }

    #[test]
    fn excludes_unsent_comments_and_respects_include_comments_flag() {
        let comments = vec![CommentThread {
            id: armada_proto::new_id(),
            anchor: CommentAnchor::Document,
            messages: vec![
                CommentMessage {
                    id: armada_proto::new_id(),
                    author: CommentAuthor::User,
                    body: "Published note".into(),
                    created_at: 100,
                    dispatched_at: Some(101),
                },
                CommentMessage {
                    id: armada_proto::new_id(),
                    author: CommentAuthor::User,
                    body: "Private unsent draft".into(),
                    created_at: 102,
                    dispatched_at: None,
                },
            ],
            resolved: false,
            created_at: 100,
        }];
        let snap = sample_snapshot("# Hello\n", comments);
        let without = render_html(&snap, false);
        assert!(!without.contains("Published note"));
        assert!(!without.contains("Private unsent draft"));

        let with = render_html(&snap, true);
        assert!(with.contains("Published note"));
        assert!(!with.contains("Private unsent draft"));
    }

    #[test]
    fn serve_safety_rejects_foreign_handlers_funnel_and_corrupt_json_and_offline_status() {
        // Online vs logged-out Tailscale status.
        assert_eq!(
            parse_online_dns_name(r#"{"BackendState":"Running","Self":{"DNSName":"box.ts.net."}}"#)
                .unwrap(),
            "box.ts.net"
        );
        assert!(
            parse_online_dns_name(r#"{"BackendState":"NeedsLogin","Self":{"DNSName":"box.ts.net."}}"#)
                .is_err()
        );

        let target = "http://127.0.0.1:7743/a";
        // Empty / matching proxy is allowed.
        assert!(parse_serve_safety("{}", target).is_ok());
        let ours = r#"{"Web":{"box.ts.net:443":{"Handlers":{"/a":{"Proxy":"http://127.0.0.1:7743/a"}}}}}"#;
        assert!(parse_serve_safety(ours, target).is_ok());

        // Malformed JSON is refused.
        assert!(parse_serve_safety("{not-json", target).is_err());

        // Foreign proxy, Path file handler, and Text handler on /a are all refused.
        let foreign_proxy = r#"{"Web":{"box.ts.net:443":{"Handlers":{"/a":{"Proxy":"http://127.0.0.1:9999"}}}}}"#;
        assert!(parse_serve_safety(foreign_proxy, target).is_err());
        let file_handler = r#"{"Web":{"box.ts.net:443":{"Handlers":{"/a":{"Path":"/var/www"}}}}}"#;
        assert!(parse_serve_safety(file_handler, target).is_err());
        let text_handler = r#"{"Web":{"box.ts.net:443":{"Handlers":{"/a":{"Text":"hello"}}}}}"#;
        assert!(parse_serve_safety(text_handler, target).is_err());

        // Funnel enabled on :443 is refused when enabling, but ownership check for disable
        // still succeeds so Armada can remove its own `/a` route cleanly.
        let funnel_and_ours = r#"{"AllowFunnel":{"box.ts.net:443":true},"Web":{"box.ts.net:443":{"Handlers":{"/a":{"Proxy":"http://127.0.0.1:7743/a"}}}}}"#;
        assert!(parse_serve_safety(funnel_and_ours, target).is_err());
        assert_eq!(inspect_serve_route(funnel_and_ours, target, false), Ok(true));
    }

    #[test]
    fn http_handler_drains_headers_caps_size_and_404s_on_revoke() {
        let cache = RwLock::new(HashMap::new());
        let tok = "01948b00-0000-7000-8000-000000000abc";
        cache.write().unwrap().insert(tok.into(), "<h1>Hi</h1>".into());

        let raw = format!("GET /a/{tok} HTTP/1.1\r\nHost: box.ts.net\r\nUser-Agent: test\r\n\r\n");
        let mut cursor = BufReader::new(raw.as_bytes().take(MAX_HTTP_REQ_BYTES));
        let resp = handle_http_request(&mut cursor, &cache);
        assert!(resp.starts_with("HTTP/1.1 200 OK"));
        assert!(resp.contains("Content-Security-Policy: default-src 'none'"));
        assert!(resp.ends_with("<h1>Hi</h1>"));

        // Oversized line without newline is capped and rejected with 431.
        let huge = vec![b'A'; (MAX_HTTP_REQ_BYTES as usize) + 1024];
        let mut cursor = BufReader::new(huge.as_slice().take(MAX_HTTP_REQ_BYTES));
        let rejected = handle_http_request(&mut cursor, &cache);
        assert!(rejected.starts_with("HTTP/1.1 431"));

        cache.write().unwrap().remove(tok);
        let gone_req = format!("GET /{tok} HTTP/1.1\r\nHost: box.ts.net\r\n\r\n");
        let mut cursor = BufReader::new(gone_req.as_bytes().take(MAX_HTTP_REQ_BYTES));
        let gone = handle_http_request(&mut cursor, &cache);
        assert!(gone.starts_with("HTTP/1.1 404 Not Found"));
    }
}
