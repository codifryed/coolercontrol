// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! HTTP and HTTPS on the same port, told apart by the first byte of each connection.
//!
//! Hand-rolled because axum-server-dual-protocol's last release (0.7.0) targets axum-server 0.7.

use crate::api::peer;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::uri::{Authority, PathAndQuery};
use axum::http::{header, Request, Response, StatusCode};
use axum::middleware::AddExtension;
use axum::Extension;
use axum_server::accept::Accept;
use axum_server::tls::TlsService;
use axum_server::tls_rustls::{RustlsAcceptor, RustlsConfig};
use futures_util::future::BoxFuture;
use hyper::body::Incoming;
use log::trace;
use pin_project_lite::pin_project;
use std::future::Future;
use std::io::{self, ErrorKind};
use std::net::SocketAddr;
use std::ops::Not;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
use tower::{Layer, Service};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Http,
    Https,
}

#[derive(Clone)]
pub struct DualProtocolAcceptor {
    rustls_acceptor: RustlsAcceptor,
}

impl DualProtocolAcceptor {
    pub fn new(config: RustlsConfig) -> Self {
        Self {
            rustls_acceptor: RustlsAcceptor::new(config),
        }
    }
}

impl<I, S> Accept<I, S> for DualProtocolAcceptor
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    S: Send + 'static,
{
    type Stream = DualProtocolStream<I>;
    type Service = DualProtocolService<S>;
    type Future = BoxFuture<'static, io::Result<(Self::Stream, Self::Service)>>;

    fn accept(&self, stream: I, service: S) -> Self::Future {
        let acceptor = self.rustls_acceptor.clone();

        Box::pin(async move {
            let mut peekable = PeekableStream::new(stream);

            let first_byte = peekable.peek_first_byte().await?;
            let protocol = if is_tls_handshake(first_byte) {
                Protocol::Https
            } else {
                Protocol::Http
            };

            trace!("Detected protocol: {protocol:?} (first byte: 0x{first_byte:02x})");

            match protocol {
                Protocol::Https => {
                    let (tls_stream, service) = acceptor.accept(peekable, service).await?;
                    let service = DualProtocolService::Tls(Extension(protocol).layer(service));
                    Ok((DualProtocolStream::Tls { inner: tls_stream }, service))
                }
                Protocol::Http => {
                    let service = DualProtocolService::Plain(Extension(protocol).layer(service));
                    Ok((DualProtocolStream::Plain { inner: peekable }, service))
                }
            }
        })
    }
}

/// The service for one connection. The TLS acceptor wraps the service it is given, so each
/// protocol hands back its own type. Both only add extensions before calling the same inner
/// service, so they share its future and need no boxing.
#[derive(Clone)]
pub enum DualProtocolService<S> {
    Tls(AddExtension<TlsService<S>, Protocol>),
    Plain(AddExtension<S, Protocol>),
}

impl<S> Service<Request<Incoming>> for DualProtocolService<S>
where
    S: Service<Request<Incoming>>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        match self {
            Self::Tls(service) => service.poll_ready(cx),
            Self::Plain(service) => service.poll_ready(cx),
        }
    }

    fn call(&mut self, request: Request<Incoming>) -> Self::Future {
        match self {
            Self::Tls(service) => service.call(request),
            Self::Plain(service) => service.call(request),
        }
    }
}

/// TLS handshakes start with a `ContentType` byte, where 0x16 (22) indicates a Handshake.
#[inline]
fn is_tls_handshake(first_byte: u8) -> bool {
    first_byte == 0x16
}

pin_project! {
    #[project = DualProtocolStreamProj]
    pub enum DualProtocolStream<I> {
        Plain {
            #[pin]
            inner: PeekableStream<I>,
        },
        Tls {
            #[pin]
            inner: tokio_rustls::server::TlsStream<PeekableStream<I>>,
        },
    }
}

impl<I> AsyncRead for DualProtocolStream<I>
where
    I: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.project() {
            DualProtocolStreamProj::Plain { inner } => inner.poll_read(cx, buf),
            DualProtocolStreamProj::Tls { inner } => inner.poll_read(cx, buf),
        }
    }
}

impl<I> AsyncWrite for DualProtocolStream<I>
where
    I: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.project() {
            DualProtocolStreamProj::Plain { inner } => inner.poll_write(cx, buf),
            DualProtocolStreamProj::Tls { inner } => inner.poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.project() {
            DualProtocolStreamProj::Plain { inner } => inner.poll_flush(cx),
            DualProtocolStreamProj::Tls { inner } => inner.poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.project() {
            DualProtocolStreamProj::Plain { inner } => inner.poll_shutdown(cx),
            DualProtocolStreamProj::Tls { inner } => inner.poll_shutdown(cx),
        }
    }
}

