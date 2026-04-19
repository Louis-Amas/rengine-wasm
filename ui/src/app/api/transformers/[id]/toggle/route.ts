import { proxy } from "@/lib/api";

export const dynamic = "force-dynamic";

export async function PUT(
  request: Request,
  { params }: { params: Promise<{ id: string }> },
) {
  const { id } = await params;
  return proxy(`/transformers/${encodeURIComponent(id)}/toggle`, {
    method: "PUT",
    headers: { "content-type": "application/json" },
    body: await request.text(),
  });
}
