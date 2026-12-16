//! Acceptance: a newcomer who skips every optional welcome step keeps ordinary
//! community access in every welcome mode, and a restricted room stays closed.
//!
//! Hermetic: the mock guild, the real permission reader and the real welcome
//! decisions. Discord itself enforces Rules Screening, and the stored
//! once-per-stay prompt guard needs agent-testdb, so neither is proven here.

use super::*;
use two_bot_discord::onboarding_permissions::MemberAccess;

const GENERAL: &str = "10";
const OPEN_ROOM: u64 = 11;
const STAFF_TEXT: &str = "18";
const STAFF_ROOM: u64 = 19;
const VOICE: u64 = 2;

/// `None` is the Discord-only route: no welcome channel is configured.
const ROUTES: [Option<OnboardingMode>; 4] = [
    None,
    Some(OnboardingMode::Legacy),
    Some(OnboardingMode::Session),
    Some(OnboardingMode::Anchor),
];

fn route_name(mode: Option<OnboardingMode>) -> &'static str {
    mode.map_or("discord-only", OnboardingMode::as_str)
}

#[derive(Debug, PartialEq)]
struct Access {
    general: bool,
    open_room: bool,
    open_activity: bool,
    staff_text: bool,
    staff_room: bool,
    staff_activity: bool,
}

const ORDINARY: Access = Access {
    general: true,
    open_room: true,
    open_activity: true,
    staff_text: false,
    staff_room: false,
    staff_activity: false,
};

async fn access(rest: &ActionExecutor) -> Access {
    let member = MemberAccess::load(rest, 22, 44).await.unwrap().unwrap();
    let opens = |channel: String| {
        let member = &member;
        async move { member.permits(rest, &channel, false).await.unwrap() }
    };
    let activity = |channel| member.permits_event_channel(rest, channel, VOICE);
    Access {
        general: opens(GENERAL.into()).await,
        open_room: opens(OPEN_ROOM.to_string()).await,
        open_activity: activity(OPEN_ROOM).await.unwrap(),
        staff_text: opens(STAFF_TEXT.into()).await,
        staff_room: opens(STAFF_ROOM.to_string()).await,
        staff_activity: activity(STAFF_ROOM).await.unwrap(),
    }
}

fn welcome_for(mode: Option<OnboardingMode>) -> WelcomeEffect {
    adjudicate_welcome(
        mode.unwrap_or(OnboardingMode::Legacy),
        44,
        mode.map(|_| "12"),
        "14",
        NOW / 1000,
        SUNDAY_SQUAD,
        false,
    )
}

/// Submit game preferences the way each route offers them, and apply the role
/// changes the decision asks for. Returns the private reply.
async fn choose(rest: &ActionExecutor, mode: OnboardingMode, games: &[&str]) -> Option<String> {
    let held = MemberAccess::load(rest, 22, 44)
        .await
        .unwrap()
        .unwrap()
        .role_ids;
    let held: Vec<_> = held.iter().map(String::as_str).collect();
    let outcome = adjudicate_game_select(mode, games, &held, &|_| true, 22, false)?;
    for (roles, add) in [
        (&outcome.add_role_ids, true),
        (&outcome.remove_role_ids, false),
    ] {
        for role in roles {
            rest.set_member_role("22", "44", role, add, "member selected games")
                .await
                .unwrap();
        }
    }
    assert!(outcome.ephemeral, "only the newcomer sees the result");
    Some(outcome.reply)
}

/// One first visit and one return. `picks` is `None` when the newcomer ignores
/// the prompt, and empty when they submit it with nothing chosen.
async fn visit(mode: Option<OnboardingMode>, picks: Option<&[&str]>) {
    let route = route_name(mode);
    let state = Arc::new(Mutex::new(DiscordState::default()));
    let mock = discord(state.clone()).await;
    let rest = ActionExecutor::with_proxy("onboarding-test".into(), Some(mock.origin())).unwrap();
    if let (Some(mode), Some(picks)) = (mode, picks) {
        let reply = choose(&rest, mode, picks).await;
        assert_eq!(
            reply.is_some(),
            mode != OnboardingMode::Session,
            "{route}: session mode serves no role picker"
        );
    }
    let expected_roles = match (mode, picks) {
        (Some(OnboardingMode::Legacy | OnboardingMode::Anchor), Some(["shooters"])) => {
            HashSet::from([role_id_of("shooters")])
        }
        _ => HashSet::new(),
    };
    assert_eq!(
        state.lock().unwrap().roles,
        expected_roles,
        "{route} {picks:?}: only a role the newcomer picked may change"
    );

    let first = access(&rest).await;
    // Discord drops every role when a member leaves the server.
    state.lock().unwrap().roles.clear();
    let returned = access(&rest).await;
    eprintln!(
        "route={route} picks={picks:?} roles={} first={first:?} returned={returned:?}",
        expected_roles.len()
    );
    assert_eq!(first, ORDINARY, "{route} {picks:?}: first visit");
    assert_eq!(returned, ORDINARY, "{route} {picks:?}: after returning");
    mock.shutdown().await;
}

