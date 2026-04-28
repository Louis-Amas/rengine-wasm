import { proxy } from "@/lib/api";

export const dynamic = "force-dynamic";

export async function GET(
  request: Request,
  { params }: { params: Promise<{ venue: string }> },
) {
  const { venue } = await params;
  const url = new URL(request.url);
  const q = url.searchParams.get("q") ?? "";
  const limit = url.searchParams.get("limit") ?? "25";
  const qs = new URLSearchParams({ q, limit }).toString();
  return proxy(`/venues/${encodeURIComponent(venue)}/search?${qs}`);
}
