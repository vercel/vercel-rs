//! TLS configuration for SDK HTTP clients.
//!
//! The host's certificate store is trusted first, so the SDK works behind
//! enterprise TLS-terminating proxies whose root CA is installed on the machine:
//!
//! | Host | Trusted roots (`native-roots`) |
//! |---|---|
//! | macOS / iOS | OS verifier (Keychain, MDM-installed roots, trust settings) |
//! | Windows | OS verifier (system store, Group Policy-deployed roots) |
//! | Linux / BSD | System CA bundle; `SSL_CERT_FILE` / `SSL_CERT_DIR` replace it |
//!
//! On macOS and Windows, certificates from `SSL_CERT_FILE` / `SSL_CERT_DIR` are
//! trusted *in addition to* the OS store. Roots added with
//! [`TlsConfig::add_root_certificates_pem`] are always trusted in addition.
//!
//! When the host store is empty (e.g. a `FROM scratch` image without a CA
//! bundle), the bundled Mozilla roots (`webpki-roots`) are used as a fallback
//! and a warning is logged.
//!
//! # Crypto provider
//!
//! By default TLS uses rustls with **aws-lc-rs**, preferring post-quantum hybrid
//! key exchange (X25519MLKEM768). reqwest is built with the same built-in
//! provider, so plain `reqwest::Client::new()` calls elsewhere in the
//! application keep working without installing anything. A provider the
//! application installs process-wide always takes precedence.

use std::fmt;

use reqwest::ClientBuilder;

use crate::{Error, Result};

/// TLS settings applied when building SDK HTTP clients.
///
/// ```
/// # fn run() -> vercel_core::Result<()> {
/// let corporate_ca = b"-----BEGIN CERTIFICATE-----\n...";
/// # let corporate_ca: &[u8] = &[];
/// # if corporate_ca.is_empty() { return Ok(()) }
/// let tls = vercel_core::TlsConfig::new().add_root_certificates_pem(corporate_ca)?;
/// let client = vercel_core::http::builder_with_tls(&tls)?.build()?;
/// # Ok(()) }
/// ```
#[derive(Clone, Default)]
pub struct TlsConfig {
    /// Extra trust anchors, DER encoded.
    extra_roots: Vec<Vec<u8>>,
}

impl fmt::Debug for TlsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsConfig")
            .field("extra_roots", &self.extra_roots.len())
            .finish()
    }
}

impl TlsConfig {
    /// Default settings: host trust store, bundled roots as fallback.
    pub fn new() -> Self {
        Self::default()
    }

    /// Trusts an additional root certificate (DER encoded), e.g. a corporate
    /// proxy CA, on top of the host store.
    #[must_use]
    pub fn add_root_certificate_der(mut self, der: impl Into<Vec<u8>>) -> Self {
        self.extra_roots.push(der.into());
        self
    }

    /// Trusts every certificate in a PEM bundle on top of the host store.
    ///
    /// Fails if the bundle cannot be parsed or contains no certificate.
    pub fn add_root_certificates_pem(mut self, pem: &[u8]) -> Result<Self> {
        let certs = imp::parse_pem(pem)?;
        if certs.is_empty() {
            return Err(Error::tls("PEM bundle contains no certificates"));
        }
        self.extra_roots.extend(certs);
        Ok(self)
    }
}

/// Applies the TLS configuration to a reqwest builder.
pub(crate) fn configure(builder: ClientBuilder, config: &TlsConfig) -> Result<ClientBuilder> {
    imp::configure(builder, config)
}

#[cfg(any(feature = "rustls-ring", feature = "rustls-aws-lc-rs"))]
mod imp {
    use std::sync::Arc;

    use reqwest::ClientBuilder;
    #[cfg(not(all(feature = "native-roots", any(target_vendor = "apple", windows))))]
    use rustls::RootCertStore;
    use rustls::client::WantsClientCert;
    use rustls::crypto::CryptoProvider;
    use rustls::pki_types::CertificateDer;
    use rustls::pki_types::pem::PemObject;
    use rustls::{ClientConfig, ConfigBuilder, WantsVerifier};

    use super::TlsConfig;
    use crate::{Error, Result};

