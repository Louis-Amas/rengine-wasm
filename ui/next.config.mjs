/** @type {import('next').NextConfig} */
const nextConfig = {
  reactStrictMode: true,
  output: "standalone",
  experimental: {
    typedRoutes: true,
  },
  async rewrites() {
    // Proxy `/agentic/*` to the rust-agentic web backend so the browser only
    // hits one origin (no CORS, no mixed-content). Override the target by
    // setting AGENTIC_API_URL at build/run time.
    const target = process.env.AGENTIC_API_URL || "http://host.docker.internal:3002";
    return [
      { source: "/agentic/:path*", destination: `${target}/api/:path*` },
    ];
  },
};

export default nextConfig;
