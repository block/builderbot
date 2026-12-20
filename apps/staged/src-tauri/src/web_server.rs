//! Axum HTTPS/WebSocket server for browser-based access.
//!
//! Runs alongside the Tauri desktop app on `0.0.0.0:5175` with a provided TLS
//! certificate and key, serving:
//!
//! - `POST /api/invoke/{command}` — dispatches to the same logic as Tauri commands
//! - `GET  /api/events`           — WebSocket that broadcasts Tauri events as JSON
//! - `GET  /*`                    — static files from the built Svelte frontend
//!   (`STAGED_WEB_DIST`, else `dist/` located relative to the executable)
//!
//! There is no authentication: anyone who can reach the port can run every
//! command the desktop window can, including repo and branch actions. TLS
//! protects the bytes in transit, not who sends them. The server only starts
//! when `STAGED_WEB_SERVER=1` is set, and there is no CORS layer, so a page
//! on another origin cannot drive it from a browser that can reach the host:
//! both `just run-web` (dist served from this origin) and `just dev-web`
//! (Vite proxies `/api` to it) are same-origin. CORS does not cover WebSocket
//! handshakes, so `/api/events` additionally refuses an upgrade whose `Origin`
//! names another origin (see [`ws_origin_allowed`]); without that, a page on
//! any origin could read the event stream. Non-browser clients send no
//! `Origin` and are not restricted — there is no authentication to enforce.
//!
//! # Handler futures must not own queue state
//!
//! `invoke_command` awaits [`dispatch`] inline, and hyper's HTTP/1 default
//! (`http1_half_close = false`) drops the in-flight handler future at its next
//! `.await` the moment the client closes the connection — a closed tab, mobile
//! Safari backgrounding. An arm that writes a `running` session row or a
//! workspace status and then awaits would leave that write with nothing to
//! release it: the row is the branch's busy marker, so everything queued
//! behind it parks. Such arms run their work through [`detached`], which
//! spawns it and only awaits the handle; the source-text test
//! `web_arms_that_write_running_rows_are_detached` keeps new arms honest.

use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket};
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State, WebSocketUpgrade};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use axum::serve::Listener;
use axum::Router;
use rand::RngExt;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use serde_json::Value;
use tauri::Manager;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio_rustls::server::TlsStream;
use tokio_rustls::TlsAcceptor;
use tower_http::compression::predicate::{DefaultPredicate, NotForContentType, Predicate};
use tower_http::compression::CompressionLayer;
use tower_http::services::ServeDir;

use crate::actions::{ActionExecutor, ActionRegistry};
use crate::pr_poll_scheduler::PrPollScheduler;
use crate::session_commands;
use crate::session_runner::{self, SessionConfig, SessionRegistry};
use crate::session_stream::SessionStreamHub;
use crate::store::{self, Store};

// =============================================================================
// Shared state
// =============================================================================

/// State shared between the Axum web server and the Tauri app.
///
/// Holds the Tauri `AppHandle` which provides access to all managed state
/// (Store, SessionRegistry, etc.) via `app_handle.state()`. This ensures
/// both Tauri commands and web endpoints operate on the exact same objects.
#[derive(Clone)]
pub struct WebAppState {
    pub app_handle: tauri::AppHandle,
    pub event_tx: broadcast::Sender<WebEvent>,
}

/// A serialized event for WebSocket broadcast.
#[derive(Clone, Debug)]
pub struct WebEvent {
    pub event_name: String,
    pub payload: String,
}

const EVENT_GAP_EVENT: &str = "transport:event-gap";

pub(crate) fn serialize_web_event<S: serde::Serialize>(
    event_name: &str,
    payload: S,
) -> Result<String, serde_json::Error> {
    serde_json::to_string(&serde_json::json!({
        "event": event_name,
        "payload": payload,
    }))
}

fn event_gap_payload() -> String {
    // serde_json::Value cannot fail serialization.
    serialize_web_event(EVENT_GAP_EVENT, Value::Null)
        .expect("event-gap payload serialization should be infallible")
}

// =============================================================================
// Event broadcast helper
// =============================================================================

/// Emit an event both to Tauri (for the desktop window) and to the web
/// broadcast channel (for browser clients over WebSocket).
///
/// Extracts the broadcast sender from the `AppHandle`'s managed state so
/// callers don't need to pass it explicitly. This is the preferred way to
/// emit events — it replaces direct `app_handle.emit()` calls so that web
/// browser clients connected via WebSocket also receive the event.
///
/// Generic over the runtime so command bodies that emit can be driven by
/// `MockRuntime` under test; production callers pass the concrete `Wry`
/// handle and infer `R`.
pub fn emit_to_all<R: tauri::Runtime, S: serde::Serialize + Clone>(
    app_handle: &tauri::AppHandle<R>,
    event_name: &str,
    payload: S,
) {
    use tauri::{Emitter, Manager};
    let _ = app_handle.emit(event_name, &payload);
    if let Some(tx) = app_handle.try_state::<broadcast::Sender<WebEvent>>() {
        broadcast_web_event(&tx, event_name, &payload);
    }
}

/// Send an event to the browser clients connected over WebSocket. Returns
/// whether there was anyone to send it to.
///
/// With no client connected the payload is not serialized at all. Most
/// installs never have one, and events such as action output are frequent.
/// A client that connects a moment later misses the event either way: the
/// channel only delivers what is sent after a client subscribes.
fn broadcast_web_event<S: serde::Serialize>(
    tx: &broadcast::Sender<WebEvent>,
    event_name: &str,
    payload: &S,
) -> bool {
    if tx.receiver_count() == 0 {
        return false;
    }
    if let Ok(json) = serialize_web_event(event_name, payload) {
        let _ = tx.send(WebEvent {
            event_name: event_name.to_string(),
            payload: json,
        });
    }
    true
}

// =============================================================================
// Server startup
// =============================================================================

/// Generate a cryptographically random hex-encoded token (256-bit).
///
/// The web server itself is unauthenticated and no longer uses this, but the
/// control server (`control_server::{grants, enrol, consent}`) mints its
/// grant tokens, enrolment nonces and reconnect secrets through it.
pub fn generate_token() -> String {
    let bytes: [u8; 32] = rand::rng().random();
    hex::encode(bytes)
}

const CERT_PATH_ENV: &str = "STAGED_WEB_CERT_PATH";
const KEY_PATH_ENV: &str = "STAGED_WEB_KEY_PATH";
/// Directory holding the built frontend. Set by `just run-web`, whose release
/// binary sits in an app bundle from which `dist/` cannot be found.
const DIST_DIR_ENV: &str = "STAGED_WEB_DIST";

