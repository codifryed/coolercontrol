// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The client against a small server with a self-signed certificate, as the daemon has.

#![cfg(feature = "gated-tests")]

use coolercontrol_client::api::{ApiError, DaemonClient};
use coolercontrol_client::connection::Connection;
use coolercontrol_client::tls::fingerprint;
use coolercontrol_client::ui_settings::UiSettings;
use rustls::pki_types::PrivateKeyDer;
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, Ipv4Addr, TcpListener, UdpSocket};
use std::ops::Not;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

struct Server {
    port: u16,
    fingerprint: String,
}

/// Answers each connection with `respond(request line and headers)`, then closes it unless the
/// answer is an event stream, which stays open.
fn serve(respond: fn(&str) -> String) -> Server {
    let certified = rcgen::generate_simple_self_signed(["daemon.test".to_owned()]).unwrap();
    let key = PrivateKeyDer::Pkcs8(certified.signing_key.serialize_der().into());
    let certificate = certified.cert.der().clone();
    let print = fingerprint(&certificate);
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = Arc::new(
        ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate], key)
            .unwrap(),
    );
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for tcp in listener.incoming().map_while(Result::ok) {
            let config = Arc::clone(&config);
            thread::spawn(move || {
                let tls = ServerConnection::new(config).unwrap();
                let mut reader = BufReader::new(StreamOwned::new(tls, tcp));
                let mut head = String::new();
                while head.ends_with("\r\n\r\n").not() {
                    // A refused certificate ends the connection here.
                    if matches!(reader.read_line(&mut head), Ok(1..)).not() {
                        return;
                    }
                }
                let answer = respond(&head);
                let stream = reader.get_mut();
                stream.write_all(answer.as_bytes()).unwrap();
                stream.flush().unwrap();
                if answer.contains("text/event-stream") {
                    thread::sleep(Duration::from_mins(1));
                }
                stream.conn.send_close_notify();
                let _ = stream.flush();
            });
        }
    });
    Server {
        port,
        fingerprint: print,
    }
}

fn json(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn health_with_token(head: &str) -> String {
    if head
        .to_lowercase()
        .contains("authorization: bearer cc_test")
    {
        json(
            "200 OK",
            r#"{"status":"ok","details":{"version":"5.2.1","errors":2,"warnings":0}}"#,
        )
    } else {
        json("401 Unauthorized", "{}")
    }
}

/// An address of this machine that is not loopback, so the trust rules treat it as remote. Nothing
/// is sent.
fn own_address() -> IpAddr {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
    socket
        .connect((Ipv4Addr::new(192, 0, 2, 1), 9))
        .expect("this machine has a network address");
    let ip = socket.local_addr().unwrap().ip();
    assert!(ip.is_loopback().not() && ip.is_unspecified().not(), "{ip}");
    ip
}

fn connection(host: &str, server: &Server) -> Connection {
    Connection {
        host: host.to_owned(),
        port: server.port,
        ..Connection::default()
    }
}

fn client_for(connection: &Connection, pin: Option<String>) -> DaemonClient {
    DaemonClient::new(connection, pin, Some("cc_test".to_owned()))
}

#[test]
fn loopback_accepts_a_self_signed_certificate() {
    let server = serve(health_with_token);
    let client = client_for(&connection("127.0.0.1", &server), None);
    let health = client.health().unwrap();
    assert_eq!(health.details.version, "5.2.1");
    assert_eq!(health.details.errors, 2);
}

#[test]
fn strict_validation_refuses_it_even_on_loopback() {
    let server = serve(health_with_token);
    let strict = Connection {
        strict_tls: true,
        ..connection("127.0.0.1", &server)
    };
    let pin = Some(server.fingerprint.clone());
    let client = client_for(&strict, pin);
    assert_eq!(client.health(), Err(ApiError::UntrustedCertificate));
}

#[test]
fn a_remote_daemon_needs_its_pinned_certificate() {
    let server = serve(health_with_token);
    let remote = connection(&own_address().to_string(), &server);
    let health = |pin: Option<String>| client_for(&remote, pin).health();
    assert!(health(Some(server.fingerprint.clone())).is_ok());
    assert_eq!(health(None), Err(ApiError::UntrustedCertificate));
    assert_eq!(
        health(Some(fingerprint(b"another certificate"))),
        Err(ApiError::UntrustedCertificate)
    );
}

#[test]
fn a_rejected_token_is_told_apart_from_other_refusals() {
    let server = serve(health_with_token);
    let local = connection("127.0.0.1", &server);
    let client = DaemonClient::new(&local, None, Some("cc_old".to_owned()));
    assert_eq!(client.health(), Err(ApiError::Unauthorized));

    let server = serve(|_| json("404 Not Found", "{}"));
    let client = client_for(&connection("127.0.0.1", &server), None);
    assert_eq!(client.activate_mode("x"), Err(ApiError::Refused(404)));
}

#[test]
fn a_daemon_without_saved_ui_settings_has_the_defaults() {
    let server = serve(|_| json("200 OK", ""));
    let client = client_for(&connection("127.0.0.1", &server), None);
    assert_eq!(client.ui_settings(), Ok(UiSettings::default()));
}

#[test]
fn nothing_listening_is_unreachable() {
    let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let nobody = Connection {
        host: "127.0.0.1".to_owned(),
        port,
        ..Connection::default()
    };
    let result = client_for(&nobody, None).health();
    assert!(
        matches!(result, Err(ApiError::Unreachable(_))),
        "{result:?}"
    );
}

#[test]
fn disconnect_ends_a_waiting_event_stream() {
    let server = serve(|_| {
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\nevent: mode\ndata: {}\n\n"
            .to_owned()
    });
    let client = client_for(&connection("127.0.0.1", &server), None);
    let mut events = client.events("modes").unwrap();
    assert_eq!(events.next_event().unwrap().unwrap().name, "mode");
    let started = Instant::now();
    let waiting = thread::spawn(move || events.next_event());
    thread::sleep(Duration::from_millis(100));
    client.disconnect();
    assert!(matches!(waiting.join().unwrap(), Ok(Some(_))).not());
    assert!(started.elapsed() < Duration::from_secs(10));
}
