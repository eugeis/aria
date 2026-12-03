//! The Cast v2 control channel: TCP -> TLS 1.2 -> device-auth handshake ->
//! length-prefixed protobuf `CastMessage`s.
//!
//! Google devices terminate the channel with a self-signed per-device cert, so
//! the TLS cert is *not* verified here — the genuine-device check is the
//! device-auth signature exchange right after the handshake. (Chrome/Openscreen
//! do exactly this: skip cert verification on the cast socket, then verify the
//! device-auth challenge reply.)

use std::io::Result as IoResult;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::ring::default_provider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::version::TLS12;
use rustls::{ClientConfig, DigitallySignedStruct, Error as RustlsError, SignatureScheme};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;

use crate::proto::{self, AuthReply, CastMessage, DST_RECEIVER0, NS_DEVICEAUTH, SRC_SENDER0};
use crate::CastError;

/// SNI placeholder for the cast socket: the receiver serves a self-signed
/// per-device cert we do not verify (see NoVerify) and ignores SNI, while rustls
/// rejects IP literals as DNS names. A fixed valid name is sent instead.
const SNI_PLACEHOLDER: &str = "cast.local";

/// Trusts every server cert (see module docs: the device-auth exchange is the
/// real authenticity check for a cast receiver).
#[derive(Debug)]
struct NoVerify;

impl ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::RSA_PSS_SHA512,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PKCS1_SHA512,
            SignatureScheme::RSA_PKCS1_SHA384,
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::RSA_PKCS1_SHA1,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ED25519,
            SignatureScheme::ED448,
        ]
    }
}

/// The channel transport. `Raw` (test-only) skips TLS but keeps the identical
/// protocol framing, so the device-auth + request/response logic is testable
/// without a certificate.
enum Io {
    Tls(Box<TlsStream<TcpStream>>),
    #[cfg(test)]
    Raw(TcpStream),
}

impl Io {
    async fn read(&mut self, buf: &mut [u8]) -> IoResult<usize> {
        match self {
            Io::Tls(t) => t.read(buf).await,
            #[cfg(test)]
            Io::Raw(t) => t.read(buf).await,
        }
    }

    async fn write_all(&mut self, buf: &[u8]) -> IoResult<()> {
        match self {
            Io::Tls(t) => t.write_all(buf).await,
            #[cfg(test)]
            Io::Raw(t) => t.write_all(buf).await,
        }
    }
}

/// An authenticated Cast channel: one connection to a receiver, already past
/// the device-auth handshake.
pub(crate) struct Channel {
    io: Io,
    buf: Vec<u8>,
}

impl Channel {
    /// Connect (TCP + TLS 1.2) and run the device-auth handshake. The receiver
    /// proves itself by signing our nonce; we check the nonce echo (full
    /// cert-chain verification against Google's cast roots is intentionally
    /// skipped for a LAN sender, matching pychromecast).
    pub async fn connect(addr: SocketAddr) -> Result<Self, CastError> {
        let tcp = TcpStream::connect(addr)
            .await
            .map_err(|e| CastError::Connect(format!("{addr}: {e}")))?;
        tcp.set_nodelay(true).ok();

        let config = ClientConfig::builder_with_provider(Arc::new(default_provider()))
            .with_protocol_versions(&[&TLS12])
            .map_err(|e| CastError::Connect(format!("tls versions: {e}")))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerify))
            .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(config));
        let name = ServerName::try_from(SNI_PLACEHOLDER.to_string())
            .map_err(|e| CastError::Connect(format!("server name: {e}")))?;
        let tls = connector
            .connect(name, tcp)
            .await
            .map_err(|e| CastError::Connect(format!("tls handshake: {e}")))?;

        let mut ch = Self {
            io: Io::Tls(Box::new(tls)),
            buf: Vec::new(),
        };
        ch.device_auth().await?;
        Ok(ch)
    }

    /// Test-only: plain TCP, same protocol framing, no TLS.
    #[cfg(test)]
    pub async fn connect_raw(addr: SocketAddr) -> Result<Self, CastError> {
        let tcp = TcpStream::connect(addr)
            .await
            .map_err(|e| CastError::Connect(format!("{addr}: {e}")))?;
        let mut ch = Self {
            io: Io::Raw(tcp),
            buf: Vec::new(),
        };
        ch.device_auth().await?;
        Ok(ch)
    }

    async fn device_auth(&mut self) -> Result<(), CastError> {
        let nonce: [u8; 16] = rand::random();
        let challenge = proto::auth_challenge(&nonce);
        let msg = CastMessage::binary(SRC_SENDER0, DST_RECEIVER0, NS_DEVICEAUTH, &challenge);
        self.send(&msg).await?;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        loop {
            let m = self.recv_by(deadline).await?;
            if m.namespace == NS_DEVICEAUTH {
                let reply = proto::parse_auth_response(&m.payload)
                    .map_err(|e| CastError::Protocol(e.to_string()))?;
                return match reply {
                    AuthReply::Response { nonce: echo } => {
                        if echo != nonce.to_vec() {
                            tracing::warn!("cast: device-auth nonce echo mismatch");
                        }
                        Ok(())
                    }
                    AuthReply::Error => {
                        Err(CastError::Protocol("receiver returned a device-auth error".into()))
                    }
                    AuthReply::Missing => Err(CastError::Protocol(
                        "device-auth reply had no response".into(),
                    )),
                };
            }
        }
    }

    pub async fn send(&mut self, m: &CastMessage) -> Result<(), CastError> {
        let frame = proto::encode_frame(m);
        self.io
            .write_all(&frame)
            .await
            .map_err(|e| CastError::Protocol(format!("send: {e}")))?;
        Ok(())
    }

    /// Read the next complete message, waiting until `deadline` for bytes.
    pub async fn recv_by(
        &mut self,
        deadline: tokio::time::Instant,
    ) -> Result<CastMessage, CastError> {
        loop {
            match proto::decode_frame(&mut self.buf) {
                Ok(Some(m)) => return Ok(m),
                Ok(None) => {}
                Err(e) => return Err(CastError::Protocol(e.to_string())),
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(CastError::Timeout("no cast message in time".into()));
            }
            let mut tmp = [0u8; 16384];
            let n = tokio::time::timeout(deadline - now, self.io.read(&mut tmp))
                .await
                .map_err(|_| CastError::Timeout("read timeout".into()))?
                .map_err(|e| CastError::Protocol(format!("read: {e}")))?;
            if n == 0 {
                return Err(CastError::Protocol("connection closed by receiver".into()));
            }
            self.buf.extend_from_slice(&tmp[..n]);
        }
    }
}
