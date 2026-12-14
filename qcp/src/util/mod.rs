//! General utility code that didn't fit anywhere else
//!
//! Note that most of this module is not exported.
// (c) 2024 Ross Younger

mod address_family;
pub use address_family::AddressFamily;

mod dns;
pub(crate) use dns::lookup_host_by_family;

mod cert;
pub use cert::{CertError, Credentials};

pub mod crypto;
#[cfg(test)]
pub(crate) use crypto::SecurityError;

mod file_ext;
pub(crate) use file_ext::FileExt;
mod metadata_ext;
pub(crate) use metadata_ext::FsMetadataExt;

pub(crate) mod dirwalk;

pub(crate) mod io;
pub(crate) mod path;
pub(crate) mod process;
pub(crate) mod socket;
pub(crate) mod stats;
pub(crate) mod time;

pub(crate) mod serialization;
pub use serialization::{SerializeAsString, SerializeEnumAsString, ToStringForFigment};

mod tracing;
pub(crate) use tracing::{
    ConsoleTraceType, SetupFn as TracingSetupFn, TimeFormat,
    is_initialized as tracing_is_initialised, setup as setup_tracing, trace_level,
};

mod port_range;
pub use port_range::PortRange;

mod optionalify;
pub use optionalify::derive_deftly_template_Optionalify;