pin_project! {
    pub struct PeekableStream<I> {
        #[pin]
        inner: I,
        peeked_byte: Option<u8>,
        buf: [u8; 1],
    }
}

impl<I> PeekableStream<I>
where
    I: AsyncRead + Unpin,
{
    fn new(inner: I) -> Self {
        Self {
            inner,
            peeked_byte: None,
            buf: [0],
        }
    }

    async fn peek_first_byte(&mut self) -> io::Result<u8> {
        if let Some(byte) = self.peeked_byte {
            return Ok(byte);
        }

        let n = self.inner.read(&mut self.buf).await?;
        if n == 0 {
            return Err(io::Error::new(
                ErrorKind::UnexpectedEof,
                "connection closed",
            ));
        }

        self.peeked_byte = Some(self.buf[0]);
        Ok(self.buf[0])
    }
}

impl<I> AsyncRead for PeekableStream<I>
where
    I: AsyncRead + Unpin,
{
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.project();

        if let Some(byte) = this.peeked_byte.take() {
            buf.put_slice(&[byte]);
            return Poll::Ready(Ok(()));
        }

        this.inner.poll_read(cx, buf)
    }
}

impl<I> AsyncWrite for PeekableStream<I>
where
    I: AsyncWrite + Unpin,
{
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.project().inner.poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.project().inner.poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.project().inner.poll_shutdown(cx)
    }
}

#[derive(Clone)]
pub struct HttpsRedirectLayer {
    pub port: u16,
    pub allow_unencrypted: bool,
    pub protocol_header: Option<String>,
}

impl<S> Layer<S> for HttpsRedirectLayer {
    type Service = HttpsRedirectService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        HttpsRedirectService {
            inner,
            port: self.port,
            allow_unencrypted: self.allow_unencrypted,
            protocol_header: self.protocol_header.clone(),
        }
    }
}

#[derive(Clone)]
pub struct HttpsRedirectService<S> {
    inner: S,
    port: u16,
    allow_unencrypted: bool,
    protocol_header: Option<String>,
}

impl<S> Service<Request<Body>> for HttpsRedirectService<S>
where
    S: Service<Request<Body>, Response = Response<Body>> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = Response<Body>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<Body>) -> Self::Future {
        let mut inner = self.inner.clone();
        let port = self.port;
        let allow_unencrypted = self.allow_unencrypted;
        let protocol_header = self.protocol_header.clone();

        Box::pin(async move {
            let is_https = req
                .extensions()
                .get::<Protocol>()
                .is_some_and(|p| *p == Protocol::Https);

            if is_https {
                return inner.call(req).await;
            }

            let path = req.uri().path();
            // SSE stays reachable over HTTP for older desktop apps and Docker setups.
            if path.starts_with("/health") || path.starts_with("/sse") {
                return inner.call(req).await;
            }

            if let Some(connect_info) = req.extensions().get::<ConnectInfo<SocketAddr>>() {
                if peer::is_loopback(connect_info.0.ip()) {
                    return inner.call(req).await;
                }
            }

            if let Some(ref header_name) = protocol_header {
                if let Some(proto) = req.headers().get(header_name) {
                    if proto
                        .to_str()
                        .is_ok_and(|p| p.eq_ignore_ascii_case("https"))
                    {
                        return inner.call(req).await;
                    }
                }
            }

            if allow_unencrypted {
                return inner.call(req).await;
            }

            let redirect_uri = redirect_location(
                request_authority(&req).as_ref(),
                port,
                req.uri().path_and_query().map_or("/", PathAndQuery::as_str),
            );

            let response = Response::builder()
                .status(StatusCode::MOVED_PERMANENTLY)
                .header(header::LOCATION, redirect_uri)
                .body(Body::empty())
                .unwrap();

            Ok(response)
        })
    }
}

/// HTTP/2 carries the authority in the URI, not in `Host`. An unparseable or host-less value
/// counts as absent.
fn request_authority(req: &Request<Body>) -> Option<Authority> {
    let has_host = |authority: &Authority| authority.host().is_empty().not();
    req.headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<Authority>().ok())
        .filter(has_host)
        .or_else(|| req.uri().authority().filter(|a| has_host(a)).cloned())
}

