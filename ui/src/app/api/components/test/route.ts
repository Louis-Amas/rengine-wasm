import { proxy } from "@/lib/api";

export const dynamic = "force-dynamic";

export async function POST(request: Request) {
  return proxy("/components/test", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: await request.text(),
  });
}
