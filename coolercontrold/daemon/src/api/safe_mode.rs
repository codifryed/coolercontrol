// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The safe mode write guard. While a control config file is invalid the daemon
//! applies nothing and saves nothing, so every request that could change settings
//! or drive a device is refused here, before it reaches a handler.
//!
//! Refusal is the default: a new route is closed in safe mode until it is listed.

use axum::extract::Request;
use axum::http::Method;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use std::sync::LazyLock;

use super::router::is_grpc_content_type;
use super::CCError;
use crate::grpc_api;

/// What still works besides reads: signing in and out, credentials, acknowledging
/// log issues, restarting the daemon, restoring a backup at the next start, and the
/// status poll, which is a read sent by POST.
const ALLOWED_PATHS: [&str; 9] = [
    "/login",
    "/logout",
    "/verify-session",
    "/set-passwd",
    "/tokens",
    "/acknowledge",
    "/shutdown",
    "/backups/restore",
    "/status",
];

/// Deleting one access token.
const ALLOWED_PREFIX: &str = "/tokens/";

const REFUSAL: &str = "The daemon is in safe mode because a configuration file is invalid. \
    Nothing can be changed until the file is repaired and the daemon restarted.";

/// What ends a gRPC service's route pattern, after its path prefix.
const GRPC_ROUTE_WILDCARD: &str = "{*method}";

/// The path prefixes of the mounted gRPC services, such as `/package.Service/`.
static GRPC_PREFIXES: LazyLock<[String; 2]> = LazyLock::new(|| {
    [
        grpc_api::device_service_route(),
        grpc_api::health_service_route(),
    ]
    .map(|route| grpc_prefix(&route))
});

fn grpc_prefix(route: &str) -> String {
    let prefix = route.trim_end_matches(GRPC_ROUTE_WILDCARD);
    // Without its wildcard cut off, or cut down to "/", the prefix would match nothing
    // or everything.
    assert!(prefix.len() < route.len());
    assert!(prefix.len() > 2);
    assert!(prefix.ends_with('/'));
    prefix.to_string()
}

/// Whether safe mode lets the request through. The gRPC surface is read-only as a
/// whole, and it is all POST. The content type is the client's to choose, so a gRPC
/// request is one whose path is also on a gRPC service.
pub fn allows(method: &Method, path: &str, is_grpc: bool) -> bool {
    if method == Method::GET || method == Method::HEAD || method == Method::OPTIONS {
        return true;
    }
    if is_grpc && is_grpc_path(path) {
        return true;
    }
    ALLOWED_PATHS.contains(&path) || path.starts_with(ALLOWED_PREFIX)
}

fn is_grpc_path(path: &str) -> bool {
    GRPC_PREFIXES
        .iter()
        .any(|prefix| path.starts_with(prefix.as_str()))
}

/// Layered onto the routes only when the daemon started in safe mode.
pub async fn guard(request: Request, next: Next) -> Response {
    let is_grpc = is_grpc_content_type(request.headers());
    if allows(request.method(), request.uri().path(), is_grpc) {
        return next.run(request).await;
    }
    CCError::ConfigFileInvalid {
        msg: REFUSAL.to_string(),
    }
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{header, StatusCode};
    use axum::routing::{delete, post, put};
    use axum::Router;
    use std::ops::Not;
    use tower::ServiceExt;

    /// Goal: reads and the listed routes pass; everything that changes settings or
    /// drives a device is refused, including routes nobody listed. Method: ask the
    /// predicate about one request of each kind.
    #[test]
    fn allows_reads_and_listed_routes_only() {
        for method in [Method::GET, Method::HEAD, Method::OPTIONS] {
            assert!(allows(&method, "/profiles", false), "{method}");
        }
        for path in ALLOWED_PATHS {
            assert!(allows(&Method::POST, path, false), "{path}");
        }
        assert!(allows(&Method::DELETE, "/tokens/abc", false));

        let refused = [
            (Method::POST, "/profiles"),
            (Method::PUT, "/devices/uid/settings/fan1/manual"),
            (Method::PATCH, "/settings"),
            (Method::PUT, "/settings/ui"),
            (Method::POST, "/modes-active/uid"),
            (Method::POST, "/alerts"),
            (Method::POST, "/calibrations/uid/channels/fan1/start"),
            (Method::POST, "/stress-test/cpu"),
            (Method::POST, "/plugins/id/start"),
            (Method::DELETE, "/stats"),
            (Method::POST, "/a-route-added-later"),
            // Only the exact paths are open, not what merely starts like one.
            (Method::POST, "/status-like"),
            (Method::POST, "/tokensx"),
        ];
        for (method, path) in refused {
            assert!(allows(&method, path, false).not(), "{method} {path}");
        }
    }

    /// Goal: gRPC is let through by its path, never by its content type alone, which
    /// any client can set on a REST write. Method: ask the predicate about the mounted
    /// service paths and about REST writes, with and without the gRPC content type.
    #[test]
    fn allows_grpc_by_path_not_by_content_type() {
        let device = grpc_api::device_service_route().replace(GRPC_ROUTE_WILDCARD, "Status");
        let health = grpc_api::health_service_route().replace(GRPC_ROUTE_WILDCARD, "Check");
        for path in [&device, &health] {
            assert!(path.contains('{').not(), "{path}");
            assert!(allows(&Method::POST, path, true), "{path}");
            assert!(allows(&Method::POST, path, false).not(), "{path}");
        }

        let refused = [
            (Method::POST, "/calibrations/uid/channels/fan1/start"),
            (Method::PUT, "/calibrations/uid/channels/fan1/reset"),
            (Method::POST, "/modes-active/uid"),
            (Method::POST, "/plugins/id/start"),
            (Method::DELETE, "/stats"),
            (Method::DELETE, "/profiles/uid"),
            // Not a mounted service, and a service name without its slash.
            (Method::POST, "/coolercontrol.Device/Status"),
            (Method::POST, device.trim_end_matches("/Status")),
        ];
        for (method, path) in refused {
            assert!(allows(&method, path, true).not(), "{method} {path}");
        }
        // The listed routes do not depend on the content type.
        assert!(allows(&Method::POST, "/status", true));
    }

    /// Goal: a refused request never reaches its handler and answers 503; an allowed
    /// one is served. Method: put the guard on a small router and send both kinds.
    #[test]
    fn guard_refuses_writes_before_the_handler() {
        crate::rt::test_runtime(async {
            let app = Router::new()
                .route("/profiles", post(|| async { StatusCode::OK }))
                .route("/settings/ui", put(|| async { StatusCode::OK }))
                .route("/stats", delete(|| async { StatusCode::OK }))
                .route(
                    "/status",
                    post(|| async { StatusCode::OK }).get(|| async { StatusCode::OK }),
                )
                .route_layer(axum::middleware::from_fn(guard));
            let send = |method: Method, path: &'static str| {
                let request = Request::builder()
                    .method(method)
                    .uri(path)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::empty())
                    .unwrap();
                app.clone().oneshot(request)
            };

            for (method, path) in [
                (Method::POST, "/profiles"),
                (Method::PUT, "/settings/ui"),
                (Method::DELETE, "/stats"),
            ] {
                let response = send(method, path).await.unwrap();
                assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
            }
            for method in [Method::POST, Method::GET] {
                let response = send(method, "/status").await.unwrap();
                assert_eq!(response.status(), StatusCode::OK);
            }
        });
    }
}
