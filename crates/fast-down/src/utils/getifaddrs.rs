//! Enumeration of usable local network interfaces.
//!
//! [`get_available_local_ips`] returns the non-loopback, non-virtual,
//! non-link-local IP addresses of the host. This powers the multi-interface
//! IP-rotation feature of `FastDownPuller`, where each clone can bind
//! to a different local address.

use std::net::IpAddr;

/// # Errors
/// Returns an error when network interface information cannot be read
pub fn get_available_local_ips() -> std::io::Result<Vec<InterfaceInfo>> {
    use getifaddrs::{InterfaceFlags, getifaddrs};

    let mut ips = Vec::new();
    let interfaces = getifaddrs()?;
    for interface in interfaces {
        // Windows names an adapter `ethernet_<LUID>` and puts its vendor text
        // ("VMware Network Adapter VMnet1", "Hyper-V Virtual Ethernet Adapter")
        // in `description`, so filtering by `name` alone never recognized a
        // virtual adapter there. That field is the adapter's *connection name*
        // (getifaddrs reads `FriendlyName`), which a user can rename, so this
        // filter is best-effort: a virtual adapter renamed without a keyword is
        // not recognized.
        #[cfg(windows)]
        let description = Some(interface.description.as_str());
        #[cfg(not(windows))]
        let description = None;
        if interface.flags.contains(InterfaceFlags::UP)
            && !interface.flags.contains(InterfaceFlags::LOOPBACK)
            && let Some(ip_addr) = interface.address.ip_addr()
            && !ip_addr.is_unspecified()
            && !is_link_local(&ip_addr)
            && !is_virtual_interface(&interface.name, description)
        {
            ips.push(InterfaceInfo {
                name: interface.name,
                ip: ip_addr,
            });
        }
    }
    Ok(ips)
}

/// Whether an interface is virtual, judging by its OS name and, where the
/// platform provides one, its adapter description.
///
/// On Windows that description is the connection name, which the user can
/// change, so this is a best-effort filter rather than a reliable classification.
fn is_virtual_interface(name: &str, description: Option<&str>) -> bool {
    is_virtual_name(name) || description.is_some_and(is_virtual_name)
}

/// Whether `name` looks like a virtual interface rather than a physical one.
///
/// `lo` is matched exactly: as a substring it would also hide real adapters
/// such as Linux `wlo1` or Windows `Local Area Connection`.
fn is_virtual_name(name: &str) -> bool {
    const VIRTUAL_KEYWORDS: &[&str] = &[
        // Docker and its bridges
        "docker",
        "veth",
        "br-",
        // VPN, tunnels, VMs
        "utun",
        "tun",
        "tap",
        // VirtualBox, VMware
        "vboxnet",
        "vmnet",
        // Common networking software
        "tailscale",
        "zerotier",
        "bridge",
        // Virtual bridges and dummy devices
        "dummy",
        "virtual",
        "pseudo",
    ];
    let name = name.to_lowercase();
    name == "lo" || VIRTUAL_KEYWORDS.iter().any(|k| name.contains(k))
}

const fn is_link_local(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) == 0xfe80,
    }
}

/// A network interface with its name and assigned IP address.
#[derive(Debug)]
pub struct InterfaceInfo {
    /// The interface's OS name (e.g. `eth0`, `en0`).
    pub name: String,
    /// The interface's assigned IP address.
    pub ip: IpAddr,
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::{get_available_local_ips, is_link_local, is_virtual_interface, is_virtual_name};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    #[test]
    fn is_link_local_v4_true() {
        assert!(is_link_local(&IpAddr::V4(Ipv4Addr::new(169, 254, 1, 1))));
    }

