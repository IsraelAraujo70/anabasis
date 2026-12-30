# Static site and documentation for anabasis: Astro + Starlight served by Caddy.
# Build from the repository root so Astro can read examples/:
#   docker build -f marketing/site/Dockerfile --build-arg SITE_URL=https://example.com -t anabasis-site .
FROM node:24-alpine AS build
WORKDIR /repo/marketing/site

COPY marketing/site/package.json marketing/site/package-lock.json ./
RUN npm ci

COPY examples /repo/examples
COPY marketing/site /repo/marketing/site

ARG SITE_URL=""
ENV SITE_URL=${SITE_URL}
RUN npm run build

FROM caddy:2.8.4-alpine
COPY marketing/site/Caddyfile /etc/caddy/Caddyfile
COPY --from=build /repo/marketing/site/dist /srv
EXPOSE 8080
