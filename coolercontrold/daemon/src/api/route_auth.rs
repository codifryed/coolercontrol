// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Pins the auth of every documented operation to the `security` its spec declares.
//!
//! A route attaches its auth middleware apart from its `OpenAPI` metadata, so the two can
//! drift: a route could be served with no auth at all, or refuse the credential its spec tells
//! clients to send. Each operation in the spec is called with every kind of credential through
//! the real route table, and the status must match the tier its declaration implies. A new
//! public operation fails here until it is added to `PUBLIC_OPERATIONS` on purpose.
//!
//! Auth answers before any handler runs, so the state is all detached handles. A request that
//! passes auth reaches a handler whose actor is gone and fails there, which is any status but
//! 401 or 403.

use std::ops::Not;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::{Extension, Router};
use chrono::Local;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use tower_sessions::{Session, SessionManagerLayer};

use crate::api::actor::{
    AlertHandle, AuthHandle, BackupHandle, CalibrationHandle, CustomSensorHandle, DetectHandle,
    DeviceHandle, DeviceHealthHandle, FunctionHandle, HardwareReportHandle, HealthHandle,
    ModeHandle, PluginHandle, ProfileHandle, SettingHandle, StatsHandle, StatusHandle,
    StressTestHandle, TokenHandle,
};
use crate::api::session_store::MemorySessionStore;
use crate::api::{auth, finish_api_release, openapi_spec, router, AppState};
use crate::auth::token::{self, StoredToken};
use crate::events::amd_gpu_overdrive::AmdGpuOverdriveHandle;
use crate::events::notifier::NotificationHandle;
use crate::events::system_event::SystemEventHandle;
use crate::logger::LogBufHandle;

/// Operations anyone may call. The handshake lets clients find the daemon; the plugin
/// library is loaded from inside plugin iframes, which carry no credentials.
const PUBLIC_OPERATIONS: [(&str, &str); 2] = [
    ("GET", "/handshake"),
    ("GET", "/plugins/lib/cc-plugin-lib.js"),
];

/// Operations that take only the admin password. Their throttling and verdicts have their
/// own tests in `auth` and `auth_throttle`.
const PASSWORD_OPERATIONS: [(&str, &str); 1] = [("POST", "/login")];

/// Bearer operations on a mutating method that take a read token: each computes and stores
/// nothing, and uses `POST` only to carry a query body.
const READ_TIER_WRITES: [(&str, &str); 3] = [
    ("POST", "/status"),
    ("POST", "/profiles/generate"),
    (
        "POST",
        "/calibrations/{device_uid}/channels/{channel_name}/map",
    ),
];

/// Bearer `GET` operations that want a write token: the stress-test API is write tier
/// throughout, reads included. Its reads only serve someone who can start a test, so a
/// read-only token gains nothing from them.
const WRITE_TIER_READS: [(&str, &str); 3] = [
    ("GET", "/stress-test"),
    ("GET", "/stress-test/drives"),
    ("GET", "/stress-test/gpus"),
];

/// Operations whose handler acts on the test process itself, so only the credentials they
/// must refuse are sent. `/shutdown` signals the process.
const UNCALLABLE_OPERATIONS: [(&str, &str); 1] = [("POST", "/shutdown")];

/// Marks a request for `grant_marked_admin`, standing in for a logged in session cookie.
const ADMIN_SESSION_HEADER: &str = "x-test-admin-session";

/// What an operation must accept, derived from its spec declaration and method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tier {
    Public,
    Password,
    /// A logged in session only. Tokens are refused.
    Session,
    /// A logged in session plus the current password, which the handler checks itself.
    SessionAndPassword,
    /// A session, or any valid token.
    Read,
    /// A session, or a token with write access.
    Write,
}

#[derive(Debug, Clone, Copy)]
enum Credential {
    Nothing,
    UnknownToken,
    ReadToken,
    WriteToken,
    AdminSession,
}

const CREDENTIALS: [Credential; 5] = [
    Credential::Nothing,
    Credential::UnknownToken,
    Credential::ReadToken,
    Credential::WriteToken,
    Credential::AdminSession,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Unauthenticated,
    Forbidden,
    Passed,
}

