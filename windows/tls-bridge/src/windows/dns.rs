//! The test server's addresses from DNS itself, NOT from the hosts file: `DnsQuery_W` with
//!
//! * `DNS_QUERY_NO_HOSTS_FILE` — "prevents the DNS query from consulting the HOSTS file";
//! * `DNS_QUERY_BYPASS_CACHE` — the DNS Client's cache is loaded with the hosts file's entries
//!   too, so it is not asked either;
//! * `DNS_QUERY_NO_NETBT`, `DNS_QUERY_NO_MULTICAST` — no NetBIOS or LLMNR/mDNS answers from the
//!   local network: only the configured DNS servers.
//!
//! A records first, then AAAA; only records of the answer section. The flags and the record
//! layout are `windows-sys` 0.61's bindings of the Win32 metadata (`DnsQuery_W` hands back
//! `DNS_RECORDA` there — the same layout as `DNS_RECORDW` but for the name pointer, which is
//! not read here).

// FFI into dnsapi.dll: the only unsafe code besides the service module.
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ptr;

use windows_sys::Win32::NetworkManagement::Dns::{
    DnsFree, DnsFreeRecordList, DnsQuery_W, DNS_QUERY_BYPASS_CACHE, DNS_QUERY_NO_HOSTS_FILE,
    DNS_QUERY_NO_MULTICAST, DNS_QUERY_NO_NETBT, DNS_QUERY_OPTIONS, DNS_RECORDA, DNS_TYPE_A,
    DNS_TYPE_AAAA,
};

/// The options of every question.
pub const OPTIONS: DNS_QUERY_OPTIONS =
    DNS_QUERY_NO_HOSTS_FILE | DNS_QUERY_BYPASS_CACHE | DNS_QUERY_NO_NETBT | DNS_QUERY_NO_MULTICAST;

/// `DNS_RECORD.Flags.S.Section` (the low two bits): 1 = the answer section.
const SECTION_MASK: u32 = 0b11;
const SECTION_ANSWER: u32 = 1;
/// `DNS_INFO_NO_RECORDS`: the name exists, but not with this record type (a host without IPv6).
const NO_RECORDS: i32 = 9501;

/// `name`'s IPv4 and IPv6 addresses from DNS, without the hosts file. An error only when
/// neither question gave an address.
pub fn lookup(name: &str) -> Result<Vec<IpAddr>, String> {
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    let mut found = Vec::new();
    let mut failures = Vec::new();
    for (kind, label) in [(DNS_TYPE_A, "A"), (DNS_TYPE_AAAA, "AAAA")] {
        match query(&wide, kind) {
            Ok(mut addresses) => found.append(&mut addresses),
            Err(code) if code == NO_RECORDS => {}
            Err(code) => failures.push(format!(
                "{label}: {} (DNS error {code})",
                std::io::Error::from_raw_os_error(code)
            )),
        }
    }
    if found.is_empty() {
        if failures.is_empty() {
            return Err(format!("DNS has no address for {name}"));
        }
        return Err(format!("DNS: {}", failures.join("; ")));
    }
    Ok(found)
}

/// One question; the status code when it fails.
fn query(name: &[u16], kind: u16) -> Result<Vec<IpAddr>, i32> {
    let mut results: *mut DNS_RECORDA = ptr::null_mut();
    // SAFETY: `name` is NUL-terminated UTF-16 that outlives the call; `results` is a valid
    // out-pointer; the extra and reserved pointers may be null (documented as reserved).
    let status = unsafe {
        DnsQuery_W(
            name.as_ptr(),
            kind,
            OPTIONS,
            ptr::null_mut(),
            &mut results,
            ptr::null_mut(),
        )
    };
    if status != 0 {
        if !results.is_null() {
            // SAFETY: a list DnsQuery_W returned, freed once, as documented.
            unsafe { DnsFree(results as *const c_void, DnsFreeRecordList) };
        }
        return Err(i32::try_from(status).unwrap_or(i32::MAX));
    }
    let mut addresses = Vec::new();
    let mut record = results;
    while !record.is_null() {
        // SAFETY: `record` is a node of the list DnsQuery_W returned, not yet freed; the union
        // member read is the one `wType` says the record holds.
        let (next, address) = unsafe {
            let r = &*record;
            let section = r.Flags.DW & SECTION_MASK;
            let address = match r.wType {
                _ if section != SECTION_ANSWER => None,
                t if t == DNS_TYPE_A && kind == DNS_TYPE_A => {
                    // IP4_ADDRESS: the four bytes in network order, as they lie in memory.
                    Some(IpAddr::V4(Ipv4Addr::from(r.Data.A.IpAddress.to_ne_bytes())))
                }
                t if t == DNS_TYPE_AAAA && kind == DNS_TYPE_AAAA => {
                    Some(IpAddr::V6(Ipv6Addr::from(r.Data.AAAA.Ip6Address.IP6Byte)))
                }
                _ => None,
            };
            (r.pNext, address)
        };
        addresses.extend(address);
        record = next;
    }
    if !results.is_null() {
        // SAFETY: the list DnsQuery_W returned, freed once, after the last read of it.
        unsafe { DnsFree(results as *const c_void, DnsFreeRecordList) };
    }
    Ok(addresses)
}
