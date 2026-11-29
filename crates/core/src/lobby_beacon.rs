//! State and presentation for an automatic voice-lobby card.

use std::{collections::HashMap, time::Duration};

use crate::message_safety::{neutralize_mentions, text_len, truncate};

pub const BEACON_SOLO_DWELL_SECONDS: u64 = 75;
pub const BEACON_PING_COOLDOWN_SECONDS: u64 = 1800;
pub const BEACON_MEMBER_COOLDOWN_SECONDS: u64 = 900;
pub const BEACON_TTL: Duration = Duration::from_hours(12);
pub const MAX_NOTE_LENGTH: usize = 140;
const EDIT_INTERVAL: Duration = Duration::from_secs(10);
const SPARK_OVERLAP: Duration = Duration::from_mins(5);

#[derive(Clone, Copy)]
pub struct Timing {
    pub dwell: Duration,
    pub ping: Duration,
}

impl Timing {
    pub fn new(dwell_seconds: u64, ping_seconds: u64) -> Option<Self> {
        ((60..=90).contains(&dwell_seconds) && (900..=3600).contains(&ping_seconds)).then_some(
            Self {
                dwell: Duration::from_secs(dwell_seconds),
                ping: Duration::from_secs(ping_seconds),
            },
        )
    }
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            dwell: Duration::from_secs(BEACON_SOLO_DWELL_SECONDS),
            ping: Duration::from_secs(BEACON_PING_COOLDOWN_SECONDS),
        }
    }
}

/// One uninterrupted eligible solo stay in a channel. Keep the dwell after
/// attempting a post so a long-running solo stay cannot post again at TTL.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Dwell {
    starter: u64,
    since: Duration,
    attempted: bool,
}

impl Dwell {
    pub fn observe(slot: &mut Option<Self>, starter: Option<u64>, now: Duration) {
        if slot.as_ref().map(|dwell| dwell.starter) != starter {
            *slot = starter.map(|starter| Self {
                starter,
                since: now,
                attempted: false,
            });
        }
    }

    pub fn due(&self, now: Duration, timing: Timing) -> Option<u64> {
        (!self.attempted && now.saturating_sub(self.since) >= timing.dwell).then_some(self.starter)
    }

