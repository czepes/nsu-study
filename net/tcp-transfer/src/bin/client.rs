use std::{
    env,
    fs::File,
    io::{self, Read, Write},
    net::TcpStream,
    path::Path,
    process,
};
use tcp_transfer::{CHUNK_SIZE, Status, format_size, read_status, write_header};

fn main() {
    let mut args = env::args();

    let (_, filepath, host, port) = match (args.next(), args.next(), args.next(), args.next()) {
        (Some(c), Some(f), Some(h), Some(p)) => (c, f, h, p),
        (Some(c), _, _, _) => {
            eprintln!("Usage: {c} <./filepath> <host> <port>");
            process::exit(1);
        }
        _ => {
            eprintln!("Usage: client <./filepath> <host> <port>");
            process::exit(1);
        }
    };

    if let Err(err) = run(&filepath, &host, &port) {
        eprintln!("Transfer failed: {err}");
        process::exit(1);
    }
}

fn run(filepath: &str, host: &str, port: &str) -> io::Result<()> {
    let filepath = Path::new(filepath);

    if filepath.is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Transfering symlinks are not supported",
        ));
    }

    let filepath = filepath.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Failed to retrieve filepath from {filepath:?}"),
        )
    })?;

    let mut file = File::open(filepath)?;
    let filesize = file.metadata()?.len();

    let port: u16 = port.parse().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Failed to parse port {port}"),
        )
    })?;
    let mut stream = TcpStream::connect((host, port))?;

    println!(
        "Sending '{filepath}' ({}) to {host}:{port} ...",
        format_size(filesize as usize)
    );

    write_header(&mut stream, filepath, filesize)?;

    match read_status(&mut stream)? {
        Status::Ready => {}
        rejected => {
            return Err(io::Error::other(format!(
                "rejected: {}",
                rejected.message()
            )));
        }
    }

    let mut buf = [0u8; CHUNK_SIZE];
    loop {
        let have_read = file.read(&mut buf)?;
        if have_read == 0 {
            break;
        }
        stream.write_all(&buf[..have_read])?;
    }

    // Blocked by TCP until server recieves all data
    let status = read_status(&mut stream)?;
    println!("{status:?}: {}", status.message());
    Ok(())
}
