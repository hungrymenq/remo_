use std::{
    net::{Ipv4Addr, SocketAddrV4},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use quinn::{
    ClientConfig, RecvStream, SendStream, ServerConfig, TransportConfig,
    crypto::rustls::{QuicClientConfig, QuicServerConfig},
};
use rustls::{
    DigitallySignedStruct, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature},
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use crate::config::{devices::Identity, vault::serialize_secret};

const PREFIX: &str = "rn1-";
const ALPN: &[u8] = b"remote-nexus/1";
const FRAME_LIMIT: usize = 2048;

pub struct Invitation {
    pub address: SocketAddrV4,
    pub fingerprint: [u8; 32],
    pub secret: SecretString,
}

impl Invitation {
    pub fn encode(&self) -> Result<SecretString> {
        let mut bytes = Zeroizing::new([0_u8; 70]);
        bytes[..4].copy_from_slice(&self.address.ip().octets());
        bytes[4..6].copy_from_slice(&self.address.port().to_be_bytes());
        bytes[6..38].copy_from_slice(&self.fingerprint);
        ensure!(
            URL_SAFE_NO_PAD.decode_slice(self.secret.expose_secret(), &mut bytes[38..])? == 32,
            "Некорректный секрет приглашения"
        );
        Ok(SecretString::from(format!(
            "{PREFIX}{}",
            URL_SAFE_NO_PAD.encode(bytes.as_slice())
        )))
    }

    pub fn parse(input: &str) -> Result<Self> {
        let text = input
            .trim()
            .strip_prefix(PREFIX)
            .context("Вставьте токен, созданный в remote-nexus")?;
        ensure!(
            text.len() == 94,
            "Токен повреждён или скопирован не полностью"
        );
        let bytes = Zeroizing::new(
            URL_SAFE_NO_PAD
                .decode(text)
                .context("Некорректный формат токена")?,
        );
        ensure!(bytes.len() == 70, "Некорректная длина токена");
        let ip = Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]);
        let address = SocketAddrV4::new(ip, u16::from_be_bytes([bytes[4], bytes[5]]));
        validate_address(address)?;
        Ok(Self {
            address,
            fingerprint: bytes[6..38].try_into()?,
            secret: SecretString::from(URL_SAFE_NO_PAD.encode(&bytes[38..])),
        })
    }
}

pub fn validate_address(address: SocketAddrV4) -> Result<()> {
    let ip = address.ip();
    ensure!(
        address.port() != 0 && !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast(),
        "Укажите IPv4-адрес и порт второго компьютера"
    );
    Ok(())
}

pub fn hash(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

pub fn new_secret() -> Result<SecretString> {
    let mut bytes = Zeroizing::new([0_u8; 32]);
    getrandom::fill(bytes.as_mut())
        .map_err(|_| anyhow::anyhow!("Не удалось создать секрет устройства"))?;
    Ok(SecretString::from(URL_SAFE_NO_PAD.encode(bytes.as_slice())))
}

pub fn verifier(secret: &SecretString) -> [u8; 32] {
    hash(secret.expose_secret().as_bytes())
}

pub fn make_identity() -> Result<Identity> {
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["remote-nexus".to_owned()])?;
    let key = Zeroizing::new(signing_key.serialize_der());
    Ok(Identity {
        certificate: URL_SAFE_NO_PAD.encode(cert.der().as_ref()),
        key: SecretString::from(URL_SAFE_NO_PAD.encode(&*key)),
    })
}

pub fn server_config(identity: &Identity) -> Result<(ServerConfig, [u8; 32])> {
    let cert = URL_SAFE_NO_PAD.decode(&identity.certificate)?;
    let fingerprint = hash(&cert);
    let private = URL_SAFE_NO_PAD.decode(identity.key.expose_secret())?;
    let mut tls = rustls::ServerConfig::builder_with_provider(crypto())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(cert)],
            PrivatePkcs8KeyDer::from(private).into(),
        )?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut config = ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
    config.transport_config(transport()?);
    Ok((config, fingerprint))
}

pub fn client_config(fingerprint: [u8; 32]) -> Result<ClientConfig> {
    let provider = crypto();
    let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned {
            fingerprint,
            provider,
        }))
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut config = ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    config.transport_config(transport()?);
    Ok(config)
}

fn crypto() -> Arc<CryptoProvider> {
    #[allow(
        deprecated,
        reason = "ring используется статической сборкой клиента и Quinn"
    )]
    let provider = rustls::crypto::ring::default_provider();
    Arc::new(provider)
}

fn transport() -> Result<Arc<TransportConfig>> {
    let mut transport = TransportConfig::default();
    transport
        .max_concurrent_bidi_streams(2_u8.into())
        .max_concurrent_uni_streams(0_u8.into())
        .max_idle_timeout(Some(Duration::from_secs(20).try_into()?))
        .keep_alive_interval(Some(Duration::from_secs(5)));
    Ok(Arc::new(transport))
}

#[derive(Debug)]
struct Pinned {
    fingerprint: [u8; 32],
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if bool::from(hash(end_entity.as_ref()).ct_eq(&self.fingerprint)) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ))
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

#[derive(Serialize, Deserialize)]
pub struct Auth {
    pub name: String,
    pub remembered_id: Option<String>,
    pub remember: bool,
    #[serde(default)]
    pub streams: bool,
    #[serde(serialize_with = "serialize_secret")]
    pub secret: SecretString,
}

#[derive(Serialize, Deserialize)]
pub struct Remembered {
    pub id: String,
    #[serde(serialize_with = "serialize_secret")]
    pub secret: SecretString,
}

#[derive(Serialize, Deserialize)]
pub enum Reply {
    Accepted {
        name: String,
        remembered: Option<Remembered>,
        #[serde(default)]
        streams: bool,
        #[serde(default)]
        desktop: bool,
    },
    Denied,
    Busy,
}

pub async fn write_frame(stream: &mut SendStream, message: &impl Serialize) -> Result<()> {
    let bytes = Zeroizing::new(serde_json::to_vec(message)?);
    ensure!(
        bytes.len() <= FRAME_LIMIT,
        "Сообщение сопряжения слишком велико"
    );
    stream.write_all(&bytes).await?;
    stream.finish()?;
    Ok(())
}

pub async fn read_frame<T: DeserializeOwned>(stream: &mut RecvStream) -> Result<T> {
    let bytes = Zeroizing::new(stream.read_to_end(FRAME_LIMIT).await?);
    serde_json::from_slice(&bytes).context("Повреждено сообщение сопряжения")
}

pub fn local_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .map_or_else(|_| "Компьютер".to_owned(), |name| device_name(&name))
}

pub fn device_name(name: &str) -> String {
    let name: String = name
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(48)
        .collect();
    if name.is_empty() {
        "Компьютер".to_owned()
    } else {
        name
    }
}
