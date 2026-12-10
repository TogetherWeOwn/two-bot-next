//! Turn one confirmed discovery catalog into ordered help pages.

use super::pages::{plan, Block, Page, PlanError};
use super::{help_catalog, HelpCatalog, HelpSection};
use crate::commands::{CommandDefinition, GUILD_COMMAND_LIMIT, PERM_MANAGE_CHANNELS};
use crate::custom_commands::{escape_inspect_text, MAX_COMMAND_NAME_CHARS};
use crate::message_safety::{
    neutralize_mentions, text_len, EMBED_FIELD_NAME_LIMIT, EMBED_FIELD_VALUE_LIMIT,
    EMBED_TOTAL_LIMIT,
};

const COMMAND_SEPARATOR: &str = " · ";

/// Plan discovery without clipping. `reserved` covers the caller's title and
/// longest footer. The repeated description is budgeted here. Pass definitions
/// from one confirmed snapshot.
pub fn plan_discovery(defs: &[CommandDefinition], reserved: usize) -> Result<Vec<Page>, PlanError> {
    // Bound formatting before allocating the catalog or joined commands.
    if defs.len() > GUILD_COMMAND_LIMIT
        || defs.iter().any(|def| {
            def.name.is_empty() || def.name.chars().nth(MAX_COMMAND_NAME_CHARS).is_some()
        })
    {
        return Err(PlanError);
    }
    plan_catalog(&help_catalog(defs), &task_instructions(defs), reserved)
}

fn task_instructions(defs: &[CommandDefinition]) -> String {
    let member_command = |name| {
        defs.iter()
            .any(|def| def.name == name && def.default_member_permissions.is_none())
    };
    let mut tasks = Vec::new();
    if member_command("rank") {
        tasks.push("**Check your progress** · Run `/rank` to see your XP, level, and server rank.");
    }
    // The catalog uses /textchannels to identify the voice set. Check its
    // permission too, since an older custom row can share either name.
    let manage_channels = PERM_MANAGE_CHANNELS.to_string();
    let voice_published = defs.iter().any(|def| {
        def.name == "textchannels"
            && def.default_member_permissions.as_deref() == Some(manage_channels.as_str())
    });
    if voice_published && member_command("name") {
        tasks.push("**Rename your voice room** · In your temporary room, run `/name` and choose **Custom name**.");
    }
    tasks.join("\n")
}

fn plan_catalog(
    catalog: &HelpCatalog<'_>,
    tasks: &str,
    reserved: usize,
) -> Result<Vec<Page>, PlanError> {
    let description = format!("{}\n{}", catalog.heading, catalog.closing_note);
    let groups: Vec<_> = catalog.sections.iter().flat_map(group_fragments).collect();
    // The planner keeps this fragment whole and places it before the groups.
    let blocks: Vec<_> = (!tasks.is_empty())
        .then_some(Block::DescriptionFragment(tasks))
        .into_iter()
        .chain(groups.iter().map(Fragment::block))
        .collect();
    let has_fallback = blocks
        .iter()
        .any(|b| matches!(b, Block::DescriptionFragment(_)));
    let inside = text_len(&description) + if has_fallback { 2 } else { 0 };
    let budget = EMBED_TOTAL_LIMIT
        .checked_sub(reserved)
        .and_then(|left| left.checked_sub(inside))
        .ok_or(PlanError)?;
    // A tight caller budget must not make the planner split an escaped field.
    if blocks.iter().any(
        |b| matches!(b, Block::Field(title, value) if text_len(title) + text_len(value) > budget),
    ) {
        return Err(PlanError);
    }
    let mut pages = plan(&blocks, reserved, inside)?;
    for page in &mut pages {
        page.description = if page.description.is_empty() {
            description.clone()
        } else {
            format!("{description}\n\n{}", page.description)
        };
    }
    Ok(pages)
}

enum Fragment {
    Field(String, String),
    Description(String),
}

impl Fragment {
    fn block(&self) -> Block<'_> {
        match self {
            Self::Field(title, value) => Block::Field(title, value),
            Self::Description(text) => Block::DescriptionFragment(text),
        }
    }
}

fn group_fragments(section: &HelpSection<'_>) -> Vec<Fragment> {
    let hint = section.requires.map(|perm| format!("Needs {perm}\n"));
    let hint = hint.as_deref().unwrap_or_default();
    let capacity = EMBED_FIELD_VALUE_LIMIT.saturating_sub(text_len(hint));
    let commands = section.commands.iter().map(|name| {
        let token = escape_inspect_text(&format!("/{}", neutralize_mentions(name)));
        (token, COMMAND_SEPARATOR)
    });
    let notes = section
        .notes
        .iter()
        .map(|note| (neutralize_mentions(note), "\n"));
    let mut fragments = Vec::new();
    let mut body = String::new();
    let mut used = 0;
    for (entry, separator) in commands.chain(notes) {
        let cost = text_len(&entry);
        if used != 0 && used + text_len(separator) + cost > capacity {
            fragments.push(std::mem::take(&mut body));
            used = 0;
        }
        if used != 0 {
            body.push_str(separator);
            used += text_len(separator);
        }
        body.push_str(&entry);
        used += cost;
    }
    if !body.is_empty() {
        fragments.push(body);
    }
    fragments
        .into_iter()
        .enumerate()
        .map(|(i, body)| {
            let title = if i == 0 {
                section.title.to_owned()
            } else {
                format!("{} (continued)", section.title)
            };
            if text_len(&title) <= EMBED_FIELD_NAME_LIMIT && text_len(&body) <= capacity {
                Fragment::Field(title, format!("{hint}{body}"))
            } else {
                let mut header = format!("**{title}**");
                if let Some(perm) = section.requires {
                    header.push_str(&format!(" — needs {perm}"));
                }
                Fragment::Description(format!("{header}\n{body}"))
            }
        })
        .collect()
}
