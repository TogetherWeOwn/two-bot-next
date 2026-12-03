use super::*;

#[test]
fn only_a_32_byte_lowercase_key_is_accepted() {
    let key = hex::encode(rand::random::<[u8; 32]>());
    let upper = format!("A{}", &key[1..]);
    for bad in ["ab", upper.as_str()] {
        assert!(SignedMusic::new(bad).is_none(), "{bad}");
    }
    assert_eq!(
        SignedMusic::new(&key).unwrap().origin,
        "http://music.internal"
    );
}

#[test]
fn search_requests_carry_a_to_music_envelope_over_the_exact_target() {
    let key: [u8; 32] = rand::random();
    let music = SignedMusic::new(&hex::encode(key)).unwrap();
    let target = "/internal/search?q=a+b%26c";
    let request = music.signed_get(target, 1_000).unwrap();
    assert_eq!(
        request.uri().to_string(),
        format!("http://music.internal{target}")
    );
    let header = |name| request.headers()[name].to_str().unwrap().to_owned();
    let mut nonce = [0; 16];
    hex::decode_to_slice(header("x-music-nonce"), &mut nonce).unwrap();
    let envelope = Envelope {
        method: "GET",
        target,
        body: b"",
        timestamp: header("x-music-timestamp").parse().unwrap(),
        nonce,
    };
    let tag = hex::decode(header("x-music-signature")).unwrap();
    assert!(envelope.verify(&key, Direction::ToMusic, 1_000, &tag, |_, _| true));
    assert!(!envelope.verify(&key, Direction::ToBot, 1_000, &tag, |_, _| true));
    let again = music.signed_get(target, 1_000).unwrap();
    assert_ne!(again.headers()["x-music-nonce"], header("x-music-nonce"));
}

/// Serve one canned HTTP response and return the request it received.
async fn serve(status: &str, body: String) -> (SignedMusic, tokio::task::JoinHandle<String>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let key = hex::encode(rand::random::<[u8; 32]>());
    let mut music = SignedMusic::new(&key).unwrap();
    music.origin = format!("http://{}", listener.local_addr().unwrap());
    let reply = format!(
        "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let served = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = vec![0; 4096];
        let read = socket.read(&mut request).await.unwrap();
        socket.write_all(reply.as_bytes()).await.unwrap();
        String::from_utf8_lossy(&request[..read]).into_owned()
    });
    (music, served)
}

#[tokio::test]
async fn search_reads_at_most_25_songs_and_fails_closed() {
    let row = r#"{"mbid":"m","title":"T","artist":"A","release":"R"}"#;
    let (music, served) = serve("200 OK", format!("[{}]", [row; 25].join(","))).await;
    let over = Err(ControlError::Unavailable);
    assert_eq!(
        music.search(&"あ".repeat(161)).await,
        over,
        "refused before any request"
    );
    assert_eq!(music.search("a b&c").await.map(|songs| songs.len()), Ok(25));
    let request = served.await.unwrap();
    assert!(request.starts_with("GET /internal/search?q=a+b%26c HTTP/1.1\r\n"));
    assert!(request.contains("x-music-signature: "));
    let control = music.control(Invocation::default(), Control::Skip).await;
    assert_eq!(control, Err(ControlError::Unavailable));
    let over = format!("[{}]", [row; 26].join(","));
    for (status, body) in [
        ("503 Service Unavailable", "[]".into()),
        ("200 OK", "{".into()),
        ("200 OK", over),
    ] {
        let (music, _served) = serve(status, body).await;
        assert_eq!(music.search("x").await, Err(ControlError::Unavailable));
    }
}

#[test]
fn search_text_is_cut_to_whole_characters_within_the_worker_query_limit() {
    assert_eq!(
        bounded_query(&"a".repeat(160)),
        format!("q={}", "a".repeat(160))
    );
    let query = bounded_query(&"あ".repeat(160));
    assert!(query.len() < MAX_QUERY);
    assert_eq!(query, format!("q={}", "%E3%81%82".repeat(113)));
}
