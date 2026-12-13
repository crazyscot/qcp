//! X509 certificate management helper
// (c) 2024 Ross Younger

use std::{borrow::Borrow, sync::Arc};

use asn1_rs::Oid;
use quinn::rustls::sign::{CertifiedKey as RustlsCertifiedKey, SigningKey as RustlsSigningKey};
use rcgen::{
    CertificateParams, CertifiedKey as RcgenCertifiedKey, KeyPair as RcgenKeyPair, PublicKeyData,
    SignatureAlgorithm,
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
    #[error(transparent)]
    Rcgen(#[from] rcgen::Error),
    #[error(transparent)]
    Rustls(#[from] rustls::Error),
    #[error("RawPublicKey credentials configured, but not supported by remote")]
    RawPublicKeyNotSupported,
    #[error("logic error: attempted to use keypair before it was generated")]
    KeypairNotGenerated,
    #[error("logic error: attempted to generate keypair when one already exists")]
    KeypairAlreadyGenerated,
}

/// Helper macro that panics in test mode and returns the provided error otherwise
macro_rules! escalatable {
    ($err:expr) => {
        if cfg!(test) {
            panic!("ESCALATED ERROR: {}", stringify!($err));
        } else {
            $err
        }
    };
}

/// In-memory representation of TLS credentials
#[allow(missing_debug_implementations)]
pub struct Credentials {
    /// A keypair with self-signed X509 certificate
    pub keypair: Option<RcgenCertifiedKey<RcgenKeyPair>>,
    /// The hostname to which this applies (for convenience)
    pub hostname: String,
}

impl Default for Credentials {
    fn default() -> Self {
        Self::new()
    }
}

impl Credentials {
    /// The default signature algorithm to use for TLS credentials, currently [`PKCS_ML_DSA_65`](rcgen::PKCS_ML_DSA_65)
    pub const DEFAULT_ALGORITHM: &'static rcgen::SignatureAlgorithm = &rcgen::PKCS_ML_DSA_65;

    /// The fallback signature algorithm to use for TLS credentials when the remote does not support the default. Currently [`PKCS_ECDSA_P384_SHA384`](rcgen::PKCS_ECDSA_P384_SHA384).
    /// (Earlier versions of qcp supported P384, but not P521.)
    pub const FALLBACK_PRE_QUANTUM: &'static rcgen::SignatureAlgorithm =
        &rcgen::PKCS_ECDSA_P384_SHA384;

    /// Creates a new credential holder. The keypair is not generated; that happens later (see [Credentials::generate_for]).
    pub fn new() -> Self {
        let hostname = gethostname::gethostname()
            .into_string()
            .unwrap_or("unknown.host.invalid".to_string());
        tracing::trace!("Credentials hostname is {hostname}");
        Self {
            keypair: None,
            hostname,
        }
    }

    /// Generates a new set of TLS credentials using the default signature algorithm.
    /// This is intended for use in tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new_populated() -> Self {
        Self::try_from(Self::DEFAULT_ALGORITHM).unwrap()
    }

    /// Generates a new set of TLS credentials using the specified signature algorithm.
    fn generate_keypair(
        &mut self,
        algorithm: &'static rcgen::SignatureAlgorithm,
    ) -> Result<(), CertError> {
        if self.keypair.is_some() {
            return Err(escalatable!(CertError::KeypairAlreadyGenerated));
        }
        let signing_key = RcgenKeyPair::generate_for(algorithm)?;
        let cert = CertificateParams::new([self.hostname.clone()])?.self_signed(&signing_key)?;
        let keypair = RcgenCertifiedKey { cert, signing_key };
        tracing::debug!(
            "Generated local {} ephemeral signing key",
            KeyType::try_from(keypair.signing_key.algorithm())?,
        );
        self.keypair = Some(keypair);
        Ok(())
    }

    /// Generates a new set of TLS credentials based on the provided remote compatibility level.
    pub fn generate_for(&mut self, compat: Compatibility) -> Result<(), CertError> {
        if compat.supports(Feature::QUANTUM_RESISTANCE) {
            self.generate_keypair(Self::DEFAULT_ALGORITHM)?;
        } else {
            self.generate_keypair(Self::FALLBACK_PRE_QUANTUM)?;
        }
        Ok(())
    }

    /// Extracts the certificate in DER format. If the keypair has not been generated, returns an error.
    pub fn certificate(&self) -> Result<&CertificateDer<'static>, CertError> {
        self.keypair
            .as_ref()
            .map(|kp| kp.cert.der())
            .ok_or_else(|| escalatable!(CertError::KeypairNotGenerated))
    }

    /// Extracts the private key in DER format. If the keypair has not been generated, returns an error.
    pub fn private_key_der(&self) -> Result<PrivateKeyDer<'static>, CertError> {
        self.keypair
            .as_ref()
            .map(|kp| rustls_pki_types::PrivateKeyDer::Pkcs8(kp.signing_key.serialize_der().into()))
            .ok_or_else(|| escalatable!(CertError::KeypairNotGenerated))
    }

    /// Returns the raw public key as a `CertifiedKey` in RFC7250 format
    /// (i.e., with the SPKI inside a `CertificateDer`),
    /// suitable for use with `AlwaysResolvesClientRawPublicKeys` etc.
    pub fn as_raw_public_key(&self) -> Result<RustlsCertifiedKey, CertError> {
        let keypair = self
            .keypair
            .as_ref()
            .ok_or_else(|| escalatable!(CertError::KeypairNotGenerated))?;
        let spki = keypair.signing_key.subject_public_key_info();
        let public_key_cert = CertificateDer::from(spki);
        let kp_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
            keypair.signing_key.serialized_der(),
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
    ) -> Result<TaggedData<CredentialsType>, CertError> {
        let tag = Self::type_tag_for(compat, configured_type);
        let res = match tag {
            CredentialsType::Any => unreachable!(),
            CredentialsType::X509 => {
                // Compat level 1 supports this
                tag.with_bytes(self.certificate()?)
            }
            CredentialsType::RawPublicKey => {
                // Compat level 3 needed to support this
                if !compat.supports(Feature::CMSG_SMSG_2) {
                    return Err(CertError::RawPublicKeyNotSupported);
                }
                let key = self.as_raw_public_key()?;
                let borrowed: &rustls::sign::CertifiedKey = key.borrow();
                tag.with_bytes(&borrowed.cert[0])
            }
        };
        Ok(res)
    }
}

