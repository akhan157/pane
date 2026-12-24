//! Network interfaces, which every system lists and binds to differently.

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod system;
#[cfg(not(target_os = "linux"))]
#[path = "other.rs"]
mod system;

pub use system::list_ipv4_interfaces;
pub(crate) use system::{NEEDS_SOCKET_PER_INTERFACE, bind_shared_udp, interface_index};