/// The host is taken from a parsed authority rather than split on `:`, because an IPv6
/// literal such as `[::1]:11987` is itself full of colons. `Authority::host` keeps the
/// brackets, which the URL needs.
fn redirect_location(authority: Option<&Authority>, port: u16, path_and_query: &str) -> String {
    let host = authority.map_or("localhost", Authority::host);
    debug_assert!(host.is_empty().not());
    if port == 443 {
        format!("https://{host}{path_and_query}")
    } else {
        format!("https://{host}:{port}{path_and_query}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn authority(value: &str) -> Authority {
        value.parse().unwrap()
    }

    fn request(host_header: Option<&str>, uri: &str) -> Request<Body> {
        let mut builder = Request::builder().uri(uri);
        if let Some(value) = host_header {
            builder = builder.header(header::HOST, value);
        }
        builder.body(Body::empty()).unwrap()
    }

    /// Splitting on the first `:` turns `[::1]:11987` into `[`.
    #[test]
    fn redirect_keeps_ipv6_literal_hosts() {
        assert_eq!(
            redirect_location(Some(&authority("[::1]:11987")), 11987, "/devices"),
            "https://[::1]:11987/devices"
        );
        assert_eq!(
            redirect_location(Some(&authority("[fe80::1]")), 11987, "/"),
            "https://[fe80::1]:11987/"
        );
    }

    #[test]
    fn redirect_replaces_the_port_for_ipv4_and_names() {
        assert_eq!(
            redirect_location(Some(&authority("192.168.1.5:11987")), 11987, "/a?b=c"),
            "https://192.168.1.5:11987/a?b=c"
        );
        assert_eq!(
            redirect_location(Some(&authority("cc.lan")), 8443, "/"),
            "https://cc.lan:8443/"
        );
    }

    #[test]
    fn redirect_omits_443_and_defaults_the_host() {
        assert_eq!(
            redirect_location(Some(&authority("cc.lan:80")), 443, "/"),
            "https://cc.lan/"
        );
        assert_eq!(
            redirect_location(None, 11987, "/"),
            "https://localhost:11987/"
        );
    }

    #[test]
    fn request_authority_prefers_host_then_uri() {
        let both = request(Some("[::1]:11987"), "http://other.lan/x");
        assert_eq!(request_authority(&both), Some(authority("[::1]:11987")));

        let uri_only = request(None, "http://[2001:db8::1]:11987/x");
        assert_eq!(
            request_authority(&uri_only),
            Some(authority("[2001:db8::1]:11987"))
        );

        let invalid = request(Some("not a host"), "/x");
        assert_eq!(request_authority(&invalid), None);

        let empty = request(Some(""), "/x");
        assert_eq!(request_authority(&empty), None);

        let neither = request(None, "/x");
        assert_eq!(request_authority(&neither), None);
    }

    async fn redirect_status(peer: &str) -> StatusCode {
        let service = HttpsRedirectLayer {
            port: 11987,
            allow_unencrypted: false,
            protocol_header: None,
        }
        .layer(tower::service_fn(|_request: Request<Body>| async {
            Ok::<_, std::convert::Infallible>(Response::new(Body::empty()))
        }));
        let mut request = request(Some("cc.lan:11987"), "/devices");
        let address: SocketAddr = peer.parse().unwrap();
        request.extensions_mut().insert(ConnectInfo(address));
        tower::ServiceExt::oneshot(service, request)
            .await
            .unwrap()
            .status()
    }

    /// A local IPv4 client seen through a dual-stack `::` listener arrives as
    /// `::ffff:127.0.0.1`, which std's `is_loopback` rejects.
    #[tokio::test]
    async fn mapped_loopback_is_not_redirected() {
        assert_eq!(
            redirect_status("[::ffff:127.0.0.1]:40000").await,
            StatusCode::OK
        );
        assert_eq!(redirect_status("127.0.0.1:40000").await, StatusCode::OK);
        assert_eq!(redirect_status("[::1]:40000").await, StatusCode::OK);
    }

    #[tokio::test]
    async fn remote_plain_http_is_redirected() {
        assert_eq!(
            redirect_status("[::ffff:192.0.2.1]:40000").await,
            StatusCode::MOVED_PERMANENTLY
        );
        assert_eq!(
            redirect_status("192.0.2.1:40000").await,
            StatusCode::MOVED_PERMANENTLY
        );
    }

    #[test]
    fn test_is_tls_handshake() {
        assert!(is_tls_handshake(0x16));

        assert!(!is_tls_handshake(b'G'));
        assert!(!is_tls_handshake(b'P'));
        assert!(!is_tls_handshake(b'H'));
        assert!(!is_tls_handshake(b'D'));
        assert!(!is_tls_handshake(b'O'));
        assert!(!is_tls_handshake(b'C'));
        assert!(!is_tls_handshake(b'T'));
    }
}
