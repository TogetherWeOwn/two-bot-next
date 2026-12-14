#![cfg(all(test, feature = "db"))]

//! Protected offline acceptance. Include the real interaction service unchanged;
//! only its external SQL/store/Discord boundaries are replaced by in-memory I/O.
//! No socket, environment credential, database or source-text assertion is used.

extern crate self as sqlx;
extern crate self as two_bot_core;
extern crate two_bot_core as real_core;

pub use real_core::{automation_quota, commands, lfg, rsvp};
pub use two_bot_discord::CloseRefreshEdit;

#[path = "../src/automation_admission.rs"]
mod automation_admission;
#[path = "support/lfg_select_audit_offline.rs"]
mod offline;
#[path = "support/lfg_select_id_acceptance.rs"]
mod parser_acceptance;
pub use offline::postgres;
pub use offline::{
    lfg_store, query, query_as, query_scalar, rsvp_store, ActionExecutor, DiscordError, Error,
    PgPool,
};
#[path = "../src/lfg_interactions.rs"]
pub mod subject;

use lfg::LfgSelectAction;
use subject::{LfgError, LfgInteractions, LfgRequest};

fn signup(post_id: &str, role_key: &str) -> LfgRequest {
    LfgRequest::Select(LfgSelectAction::Signup {
        post_id: post_id.into(),
        role_key: role_key.into(),
    })
}

fn leave(post_id: &str) -> LfgRequest {
    LfgRequest::Select(LfgSelectAction::Leave {
        post_id: post_id.into(),
    })
}

async fn run(
    service: &LfgInteractions,
    executor: &ActionExecutor,
    request: LfgRequest,
    guild: &str,
    actor: &str,
    interaction: u64,
) -> Result<String, LfgError> {
    service
        .execute(executor, request, guild, actor, interaction, 99)
        .await
}

async fn invalid_id_refuses_before_io(post_id: &str, leaving: bool) {
    let pool = PgPool::fixture();
    pool.seed_post(post_id, "1");
    pool.seed_signup(post_id, "2", "tank");
    let service = LfgInteractions::new(pool.clone());
    let executor = ActionExecutor::default();
    let before = pool.snapshot();
    let request = if leaving {
        leave(post_id)
    } else {
        signup(post_id, "healer")
    };
    let result = run(&service, &executor, request, "1", "2", 100).await;
    assert!(
        pool.trace().is_empty() && executor.edits().is_empty(),
        "invalid ID reached lock/SQL/store/audit/Discord boundaries: {:?}",
        pool.trace()
    );
    assert_eq!(pool.snapshot(), before, "invalid ID changed durable state");
    assert!(
        matches!(result, Err(LfgError::Invalid(_))),
        "expected bounded input refusal, got {result:?}"
    );
    assert_eq!(
        result.expect_err("invalid ID").to_string(),
        "LFG id must be between 1 and 128 characters."
    );
}

macro_rules! invalid_id_case {
    ($name:ident, $id:expr, $leaving:expr) => {
        #[tokio::test]
        async fn $name() {
            invalid_id_refuses_before_io(&$id, $leaving).await;
        }
    };
}

invalid_id_case!(empty_signup_refuses_before_any_io, "", false);
invalid_id_case!(empty_leave_refuses_before_any_io, "", true);
invalid_id_case!(
    overlong_ascii_signup_refuses_before_any_io,
    "a".repeat(129),
    false
);
invalid_id_case!(
    overlong_ascii_leave_refuses_before_any_io,
    "a".repeat(129),
    true
);
invalid_id_case!(
    overlong_multibyte_signup_refuses_before_any_io,
    "é".repeat(129),
    false
);
invalid_id_case!(
    overlong_multibyte_leave_refuses_before_any_io,
    "é".repeat(129),
    true
);
invalid_id_case!(
    surrogate_overflow_signup_refuses_before_any_io,
    "😀".repeat(65),
    false
);
invalid_id_case!(
    surrogate_overflow_leave_refuses_before_any_io,
    "😀".repeat(65),
    true
);
invalid_id_case!(
    hostile_overlong_signup_refuses_before_any_io,
    format!("{}@everyone", "x".repeat(128)),
    false
);
invalid_id_case!(
    hostile_overlong_leave_refuses_before_any_io,
    format!("{}@everyone", "x".repeat(128)),
    true
);

