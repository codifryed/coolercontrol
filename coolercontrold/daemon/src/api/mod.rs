// SPDX-FileCopyrightText: 2022 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

pub mod actor;
mod alerts;
mod auth;
mod auth_breaker;
mod auth_throttle;
mod backups;
mod base;
mod calibration;
mod connection;
mod custom_sensors;
mod dashboards;
mod detect;
mod device_health;
pub mod devices;
mod dual_protocol;
mod frame_policy;
pub mod functions;
mod hardware_report;
mod json;
mod last_modified;
mod metrics;
pub mod modes;
mod origin_guard;
pub mod peer;
mod plugins;
mod power_profiles;
mod profile_generation;
pub mod profiles;
#[cfg(test)]
mod route_auth;
mod router;
mod safe_mode;
mod session_store;
mod settings;
mod sse;
pub mod stats;
pub mod status;
#[cfg(test)]
mod status_golden;
mod stress_test;
mod tls;
mod tokens;

use crate::alerts::AlertController;
use crate::api::actor::{
    AlertHandle, AuthHandle, BackupHandle, CalibrationHandle, CustomSensorHandle, DetectHandle,
    DeviceHandle, DeviceHealthHandle, FunctionHandle, HardwareReportHandle, HealthHandle,
    ModeHandle, PluginHandle, ProfileHandle, SettingHandle, StatsHandle, StatusHandle,
    StressTestHandle, TokenHandle,
};
use crate::api::dual_protocol::Protocol;
use crate::api::frame_policy::FramePolicy;
use crate::api::session_store::{FileSessionStore, MemorySessionStore};
use crate::config::Config;
use crate::device::health::DeviceHealthController;
use crate::engine::main::Engine;
use crate::logger::LogBufHandle;
use crate::modes::ModeController;
use crate::overrides::OverridesController;
use crate::paths;
use crate::repositories::custom_sensors_repo::CustomSensorsRepo;
use crate::repositories::service_plugin::plugin_controller::PluginController;
use crate::setting::CoolerControlSettings;
use crate::{auth::admin, cc_fs};
use crate::{
    AllDevices, Repos, ENV_CERT_PATH, ENV_HOST_IP4, ENV_HOST_IP6, ENV_KEY_PATH, ENV_PORT, ENV_TLS,
    VERSION,
};
use aide::axum::ApiRouter;
use aide::openapi::{ApiKeyLocation, Contact, License, OpenApi, SecurityScheme, Tag};
use aide::transform::TransformOpenApi;
use aide::OperationOutput;
use anyhow::{anyhow, Result};
use axum::extract::multipart::MultipartError;
use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, FromRef, Request};
use axum::http::header::{HeaderName, HeaderValue};
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::{Router, ServiceExt};
use axum_server::accept::DefaultAcceptor;
use axum_server::tls_rustls::RustlsConfig;
pub use json::Json;
use log::{debug, info, warn, Level};
use moro_local::Scope;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::env;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::ops::Not;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use tower::Layer;
use tower_http::compression::predicate::{And, DefaultPredicate, Predicate};
use tower_http::compression::CompressionLayer;
use tower_http::cors;
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::normalize_path::NormalizePathLayer;
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;
use tower_sessions::cookie::SameSite;
use tower_sessions::service::PrivateCookie;
use tower_sessions::session::Id;
use tower_sessions::{
    CachingSessionStore, ExpiredDeletion, Expiry, SessionManagerLayer, SessionStore,
};

const API_SERVER_PORT_DEFAULT: Port = 11987;
const SESSION_COOKIE_NAME: &str = "cc";
const API_TIMEOUT_SECS: u64 = 30;
const API_SHUTDOWN_TIMEOUT_SECS: u64 = 5;
const PASSWD_WATCH_INTERVAL_SECS: u64 = 5;
const SESSION_COOKIE_EXPIRATION: time::Duration = time::Duration::days(365);

type Port = u16;
type SessionStoreType = CachingSessionStore<MemorySessionStore, FileSessionStore>;

#[allow(clippy::too_many_lines)]
pub async fn start_server<'s>(
    all_devices: AllDevices,
    repos: Repos,
    engine: Rc<Engine>,
    config: Rc<Config>,
    custom_sensors_repo: Rc<CustomSensorsRepo>,
    modes_controller: Rc<ModeController>,
    alert_controller: Rc<AlertController>,
    device_health_controller: Rc<DeviceHealthController>,
    hardware_support: Rc<crate::diagnostics::support::HardwareSupportController>,
    overrides_controller: Rc<OverridesController>,
    plugin_controller: Rc<PluginController>,
    log_buf_handle: LogBufHandle,
    status_handle: StatusHandle,
    notification_handle: crate::events::notifier::NotificationHandle,
    system_event_handle: crate::events::system_event::SystemEventHandle,
    power_profiles: crate::listeners::power_profile::PowerProfiles,
    cancel_token: CancellationToken,
    main_scope: &'s Scope<'s, 's, Result<()>>,
) -> Result<()> {
    let rest_port = env::var(ENV_PORT)
        .ok()
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or_else(|| {
            config
                .get_settings()
                .ok()
                .and_then(|settings| settings.port)
                .unwrap_or(API_SERVER_PORT_DEFAULT)
        });
    let (ipv4, ipv6) = resolve_server_addresses(&config, rest_port);

    let settings = config.get_settings()?;
    let compression_layer = settings.compress.then(api_compression_layer);
    let app_state = create_app_state(
        all_devices,
        repos,
        &engine,
        Rc::clone(&config),
        &custom_sensors_repo,
        &modes_controller,
        &alert_controller,
        &device_health_controller,
        hardware_support,
        overrides_controller,
        plugin_controller,
        log_buf_handle,
        status_handle,
        notification_handle,
        system_event_handle,
        power_profiles,
        FramePolicy::from_config(&settings.frame_ancestors),
        &cancel_token,
        main_scope,
    )
    .await;
    let tls_config = tls_config(&settings).await;
    // admin uses `sidecar_fs`, which the auth subsystem awaits on the sidecar; this runs during
    // main-thread API init, so dispatch it there.
    let session_key = crate::sidecar::handle()
        .run(admin::load_or_generate_session_key)
        .await??;
    let sessions_dir = paths::sessions_dir().to_path_buf();
    let file_store = FileSessionStore::new(sessions_dir);
    let memory_store = MemorySessionStore::new(10);
    let expired_deletion_store = file_store.clone();
    // Watch the password file for external modification (e.g. CLI
    // `--reset-password` against a running daemon) and clear the
    // in-memory session cache so cached sessions stop working
    // immediately. The on-disk session files are already removed by
    // the CLI's `clear_session_files`; without this, cached sessions
    // would keep authenticating until LRU eviction or expiry.
    main_scope.spawn(watch_passwd_file(
        paths::passwd_file().to_path_buf(),
        memory_store.clone(),
        cancel_token.clone(),
        Duration::from_secs(PASSWD_WATCH_INTERVAL_SECS),
    ));
    let caching_store = CachingSessionStore::new(memory_store, file_store);
    let session_layer = SessionManagerLayer::new(caching_store)
        .with_name(SESSION_COOKIE_NAME)
        .with_private(session_key)
        // unsecure is used for local connections:
        .with_secure(false)
        .with_http_only(true)
        .with_same_site(SameSite::Strict)
        .with_expiry(Expiry::OnInactivity(SESSION_COOKIE_EXPIRATION));

    let trusted_proxies = Arc::new(peer::TrustedProxies::from_config(&settings.trusted_proxies));
    let server_config = ApiServerConfig {
        ipv4,
        ipv6,
        app_state,
        session_layer,
        compression_layer,
        // One limiter for both listeners, so a peer cannot double its share by using both.
        connection_limiter: connection::process_limiter(Arc::clone(&trusted_proxies)),
        trusted_proxies,
        tls_config,
        cancel_token,
        cors_origins: settings.origins.clone(),
        allow_unencrypted: settings.allow_unencrypted,
        protocol_header: settings.protocol_header.clone(),
        safe_mode: config.health().safe_mode(),
    };

    // Run all API servers on the shared sidecar thread. The builder closure captures only `Send`
    // data and is invoked on the sidecar to construct the `!Send` server future.
    crate::sidecar::handle()
        .spawn(move || run_all_api_servers(server_config, expired_deletion_store));
    Ok(())
}

/// What every listener's server is built from. Both listeners share one of each.
#[derive(Clone)]
struct ApiServerConfig {
    ipv4: Option<SocketAddrV4>,
    ipv6: Option<SocketAddrV6>,
    app_state: AppState,
    session_layer: SessionManagerLayer<SessionStoreType, PrivateCookie>,
    compression_layer: Option<ApiCompressionLayer>,
    connection_limiter: Arc<connection::ConnectionLimiter>,
    trusted_proxies: Arc<peer::TrustedProxies>,
    tls_config: Option<RustlsConfig>,
    cancel_token: CancellationToken,
    cors_origins: Vec<String>,
    allow_unencrypted: bool,
    protocol_header: Option<String>,
    /// Fixed at startup: a control config file is invalid, so writes are refused.
    safe_mode: bool,
}

async fn run_all_api_servers(config: ApiServerConfig, expired_deletion_store: FileSessionStore) {
    let mut handles = Vec::with_capacity(2);

    // Periodically clean up expired session files
    tokio::task::spawn_local(
        expired_deletion_store.continuously_delete_expired(Duration::from_secs(3600)),
    );

    // REST API servers
    if let Some(addr) = config.ipv4 {
        let server = run_api_server(SocketAddr::from(addr), config.clone());
        handles.push(tokio::task::spawn_local(server));
    }
    if let Some(addr) = config.ipv6 {
        let server = run_api_server(SocketAddr::from(addr), config);
        handles.push(tokio::task::spawn_local(server));
    }

    // Wait for all servers (they run until canceled)
    for handle in handles {
        if let Err(e) = handle.await {
            log::error!("API server task error: {e}");
        }
    }
}

/// Runs one listener's server to its end. A failure is logged here, as it happens: the
/// servers are only joined at shutdown, in order, so a join would report it late or never.
async fn run_api_server(addr: SocketAddr, config: ApiServerConfig) {
    if let Err(err) = create_api_server(addr, config).await {
        log::error!("API server on {addr} failed: {err:#}");
    }
}

/// Polls the password file's mtime and clears the in-memory session
/// cache on change. The CLI `--reset-password` runs in a separate
/// process that cannot reach the running daemon's `MemorySessionStore`,
/// so this watcher closes the gap between disk-side cleanup
/// (`clear_session_files`) and in-memory cache invalidation.
///
/// Lives on the main thread runtime alongside `main_loop` to keep
/// wakeups coalesced. Shuts down with the rest of the structured
/// concurrency tree via `cancel_token`.
async fn watch_passwd_file(
    passwd_file: std::path::PathBuf,
    memory_store: MemorySessionStore,
    cancel_token: CancellationToken,
    interval: Duration,
) {
    let mut last_mtime = passwd_file_mtime(&passwd_file);
    while cancel_token.is_cancelled().not() {
        tokio::select! {
            biased;
            () = cancel_token.cancelled() => break,
            () = crate::rt::sleep(interval) => {
                let current_mtime = passwd_file_mtime(&passwd_file);
                if current_mtime == last_mtime {
                    continue;
                }
                last_mtime = current_mtime;
                // `MemorySessionStore::delete` clears all entries by
                // design (single-user system); the Id argument is
                // unused. Errors here are unreachable because the
                // implementation only locks a sync mutex and clears
                // the map.
                let _ = SessionStore::delete(&memory_store, &Id::default()).await;
                info!("Password file changed, cleared the session cache.");
            }
        }
    }
}

fn passwd_file_mtime(path: &Path) -> Option<SystemTime> {
    cc_fs::metadata(path).ok().and_then(|m| m.modified().ok())
}

async fn security_headers_middleware(req: Request, next: middleware::Next) -> Response {
    let is_https = req
        .extensions()
        .get::<Protocol>()
        .is_some_and(|p| *p == Protocol::Https);
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    headers.insert(
        axum::http::header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        axum::http::header::X_FRAME_OPTIONS,
        HeaderValue::from_static("SAMEORIGIN"),
    );
    headers.insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("strict-origin-when-cross-origin"),
    );
    headers.insert(
        HeaderName::from_static("permissions-policy"),
        HeaderValue::from_static("camera=(), microphone=(), geolocation=()"),
    );
    if is_https {
        headers.insert(
            axum::http::header::STRICT_TRANSPORT_SECURITY,
            HeaderValue::from_static("max-age=31536000; includeSubDomains"),
        );
    }
    response
}

async fn create_api_server(addr: SocketAddr, config: ApiServerConfig) -> Result<()> {
    let router = api_router(config.app_state, config.trusted_proxies, config.safe_mode).await;
    let configured_origins = origin_guard::configured_origins(config.cors_origins);
    let base_router = with_base_layers(
        router,
        config.compression_layer,
        config.session_layer,
        cors_layer(config.ipv4, config.ipv6, Arc::clone(&configured_origins)),
        configured_origins,
    );
    let connection_limiter = config.connection_limiter;

    let listener = connection::listener(addr)?;
    let handle = shutdown_handle(config.cancel_token);

    if let Some(tls) = config.tls_config {
        // Dual-protocol server: accepts both HTTP and HTTPS on the same port
        // HTTP requests from non-localhost are redirected to HTTPS (via middleware)
        // HTTP requests from localhost and to /health are allowed
        info!("Serving HTTP, HTTPS and gRPC API on {addr}");

        // Add HTTPS redirect layer for non-localhost HTTP requests
        let redirect_layer = dual_protocol::HttpsRedirectLayer {
            port: addr.port(),
            allow_unencrypted: config.allow_unencrypted,
            protocol_header: config.protocol_header,
        };
        let router_with_redirect = redirect_layer.layer(base_router);
        let normalized_router =
            NormalizePathLayer::trim_trailing_slash().layer(from_hyper(router_with_redirect));

        let acceptor = dual_protocol::DualProtocolAcceptor::new(tls);
        connection::server(listener, acceptor, connection_limiter)?
            .handle(handle)
            .serve(
                ServiceExt::<HyperRequest>::into_make_service_with_connect_info::<SocketAddr>(
                    normalized_router,
                ),
            )
            .await?;
    } else {
        // Plain HTTP server (no redirect needed)
        info!("Serving HTTP and gRPC API on {addr}");
        let normalized_router =
            NormalizePathLayer::trim_trailing_slash().layer(from_hyper(base_router));
        // Connect info matches the TLS path above: the auth throttle keys on the peer
        // address, and without this it would have nothing to key on in the default
        // (TLS-disabled) configuration.
        connection::server(listener, DefaultAcceptor::new(), connection_limiter)?
            .handle(handle)
            .serve(
                ServiceExt::<HyperRequest>::into_make_service_with_connect_info::<SocketAddr>(
                    normalized_router,
                ),
            )
            .await?;
    }
    Ok(())
}

/// The stack takes axum's request body, and the server hands it hyper's.
fn from_hyper<S>(service: S) -> tower::util::MapRequest<S, fn(HyperRequest) -> Request> {
    tower::util::MapRequest::new(service, |request: HyperRequest| {
        request.map(axum::body::Body::new)
    })
}

type HyperRequest = axum::http::Request<hyper::body::Incoming>;

/// A server handle that shuts down gracefully once `cancel_token` fires.
fn shutdown_handle(cancel_token: CancellationToken) -> axum_server::Handle<SocketAddr> {
    let handle = axum_server::Handle::new();
    let shutdown_handle = handle.clone();
    tokio::task::spawn_local(async move {
        cancel_token.cancelled().await;
        shutdown_handle.graceful_shutdown(Some(Duration::from_secs(API_SHUTDOWN_TIMEOUT_SECS)));
    });
    handle
}

/// The API routes, and what the layers around them need.
struct ApiRoutes {
    router: Router,
    token_handle: TokenHandle,
    trusted_proxies: Arc<peer::TrustedProxies>,
    safe_mode: bool,
}

async fn api_router(
    app_state: AppState,
    trusted_proxies: Arc<peer::TrustedProxies>,
    safe_mode: bool,
) -> ApiRoutes {
    aide::generate::on_error(|error| {
        debug!("OpenApi Generation Error: {error}");
    });
    let token_handle = app_state.token_handle.clone();
    ApiRoutes {
        router: finish_api(router::init(app_state).await),
        token_handle,
        trusted_proxies,
        safe_mode,
    }
}

