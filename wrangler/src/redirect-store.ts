/**
 * Unbound, the Worker serves from `REDIRECT_MAPPINGS_JSON` (a JSON
 * snapshot of the same rows, e.g. exported via `npm run campaigns`); clicks
 * are then logged and dropped, never faked into a store.
 */

import {
  clickIdempotencyKey,
  isValidSlug,
  isValidInviteCode,
  type Campaign,
  type RedirectClick,
} from "./redirect.ts";

export interface HyperdriveLike {
  connectionString: string;
}

export interface DbClient {
  query(
    text: string,
    params: unknown[],
  ): Promise<{ rows: Record<string, unknown>[] }>;
  end(): Promise<void>;
}

export type ConnectFn = (connectionString: string) => Promise<DbClient>;

export const DB_TIMEOUT_MS = 3_000;
const END_TIMEOUT_MS = 1_000;

export class DbTimeoutError extends Error {
  constructor() {
    super("redirect store timed out");
    this.name = "DbTimeoutError";
  }
}

async function endClient(client: DbClient): Promise<void> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    await Promise.race([
      Promise.resolve().then(() => client.end()),
      new Promise<void>((resolve) => { timer = setTimeout(resolve, END_TIMEOUT_MS); }),
    ]);
  } catch {
  } finally {
    clearTimeout(timer);
  }
}

interface CampaignRow {
  slug: string;
  invite_code: string;
  label: string;
  disabled_at: string | null;
  created_at: string;
}

const LOOKUP_SQL = `SELECT slug, invite_code, label, disabled_at, created_at
  FROM invite_campaigns WHERE slug = $1`;

export const DEFAULT_HIT_TTL_MS = 30_000;
export const MAX_NEGATIVE_TTL_MS = 2_000;
export const DEFAULT_MAX_ENTRIES = 1_024;
export const SNAPSHOT_ROW_CAP = DEFAULT_MAX_ENTRIES;

const INSERT_CLICK_SQL = `INSERT INTO events (event_type, member_id, guild_id, occurred_at, source, metadata, idempotency_key)
  VALUES ('invite_click', NULL, $1, $2, $3, $4, $5)
  ON CONFLICT (idempotency_key) DO NOTHING`;

function rowToCampaign(row: CampaignRow): Campaign {
  return {
    slug: row.slug,
    inviteCode: row.invite_code,
    label: row.label,
    disabledAt: row.disabled_at,
  };
}

export function parseMappingsSnapshot(json: unknown): Campaign[] {
  try {
    if (typeof json !== "string") throw new Error();
    const rows: unknown = JSON.parse(json);
    if (!Array.isArray(rows)) throw new Error();
    if (rows.length > SNAPSHOT_ROW_CAP) throw new Error();
    const seen = new Set<string>();
    return rows.map((row: unknown) => {
      if (row === null || typeof row !== "object" || Array.isArray(row)) throw new Error();
      const data = row as Record<string, unknown>;
      if (
        typeof data.slug !== "string" || !isValidSlug(data.slug) || seen.has(data.slug) ||
        typeof data.invite_code !== "string" || !isValidInviteCode(data.invite_code) ||
        (data.label !== undefined && typeof data.label !== "string") ||
        (data.disabled_at != null && typeof data.disabled_at !== "string")
      ) throw new Error();
      seen.add(data.slug);
      return {
        slug: data.slug,
        inviteCode: data.invite_code,
        ...(typeof data.label === "string" ? { label: data.label } : {}),
        ...(data.disabled_at === null || typeof data.disabled_at === "string"
          ? { disabledAt: data.disabled_at } : {}),
      };
    });
  } catch {
    // JSON parse messages can contain fragments of the supplied config/secrets.
    throw new Error("Invalid redirect mappings snapshot");
  }
}

export class CampaignLookupCache {
  private entries = new Map<string, { value: Campaign | null; expiresAt: number }>();
  private hitTtlMs: number;
  private negativeTtlMs: number;
  private maxEntries: number;
  private clock: () => number;