fn load_tls_acceptor() -> Result<TlsAcceptor, String> {
    let cert_path = std::env::var(CERT_PATH_ENV)
        .map_err(|_| format!("{CERT_PATH_ENV} must point to a PEM certificate file"))?;
    let key_path = std::env::var(KEY_PATH_ENV)
        .map_err(|_| format!("{KEY_PATH_ENV} must point to a PEM private key file"))?;

    let certs = CertificateDer::pem_file_iter(&cert_path)
        .map_err(|e| format!("failed to open TLS certificate {cert_path}: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("failed to read TLS certificate {cert_path}: {e}"))?;
    if certs.is_empty() {
        return Err(format!(
            "TLS certificate {cert_path} did not contain any certificates"
        ));
    }

    let key = PrivateKeyDer::from_pem_file(&key_path)
        .map_err(|e| format!("failed to read TLS private key {key_path}: {e}"))?;
    let mut config = rustls::ServerConfig::builder_with_provider(
        rustls::crypto::aws_lc_rs::default_provider().into(),
    )
    .with_safe_default_protocol_versions()
    .map_err(|e| format!("failed to configure TLS protocol versions: {e}"))?
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .map_err(|e| format!("failed to configure TLS certificate/key pair: {e}"))?;
    // Browsers only speak HTTP/2 when the server offers it over ALPN; without
    // this they stay on HTTP/1.1 and its six-connection cap, which every
    // command request shares with multi-MB transcript bodies. `axum::serve` already runs hyper's auto h1/h2 builder.
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];

    Ok(TlsAcceptor::from(Arc::new(config)))
}

struct TlsListener {
    inner: TcpListener,
    acceptor: TlsAcceptor,
}

impl TlsListener {
    fn new(inner: TcpListener, acceptor: TlsAcceptor) -> Self {
        Self { inner, acceptor }
    }
}

impl Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (stream, addr) = match self.inner.accept().await {
                Ok(connection) => connection,
                Err(e) => {
                    log::error!("[web_server] accept error: {e}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };

            match self.acceptor.accept(stream).await {
                Ok(tls_stream) => return (tls_stream, addr),
                Err(e) => log::warn!("[web_server] TLS handshake failed from {addr}: {e}"),
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

/// Where the built frontend lives. `STAGED_WEB_DIST` wins when set (used
/// as given, even if it does not exist yet, so a bad value shows up as 404s
/// from the path that was asked for rather than silently falling back);
/// otherwise the first existing candidate relative to the executable or the
/// cwd.
fn resolve_dist_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os(DIST_DIR_ENV).filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .map(|p| {
            let candidates = vec![
                p.join("../dist"),          // exe next to a dist/ directory
                p.join("../../../../dist"), // dev (target/debug -> src-tauri -> apps/staged -> dist)
                PathBuf::from("../dist"),   // relative to cwd
            ];
            candidates
                .into_iter()
                .find(|c| c.exists())
                .unwrap_or_else(|| PathBuf::from("../dist"))
        })
        .unwrap_or_else(|| PathBuf::from("../dist"))
}

/// Start the Axum web server in a background tokio task.
///
/// This should be called from the Tauri `setup` hook after all managed state
/// has been registered.
pub fn start(state: WebAppState) {
    tauri::async_runtime::spawn(async move {
        let dist_dir = resolve_dist_dir();

        let app = app_router(state, &dist_dir);

        let addr = "0.0.0.0:5175";
        let tls_acceptor = match load_tls_acceptor() {
            Ok(acceptor) => acceptor,
            Err(e) => {
                log::error!("[web_server] {e}");
                return;
            }
        };
        log::info!(
            "[web_server] starting HTTPS on {addr}, serving static files from {}",
            dist_dir.display()
        );
        let listener = match tokio::net::TcpListener::bind(addr).await {
            Ok(l) => l,
            Err(e) => {
                log::error!("[web_server] failed to bind {addr}: {e}");
                return;
            }
        };
        if let Err(e) = axum::serve(TlsListener::new(listener, tls_acceptor), app).await {
            log::error!("[web_server] server error: {e}");
        }
    });
}

/// The composed app: API routes, note media, and the built frontend from
/// `dist_dir`. Responses are compressed (brotli, then gzip, by client
/// preference): a session transcript is 10–25 MB of JSON uncompressed and
/// brotli at tower-http's default quality brings a text-heavy one down ~10×
/// and a base64-image-heavy one ~3×. The default predicate skips images and
/// bodies under 32 bytes, so WebSocket upgrades and media are untouched.
pub(crate) fn app_router(state: WebAppState, dist_dir: &std::path::Path) -> Router {
    // Note media is served from `/api/media/...`, which the frontend's
    // `resolveStagedMediaUrl` emits in non-Tauri builds.
    let media_routes = match media_router(&state) {
        Ok(router) => router,
        Err(e) => {
            log::warn!("[web_server] note media unavailable: {e}");
            Router::new()
        }
    };

    invoke_router(invoke_command)
        .route("/api/events", get(ws_events))
        .with_state(state)
        .merge(media_routes)
        .fallback_service(ServeDir::new(dist_dir).append_index_html_on_directories(true))
        .layer(compression_layer())
}

/// Response compression for every route. tower-http's default predicate
/// already skips small bodies, `image/*`, gRPC, and event streams; video and
/// PDF are added to that list because their bytes are already codec-compressed
/// (a 100 MiB MP4 gains nothing from brotli) and because compressing a
/// response drops its `Content-Length` and `Accept-Ranges`. `<video>`
/// playback already sends `Accept-Encoding: identity` and range responses
/// are exempt, so this matters for the paths that negotiate br/gzip: a HEAD,
/// a `fetch()`, "open in new tab", and the download/share sheet, which
/// otherwise lose progress and resumability.
fn compression_layer() -> CompressionLayer<impl Predicate> {
    CompressionLayer::new().compress_when(
        DefaultPredicate::new()
            .and(NotForContentType::new("video/"))
            .and(NotForContentType::new("application/pdf")),
    )
}

/// Request body cap for `/api/invoke/{command}`, the only route that takes a
/// large body. axum's default is 2 MiB, which would refuse a base64 PDF
/// attachment before `create_image_from_data`'s own
/// [`MAX_PDF_INPUT_SIZE`](crate::note_media::files::MAX_PDF_INPUT_SIZE) check
/// ever sees it, so this is the base64 of a cap-sized payload plus a margin
/// for the JSON envelope (the other arguments are short strings).
const INVOKE_BODY_LIMIT: usize =
    (crate::note_media::files::MAX_PDF_INPUT_SIZE.div_ceil(3) * 4) as usize + 64 * 1024;

/// The invoke route with its body limit applied to that route alone. Generic
/// over the handler so a test can mount a stand-in without a Tauri
/// `AppHandle` and exercise the exact layering [`app_router`] uses.
fn invoke_router<S, H, T>(handler: H) -> Router<S>
where
    H: axum::handler::Handler<T, S>,
    T: 'static,
    S: Clone + Send + Sync + 'static,
{
    Router::new().route(
        "/api/invoke/{command}",
        post(handler).layer(DefaultBodyLimit::max(INVOKE_BODY_LIMIT)),
    )
}

/// Note and tool media routes, mounted by [`app_router`]. The routes are
/// exercised by oneshot tests, without starting a listener.
pub(crate) fn media_router(state: &WebAppState) -> Result<Router, String> {
    let store = get_store(
        state
            .app_handle
            .state::<Mutex<Option<Arc<Store>>>>()
            .inner(),
    )?;
    Ok(media_router_for_store(store))
}

/// Tool and note media are user/agent-supplied bytes served from the app
/// origin. Viewed top-level (e.g. "Open image in new tab") an SVG would run
/// script with this origin's `/api` routes in reach; `sandbox` puts it in an opaque
/// origin with script disabled and `default-src 'none'` blocks its subresource
/// loads, while `style-src 'unsafe-inline'` keeps its own `<style>` working.
/// `<img>` rendering ignores response CSP, so this costs nothing there.
const UNTRUSTED_MEDIA_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; sandbox";

/// A PDF attachment is shown in an `<iframe>` by the browser's own viewer,
/// which WebKit treats as a plugin and refuses in a sandboxed document (the
/// frame stays blank). The viewer runs no page-origin script, so only
/// `sandbox` is dropped for it.
const UNTRUSTED_PDF_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'";

fn media_router_for_store(store: Arc<Store>) -> Router {
    Router::new()
        .route("/api/media/{file}", get(serve_media))
        .route(
            "/api/tool-images/{message_id}/{field}/{index}",
            get(serve_tool_image),
        )
        .route("/api/tool-bodies/{message_id}", get(serve_tool_call_body))
        .with_state(store)
}

async fn serve_media(
    State(store): State<Arc<Store>>,
    Path(file): Path<String>,
    request: Request,
) -> Response {
    // The lookup reads the store, and this handler runs on a runtime worker:
    // on the blocking pool, in the foreground lane (a page is waiting on it).
    let found =
        store::store_blocking(move || crate::note_media::serving::lookup(&store, &file)).await;
    let (path, mime) = match found {
        Ok(Ok(value)) => value,
        Ok(Err(status)) => return status.into_response(),
        Err(e) => {
            log::warn!("[web_server] a media lookup did not finish: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    // A multi-range request gets the whole file as a 200 instead of a 416:
    // Chrome's PDF viewer sends them, and browsers accept the full body.
    let mut service = tower_http::services::ServeFile::new_with_mime(
        path,
        &mime.parse().expect("validated MIME"),
    )
    .ignore_multi_range_requests(true);
    match service.try_call(request).await {
        Ok(response) => {
            let mut response = response.into_response();
            response.headers_mut().insert(
                "X-Content-Type-Options",
                axum::http::HeaderValue::from_static("nosniff"),
            );
            // Long-lived for the same reason as the tool-image route: an id
            // is a fresh UUID per write and nothing rewrites bytes under an
            // existing one (a cross-project move renames the file, keeping
            // its contents), so the URL is a stable identity for the bytes.
            // Applies to every 2xx (200, 206, HEAD) and to 304, so a reopened
            // note costs no conditional round trips and the browser stops
            // revalidating a partially cached video before seeking. `Ok`
            // also carries `ServeFile`'s 412 and 416, which describe the
            // request rather than the bytes and must not be stored.
            let status = response.status();
            if status.is_success() || status == StatusCode::NOT_MODIFIED {
                response.headers_mut().insert(
                    axum::http::header::CACHE_CONTROL,
                    axum::http::HeaderValue::from_static("private, max-age=31536000, immutable"),
                );
            }
            // `mime_for_extension` has no SVG entry today; this keeps a future
            // one from reopening the top-level script hole.
            let csp = if mime == "application/pdf" {
                UNTRUSTED_PDF_CSP
            } else {
                UNTRUSTED_MEDIA_CSP
            };
            response.headers_mut().insert(
                axum::http::header::CONTENT_SECURITY_POLICY,
                axum::http::HeaderValue::from_static(csp),
            );
            response
        }
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// Serve the bytes behind a tool-result image reference. The transcript
/// queries replace base64 image blocks with
/// `{"type":"image","ref":"<message_id>/<output|content>/<index>",…}` (see
/// `store/tool_images.rs`); the `<img>` then requests this route lazily.
///
/// Anything that does not resolve to a base64 image block — unknown row,
/// bad field, index past the end, a text block, a row still in flight — is a
/// 404, including unparseable ids, so a stale ref never surfaces as a 400 in
/// the console. `Cache-Control` is long-lived: the store only projects and
/// resolves refs for settled tool rows, whose block lists never change again,
/// so the id/index pair is a stable identity for the block. The compression
/// layer's default predicate skips `image/*` bodies, so these go out as-is.
/// Every response carries [`UNTRUSTED_MEDIA_CSP`]: `is_image_mime_type`
/// admits `image/svg+xml`, and an SVG opened as a document must not run on
/// this origin.
async fn serve_tool_image(
    State(store): State<Arc<Store>>,
    Path((message_id, field, index)): Path<(String, String, String)>,
) -> Response {
    let (Ok(message_id), Some(field), Ok(index)) = (
        message_id.parse::<i64>(),
        store::ToolImageField::parse(&field),
        index.parse::<usize>(),
    ) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let image = tokio::task::spawn_blocking(move || store.get_tool_image(message_id, field, index))
        .await
        .map_err(|e| e.to_string())
        .and_then(|result| result.map_err(|e| e.to_string()));
    let image = match image {
        Ok(Some(image)) => image,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            log::warn!("[web_server] tool image {message_id}/{field}/{index} unreadable: {e}");
            return StatusCode::NOT_FOUND.into_response();
        }
    };
    let Ok(content_type) = axum::http::HeaderValue::from_str(&image.mime_type) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    (
        [
            (axum::http::header::CONTENT_TYPE, content_type),
            (
                axum::http::header::CACHE_CONTROL,
                axum::http::HeaderValue::from_static("private, max-age=31536000, immutable"),
            ),
            (
                axum::http::header::HeaderName::from_static("x-content-type-options"),
                axum::http::HeaderValue::from_static("nosniff"),
            ),
            (
                axum::http::header::CONTENT_SECURITY_POLICY,
                axum::http::HeaderValue::from_static(UNTRUSTED_MEDIA_CSP),
            ),
        ],
        image.bytes,
    )
        .into_response()
}

/// Serve the bodies behind a tool row's `$deferred` markers. The transcript
/// queries replace the large input/output/content of settled tool rows with
/// `{"$deferred":{"messageId":…}}` (see `store/tool_bodies.rs`); the card
/// requests this route when it is expanded.
///
/// An unknown or unparseable id is a 404, as for tool images. The bodies are
/// JSON, so the compression layer applies, and `Cache-Control` is long-lived
/// for the same reason as the image route: only settled rows are deferred,
/// and a settled row's bodies never change.
async fn serve_tool_call_body(
    State(store): State<Arc<Store>>,
    Path(message_id): Path<String>,
) -> Response {
    let Ok(message_id) = message_id.parse::<i64>() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let body = tokio::task::spawn_blocking(move || store.get_tool_call_body(message_id))
        .await
        .map_err(|e| e.to_string())
        .and_then(|result| result.map_err(|e| e.to_string()));
    let body = match body {
        Ok(Some(body)) => body,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            log::warn!("[web_server] tool call body {message_id} unreadable: {e}");
            return StatusCode::NOT_FOUND.into_response();
        }
    };
    (
        [
            (
                axum::http::header::CACHE_CONTROL,
                axum::http::HeaderValue::from_static("private, max-age=31536000, immutable"),
            ),
            (
                axum::http::header::HeaderName::from_static("x-content-type-options"),
                axum::http::HeaderValue::from_static("nosniff"),
            ),
        ],
        Json(body),
    )
        .into_response()
}

// =============================================================================
// WebSocket endpoint — /api/events
// =============================================================================

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct EventsQuery {
    client_id: Option<String>,
}

async fn ws_events(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    uri: Uri,
    Query(query): Query<EventsQuery>,
    State(state): State<WebAppState>,
) -> Response {
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    let host = request_authority(&headers, &uri);
    let dev_origin = vite_dev_authority();
    if !ws_origin_allowed(origin, host, dev_origin.as_deref()) {
        log::warn!(
            "[web_server] refusing /api/events upgrade from Origin {:?} (authority {:?})",
            origin,
            host
        );
        return StatusCode::FORBIDDEN.into_response();
    }
    let client_id = normalize_ws_client_id(query.client_id);
    ws.on_upgrade(move |socket| handle_ws(socket, state, client_id))
}

/// The authority the client addressed this request to: the `Host` header
/// when present, else the request URI's authority.
///
/// An HTTP/1.1 handshake always carries `Host`. An HTTP/2 one does not: the
/// server advertises `h2` over ALPN and axum enables the RFC 8441 extended
/// CONNECT protocol, so Chrome and Firefox open the WebSocket on the page's
/// existing h2 connection, where the authority travels in the `:authority`
/// pseudo-header. The h2 crate maps that into the request URI and hyper does
/// not synthesize a `Host` from it, so without the fallback every same-origin
/// browser on h2 would be refused and sit in the client's reconnect loop.
fn request_authority<'a>(headers: &'a HeaderMap, uri: &'a Uri) -> Option<&'a str> {
    headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .or_else(|| uri.authority().map(|a| a.as_str()))
}

/// Whether a WebSocket handshake with this `Origin` header and request
/// authority (`Host`, or `:authority` on HTTP/2 — see [`request_authority`])
/// may upgrade. `dev_origin` is the extra `host:port` authority the Vite dev
/// server is reachable at, if any (see [`vite_dev_authority`]).
///
/// CORS never applies to WebSocket handshakes, so this is the only thing
/// stopping a page on an arbitrary origin from opening
/// `wss://<host>:5175/api/events` and reading every event. Browsers always
/// send `Origin` on a handshake, and it is the one header a page cannot
/// forge, so an `Origin` that is present must name this server's own origin
/// exactly — host *and* port, since `evil.example:5175` and
/// `evil.example:8080` are different origins and so are `host:5175` and
/// `host:5176`. The scheme is ignored: the server only speaks TLS, so a
/// matching authority is the same origin. A missing `Origin` is a
/// non-browser client (curl, a script), which the server does not try to
/// keep out: there is no authentication, and a browser page cannot omit the
/// header, so letting it through costs nothing. A missing authority on the
/// server side (no `Host` and no `:authority`) fails closed.
///
/// Comparing `Origin` against the request's *own* authority, rather than a
/// fixed allow-list, is only sound because the server is TLS-only. A DNS
/// rebinding attacker who points `evil.example` at this host would get a
/// matching `Origin` and `Host` on both sides, but the TLS handshake fails
/// first: the certificate does not cover `evil.example`. A plain-HTTP
/// variant of this server has no such backstop and must not reuse this
/// check as-is.
///
/// Under `just dev-web` the page lives on the Vite origin
/// (`https://$STAGED_WEB_HOST:$VITE_PORT`) and reaches this server through
/// Vite's `/api` proxy, which rewrites `Host` to `localhost:5175`
/// (`changeOrigin: true`) but forwards the browser's `Origin` untouched — so
/// `Origin` and `Host` never match there and the Vite authority is accepted
/// as a second allowed value.
fn ws_origin_allowed(origin: Option<&str>, host: Option<&str>, dev_origin: Option<&str>) -> bool {
    let Some(origin) = origin else {
        return true;
    };
    let Some(origin_authority) = origin_authority(origin) else {
        // `Origin: null` (sandboxed iframe, file://) or garbage.
        return false;
    };
    let same_authority = |candidate: Option<&str>| {
        candidate.is_some_and(|c| c.trim().eq_ignore_ascii_case(origin_authority))
    };
    same_authority(host) || same_authority(dev_origin)
}

/// The `host[:port]` authority of an `Origin` header value such as
/// `https://host:5175`, or `None` when it is not a `scheme://authority` form.
fn origin_authority(origin: &str) -> Option<&str> {
    let (_, rest) = origin.trim().split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    (!authority.is_empty()).then_some(authority)
}

/// The Vite dev server's `host:port` authority under `just dev-web`, which
/// exports both `STAGED_WEB_HOST` and `VITE_PORT` into this process; `None`
/// when either is unset (`just run-web`, plain `just dev`).
fn vite_dev_authority() -> Option<String> {
    let host = std::env::var("STAGED_WEB_HOST").ok()?;
    let port = std::env::var("VITE_PORT").ok()?;
    let (host, port) = (host.trim(), port.trim());
    (!host.is_empty() && !port.is_empty()).then(|| format!("{host}:{port}"))
}

/// The scheduler client id a WS connection may claim, or `None` for "don't track
/// this socket in the PR-poll scheduler" — the socket still delivers events.
///
/// Drops blank ids, and ids in the reserved native-window namespace (see
/// [`crate::pr_poll_scheduler::is_reserved_client_id`]): those are TTL-exempt, so
/// a web client holding one would pin its interest forever on a dirty drop, and
/// could spoof or tear down a real window's entry. Stripping rather than failing
/// the upgrade is deliberate — this socket also carries the change feed and
/// session events, so killing event delivery over a bad `clientId` would be the
/// worse failure mode. The warning is what makes a buggy client visible.
fn normalize_ws_client_id(client_id: Option<String>) -> Option<String> {
    client_id
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
        .filter(|id| {
            let reserved = crate::pr_poll_scheduler::is_reserved_client_id(id);
            if reserved {
                log::warn!(
                    "[web_server] ignoring WS clientId {id:?}: the 'tauri-' prefix is reserved for native windows"
                );
            }
            !reserved
        })
}

// clippy's suggested fix (collapsing the inner `if` into a match guard) doesn't
// compile because `data: Bytes` can't be moved out of the pattern binding into
// the guard expression.
#[allow(clippy::collapsible_match)]
async fn handle_ws(mut socket: WebSocket, state: WebAppState, client_id: Option<String>) {
    // A client that is listening is waiting on this process, whether or not
    // a session is running: keep macOS from throttling it until the socket
    // closes.
    let _activity = crate::process_activity::hold_for_web_client();
    let pr_scheduler = client_id.as_ref().map(|client_id| {
        use tauri::Manager;
        let scheduler = Arc::clone(&state.app_handle.state::<Arc<PrPollScheduler>>());
        scheduler.touch(client_id.clone());
        scheduler
    });
    // The client's session stream: a queue of its own, since the broadcast
    // channel below reaches every client and frames carry message text.
    // Opened with the socket; the client declares its interest over HTTP
    // once the socket is established.
    let session_stream = client_id.as_ref().map(|client_id| {
        use tauri::Manager;
        let hub = Arc::clone(&state.app_handle.state::<Arc<SessionStreamHub>>());
        let (sink, frames) = crate::session_stream::web_queue();
        let connection = hub.connect(client_id, sink);
        (hub, connection, frames)
    });
    let (session_stream, mut stream_frames) = match session_stream {
        Some((hub, connection, frames)) => (Some((hub, connection)), Some(frames)),
        None => (None, None),
    };

    let mut rx = state.event_tx.subscribe();
    loop {
        tokio::select! {
            // Forward this client's session stream frames.
            frame = next_stream_frame(&mut stream_frames) => {
                if socket.send(Message::Text(frame.into())).await.is_err() {
                    break;
                }
            }
            // Forward broadcast events to the WebSocket client
            msg = rx.recv() => {
                match msg {
                    Ok(event) => {
                        if socket.send(Message::Text(event.payload.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        log::warn!("[web_server] WebSocket client lagged, dropped {n} events");
                        if socket
                            .send(Message::Text(event_gap_payload().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            // Handle incoming messages (heartbeat, ping/pong, close)
            msg = socket.recv() => {
                let pong_data = match msg {
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(Message::Text(text))) => {
                        if is_heartbeat_message(text.as_str()) {
                            if let (Some(scheduler), Some(client_id)) = (&pr_scheduler, &client_id) {
                                scheduler.touch(client_id.clone());
                            }
                        }
                        continue;
                    }
                    Some(Ok(Message::Ping(data))) => {
                        if let (Some(scheduler), Some(client_id)) = (&pr_scheduler, &client_id) {
                            scheduler.touch(client_id.clone());
                        }
                        data
                    }
                    Some(Ok(Message::Pong(_))) => {
                        if let (Some(scheduler), Some(client_id)) = (&pr_scheduler, &client_id) {
                            scheduler.touch(client_id.clone());
                        }
                        continue;
                    }
                    _ => continue,
                };
                if socket.send(Message::Pong(pong_data)).await.is_err() {
                    break;
                }
            }
        }
    }

    // By its token: if the client has reconnected, the stream is the new
    // socket's and stays.
    if let (Some((hub, connection)), Some(client_id)) = (session_stream, &client_id) {
        hub.disconnect(client_id, Some(connection));
    }
    if let (Some(scheduler), Some(client_id)) = (pr_scheduler, client_id) {
        scheduler.disconnect_client(client_id);
    }
}

/// The next frame queued for this socket's session stream. Never resolves
/// for a socket that has none: one with no client id, or one whose client
/// has since opened its stream on another socket.
async fn next_stream_frame(frames: &mut Option<tokio::sync::mpsc::Receiver<String>>) -> String {
    if let Some(queue) = frames {
        if let Some(frame) = queue.recv().await {
            return frame;
        }
        *frames = None;
    }
    std::future::pending().await
}

fn is_heartbeat_message(text: &str) -> bool {
    if text == "heartbeat" {
        return true;
    }

    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|value| {
            value
                .get("type")
                .and_then(Value::as_str)
                .map(|message_type| message_type == "heartbeat")
        })
        .unwrap_or(false)
}

// =============================================================================
// Command dispatch — POST /api/invoke/{command}
// =============================================================================

async fn invoke_command(
    Path(command): Path<String>,
    State(state): State<WebAppState>,
    Json(args): Json<Value>,
) -> Response {
    match dispatch_named(&command, args, &state.app_handle, DispatchCaller::Web).await {
        Ok(value) => Json(value).into_response(),
        Err(msg) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": msg })),
        )
            .into_response(),
    }
}

/// Helper to extract a typed field from the JSON args.
fn arg<T: serde::de::DeserializeOwned>(args: &Value, key: &str) -> Result<T, String> {
    args.get(key)
        .ok_or_else(|| format!("missing argument: {key}"))
        .and_then(|v| {
            serde_json::from_value(v.clone()).map_err(|e| format!("invalid argument '{key}': {e}"))
        })
}

/// Helper to extract an optional typed field.
fn opt_arg<T: serde::de::DeserializeOwned>(args: &Value, key: &str) -> Result<Option<T>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => serde_json::from_value(v.clone())
            .map(Some)
            .map_err(|e| format!("invalid argument '{key}': {e}")),
    }
}

/// The `clientId` for the PR-poll dispatch verbs, rejecting the reserved
/// native-window namespace (see [`crate::pr_poll_scheduler::is_reserved_client_id`]).
///
/// A web caller must not be able to create a TTL-exempt entry that no window
/// teardown will ever reclaim, nor mutate a real window's interest. Erroring
/// (rather than silently ignoring) is right here — the id *is* the point of these
/// verbs, the frontend already logs dispatch failures, and a legitimate web client
/// uses a UUID so it can never trip this.
fn web_client_id(args: &Value) -> Result<String, String> {
    let client_id: String = arg(args, "clientId")?;
    if crate::pr_poll_scheduler::is_reserved_client_id(&client_id) {
        return Err(format!(
            "clientId '{client_id}' uses the reserved native-window prefix 'tauri-'"
        ));
    }
    Ok(client_id)
}

/// Run a store read and its JSON serialization on the blocking pool. The
/// session-transcript reads produce tens of MB of JSON; doing that inline
/// would stall the tokio worker that is also servicing `/api/events`.
async fn blocking_store_json<T>(
    read: impl FnOnce() -> Result<T, store::StoreError> + Send + 'static,
) -> Result<Value, String>
where
    T: serde::Serialize + Send + 'static,
{
    blocking_json(read).await
}

/// Run a blocking call and its JSON serialization on the blocking pool. For
/// arms that wait on `gh`, git or another child process: run inline, the
/// call holds its tokio worker for its whole duration, and with it the timers
/// and sockets every other request and `/api/events` depend on.
async fn blocking_json<T, E>(
    call: impl FnOnce() -> Result<T, E> + Send + 'static,
) -> Result<Value, String>
where
    T: serde::Serialize + Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    // For whoever the dispatch is for (see `dispatch_named`), so a slow
    // store report made on the pool can say.
    tokio::task::spawn_blocking(store::caller::carrying(move || {
        let value = call().map_err(|e| e.to_string())?;
        Ok(serde_json::to_value(value).unwrap())
    }))
    .await
    .map_err(|e| format!("task failed: {e}"))?
}

/// Helper to get the Store Arc from the shared mutex slot.
/// Run `fut` on its own task and wait for its result.
///
/// For arms that write a `running` session row or a workspace status and then
/// await. The request future may be dropped at any `.await` (see the module
/// docs); dropping a `JoinHandle` detaches the task rather than cancelling it,
/// so the write is always followed by its release and the client merely
/// misses the response. A task that panics surfaces as a plain `Err`, like
/// any other arm failure.
async fn detached<T, F>(fut: F) -> Result<T, String>
where
    T: Send + 'static,
    F: std::future::Future<Output = Result<T, String>> + Send + 'static,
{
    tauri::async_runtime::spawn(fut)
        .await
        .unwrap_or_else(|e| Err(format!("Detached task failed: {e}")))
}

fn get_store(store: &Mutex<Option<Arc<Store>>>) -> Result<Arc<Store>, String> {
    store
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| "Database not initialized".to_string())
}

/// Open the shared preferences store (`~/.staged/preferences.json`) through
/// the store plugin. Returns the desktop frontend's already-loaded instance
/// when one exists, so web writes can't be clobbered by a stale in-memory
/// copy; the backend paths that read the file directly (e.g. `branch-prefix`
/// in `branches.rs`) see web writes because every mutation is saved to disk.
pub(crate) fn preferences_store(
    app_handle: &tauri::AppHandle,
) -> Result<Arc<tauri_plugin_store::Store<tauri::Wry>>, String> {
    use tauri_plugin_store::StoreExt;
    let path =
        crate::preferences_store_path_buf().ok_or("Cannot determine preferences store path")?;
    app_handle
        .store(path)
        .map_err(|e| format!("Failed to load preferences store: {e}"))
}

mod control_project_args;
pub(crate) mod control_scope;
mod note_transfer_arms;
pub(crate) use control_scope::SCOPE_DENIED_PREFIX;

/// Who is calling [`dispatch`]. A handful of commands encode same-host-only
/// semantics — they take local file paths or launch local apps — which are
/// valid from the control server but a hole from a remote browser. Making
/// the caller a parameter closes those arms by construction (see
/// [`web_caller_rejection`]) instead of relying on `start()` staying stubbed,
/// and carries a control caller's grant so its scope can be enforced ahead
/// of the arm table (see [`control_scope`]).
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum DispatchCaller {
    /// The `stagedctl` control server (`control_server.rs`): a same-user
    /// process on the app's machine, holding this grant.
    Control(crate::control_server::ControlGrant),
    /// The browser-facing web server: the caller may be a remote browser.
    /// (Its `start()` is currently stubbed, but rejection of same-host-only
    /// commands must not depend on that.)
    Web,
}

impl DispatchCaller {
    /// What a session this caller starts records in `sessions.started_by`:
    /// the control grant's actor (`session:<id>` / `app:<grant-id>`), or
    /// `None` for a web caller, which — like the desktop UI — is the user.
    pub(crate) fn started_by(&self) -> Option<String> {
        match self {
            Self::Control(grant) => Some(grant.actor.started_by()),
            Self::Web => None,
        }
    }

    /// Whether a commit session this caller asks to run independent runs
    /// serially where that mode is unavailable (a remote branch, a harness
    /// that cannot land from a side worktree), with the reason in the
    /// response, instead of failing.
    ///
    /// The app's own clients read the branch and the agent before they
    /// offer the mode, so a request that gets through anyway is refused.
    /// A `stagedctl` caller names a repo and has neither to read.
    pub(crate) fn runs_serially_where_independent_is_unavailable(&self) -> bool {
        matches!(self, Self::Control(_))
    }
}

/// Why a web (remote-browser) caller may not run `command`, or `None` if it
/// may. From a remote browser, `create_image` would mean "read any file on
/// the app's machine into a viewable timeline", `open_in_app` would mean
/// "open an arbitrary path in an arbitrary local app" and `open_project`
/// would mean "pull a window on the user's desk to the front and change what
/// it shows" — so all three are rejected before any dispatch arm runs, and
/// restoring the web listener cannot silently inherit them.
fn web_caller_rejection(cmd: &str, caller: &DispatchCaller) -> Option<&'static str> {
    if !matches!(caller, DispatchCaller::Web) {
        return None;
    }
    // `cmd`, not `command`: `web_dispatch_covers_tauri_commands` locates
    // dispatch's arm table by searching for a match over `command`, so that
    // spelling must stay unique to dispatch().
    match cmd {
        "create_image" => Some(
            "create_image is not available in web mode: it reads a file path \
             on the app's machine (use create_image_from_data)",
        ),
        "open_in_app" => Some(
            "open_in_app is not available in web mode: it launches an app on \
             the app's machine",
        ),
        "open_project" => Some(
            "open_project is not available in web mode: it raises a Staged \
             window on the app's machine and switches the project it shows",
        ),
        _ => None,
    }
}

/// The project list as a control caller may see it: the projects within its
/// reach, in the order the store listed them. Unconfined callers get the
/// list unchanged.
fn confine_projects(
    mut projects: Vec<store::Project>,
    reach: &control_scope::Reach,
) -> Vec<store::Project> {
    projects.retain(|project| reach.contains(&project.id));
    projects
}

/// The active sessions as a control caller may see them: those of the
/// projects within its reach. A session that belongs to no project is shown
/// to unconfined callers only.
fn confine_active_sessions(
    mut sessions: Vec<crate::session_commands::ActiveSessionInfo>,
    reach: &control_scope::Reach,
) -> Vec<crate::session_commands::ActiveSessionInfo> {
    sessions.retain(|session| reach.contains_optional(session.project_id.as_deref()));
    sessions
}

/// The tag catalog as a control caller may see it: the shared groups and
/// tags whole, and the per-project `assignments` confined to the projects
/// within the caller's reach, so a connected app approved for one project
/// learns which tags exist but not which other projects carry them.
/// Unconfined callers, a session among them, get the state unchanged.
fn confine_tag_state(mut state: store::TagState, reach: &control_scope::Reach) -> store::TagState {
    state
        .assignments
        .retain(|assignment| reach.contains(&assignment.project_id));
    state
}

/// The `create_image` args the control surface accepts, enforcing that the
/// created image is UI-visible: `pending: true` (hidden until a session
/// attaches it) and a missing `branchId` (project-scoped images are
/// write-only — nothing lists or renders them) are both rejected, so no
/// caller — the well-behaved CLI or a raw POST to the control port — can
/// create an artifact the UI never shows. Returns
/// `(branchId, projectId, filePath)`.
fn control_create_image_args(args: &Value) -> Result<(String, String, String), String> {
    if opt_arg::<bool>(args, "pending")?.unwrap_or(false) {
        return Err(
            "create_image with pending=true is not available through the control surface: \
             a pending image is invisible until a session attaches it"
                .to_string(),
        );
    }
    let Some(branch_id) = opt_arg::<String>(args, "branchId")? else {
        return Err(
            "create_image requires a branchId through the control surface: \
             a project-scoped image is invisible in the UI"
                .to_string(),
        );
    };
    let file_path: String = arg(args, "filePath")?;
    // Nothing downstream (`create_image_impl`, `read_local_attachment`)
    // canonicalizes or checks this, so a relative path would resolve against
    // the app's own working directory — not the caller's. The CLI always
    // sends an absolute path; a raw POST must too.
    if !std::path::Path::new(&file_path).is_absolute() {
        return Err(format!(
            "create_image requires an absolute filePath through the control surface \
             (got {file_path:?}): a relative path would resolve against the app's \
             working directory, not the caller's"
        ));
    }
    Ok((branch_id, arg(args, "projectId")?, file_path))
}

/// [`dispatch`], with the store work it does named as `caller`'s `command`:
/// a slow store report made for it then says "for web route
/// /api/invoke/get_session_messages" or "for stagedctl list_projects" (see
/// [`store::caller`]).
///
/// The name covers the store calls an arm makes inline and the ones it
/// hands to the blocking pool through [`blocking_json`],
/// [`blocking_store_json`] or `store_blocking`. An arm that calls
/// `spawn_blocking` itself wraps its closure in `store::caller::carrying`,
/// which takes the name across (a test holds every arm to that). A task an
/// arm spawns, and a `spawn_blocking` in a function an arm calls, leave the
/// name behind.
pub(crate) async fn dispatch_named(
    command: &str,
    args: Value,
    app_handle: &tauri::AppHandle,
    caller: DispatchCaller,
) -> Result<Value, String> {
    let named = match &caller {
        DispatchCaller::Web => store::caller::Caller::web_route(command),
        DispatchCaller::Control(_) => store::caller::Caller::stagedctl(command),
    };
    store::caller::naming(named, dispatch(command, args, app_handle, caller)).await
}

/// The big dispatcher. Maps command names to handler logic.
///
/// Each arm extracts arguments from the JSON body and calls the same
/// underlying logic as the corresponding Tauri command. Return values
/// are serialized to `serde_json::Value`. Shared by the (stubbed) web
/// server and the `stagedctl` control server (`control_server.rs`);
/// `caller` says which, so same-host-only arms can be closed to web
/// callers by construction.
pub(crate) async fn dispatch(
    command: &str,
    args: Value,
    app_handle: &tauri::AppHandle,
    caller: DispatchCaller,
) -> Result<Value, String> {
    use tauri::Manager;

    if let Some(reason) = web_caller_rejection(command, &caller) {
        return Err(reason.to_string());
    }

    // Convenience aliases — pull shared state from the Tauri AppHandle
    let store_mutex: &Mutex<Option<Arc<Store>>> = &app_handle.state::<Mutex<Option<Arc<Store>>>>();
    let session_registry: &Arc<SessionRegistry> = &app_handle.state::<Arc<SessionRegistry>>();
    let action_executor: &Arc<ActionExecutor> = &app_handle.state::<Arc<ActionExecutor>>();
    let action_registry: &Arc<ActionRegistry> = &app_handle.state::<Arc<ActionRegistry>>();
    let pr_scheduler: &Arc<PrPollScheduler> = &app_handle.state::<Arc<PrPollScheduler>>();

    // A control caller's grant says which projects it reaches (one, or all
    // of them, as a session's does) and whether it may write. What falls
    // outside that is refused here, before any arm, so no arm has to
    // remember to.
    // The check reads the store (a row or two for most commands), and this
    // is a runtime worker: on the blocking pool, in the foreground lane,
    // since `stagedctl` is waiting on the answer.
    if let DispatchCaller::Control(grant) = &caller {
        let store = get_store(store_mutex)?;
        let (command, args, grant) = (command.to_string(), args.clone(), grant.clone());
        store::store_blocking(move || {
            control_scope::check_with_store(&command, &args, &grant, &store)
        })
        .await
        .map_err(|e| format!("the control scope check did not finish: {e}"))??;
    }

    match command {
        // =====================================================================
        // Store status
        // =====================================================================
        "get_store_status" => {
            // Same-host clients (stagedctl) need the real status so a
            // needs-reset prompt surfaces as data instead of opaque
            // "Database not initialized" errors on every other command.
            let db_state = app_handle.state::<crate::DbState>();
            let status = db_state.needs_reset.lock().unwrap().clone();
            Ok(serde_json::to_value(status).unwrap())
        }
        "confirm_reset_store" => {
            // Not applicable in web context
            Err("confirm_reset_store is not supported in web mode".to_string())
        }

        // =====================================================================
        // Windows (native only — a browser client opens its own tab instead)
        // =====================================================================
        "new_window" => Err("new_window is not supported in web mode".to_string()),
        "take_window_seed" => {
            // Web clients are never opener-seeded; report "no seed".
            Ok(Value::Null)
        }
        "claim_updater_ownership" => {
            Err("claim_updater_ownership is not supported in web mode".to_string())
        }
        // A native window telling the backend its frontend has shown it,
        // which makes the raise a `stagedctl project open` is owed. A browser
        // client has no native window to reveal or raise.
        "note_window_revealed" => Err(format!("{command} is not available in web mode")),

        // =====================================================================
        // App lifecycle
        // =====================================================================
        // Refused rather than proxied: a browser client must not be able to
        // terminate the desktop host every other client is connected to. The
        // confirmation this gates on is a native alert on the host anyway, with
        // no browser client to answer it.
        "quit_app" => Err(format!("{command} is not available in web mode")),

        // =====================================================================
        // Launch resume (desktop only)
        // =====================================================================
        // The interrupted set is computed once per process and offered to the
        // desktop main window; a browser client must not take it or trigger a
        // second resume of the same rows.
        "get_interrupted_sessions" | "resume_interrupted_sessions" => {
            Err(format!("{command} is not available in web mode"))
        }

        // =====================================================================
        // stagedctl connected apps (desktop only)
        // =====================================================================
        // Consent is the user's to give in the app window, and the grant
        // list is theirs to prune there; a browser client (or a stagedctl
        // caller, which never reaches these — they are outside
        // `ALLOWED_COMMANDS`) must not approve a request or revoke a grant.
        // One arm per line: the parity test reads an arm's patterns off the
        // line that holds its `=>`.
        "list_pending_control_authorizations" => {
            Err(format!("{command} is not available in web mode"))
        }
        "answer_control_authorization" => Err(format!("{command} is not available in web mode")),
        "list_control_grants" => Err(format!("{command} is not available in web mode")),
        "revoke_control_grant" => Err(format!("{command} is not available in web mode")),

        // =====================================================================
        // stagedctl project open (desktop only)
        // =====================================================================
        // A request is addressed to one native window, which the backend
        // raises and which answers for its own navigation. A browser client
        // is not that window: it must neither read nor answer the request.
        "list_pending_project_opens" => Err(format!("{command} is not available in web mode")),
        "answer_project_open" => Err(format!("{command} is not available in web mode")),
        // The request itself: control callers only (`web_caller_rejection`
        // turns a browser away before this arm), and only a connected app's
        // read-write grant covering the project (`control_scope`).
        "open_project" => {
            let store = get_store(store_mutex)?;
            let project_id: String = arg(&args, "projectId")?;
            crate::project_open::control::open_project(app_handle, &store, &project_id).await
        }

        // =====================================================================
        // stagedctl on PATH (desktop only)
        // =====================================================================
        // Links the app's bundled CLI into a directory on the user's PATH. It
        // is the user's own gesture in Settings: a browser client, which may
        // be on another machine, must not change what their shell runs. It is
        // outside `ALLOWED_COMMANDS` too, so no stagedctl caller reaches it.
        "link_stagedctl_on_path" => Err(format!("{command} is not available in web mode")),

        // =====================================================================
        // Projects
        // =====================================================================
        "list_projects" => {
            let store = get_store(store_mutex)?;
            // A control credential confined to one project sees only that
            // project. A session's is not confined and sees them all.
            let caller = caller.clone();
            blocking_json(move || -> Result<_, String> {
                let projects = store.list_projects().map_err(|e| e.to_string())?;
                let reach = control_scope::reach(&caller);
                Ok(confine_projects(projects, &reach))
            })
            .await
        }
        "create_project" => {
            let store = get_store(store_mutex)?;
            let request = match &caller {
                // A control caller has no form to check what it typed, so
                // the checks run here, ahead of any write: `sq` for a remote
                // project, then the repository. The project records the
                // caller as its creator.
                DispatchCaller::Control(grant) => {
                    crate::project_commands::control_create_project_request(
                        Arc::clone(&store),
                        crate::project_commands::ProjectCreator::for_grant(grant),
                        control_project_args::create_project(&args)?,
                    )
                    .await?
                }
                DispatchCaller::Web => crate::project_commands::CreateProjectRequest {
                    name: arg(&args, "name")?,
                    github_repo: opt_arg(&args, "githubRepo")?,
                    location: opt_arg(&args, "location")?,
                    subpath: opt_arg(&args, "subpath")?,
                    branch_name: opt_arg(&args, "branchName")?,
                    pr_number: opt_arg(&args, "prNumber")?,
                    default_branch: opt_arg(&args, "defaultBranch")?,
                    head_repo: opt_arg(&args, "headRepo")?,
                    // The user's own project, like one made in the desktop
                    // window: no creator, and the form writes the pull
                    // request note itself.
                    created_by: None,
                    pr_note: None,
                },
            };
            // The desktop command's body: the rows, then the worktree and the
            // repo's setup actions in the background. Blocking (the store,
            // `gh`, and the `sq` probe), so it goes to the blocking pool.
            let app_handle = app_handle.clone();
            blocking_json(move || {
                crate::project_commands::create_project_and_setup(app_handle, store, request)
            })
            .await
        }
        "list_project_repos" => {
            let store = get_store(store_mutex)?;
            let project_id: String = arg(&args, "projectId")?;
            blocking_store_json(move || store.list_project_repos(&project_id)).await
        }
        // Every project's repos in one reply. Not a control command: a
        // control caller may be confined to one project, and reads projects
        // one at a time.
        "list_project_repos_by_project" => {
            let store = get_store(store_mutex)?;
            blocking_json(move || {
                crate::project_commands::list_project_repos_by_project_impl(&store)
            })
            .await
        }
        "list_recent_repos" => {
            let store = get_store(store_mutex)?;
            let limit: Option<usize> = opt_arg(&args, "limit")?;
            blocking_json(move || -> Result<_, String> {
                let repos = store
                    .list_recent_repos(limit.unwrap_or(10))
                    .map_err(|e| e.to_string())?;
                Ok(repos)
            })
            .await
        }
        "get_suggested_repos" => {
            let store = get_store(store_mutex)?;
            let project_id: String = arg(&args, "projectId")?;
            let limit: Option<usize> = opt_arg(&args, "limit")?;
            blocking_json(move || -> Result<_, String> {
                let repos = store
                    .get_suggested_repos_for_project(&project_id, limit.unwrap_or(5))
                    .map_err(|e| e.to_string())?;
                Ok(repos)
            })
            .await
        }
        "add_project_repo" => {
            let store = get_store(store_mutex)?;
            let (project_id, request) = match &caller {
                // As for `create_project`: a control caller's repository is
                // checked here, and its branch must be free in the project.
                DispatchCaller::Control(_) => {
                    let (project_id, ask) = control_project_args::add_project_repo(&args)?;
                    let request = crate::project_commands::control_add_repo_request(
                        Arc::clone(&store),
                        project_id.clone(),
                        ask,
                    )
                    .await?;
                    (project_id, request)
                }
                DispatchCaller::Web => (
                    arg(&args, "projectId")?,
                    crate::project_commands::AddProjectRepoRequest {
                        github_repo: arg(&args, "githubRepo")?,
                        branch_name: opt_arg(&args, "branchName")?,
                        subpath: opt_arg(&args, "subpath")?,
                        set_as_primary: opt_arg(&args, "setAsPrimary")?,
                        reason: None,
                        pr_number: opt_arg(&args, "prNumber")?,
                        default_branch: opt_arg(&args, "defaultBranch")?,
                        head_repo: opt_arg(&args, "headRepo")?,
                        // The form writes the pull request note itself.
                        pr_note: None,
                        refuse_branch_in_use: false,
                    },
                ),
            };

            // The desktop command's body: the rows, then the worktree and
            // setup actions, or the clone into the project's workspace, in
            // the background.
            let repo = crate::project_commands::add_project_repo_and_setup(
                app_handle.clone(),
                store,
                project_id,
                request,
            )
            .await?;
            Ok(serde_json::to_value(repo).unwrap())
        }
        "add_project_branch" => {
            let store = get_store(store_mutex)?;
            let (project_id, request) = match &caller {
                // As for `add_project_repo`: a control caller's branch is
                // resolved against the repository here, since no form
                // checked it.
                DispatchCaller::Control(_) => {
                    let (project_id, ask) = control_project_args::add_project_branch(&args)?;
                    let request = crate::project_commands::control_add_branch_request(
                        Arc::clone(&store),
                        project_id.clone(),
                        ask,
                    )
                    .await?;
                    (project_id, request)
                }
                DispatchCaller::Web => (
                    arg(&args, "projectId")?,
                    crate::project_commands::AddProjectBranchRequest {
                        project_repo_id: arg(&args, "projectRepoId")?,
                        branch_name: arg(&args, "branchName")?,
                        pr_number: opt_arg(&args, "prNumber")?,
                        default_branch: opt_arg(&args, "defaultBranch")?,
                        head_repo: opt_arg(&args, "headRepo")?,
                        // The form writes the pull request note itself.
                        pr_note: None,
                    },
                ),
            };

            // The desktop command's body: the branch row, then the worktree
            // and setup actions in the background. Blocking (the store and
            // `gh`), so it goes to the blocking pool.
            let app_handle = app_handle.clone();
            blocking_json(move || {
                crate::project_commands::add_project_branch_and_setup(
                    app_handle, store, project_id, request,
                )
            })
            .await
        }
        "clear_project_repo_reason" => {
            let store = get_store(store_mutex)?;
            let project_repo_id: String = arg(&args, "projectRepoId")?;
            blocking_json(move || -> Result<_, String> {
                store
                    .clear_project_repo_reason(&project_repo_id)
                    .map_err(|e| e.to_string())?;
                Ok(())
            })
            .await
        }
        "remove_project_repo" => {
            let project_id: String = arg(&args, "projectId")?;
            let project_repo_id: String = arg(&args, "projectRepoId")?;
            let services = crate::branch_teardown::TeardownServices {
                store: get_store(store_mutex)?,
                action_executor: Arc::clone(action_executor),
                action_registry: Arc::clone(action_registry),
                session_registry: Arc::clone(session_registry),
                app_handle: app_handle.clone(),
            };
            detached(crate::branch_teardown::remove_project_repo_impl(
                services,
                project_id,
                project_repo_id,
            ))
            .await?;
            Ok(Value::Null)
        }
        "rename_project" => {
            let store = get_store(store_mutex)?;
            let project_id: String = arg(&args, "projectId")?;
            let name: String = arg(&args, "name")?;
            blocking_json(move || {
                crate::project_commands::rename_project_impl(&store, &project_id, &name)
            })
            .await
        }
        "set_primary_project_repo" => {
            let store = get_store(store_mutex)?;
            let project_id: String = arg(&args, "projectId")?;
            let project_repo_id: String = arg(&args, "projectRepoId")?;
            blocking_json(move || -> Result<_, String> {
                let repo = store
                    .get_project_repo(&project_repo_id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("Project repo not found: {project_repo_id}"))?;
                store
                    .set_primary_project_repo(&project_id, &project_repo_id)
                    .map_err(|e| e.to_string())?;
                let project = store
                    .get_project(&project_id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("Project not found: {project_id}"))?;
                store
                    .update_project(
                        &project_id,
                        &project.name,
                        Some(&repo.github_repo),
                        &project.location,
                        repo.subpath.as_deref(),
                    )
                    .map_err(|e| e.to_string())?;
                Ok(())
            })
            .await
        }
        "delete_project" => {
            let id: String = arg(&args, "id")?;
            let services = crate::branch_teardown::TeardownServices {
                store: get_store(store_mutex)?,
                action_executor: Arc::clone(action_executor),
                action_registry: Arc::clone(action_registry),
                session_registry: Arc::clone(session_registry),
                app_handle: app_handle.clone(),
            };
            detached(crate::branch_teardown::delete_project_impl(services, id)).await?;
            Ok(Value::Null)
        }

        // =====================================================================
        // Tags (mirrors `tag_commands`)
        // =====================================================================
        "get_tag_state" => {
            let store = get_store(store_mutex)?;
            let caller = caller.clone();
            blocking_json(move || -> Result<_, String> {
                let state = store.get_tag_state().map_err(|e| e.to_string())?;
                let reach = control_scope::reach(&caller);
                let state = confine_tag_state(state, &reach);
                Ok(state)
            })
            .await
        }
        "create_tag_group" => {
            let store = get_store(store_mutex)?;
            let name: String = arg(&args, "name")?;
            let tags: Vec<store::NewTag> = arg(&args, "tags")?;
            blocking_json(move || -> Result<_, String> {
                let group = store
                    .create_tag_group(&name, &tags)
                    .map_err(|e| e.to_string())?;
                Ok(group)
            })
            .await
        }
        "rename_tag_group" => {
            let store = get_store(store_mutex)?;
            let group_id: String = arg(&args, "groupId")?;
            let name: String = arg(&args, "name")?;
            blocking_json(move || -> Result<_, String> {
                store
                    .rename_tag_group(&group_id, &name)
                    .map_err(|e| e.to_string())?;
                Ok(())
            })
            .await
        }
        "set_icon_tag_group" => {
            let store = get_store(store_mutex)?;
            let group_id: Option<String> = opt_arg(&args, "groupId")?;
            blocking_json(move || -> Result<_, String> {
                store
                    .set_icon_tag_group(group_id.as_deref())
                    .map_err(|e| e.to_string())?;
                Ok(())
            })
            .await
        }
        "set_tag_group_sidebar" => {
            let store = get_store(store_mutex)?;
            let group_id: String = arg(&args, "groupId")?;
            let shown: bool = arg(&args, "shown")?;
            blocking_json(move || -> Result<_, String> {
                store
                    .set_tag_group_sidebar(&group_id, shown)
                    .map_err(|e| e.to_string())?;
                Ok(())
            })
            .await
        }
        "reorder_tag_groups" => {
            let store = get_store(store_mutex)?;
            let group_ids: Vec<String> = arg(&args, "groupIds")?;
            blocking_json(move || -> Result<_, String> {
                store
                    .reorder_tag_groups(&group_ids)
                    .map_err(|e| e.to_string())?;
                Ok(())
            })
            .await
        }
        "delete_tag_group" => {
            let store = get_store(store_mutex)?;
            let group_id: String = arg(&args, "groupId")?;
            let mode: store::DeleteTagGroupMode = arg(&args, "mode")?;
            blocking_json(move || -> Result<_, String> {
                store
                    .delete_tag_group(&group_id, mode)
                    .map_err(|e| e.to_string())?;
                Ok(())
            })
            .await
        }
        "create_tag" => {
            let store = get_store(store_mutex)?;
            let new = store::NewTag {
                name: arg(&args, "name")?,
                color: opt_arg(&args, "color")?,
                icon: opt_arg(&args, "icon")?,
            };
            let group_id: Option<String> = opt_arg(&args, "groupId")?;
            let assign_project_id: Option<String> = opt_arg(&args, "assignProjectId")?;
            blocking_json(move || -> Result<_, String> {
                let tag = store
                    .create_tag(&new, group_id.as_deref(), assign_project_id.as_deref())
                    .map_err(|e| e.to_string())?;
                Ok(tag)
            })
            .await
        }
        "update_tag" => {
            let store = get_store(store_mutex)?;
            let tag_id: String = arg(&args, "tagId")?;
            let name: String = arg(&args, "name")?;
            let color: store::TagColor = arg(&args, "color")?;
            let icon: Option<String> = opt_arg(&args, "icon")?;
            blocking_json(move || -> Result<_, String> {
                store
                    .update_tag(&tag_id, &name, color, icon.as_deref())
                    .map_err(|e| e.to_string())?;
                Ok(())
            })
            .await
        }
        "move_tag" => {
            let store = get_store(store_mutex)?;
            let tag_id: String = arg(&args, "tagId")?;
            let group_id: Option<String> = opt_arg(&args, "groupId")?;
            let index: usize = arg(&args, "index")?;
            blocking_json(move || -> Result<_, String> {
                store
                    .move_tag(&tag_id, group_id.as_deref(), index)
                    .map_err(|e| e.to_string())?;
                Ok(())
            })
            .await
        }
        "delete_tag" => {
            let store = get_store(store_mutex)?;
            let tag_id: String = arg(&args, "tagId")?;
            blocking_json(move || -> Result<_, String> {
                store.delete_tag(&tag_id).map_err(|e| e.to_string())?;
                Ok(())
            })
            .await
        }
        "set_project_group_tag" => {
            let store = get_store(store_mutex)?;
            let project_id: String = arg(&args, "projectId")?;
            let group_id: String = arg(&args, "groupId")?;
            let tag_id: Option<String> = opt_arg(&args, "tagId")?;
            blocking_json(move || -> Result<_, String> {
                store
                    .set_project_group_tag(&project_id, &group_id, tag_id.as_deref())
                    .map_err(|e| e.to_string())?;
                Ok(())
            })
            .await
        }
        "set_project_tag_assigned" => {
            let store = get_store(store_mutex)?;
            let project_id: String = arg(&args, "projectId")?;
            let tag_id: String = arg(&args, "tagId")?;
            let assigned: bool = arg(&args, "assigned")?;
            blocking_json(move || -> Result<_, String> {
                store
                    .set_project_tag_assigned(&project_id, &tag_id, assigned)
                    .map_err(|e| e.to_string())?;
                Ok(())
            })
            .await
        }

        // =====================================================================
        // Repo badges
        // =====================================================================
        "get_all_repo_badges" => {
            let store = get_store(store_mutex)?;
            blocking_store_json(move || store.list_repo_badges()).await
        }
        "ensure_repo_badges" => {
            // Simplified version — just returns existing badges without AI generation
            let store = get_store(store_mutex)?;
            let repos: Vec<(String, String)> = arg(&args, "repos")?;
            blocking_store_json(move || {
                let mut result = Vec::new();
                for (github_repo, subpath) in &repos {
                    if let Some(badge) = store.get_repo_badge(github_repo, subpath)? {
                        result.push(badge);
                    } else {
                        let existing_badges = store.list_repo_badges()?;
                        let taken: Vec<String> = existing_badges
                            .iter()
                            .map(|b| b.short_name.clone())
                            .collect();
                        let short_name =
                            crate::store::fallback_short_name(github_repo, subpath, &taken);
                        let existing_hues = store.list_badge_hues()?;
                        let hue = crate::store::next_hue(&existing_hues);
                        let badge = crate::store::RepoBadge {
                            github_repo: github_repo.clone(),
                            subpath: subpath.to_string(),
                            short_name,
                            hue,
                            created_at: crate::store::now_timestamp(),
                            pinned: false,
                            pin_sort_order: None,
                            default_branch: None,
                        };
                        let _ = store.create_repo_badge(&badge);
                        if let Some(b) = store.get_repo_badge(github_repo, subpath)? {
                            result.push(b);
                        }
                    }
                }
                Ok(result)
            })
            .await
        }
        "update_repo_badge" => {
            let store = get_store(store_mutex)?;
            let github_repo: String = arg(&args, "githubRepo")?;
            let subpath: String = arg(&args, "subpath")?;
            let short_name: String = arg(&args, "shortName")?;
            let hue: f64 = arg(&args, "hue")?;
            blocking_json(move || -> Result<_, String> {
                store
                    .update_repo_badge(&github_repo, &subpath, &short_name, hue)
                    .map_err(|e| e.to_string())?;
                let badge = store
                    .get_repo_badge(&github_repo, &subpath)
                    .map_err(|e| e.to_string())?
                    .ok_or("Badge not found after update")?;
                Ok(badge)
            })
            .await
        }
        "delete_repo_badge" => {
            let store = get_store(store_mutex)?;
            let github_repo: String = arg(&args, "githubRepo")?;
            let subpath: String = arg(&args, "subpath")?;
            blocking_json(move || -> Result<_, String> {
                store
                    .delete_repo_badge(&github_repo, &subpath)
                    .map_err(|e| e.to_string())?;
                Ok(())
            })
            .await
        }

        // =====================================================================
        // Pinned repos
        // =====================================================================
        "pin_repo" => {
            let store = get_store(store_mutex)?;
            let github_repo: String = arg(&args, "githubRepo")?;
            let subpath: String = arg(&args, "subpath")?;
            // The backfill may ask `gh` or git for the default branch, so the
            // whole arm runs on the blocking pool.
            blocking_json(move || crate::pin_repo_impl(&store, &github_repo, &subpath)).await
        }
        "unpin_repo" => {
            let store = get_store(store_mutex)?;
            let github_repo: String = arg(&args, "githubRepo")?;
            let subpath: String = arg(&args, "subpath")?;
            blocking_json(move || -> Result<_, String> {
                store
                    .unpin_repo(&github_repo, &subpath)
                    .map_err(|e| e.to_string())?;
                Ok(())
            })
            .await
        }
        "reorder_pinned_repos" => {
            let store = get_store(store_mutex)?;
            let ordered_keys: Vec<(String, String)> = arg(&args, "orderedKeys")?;
            blocking_json(move || -> Result<_, String> {
                store
                    .reorder_pinned_repos(&ordered_keys)
                    .map_err(|e| e.to_string())?;
                Ok(())
            })
            .await
        }
        "list_repos_for_home" => {
            let store = get_store(store_mutex)?;
            // The read, and a stat per repo for its clone.
            blocking_store_json(move || {
                let badges = store.list_repos_for_home()?;
                let items: Vec<crate::RepoHomeItem> = badges
                    .into_iter()
                    .map(|badge| {
                        let has_local_clone = crate::paths::clone_path_for(&badge.github_repo)
                            .map(|p| p.join(".git").exists())
                            .unwrap_or(false);
                        crate::RepoHomeItem {
                            badge,
                            has_local_clone,
                        }
                    })
                    .collect();
                Ok(items)
            })
            .await
        }
        "set_repo_default_branch" => {
            let store = get_store(store_mutex)?;
            let github_repo: String = arg(&args, "githubRepo")?;
            let subpath: String = arg(&args, "subpath")?;
            let default_branch: String = arg(&args, "defaultBranch")?;
            blocking_json(move || -> Result<_, String> {
                store
                    .set_default_branch(&github_repo, &subpath, &default_branch)
                    .map_err(|e| e.to_string())?;
                Ok(())
            })
            .await
        }
        "detect_default_branch" => {
            let store = get_store(store_mutex)?;
            let github_repo: String = arg(&args, "githubRepo")?;
            let subpath: String = arg(&args, "subpath")?;
            blocking_json(move || {
                crate::detect_and_store_default_branch(&store, &github_repo, &subpath)
            })
            .await
        }
        "get_repo_default_branch_timeline" => {
            let store = get_store(store_mutex)?;
            let github_repo: String = arg(&args, "githubRepo")?;
            let subpath: String = arg(&args, "subpath")?;
            let limit: Option<usize> = opt_arg(&args, "limit")?;
            let result = tokio::task::spawn_blocking(store::caller::carrying(move || {
                let default_branch =
                    crate::detect_and_store_default_branch(&store, &github_repo, &subpath)?;
                let clone_path = crate::paths::clone_path_for(&github_repo)
                    .ok_or_else(|| "Cannot determine clone path".to_string())?;
                if !clone_path.join(".git").exists() {
                    return Err(format!(
                        "No local clone found for {github_repo}. Clone the repo first."
                    ));
                }
                let max_count = limit.unwrap_or(50);
                let origin_ref = format!("origin/{default_branch}");
                let limit_arg = format!("-{max_count}");
                let output = crate::git::cli_run(
                    &clone_path,
                    &[
                        "log",
                        &limit_arg,
                        crate::git::BRANCH_COMMIT_LOG_FORMAT,
                        &origin_ref,
                    ],
                )
                .map_err(|e| format!("Failed to get commits: {e}"))?;
                let commits: Vec<crate::CommitTimelineItem> = output
                    .lines()
                    .enumerate()
                    .filter_map(|(i, line)| {
                        let fields = crate::git::parse_branch_commit_line(line)?;
                        Some(crate::CommitTimelineItem {
                            id: None,
                            sha: fields.sha.to_string(),
                            short_sha: fields.short_sha.to_string(),
                            subject: fields.subject.to_string(),
                            author: fields.author.to_string(),
                            author_email: fields.author_email.to_string(),
                            // Committer time, as in the Tauri command this mirrors.
                            timestamp: fields.committer_timestamp,
                            sort_timestamp: fields.committer_timestamp,
                            order: (max_count - 1 - i) as i64,
                            session_id: None,
                            session_status: None,
                            completion_reason: None,
                            session_error_message: None,
                            pipeline_kind: None,
                            independent_phase: None,
                            session_provider: None,
                            resumes_conversation: false,
                            waits_on_branch: None,
                            rate_limit_resets_at: None,
                            rate_limit_kind: None,
                            will_auto_resume: false,
                            is_own_commit: false,
                        })
                    })
                    .collect();
                Ok(crate::RepoDefaultBranchTimeline {
                    commits,
                    default_branch,
                })
            }))
            .await
            .map_err(|e| format!("task failed: {e}"))??;
            Ok(serde_json::to_value(result).unwrap())
        }
        "clone_repo_locally" => {
            let store = get_store(store_mutex)?;
            let github_repo: String = arg(&args, "githubRepo")?;
            let github_repo_clone = github_repo.clone();
            let clone_path = tokio::task::spawn_blocking(store::caller::carrying(move || {
                crate::git::ensure_local_clone(&github_repo_clone).map_err(|e| e.to_string())
            }))
            .await
            .map_err(|e| format!("Clone task failed: {e}"))??;
            // Detect default branch
            let store_clone = std::sync::Arc::clone(&store);
            let github_repo_ref = github_repo.clone();
            let default_branch = tokio::task::spawn_blocking(store::caller::carrying(move || {
                let branch = crate::git::detect_default_branch_from_remote(&clone_path)
                    .unwrap_or_else(|_| "main".to_string());
                let badges = store_clone.list_repo_badges().unwrap_or_default();
                for badge in &badges {
                    if badge.github_repo == github_repo_ref && badge.default_branch.is_none() {
                        let _ = store_clone.set_default_branch(
                            &github_repo_ref,
                            &badge.subpath,
                            &branch,
                        );
                    }
                }
                branch
            }))
            .await
            .map_err(|e| format!("Default branch detection failed: {e}"))?;
            emit_to_all(app_handle, "repo-cloned", &github_repo);
            Ok(serde_json::to_value(default_branch).unwrap())
        }
        "get_repo_clone_path" => {
            let github_repo: String = arg(&args, "githubRepo")?;
            let path = crate::paths::clone_path_for(&github_repo)
                .ok_or_else(|| "Cannot determine clone path (no home directory)".to_string())?;
            Ok(serde_json::to_value(path.to_string_lossy().into_owned()).unwrap())
        }

        // =====================================================================
        // GitHub commands
        // =====================================================================
        "list_github_orgs" => blocking_json(crate::git::list_github_orgs).await,
        "list_github_repos" => {
            let owner: Option<String> = opt_arg(&args, "owner")?;
            blocking_json(move || crate::git::list_github_repos(owner.as_deref())).await
        }
        "list_user_repos" => {
            let limit: Option<u32> = opt_arg(&args, "limit")?;
            blocking_json(move || crate::git::list_user_repos(limit.unwrap_or(30))).await
        }
        "get_github_repo" => {
            let owner: String = arg(&args, "owner")?;
            let repo: String = arg(&args, "repo")?;
            blocking_json(move || crate::git::fetch_github_repo(&owner, &repo)).await
        }
        "search_github_repos" => {
            let query: String = arg(&args, "query")?;
            let owner: Option<String> = opt_arg(&args, "owner")?;
            blocking_json(move || crate::git::search_github_repos(&query, owner.as_deref())).await
        }
        "check_monorepo_modules" => {
            let github_repo: String = arg(&args, "githubRepo")?;
            blocking_json(move || crate::git::check_monorepo_modules(&github_repo)).await
        }
        "validate_subpath" => {
            let github_repo: String = arg(&args, "githubRepo")?;
            let subpath: String = arg(&args, "subpath")?;
            blocking_json(move || crate::git::validate_subpath_in_repo(&github_repo, &subpath))
                .await
        }
        "list_repo_directories" => {
            let github_repo: String = arg(&args, "githubRepo")?;
            let path: String = arg(&args, "path")?;
            blocking_json(move || crate::git::list_repo_directories(&github_repo, &path)).await
        }
        "list_git_branches" => {
            let github_repo: String = arg(&args, "githubRepo")?;
            blocking_json(move || crate::git::list_branches_for_repo(&github_repo)).await
        }
        "detect_default_branch_cmd" => {
            let github_repo: String = arg(&args, "githubRepo")?;
            blocking_json(move || crate::git::detect_default_branch_for_repo(&github_repo)).await
        }
        "prune_remote_refs" => {
            let github_repo: String = arg(&args, "githubRepo")?;
            blocking_json(move || crate::git::prune_remote_for_repo(&github_repo)).await
        }
        "check_existing_local_branch" => {
            let store = get_store(store_mutex)?;
            let project_id: String = arg(&args, "projectId")?;
            let branch_name: String = arg(&args, "branchName")?;
            blocking_json(move || {
                let branch_name = branch_name.trim();
                if branch_name.is_empty() {
                    return Ok(false);
                }
                let project = store
                    .get_project(&project_id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("Project not found: {project_id}"))?;
                let repo_path = project
                    .primary_repo()
                    .and_then(crate::paths::clone_path_for)
                    .filter(|p| p.exists());
                Ok::<_, String>(
                    repo_path
                        .map(|repo_path| {
                            crate::git::branch_exists(&repo_path, branch_name).unwrap_or(false)
                        })
                        .unwrap_or(false),
                )
            })
            .await
        }
        "get_pr_for_repo" => {
            let github_repo: String = arg(&args, "githubRepo")?;
            let pr_number: u64 = arg(&args, "prNumber")?;
            let pr = tauri::async_runtime::spawn_blocking(store::caller::carrying(move || {
                crate::git::github::get_pr_for_repo(&github_repo, pr_number)
                    .map_err(|e| e.to_string())
            }))
            .await
            .map_err(|e| e.to_string())??;
            Ok(serde_json::to_value(pr).unwrap())
        }
        "get_pr_for_branch" => {
            let github_repo: String = arg(&args, "githubRepo")?;
            let branch_name: String = arg(&args, "branchName")?;
            let pr = tauri::async_runtime::spawn_blocking(store::caller::carrying(move || {
                crate::git::github::get_pr_for_branch_for_repo(&github_repo, &branch_name)
                    .map_err(|e| e.to_string())
            }))
            .await
            .map_err(|e| e.to_string())??;
            Ok(serde_json::to_value(pr).unwrap())
        }
        "list_pull_requests" => {
            let github_repo: String = arg(&args, "githubRepo")?;
            let prs = tauri::async_runtime::spawn_blocking(store::caller::carrying(move || {
                crate::git::list_pull_requests_for_repo(&github_repo).map_err(|e| e.to_string())
            }))
            .await
            .map_err(|e| e.to_string())??;
            Ok(serde_json::to_value(prs).unwrap())
        }
        "get_parent_repo" => {
            let github_repo: String = arg(&args, "githubRepo")?;
            let parent = tauri::async_runtime::spawn_blocking(store::caller::carrying(move || {
                crate::git::github::get_parent_repo(&github_repo).map_err(|e| e.to_string())
            }))
            .await
            .map_err(|e| e.to_string())??;
            Ok(serde_json::to_value(parent).unwrap())
        }
        "list_issues" => {
            let github_repo: String = arg(&args, "githubRepo")?;
            let issues = tauri::async_runtime::spawn_blocking(store::caller::carrying(move || {
                crate::git::list_issues_for_repo(&github_repo).map_err(|e| e.to_string())
            }))
            .await
            .map_err(|e| e.to_string())??;
            Ok(serde_json::to_value(issues).unwrap())
        }
        "post_comment_to_github" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let pr_number: u64 = arg(&args, "prNumber")?;
            let comment: store::Comment = arg(&args, "comment")?;
            let result = crate::github_commands::post_comment_to_github_impl(
                store, branch_id, pr_number, comment,
            )
            .await?;
            Ok(serde_json::to_value(result).unwrap())
        }

        // =====================================================================
        // Branches
        // =====================================================================
        "get_branch" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            blocking_json(move || -> Result<_, String> {
                let branch = store.get_branch(&branch_id).map_err(|e| e.to_string())?;
                let enriched = match branch {
                    Some(branch) => {
                        let workdir = store
                            .get_workdir_for_branch(&branch.id)
                            .map_err(|e| e.to_string())?;
                        Some(crate::branches::to_branch_with_workdir_public(
                            branch,
                            workdir.map(|w| w.path),
                        ))
                    }
                    None => None,
                };
                Ok(enriched)
            })
            .await
        }
        "list_branches_for_project" => {
            let store = get_store(store_mutex)?;
            let project_id: String = arg(&args, "projectId")?;
            // The desktop command's list, commit counts included, so a
            // branch reads the same from this arm and from the all-projects
            // one below. An unknown project still lists nothing here.
            blocking_json(move || {
                crate::branches::project_branches_with_workdirs(&store, &project_id)
            })
            .await
        }
        // Every project's branches in one reply. Not a control command, as
        // for `list_project_repos_by_project`.
        "list_branches_by_project" => {
            let store = get_store(store_mutex)?;
            blocking_json(move || crate::project_commands::list_branches_by_project_impl(&store))
                .await
        }
        "create_branch" => {
            let store = get_store(store_mutex)?;
            let project_id: String = arg(&args, "projectId")?;
            let branch_name: String = arg(&args, "branchName")?;
            let base_branch: String = arg(&args, "baseBranch")?;
            let pr_number: Option<u64> = opt_arg(&args, "prNumber")?;
            let project_repo_id: Option<String> = opt_arg(&args, "projectRepoId")?;
            blocking_json(move || -> Result<_, String> {
                crate::project_transfer::ensure_project_not_transferring(&project_id)?;

                // The one write the desktop command makes, so a base is
                // stored as `origin/<name>` whichever way it was sent.
                let branch = crate::branches::create_row::create_branch_row(
                    &store,
                    crate::branches::create_row::NewBranchRow {
                        project_id: &project_id,
                        branch_name: &branch_name,
                        base_branch: &base_branch,
                        pr_number,
                        project_repo_id: project_repo_id.as_deref(),
                    },
                )?;
                let workdir = store.get_workdir_for_branch(&branch.id).ok().flatten();
                let enriched =
                    crate::branches::to_branch_with_workdir_public(branch, workdir.map(|w| w.path));
                Ok(enriched)
            })
            .await
        }
        "delete_branch" => {
            let id: String = arg(&args, "branchId")?;
            let services = crate::branch_teardown::TeardownServices {
                store: get_store(store_mutex)?,
                action_executor: Arc::clone(action_executor),
                action_registry: Arc::clone(action_registry),
                session_registry: Arc::clone(session_registry),
                app_handle: app_handle.clone(),
            };
            detached(crate::branch_teardown::delete_branch_impl(services, id)).await?;
            Ok(Value::Null)
        }
        "rename_branch" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let branch_name: String = arg(&args, "branchName")?;
            blocking_json(move || -> Result<(), String> {
                let branch = store
                    .get_branch(&branch_id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("Branch not found: {branch_id}"))?;
                // The web server never touches git, so the checkout's
                // upstream — where the branch pushes — is untouched by
                // construction; only the stored name (and the project-repo
                // row) moves.
                crate::branches::record_branch_rename(&store, &branch, &branch_name)
            })
            .await
        }
        "move_branch" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let target_project_id: String = arg(&args, "targetProjectId")?;
            let moved = crate::branches::move_branch_impl(
                &store,
                action_executor,
                action_registry,
                &branch_id,
                &target_project_id,
            )
            .await?;
            Ok(serde_json::to_value(moved).unwrap())
        }
        "get_project_transfer_preflight" => {
            let store = get_store(store_mutex)?;
            let project_id: String = arg(&args, "projectId")?;
            let preflight =
                crate::project_transfer::get_project_transfer_preflight_impl(store, project_id)
                    .await?;
            Ok(serde_json::to_value(preflight).unwrap())
        }
        "start_project_transfer_preflight" => {
            let store = get_store(store_mutex)?;
            let project_id: String = arg(&args, "projectId")?;
            let scan_id: String = arg(&args, "scanId")?;
            crate::project_transfer::start_project_transfer_preflight_impl(
                store,
                app_handle.clone(),
                project_id,
                scan_id,
            )
            .await?;
            Ok(serde_json::Value::Null)
        }
        "cancel_project_transfer_preflight" => {
            let scan_id: String = arg(&args, "scanId")?;
            Ok(serde_json::Value::Bool(
                crate::project_transfer::cancel_project_transfer_preflight_impl(&scan_id),
            ))
        }
        "transfer_project" => {
            let store = get_store(store_mutex)?;
            let project_id: String = arg(&args, "projectId")?;
            // The way the client's preflight showed the project going.
            let direction: crate::project_transfer::TransferDirection = arg(&args, "direction")?;
            let include_uncommitted: bool = arg(&args, "includeUncommitted")?;
            // Optional, so a client from before ignored files could move
            // still transfers (without them).
            let include_ignored: bool = opt_arg(&args, "includeIgnored")?.unwrap_or(false);
            // Detached: the transfer writes workspace statuses and the
            // project's location, and must finish (or roll back) whether or
            // not the client is still waiting.
            let result = detached(crate::project_transfer::transfer_project_impl(
                store,
                app_handle.clone(),
                Arc::clone(action_executor),
                Arc::clone(action_registry),
                project_id,
                direction,
                crate::project_transfer::TransferOptions {
                    include_uncommitted,
                    include_ignored,
                },
            ))
            .await?;
            Ok(serde_json::to_value(result).unwrap())
        }
        "cancel_project_transfer" => {
            let project_id: String = arg(&args, "projectId")?;
            Ok(
                serde_json::to_value(crate::project_transfer::cancel_project_transfer(project_id))
                    .unwrap(),
            )
        }
        "list_transferring_projects" => Ok(serde_json::to_value(
            crate::project_transfer::list_transferring_projects(),
        )
        .unwrap()),
        "get_blox_env" => Ok(serde_json::to_value(std::env::var("BLOX_ENV").ok()).unwrap()),
        // =====================================================================
        // Workspace / Blox commands (Tier 3)
        // =====================================================================
        "get_workspace_info" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            blocking_json(move || {
                let branch = store
                    .get_branch(&branch_id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("Branch not found: {branch_id}"))?;
                let ws_name = branch
                    .workspace_name
                    .ok_or("Branch is not a remote workspace branch")?;
                crate::blox::ws_info(&ws_name).map_err(|e| e.to_string())
            })
            .await
        }
        "poll_workspace_status" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let result =
                crate::workspace_setup::poll::poll_workspace_status(&store, app_handle, &branch_id)
                    .await?;
            Ok(serde_json::to_value(result).unwrap())
        }
        "poll_all_workspace_statuses" => {
            let store = get_store(store_mutex)?;
            let branch_ids: Vec<String> = arg(&args, "branchIds")?;
            let results = crate::workspace_setup::poll::poll_all_workspace_statuses(
                &store,
                app_handle,
                &branch_ids,
            )
            .await?;
            Ok(serde_json::to_value(results).unwrap())
        }
        "setup_worktree" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let result =
                crate::branches::setup_worktree_impl(store, app_handle.clone(), branch_id).await?;
            Ok(serde_json::to_value(result).unwrap())
        }
        "setup_worktree_and_run_prerun" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let provider: Option<String> = opt_arg(&args, "provider")?;
            let app_handle = app_handle.clone();

            // Detached so prerun is still kicked off when the client goes away
            // while the worktree is being set up.
            let result = detached(async move {
                let result = crate::branches::setup_worktree_impl(
                    Arc::clone(&store),
                    app_handle.clone(),
                    branch_id.clone(),
                )
                .await?;

                // Prerun runs detached: this is an HTTP request with no timeout
                // layer in front of it, and prerun can take minutes.
                crate::branches::spawn_prerun_actions(
                    store,
                    app_handle,
                    branch_id,
                    provider,
                    "setup_worktree_and_run_prerun",
                );
                Ok(result)
            })
            .await?;

            Ok(serde_json::to_value(result).unwrap())
        }
        "setup_worktree_from_pr" => {
            let store = get_store(store_mutex)?;
            let project_id: String = arg(&args, "projectId")?;
            let pr_number: u64 = arg(&args, "prNumber")?;
            let head_ref: String = arg(&args, "headRef")?;
            let base_ref: String = arg(&args, "baseRef")?;
            let project_repo_id: Option<String> = opt_arg(&args, "projectRepoId")?;
            let result = crate::branches::setup_worktree_from_pr_impl(
                store,
                project_id,
                pr_number,
                head_ref,
                base_ref,
                project_repo_id,
            )
            .await?;
            Ok(serde_json::to_value(result).unwrap())
        }
        "create_remote_branch" => {
            let store = get_store(store_mutex)?;
            let project_id: String = arg(&args, "projectId")?;
            let branch_name: String = arg(&args, "branchName")?;
            let base_branch: Option<String> = opt_arg(&args, "baseBranch")?;
            let workspace_name: String = arg(&args, "workspaceName")?;
            let project_repo_id: Option<String> = opt_arg(&args, "projectRepoId")?;
            let result = crate::branches::create_remote_branch_impl(
                store,
                project_id,
                branch_name,
                base_branch,
                workspace_name,
                project_repo_id,
            )
            .await?;
            Ok(serde_json::to_value(result).unwrap())
        }
        "start_workspace" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            // Only asks: the run it starts or joins is its own task.
            crate::workspace_setup::request_branch_setup(app_handle, &store, &branch_id)?;
            Ok(Value::Null)
        }
        "get_workspace_setup_errors" => {
            let errors = crate::workspace_setup::failures::get_workspace_setup_errors();
            Ok(serde_json::to_value(errors).unwrap())
        }
        "resume_workspace" => {
            let store = get_store(store_mutex)?;
            let workspace_name: String = arg(&args, "workspaceName")?;
            crate::project_transfer::ensure_workspace_not_transferring(&workspace_name)?;
            let app_handle = app_handle.clone();
            detached(async move {
                let branch_ids =
                    crate::branches::resume_workspace_impl(&store, &app_handle, &workspace_name)
                        .await?;
                Ok(serde_json::to_value(branch_ids).unwrap())
            })
            .await
        }

        // =====================================================================
        // Actions (repo actions CRUD)
        // =====================================================================
        "list_project_actions" => {
            let store = get_store(store_mutex)?;
            let project_id: String = arg(&args, "projectId")?;
            let project_repo_id: Option<String> = opt_arg(&args, "projectRepoId")?;
            blocking_json(move || -> Result<_, String> {
                let context = if let Some(repo_id) = project_repo_id {
                    let repo = store
                        .get_project_repo(&repo_id)
                        .map_err(|e| e.to_string())?
                        .ok_or_else(|| format!("Project repo not found: {repo_id}"))?;
                    store
                        .get_or_create_action_context(&repo.github_repo, repo.subpath.as_deref())
                        .map_err(|e| e.to_string())?
                } else {
                    let project = store
                        .get_project(&project_id)
                        .map_err(|e| e.to_string())?
                        .ok_or_else(|| format!("Project not found: {project_id}"))?;
                    let repo = project
                        .primary_repo()
                        .ok_or("Project has no repository attached")?;
                    store
                        .get_or_create_action_context(repo, project.subpath.as_deref())
                        .map_err(|e| e.to_string())?
                };
                let actions = store
                    .list_repo_actions(&context.id)
                    .map_err(|e| e.to_string())?;
                Ok(actions)
            })
            .await
        }
        "update_project_action" => {
            let store = get_store(store_mutex)?;
            let action_id: String = arg(&args, "actionId")?;
            let name: String = arg(&args, "name")?;
            let command_str: String = arg(&args, "command")?;
            let action_type: String = arg(&args, "actionType")?;
            let sort_order: i32 = arg(&args, "sortOrder")?;
            let pinned: bool = arg(&args, "pinned")?;
            let icon: Option<String> = opt_arg(&args, "icon")?;
            blocking_json(move || -> Result<_, String> {
                let action = store
                    .get_repo_action(&action_id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("Action not found: {action_id}"))?;
                let updated = crate::store::models::RepoAction {
                    id: action.id,
                    context_id: action.context_id,
                    name,
                    command: command_str,
                    action_type: builderbot_actions::ActionType::parse(&action_type)
                        .ok_or_else(|| format!("Invalid action type: {action_type}"))?,
                    sort_order,
                    run_detection_mode: action.run_detection_mode,
                    pinned,
                    icon,
                    created_at: action.created_at,
                    updated_at: crate::store::now_timestamp(),
                };
                store
                    .update_repo_action(&updated)
                    .map_err(|e| e.to_string())?;
                Ok(())
            })
            .await
        }
        "delete_project_action" => {
            let store = get_store(store_mutex)?;
            let action_id: String = arg(&args, "actionId")?;
            blocking_json(move || -> Result<_, String> {
                store
                    .delete_repo_action(&action_id)
                    .map_err(|e| e.to_string())?;
                Ok(())
            })
            .await
        }
        "list_action_contexts" => {
            let store = get_store(store_mutex)?;
            blocking_json(move || -> Result<_, String> {
                let contexts = store.list_action_contexts().map_err(|e| e.to_string())?;
                Ok(contexts)
            })
            .await
        }
        "list_repo_actions" => {
            let store = get_store(store_mutex)?;
            let github_repo: String = arg(&args, "githubRepo")?;
            let subpath: Option<String> = opt_arg(&args, "subpath")?;
            blocking_json(move || -> Result<_, String> {
                let context = store
                    .get_or_create_action_context(&github_repo, subpath.as_deref())
                    .map_err(|e| e.to_string())?;
                let actions = store
                    .list_repo_actions(&context.id)
                    .map_err(|e| e.to_string())?;
                Ok(actions)
            })
            .await
        }
        "list_all_repo_actions" => {
            let store = get_store(store_mutex)?;
            blocking_store_json(move || store.list_all_repo_actions()).await
        }
        "create_repo_action" => {
            let store = get_store(store_mutex)?;
            let github_repo: String = arg(&args, "githubRepo")?;
            let subpath: Option<String> = opt_arg(&args, "subpath")?;
            let name: String = arg(&args, "name")?;
            let command_str: String = arg(&args, "command")?;
            let action_type: String = arg(&args, "actionType")?;
            let sort_order: i32 = arg(&args, "sortOrder")?;
            let pinned: bool = arg(&args, "pinned")?;
            let icon: Option<String> = opt_arg(&args, "icon")?;
            blocking_json(move || -> Result<_, String> {
                let context = store
                    .get_or_create_action_context(&github_repo, subpath.as_deref())
                    .map_err(|e| e.to_string())?;
                let parsed_type = builderbot_actions::ActionType::parse(&action_type)
                    .ok_or_else(|| format!("Invalid action type: {action_type}"))?;
                let action = crate::store::models::RepoAction::new(
                    context.id,
                    name,
                    command_str,
                    parsed_type,
                    sort_order,
                )
                .with_pinned(pinned)
                .with_icon(icon);
                store
                    .create_repo_action(&action)
                    .map_err(|e| e.to_string())?;
                Ok(action)
            })
            .await
        }
        "delete_all_repo_actions" => {
            let store = get_store(store_mutex)?;
            let context_id: String = arg(&args, "contextId")?;
            blocking_json(move || -> Result<_, String> {
                store
                    .delete_all_repo_actions(&context_id)
                    .map_err(|e| e.to_string())?;
                Ok(())
            })
            .await
        }
        "delete_action_context" => {
            let store = get_store(store_mutex)?;
            let context_id: String = arg(&args, "contextId")?;
            blocking_json(move || -> Result<_, String> {
                store
                    .delete_action_context(&context_id)
                    .map_err(|e| e.to_string())?;
                Ok(())
            })
            .await
        }

        // =====================================================================
        // Action execution commands
        // =====================================================================
        "detect_repo_actions" => {
            let store = get_store(store_mutex)?;
            let github_repo: String = arg(&args, "githubRepo")?;
            let subpath: Option<String> = opt_arg(&args, "subpath")?;
            let provider: Option<String> = opt_arg(&args, "provider")?;
            let actions = crate::actions::commands::detect_repo_actions_impl(
                github_repo,
                subpath,
                provider,
                app_handle.clone(),
                store,
            )
            .await?;
            Ok(serde_json::to_value(actions).unwrap())
        }
        "run_branch_action" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let action_id: String = arg(&args, "actionId")?;
            let provider: Option<String> = opt_arg(&args, "provider")?;
            let execution_id = crate::actions::commands::run_branch_action_impl(
                branch_id,
                action_id,
                provider,
                app_handle.clone(),
                store,
                Arc::clone(action_executor),
                Arc::clone(action_registry),
            )
            .await?;
            Ok(serde_json::to_value(execution_id).unwrap())
        }
        "run_repo_action" => {
            let store = get_store(store_mutex)?;
            let github_repo: String = arg(&args, "githubRepo")?;
            let subpath: Option<String> = opt_arg(&args, "subpath")?;
            let action_id: String = arg(&args, "actionId")?;
            let provider: Option<String> = opt_arg(&args, "provider")?;
            let execution_id = crate::actions::commands::run_repo_action_impl(
                github_repo,
                subpath,
                action_id,
                provider,
                app_handle.clone(),
                store,
                Arc::clone(action_executor),
                Arc::clone(action_registry),
            )
            .await?;
            Ok(serde_json::to_value(execution_id).unwrap())
        }
        "stop_branch_action" => {
            let execution_id: String = arg(&args, "executionId")?;
            crate::actions::commands::stop_branch_action_impl(execution_id, action_executor)?;
            Ok(Value::Null)
        }
        "get_running_branch_actions" => {
            let branch_id: String = arg(&args, "branchId")?;
            let actions = crate::actions::commands::get_running_branch_actions_impl(
                branch_id,
                action_executor,
                action_registry,
            )?;
            Ok(serde_json::to_value(actions).unwrap())
        }
        "get_all_running_actions" => {
            let actions = crate::actions::commands::get_all_running_actions_impl(
                action_executor,
                action_registry,
            )?;
            Ok(serde_json::to_value(actions).unwrap())
        }
        "get_action_output_buffer" => {
            let execution_id: String = arg(&args, "executionId")?;
            let output = crate::actions::commands::get_action_output_buffer_impl(
                execution_id,
                action_executor,
            )?;
            Ok(serde_json::to_value(output).unwrap())
        }
        "clear_action_execution" => {
            let execution_id: String = arg(&args, "executionId")?;
            let cleared = crate::actions::commands::clear_action_execution_impl(
                execution_id,
                action_executor,
            )?;
            Ok(serde_json::to_value(cleared).unwrap())
        }
        "run_prerun_actions" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let provider: Option<String> = opt_arg(&args, "provider")?;
            let execution_ids = crate::actions::commands::run_prerun_actions_impl(
                branch_id,
                provider,
                app_handle.clone(),
                store,
                Arc::clone(action_executor),
                Arc::clone(action_registry),
            )
            .await?;
            Ok(serde_json::to_value(execution_ids).unwrap())
        }
        "get_run_phase" => {
            let execution_id: String = arg(&args, "executionId")?;
            let phase =
                crate::actions::commands::get_run_phase_impl(action_registry, execution_id)?;
            Ok(serde_json::to_value(phase).unwrap())
        }
        "update_run_detection_mode" => {
            let store = get_store(store_mutex)?;
            let action_id: String = arg(&args, "actionId")?;
            let mode: builderbot_actions::RunDetectionMode = arg(&args, "mode")?;
            blocking_json(move || {
                crate::actions::commands::update_run_detection_mode_impl(store, action_id, mode)
            })
            .await
        }

        // =====================================================================
        // Timeline
        // =====================================================================
        "get_branch_timeline" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let timeline =
                tauri::async_runtime::spawn_blocking(store::caller::carrying(move || {
                    crate::timeline::build_branch_timeline_public(&store, &branch_id)
                }))
                .await
                .map_err(|e| format!("Timeline task failed: {e}"))??;
            Ok(serde_json::to_value(timeline).unwrap())
        }
        "get_project_timeline" => {
            let store = get_store(store_mutex)?;
            let project_id: String = arg(&args, "projectId")?;
            let timeline =
                tauri::async_runtime::spawn_blocking(store::caller::carrying(move || {
                    crate::timeline::build_project_timeline(&store, &project_id)
                }))
                .await
                .map_err(|e| format!("Project timeline task failed: {e}"))??;
            Ok(serde_json::to_value(timeline).unwrap())
        }
        "refresh_branch_git_state" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let force: Option<bool> = opt_arg(&args, "force")?;
            let app = app_handle.clone();
            tauri::async_runtime::spawn_blocking(store::caller::carrying(move || {
                crate::timeline::refresh_branch_git_state_impl(&app, &store, &branch_id, force)
            }))
            .await
            .map_err(|e| format!("Git state refresh task failed: {e}"))??;
            Ok(Value::Null)
        }
        "list_parent_branch_commits" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let commits =
                tauri::async_runtime::spawn_blocking(store::caller::carrying(move || {
                    crate::timeline::list_parent_branch_commits_impl(&store, &branch_id)
                }))
                .await
                .map_err(|e| format!("List parent branch commits task failed: {e}"))??;
            Ok(serde_json::to_value(commits).unwrap())
        }
        "pull_or_queue_branch" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            // Returns the queued session id, or null when the pull ran now.
            let queued_session_id = detached(crate::prs::pull_or_queue_branch_for_branch(
                store,
                Arc::clone(session_registry),
                app_handle.clone(),
                branch_id,
            ))
            .await?;
            Ok(serde_json::to_value(queued_session_id).unwrap())
        }
        "reset_branch_to_remote" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            tauri::async_runtime::spawn_blocking(store::caller::carrying(move || {
                crate::timeline::reset_branch_to_remote_impl(&store, &branch_id)
            }))
            .await
            .map_err(|e| format!("Reset task failed: {e}"))??;
            Ok(Value::Null)
        }
        "get_worktree_changes_preview" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let preview =
                tauri::async_runtime::spawn_blocking(store::caller::carrying(move || {
                    crate::timeline::get_worktree_changes_preview_impl(&store, &branch_id)
                }))
                .await
                .map_err(|e| format!("Worktree preview task failed: {e}"))??;
            Ok(serde_json::to_value(preview).unwrap())
        }
        "discard_worktree_changes" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let expected_preview: Option<crate::timeline::WorktreeChangesPreview> =
                opt_arg(&args, "expectedPreview")?;
            tauri::async_runtime::spawn_blocking(store::caller::carrying(move || {
                crate::timeline::discard_worktree_changes_impl(&store, &branch_id, expected_preview)
            }))
            .await
            .map_err(|e| format!("Discard task failed: {e}"))??;
            Ok(Value::Null)
        }

        // =====================================================================
        // Notes
        // =====================================================================
        "create_note" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let title: String = arg(&args, "title")?;
            let content: String = arg(&args, "content")?;
            let subtype: Option<String> = opt_arg(&args, "subtype")?;
            blocking_json(move || {
                crate::note_commands::create_standalone_note(
                    &store, &branch_id, &title, &content, subtype,
                )
            })
            .await
        }
        "update_note" => {
            let store = get_store(store_mutex)?;
            let note_id: String = arg(&args, "noteId")?;
            let title: String = arg(&args, "title")?;
            let content: String = arg(&args, "content")?;
            blocking_json(move || {
                crate::note_commands::update_note_impl(&store, &note_id, &title, &content)
            })
            .await
        }
        "delete_note" => {
            let store = get_store(store_mutex)?;
            let note_id: String = arg(&args, "noteId")?;
            let delete_session_flag: Option<bool> = opt_arg(&args, "deleteSession")?;
            let app_handle = app_handle.clone();
            // The media cleanup scans the note and message tables per image.
            blocking_json(move || {
                crate::note_commands::delete_note_impl(
                    &store,
                    &app_handle,
                    &note_id,
                    delete_session_flag.unwrap_or(false),
                )
            })
            .await
        }
        "get_note" => {
            let store = get_store(store_mutex)?;
            let note_id: String = arg(&args, "noteId")?;
            blocking_json(move || -> Result<_, String> {
                let note = store.get_note(&note_id).map_err(|e| e.to_string())?;
                let item = note.map(|n| crate::note_commands::note_to_timeline_item(&store, n));
                Ok(item)
            })
            .await
        }
        "get_note_previous_version" => {
            let store = get_store(store_mutex)?;
            let note_id: String = arg(&args, "noteId")?;
            blocking_store_json(move || store.get_previous_note_version(&note_id)).await
        }
        "set_note_read" => {
            let store = get_store(store_mutex)?;
            let note_id: String = arg(&args, "noteId")?;
            let read: bool = arg(&args, "read")?;
            blocking_store_json(move || store.set_note_read(&note_id, read)).await
        }
        "list_child_notes" => {
            let store = get_store(store_mutex)?;
            let parent_project_note_id: String = arg(&args, "parentProjectNoteId")?;
            blocking_json(move || -> Result<_, String> {
                let notes = store
                    .list_child_notes(&parent_project_note_id)
                    .map_err(|e| e.to_string())?;
                let items: Vec<crate::NoteTimelineItem> = notes
                    .into_iter()
                    .map(|n| crate::note_commands::note_to_timeline_item(&store, n))
                    .collect();
                Ok(items)
            })
            .await
        }
        "create_project_note" => {
            let store = get_store(store_mutex)?;
            let project_id: String = arg(&args, "projectId")?;
            let title: String = arg(&args, "title")?;
            let content: String = arg(&args, "content")?;
            blocking_json(move || -> Result<_, String> {
                let note = crate::store::ProjectNote::new(&project_id, &title, &content);
                store
                    .create_project_note(&note)
                    .map_err(|e| e.to_string())?;
                Ok(note)
            })
            .await
        }
        "list_project_notes" => {
            let store = get_store(store_mutex)?;
            let project_id: String = arg(&args, "projectId")?;
            blocking_store_json(move || store.list_project_notes_with_status(&project_id)).await
        }
        "get_project_search_index" => {
            let store = get_store(store_mutex)?;
            blocking_store_json(move || store.list_project_search_items()).await
        }
        "get_project_activity" => {
            let store = get_store(store_mutex)?;
            blocking_store_json(move || store.list_project_activity()).await
        }
        "get_project_note" => {
            let store = get_store(store_mutex)?;
            let project_note_id: String = arg(&args, "projectNoteId")?;
            blocking_json(move || -> Result<_, String> {
                let note = store
                    .get_project_note_with_status(&project_note_id)
                    .map_err(|e| e.to_string())?;
                Ok(note)
            })
            .await
        }
        "get_project_note_by_session" => {
            let store = get_store(store_mutex)?;
            let session_id: String = arg(&args, "sessionId")?;
            blocking_json(move || -> Result<_, String> {
                let note = store
                    .get_project_note_by_session_with_status(&session_id)
                    .map_err(|e| e.to_string())?;
                Ok(note)
            })
            .await
        }
        "get_branch_note_by_session" => {
            let store = get_store(store_mutex)?;
            let session_id: String = arg(&args, "sessionId")?;
            blocking_json(move || -> Result<_, String> {
                let note = store
                    .get_note_by_session(&session_id)
                    .map_err(|e| e.to_string())?;
                Ok(note)
            })
            .await
        }
        "set_project_note_read" => {
            let store = get_store(store_mutex)?;
            let project_note_id: String = arg(&args, "projectNoteId")?;
            let read: bool = arg(&args, "read")?;
            blocking_json(move || -> Result<_, String> {
                let note = store
                    .set_project_note_read(&project_note_id, read)
                    .map_err(|e| e.to_string())?;
                Ok(note)
            })
            .await
        }
        "delete_project_note" => {
            let store = get_store(store_mutex)?;
            let note_id: String = arg(&args, "noteId")?;
            let registry = Arc::clone(session_registry);
            let app_handle = app_handle.clone();
            blocking_json(move || {
                crate::note_commands::delete_project_note_impl(
                    &store,
                    &registry,
                    &app_handle,
                    &note_id,
                )
            })
            .await
        }

        "get_note_repo" => {
            let store = get_store(store_mutex)?;
            let note_id: String = arg(&args, "noteId")?;
            blocking_json(move || -> Result<_, String> {
                let repo = crate::note_transfer::branch_note_repo(&store, &note_id)?;
                Ok(repo)
            })
            .await
        }
        // The four note transfers. Their bodies are in `note_transfer_arms`,
        // where they can be run under test; all an arm adds is the app's own
        // repo-adding step.
        "move_note_to_project" | "copy_note_to_project" => {
            let store = get_store(store_mutex)?;
            note_transfer_arms::branch_note(&store, command, &args, &caller, |project_id, key| {
                crate::note_transfer::add_repo_to_project(
                    app_handle.clone(),
                    Arc::clone(&store),
                    project_id,
                    key,
                )
            })
            .await
        }
        "move_project_note_to_project" | "copy_project_note_to_project" => {
            let store = get_store(store_mutex)?;
            note_transfer_arms::project_note(&store, command, &args, &caller, |project_id, key| {
                crate::note_transfer::add_repo_to_project(
                    app_handle.clone(),
                    Arc::clone(&store),
                    project_id,
                    key,
                )
            })
            .await
        }

        // =====================================================================
        // Images
        // =====================================================================
        "create_image" => {
            // Web callers never reach this arm (`web_caller_rejection` — a
            // filesystem path is only valid same-host); what remains is the
            // control surface, whose args are pinned so it can never create
            // a UI-invisible image.
            let (branch_id, project_id, file_path) = control_create_image_args(&args)?;
            let store = get_store(store_mutex)?;
            let app_handle = app_handle.clone();
            // Reading and validating the file (a 50 MB PDF, say) is not
            // runtime-worker work; the event goes out from the same closure
            // so it follows the write it announces.
            blocking_json(move || {
                let image = crate::image_commands::create_image_impl(
                    store,
                    Some(branch_id),
                    project_id,
                    file_path,
                    Some(false),
                )?;
                crate::image_commands::emit_image_created(&app_handle, &image);
                Ok::<_, String>(image)
            })
            .await
        }
        "create_image_from_data" => {
            let store = get_store(store_mutex)?;
            let branch_id: Option<String> = opt_arg(&args, "branchId")?;
            let project_id: String = arg(&args, "projectId")?;
            let filename: String = arg(&args, "filename")?;
            let mime_type: String = arg(&args, "mimeType")?;
            let data: String = arg(&args, "data")?;
            let pending: Option<bool> = opt_arg(&args, "pending")?;
            let image = tauri::async_runtime::spawn_blocking(store::caller::carrying(move || {
                crate::image_commands::create_image_from_data_impl(
                    store, branch_id, project_id, filename, mime_type, data, pending,
                )
            }))
            .await
            .map_err(|e| format!("Image task failed: {e}"))??;
            crate::image_commands::emit_image_created(app_handle, &image);
            Ok(serde_json::to_value(image).unwrap())
        }
        "get_image_path" => {
            let store = get_store(store_mutex)?;
            let image_id: String = arg(&args, "imageId")?;
            blocking_json(move || -> Result<_, String> {
                let image = store
                    .get_image(&image_id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("Image not found: {image_id}"))?;
                let path = crate::store::images::image_file_path(
                    &image.project_id,
                    &image.id,
                    &image.filename,
                )
                .map_err(|e| e.to_string())?;
                Ok(path.to_string_lossy().to_string())
            })
            .await
        }
        "get_image_data" => {
            let store = get_store(store_mutex)?;
            let image_id: String = arg(&args, "imageId")?;
            blocking_json(move || -> Result<_, String> {
                let image = store
                    .get_image(&image_id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("Image not found: {image_id}"))?;
                let path = crate::store::images::image_file_path(
                    &image.project_id,
                    &image.id,
                    &image.filename,
                )
                .map_err(|e| e.to_string())?;
                let bytes =
                    std::fs::read(&path).map_err(|e| format!("Failed to read image: {e}"))?;
                use base64::Engine;
                let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
                let data_url = format!("data:{};base64,{}", image.mime_type, encoded);
                Ok(data_url)
            })
            .await
        }
        "read_image_file" => {
            let file_path: String = arg(&args, "filePath")?;
            blocking_json(move || crate::image_commands::read_image_file_impl(file_path)).await
        }
        "delete_image" => {
            let store = get_store(store_mutex)?;
            let image_id: String = arg(&args, "imageId")?;
            blocking_json(move || crate::image_commands::delete_image_impl(&store, &image_id)).await
        }
        "get_attachment_thumbnail" => {
            let store = get_store(store_mutex)?;
            let image_id: String = arg(&args, "imageId")?;
            let thumbnail =
                tauri::async_runtime::spawn_blocking(store::caller::carrying(move || {
                    crate::image_commands::attachment_thumbnail_impl(&store, &image_id)
                }))
                .await
                .map_err(|e| format!("Thumbnail task failed: {e}"))??;
            Ok(serde_json::to_value(thumbnail).unwrap())
        }
        "list_branch_images" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            blocking_json(move || -> Result<_, String> {
                let images = store
                    .list_images_for_branch(&branch_id)
                    .map_err(|e| e.to_string())?;
                Ok(images)
            })
            .await
        }
        "get_media_dimensions" => {
            let store = get_store(store_mutex)?;
            let image_ids: Vec<String> = arg(&args, "imageIds")?;
            let dimensions =
                tauri::async_runtime::spawn_blocking(store::caller::carrying(move || {
                    crate::image_commands::media_dimensions_impl(&store, &image_ids)
                }))
                .await
                .map_err(|e| format!("Dimensions task failed: {e}"))?;
            Ok(serde_json::to_value(dimensions).unwrap())
        }

        // =====================================================================
        // Timeline delete commands
        // =====================================================================
        "delete_review" => {
            let store = get_store(store_mutex)?;
            let review_id: String = arg(&args, "reviewId")?;
            let delete_session_flag: Option<bool> = opt_arg(&args, "deleteSession")?;
            let app_handle = app_handle.clone();
            blocking_json(move || {
                crate::timeline::delete_review_impl(
                    &store,
                    &app_handle,
                    &review_id,
                    delete_session_flag.unwrap_or(false),
                )
            })
            .await
        }
        "delete_pending_commit" => {
            let store = get_store(store_mutex)?;
            let commit_id: String = arg(&args, "commitId")?;
            let delete_session_flag: Option<bool> = opt_arg(&args, "deleteSession")?;
            let registry = Arc::clone(session_registry);
            let app_handle = app_handle.clone();
            blocking_json(move || {
                crate::timeline::delete_pending_commit_impl(
                    &store,
                    &registry,
                    &app_handle,
                    &commit_id,
                    delete_session_flag.unwrap_or(false),
                )
            })
            .await
        }
        "delete_commit" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let commit_sha: String = arg(&args, "commitSha")?;
            let delete_session_flag: Option<bool> = opt_arg(&args, "deleteSession")?;
            let registry = Arc::clone(session_registry);
            crate::timeline::delete_commit_impl(
                registry,
                store,
                branch_id,
                commit_sha,
                delete_session_flag,
            )
            .await?;
            Ok(Value::Null)
        }

        // =====================================================================
        // Diff commands
        // =====================================================================
        "get_diff_files" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let commit_sha: Option<String> = opt_arg(&args, "commitSha")?;
            let scope: String = arg(&args, "scope")?;
            blocking_json(move || {
                crate::diff_commands::get_diff_files_impl(store, branch_id, commit_sha, scope)
            })
            .await
        }
        "get_file_diff" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let commit_sha: String = arg(&args, "commitSha")?;
            let scope: String = arg(&args, "scope")?;
            let path: String = arg(&args, "path")?;
            blocking_json(move || {
                crate::diff_commands::get_file_diff_impl(store, branch_id, commit_sha, scope, path)
            })
            .await
        }
        "get_file_at_ref" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let ref_name: String = arg(&args, "refName")?;
            let path: String = arg(&args, "path")?;
            blocking_json(move || {
                crate::diff_commands::get_file_at_ref_impl(store, branch_id, ref_name, path)
            })
            .await
        }

        // =====================================================================
        // Review commands
        // =====================================================================
        "ensure_review" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let commit_sha: String = arg(&args, "commitSha")?;
            let scope: String = arg(&args, "scope")?;
            blocking_json(move || {
                let review_scope = crate::store::ReviewScope::parse(&scope)
                    .ok_or_else(|| format!("Invalid scope: {scope}"))?;
                store
                    .ensure_review(&branch_id, &commit_sha, review_scope)
                    .map_err(|e| e.to_string())
            })
            .await
        }
        "find_review" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let commit_sha: String = arg(&args, "commitSha")?;
            let scope: String = arg(&args, "scope")?;
            blocking_json(move || {
                let review_scope = crate::store::ReviewScope::parse(&scope)
                    .ok_or_else(|| format!("Invalid scope: {scope}"))?;
                store
                    .find_review(&branch_id, &commit_sha, review_scope)
                    .map_err(|e| e.to_string())
            })
            .await
        }
        "get_review" => {
            let store = get_store(store_mutex)?;
            let review_id: String = arg(&args, "reviewId")?;
            blocking_store_json(move || store.get_review(&review_id)).await
        }
        "mark_reviewed" => {
            let store = get_store(store_mutex)?;
            let review_id: String = arg(&args, "reviewId")?;
            let path: String = arg(&args, "path")?;
            blocking_store_json(move || store.mark_reviewed(&review_id, &path)).await
        }
        "unmark_reviewed" => {
            let store = get_store(store_mutex)?;
            let review_id: String = arg(&args, "reviewId")?;
            let path: String = arg(&args, "path")?;
            blocking_store_json(move || store.unmark_reviewed(&review_id, &path)).await
        }
        "add_comment" => {
            let store = get_store(store_mutex)?;
            let review_id: String = arg(&args, "reviewId")?;
            let path: String = arg(&args, "path")?;
            let span_start: u32 = arg(&args, "spanStart")?;
            let span_end: u32 = arg(&args, "spanEnd")?;
            let content: String = arg(&args, "content")?;
            blocking_store_json(move || {
                let comment = crate::store::Comment::new(
                    &path,
                    crate::git::Span::new(span_start, span_end),
                    &content,
                );
                store.add_comment(&review_id, &comment)?;
                Ok(comment)
            })
            .await
        }
        "update_comment" => {
            let store = get_store(store_mutex)?;
            let comment_id: String = arg(&args, "commentId")?;
            let content: String = arg(&args, "content")?;
            blocking_store_json(move || store.update_comment(&comment_id, &content)).await
        }
        "link_comment_session" => {
            let store = get_store(store_mutex)?;
            let comment_id: String = arg(&args, "commentId")?;
            let session_id: String = arg(&args, "sessionId")?;
            let session_type: String = arg(&args, "sessionType")?;
            blocking_store_json(move || {
                store.set_comment_session(&comment_id, &session_type, &session_id)
            })
            .await
        }
        "get_branch_commit_by_session" => {
            let store = get_store(store_mutex)?;
            let session_id: String = arg(&args, "sessionId")?;
            blocking_store_json(move || {
                let commit = store.get_commit_by_session(&session_id)?;
                Ok(commit.and_then(|c| c.sha))
            })
            .await
        }
        "delete_comment" => {
            let store = get_store(store_mutex)?;
            let comment_id: String = arg(&args, "commentId")?;
            blocking_store_json(move || store.delete_comment(&comment_id)).await
        }
        "delete_all_comments" => {
            let store = get_store(store_mutex)?;
            let review_id: String = arg(&args, "reviewId")?;
            blocking_store_json(move || store.delete_all_comments(&review_id)).await
        }
        "restore_comment" => {
            let store = get_store(store_mutex)?;
            let comment_id: String = arg(&args, "commentId")?;
            blocking_store_json(move || store.restore_comment(&comment_id)).await
        }
        "get_deleted_comments" => {
            let store = get_store(store_mutex)?;
            let review_id: String = arg(&args, "reviewId")?;
            blocking_store_json(move || store.get_deleted_comments(&review_id)).await
        }
        "add_reference_file" => {
            let store = get_store(store_mutex)?;
            let review_id: String = arg(&args, "reviewId")?;
            let path: String = arg(&args, "path")?;
            blocking_store_json(move || store.add_reference_file(&review_id, &path)).await
        }
        "remove_reference_file" => {
            let store = get_store(store_mutex)?;
            let review_id: String = arg(&args, "reviewId")?;
            let path: String = arg(&args, "path")?;
            blocking_store_json(move || store.remove_reference_file(&review_id, &path)).await
        }

        // =====================================================================
        // Session commands
        // =====================================================================
        "discover_acp_providers" => {
            let providers = tokio::task::spawn_blocking(store::caller::carrying(
                crate::agent::discover_providers,
            ))
            .await
            .unwrap_or_default();
            Ok(serde_json::to_value(providers).unwrap())
        }
        "discover_acp_config" => {
            let provider_id: String = arg(&args, "providerId")?;
            let working_dir: Option<String> = opt_arg(&args, "workingDir")?;
            let force: Option<bool> = opt_arg(&args, "force")?;
            let selected_model_value: Option<String> = opt_arg(&args, "selectedModelValue")?;
            let config = crate::session_commands::discover_acp_config(
                provider_id,
                working_dir,
                force,
                selected_model_value,
            )
            .await?;
            Ok(serde_json::to_value(config).unwrap())
        }
        "get_active_sessions" => {
            let store = get_store(store_mutex)?;
            let registry = Arc::clone(session_registry);
            // A control credential confined to one project sees only the
            // sessions of that project. A session's is not confined and
            // sees them all.
            let caller = caller.clone();
            blocking_json(move || -> Result<_, String> {
                let sessions =
                    crate::session_commands::get_active_sessions_impl(&store, &registry)?;
                let reach = control_scope::reach(&caller);
                Ok(confine_active_sessions(sessions, &reach))
            })
            .await
        }
        "list_child_sessions" => {
            let store = get_store(store_mutex)?;
            let parent_session_id: String = arg(&args, "parentSessionId")?;
            blocking_json(move || -> Result<_, String> {
                let children = store
                    .list_active_child_sessions(&parent_session_id)
                    .map_err(|e| e.to_string())?;
                Ok(children)
            })
            .await
        }
        "list_child_sessions_by_parent" => {
            let store = get_store(store_mutex)?;
            let parent_session_ids: Vec<String> = arg(&args, "parentSessionIds")?;
            // Shared with the Tauri command: every parent a project shows,
            // under one store reader.
            blocking_json(move || {
                crate::session_commands::child_sessions::child_sessions_by_parent(
                    &store,
                    &parent_session_ids,
                )
            })
            .await
        }
        "get_session" => {
            let store = get_store(store_mutex)?;
            let session_id: String = arg(&args, "sessionId")?;
            blocking_store_json(move || store.get_session(&session_id)).await
        }
        "get_session_messages" => {
            let store = get_store(store_mutex)?;
            let session_id: String = arg(&args, "sessionId")?;
            // Both optional: absent means the whole transcript, which is what
            // every caller other than the windowed session pane still asks for.
            let window = store::TranscriptWindow {
                limit: opt_arg(&args, "limit")?,
                before_id: opt_arg(&args, "beforeId")?,
            };
            blocking_store_json(move || store.get_session_messages_window(&session_id, window))
                .await
        }
        "count_assistant_messages_after" => {
            let store = get_store(store_mutex)?;
            let session_id: String = arg(&args, "sessionId")?;
            let after_timestamp: i64 = arg(&args, "afterTimestamp")?;
            blocking_json(move || -> Result<_, String> {
                let count = store
                    .count_assistant_messages_after(&session_id, after_timestamp)
                    .map_err(|e| e.to_string())?;
                Ok(count)
            })
            .await
        }
        "mark_session_chat_read" => {
            let store = get_store(store_mutex)?;
            let session_id: String = arg(&args, "sessionId")?;
            // `()` serializes to `null`, the response the arm always gave.
            blocking_store_json(move || store.mark_session_chat_read(&session_id)).await
        }
        "get_session_acp_metadata_messages" => {
            let store = get_store(store_mutex)?;
            let session_id: String = arg(&args, "sessionId")?;
            blocking_store_json(move || store.get_session_acp_metadata_messages(&session_id)).await
        }
        "get_session_acp_metadata_messages_since" => {
            let store = get_store(store_mutex)?;
            let session_id: String = arg(&args, "sessionId")?;
            let since_id: i64 = arg(&args, "sinceId")?;
            let refetch_ids: Vec<i64> = arg(&args, "refetchIds")?;
            blocking_store_json(move || {
                store.get_session_acp_metadata_messages_since(&session_id, since_id, &refetch_ids)
            })
            .await
        }
        // Everything the session pane shows in one request. The standalone
        // arms above stay for their other callers.
        "poll_session" => {
            let store = get_store(store_mutex)?;
            let session_id: String = arg(&args, "sessionId")?;
            let request: store::SessionPollRequest = arg(&args, "request")?;
            blocking_store_json(move || store.poll_session(&session_id, &request)).await
        }
        "get_session_acp_initialization" => {
            let store = get_store(store_mutex)?;
            let session_id: String = arg(&args, "sessionId")?;
            blocking_json(move || -> Result<_, String> {
                let metadata = store
                    .get_session_acp_initialization(&session_id)
                    .map_err(|e| e.to_string())?;
                Ok(metadata)
            })
            .await
        }
        // The browser normally loads `/api/tool-images/…` straight into an
        // `<img>`; this arm keeps the command callable from both transports.
        "get_tool_image" => {
            let store = get_store(store_mutex)?;
            let message_id: i64 = arg(&args, "messageId")?;
            let field: String = arg(&args, "field")?;
            let index: usize = arg(&args, "index")?;
            tokio::task::spawn_blocking(store::caller::carrying(move || {
                session_commands::tool_image_data_url(&store, message_id, &field, index)
                    .map(Value::String)
            }))
            .await
            .map_err(|e| format!("task failed: {e}"))?
        }
        // The browser normally fetches `/api/tool-bodies/{id}` directly; this
        // arm keeps the command callable from both transports. A body can be
        // hundreds of KB, so it is read and serialized off the runtime thread.
        "get_tool_call_body" => {
            let store = get_store(store_mutex)?;
            let message_id: i64 = arg(&args, "messageId")?;
            blocking_store_json(move || session_commands::tool_call_body(&store, message_id)).await
        }
        "start_session" => {
            let store = get_store(store_mutex)?;
            let prompt: String = arg(&args, "prompt")?;
            let working_dir: String = arg(&args, "workingDir")?;
            let provider: Option<String> = opt_arg(&args, "provider")?;
            let acp_config_selection: Option<store::AcpConfigSelection> =
                opt_arg(&args, "acpConfigSelection")?;

            let working_dir = std::path::PathBuf::from(working_dir);
            let mut session = store::Session::new_running(&prompt, &working_dir);
            if let Some(selection) = acp_config_selection.clone() {
                session = session.with_acp_config_selection(selection);
            }
            if let Some(ref p) = provider {
                session = session.with_provider(p);
            }
            // Live from before the `running` write until the runner has
            // registered (see `SessionRegistry::hold`).
            let _liveness = session_registry.hold(&session.id);
            store.create_session(&session).map_err(|e| e.to_string())?;

            session_runner::start_session(
                SessionConfig {
                    session_id: session.id.clone(),
                    prompt,
                    working_dir,
                    agent_session_id: None,
                    pre_head_sha: None,
                    provider,
                    workspace_name: None,
                    extra_env: vec![],
                    mcp_project_id: None,
                    action_executor: None,
                    action_registry: None,
                    remote_working_dir: None,
                    image_ids: vec![],
                    queued_message_id: None,
                    acp_config_selection,
                    branch_id: None,
                    project_id: None,
                    expose_pikchr_tools: false,
                    parent_project_note_id: None,
                    background_hold: session_commands::default_background_hold(),
                    commit_dir: None,
                    integration: None,
                },
                store,
                app_handle.clone(),
                Arc::clone(session_registry),
            )?;

            Ok(serde_json::to_value(session).unwrap())
        }
        "resume_session" => {
            let store = get_store(store_mutex)?;
            let session_id: String = arg(&args, "sessionId")?;
            let prompt: String = arg(&args, "prompt")?;
            let image_ids: Option<Vec<String>> = opt_arg(&args, "imageIds")?;
            let branch_id: Option<String> = opt_arg(&args, "branchId")?;
            let acp_config_selection: Option<store::AcpConfigSelection> =
                opt_arg(&args, "acpConfigSelection")?;
            let app_handle = app_handle.clone();
            let session_registry = Arc::clone(session_registry);
            let action_executor = Arc::clone(action_executor);
            let action_registry = Arc::clone(action_registry);
            // The desktop command's path, `prepare_resume` included: a
            // resume waits out a Stop's backfill, and refuses a
            // `disconnected` row. Detached, so a client that goes mid-resume
            // can't leave the row claimed with no run behind it.
            detached(async move {
                let outcome = session_commands::resume_or_queue_session_for_store(
                    store,
                    session_registry,
                    action_executor,
                    action_registry,
                    app_handle,
                    session_id,
                    prompt,
                    image_ids,
                    branch_id,
                    acp_config_selection,
                )
                .await?;
                Ok(serde_json::to_value(outcome).unwrap())
            })
            .await
        }
        "queue_session_message" => {
            let store = get_store(store_mutex)?;
            let session_id: String = arg(&args, "sessionId")?;
            let content: String = arg(&args, "content")?;
            let image_ids: Option<Vec<String>> = opt_arg(&args, "imageIds")?;
            let branch_id: Option<String> = opt_arg(&args, "branchId")?;
            blocking_store_json(move || {
                store.add_queued_session_message(
                    &session_id,
                    &content,
                    &image_ids.unwrap_or_default(),
                    branch_id.as_deref(),
                )
            })
            .await
        }
        "list_queued_session_messages" => {
            let store = get_store(store_mutex)?;
            let session_id: String = arg(&args, "sessionId")?;
            blocking_store_json(move || store.list_queued_session_messages(&session_id)).await
        }
        "delete_queued_session_message" => {
            let store = get_store(store_mutex)?;
            let id: String = arg(&args, "id")?;
            blocking_json(move || -> Result<_, String> {
                let deleted = store
                    .delete_queued_session_message(&id)
                    .map_err(|e| e.to_string())?;
                Ok(deleted)
            })
            .await
        }
        "send_queued_session_message" => {
            let store = get_store(store_mutex)?;
            let id: String = arg(&args, "id")?;
            session_commands::send_queued_session_message_for_store(
                store,
                Arc::clone(session_registry),
                Arc::clone(action_executor),
                Arc::clone(action_registry),
                app_handle.clone(),
                id,
            )
            .await?;
            Ok(Value::Null)
        }
        "send_session_message_now" => {
            let store = get_store(store_mutex)?;
            let session_id: String = arg(&args, "sessionId")?;
            let content: String = arg(&args, "content")?;
            let image_ids: Option<Vec<String>> = opt_arg(&args, "imageIds")?;
            let session_registry = Arc::clone(session_registry);
            // Detached: interrupt-and-reprompt is two agent round trips, and
            // a client that disconnects between them must not leave the turn
            // cancelled with the re-prompt never sent.
            let delivery = detached(async move {
                let outcome = session_commands::send_session_message_now_for_store(
                    &store,
                    &session_registry,
                    &session_id,
                    &content,
                    &image_ids.unwrap_or_default(),
                )
                .await?;
                Ok(session_commands::SessionMessageDelivery::from(&outcome))
            })
            .await?;
            Ok(serde_json::to_value(delivery).unwrap())
        }
        "get_session_live_delivery" => {
            let store = get_store(store_mutex)?;
            let session_id: String = arg(&args, "sessionId")?;
            let session_registry = Arc::clone(session_registry);
            blocking_json(move || -> Result<_, String> {
                let capability = session_commands::live_delivery_for_session(
                    &store,
                    &session_registry,
                    &session_id,
                )?;
                Ok(capability)
            })
            .await
        }
        "build_note_followup_message" => {
            let store = get_store(store_mutex)?;
            let session_id: String = arg(&args, "sessionId")?;
            let branch_id: Option<String> = opt_arg(&args, "branchId")?;
            let has_parsed_note: bool = arg(&args, "hasParsedNote")?;
            let app = app_handle.clone();
            let message =
                tauri::async_runtime::spawn_blocking(store::caller::carrying(move || {
                    session_commands::build_note_followup_message_impl(
                        &store,
                        &app,
                        &session_id,
                        branch_id.as_deref(),
                        has_parsed_note,
                    )
                }))
                .await
                .map_err(|e| format!("Failed to build note follow-up message: {e}"))??;
            Ok(serde_json::to_value(message).unwrap())
        }
        "start_branch_session" | "start_or_queue_branch_session" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let prompt: String = arg(&args, "prompt")?;
            let session_type: session_commands::BranchSessionType = arg(&args, "sessionType")?;
            let commit_mode: Option<session_commands::CommitMode> = opt_arg(&args, "commitMode")?;
            let provider: Option<String> = opt_arg(&args, "provider")?;
            let image_ids: Option<Vec<String>> = opt_arg(&args, "imageIds")?;
            let launch_context: Option<session_commands::BranchSessionLaunchContext> =
                opt_arg(&args, "launchContext")?;
            let acp_config_selection: Option<store::AcpConfigSelection> =
                opt_arg(&args, "acpConfigSelection")?;

            // The app's own clients do not offer the independent mode where
            // it is unavailable, so for them asking anyway is an error. A
            // control caller has nothing to tell it beforehand: its session
            // runs serially there, and the response says so.
            let (commit_mode, provider, serial_fallback_reason) =
                if caller.runs_serially_where_independent_is_unavailable() {
                    let resolved = session_commands::resolve_commit_mode_or_serial(
                        Arc::clone(&store),
                        branch_id.clone(),
                        session_type.clone(),
                        commit_mode,
                        provider,
                    )
                    .await?;
                    (
                        Some(resolved.mode),
                        resolved.provider,
                        resolved.serial_fallback_reason,
                    )
                } else {
                    (commit_mode, provider, None)
                };

            let mut result = session_commands::start_or_queue_branch_session_for_store(
                store,
                Arc::clone(session_registry),
                app_handle.clone(),
                branch_id,
                prompt,
                session_type,
                commit_mode,
                provider,
                image_ids,
                launch_context,
                acp_config_selection,
                caller.started_by(),
            )
            .await?;
            result.serial_fallback_reason = serial_fallback_reason;

            Ok(serde_json::to_value(result).unwrap())
        }
        "start_project_session" => {
            let store = get_store(store_mutex)?;
            let project_id: String = arg(&args, "projectId")?;
            let prompt: String = arg(&args, "prompt")?;
            let provider: Option<String> = opt_arg(&args, "provider")?;
            let image_ids: Option<Vec<String>> = opt_arg(&args, "imageIds")?;
            let acp_config_selection: Option<store::AcpConfigSelection> =
                opt_arg(&args, "acpConfigSelection")?;
            let app_handle = app_handle.clone();
            let session_registry = Arc::clone(session_registry);
            let action_executor = Arc::clone(action_executor);
            let action_registry = Arc::clone(action_registry);
            let started_by = caller.started_by();
            // The desktop command's body. It writes the `running` row and
            // then runs the rest of the start (note stub, runner, failure
            // recording); detached, so a client that goes mid-start can't
            // drop it between the write and its release — whatever that
            // body's await points become.
            detached(async move {
                let result = session_commands::start_project_session_for_store(
                    store,
                    session_registry,
                    action_executor,
                    action_registry,
                    app_handle,
                    project_id,
                    prompt,
                    provider,
                    image_ids,
                    acp_config_selection,
                    started_by,
                )
                .await?;
                Ok(serde_json::to_value(result).unwrap())
            })
            .await
        }
        "queue_branch_session" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let prompt: String = arg(&args, "prompt")?;
            let session_type: session_commands::BranchSessionType = arg(&args, "sessionType")?;
            let commit_mode: Option<session_commands::CommitMode> = opt_arg(&args, "commitMode")?;
            let provider: Option<String> = opt_arg(&args, "provider")?;
            let image_ids: Option<Vec<String>> = opt_arg(&args, "imageIds")?;
            let launch_context: Option<session_commands::BranchSessionLaunchContext> =
                opt_arg(&args, "launchContext")?;
            let acp_config_selection: Option<store::AcpConfigSelection> =
                opt_arg(&args, "acpConfigSelection")?;

            // A review without a provider, and an independent commit
            // session without one, discover the installed agents.
            let app_handle = app_handle.clone();
            blocking_json(move || {
                session_commands::queue_branch_session_for_store(
                    store,
                    Some(&app_handle),
                    branch_id,
                    prompt,
                    session_type,
                    commit_mode,
                    provider,
                    image_ids,
                    launch_context,
                    acp_config_selection,
                )
            })
            .await
        }
        "start_queued_session_now" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let session_id: String = arg(&args, "sessionId")?;
            let provider: Option<String> = opt_arg(&args, "provider")?;

            let result = detached(session_commands::start_queued_session_now_for_branch(
                store,
                Arc::clone(session_registry),
                app_handle.clone(),
                branch_id,
                session_id,
                provider,
            ))
            .await?;

            Ok(serde_json::to_value(result).unwrap())
        }
        "start_queued_session_in_parallel" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let session_id: String = arg(&args, "sessionId")?;
            let provider: Option<String> = opt_arg(&args, "provider")?;

            detached(
                session_commands::start_queued_session_in_parallel_for_branch(
                    store,
                    Arc::clone(session_registry),
                    app_handle.clone(),
                    branch_id,
                    session_id,
                    provider,
                ),
            )
            .await?;

            Ok(Value::Null)
        }
        "cancel_session" => {
            let session_id: String = arg(&args, "sessionId")?;
            // Shared with the Tauri command so a browser Stop also takes the
            // store-write fallback when the session is no longer registered.
            session_commands::cancel_session_impl(
                session_registry,
                store_mutex,
                app_handle,
                &session_id,
            )?;
            Ok(Value::Null)
        }
        "stop_session_async_task" => {
            let session_id: String = arg(&args, "sessionId")?;
            let task_id: String = arg(&args, "taskId")?;
            let handle = session_registry
                .async_task_stop_handle(&session_id)
                .ok_or_else(|| "Session is not running".to_string())?;
            let stopped = handle.stop(&task_id).await?;
            Ok(serde_json::to_value(stopped).unwrap())
        }
        "reconcile_session" => {
            let session_id: String = arg(&args, "sessionId")?;
            session_runner::reconcile::reconcile_session(session_id)?;
            Ok(Value::Null)
        }
        "get_session_reconcile_states" => {
            let states = session_runner::reconcile::get_session_reconcile_states();
            Ok(serde_json::to_value(states).unwrap())
        }
        "get_session_background_hold" => {
            let session_id: String = arg(&args, "sessionId")?;
            let snapshot: session_runner::SessionBackgroundHoldSnapshot =
                session_registry.background_hold(&session_id).into();
            Ok(serde_json::to_value(snapshot).unwrap())
        }
        "get_session_wakeup" => {
            let store = get_store(store_mutex)?;
            let session_id: String = arg(&args, "sessionId")?;
            blocking_json(move || {
                crate::session_wakeups::changed::wakeup_state(&store, &session_id)
            })
            .await
        }
        "get_session_wakeups" => {
            let store = get_store(store_mutex)?;
            let session_ids: Vec<String> = arg(&args, "sessionIds")?;
            // Shared with the Tauri command: every session a client shows,
            // under one store reader.
            blocking_json(move || {
                crate::session_wakeups::changed::wakeup_states(&store, &session_ids)
            })
            .await
        }
        "cancel_session_wakeup" => {
            let store = get_store(store_mutex)?;
            let session_id: String = arg(&args, "sessionId")?;
            let app_handle = app_handle.clone();
            // Shared with the Tauri command, so a browser's "Stop waiting"
            // also tells every client the session is no longer waiting.
            blocking_json(move || {
                crate::session_wakeups::commands::cancel_session_wakeup_impl(
                    &store,
                    &app_handle,
                    &session_id,
                )
            })
            .await
        }
        "delete_session" => {
            let store = get_store(store_mutex)?;
            let session_id: String = arg(&args, "sessionId")?;
            let registry = Arc::clone(session_registry);
            let app_handle = app_handle.clone();
            blocking_json(move || {
                session_commands::delete_session_impl(&registry, &store, &app_handle, &session_id)
            })
            .await
        }
        // =====================================================================
        // PRs
        // =====================================================================
        "create_pr" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let provider: Option<String> = opt_arg(&args, "provider")?;
            let draft: Option<bool> = opt_arg(&args, "draft")?;
            let session_id = detached(crate::prs::start_create_pr_pipeline_for_branch(
                store,
                Arc::clone(session_registry),
                app_handle.clone(),
                branch_id,
                provider,
                draft,
            ))
            .await?;
            Ok(serde_json::to_value(session_id).unwrap())
        }
        "push_branch" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let provider: Option<String> = opt_arg(&args, "provider")?;
            let force: Option<bool> = opt_arg(&args, "force")?;
            let no_verify: Option<bool> = opt_arg(&args, "noVerify")?;
            let response = detached(crate::prs::start_or_queue_push_pipeline_for_branch(
                store,
                Arc::clone(session_registry),
                app_handle.clone(),
                branch_id,
                provider,
                crate::prs::PushVariant::from_request(force, no_verify),
            ))
            .await?;
            Ok(serde_json::to_value(response).unwrap())
        }
        "defer_branch_push" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let provider: Option<String> = opt_arg(&args, "provider")?;
            let force: Option<bool> = opt_arg(&args, "force")?;
            let no_verify: Option<bool> = opt_arg(&args, "noVerify")?;
            let response = detached(crate::prs::defer_branch_push_for_branch(
                store,
                Arc::clone(session_registry),
                app_handle.clone(),
                branch_id,
                provider,
                crate::prs::PushVariant::from_request(force, no_verify),
            ))
            .await?;
            Ok(serde_json::to_value(response).unwrap())
        }
        "cancel_deferred_push" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            blocking_json(move || -> Result<_, String> {
                crate::prs::cancel_deferred_push_for_branch(&store, &branch_id)?;
                Ok(())
            })
            .await
        }
        "rebase_branch" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let provider: Option<String> = opt_arg(&args, "provider")?;
            // Forwarded so web mode honours "Rebase onto Origin" instead of
            // silently downgrading it to a base rebase.
            let target: Option<String> = opt_arg(&args, "target")?;
            let then_force_push: Option<bool> = opt_arg(&args, "thenForcePush")?;
            let response = detached(crate::prs::start_or_queue_commit_pipeline_for_branch(
                store,
                Arc::clone(session_registry),
                app_handle.clone(),
                branch_id,
                store::PipelineKind::Rebase,
                provider,
                target,
                then_force_push.unwrap_or(false),
            ))
            .await?;
            Ok(serde_json::to_value(response).unwrap())
        }
        "squash_commits" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let provider: Option<String> = opt_arg(&args, "provider")?;
            let response = detached(crate::prs::start_or_queue_commit_pipeline_for_branch(
                store,
                Arc::clone(session_registry),
                app_handle.clone(),
                branch_id,
                store::PipelineKind::Squash,
                provider,
                None,
                false,
            ))
            .await?;
            Ok(serde_json::to_value(response).unwrap())
        }
        "get_pr_url" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let pr_number: u64 = arg(&args, "prNumber")?;
            blocking_json(move || {
                let branch = store
                    .get_branch(&branch_id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("Branch not found: {branch_id}"))?;
                let project = store
                    .get_project(&branch.project_id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("Project not found: {}", branch.project_id))?;
                let repo_slug =
                    crate::branches::resolve_branch_repo_slug(&store, &project, &branch)?;
                crate::git::fetch_pr_url(&repo_slug, pr_number).map_err(|e| e.to_string())
            })
            .await
        }
        "update_branch_pr" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let pr_number: Option<u64> = opt_arg(&args, "prNumber")?;
            blocking_json(move || -> Result<_, String> {
                store
                    .update_branch_pr_number(&branch_id, pr_number, None)
                    .map_err(|e| e.to_string())?;
                Ok(())
            })
            .await
        }
        "recover_branch_pr" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let pr_number = crate::pr_detection::recover_branch_pr_impl(store, branch_id).await?;
            Ok(serde_json::to_value(pr_number).unwrap())
        }
        "detect_branch_pr" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let result = crate::pr_detection::detect_branch_pr_impl(store, branch_id).await?;
            Ok(serde_json::to_value(result).unwrap())
        }
        "link_branch_pr" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let pr_number: u64 = arg(&args, "prNumber")?;
            let linked =
                crate::pr_detection::link_branch_pr_impl(store, branch_id, pr_number).await?;
            Ok(serde_json::to_value(linked).unwrap())
        }
        "change_branch_base" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let base_branch: String = arg(&args, "baseBranch")?;
            // One handoff to the blocking pool, which runs to its end: a
            // browser that goes away after GitHub was retargeted still
            // leaves the base written.
            blocking_json(move || {
                crate::prs::change_base_of_branch(&store, &branch_id, &base_branch)
            })
            .await
        }
        "plan_restack_children" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            blocking_json(move || crate::prs::plan_restack_of_children(&store, &branch_id)).await
        }
        "restack_children" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let provider: Option<String> = opt_arg(&args, "provider")?;
            let app_handle = app_handle.clone();
            // One handoff to the blocking pool, which runs to its end: every
            // row is queued and every branch kicked whether or not the
            // browser is still there for the answer.
            blocking_json(move || {
                crate::prs::queue_restack_of_children(
                    &store,
                    &app_handle,
                    &branch_id,
                    provider.as_deref(),
                )
            })
            .await
        }
        "refresh_pr_status" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            crate::prs::refresh_pr_status_impl(store, app_handle.clone(), branch_id).await?;
            Ok(Value::Null)
        }
        "refresh_all_pr_statuses" => {
            let store = get_store(store_mutex)?;
            let project_id: String = arg(&args, "projectId")?;

            // The reads that say what to refresh, and each branch's write
            // below, run on the blocking pool: this arm is on a runtime
            // worker. A client asked, so in the foreground lane.
            let branches_with_prs = {
                let store = Arc::clone(&store);
                let project_id = project_id.clone();
                store::store_blocking(move || crate::prs::branches_to_refresh(&store, &project_id))
                    .await
                    .map_err(|e| format!("refresh_all_pr_statuses read failed: {e}"))??
            };

            let mut refreshed_count = 0u32;

            for crate::prs::PrBranch {
                branch_id,
                pr_number,
                github_repo,
                base_branch,
            } in branches_with_prs
            {
                let pr_result = {
                    let github_repo = github_repo.clone();
                    tokio::task::spawn_blocking(store::caller::carrying(move || {
                        crate::git::fetch_pr_status_for_repo(&github_repo, pr_number)
                    }))
                    .await
                    .map_err(|e| format!("refresh_all_pr_statuses task failed: {e}"))?
                };
                match pr_result {
                    Ok(pr_status) => {
                        // The write and its `pr-status-changed` event are
                        // one handoff. This arm is dropped if the browser
                        // goes away while the write is pending; the write
                        // runs to its end regardless, and so does the event.
                        let recorded = crate::prs::record_pr_status(
                            &store,
                            app_handle,
                            &branch_id,
                            pr_number,
                            &base_branch,
                            pr_status,
                            store::StoreLane::Foreground,
                        )
                        .await?;
                        match recorded {
                            Ok(true) => refreshed_count += 1,
                            // Relinked or unlinked during the fetch: this
                            // status is another PR's, so it is neither
                            // announced nor counted — neutral, as
                            // `BranchRefresh::Skipped` is in
                            // `prs::refresh_project_pr_statuses`.
                            Ok(false) => {}
                            Err(e) => {
                                log::warn!(
                                    "Failed to update PR status for branch {}: {}",
                                    branch_id,
                                    e
                                );
                            }
                        }
                    }
                    Err(e) => {
                        log::warn!(
                            "Failed to fetch PR status for branch {} (PR #{}): {}",
                            branch_id,
                            pr_number,
                            e
                        );
                    }
                }
            }

            emit_to_all(app_handle, "pr-statuses-refreshed", &project_id);

            Ok(serde_json::to_value(refreshed_count).unwrap())
        }
        "has_unpushed_commits" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let result = crate::prs::has_unpushed_commits_impl(store, branch_id).await?;
            Ok(serde_json::to_value(result).unwrap())
        }
        "clear_branch_pr_status" => {
            let store = get_store(store_mutex)?;
            let branch_id: String = arg(&args, "branchId")?;
            let app_handle = app_handle.clone();
            blocking_json(move || -> Result<_, String> {
                crate::prs::clear_branch_pr_status_impl(&store, &app_handle, &branch_id)?;
                Ok(())
            })
            .await
        }

        // =====================================================================
        // PR poll scheduler
        // =====================================================================
        "set_foreground_project" => {
            let client_id = web_client_id(&args)?;
            let project_id: Option<String> = opt_arg(&args, "projectId")?;
            pr_scheduler.set_foreground(client_id, project_id);
            Ok(Value::Null)
        }
        "set_focus" => {
            let client_id = web_client_id(&args)?;
            let focused: bool = arg(&args, "focused")?;
            pr_scheduler.set_focus(client_id, focused);
            Ok(Value::Null)
        }
        "set_branch_pending" => {
            let client_id = web_client_id(&args)?;
            let branch_id: String = arg(&args, "branchId")?;
            let project_id: String = arg(&args, "projectId")?;
            let pending: bool = arg(&args, "pending")?;
            pr_scheduler.set_branch_pending(client_id, branch_id, project_id, pending);
            Ok(Value::Null)
        }
        "refresh_now" => {
            // Validated before either scheduler call: a rejected id must not
            // half-apply (no `touch`, and no `force` either).
            let client_id = web_client_id(&args)?;
            let project_id: String = arg(&args, "projectId")?;
            pr_scheduler.touch(client_id);
            pr_scheduler.force(project_id);
            Ok(Value::Null)
        }
        "disconnect_client" => {
            // Guarded too: this is the reverse-spoofing hole — a web caller
            // tearing down a real native window's interest.
            let client_id = web_client_id(&args)?;
            pr_scheduler.disconnect_client(client_id);
            Ok(Value::Null)
        }

        // =====================================================================
        // Session stream
        // =====================================================================
        // Both touch the hub's in-memory state only. The frames go out on
        // the client's events socket, which opened its stream; a client with
        // no socket is refused. The reserved-prefix check keeps a web caller
        // off a native window's stream.
        "set_session_stream_interest" => {
            let client_id = web_client_id(&args)?;
            let interest: crate::session_stream::SessionStreamInterest = arg(&args, "interest")?;
            let hub = app_handle.state::<Arc<SessionStreamHub>>();
            hub.set_interest(&client_id, interest)?;
            Ok(Value::Null)
        }
        "check_session_stream" => {
            let client_id = web_client_id(&args)?;
            let generation: u64 = arg(&args, "generation")?;
            let last_seq: u64 = arg(&args, "lastSeq")?;
            let hub = app_handle.state::<Arc<SessionStreamHub>>();
            Ok(Value::Bool(hub.check(&client_id, generation, last_seq)))
        }

        // =====================================================================
        // Utilities
        // =====================================================================
        "open_url" => {
            // In web mode, the browser handles URL opening
            Err("open_url is handled by the browser in web mode".to_string())
        }
        "is_sq_available" => {
            // The first call looks `sq` up through a login shell.
            let available = tauri::async_runtime::spawn_blocking(store::caller::carrying(
                crate::blox::is_sq_available,
            ))
            .await
            .map_err(|e| e.to_string())?;
            Ok(serde_json::to_value(available).unwrap())
        }
        "read_text_file" => {
            let file_path: String = arg(&args, "filePath")?;
            blocking_json(move || -> Result<_, String> {
                let path = std::path::Path::new(&file_path);
                if !path.exists() {
                    return Err(format!("File does not exist: {file_path}"));
                }
                if !path.is_file() {
                    return Err(format!("Not a file: {file_path}"));
                }
                let content = std::fs::read_to_string(path)
                    .map_err(|e| format!("Failed to read file: {e}"))?;
                Ok(content)
            })
            .await
        }
        "resolve_path_aliases" => {
            let paths: Vec<String> = arg(&args, "paths")?;
            blocking_json(move || -> Result<_, String> {
                Ok(crate::util_commands::resolve_path_aliases_impl(paths))
            })
            .await
        }
        "preferences_store_path" => {
            let path = crate::preferences_store_path_buf()
                .map(|p| p.to_string_lossy().to_string())
                .ok_or("Cannot determine preferences store path")?;
            Ok(serde_json::to_value(path).unwrap())
        }
        "get_preference" => {
            let key: String = arg(&args, "key")?;
            let store = preferences_store(app_handle)?;
            Ok(store.get(&key).unwrap_or(Value::Null))
        }
        "set_preference" => {
            let key: String = arg(&args, "key")?;
            let value = args
                .get("value")
                .cloned()
                .ok_or("missing argument: value")?;
            let store = preferences_store(app_handle)?;
            store.set(key, value);
            store
                .save()
                .map_err(|e| format!("Failed to save preferences: {e}"))?;
            Ok(Value::Null)
        }
        "list_preference_keys" => {
            let store = preferences_store(app_handle)?;
            serde_json::to_value(store.keys())
                .map_err(|e| format!("Failed to list preference keys: {e}"))
        }
        "delete_preference" => {
            let key: String = arg(&args, "key")?;
            let store = preferences_store(app_handle)?;
            store.delete(&key);
            store
                .save()
                .map_err(|e| format!("Failed to save preferences: {e}"))?;
            Ok(Value::Null)
        }
        "check_blox_auth" => {
            tauri::async_runtime::spawn_blocking(store::caller::carrying(crate::blox::check_auth))
                .await
                .map_err(|e| format!("Failed to run blox auth check: {e}"))?
                .map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "get_available_openers" => {
            let openers = crate::util_commands::get_available_openers().await?;
            Ok(serde_json::to_value(openers).unwrap())
        }
        "open_in_app" => {
            // Web callers never reach this arm (`web_caller_rejection`);
            // for the control surface the app to open in runs on the same
            // machine as the caller.
            let path: String = arg(&args, "path")?;
            let app_id: String = arg(&args, "appId")?;
            crate::util_commands::open_in_app(path, app_id).await?;
            Ok(Value::Null)
        }

        // =====================================================================
        // Doctor
        // =====================================================================
        "run_doctor" => {
            let report = crate::doctor::run_doctor(app_handle.clone()).await;
            Ok(serde_json::to_value(report).unwrap())
        }
        "run_doctor_freshness" => {
            let report = crate::doctor::run_doctor_freshness(app_handle.clone()).await;
            Ok(serde_json::to_value(report).unwrap())
        }
        "start_doctor_login" => {
            let check_id: String = arg(&args, "checkId")?;
            let start = crate::doctor::start_doctor_login(app_handle.clone(), check_id).await?;
            Ok(serde_json::to_value(start).unwrap())
        }
        "cancel_doctor_login" => {
            let check_id: String = arg(&args, "checkId")?;
            let run_id: String = arg(&args, "runId")?;
            let cancelled = crate::doctor::cancel_doctor_login(check_id, run_id).await;
            Ok(Value::Bool(cancelled))
        }
        "doctor_login_status" => {
            let check_id: String = arg(&args, "checkId")?;
            let status = crate::doctor::doctor_login_status(check_id).await;
            Ok(serde_json::to_value(status).unwrap())
        }
        "send_doctor_login_code" => {
            let check_id: String = arg(&args, "checkId")?;
            let run_id: String = arg(&args, "runId")?;
            let code: String = arg(&args, "code")?;
            crate::doctor::send_doctor_login_code(check_id, run_id, code).await?;
            Ok(Value::Null)
        }
        "run_doctor_fix" => {
            let check_id: String = arg(&args, "checkId")?;
            let fix_type: doctor::FixType = arg(&args, "fixType")?;
            crate::doctor::run_doctor_fix(app_handle.clone(), check_id, fix_type).await?;
            Ok(Value::Null)
        }
        "run_doctor_update" => {
            let check_id: String = arg(&args, "checkId")?;
            let fix_type: doctor::FixType = arg(&args, "fixType")?;
            let command: String = arg(&args, "command")?;
            crate::doctor::run_doctor_update(check_id, fix_type, command).await?;
            Ok(Value::Null)
        }

        _ => Err(format!("Unknown command: {command}")),
    }
}

