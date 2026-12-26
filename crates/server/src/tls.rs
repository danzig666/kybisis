//! Certificates: from files, or from an ACME service through TLS-ALPN-01 (RFC 8737), which needs
//! nothing but the port the service listens on anyway.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use instant_acme::{
    Account, AccountCredentials, AuthorizationStatus, ChallengeType, Identifier, NewAccount,
    NewOrder, OrderStatus, RetryPolicy,
};
use rcgen::{CertificateParams, CustomExtension, KeyPair};
use sha2::{Digest, Sha256};
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::rustls::server::{ClientHello, ResolvesServerCert};
use tokio_rustls::rustls::sign::CertifiedKey;
use tokio_rustls::rustls::{ServerConfig, crypto::aws_lc_rs};

use crate::files::{private_dir, write_private};
use crate::http::now_ms;

/// The protocol name an ACME service uses when it checks who answers on the port.
pub const ACME_ALPN: &[u8] = b"acme-tls/1";

type Failure = Box<dyn std::error::Error + Send + Sync>;

/// The certificates in use. They can be replaced while connections come in.
#[derive(Default)]
pub struct Certificates {
    current: RwLock<Option<Arc<CertifiedKey>>>,
    challenge: RwLock<Option<Arc<CertifiedKey>>>,
    /// For the operator.
    state: Mutex<String>,
}

impl fmt::Debug for Certificates {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Certificates({})", self.state())
    }
}

impl ResolvesServerCert for Certificates {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let is_check = hello
            .alpn()
            .is_some_and(|mut names| names.any(|n| n == ACME_ALPN));
        let which = if is_check {
            &self.challenge
        } else {
            &self.current
        };
        which.read().expect("nobody panics holding it").clone()
    }
}

impl Certificates {
    pub fn state(&self) -> String {
        self.state.lock().expect("nobody panics holding it").clone()
    }

    fn report(&self, state: String) {
        eprintln!("certificate: {state}");
        *self.state.lock().expect("nobody panics holding it") = state;
    }

    pub fn is_ready(&self) -> bool {
        self.current
            .read()
            .expect("nobody panics holding it")
            .is_some()
    }

    fn install(&self, pem: &Pem) {
        *self.current.write().expect("nobody panics holding it") = Some(pem.key.clone());
        self.report(format!(
            "valid until {}",
            crate::files::stamp(pem.not_after * 1000)
        ));
    }

    /// Reads certificate and key again.
    pub fn load_files(&self, certificate: &Path, key: &Path) -> Result<(), String> {
        let read =
            |path: &Path| std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()));
        let pem = Pem::parse(&read(certificate)?, &read(key)?)
            .map_err(|e| format!("{}: {e}", certificate.display()))?;
        self.install(&pem);
        Ok(())
    }
}

struct Pem {
    key: Arc<CertifiedKey>,
    not_before: u64,
    not_after: u64,
}

impl Pem {
    fn parse(chain: &[u8], key: &[u8]) -> Result<Pem, Failure> {
        let chain: Vec<CertificateDer<'static>> =
            CertificateDer::pem_slice_iter(chain).collect::<Result<_, _>>()?;
        let first = chain.first().ok_or("there is no certificate in it")?;
        let (_, parsed) = x509_parser::parse_x509_certificate(first)?;
        let validity = parsed.validity();
        let seconds = |t: x509_parser::time::ASN1Time| u64::try_from(t.timestamp()).unwrap_or(0);
        let (not_before, not_after) = (seconds(validity.not_before), seconds(validity.not_after));
        let key = PrivateKeyDer::from_pem_slice(key)?;
        // Also checks that the two belong together.
        let key = CertifiedKey::from_der(chain, key, &aws_lc_rs::default_provider())?;
        Ok(Pem {
            key: Arc::new(key),
            not_before,
            not_after,
        })
    }

    /// With a third of its life left, in seconds since 1970.
    fn renew_at(&self) -> u64 {
        self.not_after - self.not_after.saturating_sub(self.not_before) / 3
    }
}

