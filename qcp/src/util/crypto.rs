//! Cryptographic utility functions and types used throughout the project

use std::sync::{Arc, LazyLock};

use crate::protocol::TaggedData;
use crate::protocol::compat::Feature;
use crate::protocol::control::{Compatibility, CredentialsType};
use crate::util::cert::CertError;
use crate::{Configuration, config::structure::Deniable};
use asn1_rs::Oid;
use cfg_if::cfg_if;
use derive_more::Debug;
use provider::{
    /* from the rustls::crypto import */
    cipher_suite::{
        TLS13_AES_128_GCM_SHA256, TLS13_AES_256_GCM_SHA384, TLS13_CHACHA20_POLY1305_SHA256,
    },
};
use quinn::crypto::rustls::HandshakeData;
use rcgen::SignatureAlgorithm;
use rustls::NamedGroup;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{
    SupportedKxGroup, WebPkiSupportedAlgorithms, aws_lc_rs as provider,
    verify_tls13_signature_with_raw_key,
};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    CertificateError, DigitallySignedStruct, DistinguishedName, Error as RustlsError,
    PeerIncompatible, SignatureScheme, SupportedCipherSuite,
};
use rustls_pki_types::{CertificateDer, ServerName, SubjectPublicKeyInfoDer, UnixTime};
use tracing::{debug, warn};
use x509_parser::x509::SubjectPublicKeyInfo;

// ERROR HANDLING --------------------------------------------------------

