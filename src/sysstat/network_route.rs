use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct PhysicalAddresses {
    pub ipv4: Option<Ipv4Addr>,
    pub ipv6: Option<Ipv6Addr>,
}

impl PhysicalAddresses {
    fn insert(&mut self, address: IpAddr) {
        match address {
            IpAddr::V4(ip) if source_v4(ip) => {
                self.ipv4.get_or_insert(ip);
            }
            IpAddr::V6(ip) if public_address(&ip.to_string()).is_some() => {
                self.ipv6.get_or_insert(ip);
            }
            _ => {}
        }
    }
}

// NAT 源地址可为私网；公网身份另行查询。 / NAT sources may be private; discover public identity separately.
fn source_v4(ip: Ipv4Addr) -> bool {
    let b = ip.octets();
    !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !ip.is_broadcast()
        && b[0] != 0
        && b[0] < 240
        && !(b[0] == 198 && matches!(b[1], 18 | 19))
}

#[cfg(any(target_os = "windows", test))]
fn addresses_from_text(text: &str) -> PhysicalAddresses {
    let mut addresses = PhysicalAddresses::default();
    for ip in text.lines().filter_map(|line| line.trim().parse().ok()) {
        addresses.insert(ip);
    }
    addresses
}

// 剔除本地与基准测试地址段，避免把 fake-IP 当作公网身份。
// Reject local and benchmark address ranges so fake-IP addresses are not reported as public identities.
pub(super) fn public_address(value: &str) -> Option<IpAddr> {
    let address: IpAddr = value.trim().parse().ok()?;
    let usable = match address {
        IpAddr::V4(ip) => {
            source_v4(ip)
                && !ip.is_private()
                && !(ip.octets()[0] == 100 && ip.octets()[1] & 0xc0 == 64)
        }
        IpAddr::V6(ip) => ip.to_ipv4_mapped().is_none() && ip.segments()[0] & 0xe000 == 0x2000,
    };
    usable.then_some(address)
}

#[cfg(any(not(target_os = "windows"), test))]
pub(super) fn virtual_interface(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [
        "tun",
        "tap",
        "clash",
        "mihomo",
        "tailscale",
        "wireguard",
        "vpn",
        "utun",
        "docker",
        "veth",
        "bridge",
        "vmnet",
        "vboxnet",
    ]
    .iter()
    .any(|marker| name.contains(marker))
        || ["wg", "br-", "virbr", "vnet", "vmenet", "zt"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

#[cfg(target_os = "windows")]
pub(super) fn physical_addresses() -> PhysicalAddresses {
    use std::os::windows::process::CommandExt;
    let script = r#"
$ErrorActionPreference = 'Stop'
foreach ($adapter in [System.Net.NetworkInformation.NetworkInterface]::GetAllNetworkInterfaces()) {
    if ($adapter.OperationalStatus -ne 'Up') { continue }
    if ($adapter.NetworkInterfaceType -notin 'Ethernet','Wireless80211') { continue }
    if (($adapter.Name + ' ' + $adapter.Description) -match '(?i)tun|tap|clash|mihomo|tailscale|wireguard|vpn|docker|veth|bridge|vmnet|vbox|virtual switch|hyper-v virtual') { continue }
    $properties = $adapter.GetIPProperties()
    if (-not ($properties.GatewayAddresses | Where-Object { $_.Address.ToString() -notin '0.0.0.0','::' })) { continue }
    foreach ($unicast in $properties.UnicastAddresses) {
        if ($unicast.DuplicateAddressDetectionState -ne 'Preferred') { continue }
        $ip = $unicast.Address
        if (($properties.GatewayAddresses | Where-Object { $_.Address.AddressFamily -eq 'InterNetwork' -and $_.Address.ToString() -ne '0.0.0.0' }) -and $ip.AddressFamily -eq 'InterNetwork' -and $ip.ToString() -notmatch '^(127\.|169\.254\.|198\.(18|19)\.)') {
            [Console]::WriteLine($ip.ToString())
        }
    }
    foreach ($unicast in $properties.UnicastAddresses) {
        if ($unicast.DuplicateAddressDetectionState -ne 'Preferred') { continue }
        $ip = $unicast.Address
        if (($properties.GatewayAddresses | Where-Object { $_.Address.AddressFamily -eq 'InterNetworkV6' -and $_.Address.ToString() -ne '::' }) -and $ip.AddressFamily -eq 'InterNetworkV6' -and -not $ip.IsIPv6LinkLocal -and -not $ip.IsIPv6SiteLocal -and -not $ip.IsIPv6Multicast -and $ip.ToString() -notmatch '^(::|::1|f[c-d])$|^f[c-d]') {
            [Console]::WriteLine($ip.ToString())
        }
    }
}
"#;
    let output = std::process::Command::new("powershell.exe")
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            script,
        ])
        .creation_flags(0x08000000)
        .output();
    let Ok(output) = output else {
        return PhysicalAddresses::default();
    };
    if !output.status.success() {
        return PhysicalAddresses::default();
    }
    addresses_from_text(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(target_os = "linux")]
fn linux_ipv4() -> Option<IpAddr> {
    let routes = std::fs::read_to_string("/proc/net/route").ok()?;
    linux_ipv4_interfaces(&routes)
        .into_iter()
        .find_map(linux_interface_v4)
        .map(IpAddr::V4)
}

#[cfg(any(target_os = "linux", test))]
fn linux_ipv4_interfaces(routes: &str) -> Vec<&str> {
    let mut candidates = routes
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            if fields.len() < 8
                || fields[1] != "00000000"
                || fields[7] != "00000000"
                || virtual_interface(fields[0])
            {
                return None;
            }
            let gateway = Ipv4Addr::from(u32::from_str_radix(fields[2], 16).ok()?.to_le_bytes());
            let flags = u32::from_str_radix(fields[3], 16).ok()?;
            if gateway.is_unspecified() || flags & 3 != 3 || flags & 0x200 != 0 {
                return None;
            }
            Some((fields[6].parse::<u32>().ok()?, fields[0]))
        })
        .collect::<Vec<_>>();
    candidates.sort_by_key(|(metric, _)| *metric);
    candidates
        .into_iter()
        .map(|(_, interface)| interface)
        .collect()
}

