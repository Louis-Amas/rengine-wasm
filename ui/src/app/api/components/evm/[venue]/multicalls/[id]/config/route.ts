import { proxy } from "@/lib/api";

export const dynamic = "force-dynamic";

export async function POST(
  request: Request,
  { params }: { params: Promise<{ venue: string; id: string }> },
) {
  const { venue, id } = await params;
  return proxy(
    `/components/evm/${encodeURIComponent(venue)}/multicalls/${encodeURIComponent(id)}/config`,
    {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: await request.text(),
    },
  );
}
