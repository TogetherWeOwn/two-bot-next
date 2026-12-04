import { WorkerEntrypoint } from "cloudflare:workers";
import { SNOWFLAKE, validInteractionToken } from "./discord-ids.ts";

const FOLLOW_UP_RETRY_MS = [250, 750, 2_000];

/** The only outbound URL containing an interaction token is in the private, untraced Worker. */
export async function deliverFollowup(application: string, token: string, content: string, delays = FOLLOW_UP_RETRY_MS): Promise<boolean> {
  return deliver(application, token, content, delays);
}

async function deliver(application: string, token: string, content: string, delays: number[], edit = false): Promise<boolean> {
  if (typeof application !== "string" || !SNOWFLAKE.test(application) || !validInteractionToken(token)
    || typeof content !== "string" || content.length === 0 || content.length > 2_000) return false;
  try {
    for (const delay of [0, ...delays]) {
      if (delay) await new Promise((resolve) => setTimeout(resolve, delay));
      const path = edit ? "/messages/@original" : "";
      const data = edit ? { embeds: [{ description: content }] } : { content, flags: 64 };
      const response = await fetch(`https://discord.com/api/v10/webhooks/${application}/${token}${path}`, {
        method: edit ? "PATCH" : "POST", redirect: "manual", signal: AbortSignal.timeout(edit ? 3_000 : 10_000),
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ ...data, allowed_mentions: { parse: [] } }),
      });
      await response.body?.cancel();
      // Discord can briefly return 404 before it receives the interaction ACK.
      if (response.status !== 404) return response.ok;
    }
  } catch { /* never propagate a transport error containing the URL across RPC */ }
  return false;
}

/** Reachable only through the named service binding. */
export class DiscordFollowups extends WorkerEntrypoint {
  deliver(application: string, token: string, content: string): Promise<boolean> {
    return deliverFollowup(application, token, content);
  }

  editLyrics(application: string, token: string, description: string, initial: boolean): Promise<boolean> {
    return deliver(application, token, description, initial ? [250, 750] : [], true);
  }
}

export default {
  fetch: () => new Response(null, { status: 404 }),
} satisfies ExportedHandler;