#[tokio::test]
async fn valid_boundary_ids_still_apply_signup_and_leave() {
    for id in [
        "a".repeat(128),
        "é".repeat(100),
        "😀".repeat(64),
        " ".into(),
    ] {
        let pool = PgPool::fixture();
        pool.seed_post(&id, "1");
        let service = LfgInteractions::new(pool.clone());
        let executor = ActionExecutor::default();
        let result = run(&service, &executor, signup(&id, "tank"), "1", "2", 100).await;
        assert_eq!(result.expect("valid ID signup"), "LFG joined.");
        assert_eq!(pool.signup_role(&id, "2").as_deref(), Some("tank"));
        assert_eq!(
            run(&service, &executor, leave(&id), "1", "2", 101)
                .await
                .expect("valid ID leave"),
            "LFG left."
        );
        assert_eq!(pool.signup_role(&id, "2"), None);
        assert_eq!(pool.audits().len(), 2);
        assert_eq!(executor.edits().len(), 2);
    }
}

#[tokio::test]
async fn applied_signup_with_failed_audit_reports_honest_degradation() {
    let pool = PgPool::fixture();
    pool.seed_post("post-a", "1");
    pool.fail_audit(true);
    let service = LfgInteractions::new(pool.clone());
    let executor = ActionExecutor::default();
    let result = run(&service, &executor, signup("post-a", "tank"), "1", "2", 100).await;
    assert_eq!(
        pool.signup_role("post-a", "2").as_deref(),
        Some("tank"),
        "fault must occur after the real service applies the signup"
    );
    assert!(
        pool.audits().is_empty(),
        "injected failure must not manufacture an audit row"
    );
    assert_eq!(
        pool.audit_attempts(),
        1,
        "the service must actually encounter the audit fault"
    );
    let reply = result.expect("applied signup must return its outcome, not a bare audit error");
    let lower = reply.to_lowercase();
    assert!(lower.contains("joined"), "applied outcome missing: {reply}");
    assert!(
        lower.contains("audit")
            && ["not", "failed", "unavailable", "couldn't", "could not"]
                .iter()
                .any(|word| lower.contains(word)),
        "reply hides the lost audit: {reply}"
    );
    assert!(
        !reply.contains("offline audit fault"),
        "storage details must not be echoed"
    );
}

#[tokio::test]
async fn normal_signup_still_audits_and_refreshes_the_saved_state() {
    let pool = PgPool::fixture();
    pool.seed_post("post-a", "1");
    let service = LfgInteractions::new(pool.clone());
    let executor = ActionExecutor::default();
    assert_eq!(
        run(&service, &executor, signup("post-a", "tank"), "1", "2", 100)
            .await
            .expect("signup"),
        "LFG joined."
    );
    assert_eq!(pool.signup_role("post-a", "2").as_deref(), Some("tank"));
    let audits = pool.audits();
    assert_eq!(audits.len(), 1);
    assert_eq!(
        (
            &*audits[0].guild_id,
            audits[0].actor_id.as_deref(),
            &*audits[0].action,
            audits[0].target_key.as_deref(),
            &*audits[0].outcome
        ),
        ("1", Some("2"), "lfg.signup", Some("post-a"), "joined")
    );
    let edits = executor.edits();
    assert_eq!(edits.len(), 1);
    assert_eq!((&*edits[0].channel, &*edits[0].message), ("30", "40"));
    assert!(edits[0].content.contains("<@2>"));
}

