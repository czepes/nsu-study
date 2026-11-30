use std::{
    io::{self, Read, Write},
    net::TcpStream,
    path::{Component, Path, PathBuf},
};

pub mod server;

pub const MAX_PATH_LEN: usize = 4096;

pub const KB: usize = 1024;
pub const CHUNK_SIZE: usize = 256 * KB;
pub const SIZE_UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];

pub const STATUS_OK: u8 = 1;
pub const STATUS_FAIL: u8 = 0;

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    Ready = 0,
    Ok = 1,
    FileExists = 2,
    UnsafePath = 3,
    SizeMismatch = 4,
    ServerError = 5,
    MaxConns = 6,
}
impl Status {
    pub fn message(self) -> &'static str {
        match self {
            Status::Ready => "ready to start transfer",
            Status::Ok => "transfer succeded",
            Status::FileExists => "file with this name already exists",
            Status::UnsafePath => "file path is not allowed",
            Status::SizeMismatch => "received size doesn't match the declared size",
            Status::ServerError => "server failed to store the file",
            Status::MaxConns => "server reached maximum number of clients; try again later",
        }
    }
}
impl TryFrom<u8> for Status {
    type Error = String;

    fn try_from(v: u8) -> Result<Self, Self::Error> {
        match v {
            x if x == Status::Ready as u8 => Ok(Status::Ready),
            x if x == Status::Ok as u8 => Ok(Status::Ok),
            x if x == Status::FileExists as u8 => Ok(Status::FileExists),
            x if x == Status::UnsafePath as u8 => Ok(Status::UnsafePath),
            x if x == Status::SizeMismatch as u8 => Ok(Status::SizeMismatch),
            x if x == Status::ServerError as u8 => Ok(Status::ServerError),
            x if x == Status::MaxConns as u8 => Ok(Status::MaxConns),
            _ => Err(format!("invalid status = {v}")),
        }
    }
}

pub fn write_header(stream: &mut TcpStream, filepath: &str, filesize: u64) -> io::Result<()> {
    let as_bytes = filepath.as_bytes();

    if as_bytes.len() > MAX_PATH_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("filename is longer than {MAX_PATH_LEN} bytes"),
        ));
    }

    stream.write_all(&(as_bytes.len() as u32).to_be_bytes())?;
    stream.write_all(as_bytes)?;
    stream.write_all(&filesize.to_be_bytes())?;

    Ok(())
}

pub fn read_header(stream: &mut TcpStream) -> io::Result<(String, u64)> {
    let mut path_len = [0u8; 4];
    stream.read_exact(&mut path_len)?;
    let path_len = u32::from_be_bytes(path_len) as usize;

    if path_len == 0 || path_len > MAX_PATH_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Invalid length of filename: {path_len}"),
        ));
    }

    let mut filepath = vec![0u8; path_len];
    stream.read_exact(&mut filepath)?;
    let filepath = String::from_utf8(filepath)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Filename is not in UTF-8"))?;

    let mut filesize = [0u8; 8];
    stream.read_exact(&mut filesize)?;
    let filesize = u64::from_be_bytes(filesize);

    Ok((filepath, filesize))
}

pub fn write_status(stream: &mut TcpStream, status: Status) -> io::Result<()> {
    stream.write_all(&[status as u8])
}

pub fn read_status(stream: &mut TcpStream) -> io::Result<Status> {
    let mut status = [0u8; 1];
    stream.read_exact(&mut status)?;
    Status::try_from(u8::from_be_bytes(status)).map_err(io::Error::other)
}

pub fn safe_upload_path(uploads_dir: &Path, filepath: &str) -> Option<PathBuf> {
    let filepath = Path::new(filepath);

    if filepath.file_name()?.is_empty() {
        return None;
    }

    let mut safe_path = PathBuf::from(uploads_dir);

    let mut path_depth = 0u16;
    for component in filepath.components() {
        match component {
            Component::CurDir => continue,
            Component::ParentDir if path_depth == 0 => continue,
            Component::ParentDir => {
                path_depth -= 1;
                safe_path.pop();
            }
            Component::Normal(entry) => {
                safe_path.push(entry);
                path_depth += 1;
            }
            Component::RootDir | Component::Prefix(_) => {}
        }
    }

    Some(safe_path)
}

fn format_bytes(bytes: f64, precision: Option<usize>) -> String {
    let mut value = bytes;
    let mut unit = 0;
    while value > 1024.0 && unit < SIZE_UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    match precision {
        Some(p) => format!("{value:.p$} {}", SIZE_UNITS[unit]),
        None => format!("{value} {}", SIZE_UNITS[unit]),
    }
}

pub fn format_size(bytes: usize) -> String {
    format_bytes(bytes as f64, Some(2))
}

pub fn format_speed(bytes_per_sec: f64) -> String {
   format_bytes(bytes_per_sec, Some(2)) + "/s"
}
