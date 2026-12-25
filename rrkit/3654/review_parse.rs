//! Production build (no cfg(test)): JSON strings in, one result per line out.
use std::io::BufRead;
fn main() {
    for line in std::io::stdin().lock().lines() {
        let endpoint: String = serde_json::from_str(&line.unwrap()).unwrap();
        match music_worker::endpoint::voice_url(&endpoint) {
            Ok(url) => println!("{url}"),
            Err(error) => println!("Err({error:?})"),
        }
    }
}
