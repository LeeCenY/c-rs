//! Connection-handling logic for the AnyTLS inbound listener.

use std::{io, net::SocketAddr, sync::Arc, time::Duration};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::watch,
    time::timeout,
};
use tokio_rustls::TlsAcceptor;
use tracing::{debug, warn};

use super::user::UserMap;
use crate::{
    Dispatcher,
    common::socket_mark::SocketMark,
    proxy::{
        AnyStream,
        anytls::{framing::UDP_OVER_TCP_V2_MAGIC_HOST, new_datagram, session},
    },
    session::{Network, Session, SocksAddr, Type},
};

type ServerTls = tokio_rustls::server::TlsStream<TcpStream>;

/// How long a client may take to authenticate, or a stream to name its
/// destination.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Forward an unauthenticated TLS stream to a fallback backend for camouflage.
///
/// The 32 bytes already consumed for the password check are prepended before
/// piping the rest of the (decrypted) application stream to the backend.
async fn handle_fallback(
    mut tls_stream: ServerTls,
    already_read: &[u8],
    fallback_addr: &str,
    src_addr: SocketAddr,
) {
    let mut backend = match tokio::net::TcpStream::connect(fallback_addr).await {
        Ok(s) => s,
        Err(e) => {
            debug!(
                "anytls fallback: failed to connect to {fallback_addr} for \
                 {src_addr}: {e}"
            );
            return;
        }
    };

    // Write the bytes we already consumed before bidirectional copy.
    if let Err(e) = backend.write_all(already_read).await {
        debug!("anytls fallback: failed to write preamble for {src_addr}: {e}");
        return;
    }

    match tokio::io::copy_bidirectional(&mut tls_stream, &mut backend).await {
        Ok((a, b)) => {
            debug!(
                "anytls fallback: {src_addr} proxied to {fallback_addr} ({a}↑ {b}↓ \
                 bytes)"
            );
        }
        Err(e) => {
            debug!("anytls fallback: copy error for {src_addr}: {e}");
        }
    }
    // Send TLS close_notify so the client sees a clean EOF instead of an
    // abrupt TCP reset.
    let _ = tls_stream.shutdown().await;
}

async fn authenticate(
    raw_stream: TcpStream,
    acceptor: &TlsAcceptor,
    users: &watch::Receiver<Arc<UserMap>>,
) -> io::Result<(ServerTls, [u8; 32], bool)> {
    let mut stream = acceptor.accept(raw_stream).await?;
    let mut hash = [0; 32];
    stream.read_exact(&mut hash).await?;
    let known = users.borrow().contains_key(&hash);
    if known {
        let mut padding = vec![0; stream.read_u16().await? as usize];
        stream.read_exact(&mut padding).await?;
    }
    Ok((stream, hash, known))
}

/// None if the user was removed or the listener has stopped. Sessions may
/// outlive both.
fn current_user(
    users: &watch::Receiver<Arc<UserMap>>,
    hash: &[u8; 32],
) -> Option<String> {
    users.has_changed().ok()?;
    users.borrow().get(hash).cloned()
}

/// What the streams of all connections share.
#[derive(Clone)]
pub(super) struct Inbound {
    pub acceptor: TlsAcceptor,
    pub dispatcher: Arc<Dispatcher>,
    pub users: watch::Receiver<Arc<UserMap>>,
    pub fw_mark: Option<SocketMark>,
    pub fallback: Option<String>,
}

impl Inbound {
    /// Handle one accepted TCP connection (runs in a spawned task).
    pub(super) async fn handle_connection(
        self,
        raw_stream: TcpStream,
        src_addr: SocketAddr,
    ) {
        let authenticated = timeout(
            HANDSHAKE_TIMEOUT,
            authenticate(raw_stream, &self.acceptor, &self.users),
        )
        .await
        .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()));
        let (stream, hash, known) = match authenticated {
            Ok(authenticated) => authenticated,
            Err(err) => {
                debug!("anytls inbound handshake with {src_addr} failed: {err}");
                return;
            }
        };
        if !known {
            match &self.fallback {
                Some(addr) => handle_fallback(stream, &hash, addr, src_addr).await,
                None => warn!(
                    "anytls inbound rejected connection from {src_addr}: wrong \
                     password"
                ),
            }
            return;
        }

        let name = format!("inbound {src_addr}");
        session::serve(&name, Box::new(stream), move |stream| {
            let Some(user) = current_user(&self.users, &hash) else {
                debug!("anytls inbound: {src_addr} is no longer allowed");
                return false;
            };
            let sess = Session {
                typ: Type::Anytls,
                source: src_addr,
                so_mark: self.fw_mark,
                inbound_user: (!user.is_empty()).then_some(user),
                ..Default::default()
            };
            let dispatcher = self.dispatcher.clone();
            tokio::spawn(async move {
                if let Err(err) = handle_stream(stream, sess, &dispatcher).await {
                    debug!("anytls inbound stream from {src_addr} failed: {err}");
                }
            });
            true
        })
        .await;
    }
}

async fn handle_stream(
    mut stream: AnyStream,
    mut sess: Session,
    dispatcher: &Dispatcher,
) -> io::Result<()> {
    (sess.network, sess.destination) =
        timeout(HANDSHAKE_TIMEOUT, read_destination(&mut stream)).await??;
    debug!("anytls inbound accepted {sess}");

    if sess.network == Network::Udp {
        let datagram = new_datagram(stream, sess.destination.clone());
        let _ = dispatcher.dispatch_datagram(sess, Box::new(datagram)).await;
    } else {
        dispatcher.dispatch_stream(sess, stream).await;
    }
    Ok(())
}

