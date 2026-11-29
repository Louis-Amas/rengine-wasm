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