#[cfg(target_os = "linux")]
fn linux_interface_v4(interface: &str) -> Option<Ipv4Addr> {
    // 按路由网卡取地址，避免到网关的路由再次落入 TUN。 / Read the routed interface directly; a gateway lookup may select TUN again.
    let mut head = std::ptr::null_mut();
    unsafe {
        if libc::getifaddrs(&mut head) != 0 {
            return None;
        }
        let mut current = head;
        let mut selected = None;
        while !current.is_null() {
            let entry = &*current;
            if !entry.ifa_name.is_null()
                && !entry.ifa_addr.is_null()
                && std::ffi::CStr::from_ptr(entry.ifa_name).to_bytes() == interface.as_bytes()
                && i32::from((*entry.ifa_addr).sa_family) == libc::AF_INET
                && entry.ifa_flags & libc::IFF_UP as u32 != 0
            {
                let socket = &*entry.ifa_addr.cast::<libc::sockaddr_in>();
                let ip = Ipv4Addr::from(socket.sin_addr.s_addr.to_ne_bytes());
                if source_v4(ip) {
                    selected = Some(ip);
                    break;
                }
            }
            current = entry.ifa_next;
        }
        libc::freeifaddrs(head);
        selected
    }
}

#[cfg(target_os = "linux")]
pub(super) fn physical_addresses() -> PhysicalAddresses {
    let mut selected = PhysicalAddresses::default();
    if let Some(ip) = linux_ipv4() {
        selected.insert(ip);
    }
    let routes = std::fs::read_to_string("/proc/net/ipv6_route").unwrap_or_default();
    let addresses = std::fs::read_to_string("/proc/net/if_inet6").unwrap_or_default();
    selected.ipv6 = linux_ipv6(&routes, &addresses);
    selected
}

#[cfg(any(target_os = "linux", test))]
fn linux_ipv6(routes: &str, addresses: &str) -> Option<Ipv6Addr> {
    let mut routes: Vec<_> = routes
        .lines()
        .filter_map(|line| {
            let f: Vec<_> = line.split_whitespace().collect();
            if f.len() < 10
                || f[0] != "00000000000000000000000000000000"
                || f[1] != "00"
                || virtual_interface(f[9])
                || u32::from_str_radix(f[8], 16).ok()? & 0x201 != 1
            {
                return None;
            }
            Some((u32::from_str_radix(f[5], 16).ok()?, f[9]))
        })
        .collect();
    routes.sort_by_key(|(metric, _)| *metric);
    for (_, interface) in routes {
        let mut usable: Vec<_> = addresses
            .lines()
            .filter_map(|line| {
                let f: Vec<_> = line.split_whitespace().collect();
                if f.len() < 6 || f[5] != interface || f[3] != "00" {
                    return None;
                }
                let flags = u32::from_str_radix(f[4], 16).ok()?;
                if flags & (0x08 | 0x20 | 0x40) != 0 {
                    return None;
                }
                let bytes = hex::decode(f[0]).ok()?;
                let ip = Ipv6Addr::from(<[u8; 16]>::try_from(bytes).ok()?);
                public_address(&ip.to_string())?;
                Some((flags & 1, ip))
            })
            .collect();
        usable.sort_by_key(|(temporary, _)| *temporary);
        if let Some((_, ip)) = usable.first() {
            return Some(*ip);
        }
    }
    None
}

