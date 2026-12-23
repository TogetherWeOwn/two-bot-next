
## before, 2 rounds

### Delivered twice, compared with once

| Delivery | Compared with | Events affected, of 82 | Doubled | Lost | Changed |
|---|---|---|---|---|---|
| once again | once | 0 | 0 | 0 | 0 |
| resume | once | 0 | 0 | 0 | 0 |
| back to back | once | 71 | 74 | 1 to 2 | 0 to 1 |
| later | once | 71 | 81 | 0 | 0 |
| restart | once | 72 | 84 | 0 | 1 |
| two bots | once | 70 | 106 to 112 | 0 | 0 |
| real repeat, back to back | real repeat | 70 | 202 to 203 | 0 | 0 to 2 |
| real repeat, two bots | real repeat | 70 | 230 to 237 | 0 | 0 to 1 |

### By event

| Event | What doubled, was lost or changed | In |
|---|---|---|
| member joins | doubled: Discord POST /channels/goodbye/messages; doubled: event_store GUILD_MEMBER_ADD; doubled: event_store GUILD_MEMBER_REMOVE; doubled: events member_leave | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| member leaves | doubled: Discord POST /channels/goodbye/messages; doubled: event_store GUILD_MEMBER_ADD; doubled: event_store GUILD_MEMBER_REMOVE; doubled: events member_leave | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| member updated | doubled: event_store GUILD_MEMBER_UPDATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| message edited | doubled: event_store MESSAGE_UPDATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| message edited without a time | doubled: event_store MESSAGE_UPDATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| message deleted | doubled: event_store MESSAGE_DELETE | back to back, later, restart, two bots, real repeat, two bots |
| messages bulk deleted | doubled: event_store MESSAGE_DELETE_BULK | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| reaction added | doubled: event_store MESSAGE_REACTION_ADD; doubled: event_store MESSAGE_REACTION_REMOVE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| reaction removed | doubled: event_store MESSAGE_REACTION_ADD; doubled: event_store MESSAGE_REACTION_REMOVE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| role menu reaction added | doubled: event_store MESSAGE_REACTION_ADD; doubled: event_store MESSAGE_REACTION_REMOVE; doubled: self_role_audit already_held; doubled: self_role_audit assigned; doubled: self_role_audit removed | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| role menu reaction removed | doubled: event_store MESSAGE_REACTION_ADD; doubled: event_store MESSAGE_REACTION_REMOVE; doubled: self_role_audit already_absent; doubled: self_role_audit assigned; doubled: self_role_audit removed | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| reaction added again after a clear | doubled: event_store MESSAGE_REACTION_ADD | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| all reactions cleared | doubled: event_store MESSAGE_REACTION_REMOVE_ALL | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| one emoji cleared | doubled: event_store MESSAGE_REACTION_REMOVE_EMOJI | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| poll vote added | doubled: event_store MESSAGE_POLL_VOTE_ADD; doubled: event_store MESSAGE_POLL_VOTE_REMOVE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| poll vote removed | doubled: event_store MESSAGE_POLL_VOTE_ADD; doubled: event_store MESSAGE_POLL_VOTE_REMOVE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| channel created | doubled: event_store CHANNEL_CREATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| channel updated | doubled: event_store CHANNEL_CREATE; doubled: event_store CHANNEL_UPDATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| channel deleted | doubled: event_store CHANNEL_DELETE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| pins changed | doubled: event_store CHANNEL_PINS_UPDATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| last pin removed | doubled: event_store CHANNEL_PINS_UPDATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| thread updated | doubled: event_store THREAD_UPDATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| thread deleted | doubled: event_store THREAD_DELETE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| thread list synced | doubled: event_store THREAD_LIST_SYNC | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| own thread membership | doubled: event_store THREAD_MEMBER_UPDATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| member enters thread | doubled: event_store THREAD_MEMBER_ADD; doubled: event_store THREAD_MEMBER_REMOVE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| member exits thread | doubled: event_store THREAD_MEMBER_ADD; doubled: event_store THREAD_MEMBER_REMOVE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| role created | doubled: event_store GUILD_ROLE_CREATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| role updated | doubled: event_store GUILD_ROLE_CREATE; doubled: event_store GUILD_ROLE_UPDATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| role deleted | doubled: event_store GUILD_ROLE_DELETE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| server updated | doubled: event_store GUILD_UPDATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| emoji list changed | doubled: event_store GUILD_EMOJIS_UPDATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| sticker list changed | doubled: event_store GUILD_STICKERS_UPDATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| sound created | doubled: event_store GUILD_SOUNDBOARD_SOUND_CREATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| sound updated | doubled: event_store GUILD_SOUNDBOARD_SOUND_UPDATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| sound deleted | doubled: event_store GUILD_SOUNDBOARD_SOUND_DELETE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| sound list changed | doubled: event_store GUILD_SOUNDBOARD_SOUNDS_UPDATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| integration added | doubled: event_store INTEGRATION_CREATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| integration updated | doubled: event_store INTEGRATION_UPDATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| integration removed | doubled: event_store INTEGRATION_DELETE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| integrations changed | doubled: event_store GUILD_INTEGRATIONS_UPDATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| webhooks changed | doubled: event_store WEBHOOKS_UPDATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| member banned | doubled: event_store GUILD_BAN_ADD; doubled: event_store GUILD_BAN_REMOVE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| member unbanned | doubled: event_store GUILD_BAN_ADD; doubled: event_store GUILD_BAN_REMOVE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| filter rule created | doubled: event_store AUTO_MODERATION_RULE_CREATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| filter rule updated | doubled: event_store AUTO_MODERATION_RULE_UPDATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| filter rule deleted | doubled: event_store AUTO_MODERATION_RULE_DELETE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| filter rule fired | doubled: event_store AUTO_MODERATION_ACTION_EXECUTION | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| filter rule blocked a message | doubled: event_store AUTO_MODERATION_ACTION_EXECUTION | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| invite created | doubled: event_store INVITE_CREATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| invite deleted | doubled: event_store INVITE_CREATE; doubled: event_store INVITE_DELETE | back to back, two bots, real repeat, back to back, real repeat, two bots |
| event scheduled | doubled: event_store GUILD_SCHEDULED_EVENT_CREATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| event updated | doubled: event_store GUILD_SCHEDULED_EVENT_CREATE; doubled: event_store GUILD_SCHEDULED_EVENT_UPDATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| event cancelled | doubled: event_store GUILD_SCHEDULED_EVENT_CREATE; doubled: event_store GUILD_SCHEDULED_EVENT_DELETE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| event RSVP added | doubled: event_store GUILD_SCHEDULED_EVENT_CREATE; doubled: event_store GUILD_SCHEDULED_EVENT_USER_ADD; doubled: event_store GUILD_SCHEDULED_EVENT_USER_REMOVE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| event RSVP removed | doubled: event_store GUILD_SCHEDULED_EVENT_CREATE; doubled: event_store GUILD_SCHEDULED_EVENT_USER_ADD; doubled: event_store GUILD_SCHEDULED_EVENT_USER_REMOVE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| stage opened | doubled: event_store STAGE_INSTANCE_CREATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| stage updated | doubled: event_store STAGE_INSTANCE_CREATE; doubled: event_store STAGE_INSTANCE_UPDATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| stage closed | doubled: event_store STAGE_INSTANCE_DELETE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| voice joined | doubled: community_facts voice_session_ended; doubled: community_facts voice_session_started; doubled: event_store VOICE_STATE_UPDATE; doubled: events voice_session_end; doubled: events voice_session_start | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| voice left | doubled: community_facts voice_session_ended; doubled: community_facts voice_session_started; doubled: event_store VOICE_STATE_UPDATE; doubled: events voice_session_end; doubled: events voice_session_start | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| voice left after a minute | doubled: community_facts voice_session_ended; doubled: community_facts voice_session_started; doubled: event_store VOICE_STATE_UPDATE; doubled: events voice_session_end; doubled: events voice_session_start | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| voice moved | doubled: community_facts voice_session_ended; doubled: community_facts voice_session_started; doubled: event_store VOICE_STATE_UPDATE; doubled: events voice_session_end; doubled: events voice_session_start | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| own room requested | doubled: community_facts voice_session_ended; doubled: community_facts voice_session_started; doubled: event_store VOICE_STATE_UPDATE; doubled: events voice_session_end; doubled: events voice_session_start | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| voice status set | doubled: event_store VOICE_CHANNEL_STATUS_UPDATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| voice effect sent | doubled: event_store VOICE_CHANNEL_EFFECT_SEND | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| presence changed | doubled: event_store PRESENCE_UPDATE; doubled: event_store VOICE_STATE_UPDATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| typing | doubled: event_store TYPING_START_ROLLUP | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| typing, older second last | doubled: event_store MESSAGE_REACTION_ADD; doubled: event_store TYPING_START_ROLLUP | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| ticket opened | changed: Discord POST /guilds/guild/channels; changed: tickets; doubled: Discord PATCH /webhooks/bot/token079.interaction1/messages/@original; doubled: Discord PATCH /webhooks/bot/token079.interaction2/messages/@original; lost: Discord POST /guilds/guild/channels | back to back, restart, real repeat, back to back |
| server unavailable and back | doubled: event_store GUILD_CREATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| message in a sticky channel | doubled: Discord DELETE /channels/sticky/messages/<new id>; doubled: Discord POST /channels/sticky/messages; doubled: automation_audit_log sticky.run | later, restart, real repeat, back to back |
| (shared) | doubled: Discord DELETE /channels/<new id>; doubled: event_store INVITE_DELETE | later, restart |

