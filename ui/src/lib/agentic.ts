// Client for the rust-agentic web backend (`agentic-web`, default :9500).
// If `NEXT_PUBLIC_AGENTIC_URL` is set at build time, the browser calls that
// absolute URL directly (agentic-web has permissive CORS). Otherwise it
// falls back to the `/agentic/*` Next.js rewrite in next.config.mjs.
//
// Event shape mirrors `agentic_core::agent_loop::AgentEvent` — an externally-
// tagged serde enum. Every variant arrives as either `"VariantName"` or
// `{"VariantName": payload}` on the SSE stream.

export type AgentEvent =
  | { kind: "AssistantText"; text: string }
  | {
      kind: "ToolCallStart";
      id: string;
      name: string;
      arguments: string;
    }
  | {
      kind: "ToolProgress";
      id: string;
      name: string;
      event: unknown;
    }
  | {
      kind: "ToolResult";
      id: string;
      name: string;
      content: string;
      is_error: boolean;
    }
  | {
      kind: "LlmCallStart";
      turn: number;
      message_count: number;
      approx_chars: number;
      tool_count: number;
    }
  | { kind: "CostUpdate"; snapshot: unknown }
  | { kind: "TurnComplete" }
  | { kind: "Error"; error: string };

/** Normalize the externally-tagged wire shape into a discriminated union. */
function normalize(raw: unknown): AgentEvent | null {
  if (typeof raw === "string") {
    return { kind: raw } as AgentEvent;
  }
  if (raw && typeof raw === "object") {
    const obj = raw as Record<string, unknown>;
    const keys = Object.keys(obj);
    if (keys.length !== 1) return null;
    const [kind] = keys;
    const payload = obj[kind];

    switch (kind) {
      case "AssistantText":
        return { kind, text: payload as string };
      case "ToolCallStart":
      case "ToolProgress":
      case "ToolResult":
      case "LlmCallStart":
        return { kind, ...(payload as object) } as AgentEvent;
      case "CostUpdate":
        return { kind, snapshot: payload };
      case "Error":
        return { kind, error: payload as string };
      case "TurnComplete":
        return { kind };
      default:
        return null;
    }
  }
  return null;
}

const BASE = process.env.NEXT_PUBLIC_AGENTIC_URL || "/agentic";

export async function createSession(): Promise<string> {
  const r = await fetch(`${BASE}/sessions`, { method: "POST" });
  if (!r.ok) throw new Error(`create session failed: ${r.status}`);
  const { session_id } = (await r.json()) as { session_id: string };
  return session_id;
}

export async function killSession(id: string): Promise<void> {
  await fetch(`${BASE}/sessions/${id}/kill`, { method: "POST" });
}

/**
 * Send a message and stream events. Returns a function that cancels the
 * in-flight request (does NOT kill the server-side session — call `killSession`
 * for that).
 */
export function sendMessage(
  sessionId: string,
  message: string,
  onEvent: (event: AgentEvent) => void,
  onDone: () => void,
  onError?: (err: Error) => void,
): () => void {
  const ctrl = new AbortController();

  (async () => {
    try {
      const res = await fetch(`${BASE}/sessions/${sessionId}/send`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ message }),
        signal: ctrl.signal,
      });
      if (!res.ok || !res.body) {
        onError?.(new Error(`send failed: ${res.status}`));
        onDone();
        return;
      }
      const reader = res.body.getReader();
      const decoder = new TextDecoder();
      let buffer = "";
      let sawDone = false;

      while (true) {
        const { done, value } = await reader.read();
        if (done) break;
        buffer += decoder.decode(value, { stream: true });

        // SSE frames are separated by blank lines. Inside a frame, lines are
        // `event: <name>` / `data: <payload>`. We accept framing at the
        // line level since each of our events is one line of data.
        const lines = buffer.split("\n");
        buffer = lines.pop() ?? "";

        for (const line of lines) {
          if (line.startsWith("event:")) {
            if (line.slice(6).trim() === "done") sawDone = true;
          } else if (line.startsWith("data:")) {
            const data = line.slice(5).trim();
            if (!data) continue;
            try {
              const ev = normalize(JSON.parse(data));
              if (ev) onEvent(ev);
            } catch {
              /* skip malformed */
            }
          }
        }
      }
      if (sawDone || buffer.length === 0) onDone();
    } catch (e) {
      if ((e as Error).name === "AbortError") {
        onDone();
        return;
      }
      onError?.(e as Error);
      onDone();
    }
  })();

  return () => ctrl.abort();
}
