//! Builder-owned pins: the pasted-event-link `/rsvp` receipt follows the
//! committed transition, not just the first-response sentence.
//!
//! The protected saved-response acceptance drives raw numeric ids and the
//! protected link acceptance only a first response, so neither notices if the
//! link branch fell back to the generic `RSVP saved: {status}. Event `id`.`
//! copy for a member who already has a saved response.

use super::*;

#[allow(dead_code)]
fn link() -> String {
    format!("https://discord.com/events/{GUILD}/{EVENT}")
}
