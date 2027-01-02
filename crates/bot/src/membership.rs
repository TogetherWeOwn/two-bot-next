//! Which servers the bot is in, as far as its gateway connection can tell.
//!
//! A queued server purge is only a note that the bot was removed. A return that
//! Discord has not delivered yet, or that could not be written, leaves the note
//! in place, so retention asks here before it deletes and again right before it
//! commits.
//!
//! Discord can deliver a removal again after the bot came back, and that looks like a
//! second removal. So a removal that only a dispatch told of stays in doubt until
//! Discord's API says that the bot is out.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use futures_util::future::BoxFuture;
use tokio::time::{timeout, Instant};
use twilight_gateway::Event;
use twilight_model::gateway::payload::incoming::GuildCreate;
use two_bot_cutover::retention::Whereabouts;
use two_bot_cutover::retention_unqueued::Unqueued;
use two_bot_discord::{executor::ServerPage, ActionExecutor};

/// The bot has to be gone for this long before an answer that it is out counts. An older
/// answer could be from before a return.
const SETTLED: Duration = Duration::from_secs(600);
/// How long one answer may take. A call ends by itself before that, unless the bot has just
/// started. One that is cut off can block the bot's next calls for a minute.
const ANSWER: Duration = Duration::from_secs(10);
/// No question starts later than this.
const QUESTIONS: Duration = Duration::from_secs(10);
/// The longest that [`Membership::confirm_removals`] can take.
pub(crate) const LOOKUPS: Duration = ANSWER.saturating_add(QUESTIONS);

/// What the bot asks Discord's API. `None` is no clear answer.
pub(crate) trait Lookup: Send + Sync {
    /// The servers on the page Discord returned.
    fn servers(&self) -> BoxFuture<'_, Option<ServerPage>>;
    /// Whether Discord says that the bot cannot see this server. Alone that is no proof
    /// that the bot is out of it.
    fn hidden(&self, guild: u64) -> BoxFuture<'_, Option<bool>>;
}

impl Lookup for ActionExecutor {
    fn servers(&self) -> BoxFuture<'_, Option<ServerPage>> {
        Box::pin(async { self.server_page().await.ok() })
    }

    fn hidden(&self, guild: u64) -> BoxFuture<'_, Option<bool>> {
        Box::pin(async move { Some(self.guild_name(guild).await.ok()?.is_none()) })
    }
}

#[derive(Default)]
pub(crate) struct Membership {
    seen: Mutex<Seen>,
    api: OnceLock<Box<dyn Lookup>>,
}

#[derive(Default)]
struct Seen {
    /// Every server the bot is in, and when the connection last said so. Unknown until
    /// READY lists them, and again after a dispatch was lost.
    servers: Option<HashMap<u64, Instant>>,
    /// The connection is up, and a resumed one has replayed what it missed.
    current: bool,
    /// The current retention run asked while nobody could tell.
    unanswered: bool,
    /// The servers that Discord's API listed for the current retention run.
    listed: HashSet<u64>,
    /// Removals that only a dispatch told of, by server. A return or READY ends the doubt,
    /// and so does Discord's API if it says that the bot is out.
    doubts: HashMap<u64, Doubt>,
    /// Counts removals and questions.
    count: u64,
    /// Returns that have come but are not written yet, by server. Until then the queue
    /// has the removal that they ended, even if the bot is out again. A return whose
    /// write fails stays here: the process ends then, and Discord sends it again.
    unwritten: HashMap<u64, u32>,
    /// Out of these on the last valid look of [`Membership::removals_missed`], and nothing
    /// has shown the bot in them since.
    suspected: HashSet<u64>,
}

#[derive(Clone, Copy)]
struct Doubt {
    /// The number of the removal. An answer about an older one says nothing about it.
    removal: u64,
    /// When the bot was last known to be in the server.
    last_in: Instant,
    /// The last question got the answer that the bot is in the server. An older answer does
    /// not count.
    inside: bool,
    /// The number of the last question about this server alone.
    asked: u64,
}

impl Seen {
    /// The servers the bot is in, if the connection can tell now.
    fn told(&self) -> Option<&HashMap<u64, Instant>> {
        self.servers.as_ref().filter(|_| self.current)
    }

    /// Whether the bot is in this server. `None` is unknown: the connection cannot tell now,
    /// the removal is in doubt, or a return is not written yet.
    fn bot_is_in(&self, guild: u64) -> Option<bool> {
        let servers = self.told()?;
        let doubt = self.doubts.get(&guild);
        if servers.contains_key(&guild) || doubt.is_some_and(|doubt| doubt.inside) {
            return Some(true);
        }
        (doubt.is_none() && !self.unwritten.contains_key(&guild)).then_some(false)
    }
}

