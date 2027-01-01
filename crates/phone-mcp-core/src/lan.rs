//! Opt-in local discovery. Announcements are hints only. They carry no
//! identity, credentials, target address or application state.
use socket2::{Domain, Socket, Type};
use std::{
    io,
    net::{Ipv4Addr, SocketAddrV4, UdpSocket},
};

pub const GROUP: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(239, 255, 84, 77), 38765);
pub const ANNOUNCEMENT: &[u8] = b"Prism-MCP/1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interface {
    pub address: Ipv4Addr,
    mask: u32,
    index: u32,
}

impl Interface {
    pub fn index(self) -> u32 {
        self.index
    }

    pub fn has_peer(self, ip: Ipv4Addr) -> bool {
        let host = ip.to_bits() & !self.mask;
        ip.is_private()
            && ip != self.address
            && host != 0
            && host != !self.mask
            && (ip.to_bits() ^ self.address.to_bits()) & self.mask == 0
    }
}

// Use the numeric OS interface index only to guard against replacement.
// No interface names, hardware addresses or SSIDs leave the process.
#[cfg(unix)]
pub fn interfaces() -> io::Result<Vec<Interface>> {
    use std::ptr;
    // On Android, musl's if_nametoindex issues SIOCGIFINDEX on an AF_UNIX
    // socket. Shell can enumerate links but SELinux denies that ioctl there.
    // An IPv4 control socket supports the same query without elevated rights.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let control = Socket::new(Domain::IPV4, Type::DGRAM, None)?;
    fn ipv4(addr: *const libc::sockaddr) -> Option<Ipv4Addr> {
        // SAFETY: callers pass addresses from the live getifaddrs list.
        unsafe {
            if addr.is_null() || i32::from((*addr).sa_family) != libc::AF_INET {
                return None;
            }
            Some(Ipv4Addr::from(
                (*addr.cast::<libc::sockaddr_in>())
                    .sin_addr
                    .s_addr
                    .to_ne_bytes(),
            ))
        }
    }
    let mut entries = ptr::null_mut();
    // SAFETY: getifaddrs initializes the list on success. No pointers or
    // references to it escape the traversal, and we free that same list once.
    unsafe {
        if libc::getifaddrs(&mut entries) != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut list = Vec::new();
        let mut cur = entries;
        while let Some(iface) = cur.as_ref() {
            cur = iface.ifa_next;
            let flags = iface.ifa_flags as i32;
            if flags & libc::IFF_UP == 0
                || flags & (libc::IFF_LOOPBACK | libc::IFF_POINTOPOINT) != 0
                || iface.ifa_name.is_null()
            {
                continue;
            }
            let (Some(address), Some(mask)) = (ipv4(iface.ifa_addr), ipv4(iface.ifa_netmask))
            else {
                continue;
            };
            let mask = mask.to_bits();
            #[cfg(any(target_os = "linux", target_os = "android"))]
            let index = {
                use std::os::fd::AsRawFd;
                let name = std::ffi::CStr::from_ptr(iface.ifa_name).to_bytes_with_nul();
                let mut req: libc::ifreq = std::mem::zeroed();
                if name.len() > req.ifr_name.len() {
                    continue;
                }
                ptr::copy_nonoverlapping(iface.ifa_name, req.ifr_name.as_mut_ptr(), name.len());
                // SIOCGIFINDEX fills the union's index field on success.
                if libc::ioctl(control.as_raw_fd(), libc::SIOCGIFINDEX as _, &mut req) < 0 {
                    return Err(io::Error::last_os_error());
                }
                u32::try_from(req.ifr_ifru.ifru_ifindex).unwrap_or_default()
            };
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            let index = libc::if_nametoindex(iface.ifa_name);
            if address.is_private()
                && index != 0
                && mask.leading_ones() >= 8
                && mask.leading_ones() + mask.trailing_zeros() == 32
            {
                list.push(Interface {
                    address,
                    mask,
                    index,
                });
            }
        }
        libc::freeifaddrs(entries);
        list.sort_by_key(|i| (i.address, i.index));
        list.dedup();
        Ok(list)
    }
}

#[cfg(not(unix))]
pub fn interfaces() -> io::Result<Vec<Interface>> {
    Ok(Vec::new())
}

/// Send only from the explicitly selected address, on its own LAN. Use the
/// same source port as the service so a packet cannot redirect a receiver.
pub fn sender(addr: SocketAddrV4) -> io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, None)?;
    socket.bind(&addr.into())?;
    socket.set_multicast_if_v4(addr.ip())?;
    socket.set_multicast_ttl_v4(1)?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

/// A Gateway listens only during discovery, never on a wildcard address.
#[cfg(target_os = "linux")]
pub fn receiver(links: &[Interface]) -> io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, None)?;
    socket.set_reuse_address(true)?;
    socket.bind(&GROUP.into())?;
    socket.set_nonblocking(true)?;
    let mut joined = false;
    for link in links {
        joined |= socket.join_multicast_v4(GROUP.ip(), &link.address).is_ok();
    }
    if !joined {
        return Err(io::Error::from(io::ErrorKind::AddrNotAvailable));
    }
    Ok(socket.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accept_only_private_on_link_hosts() {
        let link = Interface {
            address: Ipv4Addr::new(192, 168, 5, 2),
            mask: 0xffff_ff00,
            index: 3,
        };
        for rejected in [
            "0.0.0.0",
            "127.0.0.1",
            "192.168.5.0",
            "192.168.5.2",
            "192.168.5.255",
            "192.168.6.12",
            "10.0.0.1",
            "203.0.113.1",
        ] {
            assert!(!link.has_peer(rejected.parse().unwrap()));
        }
        assert!(link.has_peer(Ipv4Addr::new(192, 168, 5, 11)));
    }
}