async fn divergent_redelivery_refuses(request: LfgRequest, guild: &str, actor: &str) {
    let pool = PgPool::fixture();
    pool.seed_post("post-a", "1");
    pool.seed_post("post-b", "1");
    pool.seed_post("post-other-guild", "3");
    let executor = ActionExecutor::default();
    let service = LfgInteractions::new(pool.clone());
    assert_eq!(
        run(&service, &executor, signup("post-a", "tank"), "1", "2", 100)
            .await
            .expect("initial signup"),
        "LFG joined."
    );
    let before = pool.snapshot();
    let audit_attempts = pool.audit_attempts();
    let edits = executor.edits().len();
    let restarted = LfgInteractions::new(pool.clone());
    let result = run(&restarted, &executor, request, guild, actor, 100).await;
    assert!(
        result.is_err(),
        "changed request reused a prior interaction instead of being refused: {result:?}"
    );
    assert_eq!(
        pool.snapshot(),
        before,
        "divergent redelivery changed state or audit"
    );
    assert_eq!(
        pool.audit_attempts(),
        audit_attempts,
        "divergence must not attempt another audit append"
    );
    assert_eq!(
        executor.edits().len(),
        edits,
        "divergence must not refresh a channel"
    );
}

#[tokio::test]
async fn changed_role_is_not_an_identical_redelivery() {
    divergent_redelivery_refuses(signup("post-a", "healer"), "1", "2").await;
}

#[tokio::test]
async fn identical_redelivery_after_restart_has_one_audit_and_no_second_signup() {
    let pool = PgPool::fixture();
    pool.seed_post("post-a", "1");
    let executor = ActionExecutor::default();
    let service = LfgInteractions::new(pool.clone());
    assert_eq!(
        run(&service, &executor, signup("post-a", "tank"), "1", "2", 100)
            .await
            .expect("initial signup"),
        "LFG joined."
    );
    let before = pool.snapshot();
    let attempts = pool.audit_attempts();
    let mutations = pool.signup_calls();
    let restarted = LfgInteractions::new(pool.clone());
    assert_eq!(
        run(
            &restarted,
            &executor,
            signup("post-a", "tank"),
            "1",
            "2",
            100
        )
        .await
        .expect("identical replay"),
        "LFG joined."
    );
    assert_eq!(pool.snapshot(), before);
    assert_eq!(pool.audit_attempts(), attempts);
    assert_eq!(
        pool.signup_calls(),
        mutations,
        "replay must not re-adjudicate an identical signup"
    );
    assert_eq!(
        executor.edits().len(),
        2,
        "identical replay may recover the existing message refresh"
    );
}

#[tokio::test]
async fn identical_redelivery_after_leave_does_not_resurrect_signup() {
    let pool = PgPool::fixture();
    pool.seed_post("post-a", "1");
    let executor = ActionExecutor::default();
    let service = LfgInteractions::new(pool.clone());
    run(&service, &executor, signup("post-a", "tank"), "1", "2", 100)
        .await
        .expect("signup");
    run(&service, &executor, leave("post-a"), "1", "2", 101)
        .await
        .expect("leave");
    let before = pool.snapshot();
    let restarted = LfgInteractions::new(pool.clone());
    assert_eq!(
        run(
            &restarted,
            &executor,
            signup("post-a", "tank"),
            "1",
            "2",
            100
        )
        .await
        .expect("replay"),
        "LFG joined."
    );
    assert_eq!(pool.signup_role("post-a", "2"), None);
    assert_eq!(pool.snapshot(), before);
    assert_eq!(
        pool.audits()
            .iter()
            .filter(|row| row.action == "lfg.signup")
            .count(),
        1
    );
}

/// W3's Friday return visits to Drift Vale, run through the real service. Every
/// case resets to Tuesday's group (Alex and Jo) closed by its host, plus a
/// private-channel group and a namesake game's group that Alex must never land
/// in. Group ids match W3's walkthrough; every account is invented. Friday
/// start times are relative to the wall clock because the service reads it.
mod friday {
    use super::*;
    use lfg::{LfgPost, LfgStatus};
    use real_core::lfg_list;
    use serde_json::json;
    use time::{Duration, OffsetDateTime};

