import { proxy } from "@/lib/api";

export const dynamic = "force-dynamic";

export async function POST(
  request: Request,
  { params }: { params: Promise<{ venue: string }> },
) {
  const { venue } = await params;
  const body = await request.text();
  return proxy(`/venues/${encodeURIComponent(venue)}/discover_and_enable`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body,
  });
}
