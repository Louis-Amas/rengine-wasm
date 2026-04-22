# syntax=docker/dockerfile:1.7
FROM oven/bun:1.3 AS deps
WORKDIR /app
COPY package.json bun.lock* bun.lockb* ./
RUN --mount=type=cache,target=/root/.bun/install/cache,id=bun-cache \
    bun install --frozen-lockfile || bun install

FROM oven/bun:1.3 AS build
WORKDIR /app
COPY --from=deps /app/node_modules ./node_modules
COPY . .
# NEXT_PUBLIC_* are inlined into the JS bundle at build time, not read at
# runtime — so the WS URL (and the HTTP URL we display in the header) must
# be passed in here, not via `environment:` on the runtime service.
ARG NEXT_PUBLIC_MOCK_WS_URL
ARG NEXT_PUBLIC_MOCK_HTTP_URL
ENV NEXT_PUBLIC_MOCK_WS_URL=$NEXT_PUBLIC_MOCK_WS_URL
ENV NEXT_PUBLIC_MOCK_HTTP_URL=$NEXT_PUBLIC_MOCK_HTTP_URL
RUN bun run build

# Runtime: Next.js standalone bundle — see main ui Dockerfile for rationale.
FROM oven/bun:1.3-alpine AS run
WORKDIR /app
ENV NODE_ENV=production \
    PORT=3100 \
    HOSTNAME=0.0.0.0
COPY --from=build /app/.next/standalone ./
COPY --from=build /app/.next/static ./.next/static
EXPOSE 3100
CMD ["bun", "server.js"]