struct Operation {
    method: Method,
    path: String,
    tier: Tier,
    /// Never let a request reach the handler.
    uncallable: bool,
}

struct Tokens {
    read: String,
    write: String,
}

/// Goal: every documented operation enforces the auth its spec declares, for every kind of
/// credential. Method: derive each operation's tier from the spec, call it through the real
/// route table with each credential, and collect every mismatch so one run lists them all.
#[test]
fn every_operation_enforces_its_declared_auth() {
    crate::rt::test_runtime(async {
        let operations = documented_operations();
        assert!(operations.len() > 100, "the spec lost its operations");
        let tokens = Tokens {
            read: token::generate_token(),
            write: token::generate_token(),
        };
        let app = test_app(&tokens);
        let mut mismatches = Vec::with_capacity(operations.len());
        for operation in &operations {
            for credential in CREDENTIALS {
                let Some(expected) = expected_verdict(operation.tier, credential) else {
                    continue;
                };
                if operation.uncallable && expected == Verdict::Passed {
                    continue;
                }
                let request = build_request(operation, credential, &tokens);
                let status = app.clone().oneshot(request).await.unwrap().status();
                let actual = verdict(status);
                if actual != expected {
                    mismatches.push(format!(
                        "{} {} ({:?}) with {credential:?}: expected {expected:?}, got {status}",
                        operation.method, operation.path, operation.tier,
                    ));
                }
            }
        }
        assert!(
            mismatches.is_empty(),
            "{} auth mismatches:\n{}",
            mismatches.len(),
            mismatches.join("\n")
        );
    });
}

/// Goal: the allowlists name only operations the spec still has with the same declaration.
/// Method: an entry whose operation was removed or moved to another tier fails here, so the
/// lists cannot keep stale exemptions.
#[test]
fn allowlists_match_the_spec() {
    let operations = documented_operations();
    let tier_of = |method: &str, path: &str| {
        operations
            .iter()
            .find(|op| op.method.as_str() == method && op.path == path)
            .map(|op| op.tier)
    };
    for (method, path) in PUBLIC_OPERATIONS {
        assert_eq!(tier_of(method, path), Some(Tier::Public), "{method} {path}");
    }
    for (method, path) in PASSWORD_OPERATIONS {
        assert_eq!(
            tier_of(method, path),
            Some(Tier::Password),
            "{method} {path}"
        );
    }
    for (method, path) in READ_TIER_WRITES {
        assert_ne!(method, "GET", "{path} is read tier anyway");
        assert_eq!(tier_of(method, path), Some(Tier::Read), "{method} {path}");
    }
    for (method, path) in WRITE_TIER_READS {
        assert_eq!(method, "GET", "{path} is write tier anyway");
        assert_eq!(tier_of(method, path), Some(Tier::Write), "{method} {path}");
    }
    for (method, path) in UNCALLABLE_OPERATIONS {
        let tier = tier_of(method, path);
        assert!(tier.is_some(), "{method} {path} is not in the spec");
        assert_ne!(
            tier,
            Some(Tier::Public),
            "{method} {path} could never be tested"
        );
    }
}

/// Goal: the tier rules themselves. Method: a write token on a read route passes, a read token
/// on a write route is forbidden, and a token on a session route is refused outright.
#[test]
fn verdicts_follow_tiers() {
    assert_eq!(
        expected_verdict(Tier::Read, Credential::WriteToken),
        Some(Verdict::Passed)
    );
    assert_eq!(
        expected_verdict(Tier::Write, Credential::ReadToken),
        Some(Verdict::Forbidden)
    );
    assert_eq!(
        expected_verdict(Tier::Session, Credential::WriteToken),
        Some(Verdict::Unauthenticated)
    );
    assert_eq!(expected_verdict(Tier::Password, Credential::Nothing), None);
    assert_eq!(
        expected_verdict(Tier::SessionAndPassword, Credential::AdminSession),
        None
    );
    assert_eq!(verdict(StatusCode::INTERNAL_SERVER_ERROR), Verdict::Passed);
    assert_eq!(verdict(StatusCode::UNAUTHORIZED), Verdict::Unauthenticated);
    assert_eq!(verdict(StatusCode::FORBIDDEN), Verdict::Forbidden);
}

