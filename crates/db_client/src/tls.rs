use std::sync::Arc;

use anyhow::{Context as _, Result};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls;
use tokio_rustls::rustls::client::WebPkiServerVerifier;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::crypto::{
    CryptoProvider, verify_tls12_signature, verify_tls13_signature,
};
use tokio_rustls::rustls::pki_types::pem::PemObject as _;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use tokio_rustls::rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme,
};

use crate::connection::{ConnectionConfig, SslMode};

fn non_empty(path: &Option<String>) -> Option<&str> {
    path.as_deref().filter(|path| !path.trim().is_empty())
}

/// What encrypts a connection as the SSL mode asks, or `None` where it asks for nothing.
pub(crate) fn tls_connector(config: &ConnectionConfig) -> Result<Option<TlsConnector>> {
    if config.ssl_mode == SslMode::Disabled {
        return Ok(None);
    }
    let provider = CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::ring::default_provider()));
    let chain = match config.ssl_mode {
        SslMode::Disabled | SslMode::Require => None,
        SslMode::VerifyCa | SslMode::VerifyFull => Some(
            WebPkiServerVerifier::builder_with_provider(
                Arc::new(trusted_authorities(config)?),
                provider.clone(),
            )
            .build()
            .context("Cannot check certificates")?,
        ),
    };
    let verifier = Verifier {
        provider: provider.clone(),
        chain,
        checks_name: config.ssl_mode == SslMode::VerifyFull,
    };
    let builder = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier));
    let client = match non_empty(&config.ssl_client_cert_path) {
        None => builder.with_no_client_auth(),
        Some(certificate_path) => {
            // The key may be in the same file as the certificate.
            let key_path = non_empty(&config.ssl_client_key_path).unwrap_or(certificate_path);
            let key = PrivateKeyDer::from_pem_file(key_path)
                .with_context(|| format!("Failed to read the client's key from {key_path}"))?;
            builder
                .with_client_auth_cert(certificates(certificate_path)?, key)
                .context("The client's certificate and its key cannot be used")?
        }
    };
    Ok(Some(TlsConnector::from(Arc::new(client))))
}

fn certificates(path: &str) -> Result<Vec<CertificateDer<'static>>> {
    let certificates = CertificateDer::pem_file_iter(path)
        .and_then(|found| found.collect::<Result<Vec<_>, _>>())
        .with_context(|| format!("Failed to read the certificates in {path}"))?;
    if certificates.is_empty() {
        anyhow::bail!("There is no certificate in {path}");
    }
    Ok(certificates)
}

/// The authority named in the settings alone, or else those the system trusts.
fn trusted_authorities(config: &ConnectionConfig) -> Result<RootCertStore> {
    let mut authorities = RootCertStore::empty();
    if let Some(path) = non_empty(&config.ssl_ca_path) {
        for certificate in certificates(path)? {
            authorities
                .add(certificate)
                .with_context(|| format!("A certificate in {path} cannot be used"))?;
        }
        return Ok(authorities);
    }
    let found = rustls_native_certs::load_native_certs();
    for error in &found.errors {
        log::warn!("could not read a trusted certificate of the system: {error}");
    }
    authorities.add_parsable_certificates(found.certs);
    if authorities.is_empty() {
        anyhow::bail!("The system has no trusted certificates. Name a CA certificate file");
    }
    Ok(authorities)
}

/// Checks as much of the server's certificate as the SSL mode asks for.
#[derive(Debug)]
struct Verifier {
    provider: Arc<CryptoProvider>,
    chain: Option<Arc<WebPkiServerVerifier>>,
    checks_name: bool,
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let Some(chain) = &self.chain else {
            return Ok(ServerCertVerified::assertion());
        };
        match chain.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now) {
            // The name is looked at last, so everything else was in order.
            Err(rustls::Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) if !self.checks_name => Ok(ServerCertVerified::assertion()),
            verdict => verdict,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            certificate,
            signature,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            certificate,
            signature,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}
