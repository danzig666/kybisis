//! Signed requests: one fixed profile of RFC 9421 with the body digest of RFC 9530
//! (`spec/PROTOCOL.md` section 12).
//!
//! The profile leaves no choices, so a verifier rebuilds the header it expects and compares,
//! instead of parsing structured fields.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ed25519_dalek::{Signature, Signer};
pub use ed25519_dalek::{SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};

/// Longest time between creation and expiry.
pub const MAX_LIFETIME_S: u64 = 300;

/// Which of a vault's two keys signs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    Member,
    Admin,
}

impl Role {
    pub fn name(self) -> &'static str {
        match self {
            Role::Member => "member",
            Role::Admin => "admin",
        }
    }
}

/// What a signature covers.
#[derive(Clone, Copy, Debug)]
pub struct Target<'a> {
    pub method: &'a str,
    /// The service's public origin, then path and query exactly as sent.
    pub uri: &'a str,
    /// The `Content-Digest` header. Present exactly for POST and PUT, with or without a body.
    pub digest: Option<&'a str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Params {
    pub created: u64,
    pub expires: u64,
    pub nonce: [u8; 16],
    pub role: Role,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignError {
    /// A header is missing, or not in the one form this profile allows.
    Malformed,
    Mismatch,
}

pub fn content_digest(body: &[u8]) -> String {
    format!("sha-256=:{}:", STANDARD.encode(Sha256::digest(body)))
}

/// RFC 9421, section 2.5: one line per component, then the parameters.
pub fn signature_base(components: &[(&str, &str)], params: &str) -> String {
    let mut base = String::new();
    for (name, value) in components {
        base.push_str(&format!("\"{name}\": {value}\n"));
    }
    base.push_str("\"@signature-params\": ");
    base.push_str(params);
    base
}

impl Params {
    fn text(&self, with_digest: bool) -> String {
        format!(
            "(\"@method\" \"@target-uri\"{});created={};expires={};nonce=\"{}\";keyid=\"{}\";alg=\"ed25519\";tag=\"ky1\"",
            if with_digest {
                " \"content-digest\""
            } else {
                ""
            },
            self.created,
            self.expires,
            URL_SAFE_NO_PAD.encode(self.nonce),
            self.role.name(),
        )
    }

    /// Reads the values out of a `Signature-Input` header. Accepts nothing but what
    /// [`sign_request`] writes.
    pub fn parse(header: &str) -> Result<Params, SignError> {
        let text = header.strip_prefix("ky=").ok_or(SignError::Malformed)?;
        let field = |name: &str| {
            let start = text.find(&format!(";{name}="))? + name.len() + 2;
            let end = text[start..].find(';').map_or(text.len(), |n| start + n);
            Some(text[start..end].trim_matches('"'))
        };
        let read = || {
            Some(Params {
                created: field("created")?.parse().ok()?,
                expires: field("expires")?.parse().ok()?,
                nonce: URL_SAFE_NO_PAD
                    .decode(field("nonce")?)
                    .ok()?
                    .try_into()
                    .ok()?,
                role: match field("keyid")? {
                    "member" => Role::Member,
                    "admin" => Role::Admin,
                    _ => return None,
                },
            })
        };
        let params = read().ok_or(SignError::Malformed)?;
        if text != params.text(true) && text != params.text(false) {
            return Err(SignError::Malformed);
        }
        Ok(params)
    }

    fn base(&self, target: &Target<'_>) -> String {
        let mut components = vec![("@method", target.method), ("@target-uri", target.uri)];
        components.extend(target.digest.map(|d| ("content-digest", d)));
        signature_base(&components, &self.text(target.digest.is_some()))
    }
}

/// Returns the `Signature-Input` and `Signature` headers.
pub fn sign_request(key: &SigningKey, target: &Target<'_>, params: &Params) -> (String, String) {
    let signature = key.sign(params.base(target).as_bytes());
    (
        format!("ky={}", params.text(target.digest.is_some())),
        format!("ky=:{}:", STANDARD.encode(signature.to_bytes())),
    )
}

