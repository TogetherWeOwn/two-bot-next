const ENDPOINT = "https://api.listenbrainz.org/1/submit-listens";
const RETENTION_MS = 7 * 24 * 60 * 60 * 1_000;
const REQUEST_MS = 10_000;
const RETRY_MS = 60_000;
const REJECTED_RETRY_MS = 24 * 60 * RETRY_MS;
const BATCH_SIZE = 1_000;
// Leave space for the request envelope in ListenBrainz's per-listen byte budget.
const LISTEN_BYTES = 10_240 - 64;
const MBID = /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/i;
const PLAY_UUID = /^[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/i;

// Keep in step with music-core's ListenPayload. Source these fields from NNTune metadata.
export type Track = {
  artist_name: string;
  track_name: string;
  release_name?: string | undefined;
  additional_info: {
    recording_mbid: string;
    release_mbid?: string | undefined;
    artist_mbids: readonly string[];
  };
};
type ListenPayload = { track_metadata: Track; listened_at?: number | undefined };
type Play = Readonly<{ play_uuid: string; startedAt: number }>;
type ListenType = "playing_now" | "single" | "import";
type Outcome = "accepted" | "invalid" | "retry";
type Metric = "music_scrobble_dropped" | "music_scrobble_duplicate_risk";
type Hooks = {
  wake: (at: number) => Promise<void>;
  count: (metric: Metric, value: number) => void;
  send?: (request: Request) => Promise<Response>;
};

export class Secret<T> {
  readonly #value: T;
  constructor(value: T) { this.#value = value; }
  expose(): T { return this.#value; }
  toString(): string { return "[REDACTED]"; }
}

export function newPlay(startedAt = Math.floor(Date.now() / 1_000)): Play {
  return { play_uuid: crypto.randomUUID(), startedAt };
}

function isMbid(value: unknown): value is string {
  return typeof value === "string" && value.length === 36 && MBID.test(value);
}

function songText(value: unknown): value is string {
  return typeof value === "string" && value.length <= LISTEN_BYTES && !value.includes("\0")
    && value.trim().length > 0;
}

function encode(track: Track, listened_at?: number): string | undefined {
  if (!track) return;
  const { artist_name, track_name, release_name, additional_info } = track;
  if (!additional_info || !songText(artist_name) || !songText(track_name)
    || (release_name !== undefined && !songText(release_name))) return;
  const { recording_mbid, release_mbid, artist_mbids } = additional_info;
  if (!isMbid(recording_mbid) || (release_mbid !== undefined && !isMbid(release_mbid))
    || !Array.isArray(artist_mbids) || artist_mbids.length * 39 > LISTEN_BYTES) return;
  const artists = Array.from(artist_mbids);
  if (!artists.every(isMbid)) return;
  const track_metadata = {
    artist_name, track_name, release_name,
    additional_info: { recording_mbid, release_mbid, artist_mbids: artists },
  };
  const payload: ListenPayload = { listened_at, track_metadata };
  const json = JSON.stringify(payload);
  return new TextEncoder().encode(json).length <= LISTEN_BYTES ? json : undefined;
}

export function hasListenBrainzToken(env: { LISTENBRAINZ_TOKEN?: string }): boolean {
  return !!env.LISTENBRAINZ_TOKEN && !/[^!-~]/.test(env.LISTENBRAINZ_TOKEN);
}

/** Keep one instance per GuildMusic and combine its wake deadline with other alarm work. */
export class Scrobbler {
  readonly #sql: SqlStorage;
  readonly #credential?: Secret<string>;
  readonly #hooks: Hooks;
  #sending = false;
  constructor(
    storage: Pick<DurableObjectStorage, "sql">,
    env: { LISTENBRAINZ_TOKEN?: string },
    hooks: Hooks,
  ) {
    const token = env.LISTENBRAINZ_TOKEN;
    if (token && hasListenBrainzToken(env)) this.#credential = new Secret(token);
    this.#sql = storage.sql;
    this.#hooks = hooks;
    this.#sql.exec(`CREATE TABLE IF NOT EXISTS scrobble_outbox (
      play_uuid TEXT PRIMARY KEY NOT NULL, queued_at INTEGER NOT NULL, payload TEXT NOT NULL
    )`);
    this.#sql.exec("CREATE TABLE IF NOT EXISTS scrobble_retry (id INTEGER PRIMARY KEY, due INTEGER NOT NULL, batch INTEGER NOT NULL)");
    this.#sql.exec("INSERT OR IGNORE INTO scrobble_retry VALUES (1, 0, ?)", BATCH_SIZE);
  }

  /** playedMs is cumulative audio actually sent for this play, excluding pauses and seeks. */
  async record(play: Play, track: Track, durationMs: number, playedMs: number): Promise<boolean> {
    const now = Date.now();
    if (!this.#credential || !Number.isFinite(durationMs) || durationMs <= 0
      || !Number.isFinite(playedMs) || playedMs < Math.min(durationMs / 2, 240_000)
      || !isMbid(play.play_uuid) || !PLAY_UUID.test(play.play_uuid)
      || !Number.isSafeInteger(play.startedAt) || play.startedAt < 1_033_410_600
      || play.startedAt > Math.floor(now / 1_000)) return false;
    const payload = encode(track, play.startedAt);
    if (!payload) return false;
    this.#sql.exec("INSERT OR IGNORE INTO scrobble_outbox VALUES (?, ?, ?)", play.play_uuid, now, payload);
    this.#prune(now);
    const overflow = this.#sql.exec(`DELETE FROM scrobble_outbox WHERE rowid <= (
      SELECT rowid FROM scrobble_outbox ORDER BY rowid DESC LIMIT 1 OFFSET 5000
    ) RETURNING 1`).toArray().length;
    if (overflow) this.#hooks.count("music_scrobble_dropped", overflow);
    await this.#schedule(now);
    return true;
  }

  async playingNow(track: Track): Promise<void> {
    if (!this.#credential || this.#sending || this.#state().due > Date.now()) return;
    const payload = encode(track);
    if (!payload) return;
    this.#sending = true;
    try {
      await this.#submit(this.#credential, "playing_now", [payload]);
      await this.#schedule(Date.now());
    } finally {
      this.#sending = false;
    }
  }

  async alarm(): Promise<void> {
    const now = Date.now();
    this.#prune(now);
    const { due, batch } = this.#state();
    if (!this.#credential || this.#sending || due > now)
      return this.#schedule(now, this.#sending ? now + REQUEST_MS : now);
    const rows = this.#sql.exec<{ play_uuid: string; payload: string }>(
      "SELECT play_uuid, payload FROM scrobble_outbox ORDER BY rowid LIMIT ?", batch,
    ).toArray();
    if (!rows.length) return;
    this.#sending = true;
    try {
      const outcome = await this.#submit(
        this.#credential, rows.length === 1 ? "single" : "import", rows.map((row) => row.payload),
      );
      if (outcome !== "retry") {
        // Shrink a rejected batch until the bad row is isolated. Grow after successful sends.
        const nextBatch = outcome === "invalid" ? Math.max(1, Math.floor(rows.length / 2)) : Math.min(BATCH_SIZE, batch * 2);
        if (nextBatch !== batch) this.#sql.exec("UPDATE scrobble_retry SET batch = ? WHERE id = 1", nextBatch);
        if (outcome === "accepted" || rows.length === 1) {
          const removed = this.#sql.exec("DELETE FROM scrobble_outbox WHERE play_uuid IN (SELECT value FROM json_each(?)) RETURNING 1",
            JSON.stringify(rows.map((row) => row.play_uuid))).toArray().length;
          if (outcome === "invalid" && removed) this.#hooks.count("music_scrobble_dropped", removed);
        }
      }
      await this.#schedule(Date.now());
    } finally {
      this.#sending = false;
    }
  }

  #state(): { due: number; batch: number } {
    return this.#sql.exec<{ due: number; batch: number }>("SELECT due, batch FROM scrobble_retry WHERE id = 1").one();
  }

  #prune(now: number): void {
    const expired = this.#sql.exec(
      "DELETE FROM scrobble_outbox WHERE queued_at <= ? RETURNING 1", now - RETENTION_MS,
    ).toArray().length;
    if (expired) this.#hooks.count("music_scrobble_dropped", expired);
  }

  async #schedule(now: number, earliest = now): Promise<void> {
    const oldest = this.#sql.exec<{ queued_at: number }>(
      "SELECT queued_at FROM scrobble_outbox ORDER BY queued_at LIMIT 1",
    ).toArray()[0];
    if (!oldest) return;
    const due = this.#credential ? Math.max(earliest, this.#state().due) : Infinity;
    await this.#hooks.wake(Math.min(due, oldest.queued_at + RETENTION_MS));
  }

  async #submit(credential: Secret<string>, kind: ListenType, payload: string[]): Promise<Outcome> {
    let response: Response;
    try {
      const send = this.#hooks.send ?? fetch;
      response = await send(new Request(ENDPOINT, {
        method: "POST",
        headers: { authorization: `Token ${credential.expose()}`, "content-type": "application/json" },
        body: `{"listen_type":"${kind}","payload":[${payload.join(",")}]}`,
        redirect: "manual",
        signal: AbortSignal.timeout(REQUEST_MS),
      }));
    } catch {
      if (kind !== "playing_now") this.#hooks.count("music_scrobble_duplicate_risk", payload.length);
      return this.#retry("transport", RETRY_MS);
    }
    void response.body?.cancel().catch(() => {});
    if (response.ok) return "accepted";
    if (response.status === 429) {
      const reset = response.headers.get("X-RateLimit-Reset-In");
      const seconds = reset && /^\d+$/.test(reset) ? Number(reset) : NaN;
      const delay = Number.isSafeInteger(seconds) ? Math.min(RETENTION_MS, Math.max(1_000, seconds * 1_000)) : RETRY_MS;
      return this.#retry("rate_limit", delay);
    }
    if (response.status === 400 || response.status === 413) {
      console.warn("music_scrobble_rejected", response.status);
      return "invalid";
    }
    return response.status >= 500 ? this.#retry("upstream", RETRY_MS) : this.#retry("rejected", REJECTED_RETRY_MS);
  }

  #retry(reason: "transport" | "rate_limit" | "upstream" | "rejected", delay: number): "retry" {
    this.#sql.exec("UPDATE scrobble_retry SET due = ? WHERE id = 1", Date.now() + delay);
    console.warn("music_scrobble_retry", reason);
    return "retry";
  }
}