#[derive(thiserror::Error, Debug)]
#[error(transparent)]
/// Representation of an error from the cryptography subsystem.
///
/// This error is opaque.
pub struct SecurityError(#[from] pub(crate) SecurityErrorInternal);

#[derive(thiserror::Error, Debug)]
pub(crate) enum SecurityErrorInternal {
    /// This error should not be seen; the control channel should trap weak key exchanges before they reach this point.
    /// This might indicate a logic error or Man-in-the-Middle attack.
    #[error("{1} TLS negotiated potentially weak key exchange group {0}")]
    WeakKx(KXGroup, &'static str),
    #[error("Failed to obtain TLS handshake data")]
    HandshakeDataUnavailable,
    #[error("{1} TLS signing key is potentially weak ({0}; denied by config)")]
    PotentiallyWeakKey(KeyType, &'static str),
    #[error(transparent)]
    CertError(#[from] CertError),
}

// LOCAL TRAITS --------------------------------------------------------

mod private {
    /// Sealing trait to prevent these traits from being implemented outside of this module
    pub trait Sealed {}
}

/// Provides an interface for evaluating cryptographic primitives.
///
/// The idea is to provide some consistent, coherent functions.
///
/// This is a sealed trait, to reduce the chances of it being accidentally messed up.
pub trait CryptoEvaluation: private::Sealed {
    /// Whether the cryptographic primitive is considered potentially weak from a classical (non-quantum) cryptanalysis point of view.
    #[must_use]
    fn potentially_weak(&self) -> bool;

    /// Whether the cryptographic primitive is believed to be secure against a quantum computer.
    #[must_use]
    fn post_quantum_secure(&self) -> bool;
}

/// Provides an interface for cryptography users to perform security checks against configured policy.
///
/// This is a sealed trait, to reduce the chances of it being accidentally messed up.
pub trait SecurityExt: private::Sealed {
    /// Checks security of the structure against the provided configuration.
    ///
    /// 'remote_is' should describe what this object is, for diagnostic output. e.g. "server" -> "server used weak key"
    fn security_check(
        &self,
        config: &Configuration,
        remote_is: &'static str,
    ) -> Result<(), SecurityError>;
}

// NOMENCLATURE --------------------------------------------------------

/// Identifies key types used in certificates
#[derive(Debug, Clone, Copy, derive_more::Display)]
pub enum KeyType {
    /// Elliptic Curve key with the given key size in bits.
    #[display("ECDSA-{}", _0)]
    ECDSA(EcCurve),
    /// ML-DSA key with the given lattice parameters (e.g. 44, 65, 87)
    #[display("ML-DSA-{}", _0)]
    MLDSA(MLDSAParams),
}

impl private::Sealed for KeyType {}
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

/// Identifies elliptic curves
#[allow(missing_docs)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, derive_more::Display)]
pub enum EcCurve {
    P256,
    P384,
    P521,
    Secp256k1,
    Unknown,
}

impl private::Sealed for EcCurve {}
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
            s if *s == rcgen::PKCS_ML_DSA_44 => Ok(KeyType::MLDSA(MLDSAParams::P44)),
            s if *s == rcgen::PKCS_ML_DSA_65 => Ok(KeyType::MLDSA(MLDSAParams::P65)),
            s if *s == rcgen::PKCS_ML_DSA_87 => Ok(KeyType::MLDSA(MLDSAParams::P87)),
            s if *s == rcgen::PKCS_ECDSA_P256_SHA256 => Ok(KeyType::ECDSA(EcCurve::P256)),
            s if *s == rcgen::PKCS_ECDSA_P384_SHA384 => Ok(KeyType::ECDSA(EcCurve::P384)),
            s if *s == rcgen::PKCS_ECDSA_P521_SHA512 => Ok(KeyType::ECDSA(EcCurve::P521)),
            _ => Err(CertError::UnsupportedKeyType),
        }
    }
}

impl TryFrom<&SignatureScheme> for KeyType {
    type Error = CertError;
    fn try_from(value: &SignatureScheme) -> Result<Self, Self::Error> {
        match value {
            SignatureScheme::ML_DSA_44 => Ok(KeyType::MLDSA(MLDSAParams::P44)),
            SignatureScheme::ML_DSA_65 => Ok(KeyType::MLDSA(MLDSAParams::P65)),
            SignatureScheme::ML_DSA_87 => Ok(KeyType::MLDSA(MLDSAParams::P87)),
            SignatureScheme::ECDSA_NISTP256_SHA256 => Ok(KeyType::ECDSA(EcCurve::P256)),
            SignatureScheme::ECDSA_NISTP384_SHA384 => Ok(KeyType::ECDSA(EcCurve::P384)),
            SignatureScheme::ECDSA_NISTP521_SHA512 => Ok(KeyType::ECDSA(EcCurve::P521)),
            _ => Err(CertError::UnsupportedKeyType),
        }
    }
}

/// Identifies ML-DSA lattice parameters
#[allow(missing_docs)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, derive_more::Display)]
pub enum MLDSAParams {
    #[display("44")]
    P44,
    #[display("65")]
    P65,
    #[display("87")]
    P87,
}

impl private::Sealed for MLDSAParams {}
impl CryptoEvaluation for MLDSAParams {
    fn potentially_weak(&self) -> bool {
        false
    }

    fn post_quantum_secure(&self) -> bool {
        true
    }
}

#[derive(Copy, Clone, Debug, PartialEq)]
/// Identifies a key exchange group descriptor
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
impl private::Sealed for KXGroup {}
impl CryptoEvaluation for KXGroup {
    fn potentially_weak(&self) -> bool {
        matches!(self.0, NamedGroup::secp256r1 | NamedGroup::X25519)
    }
    fn post_quantum_secure(&self) -> bool {
        // TEMPORARY: work around bug in rustls 0.23.49
        if matches!(self.0, NamedGroup::secp384r1MLKEM1024) {
            return true;
        }
        self.0.post_quantum_secure()
    }
}

// CONVERSIONS FOR KeyType ---------------------------------------------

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
                        Ok(KeyType::MLDSA(MLDSAParams::P44))
                    }
                    (binding, 1952) if *binding == OID_ML_DSA_65 => {
                        Ok(KeyType::MLDSA(MLDSAParams::P65))
                    }
                    (binding, 2592) if *binding == OID_ML_DSA_87 => {
                        Ok(KeyType::MLDSA(MLDSAParams::P87))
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
    pub(crate) fn security_check_for_remote(
        peer_cert: &TaggedData<CredentialsType>,
        remote_is: &'static str,
        config: &Configuration,
    ) -> Result<(), SecurityError> {
        let typ = KeyType::try_from(peer_cert).map_err(SecurityErrorInternal::from)?;
        typ.security_check(config, remote_is)
    }
}