impl Membership {
    fn seen(&self) -> std::sync::MutexGuard<'_, Seen> {
        self.seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Record a dispatch as soon as it is received, before any write it causes.
    pub(crate) fn observe(&self, event: &Event) {
        let seen = &mut *self.seen();
        let now = Instant::now();
        match event {
            Event::Ready(ready) => {
                let listed = ready.guilds.iter().map(|guild| (guild.id.get(), now));
                let servers: HashMap<_, _> = listed.collect();
                seen.suspected.retain(|guild| !servers.contains_key(guild));
                seen.servers = Some(servers);
                seen.doubts.clear();
                seen.current = true;
            }
            Event::Resumed => seen.current = true,
            Event::GuildCreate(created) => {
                seen.doubts.remove(&created.id().get());
                seen.suspected.remove(&created.id().get());
                if let Some(servers) = &mut seen.servers {
                    servers.insert(created.id().get(), now);
                }
                if let Some(guild) = written_return(event) {
                    *seen.unwritten.entry(guild).or_default() += 1;
                }
            }
            // An outage: the bot is still in the server.
            Event::GuildDelete(deleted) if deleted.unavailable == Some(true) => {}
            Event::GuildDelete(deleted) => {
                let guild = deleted.id.get();
                let left = seen.servers.as_mut().and_then(|all| all.remove(&guild));
                let doubted = seen.doubts.get(&guild).map(|doubt| doubt.last_in);
                // If neither has it, the bot was already known to be out.
                if let Some(last_in) = left.or(doubted) {
                    seen.count += 1;
                    let doubt = Doubt {
                        removal: seen.count,
                        last_in,
                        inside: false,
                        asked: 0,
                    };
                    seen.doubts.insert(guild, doubt);
                }
            }
            _ => {}
        }
    }

    /// The queue knows of one more return of this server, or never will: its dispatch
    /// was skipped, and [`Self::lost_dispatches`] was told.
    pub(crate) fn return_written(&self, guild: u64) {
        let unwritten = &mut self.seen().unwritten;
        if let Some(count) = unwritten.get_mut(&guild) {
            *count -= 1;
            if *count == 0 {
                unwritten.remove(&guild);
            }
        }
    }

    /// The connection is gone, so a return could be waiting undelivered.
    pub(crate) fn disconnected(&self) {
        self.seen().current = false;
    }

    /// Dispatches were lost and will not be replayed. Only READY can tell again.
    pub(crate) fn lost_dispatches(&self) {
        self.seen().servers = None;
    }

    /// False until READY has listed the servers, which a resumed session of an
    /// earlier process never does.
    pub(crate) fn known(&self) -> bool {
        self.seen().servers.is_some()
    }

    /// Is this server missing from READY's list, as later dispatches left it? `None`
    /// before READY. A removal that Discord never delivered shows only here.
    pub(crate) fn absent_from(&self, guild: &str) -> Option<bool> {
        let guild = guild.parse().ok()?;
        Some(!self.seen().servers.as_ref()?.contains_key(&guild))
    }

    pub(crate) fn retention_run_begins(&self) {
        let seen = &mut *self.seen();
        seen.unanswered = false;
        seen.listed.clear();
    }

    /// READY has listed the servers, and the connection is up.
    pub(crate) fn can_tell(&self) -> bool {
        self.seen().told().is_some()
    }

    /// Where [`Self::confirm_removals`] asks. Only the first call counts.
    pub(crate) fn ask(&self, api: impl Lookup + 'static) {
        let _ = self.api.set(Box::new(api));
    }

    /// Ask Discord's API about every removal that is in doubt. The bot is out of a server if
    /// the full list of its servers lacks it and Discord also refuses to show it. Anything
    /// else leaves the doubt, and a later run asks again. `list` asks for the list even if
    /// nothing is in doubt.
    pub(crate) async fn confirm_removals(&self, list: bool) {
        let mut doubts: Vec<(u64, Doubt)> = {
            let seen = self.seen();
            seen.doubts
                .iter()
                .map(|(&id, &doubt)| (id, doubt))
                .collect()
        };
        let (Some(api), true) = (self.api.get(), list || !doubts.is_empty()) else {
            self.seen().unanswered |= !doubts.is_empty();
            return;
        };
        let began = Instant::now();
        let page = timeout(ANSWER, api.servers()).await.ok().flatten();
        let listed = {
            let mut seen = self.seen();
            let listed = page.and_then(|page| {
                seen.suspected.retain(|guild| !page.ids.contains(guild));
                page.into_complete()
            });
            seen.listed = listed.clone().unwrap_or_default();
            listed
        };
        let complete = listed
            .as_ref()
            .is_some_and(|listed| self.may_be_complete(listed, began));
        // One at a time: the bot has one lane for its calls, and refuses a second one. The
        // server that has waited longest goes first, so a slow answer about one of them
        // delays the others only once.
        doubts.sort_unstable_by_key(|(_, doubt)| doubt.asked);
        for (guild, doubt) in doubts {
            let inside = match &listed {
                Some(listed) if listed.contains(&guild) => Some(true),
                Some(_)
                    if complete
                        && began >= doubt.last_in + SETTLED
                        && began.elapsed() < QUESTIONS =>
                {
                    self.asks_about(guild);
                    let hidden = timeout(ANSWER, api.hidden(guild)).await.ok().flatten();
                    (hidden == Some(true)).then_some(false)
                }
                _ => None,
            };
            self.answered(guild, doubt.removal, inside, began);
        }
    }

