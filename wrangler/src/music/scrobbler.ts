const ENDPOINT = "https://api.listenbrainz.org/1/submit-listens";
const RETENTION_MS = 7 * 24 * 60 * 60 * 1_000;
const REQUEST_MS = 10_000;
const RETRY_MS = 60_000;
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
type DropMetric = "music_scrobble_dropped" | "music_scrobble_duplicate_risk";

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
  const payload: ListenPayload = {
    listened_at,
    track_metadata: {
      artist_name, track_name, release_name,
      additional_info: { recording_mbid, release_mbid, artist_mbids: artists },
    },
  };
  const json = JSON.stringify(payload);
  return new TextEncoder().encode(json).length <= LISTEN_BYTES ? json : undefined;
}

/** Storage and wake callback belong to the same GuildMusic instance. */
export class Scrobbler {
  readonly #sql: SqlStorage;
  readonly #credential?: Secret<string>;
  readonly #wake: (at: number) => Promise<void>;
  readonly #count: (metric: DropMetric, value: number) => void;
  readonly #send: (request: Request) => Promise<Response>;
  #sending = false;
  constructor(
    storage: Pick<DurableObjectStorage, "sql">,
    env: { LISTENBRAINZ_TOKEN?: string },
    wake: (at: number) => Promise<void>,
    count: (metric: DropMetric, value: number) => void,
    send: (request: Request) => Promise<Response> = (request) => fetch(request),
  ) {
    if (env.LISTENBRAINZ_TOKEN) this.#credential = new Secret(env.LISTENBRAINZ_TOKEN);
    this.#sql = storage.sql;
    this.#wake = wake;
    this.#count = count;
    this.#send = send;
    this.#sql.exec(`CREATE TABLE IF NOT EXISTS scrobble_outbox (
      play_uuid TEXT PRIMARY KEY NOT NULL, queued_at INTEGER NOT NULL, payload TEXT NOT NULL
    )`);
    this.#sql.exec("CREATE TABLE IF NOT EXISTS scrobble_retry (id INTEGER PRIMARY KEY, due INTEGER NOT NULL)");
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
    if (overflow) this.#count("music_scrobble_dropped", overflow);
    await this.#schedule(now);
    return true;
  }

  async playingNow(track: Track): Promise<void> {
    if (!this.#credential || this.#sending || this.#retryAt() > Date.now()) return;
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
    if (!this.#credential || this.#sending || this.#retryAt() > now) {
      await this.#schedule(now, this.#sending ? now + REQUEST_MS : now);
      return;
    }
    const rows = this.#sql.exec<{ play_uuid: string; payload: string }>(
      "SELECT play_uuid, payload FROM scrobble_outbox ORDER BY rowid LIMIT ?", BATCH_SIZE,
    ).toArray();
    if (!rows.length) return;
    this.#sending = true;
    try {
      const accepted = await this.#submit(
        this.#credential, rows.length === 1 ? "single" : "import", rows.map((row) => row.payload),
      );
      if (accepted) {
        this.#sql.exec("DELETE FROM scrobble_outbox WHERE play_uuid IN (SELECT value FROM json_each(?))",
          JSON.stringify(rows.map((row) => row.play_uuid)));
      }
      await this.#schedule(Date.now());
    } finally {
      this.#sending = false;
    }
  }

  #retryAt(): number {
    return this.#sql.exec<{ due: number }>("SELECT due FROM scrobble_retry WHERE id = 1").toArray()[0]?.due ?? 0;
  }

  #prune(now: number): void {
    const expired = this.#sql.exec(
      "DELETE FROM scrobble_outbox WHERE queued_at <= ? RETURNING 1", now - RETENTION_MS,
    ).toArray().length;
    if (expired) this.#count("music_scrobble_dropped", expired);
  }

  async #schedule(now: number, earliest = now): Promise<void> {
    const oldest = this.#sql.exec<{ queued_at: number }>(
      "SELECT queued_at FROM scrobble_outbox ORDER BY queued_at LIMIT 1",
    ).toArray()[0];
    if (!oldest) return;
    const due = this.#credential ? Math.max(earliest, this.#retryAt()) : Infinity;
    await this.#wake(Math.min(due, oldest.queued_at + RETENTION_MS));
  }

  async #submit(credential: Secret<string>, kind: ListenType, payload: string[]): Promise<boolean> {
    let response: Response;
    try {
      response = await this.#send(new Request(ENDPOINT, {
        method: "POST",
        headers: { authorization: `Token ${credential.expose()}`, "content-type": "application/json" },
        body: `{"listen_type":"${kind}","payload":[${payload.join(",")}]}`,
        redirect: "manual",
        signal: AbortSignal.timeout(REQUEST_MS),
      }));
    } catch {
      if (kind !== "playing_now") this.#count("music_scrobble_duplicate_risk", payload.length);
      return this.#retry("transport", RETRY_MS);
    }
    void response.body?.cancel().catch(() => {});
    if (response.ok) return true;
    if (response.status === 429) {
      const reset = response.headers.get("X-RateLimit-Reset-In");
      const seconds = reset && /^\d+$/.test(reset) ? Number(reset) : NaN;
      const delay = Number.isSafeInteger(seconds) && seconds <= 8_640_000_000_000
        ? Math.max(1_000, seconds * 1_000) : RETRY_MS;
      return this.#retry("rate_limit", delay);
    }
    return this.#retry(response.status >= 500 ? "upstream" : "rejected", RETRY_MS);
  }

  #retry(reason: "transport" | "rate_limit" | "upstream" | "rejected", delay: number): false {
    this.#sql.exec("INSERT OR REPLACE INTO scrobble_retry VALUES (1, ?)", Date.now() + delay);
    console.warn("music_scrobble_retry", reason);
    return false;
  }
}
