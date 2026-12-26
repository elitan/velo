//! A connection to a branch that uses TLS as the connection string asks for.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_postgres::tls::{ChannelBinding, MakeTlsConnect, TlsConnect};
use tokio_postgres::{Client, Socket};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use crate::client::format_pg_error;

const TIMEOUT: Duration = Duration::from_secs(15);

/// `sslmode=require` and `prefer` encrypt without a look at the certificate, as in `psql`. Servers at
/// home and at work often have one that no authority signed.
#[derive(Debug)]
struct AnyCertificate(Arc<CryptoProvider>);

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[derive(Clone)]
struct Tls(Arc<ClientConfig>);

struct TlsTo {
    config: Arc<ClientConfig>,
    host: ServerName<'static>,
}

struct Encrypted(TlsStream<Socket>);

impl Tls {
    fn new(verify: bool) -> Result<Self, String> {
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?;
        let config = if verify {
            let roots = RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            };
            config.with_root_certificates(roots)
        } else {
            config
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(AnyCertificate(provider)))
        };
        Ok(Self(Arc::new(config.with_no_client_auth())))
    }
}

impl MakeTlsConnect<Socket> for Tls {
    type Stream = Encrypted;
    type TlsConnect = TlsTo;
    type Error = rustls::pki_types::InvalidDnsNameError;

    fn make_tls_connect(&mut self, host: &str) -> Result<TlsTo, Self::Error> {
        Ok(TlsTo {
            config: self.0.clone(),
            host: ServerName::try_from(host.to_string())?,
        })
    }
}

impl TlsConnect<Socket> for TlsTo {
    type Stream = Encrypted;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = io::Result<Encrypted>> + Send>>;

    fn connect(self, stream: Socket) -> Self::Future {
        Box::pin(async move {
            let connecting = TlsConnector::from(self.config).connect(self.host, stream);
            connecting.await.map(Encrypted)
        })
    }
}

impl tokio_postgres::tls::TlsStream for Encrypted {
    fn channel_binding(&self) -> ChannelBinding {
        ChannelBinding::none()
    }
}

impl AsyncRead for Encrypted {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for Encrypted {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

/// `tokio-postgres` does not know the modes that check the certificate. Returns the URL with one it
/// knows, and whether to check.
fn without_verify(url: &str) -> (String, bool) {
    let Some((start, query)) = url.split_once('?') else {
        return (url.into(), false);
    };
    let mut verify = false;
    let params = query.split('&').map(|param| match param {
        // Checking more than asked for is fine.
        "sslmode=verify-full" | "sslmode=verify-ca" => {
            verify = true;
            "sslmode=require"
        }
        // Without TLS if the server takes that. `prefer` is at least as safe.
        "sslmode=allow" => "sslmode=prefer",
        param => param,
    });
    let params = params.collect::<Vec<_>>().join("&");
    (format!("{start}?{params}"), verify)
}

/// Connect with a connection string. Errors never have it in them.
pub(super) async fn connect(url: &str) -> Result<Client, String> {
    for option in ["sslrootcert", "sslcert", "sslkey", "sslcrl"] {
        if url.contains(&format!("{option}=")) {
            return Err(format!(
                "Kvist does not know {option} in a connection string"
            ));
        }
    }
    let (url, verify) = without_verify(url);
    let config: tokio_postgres::Config = url.parse().map_err(|_| {
        "invalid connection string; it looks like postgresql://user:password@host:port/database"
    })?;
    let connecting = config.connect(Tls::new(verify)?);
    let (client, connection) = tokio::time::timeout(TIMEOUT, connecting)
        .await
        .map_err(|_| "cannot connect to the branch: no answer".to_string())?
        .map_err(|e| {
            let cause = std::error::Error::source(&e).filter(|_| e.as_db_error().is_none());
            let cause = cause.map(|c| format!(": {c}")).unwrap_or_default();
            format!(
                "cannot connect to the branch: {}{cause}",
                format_pg_error(&e)
            )
        })?;
    tokio::spawn(connection);
    Ok(client)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_when_to_check_the_certificate() {
        let url = "postgresql://a:b@h/d?sslmode=verify-full&options=endpoint%3Dx";
        let expected = "postgresql://a:b@h/d?sslmode=require&options=endpoint%3Dx";
        assert_eq!(without_verify(url), (expected.into(), true));
        for same in ["postgresql://h/d", expected] {
            assert_eq!(without_verify(same), (same.into(), false));
        }
    }
}
