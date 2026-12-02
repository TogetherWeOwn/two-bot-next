use super::*;

#[test]
fn only_a_bare_internal_http_origin_and_a_32_byte_key_are_accepted() {
    let key = hex::encode(rand::random::<[u8; 32]>());
    for origin in [
        "https://music.internal",
        "http://music.example",
        "http://music.internal:8080",
        "http://user@music.internal",
        "http://music.internal/x",
        "http://music.internal/?q=1",
    ] {
        assert!(SignedMusic::new(origin, &key).is_none(), "{origin}");
    }
    assert!(SignedMusic::new("http://music.internal", "ab").is_none());
    assert!(SignedMusic::new("http://music.internal/", &key).is_some());
}

#[test]
fn search_requests_carry_a_to_music_envelope_over_the_exact_target() {
    let key: [u8; 32] = rand::random();
    let music = SignedMusic::new("http://music.internal", &hex::encode(key)).unwrap();
    let target = "/internal/search?q=a+b%26c";
    let request = music.signed_get(target, 1_000).unwrap();
    assert_eq!(
        request.uri(),
        "http://music.internal/internal/search?q=a+b%26c"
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