/// Debug builds serve the `OpenAPI` document at `/api.json`, so they build and keep it.
#[cfg(debug_assertions)]
fn finish_api(router: ApiRouter) -> Router {
    let mut open_api = OpenApi::default();
    let router = router.finish_api_with(&mut open_api, api_docs);
    json::finish_spec(&mut open_api);
    router.layer(axum::Extension(Arc::new(open_api)))
}

/// Release builds have no `/api.json` route, so nothing would read the document. Each
/// listener's copy holds about 3 MB.
#[cfg(not(debug_assertions))]
fn finish_api(router: ApiRouter) -> Router {
    finish_api_release(router)
}

/// Declaring routes fills aide's thread-local schema state and ours. Only document builds
/// drain it, so without the discard a release daemon keeps it for its whole life.
#[cfg(any(test, not(debug_assertions)))]
fn finish_api_release<S: Clone + Send + Sync + 'static>(router: ApiRouter<S>) -> Router<S> {
    aide::generate::reset_context();
    json::discard_response_schemas();
    Router::from(router)
}

/// Outside the routes, so the client is known before its auth throttles read it.
fn with_client_addr<S>(
    service: S,
    trusted_proxies: Arc<peer::TrustedProxies>,
) -> impl tower::Service<
    Request,
    Response = Response,
    Error = std::convert::Infallible,
    Future: Send + 'static,
> + Clone
       + Send
       + Sync
       + 'static
where
    S: tower::Service<Request, Error = std::convert::Infallible> + Clone + Send + Sync + 'static,
    S::Response: IntoResponse,
    S::Future: Send + 'static,
{
    middleware::from_fn_with_state(trusted_proxies, peer::client_addr_middleware).layer(service)
}

/// The layers every listener shares, outermost first.
///
/// These wrap the router rather than go on it. `Router::layer` copies a layer into every
/// route, boxed, and each request then deep-clones the boxed stack below it once per layer
/// it passes, which was over half of a request's allocations. Out here they are one plain
/// service. Route layers stay on the router, since they skip unmatched paths.
///
/// The shared layers keep their order. The route layers (session, body limits) run
/// innermost, after the token `Extension`.
fn with_base_layers(
    api: ApiRoutes,
    compression_layer: Option<ApiCompressionLayer>,
    session_layer: SessionManagerLayer<SessionStoreType, PrivateCookie>,
    cors_layer: cors::CorsLayer,
    configured_origins: origin_guard::ConfiguredOrigins,
) -> impl tower::Service<
    Request,
    Response = Response,
    Error = std::convert::Infallible,
    Future: Send + 'static,
> + Clone
       + Send
       + Sync
       + 'static {
    let router = api
        .router
        // Limits the size of the payload in bytes: (Max 50MB for image files)
        .route_layer(RequestBodyLimitLayer::new(50 * 1024 * 1024))
        // 2MB is the default payload limit:
        .route_layer(DefaultBodyLimit::disable())
        .route_layer(session_layer);
    // Only in safe mode, so a normal start pays nothing for it.
    let router = if api.safe_mode {
        router.route_layer(middleware::from_fn(safe_mode::guard))
    } else {
        router
    };
    let service = tower::ServiceBuilder::new()
        // Outside the token check, so a throttled peer is turned away before any token
        // validation runs.
        .layer(middleware::from_fn(
            auth_throttle::token_throttle_middleware,
        ))
        // What the `from_fn` auth middleware reads the tokens from.
        .layer(axum::Extension(api.token_handle))
        .service(router);
    let service = with_client_addr(service, api.trusted_proxies);
    // Either arm must answer what the bare stack does.
    let compression_layer = compression_layer.map(|layer| {
        tower::ServiceBuilder::new()
            .map_response(IntoResponse::into_response)
            .layer(layer)
            .into_inner()
    });
    tower::ServiceBuilder::new()
        // Outermost of everything, so the timeout's 408 and the throttle's 429 both reach
        // gRPC clients as statuses they can read. Inside the timeout layer it would never
        // see a 408 at all.
        .layer(middleware::from_fn(router::grpc_error_middleware))
        .layer(TraceLayer::new_for_http())
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            Duration::from_secs(API_TIMEOUT_SECS),
        ))
        .layer(middleware::from_fn(security_headers_middleware))
        .layer(cors_layer)
        // Inside CORS, which answers preflights itself and adds its headers to a refusal.
        .layer(origin_guard::OriginGuardLayer::new(configured_origins))
        .option_layer(compression_layer)
        .service(service)
}

/// The `OpenAPI` spec, built straight from the route table. Needs no `AppState`, no hardware and
/// no listening socket, because aide collects its metadata when a route is declared and never
/// touches the state value. This is what `coolercontrold openapi` prints and what the freshness
/// test compares `openapi/openapi.json` against.
pub fn openapi_spec() -> OpenApi {
    let mut open_api = OpenApi::default();
    let _ = router::documented_routes().finish_api_with(&mut open_api, api_docs);
    json::finish_spec(&mut open_api);
    open_api
}

#[allow(clippy::default_trait_access, clippy::too_many_lines)]
fn api_docs(api: TransformOpenApi) -> TransformOpenApi {
    api.title("CoolerControl Daemon API")
        .summary("CoolerControl Rest Endpoints")
        .description(
            "The REST API of the CoolerControl daemon.\n\n\
            The daemon also has a command line. `coolercontrold --help` lists its commands and \
            options, among them backups, a configuration check and hardware detection.\n\n\
            AI agents setting up or tuning a user's cooling: run `coolercontrold agent-guide` \
            and follow it before calling this API. The guide is in beta.",
        )
        .contact(Contact {
            name: Some("CoolerControl".to_string()),
            url: Some("https://coolercontrol.org".to_string()),
            ..Contact::default()
        })
        .license(License {
            name: "GPL3+".to_string(),
            identifier: Some("GPL3+".to_string()),
            ..License::default()
        })
        .version(VERSION)
        .security_scheme(
            "CookieAuth",
            SecurityScheme::ApiKey {
                location: ApiKeyLocation::Cookie,
                name: SESSION_COOKIE_NAME.to_string(),
                description: Some(
                    "The private session cookie used for authentication.".to_string(),
                ),
                extensions: Default::default(),
            },
        )
        .security_scheme(
            "BasicAuth",
            SecurityScheme::Http {
                scheme: "basic".to_string(),
                bearer_format: None,
                description: Some(
                    "HTTP Basic authentication, mostly used to generate a secure authentication cookie."
                        .to_string(),
                ),
                extensions: Default::default(),
            },
        )
        .security_scheme(
            "BearerAuth",
            SecurityScheme::Http {
                scheme: "bearer".to_string(),
                bearer_format: Some("cc_<uuid>".to_string()),
                description: Some(
                    "Bearer token authentication for external services.".to_string(),
                ),
                extensions: Default::default(),
            },
        )
        .tag(Tag {
            name: "base".to_string(),
            description: Some("Foundational endpoints for this API".to_string()),
            ..Tag::default()
        })
        .tag(Tag {
            name: "auth".to_string(),
            description: Some("Authentication".to_string()),
            ..Tag::default()
        })
        .tag(Tag {
            name: "device".to_string(),
            description: Some("Device Interaction".to_string()),
            ..Tag::default()
        })
        .tag(Tag {
            name: "status".to_string(),
            description: Some("Device Status".to_string()),
            ..Tag::default()
        })
        .tag(Tag {
            name: "stats".to_string(),
            description: Some("Running Channel Stats".to_string()),
            ..Tag::default()
        })
        .tag(Tag {
            name: "profile".to_string(),
            description: Some("Profiles".to_string()),
            ..Tag::default()
        })
        .tag(Tag {
            name: "function".to_string(),
            description: Some("Functions".to_string()),
            ..Tag::default()
        })
        .tag(Tag {
            name: "custom-sensor".to_string(),
            description: Some("Custom Sensors".to_string()),
            ..Tag::default()
        })
        .tag(Tag {
            name: "mode".to_string(),
            description: Some("Modes".to_string()),
            ..Tag::default()
        })
        .tag(Tag {
            name: "setting".to_string(),
            description: Some("Settings".to_string()),
            ..Tag::default()
        })
        .tag(Tag {
            name: "alert".to_string(),
            description: Some("Alerts".to_string()),
            ..Tag::default()
        })
        .tag(Tag {
            name: "calibration".to_string(),
            description: Some("Channel Calibration".to_string()),
            ..Tag::default()
        })
        .tag(Tag {
            name: "detect".to_string(),
            description: Some("Hardware Detection".to_string()),
            ..Tag::default()
        })
        .tag(Tag {
            name: "sse".to_string(),
            description: Some("Server Side Events".to_string()),
            ..Tag::default()
        })
        .tag(Tag {
            name: "plugins".to_string(),
            description: Some("Plugins".to_string()),
            ..Tag::default()
        })
        .tag(Tag {
            name: "stress-test".to_string(),
            description: Some("Stress Testing".to_string()),
            ..Tag::default()
        })
        .tag(Tag {
            name: "metrics".to_string(),
            description: Some("Prometheus Metrics".to_string()),
            ..Tag::default()
        })
        .tag(Tag {
            name: "backup".to_string(),
            description: Some("Configuration Backups".to_string()),
            ..Tag::default()
        })
}

async fn create_app_state<'s>(
    all_devices: AllDevices,
    repos: Repos,
    engine: &Rc<Engine>,
    config: Rc<Config>,
    custom_sensors_repo: &Rc<CustomSensorsRepo>,
    modes_controller: &Rc<ModeController>,
    alert_controller: &Rc<AlertController>,
    device_health_controller: &Rc<DeviceHealthController>,
    hardware_support: Rc<crate::diagnostics::support::HardwareSupportController>,
    overrides_controller: Rc<OverridesController>,
    plugin_controller: Rc<PluginController>,
    log_buf_handle: LogBufHandle,
    status_handle: StatusHandle,
    notification_handle: crate::events::notifier::NotificationHandle,
    system_event_handle: crate::events::system_event::SystemEventHandle,
    power_profiles: crate::listeners::power_profile::PowerProfiles,
    frame_policy: FramePolicy,
    cancel_token: &CancellationToken,
    main_scope: &'s Scope<'s, 's, Result<()>>,
) -> AppState {
    let health = HealthHandle::new(
        repos.clone(),
        config.health(),
        cancel_token.clone(),
        main_scope,
    );
    let detect_handle = DetectHandle::new(
        paths::detect_override_file().to_path_buf(),
        cancel_token.clone(),
        main_scope,
    );
    let hardware_report_handle =
        HardwareReportHandle::new(hardware_support, cancel_token.clone(), main_scope);
    let backup_handle = BackupHandle::new(
        paths::config_dir().to_path_buf(),
        paths::backups_dir().to_path_buf(),
        cancel_token.clone(),
        main_scope,
    );
    let auth_handle = AuthHandle::new(cancel_token.clone());
    let token_handle = TokenHandle::new(cancel_token.clone()).await;
    let amd_gpu_overdrive_handle =
        crate::events::amd_gpu_overdrive::AmdGpuOverdriveHandle::new(cancel_token.clone());
    let actors = spawn_actor_handles(
        all_devices,
        repos,
        engine,
        config,
        custom_sensors_repo,
        modes_controller,
        alert_controller,
        device_health_controller,
        overrides_controller,
        plugin_controller,
        &amd_gpu_overdrive_handle,
        &notification_handle,
        cancel_token,
        main_scope,
    );
    let stress_test_handle = StressTestHandle::new(cancel_token.clone()).await;
    AppState {
        health,
        detect_handle,
        hardware_report_handle,
        backup_handle,
        auth_handle,
        token_handle,
        device_handle: actors.device,
        status_handle,
        stats_handle: actors.stats,
        profile_handle: actors.profile,
        function_handle: actors.function,
        custom_sensor_handle: actors.custom_sensor,
        mode_handle: actors.mode,
        setting_handle: actors.setting,
        alert_handle: actors.alert,
        device_health_handle: actors.device_health,
        calibration_handle: actors.calibration,
        plugin_handle: actors.plugin,
        stress_test_handle,
        log_buf_handle,
        notification_handle,
        system_event_handle,
        amd_gpu_overdrive_handle,
        power_profiles,
        frame_policy,
    }
}

/// The handles of the actors over the devices, engine and controllers.
struct ActorHandles {
    device: DeviceHandle,
    stats: StatsHandle,
    profile: ProfileHandle,
    function: FunctionHandle,
    custom_sensor: CustomSensorHandle,
    mode: ModeHandle,
    setting: SettingHandle,
    alert: AlertHandle,
    device_health: DeviceHealthHandle,
    calibration: CalibrationHandle,
    plugin: PluginHandle,
}

/// Spawns the actors over the devices, engine and controllers in `main_scope`.
fn spawn_actor_handles<'s>(
    all_devices: AllDevices,
    repos: Repos,
    engine: &Rc<Engine>,
    config: Rc<Config>,
    custom_sensors_repo: &Rc<CustomSensorsRepo>,
    modes_controller: &Rc<ModeController>,
    alert_controller: &Rc<AlertController>,
    device_health_controller: &Rc<DeviceHealthController>,
    overrides_controller: Rc<OverridesController>,
    plugin_controller: Rc<PluginController>,
    amd_gpu_overdrive_handle: &crate::events::amd_gpu_overdrive::AmdGpuOverdriveHandle,
    notification_handle: &crate::events::notifier::NotificationHandle,
    cancel_token: &CancellationToken,
    main_scope: &'s Scope<'s, 's, Result<()>>,
) -> ActorHandles {
    let device_handle = DeviceHandle::new(
        all_devices.clone(),
        engine.clone(),
        modes_controller.clone(),
        config.clone(),
        overrides_controller.clone(),
        amd_gpu_overdrive_handle.clone(),
        notification_handle.clone(),
        cancel_token.clone(),
        main_scope,
    );
    let profile_handle = ProfileHandle::new(
        all_devices.clone(),
        engine.clone(),
        config.clone(),
        modes_controller.clone(),
        cancel_token.clone(),
        main_scope,
    );
    let function_handle = FunctionHandle::new(
        engine.clone(),
        config.clone(),
        cancel_token.clone(),
        main_scope,
    );
    let custom_sensor_handle = CustomSensorHandle::new(
        custom_sensors_repo.clone(),
        engine.clone(),
        config.clone(),
        overrides_controller.clone(),
        alert_controller.clone(),
        modes_controller.clone(),
        cancel_token.clone(),
        main_scope,
    );
    ActorHandles {
        device: device_handle,
        profile: profile_handle,
        function: function_handle,
        custom_sensor: custom_sensor_handle,
        mode: ModeHandle::new(modes_controller.clone(), cancel_token.clone(), main_scope),
        stats: StatsHandle::new(all_devices.clone(), repos, cancel_token.clone(), main_scope),
        setting: SettingHandle::new(
            all_devices,
            config,
            overrides_controller,
            cancel_token.clone(),
            main_scope,
        ),
        alert: AlertHandle::new(alert_controller.clone(), cancel_token.clone(), main_scope),
        device_health: DeviceHealthHandle::new(
            device_health_controller.clone(),
            cancel_token.clone(),
            main_scope,
        ),
        calibration: CalibrationHandle::new(engine.clone(), cancel_token.clone(), main_scope),
        plugin: PluginHandle::new(plugin_controller, cancel_token.clone(), main_scope),
    }
}

