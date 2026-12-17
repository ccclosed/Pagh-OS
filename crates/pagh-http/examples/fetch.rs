fn main() {
    let args: Vec<String> = std::env::args().collect();
    let host = args.get(1).map(String::as_str).unwrap_or("deb.debian.org");
    let path = args
        .get(2)
        .map(String::as_str)
        .unwrap_or("/debian/dists/stable/InRelease");
    match pagh_http::get(host, 443, path, true) {
        Ok(bytes) => println!("HTTPS verified: host={host} bytes={}", bytes.len()),
        Err(error) => {
            eprintln!("HTTPS failed: {error}");
            std::process::exit(1);
        }
    }
}
