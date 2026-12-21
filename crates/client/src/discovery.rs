//! Unit discovery. Only ever sends the 9-byte TCP probe; never any of the
//! vendor's bootloader/firmware fallbacks (docs/protocol.md 1.3).
//!
//! UDP is receive-only: the announcement sockets never send a byte.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use dspctl_proto::announce::{self, discovery_probe};
use dspctl_proto::{ANNOUNCE_PORTS, Announcement, CONTROL_PORT};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout_at};

use crate::{Discovered, Error, Result, model_for};

/// Concurrent TCP probes during [`discover`].
/// Probes in flight. A /24 sweep is 254 probes; with this many in parallel it
/// completes in about one probe timeout.
const PROBE_CONCURRENCY: usize = 256;
/// Per-host probe timeout during [`discover`] (connect + reply).
const SCAN_PROBE_TIMEOUT: Duration = Duration::from_millis(1500);

/// Connect, send exactly [`discovery_probe`], read one 42-byte announcement,
/// close. Every failure is returned as an error; nothing else is ever sent.
pub(crate) async fn probe(addr: SocketAddr, timeout: Duration) -> Result<Announcement> {
    let deadline = Instant::now() + timeout;
    let mut s = timeout_at(deadline, TcpStream::connect(addr))
        .await
        .map_err(|_| Error::Timeout)??;
    s.set_nodelay(true).ok();
    timeout_at(deadline, s.write_all(&discovery_probe()))
        .await
        .map_err(|_| Error::Timeout)??;
    let mut buf = Vec::with_capacity(announce::LEN * 2);
    let mut chunk = [0u8; 256];
    let res = loop {
        // Resynchronise on the "DDB" magic in case of leading garbage.
        if let Some(pos) = buf.windows(3).position(|w| w == b"DDB") {
            if buf.len() >= pos + announce::LEN {
                break Announcement::parse(&buf[pos..pos + announce::LEN])
                    .ok_or_else(|| Error::Refused("malformed announcement".into()));
            }
        } else if buf.len() > 2 {
            let keep = buf.len() - 2;
            buf.drain(..keep);
        }
        if buf.len() > 4096 {
            break Err(Error::Refused("no announcement in probe reply".into()));
        }
        match timeout_at(deadline, s.read(&mut chunk)).await {
            Err(_) => break Err(Error::Timeout),
            Ok(Err(e)) => break Err(e.into()),
            Ok(Ok(0)) => break Err(Error::Closed),
            Ok(Ok(n)) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    // Release the unit's single control slot cleanly; without this goodbye a
    // real SBD44 refuses the next connection for seconds (measured).
    let _ = timeout_at(
        Instant::now() + Duration::from_millis(200),
        s.write_all(crate::session::RESET_CONNECTION),
    )
    .await;
    let _ = s.shutdown().await;
    res
}

fn announce_socket(port: u16) -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    #[cfg(all(unix, not(any(target_os = "solaris", target_os = "illumos"))))]
    s.set_reuse_port(true)?;
    s.set_broadcast(true)?;
    s.set_nonblocking(true)?;
    s.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)).into())?;
    UdpSocket::from_std(s.into())
}

/// Listen for UDP announcements and probe `probe_hosts` concurrently for
/// `duration`. Results are deduplicated by MAC (first sighting wins).
pub(crate) async fn discover(
    probe_hosts: &[SocketAddr],
    duration: Duration,
) -> Result<Vec<Discovered>> {
    let deadline = Instant::now() + duration;
    let (tx, mut rx) = mpsc::unbounded_channel::<(SocketAddr, Announcement)>();
    let mut tasks = JoinSet::new();

    for port in ANNOUNCE_PORTS {
        match announce_socket(port) {
            Ok(sock) => {
                let tx = tx.clone();
                tasks.spawn(async move {
                    let mut buf = [0u8; 512];
                    while let Ok(Ok((n, from))) =
                        timeout_at(deadline, sock.recv_from(&mut buf)).await
                    {
                        if let Some(a) = Announcement::parse(&buf[..n]) {
                            let _ = tx.send((SocketAddr::new(from.ip(), CONTROL_PORT), a));
                        }
                    }
                });
            }
            Err(e) => tracing::warn!("cannot listen for announcements on UDP {port}: {e}"),
        }
    }

    let sem = Arc::new(Semaphore::new(PROBE_CONCURRENCY));
    // Keep the caller's order (known addresses first, sweeps after) and drop
    // duplicates.
    let mut seen = std::collections::HashSet::new();
    let hosts: Vec<SocketAddr> = probe_hosts
        .iter()
        .copied()
        .filter(|h| seen.insert(*h))
        .collect();
    for addr in hosts {
        let (sem, tx) = (sem.clone(), tx.clone());
        tasks.spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else {
                return;
            };
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            if let Ok(a) = probe(addr, left.min(SCAN_PROBE_TIMEOUT)).await {
                let _ = tx.send((addr, a));
            }
        });
    }
    drop(tx);

    let mut by_mac: BTreeMap<String, Discovered> = BTreeMap::new();
    // Ends when every task finished (all senders dropped) or at the deadline.
    while let Ok(Some((addr, a))) = timeout_at(deadline, rx.recv()).await {
        by_mac.entry(a.mac.clone()).or_insert_with(|| Discovered {
            addr,
            model: model_for(&a),
            announcement: a,
        });
    }
    tasks.abort_all();
    while let Ok(Some((addr, a))) = timeout_at(Instant::now(), rx.recv()).await {
        by_mac.entry(a.mac.clone()).or_insert_with(|| Discovered {
            addr,
            model: model_for(&a),
            announcement: a,
        });
    }
    Ok(by_mac.into_values().collect())
}