    /// Whether the list has every server that the connection says the bot is in.
    fn may_be_complete(&self, listed: &HashSet<u64>, began: Instant) -> bool {
        self.seen().servers.as_ref().is_some_and(|servers| {
            servers
                .iter()
                .all(|(guild, last_in)| listed.contains(guild) || *last_in > began)
        })
    }

    fn asks_about(&self, guild: u64) {
        let seen = &mut *self.seen();
        seen.count += 1;
        if let Some(doubt) = seen.doubts.get_mut(&guild) {
            doubt.asked = seen.count;
        }
    }

    fn answered(&self, guild: u64, removal: u64, inside: Option<bool>, began: Instant) {
        let seen = &mut *self.seen();
        let Some(doubt) = seen.doubts.get_mut(&guild) else {
            return;
        };
        match inside {
            _ if doubt.removal != removal => seen.unanswered = true,
            Some(true) => (doubt.inside, doubt.last_in) = (true, began),
            Some(false) => {
                seen.doubts.remove(&guild);
            }
            None => (doubt.inside, seen.unanswered) = (false, true),
        }
    }

    /// The last retention run held purges because nobody could tell, and now the bot can.
    pub(crate) fn can_tell_now(&self) -> bool {
        let seen = self.seen();
        seen.unanswered && seen.told().is_some()
    }

    /// The servers that the bot knows it is out of and those that it knows it is in. While
    /// it is not connected it is out of none, and in those that Discord's API listed for
    /// this run. One with a return that is not written yet is not among the first, nor one
    /// whose removal is in doubt. The whole answer is from one moment: a return or a lost
    /// connection comes before all of it or after all of it.
    pub(crate) fn whereabouts(&self, guild_ids: &[String]) -> Whereabouts {
        let mut seen = self.seen();
        let mut bot = Whereabouts::default();
        if seen.told().is_none() {
            seen.unanswered |= !guild_ids.is_empty();
            let listed = |id: &&String| id.parse().is_ok_and(|id| seen.listed.contains(&id));
            bot.inside = guild_ids.iter().filter(listed).cloned().collect();
            return bot;
        }
        for id in guild_ids {
            match id.parse().ok().and_then(|guild| seen.bot_is_in(guild)) {
                Some(true) => bot.inside.insert(id.clone()),
                Some(false) => bot.out.insert(id.clone()),
                None => false,
            };
        }
        bot
    }

    #[cfg(test)]
    pub(crate) fn confirmed_absent(&self, guild_ids: &[String]) -> HashSet<String> {
        self.whereabouts(guild_ids).out
    }

    /// [`SETTLED`] passes.
    #[cfg(test)]
    pub(crate) fn settle(&self) {
        let seen = &mut *self.seen();
        let doubts = seen.doubts.values_mut().map(|doubt| &mut doubt.last_in);
        for last_in in seen
            .servers
            .iter_mut()
            .flat_map(|all| all.values_mut())
            .chain(doubts)
        {
            *last_in -= SETTLED;
        }
    }

    /// How many of these servers is the bot out of, on this look and on the last valid one?
    /// Only 0 is exact. Above 0 is a lower bound, because other servers can be unclear.
    /// `None` is unknown.
    pub(crate) fn removals_missed(&self, unqueued: &Unqueued) -> Option<u64> {
        let mut seen = self.seen();
        seen.told()?;
        let mut absent = HashSet::new();
        let mut unclear = !unqueued.complete;
        for id in &unqueued.servers {
            if !two_bot_cutover::is_snowflake(id) {
                unclear = true;
                continue;
            }
            #[expect(
                clippy::expect_used,
                reason = "two_bot_cutover::is_snowflake verified the id parses as u64"
            )]
            let guild = id.parse().expect("a canonical snowflake fits in u64");
            match seen.bot_is_in(guild) {
                Some(true) => {}
                Some(false) => {
                    absent.insert(guild);
                }
                None => unclear = true,
            }
        }
        let missed = absent.intersection(&seen.suspected).count();
        unclear |= missed < absent.len();
        seen.suspected = absent;
        (missed > 0 || !unclear).then_some(missed as u64)
    }

    /// Connected, and READY listed no server.
    #[cfg(test)]
    pub(crate) fn outside_every_server() -> Self {
        let membership = Self::default();
        membership.ready_without_servers();
        membership
    }

    #[cfg(test)]
    pub(crate) fn ready_without_servers(&self) {
        let mut seen = self.seen();
        seen.servers = Some(HashMap::new());
        seen.doubts.clear();
        seen.current = true;
    }
}

/// The server of a return that the gateway writes to the queue. One in an outage is not.
pub(crate) fn written_return(event: &Event) -> Option<u64> {
    match event {
        Event::GuildCreate(created) if matches!(created.as_ref(), GuildCreate::Available(_)) => {
            Some(created.id().get())
        }
        _ => None,
    }
}

