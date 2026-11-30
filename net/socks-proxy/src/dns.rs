use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::{Duration, Instant};

use mio::net::UdpSocket;
use mio::{Interest, Registry, Token};

pub const TIMEOUT: Duration = Duration::from_secs(1);
const ATTEMPTS: u8 = 3;

struct Query {
    owner: usize,
    packet: Vec<u8>,
    attempts: u8,
    deadline: Instant,
    queued: bool,
}

pub struct Resolver {
    socket: UdpSocket,
    address: SocketAddrV4,
    pending: HashMap<u16, Query>,
    queue: VecDeque<u16>,
    next_id: u16,
    interest: Interest,
}

pub type Completion = (usize, Option<Ipv4Addr>);

impl Resolver {
    pub fn new(registry: &Registry, token: Token, address: SocketAddrV4) -> io::Result<Self> {
        let mut socket = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into())?;
        registry.register(&mut socket, token, Interest::READABLE)?;
        Ok(Self {
            socket,
            address,
            pending: HashMap::new(),
            queue: VecDeque::new(),
            next_id: 0,
            interest: Interest::READABLE,
        })
    }

    pub fn start(&mut self, owner: usize, name: &str) -> Result<(), ()> {
        let id = self.allocate_id().ok_or(())?;
        let packet = build_query(id, name)?;
        log::info!(
            "conn={owner} event=dns_start query={id} name={name:?} resolver={}",
            self.address
        );
        self.pending.insert(
            id,
            Query {
                owner,
                packet,
                attempts: 1,
                deadline: Instant::now() + TIMEOUT,
                queued: true,
            },
        );
        self.queue.push_back(id);
        Ok(())
    }

    fn allocate_id(&mut self) -> Option<u16> {
        for _ in 0..=u16::MAX {
            self.next_id = self.next_id.wrapping_add(1);
            if !self.pending.contains_key(&self.next_id) {
                return Some(self.next_id);
            }
        }
        None
    }

    pub fn cancel(&mut self, owner: usize) {
        self.pending.retain(|_, query| query.owner != owner);
        self.queue.retain(|id| self.pending.contains_key(id));
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.pending.values().map(|query| query.deadline).min()
    }

    pub fn expire(&mut self, now: Instant, completed: &mut Vec<Completion>) {
        self.pending.retain(|id, query| {
            if query.deadline > now {
                return true;
            }
            if query.attempts == ATTEMPTS {
                log::warn!(
                    "conn={} event=dns_timeout query={id} attempts={ATTEMPTS}",
                    query.owner
                );
                completed.push((query.owner, None));
                return false;
            }
            query.attempts += 1;
            query.deadline = now + TIMEOUT;
            if !query.queued {
                query.queued = true;
                self.queue.push_back(*id);
            }
            true
        });
        self.queue.retain(|id| self.pending.contains_key(id));
    }

    pub fn flush(&mut self, completed: &mut Vec<Completion>) {
        while let Some(&id) = self.queue.front() {
            let Some(query) = self.pending.get_mut(&id) else {
                self.queue.pop_front();
                continue;
            };
            match self.socket.send_to(&query.packet, self.address.into()) {
                Ok(size) if size == query.packet.len() => {
                    log::info!(
                        "conn={} event=dns_send query={id} attempt={}/{ATTEMPTS}",
                        query.owner,
                        query.attempts
                    );
                    query.queued = false;
                    self.queue.pop_front();
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => {
                    log::warn!(
                        "conn={} event=dns_send_error query={id} result={result:?}",
                        query.owner
                    );
                    completed.push((query.owner, None));
                    self.pending.remove(&id);
                    self.queue.pop_front();
                }
            }
        }
    }

    pub fn receive(&mut self, completed: &mut Vec<Completion>) {
        let mut packet = [0; 65535];
        loop {
            match self.socket.recv_from(&mut packet) {
                Ok((size, source)) if source == self.address.into() && size >= 12 => {
                    let id = u16::from_be_bytes([packet[0], packet[1]]);
                    if let Some(query) = self.pending.get(&id) {
                        let response = &packet[..size];
                        if !matches_question(response, &query.packet) {
                            log::debug!(
                                "conn={} event=dns_ignored query={id} reason=question",
                                query.owner
                            );
                            continue;
                        }
                        let address = parse_answer(response).ok();
                        log::info!(
                            "conn={} event=dns_answer query={id} address={address:?} rcode={} truncated={}",
                            query.owner,
                            response[3] & 0x0f,
                            response[2] & 2 != 0
                        );
                        completed.push((query.owner, address));
                        self.pending.remove(&id);
                    }
                }
                Ok((size, source)) => log::debug!("event=dns_ignored source={source} size={size}"),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => {
                    log::warn!("event=dns_receive_error error={error:?}");
                    break;
                }
            }
        }
        self.queue.retain(|id| self.pending.contains_key(id));
    }

    pub fn sync_interest(&mut self, registry: &Registry, token: Token) -> io::Result<()> {
        let interest = if self.queue.is_empty() {
            Interest::READABLE
        } else {
            Interest::READABLE | Interest::WRITABLE
        };
        if self.interest != interest {
            registry.reregister(&mut self.socket, token, interest)?;
            self.interest = interest;
        }
        Ok(())
    }
}

