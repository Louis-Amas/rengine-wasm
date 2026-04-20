import { proxy } from "@/lib/api";

export const dynamic = "force-dynamic";

export async function POST(request: Request) {
  return proxy("/components/check", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: await request.text(),
  });
}
