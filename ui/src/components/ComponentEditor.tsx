"use client";

import Editor, { type OnChange } from "@monaco-editor/react";
import { useEffect, useMemo, useRef, useState } from "react";
import Link from "next/link";
import {
  type ComponentSource,
  type ComponentType,
  type DeployResponse,
  type TestResponse,
  componentTypeLabel,
} from "@/lib/components";

interface LiveEvent {
  kind: "Strategy" | "Transformer";
  id: string;
  emitted_at: string;
  logs: string[];
  request_count: number;
}

interface Props {
  type: ComponentType;
  id: string;
  venue?: string;
  initialSource: ComponentSource;
  initialEnabled?: boolean;
  /// When false, we don't offer the "Test (compile+run once)" button — the
  /// backend only supports test runs for strategy/transformer.
  testable: boolean;
  deployPath: string;
  /// Initial TOML config the plugin was last initialised with. Empty string
  /// means the operator hasn't set one yet. Only shown for transformer for
  /// now since that's the only hot-reload endpoint we expose.
  initialConfigToml?: string;
  /// POST endpoint that hot-swaps `config_toml` without rebuilding. When
  /// absent, the `config.toml` tab and its save button are hidden.
  configPath?: string;
}

/// Pseudo-filename under which the operator edits the plugin's TOML config
/// in the editor. It never ships to the builder — it's routed to
/// `configPath` instead.
const CONFIG_TAB = "config.toml";