/// The real app state over no devices and the default config, for tests of the real routes.
/// Its actors run in `main_scope` until `cancel_token` is cancelled.
#[cfg(all(test, feature = "gated-tests"))]
async fn empty_app_state<'s>(
    cancel_token: &CancellationToken,
    main_scope: &'s Scope<'s, 's, Result<()>>,
) -> AppState {
    use crate::calibration::{CalibrationStore, FanStateMap};
    crate::sidecar::ensure_test_handle();
    let config = Rc::new(Config::init_default_config().unwrap());
    let all_devices: AllDevices = Rc::new(std::collections::HashMap::new());
    let repos: Repos = Rc::default();
    let overrides = Rc::new(OverridesController::empty());
    let engine = Rc::new(Engine::new(
        Rc::clone(&all_devices),
        &repos,
        Rc::clone(&config),
        Rc::new(CalibrationStore::empty()),
        Rc::new(FanStateMap::new()),
        Rc::clone(&overrides),
    ));
    let power_profiles = crate::listeners::power_profile::PowerProfiles::default();
    // Callers hold the `modes_file` lock; a prior modes test may leave the file unparseable.
    if let Err(err) = std::fs::remove_file(paths::mode_config_file()) {
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound, "{err}");
    }
    let modes = ModeController::init(
        Rc::clone(&config),
        Rc::clone(&all_devices),
        Rc::clone(&engine),
        power_profiles.clone(),
    );
    let modes = Rc::new(modes.await.unwrap());
    let alerts = AlertController::init(
        Rc::clone(&all_devices),
        Rc::clone(&overrides),
        engine.diagnosis_registry(),
        config.health(),
        config.auto_backups(),
    );
    let alerts = Rc::new(alerts.await.unwrap());
    let device_health = Rc::new(DeviceHealthController::new(
        Rc::clone(&all_devices),
        Rc::clone(&config),
        Rc::clone(&repos),
        Rc::clone(&overrides),
    ));
    let custom_sensors =
        CustomSensorsRepo::new(Rc::clone(&config), Vec::new(), Rc::clone(&overrides));
    let hardware_support =
        crate::diagnostics::support::HardwareSupportController::init(None, false);
    let status_handle =
        StatusHandle::new(Rc::clone(&all_devices), cancel_token.clone(), main_scope);
    create_app_state(
        all_devices,
        repos,
        &engine,
        config,
        &Rc::new(custom_sensors.unwrap()),
        &modes,
        &alerts,
        &device_health,
        Rc::new(hardware_support.await),
        overrides,
        Rc::new(PluginController::new_disabled()),
        LogBufHandle::new(cancel_token.clone()),
        status_handle,
        crate::events::notifier::NotificationHandle::new(cancel_token.clone()),
        crate::events::system_event::SystemEventHandle::new(cancel_token.clone()),
        power_profiles,
        FramePolicy::default(),
        cancel_token,
        main_scope,
    )
    .await
}

type ApiCompressionLayer = CompressionLayer<And<DefaultPredicate, NotStaticAsset>>;

/// Response compression for everything except the embedded web app. See `base::StaticAsset`.
fn api_compression_layer() -> ApiCompressionLayer {
    CompressionLayer::new().compress_when(DefaultPredicate::new().and(NotStaticAsset))
}

#[derive(Debug, Clone, Copy)]
struct NotStaticAsset;

impl Predicate for NotStaticAsset {
    fn should_compress<B>(&self, response: &Response<B>) -> bool
    where
        B: axum::body::HttpBody,
    {
        response.extensions().get::<base::StaticAsset>().is_none()
    }
}

fn cors_layer(
    ipv4: Option<SocketAddrV4>,
    ipv6: Option<SocketAddrV6>,
    exact_origins: origin_guard::ConfiguredOrigins,
) -> cors::CorsLayer {
    // Allowed hosts for localhost and bound IPs (matched against parsed origin host)
    let mut allowed_hosts = vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "[::1]".to_string(),
    ];
    // Only on the daemon's own port: another port of this host is another web app, and the
    // session cookie, which is not port-scoped, would let it act as the logged-in user.
    let mut listener_ports = Vec::with_capacity(2);
    if let Some(addr) = ipv4 {
        allowed_hosts.push(addr.ip().to_string());
        listener_ports.push(addr.port());
    }
    if let Some(addr) = ipv6 {
        allowed_hosts.push(format!("[{}]", addr.ip()));
        listener_ports.push(addr.port());
    }
    assert!(listener_ports.len() <= 2);

    cors::CorsLayer::new()
        .allow_credentials(true)
        .allow_headers(cors::AllowHeaders::mirror_request())
        .allow_methods(cors::AllowMethods::mirror_request())
        .allow_origin(cors::AllowOrigin::predicate(
            move |origin: &HeaderValue, _req: &Parts| {
                origin.to_str().is_ok_and(|s| {
                    is_origin_allowed(s, &allowed_hosts, &listener_ports, &exact_origins)
                })
            },
        ))
        .max_age(Duration::from_secs(60) * 5)
}

/// Checks if an origin is an exact origin, or an allowed host on one of the daemon's ports.
fn is_origin_allowed(
    origin: &str,
    allowed_hosts: &[String],
    listener_ports: &[u16],
    exact_origins: &[String],
) -> bool {
    // Check exact custom origins first (e.g., "https://coolercontrol.example.com")
    if exact_origins.iter().any(|o| origin == o) {
        return true;
    }
    let Some((host, port)) = origin_host_and_port(origin) else {
        return false;
    };
    if listener_ports.contains(&port).not() {
        return false;
    }
    allowed_hosts.iter().any(|h| h == host)
}

/// Splits an `Origin` (`scheme://host[:port]`) into its host and its port, the scheme's
/// default when none is written. `None` for anything else, including a path.
fn origin_host_and_port(origin: &str) -> Option<(&str, u16)> {
    let (scheme, after_scheme) = origin.split_once("://")?;
    let default_port = match scheme {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    // An IPv6 host keeps its brackets.
    let host_len = if after_scheme.starts_with('[') {
        after_scheme.find(']')? + 1
    } else {
        after_scheme.find(':').unwrap_or(after_scheme.len())
    };
    let (host, rest) = after_scheme.split_at(host_len);
    if host.is_empty() {
        return None;
    }
    if host.contains(['/', '?', '#', '@']) {
        return None;
    }
    debug_assert!(after_scheme.starts_with(host));
    if rest.is_empty() {
        return Some((host, default_port));
    }
    let port = rest.strip_prefix(':')?;
    if port.is_empty() {
        return None;
    }
    // `parse` alone would also take a leading '+'.
    if port.bytes().all(|b| b.is_ascii_digit()).not() {
        return None;
    }
    let port = port.parse().ok()?;
    debug_assert!(host.is_empty().not());
    Some((host, port))
}

/// TLS Configuration
async fn tls_config(settings: &CoolerControlSettings) -> Option<RustlsConfig> {
    let tls_enabled = env::var(ENV_TLS)
        .ok()
        .and_then(|env_tls| {
            env_tls
                .parse::<u8>()
                .ok()
                .map(|bb| bb != 0)
                .or_else(|| Some(env_tls.trim().to_lowercase() != "off"))
        })
        .unwrap_or(settings.tls_enabled);
    if tls_enabled.not() {
        return None;
    }
    let cert_path = get_tls_path(ENV_CERT_PATH, settings.tls_cert_path.as_ref());
    let key_path = get_tls_path(ENV_KEY_PATH, settings.tls_key_path.as_ref());
    let (cert_path, key_path) = tls::ensure_certificates(cert_path, key_path)
        .await
        .inspect_err(|err| {
            warn!("Failed to ensure TLS certificates: {err}");
        })
        .ok()?;
    // Announce the fingerprint a remote daemon will pin. On a headless server this log
    // line is the only way a user can check a pin against the certificate actually served.
    if let Some(fingerprint) = tls::certificate_fingerprint(&cert_path).await {
        info!("TLS certificate fingerprint (SHA-256): {fingerprint}");
        tls::set_served_fingerprint(fingerprint);
    }
    // `RustlsConfig::from_pem_file` reads the cert/key via `tokio::fs` and parses via
    // `spawn_blocking`. This runs during main-thread API init, so load it on the sidecar, which
    // serves the API it configures.
    match crate::sidecar::handle()
        .run(move || RustlsConfig::from_pem_file(cert_path, key_path))
        .await
    {
        Ok(Ok(tls_config)) => Some(tls_config),
        Ok(Err(err)) => {
            warn!("Failed to load TLS certificates: {err}");
            None
        }
        Err(err) => {
            warn!("Sidecar dispatch for TLS load failed: {err}");
            None
        }
    }
}

fn get_tls_path(env_var: &str, settings_opt: Option<&String>) -> Option<String> {
    let mut tls_path = env::var(env_var)
        .ok()
        .map(|c| c.trim().to_string())
        .filter(|c_path| c_path.is_empty().not());
    if tls_path.is_none() {
        // settings path is already sanitized
        tls_path = settings_opt.cloned();
    }
    tls_path
}

fn handle_error(err: anyhow::Error) -> CCError {
    err.into()
}

/// The longest name, in characters as JSON Schema's `maxLength` and the UI count them, so
/// names in any script get the same room.
pub const MAX_NAME_CHARS: usize = 50;

/// The characters [`is_forbidden_name_char`] refuses, as a regex class body.
macro_rules! forbidden_name_chars {
    () => {
        r"\x00-\x1f\x7f-\x9f\u2028-\u202e\u2066-\u2069"
    };
}

/// Unicode's `White_Space`, which `str::trim` strips, as a regex class body. Spelled out
/// because each regex engine's `\s` differs.
macro_rules! white_space_chars {
    () => {
        r"\t-\r \x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000"
    };
}

/// The spec's `pattern` for a name: no character [`is_forbidden_name_char`] refuses. Written in
/// the syntax ECMA-262, Python and the `regex` crate share, so every client reads it alike.
pub const NAME_PATTERN: &str = concat!("^[^", forbidden_name_chars!(), "]*$");

/// The spec's `pattern` for a value the daemon refuses when blank after `str::trim`: one
/// character that is not `White_Space`.
pub const NOT_BLANK_PATTERN: &str = concat!("[^", white_space_chars!(), "]");

/// [`NAME_PATTERN`] for a name the daemon trims first, length included, since `maxLength`
/// would count the untrimmed text: any whitespace at either end around 1 to
/// [`MAX_NAME_CHARS`] characters that start and end non-blank. Whitespace is Unicode's
/// `White_Space`. The `{0,48}` is [`MAX_NAME_CHARS`] less the two ends.
pub const TRIMMED_NAME_PATTERN: &str = concat!(
    "^[",
    white_space_chars!(),
    "]*[^",
    white_space_chars!(),
    forbidden_name_chars!(),
    "]([^",
    forbidden_name_chars!(),
    "]{0,48}[^",
    white_space_chars!(),
    forbidden_name_chars!(),
    "])?[",
    white_space_chars!(),
    "]*$"
);
const _: () = assert!(MAX_NAME_CHARS == 48 + 2);

/// Validates a user-supplied name. Names are logged, persisted, and
/// displayed by multiple clients, so every character that enables log,
/// terminal, or display injection is rejected outright rather than
/// escaped downstream.
pub fn validate_name_string(name: &str) -> Result<(), CCError> {
    if name.is_empty() {
        return Err(CCError::UserError {
            msg: "name cannot be empty".to_string(),
        });
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(CCError::UserError {
            msg: format!("name cannot be longer than {MAX_NAME_CHARS} characters"),
        });
    }
    if let Some(c) = name.chars().find(|c| is_forbidden_name_char(*c)) {
        return Err(CCError::UserError {
            msg: format!("name cannot contain the control or formatting character {c:?}"),
        });
    }
    Ok(())
}

/// Control characters (C0, DEL, C1) enable log and terminal injection.
/// The Unicode line and paragraph separators break line-oriented and JS
/// string contexts. The bidirectional control characters enable visual
/// spoofing of displayed and logged names.
pub fn is_forbidden_name_char(c: char) -> bool {
    if c.is_control() {
        return true;
    }
    if c == '\u{2028}' || c == '\u{2029}' {
        return true;
    }
    ('\u{202A}'..='\u{202E}').contains(&c) || ('\u{2066}'..='\u{2069}').contains(&c)
}

/// Probes whether `address` can be bound, the same way the server binds it. The bind is
/// synchronous: it runs on the main thread during API init, before the server moves to the
/// sidecar.
/// The actual server listener is bound on the sidecar (see `create_api_server`).
fn can_bind_tcp(address: impl Into<SocketAddr>) -> bool {
    connection::listener(address.into()).is_ok()
}

fn is_free_tcp_ipv4(address: Option<&str>, port: Port) -> Result<SocketAddrV4> {
    if let Some(addr) = address {
        match addr.parse::<Ipv4Addr>() {
            Ok(ipv4_addr) => {
                let ipv4 = SocketAddrV4::new(ipv4_addr, port);
                if can_bind_tcp(ipv4) {
                    Ok(ipv4)
                } else {
                    Err(anyhow!(
                        "Could not bind to IPv4 address {addr} on port {port}"
                    ))
                }
            }
            Err(err) => Err(anyhow!(err.to_string())),
        }
    } else {
        // try standard loopback address
        let ipv4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
        if can_bind_tcp(ipv4) {
            Ok(ipv4)
        } else {
            Err(anyhow!(
                "Could not bind to standard IPv4 loopback address on port {port}"
            ))
        }
    }
}

fn is_free_tcp_ipv6(address: Option<&str>, port: Port) -> Result<SocketAddrV6> {
    if let Some(addr) = address {
        match addr.parse::<Ipv6Addr>() {
            Ok(ipv6_addr) => {
                let ipv6 = SocketAddrV6::new(ipv6_addr, port, 0, 0);
                if can_bind_tcp(ipv6) {
                    Ok(ipv6)
                } else {
                    Err(anyhow!(
                        "Could not bind to IPv6 address {addr} on port {port}"
                    ))
                }
            }
            Err(err) => Err(anyhow!(err.to_string())),
        }
    } else {
        // try standard loopback address
        let ipv6 = SocketAddrV6::new(Ipv6Addr::LOCALHOST, port, 0, 0);
        if can_bind_tcp(ipv6) {
            Ok(ipv6)
        } else {
            Err(anyhow!(
                "Could not bind to standard IPv6 loopback address on port {port}"
            ))
        }
    }
}

/// How an address family was configured. An empty value is a deliberate opt-out, not a failure.
#[derive(Debug, PartialEq, Eq)]
enum AddressSetting<'a> {
    /// Nothing configured. Falls back to the loopback address.
    Unset,
    /// Empty value. This address family is turned off.
    Disabled,
    Set(&'a str),
}

fn address_setting(configured: Option<&str>) -> AddressSetting<'_> {
    match configured {
        None => AddressSetting::Unset,
        Some(address) if address.trim().is_empty() => AddressSetting::Disabled,
        Some(address) => AddressSetting::Set(address),
    }
}

/// What to log about a resolution outcome, if anything. A disabled family is normal
/// operation and only informational: warning about it looks like a malfunction.
fn bind_outcome_log<A>(outcome: &Result<Option<A>>, family: &str) -> Option<(Level, String)> {
    match outcome {
        Ok(Some(_)) => None,
        Ok(None) => Some((Level::Info, format!("{family} address disabled"))),
        Err(err) => Some((Level::Warn, format!("{family} bind error: {err}"))),
    }
}

/// Logs how an address family resolved and reduces it to the address to bind, if any.
fn log_bind_outcome<A>(outcome: Result<Option<A>>, family: &str) -> Option<A> {
    if let Some((level, message)) = bind_outcome_log(&outcome, family) {
        log::log!(level, "{message}");
    }
    outcome.ok().flatten()
}

/// Stable log text: users grep these lines. gRPC shares the REST listener, so there is
/// one socket to bind and one failure to report; neither family failing stops the daemon,
/// whose fan control needs no socket at all.
const API_SERVER_NAME: &str = "REST API";
const API_SERVER_CONSEQUENCE: &str = "No API, UI, or gRPC connection available.";

/// What to log when the server ends up with nothing to listen on. Both families switched
/// off is a deliberate opt-out; anything else means we tried to bind and could not.
fn unavailable_log<A4, A6>(
    ipv4: &Result<Option<A4>>,
    ipv6: &Result<Option<A6>>,
) -> Option<(Level, String)> {
    if matches!(ipv4, Ok(Some(_))) || matches!(ipv6, Ok(Some(_))) {
        return None;
    }
    if matches!(ipv4, Ok(None)) && matches!(ipv6, Ok(None)) {
        return Some((
            Level::Info,
            format!("{API_SERVER_NAME} disabled. {API_SERVER_CONSEQUENCE}"),
        ));
    }
    Some((
        Level::Error,
        format!("Could not bind {API_SERVER_NAME} to any address. {API_SERVER_CONSEQUENCE}"),
    ))
}