#[cfg(test)]
#[path = "web_server/blocking_guard_tests.rs"]
mod blocking_guard_tests;

#[cfg(test)]
mod tests {
    use super::{
        broadcast_web_event, control_create_image_args, emit_to_all, event_gap_payload,
        normalize_ws_client_id, origin_authority, request_authority, web_caller_rejection,
        web_client_id, ws_origin_allowed, DispatchCaller, WebEvent,
    };
    use axum::http::{header, HeaderMap, Uri};
    use serde_json::{json, Value};
    use std::collections::{BTreeMap, BTreeSet};

    // -------------------------------------------------------------------
    // Caller identity: same-host-only commands are closed to web callers
    // -------------------------------------------------------------------

    /// `commitMode` reaches the shared start bodies from both arms that
    /// take it. A control caller (`stagedctl`) that asks for the
    /// independent mode where it is unavailable gets a serial session and
    /// the reason in the response; the app's own web client gets the error
    /// the desktop commands give.
    #[test]
    fn start_arms_pass_the_commit_mode_and_only_control_callers_fall_back() {
        use crate::control_server::{Access, Actor, ControlGrant, Scope};
        let control = DispatchCaller::Control(ControlGrant {
            actor: Actor::App {
                grant_id: "g1".to_string(),
                client: "agent".to_string(),
            },
            scope: Scope::AllProjects,
            branch_id: None,
            access: Access::ReadWrite,
        });
        assert!(control.runs_serially_where_independent_is_unavailable());
        assert!(!DispatchCaller::Web.runs_serially_where_independent_is_unavailable());

        let source = include_str!("web_server.rs");
        let read_mode = "let commit_mode: Option<session_commands::CommitMode> = \
                         opt_arg(&args, \"commitMode\")?;";
        let (_, start_arm) = dispatch_arms(source)
            .into_iter()
            .find(|(patterns, _)| patterns.iter().any(|p| p == "start_branch_session"))
            .expect("dispatch should have a `start_branch_session` arm");
        assert!(start_arm.contains(read_mode), "{start_arm}");
        // The fallback is decided before the start, for a control caller
        // only, and its reason is put on the response afterwards.
        let gate = start_arm
            .find("if caller.runs_serially_where_independent_is_unavailable() {")
            .expect("the fallback is the caller's");
        let resolve = start_arm
            .find("session_commands::resolve_commit_mode_or_serial(")
            .expect("the fallback resolves the mode");
        let start = start_arm
            .find("session_commands::start_or_queue_branch_session_for_store(")
            .expect("the arm starts the session");
        let report = start_arm
            .find("result.serial_fallback_reason = serial_fallback_reason;")
            .expect("the response carries the reason");
        assert!(gate < resolve && resolve < start && start < report);
        assert!(start_arm.contains("(commit_mode, provider, None)"));
        // What was resolved is what is started: the mode and the provider
        // it was checked against.
        let call = &start_arm[start..report];
        assert!(call.contains("commit_mode,\n"), "{call}");
        assert!(call.contains("provider,\n"), "{call}");

        let queue_arm = dispatch_arm_body(source, "queue_branch_session");
        assert!(queue_arm.contains(read_mode), "{queue_arm}");
        let call = &queue_arm[queue_arm
            .find("session_commands::queue_branch_session_for_store(")
            .expect("the arm queues the session")..];
        assert!(call.contains("commit_mode,\n"), "{call}");
    }

