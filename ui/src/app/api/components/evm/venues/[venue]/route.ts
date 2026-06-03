import { proxy } from "@/lib/api";

export const dynamic = "force-dynamic";

// Add or replace an EVM reader chain (same venue overrides). Body is an
// EvmReaderConfig: { ws_url, http_url, chain_id, multicall_address?, ... }.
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

// Tear down an EVM reader chain and its auto-executor.
export async function DELETE(
  _request: Request,
  { params }: { params: Promise<{ venue: string }> },
) {
  const { venue } = await params;
  return proxy(`/components/evm/venues/${encodeURIComponent(venue)}`, {
    method: "DELETE",
  });
}
