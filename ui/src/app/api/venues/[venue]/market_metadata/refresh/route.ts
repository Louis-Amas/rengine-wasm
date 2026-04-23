import { proxy } from "@/lib/api";

export const dynamic = "force-dynamic";

export async function POST(
  _request: Request,
  { params }: { params: Promise<{ venue: string }> },
) {
  const { venue } = await params;
  return proxy(
    `/venues/${encodeURIComponent(venue)}/market_metadata/refresh`,
    { method: "POST" },
  );
}