impl SecurityExt for KeyType {
    fn security_check(
        &self,
        config: &Configuration,
        remote_is: &'static str,
    ) -> Result<(), SecurityError> {
        if self.potentially_weak() {
            let non_qr = if self.post_quantum_secure() {
                ""
            } else {
                ", not quantum resistant"
            };
            match config.potentially_weak_crypto {
                Deniable::Allow => {}
                Deniable::Warn => {
                    // If you've seen this message and searched the source code for it, the only proper fix is to upgrade the qcp version at both ends.
                    // QCP uses ephemeral keys, though you may also need to upgrade your ssh software and configuration.
                    // You can turn off the warning by configuring `potentially_weak_crypto` to `allow`.
                    tracing::warn!(
                        "{remote_is} TLS key is potentially weak ({self}{non_qr}). This will become an error in future. The {remote_is} should be upgraded."
                    );
                }
                Deniable::Deny => {
                    Err(SecurityErrorInternal::PotentiallyWeakKey(*self, remote_is))?;
                }
            }
        }
        Ok(())
    }
}

// IMPLEMENTATIONS ON FOREIGN TYPES ------------------------------------

impl private::Sealed for quinn::Connection {}
impl SecurityExt for quinn::Connection {
    fn security_check(
        &self,
        config: &Configuration,
        remote_is: &'static str,
    ) -> Result<(), SecurityError> {
        if let Some(hsd) = self.handshake_data()
            && let Some(hsd) = hsd.downcast_ref::<HandshakeData>()
        {
            // TODO: This is going to change in the next release of quinn-proto. HandshakeData will also contain a key_exchange_group and a cipher_suite.
            // Output (and check) both of them.
            let kx = KXGroup::from(hsd.negotiated_key_exchange_group);
            debug!("TLS negotiation result: key exchange group {kx}");

            if kx.potentially_weak() {
                match config.potentially_weak_crypto {
                    Deniable::Allow => {}
                    Deniable::Warn => {
                        warn!("{}", SecurityErrorInternal::WeakKx(kx, remote_is));
                    }
                    Deniable::Deny => {
                        Err(SecurityErrorInternal::WeakKx(kx, remote_is))?;
                    }
                }
            }
        } else {
            Err(SecurityErrorInternal::HandshakeDataUnavailable)?;
        }

        Ok(())
    }
}

#[cfg(test)]
impl private::Sealed for crate::server::MockConnection {}
#[cfg(test)]
impl SecurityExt for crate::server::MockConnection {
    fn security_check(
        &self,
        _config: &Configuration,
        _remote_is: &str,
    ) -> Result<(), SecurityError> {
        Ok(())
    }
}

// CERTIFICATE VERIFICATION ------------------------------------------

/// Helper function to obtain the default cryptographic provider, taking into account FIPS mode if enabled.
///
/// (`aws_ls_rs::default_fips_provider()` is not accessible if you get the feature gate wrong)
fn default_crypto_provider() -> rustls::crypto::CryptoProvider {
    cfg_if::cfg_if! {
        if #[cfg(fips)] {
            rustls::crypto::default_fips_provider()
        } else {
            provider::default_provider()
        }
    }
}

/// Belt and braces: we already check that the client's key matches the credentials
/// we received over the control channel. This adds a further check that the algorithm
/// is one that we consider reasonable.
fn build_supported_algorithms(allowed_schemes: &[SignatureScheme]) -> WebPkiSupportedAlgorithms {
    let defaults = default_crypto_provider().signature_verification_algorithms;

    let mapping: Vec<_> = defaults
        .mapping
        .iter()
        .filter(|(scheme, _)| allowed_schemes.contains(scheme))
        .map(|(scheme, algorithms)| {
            // qcp uses TLS 1.3, where only the first algorithm for a
            // scheme is attempted.
            (*scheme, &algorithms[..1])
        })
        .collect();

    let all: Vec<_> = defaults
        .all
        .iter()
        .copied()
        .filter(|algorithm| {
            mapping.iter().any(|(_, algorithms)| {
                algorithms
                    .iter()
                    .any(|candidate| std::ptr::addr_eq(*algorithm, *candidate))
            })
        })
        .collect();

    // We're leaking vectors here intentionally because WebPkiSupportedAlgorithms expects static slices.
    // We only do it twice at most, so the leak is acceptable.
    WebPkiSupportedAlgorithms {
        all: Box::leak(all.into_boxed_slice()),
        mapping: Box::leak(mapping.into_boxed_slice()),
    }
}