    // @lat: [[portability#TLS]]
    pub(super) fn configure(builder: ClientBuilder, config: &TlsConfig) -> Result<ClientBuilder> {
        Ok(builder.tls_backend_preconfigured(client_config(config)?))
    }

    pub(super) fn parse_pem(pem: &[u8]) -> Result<Vec<Vec<u8>>> {
        CertificateDer::pem_slice_iter(pem)
            .map(|cert| cert.map(|c| c.to_vec()))
            .collect::<Result<_, _>>()
            .map_err(|e| Error::tls(format!("invalid PEM bundle: {e}")))
    }

    fn client_config(config: &TlsConfig) -> Result<ClientConfig> {
        let provider = crypto_provider();
        let builder = ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(|e| Error::tls(e.to_string()))?;
        let extra: Vec<CertificateDer<'static>> = config
            .extra_roots
            .iter()
            .map(|der| CertificateDer::from(der.clone()))
            .collect();

        let mut client = with_verifier(builder, provider, extra)?.with_no_client_auth();
        client.alpn_protocols = if cfg!(feature = "http2") {
            vec![b"h2".to_vec(), b"http/1.1".to_vec()]
        } else {
            vec![b"http/1.1".to_vec()]
        };
        Ok(client)
    }

    /// The crypto provider: one installed process-wide by the application wins;
    /// otherwise aws-lc-rs (default), else ring (opt-in). Never installs a global.
    fn crypto_provider() -> Arc<CryptoProvider> {
        if let Some(provider) = CryptoProvider::get_default() {
            return provider.clone();
        }
        #[cfg(feature = "rustls-aws-lc-rs")]
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        #[cfg(not(feature = "rustls-aws-lc-rs"))]
        let provider = rustls::crypto::ring::default_provider();
        Arc::new(provider)
    }

    type WantsVerifierBuilder = ConfigBuilder<ClientConfig, WantsVerifier>;
    type WantsClientCertBuilder = ConfigBuilder<ClientConfig, WantsClientCert>;

