use network_interface::{Addr, NetworkInterface, NetworkInterfaceConfig};
use socket2::{Domain, Protocol, Socket, Type};
use uuid::Uuid;

use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, UdpSocket};
use std::process;
use std::time::{Duration, Instant};

const DEFAULT_PORT: u16 = 12345;
const ANNOUNCE_PERIOD: Duration = Duration::from_millis(300);
const PEER_TIMEOUT: Duration = Duration::from_millis(1000);
const RECV_TIMEOUT: Duration = Duration::from_millis(100);
const MAGIC: &str = "ALIVE-COPY:";
const KB: usize = 1024;

struct Args {
    group: IpAddr,
    port: u16,
    iface: u32,
}

struct Peer {
    ip: IpAddr,
    last_seen: Instant,
}

fn main() {
    let args = parse_args().unwrap_or_else(|e| {
        eprintln!("Failed to parse arguments: {e}\n");
        eprintln!("Usage: lan-discovery <interface-index> <multicast-address> [port]");
        eprintln!("Example:      lan-discovery 0 225.0.0.1 {DEFAULT_PORT}");
        eprintln!("              lan-discovery 0 ff01::1234 {DEFAULT_PORT}");
        process::exit(1);
    });

    let socket = create_socket(&args).unwrap_or_else(|e| {
        eprintln!("Failed to open socket: {e}");
        process::exit(1);
    });

    let self_id = Uuid::new_v4();
    let announce = format!("{MAGIC}{self_id}");

    let dest: SocketAddr = match args.group {
        IpAddr::V4(g) => SocketAddr::V4(SocketAddrV4::new(g, args.port)),
        IpAddr::V6(g) => SocketAddr::V6(SocketAddrV6::new(g, args.port, 0, args.iface)),
    };

    print_self(self_id, &args);

    let mut peers: HashMap<Uuid, Peer> = HashMap::new();
    let mut buf = [0; KB];
    let mut last_announce = Instant::now() - ANNOUNCE_PERIOD;
    let mut changed = true;

    loop {
        if last_announce.elapsed() >= ANNOUNCE_PERIOD {
            if let Err(err) = socket.send_to(announce.as_bytes(), dest) {
                eprintln!("Failed to send announcement: {err}");
            }
            last_announce = Instant::now();
        }

        match socket.recv_from(&mut buf) {
            Ok((n, src)) => {
                match parse_message(&buf[..n]) {
                    // Ignore self-sent message
                    // Some(src_id) if src_id == self_id => {}
                    Some(src_id) => {
                        let ip = src.ip();
                        match peers.get_mut(&src_id) {
                            Some(peer) => {
                                peer.ip = ip;
                                peer.last_seen = Instant::now();
                            }
                            None => {
                                peers.insert(
                                    src_id,
                                    Peer {
                                        ip,
                                        last_seen: Instant::now(),
                                    },
                                );
                                changed = true;
                            }
                        }
                    }
                    None => {
                        eprintln!("Failed to parse message from {}", src.ip());
                    }
                }
            }
            // Receive timeout => continue to listen
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {}
            Err(e) => eprintln!("Failed to receive announcement: {e}"),
        }

        // Remove silent peers
        let before = peers.len();
        peers.retain(|_, p| p.last_seen.elapsed() < PEER_TIMEOUT);
        if peers.len() != before {
            changed = true;
        }

        if changed {
            print_info(self_id, &args, &peers);
            changed = false;
        }
    }
}

fn parse_args() -> Result<Args, String> {
    let mut it = std::env::args().skip(1);

    let iface = it.next().ok_or("interface index is missing")?;
    let iface = iface
        .parse()
        .map_err(|_| format!("'{iface}' is not a valid network interface index"))?;

    let group = it.next().ok_or("multicast group address is missing")?;
    let group: IpAddr = group
        .parse()
        .map_err(|_| format!("'{group}' is not a valid IP-address"))?;
    if !group.is_multicast() {
        return Err(format!("{group} is not a valid multicast group address"));
    }

    let port = match it.next() {
        Some(s) => s
            .parse()
            .map_err(|_| format!("'{s}' is not a valid port"))?,
        None => DEFAULT_PORT,
    };

    Ok(Args { group, port, iface })
}

fn create_socket(args: &Args) -> std::io::Result<UdpSocket> {
    let domain = if args.group.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let socket = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;

    let bind_addr: SocketAddr = match args.group {
        IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), args.port),
        IpAddr::V6(_) => {
            socket.set_only_v6(true)?;
            SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), args.port)
        }
    };

    socket.set_reuse_address(true)?;
    socket.bind(&bind_addr.into())?;

    match args.group {
        IpAddr::V4(group) => {
            socket.join_multicast_v4(&group, &Ipv4Addr::UNSPECIFIED)?;
            let if_addr = if args.iface != 0 {
                ipv4_if_addr(args.iface)?
            } else {
                Ipv4Addr::UNSPECIFIED
            };
            socket.set_multicast_if_v4(&if_addr)?;
            socket.set_multicast_loop_v4(true)?;
            socket.set_multicast_all_v4(false)?;
        }
        IpAddr::V6(group) => {
            socket.join_multicast_v6(&group, args.iface)?;
            socket.set_multicast_if_v6(args.iface)?;
            socket.set_multicast_loop_v6(true)?;
            socket.set_multicast_all_v6(false)?;
        }
    }

    socket.set_read_timeout(Some(RECV_TIMEOUT))?;
    Ok(socket.into())
}

fn ipv4_if_addr(index: u32) -> io::Result<Ipv4Addr> {
    let interfaces = NetworkInterface::show().map_err(|e| io::Error::other(e.to_string()))?;

    interfaces
        .into_iter()
        .find(|iface| iface.index == index)
        .and_then(|iface| {
            iface.addr.into_iter().find_map(|addr| match addr {
                Addr::V4(v4) => Some(v4.ip),
                _ => None,
            })
        })
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("Faield to find IPv4 address for interface {index}"),
            )
        })
}

fn parse_message(bytes: &[u8]) -> Option<Uuid> {
    let message = str::from_utf8(bytes).ok()?;
    message.strip_prefix(MAGIC)?.trim().parse().ok()
}

fn print_info(id: Uuid, args: &Args, peers: &HashMap<Uuid, Peer>) {
    if clearscreen::clear().is_ok() {
        print_self(id, args);
    }
    print_peers(peers);
}

fn print_self(id: Uuid, args: &Args) {
    println!(
        "If {}, Group {}, port {}, protocol {}",
        args.iface,
        args.group,
        args.port,
        if args.group.is_ipv4() { "IPv4" } else { "IPv6" }
    );
    println!("UUID: {id}");
}

fn print_peers(peers: &HashMap<Uuid, Peer>) {
    let ip_len = peers
        .values()
        .map(|peer| peer.ip.to_string().len())
        .max()
        .unwrap_or(16);

    println!("{:2} | {:ip_len$} | {:36}", "No", "IP", "UUID");

    if peers.is_empty() {
        println!("  (other copies not found)");
        return;
    }

    for (i, (id, peer)) in (1..).zip(peers) {
        println!("{i:2} | {:ip_len$} | {id:36}", peer.ip);
    }
}
