FROM oven/bun:1.3 AS deps
WORKDIR /app
COPY package.json ./
RUN bun install

FROM oven/bun:1.3 AS build
WORKDIR /app
COPY --from=deps /app/node_modules ./node_modules
COPY . .
# Inlined by Next.js at build time — browser will call this absolute URL
# directly (bypassing the /agentic rewrite). Leave unset to use the rewrite.
ARG NEXT_PUBLIC_AGENTIC_URL
ENV NEXT_PUBLIC_AGENTIC_URL=${NEXT_PUBLIC_AGENTIC_URL}
RUN bun run build

FROM oven/bun:1.3 AS run
WORKDIR /app
ENV NODE_ENV=production
COPY --from=build /app/.next ./.next
COPY --from=build /app/package.json ./
COPY --from=build /app/node_modules ./node_modules
COPY --from=build /app/next.config.mjs ./
EXPOSE 3101
CMD ["bun", "run", "start"]