    const GUILD: &str = "900000000000000001";
    const PUBLIC: &str = "900000000000000002";
    const PRIVATE: &str = "900000000000000003";
    const HOST: &str = "900000000000000010";
    const ALEX: &str = "900000000000000011";
    const JO: &str = "900000000000000012";
    const SAM: &str = "900000000000000015";
    const PAT: &str = "900000000000000016";
    const TUESDAY: &str = "lfg-w3-tue";
    const FRI_JO: &str = "lfg-w3-fri-jo";
    const FRI_SAM: &str = "lfg-w3-fri-sam";
    const DECOYS: [&str; 2] = ["lfg-w3-fri-private", "lfg-w3-fri-namesake"];

    struct World {
        pool: PgPool,
        service: LfgInteractions,
        executor: ActionExecutor,
        now: OffsetDateTime,
        attempts: Vec<serde_json::Value>,
    }

    fn post(
        id: &str,
        channel: &str,
        message: &str,
        title: &str,
        starts_at: String,
        host: &str,
    ) -> LfgPost {
        LfgPost {
            id: id.into(),
            guild_id: GUILD.into(),
            channel_id: channel.into(),
            message_id: Some(message.into()),
            title: title.into(),
            starts_at,
            status: LfgStatus::Open,
            created_by: host.into(),
            created_at: "2026-12-08T12:00:00.000Z".into(),
            closed_at: None,
        }
    }

    fn hours_from(now: OffsetDateTime, hours: i64) -> String {
        lfg::iso_millis_utc(now + Duration::hours(hours))
    }

    impl World {
        async fn reset() -> Self {
            let pool = PgPool::fixture();
            let now = OffsetDateTime::now_utc();
            let tuesday = "2026-12-08T20:00:00.000Z".to_owned();
            pool.seed_group(
                post(
                    TUESDAY,
                    PUBLIC,
                    "900000000000000040",
                    "Drift Vale Tuesday run",
                    tuesday,
                    HOST,
                ),
                2,
                &[ALEX, JO],
            );
            pool.seed_group(
                post(
                    DECOYS[0],
                    PRIVATE,
                    "900000000000000041",
                    "Drift Vale invite-only warmup",
                    hours_from(now, 1),
                    HOST,
                ),
                4,
                &[HOST],
            );
            pool.seed_group(
                post(
                    DECOYS[1],
                    PUBLIC,
                    "900000000000000042",
                    "Drift Vale (namesake) Friday",
                    hours_from(now, 1),
                    HOST,
                ),
                4,
                &[HOST],
            );
            let mut world = Self {
                service: LfgInteractions::new(pool.clone()),
                pool,
                executor: ActionExecutor::default(),
                now,
                attempts: Vec::new(),
            };
            assert_eq!(world.act(HOST, TUESDAY, "close", 1).await, "LFG closed.");
            world.attempts.clear();
            world
        }

        async fn act(
            &mut self,
            actor: &str,
            group: &str,
            action: &str,
            interaction: u64,
        ) -> String {
            let request = match action {
                "join" => signup(group, "player"),
                "close" => LfgRequest::Close {
                    post_id: group.into(),
                },
                _ => unreachable!("unknown Friday action"),
            };
            let reply = match run(
                &self.service,
                &self.executor,
                request,
                GUILD,
                actor,
                interaction,
            )
            .await
            {
                Ok(reply) => reply,
                Err(error) => error.to_string(),
            };
            self.attempts
                .push(json!({"actor": actor, "group": group, "action": action, "reply": reply}));
            reply
        }

        fn status(&self, id: &str) -> LfgStatus {
            self.pool
                .snapshot()
                .posts
                .iter()
                .find(|post| post.id == id)
                .expect("seeded post")
                .status
        }

        fn alex_groups(&self) -> Vec<String> {
            self.pool
                .snapshot()
                .posts
                .iter()
                .map(|post| post.id.clone())
                .filter(|id| self.pool.members(id).iter().any(|member| member == ALEX))
                .collect()
        }