    #[test]
    fn is_link_local_v4_false() {
        assert!(!is_link_local(&IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))));
        assert!(!is_link_local(&IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(!is_link_local(&IpAddr::V4(Ipv4Addr::LOCALHOST)));
    }

    #[test]
    fn is_link_local_v6_true() {
        assert!(is_link_local(&IpAddr::V6(Ipv6Addr::new(
            0xfe80, 0, 0, 0, 0, 0, 0, 1
        ))));
    }

    #[test]
    fn is_link_local_v6_false() {
        assert!(!is_link_local(&IpAddr::V6(Ipv6Addr::new(
            0x2001, 0xdb8, 0, 0, 0, 0, 0, 1
        ))));
        assert!(!is_link_local(&IpAddr::V6(Ipv6Addr::new(
            0x2606, 0x4700, 0, 0, 0, 0, 0, 1
        ))));
    }

    #[test]
    fn is_link_local_v6_boundaries() {
        // fe80::/10 spans fe80::..febf::; the mask is (seg0 & 0xffc0) == 0xfe80.
        // Lower bound inclusive.
        assert!(is_link_local(&IpAddr::V6(Ipv6Addr::new(
            0xfe80, 0, 0, 0, 0, 0, 0, 1
        ))));
        // Upper bound inclusive (febf is still inside /10).
        assert!(is_link_local(&IpAddr::V6(Ipv6Addr::new(
            0xfebf, 0, 0, 0, 0, 0, 0, 1
        ))));
        // fec0 (old site-local) is just above the /10 -> not link-local.
        assert!(!is_link_local(&IpAddr::V6(Ipv6Addr::new(
            0xfec0, 0, 0, 0, 0, 0, 0, 1
        ))));
        // fe7f is just below the /10 -> not link-local.
        assert!(!is_link_local(&IpAddr::V6(Ipv6Addr::new(
            0xfe7f, 0, 0, 0, 0, 0, 0, 1
        ))));
    }

    #[test]
    fn is_link_local_v4_boundaries() {
        // 169.254.0.0/16 bounds.
        assert!(is_link_local(&IpAddr::V4(Ipv4Addr::new(169, 254, 0, 0))));
        assert!(is_link_local(&IpAddr::V4(Ipv4Addr::new(
            169, 254, 255, 255
        ))));
        assert!(!is_link_local(&IpAddr::V4(Ipv4Addr::new(
            169, 253, 255, 255
        ))));
        assert!(!is_link_local(&IpAddr::V4(Ipv4Addr::new(169, 255, 0, 0))));
    }

    #[test]
    fn get_available_local_ips_excludes_loopback() {
        let ips = get_available_local_ips().expect("get_available_local_ips must succeed");
        for iface in &ips {
            assert!(
                !iface.ip.is_loopback(),
                "returned ip {} must not be loopback (filtered by the LOOPBACK flag)",
                iface.ip
            );
        }
    }

    /// Real adapter names must survive the virtual-interface filter: `lo` as a
    /// substring used to drop `wlo1` (Linux Wi-Fi) and `Local Area Connection`.
    #[test]
    fn virtual_name_filter_keeps_real_adapters() {
        for name in [
            "eth0",
            "en0",
            "wlo1",
            "wlan0",
            "Ethernet",
            "Local Area Connection",
        ] {
            assert!(!is_virtual_name(name), "{name} is a physical adapter");
        }
        for name in [
            "lo",
            "docker0",
            "veth1234",
            "br-1a2b",
            "utun3",
            "tun0",
            "tap0",
            "vboxnet0",
            "vmnet1",
            "tailscale0",
            "zerotier1",
            "bridge0",
            "dummy0",
            "pseudo0",
        ] {
            assert!(is_virtual_name(name), "{name} must be filtered as virtual");
        }
    }

    /// Windows reports `ethernet_<LUID>` as the name, so a `VMware`, Hyper-V or
    /// Tailscale adapter is only recognizable from its description. Missing that
    /// put a virtual adapter's address into the rotation, where binding to it
    /// makes every outbound connection time out.
    #[test]
    fn windows_adapters_are_filtered_by_their_description() {
        for description in [
            "VMware Virtual Ethernet Adapter for VMnet8",
            "Hyper-V Virtual Ethernet Adapter",
            "Tailscale Tunnel",
            "TAP-Windows Adapter V9",
        ] {
            assert!(
                is_virtual_interface("ethernet_32775", Some(description)),
                "{description} must be filtered as virtual"
            );
        }
        assert!(
            !is_virtual_interface(
                "ethernet_32776",
                Some("Intel(R) Ethernet Connection I219-V")
            ),
            "a physical adapter must survive the description check"
        );
        // Unix has no description; the name alone decides.
        assert!(is_virtual_interface("docker0", None));
        assert!(!is_virtual_interface("eth0", None));
    }

    #[test]
    fn get_available_local_ips_satisfies_invariants() {
        let ips = get_available_local_ips().expect("get_available_local_ips must succeed");
        for iface in &ips {
            assert!(
                !iface.ip.is_unspecified(),
                "returned ip {} must not be unspecified",
                iface.ip
            );
            assert!(
                !is_link_local(&iface.ip),
                "returned ip {} must not be link-local (filtered by get_available_local_ips)",
                iface.ip
            );
            assert!(
                !is_virtual_name(&iface.name),
                "returned interface name {} must not be virtual",
                iface.name
            );
        }
    }
}
