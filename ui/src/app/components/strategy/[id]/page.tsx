import ComponentEditor from "@/components/ComponentEditor";
import { API_BASE } from "@/lib/api";
import { decodeSource, templateFor, type StrategyInfo } from "@/lib/components";

async function loadSource(id: string) {
  try {
    const res = await fetch(`${API_BASE}/components/strategies`, {
      cache: "no-store",
    });
    if (!res.ok) return null;
    const list = (await res.json()) as StrategyInfo[];
    return list.find((s) => s.id === id) ?? null;
  } catch {
    return null;
  }
}

export default async function Page({
  params,
}: {
  params: Promise<{ id: string }>;
}) {
  const { id } = await params;
  const info = await loadSource(id);
  const initialSource = info?.source
    ? decodeSource(info.source)
    : templateFor("strategy");

  return (
    <ComponentEditor
      type="strategy"
      id={id}
      initialSource={initialSource}
      initialConfigToml={info?.config_toml ?? ""}
      initialEnabled={info?.enabled ?? true}
      testable={true}
      deployPath={`/api/components/strategies/${encodeURIComponent(id)}/source`}
      configPath={`/api/components/strategies/${encodeURIComponent(id)}/config`}
    />
  );
}