// macOS Ethernet/Wi-Fi BSD devices use en<N>; do not select tunnels,
// bridges, loopback or peer-to-peer interfaces as the direct-client source.
#[cfg(any(target_os = "macos", test))]
fn macos_physical_interface(name: &str) -> bool {
    !virtual_interface(name)
        && name
            .strip_prefix("en")
            .is_some_and(|index| !index.is_empty() && index.bytes().all(|c| c.is_ascii_digit()))
}

#[cfg(any(target_os = "macos", test))]
fn macos_scoped_interfaces(routes: &str) -> impl Iterator<Item = &str> {
    routes.lines().filter_map(|line| {
        let mut fields = line.split_whitespace();
        let (destination, gateway, flags, interface) = (
            fields.next()?,
            fields.next()?,
            fields.next()?,
            fields.next()?,
        );
        if destination != "default"
            || !['U', 'G', 'I'].iter().all(|flag| flags.contains(*flag))
            || flags.contains('R')
            || flags.contains('B')
            || !macos_physical_interface(interface)
        {
            return None;
        }
        let gateway: std::net::Ipv4Addr = gateway.parse().ok()?;
        (!gateway.is_unspecified()
            && !gateway.is_loopback()
            && !gateway.is_multicast()
            && !gateway.is_broadcast())
        .then_some(interface)
    })
}

#[cfg(target_os = "macos")]
fn macos_interface_address(interface: &str) -> Option<IpAddr> {
    let output = std::process::Command::new("/usr/sbin/ipconfig")
        .args(["getifaddr", interface])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let ip: Ipv4Addr = String::from_utf8(output.stdout).ok()?.trim().parse().ok()?;
    source_v4(ip).then_some(ip.into())
}

#[cfg(target_os = "macos")]
fn macos_ipv4() -> Option<IpAddr> {
    // Keep the ordinary default-route fast path. A TUN default must not stop
    // discovery: macOS retains the physical gateway in interface-scoped routes.
    let default = std::process::Command::new("/sbin/route")
        .args(["-n", "get", "default"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok());
    macos_select_address(
        default.as_deref(),
        || {
            let output = std::process::Command::new("/usr/sbin/netstat")
                .args(["-rn", "-f", "inet"])
                .output()
                .ok()?;
            output.status.success().then_some(())?;
            String::from_utf8(output.stdout).ok()
        },
        macos_interface_address,
    )
}

#[cfg(any(target_os = "macos", test))]
fn macos_select_address(
    default: Option<&str>,
    scoped_routes: impl FnOnce() -> Option<String>,
    mut address: impl FnMut(&str) -> Option<IpAddr>,
) -> Option<IpAddr> {
    if let Some(interface) = default
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.trim().strip_prefix("interface:").map(str::trim))
        })
        .filter(|interface| macos_physical_interface(interface))
    {
        if let Some(address) = address(interface) {
            return Some(address);
        }
    }
    let routes = scoped_routes()?;
    let selected = macos_scoped_interfaces(&routes).find_map(&mut address);
    selected
}

#[cfg(target_os = "macos")]
pub(super) fn physical_addresses() -> PhysicalAddresses {
    let mut selected = PhysicalAddresses::default();
    if let Some(ip) = macos_ipv4() {
        selected.insert(ip);
    }
    let routes = std::process::Command::new("/usr/sbin/netstat")
        .args(["-rn", "-f", "inet6"])
        .output();
    if let Ok(routes) = routes {
        for interface in macos_ipv6_interfaces(&String::from_utf8_lossy(&routes.stdout)) {
            if let Ok(output) = std::process::Command::new("/sbin/ifconfig")
                .arg(interface)
                .output()
            {
                if let Some(ip) = macos_ipv6_address(&String::from_utf8_lossy(&output.stdout)) {
                    selected.ipv6 = Some(ip);
                    break;
                }
            }
        }
    }
    selected
}