static PRE_QUANTUM_ALGORITHMS: LazyLock<WebPkiSupportedAlgorithms> = LazyLock::new(|| {
    build_supported_algorithms(&[
        SignatureScheme::ECDSA_NISTP256_SHA256,
        SignatureScheme::ECDSA_NISTP384_SHA384,
        SignatureScheme::ECDSA_NISTP521_SHA512,
    ])
});

static QUANTUM_RESISTANT_ALGORITHMS: LazyLock<WebPkiSupportedAlgorithms> = LazyLock::new(|| {
    build_supported_algorithms(&[
        SignatureScheme::ML_DSA_44,
        SignatureScheme::ML_DSA_65,
        SignatureScheme::ML_DSA_87,
    ])
});

fn supported_algorithms(compat: Compatibility) -> WebPkiSupportedAlgorithms {
    if compat.supports(Feature::QUANTUM_RESISTANCE) {
        *QUANTUM_RESISTANT_ALGORITHMS
    } else {
        *PRE_QUANTUM_ALGORITHMS
    }
}

/// Verifies the tls handshake signature of the client,
/// and that the client's raw public key is in the list of trusted keys.
///
/// Note: when the verifier is used for Raw Public Keys the `CertificateDer` argument to the functions contains the SPKI instead of a X509 Certificate
///
// Adapted from rustls/openssl-tests/src/raw_key_openssl_interop.rs
#[derive(Debug)]
pub(crate) struct SimpleRpkClientCertVerifier {
    trusted_spki: Vec<SubjectPublicKeyInfoDer<'static>>,
    supported_algs: WebPkiSupportedAlgorithms,
}

impl SimpleRpkClientCertVerifier {
    pub(crate) fn new(
        trusted_spki: Vec<SubjectPublicKeyInfoDer<'static>>,
        compat: Compatibility,
    ) -> Self {
        Self {
            trusted_spki,
            supported_algs: supported_algorithms(compat),
        }
    }
}

impl ClientCertVerifier for SimpleRpkClientCertVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, RustlsError> {
        let end_entity_as_spki = SubjectPublicKeyInfoDer::from(end_entity.as_ref());
        if self.trusted_spki.contains(&end_entity_as_spki) {
            Ok(ClientCertVerified::assertion())
        } else {
            Err(RustlsError::InvalidCertificate(
                CertificateError::UnknownIssuer,
            ))
        }
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        Err(RustlsError::PeerIncompatible(
            PeerIncompatible::Tls12NotOffered,
        ))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
        //input: &SignatureVerificationInput<'_>,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature_with_raw_key(
            message,
            &SubjectPublicKeyInfoDer::from(cert.as_ref()),
            dss,
            &self.supported_algs,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported_algs.supported_schemes()
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
    fn offer_client_auth(&self) -> bool {
        true
    }
    fn client_auth_mandatory(&self) -> bool {
        // this was true by default in rustls, but we'll be explicit about it
        true
    }
}

/// Verifies the tls handshake signature of the server,
/// and that the server's raw public key is in the list of trusted keys.
///
/// Note: when the verifier is used for Raw Public Keys the `CertificateDer` argument to the functions contains the SPKI instead of a X509 Certificate
///
// Adapted from rustls/openssl-tests/src/raw_key_openssl_interop.rs
#[derive(Debug)]
pub(crate) struct SimpleRpkServerCertVerifier {
    trusted_spki: Vec<SubjectPublicKeyInfoDer<'static>>,
    supported_algs: WebPkiSupportedAlgorithms,
}

impl SimpleRpkServerCertVerifier {
    pub(crate) fn new(
        trusted_spki: Vec<SubjectPublicKeyInfoDer<'static>>,
        compat: Compatibility,
    ) -> Self {
        Self {
            trusted_spki,
            supported_algs: supported_algorithms(compat),
        }
    }
}

