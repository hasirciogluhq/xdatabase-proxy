fn main() {
    if let Err(err) = xdatabase_proxy::config::Config::load() {
        eprintln!("configuration error: {err}");
        std::process::exit(1);
    }
}
