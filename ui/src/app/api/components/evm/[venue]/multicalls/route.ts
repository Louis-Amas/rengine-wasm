import { proxy } from "@/lib/api";

export const dynamic = "force-dynamic";

export async function GET(
  _request: Request,
  { params }: { params: Promise<{ venue: string }> },
) {
  const { venue } = await params;
  return proxy(
    `/components/evm/${encodeURIComponent(venue)}/multicalls`,
  );
}
