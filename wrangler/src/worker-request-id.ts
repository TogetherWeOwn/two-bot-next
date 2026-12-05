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
  const result = new Response(response.body, response);
  result.headers.set(REQUEST_ID_HEADER, id);
  return result;
}
