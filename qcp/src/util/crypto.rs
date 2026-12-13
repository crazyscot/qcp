//! Cryptographic utility functions and types used throughout the project

use crate::protocol::TaggedData;
use crate::protocol::control::CredentialsType;
use crate::util::cert::CertError;
use crate::{Configuration, config::structure::Deniable};
use asn1_rs::Oid;
use derive_more::Debug;
use rcgen::SignatureAlgorithm;
use rustls::NamedGroup;
use rustls_pki_types::{CertificateDer, SubjectPublicKeyInfoDer};
use tracing::{debug, warn};
use x509_parser::x509::SubjectPublicKeyInfo;

/// Trait for coherent declarations of cryptographic properties, such as potential weakness and post-quantum security.
pub trait CryptoEvaluation {
    /// Whether the cryptographic primitive is considered potentially weak from a classical (non-quantum) cryptanalysis point of view.
    #[must_use]
    fn potentially_weak(&self) -> bool;

    /// Whether the cryptographic primitive is believed to be secure against a quantum computer.
    #[must_use]
    fn post_quantum_secure(&self) -> bool;
}

/// Nomenclature for key types used in certificates
#[derive(Debug, Clone, Copy, derive_more::Display)]
pub enum KeyType {
    /// Elliptic Curve key with the given key size in bits.
    #[display("ECDSA-{}", _0)]
    ECDSA(EcCurve),
    /// ML-DSA key with the given lattice parameters (e.g. 44, 65, 87)
    #[display("ML-DSA-{}", _0)]
    MLDSA(MldsaParams),
}

impl CryptoEvaluation for KeyType {
    fn potentially_weak(&self) -> bool {
        match self {
            KeyType::ECDSA(curve) => curve.potentially_weak(),
            KeyType::MLDSA(mldsa) => mldsa.potentially_weak(),
        }
    }

    fn post_quantum_secure(&self) -> bool {
        match self {
            KeyType::ECDSA(curve) => curve.post_quantum_secure(),
            KeyType::MLDSA(mldsa) => mldsa.post_quantum_secure(),
        }
    }
}

/// Identification of elliptic curves
#[allow(missing_docs)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, derive_more::Display)]
pub enum EcCurve {
    P256,
    P384,
    P521,
    Secp256k1,
    Unknown,
}

impl CryptoEvaluation for EcCurve {
    fn potentially_weak(&self) -> bool {
        match self {
            EcCurve::P256 | EcCurve::Secp256k1 | EcCurve::Unknown => true,
            EcCurve::P384 | EcCurve::P521 => false,
        }
    }

    fn post_quantum_secure(&self) -> bool {
        false
    }
}

impl TryFrom<&SignatureAlgorithm> for KeyType {
    type Error = CertError;

    fn try_from(value: &SignatureAlgorithm) -> Result<Self, Self::Error> {
        // This is an interim workaround as rcgen's Debug doesn't yet cover all algorithms.
        match value {
            s if *s == rcgen::PKCS_ML_DSA_44 => Ok(KeyType::MLDSA(MldsaParams::P44)),
            s if *s == rcgen::PKCS_ML_DSA_65 => Ok(KeyType::MLDSA(MldsaParams::P65)),
            s if *s == rcgen::PKCS_ML_DSA_87 => Ok(KeyType::MLDSA(MldsaParams::P87)),
            s if *s == rcgen::PKCS_ECDSA_P256_SHA256 => Ok(KeyType::ECDSA(EcCurve::P256)),
            s if *s == rcgen::PKCS_ECDSA_P384_SHA384 => Ok(KeyType::ECDSA(EcCurve::P384)),
            s if *s == rcgen::PKCS_ECDSA_P521_SHA512 => Ok(KeyType::ECDSA(EcCurve::P521)),
            _ => Err(CertError::UnsupportedKeyType),
        }
    }
}

/// Identification of ML-DSA lattice parameters
#[allow(missing_docs)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, derive_more::Display)]
pub enum MldsaParams {
    #[display("44")]
    P44,
    #[display("65")]
    P65,
    #[display("87")]
    P87,
}

impl CryptoEvaluation for MldsaParams {
    fn potentially_weak(&self) -> bool {
        false
    }

    fn post_quantum_secure(&self) -> bool {
        true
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
                    (binding, 1312) if *binding == OID_ML_DSA_44 => {
                        Ok(KeyType::MLDSA(MldsaParams::P44))
                    }
                    (binding, 1952) if *binding == OID_ML_DSA_65 => {
                        Ok(KeyType::MLDSA(MldsaParams::P65))
                    }
                    (binding, 2592) if *binding == OID_ML_DSA_87 => {
                        Ok(KeyType::MLDSA(MldsaParams::P87))
                    }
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

#[derive(Copy, Clone, Debug, PartialEq)]
/// Newtype wrapping a key exchange group descriptor
pub struct KXGroup(NamedGroup);
impl std::fmt::Display for KXGroup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0.as_str().unwrap_or("unknown group"))
    }
}

impl From<NamedGroup> for KXGroup {
    fn from(group: NamedGroup) -> Self {
        KXGroup(group)
    }
}
impl CryptoEvaluation for KXGroup {
    fn potentially_weak(&self) -> bool {
        matches!(self.0, NamedGroup::secp256r1 | NamedGroup::X25519)
    }
    fn post_quantum_secure(&self) -> bool {
        self.0.post_quantum_secure()
    }
}

#[derive(thiserror::Error, Debug)]
pub(crate) enum SecurityError {
    #[error("TLS negotiated potentially weak key exchange group {0}")]
    WeakKx(KXGroup),
    #[error("Failed to obtain TLS handshake data")]
    HandshakeDataUnavailable,
}

pub(crate) trait SecurityExt {
    fn security_check(&self, config: &Configuration, remote_is: &str) -> Result<(), SecurityError>;
}

impl SecurityExt for quinn::Connection {
    fn security_check(&self, config: &Configuration, remote_is: &str) -> Result<(), SecurityError> {
        if let Some(hsd) = self.handshake_data()
            && let Some(hsd) = hsd.downcast_ref::<quinn::crypto::rustls::HandshakeData>()
        {
            // TODO: This is going to change in the next release of quinn-proto. HandshakeData will also contain a key_exchange_group and a cipher_suite.
            // Output (and check) both of them.
            let kx = KXGroup::from(hsd.negotiated_key_exchange_group);
            debug!("TLS negotiation result: key exchange group {kx}");

            if kx.potentially_weak() {
                match config.potentially_weak_crypto {
                    Deniable::Allow => {}
                    Deniable::Warn => {
                        warn!("{}", SecurityError::WeakKx(kx));
                    }
                    Deniable::Deny => {
                        return Err(SecurityError::WeakKx(kx));
                    }
                }
            }
        } else {
            return Err(SecurityError::HandshakeDataUnavailable);
        }

        Ok(())
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {

    use super::CryptoEvaluation as _;
    use crate::util::crypto::{EcCurve, KeyType, MldsaParams};

    #[test]
    fn test_weak_key_types() {
        assert!(KeyType::ECDSA(EcCurve::P256).potentially_weak());
        assert!(KeyType::ECDSA(EcCurve::Secp256k1).potentially_weak());
        assert!(!KeyType::ECDSA(EcCurve::P384).potentially_weak());
        assert!(!KeyType::ECDSA(EcCurve::P521).potentially_weak());
        assert!(!KeyType::MLDSA(MldsaParams::P44).potentially_weak());
        assert!(!KeyType::MLDSA(MldsaParams::P65).potentially_weak());
        assert!(!KeyType::MLDSA(MldsaParams::P87).potentially_weak());
    }
}
