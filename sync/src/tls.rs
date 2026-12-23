// SPDX-License-Identifier: GPL-3.0-or-later
//! TLS for ureq, written here for one reason: when a certificate is not
//! trusted, the caller must learn which one it was, so that the person can
//! be asked. The rules are the system's trusted certificates, plus single
//! certificates the person said yes to. There is no way to accept anything.

use std::fmt;
use std::io::{Read, Write};
use std::sync::Arc;

use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, ClientConfig, ClientConnection, DigitallySignedStruct, OtherError, RootCertStore, SignatureScheme, StreamOwned};
use sha2::{Digest, Sha256};
use ureq::unversioned::transport::{Buffers, ConnectionDetails, Connector, Either, LazyBuffers, NextTimeout, Transport, TransportAdapter};

use crate::error::{CertificateProblem, CertificateReason, Error, Fingerprint, TrustedCertificate};

pub(crate) fn config(trusted: &[TrustedCertificate]) -> Arc<ClientConfig> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut roots = RootCertStore::empty();
    // Certificates that cannot be read are left out, as other programs do.
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    // Without any root there is no usual check; then only certificates the
    // person said yes to can pass.
    let usual = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone()).build().ok();
    let verifier = Verifier { usual, provider: provider.clone(), trusted: trusted.to_vec() };
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("the provider has TLS 1.2 and 1.3")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    Arc::new(config)
}

#[derive(Debug)]
struct Verifier {
    usual: Option<Arc<WebPkiServerVerifier>>,
    provider: Arc<CryptoProvider>,
    trusted: Vec<TrustedCertificate>,
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(&self, cert: &CertificateDer<'_>, chain: &[CertificateDer<'_>], name: &ServerName<'_>, ocsp: &[u8], now: UnixTime) -> Result<ServerCertVerified, rustls::Error> {
        let refused = match &self.usual {
            Some(usual) => match usual.verify_server_cert(cert, chain, name, ocsp, now) {
                Ok(ok) => return Ok(ok),
                Err(e) => e,
            },
            None => CertificateError::UnknownIssuer.into(),
        };
        let fingerprint = Fingerprint(Sha256::digest(cert).into());
        let host = name.to_str();
        // The person said yes to exactly this certificate here. The handshake
        // still has to prove that the server holds its key.
        if self.trusted.iter().any(|t| t.fingerprint == fingerprint && t.host.eq_ignore_ascii_case(&host)) {
            return Ok(ServerCertVerified::assertion());
        }
        let reason = match &refused {
            rustls::Error::InvalidCertificate(e) => reason(e),
            _ => CertificateReason::Other,
        };
        let names = webpki::EndEntityCert::try_from(cert)
            .map(|c| c.valid_dns_names().take(20).map(|n| n.chars().take(253).collect()).collect())
            .unwrap_or_default();
        let problem = CertificateProblem { host: host.into_owned(), fingerprint, names, reason };
        Err(rustls::Error::Other(OtherError(Arc::new(Refused(problem)))))
    }

    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

fn reason(e: &CertificateError) -> CertificateReason {
    use CertificateError as C;
    match e {
        C::UnknownIssuer => CertificateReason::UnknownIssuer,
        // As `openssl req -x509` makes them: its own authority.
        C::Other(OtherError(e)) if matches!(e.downcast_ref(), Some(webpki::Error::CaUsedAsEndEntity)) => CertificateReason::UnknownIssuer,
        C::NotValidForName | C::NotValidForNameContext { .. } => CertificateReason::WrongName,
        C::Expired | C::ExpiredContext { .. } => CertificateReason::Expired,
        C::NotValidYet | C::NotValidYetContext { .. } => CertificateReason::NotYetValid,
        C::Revoked => CertificateReason::Revoked,
        _ => CertificateReason::Other,
    }
}

/// Carries the problem through rustls and ureq back to the client.
#[derive(Debug)]
struct Refused(CertificateProblem);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the server's certificate is not trusted")
    }
}

impl std::error::Error for Refused {}

/// The certificate problem inside an error, if that is what it was.
pub(crate) fn certificate_problem(e: &std::io::Error) -> Option<Error> {
    match e.get_ref()?.downcast_ref::<rustls::Error>()? {
        rustls::Error::Other(OtherError(inner)) => {
            let refused = inner.downcast_ref::<Refused>()?;
            Some(Error::Certificate(Box::new(refused.0.clone())))
        }
        _ => None,
    }
}

pub(crate) struct TlsConnector(pub Arc<ClientConfig>);

impl fmt::Debug for TlsConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TlsConnector")
    }
}

impl<In: Transport> Connector<In> for TlsConnector {
    type Out = Either<In, TlsTransport>;

    fn connect(&self, details: &ConnectionDetails, chained: Option<In>) -> Result<Option<Self::Out>, ureq::Error> {
        let Some(transport) = chained else { return Ok(None) };
        if !details.needs_tls() {
            return Ok(Some(Either::A(transport)));
        }
        let host = details.uri.host().unwrap_or_default().trim_matches(['[', ']']);
        let name = ServerName::try_from(host).map_err(|_| ureq::Error::Tls("not a host name"))?.to_owned();
        let mut conn = ClientConnection::new(self.0.clone(), name).map_err(|_| ureq::Error::Tls("no TLS session"))?;
        let mut sock = TransportAdapter::new(transport.boxed(), details.current_time.clone());
        sock.set_timeout(details.timeout);
        conn.complete_io(&mut sock)?;
        let buffers = LazyBuffers::new(details.config.input_buffer_size(), details.config.output_buffer_size());
        Ok(Some(Either::B(TlsTransport { buffers, stream: StreamOwned { conn, sock } })))
    }
}

pub(crate) struct TlsTransport {
    buffers: LazyBuffers,
    stream: StreamOwned<ClientConnection, TransportAdapter>,
}

impl fmt::Debug for TlsTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TlsTransport")
    }
}

impl Transport for TlsTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        self.stream.sock.set_timeout(timeout);
        let output = &self.buffers.output()[..amount];
        self.stream.write_all(output)?;
        Ok(())
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        self.stream.sock.set_timeout(timeout);
        let input = self.buffers.input_append_buf();
        let amount = self.stream.read(input)?;
        self.buffers.input_appended(amount);
        Ok(amount > 0)
    }

    fn is_open(&mut self) -> bool {
        self.stream.sock.get_mut().is_open()
    }

    fn is_tls(&self) -> bool {
        true
    }
}
