mod buffer;
mod dns;
mod logging;
mod protocol;

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4};
use std::time::{Duration, Instant};

use mio::net::{TcpListener, TcpStream};
use mio::{Events, Interest, Poll, Registry, Token};

use buffer::Buffer;
use dns::Resolver;
use protocol::Target;

const LISTENER: Token = Token(0);
const DNS: Token = Token(1);
const CONTROL_LIMIT: usize = 1024;
const SETUP_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

enum Phase {
    Greeting,
    Request,
    Resolving { port: u16 },
    Connecting { remote: Endpoint, deadline: Instant },
    Relay { remote: Endpoint },
    Closing,
}

struct Endpoint {
    socket: TcpStream,
    token: Token,
    interest: Option<Interest>,
    eof: bool,
    write_closed: bool,
}

impl Endpoint {
    fn new(socket: TcpStream, token: Token) -> io::Result<Self> {
        socket.set_nodelay(true)?;
        Ok(Self {
            socket,
            token,
            interest: None,
            eof: false,
            write_closed: false,
        })
    }

    fn sync(&mut self, registry: &Registry, read: bool, write: bool) -> io::Result<()> {
        let desired = match (read, write) {
            (true, true) => Some(Interest::READABLE | Interest::WRITABLE),
            (true, false) => Some(Interest::READABLE),
            (false, true) => Some(Interest::WRITABLE),
            (false, false) => None,
        };
        if self.interest == desired {
            return Ok(());
        }
        match (self.interest, desired) {
            (None, Some(interest)) => registry.register(&mut self.socket, self.token, interest)?,
            (Some(_), Some(interest)) => {
                registry.reregister(&mut self.socket, self.token, interest)?
            }
            (Some(_), None) => registry.deregister(&mut self.socket)?,
            (None, None) => (),
        }
        self.interest = desired;
        Ok(())
    }

    fn shutdown_write(&mut self) -> io::Result<()> {
        if !self.write_closed {
            self.socket.shutdown(Shutdown::Write)?;
            self.write_closed = true;
        }
        Ok(())
    }
}

struct Connection {
    id: usize,
    client: Endpoint,
    phase: Phase,
    control: Vec<u8>,
    upload: Buffer,
    download: Buffer,
    setup_deadline: Instant,
}

impl Connection {
    fn new(id: usize, socket: TcpStream) -> io::Result<Self> {
        Ok(Self {
            id,
            client: Endpoint::new(socket, client_token(id))?,
            phase: Phase::Greeting,
            control: Vec::with_capacity(CONTROL_LIMIT),
            upload: Buffer::new(),
            download: Buffer::new(),
            setup_deadline: Instant::now() + SETUP_TIMEOUT,
        })
    }

    fn on_event(
        &mut self,
        remote: bool,
        readable: bool,
        resolver: &mut Resolver,
    ) -> io::Result<()> {
        if remote && matches!(self.phase, Phase::Connecting { .. }) {
            self.finish_connect()?;
        }
        if !remote && readable && matches!(self.phase, Phase::Greeting | Phase::Request) {
            self.read_control(resolver)?;
        }
        self.flush()
    }

