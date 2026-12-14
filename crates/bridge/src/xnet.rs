//! Port of pkg/xnet: the Docker network filter used for ICE gathering.
use std::net::IpAddr;

/// 172.16.0.0/12, the common Docker address range.
pub(crate) fn docker_contains(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 172 && (o[1] & 0xf0) == 16
        }
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .is_some_and(|v4| docker_contains(IpAddr::V4(v4))),
    }
}

/// IPNets: the non-loopback IPv4 interface addresses passing `filter`.
/// shortcut: webrtc-rs' interface list has no "up" flag, so down interfaces
/// count too; upgrade if that ever matters for the Docker heuristic.
pub(crate) fn ip_nets(filter: impl Fn(IpAddr) -> bool) -> Vec<IpAddr> {
    webrtc::util::ifaces::ifaces()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|iface| iface.addr.map(|a| a.ip()))
        .filter(|ip| ip.is_ipv4() && !ip.is_loopback() && filter(*ip))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_range() {
        assert!(docker_contains("172.17.0.1".parse().unwrap()));
        assert!(docker_contains("172.31.255.255".parse().unwrap()));
        assert!(!docker_contains("172.32.0.1".parse().unwrap()));
        assert!(!docker_contains("192.168.1.2".parse().unwrap()));
        assert!(!docker_contains("::1".parse().unwrap()));
    }
}