pub fn server_config(certificates: Arc<Certificates>) -> Result<ServerConfig, String> {
    let provider = Arc::new(aws_lc_rs::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_cert_resolver(certificates);
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec(), ACME_ALPN.to_vec()];
    Ok(config)
}

#[derive(Clone, Debug)]
pub struct Acme {
    pub host: String,
    pub directory: String,
    pub directory_ca: Option<PathBuf>,
    pub contact: Option<String>,
    /// Where the account and the certificate are kept.
    pub dir: PathBuf,
}

impl Acme {
    /// Files are kept per directory, so a test service's certificate is never taken for a real one.
    fn file(&self, name: &str) -> PathBuf {
        let tag = Sha256::digest(&self.directory);
        self.dir.join(format!(
            "{name}-{:02x}{:02x}{:02x}.pem",
            tag[0], tag[1], tag[2]
        ))
    }

    /// Gets a certificate and renews it for as long as the service runs.
    pub async fn run(self, certificates: Arc<Certificates>) {
        let mut failures = 0;
        loop {
            let stored = self.stored();
            if let Some(pem) = &stored
                && pem.not_after > now_ms() / 1000
                && !certificates.is_ready()
            {
                certificates.install(pem);
            }
            let left = stored.map_or(0, |p| p.renew_at().saturating_sub(now_ms() / 1000));
            if left > 0 {
                failures = 0;
                tokio::time::sleep(Duration::from_secs(left.min(12 * 3600))).await;
                continue;
            }
            if !certificates.is_ready() {
                certificates.report(format!("requesting one for {}", self.host));
            }
            match self.obtain(&certificates).await {
                Ok(pem) => certificates.install(&pem),
                Err(error) => {
                    // Certificate authorities allow only a few failures an hour.
                    let minutes = [1, 5, 15, 60][failures.min(3)];
                    failures += 1;
                    certificates.report(format!("failed, next try in {minutes} min: {error}"));
                    tokio::time::sleep(Duration::from_secs(minutes * 60)).await;
                }
            }
            *certificates
                .challenge
                .write()
                .expect("nobody panics holding it") = None;
        }
    }

    fn certificate_file(&self) -> PathBuf {
        self.file(&self.host)
    }

    /// Key and chain are one file, so they always belong together.
    fn stored(&self) -> Option<Pem> {
        let text = std::fs::read(self.certificate_file()).ok()?;
        Pem::parse(&text, &text).ok()
    }

    async fn account(&self) -> Result<Account, Failure> {
        let builder = || match &self.directory_ca {
            Some(path) => Account::builder_with_root(path),
            None => Account::builder(),
        };
        let file = self.file("account");
        if let Ok(stored) = std::fs::read(&file) {
            let credentials: AccountCredentials = serde_json::from_slice(&stored)?;
            return Ok(builder()?.from_credentials(credentials).await?);
        }
        let contact: Vec<String> = self.contact.iter().map(|c| format!("mailto:{c}")).collect();
        let contact: Vec<&str> = contact.iter().map(String::as_str).collect();
        let new = NewAccount {
            contact: &contact,
            // The configuration is only accepted with `agree_tos = true`.
            terms_of_service_agreed: true,
            only_return_existing: false,
        };
        let (account, credentials) = builder()?
            .create(&new, self.directory.clone(), None)
            .await?;
        write_private(&file, &serde_json::to_vec(&credentials)?)?;
        Ok(account)
    }

