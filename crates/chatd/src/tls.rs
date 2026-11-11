//! The TLS backend for every HTTPS and secure WebSocket connection chatd makes.
//!
//! Desktop and Apple use the system's (`native-tls`: Security.framework, the platform store).
//! Android links no OpenSSL here and has no store this crate reads, so it uses rustls with the
//! bundled roots (see Cargo.toml). Call sites ask this module for the backend, so the choice is
//! made once.

use std::net::TcpStream;
use tungstenite::stream::MaybeTlsStream;
use ureq::tls::{TlsConfig, TlsProvider};

#[cfg(not(target_os = "android"))]
const PROVIDER: TlsProvider = TlsProvider::NativeTls;
#[cfg(target_os = "android")]
const PROVIDER: TlsProvider = TlsProvider::Rustls;

/// The `ureq` TLS settings for a request. On desktop the roots are the system's own (native-tls
/// loads them), so a Windows machine that trusts a root Mozilla's list lacks still connects.
#[cfg(not(target_os = "android"))]
pub fn config() -> TlsConfig {
    TlsConfig::builder().provider(PROVIDER).root_certs(ureq::tls::RootCerts::PlatformVerifier).build()
}

/// The `ureq` TLS settings for a request: rustls and its bundled WebPKI roots.
#[cfg(target_os = "android")]
pub fn config() -> TlsConfig {
    TlsConfig::builder().provider(PROVIDER).build()
}

/// The TCP stream under a WebSocket's TLS layer, or the stream itself when it is plain. For the
/// socket options (timeouts, non-blocking reads) that tungstenite does not expose.
pub fn tcp(stream: &MaybeTlsStream<TcpStream>) -> Option<&TcpStream> {
    match stream {
        MaybeTlsStream::Plain(tcp) => Some(tcp),
        #[cfg(not(target_os = "android"))]
        MaybeTlsStream::NativeTls(tls) => Some(tls.get_ref()),
        #[cfg(target_os = "android")]
        MaybeTlsStream::Rustls(tls) => Some(tls.get_ref()),
        _ => None,
    }
}

/// An HTTP agent whose TCP connections come from `tcp`, with this module's TLS on top for
/// `https` (and none for the plain `http` of a test). ureq's own timeouts bound a whole body,
/// not one read, so a long poll that must wake on its own read tick brings its own TCP layer
/// (Google Chat's live channel). `config` should carry `config()` as its TLS settings.
///
/// This uses ureq's `unversioned` transport API, which may change in a minor ureq release; the
/// lock file pins the version this was written against.
pub fn agent_over<C>(tcp: C, config: ureq::config::Config) -> ureq::Agent
where
    C: ureq::unversioned::transport::Connector<()>,
{
    #[cfg(not(target_os = "android"))]
    let connector = tcp.chain(ureq::unversioned::transport::NativeTlsConnector::default());
    #[cfg(target_os = "android")]
    let connector = tcp.chain(ureq::unversioned::transport::RustlsConnector::default());
    ureq::Agent::with_parts(config, connector, ureq::unversioned::resolver::DefaultResolver::default())
}
