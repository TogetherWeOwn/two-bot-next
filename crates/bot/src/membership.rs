//! Which servers the bot is in, as far as its gateway connection can tell.
//!
//! A queued server purge is only a note that the bot was removed. A return that
//! Discord has not delivered yet, or that could not be written, leaves the note
//! in place, so retention asks here before it deletes and again right before it
//! commits.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use twilight_gateway::Event;
use twilight_model::gateway::payload::incoming::GuildCreate;

#[derive(Default)]
pub(crate) struct Membership(Mutex<Seen>);

#[derive(Default)]
struct Seen {
    /// Every server the bot is in. Unknown until READY lists them, and again
    /// after a dispatch was lost.
    servers: Option<HashSet<u64>>,
    /// The connection is up, and a resumed one has replayed what it missed.
    current: bool,
    /// The current retention run asked while nobody could tell.
    unanswered: bool,
    /// Returns that have come but are not written yet, by server. Until then the queue
    /// has the removal that they ended, even if the bot is out again. A return whose
    /// write fails stays here: the process ends then, and Discord sends it again.
    unwritten: HashMap<u64, u32>,
}

impl Membership {
    fn seen(&self) -> std::sync::MutexGuard<'_, Seen> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Record a dispatch as soon as it is received, before any write it causes.
    pub(crate) fn observe(&self, event: &Event) {
        let mut seen = self.seen();
        match event {
            Event::Ready(ready) => {
                seen.servers = Some(ready.guilds.iter().map(|guild| guild.id.get()).collect());
                seen.current = true;
            }
            Event::Resumed => seen.current = true,
            Event::GuildCreate(created) => {
                if let Some(servers) = &mut seen.servers {
                    servers.insert(created.id().get());
                }
                if let Some(guild) = written_return(event) {
                    *seen.unwritten.entry(guild).or_default() += 1;
                }
            }
            // An outage: the bot is still in the server.
            Event::GuildDelete(deleted) if deleted.unavailable == Some(true) => {}
            Event::GuildDelete(deleted) => {
                if let Some(servers) = &mut seen.servers {
                    servers.remove(&deleted.id.get());
                }
            }
            _ => {}
        }
    }

    /// The queue knows of one more return of this server.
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
        Some(!self.seen().servers.as_ref()?.contains(&guild))
    }

    pub(crate) fn retention_run_begins(&self) {
        self.seen().unanswered = false;
    }

    /// The last retention run held purges because nobody could tell, and now the bot can.
    pub(crate) fn can_tell_now(&self) -> bool {
        let seen = self.seen();
        seen.unanswered && seen.current && seen.servers.is_some()
    }

    /// The servers that the bot knows it is not in, and none unless it is
    /// connected. One with a return that is not written yet is not among them. The
    /// whole answer is from one moment: a return or a lost connection comes before all
    /// of it or after all of it.
    pub(crate) fn confirmed_absent(&self, guild_ids: &[String]) -> HashSet<String> {
        let mut seen = self.seen();
        let (true, Some(servers)) = (seen.current, &seen.servers) else {
            seen.unanswered |= !guild_ids.is_empty();
            return HashSet::new();
        };
        let absent = |guild: &str| {
            guild.parse().is_ok_and(|guild| {
                !servers.contains(&guild) && !seen.unwritten.contains_key(&guild)
            })
        };
        guild_ids.iter().filter(|id| absent(id)).cloned().collect()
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
        seen.servers = Some(HashSet::new());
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

    const HERE: &str = "111111111111111111";
    const OTHER: &str = "222222222222222222";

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

    fn absent(membership: &Membership) -> [bool; 2] {
        let absent = membership.confirmed_absent(&[HERE, OTHER].map(str::to_owned));
        [HERE, OTHER].map(|guild| absent.contains(guild))
    }

    #[test]
    fn only_a_listed_and_connected_bot_confirms_that_it_is_out() {
        let membership = Membership::default();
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
        assert_eq!(absent(&membership), [true, true], "a removal");
        assert_eq!(membership.absent_from(HERE), Some(true), "a removal");
        membership.observe(&dispatch(
            "GUILD_CREATE",
            json!({"id":HERE,"unavailable":true}),
        ));
        assert_eq!(absent(&membership), [false, true], "a return in an outage");
        assert_eq!(membership.absent_from(HERE), Some(false), "a return");
    }

    #[test]
    fn a_resumed_connection_confirms_again_unless_dispatches_were_lost() {
        let membership = Membership::default();
        membership.observe(&ready(&[HERE]));
        membership.disconnected();
        assert_eq!(absent(&membership), [false, false], "disconnected");
        membership.observe(&left(HERE, None));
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
        let mut guild: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/voice_guild.json")).unwrap();
        guild["id"] = json!(HERE);
        let back = dispatch("GUILD_CREATE", guild);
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
