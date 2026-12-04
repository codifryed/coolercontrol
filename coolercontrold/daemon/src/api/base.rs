// SPDX-FileCopyrightText: 2024 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later
use crate::api::actor::HealthHandle;
use crate::api::last_modified::{LastModified, ASSETS_ETAG_GZIP};
use crate::api::Json;
use crate::api::{handle_error, AppState, CCError};
use crate::config_health::FileProblem;
use crate::logger::LogLevelSource;
use aide::axum::IntoApiResponse;
#[cfg(debug_assertions)]
use aide::openapi::OpenApi;
use anyhow::Result;
use axum::body::Body;
use axum::extract::State;
use axum::http::header::{
    ACCEPT_ENCODING, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, ETAG, VARY,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::Response;
#[cfg(debug_assertions)]
use axum::Extension;
use chrono::{DateTime, Local};
use include_dir::{include_dir, Dir};
use nix::sys::signal;
use nix::sys::signal::Signal;
use nix::unistd::Pid;
use pin_project_lite::pin_project;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::future::Future;
use std::ops::Not;
use std::pin::Pin;
#[cfg(debug_assertions)]
use std::sync::Arc;
use std::task::{ready, Context, Poll};
use tower::Service;
use tower_serve_static::ServeDir;

static ASSETS_DIR: Dir<'static> = include_dir!("$CARGO_MANIFEST_DIR/resources/app");
/// Gzip copies of the compressible files in `ASSETS_DIR`, made by build.rs, each at its
/// original's path plus `.gz`.
static GZIP_ASSETS: Dir<'static> = include_dir!("$OUT_DIR/app-gzip");

/// Unauthenticated, so it says only that safe mode is on. Which file and why come with
/// the health check, after login. Takes the one handle, not the whole state, to stay as
/// cheap as a static answer.
pub async fn handshake(State(health): State<HealthHandle>) -> Json<Handshake> {
    Json(Handshake {
        shake: true,
        safe_mode: health.safe_mode(),
    })
}

/// `document_csp` is the document's whole `Content-Security-Policy`, composed at startup.
pub fn web_app_service(document_csp: HeaderValue) -> axum::routing::MethodRouter {
    axum::routing::get_service(static_files(&ASSETS_DIR, &GZIP_ASSETS, document_csp))
}

/// The fallback's stack over `files` and their gzip `variants`. Each stage is a plain service
/// rather than `middleware::from_fn`, which boxes a future and the next service on every
/// request.
fn static_files(
    files: &'static Dir<'static>,
    variants: &'static Dir<'static>,
    document_csp: HeaderValue,
) -> CacheHeaders<Precompressed<LastModified<ServeDir>>> {
    let validated = LastModified::new(ServeDir::new(files));
    CacheHeaders::new(Precompressed::new(validated, variants), document_csp)
}

const VARY_ACCEPT_ENCODING: HeaderValue = HeaderValue::from_static("accept-encoding");
const ENCODING_GZIP: HeaderValue = HeaderValue::from_static("gzip");
const ETAG_GZIP: HeaderValue = HeaderValue::from_static(ASSETS_ETAG_GZIP);
/// Longest gzip lookup key built on the stack. Vite's hashed names run to about 40 bytes.
const VARIANT_PATH_MAX_BYTES: usize = 256;

/// Swaps in the build-time gzip of a file for clients that accept it.
///
/// Everything else stays as served: the lookup, redirects, 404s, the content type and
/// `Last-Modified`, all of which describe the original file. Only a 200 has its body
/// replaced, and only when a gzip copy exists, so the daemon never compresses a static file
/// per request. A strong `ETag` names one coding (RFC 9110 8.8.3), so a 200 or 304 for a
/// client that accepts the copy carries the gzip tag.
#[derive(Clone)]
struct Precompressed<S> {
    inner: S,
    variants: &'static Dir<'static>,
}

impl<S> Precompressed<S> {
    fn new(inner: S, variants: &'static Dir<'static>) -> Self {
        Self { inner, variants }
    }
}

impl<S, ReqBody> Service<axum::http::Request<ReqBody>> for Precompressed<S>
where
    S: Service<axum::http::Request<ReqBody>, Response = Response>,
{
    type Response = Response;
    type Error = S::Error;
    type Future = PrecompressedFuture<S::Future>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: axum::http::Request<ReqBody>) -> Self::Future {
        let gzipped = gzip_variant(self.variants, request.uri().path());
        // Only a file with a copy needs the header parsed.
        let accepts_gzip = gzipped.is_some() && accepts_gzip(request.headers());
        PrecompressedFuture {
            inner: self.inner.call(request),
            gzipped,
            accepts_gzip,
        }
    }
}

pin_project! {
    /// The inner service's future, finished by [`swap_in_gzip`].
    struct PrecompressedFuture<F> {
        #[pin]
        inner: F,
        gzipped: Option<&'static [u8]>,
        accepts_gzip: bool,
    }
}

impl<F, E> Future for PrecompressedFuture<F>
where
    F: Future<Output = Result<Response, E>>,
{
    type Output = Result<Response, E>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        let response = ready!(this.inner.poll(cx))?;
        Poll::Ready(Ok(swap_in_gzip(
            response,
            *this.gzipped,
            *this.accepts_gzip,
        )))
    }
}

