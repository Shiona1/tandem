//! LAN broadcast address discovery.
//!
//! `255.255.255.255` is not enough on Windows with several adapters (Ethernet,
//! VPN, WSL): the datagram may leave through the wrong interface. Tandem needs
//! the subnet-directed broadcast (for example `192.168.1.255`) for every IPv4
//! adapter, so probes reach peers on the physical LAN even when a VPN adapter is
//! present.

use std::ffi::CStr;
use std::net::{IpAddr, Ipv4Addr};

use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetAdaptersInfo, IP_ADAPTER_INFO, IP_ADDR_STRING,
};

const ERROR_BUFFER_OVERFLOW: u32 = 111;

/// Subnet-directed IPv4 broadcast addresses for all local adapters.
pub fn directed_broadcasts() -> Vec<IpAddr> {
    let mut result = Vec::new();
    // SAFETY: the first call only asks for the required buffer size.
    let mut size = 0u32;
    let first = unsafe { GetAdaptersInfo(std::ptr::null_mut(), &mut size) };
    if first != 0 && first != ERROR_BUFFER_OVERFLOW {
        return result;
    }
    if size == 0 {
        return result;
    }

    // u64 elements keep the buffer aligned for IP_ADAPTER_INFO.
    let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
    // SAFETY: the buffer is at least `size` bytes and properly aligned; the API
    // fills it with a linked list that stays valid while `buffer` is alive.
    let status = unsafe { GetAdaptersInfo(buffer.as_mut_ptr() as *mut IP_ADAPTER_INFO, &mut size) };
    if status != 0 {
        return result;
    }

    // SAFETY: the OS wrote a valid linked list into `buffer`.
    unsafe {
        let mut adapter = buffer.as_ptr() as *const IP_ADAPTER_INFO;
        while !adapter.is_null() {
            let info = &*adapter;
            let mut entry = &info.IpAddressList as *const IP_ADDR_STRING;
            while !entry.is_null() {
                let current = &*entry;
                let ip = parse_ip(&current.IpAddress.String);
                let mask = parse_ip(&current.IpMask.String);
                if let (Some(ip), Some(mask)) = (ip, mask) {
                    let address = u32::from(ip);
                    let netmask = u32::from(mask);
                    if address != 0 && netmask != 0 && netmask != u32::MAX {
                        let broadcast = Ipv4Addr::from(address | !netmask);
                        let value = IpAddr::V4(broadcast);
                        if !broadcast.is_unspecified()
                            && !broadcast.is_broadcast()
                            && !broadcast.is_loopback()
                            && !result.contains(&value)
                        {
                            result.push(value);
                        }
                    }
                }
                entry = current.Next;
            }
            adapter = info.Next;
        }
    }
    result
}

fn parse_ip(value: &[i8; 16]) -> Option<Ipv4Addr> {
    // SAFETY: the field is a NUL-terminated fixed-size string.
    let text = unsafe { CStr::from_ptr(value.as_ptr()) }.to_string_lossy();
    text.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ip_reads_nul_terminated_text() {
        let mut raw = [0i8; 16];
        for (index, byte) in b"192.168.1.255".iter().enumerate() {
            raw[index] = *byte as i8;
        }
        assert_eq!(parse_ip(&raw), Some(Ipv4Addr::new(192, 168, 1, 255)));
    }

    #[test]
    fn local_broadcasts_are_not_loopback() {
        for address in directed_broadcasts() {
            assert!(!address.is_loopback(), "{address} is loopback");
        }
    }
}
