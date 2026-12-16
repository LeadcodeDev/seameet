# Deploy behind Caddy

One host, one domain, TLS on 443: Caddy routes `/ws` to the SFU WebSocket, `/api/*` (prefix stripped) to its HTTP API and the rest to the frontend. coturn relays media for clients that cannot reach the UDP port.

```bash
export SEAMEET_DOMAIN=meet.example.com     # DNS A record pointing at this host
export PUBLIC_IP=203.0.113.10              # this host's public address
export SEAMEET_AUTH_TOKEN=$(openssl rand -hex 32)
export TURN_PASSWORD=$(openssl rand -hex 16)
docker compose up -d --build
```

Open `https://$SEAMEET_DOMAIN/#token=$SEAMEET_AUTH_TOKEN`. Set `SEAMEET_HOST_TOKEN` (32+ characters, different) to let someone record.

Open on the firewall: 80/tcp, 443/tcp, 10000/udp (media), 3478/udp+tcp and 49160-49200/udp (TURN).

- `SEAMEET_BEHIND_PROXY=true` lifts the per-IP connection cap and keys the HTTP auth throttle on `X-Forwarded-For`. WebSocket auth failures are not throttled per client: rate-limit `/ws` at the proxy.
- The TURN credential is built into the frontend bundle, so it is public. Use it for this deployment only.
- Behind NAT, also set `HOST_IP` to the private address of the host.
- Pin server apps with `SEAMEET_SYSTEM_IDENTITY_KEY` and `VITE_APP_IDENTITY_FINGERPRINT` as in the root README.
