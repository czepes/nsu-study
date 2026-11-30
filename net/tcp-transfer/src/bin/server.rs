use std::{
    env,
    fs,
    net::{TcpListener},
    path::{self, Path, PathBuf},
    process,
    sync::Arc,
};

use tcp_transfer::server::{MAX_CONNECTIONS, Registry, refuse_client, handle_client, reporter::run_reporter};

fn main() {
    let mut args = env::args();

    let (_, port) = match (args.next(), args.next()) {
        (Some(c), Some(p)) => (c, p),
        (Some(c), _) => {
            eprintln!("Usage: {c} <port>");
            process::exit(1);
        }
        _ => {
            eprintln!("Usage: server <port>");
            process::exit(1);
        }
    };

    let port: u16 = port.parse().unwrap_or_else(|_| {
        eprintln!("Port must be in 0..65535");
        process::exit(1);
    });

    let uploads_dir: PathBuf = Path::new("uploads").to_path_buf();
    if let Err(err) = fs::create_dir_all(&uploads_dir) {
        eprintln!("Failed to create uploads directory: {err}");
        process::exit(1);
    }

    let listener = TcpListener::bind(("0.0.0.0", port)).unwrap_or_else(|err| {
        eprintln!("Failed to listen on {port}: {err}");
        process::exit(1);
    });

    let uploads_dir = match path::absolute(&uploads_dir) {
        Ok(abs) => abs,
        Err(_) => uploads_dir,
    };

    let header = format!(
        "Server: port {port}, uploads directory '{}'",
        uploads_dir.display()
    );

    let registry = Arc::new(Registry::new());
    {
        let registry = Arc::clone(&registry);
        std::thread::spawn(move || run_reporter(&registry, &header));
    }

    for conn in listener.incoming() {
        let stream = match conn {
            Ok(s) => s,
            Err(err) => {
                eprintln!("Failed to establish connection: {err}");
                continue;
            }
        };

        if registry.active() >= MAX_CONNECTIONS {
            refuse_client(stream);
            continue;
        }

        let uploads_dir = uploads_dir.clone();
        let registry = Arc::clone(&registry);

        std::thread::spawn(move || {
            let peer = stream
                .peer_addr()
                .map(|a| a.to_string())
                .unwrap_or_else(|_| "unknown address".to_string());
            handle_client(stream, &uploads_dir, &peer, &registry);
        });
    }
}

