// SSE passthrough for the engine's live-event broadcast. Keeping the body
// unbuffered means UI tabs get engine ticks in real time — if we awaited the
// full response like the regular proxy helper does, events would never flush.
import { API_BASE } from "@/lib/api";

export const dynamic = "force-dynamic";
// `node` runtime can stream via ReadableStream piping; the `edge` runtime
// truncates SSE after the first event in our tests.
export const runtime = "nodejs";

export async function GET() {
  const upstream = await fetch(`${API_BASE}/events/stream`, {
    headers: { accept: "text/event-stream" },
    cache: "no-store",
  });

  if (!upstream.ok || !upstream.body) {
    return new Response(
      JSON.stringify({
        error: `upstream ${upstream.status}`,
      }),
      {
        status: upstream.status || 502,
        headers: { "content-type": "application/json" },
      },
    );
  }

  return new Response(upstream.body, {
    status: 200,
    headers: {
      "content-type": "text/event-stream",
      "cache-control": "no-cache, no-transform",
      connection: "keep-alive",
    },
  });
}