  constructor(
    spec: { hitTtlMs?: number; negativeTtlMs?: number; maxEntries?: number } = {},
    now: () => number = Date.now,
  ) {
    const hit = spec.hitTtlMs ?? DEFAULT_HIT_TTL_MS;
    this.hitTtlMs = Number.isFinite(hit) ? Math.max(0, hit) : DEFAULT_HIT_TTL_MS;
    const negative = spec.negativeTtlMs ?? Math.min(MAX_NEGATIVE_TTL_MS, this.hitTtlMs);
    this.negativeTtlMs = Number.isFinite(negative)
      ? Math.min(Math.max(0, negative), MAX_NEGATIVE_TTL_MS, this.hitTtlMs)
      : Math.min(MAX_NEGATIVE_TTL_MS, this.hitTtlMs);
    const max = spec.maxEntries ?? DEFAULT_MAX_ENTRIES;
    this.maxEntries = Number.isFinite(max) ? Math.max(0, Math.floor(max)) : DEFAULT_MAX_ENTRIES;
    this.clock = now;
  }

  get size(): number {
    return this.entries.size;
  }

  get(slug: string): { value: Campaign | null } | undefined {
    const entry = this.entries.get(slug);
    if (entry === undefined) return undefined;
    if (this.clock() >= entry.expiresAt) {
      this.entries.delete(slug);
      return undefined;
    }
    return { value: entry.value };
  }

  set(slug: string, value: Campaign | null): void {
    const ttl = value === null ? this.negativeTtlMs : this.hitTtlMs;
    if (this.maxEntries <= 0 || ttl <= 0) return;
    this.entries.delete(slug);
    if (this.entries.size >= this.maxEntries) {
      const oldest = this.entries.keys().next().value;
      if (oldest !== undefined) this.entries.delete(oldest);
    }
    this.entries.set(slug, { value, expiresAt: this.clock() + ttl });
  }

  clear(): void {
    this.entries.clear();
  }
}

export class RedirectStore {
  private db: HyperdriveLike | undefined;
  private connect: ConnectFn | undefined;
  private snapshotIndex: Map<string, Campaign>;
  private timeoutMs: number;
  private lookupCache: CampaignLookupCache;

  constructor(
    db: HyperdriveLike | undefined,
    connect: ConnectFn | undefined,
    snapshot: Campaign[] = [],
    timeoutMs: number = DB_TIMEOUT_MS,
    lookupCache: CampaignLookupCache = new CampaignLookupCache(),
  ) {
    this.db = db;
    this.connect = connect;
    this.snapshotIndex = new Map();
    for (const campaign of snapshot) {
      if (!this.snapshotIndex.has(campaign.slug)) {
        this.snapshotIndex.set(campaign.slug, campaign);
      }
    }
    this.timeoutMs = timeoutMs;
    this.lookupCache = lookupCache;
  }

  get live(): boolean {
    return this.db !== undefined && this.connect !== undefined;
  }

  async lookup(slug: string): Promise<Campaign | null> {
    if (!isValidSlug(slug)) return null;
    if (!this.live) {
      return this.snapshotIndex.get(slug) ?? null;
    }
    const cached = this.lookupCache.get(slug);
    if (cached !== undefined) return cached.value;
    const result = await this.withClient(async (client) => {
      const { rows } = await client.query(LOOKUP_SQL, [slug]);
      const row = rows[0] as CampaignRow | undefined;
      return row ? rowToCampaign(row) : null;
    });
    this.lookupCache.set(slug, result);
    return result;
  }

  async recordClick(click: RedirectClick): Promise<void> {
    if (!this.live) return;
    await this.withClient((client) =>
      client.query(INSERT_CLICK_SQL, [
        click.guildId,
        click.occurredAt,
        click.source,
        JSON.stringify({ campaign: click.campaign }),
        clickIdempotencyKey(click),
      ]),
    );
  }

  private async withClient<T>(run: (client: DbClient) => Promise<T>): Promise<T> {
    let timer: ReturnType<typeof setTimeout> | undefined;
    const deadline = new Promise<never>((_, reject) => {
      timer = setTimeout(() => reject(new DbTimeoutError()), this.timeoutMs);
    });
    const connecting = Promise.resolve().then(() =>
      (this.connect as ConnectFn)((this.db as HyperdriveLike).connectionString),
    );
    let client: DbClient | undefined;
    try {
      client = await Promise.race([connecting, deadline]);
      return await Promise.race([run(client), deadline]);
    } finally {
      clearTimeout(timer);
      if (client) {
        await endClient(client);
      } else {
        connecting.then(endClient, () => undefined);
      }
    }
  }
}
