export const RELEASE_TOKEN = /^[0-9a-f]{7,40}$/;

const WORKER_VERSION_TOKEN = /^[0-9A-Za-z-]{8,64}$/;

const MAX_PROBE_BODY_BYTES = 64 * 1024;

export const UNKNOWN_RELEASE = "unknown";

export function parseRelease(body: string): string | null {
  if (new TextEncoder().encode(body).byteLength > MAX_PROBE_BODY_BYTES) return null;
  try {
    const report: unknown = JSON.parse(body);
    const revision = (report as { build_revision?: unknown } | null)?.build_revision;
    if (typeof revision === "string" && RELEASE_TOKEN.test(revision)) return revision;
  } catch {
  }
  return null;
}

export function releaseTag(release: string | null): string {
  return release ?? UNKNOWN_RELEASE;
}

export function normalizeRelease(value: unknown): string {
  return typeof value === "string" && RELEASE_TOKEN.test(value) ? value : UNKNOWN_RELEASE;
}

export function workerVersionTag(id: unknown): string {
  return typeof id === "string" && WORKER_VERSION_TOKEN.test(id) ? id : UNKNOWN_RELEASE;
}
