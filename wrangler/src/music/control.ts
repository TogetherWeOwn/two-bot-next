// Wire format matches music-core::control::Envelope (direction ToMusic).
const utf8 = new TextEncoder();

function hex(value: string | null, length: number): Uint8Array | undefined {
  if (value?.length !== length * 2 || !/^[0-9a-f]+$/.test(value)) return;
  return Uint8Array.from(value.match(/../g) ?? [], (byte) => parseInt(byte, 16));
}

export async function verifiedNonce(request: Request, secret: string, now: number) {
  const nonce = request.headers.get("x-music-nonce");
  const nonceBytes = hex(nonce, 16);
  const mac = hex(request.headers.get("x-music-signature"), 32);
  const keyBytes = hex(secret, 32);
  const rawTime = request.headers.get("x-music-timestamp") ?? "";
  const time = Number(rawTime);
  if (!nonceBytes || !mac || !keyBytes || !/^\d{1,12}$/.test(rawTime) || Math.abs(time - now) > 60) return;
  const url = new URL(request.url);
  const fields = [utf8.encode(request.method), utf8.encode(url.pathname + url.search)];
  const prefix = utf8.encode("two-music-control-v1\x01");
  const data = new Uint8Array(prefix.length + 72 + fields[0]!.length + fields[1]!.length);
  data.set(prefix);
  const lengths = new DataView(data.buffer);
  let offset = prefix.length;
  for (const field of fields) {
    lengths.setBigUint64(offset, BigInt(field.length));
    data.set(field, offset + 8);
    offset += 8 + field.length;
  }
  data.set(new Uint8Array(await crypto.subtle.digest("SHA-256", new Uint8Array())), offset);
  lengths.setBigUint64(offset + 32, BigInt(time));
  data.set(nonceBytes, offset + 40);
  const key = await crypto.subtle.importKey("raw", keyBytes, { name: "HMAC", hash: "SHA-256" }, false, ["verify"]);
  if (nonce && await crypto.subtle.verify("HMAC", key, mac, data)) return { nonce, time };
}