/// `None` where the test does not judge a pair: only an anonymous call to a public operation
/// says anything, password operations are covered by their own tests, and a session without
/// the password is refused by the handler, which says nothing about the auth layer.
fn expected_verdict(tier: Tier, credential: Credential) -> Option<Verdict> {
    let verdict = match (tier, credential) {
        (Tier::Public, Credential::Nothing) => Verdict::Passed,
        (Tier::Public | Tier::Password, _)
        | (Tier::SessionAndPassword, Credential::AdminSession) => return None,
        (_, Credential::Nothing | Credential::UnknownToken) => Verdict::Unauthenticated,
        (_, Credential::AdminSession) => Verdict::Passed,
        (
            Tier::Session | Tier::SessionAndPassword,
            Credential::ReadToken | Credential::WriteToken,
        ) => Verdict::Unauthenticated,
        (Tier::Read, Credential::ReadToken | Credential::WriteToken) => Verdict::Passed,
        (Tier::Write, Credential::ReadToken) => Verdict::Forbidden,
        (Tier::Write, Credential::WriteToken) => Verdict::Passed,
    };
    Some(verdict)
}

fn verdict(status: StatusCode) -> Verdict {
    match status {
        StatusCode::UNAUTHORIZED => Verdict::Unauthenticated,
        StatusCode::FORBIDDEN => Verdict::Forbidden,
        _ => Verdict::Passed,
    }
}

/// Every operation in the generated spec, with the tier its declaration implies.
fn documented_operations() -> Vec<Operation> {
    let spec = serde_json::to_value(openapi_spec()).unwrap();
    let paths = spec["paths"].as_object().expect("the spec has paths");
    let mut operations = Vec::with_capacity(paths.len() * 2);
    for (path, item) in paths {
        for (method, operation) in item.as_object().expect("a path item is an object") {
            let Ok(method) = method.to_uppercase().parse::<Method>() else {
                continue;
            };
            if operation.is_object().not() {
                continue;
            }
            let schemes = security_schemes(operation);
            let tier = declared_tier(&method, path, &schemes);
            let uncallable = is_listed(&UNCALLABLE_OPERATIONS, &method, path);
            operations.push(Operation {
                method,
                path: path.clone(),
                tier,
                uncallable,
            });
        }
    }
    operations
}

fn security_schemes(operation: &serde_json::Value) -> Vec<String> {
    let Some(requirements) = operation["security"].as_array() else {
        return Vec::new();
    };
    let mut schemes: Vec<String> = requirements
        .iter()
        .filter_map(serde_json::Value::as_object)
        .flat_map(|requirement| requirement.keys().cloned())
        .collect();
    schemes.sort_unstable();
    schemes.dedup();
    schemes
}

/// A bearer route is read tier for `GET` and write tier for everything else, unless listed.
fn declared_tier(method: &Method, path: &str, schemes: &[String]) -> Tier {
    if schemes.is_empty() {
        assert!(
            is_listed(&PUBLIC_OPERATIONS, method, path),
            "{method} {path} declares no security. Add auth, or list it in PUBLIC_OPERATIONS."
        );
        return Tier::Public;
    }
    if schemes == ["BasicAuth"] {
        assert!(
            is_listed(&PASSWORD_OPERATIONS, method, path),
            "{method} {path} takes only a password. List it in PASSWORD_OPERATIONS."
        );
        return Tier::Password;
    }
    assert!(
        schemes.iter().any(|scheme| scheme == "CookieAuth"),
        "{method} {path} does not accept a session: {schemes:?}"
    );
    let has = |name: &str| schemes.iter().any(|scheme| scheme == name);
    if has("BearerAuth").not() {
        if has("BasicAuth") {
            return Tier::SessionAndPassword;
        }
        return Tier::Session;
    }
    if is_listed(&READ_TIER_WRITES, method, path) {
        return Tier::Read;
    }
    if is_listed(&WRITE_TIER_READS, method, path) {
        return Tier::Write;
    }
    if method == Method::GET {
        Tier::Read
    } else {
        Tier::Write
    }
}

fn is_listed(list: &[(&str, &str)], method: &Method, path: &str) -> bool {
    list.iter().any(|(listed_method, listed_path)| {
        *listed_method == method.as_str() && *listed_path == path
    })
}

