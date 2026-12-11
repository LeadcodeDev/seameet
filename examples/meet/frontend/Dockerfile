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
RUN pnpm run build

# ---

FROM nginxinc/nginx-unprivileged:1.29.3-alpine3.22

COPY --from=build /app/dist /usr/share/nginx/html
COPY nginx.conf /etc/nginx/conf.d/default.conf
COPY security-headers.conf /etc/nginx/security-headers.conf

EXPOSE 8080