/// The bot is back in a server other than the configured one. The checkpoint
/// refuses every other effect of another server, but its purge must still go.
pub(crate) fn is_foreign_return(event: &Event, configured: &str) -> bool {
    written_return(event).is_some_and(|guild| guild.to_string() != configured)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use tokio::sync::Notify;

    const HERE: &str = "111111111111111111";
    const OTHER: &str = "222222222222222222";
    const THIRD: &str = "333333333333333333";

    fn dispatch(kind: &str, data: serde_json::Value) -> Event {
        let packet = json!({"op":0,"s":1,"t":kind,"d":data}).to_string();
        twilight_gateway::parse(packet, twilight_gateway::EventTypeFlags::all())
            .unwrap()
            .unwrap()
            .into()
    }

    fn ready(guilds: &[&str]) -> Event {
        let guilds: Vec<_> = guilds
            .iter()
            .map(|id| json!({"id":id,"unavailable":true}))
            .collect();
        dispatch(
            "READY",
            json!({"v":10,"session_id":"s","resume_gateway_url":"ws://127.0.0.1","guilds":guilds,
                "application":{"id":"1","flags":0},
                "user":{"id":"1","username":"bot","discriminator":"0001","avatar":null,"bot":true,"mfa_enabled":false}}),
        )
    }

    fn left(guild: &str, unavailable: Option<bool>) -> Event {
        let mut data = json!({"id":guild});
        if let Some(unavailable) = unavailable {
            data["unavailable"] = json!(unavailable);
        }
        dispatch("GUILD_DELETE", data)
    }

    fn available(guild: &str) -> Event {
        let mut data: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/voice_guild.json")).unwrap();
        data["id"] = json!(guild);
        dispatch("GUILD_CREATE", data)
    }

    fn absent(membership: &Membership) -> [bool; 2] {
        let absent = membership.confirmed_absent(&[HERE, OTHER].map(str::to_owned));
        [HERE, OTHER].map(|guild| absent.contains(guild))
    }

    fn inside(membership: &Membership) -> [bool; 2] {
        let bot = membership.whereabouts(&[HERE, OTHER].map(str::to_owned));
        [HERE, OTHER].map(|guild| bot.inside.contains(guild))
    }

    /// What Discord's API says, and how.
    #[derive(Clone, Default)]
    struct Api(Arc<Answers>);

    #[derive(Default)]
    struct Answers {
        /// `None` fails.
        servers: Mutex<Option<HashSet<u64>>>,
        /// Discord shows this server although the list may lack it.
        shown: Mutex<Option<u64>>,
        /// Nothing comes back about these.
        silent: Mutex<HashSet<u64>>,
        /// An answer about one server waits for `released`.
        held: AtomicBool,
        released: Notify,
    }

    impl Api {
        fn lists(&self, servers: &[&str]) {
            let servers = servers.iter().map(|id| id.parse().unwrap()).collect();
            *self.0.servers.lock().unwrap() = Some(servers);
        }
    }

    impl Lookup for Api {
        fn servers(&self) -> BoxFuture<'_, Option<ServerPage>> {
            Box::pin(async {
                let ids = self.0.servers.lock().unwrap().clone()?;
                Some(ServerPage {
                    ids,
                    complete: true,
                })
            })
        }

        fn hidden(&self, guild: u64) -> BoxFuture<'_, Option<bool>> {
            Box::pin(async move {
                if self.0.held.load(Ordering::SeqCst) {
                    self.0.released.notified().await;
                }
                if self.0.silent.lock().unwrap().contains(&guild) {
                    std::future::pending::<()>().await;
                }
                Some(*self.0.shown.lock().unwrap() != Some(guild))
            })
        }
    }

    /// Discord's API lists no server.
    fn asking() -> (Membership, Api) {
        let (membership, api) = (Membership::default(), Api::default());
        api.lists(&[]);
        membership.ask(api.clone());
        (membership, api)
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_listed_and_connected_bot_confirms_that_it_is_out() {
        let (membership, _) = asking();
        assert_eq!(absent(&membership), [false, false], "not connected yet");
        assert_eq!(membership.absent_from(HERE), None);
        membership.observe(&ready(&[HERE]));
        assert_eq!(absent(&membership), [false, true]);
        assert_eq!(membership.absent_from(HERE), Some(false));
        assert_eq!(membership.absent_from(OTHER), Some(true));
        let unknown = ["not a server".to_owned()];
        assert!(membership.confirmed_absent(&unknown).is_empty());

        membership.observe(&left(HERE, Some(true)));
        assert_eq!(absent(&membership), [false, true], "an outage");
        assert_eq!(membership.absent_from(HERE), Some(false), "an outage");
        membership.observe(&left(HERE, None));
        assert_eq!(absent(&membership), [false, true], "a removal in doubt");
        assert_eq!(membership.absent_from(HERE), Some(true), "a removal");
        tokio::time::advance(SETTLED).await;
        membership.confirm_removals(false).await;
        assert_eq!(absent(&membership), [true, true], "a confirmed removal");
        membership.observe(&left(HERE, None));
        assert_eq!(absent(&membership), [true, true], "it was out already");
        membership.observe(&dispatch(
            "GUILD_CREATE",
            json!({"id":HERE,"unavailable":true}),
        ));
        assert_eq!(absent(&membership), [false, true], "a return in an outage");
        assert_eq!(membership.absent_from(HERE), Some(false), "a return");
    }

    #[tokio::test(start_paused = true)]
    async fn a_resumed_connection_confirms_again_unless_dispatches_were_lost() {
        let (membership, _) = asking();
        membership.observe(&ready(&[HERE]));
        membership.disconnected();
        assert_eq!(absent(&membership), [false, false], "disconnected");
        membership.observe(&left(HERE, None));
        tokio::time::advance(SETTLED).await;
        membership.confirm_removals(false).await;
        assert_eq!(absent(&membership), [false, false], "still replaying");
        membership.observe(&Event::Resumed);
        assert_eq!(absent(&membership), [true, true], "replayed");

        membership.lost_dispatches();
        assert_eq!(absent(&membership), [false, false], "lost a dispatch");
        membership.observe(&Event::Resumed);
        assert!(!membership.known());
        assert_eq!(
            absent(&membership),
            [false, false],
            "a resume lists nothing"
        );
        membership.observe(&ready(&[]));
        assert_eq!(absent(&membership), [true, true], "READY lists them all");
    }

    #[test]
    fn a_return_holds_the_purge_until_it_is_written() {
        let membership = Membership::default();
        let back = available(HERE);
        membership.observe(&ready(&[]));
        assert_eq!(absent(&membership), [true, true]);
        for _ in 0..2 {
            membership.observe(&back);
            membership.observe(&left(HERE, None));
        }
        assert_eq!(absent(&membership), [false, true], "two returns wait");
        assert_eq!(membership.absent_from(HERE), Some(true), "it is out");
        let here = written_return(&back).unwrap();
        membership.return_written(here);
        membership.observe(&ready(&[]));
        assert_eq!(absent(&membership), [false, true], "one still waits");
        membership.return_written(here);
        assert_eq!(absent(&membership), [true, true], "both are written");
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_confirms_only_the_removal_it_was_asked_about() {
        let (membership, api) = asking();
        membership.observe(&ready(&[HERE]));
        membership.observe(&left(HERE, None));
        tokio::time::advance(SETTLED).await;
        api.0.held.store(true, Ordering::SeqCst);
        tokio::join!(biased; membership.confirm_removals(false), async {
            let back = json!({"id":HERE,"unavailable":true});
            membership.observe(&dispatch("GUILD_CREATE", back));
            membership.observe(&left(HERE, None));
            membership.settle();
            api.0.released.notify_one();
        });
        assert_eq!(absent(&membership), [false, true], "a later removal");
        assert!(membership.can_tell_now(), "asked again soon");
        api.0.released.notify_one();
        membership.confirm_removals(false).await;
        assert_eq!(absent(&membership), [true, true]);
    }

    #[tokio::test(start_paused = true)]
    async fn only_two_clear_answers_long_after_the_bot_was_there_confirm_a_removal() {
        let (membership, api) = asking();
        let both = [HERE, OTHER];
        let doubted = async |why: &str| {
            membership.retention_run_begins();
            membership.confirm_removals(false).await;
            assert_eq!(absent(&membership), [false, false], "{why}");
            assert_eq!(inside(&membership), [false, true], "{why}");
            assert!(membership.can_tell_now(), "{why}: asked again soon");
        };
        membership.observe(&ready(&both));
        membership.observe(&left(HERE, None));
        api.lists(&[OTHER]);
        doubted("the bot was there a moment ago").await;
        tokio::time::advance(SETTLED - Duration::from_secs(1)).await;
        doubted("not long enough ago").await;
        tokio::time::advance(Duration::from_secs(1)).await;
        *api.0.servers.lock().unwrap() = None;
        doubted("no list").await;
        api.lists(&[]);
        doubted("a list without a server that the bot is in").await;
        api.lists(&[OTHER]);
        *api.0.shown.lock().unwrap() = HERE.parse().ok();
        doubted("not on the list, but Discord shows it").await;

        api.lists(&both);
        membership.retention_run_begins();
        membership.confirm_removals(false).await;
        assert_eq!(inside(&membership), [true, true], "on the list");
        assert!(!membership.can_tell_now(), "nothing to hurry for");
        *api.0.servers.lock().unwrap() = None;
        doubted("it was on the list before, but nobody can tell now").await;
        api.lists(&[OTHER]);
        *api.0.shown.lock().unwrap() = None;
        membership.confirm_removals(false).await;
        assert_eq!(
            absent(&membership),
            [false, false],
            "it was there a moment ago"
        );
        tokio::time::advance(SETTLED).await;
        membership.confirm_removals(false).await;
        assert_eq!(absent(&membership), [true, false]);
    }

    /// Discord's list had the server once. Later the list lacks it, and nothing comes back
    /// about it alone. The old answer neither shows that the bot is in it nor that it is out.
    #[tokio::test(start_paused = true)]
    async fn an_old_answer_does_not_say_where_the_bot_is_now() {
        // Whether the bot is known to be in the server, and to be out of it.
        const IN: (bool, bool) = (true, false);
        const OUT: (bool, bool) = (false, true);
        const UNKNOWN: (bool, bool) = (false, false);
        let (membership, api) = asking();
        membership.observe(&ready(&[HERE]));
        membership.observe(&left(HERE, None));
        let run = async || {
            membership.retention_run_begins();
            membership.confirm_removals(false).await;
            (inside(&membership)[0], absent(&membership)[0])
        };
        api.lists(&[HERE]);
        assert_eq!(run().await, IN, "listed");
        api.lists(&[]);
        api.0.silent.lock().unwrap().insert(HERE.parse().unwrap());
        for _ in 0..3 {
            tokio::time::advance(SETTLED).await;
            assert_eq!(run().await, UNKNOWN, "no answer");
            assert!(membership.can_tell_now(), "asked again soon");
        }
        api.lists(&[HERE]);
        assert_eq!(run().await, IN, "listed again");
        api.lists(&[]);
        api.0.silent.lock().unwrap().clear();
        assert_eq!(run().await, UNKNOWN, "it was there a moment ago");
        tokio::time::advance(SETTLED).await;
        assert_eq!(run().await, OUT, "both answers say so");
    }

    /// A list that lacks a server the bot is in proves no removal. The bot is still in every
    /// server on it.
    #[tokio::test(start_paused = true)]
    async fn an_incomplete_list_shows_only_where_the_bot_is() {
        let (membership, api) = asking();
        membership.observe(&ready(&[HERE, OTHER]));
        membership.observe(&left(HERE, None));
        tokio::time::advance(SETTLED).await;
        for (list, there) in [(&[HERE][..], true), (&[], false)] {
            api.lists(list);
            membership.confirm_removals(false).await;
            assert_eq!(inside(&membership), [there, true], "{list:?}");
            assert_eq!(absent(&membership), [false, false], "{list:?}");
        }
    }

    /// The list then shows where the bot is, and never that it is out.
    #[tokio::test(start_paused = true)]
    async fn without_a_connection_only_the_list_says_where_the_bot_is() {
        let (membership, api) = asking();
        api.lists(&[HERE]);
        let run = async |list: bool| {
            membership.retention_run_begins();
            membership.confirm_removals(list).await;
            assert_eq!(absent(&membership), [false, false]);
            inside(&membership)
        };
        assert!(!membership.can_tell());
        assert_eq!(run(true).await, [true, false], "before READY");
        assert_eq!(run(false).await, [false, false], "each run asks anew");
        membership.observe(&ready(&[HERE, OTHER]));
        assert!(membership.can_tell());
        membership.disconnected();
        assert!(!membership.can_tell());
        assert_eq!(run(true).await, [true, false], "disconnected");
        *api.0.servers.lock().unwrap() = None;
        assert_eq!(run(true).await, [false, false], "no answer");
    }

    #[tokio::test(start_paused = true)]
    async fn servers_without_an_answer_delay_no_other_one_for_long() {
        let (membership, api) = asking();
        let silent: Vec<String> = (1..=3).map(|n| format!("33333333333333333{n}")).collect();
        let mut all: Vec<&str> = silent.iter().map(String::as_str).collect();
        *api.0.silent.lock().unwrap() = all.iter().map(|id| id.parse().unwrap()).collect();
        all.extend([HERE, OTHER]);
        membership.observe(&ready(&all));
        for guild in &all {
            membership.observe(&left(guild, None));
        }
        tokio::time::advance(SETTLED).await;
        for _ in 0..=silent.len() {
            let began = Instant::now();
            membership.confirm_removals(false).await;
            assert!(began.elapsed() <= LOOKUPS);
        }
        assert_eq!(absent(&membership), [true, true]);
        assert!(membership.confirmed_absent(&silent).is_empty());
    }

    fn missed(membership: &Membership, unqueued: &[&str]) -> Option<u64> {
        look(membership, unqueued, true)
    }

    fn look(membership: &Membership, unqueued: &[&str], complete: bool) -> Option<u64> {
        let servers = unqueued.iter().map(|guild| (*guild).to_owned()).collect();
        membership.removals_missed(&Unqueued { servers, complete })
    }

    #[test]
    fn a_missed_removal_needs_the_same_server_twice() {
        let membership = Membership::default();
        membership.observe(&ready(&[HERE]));
        assert_eq!(missed(&membership, &[]), Some(0));
        assert_eq!(missed(&membership, &[HERE]), Some(0), "the bot is in it");
        assert_eq!(missed(&membership, &[HERE, OTHER]), None);
        assert_eq!(
            missed(&membership, &[HERE, THIRD]),
            None,
            "not the same one"
        );
        assert_eq!(
            missed(&membership, &[OTHER, THIRD]),
            Some(1),
            "only the third"
        );
        assert_eq!(missed(&membership, &[OTHER, THIRD]), Some(2));
        assert_eq!(missed(&membership, &[]), Some(0), "both are queued");
        assert_eq!(missed(&membership, &[OTHER]), None, "it starts again");
    }

    #[test]
    fn invalid_stored_ids_neither_count_nor_clear_an_alert() {
        let membership = Membership::default();
        membership.observe(&ready(&[HERE]));
        for id in ["0", "123", "0111111111111111111", "+111111111111111111"] {
            for _ in 0..2 {
                assert_eq!(missed(&membership, &[id]), None, "{id}");
            }
        }
        assert_eq!(missed(&membership, &["123", OTHER]), None);
        assert_eq!(missed(&membership, &["123", OTHER]), Some(1));
    }

    #[test]
    fn a_return_ends_a_missed_removal() {
        let membership = Membership::default();
        let back = |unavailable| {
            let data = json!({"id":HERE,"unavailable":unavailable});
            membership.observe(&dispatch("GUILD_CREATE", data));
        };
        membership.observe(&ready(&[]));
        assert_eq!(missed(&membership, &[HERE]), None);
        assert_eq!(missed(&membership, &[HERE]), Some(1));
        back(true);
        assert_eq!(missed(&membership, &[HERE]), Some(0));
        membership.observe(&left(HERE, None));
        assert_eq!(missed(&membership, &[HERE]), None);
        back(true);
        membership.observe(&left(HERE, None));
        assert_eq!(missed(&membership, &[HERE]), None, "back in between");
        membership.observe(&ready(&[HERE]));
        membership.observe(&ready(&[]));
        assert_eq!(missed(&membership, &[HERE]), None, "listed in between");
        assert_eq!(missed(&membership, &[HERE]), Some(1));
    }

    #[test]
    fn ready_listing_a_server_restarts_the_missed_removal_count() {
        let membership = Membership::default();
        membership.observe(&ready(&[]));
        assert_eq!(missed(&membership, &[HERE]), None);

        membership.observe(&ready(&[HERE]));
        membership.observe(&ready(&[]));
        assert_eq!(missed(&membership, &[HERE]), None);
        assert_eq!(missed(&membership, &[HERE]), Some(1));
    }

    #[test]
    fn guild_create_restarts_the_missed_removal_count() {
        let membership = Membership::default();
        membership.observe(&ready(&[]));
        assert_eq!(missed(&membership, &[HERE]), None);

        membership.observe(&dispatch(
            "GUILD_CREATE",
            json!({"id":HERE,"unavailable":true}),
        ));
        membership.observe(&ready(&[]));
        assert_eq!(missed(&membership, &[HERE]), None);
        assert_eq!(missed(&membership, &[HERE]), Some(1));
    }

    #[test]
    fn what_nobody_can_tell_is_neither_zero_nor_a_look() {
        let membership = Membership::default();
        assert_eq!(missed(&membership, &[]), None, "no READY yet");
        membership.observe(&ready(&[HERE]));
        assert_eq!(missed(&membership, &[OTHER]), None);
        membership.disconnected();
        assert_eq!(missed(&membership, &[OTHER]), None, "disconnected");
        membership.observe(&Event::Resumed);
        assert!(!membership.can_tell_now(), "a look asks for no purge run");
        assert_eq!(missed(&membership, &[OTHER]), Some(1), "seen before that");
        membership.lost_dispatches();
        assert_eq!(missed(&membership, &[OTHER]), None, "lost a dispatch");

        membership.observe(&ready(&[HERE]));
        membership.observe(&left(HERE, Some(true)));
        assert_eq!(missed(&membership, &[HERE]), Some(0), "an outage");
        assert_eq!(missed(&membership, &["not a server"]), None);
        assert_eq!(missed(&membership, &["not a server", OTHER]), None);
        assert_eq!(missed(&membership, &["not a server", OTHER]), Some(1));
        assert_eq!(look(&membership, &[OTHER], false), Some(1), "at least");
        assert_eq!(look(&membership, &[], false), None);
        assert_eq!(missed(&membership, &[]), Some(0));
    }

    #[tokio::test(start_paused = true)]
    async fn a_removal_without_an_answer_is_no_look() {
        let (membership, api) = asking();
        membership.observe(&ready(&[HERE]));
        membership.observe(&left(HERE, None));
        for listed in [None, None, Some(HashSet::new())] {
            for _ in 0..3 {
                assert_eq!(missed(&membership, &[HERE]), None);
            }
            tokio::time::advance(SETTLED).await;
            *api.0.servers.lock().unwrap() = listed;
            membership.confirm_removals(false).await;
        }
        assert_eq!(missed(&membership, &[HERE]), None, "out on one look");
        assert_eq!(missed(&membership, &[HERE]), Some(1));

        membership.observe(&dispatch(
            "GUILD_CREATE",
            json!({"id":HERE,"unavailable":true}),
        ));
        membership.observe(&left(HERE, None));
        assert_eq!(missed(&membership, &[HERE]), None, "in doubt again");
        tokio::time::advance(SETTLED).await;
        membership.confirm_removals(false).await;
        assert_eq!(missed(&membership, &[HERE]), None, "it starts again");
        assert_eq!(missed(&membership, &[HERE]), Some(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_removal_that_discord_denies_is_not_missed() {
        let (membership, api) = asking();
        api.lists(&[HERE]);
        membership.observe(&ready(&[HERE]));
        membership.observe(&left(HERE, None));
        membership.confirm_removals(false).await;
        for _ in 0..3 {
            assert_eq!(missed(&membership, &[HERE]), Some(0));
        }
        *api.0.servers.lock().unwrap() = None;
        membership.confirm_removals(false).await;
        for _ in 0..3 {
            assert_eq!(missed(&membership, &[HERE]), None, "an old answer");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_removal_in_doubt_hides_no_other_one() {
        let (membership, api) = asking();
        membership.observe(&ready(&[HERE]));
        membership.observe(&left(HERE, None));
        assert_eq!(missed(&membership, &[HERE, OTHER]), None);
        assert_eq!(missed(&membership, &[HERE, OTHER]), Some(1), "at least");
        api.lists(&[HERE]);
        membership.confirm_removals(false).await;
        assert_eq!(missed(&membership, &[HERE, OTHER]), Some(1));
        assert_eq!(missed(&membership, &[HERE]), Some(0));
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_that_discord_lists_between_two_looks_starts_again() {
        let (membership, api) = asking();
        for connected in [true, false] {
            membership.observe(&ready(&[]));
            assert_eq!(missed(&membership, &[]), Some(0));
            assert_eq!(missed(&membership, &[HERE, OTHER]), None);
            if !connected {
                membership.disconnected();
            }
            api.lists(&[HERE]);
            membership.confirm_removals(true).await;
            membership.observe(&ready(&[]));
            assert_eq!(missed(&membership, &[HERE, OTHER]), Some(1), "the other");
            assert_eq!(missed(&membership, &[HERE, OTHER]), Some(2));

            for unlisted in [None, Some(HashSet::new())] {
                *api.0.servers.lock().unwrap() = unlisted;
                membership.confirm_removals(true).await;
                assert_eq!(missed(&membership, &[HERE, OTHER]), Some(2), "no return");
            }
        }
    }

    #[tokio::test]
    async fn an_incomplete_list_restarts_only_the_listed_servers_count() {
        use crate::discord_test_common::{MockRest, ScriptedResponse};

        let mut full = vec![json!({"id": HERE})];
        full.extend((1..200).map(|id| json!({"id": id.to_string()})));
        let outage = json!([{"id": HERE}, {"id": THIRD, "unavailable": true}]);
        for list in [outage, json!(full)] {
            let reply = ScriptedResponse::json(200, list);
            let rest = MockRest::start(vec![reply], ScriptedResponse::status(500)).await;
            let membership = Membership::default();
            membership
                .ask(ActionExecutor::with_proxy("test".to_owned(), Some(rest.origin())).unwrap());
            membership.observe(&ready(&[]));
            assert_eq!(missed(&membership, &[HERE, OTHER]), None);
            membership.disconnected();
            membership.confirm_removals(true).await;
            assert_eq!(inside(&membership), [false, false], "purges still wait");
            membership.observe(&ready(&[]));
            assert_eq!(missed(&membership, &[HERE, OTHER]), Some(1), "only OTHER");
            assert_eq!(missed(&membership, &[HERE, OTHER]), Some(2));
            rest.shutdown().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_return_that_is_not_written_yet_is_no_missed_removal() {
        let (membership, _) = asking();
        let back = available(HERE);
        membership.observe(&ready(&[]));
        membership.observe(&back);
        membership.observe(&left(HERE, None));
        tokio::time::advance(SETTLED).await;
        membership.confirm_removals(false).await;
        for _ in 0..2 {
            assert_eq!(missed(&membership, &[HERE]), None);
        }
        membership.return_written(written_return(&back).unwrap());
        assert_eq!(missed(&membership, &[HERE]), None);
        assert_eq!(missed(&membership, &[HERE]), Some(1));
    }

    /// The bot moves between two servers and is always in one of them, so an
    /// answer that names both mixes two moments.
    #[test]
    fn one_answer_is_from_one_moment() {
        let membership = Membership::default();
        let (here, other) = (ready(&[HERE]), ready(&[OTHER]));
        membership.observe(&here);
        let done = std::sync::atomic::AtomicBool::new(false);
        let mixed = std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    membership.observe(&other);
                    membership.observe(&here);
                }
            });
            let mixed = (0..50_000).find(|_| absent(&membership) == [true, true]);
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            mixed
        });
        assert_eq!(mixed, None);
    }
}
