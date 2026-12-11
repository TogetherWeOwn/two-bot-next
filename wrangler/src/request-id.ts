export const REQUEST_ID_HEADER = "x-request-id";
export const REQUEST_ID_LEN = 26;
const CROCKFORD = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";

export function isRequestId(value: string): boolean {
  if (value.length !== REQUEST_ID_LEN) return false;
  for (const char of value) {
    if (!CROCKFORD.includes(char)) return false;
  }
  return true;
}

export function newRequestId(
  nowMs: number = Date.now(),
  rand: Uint8Array = crypto.getRandomValues(new Uint8Array(16)),
): string {
  let time = Math.max(0, Math.floor(nowMs));
  let head = "";
  for (let i = 0; i < 10; i++) {
    head = CROCKFORD[time % 32] + head;
    time = Math.floor(time / 32);
  }
  let tail = "";
  for (const byte of rand) tail += CROCKFORD[byte % 32];
  return head + tail;
}

export function ensureRequestId(inbound: string | null): string {
  return inbound !== null && isRequestId(inbound) ? inbound : newRequestId();
}
