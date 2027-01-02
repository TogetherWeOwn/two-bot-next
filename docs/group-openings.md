# Host-Approved Group Openings

This documents the expand-only database schema and read-only feed contract for
[`two-bot-next#3955`](https://github.com/TogetherWeOwn/two-bot-next/issues/3955)
(blocking `two-web-next#3603`). Publication remains **disabled**: `readGroupFeed`
in `two-web-next` still returns `{ data: [] }`, no `web_v1` view or HTTP route
exposes these rows yet, and no Discord command writes the new columns yet.

## Schema (migration `0522_lfg_group_opening_metadata.sql`)

Four additive columns on `lfg_posts`:

| Column | Type | Default | Purpose |
| --- | --- | --- | --- |
| `game_data_id` | `TEXT` (nullable) | `NULL` | Explicit Game Data API game ID selected by the host |
| `platform` | `TEXT` (nullable) | `NULL` | Lowercase platform slug (`pc`, `console`, etc.) selected by the host |
| `public_listing` | `BOOLEAN NOT NULL` | `FALSE` | Explicit host consent to list publicly; `FALSE` for existing, private, and withdrawn posts |
| `listing_approved_at` | `TIMESTAMPTZ` (nullable) | `NULL` | UTC timestamp when the host approved listing; `NULL` when unlisted or withdrawn |

Three `NOT VALID` check constraints protect future writes without scanning
historical rows:

- `lfg_posts_game_data_id_nonempty`: non-blank when present.
- `lfg_posts_platform_slug`: matches `^[a-z0-9][a-z0-9_-]{0,31}$` when present.
- `lfg_posts_public_listing_requires_approval`: `public_listing = TRUE` requires
  non-null `game_data_id`, `platform`, and `listing_approved_at`.

### Rollback safety

Older bot releases ignore all four columns and continue inserting and updating
posts with `public_listing = FALSE` and `NULL` metadata. If code is reverted,
keep migration `0522` and its `migrations.lock` entry so sqlx matches databases
that already applied it.

## Feed Contract

`two_bot_core::lfg_opening::GroupOpeningFeed` matches the Zod schema in
`two-web-next` `src/games/group-opening.ts` (`readGroupFeed(gameId)`):

```json
{
  "data": [
    {
      "id": "lfg-123",
      "gameId": "gda_elden_ring",
      "platform": "pc",
      "title": "Co-op bosses",
      "startsAt": "2027-01-02T14:00:00.000Z",
      "visibility": "public",
      "hostApproved": true,
      "status": "open",
      "places": 4,
      "taken": 1,
      "destination": "https://discord.com/channels/111111111111111111/222222222222222222/333333333333333333",
      "checkedAt": "2027-01-02T11:55:00.000Z"
    }
  ]
}
```

Rules enforced by `lfg_store::list_public_group_openings` and
`lfg_opening::{project_listing, project_group_feed, select_group_opening}`:

- **Explicit host opt-in only:** requires `game_data_id`, `platform`,
  `public_listing = TRUE`, and `listing_approved_at IS NOT NULL`. Nothing is
  ever inferred from `title`.
- **Lowercase platform slug:** emit `"pc"` / `"console"` on the wire.
  `two-web-next`'s `platformName()` maps `"pc" -> "PC"` and
  `"console" -> "Console"`; sending `"PC"` produces `"Pc"` and fails to match.
- **No member identities:** only aggregate `SUM(lfg_roles.slots)` (`places`) and
  `COUNT(lfg_signups.*)` (`taken`) are queried. Neither `created_by` nor
  `lfg_signups.user_id` is selected or serialized.
- **Read-only:** reading the feed never mutates posts, roles, or signups.
- **Freshness and start-time cutoff:** `startsAt` must be strictly in the future,
  and `checkedAt` must be sampled when the DB read begins (never later than the
  visitor's `now`, and at most 15 minutes old: `LISTING_FRESH_MS`).
- **Full groups lose their join link:** full groups (`taken >= places`) remain in
  the feed so `groupOpening()` can prefer a later open group or render
  `{ state: "full" }` **without** `destination`, `places`, or `open`. Never send
  raw feed entries directly to a browser; always pass them through
  `groupOpening()`.

## How `two-web-next` Should Consume This Before Enabling Publication

Keep `readGroupFeed` returning `{ data: [] }` until all of these land:

1. **Host write path:** command/UI wiring where the host explicitly selects the
   Game Data API game ID, platform slug, and public approval (and withdrawal
   sets `public_listing = FALSE` and `listing_approved_at = NULL`).
2. **Read-only transport:** expose the exact projection through a dedicated
   `web_v1` view (with `two_web_reader` `SELECT` only and `contract_version`
   bump) or a signed read action. Do not grant direct read access to
   `lfg_signups` or `lfg_posts.created_by`.
3. **Server-side evaluation:** `readGroupFeed(gameId)` calls the transport and
   returns `{ data }` to `groupOpening(feed, gameId, offer, now)` on the server.
   Verify that full groups return `{ state: "full" }` without `destination`,
   and closed, started, private, withdrawn, or stale posts return
   `{ state: "none" }`.
4. **Snapshot clock:** set `checkedAt` from the read-start UTC timestamp so
   clock skew cannot make a check appear newer than the visitor request.
