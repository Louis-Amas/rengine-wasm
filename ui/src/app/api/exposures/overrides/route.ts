import { proxy } from "@/lib/api";

export const dynamic = "force-dynamic";

export async function GET(request: Request) {
  const url = new URL(request.url);
  const qs = url.searchParams.toString();
  return proxy(qs ? `/exposures/overrides?${qs}` : "/exposures/overrides");
}

export async function POST(request: Request) {
  const body = await request.text();
  return proxy("/exposures/overrides", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body,
  });
}

export async function DELETE(request: Request) {
  const url = new URL(request.url);
  const qs = url.searchParams.toString();
  return proxy(qs ? `/exposures/overrides?${qs}` : "/exposures/overrides", {
    method: "DELETE",
  });
}