    async fn obtain(&self, certificates: &Certificates) -> Result<Pem, Failure> {
        private_dir(&self.dir)?;
        let account = self.account().await?;
        let names = [Identifier::Dns(self.host.clone())];
        let mut order = account.new_order(&NewOrder::new(&names)).await?;
        let mut authorizations = order.authorizations();
        while let Some(authorization) = authorizations.next().await {
            let mut authorization = authorization?;
            if authorization.status == AuthorizationStatus::Valid {
                continue;
            }
            let mut challenge = authorization
                .challenge(ChallengeType::TlsAlpn01)
                .ok_or("the certificate authority does not offer TLS-ALPN-01")?;
            let proof = self.proof(challenge.key_authorization().digest().as_ref())?;
            *certificates
                .challenge
                .write()
                .expect("nobody panics holding it") = Some(Arc::new(proof));
            challenge.set_ready().await?;
        }
        let retries = RetryPolicy::default().timeout(Duration::from_secs(120));
        let status = order.poll_ready(&retries).await?;
        if status != OrderStatus::Ready {
            return Err(format!(
                "{} could not reach this machine as {} on port 443. Check the DNS record and the firewall.",
                self.directory, self.host
            )
            .into());
        }
        let key = order.finalize().await?;
        let chain = order.poll_certificate(&retries).await?;
        let text = format!("{key}\n{chain}");
        let pem = Pem::parse(text.as_bytes(), text.as_bytes())?;
        write_private(&self.certificate_file(), text.as_bytes())?;
        Ok(pem)
    }

    /// The certificate that proves control of the port: self-signed, with the digest inside.
    fn proof(&self, digest: &[u8]) -> Result<CertifiedKey, Failure> {
        let key = KeyPair::generate()?;
        let mut params = CertificateParams::new([self.host.clone()])?;
        params.custom_extensions = vec![CustomExtension::new_acme_identifier(digest)];
        let certificate = params.self_signed(&key)?;
        let der = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(key.serialize_der()));
        let signer = aws_lc_rs::default_provider()
            .key_provider
            .load_private_key(der)?;
        // Not `from_der`: it refuses the extension, which has to be critical.
        Ok(CertifiedKey::new(vec![certificate.der().clone()], signer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acme(dir: &Path) -> Acme {
        Acme {
            host: "sync.example.org".to_owned(),
            directory: "https://acme.example/dir".to_owned(),
            directory_ca: None,
            contact: None,
            dir: dir.to_owned(),
        }
    }

    #[test]
    fn the_proof_has_the_form_of_rfc_8737() {
        let digest = [7; 32];
        let proof = acme(Path::new("")).proof(&digest).unwrap();
        let (_, certificate) = x509_parser::parse_x509_certificate(&proof.cert[0]).unwrap();
        let names = certificate.subject_alternative_name().unwrap().unwrap();
        assert_eq!(
            names.value.general_names,
            [x509_parser::extensions::GeneralName::DNSName(
                "sync.example.org"
            )]
        );
        let extension = certificate
            .extensions()
            .iter()
            .find(|e| e.oid.to_id_string() == "1.3.6.1.5.5.7.1.31")
            .unwrap();
        assert!(extension.critical);
        // An octet string of 32 bytes.
        assert_eq!(extension.value, [&[4, 32][..], &digest].concat());
    }

    #[test]
    fn a_stored_certificate_is_renewed_with_a_third_of_its_life_left() {
        let dir = tempfile::tempdir().unwrap();
        let acme = acme(dir.path());
        assert!(acme.stored().is_none());
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new([acme.host.clone()]).unwrap();
        params.not_before = rcgen::date_time_ymd(2026, 1, 1);
        params.not_after = rcgen::date_time_ymd(2026, 4, 1);
        let certificate = params.self_signed(&key).unwrap();
        let text = format!("{}\n{}", key.serialize_pem(), certificate.pem());
        write_private(&acme.certificate_file(), text.as_bytes()).unwrap();
        // 90 days from 2026-01-01, so 60 days in.
        let start = 1_767_225_600;
        assert_eq!(acme.stored().unwrap().renew_at(), start + 60 * 86_400);
        // Another key does not belong to it.
        let other = KeyPair::generate().unwrap().serialize_pem();
        assert!(Pem::parse(certificate.pem().as_bytes(), other.as_bytes()).is_err());
    }
}
