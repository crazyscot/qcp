//! X509 certificate management helper
// (c) 2024 Ross Younger

use std::{borrow::Borrow, sync::Arc};

use quinn::rustls::sign::{CertifiedKey as RustlsCertifiedKey, SigningKey as RustlsSigningKey};
use rcgen::{
    CertificateParams, CertifiedKey as RcgenCertifiedKey, KeyPair as RcgenKeyPair, PublicKeyData,
};
use rustls::crypto::aws_lc_rs as provider;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

use crate::{
    protocol::{
        DataTag as _, TaggedData,
        compat::Feature,
        control::{Compatibility, CredentialsType},
    },
    util::crypto::KeyType,
};

/// Error handling for certificate-related operations
#[derive(thiserror::Error, Debug)]
#[allow(missing_docs)]
pub enum CertError {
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
    /// The default signature algorithm to use for TLS credentials, currently [`PKCS_ML_DSA_65`](rcgen::PKCS_ML_DSA_65).
    ///
    /// See [qcp::protocol](crate::protocol#🔑-Security) for more details on cipher suite selection.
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
    pub(crate) fn new_populated_for(compat: Compatibility) -> Self {
        let mut creds = Self::new();
        creds.generate_for(compat).unwrap();
        creds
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
        self.keypair = Some(keypair);
        Ok(())
    }

    /// Generates a new set of TLS credentials based on the provided remote compatibility level.
    pub fn generate_for(&mut self, compat: Compatibility) -> Result<(), CertError> {
        let alg = if compat.supports(Feature::QUANTUM_RESISTANCE) {
            Self::DEFAULT_ALGORITHM
        } else {
            Self::FALLBACK_PRE_QUANTUM
        };
        self.generate_keypair(alg)?;
        let kt = KeyType::try_from(alg)?;
        tracing::debug!("Generated local ephemeral {kt} signing key");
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

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use pretty_assertions::assert_eq;

    use crate::{
        Configuration,
        config::structure::Deniable,
        protocol::{
            DataTag, Variant,
            control::{Compatibility, CredentialsType},
        },
        util::{
            CertError, Credentials,
            crypto::{KeyType, SecurityErrorInternal},
        },
    };
    #[test]
    fn generate_works() {
        let _ = super::Credentials::new_populated_for(Compatibility::Level(5));
        // level 6 introduced post-quantum support
        let _ = super::Credentials::new_populated_for(Compatibility::Level(6));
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

        let compat = Compatibility::Level(1);
        let c = Credentials::new_populated_for(compat);
        let e = c
            .to_tagged_data(compat, Some(CredentialsType::RawPublicKey))
            .unwrap_err();
        assert_eq!(
            e.to_string(),
            "RawPublicKey credentials configured, but not supported by remote"
        );
    }

    fn config_wc_wrap(potentially_weak_crypto: Deniable) -> Configuration {
        Configuration {
            potentially_weak_crypto,
            ..Configuration::system_default().clone()
        }
    }

    #[test]
    fn test_security_check_p256_weak() {
        let creds = Credentials::try_from(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let tagged = creds.to_tagged_data(Compatibility::Level(5), None).unwrap();
        let result = KeyType::security_check_for_remote(
            &tagged,
            "test remote",
            &config_wc_wrap(Deniable::Deny),
        );
        assert!(result.is_err());
        let result = KeyType::security_check_for_remote(
            &tagged,
            "test remote",
            &config_wc_wrap(Deniable::Allow),
        );
        assert!(result.is_ok());
        let result = KeyType::security_check_for_remote(
            &tagged,
            "test remote",
            &config_wc_wrap(Deniable::Warn),
        );
        assert!(result.is_ok());
    }
    #[test]
    fn test_security_check_p384_strong_for_now() {
        let creds = Credentials::try_from(&rcgen::PKCS_ECDSA_P384_SHA384).unwrap();
        let tagged = creds.to_tagged_data(Compatibility::Level(5), None).unwrap();
        let result = KeyType::security_check_for_remote(
            &tagged,
            "test remote",
            &config_wc_wrap(Deniable::Deny),
        );
        assert!(result.is_ok());
    }
    #[test]
    fn test_security_check_unsupported_algorithms() {
        let deny = &config_wc_wrap(Deniable::Deny);
        for (i, alg) in [
            &rcgen::PKCS_RSA_SHA256,
            &rcgen::PKCS_RSA_SHA384,
            &rcgen::PKCS_RSA_SHA512,
            &rcgen::PKCS_ED25519,
        ]
        .iter()
        .enumerate()
        {
            println!("Test case {i}: {alg:?}");
            let creds = Credentials::try_from(*alg).unwrap();
            let tagged = creds.to_tagged_data(Compatibility::Level(5), None).unwrap();
            let err = KeyType::security_check_for_remote(&tagged, "test remote", deny).unwrap_err();
            assertables::assert_matches!(
                err.0,
                SecurityErrorInternal::CertError(CertError::UnsupportedKeyType)
            );
        }
    }

    #[test]
    fn test_garbage_credentials() {
        let deny = &config_wc_wrap(Deniable::Deny);

        let garbage_raw = CredentialsType::RawPublicKey.with_bytes(vec![0, 1, 2, 3]);
        let result = KeyType::security_check_for_remote(&garbage_raw, "test remote", deny);
        assert!(result.is_err());

        let garbage_x509 = CredentialsType::X509.with_bytes(vec![0, 1, 2, 3]);
        let result = KeyType::security_check_for_remote(&garbage_x509, "test remote", deny);
        assert!(result.is_err());

        let creds = Credentials::try_from(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let mut x509 = creds.certificate().unwrap().to_vec();
        // Add some trailing garbage
        x509.extend_from_slice(&[0, 1, 2, 3]);
        let trailing_x509 = CredentialsType::X509.with_bytes(x509);
        let result = KeyType::security_check_for_remote(&trailing_x509, "test remote", deny);
        assert!(result.is_err());

        let any_cert = CredentialsType::Any.with_bytes(vec![]);
        let result = KeyType::security_check_for_remote(&any_cert, "test remote", deny);
        assert!(result.is_err());

        let any_cert = CredentialsType::Any.with_variant(Variant::Empty);
        let result = KeyType::security_check_for_remote(&any_cert, "test remote", deny);
        assert!(result.is_err());
    }
}
