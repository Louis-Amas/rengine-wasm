"use client";

import { useEffect, useState } from "react";
import clsx from "clsx";
import { AgenticChat } from "./AgenticChat";

interface Props {
  context?: { venue?: string; instrument?: string };
}

/**
 * Floating "ask agent" button + right-side slide-in drawer. Mounted once at
 * the page level so the chat session survives route-level re-renders.
 */
export function AgenticChatDrawer({ context }: Props) {
  const [open, setOpen] = useState(false);

  // Cmd/Ctrl-K to toggle.
  useEffect(() => {
    function handler(e: KeyboardEvent) {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
        e.preventDefault();
        setOpen((o) => !o);
      }
    }
    window.addEventListener("keydown", handler);
    return () => window.removeEventListener("keydown", handler);
  }, []);

  return (
    <>
      {!open && (
        <button
          type="button"
          onClick={() => setOpen(true)}
          className="fixed bottom-5 right-5 z-40 flex items-center gap-2 rounded-full border border-edge bg-bg-elevated px-4 py-2.5 text-xs font-medium text-ink-high shadow-lg hover:border-brand-500 hover:text-brand-500"
          title="Ask agent (⌘K)"
        >
          <span className="grid size-5 place-items-center rounded-full bg-brand-500 font-mono text-[10px] font-bold text-white">
            A
          </span>
          ask agent
          <kbd className="rounded border border-edge bg-bg-sunk px-1 text-[10px] text-ink-dim">
            ⌘K
          </kbd>
        </button>
      )}

      <div
        className={clsx(
          "fixed inset-y-0 right-0 z-50 flex w-full max-w-[min(720px,90vw)] transform bg-bg-base transition-transform duration-200 ease-out border-l border-edge shadow-2xl",
          open ? "translate-x-0" : "translate-x-full",
        )}
      >
        {/* Mount chat only once opened to avoid creating an unused session. */}
        {open && (
          <div className="flex-1">
            <AgenticChat context={context} onClose={() => setOpen(false)} />
          </div>
        )}
      </div>
    </>
  );
}