#[cfg(test)]
impl TryFrom<&'static rcgen::SignatureAlgorithm> for Credentials {
    type Error = CertError;

    fn try_from(value: &'static rcgen::SignatureAlgorithm) -> Result<Self, Self::Error> {
        let mut c = Self::new();
        c.generate_keypair(value)?;
        Ok(c)
    }
}
/// Representation of key types used in certificates
#[derive(Debug, Clone, Copy, derive_more::Display)]
pub enum KeyType {
    /// Elliptic Curve key with the given key size in bits.
    #[display("ECDSA-{}", _0)]
    ECDSA(EcCurve),
    /// ML-DSA key with the given lattice parameters (e.g. 44, 65, 87)
    #[display("ML-DSA-{}", _0)]
    MLDSA(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, derive_more::Display)]
pub enum EcCurve {
    P256,
    P384,
    P521,
    Secp256k1,
    Unknown,
}

impl TryFrom<&SignatureAlgorithm> for KeyType {
    type Error = CertError;

    fn try_from(value: &SignatureAlgorithm) -> Result<Self, Self::Error> {
        // This is an interim workaround as rcgen's Debug doesn't yet cover all algorithms.
        match value {
            s if *s == rcgen::PKCS_ML_DSA_44 => Ok(KeyType::MLDSA(44)),
            s if *s == rcgen::PKCS_ML_DSA_65 => Ok(KeyType::MLDSA(65)),
            s if *s == rcgen::PKCS_ML_DSA_87 => Ok(KeyType::MLDSA(87)),
            s if *s == rcgen::PKCS_ECDSA_P256_SHA256 => Ok(KeyType::ECDSA(EcCurve::P256)),
            s if *s == rcgen::PKCS_ECDSA_P384_SHA384 => Ok(KeyType::ECDSA(EcCurve::P384)),
            s if *s == rcgen::PKCS_ECDSA_P521_SHA512 => Ok(KeyType::ECDSA(EcCurve::P521)),
            _ => Err(CertError::UnsupportedKeyType),
        }
    }
}

// NIST ML-DSA OIDs (RFC 9881). x509_parser doesn't currently recognize these OIDs, so we do it ourselves.
// TODO: Remove once x509_parser recognizes these OIDs.
const OID_ML_DSA_44: Oid<'static> = asn1_rs::oid!(2.16.840.1.101.3.4.3.17);
const OID_ML_DSA_65: Oid<'static> = asn1_rs::oid!(2.16.840.1.101.3.4.3.18);
const OID_ML_DSA_87: Oid<'static> = asn1_rs::oid!(2.16.840.1.101.3.4.3.19);
const OID_P256: Oid<'static> = asn1_rs::oid!(1.2.840.10045.3.1.7);
const OID_P384: Oid<'static> = asn1_rs::oid!(1.3.132.0.34);
const OID_P521: Oid<'static> = asn1_rs::oid!(1.3.132.0.35);
const OID_SECP256K1: Oid<'static> = asn1_rs::oid!(1.3.132.0.10);

