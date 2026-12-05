export const SNOWFLAKE = /^[1-9]\d{16,19}$/;

export function validInteractionToken(value: unknown): value is string {
  // The token is one opaque URL path component. Dot segments would be normalized.
  return typeof value === "string" && /^[A-Za-z0-9._-]{1,512}$/.test(value) && value !== "." && value !== "..";
}
