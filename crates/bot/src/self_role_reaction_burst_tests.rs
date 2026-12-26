//! Quick reactions on a role menu, through the real dispatch, admission, store
//! and role execution. Only Discord is doubled. Every scenario dispatches its
//! reactions back to back, so most of them share one millisecond.

#![cfg(test)]

use super::*;
use crate::{
    command_runtime::{CommandRuntime, DISPATCH_LIMITS, LANE_REACTIONS},
    interaction_admission::PER_USER_IN_FLIGHT,
    self_role_handlers::tests::reaction,
};
use twilight_gateway::Event;
use twilight_model::{
    channel::message::EmojiReactionType,
    gateway::payload::incoming::{ReactionAdd, ReactionRemove},
    id::Id,
};
use two_bot_core::{InteractionRouter, RouterGates};

/// Role `n` of the menu is `FIRST_ROLE + n`, picked with the nth emoji.
const FIRST_ROLE: u64 = 100_000_000_000_000_100;
const EMOJI: [&str; 6] = ["a", "b", "c", "d", "e", "f"];
/// Long enough that a burst is still running when its last reaction arrives.
const DISCORD_DELAY: Duration = Duration::from_millis(100);
const MEMBER: u64 = 100_000_000_000_000_002;

type Held = Arc<Mutex<HashMap<String, BTreeSet<String>>>>;

struct Burst {
    pool: PgPool,
    held: Held,
    mock: MockRest,
    command: Arc<CommandRuntime>,
    recovery: SelfRoleService,
    sequence: AtomicUsize,
}

impl Burst {
    async fn new(pool: PgPool, exclusive: bool) -> TestResult<Self> {
        Self::with_mode(pool, exclusive, false).await
    }

    async fn with_mode(pool: PgPool, exclusive: bool, dry_run: bool) -> TestResult<Self> {
        for migration in [
            include_str!("../../cutover/migrations/0449_self_role_ticket_acknowledgement.sql"),
            include_str!("../../cutover/migrations/0330_guild_settings.sql"),
        ] {
            sqlx::raw_sql(migration).execute(&pool).await?;
        }
        let held = Held::default();
        let state = Arc::clone(&held);
        let mock = MockRest::with_responder(move |request| discord(&state, request)).await;
        let executor = ActionExecutor::with_proxy_and_moderation_timeout(
            "fixture-token".into(),
            Some(mock.origin()),
            RENDEZVOUS,
        )?;
        let feature = || SelfRoleRuntime {
            store: SelfRoleStore::new(pool.clone()),
            executor: executor.clone(),
            guild_id: GUILD.into(),
            bot_id: BOT.into(),
        };
        let mut panel = catalogue(PanelMode::Reaction, exclusive, "burst");
        panel.options = EMOJI
            .iter()
            .zip(FIRST_ROLE..)
            .map(|(emoji, role)| option(emoji, &role.to_string(), emoji))
            .collect();
        let recovery = recovery_service(feature(), &panel)?;
        let service = Arc::new(
            SelfRoleService::new(
                feature(),
                SelfRoleGates {
                    panels: vec![panel],
                    dry_run,
                },
                &[GUILD.to_owned()].into_iter().collect(),
            )
            .unwrap(),
        );
        let router = InteractionRouter::new(RouterGates {
            configured_guild: Some(GUILD.parse()?),
            scorecard: false,
            automations: false,
            announcements: false,
            moderation: false,
            voice: false,
            voice_assistant: false,
            tickets: false,
            self_roles: true,
            onboarding_picker: false,
            session_picker: false,
        });
        let command = CommandRuntime::new_with_self_roles(
            pool.clone(),
            executor,
            router,
            GUILD.parse()?,
            false,
            service,
        );
        Ok(Self {
            pool,
            held,
            mock,
            command,
            recovery,
            sequence: AtomicUsize::default(),
        })
    }

