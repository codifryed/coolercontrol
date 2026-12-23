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
    ACCEPT_ENCODING, ACCESS_CONTROL_ALLOW_ORIGIN, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH,
    CONTENT_TYPE, ETAG, VARY,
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

pub fn web_app_service(document_csp: HeaderValue) -> axum::routing::MethodRouter {
    axum::routing::get_service(static_files(&ASSETS_DIR, &GZIP_ASSETS, document_csp))
}

/// Each stage is a plain service rather than `middleware::from_fn`, which boxes a future and
/// the next service on every request.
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

/// Only a 200 has its body replaced, and only when a gzip copy exists, so the daemon never
/// compresses a static file per request. A strong `ETag` names one coding (RFC 9110 8.8.3), so
/// a 200 or 304 for a client that accepts the copy carries the gzip tag.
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
        let accepts_gzip = gzipped.is_some() && accepts_gzip(request.headers());
        PrecompressedFuture {
            inner: self.inner.call(request),
            gzipped,
            accepts_gzip,
        }
    }
}

pin_project! {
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
    // Replaced in place, so no allocation.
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

/// A named entry wins over the wildcard, as RFC 9110 specifies.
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

/// `FramePolicy` widens `frame-ancestors` for configured origins.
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
const ANY_ORIGIN: HeaderValue = HeaderValue::from_static("*");

/// Derived from the path alone, because what the fallback serves is fixed at compile time by
/// `include_dir!`.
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
            // The fallback answers If-Modified-Since with a 304, so revalidating costs a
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

/// Only the fallback is wrapped in this, so API and SSE requests never reach it.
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
        // Sandboxed plugin pages fetch fonts as `Origin: null`, which the credentialed CORS
        // layer must never allow. Hashed fonts are public, so any origin may read them.
        let allow_origin = (policy == CachePolicy::Pinned && is_font(path)).then_some(ANY_ORIGIN);
        let document_csp = (policy == CachePolicy::Document).then(|| self.document_csp.clone());
        CacheHeadersFuture {
            inner: self.inner.call(request),
            policy,
            content_type,
            allow_origin,
            document_csp,
        }
    }
}

