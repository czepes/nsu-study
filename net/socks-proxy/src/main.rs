fn main() {
    if let Err(error) = socks_proxy::run_from_args(std::env::args()) {
        eprintln!("socks-proxy: {error}");
        std::process::exit(2);
    }
}