    /// macOS/iOS and Windows: delegate to the OS verifier, which applies the
    /// system trust store and enterprise policy.
    #[cfg(all(feature = "native-roots", any(target_vendor = "apple", windows)))]
    fn with_verifier(
        builder: WantsVerifierBuilder,
        provider: Arc<CryptoProvider>,
        mut extra: Vec<CertificateDer<'static>>,
    ) -> Result<WantsClientCertBuilder> {
        // The OS verifier ignores these variables; honour them additively so
        // tooling-wide CA overrides keep working.
        if std::env::var_os("SSL_CERT_FILE").is_some() || std::env::var_os("SSL_CERT_DIR").is_some()
        {
            let loaded = rustls_native_certs::load_native_certs();
            for error in &loaded.errors {
                tracing::warn!(%error, "failed to load certificates from SSL_CERT_FILE/SSL_CERT_DIR");
            }
            extra.extend(loaded.certs);
        }
        let verifier = rustls_platform_verifier::Verifier::new_with_extra_roots(extra, provider)
            .map_err(|e| Error::tls(format!("platform verifier: {e}")))?;
        Ok(builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier)))
    }

    /// Everywhere else: WebPKI verification against an explicit root store.
    #[cfg(not(all(feature = "native-roots", any(target_vendor = "apple", windows))))]
    fn with_verifier(
        builder: WantsVerifierBuilder,
        _provider: Arc<CryptoProvider>,
        extra: Vec<CertificateDer<'static>>,
    ) -> Result<WantsClientCertBuilder> {
        Ok(builder.with_root_certificates(root_store(extra)?))
    }

    #[cfg(not(all(feature = "native-roots", any(target_vendor = "apple", windows))))]
    fn root_store(extra: Vec<CertificateDer<'static>>) -> Result<RootCertStore> {
        let mut store = RootCertStore::empty();
        if load_host_roots(&mut store) == 0 {
            add_bundled_roots(&mut store);
        }
        for cert in extra {
            store
                .add(cert)
                .map_err(|e| Error::tls(format!("invalid extra root certificate: {e}")))?;
        }
        if store.is_empty() {
            return Err(Error::tls(
                "no trusted root certificates: the host store is empty and the \
                 `webpki-roots` feature is disabled; install a CA bundle, set \
                 SSL_CERT_FILE, or add roots with TlsConfig",
            ));
        }
        Ok(store)
    }

    /// Loads the system CA bundle (Linux/BSD). Returns the number added.
    #[cfg(all(
        feature = "native-roots",
        unix,
        not(target_vendor = "apple"),
        not(target_os = "android")
    ))]
    fn load_host_roots(store: &mut RootCertStore) -> usize {
        let loaded = rustls_native_certs::load_native_certs();
        for error in &loaded.errors {
            tracing::debug!(%error, "failed to load a host CA certificate");
        }
        let (added, ignored) = store.add_parsable_certificates(loaded.certs);
        if ignored > 0 {
            tracing::warn!(ignored, "ignored unparsable host CA certificates");
        }
        if added == 0 && cfg!(feature = "webpki-roots") {
            tracing::warn!(
                "host CA store is empty; falling back to bundled Mozilla roots. \
                 Install ca-certificates or set SSL_CERT_FILE to trust the host's roots"
            );
        }
        added
    }

    #[cfg(not(all(
        feature = "native-roots",
        unix,
        not(target_vendor = "apple"),
        not(target_os = "android")
    )))]
    #[cfg(not(all(feature = "native-roots", any(target_vendor = "apple", windows))))]
    fn load_host_roots(_store: &mut RootCertStore) -> usize {
        0
    }

    #[cfg(not(all(feature = "native-roots", any(target_vendor = "apple", windows))))]
    fn add_bundled_roots(store: &mut RootCertStore) {
        #[cfg(feature = "webpki-roots")]
        store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        #[cfg(not(feature = "webpki-roots"))]
        let _ = store;
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn builds_default_client_config() {
            let config = client_config(&TlsConfig::new()).unwrap();
            // HTTP/1.1 only by default; `h2` is advertised only when opted in.
            let expected: Vec<Vec<u8>> = if cfg!(feature = "http2") {
                vec![b"h2".to_vec(), b"http/1.1".to_vec()]
            } else {
                vec![b"http/1.1".to_vec()]
            };
            assert_eq!(config.alpn_protocols, expected);
        }

        #[test]
        fn rejects_garbage_pem() {
            let err = TlsConfig::new()
                .add_root_certificates_pem(b"not a certificate")
                .unwrap_err();
            assert!(err.to_string().contains("no certificates"), "{err}");
        }

        // @lat: [[tests#vercel-core#Plain reqwest clients need no provider setup]]
        #[cfg(feature = "rustls-aws-lc-rs")]
        #[test]
        fn plain_reqwest_clients_need_no_provider_setup() {
            // The application's own clients must not panic for lack of a
            // crypto provider (reqwest's `rustls-no-provider` mode).
            let _ = reqwest::Client::new();
            reqwest::Client::builder().build().unwrap();
        }

        #[cfg(feature = "rustls-aws-lc-rs")]
        #[test]
        fn default_config_prefers_post_quantum_key_exchange() {
            let config = client_config(&TlsConfig::new()).unwrap();
            let groups = &config.crypto_provider().kx_groups;
            assert_eq!(groups[0].name(), rustls::NamedGroup::X25519MLKEM768);
        }

        #[cfg(feature = "webpki-roots")]
        #[test]
        fn bundled_roots_are_available() {
            let mut store = rustls::RootCertStore::empty();
            store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            assert!(store.len() > 100);
        }
    }
}

#[cfg(not(any(feature = "rustls-ring", feature = "rustls-aws-lc-rs")))]
mod imp {
    //! No TLS backend compiled in: only `http://` works unless the
    //! application injects its own TLS-capable `reqwest::Client`.

    use reqwest::ClientBuilder;

    use super::TlsConfig;
    use crate::{Error, Result};

    pub(super) fn configure(builder: ClientBuilder, config: &TlsConfig) -> Result<ClientBuilder> {
        if config.extra_roots.is_empty() {
            Ok(builder)
        } else {
            Err(Error::tls(
                "extra root certificates require a rustls feature",
            ))
        }
    }

    pub(super) fn parse_pem(_pem: &[u8]) -> Result<Vec<Vec<u8>>> {
        Err(Error::tls("PEM parsing requires a rustls feature"))
    }
}
