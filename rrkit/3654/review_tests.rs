
// ---- independent review additions (not from the PR) ----
#[tokio::test]
#[ignore = "review: needs the TLS proxy"]
async fn review_tls_wire() {
    use voice_server::{keyed, Step::*};
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    music_worker_dave::use_fixture().unwrap();
    let endpoint = std::env::var("REVIEW_ENDPOINT").unwrap();
    let server = voice_server::VoiceServer::bind().await;
    let backend = server.endpoint.rsplit(':').next().unwrap().to_owned();
    std::fs::write(std::env::var("REVIEW_BACKEND").unwrap(), backend).unwrap();
    let script = keyed(
        server.ready(),
        [Frames(2), Close(4015), Accept, Expect(7), Send(9, serde_json::Value::Null), Until],
    );
    let task = tokio::spawn(server.run(script));
    let join = voice_server::join_at(&endpoint);
    let (left, departure) = tokio::sync::watch::channel(false);
    let mut stats = Stats::default();
    let mut idle = true;
    let mut next = |sent| match (std::mem::take(&mut idle), sent) {
        (true, _) => voice::Frame::Idle,
        (false, 0) => voice::Frame::Audio(vec![1, 2, 3]),
        (false, _) => voice::Frame::End,
    };
    let result = voice::play(&join, &mut next, &mut stats, departure, |rejoin| {
        let _ = left.send(!rejoin);
        Ok(())
    })
    .await;
    println!("REVIEW result={result:?}");
    if result.is_ok() {
        let seen = task.await.unwrap();
        println!("REVIEW ops={:?} frames={} resume_ack={:?}", seen.ops, seen.frames, seen.resume_ack);
    }
}
