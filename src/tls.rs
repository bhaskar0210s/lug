//! The secure session a phone asks for once it has been paired.
//!
//! Pairing left three things on this Mac: a certificate and key for the Mac,
//! and the certificate the phone will present. Both sides prove who they are,
//! and the phone's certificate has to be exactly the one from the pairing.

use crate::{Error, Result};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::Arc;

/// A stream to the phone, secured or not as the phone asked.
pub enum Stream {
    Plain(UnixStream),
    Secure(Box<StreamOwned<ClientConnection, UnixStream>>),
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(buf),
            Stream::Secure(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.write(buf),
            Stream::Secure(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            Stream::Secure(s) => s.flush(),
        }
    }
}

/// Accepts one certificate only: the phone's, as recorded when it was paired.
#[derive(Debug)]
struct Pinned {
    device: CertificateDer<'static>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        if end_entity.as_ref() == self.device.as_ref() {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("the certificate is not the one from the pairing".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// What this Mac needs to open secure sessions with one phone.
pub struct Identity {
    config: Arc<ClientConfig>,
}

fn tls<E: std::fmt::Display>(e: E) -> Error {
    Error::Tls(e.to_string())
}

impl Identity {
    /// Builds the identity from the three PEM texts of a pairing.
    pub fn new(host_certificate: &[u8], host_key: &[u8], device_certificate: &[u8]) -> Result<Identity> {
        let host = CertificateDer::from_pem_slice(host_certificate).map_err(tls)?;
        let key = PrivateKeyDer::from_pem_slice(host_key).map_err(tls)?;
        let device = CertificateDer::from_pem_slice(device_certificate).map_err(tls)?;
        // The phone offers no post-quantum key exchange, which is all the
        // provider's deprecation is about; it is the smaller of the two.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(tls)?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Pinned { device, provider }))
            .with_client_auth_cert(vec![host], key)
            .map_err(tls)?;
        config.enable_sni = false;
        Ok(Identity { config: Arc::new(config) })
    }

    /// Runs the handshake on a stream the phone has asked to secure.
    pub fn secure(&self, mut socket: UnixStream) -> Result<Stream> {
        let name = ServerName::try_from("iphone.invalid").map_err(tls)?;
        let mut connection = ClientConnection::new(self.config.clone(), name).map_err(tls)?;
        while connection.is_handshaking() {
            connection.complete_io(&mut socket).map_err(tls)?;
        }
        Ok(Stream::Secure(Box::new(StreamOwned::new(connection, socket))))
    }
}
