import { proxy } from "@/lib/api";

export const dynamic = "force-dynamic";

// Optional catch-all: `path` is `undefined` when the client hits
// `/api/proxy/` itself. That's the mock's order-action endpoint (`POST /`),
// so forward to upstream `/`.
async function forward(request: Request, path: string[] | undefined) {
  const segments = path ?? [];
  const joined =
    segments.length === 0 ? "/" : "/" + segments.map(encodeURIComponent).join("/");
  const query = request.url.includes("?")
    ? "?" + request.url.split("?")[1]
    : "";
  const url = joined + query;
  const method = request.method;
  const body =
    method === "GET" || method === "HEAD" ? undefined : await request.text();
  return proxy(url, {
    method,
    headers: {
      "content-type":
        request.headers.get("content-type") ?? "application/json",
    },
    body,
  });
}

export async function GET(
  req: Request,
  { params }: { params: Promise<{ path?: string[] }> },
) {
  return forward(req, (await params).path);
}
export async function POST(
  req: Request,
  { params }: { params: Promise<{ path?: string[] }> },
) {
  return forward(req, (await params).path);
}
export async function PUT(
  req: Request,
  { params }: { params: Promise<{ path?: string[] }> },
) {
  return forward(req, (await params).path);
}
export async function DELETE(
  req: Request,
  { params }: { params: Promise<{ path?: string[] }> },
) {
  return forward(req, (await params).path);
}