fn build_request(operation: &Operation, credential: Credential, tokens: &Tokens) -> Request {
    let mut builder = Request::builder()
        .method(operation.method.clone())
        .uri(concrete_path(&operation.path));
    match credential {
        Credential::Nothing => {}
        Credential::UnknownToken => {
            builder = builder.header(header::AUTHORIZATION, "Bearer cc_not-a-known-token");
        }
        Credential::ReadToken => {
            let value = format!("Bearer {}", tokens.read);
            builder = builder.header(header::AUTHORIZATION, value);
        }
        Credential::WriteToken => {
            let value = format!("Bearer {}", tokens.write);
            builder = builder.header(header::AUTHORIZATION, value);
        }
        Credential::AdminSession => {
            builder = builder.header(ADMIN_SESSION_HEADER, "1");
        }
    }
    builder.body(Body::empty()).unwrap()
}

/// Fills each `{param}` with a placeholder, so the request matches the route.
fn concrete_path(template: &str) -> String {
    let mut path = String::with_capacity(template.len());
    let mut in_param = false;
    for character in template.chars() {
        match character {
            '{' => {
                in_param = true;
                path.push('x');
            }
            '}' => in_param = false,
            _ if in_param => {}
            _ => path.push(character),
        }
    }
    assert!(path.contains('{').not());
    path
}

/// The documented routes with the layers auth reads: the token store and the session.
fn test_app(tokens: &Tokens) -> Router {
    let token_handle = TokenHandle::with_tokens(vec![
        stored_token(&tokens.read, false),
        stored_token(&tokens.write, true),
    ]);
    let routes = router::documented_routes().with_state(detached_state(token_handle.clone()));
    finish_api_release(routes)
        .layer(middleware::from_fn(grant_marked_admin))
        .layer(SessionManagerLayer::new(MemorySessionStore::new(16)))
        .layer(Extension(token_handle))
}

async fn grant_marked_admin(session: Session, request: Request, next: Next) -> Response {
    if request.headers().contains_key(ADMIN_SESSION_HEADER) {
        auth::grant_admin_session(&session).await;
    }
    next.run(request).await
}

/// A token stored since 5.0.0. The digest alone matches it, so the slow hash is skipped.
fn stored_token(raw: &str, write_access: bool) -> StoredToken {
    StoredToken {
        id: uuid::Uuid::new_v4().to_string(),
        label: "Route Auth Test".to_string(),
        hash: String::new(),
        digest: Some(token::digest_token(raw)),
        created_at: Local::now(),
        expires_at: None,
        last_used: None,
        write_access,
    }
}

fn detached_state(token_handle: TokenHandle) -> AppState {
    let cancel_token = CancellationToken::new();
    AppState {
        health: HealthHandle::detached(),
        detect_handle: DetectHandle::detached(),
        hardware_report_handle: HardwareReportHandle::detached(),
        backup_handle: BackupHandle::detached(),
        auth_handle: AuthHandle::detached(),
        token_handle,
        device_handle: DeviceHandle::detached(),
        status_handle: StatusHandle::detached(),
        stats_handle: StatsHandle::detached(),
        profile_handle: ProfileHandle::detached(),
        function_handle: FunctionHandle::detached(),
        custom_sensor_handle: CustomSensorHandle::detached(),
        mode_handle: ModeHandle::detached(),
        setting_handle: SettingHandle::detached(),
        alert_handle: AlertHandle::detached(),
        device_health_handle: DeviceHealthHandle::detached(),
        calibration_handle: CalibrationHandle::detached(),
        plugin_handle: PluginHandle::detached(),
        stress_test_handle: StressTestHandle::detached(),
        log_buf_handle: LogBufHandle::detached(),
        notification_handle: NotificationHandle::new(cancel_token.clone()),
        system_event_handle: SystemEventHandle::new(cancel_token.clone()),
        amd_gpu_overdrive_handle: AmdGpuOverdriveHandle::new(cancel_token),
        power_profiles: crate::listeners::power_profile::PowerProfiles::default(),
        frame_policy: crate::api::frame_policy::FramePolicy::default(),
    }
}