/// Resolves and logs both address families for one server. An empty result is not fatal:
/// the caller starts whatever did resolve, so a port conflict on one server cannot take
/// down the other, and the daemon keeps controlling fans either way.
fn resolve_server_addresses(
    config: &Rc<Config>,
    port: Port,
) -> (Option<SocketAddrV4>, Option<SocketAddrV6>) {
    let ipv4_outcome = determine_ipv4_address(config, port);
    let ipv6_outcome = determine_ipv6_address(config, port);
    let unavailable = unavailable_log(&ipv4_outcome, &ipv6_outcome);
    let ipv4 = log_bind_outcome(ipv4_outcome, "IPv4");
    let ipv6 = log_bind_outcome(ipv6_outcome, "IPv6");
    if let Some((level, message)) = unavailable {
        log::log!(level, "{message}");
    }
    (ipv4, ipv6)
}

/// `Ok(None)` means the address family is disabled by configuration.
fn determine_ipv4_address(config: &Rc<Config>, port: Port) -> Result<Option<SocketAddrV4>> {
    let configured = match env::var(ENV_HOST_IP4) {
        Ok(env_ipv4) => Some(env_ipv4),
        Err(_) => config.get_settings()?.ipv4_address,
    };
    match address_setting(configured.as_deref()) {
        AddressSetting::Disabled => Ok(None),
        AddressSetting::Set(address) => is_free_tcp_ipv4(Some(address), port).map(Some),
        AddressSetting::Unset => is_free_tcp_ipv4(None, port).map(Some),
    }
}

/// `Ok(None)` means the address family is disabled by configuration.
fn determine_ipv6_address(config: &Rc<Config>, port: Port) -> Result<Option<SocketAddrV6>> {
    let configured = match env::var(ENV_HOST_IP6) {
        Ok(env_ipv6) => Some(env_ipv6),
        Err(_) => config.get_settings()?.ipv6_address,
    };
    match address_setting(configured.as_deref()) {
        AddressSetting::Disabled => Ok(None),
        AddressSetting::Set(address) => is_free_tcp_ipv6(Some(address), port).map(Some),
        AddressSetting::Unset => is_free_tcp_ipv6(None, port).map(Some),
    }
}

/// How we want errors responses to be serialized
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
struct ErrorResponse {
    error: String,
}

#[derive(Debug, Serialize, Deserialize, Error, Clone, JsonSchema)]
pub enum CCError {
    #[error("Internal Error: {msg}")]
    InternalError { msg: String },

    /// A device, its driver, or a helper process such as liquidctl or a plugin refused or
    /// failed. The request and the daemon were fine. The message is the downstream error.
    #[error("{msg}")]
    ExternalError { msg: String },

    #[error("Resource not found: {msg}")]
    NotFound { msg: String },

    #[error("Conflict: {msg}")]
    Conflict { msg: String },

    #[error("{msg}")]
    UserError { msg: String },

    // #[error("Json serialization error: {}", .0.body_text())]
    // JsonRejection(JsonRejection),
    #[error("{msg}")]
    InvalidCredentials { msg: String },

    #[error("{msg}")]
    InsufficientScope { msg: String },

    #[error("{msg}")]
    TooManyAttempts { msg: String },

    /// A config file is invalid, so what depends on it is off until it is repaired.
    #[error("{msg}")]
    ConfigFileInvalid { msg: String },

    /// A config file changed on disk since the daemon read it, so a save would
    /// overwrite that change. A restart loads it.
    #[error("{msg}")]
    ConfigFileChanged { msg: String },
}

impl IntoResponse for CCError {
    fn into_response(self) -> Response {
        let (status, error) = match self {
            CCError::InternalError { .. } => {
                // We use the Display trait to format our errors
                let err_msg = self.to_string();
                debug!("{err_msg}");
                (StatusCode::INTERNAL_SERVER_ERROR, err_msg)
            }
            CCError::ExternalError { .. } => {
                // Where it failed logs it already, at the level it deserves.
                let err_msg = self.to_string();
                debug!("{err_msg}");
                (StatusCode::BAD_GATEWAY, err_msg)
            }
            CCError::NotFound { .. } => {
                let err_msg = self.to_string();
                debug!("{err_msg}");
                (StatusCode::NOT_FOUND, err_msg)
            }
            CCError::Conflict { .. } => {
                let err_msg = self.to_string();
                debug!("{err_msg}");
                (StatusCode::CONFLICT, err_msg)
            }
            CCError::UserError { .. } => {
                let err_msg = self.to_string();
                debug!("{err_msg}");
                (StatusCode::BAD_REQUEST, err_msg)
            }
            CCError::InvalidCredentials { .. } => {
                let err_msg = self.to_string();
                // we don't want to confuse the user with these errors, which can happen regularly:
                debug!("{err_msg}");
                (StatusCode::UNAUTHORIZED, err_msg)
            }
            CCError::InsufficientScope { .. } => {
                let err_msg = self.to_string();
                debug!("{err_msg}");
                (StatusCode::FORBIDDEN, err_msg)
            }
            CCError::TooManyAttempts { .. } => {
                let err_msg = self.to_string();
                debug!("{err_msg}");
                (StatusCode::TOO_MANY_REQUESTS, err_msg)
            }
            CCError::ConfigFileInvalid { .. } => {
                let err_msg = self.to_string();
                debug!("{err_msg}");
                (StatusCode::SERVICE_UNAVAILABLE, err_msg)
            }
            // Its own status, as 409 already means other conflicts, so a client can
            // tell the user to restart.
            CCError::ConfigFileChanged { .. } => {
                let err_msg = self.to_string();
                debug!("{err_msg}");
                (StatusCode::PRECONDITION_FAILED, err_msg)
            }
        };

        (status, Json(ErrorResponse { error })).into_response()
    }
}

impl From<std::io::Error> for CCError {
    fn from(err: std::io::Error) -> Self {
        CCError::InternalError {
            msg: err.to_string(),
        }
    }
}

impl CCError {
    /// Marks `err` as downstream, so it answers 502. An error that already says what it is,
    /// such as a refusal of the request, keeps its own status. The cause chain stays, for the
    /// code that inspects it.
    pub fn external(err: anyhow::Error) -> anyhow::Error {
        if err.downcast_ref::<CCError>().is_some() {
            return err;
        }
        let msg = err.to_string();
        err.context(CCError::ExternalError { msg })
    }
}

impl From<anyhow::Error> for CCError {
    fn from(err: anyhow::Error) -> Self {
        if let Some(underlying_error) = err.downcast_ref::<CCError>() {
            underlying_error.clone()
        } else {
            CCError::InternalError {
                msg: err.to_string(),
            }
        }
    }
}

impl From<JsonRejection> for CCError {
    fn from(jr: JsonRejection) -> Self {
        CCError::UserError {
            msg: jr.body_text(),
        }
    }
}

impl From<MultipartError> for CCError {
    fn from(err: MultipartError) -> Self {
        CCError::UserError {
            msg: format!("Invalid multipart form data: {err}"),
        }
    }
}

/// Fills in `OpenApi` info for our Error type.
impl OperationOutput for CCError {
    type Inner = ();

    fn operation_response(
        _ctx: &mut aide::generate::GenContext,
        _operation: &mut aide::openapi::Operation,
    ) -> Option<aide::openapi::Response> {
        Some(aide::openapi::Response::default())
    }