/// Hosts of an IPv4 network on the control port, for a scan the user asked
/// for explicitly. Accepts `a.b.c.d/nn` or a bare address (treated as /24).
/// Network and broadcast addresses are skipped for prefixes up to /30.
/// Prefixes shorter than /16 (more than 65534 hosts) and malformed input
/// return an empty list.
pub fn subnet_hosts(cidr: &str) -> Vec<SocketAddr> {
    let (ip, prefix) = match cidr.trim().split_once('/') {
        Some((ip, p)) => (ip.trim(), p.trim().parse::<u8>().ok()),
        None => (cidr.trim(), Some(24)),
    };
    let (Ok(ip), Some(prefix)) = (ip.parse::<Ipv4Addr>(), prefix) else {
        return Vec::new();
    };
    if !(16..=32).contains(&prefix) {
        return Vec::new();
    }
    let mask = u32::MAX << (32 - u32::from(prefix));
    let net = u32::from(ip) & mask;
    let last = net | !mask;
    let (first, last) = if prefix <= 30 {
        (net + 1, last - 1)
    } else {
        (net, last)
    };
    (first..=last)
        .map(|a| SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::from(a), CONTROL_PORT)))
        .collect()
}

/// Local IPv4 interface addresses with their prefix length, best effort.
/// Loopback is skipped; link-local (169.254/16) is skipped when another
/// interface exists (as the vendor does).
/// Hosts the OS has recently talked to on IPv4 (the ARP/neighbour table),
/// as control addresses. Finds units on link-local (169.254/16) networks that
/// are too large to sweep. Linux/Android via `/proc/net/arp`; empty elsewhere
/// or when the table is not readable.
pub fn neighbor_hosts() -> Vec<SocketAddr> {
    let Ok(text) = std::fs::read_to_string("/proc/net/arp") else {
        return Vec::new();
    };
    parse_arp_table(&text)
}

fn parse_arp_table(text: &str) -> Vec<SocketAddr> {
    let mut v: Vec<SocketAddr> = text
        .lines()
        .skip(1)
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let ip: Ipv4Addr = f.next()?.parse().ok()?;
            let _hw_type = f.next()?;
            let flags = u32::from_str_radix(f.next()?.trim_start_matches("0x"), 16).ok()?;
            // 0x2 = ATF_COM: the entry is complete (the host answered ARP).
            (flags & 0x2 != 0).then(|| SocketAddr::new(ip.into(), CONTROL_PORT))
        })
        .collect();
    v.sort();
    v.dedup();
    v
}

/// Container bridges, VM networks and tunnels never carry an amplifier;
/// sweeping them only delays the real LAN.
fn is_virtual_interface(name: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "docker",
        "podman",
        "veth",
        "br-",
        "virbr",
        "vboxnet",
        "vmnet",
        "cni",
        "flannel",
        "cali",
        "tun",
        "tap",
        "wg",
        "zt",
        "tailscale",
        "lxc",
        "lxd",
        "incus",
    ];
    PREFIXES.iter().any(|p| name.starts_with(p))
}

pub fn local_ipv4_subnets() -> Vec<(Ipv4Addr, u8)> {
    let Ok(ifs) = if_addrs::get_if_addrs() else {
        return Vec::new();
    };
    let mut v: Vec<(Ipv4Addr, u8)> = ifs
        .into_iter()
        .filter(|i| !i.is_loopback())
        .filter(|i| !is_virtual_interface(&i.name))
        .filter_map(|i| match i.addr {
            if_addrs::IfAddr::V4(a) => Some((a.ip, u32::from(a.netmask).leading_ones() as u8)),
            _ => None,
        })
        .collect();
    if v.iter().any(|(ip, _)| !ip.is_link_local()) {
        v.retain(|(ip, _)| !ip.is_link_local());
    }
    v.sort();
    v.dedup();
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_interfaces_skipped() {
        for n in [
            "docker0",
            "podman0",
            "veth12ab",
            "br-1234",
            "virbr0",
            "tailscale0",
            "wg0",
        ] {
            assert!(is_virtual_interface(n), "{n}");
        }
        for n in ["wlp128s20f3", "enp131s0", "eth0", "wlan0", "en0"] {
            assert!(!is_virtual_interface(n), "{n}");
        }
    }

    #[test]
    fn arp_table() {
        let t = "IP address       HW type     Flags       HW address            Mask     Device
169.254.37.127   0x1         0x2         b8:96:74:02:ed:8a     *        enp131s0
192.168.178.1    0x1         0x2         aa:bb:cc:dd:ee:ff     *        wlp128s20f3
192.168.178.9    0x1         0x0         00:00:00:00:00:00     *        wlp128s20f3
";
        let h = parse_arp_table(t);
        assert_eq!(
            h,
            vec![
                "169.254.37.127:50675".parse().unwrap(),
                "192.168.178.1:50675".parse().unwrap()
            ]
        );
    }

    #[test]
    fn subnet_hosts_24() {
        let h = subnet_hosts("192.168.1.77/24");
        assert_eq!(h.len(), 254);
        assert_eq!(h[0], "192.168.1.1:50675".parse().unwrap());
        assert_eq!(h[253], "192.168.1.254:50675".parse().unwrap());
        assert_eq!(subnet_hosts("10.0.0.5").len(), 254);
        assert_eq!(
            subnet_hosts("10.0.0.5/32"),
            vec!["10.0.0.5:50675".parse().unwrap()]
        );
        assert!(subnet_hosts("10.0.0.0/8").is_empty());
        assert!(subnet_hosts("nonsense").is_empty());
    }
}