impl TryFrom<&SubjectPublicKeyInfo<'_>> for KeyType {
    type Error = CertError;

    fn try_from(spki: &SubjectPublicKeyInfo<'_>) -> Result<Self, Self::Error> {
        match spki.parsed()? {
            // qcp has never supported RSA, DSA or GOST keys
            x509_parser::public_key::PublicKey::EC(_point) => {
                let params = spki
                    .algorithm
                    .parameters
                    .as_ref()
                    .ok_or_else(|| CertError::InvalidX509("missing EC parameters".into()))?;
                let oid = params
                    .as_oid()
                    .map_err(|e| CertError::InvalidX509(format!("invalid EC curve OID: {e}")))?;

                let curve = match oid {
                    binding if binding == OID_P256 => EcCurve::P256,
                    binding if binding == OID_P384 => EcCurve::P384,
                    binding if binding == OID_P521 => EcCurve::P521,
                    binding if binding == OID_SECP256K1 => EcCurve::Secp256k1,
                    _ => EcCurve::Unknown,
                };
                // N.B. This does not validate that the given point actually fits the declared curve.
                Ok(KeyType::ECDSA(curve))
            }
            x509_parser::public_key::PublicKey::Unknown(_) => {
                let pk_oid = &spki.algorithm.algorithm;
                let raw_pk: &[u8] = &spki.subject_public_key.data;
                let pk_len = raw_pk.len();
                match (pk_oid, pk_len) {
                    (binding, 1312) if *binding == OID_ML_DSA_44 => Ok(KeyType::MLDSA(44)),
                    (binding, 1952) if *binding == OID_ML_DSA_65 => Ok(KeyType::MLDSA(65)),
                    (binding, 2592) if *binding == OID_ML_DSA_87 => Ok(KeyType::MLDSA(87)),
                    _ => Err(CertError::UnsupportedKeyType),
                }
            }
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
    fn security_check_remote(
        self,
        remote: &str,
        potentially_weak_crypto: Deniable,
    ) -> Result<(), CertError> {
        match self {
            KeyType::ECDSA(EcCurve::P256 | EcCurve::Unknown | EcCurve::Secp256k1) => {
                match potentially_weak_crypto {
                    Deniable::Allow => {}
                    Deniable::Warn => {
                        tracing::warn!(
                            "{remote} TLS key is potentially weak ({self}). This will become an error in future. The remote should be upgraded."
                        );
                    }
                    Deniable::Deny => {
                        return Err(CertError::PotentiallyWeakKey(format!(
                            "{remote} TLS key is potentially weak ({self}); denying by explicit configuration. The remote should be upgraded."
                        )));
                    }
                }
            }
            KeyType::ECDSA(_) => {
                tracing::debug!("{remote} key type is {self}");
            }
            KeyType::MLDSA(_) => {
                tracing::debug!("{remote} key type is {self}");
            }
        }
        Ok(())
    }

    pub(crate) fn security_check_for_remote(
        peer_cert: &TaggedData<CredentialsType>,
        remote_is: &str,
        potentially_weak_crypto: Deniable,
    ) -> Result<(), CertError> {
        let typ = KeyType::try_from(peer_cert)?;
        typ.security_check_remote(remote_is, potentially_weak_crypto)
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
        let _ = super::Credentials::new_populated();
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

        let c = Credentials::new_populated();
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
        let creds = Credentials::try_from(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let tagged = creds.to_tagged_data(Compatibility::Level(5), None).unwrap();
        let result = KeyType::security_check_for_remote(&tagged, "test remote", Deniable::Deny);
        assert!(result.is_err());
        let result = KeyType::security_check_for_remote(&tagged, "test remote", Deniable::Allow);
        assert!(result.is_ok());
        let result = KeyType::security_check_for_remote(&tagged, "test remote", Deniable::Warn);
        assert!(result.is_ok());
    }
    #[test]
    fn test_security_check_p384_strong_for_now() {
        let creds = Credentials::try_from(&rcgen::PKCS_ECDSA_P384_SHA384).unwrap();
        let tagged = creds.to_tagged_data(Compatibility::Level(5), None).unwrap();
        let result = KeyType::security_check_for_remote(&tagged, "test remote", Deniable::Deny);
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
            let creds = Credentials::try_from(alg).unwrap();
            let tagged = creds.to_tagged_data(Compatibility::Level(5), None).unwrap();
            let result = KeyType::security_check_for_remote(&tagged, "test remote", Deniable::Deny);
            assert!(result.is_err(), "Algorithm {alg:?} should be unsupported");
        }
    }

    #[test]
    fn test_garbage_credentials() {
        let garbage_raw = CredentialsType::RawPublicKey.with_bytes(vec![0, 1, 2, 3]);
        let result =
            KeyType::security_check_for_remote(&garbage_raw, "test remote", Deniable::Deny);
        assert!(result.is_err());

        let garbage_x509 = CredentialsType::X509.with_bytes(vec![0, 1, 2, 3]);
        let result =
            KeyType::security_check_for_remote(&garbage_x509, "test remote", Deniable::Deny);
        assert!(result.is_err());

        let creds = Credentials::try_from(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let mut x509 = creds.certificate().unwrap().to_vec();
        // Add some trailing garbage
        x509.extend_from_slice(&[0, 1, 2, 3]);
        let trailing_x509 = CredentialsType::X509.with_bytes(x509);
        let result =
            KeyType::security_check_for_remote(&trailing_x509, "test remote", Deniable::Deny);
        assert!(result.is_err());

        let any_cert = CredentialsType::Any.with_bytes(vec![]);
        let result = KeyType::security_check_for_remote(&any_cert, "test remote", Deniable::Deny);
        assert!(result.is_err());

        let any_cert = CredentialsType::Any.with_variant(Variant::Empty);
        let result = KeyType::security_check_for_remote(&any_cert, "test remote", Deniable::Deny);
        assert!(result.is_err());
    }
}
