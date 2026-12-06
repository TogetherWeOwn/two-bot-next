import { isRequestId, newRequestId, REQUEST_ID_HEADER } from "./request-id.ts";
import { withSecurityHeaders } from "./security-headers.ts";

export function requestErrorText(message: string, requestId: string): string {
  return `${message.trimEnd()}\nRef: ${requestId}\n`;
}

/** Use the Ray ID as the fallback for edge requests. Ray-derived IDs sort by Ray ID. */
export async function withRequestId(
  request: Request,
  handle: (request: Request, requestId: string) => Response | Promise<Response>,
  ctx?: Pick<ExecutionContext, "tracing">,
): Promise<Response> {
  const inbound = request.headers.get(REQUEST_ID_HEADER);
  const ray = /^([a-f0-9]{16})(?:-[A-Z]{3})?$/.exec(request.headers.get("cf-ray") ?? "")?.[1];
  const id = inbound !== null && isRequestId(inbound)
    ? inbound
    : ray ? `RAY0000000${ray.toUpperCase()}` : newRequestId();
  try {
    ctx?.tracing?.getActiveSpan()?.setAttribute("request_id", id);
  } catch {
    // Trace annotation must never prevent an HTTP response.
  }
  let response: Response;
  try {
    // Keep the original body and signal. Copying a Request can pull its
    // stream before the handler authenticates the request.
    response = await handle(request, id);
  } catch (error) {
    // Error objects can contain upstream credentials, URLs or member input.
    const errorClass = error instanceof TypeError ? "type_error" : "unexpected_exception";
    console.error(JSON.stringify({ event: "worker_request_failed", request_id: id, error_class: errorClass }));
    response = new Response(request.method === "HEAD" ? null : requestErrorText("internal server error", id), {
      status: 500,
      headers: withSecurityHeaders({ "cache-control": "no-store", "content-type": "text/plain; charset=utf-8" }),
    });
  }
  const text = await visibleRefBody(request, response);
  if (text !== null) {
    // Human-facing plain-text errors show the same ID as the header and logs.
    const headers = new Headers(response.headers);
    headers.delete("content-length");
    headers.set(REQUEST_ID_HEADER, id);
    return new Response(requestErrorText(text, id), { status: response.status, statusText: response.statusText, headers });
  }
  const result = new Response(response.body, response);
  result.headers.set(REQUEST_ID_HEADER, id);
  return result;
}

const MAX_REF_BODY_BYTES = 1024;

/**
 * The body of a small plain-text GET error that does not show a reference yet,
 * else null. Reads at most MAX_REF_BODY_BYTES from a clone, so a large or
 * streaming body is passed through untouched.
 */
async function visibleRefBody(request: Request, response: Response): Promise<string | null> {
  if (request.method !== "GET" || response.status < 400 || response.body === null || response.bodyUsed) return null;
  const type = response.headers.get("content-type") ?? "text/plain";
  if (!/^text\/plain(?:;|$)/i.test(type) || response.headers.has("content-encoding")) return null;
  const reader = response.clone().body?.getReader();
  if (!reader) return null;
  const chunks: Uint8Array[] = [];
  let total = 0;
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      total += value.byteLength;
      if (total > MAX_REF_BODY_BYTES) return null;
      chunks.push(value);
    }
  } catch {
    return null;
  } finally {
    // A tee branch's cancel settles only once the other branch is read or cancelled, so never await it.
    void reader.cancel().catch(() => undefined);
  }
  const bytes = new Uint8Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    bytes.set(chunk, offset);
    offset += chunk.byteLength;
  }
  const text = new TextDecoder().decode(bytes);
  return /(^|\n)Ref: /.test(text) ? null : text;
}