    async fn react(&self, member: u64, emoji: &str, add: bool) -> bool {
        let mut reaction = reaction();
        reaction.user_id = Id::new(member);
        reaction.emoji = EmojiReactionType::Unicode { name: emoji.into() };
        let event = if add {
            Event::ReactionAdd(Box::new(ReactionAdd(reaction)))
        } else {
            Event::ReactionRemove(Box::new(ReactionRemove(reaction)))
        };
        let sequence = self.sequence.fetch_add(1, Ordering::Relaxed);
        self.command
            .dispatch_self_role_reaction(&event, "fixture", sequence as u64)
            .await
            .unwrap()
    }

    /// `+a` adds the reaction for role a, `-a` removes it.
    async fn burst(&self, member: u64, actions: &[&str]) {
        for action in actions {
            let (sign, emoji) = action.split_at(1);
            assert!(
                self.react(member, emoji, sign == "+").await,
                "{action} refused"
            );
        }
    }

    /// Wait until the reaction lane is idle and `rows` changes are settled.
    /// Returns the most lane slots seen in use. A shortfall is reported by the
    /// caller's assertions, not by a timeout here.
    async fn settle(&self, rows: i64) -> TestResult<usize> {
        let mut most = 0;
        let mut idle_since = tokio::time::Instant::now();
        loop {
            let busy = self.command.lane_in_flight(LANE_REACTIONS);
            most = most.max(busy);
            if busy > 0 {
                idle_since = tokio::time::Instant::now();
            } else {
                let settled: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM self_role_audit WHERE outcome <> 'processing'",
                )
                .fetch_one(&self.pool)
                .await?;
                if settled >= rows || idle_since.elapsed() > Duration::from_secs(2) {
                    return Ok(most);
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn held(&self, member: u64) -> String {
        let held = self.held.lock().unwrap();
        let Some(roles) = held.get(&member.to_string()) else {
            return String::new();
        };
        EMOJI
            .iter()
            .zip(FIRST_ROLE..)
            .filter(|(_, role)| roles.contains(&role.to_string()))
            .map(|(emoji, _)| *emoji)
            .collect()
    }

    /// `option:outcome` for every history row, in the order the bot accepted them.
    async fn history(&self) -> TestResult<Vec<String>> {
        Ok(sqlx::query_scalar(
            "SELECT option_key || ':' || outcome FROM self_role_audit
             ORDER BY event_order COLLATE \"C\"",
        )
        .fetch_all(&self.pool)
        .await?)
    }
}

fn discord(held: &Held, request: &RestRequest) -> ScriptedResponse {
    let Some(path) = request.path.strip_prefix("/api/v10") else {
        return ScriptedResponse::status(404);
    };
    let members = format!("/guilds/{GUILD}/members/");
    if let Some(rest) = path.strip_prefix(&members) {
        let mut held = held.lock().unwrap();
        match (request.method.as_str(), rest.split_once("/roles/")) {
            ("GET", None) if rest == BOT => ScriptedResponse::json(
                200,
                json!({"user":{"id":BOT,"bot":true},"roles":[BOT_ROLE]}),
            ),
            ("GET", None) => {
                let roles = held.entry(rest.to_owned()).or_default();
                ScriptedResponse::json(200, json!({"user":{"id":rest},"roles":roles}))
            }
            ("PUT", Some((member, role))) => {
                held.entry(member.to_owned())
                    .or_default()
                    .insert(role.to_owned());
                if held.remove("stall").is_some() {
                    return ScriptedResponse::status(204).delayed(Duration::from_secs(20));
                }
                ScriptedResponse::status(204)
            }
            ("DELETE", Some((member, role))) => {
                held.entry(member.to_owned()).or_default().remove(role);
                ScriptedResponse::status(204)
            }
            _ => ScriptedResponse::status(404),
        }
    } else if path == format!("/guilds/{GUILD}/roles") {
        let mut roles = vec![
            json!({"id":GUILD,"permissions":"1024","position":0,"managed":false,"color":0}),
            json!({"id":BOT_ROLE,"permissions":"268435456","position":10,"managed":true,"color":0}),
        ];
        for role in (FIRST_ROLE..).take(EMOJI.len()) {
            roles.push(json!({"id":role.to_string(),"permissions":"0","position":2,"managed":false,"color":0}));
        }
        ScriptedResponse::json(200, json!(roles))
    } else if path == format!("/guilds/{GUILD}/channels") {
        ScriptedResponse::json(
            200,
            json!([{"id":CHANNEL,"guild_id":GUILD,"name":"games","permission_overwrites":[]}]),
        )
    } else if path == format!("/channels/{CHANNEL}/messages/{MESSAGE}") {
        ScriptedResponse::json(200, json!({"id":MESSAGE,"channel_id":CHANNEL}))
            .delayed(DISCORD_DELAY)
    } else {
        ScriptedResponse::status(404)
    }
}

#[tokio::test]
async fn five_quick_picks_give_five_roles() -> TestResult {
    isolated(|pool| async move { five_quick(pool, "+", "assigned", "abcde").await }).await
}

#[tokio::test]
async fn five_quick_removals_take_five_roles_off() -> TestResult {
    isolated(|pool| async move { five_quick(pool, "-", "removed", "").await }).await
}

async fn five_quick(pool: PgPool, sign: &str, outcome: &str, held: &str) -> TestResult {
    let menu = Burst::new(pool, false).await?;
    if sign == "-" {
        let roles = (FIRST_ROLE..).take(5).map(|role| role.to_string());
        let mut held = menu.held.lock().unwrap();
        held.insert(MEMBER.to_string(), roles.collect());
    }
    for emoji in &EMOJI[..5] {
        menu.react(MEMBER, emoji, sign == "+").await;
    }
    let most = menu.settle(5).await?;
    assert_eq!(menu.held(MEMBER), held);
    let expected = EMOJI[..5].iter().map(|emoji| format!("{emoji}:{outcome}"));
    assert_eq!(menu.history().await?, expected.collect::<Vec<_>>());
    assert!(most <= PER_USER_IN_FLIGHT, "{most} slots for one member");
    assert_eq!(menu.command.dispatch_drops_total(LANE_REACTIONS), 0);
    menu.mock.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn the_last_quick_action_on_each_role_wins() -> TestResult {
    isolated(|pool| async move {
        let menu = Burst::new(pool, false).await?;
        menu.burst(MEMBER, &["+a", "-a", "+b", "-b", "+b"]).await;
        menu.settle(5).await?;
        assert_eq!(menu.held(MEMBER), "b");
        let expected = [
            "a:assigned",
            "a:removed",
            "b:assigned",
            "b:removed",
            "b:assigned",
        ];
        assert_eq!(menu.history().await?, expected);
        menu.mock.shutdown().await;
        Ok(())
    })
    .await
}

/// On a single-choice menu a member often adds the new choice before taking the
/// old one off. The late removal must not cancel the new choice.
#[tokio::test]
async fn a_quick_switch_on_a_single_choice_menu_keeps_the_new_choice() -> TestResult {
    isolated(|pool| async move {
        let menu = Burst::new(pool, true).await?;
        menu.burst(MEMBER, &["+a", "+b", "-a"]).await;
        menu.settle(3).await?;
        assert_eq!(menu.held(MEMBER), "b", "{:?}", menu.history().await?);
        menu.mock.shutdown().await;
        Ok(())
    })
    .await
}

/// A burst leaves lane slots for others and a member slot for a button. After
/// the gateway stops, no waiting pick starts.
#[tokio::test]
async fn a_burst_leaves_room_and_stops_with_the_gateway() -> TestResult {
    isolated(|pool| async move {
        let menu = Burst::new(pool, false).await?;
        let running = || menu.command.lane_in_flight(LANE_REACTIONS);
        menu.burst(MEMBER, &["+a", "+b", "+c", "+d", "+e", "+f"])
            .await;
        assert!(running() < PER_USER_IN_FLIGHT);
        assert!(menu.command.acquire_user_slot_for_test(MEMBER).is_some());
        let before = running();
        menu.burst(MEMBER + 1000, &["+a"]).await;
        assert_eq!(running(), before + 1);
        drop(menu.command.dispatch_guard());
        assert!(menu.settle(7).await? <= before + 1);
        let started = menu.mock.requests().len();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(menu.mock.requests().len(), started);
        assert_eq!(menu.held(MEMBER), "");
        menu.mock.shutdown().await;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_full_lane_delays_a_pick_and_does_not_lose_it() -> TestResult {
    isolated(|pool| async move {
        let menu = Burst::new(pool, false).await?;
        for _ in 0..DISPATCH_LIMITS[LANE_REACTIONS] {
            let hold = Duration::from_millis(300);
            assert!(menu.command.hold_lane_for_test(LANE_REACTIONS, hold));
        }
        menu.burst(MEMBER, &["+a"]).await;
        menu.settle(1).await?;
        assert_eq!(menu.held(MEMBER), "a");
        assert_eq!(menu.history().await?, ["a:assigned"]);
        menu.mock.shutdown().await;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn restart_recovers_waiting_removals_once() -> TestResult {
    isolated(|pool| async move {
        let menu = Burst::new(pool, false).await?;
        let roles = (FIRST_ROLE..).take(3).map(|role| role.to_string());
        menu.held
            .lock()
            .unwrap()
            .insert(MEMBER.to_string(), roles.collect());
        let _slots: Vec<_> = (0..PER_USER_IN_FLIGHT)
            .map(|_| menu.command.acquire_user_slot_for_test(MEMBER).unwrap())
            .collect();
        menu.burst(MEMBER, &["-a", "-b", "-c"]).await;
        drop(menu.command.dispatch_guard());
        ok(menu.recovery.recover_once().await)?;
        ok(menu.recovery.recover_once().await)?;
        assert_eq!(menu.held(MEMBER), "", "{:?}", menu.history().await?);
        assert_eq!(
            menu.history().await?,
            ["a:removed", "b:removed", "c:removed"]
        );
        menu.mock.shutdown().await;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn restart_replays_a_single_choice_switch_in_order() -> TestResult {
    isolated(|pool| async move {
        let menu = Burst::new(pool, true).await?;
        let _slots: Vec<_> = (0..PER_USER_IN_FLIGHT)
            .map(|_| menu.command.acquire_user_slot_for_test(MEMBER).unwrap())
            .collect();
        let actions = ["+a", "-a", "+a", "+b", "-a"];
        menu.burst(MEMBER, &actions).await;
        // A restart before checkpoint commit redelivers the same session sequences.
        menu.sequence.store(0, Ordering::Relaxed);
        menu.burst(MEMBER, &actions).await;
        drop(menu.command.dispatch_guard());
        // The first worker stopped before its authoritative snapshot. Later
        // choices are already due, but cannot overtake the unexpired lease.
        sqlx::query(
            "UPDATE self_role_audit SET claim_generation=1,
             processing_expires_at=clock_timestamp()+interval '1 hour'
             WHERE event_id=(SELECT event_id FROM self_role_audit ORDER BY event_order LIMIT 1)",
        )
        .execute(&menu.pool)
        .await?;
        ok(menu.recovery.recover_once().await)?;
        assert!(menu.mock.requests().is_empty());
        sqlx::query("UPDATE self_role_audit SET processing_expires_at=clock_timestamp() WHERE claim_generation=1")
            .execute(&menu.pool)
            .await?;
        for _ in 0..3 {
            ok(menu.recovery.recover_once().await)?;
        }
        assert_eq!(menu.held(MEMBER), "b");
        assert_eq!(
            menu.history().await?,
            [
                "a:assigned",
                "a:removed",
                "a:assigned",
                "b:switched",
                "a:already_absent"
            ]
        );
        menu.mock.shutdown().await;
        Ok(())
    })
    .await
}

/// Pass the time a five-minute lease needs.
async fn leases_end(pool: &PgPool) -> TestResult {
    for sql in [
        "UPDATE self_role_audit SET processing_expires_at=clock_timestamp() WHERE outcome='processing'",
        "UPDATE self_role_audit SET repair_expires_at=NULL WHERE repair_expires_at IS NOT NULL",
        "UPDATE self_role_panel_claims SET processing_expires_at=clock_timestamp()",
    ] {
        sqlx::raw_sql(sql).execute(pool).await?;
    }
    Ok(())
}

async fn sweeps(menu: &Burst, n: usize) -> TestResult {
    for _ in 0..n {
        leases_end(&menu.pool).await?;
        ok(menu.recovery.recover_once().await)?;
    }
    Ok(())
}

fn writes(menu: &Burst) -> usize {
    menu.mock
        .requests()
        .iter()
        .filter(|r| r.method != "GET")
        .count()
}

/// Role `a` is sent to Discord, Discord applies it, and the bot stops before
/// the reply. Returns the next process on the same database.
async fn restart_in_mid_send(pool: &PgPool, exclusive: bool) -> TestResult<Burst> {
    let old = Burst::new(pool.clone(), exclusive).await?;
    old.held
        .lock()
        .unwrap()
        .insert("stall".into(), BTreeSet::new());
    old.burst(MEMBER, &["+a"]).await;
    for _ in 0..2000 {
        if writes(&old) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(writes(&old), 1);
    drop(old.command.dispatch_guard());
    tokio::time::sleep(Duration::from_millis(100)).await;
    let new = Burst::new(pool.clone(), exclusive).await?;
    *new.held.lock().unwrap() = old.held.lock().unwrap().clone();
    new.held.lock().unwrap().remove("stall");
    new.sequence.store(100, Ordering::Relaxed);
    Ok(new)
}

#[tokio::test]
async fn single_choice_after_restart_in_mid_send() -> TestResult {
    isolated(|pool| async move {
        let menu = restart_in_mid_send(&pool, true).await?;
        sweeps(&menu, 3).await?;
        menu.burst(MEMBER, &["+b"]).await;
        menu.settle(1).await?;
        let first = menu.held(MEMBER);
        sweeps(&menu, 6).await?;
        let last = menu.held(MEMBER);
        menu.burst(MEMBER, &["-b", "+c"]).await;
        menu.settle(9).await?;
        sweeps(&menu, 6).await?;
        assert_eq!((first.as_str(), last.as_str()), ("b", "b"));
        assert_eq!(menu.held(MEMBER), "c");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn multi_choice_after_restart_in_mid_send() -> TestResult {
    isolated(|pool| async move {
        let menu = restart_in_mid_send(&pool, false).await?;
        sweeps(&menu, 3).await?;
        menu.burst(MEMBER, &["+a"]).await;
        menu.settle(1).await?;
        let first = menu.held(MEMBER);
        sweeps(&menu, 6).await?;
        assert_eq!(first, "a");
        assert_eq!(menu.held(MEMBER), "a");
        let before = writes(&menu);
        let pending = sqlx::query(
            "UPDATE self_role_exchanges SET disposition='response',response_status=204,
             completed_at=clock_timestamp() WHERE disposition='pending' AND retired_at IS NULL",
        )
        .execute(&menu.pool)
        .await?;
        assert_eq!(pending.rows_affected(), 1);
        sweeps(&menu, 2).await?;
        let blocked: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM self_role_audit WHERE exchange_pending)
             OR EXISTS(SELECT FROM self_role_exchanges WHERE retired_at IS NULL)",
        )
        .fetch_one(&menu.pool)
        .await?;
        assert!(!blocked, "a definite late reply still blocks panel edits");
        assert_eq!(writes(&menu), before);
        assert_eq!(menu.held(MEMBER), "a");
        Ok(())
    })
    .await
}

/// A member whose oldest row never settles must not stop recovery for others.
#[tokio::test]
async fn blocked_member_does_not_stop_recovery_of_others() -> TestResult {
    isolated(|pool| async move {
        let menu = restart_in_mid_send(&pool, true).await?;
        sweeps(&menu, 2).await?;
        for action in ["+b", "+c", "+d", "+e"] {
            menu.burst(MEMBER, &[action]).await;
            menu.settle(9).await?;
        }
        let other = MEMBER + 1000;
        let _slots: Vec<_> = (0..PER_USER_IN_FLIGHT)
            .map(|_| menu.command.acquire_user_slot_for_test(other).unwrap())
            .collect();
        menu.burst(other, &["+a"]).await;
        drop(menu.command.dispatch_guard());
        // The real clock: only the oldest row has a lease to wait for.
        for _ in 0..10 {
            ok(menu.recovery.recover_once().await)?;
        }
        assert_eq!(menu.held(other), "a");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_live_lease_does_not_spend_another_members_recovery_budget() -> TestResult {
    isolated(|pool| async move {
        let menu = restart_in_mid_send(&pool, true).await?;
        let other = MEMBER + 1000;
        let _slots: Vec<_> = [MEMBER, other]
            .into_iter()
            .flat_map(|user| (0..PER_USER_IN_FLIGHT).map(move |_| user))
            .map(|user| menu.command.acquire_user_slot_for_test(user).unwrap())
            .collect();
        menu.burst(MEMBER, &["+b", "+c", "+d", "+e"]).await;
        menu.burst(other, &["+a"]).await;
        drop(menu.command.dispatch_guard());
        ok(menu.recovery.recover_once().await)?;
        assert_eq!(menu.held(other), "a");
        assert_eq!(menu.held(MEMBER), "a");
        assert_eq!(writes(&menu), 1);
        menu.mock.shutdown().await;
        Ok(())
    })
    .await
}

/// Live dispatch and recovery work on the same rows at the same time.
#[tokio::test]
async fn live_and_recovery_race_keeps_order_and_applies_once() -> TestResult {
    isolated(|pool| async move {
        for exclusive in [false, true] {
            let menu = Burst::new(pool.clone(), exclusive).await?;
            menu.sequence
                .store(if exclusive { 500 } else { 0 }, Ordering::Relaxed);
            let member = MEMBER + 1000 * u64::from(exclusive);
            let actions = ["+a", "-a", "+b", "+a", "-b", "+c", "-a", "+a"];
            let live = async {
                menu.burst(member, &actions).await;
                menu.settle(100).await
            };
            let race = async {
                for _ in 0..12 {
                    menu.recovery.recover_once().await.unwrap();
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
            };
            let (settled, ()) = tokio::join!(live, race);
            settled?;
            for _ in 0..6 {
                ok(menu.recovery.recover_once().await)?;
            }
            let want = if exclusive { "a" } else { "ac" };
            assert_eq!(menu.held(member), want);
            assert_eq!(writes(&menu), if exclusive { 9 } else { 8 });
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn dry_run_reactions_stay_observation_only_after_live_restart() -> TestResult {
    isolated(|pool| async move {
        let menu = Burst::with_mode(pool, true, true).await?;
        let _slots: Vec<_> = (0..PER_USER_IN_FLIGHT)
            .map(|_| menu.command.acquire_user_slot_for_test(MEMBER).unwrap())
            .collect();
        menu.burst(MEMBER, &["+a"]).await;
        drop(menu.command.dispatch_guard());
        sweeps(&menu, 2).await?;
        assert_eq!(writes(&menu), 0);
        assert_eq!(menu.history().await?, ["a:rejected"]);
        menu.mock.shutdown().await;
        Ok(())
    })
    .await
}