        /// What `/lfg-find` shows in the public channel: its open posts, no members.
        fn find_page(&self) -> String {
            let open: Vec<_> = self
                .pool
                .snapshot()
                .posts
                .into_iter()
                .filter(|post| post.channel_id == PUBLIC && post.status == LfgStatus::Open)
                .map(|post| lfg_list::ListPost {
                    starts_at: OffsetDateTime::parse(
                        &post.starts_at,
                        &time::format_description::well_known::Rfc3339,
                    )
                    .ok()
                    .map(OffsetDateTime::unix_timestamp),
                    created_at: OffsetDateTime::parse(
                        &post.created_at,
                        &time::format_description::well_known::Rfc3339,
                    )
                    .expect("created"),
                    id: post.id,
                    title: post.title,
                    message_id: post.message_id.expect("message"),
                })
                .collect();
            lfg_list::render_page_for(
                lfg_list::PILOT_COMMAND,
                GUILD,
                PUBLIC,
                &open,
                false,
                self.now.unix_timestamp(),
                true,
            )
            .expect("find page")
        }

        /// The invariants every case keeps, then the saved record.
        fn finish(&self, case: &str, expected: &str, group: Option<&str>, alex_in: &[&str]) {
            assert_eq!(
                self.status(TUESDAY),
                LfgStatus::Closed,
                "{case}: Tuesday reopened"
            );
            assert_eq!(
                self.pool.members(TUESDAY),
                [ALEX, JO],
                "{case}: Tuesday's places changed"
            );
            for decoy in DECOYS {
                assert_eq!(
                    self.pool.members(decoy),
                    [HOST],
                    "{case}: a decoy group changed"
                );
            }
            let mut want: Vec<_> = [TUESDAY]
                .iter()
                .chain(alex_in)
                .map(|id| (*id).to_owned())
                .collect();
            want.sort();
            let mut got = self.alex_groups();
            got.sort();
            assert_eq!(got, want, "{case}: Alex holds a wrong or extra place");
            let find = self.find_page();
            for attempt in &self.attempts {
                let reply = attempt["reply"].as_str().expect("reply");
                assert!(
                    !reply.contains("9000000000000000"),
                    "{case}: a reply names an account"
                );
            }
            assert!(
                !find.contains("<@") && !find.contains(DECOYS[0]) && !find.contains(TUESDAY),
                "{case}: /lfg-find shows members, a private or closed group"
            );
            let places = |id: &str| {
                format!(
                    "{} taken, {:?}",
                    self.pool.members(id).len(),
                    self.status(id)
                )
            };
            let post = group.and_then(|id| {
                let message = self
                    .pool
                    .snapshot()
                    .posts
                    .into_iter()
                    .find(|post| post.id == id)?
                    .message_id?;
                self.executor
                    .edits()
                    .into_iter()
                    .rev()
                    .find(|edit| edit.message == message)
                    .map(|edit| edit.content)
            });
            let record = json!({
                "case": case,
                "expected": expected,
                "group": group,
                "attempts": self.attempts,
                "alex_holds_places_in": got,
                "places": group.map(places),
                "tuesday": places(TUESDAY),
                "public_post_after": post,
                "lfg_find_public_channel": find,
            });
            println!("B2CASE {record}");
        }
    }

    #[tokio::test]
    async fn jo_has_a_new_open_group_and_alex_joins_once() {
        let mut world = World::reset().await;
        world.pool.seed_group(
            post(
                FRI_JO,
                PUBLIC,
                "900000000000000050",
                "Drift Vale Friday run",
                hours_from(world.now, 2),
                JO,
            ),
            4,
            &[JO],
        );
        assert_eq!(
            world.pool.members(FRI_JO),
            [JO],
            "Alex's Tuesday place carried forward"
        );
        assert_eq!(world.act(ALEX, FRI_JO, "join", 10).await, "LFG joined.");
        assert_eq!(world.pool.members(FRI_JO), [JO, ALEX]);
        world.finish(
            "jo-open",
            "Let Alex join the new group once.",
            Some(FRI_JO),
            &[FRI_JO],
        );
    }

