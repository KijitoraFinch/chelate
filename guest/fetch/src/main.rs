//! Fetches the URL given as its argument over plain HTTP, with an HTTP
//! client off the shelf, and says what came back. Preview 2 only: it makes
//! its own connections and looks names up.

fn main() {
    let url = std::env::args().nth(1).expect("usage: fetch <url>");
    let mut response = match ureq::get(&url).call() {
        Ok(response) => response,
        Err(error) => {
            eprintln!("cannot fetch {url}: {error}");
            std::process::exit(1);
        }
    };
    let status = response.status();
    let body = response.body_mut().read_to_string().unwrap_or_default();
    println!("{url} answered {status} with {} bytes", body.len());
    if let Some(line) = body.lines().find(|line| line.contains("<title>")) {
        println!("its title line: {}", line.trim());
    }
}
