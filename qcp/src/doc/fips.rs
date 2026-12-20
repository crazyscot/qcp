// (c) 2024 Ross Younger

//! # 🔒 FIPS 140-3 compliance
//!
//!
//! QCP may be configured at build time to operate in FIPS mode.
//! In this mode, QCP will automatically select and enforce FIPS 140-3 compliant cryptographic providers and configurations.
//!
//! <div class="warning">
//! <strong>QCP has not been subject to any formal security audit or compliance review.</strong>
//! It is the user's responsibility to confirm that their deployment meets all necessary compliance requirements.
//! </div>
//!
//! At the time of writing, the AWS-LC 4 Cryptographic Module is the relevant FIPS 140-3 validated module used by `aws-lc-rs` in FIPS mode.
//! This is covered by [FIPS 140-3 certificate #5596](https://csrc.nist.gov/projects/cryptographic-module-validation-program/certificate/5596).
//!
//! Note that later releases of aws-lc-rs may be covered by later certificates, or be pending certification (NIST CMVP "Modules In Progress" list).
//! For the most up-to-date details see the documentation for the relevant version of the [`aws-lc-rs`](https://crates.io/crates/aws-lc-rs) crate.
//!
//! ## Platform support
//!
//! FIPS mode is only available on platforms supported by the underlying crypto provider.
//! At the time of writing these are:
//!
//! * Windows (MSVC builds only)
//! * macOS (darwin)
//! * Linux (glibc and musl builds).
//!
//! Both x86_64 and aarch64 architectures are supported.
//!
//! ## Enabling FIPS mode
//!
//! FIPS mode can only be configured at build time. This gives you some assurance that it is not possible to accidentally enable non-compliant cryptography with a runtime configuration option.
//!
//! Build prerequisites: **CMake**, **Go** and (on some platforms) **bindgen**.
//! Refer to the [aws-lc-rs crate documentation](https://crates.io/crates/aws-lc-rs/) and [AWS Libcrypto for Rust User Guide](https://aws.github.io/aws-lc-rs/) for more information.
//!
//! To enable FIPS mode, build with the `fips` feature enabled:
//!
//! ```sh
//! cargo build --locked --feature fips
//! ```
//!
//! There is no prebuilt release package supporting FIPS mode at present. Users requiring FIPS mode must build from source themselves.
//!
//! ## SBOM excerpt
//!
//! In FIPS mode, qcp depends on:
//! * [`rustls`](https://crates.io/crates/rustls) (with `aws_lc_rs` and `fips` features)
//!   * [`aws-lc-rs`](https://crates.io/crates/aws-lc-rs/)  (with `fips` feature)
//!     * [`aws-lc-fips-sys`](https://crates.io/crates/aws-lc-fips-sys)
//!       * The AWS-LC 4 Cryptographic Module
//!   * [`rustls-webpki`](https://crates.io/crates/rustls-webpki) (with `aws-lc-rs-fips` feature)
//!     * aws-lc-rs (same as above)
//! * [`quinn`](https://crates.io/crates/quinn) (with `rustls-aws-lc-rs-fips` feature)
//!   * [`quinn-proto`](https://crates.io/crates/quinn-proto) (with `aws-lc-rs-fips` feature)
//!     * aws-lc-rs (same as above)
//! * [`rcgen`](https://crates.io/crates/rcgen) (with `fips` feature)
//!   * aws-lc-rs (same as above)
//!
//! ### See also
//!
//! - [aws-lc-rs crate documentation](https://crates.io/crates/aws-lc-rs)
//! - [AWS-LC 4 Cryptographic Module Security Policy for #5596](https://csrc.nist.gov/CSRC/media/projects/cryptographic-module-validation-program/documents/security-policies/140sp5596.pdf)
//! - [NIST Cryptographic Module Validation Program](https://csrc.nist.gov/projects/cryptographic-module-validation-program)
