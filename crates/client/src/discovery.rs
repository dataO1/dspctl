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
const PROBE_CONCURRENCY: usize = 32;
/// Per-host probe timeout during [`discover`] (connect + reply).
const SCAN_PROBE_TIMEOUT: Duration = Duration::from_millis(800);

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
    let mut hosts = probe_hosts.to_vec();
    hosts.sort();
    hosts.dedup();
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
pub fn local_ipv4_subnets() -> Vec<(Ipv4Addr, u8)> {
    let Ok(ifs) = if_addrs::get_if_addrs() else {
        return Vec::new();
    };
    let mut v: Vec<(Ipv4Addr, u8)> = ifs
        .into_iter()
        .filter(|i| !i.is_loopback())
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
