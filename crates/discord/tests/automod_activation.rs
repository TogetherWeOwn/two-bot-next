//! Automod activation over the shared REST executor (TOG-10261).
//!
//! Each test drives `AutomodActivation` against the scripted mock REST double
//! and asserts on the recorded wire requests. The in-memory ledger mirrors the
//! `AutomodStore` SQL guards; the store itself is covered by the DB
//! tests on agent-testdb/CI containers. No production or staging target.

#[allow(dead_code)]
mod common;

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::{ready, Future, Ready};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::Duration;

use common::{MockRest, ScriptedResponse};
use serde_json::json;
use tokio::time::Instant;
use twilight_model::channel::Message;
use twilight_model::gateway::{event::Event, payload::incoming::MessageCreate};
use twilight_model::http::interaction::{InteractionResponse, InteractionResponseType};
use two_bot_core::automod_runtime::{
    AutomodClaimLedger, AutomodMatch, AutomodRuntime, AutomodScope, CompletionKind, DeliveryKey,
    FunnelDisposition, LedgerClaim, MessageDelivery, MessageDeliveryKind, MessageSubject,
    StoredOutcome, TargetFacts, ViolationRecord, WaitingMatch, STAGING_GUILD_ID,
};
use two_bot_core::commands::PERM_MODERATE_MEMBERS;
use two_bot_core::containment::DANGEROUS_PERMISSIONS;
use two_bot_core::send_admission::{
    AdmissionError, AdmissionFuture, AdmissionPermit, SendAdmission, SendCompletion, SendCooldown,
    TokenKey,
};
use two_bot_core::{
    AutomodConfig, AutomodFilter, FactsSink, LevelOutcome, LevelingHook, MemStore, MemberJoinFact,
    MessageFact, ModerationPolicy, ModerationTarget, RulesAcceptedFact, VoiceEndedFact,
    VoiceStartedFact,
};
use two_bot_discord::automod::{event_to_automod, partial_edit_delivery, PartialEdit};
use two_bot_discord::automod_activation::{
    Activation, ActivationOutcome, AutomodActivation, AutomodFacts, FetchedMessage,
    RestAutomodFacts, RetainReason,
};
use two_bot_discord::automod_lane::LaneUse;
use two_bot_discord::{ActionExecutor, DiscordError, NoClassification, NoInvites, Pipeline};

const CHANNEL: &str = "222222222222222222";
const AUTHOR: &str = "444444444444444444";
const AUTHOR_ROLE: &str = "555555555555555555";
const BOT: &str = "999999999999999999";
const BOT_ROLE: &str = "777777777777777777";
const STAFF_ROLE: &str = "666666666666666666";
const OWNER: &str = "111111111111111111";
const AT: &str = "2026-10-02T00:00:00.000Z";

#[derive(Default, Clone)]
struct Row {
    key: Option<DeliveryKey>,
    token: u64,
    result: Option<StoredOutcome>,
    matched: Option<AutomodMatch>,
    released: bool,
    started: bool,
    counted: bool,
}

#[derive(Default, Clone)]
struct LedgerState {
    rows: HashMap<String, Row>,
    processed: HashMap<(String, String), String>,
    violations: HashMap<(String, String), u64>,
    next_token: u64,
}

#[derive(Default)]
struct LedgerInner {
    state: Mutex<LedgerState>,
    refuse_fence: AtomicBool,
    fail_claims: AtomicBool,
    slow: Mutex<[Duration; 3]>,
    panic_at_claim: AtomicBool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Claim,
    Count,
    Fence,
}

/// Mirrors the `AutomodStore` guards: owner-gated tokens, dry-run refusal,
/// counted/started claims never released, insert-first counting.
#[derive(Clone, Default)]
struct MemLedger(Arc<LedgerInner>);

#[derive(Debug, Clone)]
struct MemClaim {
    id: String,
    token: u64,
    dry_run: bool,
}

impl MemLedger {
    fn seed_violations(&self, count: u64) {
        let mut state = self.0.state.lock().unwrap();
        state
            .violations
            .insert((STAGING_GUILD_ID.into(), AUTHOR.into()), count);
    }

    fn violations(&self) -> u64 {
        let state = self.0.state.lock().unwrap();
        state
            .violations
            .get(&(STAGING_GUILD_ID.into(), AUTHOR.into()))
            .copied()
            .unwrap_or(0)
    }

    fn after_a_crash(&self) -> Self {
        let state = Mutex::new(self.0.state.lock().unwrap().clone());
        Self(Arc::new(LedgerInner {
            state,
            ..LedgerInner::default()
        }))
    }

    fn claims_made(&self) -> u64 {
        self.0.state.lock().unwrap().next_token
    }

    fn delete_started(&self) -> bool {
        let state = self.0.state.lock().unwrap();
        state.rows.values().any(|row| row.started)
    }

    fn claims(&self) -> usize {
        self.0.state.lock().unwrap().rows.len()
    }

    /// Claims without a result. Member erasure and retention refuse to run while there is one.
    fn open_claims(&self) -> usize {
        let state = self.0.state.lock().unwrap();
        state
            .rows
            .values()
            .filter(|row| row.result.is_none())
            .count()
    }

    fn set_slow(&self, step: Step, answers_after: Duration) {
        self.0.slow.lock().unwrap()[step as usize] = answers_after;
    }

    fn answer<T: Send>(
        &self,
        step: Step,
        result: Result<T, String>,
    ) -> impl Future<Output = Result<T, String>> + Send + use<T> {
        let answers_after = self.0.slow.lock().unwrap()[step as usize];
        async move {
            if !answers_after.is_zero() {
                tokio::time::sleep(answers_after).await;
            }
            result
        }
    }

    fn with_row<T>(&self, claim: &MemClaim, f: impl FnOnce(&mut Row) -> T) -> Option<T> {
        let mut state = self.0.state.lock().unwrap();
        let row = state.rows.get_mut(&claim.id)?;
        if row.token != claim.token {
            return None;
        }
        Some(f(row))
    }
}

type Done<T> = Ready<Result<T, String>>;

fn done<T>(result: Result<T, String>) -> Done<T> {
    ready(result)
}

fn row_id(key: &DeliveryKey) -> String {
    format!(
        "{}|{}|{}|{}|{}",
        key.guild_id,
        key.message_id,
        key.kind_name(),
        key.dry_run,
        key.request_hash
    )
}

fn active(row: &Row) -> bool {
    row.result.is_none() && !row.released && !row.started && !row.counted
}

impl AutomodClaimLedger for MemLedger {
    type Claim = MemClaim;
    type Error = String;

    fn ledger_claim(
        &self,
        key: &DeliveryKey,
    ) -> impl Future<Output = Result<LedgerClaim<MemClaim>, String>> + Send {
        if self.0.panic_at_claim.swap(false, Ordering::SeqCst) {
            panic!("scripted panic at a claim");
        }
        if self.0.fail_claims.load(Ordering::SeqCst) {
            return self.answer(Step::Claim, Err("store is down".to_owned()));
        }
        let id = row_id(key);
        let mut state = self.0.state.lock().unwrap();
        state.next_token += 1;
        let token = state.next_token;
        let claim = MemClaim {
            id: id.clone(),
            token,
            dry_run: key.dry_run,
        };
        let existing = match state.rows.get_mut(&id) {
            None => None,
            Some(Row {
                result: Some(stored),
                ..
            }) => Some(LedgerClaim::Replayed(stored.clone())),
            Some(row) if row.released && !row.started && !row.counted => {
                row.token = token;
                row.released = false;
                let matched = row.matched.clone().expect("released rows keep a decision");
                Some(LedgerClaim::Preserved(claim.clone(), matched))
            }
            Some(_) => Some(LedgerClaim::InFlight),
        };
        let result = existing.unwrap_or_else(|| {
            let row = Row {
                key: Some(key.clone()),
                token,
                ..Row::default()
            };
            state.rows.insert(id, row);
            LedgerClaim::Acquired(claim)
        });
        self.answer(Step::Claim, Ok(result))
    }

    fn ledger_preserve(
        &self,
        claim: &MemClaim,
        matched: &AutomodMatch,
    ) -> impl Future<Output = Result<bool, String>> + Send {
        let result = if claim.dry_run {
            Err("dry-run claim cannot preserve".to_owned())
        } else {
            Ok(self
                .with_row(claim, |row| {
                    let ok = active(row);
                    if ok {
                        row.matched = Some(matched.clone());
                    }
                    ok
                })
                .unwrap_or(false))
        };
        done(result)
    }

    fn ledger_mark_started(
        &self,
        claim: &MemClaim,
    ) -> impl Future<Output = Result<bool, String>> + Send {
        let refuse = self.0.refuse_fence.load(Ordering::SeqCst);
        let started = self
            .with_row(claim, |row| {
                let ok = !refuse && row.result.is_none() && !row.released;
                if ok {
                    row.started = true;
                }
                ok
            })
            .unwrap_or(false);
        self.answer(Step::Fence, Ok(started))
    }

    fn ledger_complete(
        &self,
        claim: &MemClaim,
        outcome: &StoredOutcome,
    ) -> impl Future<Output = Result<bool, String>> + Send {
        if claim.dry_run
            && (outcome.deleted
                || !matches!(
                    outcome.outcome,
                    CompletionKind::Accepted | CompletionKind::DryRun
                ))
        {
            return done(Err("dry-run claim cannot complete a mutation".to_owned()));
        }
        let settled = self
            .with_row(claim, |row| {
                let ok = row.result.is_none() && !row.released;
                if ok {
                    row.result = Some(outcome.clone());
                }
                ok
            })
            .unwrap_or(false);
        done(Ok(settled))
    }

    fn ledger_release(
        &self,
        claim: &MemClaim,
    ) -> impl Future<Output = Result<bool, String>> + Send {
        let mut state = self.0.state.lock().unwrap();
        let decided = state
            .rows
            .get(&claim.id)
            .filter(|row| row.token == claim.token && active(row))
            .map(|row| row.matched.is_some());
        match decided {
            Some(true) => state.rows.get_mut(&claim.id).unwrap().released = true,
            Some(false) => {
                state.rows.remove(&claim.id);
            }
            None => {}
        }
        done(Ok(decided.is_some()))
    }

    fn ledger_record(
        &self,
        claim: &MemClaim,
        subject: &MessageSubject,
        _filter: AutomodFilter,
        _at_iso: &str,
    ) -> impl Future<Output = Result<ViolationRecord, String>> + Send {
        let mut state = self.0.state.lock().unwrap();
        let ok = !claim.dry_run
            && state
                .rows
                .get(&claim.id)
                .is_some_and(|row| row.token == claim.token && active(row));
        if !ok {
            let refused = "violation requires an active unmutated claim";
            return self.answer(Step::Count, Err(refused.to_owned()));
        }
        let message = (subject.guild_id.clone(), subject.message_id.clone());
        let inserted = !state.processed.contains_key(&message);
        let user = if inserted {
            state.processed.insert(message, subject.author_id.clone());
            subject.author_id.clone()
        } else {
            state.processed[&message].clone()
        };
        let count = state
            .violations
            .entry((subject.guild_id.clone(), user))
            .or_insert(0);
        if inserted {
            *count += 1;
        }
        let count = *count;
        state.rows.get_mut(&claim.id).unwrap().counted = true;
        self.answer(Step::Count, Ok(ViolationRecord { count, inserted }))
    }

    fn ledger_waiting(
        &self,
        guild_id: &str,
    ) -> impl Future<Output = Result<Vec<WaitingMatch>, String>> + Send {
        if self.0.fail_claims.load(Ordering::SeqCst) {
            return done(Err("store is down".to_owned()));
        }
        let state = self.0.state.lock().unwrap();
        let waiting = state
            .rows
            .values()
            .filter(|row| row.released && !row.started && !row.counted && row.result.is_none());
        let waiting = waiting.filter_map(|row| {
            Some(WaitingMatch {
                key: row.key.clone().filter(|key| key.guild_id == guild_id)?,
                matched: row.matched.clone()?,
                claimed_at_iso: AT.to_owned(),
            })
        });
        let mut waiting: Vec<_> = waiting.collect();
        waiting.sort_by(|a, b| a.key.message_id.cmp(&b.key.message_id));
        done(Ok(waiting))
    }
}

#[derive(Default)]
struct FactsInner {
    target: Mutex<Option<TargetFacts>>,
    target_calls: AtomicUsize,
}

#[derive(Clone, Default)]
struct StaticFacts(Arc<FactsInner>);

impl StaticFacts {
    fn allowed() -> Self {
        let facts = Self::default();
        facts.set(Some(target_facts(false, 1)));
        facts
    }

    fn set(&self, facts: Option<TargetFacts>) {
        *self.0.target.lock().unwrap() = facts;
    }

    fn target_calls(&self) -> usize {
        self.0.target_calls.load(Ordering::SeqCst)
    }
}

impl AutomodFacts for StaticFacts {
    fn fetch_message(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &LaneUse<'_>,
    ) -> impl Future<Output = Option<FetchedMessage>> + Send {
        ready(None)
    }

    fn target_facts(
        &self,
        _: &MessageSubject,
        _: &LaneUse<'_>,
    ) -> impl Future<Output = Option<TargetFacts>> + Send {
        self.0.target_calls.fetch_add(1, Ordering::SeqCst);
        ready(self.0.target.lock().unwrap().clone())
    }

    fn current_message(
        &self,
        subject: &MessageSubject,
        _: &LaneUse<'_>,
    ) -> impl Future<Output = Result<Option<Message>, DiscordError>> + Send {
        let unchanged = message_json(&subject.message_id, "blocked");
        ready(Ok(serde_json::from_value(unchanged).unwrap()))
    }
}

fn target_facts(is_guild_owner: bool, target_position: i64) -> TargetFacts {
    TargetFacts {
        target: ModerationTarget {
            user_id: AUTHOR.into(),
            role_ids: vec![AUTHOR_ROLE.into(), STAGING_GUILD_ID.into()],
            highest_role_position: target_position,
            is_bot: false,
            is_guild_owner,
        },
        policy: ModerationPolicy {
            owen_user_id: OWNER.into(),
            protected_role_ids: HashSet::new(),
            bot_user_id: Some(BOT.into()),
        },
        bot_highest_role_position: 5,
        bot_permissions: PERM_MODERATE_MEMBERS | (1 << 13),
    }
}

fn config(enforce: bool) -> AutomodConfig {
    let mut vars = HashMap::from([
        ("TWO_AUTOMOD".to_owned(), "1".to_owned()),
        ("TWO_AUTOMOD_BAD_WORDS".to_owned(), "blocked".to_owned()),
    ]);
    if enforce {
        vars.insert("TWO_AUTOMOD_ENFORCE".to_owned(), "1".to_owned());
    }
    AutomodConfig::from_map(&vars).unwrap()
}

fn runtime(enforce: bool) -> AutomodRuntime {
    AutomodRuntime::new(
        config(enforce),
        AutomodScope {
            guild_id: STAGING_GUILD_ID.into(),
            live_approved: false,
        },
    )
}

fn executor(mock: &MockRest) -> ActionExecutor {
    ActionExecutor::with_proxy("automod-activation-token".to_owned(), Some(mock.origin()))
        .expect("executor builds against the mock")
}

fn message_json(id: &str, content: &str) -> serde_json::Value {
    json!({
        "id": id, "channel_id": CHANNEL, "guild_id": STAGING_GUILD_ID, "type": 0,
        "content": content,
        "author": {"id": AUTHOR, "username": "mock", "discriminator": "0", "avatar": null, "bot": false},
        "member": {"roles": [AUTHOR_ROLE], "joined_at": null, "deaf": false, "mute": false, "flags": 0},
        "timestamp": "2026-10-02T00:00:00.000000+00:00", "edited_timestamp": null,
        "mention_everyone": false, "mentions": [], "mention_roles": [],
        "attachments": [], "embeds": [], "pinned": false, "tts": false
    })
}

fn create_event(id: &str, content: &str) -> Event {
    let create: MessageCreate =
        serde_json::from_value(message_json(id, content)).expect("fixture MESSAGE_CREATE");
    Event::MessageCreate(Box::new(create))
}

fn create(id: &str, content: &str) -> MessageDelivery {
    event_to_automod(&create_event(id, content), 1_790_726_400_000).unwrap()
}

fn delete_path(id: &str) -> String {
    format!("/api/v10/channels/{CHANNEL}/messages/{id}")
}

fn calls(mock: &MockRest) -> Vec<(String, String)> {
    mock.requests()
        .into_iter()
        .map(|request| (request.method, request.path))
        .collect()
}

fn completed(deleted: bool, outcome: CompletionKind) -> ActivationOutcome {
    ActivationOutcome::Completed(StoredOutcome {
        matched: true,
        deleted,
        outcome,
    })
}

#[derive(Clone, Default)]
struct Awards(Arc<AtomicUsize>);

impl FactsSink for Awards {
    fn record_member_join(&self, _: MemberJoinFact<'_>) {}
    fn record_rules_accepted(&self, _: RulesAcceptedFact<'_>) {}
    fn record_message(&self, _: MessageFact<'_>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
    fn record_voice_started(&self, _: VoiceStartedFact<'_>) -> Option<String> {
        None
    }
    fn record_voice_ended(&self, _: VoiceEndedFact<'_>) {}
}

impl LevelingHook for Awards {
    fn award_message(
        &self,
        _: u64,
        _: u64,
        _: &str,
        _: u64,
        _: two_bot_core::MessageShape,
    ) -> LevelOutcome {
        self.0.fetch_add(1, Ordering::SeqCst);
        LevelOutcome {
            leveled_up: false,
            level: 0,
        }
    }
    fn award_voice(&self, _: u64, _: u64, _: u64, _: &str, _: u64) -> LevelOutcome {
        LevelOutcome {
            leveled_up: false,
            level: 0,
        }
    }
}

fn assert_send<T: Send>(_: &T) {}

/// Serializes every test that drives `AutomodActivation::process`.
///
/// The `two_bot_automod_decisions_total{outcome}` series live on the
/// process-global registry, so exact-delta counter asserts are only race-free
/// while no sibling test can settle the same outcome concurrently (precedent:
/// `PREFIX_REFUSED_SERIES_GUARD` in `custom_command_runtime.rs`).
static AUTOMOD_DECISION_SERIES_GUARD: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn dry_run_match_captures_only_and_sends_nothing() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = MockRest::start(vec![], ScriptedResponse::status(500)).await;
    let (ledger, facts) = (MemLedger::default(), StaticFacts::allowed());
    let activation = AutomodActivation::new(
        runtime(false),
        ledger.clone(),
        facts.clone(),
        executor(&mock),
    );

    let processing = activation.process(create("1001", "blocked"), AT);
    assert_send(&processing);
    let result = processing.await;

    assert_eq!(
        result,
        Activation {
            disposition: FunnelDisposition::CaptureOnly,
            outcome: completed(false, CompletionKind::DryRun),
        }
    );
    assert!(calls(&mock).is_empty(), "dry-run must not reach Discord");
    assert_eq!(facts.target_calls(), 0, "dry-run needs no target fetch");
    assert_eq!(ledger.violations(), 0, "dry-run never counts");
    mock.shutdown().await;
}

#[tokio::test]
async fn protected_target_is_counted_but_untouched() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = MockRest::start(vec![], ScriptedResponse::status(500)).await;
    let (ledger, facts) = (MemLedger::default(), StaticFacts::default());
    facts.set(Some(target_facts(true, 1)));
    let activation = AutomodActivation::new(runtime(true), ledger.clone(), facts, executor(&mock));

    let result = activation.process(create("1002", "blocked"), AT).await;

    assert_eq!(result.disposition, FunnelDisposition::CaptureOnly);
    assert_eq!(result.outcome, completed(false, CompletionKind::Protected));
    assert!(
        calls(&mock).is_empty(),
        "protected target must stay untouched"
    );
    assert_eq!(ledger.violations(), 1, "legacy counts protected matches");
    mock.shutdown().await;
}

#[tokio::test]
async fn ladder_deletes_then_warns_then_times_out() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = MockRest::start(
        vec![
            ScriptedResponse::status(204),
            ScriptedResponse::status(204),
            ScriptedResponse::status(204),
            ScriptedResponse::json(200, json!({"user": {"id": AUTHOR}})),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let ledger = MemLedger::default();
    let activation = AutomodActivation::new(
        runtime(true),
        ledger.clone(),
        StaticFacts::allowed(),
        executor(&mock),
    );

    let first = activation.process(create("2001", "blocked"), AT).await;
    let second = activation.process(create("2002", "blocked"), AT).await;
    let third = activation.process(create("2003", "blocked"), AT).await;

    assert_eq!(first.outcome, completed(true, CompletionKind::Deleted));
    assert_eq!(second.outcome, completed(true, CompletionKind::Warned));
    assert_eq!(third.outcome, completed(true, CompletionKind::TimedOut));
    for result in [&first, &second, &third] {
        assert_eq!(result.disposition, FunnelDisposition::CaptureOnly);
    }
    let member = format!("/api/v10/guilds/{STAGING_GUILD_ID}/members/{AUTHOR}");
    assert_eq!(
        calls(&mock),
        vec![
            ("DELETE".to_owned(), delete_path("2001")),
            ("DELETE".to_owned(), delete_path("2002")),
            ("DELETE".to_owned(), delete_path("2003")),
            ("PATCH".to_owned(), member),
        ],
        "warn is the ledger row only; timeout follows the exact delete"
    );
    let timeout = &mock.requests()[3];
    let body: serde_json::Value = serde_json::from_slice(&timeout.body).unwrap();
    assert!(body["communication_disabled_until"].is_string());
    assert_eq!(ledger.violations(), 3);
    mock.shutdown().await;
}

#[tokio::test]
async fn duplicate_delivery_is_processed_once() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = MockRest::start(
        vec![ScriptedResponse::status(204)],
        ScriptedResponse::status(500),
    )
    .await;
    let ledger = MemLedger::default();
    let activation = AutomodActivation::new(
        runtime(true),
        ledger.clone(),
        StaticFacts::allowed(),
        executor(&mock),
    );
    let awards = Awards::default();
    let pipeline = Pipeline::new(
        MemStore::new(),
        Some(awards.clone()),
        Some(awards.clone()),
        NoInvites,
        NoClassification,
    );

    let clean = create_event("3001", "clean");
    for _ in 0..2 {
        let delivery = event_to_automod(&clean, 1_790_726_400_000).unwrap();
        let result = activation.process(delivery, AT).await;
        pipeline.handle_with_message_disposition(&clean, result.disposition);
    }
    assert_eq!(
        awards.0.load(Ordering::SeqCst),
        2,
        "one fact + one XP award"
    );

    let first = activation.process(create("3002", "blocked"), AT).await;
    let again = activation.process(create("3002", "blocked"), AT).await;
    assert_eq!(first.outcome, completed(true, CompletionKind::Deleted));
    assert_eq!(
        again,
        Activation {
            disposition: FunnelDisposition::None,
            outcome: ActivationOutcome::Duplicate(Some(StoredOutcome {
                matched: true,
                deleted: true,
                outcome: CompletionKind::Deleted,
            })),
        }
    );
    assert_eq!(
        calls(&mock),
        vec![("DELETE".to_owned(), delete_path("3002"))]
    );
    assert_eq!(ledger.violations(), 1);
    mock.shutdown().await;
}

#[tokio::test]
async fn crash_before_checkpoint_restores_the_funnel_once_without_resending() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = MockRest::start(
        vec![ScriptedResponse::status(204)],
        ScriptedResponse::status(500),
    )
    .await;
    let ledger = MemLedger::default();
    let clean = create_event("5001", "clean");
    let blocked = create_event("5002", "blocked");
    let deliver = |event: &Event| event_to_automod(event, 1_790_726_400_000).unwrap();

    let first = AutomodActivation::new(
        runtime(true),
        ledger.clone(),
        StaticFacts::allowed(),
        executor(&mock),
    );
    for event in [&clean, &blocked] {
        first.process(deliver(event), AT).await;
    }

    let restarted = AutomodActivation::new(
        runtime(true),
        ledger.clone(),
        StaticFacts::allowed(),
        executor(&mock),
    );
    let awards = Awards::default();
    let pipeline = Pipeline::new(
        MemStore::new(),
        Some(awards.clone()),
        Some(awards.clone()),
        NoInvites,
        NoClassification,
    );

    let result = restarted.process(deliver(&clean), AT).await;
    assert_eq!(result.disposition, FunnelDisposition::None);
    let disposition = result.uncommitted_disposition(MessageDeliveryKind::Create);
    assert_eq!(disposition, FunnelDisposition::Accept);
    pipeline.handle_with_message_disposition(&clean, disposition);
    assert_eq!(
        awards.0.load(Ordering::SeqCst),
        2,
        "one fact + one XP award"
    );

    let result = restarted.process(deliver(&blocked), AT).await;
    let disposition = result.uncommitted_disposition(MessageDeliveryKind::Create);
    assert_eq!(disposition, FunnelDisposition::CaptureOnly);
    pipeline.handle_with_message_disposition(&blocked, disposition);
    assert_eq!(
        awards.0.load(Ordering::SeqCst),
        3,
        "the matched message adds its fact but no XP"
    );
    assert_eq!(
        calls(&mock),
        vec![("DELETE".to_owned(), delete_path("5002"))],
        "the crashed run's delete is never resent"
    );
    assert_eq!(
        result.uncommitted_disposition(MessageDeliveryKind::Update),
        FunnelDisposition::None
    );
    mock.shutdown().await;
}

#[tokio::test]
async fn mode_change_after_crash_funnels_the_message_once() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = MockRest::start(vec![], ScriptedResponse::status(500)).await;
    let ledger = MemLedger::default();
    let clean = create_event("5101", "clean");
    let delivery = || event_to_automod(&clean, 1_790_726_400_000).unwrap();

