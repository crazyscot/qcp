//! X509 certificate management helper
// (c) 2024 Ross Younger

use std::{borrow::Borrow, sync::Arc};

use anyhow::Result;
use quinn::rustls::sign::{CertifiedKey as RustlsCertifiedKey, SigningKey as RustlsSigningKey};
pub(crate) use rcgen::PKCS_ECDSA_P384_SHA384;
use rcgen::{
    CertificateParams, CertifiedKey as RcgenCertifiedKey, KeyPair as RcgenKeyPair, PublicKeyData,
};
use rustls::crypto::aws_lc_rs as provider;
use rustls_pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, SubjectPublicKeyInfoDer,
};
use x509_parser::x509::SubjectPublicKeyInfo;

use crate::{
    config::structure::Deniable,
    protocol::{
        DataTag as _, TaggedData,
        compat::Feature,
        control::{Compatibility, CredentialsType},
    },
};

/// Error handling for certificate-related operations
#[derive(thiserror::Error, Debug)]
#[allow(missing_docs)]
pub enum CertError {
    #[error("{0}")]
    PotentiallyWeakKey(String),
    #[error("invalid X509 certificate: {0}")]
    InvalidX509(String),
    #[error(transparent)]
    X509Error(#[from] x509_parser::error::X509Error),
    #[error(transparent)]
    Asn1ParseFail(#[from] x509_parser::asn1_rs::Err<x509_parser::error::X509Error>),
    #[error("unknown X509 certificate type {0}")]
    UnknownCertType(u64),
    #[error("unsupported key type")]
    UnsupportedKeyType,
    #[error("remote sent no certificate data (no bytes)")]
    CertificateNoBytes,
}

/// In-memory representation of TLS credentials
#[allow(missing_debug_implementations)]
pub struct Credentials {
    /// A keypair with self-signed X509 certificate
    pub keypair: RcgenCertifiedKey<RcgenKeyPair>,
    /// The hostname to which this applies (for convenience)
    pub hostname: String,
}

impl Credentials {
    /// The default signature algorithm to use for TLS credentials, currently [`PKCS_ECDSA_P384_SHA384`](rcgen::PKCS_ECDSA_P384_SHA384)
    pub const DEFAULT_ALGORITHM: &'static rcgen::SignatureAlgorithm = &PKCS_ECDSA_P384_SHA384;

    /// Generates a new set of TLS credentials using the default signature algorithm ([`DEFAULT_ALGORITHM`](Credentials::DEFAULT_ALGORITHM))
    pub fn generate() -> Result<Self> {
        Self::generate_with(Self::DEFAULT_ALGORITHM)
    }
    /// Generates a new set of TLS credentials using the specified signature algorithm.
    pub fn generate_with(algorithm: &'static rcgen::SignatureAlgorithm) -> Result<Self> {
        let hostname = gethostname::gethostname()
            .into_string()
            .unwrap_or("unknown.host.invalid".to_string());
        tracing::trace!("Creating certificate for hostname {hostname}");
        let signing_key = RcgenKeyPair::generate_for(algorithm)?;
        let cert = CertificateParams::new([hostname.clone()])?.self_signed(&signing_key)?;
        let keypair = RcgenCertifiedKey { cert, signing_key };
        tracing::debug!(
            "Generated ephemeral local signing key with algorithm {:?}",
            keypair.signing_key.algorithm()
        );
        Ok(Self { keypair, hostname })
    }
    /// Extracts the certificate in DER format
    #[must_use]
    pub fn certificate(&self) -> &CertificateDer<'static> {
        self.keypair.cert.der()
    }

    /// Extracts the private key in DER format
    #[must_use]
    pub fn private_key_der(&self) -> PrivateKeyDer<'static> {
        rustls_pki_types::PrivateKeyDer::Pkcs8(self.keypair.signing_key.serialize_der().into())
    }