pin_project! {
    struct CacheHeadersFuture<F> {
        #[pin]
        inner: F,
        policy: CachePolicy,
        content_type: Option<HeaderValue>,
        allow_origin: Option<HeaderValue>,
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
            this.allow_origin.take(),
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

fn is_font(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("woff2"))
}

fn apply_cache_headers(
    response: &mut Response,
    policy: CachePolicy,
    content_type: Option<HeaderValue>,
    allow_origin: Option<HeaderValue>,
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
    // The CORS layer outside replaces it with the request's origin when it allows that one.
    if let Some(allow_origin) = allow_origin {
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, allow_origin);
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

    /// The UI and the desktop app both read this body before login.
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

    fn default_csp() -> HeaderValue {
        crate::api::frame_policy::FramePolicy::default().document_csp
    }

    fn with_document_csp(router: Router) -> Router {
        Router::new().fallback_service(CacheHeaders::new(router, default_csp()))
    }

    // The document CSP must carry no qrc: source (#633).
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

    // An installed app has to notice a new manifest.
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

    // RFC 9110: a 304 carries no Content-Type.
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

    // A hashed bundle whose name merely resembles an unhashed path must stay pinned, or every
    // load refetches the whole app.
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
            ("/favicon.ico", CachePolicy::Revalidate),
            ("/icons/app-512.png", CachePolicy::Revalidate),
            ("/icons/alert-triggered.png", CachePolicy::Revalidate),
        ];
        for (path, expected) in cases {
            assert_eq!(CachePolicy::for_path(path), expected, "{path}");
        }
    }

    // An unhashed asset revalidates for the cost of a 304, not the whole body, on every libc:
    // musl cannot read the creation time `include_dir` needs (see `last_modified`).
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

    static TEST_FILES: Dir<'static> = Dir::new(
        "",
        &[
            include_dir::DirEntry::File(include_dir::File::new("index.html", b"INDEX")),
            include_dir::DirEntry::Dir(Dir::new(
                "assets",
                &[
                    include_dir::DirEntry::File(include_dir::File::new("assets/app.js", b"APP")),
                    include_dir::DirEntry::File(include_dir::File::new(
                        "assets/font.woff2",
                        b"FONT",
                    )),
                ],
            )),
        ],
    );

    /// Served twice first, so the counted one meets a warm stack.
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

    #[tokio::test]
    #[cfg(feature = "gated-tests")]
    async fn test_static_stack_allocations() {
        // The extension map's box and its table, the cost of inserting the `StaticAsset` marker.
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

    const STAND_IN_ETAG: &str = "\"original\"";

    async fn body_bytes(response: axum::response::Response) -> Vec<u8> {
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec()
    }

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

    #[tokio::test]
    async fn test_file_without_a_copy_is_untouched() {
        let response =
            serve_precompressed("/assets/other.js", Some("gzip"), http::StatusCode::OK).await;
        assert!(response.headers().get(CONTENT_ENCODING).is_none());
        assert!(response.headers().get(VARY).is_none());
        assert_eq!(response.headers()[ETAG], STAND_IN_ETAG);
        assert_eq!(body_bytes(response).await, b"original");
    }

    // A 304 must repeat the tag of the gzip 200 it stands for.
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

    // A daemon-only build embeds no copies, and the loop is then empty.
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

    // A daemon-only build embeds no copies, and the loop is then empty.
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

        let content_type = response
            .headers()
            .get("content-type")
            .map(|ct| ct.to_str().unwrap().to_owned())
            .unwrap_or_default();
        assert!(content_type.starts_with("text/css").not());
        assert!(content_type.starts_with("text/javascript").not());
    }

    const FONT_PATH: &str = "/assets/ibm-plex-sans-latin-400-abc123.woff2";
    const LISTENER_PORT: u16 = 11987;
    const LISTENER_ORIGIN: &str = "http://localhost:11987";

    fn listener_cors_layer() -> tower_http::cors::CorsLayer {
        let listener = std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, LISTENER_PORT);
        crate::api::cors_layer(Some(listener), None, std::sync::Arc::default())
    }

    /// The CORS layer wraps the fallback in the served stack, so it has the last word.
    async fn cors_headers(
        path: &str,
        origin: Option<&str>,
    ) -> (Vec<HeaderValue>, Option<HeaderValue>) {
        let fallback = with_document_csp(
            Router::new()
                .route(FONT_PATH, get(|| async { "font" }))
                .route("/assets/app-abc123.js", get(|| async { "js" })),
        );
        let app = tower::ServiceBuilder::new()
            .layer(listener_cors_layer())
            .service(fallback);
        let mut request = http::Request::get(path);
        if let Some(origin) = origin {
            request = request.header(http::header::ORIGIN, origin);
        }
        let response = app
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let headers = response.headers();
        let allow_origin = headers
            .get_all(http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .iter()
            .cloned()
            .collect();
        let allow_credentials = headers
            .get(http::header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
            .cloned();
        (allow_origin, allow_credentials)
    }

    /// A sandboxed plugin page fetches the UI's fonts as `Origin: null`.
    #[tokio::test]
    async fn hashed_fonts_are_readable_by_any_origin_without_credentials() {
        for origin in [None, Some("null"), Some("http://example.com")] {
            assert_eq!(
                cors_headers(FONT_PATH, origin).await,
                (vec![ANY_ORIGIN], None),
                "origin {origin:?}"
            );
        }
    }

    #[tokio::test]
    async fn an_allowed_origin_reads_fonts_as_itself_with_credentials() {
        assert_eq!(
            cors_headers(FONT_PATH, Some(LISTENER_ORIGIN)).await,
            (
                vec![HeaderValue::from_static(LISTENER_ORIGIN)],
                Some(HeaderValue::from_static("true"))
            )
        );
    }

    /// Qt WebEngine shares one cache entry between the UI and the plugin page, so the 304 must
    /// replace the cached origin.
    #[tokio::test]
    async fn a_revalidated_font_names_who_may_read_it() {
        let app = tower::ServiceBuilder::new()
            .layer(listener_cors_layer())
            .service(static_files(&TEST_FILES, &TEST_VARIANTS, default_csp()));
        let request = |origin: &str| {
            http::Request::get("/assets/font.woff2").header(http::header::ORIGIN, origin)
        };
        let first = request(LISTENER_ORIGIN).body(Body::empty()).unwrap();
        let first = app.clone().oneshot(first).await.unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let etag = &first.headers()[ETAG];

        for (origin, allow_origin, allow_credentials) in [
            ("null", "*", None),
            (LISTENER_ORIGIN, LISTENER_ORIGIN, Some("true")),
        ] {
            let revalidation = request(origin)
                .header(http::header::IF_NONE_MATCH, etag)
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(revalidation).await.unwrap();
            assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
            let headers = response.headers();
            assert_eq!(headers[ACCESS_CONTROL_ALLOW_ORIGIN], allow_origin);
            assert_eq!(
                headers
                    .get(http::header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
                    .map(|value| value.to_str().unwrap()),
                allow_credentials,
                "origin {origin}"
            );
        }
    }

    #[tokio::test]
    async fn other_assets_are_not_shared_with_a_null_origin() {
        assert_eq!(
            cors_headers("/assets/app-abc123.js", Some("null")).await,
            (vec![], None)
        );
    }
}