    fn read_control(&mut self, resolver: &mut Resolver) -> io::Result<()> {
        let mut bytes = [0; CONTROL_LIMIT];
        while matches!(self.phase, Phase::Greeting | Phase::Request) {
            let room = CONTROL_LIMIT - self.control.len();
            if room == 0 {
                self.fail(1);
                break;
            }
            match self.client.socket.read(&mut bytes[..room]) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(size) => {
                    self.control.extend_from_slice(&bytes[..size]);
                    self.parse_control(resolver);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn parse_control(&mut self, resolver: &mut Resolver) {
        if matches!(self.phase, Phase::Greeting) {
            let Some((accepted, consumed)) = protocol::greeting(&self.control) else {
                return;
            };
            self.control.drain(..consumed);
            self.download.append(&[5, if accepted { 0 } else { 0xff }]);
            self.phase = if accepted {
                Phase::Request
            } else {
                log::warn!("conn={} event=auth_rejected", self.id);
                Phase::Closing
            };
        }
        if !matches!(self.phase, Phase::Request) {
            return;
        }
        match protocol::request(&self.control) {
            Ok(Some((target, consumed))) => {
                self.upload.append(&self.control[consumed..]);
                self.control.clear();
                match target {
                    Target::Address(address) => self.connect(address),
                    Target::Domain { name, port } => {
                        self.phase = Phase::Resolving { port };
                        if resolver.start(self.id, &name).is_err() {
                            self.fail(4);
                        }
                    }
                }
            }
            Ok(None) => (),
            Err(code) => self.fail(code),
        }
    }

    fn connect(&mut self, address: SocketAddrV4) {
        log::info!("conn={} event=connecting remote={address}", self.id);
        let result = TcpStream::connect(address.into())
            .and_then(|socket| Endpoint::new(socket, remote_token(self.id)));
        match result {
            Ok(remote) => {
                self.phase = Phase::Connecting {
                    remote,
                    deadline: Instant::now() + CONNECT_TIMEOUT,
                };
            }
            Err(error) => self.fail_connect(&error),
        }
    }

    fn finish_connect(&mut self) -> io::Result<()> {
        let Phase::Connecting { remote, .. } = &self.phase else {
            return Ok(());
        };
        if let Some(error) = remote.socket.take_error()? {
            self.fail_connect(&error);
            return Ok(());
        }
        match remote.socket.peer_addr() {
            Ok(address) => {
                log::info!("conn={} event=connected remote={address}", self.id);
                let SocketAddr::V4(bound) = remote.socket.local_addr()? else {
                    return Err(io::Error::other("unexpected IPv6 socket"));
                };
                self.download.append(&protocol::reply(0, bound));
                if let Phase::Connecting { remote, .. } =
                    std::mem::replace(&mut self.phase, Phase::Closing)
                {
                    self.phase = Phase::Relay { remote };
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotConnected => (),
            Err(error) => self.fail_connect(&error),
        }
        Ok(())
    }

    fn resolved(&mut self, address: Option<Ipv4Addr>) {
        let Phase::Resolving { port } = self.phase else {
            return;
        };
        match address {
            Some(address) => self.connect(SocketAddrV4::new(address, port)),
            None => self.fail(4),
        }
    }

    fn fail_connect(&mut self, error: &io::Error) {
        log::warn!("conn={} event=connect_error error={error:?}", self.id);
        self.fail(connection_error(error));
    }

    fn fail(&mut self, code: u8) {
        log::warn!("conn={} event=request_failed rep={code:02x}", self.id);
        self.control.clear();
        self.download.append(&protocol::reply(
            code,
            SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0),
        ));
        self.phase = Phase::Closing;
    }

    fn flush(&mut self) -> io::Result<()> {
        self.download.write_to(&mut self.client.socket)?;
        if let Phase::Relay { remote } = &mut self.phase {
            pump(&mut self.client, remote, &mut self.upload)?;
            pump(remote, &mut self.client, &mut self.download)?;
        }
        Ok(())
    }

    fn is_finished(&self) -> bool {
        match &self.phase {
            Phase::Closing => self.download.is_empty(),
            Phase::Relay { remote } => {
                self.client.eof && remote.eof && self.upload.is_empty() && self.download.is_empty()
            }
            _ => false,
        }
    }

    fn sync(&mut self, registry: &Registry) -> io::Result<()> {
        let read_client = match self.phase {
            Phase::Greeting | Phase::Request => true,
            Phase::Relay { .. } => !self.client.eof && !self.upload.is_full(),
            _ => false,
        };
        self.client
            .sync(registry, read_client, !self.download.is_empty())?;
        match &mut self.phase {
            Phase::Connecting { remote, .. } => remote.sync(registry, false, true)?,
            Phase::Relay { remote } => remote.sync(
                registry,
                !remote.eof && !self.download.is_full(),
                !self.upload.is_empty(),
            )?,
            _ => (),
        }
        Ok(())
    }

    fn deadline(&self) -> Option<Instant> {
        match self.phase {
            Phase::Greeting | Phase::Request | Phase::Closing => Some(self.setup_deadline),
            Phase::Connecting { deadline, .. } => Some(deadline),
            _ => None,
        }
    }
}

fn pump(source: &mut Endpoint, target: &mut Endpoint, buffer: &mut Buffer) -> io::Result<()> {
    loop {
        if !source.eof {
            source.eof = buffer.read_from(&mut source.socket)?;
        }
        let filled = buffer.is_full();
        buffer.write_to(&mut target.socket)?;
        if source.eof {
            if buffer.is_empty() {
                target.shutdown_write()?;
            }
            return Ok(());
        }
        // A full read is not WouldBlock: drain again after making room, or the
        // edge-triggered selector may never notify us about the remaining bytes.
        if !filled || buffer.is_full() {
            return Ok(());
        }
    }
}

struct Proxy {
    poll: Poll,
    listener: TcpListener,
    resolver: Resolver,
    connections: HashMap<usize, Connection>,
    next_id: usize,
}

impl Proxy {
    fn new(port: u16, address: SocketAddrV4) -> io::Result<Self> {
        let poll = Poll::new()?;
        let mut listener =
            TcpListener::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port).into())?;
        poll.registry()
            .register(&mut listener, LISTENER, Interest::READABLE)?;
        let resolver = Resolver::new(poll.registry(), DNS, address)?;
        log::info!(
            "event=listening address={} resolver={address}",
            listener.local_addr()?
        );
        Ok(Self {
            poll,
            listener,
            resolver,
            connections: HashMap::new(),
            next_id: 0,
        })
    }

    fn run(&mut self) -> io::Result<()> {
        let mut events = Events::with_capacity(1024);
        loop {
            match self.poll.poll(&mut events, self.timeout()) {
                Ok(()) => (),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
            let mut completed = Vec::new();
            for event in events.iter() {
                match event.token() {
                    LISTENER => self.accept()?,
                    DNS => {
                        if event.is_readable() || event.is_error() {
                            self.resolver.receive(&mut completed);
                        }
                    }
                    Token(token) => {
                        let id = (token - 2) / 2;
                        let remote = token % 2 == 1;
                        let readable =
                            event.is_readable() || event.is_read_closed() || event.is_error();
                        if let Some(mut connection) = self.connections.remove(&id) {
                            let result = connection.on_event(remote, readable, &mut self.resolver);
                            self.retain(connection, result);
                        }
                    }
                }
            }
            self.resolver.expire(Instant::now(), &mut completed);
            self.resolver.flush(&mut completed);
            for (id, address) in completed {
                self.complete_dns(id, address);
            }
            self.expire_connections();
            self.resolver.sync_interest(self.poll.registry(), DNS)?;
        }
    }

    fn accept(&mut self) -> io::Result<()> {
        loop {
            match self.listener.accept() {
                Ok((socket, peer)) => {
                    let id = self.next_id;
                    self.next_id = self
                        .next_id
                        .checked_add(1)
                        .filter(|id| *id < (usize::MAX - 3) / 2)
                        .ok_or_else(|| io::Error::other("connection token space exhausted"))?;
                    log::info!("conn={id} event=accepted peer={peer}");
                    match Connection::new(id, socket) {
                        Ok(connection) => self.retain(connection, Ok(())),
                        Err(error) => {
                            log::warn!("conn={id} event=closed reason=init_error error={error:?}")
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::ConnectionAborted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn retain(&mut self, mut connection: Connection, result: io::Result<()>) {
        let result = result.and_then(|()| {
            if connection.is_finished() {
                Ok(())
            } else {
                connection.sync(self.poll.registry())
            }
        });
        match result {
            Err(error) => log::warn!(
                "conn={} event=closed reason=io_error error={error:?}",
                connection.id
            ),
            Ok(()) if connection.is_finished() => {
                log::info!("conn={} event=closed reason=finished", connection.id);
            }
            Ok(()) => {
                self.connections.insert(connection.id, connection);
                return;
            }
        }
        self.resolver.cancel(connection.id);
    }

    fn complete_dns(&mut self, id: usize, address: Option<Ipv4Addr>) {
        if let Some(mut connection) = self.connections.remove(&id) {
            connection.resolved(address);
            let result = connection.flush();
            self.retain(connection, result);
        }
    }

    fn expire_connections(&mut self) {
        let now = Instant::now();
        let expired: Vec<_> = self
            .connections
            .iter()
            .filter_map(|(&id, connection)| {
                connection
                    .deadline()
                    .filter(|deadline| *deadline <= now)
                    .map(|_| id)
            })
            .collect();
        for id in expired {
            if let Some(mut connection) = self.connections.remove(&id) {
                if matches!(connection.phase, Phase::Connecting { .. }) {
                    log::warn!("conn={id} event=connect_timeout");
                    connection.fail(4);
                    connection.setup_deadline = now + SETUP_TIMEOUT;
                    let result = connection.flush();
                    self.retain(connection, result);
                } else {
                    log::warn!("conn={id} event=closed reason=setup_timeout");
                    self.resolver.cancel(id);
                }
            }
        }
    }

    fn timeout(&self) -> Option<Duration> {
        self.connections
            .values()
            .filter_map(Connection::deadline)
            .chain(self.resolver.deadline())
            .min()
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
    }
}

fn client_token(id: usize) -> Token {
    Token(2 + id * 2)
}
fn remote_token(id: usize) -> Token {
    Token(3 + id * 2)
}

fn connection_error(error: &io::Error) -> u8 {
    match error.kind() {
        io::ErrorKind::PermissionDenied => 2,
        io::ErrorKind::NetworkUnreachable => 3,
        io::ErrorKind::HostUnreachable | io::ErrorKind::AddrNotAvailable => 4,
        io::ErrorKind::ConnectionRefused => 5,
        io::ErrorKind::TimedOut => 6,
        _ => 1,
    }
}

pub fn run_from_args(args: impl IntoIterator<Item = String>) -> io::Result<()> {
    let mut args = args.into_iter();
    let program = args.next().unwrap_or_else(|| "socks-proxy".into());
    let usage = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("usage: {program} PORT [IPv4:PORT]"),
        )
    };
    let port = args
        .next()
        .ok_or_else(usage)?
        .parse::<u16>()
        .map_err(|_| usage())?;
    let resolver = match args.next() {
        Some(address) => address.parse::<SocketAddrV4>().map_err(|_| usage())?,
        None => system_resolver()?,
    };
    if args.next().is_some() {
        return Err(usage());
    }
    logging::init()?;
    Proxy::new(port, resolver)?.run()
}

fn system_resolver() -> io::Result<SocketAddrV4> {
    let contents = fs::read_to_string("/etc/resolv.conf")?;
    let address = contents.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        if words.next() != Some("nameserver") {
            return None;
        }
        words.next()?.parse::<Ipv4Addr>().ok()
    });
    address
        .map(|address| SocketAddrV4::new(address, 53))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "no IPv4 nameserver in /etc/resolv.conf; pass IPv4:PORT explicitly",
            )
        })
}
