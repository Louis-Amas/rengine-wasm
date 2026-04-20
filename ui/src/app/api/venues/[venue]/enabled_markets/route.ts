import { proxy } from "@/lib/api";

export const dynamic = "force-dynamic";

export async function GET(
  _request: Request,
  { params }: { params: Promise<{ venue: string }> },
) {
  const { venue } = await params;
  return proxy(`/venues/${encodeURIComponent(venue)}/enabled_markets`);
}

export async function PUT(
  request: Request,
  { params }: { params: Promise<{ venue: string }> },
) {
  const { venue } = await params;
  return proxy(`/venues/${encodeURIComponent(venue)}/enabled_markets`, {
    method: "PUT",
    headers: { "content-type": "application/json" },
    body: await request.text(),
  });
}
