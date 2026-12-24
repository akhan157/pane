use std::ffi::CStr;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};

use anyhow::{Context, Result};

/// The routing table alone decides which interface a reply leaves through.
pub const NEEDS_SOCKET_PER_INTERFACE: bool = true;

/// A UDP socket that shares its port with others of this user. With an `interface` it only
/// receives and sends there, and is preferred over sockets without one.
pub fn bind_shared_udp(addr: SocketAddr, interface: Option<&str>) -> Result<UdpSocket> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let SocketAddr::V4(v4) = addr else {
        anyhow::bail!("only IPv4 is supported");
    };
    let check = |result: libc::c_int| match result {
        -1 => Err(std::io::Error::last_os_error()),
        n => Ok(n),
    };
    // SAFETY: the descriptor is new and owned here; all pointers outlive the calls they are for.
    unsafe {
        let raw = check(libc::socket(
            libc::AF_INET,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
            0,
        ))?;
        let fd = OwnedFd::from_raw_fd(raw);
        let set = |name, value: *const libc::c_void, len: usize| {
            check(libc::setsockopt(
                raw,
                libc::SOL_SOCKET,
                name,
                value,
                len as libc::socklen_t,
            ))
        };
        let on: libc::c_int = 1;
        set(libc::SO_REUSEPORT, (&raw const on).cast(), size_of_val(&on))?;
        if let Some(name) = interface {
            set(libc::SO_BINDTODEVICE, name.as_ptr().cast(), name.len())
                .with_context(|| format!("bind to {name}"))?;
        }
        let mut sin: libc::sockaddr_in = std::mem::zeroed();
        sin.sin_family = libc::AF_INET as libc::sa_family_t;
        sin.sin_port = v4.port().to_be();
        sin.sin_addr.s_addr = u32::from(*v4.ip()).to_be();
        check(libc::bind(
            fd.as_raw_fd(),
            (&raw const sin).cast(),
            size_of_val(&sin) as libc::socklen_t,
        ))
        .with_context(|| format!("bind {addr}"))?;
        Ok(UdpSocket::from(fd))
    }
}

/// Changes when an interface is removed and created again under the same name.
pub fn interface_index(name: &str) -> Option<u32> {
    let name = std::ffi::CString::new(name).ok()?;
    let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
    (index != 0).then_some(index)
}

/// Enumerates active IPv4 addresses keyed by interface name using `getifaddrs`.
pub fn list_ipv4_interfaces() -> Vec<(String, Ipv4Addr)> {
    let mut results = Vec::new();
    let mut ifaddrs: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut ifaddrs) } != 0 {
        return results;
    }

    let mut cursor = ifaddrs;
    while !cursor.is_null() {
        let ifa = unsafe { &*cursor };
        let is_up = (ifa.ifa_flags as i32 & libc::IFF_UP) != 0;
        if is_up && !ifa.ifa_addr.is_null() && !ifa.ifa_name.is_null() {
            let family = unsafe { (*ifa.ifa_addr).sa_family as i32 };
            if family == libc::AF_INET {
                let name = unsafe { CStr::from_ptr(ifa.ifa_name) }
                    .to_string_lossy()
                    .into_owned();
                let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                results.push((name, ip));
            }
        }
        cursor = ifa.ifa_next;
    }

    unsafe { libc::freeifaddrs(ifaddrs) };
    results
}