    /// A control caller's grant names who is starting a session, and both
    /// start arms hand that name to the shared bodies so the row records it;
    /// a web caller is the user and records nothing.
    #[test]
    fn control_callers_record_their_actor_as_started_by_on_both_start_arms() {
        use crate::control_server::{Access, Actor, ControlGrant, Scope};
        let session_caller =
            DispatchCaller::Control(ControlGrant::for_session("s1".to_string(), 1, None));
        assert_eq!(session_caller.started_by().as_deref(), Some("session:s1"));
        let app_caller = DispatchCaller::Control(ControlGrant {
            actor: Actor::App {
                grant_id: "g1".to_string(),
                client: "agent".to_string(),
            },
            scope: Scope::AllProjects,
            branch_id: None,
            access: Access::ReadWrite,
        });
        assert_eq!(app_caller.started_by().as_deref(), Some("app:g1"));
        assert_eq!(DispatchCaller::Web.started_by(), None);

        // Pin the arms: each must pass the caller's actor into the shared
        // start body rather than the desktop command's `None`.
        let source = include_str!("web_server.rs");
        let (_, branch_arm) = dispatch_arms(source)
            .into_iter()
            .find(|(patterns, _)| patterns.iter().any(|p| p == "start_branch_session"))
            .expect("dispatch should have a `start_branch_session` arm");
        assert!(
            branch_arm.contains("caller.started_by()"),
            "start_branch_session must pass caller.started_by(): {branch_arm}"
        );
        let project_arm = dispatch_arm_body(source, "start_project_session");
        assert!(
            project_arm.contains("let started_by = caller.started_by();")
                && project_arm.contains("started_by,\n"),
            "start_project_session must pass caller.started_by(): {project_arm}"
        );
    }