fn build_query(id: u16, name: &str) -> Result<Vec<u8>, ()> {
    let name = name.strip_suffix('.').unwrap_or(name);
    if name.is_empty() || name.len() > 253 || !name.is_ascii() {
        return Err(());
    }
    let mut packet = Vec::with_capacity(name.len() + 18);
    packet.extend_from_slice(&id.to_be_bytes());
    packet.extend_from_slice(&[1, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in name.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(());
        }
        packet.push(label.len() as u8);
        packet.extend_from_slice(label.as_bytes());
    }
    packet.extend_from_slice(&[0, 0, 1, 0, 1]);
    Ok(packet)
}

fn matches_question(response: &[u8], query: &[u8]) -> bool {
    if response.len() < 12 || response[2] & 0xf8 != 0x80 || response[4..6] != [0, 1] {
        return false;
    }
    let mut offset = 12;
    let Ok(name) = read_name(response, &mut offset) else {
        return false;
    };
    let mut query_offset = 12;
    let Ok(expected) = read_name(query, &mut query_offset) else {
        return false;
    };
    name == expected && response.get(offset..offset + 4) == Some(&[0, 1, 0, 1])
}

#[derive(Debug)]
enum Record {
    Address(Ipv4Addr),
    Alias(Vec<u8>),
}

fn parse_answer(packet: &[u8]) -> Result<Ipv4Addr, ()> {
    if packet.len() < 12 || packet[3] & 0x0f != 0 {
        return Err(());
    }
    let mut offset = 12;
    let question = read_name(packet, &mut offset)?;
    offset = offset.checked_add(4).ok_or(())?;
    let count = u16::from_be_bytes([packet[6], packet[7]]);
    let mut records = Vec::new();
    for _ in 0..count {
        let Ok(record) = read_record(packet, &mut offset) else {
            break;
        };
        if let Some(record) = record {
            records.push(record);
        }
    }
    let mut name = &question;
    for _ in 0..=records.len() {
        if let Some(address) = records.iter().find_map(|(owner, record)| match record {
            Record::Address(address) if owner == name => Some(*address),
            _ => None,
        }) {
            return Ok(address);
        }
        name = records
            .iter()
            .find_map(|(owner, record)| match record {
                Record::Alias(alias) if owner == name => Some(alias),
                _ => None,
            })
            .ok_or(())?;
    }
    Err(())
}

fn read_record(packet: &[u8], offset: &mut usize) -> Result<Option<(Vec<u8>, Record)>, ()> {
    let owner = read_name(packet, offset)?;
    let header = packet.get(*offset..*offset + 10).ok_or(())?;
    let kind = u16::from_be_bytes([header[0], header[1]]);
    let class = u16::from_be_bytes([header[2], header[3]]);
    let length = u16::from_be_bytes([header[8], header[9]]) as usize;
    *offset += 10;
    let data = packet.get(*offset..*offset + length).ok_or(())?;
    let record = match (kind, class, data) {
        (1, 1, [a, b, c, d]) => Some(Record::Address(Ipv4Addr::new(*a, *b, *c, *d))),
        (5, 1, _) => {
            let mut end = *offset;
            let alias = read_name(packet, &mut end)?;
            if end != *offset + length {
                return Err(());
            }
            Some(Record::Alias(alias))
        }
        _ => None,
    };
    *offset += length;
    Ok(record.map(|record| (owner, record)))
}

