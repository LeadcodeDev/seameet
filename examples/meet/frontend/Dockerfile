# Build context: examples/meet/frontend
# docker build -t seameet-frontend examples/meet/frontend

FROM node:24.11.1-alpine3.22 AS build

RUN corepack enable && corepack prepare pnpm@10.20.0 --activate

WORKDIR /app

COPY package.json pnpm-lock.yaml ./
RUN pnpm install --frozen-lockfile

COPY . .
ARG VITE_ICE_SERVERS=
ARG VITE_APP_IDENTITY_FINGERPRINT=
ARG VITE_WS_URL=
ARG VITE_HTTP_URL=
# ARGs reach the build as environment variables. An empty URL would override
# the built-in default (`??` keeps ""), so unset it.
RUN [ -n "$VITE_WS_URL" ] || unset VITE_WS_URL; \
    [ -n "$VITE_HTTP_URL" ] || unset VITE_HTTP_URL; \
    pnpm run build

# ---

FROM nginxinc/nginx-unprivileged:1.29.3-alpine3.22

COPY --from=build /app/dist /usr/share/nginx/html
COPY nginx.conf /etc/nginx/conf.d/default.conf
COPY security-headers.conf /etc/nginx/templates/snippets/security-headers.conf.template

# The image renders /etc/nginx/templates/**/*.template into /etc/nginx/conf.d/
# at start, substituting only variables whose name matches the filter.
# \$host is nginx's own variable, kept literal in the default.
ENV NGINX_ENVSUBST_FILTER=^SEAMEET_ \
    SEAMEET_CONNECT_SRC="wss://\$host:3001 ws://\$host:3001 https://\$host:3002 http://\$host:3002"

EXPOSE 8080