fn swap_in_gzip(
    mut response: Response,
    gzipped: Option<&'static [u8]>,
    accepts_gzip: bool,
) -> Response {
    let Some(gzipped) = gzipped else {
        debug_assert!(
            accepts_gzip.not(),
            "acceptance is only parsed for a file with a copy"
        );
        return response;
    };
    // A file with two representations must say so on every response for it, so no cache
    // hands the gzip to a client that never asked for it.
    response.headers_mut().append(VARY, VARY_ACCEPT_ENCODING);
    if accepts_gzip.not() {
        return response;
    }
    let status = response.status();
    if matches!(status, StatusCode::OK | StatusCode::NOT_MODIFIED).not() {
        return response;
    }
    // The client gets, or already holds, the gzip copy. Replaced in place, so no allocation.
    if let Some(etag) = response.headers_mut().get_mut(ETAG) {
        *etag = ETAG_GZIP;
    }
    if status == StatusCode::NOT_MODIFIED {
        return response;
    }
    let headers = response.headers_mut();
    headers.insert(CONTENT_ENCODING, ENCODING_GZIP);
    headers.remove(CONTENT_LENGTH);
    *response.body_mut() = Body::from(gzipped);
    response
}

/// The gzip copy of the file `ServeDir` serves for `request_path`, if the build made one.
///
/// `ServeDir` percent-decodes the path. Bundle names are plain ASCII, so an encoded path is
/// simply served uncompressed rather than decoded twice.
///
/// The lookup key is joined on the stack: a path too long for the buffer is longer than any
/// embedded one, which `test_embedded_gzip_copies_match_their_originals` checks.
fn gzip_variant(variants: &'static Dir<'static>, request_path: &str) -> Option<&'static [u8]> {
    let relative = request_path.trim_start_matches('/');
    if relative.contains('%') {
        return None;
    }
    let suffix = if relative.is_empty() || relative.ends_with('/') {
        "index.html.gz"
    } else {
        ".gz"
    };
    let length = relative.len() + suffix.len();
    if length > VARIANT_PATH_MAX_BYTES {
        return None;
    }
    let mut buffer = [0u8; VARIANT_PATH_MAX_BYTES];
    buffer[..relative.len()].copy_from_slice(relative.as_bytes());
    buffer[relative.len()..length].copy_from_slice(suffix.as_bytes());
    // Two strs joined whole, so still UTF-8.
    let variant_path = std::str::from_utf8(&buffer[..length]).expect("joined from two strs");
    debug_assert!(
        variant_path.starts_with('/').not(),
        "variants are keyed relative"
    );
    debug_assert!(
        variant_path.starts_with(relative),
        "a variant extends its original path"
    );
    variants
        .get_file(variant_path)
        .map(include_dir::File::contents)
}

/// Whether `Accept-Encoding` allows gzip: named outright, or covered by `*`, at a nonzero
/// quality. A named entry wins over the wildcard, as RFC 9110 specifies.
fn accepts_gzip(headers: &HeaderMap) -> bool {
    let mut wildcard = false;
    let entries = headers
        .get_all(ACCEPT_ENCODING)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','));
    for entry in entries {
        let mut parts = entry.split(';');
        let coding = parts.next().unwrap_or_default().trim();
        let allowed = parts.all(|parameter| is_zero_quality(parameter).not());
        if coding.eq_ignore_ascii_case("gzip") || coding.eq_ignore_ascii_case("x-gzip") {
            return allowed;
        }
        if coding == "*" {
            wildcard = allowed;
        }
    }
    wildcard
}

fn is_zero_quality(parameter: &str) -> bool {
    let Some((name, value)) = parameter.split_once('=') else {
        return false;
    };
    if name.trim().eq_ignore_ascii_case("q").not() {
        return false;
    }
    value
        .trim()
        .parse::<f32>()
        .is_ok_and(|quality| quality <= 0.0)
}

/// The document's policy when nothing may frame it. `FramePolicy` widens `frame-ancestors`
/// for configured origins.
pub const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; \
    script-src 'self'; \
    style-src 'self' 'unsafe-inline'; \
    img-src 'self' blob: data:; \
    font-src 'self' data:; \
    connect-src 'self'; \
    frame-ancestors 'none'; \
    object-src 'none'; \
    base-uri 'self'; \
    form-action 'self'";

/// Vite hashes every bundle it emits under this prefix, so those can be pinned for a year.
/// Paths outside it keep their names across releases and have to revalidate: a pinned
/// service worker would freeze the notification logic at whatever build first cached it,
/// and a pinned manifest would keep an installed app on stale metadata.
const HASHED_ASSETS_PREFIX: &str = "/assets/";

const CSP_HEADER: HeaderName = HeaderName::from_static("content-security-policy");
const CACHE_PINNED: HeaderValue = HeaderValue::from_static("public, max-age=31536000, immutable");
const CACHE_REVALIDATE: HeaderValue = HeaderValue::from_static("no-cache");
const TYPE_CSS: HeaderValue = HeaderValue::from_static("text/css; charset=utf-8");
const TYPE_JS: HeaderValue = HeaderValue::from_static("text/javascript; charset=utf-8");

/// How a served file may be cached. Derived from the path alone, because what the fallback
/// serves is fixed at compile time by `include_dir!`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CachePolicy {
    /// The document. Carries the CSP and must never be pinned, or clients strand on an old build.
    Document,
    /// Unhashed and stable across releases, so it has to be revalidated.
    Revalidate,
    /// Content-hashed, so a new build means a new URL and this one can be pinned for a year.
    Pinned,
}