fn read_name(packet: &[u8], offset: &mut usize) -> Result<Vec<u8>, ()> {
    let mut position = *offset;
    let mut jumped = false;
    let mut name = Vec::new();
    for _ in 0..128 {
        let length = *packet.get(position).ok_or(())?;
        if length & 0xc0 == 0xc0 {
            let low = *packet.get(position + 1).ok_or(())?;
            let target = (((length & 0x3f) as usize) << 8) | low as usize;
            if target >= position {
                return Err(());
            }
            if !jumped {
                *offset = position + 2;
                jumped = true;
            }
            position = target;
            continue;
        }
        if length & 0xc0 != 0 {
            return Err(());
        }
        position += 1;
        name.push(length);
        if length == 0 {
            if !jumped {
                *offset = position;
            }
            return Ok(name);
        }
        let label = packet.get(position..position + length as usize).ok_or(())?;
        name.extend(label.iter().map(u8::to_ascii_lowercase));
        if name.len() >= 255 {
            return Err(());
        }
        position += length as usize;
    }
    Err(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer() -> Vec<u8> {
        let mut packet = build_query(0x1234, "example.com").unwrap();
        packet[2..4].copy_from_slice(&[0x81, 0x80]);
        packet[7] = 1;
        packet.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 93, 184, 216, 34]);
        packet
    }

    #[test]
    fn builds_dns_query_for_a_record() {
        let query = build_query(0x1234, "example.com").unwrap();
        assert_eq!(&query[0..2], &[0x12, 0x34]);
        assert_eq!(&query[2..12], &[1, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&query[12..], b"\x07example\x03com\x00\x00\x01\x00\x01");
        assert_eq!(query, build_query(0x1234, "example.com.").unwrap());
    }

    #[test]
    fn parses_dns_a_answer() {
        let packet = answer();
        assert!(matches_question(
            &packet,
            &build_query(0x1234, "example.com").unwrap()
        ));
        assert_eq!(parse_answer(&packet), Ok(Ipv4Addr::new(93, 184, 216, 34)));
    }

    #[test]
    fn rejects_responses_with_wrong_flags_or_question_count() {
        let query = build_query(0x1234, "example.com").unwrap();
        for flags in [0x01, 0x89, 0xf9] {
            let mut packet = answer();
            packet[2] = flags;
            assert!(!matches_question(&packet, &query));
        }
        for count in [0u16, 2, 257] {
            let mut packet = answer();
            packet[4..6].copy_from_slice(&count.to_be_bytes());
            assert!(!matches_question(&packet, &query));
        }
    }

    #[test]
    fn rejects_malformed_names_and_questions() {
        let mut offset = 0;
        assert!(read_name(&[0xc0, 0], &mut offset).is_err());
        assert!(read_name(&[64, 0], &mut offset).is_err());
        assert!(read_name(&[3, b'a'], &mut offset).is_err());
        assert!(!matches_question(
            &answer(),
            &build_query(1, "other.test").unwrap()
        ));
        assert!(build_query(0, "a..b").is_err());
        assert!(build_query(0, &"a".repeat(64)).is_err());
    }

    #[test]
    fn follows_cname_and_accepts_usable_truncated_answer() {
        let mut packet = build_query(1, "example.com").unwrap();
        packet[2..4].copy_from_slice(&[0x83, 0x80]);
        packet[7] = 3;
        packet.extend_from_slice(
            b"\xc0\x0c\x00\x05\x00\x01\x00\x00\x00\x01\x00\x08\x05alias\xc0\x14",
        );
        packet.extend_from_slice(
            b"\x05alias\xc0\x14\x00\x01\x00\x01\x00\x00\x00\x01\x00\x04\x7f\x00\x00\x01",
        );
        assert_eq!(parse_answer(&packet), Ok(Ipv4Addr::LOCALHOST));
    }

    #[test]
    fn sends_exactly_three_queries_and_completes_timeout() {
        let poll = mio::Poll::new().unwrap();
        let receiver = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        receiver.set_nonblocking(true).unwrap();
        let std::net::SocketAddr::V4(address) = receiver.local_addr().unwrap() else {
            unreachable!()
        };
        let mut resolver = Resolver::new(poll.registry(), Token(0), address).unwrap();
        resolver.start(42, "example.test").unwrap();
        let mut completed = Vec::new();
        let mut packet = [0; 512];
        for attempt in 0..3 {
            resolver.flush(&mut completed);
            assert!(completed.is_empty());
            let (size, _) = receiver.recv_from(&mut packet).unwrap();
            assert_eq!(
                &packet[12..size],
                b"\x07example\x04test\x00\x00\x01\x00\x01"
            );
            resolver.expire(resolver.deadline().unwrap(), &mut completed);
            if attempt < 2 {
                assert!(completed.is_empty());
            }
        }
        assert_eq!(completed, vec![(42, None)]);
        resolver.flush(&mut completed);
        assert_eq!(
            receiver.recv_from(&mut packet).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(resolver.deadline().is_none());
    }

    #[test]
    fn cancelling_query_prevents_retries() {
        let poll = mio::Poll::new().unwrap();
        let receiver = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        receiver.set_nonblocking(true).unwrap();
        let std::net::SocketAddr::V4(address) = receiver.local_addr().unwrap() else {
            unreachable!()
        };
        let mut resolver = Resolver::new(poll.registry(), Token(0), address).unwrap();
        resolver.start(7, "cancel.test").unwrap();
        let mut completed = Vec::new();
        resolver.cancel(7);
        resolver.expire(Instant::now() + TIMEOUT * 10, &mut completed);
        resolver.flush(&mut completed);
        assert!(completed.is_empty());
        assert!(resolver.deadline().is_none());
        assert_eq!(
            receiver.recv_from(&mut [0; 512]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn truncated_and_random_packets_never_panic() {
        let packet = answer();
        for end in 0..packet.len() {
            assert!(parse_answer(&packet[..end]).is_err());
        }
        for byte in 0..=255 {
            let packet = [byte; 512];
            let _ = matches_question(&packet, &build_query(0, "example.test").unwrap());
            let _ = parse_answer(&packet);
        }
    }

    #[test]
    fn rejects_negative_empty_and_unrelated_answers() {
        let mut packet = answer();
        packet[3] = 0x83;
        assert!(parse_answer(&packet).is_err());
        packet[3] = 0x80;
        packet[7] = 0;
        assert!(parse_answer(&packet).is_err());
        packet[7] = 1;
        let answer_start = build_query(0, "example.com").unwrap().len();
        packet[answer_start + 1] = 20;
        assert!(parse_answer(&packet).is_err());
    }
}