### Real repeats that leave no second effect

| Event | Why |
|---|---|
| ticket opened | one open ticket for each member, so the second request is refused |
| command permissions changed |  |
| bot user updated |  |
| server unavailable and back | sent again after an outage; the roster is merged, not added |

## after, 2 rounds

### Delivered twice, compared with once

| Delivery | Compared with | Events affected, of 82 | Doubled | Lost | Changed |
|---|---|---|---|---|---|
| once again | once | 0 | 0 | 0 | 0 |
| resume | once | 0 | 0 | 0 | 0 |
| back to back | once | 12 to 13 | 12 to 13 | 0 to 2 | 0 |
| later | once | 15 | 19 | 0 | 0 |
| restart | once | 22 | 29 | 0 | 1 |
| two bots | once | 20 | 42 to 44 | 0 | 0 |
| real repeat, back to back | real repeat | 14 | 30 to 31 | 0 | 0 to 2 |
| real repeat, two bots | real repeat | 22 to 23 | 83 to 84 | 1 to 2 | 0 |

### By event

| Event | What doubled, was lost or changed | In |
|---|---|---|
| role menu reaction added | doubled: self_role_audit already_held; doubled: self_role_audit assigned; doubled: self_role_audit removed | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| role menu reaction removed | doubled: self_role_audit already_absent; doubled: self_role_audit assigned; doubled: self_role_audit removed | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| all reactions cleared | doubled: event_store MESSAGE_REACTION_REMOVE_ALL | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| one emoji cleared | doubled: event_store MESSAGE_REACTION_REMOVE_EMOJI | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| pins changed | doubled: event_store CHANNEL_PINS_UPDATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| last pin removed | doubled: event_store CHANNEL_PINS_UPDATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| thread list synced | doubled: event_store THREAD_LIST_SYNC | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| integrations changed | doubled: event_store GUILD_INTEGRATIONS_UPDATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| webhooks changed | doubled: event_store WEBHOOKS_UPDATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| filter rule blocked a message | doubled: event_store AUTO_MODERATION_ACTION_EXECUTION | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| voice effect sent | doubled: event_store VOICE_CHANNEL_EFFECT_SEND | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| server unavailable and back | doubled: event_store GUILD_CREATE | back to back, later, restart, two bots, real repeat, back to back, real repeat, two bots |
| ticket opened | changed: tickets; doubled: Discord PATCH /webhooks/bot/token079.interaction1/messages/@original; lost: Discord POST /guilds/guild/channels; lost: Discord POST /interactions/079.interaction2/token079.interaction2/callback; lost: tickets | back to back, restart, real repeat, back to back, real repeat, two bots |
| message in a sticky channel | doubled: Discord DELETE /channels/sticky/messages/<new id>; doubled: Discord POST /channels/sticky/messages; doubled: automation_audit_log sticky.run | later, restart |
| voice moved | doubled: community_facts voice_session_ended; doubled: community_facts voice_session_started; doubled: event_store VOICE_STATE_UPDATE; doubled: events voice_session_end; doubled: events voice_session_start | later, restart, two bots, real repeat, two bots |
| own room requested | doubled: community_facts voice_session_ended; doubled: community_facts voice_session_started; doubled: event_store VOICE_STATE_UPDATE; doubled: events voice_session_end; doubled: events voice_session_start | later, restart, two bots, real repeat, two bots |
| voice joined | doubled: community_facts voice_session_ended; doubled: community_facts voice_session_started; doubled: event_store VOICE_STATE_UPDATE; doubled: events voice_session_end; doubled: events voice_session_start | restart, two bots, real repeat, two bots |
| voice left | doubled: community_facts voice_session_ended; doubled: community_facts voice_session_started; doubled: event_store VOICE_STATE_UPDATE; doubled: events voice_session_end; doubled: events voice_session_start | restart, two bots, real repeat, two bots |
| voice left after a minute | doubled: community_facts voice_session_ended; doubled: community_facts voice_session_started; doubled: event_store VOICE_STATE_UPDATE; doubled: events voice_session_end; doubled: events voice_session_start | restart, two bots, real repeat, two bots |
| typing | doubled: event_store TYPING_START_ROLLUP | restart, two bots, real repeat, two bots |
| typing, older second last | doubled: event_store TYPING_START_ROLLUP | restart, two bots, real repeat, two bots |
| (shared) | doubled: Discord DELETE /channels/<new id> | restart |
| presence changed | doubled: community_facts voice_session_started; doubled: event_store VOICE_STATE_UPDATE; doubled: events voice_session_start | two bots, real repeat, two bots |
| reaction added again after a clear | doubled: event_store MESSAGE_REACTION_ADD | real repeat, back to back, real repeat, two bots |
| message sent | lost: events second_message | real repeat, two bots |

### Real repeats that leave no second effect

| Event | Why |
|---|---|
| command permissions changed |  |
| bot user updated |  |
| server unavailable and back | sent again after an outage; the roster is merged, not added |

## after compared with before, every event delivered once

### Totals

| Delivery | Compared with | Events affected, of 82 | Doubled | Lost | Changed |
|---|---|---|---|---|---|
| once | before | 0 | 0 | 0 | 0 |
| real repeat | before | 0 to 1 | 0 to 1 | 0 | 0 |

### By event

| Event | What doubled, was lost or changed | In |
|---|---|---|
| ticket opened | doubled: Discord POST /interactions/079.interaction2/token079.interaction2/callback | real repeat |
