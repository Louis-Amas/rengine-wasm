// Helpers used by both server-side API routes (which proxy to the rengine HTTP
// API) and client components (which only talk to `/api/*`).

export const API_BASE =
  process.env.RENGINE_API_URL ?? "http://localhost:8080";

export async function proxy(
  path: string,
  init?: RequestInit,
): Promise<Response> {
  const url = `${API_BASE}${path}`;
  const upstream = await fetch(url, {
    ...init,
    cache: "no-store",
    headers: {
      accept: "application/json",
      ...(init?.headers ?? {}),
    },
  });

  const contentType =
    upstream.headers.get("content-type") ?? "application/json";
  // 204/205/304 MUST have a null body per the Fetch spec.
  const bodyless =
    upstream.status === 204 ||
    upstream.status === 205 ||
    upstream.status === 304;
  const body = bodyless ? null : await upstream.arrayBuffer();
  return new Response(body, {
    status: upstream.status,
    headers: { "content-type": contentType },
  });
}