    let preview = AutomodActivation::new(
        runtime(false),
        ledger.clone(),
        StaticFacts::allowed(),
        executor(&mock),
    );
    preview.process(delivery(), AT).await;

    let enforce = AutomodActivation::new(
        runtime(true),
        ledger.clone(),
        StaticFacts::allowed(),
        executor(&mock),
    );
    let awards = Awards::default();
    let pipeline = Pipeline::new(
        MemStore::new(),
        Some(awards.clone()),
        Some(awards.clone()),
        NoInvites,
        NoClassification,
    );
    let result = enforce.process(delivery(), AT).await;
    let disposition = result.uncommitted_disposition(MessageDeliveryKind::Create);
    assert_eq!(disposition, FunnelDisposition::Accept);
    pipeline.handle_with_message_disposition(&clean, disposition);

    assert_eq!(ledger.claims(), 2);
    assert_eq!(
        awards.0.load(Ordering::SeqCst),
        2,
        "one fact + one XP award"
    );
    assert!(calls(&mock).is_empty());
    mock.shutdown().await;
}

#[tokio::test]
async fn uncertain_delete_retains_claim_and_sends_no_timeout() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = MockRest::start(
        vec![ScriptedResponse::status(500)],
        ScriptedResponse::status(500),
    )
    .await;
    let ledger = MemLedger::default();
    ledger.seed_violations(2);
    let activation = AutomodActivation::new(
        runtime(true),
        ledger.clone(),
        StaticFacts::allowed(),
        executor(&mock),
    );

    let result = activation.process(create("4001", "blocked"), AT).await;
    let retry = activation.process(create("4001", "blocked"), AT).await;

    assert_eq!(
        result.outcome,
        ActivationOutcome::Retained(RetainReason::UncertainDelete)
    );
    assert_eq!(
        retry.outcome,
        ActivationOutcome::Duplicate(None),
        "no auto-resend"
    );
    assert_eq!(
        calls(&mock),
        vec![("DELETE".to_owned(), delete_path("4001"))]
    );
    assert_eq!(ledger.claims(), 1, "started claim kept for reconciliation");
    mock.shutdown().await;
}

#[tokio::test]
async fn uncertain_timeout_retains_claim_after_the_delete() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = MockRest::start(
        vec![ScriptedResponse::status(204)],
        ScriptedResponse::status(500),
    )
    .await;
    let ledger = MemLedger::default();
    ledger.seed_violations(2);
    let activation = AutomodActivation::new(
        runtime(true),
        ledger.clone(),
        StaticFacts::allowed(),
        executor(&mock),
    );

    let result = activation.process(create("4002", "blocked"), AT).await;
    let retry = activation.process(create("4002", "blocked"), AT).await;

    assert_eq!(
        result.outcome,
        ActivationOutcome::Retained(RetainReason::UncertainTimeout)
    );
    assert_eq!(retry.outcome, ActivationOutcome::Duplicate(None));
    let member = format!("/api/v10/guilds/{STAGING_GUILD_ID}/members/{AUTHOR}");
    assert_eq!(
        calls(&mock),
        vec![
            ("DELETE".to_owned(), delete_path("4002")),
            ("PATCH".to_owned(), member),
        ]
    );
    assert_eq!(ledger.violations(), 3);
    mock.shutdown().await;
}

#[tokio::test]
async fn rejected_delete_settles_without_followup() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = MockRest::start(
        vec![ScriptedResponse::status(403)],
        ScriptedResponse::status(500),
    )
    .await;
    let ledger = MemLedger::default();
    ledger.seed_violations(2);
    let activation = AutomodActivation::new(
        runtime(true),
        ledger,
        StaticFacts::allowed(),
        executor(&mock),
    );

    let result = activation.process(create("4003", "blocked"), AT).await;

    assert_eq!(
        result.outcome,
        completed(false, CompletionKind::SanctionRefused)
    );
    assert_eq!(
        calls(&mock),
        vec![("DELETE".to_owned(), delete_path("4003"))]
    );
    mock.shutdown().await;
}

#[tokio::test]
async fn refused_fence_sends_nothing() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = MockRest::start(vec![], ScriptedResponse::status(204)).await;
    let ledger = MemLedger::default();
    ledger.0.refuse_fence.store(true, Ordering::SeqCst);
    let activation = AutomodActivation::new(
        runtime(true),
        ledger.clone(),
        StaticFacts::allowed(),
        executor(&mock),
    );

    let result = activation.process(create("4004", "blocked"), AT).await;

    assert_eq!(
        result.outcome,
        ActivationOutcome::Retained(RetainReason::FenceRefused)
    );
    assert!(calls(&mock).is_empty(), "no mutation without the fence");
    assert_eq!(ledger.violations(), 1, "counted claim stays as evidence");
    mock.shutdown().await;
}

#[tokio::test]
async fn unavailable_target_releases_then_preserved_retry_enforces() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = MockRest::start(
        vec![ScriptedResponse::status(204)],
        ScriptedResponse::status(500),
    )
    .await;
    let (ledger, facts) = (MemLedger::default(), StaticFacts::default());
    let activation = AutomodActivation::new(
        runtime(true),
        ledger.clone(),
        facts.clone(),
        executor(&mock),
    );

    let first = activation.process(create("5001", "blocked"), AT).await;
    assert_eq!(
        first,
        Activation {
            disposition: FunnelDisposition::CaptureOnly,
            outcome: ActivationOutcome::Unavailable,
        }
    );
    assert_eq!(ledger.violations(), 0, "unavailable facts count nothing");
    assert!(calls(&mock).is_empty());

    facts.set(Some(target_facts(false, 1)));
    let retry = activation.process(create("5001", "blocked"), AT).await;
    assert_eq!(retry.outcome, completed(true, CompletionKind::Deleted));
    assert_eq!(
        calls(&mock),
        vec![("DELETE".to_owned(), delete_path("5001"))]
    );
    assert_eq!(ledger.violations(), 1);
    mock.shutdown().await;
}

#[tokio::test]
async fn outside_scope_bypasses_without_claim() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = MockRest::start(vec![], ScriptedResponse::status(500)).await;
    let ledger = MemLedger::default();
    let activation = AutomodActivation::new(
        runtime(true),
        ledger.clone(),
        StaticFacts::allowed(),
        executor(&mock),
    );
    let mut delivery = create("6001", "blocked");
    delivery.guild_id = Some("326474832151838730".into());

    let result = activation.process(delivery, AT).await;

    assert_eq!(
        result,
        Activation {
            disposition: FunnelDisposition::Accept,
            outcome: ActivationOutcome::Bypassed,
        }
    );
    assert_eq!(ledger.claims(), 0);
    assert!(calls(&mock).is_empty());
    mock.shutdown().await;
}

fn guild_json() -> serde_json::Value {
    json!({
        "id": STAGING_GUILD_ID, "owner_id": OWNER,
        "roles": [
            {"id": STAGING_GUILD_ID, "position": 0, "permissions": "0"},
            {"id": AUTHOR_ROLE, "position": 1, "permissions": "0"},
            {"id": BOT_ROLE, "position": 5, "permissions": (PERM_MODERATE_MEMBERS | (1 << 13)).to_string()},
            {"id": STAFF_ROLE, "position": 2, "permissions": DANGEROUS_PERMISSIONS.to_string()}
        ]
    })
}

fn member_json(user: &str, role: &str) -> serde_json::Value {
    json!({"user": {"id": user, "username": "mock"}, "roles": [role]})
}

#[tokio::test]
async fn partial_edit_fetches_reinspects_and_never_awards() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mut edited = message_json("7001", "now blocked");
    edited["edited_timestamp"] = json!("2026-10-02T00:01:00.000000+00:00");
    let mock = MockRest::start(
        vec![
            ScriptedResponse::json(200, edited.clone()),
            ScriptedResponse::json(200, member_json(AUTHOR, AUTHOR_ROLE)),
            ScriptedResponse::json(200, json!({"id": BOT, "username": "bot", "bot": true})),
            ScriptedResponse::json(200, member_json(BOT, BOT_ROLE)),
            ScriptedResponse::json(200, guild_json()),
            ScriptedResponse::json(200, member_json(AUTHOR, AUTHOR_ROLE)),
            ScriptedResponse::json(200, edited),
            ScriptedResponse::status(204),
        ],
        ScriptedResponse::status(500),
    )
    .await;
    let rest = executor(&mock);
    let facts = RestAutomodFacts::new(rest.clone(), OWNER.into(), HashSet::new());
    let activation = AutomodActivation::new(runtime(true), MemLedger::default(), facts, rest);
    let edit = PartialEdit::from_dispatch(&json!({
        "id": "7001", "channel_id": CHANNEL, "guild_id": STAGING_GUILD_ID,
        "edited_timestamp": "2026-10-02T00:01:00.000000+00:00"
    }))
    .unwrap();

    let result = activation
        .process(partial_edit_delivery(&edit, 1_790_726_460_000), AT)
        .await;

    assert_eq!(
        result,
        Activation {
            disposition: FunnelDisposition::None,
            outcome: completed(true, CompletionKind::Deleted),
        },
        "an edit never awards and is enforced from the fetched revision"
    );
    let guild = format!("/api/v10/guilds/{STAGING_GUILD_ID}");
    assert_eq!(
        calls(&mock),
        vec![
            (
                "GET".to_owned(),
                format!("/api/v10/channels/{CHANNEL}/messages/7001")
            ),
            ("GET".to_owned(), format!("{guild}/members/{AUTHOR}")),
            ("GET".to_owned(), "/api/v10/users/@me".to_owned()),
            ("GET".to_owned(), format!("{guild}/members/{BOT}")),
            ("GET".to_owned(), guild.clone()),
            ("GET".to_owned(), format!("{guild}/members/{AUTHOR}")),
            ("GET".to_owned(), delete_path("7001")),
            ("DELETE".to_owned(), delete_path("7001")),
        ]
    );
    mock.shutdown().await;
}

#[tokio::test]
async fn failed_edit_fetch_is_unavailable_without_claim() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = MockRest::start(
        vec![ScriptedResponse::status(404)],
        ScriptedResponse::status(500),
    )
    .await;
    let rest = executor(&mock);
    let ledger = MemLedger::default();
    let facts = RestAutomodFacts::new(rest.clone(), OWNER.into(), HashSet::new());
    let activation = AutomodActivation::new(runtime(true), ledger.clone(), facts, rest);
    let edit = PartialEdit::from_dispatch(&json!({
        "id": "7002", "channel_id": CHANNEL, "guild_id": STAGING_GUILD_ID
    }))
    .unwrap();

    let result = activation
        .process(partial_edit_delivery(&edit, 1_790_726_460_000), AT)
        .await;

    assert_eq!(
        result,
        Activation {
            disposition: FunnelDisposition::None,
            outcome: ActivationOutcome::Unavailable,
        }
    );
    assert_eq!(
        ledger.claims(),
        0,
        "no claim without an authoritative snapshot"
    );
    assert_eq!(
        calls(&mock).len(),
        1,
        "a missing message is not empty content"
    );
    mock.shutdown().await;
}

#[derive(Debug)]
struct Lane {
    key: TokenKey,
    held: Arc<AtomicBool>,
    refusals: Mutex<VecDeque<u32>>,
    refused: AtomicUsize,
    holds: AtomicUsize,
    fails_at: AtomicUsize,
    failure: Mutex<AdmissionError>,
    cooldown: Arc<Mutex<Option<SendCooldown>>>,
    rival: Mutex<Duration>,
    rival_until: Arc<Mutex<Option<Instant>>>,
}

impl Lane {
    fn rival_takes_every_gap(&self, hold: Duration) {
        *self.rival.lock().unwrap() = hold;
        *self.rival_until.lock().unwrap() = Some(Instant::now() + hold);
    }

    fn rival_leaves(&self) {
        *self.rival.lock().unwrap() = Duration::ZERO;
        *self.rival_until.lock().unwrap() = None;
    }
}

struct LaneRelease {
    held: Arc<AtomicBool>,
    rival: Duration,
    rival_until: Arc<Mutex<Option<Instant>>>,
    cooldown: Arc<Mutex<Option<SendCooldown>>>,
}

impl SendCompletion for LaneRelease {
    fn complete(
        self: Box<Self>,
        cooldown: Option<SendCooldown>,
    ) -> AdmissionFuture<'static, Result<(), AdmissionError>> {
        *self.cooldown.lock().unwrap() = cooldown;
        if !self.rival.is_zero() {
            *self.rival_until.lock().unwrap() = Some(Instant::now() + self.rival);
        }
        self.held.store(false, Ordering::SeqCst);
        Box::pin(ready(Ok(())))
    }
}

impl SendAdmission for Lane {
    fn token_key(&self) -> &TokenKey {
        &self.key
    }

    fn admit(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
        let scripted = {
            let mut refusals = self.refusals.lock().unwrap();
            match refusals.front_mut() {
                Some(left) if *left > 0 => {
                    *left -= 1;
                    true
                }
                _ => {
                    refusals.pop_front();
                    false
                }
            }
        };
        let rival = self.rival_until.lock().unwrap();
        let taken = scripted || rival.is_some_and(|until| Instant::now() < until);
        Box::pin(ready(if taken || self.held.swap(true, Ordering::SeqCst) {
            self.refused.fetch_add(1, Ordering::SeqCst);
            Err(AdmissionError::Blocked)
        } else if self.holds.fetch_add(1, Ordering::SeqCst) == self.fails_at.load(Ordering::SeqCst)
        {
            self.held.store(false, Ordering::SeqCst);
            Err(*self.failure.lock().unwrap())
        } else {
            Ok(AdmissionPermit::new(Box::new(LaneRelease {
                held: self.held.clone(),
                rival: *self.rival.lock().unwrap(),
                rival_until: self.rival_until.clone(),
                cooldown: self.cooldown.clone(),
            })))
        }))
    }
}

type LaneActivation = AutomodActivation<MemLedger, RestAutomodFacts>;

struct Governed {
    activation: LaneActivation,
    ledger: MemLedger,
    rest: ActionExecutor,
    lane: Arc<Lane>,
    live: Live,
}

type Live = Arc<Mutex<Option<AutomodConfig>>>;

impl Governed {
    fn restarted(&self, enforce: bool) -> Self {
        Self {
            activation: lane_activation(enforce, &self.ledger, &self.rest, &self.live),
            ledger: self.ledger.clone(),
            rest: self.rest.clone(),
            lane: self.lane.clone(),
            live: self.live.clone(),
        }
    }

    async fn recovered(&self) -> Self {
        let next = self.restarted(true);
        next.activation.recover(ready(())).await;
        next
    }

    async fn run(&self, delivery: MessageDelivery) -> Activation {
        if let Some(config) = self.live.lock().unwrap().as_ref() {
            self.activation.apply_live_config(config);
        }
        let started = Instant::now();
        let result = self.activation.process(delivery, AT).await;
        let took = started.elapsed();
        assert!(took < Duration::from_secs(1), "worker held {took:?}");
        result
    }

    async fn process(&self, delivery: MessageDelivery) -> ActivationOutcome {
        self.run(delivery).await.outcome
    }

    fn set_live(&self, enforce: bool) {
        *self.live.lock().unwrap() = Some(config(enforce));
    }

    fn refused(&self) -> usize {
        self.lane.refused.load(Ordering::SeqCst)
    }
}

fn lane_activation(
    enforce: bool,
    ledger: &MemLedger,
    rest: &ActionExecutor,
    live: &Live,
) -> LaneActivation {
    let facts = RestAutomodFacts::new(rest.clone(), OWNER.into(), HashSet::new());
    let live = live.clone();
    AutomodActivation::new(runtime(enforce), ledger.clone(), facts, rest.clone())
        .with_live_config(move || live.lock().unwrap().clone())
}

const TOKEN: &str = "automod-lane-token";

fn governed(mock: &MockRest, refusals: impl Into<VecDeque<u32>>) -> Governed {
    let _ = two_bot_testsupport::rustls_provider().install_default();
    let lane = Arc::new(Lane {
        key: TokenKey::for_bot_token(TOKEN).unwrap(),
        held: Arc::default(),
        refusals: Mutex::new(refusals.into()),
        refused: AtomicUsize::new(0),
        holds: AtomicUsize::new(0),
        fails_at: AtomicUsize::new(usize::MAX),
        failure: Mutex::new(AdmissionError::Storage),
        cooldown: Arc::default(),
        rival: Mutex::default(),
        rival_until: Arc::default(),
    });
    let rest = ActionExecutor::with_admission(TOKEN.to_owned(), Some(mock.origin()), lane.clone())
        .expect("governed executor builds against the mock");
    let (ledger, live) = (MemLedger::default(), Live::default());
    Governed {
        activation: lane_activation(true, &ledger, &rest, &live),
        ledger,
        rest,
        lane,
        live,
    }
}

/// Lane refusals: the worker's call number `worker` is refused once, then the
/// background task's call number `task` is refused `tries` times.
fn busy_at(worker: usize, task: usize, tries: u32) -> Vec<u32> {
    let mut refusals = vec![0; worker];
    if task == 0 {
        refusals.push(tries.saturating_add(1));
    } else {
        refusals.push(1);
        refusals.extend(vec![0; task - 1]);
        refusals.push(tries);
    }
    refusals
}

fn busy_at_the_delete(tries: u32) -> Vec<u32> {
    busy_at(4, 3, tries)
}

fn good_read(path: &str) -> ScriptedResponse {
    if path.contains("/members?") {
        return ScriptedResponse::json(200, json!([])).delayed(Duration::from_secs(1));
    }
    let body = if let Some((_, id)) = path.split_once("/messages/") {
        message_json(id, "now blocked")
    } else if path.ends_with("/users/@me") {
        json!({"id": BOT, "username": "bot", "bot": true})
    } else if path.ends_with(BOT) {
        member_json(BOT, BOT_ROLE)
    } else if path.ends_with(AUTHOR) {
        member_json(AUTHOR, AUTHOR_ROLE)
    } else {
        guild_json()
    };
    ScriptedResponse::json(200, body)
}

async fn discord(deletes: impl Into<VecDeque<ScriptedResponse>>) -> MockRest {
    discord_with(deletes, |_| None).await
}

async fn discord_with(
    deletes: impl Into<VecDeque<ScriptedResponse>>,
    answer: impl Fn(&common::RestRequest) -> Option<ScriptedResponse> + Send + Sync + 'static,
) -> MockRest {
    let deletes = Mutex::new(deletes.into());
    MockRest::with_responder(move |request| {
        if let Some(answer) = answer(request) {
            return answer;
        }
        if request.method == "DELETE" {
            let next = deletes.lock().unwrap().pop_front();
            return next.unwrap_or_else(|| ScriptedResponse::status(204));
        }
        good_read(&request.path)
    })
    .await
}

fn edit(id: &str) -> MessageDelivery {
    let edit = PartialEdit::from_dispatch(&json!({
        "id": id, "channel_id": CHANNEL, "guild_id": STAGING_GUILD_ID
    }))
    .unwrap();
    partial_edit_delivery(&edit, 1_790_726_460_000)
}

fn enforced_calls(id: &str, edited: bool) -> Vec<(String, String)> {
    let guild = format!("/api/v10/guilds/{STAGING_GUILD_ID}");
    let author = format!("{guild}/members/{AUTHOR}");
    let mut paths = Vec::new();
    if edited {
        paths.extend([delete_path(id), author.clone()]);
    }
    paths.extend([
        "/api/v10/users/@me".to_owned(),
        format!("{guild}/members/{BOT}"),
        guild,
        author,
        delete_path(id),
    ]);
    let mut calls: Vec<_> = paths
        .into_iter()
        .map(|path| ("GET".to_owned(), path))
        .collect();
    calls.push(("DELETE".to_owned(), delete_path(id)));
    calls
}

fn deletes(mock: &MockRest) -> Vec<String> {
    calls(mock)
        .into_iter()
        .filter(|(method, _)| method == "DELETE")
        .map(|(_, path)| path)
        .collect()
}

fn duplicate(deleted: bool, outcome: CompletionKind) -> ActivationOutcome {
    ActivationOutcome::Duplicate(Some(StoredOutcome {
        matched: true,
        deleted,
        outcome,
    }))
}

const GRACE: Duration = Duration::from_secs(60);

