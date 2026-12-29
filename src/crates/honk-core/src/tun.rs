//! Standalone TUN capture and setup on Linux and Android.
#[cfg(feature = "embedded")]
pub(crate) mod admission;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod multiqueue;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) mod pump;
#[cfg(any(target_os = "linux", target_os = "android"))]
mod setup;
#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    feature = "packet-ebpf"
))]
mod source;
#[cfg(packet_datapath)]
pub(crate) mod worker;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) use linux::{poll_flush, poll_topology, run, validate_config, validate_runtime};
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) use setup::TunDevice;
#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
mod tests;