impl CachePolicy {
    /// Hashed bundles are nearly all of this traffic, so they settle on one prefix comparison
    /// without touching the named-path arms.
    fn for_path(path: &str) -> Self {
        if path.starts_with(HASHED_ASSETS_PREFIX) {
            return Self::Pinned;
        }
        match path {
            "/" | "/index.html" => Self::Document,
            // Everything else comes from public/ under a name that never changes, so
            // pinning it would strand clients on the build that first cached it. The
            // fallback answers If-Modified-Since with a 304, so revalidating costs a
            // conditional request rather than the body.
            _ => Self::Revalidate,
        }
    }
}

/// Marks a response from the embedded web app or the plugin lib, so the API's compression
/// layer leaves it alone.
///
/// Both are reachable without credentials, and the bundles run to megabytes. Compressing them
/// per request would let any client spend the sidecar thread's CPU at will, while hashed
/// bundles are cached for a year and the rest revalidate for free. It would also keep the
/// identity `ETag` on a gzip body, where a strong tag must differ by coding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaticAsset;

/// Sets the content type, cache policy and CSP of every file the fallback serves, and marks
/// it a `StaticAsset`. Only the fallback is wrapped in this, so API and SSE requests never
/// reach it.
#[derive(Clone)]
struct CacheHeaders<S> {
    inner: S,
    document_csp: HeaderValue,
}

impl<S> CacheHeaders<S> {
    fn new(inner: S, document_csp: HeaderValue) -> Self {
        Self {
            inner,
            document_csp,
        }
    }
}

impl<S, ReqBody> Service<axum::http::Request<ReqBody>> for CacheHeaders<S>
where
    S: Service<axum::http::Request<ReqBody>, Response = Response>,
{
    type Response = Response;
    type Error = S::Error;
    type Future = CacheHeadersFuture<S::Future>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    /// Everything is classified up front: the path borrows `request`, which the inner
    /// service consumes.
    fn call(&mut self, request: axum::http::Request<ReqBody>) -> Self::Future {
        let path = request.uri().path();
        debug_assert!(path.starts_with('/'), "an axum request path is absolute");
        let policy = CachePolicy::for_path(path);
        let content_type = text_content_type(path);
        // Cloned for the document alone, the only response that carries it.
        let document_csp = (policy == CachePolicy::Document).then(|| self.document_csp.clone());
        CacheHeadersFuture {
            inner: self.inner.call(request),
            policy,
            content_type,
            document_csp,
        }
    }
}

pin_project! {
    /// The inner service's future, finished by [`apply_cache_headers`].
    struct CacheHeadersFuture<F> {
        #[pin]
        inner: F,
        policy: CachePolicy,
        content_type: Option<HeaderValue>,
        document_csp: Option<HeaderValue>,
    }
}

impl<F, E> Future for CacheHeadersFuture<F>
where
    F: Future<Output = Result<Response, E>>,
{
    type Output = Result<Response, E>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        let mut response = ready!(this.inner.poll(cx))?;
        apply_cache_headers(
            &mut response,
            *this.policy,
            this.content_type.take(),
            this.document_csp.take(),
        );
        Poll::Ready(Ok(response))
    }
}

/// The UTF-8 type for text assets, keyed off the extension rather than the policy so a
/// future unhashed .css keeps it. lightningcss converts CSS escapes (e.g. \e909) to raw UTF-8
/// bytes, which need the charset to render in sandboxed plugin iframes.
fn text_content_type(path: &str) -> Option<HeaderValue> {
    let extension = std::path::Path::new(path).extension()?;
    if extension.eq_ignore_ascii_case("css") {
        return Some(TYPE_CSS);
    }
    if extension.eq_ignore_ascii_case("js") {
        return Some(TYPE_JS);
    }
    None
}

fn apply_cache_headers(
    response: &mut Response,
    policy: CachePolicy,
    content_type: Option<HeaderValue>,
    document_csp: Option<HeaderValue>,
) {
    debug_assert_eq!(
        document_csp.is_some(),
        policy == CachePolicy::Document,
        "the CSP is carried for the document alone"
    );
    let is_ok = response.status() == StatusCode::OK;
    let headers = response.headers_mut();
    // A 304 carries no representation metadata, as last_modified.rs leaves it.
    if let Some(content_type) = content_type.filter(|_| is_ok) {
        headers.insert(CONTENT_TYPE, content_type);
    }
    if let Some(document_csp) = document_csp {
        headers.insert(CSP_HEADER, document_csp);
    }
    let cache_value = match policy {
        CachePolicy::Document | CachePolicy::Revalidate => CACHE_REVALIDATE,
        CachePolicy::Pinned => CACHE_PINNED,
    };
    headers.insert(CACHE_CONTROL, cache_value);
    response.extensions_mut().insert(StaticAsset);
}

#[cfg(debug_assertions)]
pub async fn serve_api_doc(Extension(api): Extension<Arc<OpenApi>>) -> impl IntoApiResponse {
    axum::response::IntoResponse::into_response(Json(api))
}

pub async fn health(
    State(AppState {
        log_buf_handle,
        health,
        ..
    }): State<AppState>,
) -> Result<Json<HealthCheck>, CCError> {
    let (warnings, errors) = log_buf_handle.warning_errors().await;
    health
        .check(warnings, errors, log_buf_handle.level_info())
        .await
        .map(Json)
        .map_err(handle_error)
}

pub async fn acknowledge_issues(
    State(AppState { log_buf_handle, .. }): State<AppState>,
) -> Result<(), CCError> {
    log_buf_handle
        .acknowledge_issues()
        .await
        .map_err(handle_error)
}

pub async fn logs(State(AppState { log_buf_handle, .. }): State<AppState>) -> impl IntoApiResponse {
    log_buf_handle.get_logs().await
}

