//! TLS for network listeners (`behaviors/ecd-remote.md` §Listener, §TLS, §Identity resolution
//! from a certificate).
//!
//! TLS 1.3 only, with rustls' ring provider and its default suites and groups, and ALPN
//! `ekacache/1`. With `client_ca`, a client certificate is optional but, if sent, must verify.

use std::path::Path;
use std::sync::Arc;

use rustls::ServerConfig;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::server::WebPkiClientVerifier;
use sha2::{Digest, Sha256};

use crate::config::{Identity, TlsFiles};

/// The ALPN protocol id of the network protocol.
pub const ALPN: &[u8] = b"ekacache/1";

fn certs(field: &str, file: &str) -> Result<Vec<CertificateDer<'static>>, String> {
    let fail = |e: &dyn std::fmt::Display| format!("tls {field} {file}: {e}");
    let certs = CertificateDer::pem_file_iter(Path::new(file))
        .map_err(|e| fail(&e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| fail(&e))?;
    if certs.is_empty() {
        return Err(fail(&"no certificates"));
    }
    Ok(certs)
}

/// The rustls server config for a listener. The error is a config message
/// (`tls <field> <file>: <error>`).
pub fn server_config(files: &TlsFiles) -> Result<Arc<ServerConfig>, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let chain = certs("cert", &files.cert)?;
    let key = PrivateKeyDer::from_pem_file(Path::new(&files.key))
        .map_err(|e| format!("tls key {}: {e}", files.key))?;
    let builder = ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| format!("tls: {e}"))?;
    let builder = match &files.client_ca {
        None => builder.with_no_client_auth(),
        Some(ca) => {
            let mut roots = rustls::RootCertStore::empty();
            for c in certs("client_ca", ca)? {
                roots
                    .add(c)
                    .map_err(|e| format!("tls client_ca {ca}: {e}"))?;
            }
            let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider)
                .allow_unauthenticated()
                .build()
                .map_err(|e| format!("tls client_ca {ca}: {e}"))?;
            builder.with_client_cert_verifier(verifier)
        }
    };
    let mut cfg = builder
        .with_single_cert(chain, key)
        .map_err(|e| format!("tls key {}: {e}", files.key))?;
    cfg.alpn_protocols = vec![ALPN.to_vec()];
    Ok(Arc::new(cfg))
}

/// SHA-256 of a byte string.
pub fn sha256(b: &[u8]) -> [u8; 32] {
    Sha256::digest(b).into()
}

/// The identity a verified client certificate maps to: the first `cert_sha256` that matches its
/// fingerprint, else the first `cert_dns` it is valid for.
pub fn cert_identity<'a>(ids: &'a [Identity], cert: &CertificateDer<'_>) -> Option<&'a Identity> {
    let fp = sha256(cert);
    if let Some(i) = ids.iter().find(|i| i.cert_sha256 == Some(fp)) {
        return Some(i);
    }
    let ee = webpki::EndEntityCert::try_from(cert).ok()?;
    ids.iter().find(|i| {
        i.cert_dns.as_deref().is_some_and(|d| {
            ServerName::try_from(d)
                .is_ok_and(|name| ee.verify_is_valid_for_subject_name(&name).is_ok())
        })
    })
}

/// The identity whose `token_sha256` is SHA-256 of `token`. Every identity is compared, each in
/// constant time, so the time taken does not depend on which one (if any) matches.
pub fn token_identity<'a>(ids: &'a [Identity], token: &[u8]) -> Option<&'a Identity> {
    let h = sha256(token);
    let mut found = None;
    for i in ids {
        if let Some(t) = &i.token_sha256
            && ct_eq(t, &h)
            && found.is_none()
        {
            found = Some(i);
        }
    }
    found
}

fn ct_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let diff = a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y));
    std::hint::black_box(diff) == 0
}
