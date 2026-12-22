//! Fix a1fbf50db (#3284): a slow machine does not move the retry time of a rate-limited write.
//! Both clocks agree in production, so members never saw this. It made paused-clock tests fail at random.

use super::*;

#[tokio::test(start_paused = true)]
async fn a_rate_limited_write_is_due_exactly_at_its_retry_time() {
    for retry_after_ms in [1, 100, 1_500] {
        let (live, store, mut http, trace) = owned_room();
        http.before_limit = Some(Arc::new(|| std::thread::sleep(Duration::from_millis(20))));
        http.limit_errors
            .lock()
            .unwrap()
            .push_back(RoomHttpError::RateLimited {
                retry_after_ms,
                global: false,
            });
        let mut worker = GuildRoomWorker::load(live, store, http).await.unwrap();
        worker.apply_limit(MEMBER, false, LimitCommand::Limit(LimitArg::Value(5)));
        for (now_ms, writes) in [(0, 1), (retry_after_ms - 1, 1), (retry_after_ms, 2)] {
            worker.dispatch_one(now_ms).await;
            assert_eq!(
                limit_writes(&trace).len(),
                writes,
                "{now_ms} ms, retry after {retry_after_ms} ms"
            );
        }
    }
}
