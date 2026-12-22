//! Which servers the bot is in, as far as its gateway connection can tell.
//!
//! A queued server purge is only a note that the bot was removed. A return that
//! Discord has not delivered yet, or that could not be written, leaves the note
//! in place, so retention asks here before it deletes and again before it
//! commits.

use std::collections::HashSet;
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

    /// True only while the bot is connected and knows that it is not in the
    /// server.
    pub(crate) fn confirmed_absent(&self, guild_id: &str) -> bool {
        let seen = self.seen();
        let (true, Some(servers), Ok(guild)) =
            (seen.current, &seen.servers, guild_id.parse::<u64>())
        else {
            return false;
        };
        !servers.contains(&guild)
    }

    /// Connected, and READY listed no server.
    #[cfg(test)]
    pub(crate) fn outside_every_server() -> Self {
        Self(Mutex::new(Seen {
            servers: Some(HashSet::new()),
            current: true,
        }))
    }
}

/// The bot is back in a server other than the configured one. The checkpoint
/// refuses every other effect of another server, but its purge must still go.
pub(crate) fn is_foreign_return(event: &Event, configured: &str) -> bool {
    matches!(event, Event::GuildCreate(created)
        if matches!(created.as_ref(), GuildCreate::Available(_))
            && created.id().get().to_string() != configured)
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
        [HERE, OTHER].map(|guild| membership.confirmed_absent(guild))
    }

    #[test]
    fn only_a_listed_and_connected_bot_confirms_that_it_is_out() {
        let membership = Membership::default();
        assert_eq!(absent(&membership), [false, false], "not connected yet");
        membership.observe(&ready(&[HERE]));
        assert_eq!(absent(&membership), [false, true]);
        assert!(!membership.confirmed_absent("not a server"));

        membership.observe(&left(HERE, Some(true)));
        assert_eq!(absent(&membership), [false, true], "an outage");
        membership.observe(&left(HERE, None));
        assert_eq!(absent(&membership), [true, true], "a removal");
        membership.observe(&dispatch(
            "GUILD_CREATE",
            json!({"id":HERE,"unavailable":true}),
        ));
        assert_eq!(absent(&membership), [false, true], "a return in an outage");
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
}