    #[test]
    fn web_callers_cannot_reach_same_host_only_commands() {
        let control =
            DispatchCaller::Control(crate::control_server::ControlGrant::test_all_projects());
        for command in ["create_image", "open_in_app", "open_project"] {
            assert!(
                web_caller_rejection(command, &DispatchCaller::Web).is_some(),
                "{command} takes local paths, launches local apps or raises a \
                 native window and must be rejected for web callers"
            );
            assert!(
                web_caller_rejection(command, &control).is_none(),
                "{command} must stay reachable from the same-host control server"
            );
        }
        // Everything else is unaffected by caller identity.
        assert_eq!(
            web_caller_rejection("list_projects", &DispatchCaller::Web),
            None
        );

        // The check is only structural if dispatch() actually consults it
        // before running any arm: pin the call site. The needle is assembled
        // at runtime so this assertion's own source can't satisfy it.
        let call_site = format!("web_caller_rejection({}, &caller)", "command");
        assert!(
            include_str!("web_server.rs").contains(&call_site),
            "dispatch() must gate on web_caller_rejection before its match"
        );
    }

    // -------------------------------------------------------------------
    // get_tag_state through the control surface shows one project's tags
    // -------------------------------------------------------------------

    /// A control caller confined to one project (a connected app approved
    /// for it) gets the whole catalog but only its own project's
    /// assignments; an unconfined caller (a session, or an app approved for
    /// every project) and the web get everything. Pins that the arm goes through the helper, since
    /// `dispatch` itself can't run in a unit test.
    #[test]
    fn get_tag_state_filters_assignments_for_a_scoped_caller() {
        use super::confine_tag_state;
        use super::control_scope::reach;
        use crate::control_server::{Access, Actor, ControlGrant, Scope};
        use crate::store::{self, Store};

        let store = Store::in_memory().unwrap();
        let own = store::Project::named("alpha");
        let other = store::Project::named("beta");
        store.create_project(&own).unwrap();
        store.create_project(&other).unwrap();
        let group = store
            .create_tag_group(
                "Status",
                &[store::NewTag {
                    name: "Done".to_string(),
                    color: None,
                    icon: None,
                }],
            )
            .unwrap();
        let done = store.get_tag_state().unwrap().tags[0].id.clone();
        let q4 = store
            .create_tag(
                &store::NewTag {
                    name: "q4".to_string(),
                    color: None,
                    icon: None,
                },
                None,
                Some(&other.id),
            )
            .unwrap();
        store
            .set_project_group_tag(&own.id, &group.id, Some(&done))
            .unwrap();
        store
            .set_project_group_tag(&other.id, &group.id, Some(&done))
            .unwrap();
        let state = store.get_tag_state().unwrap();
        assert_eq!(state.assignments.len(), 3, "two Done, one q4");

        let scoped = DispatchCaller::Control(ControlGrant {
            actor: Actor::App {
                grant_id: "g1".to_string(),
                client: "agent".to_string(),
            },
            scope: Scope::Project(own.id.clone()),
            branch_id: None,
            access: Access::ReadWrite,
        });
        let confined = confine_tag_state(state.clone(), &reach(&scoped));
        assert_eq!(confined.groups.len(), 1);
        assert!(
            confined.tags.iter().any(|tag| tag.id == q4.id),
            "the whole catalog, another project's q4 included"
        );
        assert_eq!(
            confined
                .assignments
                .iter()
                .map(|a| (a.project_id.as_str(), a.tag_id.as_str()))
                .collect::<Vec<_>>(),
            vec![(own.id.as_str(), done.as_str())]
        );

        let all = DispatchCaller::Control(ControlGrant::test_all_projects());
        let session = DispatchCaller::Control(ControlGrant::for_session("s1".to_string(), 1, None));
        for unconfined in [all, session, DispatchCaller::Web] {
            let reach = reach(&unconfined);
            assert_eq!(
                confine_tag_state(state.clone(), &reach).assignments.len(),
                3
            );
        }

        let arm = dispatch_arm_body(include_str!("web_server.rs"), "get_tag_state");
        assert!(
            arm.contains("control_scope::reach(&caller)")
                && arm.contains("confine_tag_state(state, &reach)"),
            "the get_tag_state arm must confine assignments for control callers: {arm}"
        );
    }

