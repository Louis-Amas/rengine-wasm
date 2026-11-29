import { proxy } from "@/lib/api";

export const dynamic = "force-dynamic";


export async function POST(
  request: Request,
  { params }: { params: Promise<{ venue: string }> },
) {
  const { venue } = await params;
  return proxy(`/components/evm/venues/${encodeURIComponent(venue)}`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: await request.text(),
  });
}


export async function DELETE(
  _request: Request,
  { params }: { params: Promise<{ venue: string }> },
) {
  const { venue } = await params;
  return proxy(`/components/evm/venues/${encodeURIComponent(venue)}`, {
    method: "DELETE",
  });
}
