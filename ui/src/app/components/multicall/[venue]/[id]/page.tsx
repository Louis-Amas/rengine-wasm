import ComponentEditor from "@/components/ComponentEditor";
import { API_BASE } from "@/lib/api";
import { decodeSource, templateFor, type MultiCallInfo } from "@/lib/components";

async function loadSource(venue: string, id: string) {
  try {
    const res = await fetch(
      `${API_BASE}/components/evm/${encodeURIComponent(venue)}/multicalls`,
      { cache: "no-store" },
    );
    if (!res.ok) return null;
    const list = (await res.json()) as MultiCallInfo[];
    return list.find((m) => m.id === id) ?? null;
  } catch {
    return null;
  }
}

export default async function Page({
  params,
}: {
  params: Promise<{ venue: string; id: string }>;
}) {
  const { venue, id } = await params;
  const info = await loadSource(venue, id);
  const initialSource = info?.source
    ? decodeSource(info.source)
    : templateFor("multicall");

  return (
    <ComponentEditor
      type="multicall"
      id={id}
      venue={venue}
      initialSource={initialSource}
      initialConfigToml={info?.config_toml ?? ""}
      testable={false}
      deployPath={`/api/components/evm/${encodeURIComponent(venue)}/multicalls/${encodeURIComponent(id)}/source`}
      configPath={`/api/components/evm/${encodeURIComponent(venue)}/multicalls/${encodeURIComponent(id)}/config`}
    />
  );
}