    /// The two listing arms have no identifier for the scope check to
    /// compare, so each must filter its rows by the caller's reach. What the
    /// helpers keep is tested in `control_scope.rs`.
    #[test]
    fn listing_arms_filter_their_rows_by_the_callers_reach() {
        let source = include_str!("web_server.rs");
        for (command, helper) in [
            ("list_projects", "confine_projects(projects, &reach)"),
            (
                "get_active_sessions",
                "confine_active_sessions(sessions, &reach)",
            ),
        ] {
            let arm = dispatch_arm_body(source, command);
            assert!(
                arm.contains("control_scope::reach(&caller)") && arm.contains(helper),
                "the {command} arm must filter by the caller's reach: {arm}"
            );
        }
    }

    // -------------------------------------------------------------------
    // create_image through the control surface can't make invisible artifacts
    // -------------------------------------------------------------------

    #[test]
    fn control_create_image_rejects_pending_images() {
        // A pending image is hidden until a session attaches it — invisible
        // through the control surface, so rejected regardless of the CLI
        // behaving (a raw POST to the control port hits this too).
        let err = control_create_image_args(&json!({
            "branchId": "b1", "projectId": "p1",
            "filePath": "/tmp/x.png", "pending": true,
        }))
        .unwrap_err();
        assert!(err.contains("pending"), "got: {err}");
    }

    #[test]
    fn control_create_image_rejects_missing_branch_id() {
        // Project-scoped images are write-only — nothing lists or renders
        // them — so a branch is required.
        for args in [
            json!({ "projectId": "p1", "filePath": "/tmp/x.png" }),
            json!({ "branchId": null, "projectId": "p1", "filePath": "/tmp/x.png" }),
        ] {
            let err = control_create_image_args(&args).unwrap_err();
            assert!(err.contains("branchId"), "got: {err}");
        }
    }

    #[test]
    fn control_create_image_rejects_relative_file_paths() {
        // The path is opened by the app process, so a relative one would
        // resolve against the app's cwd rather than the caller's; the CLI
        // sends absolute paths and a raw POST gets the same rule.
        for file_path in ["rel/x.png", "./x.png", "x.png", "../x.png", ""] {
            let err = control_create_image_args(&json!({
                "branchId": "b1", "projectId": "p1", "filePath": file_path,
            }))
            .unwrap_err();
            assert!(
                err.contains("absolute"),
                "{file_path:?} should be rejected as non-absolute, got: {err}"
            );
        }
    }

    #[test]
    fn control_create_image_accepts_branch_scoped_non_pending_args() {
        // pending omitted and pending:false are equivalent — the dispatch
        // arm pins the impl call to pending=Some(false) either way.
        for args in [
            json!({ "branchId": "b1", "projectId": "p1", "filePath": "/tmp/x.png" }),
            json!({
                "branchId": "b1", "projectId": "p1",
                "filePath": "/tmp/x.png", "pending": false,
            }),
        ] {
            let (branch_id, project_id, file_path) = control_create_image_args(&args).unwrap();
            assert_eq!(branch_id, "b1");
            assert_eq!(project_id, "p1");
            assert_eq!(file_path, "/tmp/x.png");
        }
    }

    #[test]
    fn ws_origin_same_origin_is_allowed() {
        assert!(ws_origin_allowed(
            Some("https://mac.example.com:5175"),
            Some("mac.example.com:5175"),
            None
        ));
        // Hosts are case-insensitive; browsers lowercase `Origin` but a client
        // may not lowercase `Host`.
        assert!(ws_origin_allowed(
            Some("https://mac.example.com:5175"),
            Some("Mac.Example.com:5175"),
            None
        ));
        // Default port on both sides: neither header carries one.
        assert!(ws_origin_allowed(
            Some("https://mac.example.com"),
            Some("mac.example.com"),
            None
        ));
    }

    #[test]
    fn ws_origin_different_host_is_rejected() {
        assert!(!ws_origin_allowed(
            Some("https://evil.example:5175"),
            Some("mac.example.com:5175"),
            None
        ));
        // A host that merely contains ours is still another origin.
        assert!(!ws_origin_allowed(
            Some("https://mac.example.com.evil.example:5175"),
            Some("mac.example.com:5175"),
            None
        ));
        // `Origin: null` (sandboxed iframe) and malformed values never match.
        assert!(!ws_origin_allowed(
            Some("null"),
            Some("mac.example.com:5175"),
            None
        ));
        assert!(!ws_origin_allowed(
            Some(""),
            Some("mac.example.com:5175"),
            None
        ));
        assert!(!ws_origin_allowed(
            Some("https://"),
            Some("mac.example.com:5175"),
            None
        ));
        // No authority to compare against at all (neither Host nor
        // `:authority`): the handler must not fall open.
        assert!(!ws_origin_allowed(
            Some("https://mac.example.com:5175"),
            None,
            None
        ));
    }

    #[test]
    fn ws_origin_h2_handshake_uses_uri_authority_when_host_is_absent() {
        // RFC 8441 extended CONNECT over h2: no Host header, the authority is
        // in `:authority`, which hyper exposes as the request URI's authority.
        let headers = HeaderMap::new();
        let uri = Uri::from_static("https://mac.example.com:5175/api/events?clientId=web-1");
        let authority = request_authority(&headers, &uri);
        assert_eq!(authority, Some("mac.example.com:5175"));
        assert!(ws_origin_allowed(
            Some("https://mac.example.com:5175"),
            authority,
            None
        ));
        // A same-origin page on h2 against the default port.
        let uri = Uri::from_static("https://mac.example.com/api/events");
        assert!(ws_origin_allowed(
            Some("https://mac.example.com"),
            request_authority(&headers, &uri),
            None
        ));
    }

    #[test]
    fn ws_origin_h2_handshake_with_mismatched_uri_authority_is_rejected() {
        let headers = HeaderMap::new();
        let uri = Uri::from_static("https://mac.example.com:5175/api/events");
        let authority = request_authority(&headers, &uri);
        assert!(!ws_origin_allowed(
            Some("https://evil.example:5175"),
            authority,
            None
        ));
        assert!(!ws_origin_allowed(
            Some("https://mac.example.com:5176"),
            authority,
            None
        ));
        // An origin-form request URI (HTTP/1.1 without Host) has no authority
        // to fall back to, so the check fails closed.
        let uri = Uri::from_static("/api/events");
        assert_eq!(request_authority(&headers, &uri), None);
        assert!(!ws_origin_allowed(
            Some("https://mac.example.com:5175"),
            request_authority(&headers, &uri),
            None
        ));
    }