pub async fn shutdown() -> Result<(), CCError> {
    signal::kill(Pid::this(), Signal::SIGQUIT).map_err(|err| CCError::InternalError {
        msg: err.to_string(),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Handshake {
    pub shake: bool,
    /// A configuration file that device control depends on is invalid: nothing is applied
    /// and nothing can be changed until it is repaired and the daemon restarted.
    pub safe_mode: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct HealthCheck {
    pub status: String,
    pub description: String,
    pub current_timestamp: DateTime<Local>,
    pub details: HealthDetails,
    pub system: SystemDetails,
    pub links: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct HealthDetails {
    pub uptime: String,
    pub version: String,
    pub pid: u32,
    pub memory_mb: f64,
    pub warnings: usize,
    pub errors: usize,
    pub liquidctl_connected: bool,
    /// The log level the daemon started with, e.g. "INFO" or "DEBUG".
    pub log_level: String,
    /// Where the log level came from.
    pub log_level_source: LogLevelSource,
    /// Whether logs go to the systemd journal rather than stderr.
    pub log_to_journal: bool,
    /// Whether an invalid configuration file put the daemon in safe mode.
    pub safe_mode: bool,
    /// The configuration files found invalid at startup. Fixed until the next start.
    pub config_problems: Vec<FileProblem>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SystemDetails {
    pub name: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Not;

    use axum::body::Body;
    use axum::http;
    use axum::routing::get;
    use axum::Router;
    use tower::ServiceExt;

    /// Goal: pin the handshake body, which the UI and the desktop app both read before
    /// login. Method: serialize it and compare.
    #[test]
    fn handshake_serializes_shake_and_safe_mode() {
        let handshake = Handshake {
            shake: true,
            safe_mode: true,
        };
        assert_eq!(
            serde_json::to_value(handshake).unwrap(),
            serde_json::json!({"shake": true, "safe_mode": true})
        );
    }

    /// The policy of a daemon with no `frame_ancestors` configured.
    fn default_csp() -> HeaderValue {
        crate::api::frame_policy::FramePolicy::default().document_csp
    }

    /// Puts `router` behind the cache headers, with that policy.
    fn with_document_csp(router: Router) -> Router {
        Router::new().fallback_service(CacheHeaders::new(router, default_csp()))
    }

    // Goal: the document CSP allows only same-origin scripts, with no qrc: source (#633).
    // Method: request "/" through the CSP middleware and inspect the header.
    #[tokio::test]
    async fn test_csp_header_set_on_index() {
        let app = with_document_csp(Router::new().route("/", get(|| async { "index" })));

        let response = app
            .oneshot(
                http::Request::builder()
                    .uri("/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        let csp = response
            .headers()
            .get("content-security-policy")
            .expect("CSP header should be set on index");
        let csp_str = csp.to_str().unwrap();
        assert!(csp_str.contains("default-src 'self'"));
        assert!(csp_str.contains("script-src 'self';"));
        assert!(csp_str.contains("qrc:").not());
        assert!(csp_str.contains("frame-ancestors 'none'"));
    }

    #[tokio::test]
    async fn test_csp_header_absent_on_assets() {
        let app = with_document_csp(Router::new().route("/assets/app.js", get(|| async { "js" })));

        let response = app
            .oneshot(
                http::Request::builder()
                    .uri("/assets/app.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert!(response.headers().get("content-security-policy").is_none());
    }

    #[tokio::test]
    async fn test_csp_header_set_on_index_html() {
        let app = with_document_csp(Router::new().route("/index.html", get(|| async { "index" })));

        let response = app
            .oneshot(
                http::Request::builder()
                    .uri("/index.html")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert!(response.headers().get("content-security-policy").is_some());
        assert_eq!(response.headers().get("cache-control").unwrap(), "no-cache");
    }

    // Goal: an installed app has to notice a new manifest. Method: serve the manifest path
    // through the middleware and assert it revalidates rather than pinning for a year,
    // which is what every unhashed path got before.
    #[tokio::test]
    async fn test_manifest_is_revalidated() {
        let app =
            with_document_csp(Router::new().route("/manifest.webmanifest", get(|| async { "{}" })));

        let response = app
            .oneshot(
                http::Request::builder()
                    .uri("/manifest.webmanifest")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.headers().get("cache-control").unwrap(), "no-cache");
        assert!(response.headers().get("content-security-policy").is_none());
    }

    // Goal: a year-pinned service worker would freeze notification behavior at whatever
    // build first cached it. Method: assert it revalidates, and that lifting the CSP
    // branch out of the cache branch did not cost it the JS charset it had before.
    #[tokio::test]
    async fn test_service_worker_revalidates_and_keeps_charset() {
        let app =
            with_document_csp(Router::new().route("/notification-sw.js", get(|| async { "self" })));

        let response = app
            .oneshot(
                http::Request::builder()
                    .uri("/notification-sw.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.headers().get("cache-control").unwrap(), "no-cache");
        assert_eq!(
            response.headers().get("content-type").unwrap(),
            "text/javascript; charset=utf-8"
        );
    }

    // Goal: a 304 carries no Content-Type, as RFC 9110 asks, yet keeps its cache headers.
    // Method: a stand-in for the validator that answers .js and .css paths with a bare 304.
    #[tokio::test]
    async fn test_not_modified_gains_no_content_type() {
        let not_modified = || async { http::StatusCode::NOT_MODIFIED };
        let app = with_document_csp(
            Router::new()
                .route("/notification-sw.js", get(not_modified))
                .route("/assets/app.css", get(not_modified)),
        );
        for path in ["/notification-sw.js", "/assets/app.css"] {
            let request = http::Request::builder().uri(path);
            let response = app
                .clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), http::StatusCode::NOT_MODIFIED, "{path}");
            assert!(response.headers().get(CONTENT_TYPE).is_none(), "{path}");
            assert!(response.headers().get(CACHE_CONTROL).is_some(), "{path}");
        }
    }

    // Goal: negative space for the widened revalidation list. A hashed bundle whose name
    // merely resembles one of those paths must stay pinned, or every load refetches the
    // whole app. Method: two near-miss paths that must not match.
    #[tokio::test]
    async fn test_hashed_assets_stay_pinned() {
        for path in [
            "/assets/notification-sw-abc123.js",
            "/assets/index-abc123.js",
        ] {
            let app = with_document_csp(Router::new().route(path, get(|| async { "js" })));

            let response = app
                .oneshot(
                    http::Request::builder()
                        .uri(path)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();

            assert_eq!(
                response.headers().get("cache-control").unwrap(),
                "public, max-age=31536000, immutable",
                "{path} must stay pinned"
            );
        }
    }

    // Goal: the whole cache decision is one pure function, so cover it directly instead of
    // paying a Router per case. Method: the paths the build actually emits, plus the
    // near-misses that must not be mistaken for the unhashed ones.
    #[test]
    fn test_cache_policy_for_path() {
        let cases = [
            ("/", CachePolicy::Document),
            ("/index.html", CachePolicy::Document),
            ("/manifest.webmanifest", CachePolicy::Revalidate),
            ("/notification-sw.js", CachePolicy::Revalidate),
            ("/assets/index-abc123.js", CachePolicy::Pinned),
            ("/assets/index-abc123.css", CachePolicy::Pinned),
            // A hashed bundle named after an unhashed path must not steal its policy.
            ("/assets/notification-sw-abc123.js", CachePolicy::Pinned),
            ("/assets/manifest.webmanifest", CachePolicy::Pinned),
            // Unhashed and served under a fixed name, so they have to revalidate.
            ("/favicon.ico", CachePolicy::Revalidate),
            ("/icons/app-512.png", CachePolicy::Revalidate),
            ("/icons/alert-triggered.png", CachePolicy::Revalidate),
        ];
        for (path, expected) in cases {
            assert_eq!(CachePolicy::for_path(path), expected, "{path}");
        }
    }

    // Goal: an unhashed asset revalidates for the cost of a 304, not the whole body every
    // load, on every libc. Method: drive the real fallback stack, take the validator it
    // sends, send it back, and require a 304 that still carries the cache headers.
    #[tokio::test]
    #[cfg(feature = "gated-tests")]
    async fn test_unhashed_assets_carry_a_validator() {
        // A daemon-only build embeds an empty dir (build.rs warns rather than fails in
        // debug, and CI's ci-test runs cargo build without sync-app), so there is
        // nothing to serve and nothing to assert.
        if ASSETS_DIR.get_file("index.html").is_none() {
            return;
        }
        let app = Router::new().fallback_service(web_app_service(default_csp()));
        let request = http::Request::builder().uri("/index.html");
        let response = app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), http::StatusCode::OK);
        let last_modified = response.headers()[http::header::LAST_MODIFIED].clone();

        let revalidation = http::Request::builder()
            .uri("/index.html")
            .header(http::header::IF_MODIFIED_SINCE, last_modified)
            .header(ACCEPT_ENCODING, "gzip");
        let response = app
            .oneshot(revalidation.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), http::StatusCode::NOT_MODIFIED);
        assert_eq!(response.headers()[CACHE_CONTROL], "no-cache");
        assert!(response.headers().get(CONTENT_ENCODING).is_none());
        assert!(body_bytes(response).await.is_empty());
    }

    fn accept(values: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(ACCEPT_ENCODING, value.parse().unwrap());
        }
        headers
    }

    // Goal: gzip is accepted when named or wildcarded at a nonzero quality, and refused when
    // absent or zeroed, with a named entry overriding the wildcard.
    #[test]
    fn test_accepts_gzip() {
        for (values, expected) in [
            (&["gzip, deflate, br"][..], true),
            (&["GZIP"][..], true),
            (&["br", "gzip;q=0.5"][..], true),
            (&["*"][..], true),
            (&["br, *;q=0.5"][..], true),
            (&[][..], false),
            (&["br, deflate"][..], false),
            (&["gzip;q=0"][..], false),
            (&["gzip; q=0.000"][..], false),
            (&["*;q=0"][..], false),
            (&["gzip;q=0, *"][..], false),
            (&["identity"][..], false),
        ] {
            assert_eq!(accepts_gzip(&accept(values)), expected, "{values:?}");
        }
    }

    static TEST_VARIANTS: Dir<'static> = Dir::new(
        "",
        &[
            include_dir::DirEntry::File(include_dir::File::new("index.html.gz", b"GZ-INDEX")),
            include_dir::DirEntry::Dir(Dir::new(
                "assets",
                &[include_dir::DirEntry::File(include_dir::File::new(
                    "assets/app.js.gz",
                    b"GZ-APP",
                ))],
            )),
        ],
    );

    // Goal: a request path finds its gzip copy, directories map to index.html as ServeDir
    // does, and paths without a copy or with percent-encoding find none.
    #[test]
    fn test_gzip_variant_lookup() {
        assert_eq!(
            gzip_variant(&TEST_VARIANTS, "/assets/app.js"),
            Some(&b"GZ-APP"[..])
        );
        assert_eq!(gzip_variant(&TEST_VARIANTS, "/"), Some(&b"GZ-INDEX"[..]));
        assert_eq!(gzip_variant(&TEST_VARIANTS, "/assets/other.js"), None);
        assert_eq!(gzip_variant(&TEST_VARIANTS, "/assets/app%2Ejs"), None);
        assert_eq!(gzip_variant(&TEST_VARIANTS, "/assets/../index.html"), None);
    }

    // Goal: negative space for the stack-built key. A path longer than the buffer finds no
    // copy instead of panicking. Method: a path right at the boundary, one byte past it, and
    // one well past it.
    #[test]
    fn test_gzip_variant_rejects_overlong_paths() {
        let at_limit = "a".repeat(VARIANT_PATH_MAX_BYTES - ".gz".len());
        assert_eq!(gzip_variant(&TEST_VARIANTS, &format!("/{at_limit}")), None);
        for overlong in [
            format!("/{at_limit}a"),
            format!("/{}/", "a".repeat(VARIANT_PATH_MAX_BYTES)),
        ] {
            assert_eq!(gzip_variant(&TEST_VARIANTS, &overlong), None);
        }
    }

    /// The originals of `TEST_VARIANTS`.
    static TEST_FILES: Dir<'static> = Dir::new(
        "",
        &[
            include_dir::DirEntry::File(include_dir::File::new("index.html", b"INDEX")),
            include_dir::DirEntry::Dir(Dir::new(
                "assets",
                &[include_dir::DirEntry::File(include_dir::File::new(
                    "assets/app.js",
                    b"APP",
                ))],
            )),
        ],
    );

    /// The status and allocations of serving `request()` through `app`. Served twice first,
    /// so the counted one meets a warm stack, as in a client's steady loading.
    #[cfg(feature = "gated-tests")]
    async fn served_allocations(
        app: &Router,
        request: impl Fn() -> http::Request<Body>,
    ) -> (http::StatusCode, u64) {
        for _ in 0..2 {
            app.clone().oneshot(request()).await.unwrap();
        }
        let counted = app.clone().oneshot(request());
        let (response, allocations) = crate::alloc_count::count_allocations_async(counted).await;
        (response.unwrap().status(), allocations)
    }

    // Goal: the fallback's stages cost no more than the `StaticAsset` marker over serving the
    // file bare, a 304 no more than a 200, and a gzip copy only its swapped body, the length
    // axum then sets, and its one extra header. Method: count one hashed bundle request
    // through a router over a bare `ServeDir` and over the production stack, both over the
    // same test files.
    #[tokio::test]
    #[cfg(feature = "gated-tests")]
    async fn test_static_stack_allocations() {
        // The extension map's box and its table, until the router stops needing the marker.
        const MARKER_ALLOCATIONS: u64 = 2;
        // The boxed gzip body and the `Content-Length` value axum formats for it, plus the
        // header map outgrowing its first six slots once `Content-Encoding` joins the ETag.
        const GZIP_ALLOCATIONS: u64 = 4;
        let bare =
            Router::new().fallback_service(axum::routing::get_service(ServeDir::new(&TEST_FILES)));
        let stack = Router::new().fallback_service(axum::routing::get_service(static_files(
            &TEST_FILES,
            &TEST_VARIANTS,
            default_csp(),
        )));
        let bundle = || {
            http::Request::get("/assets/app.js")
                .body(Body::empty())
                .unwrap()
        };

        let (status, bare_allocations) = served_allocations(&bare, bundle).await;
        assert_eq!(status, http::StatusCode::OK);
        let (status, stack_allocations) = served_allocations(&stack, bundle).await;
        assert_eq!(status, http::StatusCode::OK);
        assert!(
            stack_allocations <= bare_allocations + MARKER_ALLOCATIONS,
            "the stack costs {stack_allocations}, bare {bare_allocations}"
        );

        let gzipped = || {
            http::Request::get("/assets/app.js")
                .header(ACCEPT_ENCODING, "gzip")
                .body(Body::empty())
                .unwrap()
        };
        let (status, gzip_allocations) = served_allocations(&stack, gzipped).await;
        assert_eq!(status, http::StatusCode::OK);
        assert!(
            gzip_allocations <= stack_allocations + GZIP_ALLOCATIONS,
            "a gzip copy costs {gzip_allocations}, the original {stack_allocations}"
        );

        let first = stack.clone().oneshot(bundle()).await.unwrap();
        let last_modified = first.headers()[http::header::LAST_MODIFIED].clone();
        let revalidation = || {
            http::Request::get("/assets/app.js")
                .header(http::header::IF_MODIFIED_SINCE, last_modified.clone())
                .body(Body::empty())
                .unwrap()
        };
        let (status, not_modified_allocations) = served_allocations(&stack, revalidation).await;
        assert_eq!(status, http::StatusCode::NOT_MODIFIED);
        assert!(
            not_modified_allocations <= stack_allocations,
            "a 304 costs {not_modified_allocations}, the 200 {stack_allocations}"
        );
    }

    /// The precompressed layer in front of a stand-in for ServeDir that answers every path
    /// with the given status and a plain body.
    async fn serve_precompressed(
        path: &str,
        accept_encoding: Option<&str>,
        status: http::StatusCode,
    ) -> axum::response::Response {
        let files = Router::new().fallback(move || async move {
            let headers = [(CONTENT_TYPE, "text/javascript"), (ETAG, STAND_IN_ETAG)];
            (status, headers, "original")
        });
        let app = Precompressed::new(files, &TEST_VARIANTS);
        let mut builder = http::Request::builder().uri(path);
        if let Some(value) = accept_encoding {
            builder = builder.header(ACCEPT_ENCODING, value);
        }
        app.oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    /// The `ETag` the stand-in for ServeDir sends.
    const STAND_IN_ETAG: &str = "\"original\"";

    async fn body_bytes(response: axum::response::Response) -> Vec<u8> {
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec()
    }

    // Goal: a client that accepts gzip gets the build-time copy, labelled as gzip, with the
    // original's content type kept and caches told the response varies.
    #[tokio::test]
    async fn test_gzip_copy_is_served_when_accepted() {
        let response =
            serve_precompressed("/assets/app.js", Some("gzip, br"), http::StatusCode::OK).await;
        assert_eq!(response.headers()[CONTENT_ENCODING], "gzip");
        assert_eq!(response.headers()[CONTENT_TYPE], "text/javascript");
        assert_eq!(response.headers()[VARY], "accept-encoding");
        assert_eq!(response.headers()[ETAG], ASSETS_ETAG_GZIP);
        assert_eq!(body_bytes(response).await, b"GZ-APP");
    }

    // Goal: a client that does not accept gzip gets the original, still marked as varying.
    #[tokio::test]
    async fn test_original_is_served_without_gzip() {
        for accept_encoding in [None, Some("br"), Some("gzip;q=0")] {
            let response =
                serve_precompressed("/assets/app.js", accept_encoding, http::StatusCode::OK).await;
            assert!(response.headers().get(CONTENT_ENCODING).is_none());
            assert_eq!(response.headers()[VARY], "accept-encoding");
            assert_eq!(response.headers()[ETAG], STAND_IN_ETAG);
            assert_eq!(body_bytes(response).await, b"original");
        }
    }

    // Goal: a file with no gzip copy passes through untouched, with no Vary added.
    #[tokio::test]
    async fn test_file_without_a_copy_is_untouched() {
        let response =
            serve_precompressed("/assets/other.js", Some("gzip"), http::StatusCode::OK).await;
        assert!(response.headers().get(CONTENT_ENCODING).is_none());
        assert!(response.headers().get(VARY).is_none());
        assert_eq!(response.headers()[ETAG], STAND_IN_ETAG);
        assert_eq!(body_bytes(response).await, b"original");
    }

    // Goal: a 304 keeps its own body and gains no Content-Encoding, yet takes Vary and the
    // gzip tag, which it must repeat from the gzip 200 it stands for. Method: a stand-in 304
    // with a marker body, requested with gzip accepted.
    #[tokio::test]
    async fn test_not_modified_keeps_its_body_and_takes_the_gzip_tag() {
        let response = serve_precompressed(
            "/assets/app.js",
            Some("gzip"),
            http::StatusCode::NOT_MODIFIED,
        )
        .await;
        assert_eq!(response.status(), http::StatusCode::NOT_MODIFIED);
        assert!(response.headers().get(CONTENT_ENCODING).is_none());
        assert_eq!(response.headers()[VARY], "accept-encoding");
        assert_eq!(response.headers()[ETAG], ASSETS_ETAG_GZIP);
        assert_eq!(body_bytes(response).await, b"original");
    }

    /// `path` through the production stack over the test files, accepting gzip or not, and
    /// holding `if_none_match` when given.
    async fn serve_stack(
        path: &str,
        accept_gzip: bool,
        if_none_match: Option<&str>,
    ) -> axum::response::Response {
        let app = static_files(&TEST_FILES, &TEST_VARIANTS, default_csp());
        let mut builder = http::Request::builder().uri(path);
        if accept_gzip {
            builder = builder.header(ACCEPT_ENCODING, "gzip");
        }
        if let Some(tags) = if_none_match {
            builder = builder.header(http::header::IF_NONE_MATCH, tags);
        }
        app.oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    // Goal: the gzip and identity copies carry different strong ETags, so no cache can
    // confirm one with the other's 304. Method: the production stack over the test files, for
    // a 200 of each coding and a gzip revalidation by its own tag.
    #[tokio::test]
    async fn test_each_coding_carries_its_own_etag() {
        let response = serve_stack("/assets/app.js", true, None).await;
        assert_eq!(response.status(), http::StatusCode::OK);
        assert_eq!(response.headers()[CONTENT_ENCODING], "gzip");
        assert_eq!(response.headers()[ETAG], ASSETS_ETAG_GZIP);

        let response = serve_stack("/assets/app.js", false, None).await;
        assert_eq!(response.status(), http::StatusCode::OK);
        let identity_etag = response.headers()[ETAG].clone();
        assert_ne!(identity_etag, ASSETS_ETAG_GZIP);

        let response = serve_stack("/assets/app.js", true, Some(ASSETS_ETAG_GZIP)).await;
        assert_eq!(response.status(), http::StatusCode::NOT_MODIFIED);
        assert_eq!(response.headers()[ETAG], ASSETS_ETAG_GZIP);
        assert!(response.headers().get(CONTENT_ENCODING).is_none());

        let tags = identity_etag.to_str().unwrap();
        let response = serve_stack("/assets/app.js", false, Some(tags)).await;
        assert_eq!(response.status(), http::StatusCode::NOT_MODIFIED);
        assert_eq!(response.headers()[ETAG], identity_etag);
    }

    // Goal: every gzip copy the build embedded decompresses to exactly the file it stands
    // for, so a client can never get stale or corrupt content. Method: walk every copy; a
    // daemon-only build embeds none, and the loop is then empty.
    #[test]
    fn test_embedded_gzip_copies_match_their_originals() {
        use std::io::Read;
        let mut pending = vec![&GZIP_ASSETS];
        while let Some(dir) = pending.pop() {
            pending.extend(dir.dirs());
            for copy in dir.files() {
                let copy_path = copy.path().to_str().unwrap();
                assert!(
                    copy_path.len() <= VARIANT_PATH_MAX_BYTES,
                    "{copy_path} outgrows the key"
                );
                let original_path = copy_path.strip_suffix(".gz").unwrap();
                let original = ASSETS_DIR
                    .get_file(original_path)
                    .unwrap_or_else(|| panic!("no original for {copy_path}"));
                let mut decompressed = Vec::new();
                flate2::read::GzDecoder::new(copy.contents())
                    .read_to_end(&mut decompressed)
                    .unwrap();
                assert!(decompressed == original.contents(), "{copy_path} is stale");
                assert!(copy.contents().len() < original.contents().len());
            }
        }
    }

    // Goal: end to end through the production fallback, every file with a gzip copy is
    // served gzipped to a client that accepts it and decompresses to the original, while a
    // client that does not gets the original. Method: every embedded copy; a daemon-only
    // build embeds none, and the loop is then empty.
    #[tokio::test]
    async fn test_fallback_serves_embedded_gzip_copies() {
        use std::io::Read;
        let mut pending = vec![&GZIP_ASSETS];
        while let Some(dir) = pending.pop() {
            pending.extend(dir.dirs());
            for copy in dir.files() {
                let original_path = copy.path().to_str().unwrap().strip_suffix(".gz").unwrap();
                let original = ASSETS_DIR.get_file(original_path).unwrap().contents();
                let uri = format!("/{original_path}");
                let app = Router::new().fallback_service(web_app_service(default_csp()));
                let request = http::Request::builder()
                    .uri(&uri)
                    .header(ACCEPT_ENCODING, "gzip, deflate")
                    .body(Body::empty())
                    .unwrap();
                let response = app.clone().oneshot(request).await.unwrap();
                assert_eq!(response.status(), http::StatusCode::OK, "{uri}");
                assert_eq!(response.headers()[CONTENT_ENCODING], "gzip", "{uri}");
                let mut decompressed = Vec::new();
                flate2::read::GzDecoder::new(&body_bytes(response).await[..])
                    .read_to_end(&mut decompressed)
                    .unwrap();
                assert!(decompressed == original, "{uri}");

                let plain = http::Request::builder()
                    .uri(&uri)
                    .body(Body::empty())
                    .unwrap();
                let response = app.oneshot(plain).await.unwrap();
                assert!(response.headers().get(CONTENT_ENCODING).is_none(), "{uri}");
                assert!(body_bytes(response).await == original, "{uri}");
            }
        }
    }

    // Goal: every file the fallback serves carries the `StaticAsset` marker, which is what keeps
    // the API compression layer off it. Method: a route behind the same middleware.
    #[tokio::test]
    async fn test_static_responses_carry_the_marker() {
        let app =
            with_document_csp(Router::new().route("/assets/app-abc123.js", get(|| async { "x" })));

        let response = app
            .oneshot(
                http::Request::builder()
                    .uri("/assets/app-abc123.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(
            response.extensions().get::<StaticAsset>(),
            Some(&StaticAsset)
        );
    }

    // Goal: the charset override keys off the extension, not off /assets/, so an unhashed
    // stylesheet added to public/ later still declares UTF-8. Method: a .css path outside
    // the hashed prefix, which takes the named-path fallthrough arm.
    #[tokio::test]
    async fn test_unhashed_css_still_declares_charset() {
        let app = with_document_csp(Router::new().route("/theme.css", get(|| async { "body{}" })));

        let response = app
            .oneshot(
                http::Request::builder()
                    .uri("/theme.css")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(
            response.headers().get("content-type").unwrap(),
            "text/css; charset=utf-8"
        );
    }

    #[tokio::test]
    async fn test_css_charset_utf8() {
        let app = with_document_csp(
            Router::new().route("/assets/style-abc123.css", get(|| async { "body{}" })),
        );

        let response = app
            .oneshot(
                http::Request::builder()
                    .uri("/assets/style-abc123.css")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(
            response.headers().get("content-type").unwrap(),
            "text/css; charset=utf-8"
        );
        assert_eq!(
            response.headers().get("cache-control").unwrap(),
            "public, max-age=31536000, immutable"
        );
    }

    #[tokio::test]
    async fn test_js_charset_utf8() {
        let app = with_document_csp(
            Router::new().route("/assets/app-abc123.js", get(|| async { "console.log(1)" })),
        );

        let response = app
            .oneshot(
                http::Request::builder()
                    .uri("/assets/app-abc123.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(
            response.headers().get("content-type").unwrap(),
            "text/javascript; charset=utf-8"
        );
    }

    #[tokio::test]
    async fn test_non_text_assets_no_charset_override() {
        let app = with_document_csp(
            Router::new().route("/assets/primeicons-abc123.svg", get(|| async { "<svg/>" })),
        );

        let response = app
            .oneshot(
                http::Request::builder()
                    .uri("/assets/primeicons-abc123.svg")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        // The middleware should not override Content-Type for non-CSS/JS assets.
        let content_type = response
            .headers()
            .get("content-type")
            .map(|ct| ct.to_str().unwrap().to_owned())
            .unwrap_or_default();
        assert!(content_type.starts_with("text/css").not());
        assert!(content_type.starts_with("text/javascript").not());
    }
}
