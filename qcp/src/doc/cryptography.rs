//! # 🔑 Cryptographic Security of QCP
//!
//!
//! ## Control channel
//!
//! The control channel runs over ssh.
//! ssh is itself responsible for authenticating the endpoints and securing the communication between them; qcp takes no part in that process.
//! **qcp relies entirely on ssh for securing that part of the process.**
//! Consult an ssh expert if you need assistance with securing your ssh setup.
//!
//! ## Data channel
//!
//! The messages passed on the control channel include each a TLS public key for each side.
//! See the [protocol](crate::protocol) documentation for more details.
//!
//! ### TLS handshake
//!
//! | Local QCP version | Remote QCP version | TLS signing key | Preferred TLS key exchange group | Other usable KX groups |
//! | :---------------: | :----------------: | :-------------: | :------------------------------- | :--------------------- |
//! | <= 0.9            | *any*              | ECDSA P-256     | SECP384R1                        | X25519, SECP256R1      |
//! | 0.10+             | < 0.10             | ECDSA P-384     | SECP384R1                        | *none*                 |
//! | 0.10+             | 0.10+              | ML-DSA-65       | SECP384R1MLKEM1024               | MLKEM768, MLKEM1024    |
//!
//! ### Ephemeral TLS keys
//!
//! QCP generates ephemeral TLS keys each session. This makes that part of the protocol intrinsically resistant to impersonation attacks and provides forward secrecy.
//!
//! However this does not protect against Harvest Now Decrypt Later attacks, unless you are using quantum-resistant cryptography.
//!
//! ### Potentially weak TLS signing algorithms
//!
//! Since version 0.10, qcp has included a check for potentially weak TLS keys.
//! By default qcp will warn if a key is considered weak according to its internal criteria;
//! it can be configured to deny or silently allow such keys.
//!
//! All versions of qcp prior to 0.10 use ECDSA with the P-256 curves and SHA-256 hashing.
//! This had been considered secure against all but quantum-equipped adversaries.
//!
//! As of December 2026, recent advances in AI-driven cryptanalysis have raised concerns about the security of elliptic curve cryptography.
//! At the time of writing it is rumoured that these keys may only have a classical
//! security-equivalence of n/3 bits, rather than n/2 bits as previously thought.
//! This would imply that P-256 keys may be breakable by a classical adversary in around 2^86 operations.
//! That is potentially within reach of a particularly well-resourced contemporary attacker.
//! **Therefore, qcp now considers P-256 keys "potentially weak"** and outputs a warning.
//! The warning may be silenced by an explicit configuration option.
//! Later versions may change this behaviour to deny-by-default.
//!
//! ### Quantum-resistant cryptography
//!
//! Since version 0.10, qcp has supported the use of quantum-resistant TLS signing keys when
//! both endpoints indicate support for them. We use ML-DSA-65 where possible.
//!
//! The use of quantum-resistant keys defends against Harvest Now Decrypt Later attacks.
//! In theory, even if an adversary records the communication, they will not be able to decrypt it later using a quantum computer.
//!
//! If a remote does not indicate support for quantum-resistant keys, qcp generates a local ECDSA P-384 key instead.
//! This is compatible with older versions of qcp. However in this case, the older version of qcp on the remote
//! machine uses P-256, which is considered potentially weak (see above).
//!
//! #### Isn't there a downgrade attack here?
//!
//! Not meaningfully. The decision to fallback to P-384 is based on the
//! control channel protocol, which is secured by ssh. **By design, qcp assumes that its control channel is secure.**
//! While an attacker could compromise the qcp binary at one or other endpoint, if they have done so all bets are off:
//! your data could be quietly redirected to a destination of the attacker's choosing.
//!
//! #### Why use ML-DSA-65 and not the strongest possible set of lattice parameters?
//!
//! The TLS key is ephemeral. After the session finishes, it cannot be used to authenticate future sessions.
//!
//! The choice of ML-DSA-65 balances security and performance. Using the strongest possible lattice parameters (ML-DSA-87)
//! would increase the size of the TLS public key and signature to the point where it does not fit in two datagrams due to
//! QUIC's anti-amplification attack protection. This requires a further round trip to the server - which, given
//! you're using qcp in the first place, is likely to be a relatively long RTT, so the protocol startup performance suffers.
//!
//! ### TLS cipher suites
//!
//! QUIC uses TLS 1.3. With TLS 1.3 there is a movement towards automatically selecting cipher suites, taking the cryptographic configuration out of the user's hands.
//!
//! As of qcp 0.6, the rustls component which implements TLS does not have any sophisticated logic here, so qcp takes care of it internally.
//!
//! * If the `fips` feature is enabled, the FIPS-compliant cipher suites are used, overriding all other considerations.
//! * We detect whether the CPU has internal support for AES. If not, we prefer ChaCha20 (cipher suite `TLS13_CHACHA20_POLY1305_SHA256`).
//! * Either side may set the now-deprecated `aes256` configuration, which prioritises the `TLS13_AES_256_GCM_SHA384` suite, overriding the CPU detection.
//! * If neither of those rules apply, we weakly prefer AES128 (cipher suite `TLS13_AES_128_GCM_SHA256`) but will happily use either of the others
//!   if the server prefers it.
//!
//! See [`select_cipher_suites()`](crate::util::crypto::select_cipher_suites) for more details.