    #[test]
    fn request_authority_prefers_host_header_over_uri() {
        // HTTP/1.1: Host wins even if the request line carried an absolute URI.
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "mac.example.com:5175".parse().unwrap());
        let uri = Uri::from_static("https://other.example:5175/api/events");
        assert_eq!(
            request_authority(&headers, &uri),
            Some("mac.example.com:5175")
        );
    }

    #[test]
    fn ws_origin_different_port_is_rejected() {
        assert!(!ws_origin_allowed(
            Some("https://mac.example.com:5176"),
            Some("mac.example.com:5175"),
            None
        ));
        // An explicit port is not the same authority as an implied one.
        assert!(!ws_origin_allowed(
            Some("https://mac.example.com"),
            Some("mac.example.com:5175"),
            None
        ));
        assert!(!ws_origin_allowed(
            Some("https://mac.example.com:5175"),
            Some("mac.example.com"),
            None
        ));
    }

    #[test]
    fn ws_origin_absent_is_allowed() {
        // Non-browser clients (curl, scripts) send no Origin.
        assert!(ws_origin_allowed(None, Some("mac.example.com:5175"), None));
        assert!(ws_origin_allowed(None, None, None));
    }

    #[test]
    fn ws_origin_vite_dev_host_is_allowed_when_configured() {
        // `just dev-web`: the page is on the Vite origin, and Vite's proxy
        // rewrites Host to localhost:5175 while forwarding the browser's Origin.
        assert!(ws_origin_allowed(
            Some("https://mac.example.com:23456"),
            Some("localhost:5175"),
            Some("mac.example.com:23456")
        ));
        // The dev authority is exact too: another port on the dev host, or
        // another host on the dev port, is not the Vite origin.
        assert!(!ws_origin_allowed(
            Some("https://mac.example.com:23457"),
            Some("localhost:5175"),
            Some("mac.example.com:23456")
        ));
        assert!(!ws_origin_allowed(
            Some("https://evil.example:23456"),
            Some("localhost:5175"),
            Some("mac.example.com:23456")
        ));
        // Without the dev authority configured the same handshake is refused.
        assert!(!ws_origin_allowed(
            Some("https://mac.example.com:23456"),
            Some("localhost:5175"),
            None
        ));
    }

    #[test]
    fn origin_authority_strips_scheme_and_anything_after_the_authority() {
        assert_eq!(origin_authority("https://host:5175"), Some("host:5175"));
        assert_eq!(origin_authority("http://host"), Some("host"));
        assert_eq!(origin_authority(" https://host:5175 "), Some("host:5175"));
        // Origins never carry a path, but a forged value must not smuggle one
        // past the comparison.
        assert_eq!(
            origin_authority("https://host:5175/x?y#z"),
            Some("host:5175")
        );
        assert_eq!(origin_authority("null"), None);
        assert_eq!(origin_authority("https://"), None);
        assert_eq!(origin_authority(""), None);
    }

    #[test]
    fn ws_client_id_drops_blank_and_reserved_ids() {
        // A normal web id (a UUID in practice) is trimmed and kept.
        assert_eq!(
            normalize_ws_client_id(Some(" 3f1a-uuid ".into())),
            Some("3f1a-uuid".into())
        );
        assert_eq!(normalize_ws_client_id(None), None);
        assert_eq!(normalize_ws_client_id(Some("   ".into())), None);

        // The native-window namespace is reserved: dropped rather than tracked,
        // so no TTL-exempt entry is minted and the close path can't aim
        // `disconnect_client` at a real window.
        assert_eq!(normalize_ws_client_id(Some("tauri-main".into())), None);
        assert_eq!(normalize_ws_client_id(Some("tauri-win-2".into())), None);
        // Trimming happens first, so padding can't smuggle one through.
        assert_eq!(normalize_ws_client_id(Some(" tauri-main ".into())), None);
    }

    #[test]
    fn web_client_id_rejects_the_reserved_namespace() {
        assert_eq!(
            web_client_id(&json!({ "clientId": "3f1a-uuid" })),
            Ok("3f1a-uuid".to_string())
        );

        for reserved in ["tauri-main", "tauri-win-2", "tauri-"] {
            let err = web_client_id(&json!({ "clientId": reserved }))
                .expect_err("reserved client ids must be rejected");
            assert!(err.contains(reserved), "unexpected error: {err}");
            assert!(err.contains("reserved"), "unexpected error: {err}");
        }

        // Non-reserved lookalikes still pass; the missing/invalid cases keep
        // `arg`'s errors.
        assert!(web_client_id(&json!({ "clientId": "TAURI-main" })).is_ok());
        assert!(web_client_id(&json!({})).is_err());
        assert!(web_client_id(&json!({ "clientId": 7 })).is_err());
    }

    /// A payload that counts how many times it is serialized.
    #[derive(Clone)]
    struct CountedPayload<'a>(&'a std::sync::atomic::AtomicUsize);

    impl serde::Serialize for CountedPayload<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            serializer.serialize_str("payload")
        }
    }

    #[test]
    fn web_events_are_serialized_only_while_a_client_is_connected() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let serialized = AtomicUsize::new(0);
        let payload = CountedPayload(&serialized);
        let (tx, _) = tokio::sync::broadcast::channel::<WebEvent>(4);

        // Nobody connected: nothing is serialized and nothing is queued.
        assert!(!broadcast_web_event(&tx, "action_output", &payload));
        assert_eq!(serialized.load(Ordering::SeqCst), 0);
        assert!(tx.is_empty());

        // A connected client gets the events sent from then on.
        let mut client = tx.subscribe();
        assert!(broadcast_web_event(&tx, "action_output", &payload));
        assert_eq!(serialized.load(Ordering::SeqCst), 1);
        let event = client.try_recv().unwrap();
        assert_eq!(event.event_name, "action_output");
        assert_eq!(
            serde_json::from_str::<Value>(&event.payload).unwrap(),
            json!({ "event": "action_output", "payload": "payload" })
        );
        assert!(client.try_recv().is_err());

        // Once it disconnects, events are skipped again.
        drop(client);
        assert!(!broadcast_web_event(&tx, "action_output", &payload));
        assert_eq!(serialized.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn emit_to_all_reaches_the_window_and_only_connected_web_clients() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tauri::{Listener, Manager};

        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("failed to build mock app");
        let (tx, _) = tokio::sync::broadcast::channel::<WebEvent>(4);
        app.manage(tx.clone());
        let (heard_tx, heard) = std::sync::mpsc::channel();
        app.listen("action_output", move |event| {
            let _ = heard_tx.send(event.payload().to_string());
        });
        let serialized = AtomicUsize::new(0);
        let payload = CountedPayload(&serialized);

        // No web client: the Tauri side still gets the event.
        emit_to_all(app.handle(), "action_output", payload.clone());
        assert_eq!(heard.try_recv().unwrap(), "\"payload\"");
        let for_tauri_alone = serialized.swap(0, Ordering::SeqCst);

        // A web client costs exactly one more serialization, and gets it.
        let mut client = tx.subscribe();
        emit_to_all(app.handle(), "action_output", payload.clone());
        assert_eq!(heard.try_recv().unwrap(), "\"payload\"");
        assert_eq!(serialized.load(Ordering::SeqCst), for_tauri_alone + 1);
        assert_eq!(client.try_recv().unwrap().event_name, "action_output");
        assert!(client.try_recv().is_err());
    }

    #[test]
    fn event_gap_payload_requests_full_client_recovery() {
        assert_eq!(
            serde_json::from_str::<Value>(&event_gap_payload()).unwrap(),
            json!({
                "event": "transport:event-gap",
                "payload": null,
            })
        );
    }

    #[test]
    fn web_dispatch_covers_tauri_commands() {
        let tauri_commands = extract_generate_handler_commands(include_str!("lib.rs"));
        let dispatch_commands = extract_dispatch_commands(include_str!("web_server.rs"));

        let missing = tauri_commands
            .difference(&dispatch_commands)
            .cloned()
            .collect::<Vec<_>>();

        assert!(
            missing.is_empty(),
            "web_server::dispatch is missing command arms for: {missing:#?}"
        );
    }

    // -------------------------------------------------------------------
    // The route or stagedctl command is named on slow store reports
    // -------------------------------------------------------------------

    /// The hop every `blocking_json` / `blocking_store_json` arm makes: the
    /// work runs on the pool for the route the dispatch was named for.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn blocking_json_runs_for_the_route_that_asked() {
        use crate::store::caller::{self, Caller};

        fn caller_here() -> Result<Option<String>, String> {
            Ok(caller::current().map(|caller| caller.to_string()))
        }
        let for_web = caller::naming(
            Caller::web_route("get_session_messages"),
            super::blocking_json(caller_here),
        )
        .await;
        assert_eq!(
            for_web,
            Ok(json!("web route /api/invoke/get_session_messages"))
        );
        let for_stagedctl = caller::naming(
            Caller::stagedctl("list_projects"),
            super::blocking_store_json(|| Ok(caller::current().map(|caller| caller.to_string()))),
        )
        .await;
        assert_eq!(for_stagedctl, Ok(json!("stagedctl list_projects")));
    }

    /// `dispatch` can't run in a unit test, so the rest is pinned in the
    /// source. Both transports enter through `dispatch_named`, and an arm
    /// that hands work to the blocking pool itself does it through
    /// `store::caller::carrying`: a bare `spawn_blocking` starts with no
    /// caller, and a slow store report from it would not name the route.
    #[test]
    fn every_arm_keeps_the_callers_name_across_its_hop_to_the_blocking_pool() {
        let source = include_str!("web_server.rs");
        let mut bare = Vec::new();
        let mut hops = 0;
        for (commands, body) in dispatch_arms(source) {
            for (at, _) in body.match_indices("spawn_blocking(") {
                hops += 1;
                let argument = body[at + "spawn_blocking(".len()..].trim_start();
                if !argument.starts_with("store::caller::carrying(") {
                    bare.push(commands.join(" | "));
                }
            }
        }
        assert!(hops > 0, "the scan found no `spawn_blocking(` in any arm");
        assert!(
            bare.is_empty(),
            "these arms call `spawn_blocking` without `store::caller::carrying`, so their \
             store work is reported with no caller: {bare:?}"
        );

        for (transport, source, entry) in [
            (
                "the web server's invoke route",
                source,
                "match dispatch_named(&command, args, &state.app_handle, DispatchCaller::Web)",
            ),
            (
                "the control server",
                include_str!("control_server.rs"),
                "match crate::web_server::dispatch_named(",
            ),
        ] {
            assert!(
                source.contains(entry),
                "{transport} must enter through `dispatch_named`"
            );
        }
        assert!(
            !include_str!("control_server.rs").contains("crate::web_server::dispatch("),
            "the control server must not call `dispatch` unnamed"
        );
    }

    /// An expression arm whose call rustfmt wraps has no block, so slicing by
    /// braces alone ended it on its first line, with a `(` still open. The
    /// blocking guard's scan then panicked on `list_transferring_projects`.
    #[test]
    fn dispatch_arms_keep_wrapped_expression_arms_whole() {
        let source = r#"
    match command {
        "guard_wrapped_call" => Ok(serde_json::to_value(
            crate::module::listing(),
        )
        .unwrap()),
        "guard_wrapped_list" => Ok(json!([
            "{ (",
        ])),
        "guard_one_line" | "guard_alias" => Ok(Value::Null),
        "guard_block" => {
            let value = compute(
                "a {",
            );
            Ok(value)
        }
        _ => Err(String::new()),
    }
"#;
        let arms: BTreeMap<String, String> = dispatch_arms(source)
            .into_iter()
            .map(|(commands, body)| (commands.join(" | "), body))
            .collect();

        let names: Vec<&str> = arms.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            [
                "guard_block",
                "guard_one_line | guard_alias",
                "guard_wrapped_call",
                "guard_wrapped_list",
            ]
        );
        assert!(
            arms["guard_wrapped_call"]
                .ends_with("crate::module::listing(),\n        )\n        .unwrap()),\n"),
            "{}",
            arms["guard_wrapped_call"]
        );
        assert!(arms["guard_wrapped_list"].ends_with("])),\n"));
        assert!(arms["guard_block"].ends_with("Ok(value)\n        }\n"));
        assert_eq!(
            arms["guard_one_line | guard_alias"].lines().count(),
            1,
            "{}",
            arms["guard_one_line | guard_alias"]
        );
    }

    /// Having an arm is not the same as having the *same* arm — which is the
    /// gap `web_dispatch_covers_tauri_commands` can't see. This one had drifted:
    /// it cancelled through `SessionRegistry::cancel` alone, so a browser Stop
    /// on a session no longer registered — deregistered before its
    /// post-completion hooks ran — would flip no token and write no status, and
    /// `session_runner`'s queued follow-up would drain anyway.
    ///
    /// The web server only starts when explicitly opted in, so a drifted arm
    /// has few users to notice it diverging — which is why it needs a test.
    ///
    /// Both transports now share one body; the behaviour it must have is pinned
    /// by
    /// `session_commands::tests::cancelling_an_unregistered_session_records_the_stop_in_the_store`,
    /// and this keeps the web arm reaching it.
    #[test]
    fn web_cancel_session_takes_the_shared_store_write_fallback() {
        let arm = dispatch_arm_body(include_str!("web_server.rs"), "cancel_session");

        assert!(
            arm.contains("session_commands::cancel_session_impl"),
            "the web `cancel_session` arm must call the shared body, not cancel \
             through the registry alone: {arm}"
        );
    }

    /// The delete arms must reach the bodies the Tauri commands use. The
    /// artifact deletes kick the branch queue after the delete — a queued
    /// commit is the barrier in front of everything queued behind it — and the
    /// branch deletes stop the branch's sessions before the cascade takes
    /// their rows; an arm that re-implemented either inline would drop that
    /// without any compile error.
    #[test]
    fn web_delete_arms_share_the_tauri_bodies() {
        let source = include_str!("web_server.rs");
        for (command, body) in [
            ("delete_note", "note_commands::delete_note_impl("),
            (
                "delete_project_note",
                "note_commands::delete_project_note_impl(",
            ),
            ("delete_review", "timeline::delete_review_impl("),
            (
                "delete_pending_commit",
                "timeline::delete_pending_commit_impl(",
            ),
            ("delete_session", "session_commands::delete_session_impl("),
            ("delete_branch", "branch_teardown::delete_branch_impl("),
            (
                "remove_project_repo",
                "branch_teardown::remove_project_repo_impl(",
            ),
            ("delete_project", "branch_teardown::delete_project_impl("),
        ] {
            let arm = dispatch_arm_body(source, command);
            assert!(
                arm.contains(body),
                "the web `{command}` arm must call `{body}`, not delete inline: {arm}"
            );
        }
    }

    /// The all-projects lists and the one-project branch list must read a
    /// branch the same way on both transports, or a card's status would
    /// change with whichever read painted it last. The arms can't run in a
    /// unit test, so pin that each calls the body the desktop command does.
    #[test]
    fn web_project_list_arms_share_the_tauri_bodies() {
        let source = include_str!("web_server.rs");
        for (command, body) in [
            (
                "list_branches_by_project",
                "project_commands::list_branches_by_project_impl(",
            ),
            (
                "list_project_repos_by_project",
                "project_commands::list_project_repos_by_project_impl(",
            ),
            (
                "list_branches_for_project",
                "branches::project_branches_with_workdirs(",
            ),
        ] {
            let arm = dispatch_arm_body(source, command);
            assert!(
                arm.contains(body),
                "the web `{command}` arm must call `{body}`: {arm}"
            );
        }
    }

    /// The reads a notes list sends for all of its rows at once
    /// (`get_session_wakeups`, `list_child_sessions_by_parent`) answer from
    /// one store reader. The arms can't run in a unit test, so pin that each
    /// hands the body the desktop command runs, and nothing else that reads
    /// the store, to the blocking pool.
    #[test]
    fn web_batched_row_arms_share_the_tauri_bodies_off_the_runtime() {
        let source = include_str!("web_server.rs");
        for (command, key, body, command_source) in [
            (
                "get_session_wakeups",
                "\"sessionIds\"",
                "wakeup_states(",
                include_str!("session_wakeups/commands.rs"),
            ),
            (
                "list_child_sessions_by_parent",
                "\"parentSessionIds\"",
                "child_sessions_by_parent(",
                include_str!("session_commands/child_sessions.rs"),
            ),
        ] {
            let arm = dispatch_arm_body(source, command);
            let handoff = arm
                .find("blocking_json(")
                .unwrap_or_else(|| panic!("the web `{command}` arm must use blocking_json: {arm}"));
            assert!(
                arm[handoff..].contains(body),
                "the web `{command}` arm must call `{body}` on the blocking pool: {arm}"
            );
            assert_eq!(
                arm.matches("store.").count(),
                0,
                "the web `{command}` arm must reach the store through `{body}` alone: {arm}"
            );
            assert!(
                arm.contains(key),
                "the web `{command}` arm must read the ids from {key}: {arm}"
            );
            assert!(
                command_source.contains(&format!("store_blocking(move || {body}")),
                "the `{command}` command must hand `{body}` to store_blocking"
            );
        }
    }

    /// One of those requests holds a store reader for as long as its list
    /// of ids is, and a web request body has room for over a million. The
    /// limit is in the body each arm shares with its command
    /// (`store::check_id_count`, tested where the bodies are), ahead of the
    /// store, under the argument's own name.
    #[test]
    fn web_batched_row_arms_refuse_a_list_over_the_request_limit() {
        for (name, key, body_source) in [
            (
                "fn wakeup_states(",
                "sessionIds",
                include_str!("session_wakeups/changed.rs"),
            ),
            (
                "fn child_sessions_by_parent(",
                "parentSessionIds",
                include_str!("session_commands/child_sessions.rs"),
            ),
        ] {
            let from = body_source
                .find(name)
                .unwrap_or_else(|| panic!("no `{name}`"));
            let body = &body_source[from..];
            let body = &body[..body.find("\n}\n").expect("the end of the body")];
            let check = body
                .find(&format!("check_id_count(\"{key}\", "))
                .unwrap_or_else(|| panic!("`{name}` must check how many {key} it was sent"));
            let read = body
                .find("store\n")
                .or_else(|| body.find("store."))
                .unwrap_or_else(|| panic!("`{name}` reads the store"));
            assert!(
                check < read,
                "`{name}` must refuse a long list before it reads the store: {body}"
            );
        }
    }

    /// Those two take any session ids, and a control caller may be confined
    /// to one project: a list of ids has no single project to hold it to. So
    /// they stay off the control surface, as the one-session reads they
    /// stand in for are.
    #[test]
    fn batched_row_reads_are_not_control_commands() {
        use super::control_scope::check_with_store;
        use crate::control_server::{ControlGrant, ALLOWED_COMMANDS};
        use crate::store::Store;

        let store = Store::in_memory().unwrap();
        let grant = ControlGrant::test_all_projects();
        for (command, args) in [
            ("get_session_wakeups", json!({ "sessionIds": [] })),
            (
                "list_child_sessions_by_parent",
                json!({ "parentSessionIds": [] }),
            ),
        ] {
            assert!(
                !ALLOWED_COMMANDS.contains(&command),
                "{command} must not be reachable through the control server"
            );
            assert!(
                check_with_store(command, &args, &grant, &store).is_err(),
                "{command} must have no control scope rule"
            );
        }
    }

    /// The all-projects lists carry every project's rows, so they must stay
    /// off the control surface, where a caller may be confined to one
    /// project: no scope rule means the scope check refuses them, and the control
    /// server's allowlist never lets them that far.
    #[test]
    fn all_projects_lists_are_not_control_commands() {
        use super::control_scope::check_with_store;
        use crate::control_server::{ControlGrant, ALLOWED_COMMANDS};
        use crate::store::Store;

        let store = Store::in_memory().unwrap();
        let grant = ControlGrant::test_all_projects();
        for command in ["list_branches_by_project", "list_project_repos_by_project"] {
            assert!(
                !ALLOWED_COMMANDS.contains(&command),
                "{command} must not be reachable through the control server"
            );
            assert!(
                check_with_store(command, &serde_json::json!({}), &grant, &store).is_err(),
                "{command} must have no control scope rule"
            );
        }
    }

    /// A note delete reads every note body that embeds media and every chat
    /// attachment list, and cascades a session's messages, on the one store
    /// connection. Inline, that held the tokio worker that also services
    /// `/api/events`; the desktop commands moved to the blocking pool for the
    /// same scans. The project-note arm also used to carry its own copy of the
    /// delete, which is what the second half rules out. The handoff may be a
    /// direct `spawn_blocking` or one of the `blocking_json` helpers, which
    /// wrap it (the same forms `blocking_guard_tests` accepts).
    #[test]
    fn web_note_delete_arms_run_under_spawn_blocking() {
        let source = include_str!("web_server.rs");
        for command in ["delete_note", "delete_project_note"] {
            let arm = dispatch_arm_body(source, command);
            assert!(
                ["spawn_blocking(", "blocking_json(", "blocking_store_json("]
                    .iter()
                    .any(|handoff| arm.contains(handoff)),
                "the web `{command}` arm must run its body on the blocking pool: {arm}"
            );
        }

        let arm = dispatch_arm_body(source, "delete_project_note");
        for inline in [
            ".delete_project_note(",
            "cleanup_unreferenced(",
            ".delete_session(",
        ] {
            assert!(
                !arm.contains(inline),
                "the web `delete_project_note` arm must not delete around the shared \
                 body (`{inline}`): {arm}"
            );
        }
    }

    /// The text of the Tauri command `name` in `lib.rs`: from its `fn` to the
    /// next command's attribute.
    fn tauri_command_source(name: &str) -> &'static str {
        let lib = include_str!("lib.rs");
        let marker = format!("fn {name}(");
        let start = lib
            .find(&marker)
            .unwrap_or_else(|| panic!("lib.rs should define the `{name}` command"));
        let rest = &lib[start..];
        let end = rest.find("#[tauri::command").unwrap_or(rest.len());
        &rest[..end]
    }

    /// Creating a project goes through one body from the desktop window, the
    /// browser and the control server. The arm used to carry its own copy,
    /// which had drifted: no duplicate-name check, no `sq` check before a
    /// remote project, and a worktree with no setup actions after it.
    #[test]
    fn web_create_project_shares_the_tauri_body() {
        let body = "project_commands::create_project_and_setup(";
        let arm = dispatch_arm_body(include_str!("web_server.rs"), "create_project");
        let command = tauri_command_source("create_project");
        for (what, source) in [
            ("web `create_project` arm", arm.as_str()),
            ("`create_project` Tauri command", command),
        ] {
            assert!(
                source.contains(body),
                "the {what} must call the shared body: {source}"
            );
            for inline in [
                ".create_project(",
                ".create_project_repo(",
                ".create_branch(",
                "create_project_impl(",
                "setup_worktree_sync(",
                "claim_and_run_prerun_actions(",
            ] {
                assert!(
                    !source.contains(inline),
                    "the {what} must not create around the shared body (`{inline}`): {source}"
                );
            }
        }
    }

    /// Adding a repo goes through one body too, setup included. The arm used
    /// to stop at the rows, which left a local branch without a worktree or
    /// its setup actions unless a window happened to be open, and a repo
    /// joining a running workspace never cloned into it.
    #[test]
    fn web_add_project_repo_shares_the_tauri_body() {
        let body = "project_commands::add_project_repo_and_setup(";
        let arm = dispatch_arm_body(include_str!("web_server.rs"), "add_project_repo");
        let command = tauri_command_source("add_project_repo");
        for (what, source) in [
            ("web `add_project_repo` arm", arm.as_str()),
            ("`add_project_repo` Tauri command", command),
        ] {
            assert!(
                source.contains(body),
                "the {what} must call the shared body: {source}"
            );
            for inline in [
                "add_project_repo_impl(",
                "spawn_project_repo_setup(",
                ".create_project_repo(",
            ] {
                assert!(
                    !source.contains(inline),
                    "the {what} must not add around the shared body (`{inline}`): {source}"
                );
            }
        }
    }

    /// The control and web halves of a `dispatch` arm that branches on its
    /// caller ahead of `body`, the shared call both halves feed.
    fn caller_branches<'a>(arm: &'a str, control: &str, body: &str) -> (&'a str, &'a str) {
        let control_at = arm
            .find(control)
            .unwrap_or_else(|| panic!("the arm should branch on `{control}`: {arm}"));
        let web_at = arm
            .find("DispatchCaller::Web =>")
            .expect("the arm should have a web branch");
        let body_at = arm.find(body).expect("the arm should call the shared body");
        assert!(
            control_at < web_at && web_at < body_at,
            "the arm must settle its request before the shared body runs: {arm}"
        );
        (&arm[control_at..web_at], &arm[web_at..body_at])
    }

    /// A project made through the control server records who made it, and
    /// its request is checked in the app first, since no form checked it.
    /// A project made in the desktop window or a browser is the user's own:
    /// it names no creator, so `projects.created_by` stays NULL.
    #[test]
    fn only_a_control_caller_creates_a_project_with_a_creator() {
        let arm = dispatch_arm_body(include_str!("web_server.rs"), "create_project");
        let (control, web) = caller_branches(
            &arm,
            "DispatchCaller::Control(grant) =>",
            "project_commands::create_project_and_setup(",
        );
        for needed in [
            "project_commands::control_create_project_request(",
            "ProjectCreator::for_grant(grant)",
            "control_project_args::create_project(&args)?",
        ] {
            assert!(
                control.contains(needed),
                "a control `create_project` must go through `{needed}`: {control}"
            );
        }
        let command = tauri_command_source("create_project");
        for (what, source) in [
            ("web branch of the `create_project` arm", web),
            ("`create_project` Tauri command", command),
        ] {
            assert!(
                source.contains("created_by: None") && source.contains("pr_note: None"),
                "the {what} must name no creator and write no note: {source}"
            );
            assert!(
                !source.contains("ProjectCreator"),
                "the {what} must not name a creator: {source}"
            );
        }
    }

    /// A control caller's repo is checked in the app before it is added. A
    /// web caller's arguments come from a form that already checked them,
    /// and go to the shared body as they are, as the desktop command's do.
    #[test]
    fn only_a_control_caller_has_its_added_repo_checked_in_the_app() {
        let arm = dispatch_arm_body(include_str!("web_server.rs"), "add_project_repo");
        let (control, web) = caller_branches(
            &arm,
            "DispatchCaller::Control(_) =>",
            "project_commands::add_project_repo_and_setup(",
        );
        for needed in [
            "control_project_args::add_project_repo(&args)?",
            "project_commands::control_add_repo_request(",
        ] {
            assert!(
                control.contains(needed),
                "a control `add_project_repo` must go through `{needed}`: {control}"
            );
        }
        let command = tauri_command_source("add_project_repo");
        for (what, source) in [
            ("web branch of the `add_project_repo` arm", web),
            ("`add_project_repo` Tauri command", command),
        ] {
            assert!(
                source.contains("reason: None") && source.contains("pr_note: None"),
                "the {what} must pass no reason and write no note: {source}"
            );
            assert!(
                source.contains("refuse_branch_in_use: false"),
                "the {what} must not refuse a branch the form let the user pick: {source}"
            );
            assert!(
                !source.contains("control_"),
                "the {what} must not run the control checks: {source}"
            );
        }
    }

    /// A note moved or copied through the control server goes through the
    /// transfer the app's windows run: one call, with the app's own
    /// repo-adding step, whoever asks. `note_transfer_arms` runs the arm
    /// bodies for real, for both callers, with a stand-in for that step.
    /// What it cannot run is pinned here: that `dispatch` hands each command
    /// to its body with the app's step and nothing else, and that the
    /// desktop command is the same transfer.
    #[test]
    fn note_transfers_run_the_one_transfer_whoever_asks() {
        let source = include_str!("web_server.rs");
        let desktop = include_str!("note_transfer.rs");
        for (command, body, transfer) in [
            (
                "move_note_to_project",
                "branch_note",
                "transfer_branch_note(",
            ),
            (
                "copy_note_to_project",
                "branch_note",
                "transfer_branch_note(",
            ),
            (
                "move_project_note_to_project",
                "project_note",
                "transfer_project_note(",
            ),
            (
                "copy_project_note_to_project",
                "project_note",
                "transfer_project_note(",
            ),
        ] {
            let (_, arm) = dispatch_arms(source)
                .into_iter()
                .find(|(patterns, _)| patterns.iter().any(|p| p == command))
                .unwrap_or_else(|| panic!("dispatch should have a `{command}` arm"));
            // The arm passes the request and the caller on as they came,
            // with the app's own step for adding a repo.
            assert!(
                arm.contains(&format!(
                    "note_transfer_arms::{body}(&store, command, &args, &caller, |project_id, key| {{"
                )) && arm.contains("crate::note_transfer::add_repo_to_project("),
                "the `{command}` arm must run `{body}` with the shared repo-adding step: {arm}"
            );
            for inline in [
                "DispatchCaller::",
                "transfer_branch_note",
                "transfer_project_note",
            ] {
                assert!(
                    !arm.contains(inline),
                    "the `{command}` arm must leave `{inline}` to its body: {arm}"
                );
            }

            // The desktop command is the same transfer with the same step.
            let marker = format!("pub async fn {command}(");
            let start = desktop
                .find(&marker)
                .unwrap_or_else(|| panic!("note_transfer.rs should define `{command}`"));
            let rest = &desktop[start..];
            let end = rest[1..]
                .find("#[tauri::command")
                .map(|at| at + 1)
                .or_else(|| rest.find("#[cfg(test)]"))
                .unwrap_or(rest.len());
            assert!(
                rest[..end].contains(transfer),
                "the `{command}` Tauri command must call `{transfer}`: {}",
                &rest[..end]
            );
        }
    }

    /// The web editor saves through the same body as the desktop one, so the
    /// two can't drift apart; in particular, neither collects the media an
    /// edit removed (see `note_commands::update_note_impl`).
    #[test]
    fn web_update_note_shares_the_tauri_body() {
        let arm = dispatch_arm_body(include_str!("web_server.rs"), "update_note");
        assert!(
            arm.contains("note_commands::update_note_impl("),
            "the web `update_note` arm must call the shared body: {arm}"
        );
        assert!(
            !arm.contains("update_written_note("),
            "the web `update_note` arm must not save around the shared body: {arm}"
        );
    }

    /// A web resume goes through the desktop command's body, `prepare_resume`
    /// included, so it waits out a Stop's backfill and refuses a
    /// `disconnected` row as the desktop one does, instead of a copy that
    /// drifts from it.
    #[test]
    fn web_resume_session_shares_the_tauri_body() {
        let arm = dispatch_arm_body(include_str!("web_server.rs"), "resume_session");
        assert!(
            arm.contains("session_commands::resume_or_queue_session_for_store("),
            "the web `resume_session` arm must call the shared body: {arm}"
        );
        assert!(
            !arm.contains("start_session("),
            "the web `resume_session` arm must not start the run around the shared body: {arm}"
        );
    }

    /// Arms that write a `running` session row or a workspace status and then
    /// await must run that work through [`detached`]: the request future is
    /// dropped at its next `.await` when the client disconnects (see the module
    /// docs), and a dropped arm would leave its write with nothing to release
    /// it. Keyed on explicit lists so a new arm that writes-then-awaits fails
    /// here until it is either detached or exempted with a reason.
    #[test]
    fn web_arms_that_write_running_rows_are_detached() {
        /// Calls that write a `running` row or a workspace status.
        const WRITE_MARKERS: &[&str] = &[
            "Session::new_running(",
            "transition_to_running",
            "update_branch_workspace_status(",
            "update_workspace_status_by_workspace_name(",
            "_pipeline_for_branch(",
            "pull_or_queue_branch_for_branch(",
            "start_queued_session_now_for_branch(",
            "start_queued_session_in_parallel_for_branch(",
            "resume_session_for_store(",
            "resume_or_queue_session_for_store(",
            "start_project_session_for_store(",
            // The shared workspace bodies: branch setup, resume, the pollers.
            "workspace_setup::request_branch_setup(",
            "resume_workspace_impl(",
            "workspace_setup::poll::",
        ];
        /// Arms whose bodies run through `detached`.
        const DETACHED: &[&str] = &[
            "resume_workspace",
            "pull_or_queue_branch",
            "resume_session",
            "start_queued_session_now",
            "start_queued_session_in_parallel",
            "start_project_session",
            "push_branch",
            "rebase_branch",
            "squash_commits",
            "create_pr",
        ];
        /// Arms that write only in their last handoff to the blocking pool,
        /// with the kick in the same closure. The closure runs to its end
        /// whether or not the arm is still being polled, so a drop before
        /// the handoff has written nothing (the polls redo it next tick), a
        /// drop after it loses only the answer, and nothing is left
        /// half-written. Each is one call into the shared poller of the same
        /// name in `workspace_setup/poll.rs`, where that ordering is checked.
        const WRITES_AFTER_LAST_AWAIT: &[&str] =
            &["poll_workspace_status", "poll_all_workspace_statuses"];
        /// What the shared pollers write through, after their Blox call.
        const POLL_WRITES: &[&str] = &["settle_one(", "settle_all("];
        /// The handoff the pollers write in.
        const POLL_HANDOFF: &str = "store_blocking(move || {";

        let source = include_str!("web_server.rs");
        for (commands, arm) in dispatch_arms(source) {
            let command = commands.join(" | ");
            let writes = WRITE_MARKERS.iter().any(|marker| arm.contains(marker));
            let awaits = arm.contains(".await");
            if commands.iter().any(|c| DETACHED.contains(&c.as_str())) {
                assert!(
                    writes,
                    "the web `{command}` arm no longer writes a running row or workspace \
                     status; drop it from DETACHED"
                );
                assert!(
                    arm.contains("detached("),
                    "the web `{command}` arm writes a running row or workspace status and \
                     awaits, so it must run through `detached(...)`: {arm}"
                );
            } else if commands
                .iter()
                .any(|c| WRITES_AFTER_LAST_AWAIT.contains(&c.as_str()))
            {
                assert_eq!(
                    arm.matches(".await").count(),
                    1,
                    "the web `{command}` arm must be one call into its shared poller: {arm}"
                );
                let name = commands
                    .iter()
                    .find(|c| WRITES_AFTER_LAST_AWAIT.contains(&c.as_str()))
                    .unwrap();
                assert!(
                    arm.contains(&format!("workspace_setup::poll::{name}(")),
                    "the web `{command}` arm must call the shared poller: {arm}"
                );
                let poller = shared_poller_body(name);
                let last_await = poller.rfind(".await").expect("the poller should await");
                let handoff = poller
                    .rfind(POLL_HANDOFF)
                    .expect("the poller should hand its writes to the blocking pool");
                let first_write = POLL_WRITES
                    .iter()
                    .filter_map(|marker| poller.find(marker))
                    .min()
                    .expect("the poller should write");
                // The last await is the handoff's own: nothing is awaited
                // between the closure opening and it, and nothing after it.
                assert!(
                    handoff < first_write
                        && first_write < last_await
                        && !poller[handoff..last_await].contains(".await"),
                    "the shared `{name}` poller writes outside its last handoff to the \
                     blocking pool; the web `{command}` arm no longer qualifies for \
                     WRITES_AFTER_LAST_AWAIT and must run through `detached(...)`"
                );
            } else {
                assert!(
                    !(writes && awaits),
                    "the web `{command}` arm writes a running row or workspace status and \
                     then awaits; run that work through `detached(...)` and add it to \
                     DETACHED, or add it to WRITES_AFTER_LAST_AWAIT if every write follows \
                     its last await: {arm}"
                );
            }
        }
    }

    /// The body of the shared poller `name` in `workspace_setup/poll.rs`.
    fn shared_poller_body(name: &str) -> &'static str {
        let source = include_str!("workspace_setup/poll.rs");
        let start = source
            .find(&format!("pub(crate) async fn {name}("))
            .unwrap_or_else(|| panic!("no shared poller named {name}"));
        let end = source[start..]
            .find("\n}\n")
            .expect("the poller's body should end");
        &source[start..start + end]
    }

    /// The windowed transcript read must accept the same optional window the
    /// Tauri command does, and keep reading off the runtime thread: this is the
    /// largest payload the server produces, and the client pages through it
    /// while the same worker services `/api/events`.
    #[test]
    fn web_get_session_messages_windows_under_spawn_blocking() {
        let arm = dispatch_arm_body(include_str!("web_server.rs"), "get_session_messages");

        for needle in [
            "opt_arg(&args, \"limit\")",
            "opt_arg(&args, \"beforeId\")",
            "get_session_messages_window(",
            "blocking_store_json(",
        ] {
            assert!(
                arm.contains(needle),
                "the web `get_session_messages` arm must contain `{needle}`: {arm}"
            );
        }
    }

    /// A deferred body is read on expand while the same worker services
    /// `/api/events`, and can be hundreds of KB; keep it off the runtime
    /// thread like the transcript reads.
    #[test]
    fn web_get_tool_call_body_reads_under_spawn_blocking() {
        let arm = dispatch_arm_body(include_str!("web_server.rs"), "get_tool_call_body");
        for needle in ["session_commands::tool_call_body(", "blocking_store_json("] {
            assert!(
                arm.contains(needle),
                "the web `get_tool_call_body` arm must contain `{needle}`: {arm}"
            );
        }
    }

    /// The read carries the transcript tail, and a pane without the session
    /// stream repeats it once a second; keep it off the runtime thread like
    /// the reads it replaced.
    #[test]
    fn web_poll_session_reads_under_spawn_blocking() {
        let arm = dispatch_arm_body(include_str!("web_server.rs"), "poll_session");
        for needle in [
            "arg(&args, \"request\")",
            ".poll_session(",
            "blocking_store_json(",
        ] {
            assert!(
                arm.contains(needle),
                "the web `poll_session` arm must contain `{needle}`: {arm}"
            );
        }
    }

    /// The web rename arm has no git to run, so the checkout's upstream —
    /// and with it where the branch pushes — is untouched by construction.
    /// What it must still do is record the name through the shared helper,
    /// which refuses a branch that is mid-transfer; a bare
    /// `update_branch_name` write would skip that. Source-level like the
    /// other arm checks (see `dispatch_arm_body`).
    #[test]
    fn web_rename_branch_records_the_name_through_the_shared_helper() {
        let arm = dispatch_arm_body(include_str!("web_server.rs"), "rename_branch");
        assert!(
            arm.contains("record_branch_rename("),
            "the web `rename_branch` arm must go through `record_branch_rename`: {arm}"
        );
        assert!(
            !arm.contains("update_branch_name("),
            "the web `rename_branch` arm must not bypass `record_branch_rename`: {arm}"
        );
    }

    /// The store sequence the web arm runs: the branch takes the new name
    /// and its project-repo row, which can hold other branches, is not
    /// written.
    #[test]
    fn web_rename_sequence_renames_the_branch_and_leaves_its_repo_row_alone() {
        use crate::branches::record_branch_rename;
        use crate::store::{self, Store};
        use std::sync::Arc;

        let store = Arc::new(Store::in_memory().unwrap());
        let project = store::Project::new("acme/widgets");
        store.create_project(&project).unwrap();
        let mut repo = store::ProjectRepo::new(&project.id, "acme/widgets", None);
        // Any write to the row would move this off 1.
        repo.updated_at = 1;
        store.create_project_repo(&repo, "feature-x").unwrap();
        let branch = store::Branch::new(&project.id, "feature-x", "main")
            .with_pr(7)
            .with_project_repo(&repo.id);
        store.create_branch(&branch).unwrap();

        record_branch_rename(&store, &branch, "feature-y").unwrap();

        let stored = store.get_branch(&branch.id).unwrap().unwrap();
        assert_eq!(stored.branch_name, "feature-y");
        assert_eq!(
            store.project_repo_first_branch_name(&repo.id).as_deref(),
            Some("feature-x")
        );
        let repo = store.get_project_repo(&repo.id).unwrap().unwrap();
        assert_eq!(repo.updated_at, 1, "the repo row is not written");
    }

    /// The source of one `dispatch` arm, from its `"command" =>` pattern to the
    /// end of its block. Source-level for the same reason as
    /// `web_dispatch_covers_tauri_commands`: `dispatch` needs a `WebAppState`
    /// with a real `AppHandle`, which a unit test has no way to build.
    fn dispatch_arm_body(source: &str, command: &str) -> String {
        let marker = format!("\"{command}\" =>");
        let start = source
            .find(&marker)
            .unwrap_or_else(|| panic!("dispatch should have a `{command}` arm"))
            + marker.len();

        let mut depth = 0isize;
        let mut end = start;
        for line in source[start..].lines() {
            end += line.len() + 1;
            depth += brace_delta_ignoring_strings(line);
            if depth == 0 {
                break;
            }
        }

        source[start..end.min(source.len())].to_string()
    }

    /// Every arm of the dispatch match as (its command patterns, its body),
    /// including the `"a" | "b" =>` arms `dispatch_arm_body` can't address.
    /// An arm runs until its parens and brackets close as well as its braces,
    /// so an expression arm whose call rustfmt wrapped (`=> Ok(f(` … `)),`)
    /// stays whole. A chain whose first line balances (`=> f(x)` then
    /// `.g()`) still ends on that line.
    pub(super) fn dispatch_arms(source: &str) -> Vec<(Vec<String>, String)> {
        let marker = "match command {";
        let start = source
            .find(marker)
            .expect("dispatch command match should exist")
            + marker.len();
        let mut depth = 1isize;
        let mut arms = Vec::new();
        let mut current: Option<(Vec<String>, String)> = None;

        for line in source[start..].lines() {
            if depth == 1 {
                let trimmed = line.trim_start();
                if trimmed.starts_with("_ =>") {
                    break;
                }
                let commands = extract_match_pattern_strings(trimmed);
                if !commands.is_empty() {
                    current = Some((commands, String::new()));
                }
            }
            if let Some((_, body)) = current.as_mut() {
                body.push_str(line);
                body.push('\n');
            }

            depth += bracket_delta_ignoring_strings(line);
            if depth == 1 {
                arms.extend(current.take());
            } else if depth == 0 {
                break;
            }
        }

        arms
    }

    pub(super) fn extract_generate_handler_commands(source: &str) -> BTreeSet<String> {
        let marker = "tauri::generate_handler![";
        let start = source
            .find(marker)
            .expect("generate_handler! command list should exist")
            + marker.len();
        let end = source[start..]
            .find("])")
            .expect("generate_handler! command list should end")
            + start;

        source[start..end]
            .lines()
            .filter_map(|line| {
                let entry = line.split("//").next()?.trim().trim_end_matches(',').trim();
                if entry.is_empty() {
                    None
                } else {
                    Some(entry.rsplit("::").next().unwrap_or(entry).to_string())
                }
            })
            .collect()
    }

    fn extract_dispatch_commands(source: &str) -> BTreeSet<String> {
        let marker = "match command {";
        let start = source
            .find(marker)
            .expect("dispatch command match should exist")
            + marker.len();
        let mut depth = 1isize;
        let mut commands = BTreeSet::new();

        for line in source[start..].lines() {
            if depth == 1 {
                let trimmed = line.trim_start();
                if trimmed.starts_with("_ =>") {
                    break;
                }
                commands.extend(extract_match_pattern_strings(trimmed));
            }

            depth += brace_delta_ignoring_strings(line);
            if depth == 0 {
                break;
            }
        }

        commands
    }

    fn extract_match_pattern_strings(line: &str) -> Vec<String> {
        let Some((patterns, _)) = line.split_once("=>") else {
            return Vec::new();
        };

        let mut names = Vec::new();
        let mut rest = patterns;
        while let Some(start) = rest.find('"') {
            rest = &rest[start + 1..];
            let Some(end) = rest.find('"') else {
                break;
            };
            names.push(rest[..end].to_string());
            rest = &rest[end + 1..];
        }

        names
    }

    fn brace_delta_ignoring_strings(line: &str) -> isize {
        delta_ignoring_strings(line, &[('{', '}')])
    }

    /// `brace_delta_ignoring_strings` over parens and square brackets too.
    fn bracket_delta_ignoring_strings(line: &str) -> isize {
        delta_ignoring_strings(line, &[('(', ')'), ('[', ']'), ('{', '}')])
    }

    /// How many of `brackets` `line` leaves open (negative for closed),
    /// skipping string literals and a trailing `//` comment.
    fn delta_ignoring_strings(line: &str, brackets: &[(char, char)]) -> isize {
        let mut delta = 0;
        let mut chars = line.chars().peekable();
        let mut in_string = false;
        let mut escaped = false;

        while let Some(ch) = chars.next() {
            if in_string {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_string = false;
                }
                continue;
            }

            match ch {
                '"' => in_string = true,
                '/' if chars.peek() == Some(&'/') => break,
                _ if brackets.iter().any(|&(open, _)| open == ch) => delta += 1,
                _ if brackets.iter().any(|&(_, close)| close == ch) => delta -= 1,
                _ => {}
            }
        }

        delta
    }
}