    #[tokio::test]
    async fn sam_has_a_new_open_group_and_alex_joins_the_same_way() {
        let mut world = World::reset().await;
        world.pool.seed_group(
            post(
                FRI_SAM,
                PUBLIC,
                "900000000000000060",
                "Drift Vale late crew",
                hours_from(world.now, 3),
                SAM,
            ),
            3,
            &[SAM],
        );
        assert_eq!(world.act(ALEX, FRI_SAM, "join", 10).await, "LFG joined.");
        assert_eq!(world.pool.members(FRI_SAM), [SAM, ALEX]);
        world.finish(
            "sam-open",
            "Let Alex join under the same conditions.",
            Some(FRI_SAM),
            &[FRI_SAM],
        );
    }

    #[tokio::test]
    async fn the_group_fills_before_alex_joins_and_the_extra_join_is_declined() {
        let mut world = World::reset().await;
        world.pool.seed_group(
            post(
                FRI_JO,
                PUBLIC,
                "900000000000000050",
                "Drift Vale Friday run",
                hours_from(world.now, 2),
                JO,
            ),
            2,
            &[JO],
        );
        assert_eq!(
            world.pool.members(FRI_JO).len(),
            1,
            "Alex opens the post with one place left"
        );
        assert_eq!(world.act(PAT, FRI_JO, "join", 10).await, "LFG joined.");
        assert_eq!(world.act(ALEX, FRI_JO, "join", 11).await, "LFG full.");
        assert_eq!(
            world.pool.members(FRI_JO),
            [JO, PAT],
            "the full group took an extra place"
        );
        world.finish("fills", "Decline the extra join.", Some(FRI_JO), &[]);
    }

    #[tokio::test]
    async fn revisiting_tuesday_keeps_it_closed_with_no_place_carried_forward() {
        let mut world = World::reset().await;
        // Tuesday's start has passed, so the start check refuses before the closed check.
        let reply = world.act(ALEX, TUESDAY, "join", 10).await;
        assert!(reply.starts_with("This LFG has already started"), "{reply}");
        assert_eq!(
            world.act(HOST, TUESDAY, "close", 11).await,
            "LFG was already closed or missing."
        );
        let tuesday = world
            .executor
            .edits()
            .into_iter()
            .rev()
            .find(|edit| edit.message == "900000000000000040")
            .expect("Tuesday refreshed");
        assert!(
            tuesday.content.contains("Closed"),
            "Tuesday's post no longer says closed"
        );
        world.finish(
            "tuesday-link",
            "Keep the old group closed.",
            Some(TUESDAY),
            &[],
        );
    }

    #[tokio::test]
    async fn the_only_friday_session_is_cancelled_and_entry_is_denied() {
        let mut world = World::reset().await;
        world.pool.seed_group(
            post(
                FRI_JO,
                PUBLIC,
                "900000000000000050",
                "Drift Vale Friday run",
                hours_from(world.now, 2),
                JO,
            ),
            4,
            &[JO],
        );
        assert_eq!(world.act(JO, FRI_JO, "close", 10).await, "LFG closed.");
        assert_eq!(world.act(ALEX, FRI_JO, "join", 11).await, "LFG closed.");
        assert_eq!(world.pool.members(FRI_JO), [JO]);
        world.finish(
            "cancelled",
            "Deny entry. P2a stays open.",
            Some(FRI_JO),
            &[],
        );
    }

    /// W3's literal Friday start (2026-12-11T20:00Z) has passed by the wall clock
    /// the service reads, so the group no longer admits anyone.
    #[tokio::test]
    async fn a_friday_group_that_has_started_takes_no_place() {
        let mut world = World::reset().await;
        world.pool.seed_group(
            post(
                FRI_JO,
                PUBLIC,
                "900000000000000050",
                "Drift Vale Friday run",
                "2026-12-11T20:00:00.000Z".into(),
                JO,
            ),
            4,
            &[JO],
        );
        let reply = world.act(ALEX, FRI_JO, "join", 10).await;
        assert!(reply.starts_with("This LFG has already started"), "{reply}");
        assert_eq!(world.pool.members(FRI_JO), [JO]);
        world.finish(
            "started (W3 literal time)",
            "No place after the start (web: start must be after the visit).",
            Some(FRI_JO),
            &[],
        );
    }
}