    pub fn mark_attempted(&mut self) {
        self.attempted = true;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Quiet {
    Session,
    Always,
    Off,
}

impl Quiet {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "session" => Some(Self::Session),
            "always" => Some(Self::Always),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}

pub fn bounded_note(value: &str) -> Option<Option<String>> {
    if text_len(value) > MAX_NOTE_LENGTH {
        return None;
    }
    let value = value.trim();
    Some((!value.is_empty()).then(|| value.to_owned()))
}

/// Neutralize each untrusted field before adding any trusted Discord syntax.
/// Break role/user/channel and timestamp syntax as well as Markdown.
fn field(text: &str, limit: usize) -> String {
    let text: String = truncate(text, limit)
        .chars()
        .filter_map(|ch| match ch {
            '\n' | '\r' | '\t' | '\u{2028}' | '\u{2029}' => Some(' '),
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => None,
            ch => (!ch.is_control()).then_some(ch),
        })
        .collect();
    let mut result = String::new();
    for ch in neutralize_mentions(&text).chars() {
        match ch {
            '<' => result.push_str("<\u{200b}"),
            ch => {
                if "\\`*_{}[]()>#+-.!|~".contains(ch) {
                    result.push('\\');
                }
                result.push(ch);
            }
        }
    }
    result
}

pub struct Beacon {
    pub channel: u64,
    pub starter: u64,
    pub started: Duration,
    pub started_unix: u64,
    pub peak: usize,
    pub sparked: bool,
    pub closed: Option<Duration>,
    name: String,
    game: Option<String>,
    note: Option<String>,
    humans: usize,
    overlap: HashMap<u64, Duration>,
    last_attempt: Duration,
    published: String,
}

impl Beacon {
    pub fn new(channel: u64, starter: u64, name: String, now: Duration, unix: u64) -> Self {
        Self {
            channel,
            starter,
            started: now,
            started_unix: unix,
            name,
            game: None,
            note: None,
            humans: 1,
            peak: 1,
            sparked: false,
            closed: None,
            overlap: HashMap::new(),
            last_attempt: now,
            published: String::new(),
        }
    }

    /// Feed occupancy changes and periodic samples so a sustained overlap can
    /// qualify even when the room has no new gateway events.
    pub fn observe(&mut self, humans: &[u64], game: Option<String>, now: Duration) {
        if self.closed.is_some() {
            return;
        }
        self.humans = humans.len();
        self.peak = self.peak.max(self.humans);
        self.game = game;
        if !self.sparked {
            self.overlap.retain(|member, _| humans.contains(member));
            if humans.contains(&self.starter) {
                for &member in humans.iter().filter(|&&member| member != self.starter) {
                    let since = self.overlap.entry(member).or_insert(now);
                    self.sparked |= now.saturating_sub(*since) >= SPARK_OVERLAP;
                }
            } else {
                self.overlap.clear();
            }
        }
        if humans.is_empty() || now.saturating_sub(self.started) >= BEACON_TTL {
            self.close(now);
        }
    }

    pub fn close(&mut self, now: Duration) {
        self.closed.get_or_insert(now);
    }

    /// Remove personal card text at the next delivery opportunity, even if
    /// a normal occupancy edit was just attempted.
    pub fn close_for_privacy(&mut self, now: Duration) {
        if self.closed.is_none() {
            self.close(now);
            self.last_attempt = now.saturating_sub(EDIT_INTERVAL);
        }
    }

    pub fn set_note(&mut self, member: u64, note: Option<String>) -> bool {
        if self.starter != member || self.closed.is_some() {
            return false;
        }
        self.note = note;
        true
    }

    pub fn render(&self) -> String {
        if let Some(closed) = self.closed {
            let minutes = closed.saturating_sub(self.started).as_secs() / 60;
            let badge = if self.sparked { " · Room Sparked" } else { "" };
            return format!(
                "**Closed{badge}** · <#{}>\nDuration: {minutes} min · Peak: {} in voice",
                self.channel, self.peak
            );
        }
        let status = if self.sparked {
            format!("Room Sparked! · {} in voice", self.humans)
        } else if self.humans > 1 {
            format!("Open Lobby · {} in voice", self.humans)
        } else {
            "Open Lobby · Waiting for +1 · 1 in voice".to_owned()
        };
        let mut card = format!(
            "**{status}**\n<#{}> · Starter: {}\nStarted <t:{}:R>",
            self.channel,
            field(&self.name, 100),
            self.started_unix,
        );
        for (label, value) in [("Game", &self.game), ("Note", &self.note)] {
            if let Some(value) = value {
                card.push_str(&format!("\n{label}: {}", field(value, MAX_NOTE_LENGTH)));
            }
        }
        card
    }

    /// Return the latest desired state once per edit interval. Failed edits
    /// retain the previous receipt and can try the newest state next interval.
    pub fn edit(&mut self, now: Duration) -> Option<String> {
        if now.saturating_sub(self.last_attempt) < EDIT_INTERVAL {
            return None;
        }
        let desired = self.render();
        if desired == self.published {
            return None;
        }
        self.last_attempt = now;
        Some(desired)
    }

    pub fn published(&mut self, content: String) {
        self.published = content;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    #[test]
    fn dwell_requires_a_continuous_eligible_solo_stay() {
        let timing = Timing::default();
        let mut slot = None;
        Dwell::observe(&mut slot, Some(3), s(0));
        assert_eq!(slot.as_ref().and_then(|d| d.due(s(74), timing)), None);
        Dwell::observe(&mut slot, None, s(74));
        assert!(slot.is_none());
        Dwell::observe(&mut slot, Some(3), s(80));
        Dwell::observe(&mut slot, Some(3), s(100));
        let dwell = slot.as_mut().expect("eligible solo stay");
        assert_eq!(dwell.due(s(154), timing), None);
        assert_eq!(dwell.due(s(155), timing), Some(3));
        dwell.mark_attempted();
        assert_eq!(dwell.due(s(1000), timing), None);
        Dwell::observe(&mut slot, Some(4), s(200));
        assert_eq!(slot.and_then(|d| d.due(s(275), timing)), Some(4));
        assert!(Timing::new(59, 1800).is_none());
        assert!(Timing::new(90, 3600).is_some());
        assert_eq!(Timing::default().ping, s(1800));
    }

    #[test]
    fn edits_coalesce_presence_note_and_occupancy_without_resetting_overlap() {
        let mut beacon = Beacon::new(90, 3, "Player".into(), s(75), 1000);
        let initial = beacon.render();
        assert!(initial.contains("Open Lobby · Waiting for +1 · 1 in voice"));
        assert!(initial.contains("<#90> · Starter: Player\nStarted <t:1000:R>"));
        assert!(!initial.contains("Game:"));
        beacon.published(initial);
        beacon.observe(&[3, 4], Some("Apex".into()), s(77));
        beacon.observe(&[3, 4, 5], Some("Minecraft".into()), s(80));
        assert!(!beacon.set_note(4, Some("spoof".into())));
        assert!(beacon.set_note(3, Some("Ready".into())));
        assert_eq!(beacon.edit(s(84)), None);
        let edit = beacon.edit(s(85)).expect("latest card");
        assert!(edit.contains("Open Lobby · 3 in voice"));
        assert!(edit.contains("Game: Minecraft\nNote: Ready"));
        beacon.published(edit);
        assert!(beacon.edit(s(95)).is_none());
        beacon.observe(&[3], None, s(100));
        let edit = beacon.edit(s(100)).expect("solo again");
        assert!(edit.contains("Waiting for +1"));
        assert!(!edit.contains("Game:"));
        beacon.observe(&[3, 5], None, s(110));
        beacon.observe(&[3, 5], None, s(409));
        assert!(!beacon.sparked);
        beacon.observe(&[3, 5], None, s(410));
        assert!(beacon.render().contains("Room Sparked! · 2 in voice"));
        beacon.observe(&[3], None, s(411));
        assert!(beacon.sparked);
        beacon.observe(&[], None, s(430));
        assert!(beacon.render().contains("Closed · Room Sparked"));
        assert!(beacon.render().contains("Duration: 5 min · Peak: 3"));
        assert!(!beacon.set_note(3, None));
        beacon.observe(&[3], None, s(500));
        assert_eq!(beacon.closed, Some(s(430)));
    }

    #[test]
    fn ttl_and_close_retry_are_bounded_by_the_edit_interval() {
        let mut beacon = Beacon::new(90, 3, "Player".into(), s(0), 1000);
        beacon.published(beacon.render());
        beacon.observe(&[3], None, BEACON_TTL - s(1));
        assert_eq!(beacon.closed, None);
        beacon.observe(&[3, 4], None, BEACON_TTL);
        let closed = beacon.edit(BEACON_TTL).expect("close edit");
        assert_eq!(beacon.edit(BEACON_TTL + s(9)), None);
        assert_eq!(beacon.edit(BEACON_TTL + s(10)), Some(closed));
    }

    #[test]
    fn escapes_member_text_and_bounds_optional_controls() {
        let mut beacon = Beacon::new(90, 3, "<@111>*".into(), s(0), 1000);
        beacon.observe(&[3], Some("@\0here\n**game** <@&7>".into()), s(0));
        assert!(beacon.set_note(3, bounded_note("[test](https://example.com)").flatten()));
        let card = beacon.render();
        assert!(card.contains("<\u{200b}@111\\>\\*"));
        assert!(card.contains("@\u{200b}here \\*\\*game\\*\\* <\u{200b}@&7\\>"));
        assert!(card.contains("\\[test\\]\\("));
        assert_eq!(bounded_note(&"😀".repeat(70)), Some(Some("😀".repeat(70))));
        assert_eq!(bounded_note(&"😀".repeat(71)), None);
        assert_eq!(bounded_note("  "), Some(None));
        assert!(Quiet::parse("session") == Some(Quiet::Session));
        assert!(Quiet::parse("always") == Some(Quiet::Always));
        assert!(Quiet::parse("off") == Some(Quiet::Off));
        assert!(Quiet::parse("other").is_none());
    }
}
