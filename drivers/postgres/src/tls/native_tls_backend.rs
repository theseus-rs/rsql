use super::{SslMode, TlsConfig, format_connect_error};
use native_tls::{Certificate, Identity, TlsConnector};
use postgres_native_tls::MakeTlsConnector;
use rsql_driver::{Error, Result};
use std::path::Path;
use tokio_postgres::Client;

fn parse_pem_certificates(pem_bytes: &[u8], path: &Path) -> Result<Vec<Certificate>> {
    let pem_str = std::str::from_utf8(pem_bytes).map_err(|error| {
        Error::connection(format!(
            "invalid UTF-8 in root certificate {}: {error}",
            path.display()
        ))
    })?;
    let mut certs = Vec::new();
    let begin_marker = "-----BEGIN CERTIFICATE-----";
    let end_marker = "-----END CERTIFICATE-----";
    let mut remaining = pem_str;
    while let Some((_, after_begin)) = remaining.split_once(begin_marker) {
        let Some((body, after_end)) = after_begin.split_once(end_marker) else {
            return Err(Error::connection(format!(
                "unterminated PEM certificate block in {}",
                path.display()
            )));
        };
        let block = format!("{begin_marker}{body}{end_marker}");
        let cert = Certificate::from_pem(block.as_bytes()).map_err(|error| {
            Error::connection(format!(
                "failed to parse certificate in {}: {error}",
                path.display()
            ))
        })?;
        certs.push(cert);
        remaining = after_end;
    }
    if certs.is_empty() {
        return Err(Error::connection(format!(
            "no PEM certificates found in {}",
            path.display()
        )));
    }
    Ok(certs)
}

pub(crate) fn build_native_tls_connector(tls_config: &TlsConfig) -> Result<MakeTlsConnector> {
    let mut builder = TlsConnector::builder();

    let verify_ca = matches!(tls_config.sslmode, SslMode::VerifyCa)
        || (matches!(
            tls_config.sslmode,
            SslMode::Allow | SslMode::Prefer | SslMode::Require
        ) && tls_config.root_cert.is_some());
    let verify_full = tls_config.sslmode == SslMode::VerifyFull;

    if verify_full {
        // Full certificate and hostname verification.
    } else if verify_ca {
        builder.danger_accept_invalid_hostnames(true);
    } else {
        builder.danger_accept_invalid_certs(true);
        builder.danger_accept_invalid_hostnames(true);
    }

    if let Some(root_path) = &tls_config.root_cert
        && (verify_ca || verify_full)
    {
        let pem_bytes = std::fs::read(root_path).map_err(|error| {
            Error::connection(format!(
                "failed to read root certificate {}: {error}",
                root_path.display()
            ))
        })?;
        let certs = parse_pem_certificates(&pem_bytes, root_path)?;
        builder.disable_built_in_roots(true);
        for cert in certs {
            builder.add_root_certificate(cert);
        }
    }

    if let (Some(cert_path), Some(key_path)) = (&tls_config.client_cert, &tls_config.client_key) {
        let cert_pem = std::fs::read(cert_path).map_err(|error| {
            Error::connection(format!(
                "failed to read client certificate {}: {error}",
                cert_path.display()
            ))
        })?;
        let key_pem = std::fs::read(key_path).map_err(|error| {
            Error::connection(format!(
                "failed to read client private key {}: {error}",
                key_path.display()
            ))
        })?;
        let identity = Identity::from_pkcs8(&cert_pem, &key_pem).map_err(|error| {
            Error::connection(format!(
                "failed to load client TLS identity with native-tls ({error}); consider using a rustls feature for PEM client certificates on this platform"
            ))
        })?;
        builder.identity(identity);
    }

    let connector = builder.build().map_err(Error::connection_from)?;
    Ok(MakeTlsConnector::new(connector))
}

pub(crate) async fn connect_native_tls(conn_url: &str, tls_config: &TlsConfig) -> Result<Client> {
    let tls_cfg = tls_config.clone();
    let connector = tokio::task::spawn_blocking(move || build_native_tls_connector(&tls_cfg))
        .await
        .map_err(|error| Error::connection(format!("TLS configuration task failed: {error}")))??;
    let (client, connection) = tokio_postgres::connect(conn_url, connector)
        .await
        .map_err(|error| format_connect_error(&error))?;
    super::spawn_connection(connection);
    Ok(client)
}
