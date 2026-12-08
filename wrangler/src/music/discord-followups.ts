import { WorkerEntrypoint } from "cloudflare:workers";
import { SNOWFLAKE, validInteractionToken } from "./discord-ids.ts";
import type { QueueComponents } from "./history.ts";

const FOLLOW_UP_RETRY_MS = [250, 750, 2_000];
const INITIAL_LYRICS_RETRY_MS = [250, 750];

// Contract: an older music worker (or a rollback of it) still sends a card refusal as empty `content` plus a
// Components V2 card, and this relay deploys first. Remove the empty-content branch once no such worker is live.
const LEGACY_REFUSAL_FLAGS = 64 | 32_768;
type Components = QueueComponents | readonly object[];
export type FollowupOutcome = "success" | "discord_refusal" | "rpc_failure";

/** The only outbound URL containing an interaction token is in the private, untraced Worker. */
export async function deliverFollowup(
  application: string, token: string, content: string, delays = FOLLOW_UP_RETRY_MS, edit = false, components?: Components,
): Promise<FollowupOutcome> {
  if (typeof application !== "string" || !SNOWFLAKE.test(application) || !validInteractionToken(token)
    || typeof content !== "string" || content.length > 2_000 || (content.length === 0 && !components)) return "rpc_failure";
  try {
    for (const delay of [0, ...delays]) {
      if (delay) await new Promise((resolve) => setTimeout(resolve, delay));
      const path = edit ? "/messages/@original" : "";
      const data = edit ? { embeds: [{ description: content }] }
        : content ? { content, flags: 64 } : { flags: LEGACY_REFUSAL_FLAGS };
      const response = await fetch(`https://discord.com/api/v10/webhooks/${application}/${token}${path}`, {
        method: edit ? "PATCH" : "POST", redirect: "manual", signal: AbortSignal.timeout(edit ? 3_000 : 10_000),
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ ...data, components, allowed_mentions: { parse: [] } }),
      });
      await response.body?.cancel();
      // Discord can briefly return 404 before it receives the interaction ACK.
      if (response.status !== 404) return response.ok ? "success" : "discord_refusal";
    }
    return "discord_refusal";
  } catch {
    // Transport errors can contain the webhook URL. Keep them inside the relay.
    return "rpc_failure";
  }
}

/** Reachable only through the named service binding. */
export class DiscordFollowups extends WorkerEntrypoint {
  // The relay is deployed first. Older callers still expect booleans.
  async deliver(application: string, token: string, content: string, components?: Components): Promise<boolean> {
    return await this.deliverOutcome(application, token, content, components) === "success";
  }

  deliverOutcome(application: string, token: string, content: string, components?: Components): Promise<FollowupOutcome> {
    return deliverFollowup(application, token, content, undefined, false, components);
  }

  async editLyrics(application: string, token: string, description: string, initial: boolean): Promise<boolean> {
    return await deliverFollowup(application, token, description, initial ? INITIAL_LYRICS_RETRY_MS : [], true) === "success";
  }

  editLyricsOutcome(application: string, token: string, description: string): Promise<FollowupOutcome> {
    return deliverFollowup(application, token, description, INITIAL_LYRICS_RETRY_MS, true);
  }
}

export default {
  fetch: () => new Response(null, { status: 404 }),
} satisfies ExportedHandler;
