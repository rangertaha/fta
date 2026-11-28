//! gRPC over TCP with mutual TLS (remote access to `ftad`).

use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint, Identity};

/// Client credentials for a remote server.
#[derive(Clone)]
pub struct ClientTls {
    /// The cluster CA certificate (PEM): the only trust root for the server certificate.
    pub ca_pem: String,
    /// This client's certificate (PEM).
    pub cert_pem: String,
    /// This client's private key (PEM).
    pub key_pem: String,
    /// The name to verify in the server certificate (DNS name or IP).
    pub server_name: String,
}

impl std::fmt::Debug for ClientTls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientTls")
            .field("server_name", &self.server_name)
            .finish_non_exhaustive()
    }
}

/// Selects rustls's `ring` crypto provider for the process (idempotent). Needed because more than
/// one provider is compiled into the dependency graph, so rustls can't choose automatically.
pub fn install_crypto_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // Fails only if another provider was installed first, which is also fine.
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Connects to `addr` (`host:port`) with mTLS. The connection is established eagerly.
pub async fn connect(addr: &str, tls: &ClientTls) -> Result<Channel, tonic::transport::Error> {
    install_crypto_provider();
    let config = ClientTlsConfig::new()
        .domain_name(tls.server_name.clone())
        .ca_certificate(Certificate::from_pem(&tls.ca_pem))
        .identity(Identity::from_pem(&tls.cert_pem, &tls.key_pem));
    Endpoint::from_shared(format!("https://{addr}"))?
        .tls_config(config)?
        .connect()
        .await
}
