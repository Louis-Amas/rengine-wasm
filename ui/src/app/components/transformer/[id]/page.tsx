import ComponentEditor from "@/components/ComponentEditor";
import { API_BASE } from "@/lib/api";
import { decodeSource, templateFor, type TransformerInfo } from "@/lib/components";

async function loadSource(id: string) {
  try {
    const res = await fetch(`${API_BASE}/components/transformers`, {
      cache: "no-store",
    });
    if (!res.ok) return null;
    const list = (await res.json()) as TransformerInfo[];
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
    : templateFor("transformer");

  return (
    <ComponentEditor
      type="transformer"
      id={id}
      initialSource={initialSource}
      initialConfigToml={info?.config_toml ?? ""}
      initialEnabled={info?.enabled ?? true}
      testable={true}
      deployPath={`/api/components/transformers/${encodeURIComponent(id)}/source`}
      configPath={`/api/components/transformers/${encodeURIComponent(id)}/config`}
    />
  );
}
