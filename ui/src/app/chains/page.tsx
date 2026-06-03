"use client";

import Link from "next/link";
import { useState } from "react";
import useSWR from "swr";

const fetcher = (url: string) => fetch(url).then((r) => r.json());

interface ChainInfo {
  venue: string;
  chain_id: number;
  http_url: string;
  ws_url: string;
}

interface VenuesResponse {
  venues: string[];
  chains?: ChainInfo[];
}

const CANONICAL_MULTICALL3 = "0xcA11bde05977b3631167028862bE2a173976CA11";

const INPUT_CLS =
  "w-full rounded-md border border-edge bg-bg-sunk px-2 py-1 text-xs text-ink-high placeholder:text-ink-dim outline-none focus:border-brand-500";

const EMPTY_FORM = {
  venue: "",
  chain_id: "",
  http_url: "",
  ws_url: "",
  multicall_address: "",
};

export default function ChainsPage() {
  const { data, error, isLoading, mutate } = useSWR<VenuesResponse>(
    "/api/components/evm/venues",
    fetcher,
    { refreshInterval: 5000 },
  );

  const [form, setForm] = useState({ ...EMPTY_FORM });
  // When editing an existing chain the venue name is locked (it's the
  // override key); a blank `editing` means we're adding a new chain.
  const [editing, setEditing] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [msg, setMsg] = useState<{ kind: "ok" | "err"; text: string } | null>(
    null,
  );

  const chains = data?.chains ?? [];

  function loadIntoForm(chain: ChainInfo) {
    setEditing(chain.venue);
    setForm({
      venue: chain.venue,
      chain_id: String(chain.chain_id),
      http_url: chain.http_url,
      ws_url: chain.ws_url,
      multicall_address: "",
    });
    setMsg(null);
  }

  function resetForm() {
    setEditing(null);
    setForm({ ...EMPTY_FORM });
    setMsg(null);
  }

  async function submit(e: React.FormEvent) {
    e.preventDefault();
    setBusy(true);
    setMsg(null);
    try {
      const chainId = Number.parseInt(form.chain_id, 10);
      if (!form.venue.trim()) throw new Error("chain name is required");
      if (!Number.isFinite(chainId)) throw new Error("chain id must be a number");
      if (!form.http_url.trim() || !form.ws_url.trim())
        throw new Error("both HTTPS RPC and WS urls are required");

      const body: Record<string, unknown> = {
        http_url: form.http_url.trim(),
        ws_url: form.ws_url.trim(),
        chain_id: chainId,
      };
      if (form.multicall_address.trim()) {
        body.multicall_address = form.multicall_address.trim();
      }

      const res = await fetch(
        `/api/components/evm/venues/${encodeURIComponent(form.venue.trim())}`,
        {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify(body),
        },
      );
      if (!res.ok) {
        const j = await res.json().catch(() => ({}));
        throw new Error(j.error ?? `request failed (${res.status})`);
      }
      setMsg({
        kind: "ok",
        text: editing
          ? `updated ${form.venue} — reader reconnected`
          : `added ${form.venue} — reader live, executor auto-wired`,
      });
      resetForm();
      await mutate();
    } catch (err) {
      setMsg({ kind: "err", text: (err as Error).message });
    } finally {
      setBusy(false);
    }
  }

  async function remove(venue: string) {
    if (!confirm(`Remove chain "${venue}" (reader + executor)?`)) return;
    setBusy(true);
    setMsg(null);
    try {
      const res = await fetch(
        `/api/components/evm/venues/${encodeURIComponent(venue)}`,
        { method: "DELETE" },
      );
      if (!res.ok) {
        const j = await res.json().catch(() => ({}));
        throw new Error(j.error ?? `request failed (${res.status})`);
      }
      if (editing === venue) resetForm();
      setMsg({ kind: "ok", text: `removed ${venue}` });
      await mutate();
    } catch (err) {
      setMsg({ kind: "err", text: (err as Error).message });
    } finally {
      setBusy(false);
    }
  }

  return (
    <main className="flex flex-col gap-5">
      <header>
        <Link href="/" className="text-xs text-ink-muted hover:text-ink-high">
          ← back to dashboard
        </Link>
        <h1 className="mt-1 text-lg font-semibold text-ink-high">EVM chains</h1>
        <p className="text-xs text-ink-muted">
          add an EVM chain as a reader by giving its HTTPS RPC + WS urls. a
          chain with the same name as one in config overrides it. every chain
          automatically gets an executor using the shared signer — no private
          key is entered here. changes persist and survive a restart.
        </p>
      </header>

      {/* existing chains */}
      <section className="flex flex-col gap-2">
        <h2 className="text-xs uppercase tracking-wide text-ink-muted">
          configured chains
        </h2>
        {isLoading ? (
          <p className="text-xs text-ink-muted">loading…</p>
        ) : error ? (
          <p className="text-xs text-bear">failed to load chains</p>
        ) : chains.length === 0 ? (
          <p className="text-xs text-ink-muted">no EVM chains configured yet</p>
        ) : (
          <div className="overflow-hidden rounded-md border border-edge">
            <table className="w-full text-xs">
              <thead className="bg-bg-sunk text-ink-muted">
                <tr>
                  <th className="px-3 py-2 text-left font-medium">chain</th>
                  <th className="px-3 py-2 text-left font-medium">id</th>
                  <th className="px-3 py-2 text-left font-medium">rpc / ws</th>
                  <th className="px-3 py-2 text-right font-medium">actions</th>
                </tr>
              </thead>
              <tbody>
                {chains.map((c) => (
                  <tr key={c.venue} className="border-t border-edge">
                    <td className="px-3 py-2 font-semibold text-ink-high">
                      {c.venue}
                    </td>
                    <td className="px-3 py-2 text-ink-muted">{c.chain_id}</td>
                    <td className="px-3 py-2 font-mono text-[11px] text-ink-muted">
                      <div className="truncate" title={c.http_url}>
                        {c.http_url}
                      </div>
                      <div className="truncate" title={c.ws_url}>
                        {c.ws_url}
                      </div>
                    </td>
                    <td className="px-3 py-2 text-right">
                      <button
                        type="button"
                        onClick={() => loadIntoForm(c)}
                        className="mr-2 rounded px-2 py-1 text-brand-500 hover:bg-bg-sunk"
                      >
                        edit rpc
                      </button>
                      <button
                        type="button"
                        disabled={busy}
                        onClick={() => remove(c.venue)}
                        className="rounded px-2 py-1 text-bear hover:bg-bg-sunk disabled:opacity-50"
                      >
                        remove
                      </button>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </section>

      {/* add / edit form */}
      <section className="flex flex-col gap-3 rounded-md border border-edge bg-bg-elevated p-4">
        <h2 className="text-xs uppercase tracking-wide text-ink-muted">
          {editing ? `edit chain: ${editing}` : "add chain"}
        </h2>
        <form onSubmit={submit} className="flex flex-col gap-3">
          <Field label="chain name (venue)">
            <input
              value={form.venue}
              onChange={(e) => setForm({ ...form, venue: e.target.value })}
              disabled={editing !== null}
              placeholder="e.g. base, optimism, mezo"
              className={`${INPUT_CLS} disabled:opacity-60`}
            />
          </Field>
          <Field label="chain id">
            <input
              value={form.chain_id}
              onChange={(e) => setForm({ ...form, chain_id: e.target.value })}
              inputMode="numeric"
              placeholder="e.g. 8453"
              className={INPUT_CLS}
            />
          </Field>
          <Field label="HTTPS RPC url">
            <input
              value={form.http_url}
              onChange={(e) => setForm({ ...form, http_url: e.target.value })}
              placeholder="https://…  (or $ENV_VAR)"
              className={`${INPUT_CLS} font-mono`}
            />
          </Field>
          <Field label="WS url">
            <input
              value={form.ws_url}
              onChange={(e) => setForm({ ...form, ws_url: e.target.value })}
              placeholder="wss://…  (or $ENV_VAR)"
              className={`${INPUT_CLS} font-mono`}
            />
          </Field>
          <Field label={`multicall3 address (optional, defaults to canonical)`}>
            <input
              value={form.multicall_address}
              onChange={(e) =>
                setForm({ ...form, multicall_address: e.target.value })
              }
              placeholder={CANONICAL_MULTICALL3}
              className={`${INPUT_CLS} font-mono`}
            />
          </Field>

          {msg && (
            <p className={msg.kind === "ok" ? "text-xs text-bull" : "text-xs text-bear"}>
              {msg.text}
            </p>
          )}

          <div className="flex gap-2">
            <button
              type="submit"
              disabled={busy}
              className="rounded-md bg-brand-500 px-3 py-1.5 text-xs font-semibold text-white hover:bg-brand-600 disabled:opacity-50"
            >
              {busy ? "saving…" : editing ? "update rpc" : "add chain"}
            </button>
            {editing && (
              <button
                type="button"
                onClick={resetForm}
                className="rounded-md border border-edge px-3 py-1.5 text-xs text-ink-muted hover:text-ink-high"
              >
                cancel
              </button>
            )}
          </div>
        </form>
      </section>
    </main>
  );
}

function Field({
  label,
  children,
}: {
  label: string;
  children: React.ReactNode;
}) {
  return (
    <label className="flex flex-col gap-1">
      <span className="text-xs text-ink-muted">{label}</span>
      {children}
    </label>
  );
}
