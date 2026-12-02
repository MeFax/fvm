//! Hyper-V sockets as seen from a Linux guest.
//!
//! A Linux guest listens on AF_VSOCK ports; Hyper-V exposes port `N` to the
//! host as the service GUID `NNNNNNNN-FACB-11E6-BD58-64006A7986D3`, the
//! template the Linux hv_sock transport defines.

/// The service GUID for guest vsock `port`.
pub fn service_id(port: u32) -> String {
    format!("{port:08X}-FACB-11E6-BD58-64006A7986D3")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_ports_onto_the_linux_template() {
        assert_eq!(service_id(1024), "00000400-FACB-11E6-BD58-64006A7986D3");
        assert_eq!(service_id(u32::MAX), "FFFFFFFF-FACB-11E6-BD58-64006A7986D3");
    }
}