    fn inferred_responses(
        ctx: &mut aide::generate::GenContext,
        operation: &mut aide::openapi::Operation,
    ) -> Vec<(Option<u16>, aide::openapi::Response)> {
        if let Some(res) = Self::operation_response(ctx, operation) {
            vec![
                (
                    Some(400),
                    aide::openapi::Response {
                        description: "Bad Request. The request is invalid".to_owned(),
                        ..res.clone()
                    },
                ),
                (
                    Some(401),
                    aide::openapi::Response {
                        description: "Unauthorized. Invalid credentials were provided.".to_owned(),
                        ..res.clone()
                    },
                ),
                (
                    Some(403),
                    aide::openapi::Response {
                        description: "Forbidden. Insufficient permissions.".to_owned(),
                        ..res.clone()
                    },
                ),
                (
                    Some(404),
                    aide::openapi::Response {
                        description: "Whatever you're looking for, it's not here.".to_owned(),
                        ..res.clone()
                    },
                ),
                (
                    Some(500),
                    aide::openapi::Response {
                        description: "An internal error has occurred.".to_owned(),
                        ..res.clone()
                    },
                ),
                (
                    Some(429),
                    aide::openapi::Response {
                        description: "Too Many Requests. Login attempts have been rate limited."
                            .to_owned(),
                        ..res.clone()
                    },
                ),
                (
                    Some(502),
                    aide::openapi::Response {
                        description: "Bad Gateway. The device, its driver, or a helper process \
                                      refused or failed."
                            .to_owned(),
                        ..res
                    },
                ),
            ]
        } else {
            Vec::new()
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub health: HealthHandle,
    pub detect_handle: DetectHandle,
    pub hardware_report_handle: HardwareReportHandle,
    pub backup_handle: BackupHandle,
    pub auth_handle: AuthHandle,
    pub token_handle: TokenHandle,
    pub device_handle: DeviceHandle,
    pub status_handle: StatusHandle,
    pub stats_handle: StatsHandle,
    pub profile_handle: ProfileHandle,
    pub function_handle: FunctionHandle,
    pub custom_sensor_handle: CustomSensorHandle,
    pub mode_handle: ModeHandle,
    pub setting_handle: SettingHandle,
    pub alert_handle: AlertHandle,
    pub device_health_handle: DeviceHealthHandle,
    pub calibration_handle: CalibrationHandle,
    pub plugin_handle: PluginHandle,
    pub stress_test_handle: StressTestHandle,
    pub log_buf_handle: LogBufHandle,
    pub notification_handle: crate::events::notifier::NotificationHandle,
    pub system_event_handle: crate::events::system_event::SystemEventHandle,
    pub amd_gpu_overdrive_handle: crate::events::amd_gpu_overdrive::AmdGpuOverdriveHandle,
    pub power_profiles: crate::listeners::power_profile::PowerProfiles,
    /// Fixed at startup, for the routes that serve HTML.
    pub frame_policy: FramePolicy,
}

/// Lets the unauthenticated handshake take just this handle, not a clone of every handle.
impl FromRef<AppState> for HealthHandle {
    fn from_ref(state: &AppState) -> Self {
        state.health.clone()
    }
}

/// Lets a handler take just this handle, so a test can drive it without a whole `AppState`.
impl FromRef<AppState> for DeviceHandle {
    fn from_ref(state: &AppState) -> Self {
        state.device_handle.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Extension;
    use std::collections::HashSet;
    use tower::ServiceExt as _;

    /// Goal: a save refused because the file changed on disk answers 412, the status
    /// the UI keys its restart notice on, and a plain conflict stays 409. Method:
    /// convert both errors into responses and compare the status.
    #[test]
    fn config_file_changed_is_precondition_failed() {
        let changed = CCError::ConfigFileChanged {
            msg: "changed".to_string(),
        };
        let conflict = CCError::Conflict {
            msg: "conflict".to_string(),
        };
        assert_eq!(
            changed.into_response().status(),
            StatusCode::PRECONDITION_FAILED
        );
        assert_eq!(conflict.into_response().status(), StatusCode::CONFLICT);
    }

    /// Goal: only debug builds build and keep the `OpenAPI` document. Release builds have no
    /// route that reads it, so there it is dead weight on every listener.
    /// Method: `finish_api` attaches the document as a request extension, so a probe route
    /// run through it reports whether its request carries one.
    #[tokio::test]
    async fn api_doc_is_kept_only_by_debug_builds() {
        const KEPT: StatusCode = StatusCode::OK;
        const SKIPPED: StatusCode = StatusCode::NO_CONTENT;
        let probe = |request: Request| async move {
            if request.extensions().get::<Arc<OpenApi>>().is_some() {
                KEPT
            } else {
                SKIPPED
            }
        };
        let app = finish_api(ApiRouter::new().route("/probe", axum::routing::get(probe)));
        let request = Request::get("/probe")
            .body(axum::body::Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        let expected = if cfg!(debug_assertions) {
            KEPT
        } else {
            SKIPPED
        };
        assert_eq!(response.status(), expected);
    }

    /// Goal: the `/api.json` route and the document stay paired: debug builds serve the
    /// document, release builds have no route. A route without the document answers 500.
    /// Method: the real `api_router` over an empty app state, asked for `/api.json`.
    #[test]
    #[serial_test::serial(modes_file)]
    #[cfg(feature = "gated-tests")]
    fn api_doc_is_served_only_by_debug_builds() {
        crate::rt::test_runtime(async {
            let cancel_token = CancellationToken::new();
            moro_local::async_scope!(|main_scope| -> Result<()> {
                let state = empty_app_state(&cancel_token, main_scope).await;
                let app = api_router(state, Arc::default(), false).await.router;
                let request = Request::get("/api.json").body(axum::body::Body::empty())?;
                let response = app.oneshot(request).await?;
                if cfg!(debug_assertions) {
                    assert_eq!(response.status(), StatusCode::OK);
                    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
                    let served: OpenApi = serde_json::from_slice(&body)?;
                    assert!(served
                        .paths
                        .is_some_and(|paths| paths.paths.is_empty().not()));
                } else {
                    assert_eq!(response.status(), StatusCode::NOT_FOUND);
                }
                // Stops the actors so the scope can finish.
                cancel_token.cancel();
                Ok(())
            })
            .await
            .unwrap();
        });
    }

    /// Far beyond a failed bind, so a server that starts serving fails the test instead of
    /// hanging it.
    #[cfg(feature = "gated-tests")]
    const BIND_FAILURE_DEADLINE: Duration = Duration::from_secs(10);

    /// A plain HTTP server config over `app_state`, with no listener address of its own.
    #[cfg(feature = "gated-tests")]
    fn server_config(app_state: AppState, cancel_token: CancellationToken) -> ApiServerConfig {
        let sessions = CachingSessionStore::new(
            MemorySessionStore::new(1),
            FileSessionStore::new(std::env::temp_dir().join("cc-api-server-test-sessions")),
        );
        let session_key = tower_sessions::cookie::Key::generate();
        ApiServerConfig {
            ipv4: None,
            ipv6: None,
            app_state,
            session_layer: SessionManagerLayer::new(sessions).with_private(session_key),
            compression_layer: None,
            connection_limiter: connection::process_limiter(Arc::default()),
            trusted_proxies: Arc::default(),
            tls_config: None,
            cancel_token,
            cors_origins: Vec::new(),
            allow_unencrypted: false,
            protocol_header: None,
            safe_mode: false,
        }
    }

    /// Goal: a listener that cannot bind ends `create_api_server` with the bind error at
    /// once, which is the error `run_api_server` logs. It must not hang or be swallowed.
    /// Method: hold a loopback port with `connection::listener`, then start the real server
    /// on that same address.
    #[test]
    #[serial_test::serial(modes_file)]
    #[cfg(feature = "gated-tests")]
    fn api_server_returns_the_bind_failure() {
        crate::rt::test_runtime(async {
            let cancel_token = CancellationToken::new();
            moro_local::async_scope!(|main_scope| -> Result<()> {
                let holder = connection::listener(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
                let taken = holder.local_addr()?;
                assert_ne!(taken.port(), 0);
                let state = empty_app_state(&cancel_token, main_scope).await;
                let config = server_config(state, cancel_token.clone());
                let server = create_api_server(taken, config);
                let error = crate::rt::timeout(BIND_FAILURE_DEADLINE, server)
                    .await
                    .expect("a failed bind must not leave the server running")
                    .expect_err("the address is already held");
                let io_error = error
                    .downcast_ref::<std::io::Error>()
                    .expect("the bind failure keeps its io::Error");
                assert_eq!(io_error.kind(), std::io::ErrorKind::AddrInUse, "{error:#}");
                // Stops the actors so the scope can finish.
                cancel_token.cancel();
                Ok(())
            })
            .await
            .unwrap();
        });
    }

    /// Goal: the auth throttles key on the client a trusted proxy forwarded, not on the proxy.
    /// Method: a password route wrapped as `api_router` wraps the real ones, called through a
    /// trusted proxy for two clients. TEST-NET addresses keep the process-wide statics apart,
    /// allotted beside them in `auth_throttle`.
    #[tokio::test]
    async fn auth_throttles_see_the_forwarded_client() {
        use axum::extract::ConnectInfo;
        let proxy = SocketAddr::from(([198, 51, 100, 30], 40000));
        let clients = ["203.0.113.30", "203.0.113.31"];
        let routes = Router::new().route(
            "/login",
            axum::routing::post(|| async { StatusCode::UNAUTHORIZED }).layer(middleware::from_fn(
                auth_throttle::password_throttle_middleware,
            )),
        );
        let trusted = peer::TrustedProxies::from_config(&[proxy.ip().to_string()]);
        let app = with_client_addr(routes, Arc::new(trusted));
        for client in clients {
            let mut request = Request::post("/login")
                .header(
                    axum::http::header::AUTHORIZATION,
                    auth::encode_basic("CCAdmin", "x"),
                )
                .header("x-forwarded-for", client)
                .body(axum::body::Body::empty())
                .unwrap();
            request.extensions_mut().insert(ConnectInfo(proxy));
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
        for client in clients {
            let address: std::net::IpAddr = client.parse().unwrap();
            assert_eq!(auth_throttle::password_failures(address), Some(1));
        }
        assert_eq!(auth_throttle::password_failures(proxy.ip()), None);
    }

    /// A JSON body comfortably above the compression predicate's 32 byte floor.
    fn large_json() -> Json<Vec<u32>> {
        Json((0..256).collect())
    }

    fn compressed_app() -> Router {
        let router = Router::new()
            .route("/json", axum::routing::get(|| async { large_json() }))
            .route(
                "/static",
                axum::routing::get(|| async { (Extension(base::StaticAsset), large_json()) }),
            );
        router.layer(api_compression_layer())
    }

    async fn content_encoding(accept_encoding: Option<&str>, uri: &str) -> Option<String> {
        let mut builder = Request::builder().uri(uri);
        if let Some(value) = accept_encoding {
            builder = builder.header(axum::http::header::ACCEPT_ENCODING, value);
        }
        let response = compressed_app()
            .oneshot(builder.body(axum::body::Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response
            .headers()
            .get(axum::http::header::CONTENT_ENCODING)
            .map(|value| value.to_str().unwrap().to_string())
    }

    /// Goal: a client that accepts gzip receives gzip on the wire. The old stack paired the
    /// compressor with tower-http's client-side decompressor, which undid it on the way out.
    #[tokio::test]
    async fn api_responses_reach_the_client_compressed() {
        assert_eq!(
            content_encoding(Some("gzip"), "/json").await.as_deref(),
            Some("gzip")
        );
    }

    /// Goal: a browser's offer negotiates gzip, never brotli, whose encoder zeroes about
    /// 1 GB to compress a full status history. Method: a Chromium `Accept-Encoding` offer.
    #[tokio::test]
    async fn browser_offers_negotiate_gzip() {
        assert_eq!(
            content_encoding(Some("gzip, deflate, br, zstd"), "/json")
                .await
                .as_deref(),
            Some("gzip")
        );
    }

    /// Goal: a client that offers no encoding gets identity, so compression stays negotiated
    /// rather than imposed.
    #[tokio::test]
    async fn api_responses_stay_identity_without_accept_encoding() {
        assert_eq!(content_encoding(None, "/json").await, None);
    }

    /// Goal: embedded web app files are never compressed per request, since any client can
    /// fetch them without credentials. Method: a response carrying the `StaticAsset` marker.
    #[tokio::test]
    async fn static_assets_are_not_compressed() {
        assert_eq!(content_encoding(Some("gzip, br"), "/static").await, None);
    }

    /// Repo-root spec, relative to this crate. Absent in vendored/source-tarball builds,
    /// which ship only the crate, so the freshness test skips rather than fails there.
    #[cfg(feature = "gated-tests")]
    const SPEC_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../openapi/openapi.json");

    /// Goal: catch a stale checked-in spec, which is a release artifact that is easy to forget
    /// to regenerate. It had already drifted by eight routes before this test existed.
    /// Method: rebuild the spec from the route table and compare it to the file.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn checked_in_openapi_spec_is_current() {
        let Ok(checked_in) = std::fs::read_to_string(SPEC_PATH) else {
            return; // Not a full checkout.
        };
        let generated = serde_json::to_string_pretty(&openapi_spec()).expect("the spec serializes");
        if checked_in.trim_end() == generated {
            return;
        }
        let paths = |spec: &str| -> Vec<String> {
            serde_json::from_str::<serde_json::Value>(spec)
                .ok()
                .and_then(|doc| doc.get("paths").cloned())
                .and_then(|paths| paths.as_object().cloned())
                .map(|paths| paths.keys().cloned().collect())
                .unwrap_or_default()
        };
        let (in_file, in_daemon) = (paths(&checked_in), paths(&generated));
        let only_in_daemon: Vec<_> = in_daemon
            .iter()
            .filter(|p| in_file.contains(p).not())
            .collect();
        let only_in_file: Vec<_> = in_file.iter().filter(|p| !in_daemon.contains(p)).collect();
        panic!(
            "openapi/openapi.json is out of date. Regenerate it with `make openapi`.\n\
             routes missing from the file: {only_in_daemon:?}\n\
             routes no longer served: {only_in_file:?}\n\
             (an empty diff here means only schemas or descriptions changed)"
        );
    }

    /// Goal: `CCError::external` turns a downstream failure into a 502, but leaves an error
    /// that already has a status alone, and keeps the cause chain for code that inspects it.
    /// Method: mark an I/O error and a refusal, then convert both.
    #[test]
    fn external_marks_only_unclassified_errors() {
        let io = std::io::Error::from(std::io::ErrorKind::ReadOnlyFilesystem);
        let marked = CCError::external(anyhow::Error::new(io).context("Unable to set pwm_enable"));
        assert!(marked.chain().any(|cause| cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::ReadOnlyFilesystem)));
        assert!(matches!(
            CCError::from(marked),
            CCError::ExternalError { msg } if msg == "Unable to set pwm_enable"
        ));

        let refusal = CCError::external(
            CCError::UserError {
                msg: "not supported".to_string(),
            }
            .into(),
        );
        assert!(matches!(CCError::from(refusal), CCError::UserError { .. }));
    }

    /// Goal: `OpenAPI` 3.1 allows `bearerFormat` only on the bearer scheme, so a validator
    /// rejected the whole spec over the basic one.
    /// Method: check which schemes carry it.
    #[test]
    fn only_bearer_scheme_has_bearer_format() {
        let spec = serde_json::to_value(openapi_spec()).expect("the spec serializes");
        let schemes = &spec["components"]["securitySchemes"];
        assert!(schemes["BasicAuth"].is_object());
        assert!(schemes["BasicAuth"].get("bearerFormat").is_none());
        assert_eq!(schemes["BearerAuth"]["bearerFormat"], "cc_<uuid>");
    }

    /// Goal: exactly the legacy per-stream SSE routes are marked deprecated, which is how
    /// generated clients know to leave them out.
    /// Method: collect every deprecated operation in the generated spec.
    #[test]
    fn only_legacy_sse_routes_are_deprecated() {
        let spec = serde_json::to_value(openapi_spec()).expect("the spec serializes");
        let paths = spec["paths"].as_object().expect("the spec has paths");
        let mut deprecated = Vec::new();
        for (path, item) in paths {
            let item = item.as_object().expect("a path item is an object");
            for (method, operation) in item {
                if operation["deprecated"] == serde_json::Value::Bool(true) {
                    deprecated.push(format!("{method} {path}"));
                }
            }
        }
        deprecated.sort();
        assert_eq!(
            deprecated,
            [
                "get /sse/alerts",
                "get /sse/logs",
                "get /sse/modes",
                "get /sse/notifications",
                "get /sse/status",
            ]
        );
        assert!(paths["/sse"]["get"].get("deprecated").is_none());
    }

    /// Goal: a client can tell success from refusal by the spec alone. Every operation
    /// documents a 2xx, every secured one the auth layer's 401, and every JSON body the
    /// extractor's 415 and 422, whatever its handler returns.
    /// Method: walk every operation in the generated spec.
    #[test]
    fn every_operation_documents_its_success_and_layer_refusals() {
        let spec = serde_json::to_value(openapi_spec()).expect("the spec serializes");
        let paths = spec["paths"].as_object().expect("the spec has paths");
        let mut missing = Vec::new();
        for (path, item) in paths {
            let item = item.as_object().expect("a path item is an object");
            for (method, operation) in item {
                let responses = operation["responses"].as_object().expect("responses");
                let mut wanted = Vec::new();
                if responses.keys().any(|code| code.starts_with('2')).not() {
                    wanted.push("2xx");
                }
                let secured = operation["security"]
                    .as_array()
                    .is_some_and(|requirements| requirements.is_empty().not());
                if secured {
                    wanted.push("401");
                }
                if operation["requestBody"]["content"]
                    .get("application/json")
                    .is_some()
                {
                    wanted.extend(["415", "422"]);
                }
                for code in wanted {
                    if code == "2xx" || responses.contains_key(code).not() {
                        missing.push(format!("{method} {path}: {code}"));
                    }
                }
            }
        }
        assert!(missing.is_empty(), "undocumented statuses: {missing:#?}");
    }

    /// Goal: every unsigned integer in the spec states its maximum, so a client knows the
    /// value a 422 will refuse. Method: walk every JSON value in the spec for a `format`.
    #[test]
    fn every_unsigned_integer_has_a_maximum() {
        let spec = serde_json::to_value(openapi_spec()).expect("the spec serializes");
        let mut unbounded = Vec::new();
        let mut stack = vec![("".to_string(), &spec)];
        while let Some((at, value)) = stack.pop() {
            match value {
                serde_json::Value::Object(map) => {
                    let format = map.get("format").and_then(serde_json::Value::as_str);
                    if format.is_some_and(|f| f.starts_with("uint"))
                        && map.contains_key("maximum").not()
                    {
                        unbounded.push(at.clone());
                    }
                    stack.extend(
                        map.iter()
                            .map(|(key, child)| (format!("{at}/{key}"), child)),
                    );
                }
                serde_json::Value::Array(list) => {
                    stack.extend(list.iter().map(|child| (at.clone(), child)));
                }
                _ => {}
            }
        }
        assert!(unbounded.is_empty(), "unbounded integers: {unbounded:#?}");
    }

    /// Goal: generated API clients name their methods after `operationId`, so every operation
    /// needs one, unique and stable. A missing id makes some generators refuse the spec.
    /// Method: walk every operation in the generated spec and check its id.
    #[test]
    fn every_operation_has_a_unique_camel_case_id() {
        let spec = serde_json::to_value(openapi_spec()).expect("the spec serializes");
        let paths = spec["paths"].as_object().expect("the spec has paths");
        let mut ids = HashSet::new();
        for (path, item) in paths {
            let item = item.as_object().expect("a path item is an object");
            for method in [
                "get", "put", "post", "delete", "options", "head", "patch", "trace",
            ] {
                let Some(operation) = item.get(method) else {
                    continue;
                };
                let id = operation["operationId"]
                    .as_str()
                    .unwrap_or_else(|| panic!("{method} {path} has no operationId"));
                let mut chars = id.chars();
                assert!(
                    chars.next().is_some_and(|c| c.is_ascii_lowercase()),
                    "{method} {path}: {id} must start with a lowercase letter"
                );
                assert!(
                    chars.all(|c| c.is_ascii_alphanumeric()),
                    "{method} {path}: {id} must be camelCase"
                );
                assert!(ids.insert(id.to_string()), "duplicate operationId {id}");
            }
        }
        assert!(ids.is_empty().not());
    }

    /// Goal: merging the two schema directions leaves no ref dangling or still pointing at
    /// the response generator's temporary path, and pruning leaves no schema unused.
    /// Method: collect every `$ref` in the generated spec and resolve it, then check that
    /// every component schema was the target of one.
    #[test]
    fn every_schema_ref_resolves_and_every_schema_is_used() {
        let spec = serde_json::to_value(openapi_spec()).expect("the spec serializes");
        let schemas = spec["components"]["schemas"]
            .as_object()
            .expect("the spec has schemas");
        let mut stack = vec![&spec];
        let mut ref_count = 0_usize;
        let mut referenced = HashSet::new();
        while let Some(node) = stack.pop() {
            match node {
                serde_json::Value::Object(object) => {
                    for (key, child) in object {
                        if key != "$ref" {
                            stack.push(child);
                            continue;
                        }
                        let reference = child.as_str().expect("a ref is a string");
                        let name = reference
                            .strip_prefix("#/components/schemas/")
                            .unwrap_or_else(|| panic!("{reference} is not a component ref"));
                        assert!(schemas.contains_key(name), "{reference} dangles");
                        referenced.insert(name);
                        ref_count += 1;
                    }
                }
                serde_json::Value::Array(items) => stack.extend(items),
                _ => {}
            }
        }
        assert!(ref_count > 0);
        for name in schemas.keys() {
            assert!(
                referenced.contains(name.as_str()),
                "{name} is never referenced"
            );
        }
    }

    /// Goal: release builds keep no schema state once routes are declared, since nothing
    /// builds a document from it.
    /// Method: declare the routes, then check both generators are empty after the release
    /// finish, which every build compiles under test.
    #[test]
    fn release_finish_frees_schema_definitions() {
        let aide_count = || aide::generate::in_context(|ctx| ctx.schema.definitions().len());
        let routes = router::documented_routes();
        assert!(aide_count() > 0);
        assert!(json::response_schema_count() > 0);
        let _router = finish_api_release(routes);
        assert_eq!(aide_count(), 0);
        assert_eq!(json::response_schema_count(), 0);
    }

    /// Goal: response schemas describe what the daemon sends. These fields were documented
    /// by their deserialize shape, which no client receives.
    /// Method: build the full spec, then check field names and `required` lists of types
    /// whose serialize and deserialize shapes differ.
    #[test]
    fn response_schemas_follow_the_serialize_contract() {
        let spec = serde_json::to_value(openapi_spec()).expect("the spec serializes");
        let schemas = &spec["components"]["schemas"];
        let device = &schemas["DeviceDto"]["properties"];
        assert!(device.get("type").is_some());
        assert!(device.get("d_type").is_none());
        let required = |name: &str| -> Vec<String> {
            assert!(schemas[name].is_object(), "{name} is in the spec");
            serde_json::from_value(schemas[name]["required"].clone()).unwrap_or_default()
        };
        // Always sent.
        assert!(required("Status").contains(&"timestamp".to_string()));
        // Sent only when non-empty.
        assert!(required("Status").contains(&"temps".to_string()).not());
        assert!(required("Status").contains(&"channels".to_string()).not());
        // Always sent, but optional in a PATCH body.
        assert!(required("CoolerControlSettingsDto-Output").contains(&"poll_rate".to_string()));
        let input = required("CoolerControlSettingsDto-Input");
        assert!(input.contains(&"poll_rate".to_string()).not());
    }

    /// An empty or blank address is the documented way to turn an address family off,
    /// so it must resolve to `Disabled` and never reach the parser.
    #[test]
    fn test_address_setting_empty_is_disabled() {
        assert_eq!(address_setting(Some("")), AddressSetting::Disabled);
        assert_eq!(address_setting(Some("   ")), AddressSetting::Disabled);
        assert_eq!(address_setting(Some("\t\n")), AddressSetting::Disabled);
    }

    /// A missing value falls back to loopback, a present one is used as given.
    #[test]
    fn test_address_setting_unset_and_set() {
        assert_eq!(address_setting(None), AddressSetting::Unset);
        assert_eq!(address_setting(Some("::1")), AddressSetting::Set("::1"));
        assert_eq!(
            address_setting(Some("127.0.0.1")),
            AddressSetting::Set("127.0.0.1")
        );
    }

    /// The regression this guards: disabling IPv6 on purpose used to warn, which reads
    /// as a malfunction in the logs. It must be informational.
    #[test]
    fn test_disabled_family_logs_info() {
        let outcome: Result<Option<SocketAddrV6>> = Ok(None);
        let (level, message) = bind_outcome_log(&outcome, "IPv6").expect("disabled is logged");
        assert_eq!(level, Level::Info);
        assert_eq!(message, "IPv6 address disabled");
    }

    /// A real bind failure must still warn, at both the REST and GRPC call sites.
    #[test]
    fn test_bind_failure_logs_warn() {
        let outcome: Result<Option<SocketAddrV6>> = Err(anyhow!("port in use"));
        let (level, message) = bind_outcome_log(&outcome, "IPv6 GRPC").expect("failure is logged");
        assert_eq!(level, Level::Warn);
        assert_eq!(message, "IPv6 GRPC bind error: port in use");
    }

    /// A successfully resolved address is silent and passes straight through.
    #[test]
    fn test_bound_address_is_silent() {
        let address = SocketAddrV6::new(Ipv6Addr::LOCALHOST, 11987, 0, 0);
        let outcome: Result<Option<SocketAddrV6>> = Ok(Some(address));
        assert!(bind_outcome_log(&outcome, "IPv6").is_none());
        assert_eq!(log_bind_outcome(outcome, "IPv6"), Some(address));
    }

    /// Both log paths reduce to "nothing to bind" so the caller's no-address check fires.
    #[test]
    fn test_disabled_and_failed_both_yield_no_address() {
        let disabled: Result<Option<SocketAddrV4>> = Ok(None);
        assert_eq!(log_bind_outcome(disabled, "IPv4"), None);
        let failed: Result<Option<SocketAddrV4>> = Err(anyhow!("port in use"));
        assert_eq!(log_bind_outcome(failed, "IPv4"), None);
    }

    fn bound_v4() -> Result<Option<SocketAddrV4>> {
        Ok(Some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 11987)))
    }

    fn bound_v6() -> Result<Option<SocketAddrV6>> {
        Ok(Some(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 11987, 0, 0)))
    }

    /// A server with at least one usable family is up, so there is nothing to report,
    /// even when the other family is off or failed.
    #[test]
    fn test_server_with_one_family_is_not_reported() {
        let disabled: Result<Option<SocketAddrV6>> = Ok(None);
        assert!(unavailable_log(&bound_v4(), &disabled).is_none());
        let failed: Result<Option<SocketAddrV4>> = Err(anyhow!("port in use"));
        assert!(unavailable_log(&failed, &bound_v6()).is_none());
    }

    /// Turning both families off is a deliberate opt-out, so a server that is entirely
    /// off is informational, not an error.
    #[test]
    fn test_server_fully_disabled_logs_info() {
        let v4: Result<Option<SocketAddrV4>> = Ok(None);
        let v6: Result<Option<SocketAddrV6>> = Ok(None);
        let (level, message) = unavailable_log(&v4, &v6).expect("no address is reported");
        assert_eq!(level, Level::Info);
        assert_eq!(
            message,
            "REST API disabled. No API, UI, or gRPC connection available."
        );
    }

    /// Failing to bind every family is a malfunction and must be loud, even when the
    /// other family was switched off on purpose.
    #[test]
    fn test_server_unable_to_bind_logs_error() {
        let failed: Result<Option<SocketAddrV4>> = Err(anyhow!("port in use"));
        let disabled: Result<Option<SocketAddrV6>> = Ok(None);
        let (level, message) = unavailable_log(&failed, &disabled).expect("no address is reported");
        assert_eq!(level, Level::Error);
        assert_eq!(
            message,
            "Could not bind REST API to any address. No API, UI, or gRPC connection available."
        );
    }

    const DAEMON_PORTS: [u16; 1] = [11987];

    fn default_allowed_hosts() -> Vec<String> {
        vec![
            "localhost".to_string(),
            "127.0.0.1".to_string(),
            "[::1]".to_string(),
        ]
    }

    #[test]
    fn test_origin_localhost_http() {
        let hosts = default_allowed_hosts();
        assert!(is_origin_allowed(
            "http://localhost:11987",
            &hosts,
            &DAEMON_PORTS,
            &[]
        ));
    }

    #[test]
    fn test_origin_localhost_https() {
        let hosts = default_allowed_hosts();
        assert!(is_origin_allowed(
            "https://localhost:11987",
            &hosts,
            &DAEMON_PORTS,
            &[]
        ));
    }

    /// Goal: an allowed host on any other port is refused, since that is another web app on
    /// this host. Method: loopback and bound hosts on other ports, written and implied.
    #[test]
    fn test_origin_rejects_allowed_host_on_another_port() {
        let mut hosts = default_allowed_hosts();
        hosts.push("192.168.1.100".to_string());
        for origin in [
            "http://localhost",
            "https://localhost",
            "http://localhost:9090",
            "http://localhost:5173",
            "http://127.0.0.1:8080",
            "http://[::1]:9090",
            "https://192.168.1.100:443",
            "http://localhost:119870",
        ] {
            assert!(
                is_origin_allowed(origin, &hosts, &DAEMON_PORTS, &[]).not(),
                "{origin}"
            );
        }
    }

    /// Goal: the implied port follows the scheme. Method: a daemon on 80 and 443 accepts
    /// the port-less origins, and each only for its own scheme's default.
    #[test]
    fn test_origin_default_port_follows_scheme() {
        let hosts = default_allowed_hosts();
        assert!(is_origin_allowed("http://localhost", &hosts, &[80], &[]));
        assert!(is_origin_allowed("https://localhost", &hosts, &[443], &[]));
        assert!(is_origin_allowed("https://localhost", &hosts, &[80], &[]).not());
        assert!(is_origin_allowed("http://localhost", &hosts, &[443], &[]).not());
    }

    /// Goal: only `scheme://host[:digits]` parses. Method: malformed ports, paths, other
    /// schemes and an unclosed IPv6 bracket.
    #[test]
    fn test_origin_host_and_port_parsing() {
        assert_eq!(
            origin_host_and_port("http://localhost:11987"),
            Some(("localhost", 11987))
        );
        assert_eq!(origin_host_and_port("https://[::1]"), Some(("[::1]", 443)));
        assert_eq!(
            origin_host_and_port("http://[fe80::1]:80"),
            Some(("[fe80::1]", 80))
        );
        for origin in [
            "http://localhost:",
            "http://localhost:+11987",
            "http://localhost:11987/",
            "http://localhost/path",
            "http://user@localhost:11987",
            "http://:11987",
            "http://",
            "http://[::1",
            "http://[::1]x",
            "ftp://localhost:11987",
            "localhost:11987",
            "",
        ] {
            assert_eq!(origin_host_and_port(origin), None, "{origin}");
        }
    }

    /// Goal: no listener, no host match. Method: an empty port list refuses even the
    /// daemon's usual origin, while an exact origin still passes.
    #[test]
    fn test_origin_without_listener_ports_needs_an_exact_origin() {
        let hosts = default_allowed_hosts();
        let exact = vec!["http://localhost:11987".to_string()];
        assert!(is_origin_allowed("http://localhost:11987", &hosts, &[], &[]).not());
        assert!(is_origin_allowed(
            "http://localhost:11987",
            &hosts,
            &[],
            &exact
        ));
    }

    #[test]
    fn test_origin_ipv4_loopback() {
        let hosts = default_allowed_hosts();
        assert!(is_origin_allowed(
            "http://127.0.0.1:11987",
            &hosts,
            &DAEMON_PORTS,
            &[]
        ));
        assert!(is_origin_allowed(
            "https://127.0.0.1:11987",
            &hosts,
            &DAEMON_PORTS,
            &[]
        ));
    }

    #[test]
    fn test_origin_ipv6_loopback() {
        let hosts = default_allowed_hosts();
        assert!(is_origin_allowed(
            "http://[::1]:11987",
            &hosts,
            &DAEMON_PORTS,
            &[]
        ));
        assert!(is_origin_allowed(
            "https://[::1]:11987",
            &hosts,
            &DAEMON_PORTS,
            &[]
        ));
    }

    #[test]
    fn test_origin_bound_ipv4() {
        let mut hosts = default_allowed_hosts();
        hosts.push("192.168.1.100".to_string());
        assert!(is_origin_allowed(
            "http://192.168.1.100:11987",
            &hosts,
            &DAEMON_PORTS,
            &[]
        ));
        assert!(is_origin_allowed(
            "https://192.168.1.100:11987",
            &hosts,
            &DAEMON_PORTS,
            &[]
        ));
    }

    #[test]
    fn test_origin_bound_ipv6() {
        let mut hosts = default_allowed_hosts();
        hosts.push("[fe80::1]".to_string());
        assert!(is_origin_allowed(
            "http://[fe80::1]:11987",
            &hosts,
            &DAEMON_PORTS,
            &[]
        ));
        assert!(is_origin_allowed(
            "https://[fe80::1]:11987",
            &hosts,
            &DAEMON_PORTS,
            &[]
        ));
    }

    #[test]
    fn test_origin_custom_exact_match() {
        let hosts = default_allowed_hosts();
        let exact = vec!["https://coolercontrol.example.com".to_string()];
        assert!(is_origin_allowed(
            "https://coolercontrol.example.com",
            &hosts,
            &DAEMON_PORTS,
            &exact
        ));
    }

    #[test]
    fn test_origin_custom_exact_match_with_port() {
        let hosts = default_allowed_hosts();
        let exact = vec!["https://coolercontrol.example.com:8443".to_string()];
        assert!(is_origin_allowed(
            "https://coolercontrol.example.com:8443",
            &hosts,
            &DAEMON_PORTS,
            &exact
        ));
    }

    #[test]
    fn test_origin_custom_no_partial_match() {
        let hosts = default_allowed_hosts();
        let exact = vec!["https://coolercontrol.example.com".to_string()];
        // Different port should not match exact origin
        assert!(is_origin_allowed(
            "https://coolercontrol.example.com:8443",
            &hosts,
            &DAEMON_PORTS,
            &exact
        )
        .not());
    }

    #[test]
    fn test_origin_rejects_evil_localhost_subdomain() {
        let hosts = default_allowed_hosts();
        assert!(
            is_origin_allowed("https://localhost.evil.com:443", &hosts, &DAEMON_PORTS, &[]).not()
        );
    }

    #[test]
    fn test_origin_rejects_evil_with_localhost_path() {
        let hosts = default_allowed_hosts();
        // This was vulnerable with contains() matching
        assert!(is_origin_allowed(
            "https://evil.com//localhost:fake",
            &hosts,
            &DAEMON_PORTS,
            &[]
        )
        .not());
    }

    #[test]
    fn test_origin_rejects_lookalike_ip() {
        let hosts = default_allowed_hosts();
        assert!(
            is_origin_allowed("https://127.0.0.1.evil.com:443", &hosts, &DAEMON_PORTS, &[]).not()
        );
    }

    #[test]
    fn test_origin_rejects_arbitrary_domain() {
        let hosts = default_allowed_hosts();
        assert!(is_origin_allowed("https://evil.com:443", &hosts, &DAEMON_PORTS, &[]).not());
        assert!(is_origin_allowed("https://attacker.org", &hosts, &DAEMON_PORTS, &[]).not());
    }

    #[test]
    fn test_origin_rejects_invalid_format() {
        let hosts = default_allowed_hosts();
        assert!(is_origin_allowed("not-a-url", &hosts, &DAEMON_PORTS, &[]).not());
        assert!(is_origin_allowed("localhost:11987", &hosts, &DAEMON_PORTS, &[]).not());
        assert!(is_origin_allowed("//localhost:11987", &hosts, &DAEMON_PORTS, &[]).not());
    }

    #[test]
    fn test_origin_rejects_empty() {
        let hosts = default_allowed_hosts();
        assert!(is_origin_allowed("", &hosts, &DAEMON_PORTS, &[]).not());
    }

    #[test]
    fn test_origin_multiple_custom_origins() {
        let hosts = default_allowed_hosts();
        let exact = vec![
            "https://coolercontrol.home.lan".to_string(),
            "http://192.168.1.1:8080".to_string(),
        ];
        assert!(is_origin_allowed(
            "https://coolercontrol.home.lan",
            &hosts,
            &DAEMON_PORTS,
            &exact
        ));
        assert!(is_origin_allowed(
            "http://192.168.1.1:8080",
            &hosts,
            &DAEMON_PORTS,
            &exact
        ));
        assert!(is_origin_allowed("https://other.com", &hosts, &DAEMON_PORTS, &exact).not());
    }

    // validate_name_string tests
    #[test]
    fn test_validate_name_valid() {
        assert!(validate_name_string("My Profile").is_ok());
        assert!(validate_name_string("profile-1").is_ok());
        assert!(validate_name_string("Test_Name_123").is_ok());
        assert!(validate_name_string("a").is_ok());
        assert!(validate_name_string(&"a".repeat(50)).is_ok());
    }

    #[test]
    fn test_validate_name_empty() {
        let result = validate_name_string("");
        assert!(result.is_err());
        assert!(matches!(result, Err(CCError::UserError { .. })));
    }

    #[test]
    fn test_validate_name_too_long() {
        let result = validate_name_string(&"a".repeat(51));
        assert!(result.is_err());
    }

    /// Goal: the limit counts characters, so a name in a multibyte script gets the same 50
    /// as the UI allows it, not a third of that.
    /// Method: validate 50 and 51 multibyte characters, and 50 four-byte emoji.
    #[test]
    fn name_limit_counts_characters_not_bytes() {
        assert!(validate_name_string(&"水".repeat(50)).is_ok());
        assert!(validate_name_string(&"水".repeat(51)).is_err());
        assert!(validate_name_string(&"🎉".repeat(50)).is_ok());
    }

    #[test]
    fn test_validate_name_rejects_tab() {
        assert!(validate_name_string("name\twith\ttabs").is_err());
    }

    #[test]
    fn test_validate_name_rejects_newline() {
        assert!(validate_name_string("name\nwith\nnewlines").is_err());
    }

    #[test]
    fn test_validate_name_rejects_carriage_return() {
        assert!(validate_name_string("name\rwith\rreturns").is_err());
    }

    #[test]
    fn test_validate_name_rejects_null() {
        assert!(validate_name_string("name\0with\0nulls").is_err());
    }

    #[test]
    fn test_validate_name_rejects_vertical_tab() {
        assert!(validate_name_string("name\x0Bwith\x0Bvtabs").is_err());
    }

    #[test]
    fn test_validate_name_rejects_form_feed() {
        assert!(validate_name_string("name\x0Cwith\x0Cfeeds").is_err());
    }

    #[test]
    fn test_validate_name_rejects_escape() {
        assert!(validate_name_string("name\x1Bwith\x1Besc").is_err());
    }

    #[test]
    fn test_validate_name_rejects_delete() {
        assert!(validate_name_string("name\x7Fwith\x7Fdel").is_err());
    }

    #[test]
    fn test_validate_name_rejects_remaining_c0_controls() {
        // Backspace spoofs log lines by erasing previous output; the old
        // blacklist missed it and the other unlisted C0 characters.
        assert!(validate_name_string("name\x08spoof").is_err());
        assert!(validate_name_string("name\x01ctrl").is_err());
    }

    #[test]
    fn test_validate_name_rejects_c1_controls() {
        // C1 controls (U+0080..U+009F) include CSI, which some terminals
        // honor like ESC sequences.
        assert!(validate_name_string("name\u{9B}csi").is_err());
        assert!(validate_name_string("name\u{85}nel").is_err());
    }

    #[test]
    fn test_validate_name_rejects_unicode_line_separators() {
        // U+2028/U+2029 terminate lines in JS string contexts and split
        // log lines without being caught by the \n check.
        assert!(validate_name_string("name\u{2028}break").is_err());
        assert!(validate_name_string("name\u{2029}break").is_err());
    }

    #[test]
    fn test_validate_name_rejects_bidi_controls() {
        // Bidirectional overrides visually reverse displayed text, spoofing
        // names in logs and UIs (the classic RLO trick).
        assert!(validate_name_string("name\u{202E}gnp.exe").is_err());
        assert!(validate_name_string("name\u{2066}iso").is_err());
    }

    #[test]
    fn test_validate_name_allows_plain_unicode_and_html_specials() {
        // Non-ASCII text is legitimate; HTML/markup specials are allowed
        // here because every consumer escapes at its own boundary.
        assert!(validate_name_string("Wasserkühlung Vorne").is_ok());
        assert!(validate_name_string("Fan <Front> & \"Rear\"").is_ok());
    }

    #[tokio::test]
    async fn test_security_headers_present() {
        use axum::body::Body;
        use axum::http;
        use axum::routing::get;

        let app = Router::new()
            .route("/test", get(|| async { "ok" }))
            .layer(middleware::from_fn(security_headers_middleware));

        let response = app
            .oneshot(
                http::Request::builder()
                    .uri("/test")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(
            response.headers().get("x-content-type-options").unwrap(),
            "nosniff"
        );
        assert_eq!(
            response.headers().get("x-frame-options").unwrap(),
            "SAMEORIGIN"
        );
        assert_eq!(
            response.headers().get("referrer-policy").unwrap(),
            "strict-origin-when-cross-origin"
        );
        assert_eq!(
            response.headers().get("permissions-policy").unwrap(),
            "camera=(), microphone=(), geolocation=()"
        );
        assert!(response
            .headers()
            .get("strict-transport-security")
            .is_none());
    }

    #[tokio::test]
    async fn test_hsts_header_set_for_https() {
        use axum::body::Body;
        use axum::http;
        use axum::routing::get;

        let app = Router::new()
            .route("/test", get(|| async { "ok" }))
            .layer(middleware::from_fn(security_headers_middleware))
            .layer(Extension(Protocol::Https));

        let response = app
            .oneshot(
                http::Request::builder()
                    .uri("/test")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(
            response.headers().get("strict-transport-security").unwrap(),
            "max-age=31536000; includeSubDomains"
        );
    }

    #[tokio::test]
    async fn test_hsts_header_absent_for_http() {
        use axum::body::Body;
        use axum::http;
        use axum::routing::get;

        let app = Router::new()
            .route("/test", get(|| async { "ok" }))
            .layer(middleware::from_fn(security_headers_middleware))
            .layer(Extension(Protocol::Http));

        let response = app
            .oneshot(
                http::Request::builder()
                    .uri("/test")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert!(response
            .headers()
            .get("strict-transport-security")
            .is_none());
    }

    /// Plain `GET`s of `paths`.
    #[cfg(feature = "gated-tests")]
    fn get_requests(paths: &[&str]) -> Vec<axum::http::Request<axum::body::Body>> {
        paths
            .iter()
            .map(|path| {
                axum::http::Request::get(*path)
                    .body(axum::body::Body::empty())
                    .unwrap()
            })
            .collect()
    }

    /// The status and headers the production stack answers each of `requests` with: the real
    /// routes and fallback over `state`, behind every base layer and `compression`. Runs on
    /// the sidecar, as the servers do, since the timeout layer needs its reactor.
    ///
    /// The status is the caller's to check: the fallback answers 404 when the build embedded
    /// no UI, as in CI, and its headers still apply.
    #[cfg(feature = "gated-tests")]
    async fn served_heads(
        state: AppState,
        compression: Option<ApiCompressionLayer>,
        requests: Vec<axum::http::Request<axum::body::Body>>,
    ) -> Vec<axum::http::response::Parts> {
        served_heads_in(state, compression, false, requests).await
    }

    /// As `served_heads`, with the stack built for a daemon in safe mode or not.
    #[cfg(feature = "gated-tests")]
    async fn served_heads_in(
        state: AppState,
        compression: Option<ApiCompressionLayer>,
        safe_mode: bool,
        requests: Vec<axum::http::Request<axum::body::Body>>,
    ) -> Vec<axum::http::response::Parts> {
        let request_count = requests.len();
        let sessions_dir = tempfile::tempdir().unwrap();
        let sessions_path = sessions_dir.path().to_path_buf();
        let serve = move || async move {
            let session_store = CachingSessionStore::new(
                MemorySessionStore::new(4),
                FileSessionStore::new(sessions_path),
            );
            let session_layer = SessionManagerLayer::new(session_store)
                .with_private(tower_sessions::cookie::Key::generate());
            let app = with_base_layers(
                api_router(state, Arc::default(), safe_mode).await,
                compression,
                session_layer,
                cors_layer(None, None, Arc::default()),
                Arc::default(),
            );
            let mut heads = Vec::with_capacity(requests.len());
            for request in requests {
                let response = app.clone().oneshot(request).await.unwrap();
                heads.push(response.into_parts().0);
            }
            heads
        };
        let heads = crate::sidecar::handle().run(serve).await.unwrap();
        assert_eq!(heads.len(), request_count);
        heads
    }

    /// Goal: the origin guard sits in the production stack ahead of authentication, and its
    /// refusal still carries the security headers. Method: `POST /shutdown`, a session-only
    /// route, with no session, so nothing can shut down. A same-site browser write must be
    /// refused 403 by the guard, as must a plain HTTP write from another origin; a same-origin
    /// one and a header-less client must get past it to the session check's 401.
    #[test]
    #[serial_test::serial(modes_file)]
    #[cfg(feature = "gated-tests")]
    fn the_origin_guard_refuses_before_authentication() {
        let request = |site: Option<&str>, origin: Option<&str>| {
            let mut builder = axum::http::Request::post("/shutdown");
            if let Some(origin) = origin {
                builder = builder.header(axum::http::header::ORIGIN, origin);
            }
            if let Some(site) = site {
                builder = builder.header("sec-fetch-site", site);
            }
            let mut request = builder.body(axum::body::Body::empty()).unwrap();
            request
                .extensions_mut()
                .insert(axum::extract::ConnectInfo(SocketAddr::from((
                    [127, 0, 0, 1],
                    40000,
                ))));
            request
        };
        let other = Some("http://localhost:9090");
        let requests = vec![
            request(Some("same-site"), other),
            request(Some("cross-site"), other),
            request(None, other),
            request(Some("same-origin"), other),
            request(None, None),
        ];
        crate::rt::test_runtime(async {
            let cancel_token = CancellationToken::new();
            moro_local::async_scope!(|main_scope| -> Result<()> {
                let state = empty_app_state(&cancel_token, main_scope).await;
                let heads = served_heads(state, None, requests).await;
                // Stops the actors so the scope can finish.
                cancel_token.cancel();

                assert_eq!(heads.len(), 5);
                for refused in &heads[..3] {
                    assert_eq!(refused.status, StatusCode::FORBIDDEN);
                    assert_eq!(refused.headers["x-frame-options"], "SAMEORIGIN");
                }
                for passed in &heads[3..] {
                    assert_eq!(passed.status, StatusCode::UNAUTHORIZED);
                }
                Ok(())
            })
            .await
            .unwrap();
        });
    }

    /// Goal: a daemon in safe mode has the write guard on its real routes, ahead of
    /// authentication, and the guard keeps its allowances there. Method: the production
    /// stack built for safe mode, with no credentials, so nothing can run. Writes must be
    /// refused 503, also a body-less one that claims to be gRPC. The handshake, the login,
    /// the status poll and a real gRPC call must get past the guard to their own answer.
    /// The same writes without safe mode must get past it too.
    #[test]
    #[serial_test::serial(modes_file)]
    #[cfg(feature = "gated-tests")]
    fn safe_mode_guards_the_real_routes() {
        const GRPC: &str = "application/grpc";
        let request = |method: &str, path: &str, content_type: Option<&str>| {
            let mut builder = axum::http::Request::builder().method(method).uri(path);
            if let Some(content_type) = content_type {
                builder = builder.header(axum::http::header::CONTENT_TYPE, content_type);
            }
            let mut request = builder.body(axum::body::Body::empty()).unwrap();
            request
                .extensions_mut()
                .insert(axum::extract::ConnectInfo(SocketAddr::from((
                    [127, 0, 0, 1],
                    40000,
                ))));
            request
        };
        let grpc_status = crate::grpc_api::device_service_route().replace("{*method}", "Status");
        let requests = || {
            vec![
                request("POST", "/profiles", None),
                request("DELETE", "/stats", None),
                request("POST", "/calibrations/uid/channels/fan1/start", Some(GRPC)),
                request("POST", "/modes-active/uid", Some(GRPC)),
                request("GET", "/handshake", None),
                request("POST", "/login", None),
                request("POST", "/status", None),
                request("POST", &grpc_status, Some(GRPC)),
            ]
        };
        const WRITE_COUNT: usize = 4;
        crate::rt::test_runtime(async {
            let cancel_token = CancellationToken::new();
            moro_local::async_scope!(|main_scope| -> Result<()> {
                let state = empty_app_state(&cancel_token, main_scope).await;
                let guarded = served_heads_in(state.clone(), None, true, requests()).await;
                let open = served_heads_in(state, None, false, requests()).await;
                // Stops the actors so the scope can finish.
                cancel_token.cancel();

                assert_eq!(guarded.len(), 8);
                for refused in &guarded[..WRITE_COUNT] {
                    assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);
                }
                assert_eq!(guarded[WRITE_COUNT].status, StatusCode::OK);
                for allowed in &guarded[WRITE_COUNT..] {
                    assert_ne!(allowed.status, StatusCode::SERVICE_UNAVAILABLE);
                }
                for (guarded, open) in guarded[WRITE_COUNT..].iter().zip(&open[WRITE_COUNT..]) {
                    assert_eq!(guarded.status, open.status);
                }
                // A refusal that claims gRPC is reframed as a gRPC status, so only the
                // plain writes show the session check's 401.
                for write in &open[..2] {
                    assert_eq!(write.status, StatusCode::UNAUTHORIZED);
                }
                for write in &open[2..WRITE_COUNT] {
                    assert_ne!(write.status, StatusCode::SERVICE_UNAVAILABLE);
                }
                Ok(())
            })
            .await
            .unwrap();
        });
    }

    /// A read-only bearer token: the raw value a client sends and the record that accepts it.
    #[cfg(feature = "gated-tests")]
    fn read_only_token() -> (String, crate::auth::token::StoredToken) {
        let raw_token = crate::auth::token::generate_token();
        let stored = crate::auth::token::StoredToken {
            id: "test-token".to_string(),
            label: "Test Token".to_string(),
            hash: String::new(),
            digest: Some(crate::auth::token::digest_token(&raw_token)),
            created_at: chrono::Local::now(),
            expires_at: None,
            last_used: None,
            write_access: false,
        };
        (raw_token, stored)
    }

    /// Goal: the overdrive routes that run root commands or detection take only the UI's
    /// session, so no access token, a plugin's included, reaches them. Method: the real stack
    /// with a write and a read-only token. Each request fails before its handler if the gate
    /// regresses to `auth_write_middleware`, so the test never runs a host command: the POST
    /// has no body, the plan an unknown action, and the DELETE a read-only token. `/health`
    /// shows both tokens are valid.
    #[test]
    #[serial_test::serial(modes_file)]
    #[cfg(feature = "gated-tests")]
    fn overdrive_changes_refuse_access_tokens() {
        let (read_token, read_stored) = read_only_token();
        let (write_token, write_stored) = read_only_token();
        let write_stored = crate::auth::token::StoredToken {
            id: "test-write-token".to_string(),
            write_access: true,
            ..write_stored
        };
        let request = |method: &str, path: &str, token: &str| {
            let mut request = axum::http::Request::builder()
                .method(method)
                .uri(path)
                .header(axum::http::header::AUTHORIZATION, format!("Bearer {token}"))
                .body(axum::body::Body::empty())
                .unwrap();
            request
                .extensions_mut()
                .insert(axum::extract::ConnectInfo(SocketAddr::from((
                    [127, 0, 0, 1],
                    40000,
                ))));
            request
        };
        let requests = vec![
            request("GET", "/health", &read_token),
            request("GET", "/health", &write_token),
            request("POST", "/amd-gpu-overdrive", &write_token),
            request("GET", "/amd-gpu-overdrive/plan?action=none", &write_token),
            request("DELETE", "/amd-gpu-overdrive", &read_token),
        ];
        crate::rt::test_runtime(async {
            let cancel_token = CancellationToken::new();
            moro_local::async_scope!(|main_scope| -> Result<()> {
                let state = AppState {
                    token_handle: TokenHandle::with_tokens(vec![read_stored, write_stored]),
                    ..empty_app_state(&cancel_token, main_scope).await
                };
                let heads = served_heads(state, None, requests).await;
                // Stops the actors so the scope can finish.
                cancel_token.cancel();

                assert_eq!(heads.len(), 5);
                for health in &heads[..2] {
                    assert_eq!(health.status, StatusCode::OK);
                }
                for overdrive in &heads[2..] {
                    assert_eq!(overdrive.status, StatusCode::UNAUTHORIZED);
                }
                Ok(())
            })
            .await
            .unwrap();
        });
    }

    /// Goal: backing up and restoring take only the UI's session, so no access token, a
    /// plugin's included, can prune the manual backups by backing up over and over, or stage
    /// a restore. Method: the real stack with a write token. `/health` shows the token is
    /// valid.
    #[test]
    #[serial_test::serial(modes_file)]
    #[cfg(feature = "gated-tests")]
    fn backup_changes_refuse_access_tokens() {
        let (write_token, write_stored) = read_only_token();
        let write_stored = crate::auth::token::StoredToken {
            write_access: true,
            ..write_stored
        };
        let request = |method: &str, path: &str| {
            let mut request = axum::http::Request::builder()
                .method(method)
                .uri(path)
                .header(
                    axum::http::header::AUTHORIZATION,
                    format!("Bearer {write_token}"),
                )
                .body(axum::body::Body::empty())
                .unwrap();
            request
                .extensions_mut()
                .insert(axum::extract::ConnectInfo(SocketAddr::from((
                    [127, 0, 0, 1],
                    40000,
                ))));
            request
        };
        let requests = vec![
            request("GET", "/health"),
            request("POST", "/backups"),
            request("POST", "/backups/restore"),
            request("DELETE", "/backups/restore"),
        ];
        crate::rt::test_runtime(async {
            let cancel_token = CancellationToken::new();
            moro_local::async_scope!(|main_scope| -> Result<()> {
                let state = AppState {
                    token_handle: TokenHandle::with_tokens(vec![write_stored]),
                    ..empty_app_state(&cancel_token, main_scope).await
                };
                let heads = served_heads(state, None, requests).await;
                // Stops the actors so the scope can finish.
                cancel_token.cancel();

                assert_eq!(heads.len(), 4);
                assert_eq!(heads[0].status, StatusCode::OK);
                for backup in &heads[1..] {
                    assert_eq!(backup.status, StatusCode::UNAUTHORIZED);
                }
                Ok(())
            })
            .await
            .unwrap();
        });
    }

    /// Goal: a write token reaches the stress routes and a read-only one does not, so a
    /// monitoring token cannot put load on the system. Method: the real stack with both tokens.
    /// The read-only token must be refused 403 on a start, the status and a stop. The write
    /// token's start carries no body, so it gets past the gate and fails in the handler's body
    /// check: the test never starts a stress test.
    #[test]
    #[serial_test::serial(modes_file)]
    #[cfg(feature = "gated-tests")]
    fn stress_tests_take_write_tokens_only() {
        let (read_token, read_stored) = read_only_token();
        let (write_token, write_stored) = read_only_token();
        let write_stored = crate::auth::token::StoredToken {
            id: "test-write-token".to_string(),
            write_access: true,
            ..write_stored
        };
        let request = |method: &str, path: &str, token: &str| {
            let mut request = axum::http::Request::builder()
                .method(method)
                .uri(path)
                .header(axum::http::header::AUTHORIZATION, format!("Bearer {token}"))
                .body(axum::body::Body::empty())
                .unwrap();
            request
                .extensions_mut()
                .insert(axum::extract::ConnectInfo(SocketAddr::from((
                    [127, 0, 0, 1],
                    40000,
                ))));
            request
        };
        let requests = vec![
            request("POST", "/stress-test/cpu", &read_token),
            request("GET", "/stress-test", &read_token),
            request("DELETE", "/stress-test", &read_token),
            request("POST", "/stress-test/cpu", &write_token),
        ];
        crate::rt::test_runtime(async {
            let cancel_token = CancellationToken::new();
            moro_local::async_scope!(|main_scope| -> Result<()> {
                let state = AppState {
                    token_handle: TokenHandle::with_tokens(vec![read_stored, write_stored]),
                    ..empty_app_state(&cancel_token, main_scope).await
                };
                let heads = served_heads(state, None, requests).await;
                // Stops the actors so the scope can finish.
                cancel_token.cancel();

                assert_eq!(heads.len(), 4);
                for read_only in &heads[..3] {
                    assert_eq!(read_only.status, StatusCode::FORBIDDEN);
                }
                let start = heads[3].status;
                assert_ne!(start, StatusCode::UNAUTHORIZED);
                assert_ne!(start, StatusCode::FORBIDDEN);
                assert!(
                    start.is_client_error(),
                    "the empty body is refused: {start}"
                );
                Ok(())
            })
            .await
            .unwrap();
        });
    }

    /// Goal: a write token may save one Dashboard and nothing else of the UI settings, and a
    /// read-only token neither. Method: the real stack with both tokens. The read-only token
    /// must be refused 403 on `POST /dashboards`. The write token's save carries no body, so
    /// it gets past the gate and fails in the handler's body check without writing anything.
    /// The write token's `PUT /settings/ui` must be refused 401, as that route takes only the
    /// UI's session.
    #[test]
    #[serial_test::serial(modes_file)]
    #[cfg(feature = "gated-tests")]
    fn dashboards_take_write_tokens_and_ui_settings_do_not() {
        let (read_token, read_stored) = read_only_token();
        let (write_token, write_stored) = read_only_token();
        let write_stored = crate::auth::token::StoredToken {
            id: "test-write-token".to_string(),
            write_access: true,
            ..write_stored
        };
        let request = |method: &str, path: &str, token: &str| {
            let mut request = axum::http::Request::builder()
                .method(method)
                .uri(path)
                .header(axum::http::header::AUTHORIZATION, format!("Bearer {token}"))
                .body(axum::body::Body::empty())
                .unwrap();
            request
                .extensions_mut()
                .insert(axum::extract::ConnectInfo(SocketAddr::from((
                    [127, 0, 0, 1],
                    40000,
                ))));
            request
        };
        let requests = vec![
            request("POST", "/dashboards", &read_token),
            request("POST", "/dashboards", &write_token),
            request("PUT", "/settings/ui", &write_token),
        ];
        crate::rt::test_runtime(async {
            let cancel_token = CancellationToken::new();
            moro_local::async_scope!(|main_scope| -> Result<()> {
                let state = AppState {
                    token_handle: TokenHandle::with_tokens(vec![read_stored, write_stored]),
                    ..empty_app_state(&cancel_token, main_scope).await
                };
                let heads = served_heads(state, None, requests).await;
                // Stops the actors so the scope can finish.
                cancel_token.cancel();

                assert_eq!(heads.len(), 3);
                assert_eq!(heads[0].status, StatusCode::FORBIDDEN);
                let save = heads[1].status;
                assert_ne!(save, StatusCode::UNAUTHORIZED);
                assert_ne!(save, StatusCode::FORBIDDEN);
                assert!(save.is_client_error(), "the empty body is refused: {save}");
                assert_eq!(heads[2].status, StatusCode::UNAUTHORIZED);
                Ok(())
            })
            .await
            .unwrap();
        });
    }

    /// Goal: the production compression arm of `with_base_layers` compresses API responses
    /// and leaves the embedded web app and the plugin lib alone. Method: the real stack with
    /// the API compression layer, a deflate offer to an authenticated `/health`, to the `/`
    /// fallback document, and to the plugin lib. Deflate, since the fallback serves its
    /// build-time gzip copies to a gzip offer itself.
    #[test]
    #[serial_test::serial(modes_file)]
    #[cfg(feature = "gated-tests")]
    fn the_served_stack_compresses_api_responses_only() {
        let (raw_token, stored) = read_only_token();
        let mut requests = Vec::with_capacity(3);
        for (path, bearer) in [
            ("/health", true),
            ("/", false),
            ("/plugins/lib/cc-plugin-lib.js", false),
        ] {
            let mut builder = axum::http::Request::get(path)
                .header(axum::http::header::ACCEPT_ENCODING, "deflate");
            if bearer {
                builder = builder.header(
                    axum::http::header::AUTHORIZATION,
                    format!("Bearer {raw_token}"),
                );
            }
            let mut request = builder.body(axum::body::Body::empty()).unwrap();
            request
                .extensions_mut()
                .insert(axum::extract::ConnectInfo(SocketAddr::from((
                    [127, 0, 0, 1],
                    40000,
                ))));
            requests.push(request);
        }
        crate::rt::test_runtime(async {
            let cancel_token = CancellationToken::new();
            moro_local::async_scope!(|main_scope| -> Result<()> {
                let state = AppState {
                    token_handle: TokenHandle::with_tokens(vec![stored]),
                    ..empty_app_state(&cancel_token, main_scope).await
                };
                let heads = served_heads(state, Some(api_compression_layer()), requests).await;
                // Stops the actors so the scope can finish.
                cancel_token.cancel();

                let (api, document, plugin_lib) = (&heads[0], &heads[1], &heads[2]);
                assert!(api.status.is_success(), "{}", api.status);
                assert_eq!(api.headers[axum::http::header::CONTENT_ENCODING], "deflate");
                // Built with or without the UI, the fallback's answer stays uncompressed.
                assert!(document
                    .headers
                    .get(axum::http::header::CONTENT_ENCODING)
                    .is_none());
                // The daemon embeds the plugin lib itself, so it is served in every build.
                assert_eq!(plugin_lib.status, StatusCode::OK);
                assert!(plugin_lib
                    .headers
                    .get(axum::http::header::CONTENT_ENCODING)
                    .is_none());
                assert!(plugin_lib.headers.contains_key(axum::http::header::ETAG));
                Ok(())
            })
            .await
            .unwrap();
        });
    }

    /// Goal: what a browser receives decides who may frame the UI, so pin it on the
    /// production stack rather than on a stand-in route. Method: the real router over an
    /// empty app state, with and without a configured ancestor. The document must carry the
    /// composed policy, and an API response must keep `X-Frame-Options` and gain no policy.
    #[test]
    #[serial_test::serial(modes_file)]
    #[cfg(feature = "gated-tests")]
    fn frame_policy_reaches_the_served_document() {
        const ANCESTOR: &str = "https://cockpit.example.com:9090";
        const PATHS: [&str; 3] = ["/", "/index.html", "/handshake"];
        crate::rt::test_runtime(async {
            let cancel_token = CancellationToken::new();
            moro_local::async_scope!(|main_scope| -> Result<()> {
                let state = empty_app_state(&cancel_token, main_scope).await;
                let framed_state = AppState {
                    frame_policy: FramePolicy::from_config(&[ANCESTOR.to_string()]),
                    ..state.clone()
                };
                let unframed = served_heads(state, None, get_requests(&PATHS)).await;
                let framed = served_heads(framed_state, None, get_requests(&PATHS)).await;
                // Stops the actors so the scope can finish.
                cancel_token.cancel();

                for document in &unframed[..2] {
                    assert_eq!(
                        document.headers["content-security-policy"],
                        base::CONTENT_SECURITY_POLICY
                    );
                    assert_eq!(document.headers["x-frame-options"], "SAMEORIGIN");
                }
                for document in &framed[..2] {
                    let csp = document.headers["content-security-policy"]
                        .to_str()
                        .unwrap();
                    assert!(csp.contains(&format!("; frame-ancestors {ANCESTOR}; ")));
                    assert_eq!(csp.matches("frame-ancestors").count(), 1);
                    // Browsers ignore this where the policy names ancestors. It keeps the
                    // document same-origin only if that policy is ever lost.
                    assert_eq!(document.headers["x-frame-options"], "SAMEORIGIN");
                }
                for api_response in [&unframed[2], &framed[2]] {
                    assert!(api_response.status.is_success(), "{}", api_response.status);
                    assert_eq!(api_response.headers["x-frame-options"], "SAMEORIGIN");
                    assert!(api_response
                        .headers
                        .get("content-security-policy")
                        .is_none());
                }
                Ok(())
            })
            .await
            .unwrap();
        });
    }

    /// What serving `request()` costs the sidecar through the production stack, compression
    /// aside. Served twice first, so the counted one meets a warm stack, as in a client's
    /// steady polling.
    #[cfg(feature = "gated-tests")]
    async fn served_request_allocations<R>(state: AppState, request: R) -> u64
    where
        R: Fn() -> axum::http::Request<axum::body::Body> + Send + 'static,
    {
        let sessions_dir = tempfile::tempdir().unwrap();
        let sessions_path = sessions_dir.path().to_path_buf();
        let serve = move || async move {
            let session_store = CachingSessionStore::new(
                MemorySessionStore::new(4),
                FileSessionStore::new(sessions_path),
            );
            let session_layer = SessionManagerLayer::new(session_store)
                .with_private(tower_sessions::cookie::Key::generate());
            let app = with_base_layers(
                api_router(state, Arc::default(), false).await,
                None,
                session_layer,
                cors_layer(None, None, Arc::default()),
                Arc::default(),
            );
            for _ in 0..2 {
                let response = app.clone().oneshot(request()).await.unwrap();
                assert!(response.status().is_success(), "{}", response.status());
            }
            let counted = request();
            let (response, allocations) =
                crate::alloc_count::count_allocations_async(app.clone().oneshot(counted)).await;
            assert!(response.unwrap().status().is_success());
            allocations
        };
        crate::sidecar::handle().run(serve).await.unwrap()
    }

    /// Goal: pin what one token-authenticated status poll costs the sidecar, the request a
    /// polling client such as a plugin makes every tick. Method: serve `POST /status` with a
    /// read-only bearer token through the real stack over an empty app state, and count.
    #[test]
    #[serial_test::serial(modes_file)]
    #[cfg(feature = "gated-tests")]
    fn a_status_poll_allocates_a_bounded_amount() {
        let (raw_token, stored) = read_only_token();
        let request = move || {
            let mut request = axum::http::Request::post("/status")
                .header(
                    axum::http::header::AUTHORIZATION,
                    format!("Bearer {raw_token}"),
                )
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from("{}"))
                .unwrap();
            request
                .extensions_mut()
                .insert(axum::extract::ConnectInfo(SocketAddr::from((
                    [127, 0, 0, 1],
                    40000,
                ))));
            request
        };
        let allocations = crate::rt::test_runtime(async {
            let cancel_token = CancellationToken::new();
            let mut allocations = 0;
            moro_local::async_scope!(|main_scope| -> Result<()> {
                let state = AppState {
                    token_handle: TokenHandle::with_tokens(vec![stored]),
                    ..empty_app_state(&cancel_token, main_scope).await
                };
                allocations = served_request_allocations(state, request).await;
                // Stops the actors so the scope can finish.
                cancel_token.cancel();
                Ok(())
            })
            .await
            .unwrap();
            allocations
        });
        // 210 with the shared layers on the router, where each request deep-cloned them.
        assert!(allocations <= 100, "{allocations} allocations");
    }

    #[test]
    fn test_validate_name_allows_unicode() {
        assert!(validate_name_string("Ünïcödé Nàmé").is_ok());
        assert!(validate_name_string("日本語").is_ok());
        assert!(validate_name_string("émojis 🎉").is_ok());
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn test_watch_passwd_file_clears_cache_on_mtime_change() {
        // Goal: verify that the watcher clears the in-memory session
        // cache when the password file's mtime changes (simulating a
        // CLI `--reset-password` against a running daemon). Runs on the
        // main runtime, since the watcher uses the rt facade.
        use std::collections::HashMap;
        use time::OffsetDateTime;
        use tower_sessions::session::Record;

        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let passwd_file = dir.path().join("passwd");
            std::fs::write(&passwd_file, b"original-hash").unwrap();
            // Initial mtime needs to be old enough that a rewrite below
            // produces a strictly different mtime even on filesystems with
            // 1s mtime resolution.
            crate::rt::sleep(Duration::from_millis(1100)).await;

            let store = MemorySessionStore::new(10);
            let mut record = Record {
                id: Id::default(),
                data: HashMap::default(),
                expiry_date: OffsetDateTime::now_utc() + time::Duration::hours(1),
            };
            store.create(&mut record).await.unwrap();
            let stored_id = record.id;
            assert!(
                store.load(&stored_id).await.unwrap().is_some(),
                "Session should exist before reset."
            );

            let cancel_token = CancellationToken::new();
            // rt::spawn is detached; the poll loop below plus the cancel token
            // synchronize the test without a join handle.
            crate::rt::spawn(watch_passwd_file(
                passwd_file.clone(),
                store.clone(),
                cancel_token.clone(),
                Duration::from_millis(50),
            ));
            // Let the watcher run its initial mtime read before we mutate
            // the file. Without this, the watcher's first read sees the
            // post-mutation mtime as its baseline and never detects a
            // change.
            crate::rt::sleep(Duration::from_millis(100)).await;

            // Simulate `coolercontrold --reset-password`: rewrite the file.
            std::fs::write(&passwd_file, b"default-hash").unwrap();

            // Poll until the watcher catches the change. Bound the wait so
            // a regression cannot hang the test runner.
            let mut cleared = false;
            for _ in 0..50 {
                crate::rt::sleep(Duration::from_millis(50)).await;
                if store.load(&stored_id).await.unwrap().is_none() {
                    cleared = true;
                    break;
                }
            }
            cancel_token.cancel();
            assert!(
                cleared,
                "Session cache should be cleared after password file mtime changes."
            );
        });
    }

    #[test]
    fn test_watch_passwd_file_no_clear_when_unchanged() {
        // Goal: verify that the watcher leaves the cache alone when
        // the password file is untouched, so we do not invalidate
        // sessions on every poll.
        use std::collections::HashMap;
        use time::OffsetDateTime;
        use tower_sessions::session::Record;

        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let passwd_file = dir.path().join("passwd");
            std::fs::write(&passwd_file, b"hash").unwrap();

            let store = MemorySessionStore::new(10);
            let mut record = Record {
                id: Id::default(),
                data: HashMap::default(),
                expiry_date: OffsetDateTime::now_utc() + time::Duration::hours(1),
            };
            store.create(&mut record).await.unwrap();
            let stored_id = record.id;

            let cancel_token = CancellationToken::new();
            crate::rt::spawn(watch_passwd_file(
                passwd_file,
                store.clone(),
                cancel_token.clone(),
                Duration::from_millis(20),
            ));

            // Let several poll cycles run without modifying the file.
            crate::rt::sleep(Duration::from_millis(150)).await;
            cancel_token.cancel();

            assert!(
                store.load(&stored_id).await.unwrap().is_some(),
                "Session should still be present when password file is unchanged."
            );
        });
    }

    /// The spec's name patterns are what clients and Schemathesis read; the validators are what
    /// the daemon runs. These properties keep the two describing the same names.
    // Random inputs differ per run, so these run in CI only, not in distro builds.
    #[cfg(feature = "gated-tests")]
    mod name_pattern_properties {
        use super::*;
        use proptest::prelude::*;
        use regex::Regex;
        use std::sync::LazyLock;

        static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(NAME_PATTERN).unwrap());
        static TRIMMED: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(TRIMMED_NAME_PATTERN).unwrap());