#[tokio::test(start_paused = true)]
async fn another_call_on_the_send_lane_delays_the_delete_without_losing_it() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = discord([]).await;
    let bot = governed(&mock, []);

    let roster = format!("/guilds/{STAGING_GUILD_ID}/members?limit=1000");
    let (_, ()) = tokio::join!(bot.rest.get_json_once(&roster), async {
        let bad = bot.process(create("8001", "blocked")).await;
        assert_eq!(bad, ActivationOutcome::Waiting);
        let clean = bot.process(create("8002", "hello")).await;
        assert!(
            matches!(clean, ActivationOutcome::Completed(_)),
            "{clean:?}"
        );
        let redelivered = bot.process(create("8001", "blocked")).await;
        assert_eq!(redelivered, ActivationOutcome::Waiting);
    });
    bot.activation.finish(GRACE).await;

    let redelivered = bot.process(create("8001", "blocked")).await;
    assert_eq!(redelivered, duplicate(true, CompletionKind::Deleted));
    assert_eq!(bot.ledger.violations(), 1);
    let mut expected = vec![("GET".to_owned(), format!("/api/v10{roster}"))];
    expected.extend(enforced_calls("8001", false));
    assert_eq!(calls(&mock), expected, "one request each, one delete");
    mock.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_lane_busy_at_any_call_delays_that_call_but_never_the_worker() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for edited in [false, true] {
        let all = enforced_calls("8003", edited);
        let own_id = if edited { 2 } else { 0 };
        for busy in 0..all.len() - 1 {
            let known = busy > own_id;
            // An edit is stored after its first two reads. The task does not make them again.
            let read = if busy >= own_id { own_id } else { 0 };
            let mock = discord([]).await;
            let task = busy - read - usize::from(known);
            let bot = governed(&mock, busy_at(busy, task, 2));
            let delivery = || {
                if edited {
                    edit("8003")
                } else {
                    create("8003", "blocked")
                }
            };

            let first = bot.process(delivery()).await;
            assert_eq!(first, ActivationOutcome::Waiting, "{edited} {busy}");
            bot.activation.finish(GRACE).await;

            let mut expected = all[..busy].to_vec();
            let mut again = all.clone();
            if known {
                again.remove(own_id);
            }
            expected.extend(again.split_off(read));
            assert_eq!(calls(&mock), expected, "{edited} {busy}");
            assert_eq!(bot.refused(), 3, "{edited} {busy}");
            let holds = bot.lane.holds.load(Ordering::SeqCst);
            assert_eq!(holds, expected.len() - 1, "{edited} {busy}");
            assert!(!bot.lane.held.load(Ordering::SeqCst), "{edited} {busy}");
            assert_eq!(bot.ledger.violations(), 1, "{edited} {busy}");
            assert_eq!(
                bot.process(delivery()).await,
                duplicate(true, CompletionKind::Deleted),
                "{edited} {busy}"
            );
            assert_eq!(deletes(&mock).len(), 1, "{edited} {busy}");
            mock.shutdown().await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn waiting_deliveries_finish_in_gateway_order() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = discord([]).await;
    let bot = governed(&mock, []);
    let holder = bot.lane.admit().await.unwrap();

    let ids = ["8011", "8012", "8013", "8014"];
    for id in ids {
        assert_eq!(
            bot.process(create(id, "blocked")).await,
            ActivationOutcome::Waiting
        );
    }
    holder.complete(None).await.unwrap();
    assert_eq!(bot.process(edit("8015")).await, ActivationOutcome::Waiting);
    bot.activation.finish(GRACE).await;

    let mut expected: Vec<_> = ids.map(delete_path).to_vec();
    expected.push(delete_path("8015"));
    assert_eq!(deletes(&mock), expected);
    assert_eq!(bot.ledger.violations(), 5);
    mock.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn repeated_holds_never_strand_a_counted_message() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for (hold_ms, edited) in [
        (2_300, false),
        (2_400, false),
        (1_550, true),
        (1_700, true),
        (2_300, true),
    ] {
        let mock = discord([]).await;
        let bot = governed(&mock, []);
        let hold = Duration::from_millis(hold_ms);
        bot.lane.rival_takes_every_gap(hold);
        let delivery = || {
            if edited {
                edit("8021")
            } else {
                create("8021", "blocked")
            }
        };

        let started = Instant::now();
        let first = bot.process(delivery()).await;
        assert_eq!(first, ActivationOutcome::Waiting, "{hold_ms} {edited}");
        bot.activation.finish(GRACE).await;

        let took = started.elapsed();
        let mut expected = enforced_calls("8021", edited);
        let waits = expected.len() - 1;
        assert!(took >= hold * waits as u32, "took {took:?}");
        // On the lane for the delete, where the rival cannot come between.
        let server_and_author = expected[waits - 3..waits - 1].to_vec();
        expected.splice(waits - 1..waits - 1, server_and_author);
        assert_eq!(calls(&mock), expected, "{hold_ms} {edited}");
        assert_eq!(bot.ledger.violations(), 1, "{hold_ms} {edited}");
        bot.lane.rival_leaves();
        assert_eq!(
            bot.process(delivery()).await,
            duplicate(true, CompletionKind::Deleted),
            "{hold_ms} {edited}"
        );
        mock.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_lost_lane_counts_and_sends_nothing() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = discord([]).await;
    let bot = governed(&mock, []);
    let holder = bot.lane.admit().await.unwrap();

    let ids = ["8031", "8032", "8033"];
    for id in ids {
        assert_eq!(
            bot.process(create(id, "blocked")).await,
            ActivationOutcome::Waiting
        );
    }
    tokio::time::sleep(Duration::from_secs(10)).await;
    bot.activation.finish(Duration::ZERO).await;
    assert!(bot.refused() < 500, "{} tries", bot.refused());
    assert!(calls(&mock).is_empty());
    assert_eq!(bot.ledger.violations(), 0);

    holder.complete(None).await.unwrap();
    for id in ids {
        let replayed = bot.process(create(id, "blocked")).await;
        assert!(matches!(
            replayed,
            ActivationOutcome::Completed(StoredOutcome { deleted: true, .. })
        ));
    }
    assert_eq!(bot.ledger.violations(), 3);
    assert_eq!(deletes(&mock), ids.map(delete_path));
    mock.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_lane_lost_before_the_delete_leaves_the_message_uncounted() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = discord([]).await;
    let bot = governed(&mock, busy_at_the_delete(u32::MAX));

    let first = bot.process(create("8041", "blocked")).await;
    assert_eq!(first, ActivationOutcome::Waiting);
    tokio::time::sleep(Duration::from_secs(10)).await;
    bot.activation.finish(Duration::ZERO).await;
    assert_eq!(calls(&mock).len(), 7, "four reads, then three");
    assert!(deletes(&mock).is_empty());
    assert_eq!(bot.ledger.violations(), 0);

    bot.lane.refusals.lock().unwrap().clear();
    let replayed = bot.process(create("8041", "blocked")).await;
    assert_eq!(replayed, completed(true, CompletionKind::Deleted));
    assert_eq!(bot.ledger.violations(), 1);
    assert_eq!(deletes(&mock).len(), 1);
    mock.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_delete_discord_may_have_seen_is_never_sent_again() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let refused = duplicate(false, CompletionKind::SanctionRefused);
    let uncertain = ActivationOutcome::Duplicate(None);
    let mut imitates_a_busy_lane = ScriptedResponse::status(503);
    imitates_a_busy_lane.body = AdmissionError::Blocked.to_string().into_bytes();
    for (index, (answer, stored)) in [
        (ScriptedResponse::status(403), refused.clone()),
        (ScriptedResponse::status(404), refused),
        (ScriptedResponse::rate_limited(1.0, "1"), uncertain.clone()),
        (ScriptedResponse::status(500), uncertain.clone()),
        (imitates_a_busy_lane, uncertain.clone()),
        (
            ScriptedResponse::json(200, json!({})).truncated_body(),
            uncertain.clone(),
        ),
        (
            ScriptedResponse::status(204).delayed(Duration::from_secs(10)),
            uncertain,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        for refusals in [Vec::new(), busy_at_the_delete(2)] {
            let waits = !refusals.is_empty();
            let mock = discord([answer.clone()]).await;
            let bot = governed(&mock, refusals);
            let id = format!("82{index:02}");

            let first = bot.activation.process(create(&id, "blocked"), AT).await;
            assert_eq!(first.outcome == ActivationOutcome::Waiting, waits);
            bot.activation.finish(GRACE).await;

            bot.lane.held.store(false, Ordering::SeqCst);
            let replayed = bot.process(create(&id, "blocked")).await;
            assert_eq!(replayed, stored, "case {index} {waits}");
            let next = bot.restarted(true);
            let replayed = next.process(create(&id, "blocked")).await;
            assert_eq!(replayed, stored, "case {index} {waits} restart");
            assert_eq!(bot.ledger.violations(), 1, "case {index} {waits}");
            assert_eq!(deletes(&mock), [delete_path(&id)], "case {index} {waits}");
            mock.shutdown().await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn waiting_never_shortens_the_time_a_sent_delete_has() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for (answer_secs, stored) in [
        (4, duplicate(true, CompletionKind::Deleted)),
        (10, ActivationOutcome::Duplicate(None)),
    ] {
        let answer = ScriptedResponse::status(204).delayed(Duration::from_secs(answer_secs));
        let mock = discord([answer]).await;
        let bot = governed(&mock, busy_at_the_delete(110));

        let first = bot.process(create("8061", "blocked")).await;
        assert_eq!(first, ActivationOutcome::Waiting);
        bot.activation.finish(GRACE).await;

        let sent = mock.requests().last().unwrap().received_at;
        let took = sent.elapsed().as_millis();
        let limit = u128::from(answer_secs.min(5)) * 1_000;
        assert!((limit..limit + 200).contains(&took), "ended after {took}");
        assert_eq!(bot.process(create("8061", "blocked")).await, stored);
        assert_eq!(deletes(&mock).len(), 1);
        assert_eq!(bot.ledger.violations(), 1);
        mock.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_full_queue_and_a_stop_leave_every_match_to_the_next_process() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let (log, _logging) = Log::start();
    let mock = discord([]).await;
    let bot = governed(&mock, []);
    let holder = bot.lane.admit().await.unwrap();

    let first = bot.process(create("9000", "blocked")).await;
    assert_eq!(first, ActivationOutcome::Waiting);
    tokio::time::sleep(Duration::from_millis(1)).await;
    for id in 9001..=9064 {
        assert_eq!(
            bot.process(create(&id.to_string(), "blocked")).await,
            ActivationOutcome::Waiting
        );
    }
    let late = tokio::time::timeout(GRACE, bot.process(create("9065", "blocked")));
    let stop = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let started = Instant::now();
        bot.activation.finish(Duration::ZERO).await;
        started.elapsed()
    };
    let (late, took) = tokio::join!(late, stop);
    assert!(
        late.is_err(),
        "the gateway may not save this event: {late:?}"
    );
    assert!(took < Duration::from_millis(500), "stopped after {took:?}");
    assert!(calls(&mock).is_empty());
    assert_eq!(bot.ledger.violations(), 0);
    assert_eq!(log.text(), left_by_the_stop(65, 65));
    holder.complete(None).await.unwrap();

    let next = bot.recovered().await;
    tokio::time::sleep(Duration::from_millis(1)).await;
    let live = next.process(create("9500", "blocked")).await;
    assert_eq!(live, ActivationOutcome::Waiting);
    tokio::time::sleep(Duration::from_secs(3)).await;
    log.0.lock().unwrap().clear();
    next.activation.finish(Duration::ZERO).await;
    let done = deletes(&mock).len();
    assert!((3..30).contains(&done), "{done}");
    assert_eq!(log.text(), left_by_the_stop(67 - done, 67 - done));

    let last = next.recovered().await;
    last.activation.finish(GRACE * 5).await;
    let mut expected: Vec<_> = (9000..=9065)
        .map(|id| delete_path(&id.to_string()))
        .collect();
    expected.insert(1, delete_path("9500"));
    assert_eq!(deletes(&mock), expected);
    assert_eq!(bot.ledger.violations(), 67);

    let replay = last.process(create("9064", "blocked")).await;
    assert!(matches!(replay, ActivationOutcome::Duplicate(Some(_))));
    last.recovered().await.activation.finish(GRACE).await;
    assert_eq!(deletes(&mock), expected);
    assert_eq!(bot.ledger.violations(), 67);
    mock.shutdown().await;
}

async fn leave_a_match(mock: &MockRest, id: &str) -> Governed {
    let bot = governed(mock, []);
    let holder = bot.lane.admit().await.unwrap();
    let waits = bot.process(create(id, "blocked")).await;
    assert_eq!(waits, ActivationOutcome::Waiting);
    bot.activation.finish(Duration::ZERO).await;
    holder.complete(None).await.unwrap();
    assert!(calls(mock).is_empty());
    bot
}

#[tokio::test(start_paused = true)]
async fn a_match_of_an_earlier_process_is_judged_when_the_lane_is_free() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let id = "8151";
    let answer = |message| Some(ScriptedResponse::json(200, message));
    let mut protected = guild_json();
    protected["roles"][1]["permissions"] = json!("8");
    let mut dangerous = Some(ScriptedResponse::json(200, protected));
    for (case, now, deleted, counted) in [
        ("unchanged", None, 1, 1),
        (
            "still bad",
            answer(edited_json(id, "blocked, really")),
            1,
            1,
        ),
        ("cleaned up", answer(edited_json(id, "hello")), 0, 0),
        ("removed", Some(ScriptedResponse::status(404)), 0, 0),
        ("by a protected author", None, 0, 1),
    ] {
        let changed: Arc<Mutex<Option<ScriptedResponse>>> = Arc::default();
        let message = changed.clone();
        let guild = dangerous.take_if(|_| case == "by a protected author");
        let mock = discord_with([], move |request| {
            let is_message = request.method == "GET" && request.path.ends_with(id);
            let is_guild = request.path.ends_with(STAGING_GUILD_ID);
            let changed = message.lock().unwrap().clone().filter(|_| is_message);
            changed.or_else(|| guild.clone().filter(|_| is_guild))
        })
        .await;
        let bot = leave_a_match(&mock, id).await;
        let lease = bot.lane.admit().await.unwrap();
        let (log, _logging) = Log::start();
        let next = bot.recovered().await;
        tokio::time::sleep(Duration::from_secs(30)).await;
        *changed.lock().unwrap() = now;
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert!(calls(&mock).is_empty(), "{case}: the lane is busy");
        let free_at = Instant::now();
        lease.complete(None).await.unwrap();
        next.activation.finish(GRACE).await;

        let mut expected = enforced_calls(id, false);
        expected.truncate(5 + deleted);
        assert_eq!(calls(&mock), expected, "{case}");
        let last_read = &mock.requests()[4];
        assert!(last_read.received_at >= free_at, "{case}");
        assert_eq!(bot.lane.holds.load(Ordering::SeqCst), 2 + 5, "{case}");
        assert_eq!(bot.ledger.violations(), counted, "{case}");
        assert_eq!(log.text(), "", "{case}");

        let replay = next.recovered().await;
        let _ = replay.process(create(id, "blocked")).await;
        replay.activation.finish(GRACE).await;
        assert_eq!(deletes(&mock).len(), deleted, "{case}, sent again");
        assert_eq!(bot.ledger.violations(), counted, "{case}, sent again");
        mock.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_match_of_an_earlier_process_waits_for_the_stored_settings() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for (environment, stored) in [(true, false), (false, true), (true, true)] {
        let case = format!("environment {environment}, stored {stored}");
        let mock = discord([]).await;
        let bot = leave_a_match(&mock, "8152").await;
        let next = bot.restarted(environment);
        let never = next.activation.recover(std::future::pending());
        let waited = tokio::time::timeout(GRACE, never).await;
        assert!(waited.is_err(), "{case}");
        let settings = async {
            tokio::time::sleep(GRACE).await;
            bot.set_live(stored);
        };
        next.activation.recover(settings).await;
        assert!(calls(&mock).is_empty(), "{case}: nothing is known yet");
        next.activation.finish(GRACE).await;
        assert_eq!(calls(&mock).is_empty(), !stored, "{case}");
        assert_eq!(deletes(&mock).len(), usize::from(stored), "{case}");
        assert_eq!(bot.ledger.violations(), u64::from(stored), "{case}");

        bot.set_live(true);
        next.recovered().await.activation.finish(GRACE).await;
        assert_eq!(deletes(&mock), [delete_path("8152")], "{case}");
        assert_eq!(bot.ledger.violations(), 1, "{case}");
        mock.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_match_of_an_earlier_process_has_one_owner() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let bad = || create("8153", "blocked");
    let mock = discord([]).await;
    let bot = leave_a_match(&mock, "8153").await;
    let next = bot.restarted(true);
    let replay = async {
        let replay = next.process(bad()).await;
        assert_eq!(replay, completed(true, CompletionKind::Deleted));
    };
    next.activation.recover(replay).await;
    next.activation.finish(GRACE).await;
    assert_eq!((deletes(&mock).len(), bot.ledger.violations()), (1, 1));
    mock.shutdown().await;

    for before_the_list in [true, false] {
        let mock = discord([]).await;
        let bot = leave_a_match(&mock, "8153").await;
        let claim = async || {
            let key = DeliveryKey::from_delivery(&bad(), false).unwrap();
            let claim = bot.ledger.ledger_claim(&key).await;
            assert!(matches!(claim, Ok(LedgerClaim::Preserved(..))));
        };
        let next = bot.restarted(true);
        if before_the_list {
            claim().await;
            next.activation.recover(ready(())).await;
        } else {
            next.activation.recover(claim()).await;
        }
        next.activation.finish(GRACE).await;
        assert_eq!((deletes(&mock).len(), bot.ledger.violations()), (0, 0));
        mock.shutdown().await;
    }

    let bot = Planned::new(&vec![(0, Other(2_000))], MemLedger::default()).await;
    let (automod, next) = (bot.start(), bot.start());
    let first = automod.process(create(PLANNED_BAD, "blocked"), AT).await;
    assert_eq!(first.outcome, ActivationOutcome::Waiting);
    next.recover(ready(())).await;
    tokio::join!(automod.finish(GRACE), next.finish(GRACE));
    assert_eq!(bot.totals(), (1, 1));
    bot.mock.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_list_of_stored_matches_that_fails_is_logged_and_left_for_the_next_start() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = discord([]).await;
    let bot = leave_a_match(&mock, "8154").await;
    let (log, _logging) = Log::start();
    bot.ledger.0.fail_claims.store(true, Ordering::SeqCst);
    let next = bot.recovered().await;
    assert_eq!(
        log.text(),
        "WARN two_bot_discord::automod_activation: automod stored matches unavailable; \
         left for the next start error=store is down\n"
    );
    bot.ledger.0.fail_claims.store(false, Ordering::SeqCst);
    next.activation.finish(GRACE).await;
    assert!(calls(&mock).is_empty());
    next.recovered().await.activation.finish(GRACE).await;
    assert_eq!((deletes(&mock).len(), bot.ledger.violations()), (1, 1));
    mock.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_full_queue_on_a_free_lane_slows_the_worker_and_loses_nothing() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = discord([]).await;
    let bot = governed(&mock, []);
    let holder = bot.lane.admit().await.unwrap();
    for id in 9100..=9163 {
        let first = bot.process(create(&id.to_string(), "blocked")).await;
        assert_eq!(first, ActivationOutcome::Waiting);
    }
    holder.complete(None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    for id in 9164..=9199 {
        let next = bot.process(create(&id.to_string(), "blocked")).await;
        assert_eq!(next, ActivationOutcome::Waiting);
    }
    bot.activation.finish(GRACE * 5).await;

    let expected: Vec<_> = (9100..=9199)
        .map(|id| delete_path(&id.to_string()))
        .collect();
    assert_eq!(deletes(&mock), expected);
    assert_eq!(bot.ledger.violations(), 100);
    mock.shutdown().await;
}

async fn with_a_full_queue(read_takes: Duration) -> (MockRest, Governed) {
    let mock = discord_with([], move |request| {
        let read = request.method == "GET";
        read.then(|| good_read(&request.path).delayed(read_takes))
    })
    .await;
    let bot = governed(&mock, []);
    let holder = bot.lane.admit().await.unwrap();
    for id in 9200..=9264 {
        let waits = bot.process(create(&id.to_string(), "blocked")).await;
        assert_eq!(waits, ActivationOutcome::Waiting);
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    holder.complete(None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200) + read_takes).await;
    assert_eq!(calls(&mock).len(), 2, "one is answered");
    (mock, bot)
}

fn all_deleted_once(mock: &MockRest, last: u32) {
    let mut found = deletes(mock);
    found.sort();
    let expected: Vec<_> = (9200..=last)
        .map(|id| delete_path(&id.to_string()))
        .collect();
    assert_eq!(found, expected);
}

#[tokio::test(start_paused = true)]
async fn a_full_queue_keeps_every_match_through_a_short_busy_time() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let (mock, bot) = with_a_full_queue(Duration::from_millis(50)).await;
    let (log, _logging) = Log::start();
    let other_call = async {
        let holder = loop {
            match bot.lane.admit().await {
                Ok(holder) => break holder,
                Err(_) => tokio::time::sleep(Duration::from_millis(1)).await,
            }
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        holder.complete(None).await.unwrap();
    };
    let events = async {
        for id in 9265..=9299 {
            let event = create(&id.to_string(), "blocked");
            let waits = bot.activation.process(event, AT).await.outcome;
            assert_eq!(waits, ActivationOutcome::Waiting, "{id}");
        }
    };
    tokio::join!(other_call, events);
    bot.activation.finish(GRACE * 5).await;

    assert_eq!(log.text(), "");
    all_deleted_once(&mock, 9299);
    assert_eq!(bot.ledger.violations(), 100);
    mock.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_full_queue_on_a_lost_lane_holds_the_worker_for_one_wait() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = discord([]).await;
    let bot = governed(&mock, []);
    let holder = bot.lane.admit().await.unwrap();
    let started = Instant::now();
    for id in 9200..=9399 {
        let event = create(&id.to_string(), "blocked");
        bot.activation.process(event, AT).await;
    }
    let took = started.elapsed();
    assert!(took < Duration::from_secs(3), "worker held {took:?}");
    bot.activation.finish(GRACE).await;
    assert!(calls(&mock).is_empty());
    assert_eq!(bot.ledger.violations(), 0);

    holder.complete(None).await.unwrap();
    bot.recovered().await.activation.finish(GRACE * 5).await;
    all_deleted_once(&mock, 9399);
    assert_eq!(bot.ledger.violations(), 200);
    mock.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn nothing_starts_after_a_stop_while_the_worker_waits_for_room() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let (mock, bot) = with_a_full_queue(Duration::from_millis(300)).await;
    let late = tokio::time::timeout(GRACE, bot.activation.process(edit("9265"), AT));
    let stop = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        bot.activation.finish(Duration::ZERO).await;
        (calls(&mock), bot.ledger.claims_made())
    };
    let (late, at_the_stop) = tokio::join!(late, stop);
    assert_eq!((calls(&mock), bot.ledger.claims_made()), at_the_stop);
    assert!(
        late.is_err(),
        "the gateway may not save this event: {late:?}"
    );

    let next = bot.recovered().await;
    let again = next.activation.process(edit("9265"), AT).await;
    assert_eq!(again.outcome, ActivationOutcome::Waiting);
    next.activation.finish(GRACE * 5).await;
    all_deleted_once(&mock, 9265);
    assert_eq!(bot.ledger.violations(), 66);
    mock.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_full_queue_on_a_very_slow_discord_lets_the_worker_go() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for event in [create("9265", "blocked"), edit("9265")] {
        let (mock, bot) = with_a_full_queue(Duration::from_secs(4)).await;
        let (log, _logging) = Log::start();
        let started = Instant::now();
        let late = bot.activation.process(event, AT).await;
        let took = started.elapsed();
        assert!(took < Duration::from_secs(12), "worker held {took:?}");
        assert_eq!(late.outcome, ActivationOutcome::Waiting);
        assert_eq!(log.text(), "");
        bot.activation.finish(GRACE * 90).await;
        all_deleted_once(&mock, 9265);
        assert_eq!(bot.ledger.violations(), 66);
        mock.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_full_queue_goes_on_after_its_task_died() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let (mock, bot) = with_a_full_queue(Duration::from_millis(1)).await;
    let next = async {
        let next = bot.activation.process(create("9265", "blocked"), AT);
        tokio::time::timeout(GRACE, next).await.expect("room")
    };
    // `next` is stored by then, so the next claim is one of the task.
    let dies = async {
        tokio::time::sleep(Duration::from_millis(1)).await;
        bot.ledger.0.panic_at_claim.store(true, Ordering::SeqCst);
    };
    let (next, ()) = tokio::join!(next, dies);
    assert_eq!(next.outcome, ActivationOutcome::Waiting);
    bot.activation.finish(GRACE * 5).await;
    let lost = 9200;
    assert_eq!(deletes(&mock).len(), 65);
    assert!(!deletes(&mock).contains(&delete_path(&lost.to_string())));
    bot.recovered().await.activation.finish(GRACE).await;
    all_deleted_once(&mock, 9265);
    assert_eq!(bot.ledger.violations(), 66);
    mock.shutdown().await;
}

/// A create that Discord sent without its author's member data.
fn create_without_member(id: &str, content: &str) -> MessageDelivery {
    let mut message = message_json(id, content);
    message.as_object_mut().unwrap().remove("member");
    let create: MessageCreate = serde_json::from_value(message).unwrap();
    event_to_automod(&Event::MessageCreate(Box::new(create)), 1_790_726_400_000).unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_clean_create_without_member_data_keeps_its_award_while_others_wait() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for after_ms in (0..=900).step_by(50) {
        let mock = discord_with([], |request| {
            let slow = request.path.ends_with(STAGING_GUILD_ID);
            let answer = ScriptedResponse::json(200, guild_json());
            slow.then(|| answer.delayed(Duration::from_millis(200)))
        })
        .await;
        let bot = governed(&mock, []);
        let holder = bot.lane.admit().await.unwrap();
        for id in ["8101", "8102"] {
            let bad = bot.process(create(id, "blocked")).await;
            assert_eq!(bad, ActivationOutcome::Waiting);
        }
        let busy = bot.run(create_without_member("8103", "hello")).await;
        assert_eq!(busy.disposition, FunnelDisposition::CaptureOnly);

        holder.complete(None).await.unwrap();
        tokio::time::sleep(Duration::from_millis(after_ms)).await;
        let clean = bot.run(create_without_member("8104", "hello")).await;
        assert_eq!(clean.disposition, FunnelDisposition::Accept, "{after_ms}");
        let bad = bot.run(create_without_member("8105", "blocked")).await;
        assert_eq!(bad.disposition, FunnelDisposition::CaptureOnly);
        bot.activation.finish(GRACE).await;

        let expected = ["8101", "8102", "8105"].map(delete_path);
        assert_eq!(deletes(&mock), expected, "{after_ms}");
        assert_eq!(bot.ledger.violations(), 3, "{after_ms}");
        mock.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_waiting_delivery_follows_the_settings_of_the_moment_it_is_handled() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for (first, then, enforced) in [
        (Some(true), Some(false), false),
        (Some(false), Some(true), true),
        (None, Some(false), false),
        (None, None, true),
    ] {
        let case = format!("{first:?} then {then:?}");
        let mock = discord([]).await;
        let bot = governed(&mock, []);
        first.into_iter().for_each(|enforce| bot.set_live(enforce));
        let holder = bot.lane.admit().await.unwrap();
        let waits = bot.process(edit("8111")).await;
        assert_eq!(waits, ActivationOutcome::Waiting, "{case}");
        then.into_iter().for_each(|enforce| bot.set_live(enforce));
        holder.complete(None).await.unwrap();
        bot.activation.finish(GRACE).await;
        assert_eq!(deletes(&mock).len(), usize::from(enforced), "{case}");
        assert_eq!(bot.ledger.violations(), u64::from(enforced), "{case}");
        mock.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_delete_that_waited_is_not_counted_after_new_settings_or_a_stop() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mut other_words = config(true);
    other_words.policy.bad_words = vec!["other".into()];
    for (case, settings) in [
        ("dry-run", Some(config(false))),
        ("other words", Some(other_words)),
        ("stop", None),
    ] {
        let mock = discord([]).await;
        let bot = governed(&mock, busy_at_the_delete(60));
        let first = bot.process(create("8121", "blocked")).await;
        assert_eq!(first, ActivationOutcome::Waiting);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(calls(&mock).len(), 7, "it waits for the delete");
        if settings.is_some() {
            *bot.live.lock().unwrap() = settings;
            bot.activation.finish(GRACE).await;
        } else {
            bot.activation.finish(Duration::ZERO).await;
        }
        assert!(deletes(&mock).is_empty(), "{case}");
        assert_eq!(bot.ledger.violations(), 0, "{case}");
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(!bot.lane.held.load(Ordering::SeqCst), "the lane is free");
        mock.shutdown().await;
    }
}

const EDITED_AT: &str = "2026-10-02T00:00:05.000000+00:00";

fn edited_json(id: &str, content: &str) -> serde_json::Value {
    let mut message = message_json(id, content);
    message["edited_timestamp"] = json!(EDITED_AT);
    message
}

#[tokio::test(start_paused = true)]
async fn a_match_that_waited_acts_only_on_what_its_message_is_now() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let id = "8131";
    let message = |message| Some(ScriptedResponse::json(200, message));
    let status = |status| Some(ScriptedResponse::status(status));
    for (case, now, enforced, open_claims) in [
        ("unchanged", None, true, 0),
        (
            "edited, still bad",
            message(edited_json(id, "blocked, really")),
            true,
            0,
        ),
        ("edited clean", message(edited_json(id, "hello")), false, 0),
        ("gone", status(404), false, 0),
        ("cannot be read", status(500), false, 1),
        ("rate limited", status(429), false, 1),
        (
            "read too slowly",
            status(500).map(|answer| answer.delayed(Duration::from_secs(9))),
            false,
            1,
        ),
        (
            "another message",
            message(message_json("8132", "blocked")),
            false,
            1,
        ),
    ] {
        for replayed in [false, true] {
            if replayed && case == "read too slowly" {
                continue;
            }
            let case = format!("{case}, replayed: {replayed}");
            let now = now.clone();
            let mock = discord_with([], move |request| {
                let is_message = request.method == "GET" && request.path.ends_with(id);
                now.clone().filter(|_| is_message)
            })
            .await;
            let bot = governed(&mock, []);
            let holder = bot.lane.admit().await.unwrap();
            let waits = bot.process(create(id, "blocked")).await;
            assert_eq!(waits, ActivationOutcome::Waiting, "{case}");
            if replayed {
                bot.activation.finish(Duration::ZERO).await;
                holder.complete(None).await.unwrap();
                let next = bot.restarted(true);
                let _ = next.process(create(id, "blocked")).await;
                next.activation.finish(GRACE).await;
            } else {
                holder.complete(None).await.unwrap();
                bot.activation.finish(GRACE).await;
            }
            assert_eq!(deletes(&mock).len(), usize::from(enforced), "{case}");
            assert_eq!(bot.ledger.violations(), u64::from(enforced), "{case}");
            assert_eq!(bot.ledger.open_claims(), open_claims, "{case}");
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert!(!bot.lane.held.load(Ordering::SeqCst), "{case}: lane held");
            let pause = bot.lane.cooldown.lock().unwrap().is_some();
            assert_eq!(pause, case.starts_with("rate limited"), "{case}");
            mock.shutdown().await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_worker_that_gives_up_during_the_last_read_returns_the_lane() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = discord_with([], |request| {
        let read = request.method == "GET" && request.path.ends_with("8133");
        read.then(|| good_read(&request.path).delayed(Duration::from_secs(3)))
    })
    .await;
    let bot = governed(&mock, []);
    let holder = bot.lane.admit().await.unwrap();
    let first = bot.process(create("8133", "blocked")).await;
    assert_eq!(first, ActivationOutcome::Waiting);
    bot.activation.finish(Duration::ZERO).await;
    holder.complete(None).await.unwrap();

    let next = bot.restarted(true);
    let run = next.process(create("8133", "blocked"));
    let result = tokio::time::timeout(Duration::from_secs(1), run).await;
    assert!(result.is_err(), "{result:?}");
    assert!(
        bot.lane.held.load(Ordering::SeqCst),
        "the read is under way"
    );
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!bot.lane.held.load(Ordering::SeqCst), "the lane is free");
    assert!(deletes(&mock).is_empty());
    assert_eq!(bot.ledger.violations(), 0);
    mock.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_bad_edit_behind_its_waiting_message_adds_nothing() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let deleted = AtomicBool::default();
    let mock = discord_with([], move |request| {
        let ours = request.path.ends_with("8142");
        if ours && request.method == "DELETE" {
            deleted.store(true, Ordering::SeqCst);
            return None;
        }
        ours.then(|| match deleted.load(Ordering::SeqCst) {
            true => ScriptedResponse::status(404),
            false => ScriptedResponse::json(200, edited_json("8142", "blocked, really")),
        })
    })
    .await;
    let bot = governed(&mock, busy_at_the_delete(20));
    for delivery in [create("8142", "blocked"), edit("8142")] {
        assert_eq!(bot.process(delivery).await, ActivationOutcome::Waiting);
    }
    bot.activation.finish(GRACE).await;
    assert_eq!(deletes(&mock), [delete_path("8142")]);
    assert_eq!(bot.ledger.violations(), 1);
    mock.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_protected_author_is_counted_only_for_what_is_there_after_the_wait() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for (content, counted) in [("blocked", 1), ("hello", 0)] {
        let now = Arc::new(Mutex::new("blocked"));
        let text = now.clone();
        let mock = discord_with([], move |request| {
            if request.path.ends_with("8143") {
                let message = edited_json("8143", *text.lock().unwrap());
                return Some(ScriptedResponse::json(200, message));
            }
            let mut guild = guild_json();
            guild["roles"][1]["permissions"] = json!("8");
            let is_guild = request.path.ends_with(STAGING_GUILD_ID);
            is_guild.then(|| ScriptedResponse::json(200, guild))
        })
        .await;
        let bot = governed(&mock, busy_at(0, 4, 15));
        let first = bot.process(create("8143", "blocked")).await;
        assert_eq!(first, ActivationOutcome::Waiting);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(calls(&mock).len(), 4, "it waits for the message");
        *now.lock().unwrap() = content;
        bot.activation.finish(GRACE).await;
        assert_eq!(calls(&mock).len(), 5, "{content}");
        assert!(deletes(&mock).is_empty(), "{content}");
        assert_eq!(bot.ledger.violations(), counted, "{content}");
        mock.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_delete_without_a_lane_still_looks_at_the_message() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for failure in [AdmissionError::Storage, AdmissionError::Deadline] {
        for (content, counted) in [("blocked", 1), ("hello", 0)] {
            let case = format!("{failure:?} {content}");
            let mock = discord_with([], move |request| {
                let ours = request.path.ends_with("8144");
                ours.then(|| ScriptedResponse::json(200, message_json("8144", content)))
            })
            .await;
            let bot = governed(&mock, busy_at_the_delete(1));
            bot.lane.fails_at.store(7, Ordering::SeqCst);
            *bot.lane.failure.lock().unwrap() = failure;
            let first = bot.process(create("8144", "blocked")).await;
            assert_eq!(first, ActivationOutcome::Waiting);
            let (log, _logging) = Log::start();
            let started = Instant::now();
            bot.activation.finish(GRACE).await;
            let took = started.elapsed();
            assert!(took < Duration::from_secs(1), "{case}: {took:?}");
            assert_eq!(calls(&mock).len(), 8, "{case}: the message is read once");
            assert!(deletes(&mock).is_empty(), "{case}");
            assert_eq!(bot.ledger.violations(), counted, "{case}");
            if counted == 1 {
                assert_never_sent(&bot, &mock, &log, "8144", &case).await;
            }
            mock.shutdown().await;
        }
    }
}

async fn assert_never_sent(bot: &Governed, mock: &MockRest, log: &Log, id: &str, case: &str) {
    let refused = duplicate(false, CompletionKind::SanctionRefused);
    let (made, counted) = (calls(mock), bot.ledger.violations());
    let sent = |(method, _): &&(String, String)| method != "GET";
    assert_eq!(made.iter().find(sent), None, "{case}");
    let logged = log.text();
    assert_eq!(logged.lines().count(), 1, "{case}: {logged}");
    assert!(
        logged.contains("automod delete not sent; counted message left up")
            && logged.contains(&format!("message_id={id}")),
        "{case}: {logged}"
    );
    let bad = || create(id, "blocked");
    assert_eq!(bot.process(bad()).await, refused, "{case}: sent again");
    let next = bot.recovered().await;
    next.activation.finish(GRACE).await;
    assert_eq!(next.process(bad()).await, refused, "{case}: next process");
    assert_eq!(calls(mock), made, "{case}: replay");
    assert_eq!(bot.ledger.violations(), counted, "{case}: replay");
    assert!(!bot.lane.held.load(Ordering::SeqCst), "{case}: lane held");
}

/// So many refusals of one call take a second, which is too long for the facts.
const LATE: u32 = 50;

/// The task comes late to the lane for the delete and checks again there. If that check does
/// not end, nothing is counted or deleted, the lane is free, and a later look ends it.
#[tokio::test(start_paused = true)]
async fn a_second_check_that_does_not_end_changes_nothing() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for case in ["read fails", "rate limit", "stop"] {
        let (servers, authors) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let mock = discord_with([], move |request| {
            if request.method != "GET" {
                return None;
            }
            let mut answer = good_read(&request.path);
            if request.path.ends_with(STAGING_GUILD_ID) {
                let third = servers.fetch_add(1, Ordering::SeqCst) == 2;
                match case {
                    "read fails" if third => answer = ScriptedResponse::status(503),
                    "stop" if third => answer = answer.delayed(Duration::from_secs(4)),
                    _ => {}
                }
            } else if request.path.ends_with(AUTHOR) {
                let second = authors.fetch_add(1, Ordering::SeqCst) == 1;
                if case == "rate limit" && second {
                    let bucket = [
                        ("x-ratelimit-remaining", "0"),
                        ("x-ratelimit-reset-after", "5"),
                    ];
                    let bucket = bucket.map(|(name, value)| (name.to_owned(), value.to_owned()));
                    answer.headers.extend(bucket);
                }
            }
            Some(answer)
        })
        .await;
        let bot = governed(&mock, busy_at_the_delete(LATE));
        let first = bot.process(create("8148", "blocked")).await;
        assert_eq!(first, ActivationOutcome::Waiting, "{case}");
        let (mut before, mut in_the_check) = (0, 0);
        while in_the_check == 0 || (case != "stop" && bot.lane.held.load(Ordering::SeqCst)) {
            tokio::time::sleep(Duration::from_millis(1)).await;
            let made = calls(&mock).len();
            before = if made <= 7 { made } else { before };
            in_the_check = made - before;
        }
        assert_eq!((before, in_the_check), (7, 1), "{case}: {:?}", calls(&mock));
        assert_eq!(totals(&bot, &mock), (0, 0), "{case}");
        if case == "stop" {
            bot.activation.finish(Duration::ZERO).await;
            assert_eq!(calls(&mock).len(), 8, "{case}: no read after it");
            assert!(!bot.lane.held.load(Ordering::SeqCst), "{case}");
            assert_eq!(totals(&bot, &mock), (0, 0), "{case}");
            bot.recovered().await.activation.finish(GRACE).await;
        } else {
            bot.activation.finish(GRACE).await;
        }
        assert_eq!(totals(&bot, &mock), (1, 1), "{case}");
        mock.shutdown().await;
    }
}

/// The pause of a rate limit before the read of the author makes the answer about the server
/// old, as a busy lane does.
#[tokio::test(start_paused = true)]
async fn a_rate_limit_between_the_checks_counts_as_waiting() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for (pause, checks) in [("0.3", 1), ("4", 2)] {
        let authors = AtomicUsize::new(0);
        let mock = discord_with([], move |request| {
            let author = request.path.ends_with(AUTHOR);
            let first = author && authors.fetch_add(1, Ordering::SeqCst) == 0;
            first.then(|| {
                let mut answer = good_read(&request.path);
                let bucket = [
                    ("x-ratelimit-remaining", "0"),
                    ("x-ratelimit-reset-after", pause),
                ];
                let bucket = bucket.map(|(name, value)| (name.to_owned(), value.to_owned()));
                answer.headers.extend(bucket);
                answer
            })
        })
        .await;
        let bot = governed(&mock, busy_at_the_delete(0));
        let first = bot.process(create("8149", "blocked")).await;
        assert_eq!(first, ActivationOutcome::Waiting, "{pause}");
        bot.activation.finish(GRACE).await;
        let made = calls(&mock);
        for (path, by_the_worker) in [(STAGING_GUILD_ID, 1), (AUTHOR, 1)] {
            let reads = made.iter().filter(|(_, read)| read.ends_with(path));
            assert_eq!(reads.count(), by_the_worker + checks, "{pause}: {path}");
        }
        assert_eq!(totals(&bot, &mock), (1, 1), "{pause}");
        mock.shutdown().await;
    }
}

struct OutsideFacts(ActionExecutor);

impl AutomodFacts for OutsideFacts {
    async fn fetch_message(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &LaneUse<'_>,
    ) -> Option<FetchedMessage> {
        None
    }

    async fn target_facts(&self, _: &MessageSubject, lane: &LaneUse<'_>) -> Option<TargetFacts> {
        let bot = lane.bot_user_id(&self.0).await.ok()?;
        (bot.to_string() == BOT).then(|| target_facts(false, 1))
    }

    async fn current_message(
        &self,
        subject: &MessageSubject,
        lane: &LaneUse<'_>,
    ) -> Result<Option<Message>, DiscordError> {
        let path = format!(
            "/channels/{}/messages/{}",
            subject.channel_id, subject.message_id
        );
        let message = lane.get_json(&self.0, &path).await?;
        Ok(message.map(|message| serde_json::from_value(message).unwrap()))
    }
}

#[tokio::test(start_paused = true)]
async fn facts_from_outside_the_crate_can_use_the_lane() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = discord([]).await;
    let bot = governed(&mock, []);
    let facts = OutsideFacts(bot.rest.clone());
    let activation =
        AutomodActivation::new(runtime(true), bot.ledger.clone(), facts, bot.rest.clone());
    let holder = bot.lane.admit().await.unwrap();
    for id in ["8146", "8147"] {
        let first = activation.process(create(id, "blocked"), AT).await;
        assert_eq!(first.outcome, ActivationOutcome::Waiting);
    }
    // The second one comes late to the lane, so it asks the facts again there.
    let late = [0, 0, 0, LATE];
    bot.lane.refusals.lock().unwrap().extend(late);
    holder.complete(None).await.unwrap();
    activation.finish(GRACE).await;
    let paths: Vec<_> = calls(&mock).into_iter().map(|(_, path)| path).collect();
    let own = "/api/v10/users/@me";
    let [first, second] = ["8146", "8147"].map(delete_path);
    let expected = [own, &first, &first, own, own, &second, &second];
    assert_eq!(paths, expected);
    assert_eq!(deletes(&mock), [first, second]);
    assert_eq!(bot.ledger.violations(), 2);
    assert_eq!(bot.lane.holds.load(Ordering::SeqCst), 5);
    mock.shutdown().await;
}

/// The database allows each statement 15 s, so none of these fails. Together they take longer
/// than a delete may keep the lane.
#[tokio::test(start_paused = true)]
async fn a_slow_claim_store_does_not_keep_the_lane_from_other_calls() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = discord([]).await;
    let bot = governed(&mock, busy_at_the_delete(2));
    let (log, _logging) = Log::start();
    let first = bot.process(create("8149", "blocked")).await;
    assert_eq!(first, ActivationOutcome::Waiting);
    for step in [Step::Claim, Step::Count, Step::Fence] {
        bot.ledger.set_slow(step, Duration::from_secs(14));
    }
    let (tick, mut kept, mut longest) =
        (Duration::from_millis(100), Duration::ZERO, Duration::ZERO);
    for _ in 0..600 {
        tokio::time::sleep(tick).await;
        let held = bot.lane.held.load(Ordering::SeqCst);
        kept = if held { kept + tick } else { Duration::ZERO };
        longest = longest.max(kept);
    }
    assert_eq!(bot.ledger.open_claims(), 0, "all three steps have ended");
    let about_30_s = Duration::from_secs(29)..Duration::from_secs(31);
    assert!(
        about_30_s.contains(&longest),
        "the delete kept the lane {longest:?}"
    );
    for step in [Step::Claim, Step::Count, Step::Fence] {
        bot.ledger.set_slow(step, Duration::ZERO);
    }
    assert_eq!(bot.ledger.violations(), 1);
    assert_never_sent(&bot, &mock, &log, "8149", "slow store").await;
    mock.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_delete_whose_hold_ran_out_is_settled_as_never_sent() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for (waited, step, secs, sent) in [
        (false, Step::Claim, 31, true),
        (false, Step::Count, 29, true),
        (false, Step::Count, 31, false),
        (false, Step::Fence, 31, false),
        (true, Step::Claim, 29, true),
        (true, Step::Claim, 31, false),
        (true, Step::Count, 31, false),
        (true, Step::Fence, 31, false),
    ] {
        let case = format!("waited {waited}, {step:?} takes {secs} s");
        let mock = discord([]).await;
        let bot = governed(
            &mock,
            if waited {
                busy_at_the_delete(2)
            } else {
                vec![]
            },
        );
        bot.ledger.seed_violations(2);
        let (log, _logging) = Log::start();
        let bad = || create("8145", "blocked");
        if waited {
            assert_eq!(bot.process(bad()).await, ActivationOutcome::Waiting);
        }
        bot.ledger.set_slow(step, Duration::from_secs(secs));
        if waited {
            bot.activation.finish(GRACE).await;
        } else {
            let result = bot.activation.process(bad(), AT).await.outcome;
            let expected = if sent {
                completed(true, CompletionKind::TimedOut)
            } else {
                completed(false, CompletionKind::SanctionRefused)
            };
            assert_eq!(result, expected, "{case}");
        }
        bot.ledger.set_slow(step, Duration::ZERO);
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(bot.ledger.violations(), 3, "{case}");
        if sent {
            let replay = bot.process(bad()).await;
            assert_eq!(replay, duplicate(true, CompletionKind::TimedOut), "{case}");
            assert_eq!(deletes(&mock), [delete_path("8145")], "{case}");
        } else {
            assert_never_sent(&bot, &mock, &log, "8145", &case).await;
        }
        mock.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_clean_edit_behind_its_waiting_message_ends_in_no_sanction() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = discord_with([], |request| {
        let is_message = request.method == "GET" && request.path.ends_with("8141");
        is_message.then(|| ScriptedResponse::json(200, edited_json("8141", "hello")))
    })
    .await;
    let bot = governed(&mock, []);
    let holder = bot.lane.admit().await.unwrap();
    for delivery in [create("8141", "blocked"), edit("8141")] {
        assert_eq!(bot.process(delivery).await, ActivationOutcome::Waiting);
    }
    holder.complete(None).await.unwrap();
    bot.activation.finish(GRACE).await;
    let mut settled = edit("8141");
    settled.edited_timestamp_ms = None;
    assert_eq!(
        bot.process(settled).await,
        ActivationOutcome::Duplicate(Some(StoredOutcome {
            matched: false,
            deleted: false,
            outcome: CompletionKind::Accepted,
        }))
    );
    assert!(deletes(&mock).is_empty());
    assert_eq!(bot.ledger.violations(), 0);
    mock.shutdown().await;
}

#[derive(Debug, Clone, Copy)]
enum Taker {
    Lookup(u64),
    Other(u64),
}
use Taker::{Lookup, Other};

/// After automod had the lane so many times, the taker is next. The worker takes it
/// for four reads and for the delete. So does the task, but it reads the bot's own id
/// only once, and it reads the message while it has the lane for the delete.
type Plan = Vec<(usize, Taker)>;

struct PlannedLane {
    held: AtomicBool,
    calls: AtomicUsize,
    plan: Mutex<VecDeque<(usize, Taker)>>,
    lookup_due: AtomicBool,
    lookup_ms: AtomicU64,
    lookups: OnceLock<ActionExecutor>,
}

impl PlannedLane {
    fn next_taker(self: &Arc<Self>) {
        let taker = {
            let (mut plan, calls) = (self.plan.lock().unwrap(), self.calls.load(Ordering::SeqCst));
            let due = plan.front().is_some_and(|(after, _)| *after == calls);
            due.then(|| plan.pop_front().unwrap().1)
        };
        let lane = self.clone();
        match taker {
            None => {}
            Some(Other(ms)) => {
                self.held.store(true, Ordering::SeqCst);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                    lane.held.store(false, Ordering::SeqCst);
                    lane.next_taker();
                });
            }
            Some(Lookup(ms)) => {
                self.lookup_ms.store(ms, Ordering::SeqCst);
                self.lookup_due.store(true, Ordering::SeqCst);
                tokio::spawn(async move { lane.lookups.get().unwrap().servers().await.unwrap() });
            }
        }
    }
}

struct LaneCaller {
    key: TokenKey,
    lane: Arc<PlannedLane>,
    is_lookup: bool,
}

impl std::fmt::Debug for LaneCaller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LaneCaller")
    }
}

struct PlannedRelease(Arc<PlannedLane>, bool);

impl SendCompletion for PlannedRelease {
    fn complete(
        self: Box<Self>,
        _: Option<SendCooldown>,
    ) -> AdmissionFuture<'static, Result<(), AdmissionError>> {
        let Self(lane, is_lookup) = *self;
        lane.held.store(false, Ordering::SeqCst);
        lane.calls
            .fetch_add(usize::from(!is_lookup), Ordering::SeqCst);
        lane.next_taker();
        Box::pin(ready(Ok(())))
    }
}

impl SendAdmission for LaneCaller {
    fn token_key(&self) -> &TokenKey {
        &self.key
    }

    fn admit(&self) -> AdmissionFuture<'_, Result<AdmissionPermit, AdmissionError>> {
        Box::pin(async move {
            while !self.is_lookup && self.lane.lookup_due.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            if self.lane.held.swap(true, Ordering::SeqCst) {
                return Err(AdmissionError::Blocked);
            }
            if self.is_lookup {
                self.lane.lookup_due.store(false, Ordering::SeqCst);
            }
            let release = PlannedRelease(self.lane.clone(), self.is_lookup);
            Ok(AdmissionPermit::new(Box::new(release)))
        })
    }
}

struct Planned {
    mock: MockRest,
    lane: Arc<PlannedLane>,
    ledger: MemLedger,
    rest: ActionExecutor,
    changed: Arc<Mutex<Option<Change>>>,
}

/// From now on, a read whose path ends like this gets this answer.
type Change = (&'static str, ScriptedResponse);

const ANSWER: Duration = Duration::from_millis(150);

const PLANNED_BAD: &str = "8150";

impl Planned {
    async fn new(plan: &Plan, ledger: MemLedger) -> Self {
        let _ = two_bot_testsupport::rustls_provider().install_default();
        let lane = Arc::new(PlannedLane {
            held: AtomicBool::default(),
            calls: AtomicUsize::default(),
            plan: Mutex::new(plan.iter().copied().collect()),
            lookup_due: AtomicBool::default(),
            lookup_ms: AtomicU64::default(),
            lookups: OnceLock::new(),
        });
        let planned = lane.clone();
        let changed = Arc::<Mutex<Option<Change>>>::default();
        let now = changed.clone();
        let mock = MockRest::with_responder(move |request| {
            if request.path.contains("/users/@me/guilds") {
                let ms = planned.lookup_ms.load(Ordering::SeqCst);
                return ScriptedResponse::json(200, json!([{"id": STAGING_GUILD_ID}]))
                    .delayed(Duration::from_millis(ms));
            }
            let answer = if request.method == "DELETE" {
                ScriptedResponse::status(204)
            } else {
                let changed = now.lock().unwrap().clone();
                changed
                    .filter(|(read, _)| request.path.ends_with(read))
                    .map_or_else(|| good_read(&request.path), |(_, answer)| answer)
            };
            answer.delayed(ANSWER)
        })
        .await;
        let caller = |is_lookup| {
            let admission = Arc::new(LaneCaller {
                key: TokenKey::for_bot_token(TOKEN).unwrap(),
                lane: lane.clone(),
                is_lookup,
            });
            ActionExecutor::with_admission(TOKEN.to_owned(), Some(mock.origin()), admission)
                .unwrap()
        };
        let _ = lane.lookups.set(caller(true));
        lane.next_taker();
        Self {
            rest: caller(false),
            mock,
            lane,
            ledger,
            changed,
        }
    }

    fn start(&self) -> LaneActivation {
        lane_activation(true, &self.ledger, &self.rest, &Live::default())
    }

    fn totals(&self) -> (usize, u64) {
        (deletes(&self.mock).len(), self.ledger.violations())
    }
}

async fn one_delete_and_one_violation(plan: &Plan) -> Duration {
    let bot = Planned::new(plan, MemLedger::default()).await;
    let automod = bot.start();
    let mut longest = Duration::ZERO;
    let deliveries = std::iter::once(create(PLANNED_BAD, "blocked"))
        .chain((8160..8240).map(|id| create(&id.to_string(), &format!("hello {id}"))));
    for delivery in deliveries {
        let bad = delivery.message_id == PLANNED_BAD;
        let began = Instant::now();
        let result = automod.process(delivery, AT).await;
        longest = longest.max(began.elapsed());
        if !bad {
            assert_eq!(result.disposition, FunnelDisposition::Accept, "{plan:?}");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    automod.finish(GRACE).await;
    assert_eq!(bot.totals(), (1, 1), "{plan:?}");
    assert!(bot.lane.plan.lock().unwrap().is_empty(), "{plan:?} ran");
    for process in [automod, bot.start()] {
        let replay = process.process(create(PLANNED_BAD, "blocked"), AT).await;
        assert_eq!(replay.outcome, duplicate(true, CompletionKind::Deleted));
        process.finish(GRACE).await;
    }
    assert_eq!(bot.totals(), (1, 1), "{plan:?} replayed");
    bot.mock.shutdown().await;
    longest
}

#[tokio::test(start_paused = true)]
async fn a_lookup_delays_a_delete_but_never_costs_it() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for ms in [4_000, 4_900] {
        let mut plans = vec![vec![(4, Lookup(ms))]];
        plans.extend((5..=7).map(|after| vec![(4, Lookup(500)), (after, Lookup(ms))]));
        plans.extend((0..=4).map(|after| vec![(0, Other(300)), (after, Lookup(ms))]));
        for plan in plans {
            let held = one_delete_and_one_violation(&plan).await;
            assert!(held < Duration::from_secs(1), "{plan:?}: worker {held:?}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_change_during_any_wait_decides_about_the_delete() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let edited = |content| ScriptedResponse::json(200, edited_json(PLANNED_BAD, content));
    let plans = [7, 8].into_iter().flat_map(|after| {
        [
            vec![(4, Lookup(500)), (after, Lookup(4_900))],
            vec![(4, Other(500)), (after, Other(2_300))],
        ]
    });
    let mut wrong = Vec::new();
    let mut left_up = 0;
    for plan in plans {
        for (change, now, still_bad) in [
            ("edited, still bad", edited("blocked, really"), true),
            ("edited clean", edited("hello"), false),
            ("gone", ScriptedResponse::status(404), false),
        ] {
            for ms in [600, 1_600, 2_400, 3_900, 5_400, 6_400] {
                let bot = Planned::new(&plan, MemLedger::default()).await;
                let automod = bot.start();
                let changes_at = Instant::now() + Duration::from_millis(ms);
                let first = automod.process(create(PLANNED_BAD, "blocked"), AT).await;
                assert_eq!(first.outcome, ActivationOutcome::Waiting);
                tokio::time::sleep_until(changes_at).await;
                *bot.changed.lock().unwrap() = Some((PLANNED_BAD, now.clone()));
                automod.finish(GRACE).await;
                let requests = bot.mock.requests();
                let delete = requests.iter().find(|call| call.method == "DELETE");
                let in_time = delete.is_some_and(|call| call.received_at <= changes_at + ANSWER);
                let enforced = usize::from(still_bad || in_time);
                left_up += 1 - enforced;
                let replayed = bot.start();
                let _ = replayed.process(create(PLANNED_BAD, "blocked"), AT).await;
                replayed.finish(GRACE).await;
                if bot.totals() != (enforced, enforced as u64) {
                    let late = delete.map(|call| call.received_at - changes_at);
                    wrong.push(format!(
                        "{plan:?}, {change} at {ms} ms: {:?}, delete {late:?} later",
                        bot.totals()
                    ));
                }
                bot.mock.shutdown().await;
            }
        }
    }
    assert!(wrong.is_empty(), "{:#?}", wrong);
    assert!(left_up >= 12, "only {left_up} changes came during a wait");
}

/// The author becomes protected while automod waits for the lane. It may not delete on what it
/// read before a long wait. The reads after the change and [`FACTS_WAIT`] are all it may take.
#[tokio::test(start_paused = true)]
async fn an_author_protected_during_any_wait_keeps_the_message() {
    const MAY_TAKE: Duration = Duration::from_millis(750 + 3 * 150 + 100);
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mut staff_role = guild_json();
    staff_role["roles"][1]["permissions"] = json!(DANGEROUS_PERMISSIONS.to_string());
    let mut owner = guild_json();
    owner["owner_id"] = json!(AUTHOR);
    let changes = [
        ("nothing", None),
        ("the role is staff", Some((STAGING_GUILD_ID, staff_role))),
        ("owns the server", Some((STAGING_GUILD_ID, owner))),
        (
            "joins the staff",
            Some((AUTHOR, member_json(AUTHOR, STAFF_ROLE))),
        ),
    ];
    let mut plans = Vec::new();
    for taker in [Other(2_300), Lookup(4_900)] {
        plans.extend([5, 6, 7].map(|after| vec![(4, Other(300)), (after, taker)]));
        let again = [7, 10, 13].map(|after| (after, taker));
        plans.push([vec![(4, Other(300))], again.to_vec()].concat());
    }
    plans.push(
        [(4, 300), (5, 700), (6, 700), (7, 700)]
            .map(|(after, ms)| (after, Other(ms)))
            .to_vec(),
    );
    let (mut late, mut kept) = (Vec::new(), 0);
    for (change, now) in changes {
        for plan in &plans {
            for ms in [1_000, 2_000, 2_600, 3_400, 5_000] {
                let bot = Planned::new(plan, MemLedger::default()).await;
                let automod = bot.start();
                let changes_at = Instant::now() + Duration::from_millis(ms);
                let first = automod.process(create(PLANNED_BAD, "blocked"), AT).await;
                assert_eq!(first.outcome, ActivationOutcome::Waiting);
                tokio::time::sleep_until(changes_at).await;
                *bot.changed.lock().unwrap() = now
                    .clone()
                    .map(|(read, body)| (read, ScriptedResponse::json(200, body)));
                automod.finish(GRACE).await;
                let requests = bot.mock.requests();
                let delete = requests.iter().find(|call| call.method == "DELETE");
                kept += usize::from(delete.is_none());
                assert_eq!(bot.totals(), (usize::from(delete.is_some()), 1), "{plan:?}");
                if now.is_none() {
                    assert!(delete.is_some(), "{plan:?}");
                } else if let Some(delete) =
                    delete.filter(|c| c.received_at > changes_at + MAY_TAKE)
                {
                    let after = delete.received_at - changes_at;
                    late.push(format!(
                        "{change} at {ms} ms, {plan:?}: deleted {after:?} later"
                    ));
                }
                bot.mock.shutdown().await;
            }
        }
    }
    assert!(late.is_empty(), "{} late: {late:#?}", late.len());
    assert!(kept > 40, "only {kept} changes came in time");
}

#[tokio::test(start_paused = true)]
async fn a_lookup_ahead_of_a_read_of_the_worker_holds_it_once() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for after in 1..=3 {
        let held = one_delete_and_one_violation(&vec![(after, Lookup(4_000))]).await;
        assert!(held < Duration::from_secs(5), "{after}: worker {held:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_lookup_does_not_use_up_the_wait_for_other_calls() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for after in [0, 4] {
        let holds = [Other(300), Lookup(2_300), Other(300)];
        let mut plan = vec![(0, Other(300))];
        plan.extend(holds.map(|taker| (after, taker)));
        one_delete_and_one_violation(&plan).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_crash_while_a_match_waits_leaves_it_to_the_next_process() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let new = || create(PLANNED_BAD, "blocked");
    let edited = || edit(PLANNED_BAD);
    let cases: [(Plan, &dyn Fn() -> MessageDelivery); 4] = [
        (vec![(0, Other(1_000))], &new),
        (vec![(0, Other(300)), (4, Other(1_000))], &new),
        (vec![(4, Lookup(500)), (7, Lookup(4_000))], &new),
        (vec![(0, Other(300)), (6, Other(1_000))], &edited),
    ];
    for (plan, delivery) in cases {
        let bot = Planned::new(&plan, MemLedger::default()).await;
        let automod = bot.start();
        let first = automod.process(delivery(), AT).await;
        assert_eq!(first.outcome, ActivationOutcome::Waiting);
        let mut crashes = Vec::new();
        while !bot.ledger.delete_started() {
            // 10 s. The paused clock would run on for ever, one copy at a time.
            assert!(crashes.len() < 100, "{plan:?}: the delete never started");
            assert!(bot.ledger.claims_made() <= 1, "{plan:?}");
            crashes.push(bot.ledger.after_a_crash());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(crashes.len() > 10, "{plan:?}: {}", crashes.len());
        for (index, ledger) in crashes.into_iter().enumerate() {
            let is_stored = ledger.claims() == 1;
            let is_new = delivery().kind == MessageDeliveryKind::Create;
            assert!(is_stored || !is_new, "{plan:?} {index}");
            let next = Planned::new(&vec![], ledger).await;
            let process = next.start();
            process.recover(ready(())).await;
            process.finish(GRACE).await;
            let found = usize::from(is_stored);
            assert_eq!(next.totals(), (found, found as u64), "{plan:?} {index}");
            let replay = process.process(delivery(), AT).await;
            let expected = if is_stored {
                duplicate(true, CompletionKind::Deleted)
            } else {
                completed(true, CompletionKind::Deleted)
            };
            assert_eq!(replay.outcome, expected, "{plan:?} {index}");
            assert_eq!(next.totals(), (1, 1), "{plan:?} {index}");
            next.mock.shutdown().await;
        }
        bot.mock.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_match_that_another_process_finished_is_not_deleted_again() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let plan = vec![(0, Other(300)), (4, Other(2_000))];
    let bot = Planned::new(&plan, MemLedger::default()).await;
    let automod = bot.start();
    let first = automod.process(create(PLANNED_BAD, "blocked"), AT).await;
    assert_eq!(first.outcome, ActivationOutcome::Waiting);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let other = Planned::new(&vec![], bot.ledger.clone()).await;
    let process = other.start();
    let replay = process.process(create(PLANNED_BAD, "blocked"), AT);
    let deleted = completed(true, CompletionKind::Deleted);
    assert_eq!(replay.await.outcome, deleted);
    automod.finish(GRACE).await;
    assert_eq!(bot.totals(), (0, 1));
    assert_eq!(other.totals(), (1, 1));
    bot.mock.shutdown().await;
    other.mock.shutdown().await;
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    fn start() -> (Self, tracing::subscriber::DefaultGuard) {
        let log = Self::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(move || writer.clone())
            .finish();
        (log, tracing::subscriber::set_default(subscriber))
    }

    fn text(&self) -> String {
        let text = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        text.trim_start().to_owned()
    }
}

#[derive(Debug, Clone, Copy)]
enum Store {
    Works,
    HasOtherOwner,
    Fails,
}

#[tokio::test(start_paused = true)]
async fn a_claim_that_fails_after_the_wait_is_logged_and_changes_nothing() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let failed = "WARN two_bot_discord::automod_activation: \
                  automod claim unavailable error=store is down\n";
    for (store, logged, enforced) in [
        (Store::Works, "", 1),
        (Store::HasOtherOwner, "", 0),
        (Store::Fails, failed, 0),
    ] {
        let (log, _logging) = Log::start();
        let mock = discord([]).await;
        let bot = governed(&mock, busy_at_the_delete(10));
        let bad = || create("8131", "blocked");
        assert_eq!(bot.process(bad()).await, ActivationOutcome::Waiting);
        match store {
            Store::Works => {}
            Store::HasOtherOwner => {
                let key = DeliveryKey::from_delivery(&bad(), false).unwrap();
                let other = bot.ledger.ledger_claim(&key).await;
                assert!(matches!(other, Ok(LedgerClaim::Preserved(..))));
            }
            Store::Fails => bot.ledger.0.fail_claims.store(true, Ordering::SeqCst),
        }
        bot.activation.finish(GRACE).await;

        assert_eq!(log.text(), logged, "{store:?}");
        assert_eq!(deletes(&mock).len(), enforced, "{store:?}");
        assert_eq!(bot.ledger.violations(), enforced as u64, "{store:?}");

        if matches!(store, Store::Fails) {
            bot.ledger.0.fail_claims.store(false, Ordering::SeqCst);
            let deleted = completed(true, CompletionKind::Deleted);
            assert_eq!(bot.process(bad()).await, deleted, "a replay");
            assert_eq!((deletes(&mock).len(), bot.ledger.violations()), (1, 1));
        }
        mock.shutdown().await;
    }
}

fn left_by_the_stop(waiting: usize, stored: usize) -> String {
    format!(
        "WARN two_bot_discord::automod_activation: \
         automod stopped with waiting deliveries waiting={waiting} stored={stored}\n"
    )
}

#[tokio::test(start_paused = true)]
async fn a_stop_counts_the_delivery_that_the_task_was_handling() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let new = |id: u32| create(&id.to_string(), "blocked");
    let edited = |id: u32| edit(&id.to_string());
    let mut cases: Vec<(&dyn Fn(u32) -> MessageDelivery, _, _)> =
        vec![(&new, 0, 1), (&edited, 0, 0), (&edited, 0, 1)];
    cases.extend((0..4).map(|call| (&new as _, 4, call)));
    for (delivery, worker, call) in cases {
        for waiting in [1, 3] {
            let case = format!("{worker} {call}, {waiting} waiting");
            let (log, _logging) = Log::start();
            let mock = discord([]).await;
            let bot = governed(&mock, busy_at(worker, call, u32::MAX));
            for id in 8141..8141 + waiting {
                let waits = bot.process(delivery(id)).await;
                assert_eq!(waits, ActivationOutcome::Waiting, "{case}");
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert_eq!(calls(&mock).len(), worker + call, "{case}: it waits there");
            bot.activation.finish(Duration::ZERO).await;
            let waiting = waiting as usize;
            let is_new = delivery(8141).kind == MessageDeliveryKind::Create;
            let stored = if is_new { waiting } else { 0 };
            assert_eq!(log.text(), left_by_the_stop(waiting, stored), "{case}");
            assert!(deletes(&mock).is_empty(), "{case}");
            assert_eq!(bot.ledger.violations(), 0, "{case}");
            mock.shutdown().await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_stop_during_the_last_read_leaves_the_message_to_a_replay() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let slow = AtomicBool::new(true);
    let mock = discord_with([], move |request| {
        let read = request.method == "GET" && request.path.ends_with("8146");
        (read && slow.swap(false, Ordering::SeqCst))
            .then(|| good_read(&request.path).delayed(Duration::from_secs(2)))
    })
    .await;
    let bot = governed(&mock, busy_at_the_delete(10));
    let (log, _logging) = Log::start();
    let first = bot.process(create("8146", "blocked")).await;
    assert_eq!(first, ActivationOutcome::Waiting);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(calls(&mock).len(), 8, "it reads the message");
    bot.activation.finish(Duration::ZERO).await;
    assert_eq!(log.text(), left_by_the_stop(1, 1));
    assert!(deletes(&mock).is_empty());
    assert_eq!(bot.ledger.violations(), 0);
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert!(!bot.lane.held.load(Ordering::SeqCst), "the lane is free");

    let replay = bot.restarted(true).process(create("8146", "blocked")).await;
    assert_eq!(replay, completed(true, CompletionKind::Deleted));
    assert_eq!((deletes(&mock).len(), bot.ledger.violations()), (1, 1));
    mock.shutdown().await;
}

#[derive(Debug, Clone, Copy)]
enum Ending {
    Drained,
    DeleteSent,
    CleanedUp,
    Deleted,
    ReadRefused,
}

#[tokio::test(start_paused = true)]
async fn a_stop_adds_no_warning_about_a_delivery_that_ended_by_itself() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let read_refused = format!(
        "WARN two_bot_discord::automod_activation: \
         automod_facts_read_failed step=\"message\" cause=\"rejected\"\n \
         WARN two_bot_discord::automod_activation: \
         automod_channel_unreadable channel_id=\"{CHANNEL}\"\n"
    );
    for (ending, logged, enforced) in [
        (Ending::Drained, "", 3),
        (Ending::DeleteSent, "", 1),
        (Ending::CleanedUp, "", 0),
        (Ending::Deleted, "", 0),
        (Ending::ReadRefused, &read_refused, 0),
    ] {
        let (log, _logging) = Log::start();
        let mock = discord_with([], move |request| {
            let (_, id) = request.path.split_once("/messages/")?;
            let answer = match (ending, request.method.as_str()) {
                (Ending::DeleteSent, "DELETE") => ScriptedResponse::status(204),
                (Ending::CleanedUp, "GET") => {
                    ScriptedResponse::json(200, message_json(id, "hello"))
                }
                (Ending::Deleted, "GET") => ScriptedResponse::status(404),
                (Ending::ReadRefused, "GET") => ScriptedResponse::status(403),
                _ => return None,
            };
            Some(answer.delayed(Duration::from_secs(2)))
        })
        .await;
        let bot = governed(&mock, busy_at_the_delete(10));
        let ids: &[&str] = match ending {
            Ending::Drained => &["8143", "8144", "8145", "8143"],
            _ => &["8143"],
        };
        for id in ids {
            let waits = bot.process(create(id, "blocked")).await;
            assert_eq!(waits, ActivationOutcome::Waiting, "{ending:?}");
        }
        let (wait, grace) = match ending {
            Ending::Drained => (Duration::ZERO, GRACE),
            _ => (Duration::from_secs(1), Duration::ZERO),
        };
        tokio::time::sleep(wait).await;
        bot.activation.finish(grace).await;
        assert_eq!(log.text(), logged, "{ending:?}");
        assert_eq!(deletes(&mock).len(), enforced, "{ending:?}");
        assert_eq!(bot.ledger.violations(), enforced as u64, "{ending:?}");
        mock.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_stop_during_a_lookup_sends_and_counts_nothing() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let plan = vec![(4, Lookup(500)), (7, Lookup(4_000))];
    let bot = Planned::new(&plan, MemLedger::default()).await;
    let automod = bot.start();
    let (log, _logging) = Log::start();
    let _ = automod.process(create(PLANNED_BAD, "blocked"), AT).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        bot.lane.plan.lock().unwrap().is_empty(),
        "the long one runs"
    );
    automod.finish(Duration::ZERO).await;
    assert_eq!(bot.totals(), (0, 0));
    assert_eq!(log.text(), left_by_the_stop(1, 1));

    let next = bot.start();
    let replay = next.process(create(PLANNED_BAD, "blocked"), AT);
    let deleted = completed(true, CompletionKind::Deleted);
    assert_eq!(replay.await.outcome, deleted);
    assert_eq!(bot.totals(), (1, 1));
    bot.mock.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_lane_taken_for_a_delete_that_is_not_sent_is_given_back() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = discord([]).await;
    let bot = governed(&mock, []);
    bot.ledger.0.refuse_fence.store(true, Ordering::SeqCst);
    let first = bot.process(create("8081", "blocked")).await;
    assert_eq!(
        first,
        ActivationOutcome::Retained(RetainReason::FenceRefused)
    );
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert!(!bot.lane.held.load(Ordering::SeqCst), "the lane is free");

    bot.ledger.0.refuse_fence.store(false, Ordering::SeqCst);
    let second = bot.process(create("8082", "blocked")).await;
    assert_eq!(second, completed(true, CompletionKind::Warned));
    assert_eq!(deletes(&mock), [delete_path("8082")]);
    mock.shutdown().await;
}

/// What Discord answers about one message, which can change during a test.
type MessageNow = Arc<Mutex<Option<ScriptedResponse>>>;

async fn discord_that_changes(id: &'static str) -> (MockRest, MessageNow) {
    let now = MessageNow::default();
    let message = now.clone();
    let mock = discord_with([], move |request| {
        let ours = request.method == "GET" && request.path.ends_with(id);
        message.lock().unwrap().clone().filter(|_| ours)
    })
    .await;
    (mock, now)
}

#[tokio::test(start_paused = true)]
async fn an_old_event_on_a_free_lane_is_judged_by_what_its_message_is_now() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let id = "8201";
    let answer = |message| ScriptedResponse::json(200, message);
    for (case, now, enforced, settled) in [
        ("unchanged", answer(message_json(id, "blocked")), true, true),
        ("bad edit", answer(edited_json(id, "blocked!")), true, true),
        ("cleaned", answer(edited_json(id, "hello")), false, true),
        ("removed", ScriptedResponse::status(404), false, true),
        ("no access", ScriptedResponse::status(403), false, false),
        ("no answer", ScriptedResponse::status(500), false, false),
    ] {
        let (mock, message) = discord_that_changes(id).await;
        let bot = governed(&mock, []);
        *message.lock().unwrap() = Some(now);
        let first = bot.process(create(id, "blocked")).await;
        let expected = match (enforced, settled) {
            (true, _) => completed(true, CompletionKind::Deleted),
            (false, true) => completed(false, CompletionKind::Accepted),
            (false, false) if case == "no answer" => ActivationOutcome::Waiting,
            (false, false) => ActivationOutcome::Unavailable,
        };
        assert_eq!(first, expected, "{case}");
        let totals = (usize::from(enforced), u64::from(enforced));
        assert_eq!((deletes(&mock).len(), bot.ledger.violations()), totals);
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(!bot.lane.held.load(Ordering::SeqCst), "{case}: lane held");

        let made = calls(&mock).len();
        let next = bot.recovered().await;
        next.process(create(id, "blocked")).await;
        next.activation.finish(GRACE).await;
        assert_eq!(calls(&mock).len() == made, settled, "{case}: again");
        assert_eq!((deletes(&mock).len(), bot.ledger.violations()), totals);
        mock.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_message_that_breaks_no_rule_any_more_needs_no_later_look() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for now in [
        ScriptedResponse::status(404),
        ScriptedResponse::json(200, edited_json("8202", "hello")),
    ] {
        let (mock, message) = discord_that_changes("8202").await;
        let bot = leave_a_match(&mock, "8202").await;
        *message.lock().unwrap() = Some(now);
        let waiting = async || {
            let found = bot.ledger.ledger_waiting(STAGING_GUILD_ID).await;
            found.unwrap().len()
        };
        assert_eq!(waiting().await, 1);
        bot.recovered().await.activation.finish(GRACE).await;
        assert_eq!(waiting().await, 0, "the next start has one match less");
        assert_eq!((deletes(&mock).len(), bot.ledger.violations()), (0, 0));
        mock.shutdown().await;
    }
}

fn says(id: &str, content: &str, second: u64) -> MessageDelivery {
    let mut delivery = create(id, content);
    let at = 1_790_899_200_000 + second * 1_000;
    delivery.observed_timestamp_ms = at;
    delivery.snapshot.as_mut().unwrap().observed_timestamp_ms = at;
    delivery
}

fn repeat_rule(count: u32, window_seconds: u64) -> AutomodConfig {
    let mut config = config(true);
    config.policy.repeated_message_count = count;
    config.policy.repeated_message_window_seconds = window_seconds;
    config
}

/// Three equal messages, 5 s apart. The third one waits.
async fn a_waiting_repeat(mock: &MockRest) -> (Governed, AdmissionPermit) {
    let bot = governed(mock, []);
    *bot.live.lock().unwrap() = Some(repeat_rule(3, 30));
    for (id, second) in [("8211", 0), ("8212", 5)] {
        let first = bot.process(says(id, "same words", second)).await;
        assert!(matches!(first, ActivationOutcome::Completed(_)));
    }
    let holder = bot.lane.admit().await.unwrap();
    let third = bot.process(says("8213", "same words", 10)).await;
    assert_eq!(third, ActivationOutcome::Waiting);
    (bot, holder)
}

#[tokio::test(start_paused = true)]
async fn a_repeat_that_waited_is_judged_by_the_repeat_rule_of_now() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for (count, window_seconds, enforced) in [
        (3, 30, true),
        (2, 30, true),
        (3, 10, true),
        (2, 5, true),
        (4, 30, false),
        (20, 30, false),
        (3, 9, false),
        (2, 4, false),
    ] {
        for restarts in [false, true] {
            let case = format!("{count} in {window_seconds} s, restarts: {restarts}");
            let (mock, message) = discord_that_changes("8213").await;
            let mut unchanged = message_json("8213", "same words");
            unchanged["timestamp"] = json!("2026-10-02T00:00:10.000000+00:00");
            *message.lock().unwrap() = Some(ScriptedResponse::json(200, unchanged));
            let (bot, holder) = a_waiting_repeat(&mock).await;
            if restarts {
                bot.activation.finish(Duration::ZERO).await;
            }
            *bot.live.lock().unwrap() = Some(repeat_rule(count, window_seconds));
            holder.complete(None).await.unwrap();
            if restarts {
                bot.recovered().await.activation.finish(GRACE).await;
            } else {
                bot.activation.finish(GRACE).await;
            }
            let totals = (deletes(&mock).len(), bot.ledger.violations());
            let expected = (usize::from(enforced), u64::from(enforced));
            assert_eq!(totals, expected, "{case}");
            mock.shutdown().await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_repeat_made_by_an_edit_is_enforced_after_a_restart_unless_it_changed_again() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let edited_at = |content, time: &str| {
        let mut message = message_json("8223", content);
        message["edited_timestamp"] = json!(time);
        ScriptedResponse::json(200, message)
    };
    let later = "2026-10-02T00:00:09.000000+00:00";
    for (case, then, enforced) in [
        ("unchanged", None, 1),
        ("edited clean", Some(edited_at("hello", later)), 0),
        ("removed", Some(ScriptedResponse::status(404)), 0),
    ] {
        for restarts in [false, true] {
            let case = format!("{case}, restarts: {restarts}");
            let (mock, message) = discord_that_changes("8223").await;
            *message.lock().unwrap() = Some(edited_at("same words", EDITED_AT));
            let bot = governed(&mock, []);
            for (id, content) in [
                ("8221", "same words"),
                ("8222", "same words"),
                ("8223", "hello"),
            ] {
                let first = bot.process(says(id, content, 0)).await;
                assert!(matches!(first, ActivationOutcome::Completed(_)));
            }
            bot.lane.refusals.lock().unwrap().extend(busy_at(6, 3, 60));
            let first = bot.process(edit("8223")).await;
            assert_eq!(first, ActivationOutcome::Waiting, "{case}");
            tokio::time::sleep(Duration::from_secs(1)).await;
            if restarts {
                bot.activation.finish(Duration::ZERO).await;
            }
            bot.lane.refusals.lock().unwrap().clear();
            if then.is_some() {
                *message.lock().unwrap() = then.clone();
            }
            if restarts {
                bot.recovered().await.activation.finish(GRACE).await;
            } else {
                bot.activation.finish(GRACE).await;
            }
            let totals = (deletes(&mock).len(), bot.ledger.violations());
            assert_eq!(totals, (enforced, enforced as u64), "{case}");
            mock.shutdown().await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_new_match_gets_its_own_time_while_older_ones_wait_for_the_lane() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for (busy_for, new_first) in [(1_000, true), (2_400, true), (2_700, false)] {
        for busy_before in [0, 1_000, 5_000, 60_000] {
            let case = format!("busy {busy_before} ms before, {busy_for} ms after");
            let mock = discord([]).await;
            let bot = leave_a_match(&mock, "8231").await;
            let lease = bot.lane.admit().await.unwrap();
            let next = bot.recovered().await;
            tokio::time::sleep(Duration::from_millis(busy_before)).await;
            let live = next.process(create("8232", "blocked")).await;
            assert_eq!(live, ActivationOutcome::Waiting, "{case}");
            tokio::time::sleep(Duration::from_millis(busy_for)).await;
            assert!(calls(&mock).is_empty(), "{case}: the lane is busy");
            lease.complete(None).await.unwrap();
            next.activation.finish(GRACE).await;

            let mut expected = [delete_path("8231"), delete_path("8232")];
            if new_first {
                expected.reverse();
            }
            assert_eq!(deletes(&mock), expected, "{case}");
            assert_eq!(bot.ledger.violations(), 2, "{case}");
            mock.shutdown().await;
        }
    }
}

const READ_AGAIN: &str = "8241";

fn bad_again() -> MessageDelivery {
    create(READ_AGAIN, "blocked")
}

/// Discord answers the next `times` reads of `at` with `failure`.
/// Every path ends like this.
const ANY_READ: &str = "";

async fn discord_that_fails(
    at: &'static str,
    failure: ScriptedResponse,
    times: usize,
) -> (MockRest, Arc<AtomicUsize>) {
    let left = Arc::new(AtomicUsize::new(times));
    let fails = left.clone();
    let mock = discord_with([], move |request| {
        let ours = request.method == "GET" && request.path.ends_with(at);
        let fails_now = ours && fails.load(Ordering::SeqCst) > 0;
        fails_now.then(|| {
            fails.fetch_sub(1, Ordering::SeqCst);
            failure.clone()
        })
    })
    .await;
    (mock, left)
}

fn totals(bot: &Governed, mock: &MockRest) -> (usize, u64) {
    (deletes(mock).len(), bot.ledger.violations())
}

fn reads_of(mock: &MockRest, id: &str) -> usize {
    let read = |(method, path): &&(String, String)| method == "GET" && path.ends_with(id);
    calls(mock).iter().filter(read).count()
}

#[tokio::test(start_paused = true)]
async fn a_read_that_failed_is_made_again_without_a_restart() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let no_answer = ScriptedResponse::status(200).delayed(Duration::from_secs(10));
    let cut_off = ScriptedResponse::json(200, json!({})).truncated_body();
    for (failure, answer) in [
        ("server error", ScriptedResponse::status(500)),
        ("no answer", no_answer),
        ("rate limit", ScriptedResponse::rate_limited(2.0, "2")),
        ("cut off", cut_off),
        (
            "another message",
            ScriptedResponse::json(200, message_json("8132", "hello")),
        ),
    ] {
        for at in [STAGING_GUILD_ID, BOT, AUTHOR, READ_AGAIN] {
            if failure == "another message" && at != READ_AGAIN {
                continue;
            }
            for (busy, times) in [(vec![], 1), (vec![], 3), (busy_at(0, 0, 1), 1)] {
                let case = format!("{failure} at {at}, {times} times, busy {busy:?}");
                let (mock, _) = discord_that_fails(at, answer.clone(), times).await;
                let bot = governed(&mock, busy);
                let first = bot.activation.process(bad_again(), AT).await;
                assert_eq!(first.outcome, ActivationOutcome::Waiting, "{case}");
                assert_eq!(first.disposition, FunnelDisposition::CaptureOnly, "{case}");
                assert_eq!(totals(&bot, &mock), (0, 0), "{case}");
                tokio::time::sleep(Duration::from_secs(100)).await;
                assert_eq!(totals(&bot, &mock), (1, 1), "{case}");

                let made = calls(&mock).len();
                let done = duplicate(true, CompletionKind::Deleted);
                assert_eq!(bot.process(bad_again()).await, done, "{case}: sent again");
                bot.recovered().await.activation.finish(GRACE).await;
                assert_eq!(calls(&mock).len(), made, "{case}: next process");
                mock.shutdown().await;
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_read_that_discord_refuses_waits_for_a_restart() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for at in [STAGING_GUILD_ID, BOT, AUTHOR, READ_AGAIN] {
        for busy in [vec![], busy_at(0, 0, 1)] {
            let refusal = ScriptedResponse::status(403);
            let (mock, left) = discord_that_fails(at, refusal, usize::MAX).await;
            let bot = governed(&mock, busy);
            bot.process(bad_again()).await;
            tokio::time::sleep(Duration::from_secs(20 * 60)).await;
            assert_eq!(reads_of(&mock, at), 1, "{at}");
            let (log, _logging) = Log::start();
            bot.activation.finish(GRACE).await;
            assert_eq!(log.text(), "", "{at}: nothing waits");
            assert_eq!(totals(&bot, &mock), (0, 0), "{at}");

            left.store(0, Ordering::SeqCst);
            bot.recovered().await.activation.finish(GRACE).await;
            assert_eq!(totals(&bot, &mock), (1, 1), "{at}: allowed now");
            mock.shutdown().await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_change_after_a_failed_read_decides_about_the_delete() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let answer = |message| Some(ScriptedResponse::json(200, message));
    let bad_edit = edited_json(READ_AGAIN, "blocked, really");
    for (case, now, enforces, expected) in [
        ("unchanged", None, true, (1, 1)),
        ("bad edit", answer(bad_edit), true, (1, 1)),
        (
            "cleaned",
            answer(edited_json(READ_AGAIN, "hello")),
            true,
            (0, 0),
        ),
        ("removed", Some(ScriptedResponse::status(404)), true, (0, 0)),
        ("dry-run", None, false, (0, 0)),
    ] {
        for restart in [false, true] {
            let (mock, message) = discord_that_changes(READ_AGAIN).await;
            let bot = governed(&mock, []);
            *message.lock().unwrap() = Some(ScriptedResponse::status(500));
            let first = bot.process(bad_again()).await;
            assert_eq!(first, ActivationOutcome::Waiting, "{case}");
            *message.lock().unwrap() = now.clone();
            bot.set_live(enforces);
            if restart {
                bot.activation.finish(Duration::ZERO).await;
                bot.recovered().await.activation.finish(GRACE).await;
            } else {
                bot.activation.finish(GRACE).await;
            }
            assert_eq!(totals(&bot, &mock), expected, "{case}, restart {restart}");
            mock.shutdown().await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn an_event_that_comes_again_after_a_failed_read_is_enforced_once() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for again_after in [0, 500, 999, 1_000, 1_001, 1_500] {
        for failures in [1, 2] {
            let failure = ScriptedResponse::status(500);
            let (mock, _) = discord_that_fails(READ_AGAIN, failure, failures).await;
            let bot = governed(&mock, []);
            bot.process(bad_again()).await;
            tokio::time::sleep(Duration::from_millis(again_after)).await;
            for _ in 0..2 {
                bot.process(bad_again()).await;
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
            let case = format!("again after {again_after} ms, {failures} failures");
            assert_eq!(totals(&bot, &mock), (1, 1), "{case}");
            mock.shutdown().await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn failed_reads_get_rarer_and_end_after_15_minutes() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let no_answer = ScriptedResponse::status(200).delayed(Duration::from_secs(10));
    for (case, failure, call_takes) in [
        ("server error", ScriptedResponse::status(500), 0),
        ("no answer", no_answer, 5),
    ] {
        let mock = discord_with([], move |request| {
            let (_, id) = request.path.split_once("/messages/")?;
            (request.method == "GET" && id.starts_with("825")).then(|| failure.clone())
        })
        .await;
        let bot = governed(&mock, []);
        let ids: Vec<_> = (8251..=8255).map(|id| id.to_string()).collect();
        for id in &ids {
            let first = bot.activation.process(create(id, "blocked"), AT).await;
            assert_eq!(first.outcome, ActivationOutcome::Waiting, "{case}");
        }
        let failed = || ids.iter().map(|id| reads_of(&mock, id)).sum::<usize>();
        let mut made = Vec::new();
        for _ in 0..14 {
            tokio::time::sleep(Duration::from_secs(60)).await;
            made.push(failed());
        }
        assert!((3..=6).contains(&made[0]), "{case}: {made:?}");
        assert!((25..=33).contains(&made[13]), "{case}: {made:?}");
        assert!(made
            .iter()
            .zip(1..)
            .all(|(made, minute)| { made * call_takes <= 5 + 60 * minute / 5 }));

        let began = Instant::now();
        bot.activation.process(create("8261", "blocked"), AT).await;
        while deletes(&mock).is_empty() {
            assert!(began.elapsed() < Duration::from_secs(36), "{case}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let (log, _logging) = Log::start();
        tokio::time::sleep(Duration::from_secs(180)).await;
        let logged = log.text();
        let gave_up = "automod gave up on unsettled matches; messages left up matches=";
        let given_up = logged.lines().filter_map(|line| line.split_once(gave_up));
        let given_up: usize = given_up.map(|(_, n)| n.parse::<usize>().unwrap()).sum();
        assert_eq!(given_up, 5, "{case}: {logged}");
        let made = failed();
        tokio::time::sleep(Duration::from_secs(600)).await;
        assert_eq!(failed(), made, "{case}: it goes on after it gave up");
        assert_eq!(totals(&bot, &mock), (1, 1), "{case}");

        bot.activation.process(create("8256", "blocked"), AT).await;
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        assert_eq!(
            reads_of(&mock, "8256"),
            2,
            "{case}: the first rest is short"
        );
        bot.activation.finish(Duration::ZERO).await;
        mock.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_raid_while_reads_get_no_answer_leaves_the_lane_and_the_worker_free() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let no_answer = ScriptedResponse::status(200).delayed(Duration::from_secs(10));
    let (mock, left) = discord_that_fails(ANY_READ, no_answer, usize::MAX).await;
    let bot = governed(&mock, []);
    let ids: Vec<_> = (8601..=8720).map(|id| id.to_string()).collect();
    for (nth, id) in ids.iter().enumerate() {
        let began = Instant::now();
        let waits = bot.activation.process(create(id, "blocked"), AT).await;
        assert_eq!(waits.outcome, ActivationOutcome::Waiting, "{id}");
        let limit = Duration::from_millis(if nth == 0 { 5_500 } else { 50 });
        assert!(began.elapsed() < limit, "{id}: {:?}", began.elapsed());
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    tokio::time::sleep(Duration::from_secs(47)).await;
    let made = calls(&mock).len();
    assert!(made <= 4, "{made} calls of 5 s in 100 s");

    left.store(0, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(120)).await;
    let mut deleted = deletes(&mock);
    deleted.sort();
    let expected: Vec<_> = ids.iter().map(|id| delete_path(id)).collect();
    assert_eq!(deleted, expected);
    assert_eq!(bot.ledger.violations(), 120);
    mock.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn all_matches_go_on_as_soon_as_one_read_works_again() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let failure = ScriptedResponse::status(503);
    let (mock, left) = discord_that_fails(ANY_READ, failure, usize::MAX).await;
    let bot = governed(&mock, []);
    let ids: Vec<_> = (8261..=8290).map(|id| id.to_string()).collect();
    for id in &ids {
        bot.process(create(id, "blocked")).await;
    }
    tokio::time::sleep(Duration::from_secs(200)).await;
    let made = calls(&mock).len();
    assert!(
        made < 12,
        "{made} calls for 30 matches while Discord is down"
    );
    let deleted_within = |count: usize, limit: Duration| {
        let mock = &mock;
        async move {
            let began = Instant::now();
            while deletes(mock).len() < count {
                assert!(began.elapsed() < limit, "{count} deletes in {limit:?}");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    };
    left.store(0, Ordering::SeqCst);
    deleted_within(1, Duration::from_secs(36)).await;
    left.store(1, Ordering::SeqCst);
    let began = Instant::now();
    while left.load(Ordering::SeqCst) > 0 {
        assert!(
            began.elapsed() < Duration::from_secs(5),
            "one more read fails"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    deleted_within(deletes(&mock).len() + 1, Duration::from_secs(5)).await;
    tokio::time::sleep(Duration::from_secs(50)).await;
    let mut deleted = deletes(&mock);
    deleted.sort();
    assert_eq!(
        deleted,
        ids.iter().map(|id| delete_path(id)).collect::<Vec<_>>()
    );
    assert_eq!(bot.ledger.violations(), 30);
    mock.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_stop_counts_the_matches_that_wait_for_a_later_look() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for (after, grace) in [(500, 0), (1_500, 0), (1_500, 12)] {
        let case = format!("stop after {after} ms with {grace} s");
        let failure = ScriptedResponse::status(500);
        let (mock, left) = discord_that_fails(READ_AGAIN, failure, usize::MAX).await;
        let bot = governed(&mock, []);
        bot.process(bad_again()).await;
        tokio::time::sleep(Duration::from_millis(after)).await;
        let (log, _logging) = Log::start();
        let began = Instant::now();
        bot.activation.finish(Duration::from_secs(grace)).await;
        let took = began.elapsed();
        assert!(took < Duration::from_secs(grace + 1), "{case}: {took:?}");
        assert_eq!(log.text(), left_by_the_stop(1, 1), "{case}");
        let made = calls(&mock).len();
        tokio::time::sleep(Duration::from_secs(120)).await;
        assert_eq!(calls(&mock).len(), made, "{case}: a call after the stop");

        left.store(0, Ordering::SeqCst);
        bot.recovered().await.activation.finish(GRACE).await;
        assert_eq!(totals(&bot, &mock), (1, 1), "{case}");
        mock.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_stop_before_the_settings_are_known_counts_the_stored_matches() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = discord([]).await;
    let bot = leave_a_match(&mock, "8242").await;
    let next = bot.restarted(true);
    let unknown = next.activation.recover(std::future::pending());
    let ended = tokio::time::timeout(Duration::from_secs(1), unknown).await;
    assert!(ended.is_err());
    let (log, _logging) = Log::start();
    next.activation.finish(Duration::ZERO).await;
    assert_eq!(log.text(), left_by_the_stop(1, 1));
    next.activation.finish(Duration::ZERO).await;
    assert_eq!(log.text(), left_by_the_stop(1, 1), "one warning");
    assert!(calls(&mock).is_empty());
    bot.recovered().await.activation.finish(GRACE).await;
    assert_eq!(totals(&bot, &mock), (1, 1));
    mock.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn matches_that_lost_the_lane_are_enforced_when_it_is_free() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for (count, busy_ms) in [(1, 2_700), (3, 60_000), (150, 60_000)] {
        let case = format!("{count} matches, busy for {busy_ms} ms");
        let mock = discord_with([], |request| {
            let clean = request.method == "GET" && request.path.ends_with("8302");
            clean.then(|| ScriptedResponse::json(200, edited_json("8302", "hello")))
        })
        .await;
        let bot = governed(&mock, []);
        let holder = bot.lane.admit().await.unwrap();
        let began = Instant::now();
        for id in 8301..8301 + count {
            let waits = bot
                .activation
                .process(create(&id.to_string(), "blocked"), AT);
            assert_eq!(waits.await.outcome, ActivationOutcome::Waiting, "{case}");
        }
        let took = began.elapsed();
        assert!(
            took < Duration::from_secs(3),
            "{case}: worker held {took:?}"
        );
        tokio::time::sleep(Duration::from_millis(busy_ms)).await;
        assert!(calls(&mock).is_empty(), "{case}");
        holder.complete(None).await.unwrap();
        tokio::time::sleep(Duration::from_secs(120)).await;
        let bad = (8301..8301 + count).filter(|id| *id != 8302);
        let expected: Vec<_> = bad.map(|id| delete_path(&id.to_string())).collect();
        let mut deleted = deletes(&mock);
        deleted.sort();
        assert_eq!(deleted, expected, "{case}");
        assert_eq!(bot.ledger.violations(), expected.len() as u64, "{case}");
        mock.shutdown().await;
    }
}

fn in_channel(id: &str, channel: &str) -> MessageDelivery {
    let mut message = message_json(id, "blocked");
    message["channel_id"] = json!(channel);
    let create = serde_json::from_value(message).unwrap();
    event_to_automod(&Event::MessageCreate(Box::new(create)), 1_790_726_400_000).unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_channel_without_message_history_is_named_once_an_hour() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = discord_with([], |request| {
        let read = request.method == "GET" && request.path.contains("/messages/");
        read.then(|| ScriptedResponse::status(403))
    })
    .await;
    let bot = governed(&mock, []);
    let sampled = |cause: &str| {
        format!(
            "WARN two_bot_discord::automod_activation: \
             automod_facts_read_failed step=\"message\" cause=\"{cause}\"\n"
        )
    };
    let named = |channel: &str| {
        format!(
            "WARN two_bot_discord::automod_activation: \
             automod_channel_unreadable channel_id=\"{channel}\"\n"
        )
    };
    let (one, two) = ("333333333333333331", "333333333333333332");
    for (id, channel, after, expected) in [
        ("8401", one, 0, sampled("rejected") + &named(one)),
        ("8402", one, 1, String::new()),
        ("8404", two, 1, named(two)),
        ("8405", one, 3_500, sampled("rejected")),
        ("8406", one, 100, sampled("rejected") + &named(one)),
    ] {
        tokio::time::sleep(Duration::from_secs(after)).await;
        let (log, _logging) = Log::start();
        bot.process(in_channel(id, channel)).await;
        assert_eq!(log.text().replace(" WARN", "WARN"), expected, "{id}");
    }
    assert_eq!(totals(&bot, &mock), (0, 0));
    mock.shutdown().await;
}

/// The gateway worker's side: whether other events wait for it.
fn events_wait(bot: &Governed, wait: bool) -> Arc<AtomicBool> {
    let events = Arc::new(AtomicBool::new(wait));
    let now = events.clone();
    bot.activation
        .hand_off_while(move || now.load(Ordering::SeqCst));
    events
}

#[tokio::test(start_paused = true)]
async fn events_that_wait_take_a_stored_match_off_the_worker() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let answer_takes = Duration::from_millis(150);
    for come_at_call in 0..=6 {
        let mock = discord_with([], move |request| {
            let read = request.method == "GET";
            read.then(|| good_read(&request.path).delayed(answer_takes))
        })
        .await;
        let bot = governed(&mock, []);
        let events = events_wait(&bot, come_at_call == 0);
        let come = async {
            while calls(&mock).len() < come_at_call {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            events.store(true, Ordering::SeqCst);
        };
        let process = async {
            let result = bot.activation.process(create("8501", "blocked"), AT).await;
            (result, calls(&mock).len())
        };
        let ((result, made), ()) = tokio::join!(process, come);
        assert_eq!(result.disposition, FunnelDisposition::CaptureOnly);
        if come_at_call < 5 {
            assert_eq!(result.outcome, ActivationOutcome::Waiting, "{come_at_call}");
            assert_eq!(made, come_at_call, "no call after the events came");
            assert_eq!(totals(&bot, &mock), (0, 0), "{come_at_call}");
        } else {
            let done = completed(true, CompletionKind::Deleted);
            assert_eq!(result.outcome, done, "the lane is held: {come_at_call}");
        }
        bot.activation.finish(GRACE).await;
        assert_eq!(totals(&bot, &mock), (1, 1), "{come_at_call}");

        let next = bot.recovered().await;
        let replay = next.process(create("8501", "blocked")).await;
        assert_eq!(replay, duplicate(true, CompletionKind::Deleted));
        next.activation.finish(GRACE).await;
        assert_eq!(totals(&bot, &mock), (1, 1), "{come_at_call}: again");
        mock.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn an_event_without_a_stored_match_stays_with_the_worker() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for (id, delivery) in [
        ("8511", edit("8511")),
        ("8512", create_without_member("8512", "blocked")),
    ] {
        let mock = discord([]).await;
        let bot = governed(&mock, []);
        events_wait(&bot, true);
        assert_eq!(bot.process(delivery).await, ActivationOutcome::Waiting);
        let read_first = calls(&mock).len();
        assert!((1..=2).contains(&read_first), "{id}: {read_first}");
        let stored = bot.ledger.after_a_crash().claims();
        assert_eq!(stored, 1, "{id}: a crash now loses nothing");
        bot.activation.finish(GRACE).await;
        assert_eq!(totals(&bot, &mock), (1, 1), "{id}");
        mock.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_crash_after_a_hand_off_leaves_the_match_to_the_next_process() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for (case, now, enforced) in [
        ("unchanged", None, 1),
        (
            "cleaned",
            Some(ScriptedResponse::json(200, edited_json("8521", "hello"))),
            0,
        ),
        ("removed", Some(ScriptedResponse::status(404)), 0),
    ] {
        for crashes in [false, true] {
            let (mock, message) = discord_that_changes("8521").await;
            let bot = governed(&mock, []);
            events_wait(&bot, true);
            let first = bot.process(create("8521", "blocked")).await;
            assert_eq!(first, ActivationOutcome::Waiting, "{case}");
            assert!(calls(&mock).is_empty(), "{case}");
            message.lock().unwrap().clone_from(&now);
            let last = if crashes {
                let ledger = bot.ledger.after_a_crash();
                bot.activation.finish(Duration::ZERO).await;
                assert!(calls(&mock).is_empty(), "{case}");
                Governed { ledger, ..bot }.recovered().await
            } else {
                bot
            };
            last.activation.finish(GRACE).await;
            let expected = (enforced, enforced as u64);
            assert_eq!(totals(&last, &mock), expected, "{case}, {crashes}");

            let replay = last.recovered().await;
            replay.process(create("8521", "blocked")).await;
            replay.activation.finish(GRACE).await;
            assert_eq!(totals(&last, &mock), expected, "{case}, {crashes}: again");
            mock.shutdown().await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_read_after_a_hand_off_is_made_again_only_if_it_may_pass() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for (failure, reads, enforced, logged) in [
        (ScriptedResponse::status(500), 2, 1, None),
        (ScriptedResponse::rate_limited(4.0, "4"), 2, 1, None),
        (
            ScriptedResponse::status(403),
            1,
            0,
            Some("automod_channel_unreadable"),
        ),
    ] {
        let status = failure.status;
        let (mock, message) = discord_that_changes("8531").await;
        *message.lock().unwrap() = Some(failure);
        let bot = governed(&mock, []);
        events_wait(&bot, true);
        let (log, _logging) = Log::start();
        let first = bot.process(create("8531", "blocked")).await;
        assert_eq!(first, ActivationOutcome::Waiting, "{status}");
        while reads_of(&mock, "8531") == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        *message.lock().unwrap() = None;
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(reads_of(&mock, "8531"), reads, "{status}");
        assert_eq!(totals(&bot, &mock), (enforced, enforced as u64), "{status}");
        let unreadable = log.text().contains("automod_channel_unreadable");
        assert_eq!(unreadable, logged.is_some(), "{status}: {}", log.text());
        mock.shutdown().await;
    }
}

/// The stored match belongs to the revision that the worker read. It needs its own end, also
/// when the message is gone or has another revision before the background task looks at it.
#[tokio::test(start_paused = true)]
async fn a_stored_edit_is_settled_whatever_its_message_is_now() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let id = "9312";
    let answer = |message| ScriptedResponse::json(200, message);
    for (case, now, enforced) in [
        ("unchanged", answer(message_json(id, "blocked")), 1),
        ("still bad", answer(edited_json(id, "blocked!")), 1),
        ("clean", answer(edited_json(id, "nice")), 0),
        ("gone", ScriptedResponse::status(404), 0),
    ] {
        for (stored_before, edited_again) in [(false, false), (true, false), (false, true)] {
            let case = format!("{case}, {stored_before}, {edited_again}");
            let (mock, message) = discord_that_changes(id).await;
            let mut bot = governed(&mock, []);
            *message.lock().unwrap() = Some(answer(message_json(id, "blocked")));
            if stored_before {
                events_wait(&bot, true);
                let first = bot.process(edit(id)).await;
                assert_eq!(first, ActivationOutcome::Waiting, "{case}");
                bot.activation.finish(Duration::ZERO).await;
                bot = bot.restarted(true);
            }
            let events = events_wait(&bot, true);
            let first = bot.process(edit(id)).await;
            assert_eq!(first, ActivationOutcome::Waiting, "{case}");
            assert_eq!(bot.ledger.open_claims(), 1, "{case}");

            *message.lock().unwrap() = Some(now.clone());
            if edited_again {
                bot.process(edit(id)).await;
            }
            events.store(false, Ordering::SeqCst);
            bot.activation.finish(GRACE).await;
            assert_eq!(totals(&bot, &mock), (enforced, enforced as u64), "{case}");
            assert_eq!(bot.ledger.open_claims(), 0, "{case}");
            mock.shutdown().await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_full_queue_does_not_hold_the_worker_while_events_wait() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let (mock, bot) = with_a_full_queue(Duration::from_secs(4)).await;
    let events = events_wait(&bot, true);
    let (log, _logging) = Log::start();
    for id in 9265..=9298 {
        let next = bot.process(create(&id.to_string(), "blocked")).await;
        assert_eq!(next, ActivationOutcome::Waiting, "{id}");
    }

    events.store(false, Ordering::SeqCst);
    let started = Instant::now();
    let come = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        events.store(true, Ordering::SeqCst);
    };
    let last = bot.activation.process(create("9299", "blocked"), AT);
    let (last, ()) = tokio::join!(last, come);
    assert_eq!(last.outcome, ActivationOutcome::Waiting);
    let took = started.elapsed().as_millis();
    assert!((500..600).contains(&took), "worker held {took} ms");

    let started = Instant::now();
    let unread = bot.activation.process(edit("9300"), AT).await;
    let took = started.elapsed();
    assert!(took < Duration::from_secs(12), "worker held {took:?}");
    assert_eq!(unread.outcome, ActivationOutcome::Waiting);
    assert_eq!(log.text(), "");
    bot.activation.finish(GRACE * 90).await;
    all_deleted_once(&mock, 9300);
    assert_eq!(bot.ledger.violations(), 101);
    mock.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn an_edit_waits_for_room_behind_64_others_that_nobody_has_read() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = slow_discord(Duration::from_secs(3)).await;
    let bot = governed(&mock, []);
    events_wait(&bot, true);
    let holder = bot.lane.admit().await.unwrap();
    for id in 9200..=9263 {
        let waits = bot.process(edit(&id.to_string())).await;
        assert_eq!(waits, ActivationOutcome::Waiting, "{id}");
    }
    holder.complete(None).await.unwrap();
    while reads_of(&mock, "9200") < 2 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let (log, _logging) = Log::start();
    for id in ["9264", "9265"] {
        let waits = bot.activation.process(edit(id), AT).await;
        assert_eq!(waits.outcome, ActivationOutcome::Waiting, "{id}");
        assert_eq!(reads_of(&mock, id), 0, "{id}");
    }
    assert_eq!(log.text(), "");
    bot.activation.finish(GRACE * 90).await;
    all_deleted_once(&mock, 9265);
    assert_eq!(bot.ledger.violations(), 66);
    mock.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_command_is_answered_in_time_during_a_raid() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let answer_takes = Duration::from_millis(150);
    for (case, commands) in [("alone", 0_u32), ("commands", 8)] {
        let mock = discord_with([], move |request| {
            let answer = if request.path.ends_with("/callback") {
                ScriptedResponse::status(204)
            } else if request.method == "GET" {
                good_read(&request.path)
            } else {
                return None;
            };
            Some(answer.delayed(answer_takes))
        })
        .await;
        let bot = governed(&mock, []);
        events_wait(&bot, true);
        for id in 9400..=9419 {
            let first = bot.process(create(&id.to_string(), "blocked")).await;
            assert_eq!(first, ActivationOutcome::Waiting);
        }
        let started = Instant::now();
        let raid = async {
            while deletes(&mock).len() < 20 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            (started.elapsed(), calls(&mock).len() as u32)
        };
        let help = async {
            for number in 1..=commands {
                tokio::time::sleep(Duration::from_millis(730)).await;
                let answer = InteractionResponse {
                    kind: InteractionResponseType::DeferredChannelMessageWithSource,
                    data: None,
                };
                let received = Instant::now();
                bot.rest
                    .answer_help_since_receipt(number.into(), "token", &answer, received, None)
                    .await
                    .unwrap_or_else(|error| panic!("command {number}: {error}"));
            }
        };
        let ((raid, made), ()) = tokio::join!(raid, help);
        let calls_take = answer_takes * made.min(20 * 4 + 1 + commands);
        let pauses = Duration::from_millis(300) * commands;
        let slack = Duration::from_millis(250);
        assert!(raid < calls_take + pauses + slack, "{case}: {raid:?}");
        bot.activation.finish(GRACE).await;
        assert_eq!(totals(&bot, &mock), (20, 20), "{case}");
        mock.shutdown().await;
    }
}

async fn slow_discord(answer_takes: Duration) -> MockRest {
    discord_with([], move |request| {
        let answer = match request.method.as_str() {
            "GET" => good_read(&request.path),
            "DELETE" => ScriptedResponse::status(204),
            _ => return None,
        };
        Some(answer.delayed(answer_takes))
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn a_match_with_nothing_behind_it_reads_the_server_again() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = slow_discord(Duration::from_millis(150)).await;
    let bot = governed(&mock, []);
    events_wait(&bot, true);
    let started = Instant::now();
    for (id, done) in [("8651", 1), ("8652", 2)] {
        let first = bot.process(create(id, "blocked")).await;
        assert_eq!(first, ActivationOutcome::Waiting);
        while deletes(&mock).len() < done {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let made = calls(&mock);
        let servers = made
            .iter()
            .filter(|(_, path)| path.ends_with(STAGING_GUILD_ID));
        assert_eq!(servers.count(), done, "{id}");
    }
    let took = started.elapsed();
    assert!(took < Duration::from_secs(2), "{took:?}");
    bot.activation.finish(GRACE).await;
    mock.shutdown().await;
}

/// The gateway worker drops a delivery after 12 s. A call that is running then never gives
/// the lane back, and no other call can go out for a minute.
#[tokio::test(start_paused = true)]
async fn the_worker_is_never_cut_during_a_call_on_a_slow_discord() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let worker = Duration::from_secs(12);
    for answer_ms in [150, 500, 1_000, 1_500, 2_000, 2_500, 3_000, 4_500] {
        for delivery in [create("8604", "blocked"), edit("8604")] {
            let mock = slow_discord(Duration::from_millis(answer_ms)).await;
            let bot = governed(&mock, []);
            events_wait(&bot, false);
            let started = Instant::now();
            let handled = tokio::time::timeout(worker, bot.activation.process(delivery, AT)).await;
            let took = started.elapsed();
            assert!(handled.is_ok(), "{answer_ms}: cut after {took:?}");
            if answer_ms == 150 {
                let done = completed(true, CompletionKind::Deleted);
                assert_eq!(handled.unwrap().outcome, done, "no other event came");
            }
            bot.activation.finish(GRACE).await;
            assert_eq!(totals(&bot, &mock), (1, 1), "{answer_ms}");
            assert!(!bot.lane.held.load(Ordering::SeqCst), "{answer_ms}");
            mock.shutdown().await;
        }
    }
}

/// An edit needs two reads, and a call of the background task can come between them.
#[tokio::test(start_paused = true)]
async fn the_worker_starts_no_read_that_it_could_not_finish() {
    const OTHER_AUTHOR: &str = "555555555555555555";
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = discord_with([], |request| {
        if request.method != "GET" {
            return None;
        }
        let (answer, takes_ms) = if request.path.ends_with("8699") {
            let mut edited = message_json("8699", "now blocked");
            edited["author"]["id"] = json!(OTHER_AUTHOR);
            (ScriptedResponse::json(200, edited), 4_900)
        } else if request.path.ends_with(OTHER_AUTHOR) {
            let member = member_json(OTHER_AUTHOR, AUTHOR_ROLE);
            (ScriptedResponse::json(200, member), 4_900)
        } else {
            (good_read(&request.path), 2_400)
        };
        Some(answer.delayed(Duration::from_millis(takes_ms)))
    })
    .await;
    let bot = governed(&mock, []);
    events_wait(&bot, true);
    let first = bot.process(create("8698", "blocked")).await;
    assert_eq!(first, ActivationOutcome::Waiting);
    while calls(&mock).is_empty() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    let worker = Duration::from_secs(12);
    let handled = tokio::time::timeout(worker, bot.activation.process(edit("8699"), AT)).await;
    let outcome = handled.expect("cut during a call").outcome;
    assert_eq!(outcome, ActivationOutcome::Waiting);
    assert_eq!(reads_of(&mock, "8699"), 1);
    assert_eq!(reads_of(&mock, OTHER_AUTHOR), 0);
    bot.activation.finish(GRACE).await;
    assert_eq!(deletes(&mock), ["8698", "8699"].map(delete_path));
    assert!(!bot.lane.held.load(Ordering::SeqCst));
    mock.shutdown().await;
}

/// Right after the bot has read its own roles and the server's for the first of four waiting
/// matches, the roles change. The other three end as they would with nothing before them.
#[tokio::test(start_paused = true)]
async fn a_role_change_counts_for_the_next_match_of_a_backlog() {
    use CompletionKind::{Deleted, Protected, SanctionRefused, TimedOut, Warned};
    const NEXT_BOT_ROLE: &str = "888888888888888888";
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let kept_up = [(false, Protected); 3];
    let deleted_only = [(true, SanctionRefused); 3];
    // The bot still thinks that it may warn, which sends nothing. Discord refuses the timeouts.
    let warned_only = [
        (true, Warned),
        (true, SanctionRefused),
        (true, SanctionRefused),
    ];
    let punished = [(true, Warned), (true, TimedOut), (true, TimedOut)];
    for (change, first, others) in [
        ("nothing", (true, Deleted), punished),
        ("the author's role is staff", (true, Deleted), kept_up),
        ("the author joins the staff", (false, Protected), kept_up),
        ("the author owns the server", (true, Deleted), kept_up),
        ("the bot loses its role", (true, Deleted), warned_only),
        ("the bot gets another role", (true, Deleted), punished),
        ("the bot's role moves down", (true, Deleted), deleted_only),
    ] {
        let has_changed = AtomicBool::new(false);
        let mock = discord_with([], move |request| {
            let now = |after| has_changed.load(Ordering::SeqCst) && change == after;
            let mut body = guild_json();
            if request.method == "PATCH" && now("the bot loses its role") {
                return Some(ScriptedResponse::status(403));
            } else if request.method != "GET" || request.path.contains("/messages/") {
                return None;
            } else if request.path.ends_with(STAGING_GUILD_ID) {
                if now("the author's role is staff") {
                    body["roles"][1]["permissions"] = json!(DANGEROUS_PERMISSIONS.to_string());
                }
                if now("the author owns the server") {
                    body["owner_id"] = json!(AUTHOR);
                }
                if now("the bot's role moves down") {
                    body["roles"][2]["position"] = json!(1);
                }
                if now("the bot gets another role") {
                    body["roles"][2]["id"] = json!(NEXT_BOT_ROLE);
                }
                has_changed.store(true, Ordering::SeqCst);
            } else if request.path.ends_with(AUTHOR) {
                body = member_json(AUTHOR, AUTHOR_ROLE);
                if now("the author joins the staff") {
                    body = member_json(AUTHOR, STAFF_ROLE);
                }
            } else if request.path.ends_with(&format!("/members/{BOT}")) {
                body = member_json(BOT, BOT_ROLE);
                if now("the bot loses its role") {
                    body["roles"] = json!([]);
                }
                if now("the bot gets another role") {
                    body = member_json(BOT, NEXT_BOT_ROLE);
                }
            } else {
                return None;
            }
            Some(ScriptedResponse::json(200, body).delayed(ANSWER))
        })
        .await;
        let bot = governed(&mock, []);
        events_wait(&bot, true);
        let ids = ["8610", "8611", "8612", "8613"];
        for id in ids {
            let waits = bot.process(create(id, "blocked")).await;
            assert_eq!(waits, ActivationOutcome::Waiting, "{change}");
        }
        bot.activation.finish(GRACE).await;
        for (id, (deleted, outcome)) in ids.into_iter().zip([first].into_iter().chain(others)) {
            let ended = bot.process(create(id, "blocked")).await;
            assert_eq!(ended, duplicate(deleted, outcome), "{change}: {id}");
        }
        mock.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_backlog_reads_the_bots_own_roles_every_2_seconds_and_all_else_each_time() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let own_reads = Arc::new(Mutex::new(Vec::new()));
    let seen = own_reads.clone();
    let mock = discord_with([], move |request| {
        if request.path.ends_with(&format!("/members/{BOT}")) {
            seen.lock().unwrap().push(Instant::now());
        }
        let answer = match request.method.as_str() {
            "DELETE" => ScriptedResponse::status(204),
            _ => good_read(&request.path),
        };
        Some(answer.delayed(ANSWER))
    })
    .await;
    let bot = governed(&mock, []);
    events_wait(&bot, true);
    for id in 9200..=9239 {
        let waits = bot.process(create(&id.to_string(), "blocked")).await;
        assert_eq!(waits, ActivationOutcome::Waiting);
    }
    while deletes(&mock).len() < 30 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    for path in [STAGING_GUILD_ID, AUTHOR] {
        let reads = calls(&mock);
        let reads = reads.iter().filter(|(_, read)| read.ends_with(path));
        assert!(reads.count() >= 30, "{path}");
    }
    let own_reads = own_reads.lock().unwrap().clone();
    assert!(own_reads.len() > 5, "{own_reads:?}");
    let one_match = ANSWER * 5;
    for pair in own_reads.windows(2) {
        let age = pair[1] - pair[0];
        assert!(age >= Duration::from_secs(2), "{age:?}");
        assert!(age < Duration::from_secs(2) + one_match, "{age:?}");
    }
    bot.activation.finish(GRACE * 5).await;
    all_deleted_once(&mock, 9239);
    mock.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn an_edit_without_author_data_is_stored_before_the_worker_lets_it_go() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let (mock, bot) = with_a_full_queue(Duration::from_millis(225)).await;
    events_wait(&bot, true);
    let (log, _logging) = Log::start();
    let started = Instant::now();
    for id in 9265..=9268 {
        let waits = bot.process(edit(&id.to_string())).await;
        assert_eq!(waits, ActivationOutcome::Waiting, "{id}");
    }
    let took = started.elapsed();
    assert!(took < Duration::from_secs(5), "worker held {took:?}");
    let ledger = bot.ledger.after_a_crash();
    bot.activation.finish(Duration::ZERO).await;
    assert_eq!(log.text().lines().count(), 1, "{}", log.text());

    let next = Governed { ledger, ..bot }.recovered().await;
    next.activation.finish(GRACE * 5).await;
    all_deleted_once(&mock, 9268);
    mock.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_full_queue_makes_room_for_an_edit_that_the_worker_could_not_read() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let (mock, bot) = with_a_full_queue(Duration::from_millis(225)).await;
    bot.lane.rival_takes_every_gap(Duration::from_millis(500));
    let before = calls(&mock).len();
    let first = bot.process(edit("9265")).await;
    assert_eq!(first, ActivationOutcome::Waiting);
    assert_eq!(calls(&mock).len(), before, "another call has the lane");
    bot.lane.rival_leaves();

    while reads_of(&mock, "9265") == 0 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let done = deletes(&mock).len();
    assert!(done <= 1, "a crash would lose it, so it goes first: {done}");
    bot.activation.finish(GRACE * 5).await;
    all_deleted_once(&mock, 9265);
    assert_eq!(bot.ledger.violations(), 66);
    mock.shutdown().await;
}

/// A crash during a call keeps the lane taken for up to a minute.
#[tokio::test(start_paused = true)]
async fn an_edit_waits_for_a_lane_that_a_dead_call_has() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let (mock, now) = discord_that_changes("9703").await;
    let bot = governed(&mock, []);
    let dead = bot.lane.admit().await.unwrap();
    let begun = Instant::now();
    for id in 9701..=9704 {
        let waits = bot.process(edit(&id.to_string())).await;
        assert_eq!(waits, ActivationOutcome::Waiting, "{id}");
    }
    let waits = bot.process(create("9705", "blocked")).await;
    assert_eq!(waits, ActivationOutcome::Waiting);

    let clean = ScriptedResponse::json(200, edited_json("9703", "hello"));
    *now.lock().unwrap() = Some(clean);
    tokio::time::sleep_until(begun + Duration::from_secs(60)).await;
    let tries = bot.refused();
    dead.complete(None).await.unwrap();
    bot.activation.finish(GRACE).await;
    let mut deleted = deletes(&mock);
    deleted.sort();
    assert_eq!(deleted, ["9701", "9702", "9704", "9705"].map(delete_path));
    assert_eq!(bot.ledger.violations(), 4);
    assert!(tries < 400, "asked for the lane {tries} times");
    mock.shutdown().await;
}

/// A ledger for people who are not on record. It has no store behind it.
#[derive(Default)]
struct MemoryOnly(AtomicUsize);

impl AutomodClaimLedger for MemoryOnly {
    type Claim = ();
    type Error = String;
    const ON_RECORD: bool = false;

    async fn ledger_claim(&self, _: &DeliveryKey) -> Result<LedgerClaim<()>, String> {
        Ok(LedgerClaim::Acquired(()))
    }
    async fn ledger_preserve(&self, _: &(), _: &AutomodMatch) -> Result<bool, String> {
        Ok(true)
    }
    async fn ledger_mark_started(&self, _: &()) -> Result<bool, String> {
        Ok(true)
    }
    async fn ledger_complete(&self, _: &(), _: &StoredOutcome) -> Result<bool, String> {
        Ok(true)
    }
    async fn ledger_release(&self, _: &()) -> Result<bool, String> {
        Ok(true)
    }
    async fn ledger_record(
        &self,
        _: &(),
        _: &MessageSubject,
        _: AutomodFilter,
        _: &str,
    ) -> Result<ViolationRecord, String> {
        let count = self.0.fetch_add(1, Ordering::SeqCst) as u64 + 1;
        Ok(ViolationRecord {
            count,
            inserted: true,
        })
    }
}

#[tokio::test(start_paused = true)]
async fn a_delivery_that_may_not_be_stored_waits_with_the_worker_only() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let deliveries = || [("8651", create("8651", "blocked")), ("8651", edit("8651"))];
    for busy_ms in [0, 500, 2_300, 10_000] {
        for (id, delivery) in deliveries() {
            let mock = discord([]).await;
            let bot = governed(&mock, []);
            events_wait(&bot, true);
            let memory = MemoryOnly::default();
            let (log, _logging) = Log::start();
            let holder = bot.lane.admit().await.unwrap();
            let started = Instant::now();
            let process = async {
                let result = bot.activation.process_with(&memory, delivery, AT).await;
                (result.outcome, started.elapsed())
            };
            let release = async {
                tokio::time::sleep(Duration::from_millis(busy_ms)).await;
                holder.complete(None).await.unwrap();
            };
            let ((outcome, took), ()) = tokio::join!(process, release);
            assert!(took < Duration::from_secs(3), "{busy_ms}: held {took:?}");
            let done = busy_ms < 2_500;
            if done {
                assert_eq!(outcome, completed(true, CompletionKind::Deleted));
                assert_eq!(log.text(), "", "{busy_ms}");
            } else {
                assert_eq!(outcome, ActivationOutcome::Unavailable);
                let logged = log.text();
                assert!(logged.contains("may not store"), "{logged}");
                assert!(!logged.contains(id) && !logged.contains(AUTHOR), "{logged}");
            }
            assert_eq!(memory.0.load(Ordering::SeqCst), usize::from(done));
            assert_eq!(deletes(&mock).len(), usize::from(done), "{busy_ms}");

            // Neither the store nor the background task has anything of it.
            assert_eq!(bot.ledger.claims_made(), 0, "{busy_ms}");
            let made = calls(&mock);
            let logged = log.text();
            tokio::time::sleep(GRACE).await;
            bot.activation.finish(Duration::ZERO).await;
            bot.recovered().await.activation.finish(GRACE).await;
            assert_eq!(calls(&mock), made, "{busy_ms}: a later look");
            assert_eq!(log.text(), logged, "{busy_ms}: the stop left nothing");
            mock.shutdown().await;
        }
    }
}

/// It has no queue, so the worker checks again itself, as long as it has the time.
#[tokio::test(start_paused = true)]
async fn a_delivery_that_may_not_be_stored_is_checked_again_after_a_long_wait() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    for (answer_ms, becomes_staff) in [(150, false), (150, true), (1_800, false)] {
        let case = format!("{answer_ms} ms, {becomes_staff}");
        let servers = AtomicUsize::new(0);
        let mock = discord_with([], move |request| {
            let mut answer = good_read(&request.path);
            if request.method == "DELETE" {
                answer = ScriptedResponse::status(204);
            } else if request.path.ends_with(STAGING_GUILD_ID) {
                let mut server = guild_json();
                if becomes_staff && servers.fetch_add(1, Ordering::SeqCst) > 0 {
                    server["owner_id"] = json!(AUTHOR);
                }
                answer = ScriptedResponse::json(200, server);
            }
            Some(answer.delayed(Duration::from_millis(answer_ms)))
        })
        .await;
        let bot = governed(&mock, [0, 0, 0, 0, LATE]);
        let memory = MemoryOnly::default();
        let (log, _logging) = Log::start();
        let worker = Duration::from_secs(12);
        let process = bot
            .activation
            .process_with(&memory, create("8652", "blocked"), AT);
        let ended = tokio::time::timeout(worker, process).await;
        let outcome = ended.expect("cut during a call").outcome;
        let has_time = answer_ms == 150;
        let expected = match (has_time, becomes_staff) {
            (true, false) => completed(true, CompletionKind::Deleted),
            (true, true) => completed(false, CompletionKind::Protected),
            (false, _) => ActivationOutcome::Unavailable,
        };
        assert_eq!(outcome, expected, "{case}");
        let deleted = usize::from(has_time && !becomes_staff);
        assert_eq!(deletes(&mock).len(), deleted, "{case}");
        assert_eq!(
            memory.0.load(Ordering::SeqCst),
            usize::from(has_time),
            "{case}"
        );
        assert_eq!(log.text().contains("may not store"), !has_time, "{case}");
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(!bot.lane.held.load(Ordering::SeqCst), "{case}");
        mock.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_stored_repeat_does_not_say_when_an_unrecorded_copy_came() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = discord_with([], |request| {
        let third = request.method == "GET" && request.path.ends_with("8663");
        third.then(|| {
            let mut message = message_json("8663", "same words");
            message["timestamp"] = json!("2026-10-02T00:00:10.000000+00:00");
            ScriptedResponse::json(200, message)
        })
    })
    .await;
    let bot = governed(&mock, []);
    *bot.live.lock().unwrap() = Some(repeat_rule(3, 30));
    bot.process(says("8661", "same words", 0)).await;
    let memory = MemoryOnly::default();
    let unrecorded = says("8662", "same words", 4);
    bot.activation.process_with(&memory, unrecorded, AT).await;
    let holder = bot.lane.admit().await.unwrap();
    let third = bot.process(says("8663", "same words", 10)).await;
    assert_eq!(third, ActivationOutcome::Waiting, "both copies count");
    let stored = bot.ledger.after_a_crash();
    let stored = stored.ledger_waiting(STAGING_GUILD_ID).await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].matched.earlier_copies_ms, [10_000]);
    holder.complete(None).await.unwrap();
    bot.activation.finish(GRACE).await;
    assert_eq!(deletes(&mock), [delete_path("8663")]);
    assert_eq!(bot.ledger.violations(), 1);
    mock.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_waiting_repeat_survives_an_unrelated_message_without_storing_private_timing() {
    let _series_guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
    let mock = discord_with([], |request| {
        let third = request.method == "GET" && request.path.ends_with("8663");
        third.then(|| {
            let mut message = message_json("8663", "same words");
            message["timestamp"] = json!("2026-10-02T00:00:10.000000+00:00");
            ScriptedResponse::json(200, message)
        })
    })
    .await;
    let bot = governed(&mock, []);
    *bot.live.lock().unwrap() = Some(repeat_rule(3, 30));
    bot.process(says("8661", "same words", 0)).await;
    let memory = MemoryOnly::default();
    let unrecorded = says("8662", "same words", 4);
    bot.activation.process_with(&memory, unrecorded, AT).await;
    bot.process(says("8664", "different words", 6)).await;
    let holder = bot.lane.admit().await.unwrap();
    let third = bot.process(says("8663", "same words", 10)).await;
    assert_eq!(third, ActivationOutcome::Waiting, "both copies count");
    let stored = bot.ledger.after_a_crash();
    let stored = stored.ledger_waiting(STAGING_GUILD_ID).await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].matched.earlier_copies_ms, [10_000]);
    holder.complete(None).await.unwrap();
    bot.activation.finish(GRACE).await;
    assert_eq!(deletes(&mock), [delete_path("8663")]);
    assert_eq!(bot.ledger.violations(), 1);
    mock.shutdown().await;
}

/// Slice 3d (spec §5.0): the preview handle reads the shared runtime under
/// its lock and releases it synchronously — no executor, ledger, or facts
/// call, and a second read sees the same live state. Runs on a Tokio runtime
/// (like every other test in this file) because building the real executor
/// spawns twilight's rate-limit reactor, which requires a runtime context
/// even though the preview path never sends.
///
/// Correction (CI, 2026-11-02): plain #[test] panics with "there is no
/// reactor running" at executor construction; #[tokio::test] fixes it with
/// no body change.
#[tokio::test]
async fn preview_handle_reads_live_runtime_without_mutation() {
    let activation = AutomodActivation::new(
        runtime(false),
        MemLedger::default(),
        StaticFacts::default(),
        ActionExecutor::with_proxy(
            "preview-handle-token".to_owned(),
            Some("http://127.0.0.1:9".to_owned()),
        )
        .expect("executor builds against a loopback origin"),
    );
    let message = two_bot_core::automod::AutomodMessage {
        guild_id: STAGING_GUILD_ID.to_owned(),
        channel_id: CHANNEL.to_owned(),
        message_id: "preview:7".to_owned(),
        author_id: AUTHOR.to_owned(),
        author_is_bot: false,
        role_ids: vec![],
        content: "has blocked in it".to_owned(),
        mentioned_user_ids: vec![],
        attachment_names: vec![],
        observed_timestamp_ms: 1_790_726_400_000,
    };
    let first = activation.preview(|runtime| runtime.preview(&message, 0));
    assert_eq!(
        first.result,
        two_bot_core::automod_preview::PreviewResult::Matched
    );
    assert_eq!(first.filter, Some(AutomodFilter::BadWords));
    assert!(first.dry_run);
    let (config, second) = activation.preview(|runtime| {
        assert!(runtime.admits(Some(STAGING_GUILD_ID)));
        (runtime.effective_config(), runtime.preview(&message, 0))
    });
    assert_eq!(second, first);
    assert_eq!(config.policy.bad_words, vec!["blocked".to_owned()]);
}

#[cfg(feature = "db")]
mod preview_attempt_acceptance {
    use super::*;
    use sqlx::{migrate::Migrator, PgPool};
    use std::time::Duration;
    use tokio::time::Instant;
    use twilight_model::application::interaction::Interaction;
    use two_bot_core::automod_preview_audit::lock_preview_attempt;
    use two_bot_core::automod_preview_input::PreviewInputRefusal;
    use two_bot_core::automod_preview_limiter::PreviewRateLimiter;
    use two_bot_core::automod_preview_report::*;
    use two_bot_discord::automod_preview_handler::handle_automod_preview;
    use two_bot_testsupport::TestDatabase;

    const RECEIPT_MS: u64 = 1_700_000_000_000;
    const CANARY: &str = "synthetic repeated phrase";

    fn create_at(id: &str, text: &str, at: u64) -> MessageDelivery {
        let mut delivery = create(id, text);
        delivery.snapshot.as_mut().unwrap().observed_timestamp_ms = at;
        delivery
    }

    fn interaction(id: &str, guild: &str, text: &str) -> Interaction {
        serde_json::from_value(json!({
            "id": id, "application_id": "1111", "type": 2,
            "attachment_size_limit": 10_485_760, "guild_id": guild,
            "channel": {"id": CHANNEL, "type": 0},
            "data": {"id": "1", "type": 1, "name": "automod-preview",
                "options": [{"name": "text", "type": 3, "value": text}]},
            "member": {"user": {"id": AUTHOR, "username": "previewer", "discriminator": "0"},
                "roles": [AUTHOR_ROLE], "flags": 0, "deaf": false, "mute": false},
            "token": "synthetic-test-token", "version": 1,
            "authorizing_integration_owners": {"0": guild}, "entitlements": []
        }))
        .expect("synthetic preview interaction")
    }

    #[tokio::test]
    async fn discord_preview_refuses_before_claim_then_commits_and_replays(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let url = std::env::var("TWO_TEST_DATABASE_URL").expect("disposable test DB");
        let db = TestDatabase::create(&url, &Migrator::DEFAULT).await?;
        let proof = tokio::spawn(verify_preview_attempts(db.pool().clone())).await;
        db.close().await?;
        proof??;
        Ok(())
    }

    async fn verify_preview_attempts(pool: PgPool) -> Result<(), sqlx::Error> {
        let schema = include_str!("../../cutover/migrations/0130_custom_commands.sql");
        sqlx::raw_sql(schema).execute(&pool).await?;
        let mock = MockRest::start(vec![], ScriptedResponse::status(500)).await;
        let (ledger, facts) = (MemLedger::default(), StaticFacts::default());
        let rest = executor(&mock);
        let activation =
            AutomodActivation::new(runtime(false), ledger.clone(), facts.clone(), rest);
        let active = Some(&activation);
        let limiter = Mutex::default();
        let sample = |id| interaction(id, STAGING_GUILD_ID, CANARY);
        let request = sample("4242");
        let blank = interaction("4242", STAGING_GUILD_ID, "");
        let outside = interaction("4242", "9876", CANARY);
        let mut missing = request.clone();
        missing.data = None;
        let refreshes = AtomicUsize::new(0);
        let use_resolved_policy = AtomicBool::new(false);
        let run_until = |active, limit, request, receipt, deadline| {
            handle_automod_preview(active, &pool, limit, request, receipt, deadline, |guild| {
                assert_eq!(guild, STAGING_GUILD_ID);
                refreshes.fetch_add(1, Ordering::Relaxed);
                use_resolved_policy.load(Ordering::Relaxed).then(|| {
                    let mut config = runtime(false).effective_config();
                    config.policy.bad_words = vec!["synthetic".to_owned()];
                    config
                })
            })
        };
        let run = |active, limit, request, receipt| {
            let deadline = Instant::now() + Duration::from_secs(5);
            run_until(active, limit, request, receipt, deadline)
        };
        let count_sql = "SELECT COUNT(*) FROM automation_audit_log";
        let count = || sqlx::query_scalar::<_, i64>(count_sql).fetch_one(&pool);
        let not_evaluated = (PREVIEW_NOT_EVALUATED_REPLY, Some(metric_not_evaluated()));
        let unavailable = (PREVIEW_UNAVAILABLE_REPLY, Some(metric_unavailable(None)));
        let text_bounds = (PreviewInputRefusal::TextBounds.message(), None);
        for (activation, request, expected) in [
            (None, &blank, text_bounds),
            (active, &blank, text_bounds),
            (None, &request, not_evaluated),
            (active, &outside, not_evaluated),
            (active, &missing, unavailable),
        ] {
            let result = run(activation, &limiter, request, RECEIPT_MS).await;
            assert_eq!((result.reply.as_str(), result.metric), expected);
        }
        let expired = run_until(active, &limiter, &request, RECEIPT_MS, Instant::now()).await;
        assert_eq!((expired.reply.as_str(), expired.metric), unavailable);
        assert_eq!(count().await?, 0);
        assert_eq!(refreshes.load(Ordering::Relaxed), 0);

        let _guard = AUTOMOD_DECISION_SERIES_GUARD.lock().await;
        for (id, at) in [("4210", RECEIPT_MS - 30_000), ("4211", RECEIPT_MS - 1)] {
            activation.process(create_at(id, CANARY, at), AT).await;
        }
        let mut holder = pool.begin().await?;
        lock_preview_attempt(&mut holder, "4242").await?;
        let release = async {
            let waiting = "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory'
                AND NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))";
            let until = Instant::now() + Duration::from_secs(2);
            loop {
                let poll = sqlx::query_scalar::<_, bool>(waiting).fetch_one(&mut *holder);
                let blocked = tokio::time::timeout_at(until, poll)
                    .await
                    .expect("claim wait timed out")?;
                if blocked {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            activation
                .process(create_at("4212", "other text", RECEIPT_MS + 1), AT)
                .await;
            assert!(activation.apply_live_config(&runtime(true).effective_config()));
            holder.rollback().await
        };
        let (first, released) = tokio::join!(run(active, &limiter, &request, RECEIPT_MS), release);
        assert_eq!(refreshes.load(Ordering::Relaxed), 1);
        released?;
        assert!(first.reply.contains("Repeat evaluation is indeterminate"));
        assert!(first.reply.contains("not text that normalizes to empty"));
        assert!(!first.reply.contains(CANARY));
        let labels = |m: PreviewMetricLabels| (m.result, m.filter, m.mode);
        let partial_labels = ("partial", "none", "dry_run");
        assert_eq!(first.metric.map(labels), Some(partial_labels));
        let receipt = "2023-11-14 22:13:20.000000+00";
        assert!(first
            .reply
            .contains(&format!("Invocation received at {receipt}.")));
        let closed = Mutex::new(PreviewRateLimiter::with_capacity(0));
        let replay = run(active, &closed, &request, RECEIPT_MS + 1).await;
        assert_eq!((replay.reply, replay.metric), (first.reply, None));
        assert_eq!(count().await?, 1);
        let next = sample("4243");
        let rate = run(active, &closed, &next, RECEIPT_MS).await;
        assert_eq!(rate.reply, PREVIEW_RATE_LIMITED_REPLY);
        assert_eq!(rate.metric, Some(metric_rate_limited(false)));
        let sql = "SELECT ARRAY[id, outcome, reason] FROM automation_audit_log
                   WHERE created_at = $1::text::timestamptz
                   AND ARRAY[guild_id, actor_id, target_key, action] = $2 ORDER BY id";
        let identity = [STAGING_GUILD_ID, AUTHOR, CHANNEL, "automod.preview"];
        let rows = sqlx::query_scalar::<_, Vec<String>>(sql)
            .bind(receipt)
            .bind(&identity[..]);
        let partial_reason = "filter=none;exemption=none;mode=dry_run;len=0_50";
        let rate_reason = "filter=none;exemption=none;mode=enforce;len=0_50";
        let expected = [
            ["automod-preview:4242", "partial", partial_reason],
            ["automod-preview:4243", "rate_limited", rate_reason],
        ];
        assert_eq!(rows.fetch_all(&pool).await?, expected);
        use_resolved_policy.store(true, Ordering::Relaxed);
        let fresh = sample("4244");
        let fresh = run(active, &Mutex::default(), &fresh, RECEIPT_MS).await;
        assert_eq!(
            fresh.metric.map(labels),
            Some(("matched", "bad_words", "dry_run"))
        );
        assert!(fresh.reply.contains("Deciding filter: bad_words."));
        assert!(!fresh.reply.contains(CANARY));
        assert_eq!(
            activation.preview(AutomodRuntime::effective_config),
            runtime(true).effective_config()
        );
        let mut overlay = runtime(true).effective_config();
        let protected = AutomodRuntime::new_staging_preview(
            overlay.clone(),
            two_bot_core::backup::guild_config::STAGING_BOT_APPLICATION_ID,
            STAGING_GUILD_ID,
            time::OffsetDateTime::now_utc() + time::Duration::minutes(1),
        )
        .expect("staging runtime");
        let protected =
            AutomodActivation::new(protected, ledger.clone(), facts.clone(), executor(&mock));
        overlay.policy.bad_words = vec!["synthetic".to_owned()];
        let result = handle_automod_preview(
            Some(&protected),
            &pool,
            &Mutex::default(),
            &sample("4245"),
            RECEIPT_MS,
            Instant::now() + Duration::from_secs(5),
            |_| Some(overlay),
        )
        .await;
        assert_eq!(result.metric, fresh.metric);
        assert_eq!(count().await?, 4);
        assert_eq!(ledger.claims(), 3, "only the three gateway creates claim");
        assert_eq!(ledger.violations(), 0);
        assert_eq!(facts.target_calls(), 0);
        assert!(calls(&mock).is_empty());
        mock.shutdown().await;
        Ok(())
    }
}