    /// Returns the raw public key as a `CertifiedKey` in RFC7250 format
    /// (i.e., with the SPKI inside a `CertificateDer`),
    /// suitable for use with `AlwaysResolvesClientRawPublicKeys` etc.
    pub fn as_raw_public_key(&self) -> Result<RustlsCertifiedKey> {
        let spki = self.keypair.signing_key.subject_public_key_info();
        let public_key_cert = CertificateDer::from(spki);
        let kp_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
            self.keypair.signing_key.serialized_der(),
        ));
        let signing_key: Arc<dyn RustlsSigningKey> = provider::sign::any_supported_type(&kp_der)?;

        Ok(RustlsCertifiedKey::new(vec![public_key_cert], signing_key))
    }

    /// Determines the credentials type to use for the control channel,
    /// based on the chosen compatibility mode.
    /// * If the compatibility mode supports it, uses RFC7250 raw public keys.
    /// * Otherwise, uses the self-signed X509 certificate.
    #[must_use]
    pub fn type_tag_for(
        compat: Compatibility,
        configured_type: Option<CredentialsType>,
    ) -> CredentialsType {
        match configured_type {
            // in a config struct, 'invalid' means unset i.e. default to automatic
            None | Some(CredentialsType::Any) => (),
            Some(other) => return other,
        }
        if compat.supports(Feature::CMSG_SMSG_2) {
            tracing::trace!("selected creds type: Rfc7250");
            CredentialsType::RawPublicKey
        } else {
            tracing::trace!("selected creds type: X509");
            CredentialsType::X509
        }
    }

    /// Converts to a TaggedData suitable for sending over the control channel
    /// * If the compatibility mode supports it, uses RFC7250 raw public keys.
    /// * Otherwise, uses the self-signed X509 certificate.
    pub fn to_tagged_data(
        &self,
        compat: Compatibility,
        configured_type: Option<CredentialsType>,
    ) -> Result<TaggedData<CredentialsType>> {
        let tag = Self::type_tag_for(compat, configured_type);
        let res = match tag {
            CredentialsType::Any => unreachable!(),
            CredentialsType::X509 => {
                // Compat level 1 supports this
                tag.with_bytes(self.certificate())
            }
            CredentialsType::RawPublicKey => {
                // Compat level 3 needed to support this
                anyhow::ensure!(
                    compat.supports(Feature::CMSG_SMSG_2),
                    "RawPublicKey credentials configured, but not supported by remote",
                );
                let key = self.as_raw_public_key()?;
                let borrowed: &rustls::sign::CertifiedKey = key.borrow();
                tag.with_bytes(&borrowed.cert[0])
            }
        };
        Ok(res)
    }
}

/// Representation of key types used in certificates
#[derive(Debug, Clone, Copy)]
pub enum KeyType {
    /// Elliptic Curve key with the given key size in bits.
    EC(usize),
    // post-quantum to follow
}

impl TryFrom<&SubjectPublicKeyInfo<'_>> for KeyType {
    type Error = CertError;

    fn try_from(spki: &SubjectPublicKeyInfo<'_>) -> Result<Self, Self::Error> {
        match spki.parsed()? {
            // qcp has never supported RSA, DSA or GOST keys
            x509_parser::public_key::PublicKey::EC(ecpoint) => Ok(KeyType::EC(ecpoint.key_size())),
            _ => Err(CertError::UnsupportedKeyType),
        }
    }
}

impl<'a> TryFrom<SubjectPublicKeyInfoDer<'a>> for KeyType {
    type Error = CertError;

    fn try_from(der: SubjectPublicKeyInfoDer<'a>) -> Result<Self, Self::Error> {
        use x509_parser::prelude::*;
        let (trailing, spki) = SubjectPublicKeyInfo::from_der(&der)?;
        if !trailing.is_empty() {
            return Err(CertError::InvalidX509("trailing data after SPKI".into()));
        }
        Self::try_from(&spki)
    }
}

impl TryFrom<&TaggedData<CredentialsType>> for KeyType {
    type Error = CertError;

    fn try_from(value: &TaggedData<CredentialsType>) -> Result<Self, Self::Error> {
        let cert_data = value
            .data
            .as_slice_bytes()
            .ok_or(CertError::CertificateNoBytes)?;

        match value.tag() {
            Some(CredentialsType::X509) => {
                // data is a CertificateDer, from Creds.certificate()
                let cert = CertificateDer::from(cert_data);
                let (remainder, parsed) = x509_parser::parse_x509_certificate(cert.as_ref())?;

                if !remainder.is_empty() {
                    return Err(CertError::InvalidX509(
                        "trailing data after X.509 certificate".into(),
                    ));
                }
                Ok(KeyType::try_from(parsed.public_key())?)
            }
            Some(CredentialsType::RawPublicKey) => {
                // data is a CertifiedKey
                let spki = SubjectPublicKeyInfoDer::from(cert_data);
                Ok(KeyType::try_from(spki)?)
            }
            None | Some(CredentialsType::Any) => Err(CertError::UnknownCertType(value.tag_raw())),
        }
    }
}

