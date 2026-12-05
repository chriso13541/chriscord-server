// tls.rs — encrypted connections (HTTPS / WSS) on the server's own port,
// and the join signature's binding to this server.
//
// Why: before this, apps talked to a server in plain HTTP. Messages were
// already end-to-end encrypted, but session tokens, who-talks-when and the
// sign-in itself crossed the network readable and changeable by anyone in
// between (the same Wi-Fi, the ISP…), who could then act as the server.
//
// What it does:
//
//   - TLS on the same port as before (7070 by default). With no settings
//     the server makes its own certificate on first start (tls/cert.pem and
//     tls/key.pem in the data directory) and keeps it. Apps can't check a
//     home-made certificate against a certificate authority, so they pin it
//     the first time they connect (or check it against the fingerprint in an
//     invite link) and refuse a different one afterwards — like SSH.
//   - Your own certificate instead (Let's Encrypt etc.):
//     CHRISCORD_TLS_CERT=/path/fullchain.pem  CHRISCORD_TLS_KEY=/path/key.pem
//   - Behind a reverse proxy that does TLS itself (Caddy, nginx):
//     CHRISCORD_TLS=off, and CHRISCORD_PUBLIC_HOSTS=chat.example.com so
//     sign-ins are checked against that name (see binding_ok).
//   - Quantum-safe key exchange: rustls with aws-lc-rs prefers the hybrid
//     X25519MLKEM768 group, which current apps (Go 1.24+) offer, so what's
//     recorded off the wire now can't be decrypted later by a quantum
//     computer. The certificate's signature is still classical (ECDSA) —
//     breaking that needs a quantum computer at the time of the
//     connection, not later, and the apps pin it besides.
//   - While apps update, plain HTTP still works on the same port: the first
//     byte of a connection says which it is (0x16 starts every TLS
//     handshake). Updated apps never fall back to it on their own. Turn it
//     off once everyone has updated: CHRISCORD_ALLOW_HTTP=0. Plain HTTP
//     from this machine itself (loopback) is always taken: it never crosses
//     a network, and it's how the plugins this server runs connect.
//
// The join signature (auth.rs): an app signs
//   "chriscord-join-v2" 0 binding 0 nonce 0 public-key
// where binding names the server it's talking to: "cert:<fingerprint>" for
// a pinned certificate, "host:<name>" for a certificate a CA vouched for,
// or "" over plain HTTP. A server only takes a binding that is itself, so a
// dishonest server can't pass on a sign-in it was given to another server,
// and the domain-separating prefix means a server can no longer get an
// app's identity key to sign anything but a sign-in.

use axum::{http::StatusCode, response::IntoResponse, Json, Router};
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer, ServerName};
use sha2::{Digest, Sha256};
use std::sync::{atomic::AtomicBool, atomic::Ordering, Arc, OnceLock};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt;

const CERT_DIR: &str = "tls";
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const JOIN_CONTEXT: &str = "chriscord-join-v2";

/// How a request reached the server: put on every request (Extension).
#[derive(Clone, Copy, Debug, Default)]
pub struct Conn {
    pub tls: bool,
}

pub struct Tls {
    config: Option<Arc<rustls::ServerConfig>>,
    /// The leaf certificate (DER), for checking "host:" bindings against it.
    leaf: Option<CertificateDer<'static>>,
    /// base64url (no padding) SHA-256 of the leaf certificate; "" without TLS.
    pub fingerprint: String,
    /// Whether the certificate is one we made (so apps pin it).
    pub self_signed: bool,
    pub allow_plain: bool,
    pub require_v2: bool,
    public_hosts: Vec<String>,
}

static TLS: OnceLock<Tls> = OnceLock::new();
static WARNED_UNCHECKED_HOST: AtomicBool = AtomicBool::new(false);
static WARNED_V1: AtomicBool = AtomicBool::new(false);

fn env_flag(name: &str, default: bool) -> bool {
    match std::env::var(name).ok().map(|v| v.trim().to_ascii_lowercase()) {
        Some(v) if matches!(v.as_str(), "0" | "false" | "no" | "off") => false,
        Some(v) if matches!(v.as_str(), "1" | "true" | "yes" | "on") => true,
        _ => default,
    }
}

fn nonempty_env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

pub fn fingerprint_of(der: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(der))
}