#[tokio::test]
async fn skipping_the_welcome_keeps_ordinary_access_and_restricted_denial_in_every_mode() {
    ensure_crypto_provider();
    for mode in ROUTES {
        let route = route_name(mode);
        let picker = match welcome_for(mode) {
            WelcomeEffect::Skip { .. } => None,
            WelcomeEffect::Post { picker, .. } => Some(picker),
        };
        let expected_picker = match mode {
            None => None,
            Some(OnboardingMode::Legacy) => Some(Some(PickerKind::Games)),
            Some(OnboardingMode::Session) => Some(Some(PickerKind::Session)),
            Some(OnboardingMode::Anchor) => Some(None),
        };
        assert_eq!(picker, expected_picker, "{route}: optional prompt");
    }
    // Each case owns its guild and paced executor, so the cases can overlap.
    futures_util::future::join_all(ROUTES.into_iter().flat_map(|mode| {
        [None, Some(&[][..]), Some(&["shooters"][..])].map(|picks| visit(mode, picks))
    }))
    .await;
}

#[tokio::test]
async fn server_rules_come_first_and_quiet_room_visits_never_prompt_again() {
    ensure_crypto_provider();
    let state = Arc::new(Mutex::new(DiscordState {
        pending: true,
        ..Default::default()
    }));
    let mock = discord(state.clone()).await;
    let rest = ActionExecutor::with_proxy("onboarding-test".into(), Some(mock.origin())).unwrap();
    assert!(
        !access(&rest).await.open_activity,
        "a scheduled activity waits for the server rules"
    );
    state.lock().unwrap().pending = false;
    assert_eq!(access(&rest).await, ORDINARY, "the rules are the only gate");

    let user = json!({"id":"44","username":"newcomer","discriminator":"0"});
    let joined_at = "2026-09-28T00:00:00.000000+00:00";
    let voice = |channel: Option<&str>| {
        Event::VoiceStateUpdate(Box::new(
            serde_json::from_value(json!({
                "guild_id":"22","channel_id":channel,"user_id":"44","session_id":"quiet",
                "mute":false,"deaf":false,"self_mute":true,"self_deaf":false,
                "self_video":false,"self_stream":false,"suppress":false,
                "member":{"user":user,"roles":[],"deaf":false,"mute":false,"flags":0,"joined_at":joined_at}
            }))
            .unwrap(),
        ))
    };
    let accepted = || {
        Event::MemberUpdate(Box::new(
            serde_json::from_value(json!({
                "guild_id":"22","user":user,"roles":[],"pending":false,"joined_at":joined_at
            }))
            .unwrap(),
        ))
    };
    let visit = [
        (
            "joins before accepting the rules",
            Event::MemberAdd(Box::new(
                serde_json::from_value(json!({
                    "guild_id":"22","user":user,"roles":[],"deaf":false,"mute":false,
                    "flags":0,"pending":true,"joined_at":joined_at
                }))
                .unwrap(),
            )),
            0,
        ),
        ("accepts the rules", accepted(), 1),
        ("sits muted in the open room", voice(Some("11")), 0),
        ("leaves the room", voice(None), 0),
        ("returns to the room", voice(Some("11")), 0),
        (
            "selects a scheduled activity",
            Event::GuildScheduledEventUserAdd(
                serde_json::from_value(
                    json!({"guild_id":"22","guild_scheduled_event_id":"500","user_id":"44"}),
                )
                .unwrap(),
            ),
            0,
        ),
        ("has a later profile update", accepted(), 0),
    ];
    for mode in ["legacy", "session", "anchor"] {
        let pool = PgPoolOptions::new().connect_lazy(TEST_DATABASE).unwrap();
        let runtime = runtime(&pool, &mock, &vars(mode, false));
        let pipeline = build_pipeline(vec![], None);
        for (step, event, expected) in &visit {
            let prompts = match runtime.capture(event, &pipeline) {
                Some(OnboardingJob::Welcome {
                    bot,
                    pending,
                    trigger,
                    ..
                }) => {
                    welcome_trigger(trigger)
                        && decide_prompt(bot, pending, false) == PromptDecision::Prompt
                }
                Some(_) => panic!("{mode}: {step} started another onboarding job"),
                None => false,
            };
            let _ = pipeline.collect_at(
                event,
                &two_bot_core::now_iso(),
                two_bot_discord::MessageEligibility::default(),
            );
            eprintln!("mode={mode} step={step:?} prompts={}", i32::from(prompts));
            assert_eq!(i32::from(prompts), *expected, "{mode}: {step}");
        }
    }
    mock.shutdown().await;
}
