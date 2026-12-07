/** Components V2 flags: ephemeral (64) plus IS_COMPONENTS_V2 (1 << 15). */
export const ERROR_FLAGS = 64 | 32_768;

/** A red, private error card: a bold title, the hint and the request reference. */
export function errorCard(title: string, text: string, requestId: string) {
  return [{
    type: 17, accent_color: 0xed4245,
    components: [{ type: 10, content: `**${title}**\n${text}\n-# Ref: ${requestId}` }],
  }];
}
export type ErrorComponents = ReturnType<typeof errorCard>;