/// Sets TLS up from the environment (see the top of this file). Call once,
/// after moving into the data directory.
pub fn init() -> &'static Tls {
    TLS.get_or_init(|| match load() {
        Ok(t) => t,
        Err(e) => {
            eprintln!("Can't set up TLS: {e}");
            std::process::exit(1);
        }
    })
}

pub fn get() -> &'static Tls {
    TLS.get().expect("tls::init not called")
}

fn load() -> Result<Tls, String> {
    let public_hosts: Vec<String> = nonempty_env("CHRISCORD_PUBLIC_HOSTS")
        .map(|v| v.split(',').map(|h| h.trim().to_ascii_lowercase()).filter(|h| !h.is_empty()).collect())
        .unwrap_or_default();
    let require_v2 = env_flag("CHRISCORD_REQUIRE_JOIN_V2", false);

    if !env_flag("CHRISCORD_TLS", true) {
        return Ok(Tls {
            config: None, leaf: None, fingerprint: String::new(), self_signed: false,
            allow_plain: true, require_v2, public_hosts,
        });
    }

    let (cert_path, key_path, self_signed) = match (nonempty_env("CHRISCORD_TLS_CERT"), nonempty_env("CHRISCORD_TLS_KEY")) {
        (Some(c), Some(k)) => (c, k, false),
        (None, None) => {
            let c = format!("{CERT_DIR}/cert.pem");
            let k = format!("{CERT_DIR}/key.pem");
            if !std::path::Path::new(&c).exists() || !std::path::Path::new(&k).exists() {
                make_self_signed(&c, &k)?;
            }
            (c, k, true)
        }
        _ => return Err("set both CHRISCORD_TLS_CERT and CHRISCORD_TLS_KEY, or neither".into()),
    };

    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(&cert_path)
        .map_err(|e| format!("{cert_path}: {e}"))?
        .collect::<Result<_, _>>()
        .map_err(|e| format!("{cert_path}: {e}"))?;
    let leaf = certs.first().cloned().ok_or_else(|| format!("{cert_path}: no certificate in it"))?;
    let key = PrivateKeyDer::from_pem_file(&key_path).map_err(|e| format!("{key_path}: {e}"))?;

    // aws-lc-rs, explicitly: it's the provider with ML-KEM (and reqwest
    // brings in ring as well, so there's no single process default).
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("{cert_path} / {key_path}: {e}"))?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];

    Ok(Tls {
        fingerprint: fingerprint_of(&leaf),
        leaf: Some(leaf),
        config: Some(Arc::new(config)),
        self_signed,
        allow_plain: env_flag("CHRISCORD_ALLOW_HTTP", true),
        require_v2,
        public_hosts,
    })
}

fn make_self_signed(cert_path: &str, key_path: &str) -> Result<(), String> {
    std::fs::create_dir_all(CERT_DIR).map_err(|e| format!("{CERT_DIR}: {e}"))?;
    // The name doesn't matter: apps pin this certificate rather than check
    // its name against a certificate authority.
    let ck = rcgen::generate_simple_self_signed(vec!["chriscord-server.invalid".to_string()])
        .map_err(|e| e.to_string())?;
    write_private(key_path, ck.key_pair.serialize_pem().as_bytes())?;
    std::fs::write(cert_path, ck.cert.pem()).map_err(|e| format!("{cert_path}: {e}"))?;
    tracing::info!("made this server's TLS certificate ({cert_path}); apps will pin it");
    Ok(())
}

fn write_private(path: &str, data: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path).map_err(|e| format!("{path}: {e}"))?;
    f.write_all(data).map_err(|e| format!("{path}: {e}"))
}

// ── The join signature ────────────────────────────────────────────────────────

/// What an app signs to join (v2). Hex is compared lower-case.
pub fn join_message(binding: &str, nonce_hex: &str, public_key_hex: &str) -> Vec<u8> {
    let mut m = Vec::with_capacity(JOIN_CONTEXT.len() + binding.len() + 64 + 64 + 3);
    m.extend_from_slice(JOIN_CONTEXT.as_bytes());
    m.push(0);
    m.extend_from_slice(binding.as_bytes());
    m.push(0);
    m.extend_from_slice(nonce_hex.to_ascii_lowercase().as_bytes());
    m.push(0);
    m.extend_from_slice(public_key_hex.to_ascii_lowercase().as_bytes());
    m
}