#[cfg(test)]
mod invoke_tests {
    use super::*;
    use tower::ServiceExt;

    /// Stands in for `invoke_command` with the same extractors, reporting what
    /// reached dispatch so the test can tell a parsed body from a refused one.
    async fn echo_len(Path(command): Path<String>, Json(args): Json<Value>) -> Json<Value> {
        let data_len = args["data"].as_str().map_or(0, str::len);
        Json(serde_json::json!({ "command": command, "dataLen": data_len }))
    }

    fn invoke(body: String) -> axum::http::Request<axum::body::Body> {
        axum::http::Request::builder()
            .method("POST")
            .uri("/api/invoke/create_image_from_data")
            .header("Content-Type", "application/json")
            .body(axum::body::Body::from(body))
            .unwrap()
    }

    #[tokio::test]
    async fn invoke_route_admits_a_cap_sized_pdf_body_and_refuses_larger() {
        let router: Router = invoke_router(echo_len);

        // The base64 of a PDF right at MAX_PDF_INPUT_SIZE: the largest body
        // `create_image_from_data` admits, and far past axum's 2 MiB default.
        let data_len = (crate::note_media::files::MAX_PDF_INPUT_SIZE.div_ceil(3) * 4) as usize;
        let body = format!(r#"{{"data":"{}"}}"#, "A".repeat(data_len));
        assert!(body.len() > 2 * 1024 * 1024 && body.len() <= INVOKE_BODY_LIMIT);
        let response = router.clone().oneshot(invoke(body)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        let reply: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(reply["command"], "create_image_from_data");
        assert_eq!(reply["dataLen"], data_len);

        // One byte over the limit never reaches the handler.
        let body = format!(r#"{{"data":"{}"}}"#, "A".repeat(INVOKE_BODY_LIMIT - 10));
        assert_eq!(body.len(), INVOKE_BODY_LIMIT + 1);
        let response = router.oneshot(invoke(body)).await.unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        // axum answers with a plain-text rejection, not the `{ "error" }` JSON
        // `invoke_command` emits, so `transport.ts` surfaces this text as-is.
        let text = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        let text = std::str::from_utf8(&text).unwrap();
        assert!(
            serde_json::from_str::<Value>(text).is_err(),
            "unexpected JSON body: {text}"
        );
    }
}

#[cfg(test)]
mod media_tests {
    use super::*;
    use crate::note_media::tests::{Fixture, PNG};
    use tower::ServiceExt;

    /// The browser's PDF viewer loads a PDF attachment in an `<iframe>`, so
    /// the response keeps the stored MIME and Range support but must not
    /// carry the `sandbox` directive, which blanks the viewer in WebKit.
    /// The viewer also negotiates br/gzip, so the PDF has to bypass the
    /// compression layer (the video test holds the control proving the
    /// same layer is active) or it loses `Content-Length` and
    /// `Accept-Ranges`.
    #[tokio::test]
    async fn pdf_media_is_served_without_the_sandbox_directive() {
        let fixture = Fixture::new();
        let pdf =
            crate::note_media::pdf::tests::tiny_pdf(&[crate::note_media::pdf::tests::PAGE_ONE]);
        let image = crate::note_media::files::store_sniffed_image(
            &fixture.store,
            None,
            &fixture.project.id,
            None,
            "doc.pdf",
            &pdf,
        )
        .unwrap();
        let router = media_router_for_store(fixture.store.clone()).layer(compression_layer());
        let request = |uri: String, range: Option<&str>| {
            let mut request = axum::http::Request::builder()
                .uri(uri)
                .header("Accept-Encoding", "br, gzip");
            if let Some(range) = range {
                request = request.header("Range", range);
            }
            request.body(axum::body::Body::empty()).unwrap()
        };
        let response = router
            .clone()
            .oneshot(request(format!("/api/media/{}.pdf", image.id), None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "application/pdf");
        assert!(response.headers().get("content-encoding").is_none());
        assert_eq!(
            response.headers()["content-length"],
            pdf.len().to_string().as_str()
        );
        assert_eq!(response.headers()["accept-ranges"], "bytes");
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
        assert_eq!(
            response.headers()["content-security-policy"],
            UNTRUSTED_PDF_CSP
        );
        assert!(!UNTRUSTED_PDF_CSP.contains("sandbox"));
        assert_eq!(
            axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .as_ref(),
            &pdf[..]
        );

        let response = router
            .clone()
            .oneshot(request(
                format!("/api/media/{}.pdf", image.id),
                Some("bytes=0-4"),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()["accept-ranges"], "bytes");
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 100)
                .await
                .unwrap()
                .as_ref(),
            b"%PDF-"
        );

        // Images keep the sandboxed policy.
        std::fs::write(fixture.dir.path().join("shot.png"), PNG).unwrap();
        let outcome = fixture.ingest("", "![a](shot.png)");
        let id = outcome.kept_ids.iter().next().unwrap();
        let response = router
            .oneshot(request(format!("/api/media/{id}.png"), None))
            .await
            .unwrap();
        assert_eq!(
            response.headers()["content-security-policy"],
            UNTRUSTED_MEDIA_CSP
        );
    }

    #[tokio::test]
    async fn media_route_streams_ranges() {
        let fixture = Fixture::new();
        std::fs::write(fixture.dir.path().join("shot.png"), PNG).unwrap();
        let outcome = fixture.ingest("", "![a](shot.png)");
        let id = outcome.kept_ids.iter().next().unwrap();
        let router = media_router_for_store(fixture.store.clone());
        let uri = format!("/api/media/{id}.png");
        let request = axum::http::Request::builder()
            .uri(&uri)
            .header("Range", "bytes=2-5")
            .body(axum::body::Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()["content-type"], "image/png");
        assert_eq!(response.headers()["accept-ranges"], "bytes");
        assert_eq!(
            response.headers()["cache-control"],
            "private, max-age=31536000, immutable"
        );
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 100)
                .await
                .unwrap()
                .as_ref(),
            &PNG[2..6]
        );
        let request = axum::http::Request::builder()
            .uri(&uri)
            .body(axum::body::Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
        assert_eq!(
            response.headers()["content-security-policy"],
            UNTRUSTED_MEDIA_CSP
        );
        assert_eq!(
            response.headers()["cache-control"],
            "private, max-age=31536000, immutable"
        );
        let etag = response.headers()["etag"].clone();
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 100)
                .await
                .unwrap()
                .as_ref(),
            PNG
        );

        // The cache policy covers every 2xx and the 304 a conditional
        // request gets back, but not a 416 (or 412), which describes the
        // request rather than the bytes and must not be stored for a year.
        let request_with = |method: &str, headers: &[(&str, &str)]| {
            let mut request = axum::http::Request::builder().method(method).uri(&uri);
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            request.body(axum::body::Body::empty()).unwrap()
        };
        let response = router
            .clone()
            .oneshot(request_with("HEAD", &[]))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["cache-control"],
            "private, max-age=31536000, immutable"
        );
        let response = router
            .clone()
            .oneshot(request_with(
                "GET",
                &[("If-None-Match", etag.to_str().unwrap())],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            response.headers()["cache-control"],
            "private, max-age=31536000, immutable"
        );
        let beyond_eof = format!("bytes={}-", PNG.len());
        let response = router
            .clone()
            .oneshot(request_with("GET", &[("Range", beyond_eof.as_str())]))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert!(response.headers().get("cache-control").is_none());

        let request = axum::http::Request::builder()
            .uri("/api/media/not-a-media-id.png")
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(
            router.oneshot(request).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }

    /// Downloads, "open in new tab", and `fetch()` negotiate br/gzip, unlike
    /// `<video>` playback, and a compressed body loses `Content-Length` and
    /// `Accept-Ranges`. Videos must therefore bypass the compression layer
    /// that the rest of the app goes through, and a multi-range request
    /// gets the whole file rather than a 416.
    #[tokio::test]
    async fn video_media_is_served_uncompressed_and_whole_for_multi_range() {
        // Large enough that the size predicate alone would not exempt it.
        let mp4: Vec<u8> = [&b"\0\0\0\x18ftypisom\0\0\0\0"[..], &[0u8; 100]].concat();
        let fixture = Fixture::new();
        std::fs::write(fixture.dir.path().join("clip.mp4"), &mp4).unwrap();
        let outcome = fixture.ingest("", "![a](clip.mp4)");
        let id = outcome.kept_ids.iter().next().unwrap();
        let router = media_router_for_store(fixture.store.clone())
            .route("/text", get(|| async { "x".repeat(100) }))
            .layer(compression_layer());
        let request = |uri: &str, headers: &[(&str, &str)]| {
            let mut request = axum::http::Request::builder()
                .uri(uri)
                .header("Accept-Encoding", "br, gzip");
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            request.body(axum::body::Body::empty()).unwrap()
        };
        // Control: the layer is active for everything else.
        let response = router.clone().oneshot(request("/text", &[])).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-encoding"], "br");

        let uri = format!("/api/media/{id}.mp4");
        let response = router.clone().oneshot(request(&uri, &[])).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "video/mp4");
        assert!(response.headers().get("content-encoding").is_none());
        assert_eq!(
            response.headers()["content-length"],
            mp4.len().to_string().as_str()
        );
        assert_eq!(response.headers()["accept-ranges"], "bytes");
        assert_eq!(
            response.headers()["cache-control"],
            "private, max-age=31536000, immutable"
        );
        assert_eq!(
            axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .as_ref(),
            &mp4[..]
        );

        let response = router
            .clone()
            .oneshot(request(&uri, &[("Range", "bytes=0-1,8-11")]))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().get("content-range").is_none());
        assert_eq!(
            axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .as_ref(),
            &mp4[..]
        );

        let response = router
            .oneshot(request(&uri, &[("Range", "bytes=0-1")]))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()["content-range"], "bytes 0-1/116");
        assert_eq!(response.headers()["content-length"], "2");
    }

    #[tokio::test]
    async fn tool_image_route_serves_decoded_block_or_404() {
        use base64::Engine;
        let fixture = Fixture::new();
        let store = fixture.store.clone();
        // An SVG is an image to the store and the client, but opened as a
        // document it is a script host; the route must serve it sandboxed.
        const SVG: &[u8] =
            b"<svg xmlns='http://www.w3.org/2000/svg'><script>alert(1)</script></svg>";
        let id = store
            .add_session_message(&fixture.session.id, store::MessageRole::ToolCall, "Read")
            .unwrap();
        store
            .update_message_acp_metadata(
                id,
                &store::AcpMessageMetadata {
                    acp_event_kind: Some("tool_call".into()),
                    acp_tool_status: Some("completed".into()),
                    acp_raw_output: Some(serde_json::json!([
                        {"type": "text", "text": "ok"},
                        {"type": "image", "source": {
                            "type": "base64", "media_type": "image/png",
                            "data": base64::engine::general_purpose::STANDARD.encode(PNG),
                        }},
                        {"type": "image", "source": {
                            "type": "base64", "media_type": "image/svg+xml",
                            "data": base64::engine::general_purpose::STANDARD.encode(SVG),
                        }},
                    ])),
                    ..Default::default()
                },
            )
            .unwrap();
        // The same block on a row that has not settled: never projected to a
        // ref, and not served either, since the response would be cached as
        // immutable while a later update could still replace the block.
        let in_flight_id = store
            .add_session_message(&fixture.session.id, store::MessageRole::ToolCall, "Read")
            .unwrap();
        store
            .update_message_acp_metadata(
                in_flight_id,
                &store::AcpMessageMetadata {
                    acp_event_kind: Some("tool_call".into()),
                    acp_tool_status: Some("in_progress".into()),
                    acp_raw_output: Some(serde_json::json!([
                        {"type": "text", "text": "ok"},
                        {"type": "image", "source": {
                            "type": "base64", "media_type": "image/png",
                            "data": base64::engine::general_purpose::STANDARD.encode(PNG),
                        }},
                    ])),
                    ..Default::default()
                },
            )
            .unwrap();
        let router = media_router_for_store(store);
        let get = |uri: String| {
            let request = axum::http::Request::builder().uri(uri);
            router
                .clone()
                .oneshot(request.body(axum::body::Body::empty()).unwrap())
        };

        let response = get(format!("/api/tool-images/{id}/output/1"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "image/png");
        assert_eq!(
            response.headers()["cache-control"],
            "private, max-age=31536000, immutable"
        );
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
        assert_eq!(
            response.headers()["content-security-policy"],
            UNTRUSTED_MEDIA_CSP
        );
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 100)
                .await
                .unwrap()
                .as_ref(),
            PNG
        );

        // The SVG is still served with its own type (the `<img>` needs it),
        // only ever under the sandboxing policy.
        let response = get(format!("/api/tool-images/{id}/output/2"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "image/svg+xml");
        assert_eq!(
            response.headers()["content-security-policy"],
            UNTRUSTED_MEDIA_CSP
        );
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 1000)
                .await
                .unwrap()
                .as_ref(),
            SVG
        );

        for uri in [
            format!("/api/tool-images/{id}/output/0"),
            format!("/api/tool-images/{id}/output/3"),
            format!("/api/tool-images/{id}/content/0"),
            format!("/api/tool-images/{id}/source/1"),
            format!("/api/tool-images/{in_flight_id}/output/1"),
            format!("/api/tool-images/{}/output/1", in_flight_id + 1),
            "/api/tool-images/not-an-id/output/1".to_string(),
        ] {
            assert_eq!(
                get(uri.clone()).await.unwrap().status(),
                StatusCode::NOT_FOUND,
                "{uri}"
            );
        }
    }

    #[tokio::test]
    async fn tool_body_route_serves_the_row_bodies_or_404() {
        use base64::Engine;
        let fixture = Fixture::new();
        let store = fixture.store.clone();
        let stdout = "x".repeat(store::DEFERRED_TOOL_BODY_MIN_BYTES);
        let id = store
            .add_session_message(&fixture.session.id, store::MessageRole::ToolCall, "Bash")
            .unwrap();
        store
            .update_message_acp_metadata(
                id,
                &store::AcpMessageMetadata {
                    acp_event_kind: Some("tool_call".into()),
                    acp_tool_status: Some("completed".into()),
                    acp_raw_input: Some(serde_json::json!({"command": "make"})),
                    acp_raw_output: Some(serde_json::json!({"stdout": stdout})),
                    acp_content: Some(serde_json::json!([{"type": "content", "content": {
                        "type": "image", "mimeType": "image/png",
                        "data": base64::engine::general_purpose::STANDARD.encode(PNG),
                    }}])),
                    ..Default::default()
                },
            )
            .unwrap();
        // The transcript ships the output as a marker…
        let shipped = &store.get_session_messages(&fixture.session.id).unwrap()[0];
        assert_eq!(
            shipped.acp.acp_raw_output.as_ref().unwrap()["$deferred"]["messageId"],
            serde_json::json!(id)
        );
        // An in-flight row never gets a marker, and the route must not serve
        // it under the `immutable` cache header either.
        let in_flight_id = store
            .add_session_message(&fixture.session.id, store::MessageRole::ToolCall, "Bash")
            .unwrap();
        store
            .update_message_acp_metadata(
                in_flight_id,
                &store::AcpMessageMetadata {
                    acp_event_kind: Some("tool_call".into()),
                    acp_tool_status: Some("in_progress".into()),
                    acp_raw_input: Some(serde_json::json!({"command": "make"})),
                    acp_raw_output: Some(serde_json::json!({"stdout": stdout.clone()})),
                    ..Default::default()
                },
            )
            .unwrap();

        let router = media_router_for_store(store);
        let get = |uri: String| {
            let request = axum::http::Request::builder().uri(uri);
            router
                .clone()
                .oneshot(request.body(axum::body::Body::empty()).unwrap())
        };

        // …and the route serves the bodies, images projected to refs.
        let response = get(format!("/api/tool-bodies/{id}")).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "application/json");
        assert_eq!(
            response.headers()["cache-control"],
            "private, max-age=31536000, immutable"
        );
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            body,
            serde_json::json!({
                "messageId": id,
                "acpRawInput": {"command": "make"},
                "acpRawOutput": {"stdout": stdout},
                "acpContent": [{"type": "content", "content": {
                    "type": "image", "ref": format!("{id}/content/0"), "mimeType": "image/png",
                }}],
            })
        );

        for uri in [
            format!("/api/tool-bodies/{in_flight_id}"),
            format!("/api/tool-bodies/{}", in_flight_id + 1),
            "/api/tool-bodies/not-an-id".to_string(),
        ] {
            assert_eq!(
                get(uri.clone()).await.unwrap().status(),
                StatusCode::NOT_FOUND,
                "{uri}"
            );
        }
    }
}
