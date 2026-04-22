"use client";

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import clsx from "clsx";
import {
  createSession,
  killSession,
  sendMessage,
  type AgentEvent,
} from "@/lib/agentic";

// Render-friendly view of the conversation, derived from the SSE event stream.
type TurnItem =
  | { kind: "user"; text: string; id: string }
  | { kind: "assistant"; text: string; id: string }
  | { kind: "tool"; name: string; args: string; result?: string; isError?: boolean; id: string }
  | { kind: "error"; text: string; id: string };

interface AgenticChatProps {
  /** Optional runtime context injected into every prompt as a preamble. */
  context?: { venue?: string; instrument?: string };
  /** Called when the user closes the panel. */
  onClose?: () => void;
}

export function AgenticChat({ context, onClose }: AgenticChatProps) {
  const [sessionId, setSessionId] = useState<string | null>(null);
  const [items, setItems] = useState<TurnItem[]>([]);
  const [input, setInput] = useState("");
  const [status, setStatus] = useState<"idle" | "sending" | "error">("idle");
  const [err, setErr] = useState<string | null>(null);
  const cancelRef = useRef<(() => void) | null>(null);
  const assistantIdRef = useRef<string | null>(null);
  const toolIdsRef = useRef<Map<string, string>>(new Map()); // tool_call_id -> item id
  const scrollRef = useRef<HTMLDivElement | null>(null);

  // Auto-create a session on first mount.
  useEffect(() => {
    let cancelled = false;
    (async () => {
      try {
        const id = await createSession();
        if (!cancelled) setSessionId(id);
      } catch (e) {
        if (!cancelled) setErr((e as Error).message);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, []);

  // Scroll to bottom on new content.
  useEffect(() => {
    scrollRef.current?.scrollTo({ top: scrollRef.current.scrollHeight });
  }, [items]);

  const contextPreamble = useMemo(() => {
    if (!context) return "";
    const parts: string[] = [];
    if (context.venue) parts.push(`venue=${context.venue}`);
    if (context.instrument) parts.push(`instrument=${context.instrument}`);
    return parts.length
      ? `[context: currently viewing ${parts.join(", ")}]\n`
      : "";
  }, [context]);

  const handleEvent = useCallback((ev: AgentEvent) => {
    setItems((prev) => {
      switch (ev.kind) {
        case "AssistantText": {
          if (!ev.text) return prev;
          const id = assistantIdRef.current;
          if (id) {
            return prev.map((it) =>
              it.kind === "assistant" && it.id === id
                ? { ...it, text: it.text + ev.text }
                : it,
            );
          }
          const newId = `a-${prev.length}-${Date.now()}`;
          assistantIdRef.current = newId;
          return [...prev, { kind: "assistant", id: newId, text: ev.text }];
        }
        case "ToolCallStart": {
          const itemId = `t-${ev.id}`;
          toolIdsRef.current.set(ev.id, itemId);
          // Break the assistant bubble so subsequent AssistantText starts a new one.
          assistantIdRef.current = null;
          return [
            ...prev,
            { kind: "tool", id: itemId, name: ev.name, args: ev.arguments },
          ];
        }
        case "ToolResult": {
          const itemId = toolIdsRef.current.get(ev.id);
          if (!itemId) return prev;
          return prev.map((it) =>
            it.kind === "tool" && it.id === itemId
              ? { ...it, result: ev.content, isError: ev.is_error }
              : it,
          );
        }
        case "Error": {
          const id = `e-${prev.length}-${Date.now()}`;
          return [...prev, { kind: "error", id, text: ev.error }];
        }
        case "TurnComplete":
          assistantIdRef.current = null;
          return prev;
        default:
          return prev;
      }
    });
  }, []);

  const send = useCallback(() => {
    if (!sessionId || !input.trim() || status === "sending") return;
    const message = contextPreamble + input.trim();
    const userItem: TurnItem = {
      kind: "user",
      id: `u-${Date.now()}`,
      text: input.trim(),
    };
    setItems((p) => [...p, userItem]);
    setInput("");
    setStatus("sending");
    setErr(null);
    assistantIdRef.current = null;

    cancelRef.current = sendMessage(
      sessionId,
      message,
      handleEvent,
      () => {
        cancelRef.current = null;
        setStatus("idle");
      },
      (e) => {
        setErr(e.message);
        setStatus("error");
      },
    );
  }, [sessionId, input, status, contextPreamble, handleEvent]);

  const stop = useCallback(() => {
    cancelRef.current?.();
    if (sessionId) killSession(sessionId).catch(() => undefined);
    setStatus("idle");
  }, [sessionId]);

  return (
    <div className="flex h-full flex-col">
      <div className="flex items-center justify-between border-b border-edge px-4 py-3">
        <div className="flex items-center gap-2">
          <div className="grid size-6 place-items-center rounded-md border border-edge bg-bg-sunk font-mono text-[11px] font-semibold">
            A
          </div>
          <div>
            <div className="text-sm font-semibold text-ink-high">agent</div>
            <div className="text-[11px] text-ink-dim">
              {sessionId ? sessionId.slice(0, 8) : "connecting…"}
              {context?.instrument && <> · {context.instrument}</>}
            </div>
          </div>
        </div>
        {onClose && (
          <button
            type="button"
            onClick={onClose}
            className="rounded-md border border-edge bg-bg-elevated px-2 py-1 text-xs text-ink-muted hover:text-ink-high hover:border-brand-500"
          >
            close
          </button>
        )}
      </div>

      <div ref={scrollRef} className="flex-1 space-y-3 overflow-y-auto px-4 py-3">
        {items.length === 0 && (
          <div className="rounded-md border border-edge bg-bg-sunk p-3 text-xs text-ink-muted">
            Ask about balances, positions, book, or say{" "}
            <span className="metric">"list transformers"</span>. Trading and
            transformer authoring are routed to subagents.
          </div>
        )}
        {items.map((it) => (
          <Item key={it.id} item={it} />
        ))}
        {err && (
          <div className="rounded-md border border-bear/40 bg-bear/5 p-2 text-xs text-bear">
            {err}
          </div>
        )}
      </div>

      <div className="border-t border-edge p-3">
        <div className="flex items-end gap-2">
          <textarea
            value={input}
            onChange={(e) => setInput(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter" && !e.shiftKey) {
                e.preventDefault();
                send();
              }
            }}
            placeholder={
              sessionId ? "ask the agent…" : "waiting for session…"
            }
            rows={2}
            disabled={!sessionId}
            className="flex-1 resize-none rounded-md border border-edge bg-bg-elevated px-3 py-2 text-sm text-ink-high placeholder:text-ink-dim focus:border-brand-500 focus:outline-none disabled:opacity-50"
          />
          {status === "sending" ? (
            <button
              type="button"
              onClick={stop}
              className="rounded-md border border-edge bg-bg-elevated px-3 py-2 text-xs font-medium text-bear hover:border-bear"
            >
              stop
            </button>
          ) : (
            <button
              type="button"
              onClick={send}
              disabled={!sessionId || !input.trim()}
              className="rounded-md bg-brand-500 px-3 py-2 text-xs font-medium text-white hover:bg-brand-600 disabled:opacity-50"
            >
              send
            </button>
          )}
        </div>
        {contextPreamble && (
          <div className="mt-1.5 text-[10px] text-ink-dim">
            context auto-injected: {contextPreamble.trim()}
          </div>
        )}
      </div>
    </div>
  );
}

function Item({ item }: { item: TurnItem }) {
  switch (item.kind) {
    case "user":
      return (
        <div className="flex justify-end">
          <div className="max-w-[85%] min-w-0 rounded-lg bg-brand-500/15 px-3 py-2 text-sm text-ink-high whitespace-pre-wrap break-words">
            {item.text}
          </div>
        </div>
      );
    case "assistant":
      return (
        <div className="max-w-[85%] min-w-0 rounded-lg border border-edge bg-bg-elevated px-3 py-2 text-sm text-ink-high whitespace-pre-wrap break-words">
          {item.text || <span className="text-ink-dim">…</span>}
        </div>
      );
    case "tool":
      return (
        <div
          className={clsx(
            "w-full min-w-0 max-w-[85%] rounded-md border px-3 py-2 font-mono text-[11px]",
            item.isError
              ? "border-bear/40 bg-bear/5"
              : "border-edge bg-bg-sunk",
          )}
        >
          <div className="flex items-center gap-2">
            <span className="rounded bg-bg-elevated px-1.5 py-0.5 text-[10px] text-ink-muted">
              tool
            </span>
            <span className="truncate font-semibold text-ink-high">
              {item.name}
            </span>
            {item.result === undefined && (
              <span className="shrink-0 text-ink-dim">· running…</span>
            )}
          </div>
          <div
            className="mt-1 max-h-24 overflow-y-auto whitespace-pre-wrap break-all text-ink-muted"
            title={item.args}
          >
            {item.args}
          </div>
          {item.result !== undefined && (
            <div
              className={clsx(
                "mt-1.5 max-h-48 overflow-y-auto whitespace-pre-wrap break-all",
                item.isError ? "text-bear" : "text-ink-muted",
              )}
            >
              {item.result}
            </div>
          )}
        </div>
      );
    case "error":
      return (
        <div className="rounded-md border border-bear/40 bg-bear/5 p-2 text-xs text-bear">
          {item.text}
        </div>
      );
  }
}