        /// Strings rich in the characters the rules care about: controls, bidi and line
        /// separators, whitespace, multibyte letters, and plain ASCII.
        fn any_name_like() -> impl Strategy<Value = String> {
            let interesting = prop::sample::select(vec![
                '\0', '\t', '\n', '\u{1b}', '\u{7f}', '\u{85}', '\u{9b}', '\u{a0}', '\u{2028}',
                '\u{2029}', '\u{202a}', '\u{202e}', '\u{2066}', '\u{2069}', '\u{3000}', ' ', 'a',
                'Z', '7', '-', '水', 'ü', '🎉', '\u{1c}', '\u{feff}', '\u{1680}', '\u{2000}',
            ]);
            prop::collection::vec(prop_oneof![3 => interesting, 1 => any::<char>()], 0..56)
                .prop_map(|chars| chars.into_iter().collect())
        }

        proptest! {
            #![proptest_config(crate::property::config())]

            /// Goal: the spec accepts a name exactly when `validate_name_string` does.
            /// Method: compare the pattern and length bounds with the validator on generated names.
            #[test]
            fn name_pattern_matches_the_validator(name in any_name_like()) {
                let spec_accepts = NAME.is_match(&name)
                    && (1..=MAX_NAME_CHARS).contains(&name.chars().count());

                prop_assert_eq!(spec_accepts, validate_name_string(&name).is_ok());
            }

            /// Goal: for a trimmed field, the spec accepts a value exactly when the trimmed
            /// value passes `validate_name_string`, length included.
            /// Method: compare the pattern with the validator on generated, then trimmed, names.
            #[test]
            fn trimmed_pattern_matches_the_validator(name in any_name_like()) {
                prop_assert_eq!(
                    TRIMMED.is_match(&name),
                    validate_name_string(name.trim()).is_ok()
                );
            }
        }
    }
}
