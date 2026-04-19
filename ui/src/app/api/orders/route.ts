import { proxy } from "@/lib/api";

export const dynamic = "force-dynamic";

export async function POST(request: Request) {
  return proxy("/orders", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: await request.text(),
  });
}

export async function DELETE(request: Request) {
  return proxy("/orders", {
    method: "DELETE",
    headers: { "content-type": "application/json" },
    body: await request.text(),
  });
}
