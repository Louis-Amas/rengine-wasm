export const HTTP_BASE =
  process.env.MOCK_HTTP_URL ?? "http://localhost:9000";

export async function proxy(
  path: string,
  init?: RequestInit,
): Promise<Response> {
  const upstream = await fetch(`${HTTP_BASE}${path}`, {
    ...init,
    cache: "no-store",
    headers: {
      accept: "application/json",
      ...(init?.headers ?? {}),
    },
  });
  const contentType =
    upstream.headers.get("content-type") ?? "application/json";
  // 204/205/304 MUST have a null body per the Fetch spec; constructing
  // Response with a body (even empty arrayBuffer) throws.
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