impl ServerCertVerifier for SimpleRpkServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        let end_entity_as_spki = SubjectPublicKeyInfoDer::from(end_entity.as_ref());
        if self.trusted_spki.contains(&end_entity_as_spki) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(RustlsError::InvalidCertificate(
                CertificateError::UnknownIssuer,
            ))
        }
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        Err(RustlsError::PeerIncompatible(
            PeerIncompatible::Tls12NotOffered,
        ))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature_with_raw_key(
            message,
            &SubjectPublicKeyInfoDer::from(cert.as_ref()),
            dss,
            &self.supported_algs,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported_algs.supported_schemes()
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

// CIPHER SUITE SELECTION ------------------------------------------------

/// Suite list if the user prefers AES256.
///
/// This suite set does not support ChaCha20.
///
/// Note that QUIC 1.0 forces the use of AES128 for the Initial Packet, so we cannot turn AES128 off completely.
/// This means that should a build of qcp be created which does not support AES256, this suite could degrade to AES128.
/// It is not currently possible to avoid this situation with the current version of the QUIC protocol.
///
/// * TLS13_AES_256_GCM_SHA384
/// * TLS13_AES_128_GCM_SHA256
pub const CIPHER_SUITES_FORCE_AES256: &[SupportedCipherSuite] =
    &[TLS13_AES_256_GCM_SHA384, TLS13_AES_128_GCM_SHA256];

// These sets of cipher suite preferences are those used by golang, see
// https://cs.opensource.google/go/go/+/9d0819b27ca248f9949e7cf6bf7cb9fe7cf574e8:src/crypto/tls/cipher_suites.go;l=342-355

/// The standard cipher suite set, used where the CPU has AES support.
///
/// This allows the other side to express a strong preference for ChaCha20.
///
/// * TLS13_AES_128_GCM_SHA256
/// * TLS13_AES_256_GCM_SHA384
/// * TLS13_CHACHA20_POLY1305_SHA256
pub const CIPHER_SUITES_DEFAULT: &[SupportedCipherSuite] = &[
    TLS13_AES_128_GCM_SHA256,
    TLS13_AES_256_GCM_SHA384,
    TLS13_CHACHA20_POLY1305_SHA256,
];

/// Alternative cipher suite set for situations where the CPU does not have internal AES acceleration support,
/// and we are not configured to force AES256.
///
/// This suite prefers ChaCha20 but will use either AES option if required to.
///
/// * TLS13_CHACHA20_POLY1305_SHA256
/// * TLS13_AES_128_GCM_SHA256
/// * TLS13_AES_256_GCM_SHA384
pub const CIPHER_SUITES_NO_AES_HW: &[SupportedCipherSuite] = &[
    TLS13_CHACHA20_POLY1305_SHA256,
    TLS13_AES_128_GCM_SHA256,
    TLS13_AES_256_GCM_SHA384,
];

/// TLS Cipher suite selection logic
///
/// Both sides apply this function independently to determine their preference list of cipher suites.
///
/// If qcp is compiled with the `fips` feature flag, that takes precedence over other considerations.
///
/// N.B. In TLS it is the server that decides which set of preferences wins.
/// See also [`ignore_client_order`].
///
/// Since `fips` mode was added, the `Aes256` configuration option has been deprecated.
/// It may be removed in future versions in favour of a stronger build-time cipher suite selection.
///
/// |                                    | FIPS build         | Non-FIPS build, AES256 configured (deprecated) | Non-FIPS build, AES256 not configured        |
/// | ---------------------------------- | -----------        | --------------------------------------------   | -------------------------------------------- |
/// | **CPU has AES hardware**           | _Provider default_ | [Force AES256](`CIPHER_SUITES_FORCE_AES256`)   | [Default suite](`CIPHER_SUITES_DEFAULT`)     |
/// | **CPU does NOT have AES hardware** | _Provider default_ | [Force AES256](`CIPHER_SUITES_FORCE_AES256`)   | [Prefer ChaCha20](`CIPHER_SUITES_NO_AES_HW`) |
///
pub fn select_cipher_suites(provider: &mut rustls::crypto::CryptoProvider, force_aes256: bool) {
    if cfg!(fips) {
        return;
    }
    if force_aes256 {
        debug!(
            "AES256 cipher suite mode selected: using suites {:?}",
            CIPHER_SUITES_FORCE_AES256
        );
        provider.cipher_suites = CIPHER_SUITES_FORCE_AES256.to_vec();
    } else if cpu_supports_aes() {
        debug!(
            "AES hardware support detected, using default TLS1.3 cipher suites {:?}",
            CIPHER_SUITES_DEFAULT
        );
        provider.cipher_suites = CIPHER_SUITES_DEFAULT.to_vec();
    } else {
        debug!(
            "No AES support detected on CPU. Selecting alternate TLS1.3 cipher suites {:?}",
            CIPHER_SUITES_NO_AES_HW
        );
        provider.cipher_suites = CIPHER_SUITES_NO_AES_HW.to_vec();
    }
}

/// Does the server have a strong preference to use its choice of cipher suite?
///
/// The server has a strong preference if it is configured to force AES256,
/// or if it does not have AES hardware support. Otherwise, it is happy to respect
/// the client's preferences.
///
/// For context, in TLS it is always the server side that determines which cipher suite to use.
/// The [`rustls`](https://docs.rs/rustls/latest/rustls/) implementation allows us to specify
/// which set of preferences to prioritise; this function provides input to that option.
#[must_use]
pub fn ignore_client_order(force_aes256: bool) -> bool {
    force_aes256 || !cpu_supports_aes()
}

/// Runtime CPU feature detection logic
///
/// This only does anything interesting on the `x86_64` and `aarch64` architectures.
/// Other architectures are assumed to not support AES.
///
/// Note that `aarch64` detection is not well tested and may be OS dependent. As a fallback,
/// it assumes no support if it can't tell.
#[must_use]
pub fn cpu_supports_aes() -> bool {
    cfg_if! {
        // These feature detection rules are the same used by golang, see
        // https://cs.opensource.google/go/go/+/9d0819b27ca248f9949e7cf6bf7cb9fe7cf574e8:src/crypto/tls/cipher_suites.go;l=358-359
        if #[cfg(target_arch = "x86_64")] {
            std::arch::is_x86_feature_detected!("aes") && std::arch::is_x86_feature_detected!("pclmulqdq")
        } else if #[cfg(target_arch = "aarch64")] {
            std::arch::is_aarch64_feature_detected!("aes") && std::arch::is_aarch64_feature_detected!("pmull")
        } else {
            debug!("target arch feature autodetection is not supported on {}; assuming no AES support", std::env::consts::ARCH);
            false
        }
    }
}

