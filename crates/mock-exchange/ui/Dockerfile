FROM oven/bun:1.3 AS deps
WORKDIR /app
COPY package.json ./
RUN bun install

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

FROM oven/bun:1.3 AS run
WORKDIR /app
ENV NODE_ENV=production
COPY --from=build /app/.next ./.next
COPY --from=build /app/package.json ./
COPY --from=build /app/node_modules ./node_modules
COPY --from=build /app/next.config.mjs ./
EXPOSE 3100
CMD ["bun", "run", "start"]
