import { proxy } from "@/lib/api";

export const dynamic = "force-dynamic";

export async function POST(
  request: Request,
  { params }: { params: Promise<{ id: string }> },
) {
  const { id } = await params;
  return proxy(`/components/transformers/${encodeURIComponent(id)}/source`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: await request.text(),
  });
}