// RUSTLS CRYPTO PROVIDER CONFIGURATION ----------------------------------

use std::panic::Location;

/// Set to fail an assertion immediately if FIPS mode is enabled and the cryptographic provider is not FIPS compliant.
/// This is intended for debugging crypto provider setup. It is not intended for production use, though there's nothing stopping you using it if desired.
#[cfg(fips)]
const ASSERT_FIPS: bool = true; // false

/// Helper function to reveal the caller's location from within a macro
#[allow(dead_code)]
fn panic_with_caller(msg: &str, loc: &Location<'_>) -> ! {
    // Manually format the macro caller's file and line into the panic message
    panic!("Panic at {}:{}: {}", loc.file(), loc.line(), msg);
}

/// Asserts that the given cryptographic provider is FIPS compliant if FIPS mode is enabled.
/// Panics with a detailed message including the caller's file and line number if the assertion fails.
macro_rules! assert_fips {
    ($provider:expr) => {
        cfg_if::cfg_if! {
            if #[cfg(fips)] {
                if ASSERT_FIPS && !$provider.fips() {
                    panic_with_caller("FIPS mode is configured but cryptographic provider is not FIPS compliant", std::panic::Location::caller());
                }
            }
        }
    };
}

pub(crate) fn rustls_provider(
    config: &Configuration,
    compat: Compatibility,
) -> Arc<rustls::crypto::CryptoProvider> {
    let mut provider = default_crypto_provider();
    assert_fips!(provider);
    provider.signature_verification_algorithms = supported_algorithms(compat);
    assert_fips!(provider);

    // Cipher suite selection. qcp normally allows ChaCha20 for efficiency with older silicon, but in FIPS mode we fall back to the compliant suites.
    select_cipher_suites(&mut provider, config.aes256);
    assert_fips!(provider);

    // Key exchange group selection
    if compat.supports(Feature::QUANTUM_RESISTANCE) {
        // We know that the other end can support quantum-resistant key exchange,
        // so we can safely replace the list with our preferred set.
        // (We still use a set, to allow for negotiation: in future we might reduce the set,
        // or add options for regulatory compliance that are more restrictive.)
        provider.kx_groups.clear();
        for kx in POST_QUANTUM_KX_GROUPS {
            provider.kx_groups.push(*kx);
        }
    } else {
        // The remote is an older version of qcp without post-quantum support.
        // As of Dec 2026, 256-bit EC groups are considered potentially weak, so strip them out.
        //
        // Previous versions of qcp supported secp384r1, so this lets us stay compatible while
        // remaining plausibly (albeit not post-quantum) secure.
        provider
            .kx_groups
            .retain(|kx| !KXGroup::from(kx.name()).potentially_weak());
    }
    tracing::trace!(
        "TLS KX groups available: {:?}",
        provider
            .kx_groups
            .iter()
            .map(|kx| kx.name())
            .collect::<Vec<_>>()
    );
    assert_fips!(provider);
    Arc::new(provider)
}

