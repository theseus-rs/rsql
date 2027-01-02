use super::{SslMode, TlsConfig, format_connect_error};
use rsql_driver::{Error, Result};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error as RustlsError, RootCertStore,
    SignatureScheme,
};
use std::path::Path;
use std::sync::Arc;
use tokio_postgres::Client;
use tokio_postgres_rustls::MakeRustlsConnect;

#[derive(Debug)]
struct NoCertificateVerification {
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for NoCertificateVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, RustlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[derive(Debug)]
struct VerifyCaWithoutHostname {
    inner: Arc<WebPkiServerVerifier>,
}

impl ServerCertVerifier for VerifyCaWithoutHostname {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, RustlsError> {
        match self.inner.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        ) {
            Ok(verified) => Ok(verified),
            Err(RustlsError::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) => Ok(ServerCertVerified::assertion()),
            Err(other) => Err(other),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

#[cfg(feature = "tls-rustls-aws-lc-rs")]
fn crypto_provider() -> CryptoProvider {
    rustls::crypto::aws_lc_rs::default_provider()
}

#[cfg(all(not(feature = "tls-rustls-aws-lc-rs"), feature = "tls-rustls-ring"))]
#[expect(
    deprecated,
    reason = "tls-rustls-ring explicitly selects the ring crypto provider"
)]
fn crypto_provider() -> CryptoProvider {
    rustls::crypto::ring::default_provider()
}

fn load_certificates(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let certs: Vec<_> = CertificateDer::pem_file_iter(path)
        .map_err(|error| {
            Error::connection(format!(
                "failed to load certificates from {}: {error}",
                path.display()
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|error| {
            Error::connection(format!(
                "failed to parse certificates from {}: {error}",
                path.display()
            ))
        })?;
    if certs.is_empty() {
        return Err(Error::connection(format!(
            "no PEM certificates found in {}",
            path.display()
        )));
    }
    Ok(certs)
}

fn load_root_store(root_cert: Option<&Path>) -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    let certs = if let Some(path) = root_cert {
        load_certificates(path)?
    } else {
        let native = rustls_native_certs::load_native_certs();
        if native.certs.is_empty() {
            return Err(Error::connection(format!(
                "no native root certificates could be loaded: {:?}",
                native.errors
            )));
        }
        native.certs
    };
    let (valid, _) = roots.add_parsable_certificates(certs);
    if valid == 0 {
        return Err(Error::connection("no valid root certificates were loaded"));
    }
    Ok(roots)
}

pub(crate) fn build_rustls_config(tls_config: &TlsConfig) -> Result<ClientConfig> {
    let provider = Arc::new(crypto_provider());
    let builder = ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .map_err(|error| Error::connection(error.to_string()))?;

    let verify_ca = matches!(tls_config.sslmode, SslMode::VerifyCa)
        || (matches!(
            tls_config.sslmode,
            SslMode::Allow | SslMode::Prefer | SslMode::Require
        ) && tls_config.root_cert.is_some());

    let wants_client_auth = if tls_config.sslmode == SslMode::VerifyFull {
        let roots = load_root_store(tls_config.root_cert.as_deref())?;
        builder.with_root_certificates(roots)
    } else if verify_ca {
        let roots = Arc::new(load_root_store(tls_config.root_cert.as_deref())?);
        let inner = WebPkiServerVerifier::builder_with_provider(roots, provider)
            .build()
            .map_err(|error| Error::connection(error.to_string()))?;
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(VerifyCaWithoutHostname { inner }))
    } else {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoCertificateVerification { provider }))
    };

    let client_config = if let (Some(cert_path), Some(key_path)) =
        (&tls_config.client_cert, &tls_config.client_key)
    {
        let certs = load_certificates(cert_path)?;
        let key = PrivateKeyDer::from_pem_file(key_path).map_err(|error| {
            Error::connection(format!(
                "failed to load client private key from {}: {error}",
                key_path.display()
            ))
        })?;
        wants_client_auth
            .with_client_auth_cert(certs, key)
            .map_err(|error| Error::connection(error.to_string()))?
    } else {
        wants_client_auth.with_no_client_auth()
    };

    Ok(client_config)
}

pub(crate) async fn connect_rustls(conn_url: &str, tls_config: &TlsConfig) -> Result<Client> {
    let tls_cfg = tls_config.clone();
    let config = tokio::task::spawn_blocking(move || build_rustls_config(&tls_cfg))
        .await
        .map_err(|error| Error::connection(format!("TLS configuration task failed: {error}")))??;
    let connector = MakeRustlsConnect::new(config);
    let (client, connection) = tokio_postgres::connect(conn_url, connector)
        .await
        .map_err(|error| format_connect_error(&error))?;
    super::spawn_connection(connection);
    Ok(client)
}