export default function ComponentEditor({
  type,
  id,
  venue,
  initialSource,
  initialConfigToml,
  testable,
  deployPath,
  configPath,
}: Props) {
  const firstFile = Object.keys(initialSource.files)[0] ?? "src/lib.rs";
  const [activeFile, setActiveFile] = useState(firstFile);
  const [files, setFiles] = useState<Record<string, string>>(
    initialSource.files,
  );
  const [configToml, setConfigToml] = useState<string>(initialConfigToml ?? "");
  const [deps, setDeps] = useState<string>(
    initialSource.dependencies.join(", "),
  );
  const [busy, setBusy] = useState<
    null | "check" | "test" | "deploy" | "save-config"
  >(null);
  const [output, setOutput] = useState<string>("");
  const [tab, setTab] = useState<"output" | "live">("output");

  const fileList = useMemo(() => {
    const names = Object.keys(files).sort();
    // Always pin the config tab to the end for transformers that support
    // hot-reload — it's not a real file and doesn't get sent to the builder.
    return configPath ? [...names, CONFIG_TAB] : names;
  }, [files, configPath]);

  const parseDeps = (): string[] =>
    deps
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean);

  const payload = () => ({
    component_type: type,
    name: id,
    files,
    dependencies: parseDeps(),
    config_toml: configToml,
  });

  const run = async <T,>(
    label: typeof busy,
    url: string,
    body: unknown,
  ): Promise<T | null> => {
    setBusy(label);
    setTab("output");
    setOutput(`${label}…\n`);
    try {
      const res = await fetch(url, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(body),
      });
      const json = (await res.json()) as T;
      return json;
    } catch (err) {
      setOutput(String(err));
      return null;
    } finally {
      setBusy(null);
    }
  };

  const onCheck = async () => {
    const res = await run<{ diagnostics?: unknown; success?: boolean }>(
      "check",
      "/api/components/check",
      payload(),
    );
    if (!res) return;
    setOutput(JSON.stringify(res, null, 2));
  };

  const onTest = async () => {
    const res = await run<TestResponse>("test", "/api/components/test", payload());
    if (!res) return;
    if (res.success) {
      const lines: string[] = ["// test run succeeded"];
      for (const line of res.result?.logs ?? []) lines.push(`log: ${line}`);
      lines.push(
        `requests (${res.result?.requests.length ?? 0}):\n` +
          JSON.stringify(res.result?.requests, null, 2),
      );
      setOutput(lines.join("\n"));
    } else {
      setOutput(res.build_log ?? res.error ?? "test failed");
    }
  };

  const onDeploy = async () => {
    const res = await run<DeployResponse>("deploy", deployPath, {
      files,
      dependencies: parseDeps(),
      config_toml: configToml,
    });
    if (!res) return;
    const label = res.success ? "// deployed" : "// deploy failed";
    setOutput([label, res.build_log, res.error].filter(Boolean).join("\n"));
  };

  const onSaveConfig = async () => {
    if (!configPath) return;
    const res = await run<{ success: boolean; error?: string }>(
      "save-config",
      configPath,
      { config_toml: configToml },
    );
    if (!res) return;
    const label = res.success ? "// config applied" : "// config apply failed";
    setOutput([label, res.error].filter(Boolean).join("\n"));
  };

  const onFileChange: OnChange = (value) => {
    const next = value ?? "";
    if (activeFile === CONFIG_TAB) {
      setConfigToml(next);
    } else {
      setFiles((prev) => ({ ...prev, [activeFile]: next }));
    }
  };

  const editorValue =
    activeFile === CONFIG_TAB ? configToml : (files[activeFile] ?? "");
  const editorLanguage =
    activeFile === CONFIG_TAB || activeFile.endsWith(".toml") ? "toml" : "rust";

  return (
    <div className="grid h-[calc(100vh-8rem)] grid-cols-1 gap-4 lg:grid-cols-[minmax(0,2fr)_minmax(0,1fr)]">
      <section className="flex min-h-0 flex-col rounded-md border border-edge bg-bg-elevated">
        <div className="flex items-center justify-between border-b border-edge px-3 py-2">
          <div className="flex flex-wrap items-center gap-2 text-xs">
            <Link
              href="/components"
              className="text-ink-muted hover:text-ink-high"
            >
              ← components
            </Link>
            <span className="pill">{componentTypeLabel(type)}</span>
            {venue && <span className="pill">{venue}</span>}
            <span className="font-mono text-ink-high">{id}</span>
          </div>

          <div className="flex gap-1">
            {activeFile === CONFIG_TAB && configPath ? (
              <button
                type="button"
                className="rounded bg-brand-500 px-3 py-1 text-[11px] font-semibold text-white hover:bg-brand-600 disabled:opacity-50"
                disabled={busy !== null}
                onClick={onSaveConfig}
              >
                {busy === "save-config" ? "applying…" : "apply config"}
              </button>
            ) : (
              <>
                <button
                  type="button"
                  className="rounded border border-edge px-2 py-1 text-[11px] text-ink-muted hover:bg-bg-sunk hover:text-ink-high disabled:opacity-50"
                  disabled={busy !== null}
                  onClick={onCheck}
                >
                  {busy === "check" ? "checking…" : "check"}
                </button>
                {testable && (
                  <button
                    type="button"
                    className="rounded border border-edge px-2 py-1 text-[11px] text-ink-muted hover:bg-bg-sunk hover:text-ink-high disabled:opacity-50"
                    disabled={busy !== null}
                    onClick={onTest}
                  >
                    {busy === "test" ? "running…" : "test"}
                  </button>
                )}
                <button
                  type="button"
                  className="rounded bg-brand-500 px-3 py-1 text-[11px] font-semibold text-white hover:bg-brand-600 disabled:opacity-50"
                  disabled={busy !== null}
                  onClick={onDeploy}
                >
                  {busy === "deploy" ? "deploying…" : "deploy"}
                </button>
              </>
            )}
          </div>
        </div>

        <div className="flex items-center gap-1 border-b border-edge bg-bg-sunk px-2 py-1">
          {fileList.map((f) => (
            <button
              key={f}
              type="button"
              onClick={() => setActiveFile(f)}
              className={
                activeFile === f
                  ? "rounded bg-bg-elevated px-2 py-0.5 text-[11px] text-ink-high"
                  : "rounded px-2 py-0.5 text-[11px] text-ink-muted hover:text-ink-high"
              }
            >
              {f}
            </button>
          ))}
          <NewFileButton
            onCreate={(name) => {
              if (!name || name === CONFIG_TAB || files[name] !== undefined) return;
              setFiles({ ...files, [name]: "" });
              setActiveFile(name);
            }}
          />
        </div>

        <div className="min-h-0 flex-1">
          <Editor
            height="100%"
            defaultLanguage="rust"
            language={editorLanguage}
            theme="vs-dark"
            value={editorValue}
            onChange={onFileChange}
            options={{
              fontSize: 13,
              minimap: { enabled: false },
              automaticLayout: true,
              scrollBeyondLastLine: false,
            }}
          />
        </div>

        {activeFile !== CONFIG_TAB && (
          <div className="border-t border-edge px-3 py-2 text-[11px]">
            <label className="mr-2 text-ink-muted">deps:</label>
            <input
              className="w-full bg-transparent font-mono text-ink-high outline-none"
              value={deps}
              onChange={(e) => setDeps(e.target.value)}
              placeholder="borsh, rust_decimal, serde, alloy"
            />
          </div>
        )}
      </section>

      <section className="flex min-h-0 flex-col rounded-md border border-edge bg-bg-elevated">
        <div className="flex items-center gap-1 border-b border-edge px-2 py-1 text-[11px]">
          <button
            type="button"
            onClick={() => setTab("output")}
            className={
              tab === "output"
                ? "rounded bg-bg-sunk px-2 py-0.5 text-ink-high"
                : "rounded px-2 py-0.5 text-ink-muted hover:text-ink-high"
            }
          >
            output
          </button>
          <button
            type="button"
            onClick={() => setTab("live")}
            className={
              tab === "live"
                ? "rounded bg-bg-sunk px-2 py-0.5 text-ink-high"
                : "rounded px-2 py-0.5 text-ink-muted hover:text-ink-high"
            }
          >
            live logs
          </button>
        </div>
        <div className="min-h-0 flex-1 overflow-auto px-3 py-2 font-mono text-[11px] text-ink-high">
          {tab === "output" ? (
            <pre className="whitespace-pre-wrap">{output || "—"}</pre>
          ) : (
            <LiveEventFeed filterId={id} filterType={type} />
          )}
        </div>
      </section>
    </div>
  );
}