/// Whether a join signed for `binding` was meant for this server, given how
/// the request arrived.
pub fn binding_ok(binding: &str, conn: Conn) -> bool {
    let t = get();
    if let Some(fp) = binding.strip_prefix("cert:") {
        // Only over our own TLS, and only for our certificate.
        return conn.tls && !t.fingerprint.is_empty() && fp == t.fingerprint;
    }
    if let Some(host) = binding.strip_prefix("host:") {
        let host = host.trim().to_ascii_lowercase();
        if host.is_empty() {
            return false;
        }
        if t.public_hosts.iter().any(|h| *h == host) {
            return true;
        }
        // Our own certificate, if it's valid for that name.
        if conn.tls {
            if let (Some(leaf), Ok(name)) = (&t.leaf, ServerName::try_from(host.clone())) {
                if let Ok(ee) = webpki::EndEntityCert::try_from(leaf) {
                    return ee.verify_is_valid_for_subject_name(&name).is_ok();
                }
            }
            return false;
        }
        // Plain connection to us, so a proxy did the TLS for the app. Without
        // CHRISCORD_PUBLIC_HOSTS we can't tell our name from another
        // server's: allowed, with a warning, as before this check existed.
        if t.public_hosts.is_empty() {
            if !WARNED_UNCHECKED_HOST.swap(true, Ordering::Relaxed) {
                tracing::warn!("sign-in for host '{host}' accepted unchecked: set CHRISCORD_PUBLIC_HOSTS to this server's name(s)");
            }
            return true;
        }
        return false;
    }
    // No binding: the app is on plain HTTP, and so are we.
    binding.is_empty() && !conn.tls
}

/// An app that still signs the bare nonce (v1). Allowed unless
/// CHRISCORD_REQUIRE_JOIN_V2 is set; bots and older apps do it.
pub fn note_v1_join(public_key: &str) -> bool {
    if get().require_v2 {
        return false;
    }
    if !WARNED_V1.swap(true, Ordering::Relaxed) {
        tracing::warn!("an app or bot signed in the old way (key {}…); once all are updated, set CHRISCORD_REQUIRE_JOIN_V2=1",
            &public_key[..public_key.len().min(16)]);
    }
    true
}

// ── Serving ───────────────────────────────────────────────────────────────────

/// Serves `app` on `listener`: TLS connections, and plain ones if allowed.
pub async fn serve(listener: TcpListener, app: Router) -> std::io::Result<()> {
    let t = get();
    let acceptor = t.config.clone().map(TlsAcceptor::from);
    let allow_plain = t.allow_plain;
    let refuse: Router = Router::new().fallback(|| async {
        (StatusCode::UPGRADE_REQUIRED, Json(serde_json::json!({
            "error": "This server only takes encrypted connections: use https:// (update your app if it doesn't)"
        }))).into_response()
    });
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(c) => c,
            Err(e) => {
                // Out of file descriptors and the like: don't spin.
                tracing::warn!("accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let (app, refuse, acceptor) = (app.clone(), refuse.clone(), acceptor.clone());
        tokio::spawn(async move {
            let _ = stream.set_nodelay(true);
            let mut first = [0u8; 1];
            match tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.peek(&mut first)).await {
                Ok(Ok(1)) => {}
                _ => return,
            }
            if first[0] == 0x16 {
                let Some(acceptor) = acceptor else { return };
                let tls = match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                    Ok(Ok(s)) => s,
                    _ => return,
                };
                if let Some(g) = tls.get_ref().1.negotiated_key_exchange_group() {
                    tracing::debug!("tls: {:?}", g.name());
                }
                serve_conn(TokioIo::new(tls), app, Conn { tls: true }).await;
            } else if allow_plain || peer.ip().is_loopback() {
                serve_conn(TokioIo::new(stream), app, Conn { tls: false }).await;
            } else {
                serve_conn(TokioIo::new(stream), refuse, Conn { tls: false }).await;
            }
        });
    }
}

async fn serve_conn<I>(io: TokioIo<I>, app: Router, conn: Conn)
where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let svc = hyper::service::service_fn(move |mut req: hyper::Request<Incoming>| {
        req.extensions_mut().insert(conn);
        app.clone().oneshot(req)
    });
    let _ = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
        .serve_connection_with_upgrades(io, svc)
        .await;
}

#[cfg(test)]
mod tests {
    // The same bytes as the apps' servertls_test.go (TestJoinMessageVector).
    #[test]
    fn join_message_vector() {
        let m = super::join_message("cert:AAAA", "00FF", "ABCD");
        assert_eq!(hex::encode(m), "6368726973636f72642d6a6f696e2d763200636572743a4141414100303066660061626364");
    }
}