/// Checks the signature only. Time, nonce and the body are the caller's to check.
pub fn verify_request(
    public_key: &[u8; 32],
    target: &Target<'_>,
    input: &str,
    signature: &str,
) -> Result<Params, SignError> {
    let params = Params::parse(input)?;
    // The header has to announce the digest exactly when there is one to check.
    if input["ky=".len()..] != params.text(target.digest.is_some()) {
        return Err(SignError::Malformed);
    }
    let signature = signature
        .strip_prefix("ky=:")
        .and_then(|s| s.strip_suffix(':'))
        .and_then(|s| STANDARD.decode(s).ok())
        .and_then(|s| Signature::from_slice(&s).ok())
        .ok_or(SignError::Malformed)?;
    let key = VerifyingKey::from_bytes(public_key).map_err(|_| SignError::Mismatch)?;
    key.verify_strict(params.base(target).as_bytes(), &signature)
        .map_err(|_| SignError::Mismatch)?;
    Ok(params)
}

#[cfg(test)]
mod tests {
    use super::*;

    const URI: &str = "https://sync.example.org/v1/vaults/AAAABQ?wait=25";

    fn signed(digest: Option<&str>) -> ([u8; 32], String, String) {
        let key = SigningKey::from_bytes(&[3; 32]);
        let target = Target {
            method: "POST",
            uri: URI,
            digest,
        };
        let params = Params {
            created: 1_800_000_000,
            expires: 1_800_000_060,
            nonce: [9; 16],
            role: Role::Member,
        };
        let (input, signature) = sign_request(&key, &target, &params);
        (key.verifying_key().to_bytes(), input, signature)
    }

    /// The example of RFC 9421, appendix B.2.6.
    #[test]
    fn the_example_in_the_rfc() {
        let seed = URL_SAFE_NO_PAD
            .decode("n4Ni-HpISpVObnQMW0wOhCKROaIKqKtW_2ZYb2p9KcU")
            .unwrap();
        let key = SigningKey::from_bytes(&seed.try_into().unwrap());
        let base = signature_base(
            &[
                ("date", "Tue, 20 Apr 2021 02:07:55 GMT"),
                ("@method", "POST"),
                ("@path", "/foo"),
                ("@authority", "example.com"),
                ("content-type", "application/json"),
                ("content-length", "18"),
            ],
            "(\"date\" \"@method\" \"@path\" \"@authority\" \"content-type\" \"content-length\")\
             ;created=1618884473;keyid=\"test-key-ed25519\"",
        );
        assert_eq!(
            STANDARD.encode(key.sign(base.as_bytes()).to_bytes()),
            "wqcAqbmYJ2ji2glfAMaRy4gruYYnx2nEFN2HN6jrnDnQCK1u02Gb04v9EDgwUPiu4A0w6vuQv5lIp5WPpBKRCw=="
        );
    }

    #[test]
    fn a_signature_covers_everything_it_names() {
        let digest = content_digest(b"body");
        let (key, input, signature) = signed(Some(&digest));
        let check = |method, uri, digest: Option<&str>, input: &str| {
            let target = Target {
                method,
                uri,
                digest,
            };
            verify_request(&key, &target, input, &signature).map(|p| p.role)
        };
        let d = Some(digest.as_str());
        assert_eq!(check("POST", URI, d, &input), Ok(Role::Member));
        let other = content_digest(b"other");
        let mismatch = Err(SignError::Mismatch);
        assert_eq!(check("PUT", URI, d, &input), mismatch);
        assert_eq!(check("POST", &URI[..40], d, &input), mismatch);
        assert_eq!(check("POST", URI, Some(&other), &input), mismatch);
        assert_eq!(check("POST", URI, None, &input), Err(SignError::Malformed));
        for (from, to) in [("member", "admin"), ("0060", "0061"), ("CQkJ", "CQkK")] {
            assert_eq!(
                check("POST", URI, d, &input.replacen(from, to, 1)),
                mismatch
            );
        }
    }

    #[test]
    fn only_one_spelling_is_accepted() {
        let (_, input, _) = signed(None);
        assert!(Params::parse(&input).is_ok());
        for (from, to) in [
            ("ky=", "sig="),
            (";created", "; created"),
            ("created=1", "created=01"),
            (";alg=\"ed25519\"", ""),
            ("tag=\"ky1\"", "tag=\"ky2\""),
            ("\"@method\" ", ""),
            ("\"member\"", "member"),
            ("\"member\"", "\"owner\""),
        ] {
            assert!(Params::parse(&input.replacen(from, to, 1)).is_err(), "{to}");
        }
        assert!(Params::parse(&format!("{input};x=1")).is_err());
        assert!(Params::parse("ky=").is_err());
    }
}