function NewFileButton({ onCreate }: { onCreate: (name: string) => void }) {
  return (
    <button
      type="button"
      onClick={() => {
        const name = prompt("new file path (e.g. src/util.rs)");
        if (name) onCreate(name);
      }}
      className="ml-auto rounded px-2 py-0.5 text-[11px] text-ink-muted hover:bg-bg-elevated hover:text-ink-high"
    >
      + file
    </button>
  );
}

function LiveEventFeed({
  filterId,
  filterType,
}: {
  filterId: string;
  filterType: ComponentType;
}) {
  const [events, setEvents] = useState<LiveEvent[]>([]);
  const ref = useRef<HTMLDivElement>(null);

  useEffect(() => {
    // EventSource automatically reconnects on drop, which is fine for our
    // case — the engine treats the broadcast as fan-out, so missed frames
    // are acceptable.
    const es = new EventSource("/api/events/stream");
    es.onmessage = (msg) => {
      try {
        const parsed = JSON.parse(msg.data) as LiveEvent;
        const expectedKind = filterType === "strategy" ? "Strategy" : "Transformer";
        if (
          (filterType === "strategy" || filterType === "transformer") &&
          parsed.kind !== expectedKind
        ) {
          return;
        }
        if (parsed.id !== filterId) return;
        setEvents((prev) => [...prev.slice(-199), parsed]);
      } catch {
        // ignore
      }
    };
    es.onerror = () => {
      // Keep the feed rendered; browser retries.
    };
    return () => es.close();
  }, [filterId, filterType]);

  useEffect(() => {
    ref.current?.scrollTo({ top: ref.current.scrollHeight });
  }, [events]);

  if (filterType !== "strategy" && filterType !== "transformer") {
    return (
      <p className="text-ink-muted">
        live logs are only streamed for strategy/transformer events.
      </p>
    );
  }

  return (
    <div ref={ref} className="flex flex-col gap-1">
      {events.length === 0 ? (
        <p className="text-ink-muted">
          waiting for {filterType} {filterId} to execute…
        </p>
      ) : (
        events.map((ev, i) => (
          <div key={`${ev.emitted_at}-${i}`}>
            <span className="text-ink-muted">
              {new Date(ev.emitted_at).toLocaleTimeString()}
            </span>
            <span className="ml-2 text-ink-high">
              {ev.logs.length > 0 ? ev.logs.join(" | ") : "(no logs)"}
            </span>
            {ev.request_count > 0 && (
              <span className="ml-2 text-brand-500">
                · {ev.request_count} reqs
              </span>
            )}
          </div>
        ))
      )}
    </div>
  );
}
