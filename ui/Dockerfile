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
# Inlined by Next.js at build time — browser will call this absolute URL
# directly (bypassing the /agentic rewrite). Leave unset to use the rewrite.
ARG NEXT_PUBLIC_AGENTIC_URL
ENV NEXT_PUBLIC_AGENTIC_URL=${NEXT_PUBLIC_AGENTIC_URL}
RUN bun run build

# Runtime: Next.js `output: "standalone"` emits a self-contained server
# bundle with only the node_modules actually imported — ~10x smaller than
# shipping the full workspace node_modules/ tree.
FROM oven/bun:1.3-alpine AS run
WORKDIR /app
ENV NODE_ENV=production \
    PORT=3101 \
    HOSTNAME=0.0.0.0
COPY --from=build /app/.next/standalone ./
COPY --from=build /app/.next/static ./.next/static
EXPOSE 3101
CMD ["bun", "server.js"]