/// For best security, we prefer to hedge with the hybrid key exchange groups that combine classical
/// and post-quantum algorithms.
/// We support pure post-quantum key exchange groups as well, in case the remote does not like the hybrids.
///
/// This list is in decreasing order of preference.
static POST_QUANTUM_KX_GROUPS: &[&dyn SupportedKxGroup] = &[
    provider::kx_group::SECP384R1MLKEM1024,
    // SECP256R1MLKEM768 is not on this list, as the classical curve is considered potentially weak.
    provider::kx_group::MLKEM768,
    provider::kx_group::MLKEM1024,
];

// TESTS -----------------------------------------------------------------

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod test {
    use rustls::{NamedGroup, crypto::SupportedKxGroup};

    use super::CryptoEvaluation as _;
    use crate::{
        Configuration,
        protocol::{compat::Feature, control::Compatibility},
        util::{
            CertError,
            crypto::{EcCurve, KXGroup, KeyType, MLDSAParams},
        },
    };

    #[test]
    fn test_weak_primitives() {
        assert!(KeyType::ECDSA(EcCurve::P256).potentially_weak());
        assert!(KeyType::ECDSA(EcCurve::Secp256k1).potentially_weak());
        assert!(!KeyType::ECDSA(EcCurve::P384).potentially_weak());
        assert!(!KeyType::ECDSA(EcCurve::P521).potentially_weak());
        assert!(!KeyType::MLDSA(MLDSAParams::P44).potentially_weak());
        assert!(!KeyType::MLDSA(MLDSAParams::P65).potentially_weak());
        assert!(!KeyType::MLDSA(MLDSAParams::P87).potentially_weak());

        assert!(KXGroup(NamedGroup::X25519).potentially_weak());
        assert!(KXGroup(NamedGroup::secp256r1).potentially_weak());
        assert!(!KXGroup(NamedGroup::X25519MLKEM768).potentially_weak());
    }

    #[test]
    fn test_quantum_secure_flag() {
        assert!(!KeyType::ECDSA(EcCurve::P256).post_quantum_secure());
        assert!(KeyType::MLDSA(MLDSAParams::P44).post_quantum_secure());
        assert!(!EcCurve::P256.post_quantum_secure());
        assert!(!KXGroup(NamedGroup::X25519).post_quantum_secure());
        assert!(KXGroup(NamedGroup::X25519MLKEM768).post_quantum_secure());
    }

    #[test]
    fn test_conversions() {
        assert_eq!(
            KXGroup::from(NamedGroup::X25519),
            KXGroup(NamedGroup::X25519)
        );

        for (a, _b) in &[
            (&rcgen::PKCS_ML_DSA_87, KeyType::MLDSA(MLDSAParams::P87)),
            (&rcgen::PKCS_ML_DSA_65, KeyType::MLDSA(MLDSAParams::P65)),
            (&rcgen::PKCS_ML_DSA_44, KeyType::MLDSA(MLDSAParams::P44)),
            (
                &rcgen::PKCS_ECDSA_P256_SHA256,
                KeyType::ECDSA(EcCurve::P256),
            ),
            (
                &rcgen::PKCS_ECDSA_P384_SHA384,
                KeyType::ECDSA(EcCurve::P384),
            ),
            (
                &rcgen::PKCS_ECDSA_P521_SHA512,
                KeyType::ECDSA(EcCurve::P521),
            ),
        ] {
            assertables::assert_matches!(KeyType::try_from(*a).unwrap(), _b);
        }
        assertables::assert_matches!(
            KeyType::try_from(&rcgen::PKCS_RSA_SHA256).unwrap_err(),
            CertError::UnsupportedKeyType
        );
    }

    #[test]
    fn test_cipher_suites_no_force_aes() {
        let provider = super::rustls_provider(
            &Configuration {
                aes256: false,
                ..crate::Configuration::system_default().clone()
            },
            Compatibility::Level(5),
        );

        if cfg!(fips) {
            let result = &provider.cipher_suites;
            assert!(result.contains(&super::TLS13_AES_256_GCM_SHA384));
            assert!(result.contains(&super::TLS13_AES_128_GCM_SHA256));
            assert!(!result.contains(&super::TLS13_CHACHA20_POLY1305_SHA256));
        } else {
            let result = &provider.cipher_suites;
            assert!(result.contains(&super::TLS13_AES_256_GCM_SHA384));
            assert!(result.contains(&super::TLS13_AES_128_GCM_SHA256));
            assert!(result.contains(&super::TLS13_CHACHA20_POLY1305_SHA256));
        }
    }

    #[test]
    fn test_cipher_suites_force_aes() {
        let provider = super::rustls_provider(
            &Configuration {
                aes256: true,
                ..crate::Configuration::system_default().clone()
            },
            Compatibility::Level(5),
        );
        // This behaves the same whether FIPS mode is enabled or not.
        let result = &provider.cipher_suites;
        assert!(result.contains(&super::TLS13_AES_256_GCM_SHA384));
        assert!(result.contains(&super::TLS13_AES_128_GCM_SHA256));
        assert!(!result.contains(&super::TLS13_CHACHA20_POLY1305_SHA256));
    }

    fn print_groups(what: &str, groups: &[&'static (dyn SupportedKxGroup + 'static)]) {
        let mut first = true;
        print!("{what}");
        for group in groups {
            print!(
                "{comma}{:?}",
                group.name(),
                comma = if first { "" } else { ", " }
            );
            first = false;
        }
        println!();
    }

    #[test]
    fn test_crypto_provider_kx_groups() {
        let config = crate::Configuration::system_default();
        let pre_q_level = Compatibility::Level(5);
        assert!(!pre_q_level.supports(Feature::QUANTUM_RESISTANCE));
        let pre_q = super::rustls_provider(config, pre_q_level);
        print_groups("pre_q: ", &pre_q.kx_groups);
        assert!(
            !pre_q
                .kx_groups
                .iter()
                .any(|g| KXGroup::from(g.name()).potentially_weak())
        );

        let post_q_level = Compatibility::Level(6);
        assert!(post_q_level.supports(Feature::QUANTUM_RESISTANCE));
        let post_q = super::rustls_provider(config, post_q_level);
        print_groups("post_q: ", &post_q.kx_groups);
        assert!(
            !post_q
                .kx_groups
                .iter()
                .any(|g| KXGroup::from(g.name()).potentially_weak())
        );
        for g in &post_q.kx_groups {
            let name = g.name();
            let kxg = KXGroup::from(g.name());
            println!(
                "group {name:?}: kxg {kxg}, pq {}",
                kxg.post_quantum_secure()
            );
        }
        assert!(
            post_q
                .kx_groups
                .iter()
                .all(|g| KXGroup::from(g.name()).post_quantum_secure())
        );
    }
}