async fn read_destination(
    stream: &mut AnyStream,
) -> io::Result<(Network, SocksAddr)> {
    let destination = SocksAddr::read_from(stream).await?;
    if destination.host() != UDP_OVER_TCP_V2_MAGIC_HOST {
        return Ok((Network::Tcp, destination));
    }
    // UDP over TCP v2: `isConnect | destination`.
    if stream.read_u8().await? != 1 {
        return Err(io::Error::other("UDP over TCP needs the connect mode"));
    }
    Ok((Network::Udp, SocksAddr::read_from(stream).await?))
}

#[cfg(test)]
mod tests {
    use crate::proxy::anytls::inbound::tls::build_tls_acceptor;
    use sha2::Digest;
    use std::sync::Arc;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };
    use tokio_rustls::TlsConnector;

    fn install_crypto_provider() {
        crate::setup_default_crypto_provider();
    }

    #[test]
    fn sessions_end_with_their_user_and_listener() {
        let hash = [1; 32];
        let map = Arc::new(super::UserMap::from([(hash, "user".to_owned())]));
        let (sender, users) = tokio::sync::watch::channel(map.clone());
        let user = || super::current_user(&users, &hash);
        assert_eq!(user().as_deref(), Some("user"));
        sender.send_replace(Default::default());
        assert_eq!(user(), None);
        sender.send_replace(map);
        assert_eq!(user().as_deref(), Some("user"));
        drop(sender);
        assert_eq!(user(), None);
    }

    /// Tests that unauthenticated connections are forwarded to the fallback
    /// backend. A plain TLS client sends an HTTP GET (not AnyTLS protocol),
    /// so the 32-byte hash check fails and the stream is piped to a local
    /// mock server that mimics Google's generate_204 endpoint.
    #[tokio::test]
    async fn test_anytls_fallback_to_mock_generate_204() {
        install_crypto_provider();

        // ── Mock backend: returns HTTP 204 (like Google generate_204)
        // ─────────
        let backend_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_addr = backend_listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut conn, _) = backend_listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = conn.read(&mut buf).await;
            conn.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        });

        // ── AnyTLS inbound with fallback → mock backend
        // ───────────────────────
        let rcgen::CertifiedKey {
            cert,
            signing_key: key_pair,
        } = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let cert_pem = cert.pem();
        let key_pem = key_pair.serialize_pem();

        let anytls_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let anytls_addr = anytls_listener.local_addr().unwrap();
        let acceptor = build_tls_acceptor(Some(&cert_pem), Some(&key_pem)).unwrap();

        tokio::spawn(async move {
            let (stream, src) = anytls_listener.accept().await.unwrap();
            let mut map = std::collections::HashMap::new();
            let hash: [u8; 32] =
                sha2::Sha256::digest("correct-password".as_bytes()).into();
            map.insert(hash, "user".to_string());
            handle_fallback_connection(
                stream,
                src,
                acceptor,
                Arc::new(map),
                Some(backend_addr.to_string()),
            )
            .await;
        });

        // ── Plain TLS client — sends HTTP GET, not AnyTLS ────────────────────
        let tls_config = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerifier))
            .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(tls_config));
        let tcp = TcpStream::connect(anytls_addr).await.unwrap();
        let mut tls = connector
            .connect(
                rustls::pki_types::ServerName::try_from("localhost").unwrap(),
                tcp,
            )
            .await
            .unwrap();

        tls.write_all(
            b"GET /generate_204 HTTP/1.1\r\nHost: clients3.google.com\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        tls.flush().await.unwrap();

        let mut resp = Vec::new();
        tls.read_to_end(&mut resp).await.unwrap();
        let resp_str = String::from_utf8_lossy(&resp);

        assert!(
            resp_str.contains("204"),
            "expected HTTP 204 from fallback, got: {resp_str}"
        );
    }

    /// Thin wrapper to exercise handle_fallback path without a full Dispatcher.
    async fn handle_fallback_connection(
        raw: tokio::net::TcpStream,
        src: std::net::SocketAddr,
        acceptor: tokio_rustls::TlsAcceptor,
        user_map: Arc<std::collections::HashMap<[u8; 32], String>>,
        fallback: Option<String>,
    ) {
        use tokio::io::AsyncReadExt as _;

        let mut tls = match acceptor.accept(raw).await {
            Ok(s) => s,
            Err(_) => return,
        };
        let mut hash_buf = [0u8; 32];
        if tls.read_exact(&mut hash_buf).await.is_err() {
            return;
        }
        if user_map.contains_key(&hash_buf) {
            return; // authenticated — not testing this path
        }
        if let Some(addr) = fallback {
            super::handle_fallback(tls, &hash_buf, &addr, src).await;
        }
    }

    /// Rustls certificate verifier that accepts anything (for tests).
    #[derive(Debug)]
    struct NoVerifier;
    impl rustls::client::danger::ServerCertVerifier for NoVerifier {
        fn verify_server_cert(
            &self,
            _: &rustls::pki_types::CertificateDer,
            _: &[rustls::pki_types::CertificateDer],
            _: &rustls::pki_types::ServerName,
            _: &[u8],
            _: rustls::pki_types::UnixTime,
        ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error>
        {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &rustls::pki_types::CertificateDer,
            _: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error>
        {
            Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _: &[u8],
            _: &rustls::pki_types::CertificateDer,
            _: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error>
        {
            Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            rustls::crypto::CryptoProvider::get_default()
                .expect("no default crypto provider installed")
                .signature_verification_algorithms
                .supported_schemes()
        }
    }
}