impl KeyType {
    fn security_check_remote(self, potentially_weak_crypto: Deniable) -> Result<(), CertError> {
        match self {
            KeyType::EC(size) if size / 3 < 128 => match potentially_weak_crypto {
                Deniable::Allow => {}
                Deniable::Warn => {
                    tracing::warn!(
                        "Remote TLS key is potentially weak (ECDSA, {size} bits). This will become an error in future. The remote should be upgraded."
                    );
                }
                Deniable::Deny => {
                    return Err(CertError::PotentiallyWeakKey(format!(
                        "Remote TLS key is potentially weak (ECDSA, {size} bits); denying by explicit configuration. The remote should be upgraded."
                    )));
                }
            },
            KeyType::EC(_) => {
                tracing::debug!("Remote key type is {self:?}");
            }
        }
        Ok(())
    }

    pub(crate) fn security_check_for_remote(
        peer_cert: &TaggedData<CredentialsType>,
        potentially_weak_crypto: Deniable,
    ) -> Result<(), CertError> {
        let typ = KeyType::try_from(peer_cert)?;
        typ.security_check_remote(potentially_weak_crypto)
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use pretty_assertions::assert_eq;

    use crate::{
        config::structure::Deniable,
        protocol::{
            DataTag, Variant,
            control::{Compatibility, CredentialsType},
        },
        util::{Credentials, KeyType},
    };
    #[test]
    fn generate_works() {
        let _ = super::Credentials::generate().unwrap();
    }

    #[test]
    fn type_tag_cases() {
        assert_eq!(
            Credentials::type_tag_for(Compatibility::Level(3), Some(CredentialsType::RawPublicKey)),
            CredentialsType::RawPublicKey
        );
        assert_eq!(
            Credentials::type_tag_for(Compatibility::Level(3), Some(CredentialsType::X509)),
            CredentialsType::X509
        );

        let c = Credentials::generate().unwrap();
        let e = c
            .to_tagged_data(Compatibility::Level(1), Some(CredentialsType::RawPublicKey))
            .unwrap_err();
        assert_eq!(
            e.to_string(),
            "RawPublicKey credentials configured, but not supported by remote"
        );
    }

    #[test]
    fn test_security_check_p256_weak() {
        let creds = Credentials::generate_with(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let tagged = creds.to_tagged_data(Compatibility::Level(5), None).unwrap();
        let result = KeyType::security_check_for_remote(&tagged, Deniable::Deny);
        assert!(result.is_err());
        let result = KeyType::security_check_for_remote(&tagged, Deniable::Allow);
        assert!(result.is_ok());
        let result = KeyType::security_check_for_remote(&tagged, Deniable::Warn);
        assert!(result.is_ok());
    }
    #[test]
    fn test_security_check_p384_strong_for_now() {
        let creds = Credentials::generate_with(&rcgen::PKCS_ECDSA_P384_SHA384).unwrap();
        let tagged = creds.to_tagged_data(Compatibility::Level(5), None).unwrap();
        let result = KeyType::security_check_for_remote(&tagged, Deniable::Deny);
        assert!(result.is_ok());
    }
    #[test]
    fn test_security_check_unsupported_algorithms() {
        for alg in [
            &rcgen::PKCS_RSA_SHA256,
            &rcgen::PKCS_RSA_SHA384,
            &rcgen::PKCS_RSA_SHA512,
            &rcgen::PKCS_ED25519,
        ] {
            let creds = Credentials::generate_with(alg).unwrap();
            let tagged = creds.to_tagged_data(Compatibility::Level(5), None).unwrap();
            let result = KeyType::security_check_for_remote(&tagged, Deniable::Deny);
            assert!(result.is_err(), "Algorithm {alg:?} should be unsupported");
        }
    }

    #[test]
    fn test_garbage_credentials() {
        let garbage_raw = CredentialsType::RawPublicKey.with_bytes(vec![0, 1, 2, 3]);
        let result = KeyType::security_check_for_remote(&garbage_raw, Deniable::Deny);
        assert!(result.is_err());

        let garbage_x509 = CredentialsType::X509.with_bytes(vec![0, 1, 2, 3]);
        let result = KeyType::security_check_for_remote(&garbage_x509, Deniable::Deny);
        assert!(result.is_err());

        let creds = Credentials::generate_with(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let mut x509 = creds.certificate().to_vec();
        // Add some trailing garbage
        x509.extend_from_slice(&[0, 1, 2, 3]);
        let trailing_x509 = CredentialsType::X509.with_bytes(x509);
        let result = KeyType::security_check_for_remote(&trailing_x509, Deniable::Deny);
        assert!(result.is_err());

        let any_cert = CredentialsType::Any.with_bytes(vec![]);
        let result = KeyType::security_check_for_remote(&any_cert, Deniable::Deny);
        assert!(result.is_err());

        let any_cert = CredentialsType::Any.with_variant(Variant::Empty);
        let result = KeyType::security_check_for_remote(&any_cert, Deniable::Deny);
        assert!(result.is_err());
    }
}