#[cfg(any(target_os = "macos", test))]
fn macos_ipv6_interfaces(routes: &str) -> Vec<&str> {
    let mut candidates: Vec<_> = routes
        .lines()
        .filter_map(|line| {
            let f: Vec<_> = line.split_whitespace().collect();
            if f.len() < 4
                || f[0] != "default"
                || !f[2].contains('U')
                || !f[2].contains('G')
                || f[2].contains(['R', 'B'])
                || !macos_physical_interface(f[3])
            {
                return None;
            }
            Some((f[2].contains('I'), f[3]))
        })
        .collect();
    candidates.sort_by_key(|(scoped, _)| *scoped);
    candidates
        .into_iter()
        .map(|(_, interface)| interface)
        .collect()
}

#[cfg(any(target_os = "macos", test))]
fn macos_ipv6_address(text: &str) -> Option<Ipv6Addr> {
    text.lines().find_map(|line| {
        let f: Vec<_> = line.split_whitespace().collect();
        if f.first() != Some(&"inet6")
            || f.iter()
                .any(|v| matches!(*v, "tentative" | "duplicated" | "deprecated"))
        {
            return None;
        }
        match public_address(f.get(1)?)? {
            IpAddr::V6(ip) => Some(ip),
            _ => None,
        }
    })
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
pub(super) fn physical_addresses() -> PhysicalAddresses {
    PhysicalAddresses::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_families_are_independent_and_exclude_tunnel_addresses() {
        let dual = addresses_from_text(
            "198.18.0.1\n127.0.0.1\nfd00::1\nfe80::1\n192.168.1.10\n2606:4700::1234\n10.0.0.2\n",
        );
        assert_eq!(dual.ipv4, Some("192.168.1.10".parse().unwrap()));
        assert_eq!(dual.ipv6, Some("2606:4700::1234".parse().unwrap()));
        let v4 = addresses_from_text("10.0.0.1");
        assert!(v4.ipv4.is_some() && v4.ipv6.is_none());
        let v6 = addresses_from_text("2606:4700::1234");
        assert!(v6.ipv4.is_none() && v6.ipv6.is_some());
        assert_eq!(
            addresses_from_text("fd00::1\n::ffff:8.8.8.8\n198.19.0.1"),
            PhysicalAddresses::default()
        );
    }

    #[test]
    fn linux_ipv6_uses_physical_default_and_skips_tentative_and_ula() {
        let routes = "00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000001 00000001 0 0 00000001 tun0\n00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000001 00000064 0 0 00000001 eth0";
        let addresses = "26064700000000000000000000000001 01 40 00 00 tun0\nfd000000000000000000000000000000 02 40 00 00 eth0\n26064700000000000000000000000002 02 40 00 40 eth0\n26064700000000000000000000000003 02 40 00 00 eth0";
        assert_eq!(
            linux_ipv6(routes, addresses),
            Some("2606:4700::3".parse().unwrap())
        );
        assert!(linux_ipv6("", addresses).is_none());
        assert!(linux_ipv6(routes, "").is_none());
    }

    #[test]
    fn linux_ipv4_routes_keep_physical_defaults_in_metric_order() {
        let routes = "Iface Destination Gateway Flags RefCnt Use Metric Mask\ntun0 00000000 0100000A 0003 0 0 1 00000000\neth1 00000000 0101A8C0 0003 0 0 200 00000000\neth0 00000000 0101A8C0 0003 0 0 100 00000000\neth2 00000000 0101A8C0 0203 0 0 10 00000000\neth3 00000000 0101A8C0 0003 0 0 10 00000080";
        assert_eq!(linux_ipv4_interfaces(routes), ["eth0", "eth1"]);
        assert!(linux_ipv4_interfaces("Iface Destination\nmalformed").is_empty());
    }

    #[test]
    fn macos_ipv6_selects_physical_routes_and_usable_unicast() {
        let routes = "default fe80::1%utun0 UGcI utun0\ndefault fe80::1%en2 UGcI en2\ndefault fe80::1%en0 UGc en0\ndefault fe80::1%en1 UGcR en1";
        assert_eq!(macos_ipv6_interfaces(routes), ["en0", "en2"]);
        let addresses = "inet6 fe80::1%en0 prefixlen 64\ninet6 fd00::1 prefixlen 64\ninet6 2606:4700::1 tentative\ninet6 2606:4700::2 prefixlen 64";
        assert_eq!(
            macos_ipv6_address(addresses),
            Some("2606:4700::2".parse().unwrap())
        );
    }

    #[test]
    fn macos_ordinary_default_preserves_priority_without_loading_scoped_routes() {
        let expected = "192.0.2.10".parse::<IpAddr>().unwrap();
        assert_eq!(
            macos_select_address(
                Some("  interface: en12\n"),
                || panic!("ordinary default must not inspect scoped routes"),
                |interface| {
                    assert_eq!(interface, "en12");
                    Some(expected)
                }
            ),
            Some(expected)
        );
    }

    #[test]
    fn macos_skips_missing_interface_addresses_and_returns_none_without_candidates() {
        let expected = "198.51.100.3".parse::<IpAddr>().unwrap();
        let mut tried = Vec::new();
        let selected = macos_select_address(
            Some("interface: utun6"),
            || Some("default 192.0.2.1 UGScIg en7\ndefault 198.51.100.1 UGScIg en2\n".into()),
            |interface| {
                tried.push(interface.to_owned());
                (interface == "en2").then_some(expected)
            },
        );
        assert_eq!(selected, Some(expected));
        assert_eq!(tried, vec!["en7", "en2"]);
        assert_eq!(
            macos_select_address(
                Some("interface: utun6"),
                || Some(String::new()),
                |_| panic!("no physical route")
            ),
            None
        );
        assert_eq!(
            macos_select_address(None, || None, |_| panic!("no route output")),
            None
        );
    }

    #[test]
    fn macos_failed_default_address_continues_to_scoped_routes() {
        let expected = "198.51.100.3".parse::<IpAddr>().unwrap();
        assert_eq!(
            macos_select_address(
                Some("interface: en9"),
                || Some("default 198.51.100.1 UGScIg en2\n".into()),
                |interface| (interface == "en2").then_some(expected)
            ),
            Some(expected)
        );
    }

    #[test]
    fn macos_accepts_numbered_ethernet_and_wifi_not_virtual_devices() {
        for name in ["en0", "en1", "en7", "en12"] {
            assert!(macos_physical_interface(name), "{name}");
        }
        for name in [
            "utun6",
            "tun0",
            "wg0",
            "bridge0",
            "bridge100",
            "lo0",
            "awdl0",
            "llw0",
            "vmenet0",
            "en",
            "en1junk",
            "en-1",
            "",
        ] {
            assert!(!macos_physical_interface(name), "{name}");
        }
    }

    #[test]
    fn macos_tun_default_uses_physical_scoped_default_without_hardcoding_en0() {
        let routes = "Destination Gateway Flags Netif Expire\n\
            default link#32 UCSg utun6\n\
            default link#25 UCSIg utun5\n\
            default link#27 UCSIg bridge100 !\n\
            default 203.0.113.1 UGScIg en7\n\
            default 192.0.2.1 UGScIg en1\n";
        assert_eq!(
            macos_scoped_interfaces(routes).collect::<Vec<_>>(),
            vec!["en7", "en1"]
        );
    }

    #[test]
    fn macos_accepts_link_local_gateway_for_scoped_physical_default() {
        let routes = "default 169.254.1.1 UGScIg en0\n";
        assert_eq!(macos_scoped_interfaces(routes).next(), Some("en0"));
    }

    #[test]
    fn macos_rejects_invalid_and_non_scoped_default_routes() {
        let routes = "default\n\
            default link#7 UGScIg en0\n\
            default 0.0.0.0 UGScIg en0\n\
            default 127.0.0.1 UGScIg en0\n\
            default 224.0.0.1 UGScIg en0\n\
            default 255.255.255.255 UGScIg en0\n\
            default 192.0.2.1 GScIg en0\n\
            default 192.0.2.1 UScIg en0\n\
            default 192.0.2.1 UGScg en0\n\
            default 192.0.2.1 UGScIR en0\n\
            default 192.0.2.1 UGScIB en0\n\
            192.0.2/24 192.0.2.1 UGScI en0\n\
            default 192.0.2.1 UGScI awdl0\n";
        assert!(macos_scoped_interfaces(routes).next().is_none());
        assert!(macos_scoped_interfaces("").next().is_none());
    }

    #[test]
    fn rejects_local_and_fake_public_addresses() {
        for address in [
            "127.0.0.1",
            "10.0.0.1",
            "192.168.0.1",
            "198.18.0.2",
            "198.19.1.1",
            "::1",
            "fe80::1",
            "fd00::1",
        ] {
            assert!(public_address(address).is_none(), "{address}");
        }
        assert!(public_address("1.1.1.1").is_some());
        assert!(public_address("2606:4700:4700::1111").is_some());
    }

    #[test]
    fn excludes_tunnel_adapters_without_excluding_vm_network_cards() {
        for name in ["Mihomo", "Meta Tunnel", "Tailscale", "utun3", "tun0", "wg0"] {
            assert!(virtual_interface(name));
        }
        for name in ["Ethernet", "Red Hat VirtIO Ethernet Adapter", "eth0", "en0"] {
            assert!(!virtual_interface(name));
        }
    }
}
