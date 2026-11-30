use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    net::TcpStream,
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{CHUNK_SIZE, format_size, read_header, write_status, Status, safe_upload_path};

use self::reporter::speed_columns;

pub mod reporter;

pub const MAX_CONNECTIONS: usize = 10;

const RENDER_PERIOD: Duration = Duration::from_secs(1);
const SPEED_PERIOD: Duration = Duration::from_secs(3);
const FINISHED_TTL: Duration = Duration::from_secs(6);
const NONE: &str = "—";

struct Connection {
    peer: String,
    filename: String,
    declared_size: Option<u64>,
    started: Instant,
    bytes_received: AtomicU64
}

pub enum Outcome {
    Ok,
    Err(String),
}

pub struct Entry {
    conn: Arc<Connection>,
    outcome: Option<Outcome>,
    finished_at: Option<Instant>,
    last_tick_time: Instant,
    last_tick_bytes: u64,
    speeds: String,
}

pub struct Registry {
    entries: Mutex<BTreeMap<u64, Entry>>,
    next_id: AtomicU64,
    active_connections: AtomicUsize,
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}
impl Registry {
    pub fn new() -> Self {
        Registry {
            entries: Mutex::new(BTreeMap::new()),
            next_id: AtomicU64::new(0),
            active_connections: AtomicUsize::new(0),
        }
    }

    /// If thread dies holding the mutex, other threads continue to live
    pub fn lock(&self) -> MutexGuard<'_, BTreeMap<u64, Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn active(&self) -> usize {
        self.active_connections.load(Ordering::SeqCst)
    }

    fn insert(
        &self,
        peer: &str,
        filename: &str,
        declared_size: Option<u64>,
        outcome: Option<Outcome>,
    ) -> (u64, Arc<Connection>) {
        let now = Instant::now();
        let conn = Arc::new(Connection {
            peer: peer.to_string(),
            filename: filename.to_string(),
            declared_size,
            started: now,
            bytes_received: AtomicU64::new(0),
        });
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);

        self.active_connections.fetch_add(1, Ordering::SeqCst);

        self.lock().insert(
            id,
            Entry {
                conn: Arc::clone(&conn),
                finished_at: outcome.is_some().then_some(now),
                outcome,
                last_tick_time: now,
                last_tick_bytes: 0,
                speeds: speed_columns(NONE, NONE),
            },
        );
        (id, conn)
    }

    pub fn register(self: &Arc<Self>, peer: &str, filename: &str, declared_size: u64) -> Registration {
        let (id, conn) = self.insert(peer, filename, Some(declared_size), None);
        Registration {
            registry: Arc::clone(self),
            id,
            conn,
            outcome: None,
        }
    }

    pub fn record_failure(&self, peer: &str, error: String) {
        self.insert(peer, NONE, None, Some(Outcome::Err(error)));
    }
}

pub struct Registration {
    registry: Arc<Registry>,
    id: u64,
    conn: Arc<Connection>,
    outcome: Option<Outcome>,
}

impl Registration {
    pub fn add_bytes(&self, n: u64) {
        self.conn.bytes_received.fetch_add(n, Ordering::Relaxed);
    }

    pub fn bytes(&self) -> u64 {
        self.conn.bytes_received.load(Ordering::Relaxed)
    }

    pub fn complete(mut self, outcome: Outcome) {
        self.outcome = Some(outcome);
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let outcome = self
            .outcome
            .take()
            .unwrap_or_else(|| Outcome::Err("Failed to retreive outcome".to_string()));

        self.registry.active_connections.fetch_sub(1, Ordering::SeqCst);

        if let Some(entry) = self.registry.lock().get_mut(&self.id) {
            entry.outcome = Some(outcome);
            entry.finished_at = Some(Instant::now());
            entry.speeds = speed_columns(NONE, NONE);
        }
    }
}

pub fn refuse_client(mut stream: TcpStream) {
    let _ = write_status(&mut stream, Status::MaxConns);
}

pub fn handle_client(mut stream: TcpStream, uploads_dir: &Path, peer: &str, registry: &Arc<Registry>) {
    let (filepath, filesize) = match read_header(&mut stream) {
        Ok(header) => header,
        Err(e) => {
            registry.record_failure(peer, format!("Invalid header | {e}"));
            return;
        }
    };

    let registration = registry.register(peer, &filepath, filesize);

    let filedata = safe_upload_path(uploads_dir, &filepath)
        .ok_or(Status::UnsafePath)
        .and_then(|path| {
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir).map_err(|_| Status::ServerError)?;
            }
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .map_err(|e| match e.kind() {
                    io::ErrorKind::AlreadyExists => Status::FileExists,
                    _ => Status::ServerError,
                })?;
            Ok((path, file))
        });

    let (save_path, mut file) = match filedata {
        Ok(ready) => {
            if write_status(&mut stream, Status::Ready).is_err() {
                registration.complete(Outcome::Err("client disconnected before ack".to_string()));
                return;
            }
            ready
        }
        Err(s) => {
            let _ = write_status(&mut stream, s);
            registration.complete(Outcome::Err(s.message().to_string()));
            return;
        }
    };

    let result = receive_file(&mut stream, &mut file, filesize, &registration);
    let received = registration.bytes();
    let status = if !result.is_ok() {
        if received != filesize {
            Status::SizeMismatch
        } else {
            Status::ServerError
        }
    } else {
        Status::Ok
    };

    if !matches!(status, Status::Ok) {
        let _ = fs::remove_file(&save_path);
    }

    let mut outcome = match result {
        Ok(()) if matches!(status, Status::Ok) => Outcome::Ok,
        Ok(()) => Outcome::Err(format!(
            "size mismatch: received {}, expected {}",
            format_size(received as usize),
            format_size(filesize as usize)
        )),
        Err(e) => Outcome::Err(e.to_string()),
    };

    if let Err(e) = write_status(&mut stream, Status::Ok)
        && matches!(outcome, Outcome::Ok)
    {
        outcome = Outcome::Err(format!("File saved, failed to send status: {e}"));
    }

    registration.complete(outcome);
}

pub fn receive_file(
    stream: &mut TcpStream,
    file: &mut File,
    filesize: u64,
    registration: &Registration,
) -> io::Result<()> {
    let mut buf = [0u8; CHUNK_SIZE];
    let mut remaining = filesize;

    while remaining > 0 {
        let to_read = remaining.min(CHUNK_SIZE as u64) as usize;
        let n = stream.read(&mut buf[..to_read])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!(
                    "client closed connection, {} left",
                    format_size(remaining as usize)
                ),
            ));
        }
        file.write_all(&buf[..n])?;
        registration.add_bytes(n as u64);
        remaining -= n as u64;
    }

    file.flush()
}
