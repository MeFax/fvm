//! Host network facts.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses,
    IP_ADAPTER_ADDRESSES_LH,
};
use windows_sys::Win32::Networking::WinSock::{
    AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6,
};

/// Every unicast address of every interface of this machine.
pub fn host_addresses() -> io::Result<Vec<IpAddr>> {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut len: u32 = 16 * 1024;
    let mut buffer: Vec<u64>;
    loop {
        // u64 words keep the adapter structures aligned.
        buffer = vec![0u64; (len as usize).div_ceil(8)];
        // SAFETY: the buffer holds `len` bytes; the call fills it or asks
        // for more.
        let status = unsafe {
            GetAdaptersAddresses(
                u32::from(AF_UNSPEC),
                flags,
                std::ptr::null(),
                buffer.as_mut_ptr().cast(),
                &mut len,
            )
        };
        match status {
            ERROR_SUCCESS => break,
            ERROR_BUFFER_OVERFLOW => continue,
            code => return Err(io::Error::from_raw_os_error(code as i32)),
        }
    }

    let mut addresses = Vec::new();
    let mut adapter = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    while !adapter.is_null() {
        // SAFETY: a linked list inside `buffer`, built by the call above.
        let current = unsafe { &*adapter };
        let mut unicast = current.FirstUnicastAddress;
        while !unicast.is_null() {
            // SAFETY: as above.
            let entry = unsafe { &*unicast };
            let socket_address = entry.Address.lpSockaddr;
            if !socket_address.is_null() {
                // SAFETY: the family says which structure the pointer holds.
                match unsafe { (*socket_address).sa_family } {
                    AF_INET => {
                        // SAFETY: AF_INET addresses are SOCKADDR_IN.
                        let v4 = unsafe { &*socket_address.cast::<SOCKADDR_IN>() };
                        // SAFETY: reading the union as the raw u32 it is.
                        let raw = unsafe { v4.sin_addr.S_un.S_addr };
                        addresses.push(IpAddr::V4(Ipv4Addr::from(u32::from_be(raw))));
                    }
                    AF_INET6 => {
                        // SAFETY: AF_INET6 addresses are SOCKADDR_IN6.
                        let v6 = unsafe { &*socket_address.cast::<SOCKADDR_IN6>() };
                        // SAFETY: the union is 16 bytes either way.
                        let bytes = unsafe { v6.sin6_addr.u.Byte };
                        addresses.push(IpAddr::V6(Ipv6Addr::from(bytes)));
                    }
                    _ => {}
                }
            }
            unicast = entry.Next;
        }
        adapter = current.Next;
    }
    Ok(addresses)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_the_loopback_address() {
        let addresses = host_addresses().expect("addresses");
        assert!(
            addresses.contains(&IpAddr::V4(Ipv4Addr::LOCALHOST)),
            "{addresses:?}"
        );
    }
}
