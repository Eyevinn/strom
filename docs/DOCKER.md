# Docker Deployment Guide

> Code is the source of truth — this may have drifted; read the code for the current implementation.

This is the generic Docker reference for Strom. For a guided, opinionated deployment
(Docker run, GPU, ICE servers, authentication, verification) see
[OPEN_LIVE_SETUP.md](OPEN_LIVE_SETUP.md) — it is the recommended starting point and ships a
working `docker-compose.yml` example.

## Images

Pre-built multi-architecture images (amd64/arm64) are published on Docker Hub:

```bash
docker pull eyevinntechnology/strom:latest        # base image
docker pull eyevinntechnology/strom-full:latest   # + CEF/Chromium for HTML rendering
```

Pin a specific version with a tag, e.g. `eyevinntechnology/strom:0.8.0` (tags `X.Y.Z`, `X.Y`, `X` and `latest` are published).

## Quick start

```bash
docker run -d \
  --name strom \
  --restart unless-stopped \
  -p 8080:8080 \
  -v "$(pwd)/data:/data" \
  eyevinntechnology/strom:latest
```

Open `http://localhost:8080`. The `/data` volume persists flows, blocks, and other
configuration across restarts.

For GPU acceleration add `--gpus all` and `-e NVIDIA_DRIVER_CAPABILITIES=all` — see
[DOCKER_GPU_SETUP.md](DOCKER_GPU_SETUP.md). For WHEP/WHIP, AES67, NDI, or SRT, prefer
`--network host` so these protocols don't have to fight Docker NAT.

## Configuration

Strom is configured via environment variables. `strom --help` lists the command-line
options; most other settings, with their environment variables, are in `.strom.toml.example`
(the CEF DevTools settings are in [HTML_RENDER.md](HTML_RENDER.md)).
The common ones:

| Variable | Purpose |
|----------|---------|
| `STROM_PORT` | HTTP server port (default `8080`) |
| `STROM_DATA_DIR` | Data directory (default `/data` in the image) |
| `STROM_DATABASE_URL` | PostgreSQL connection string (optional) — see [POSTGRESQL.md](POSTGRESQL.md) |
| `STROM_ADMIN_USER` / `STROM_ADMIN_PASSWORD_HASH` / `STROM_API_KEY` / `STROM_SESSION_SECRET` | Authentication — see [AUTHENTICATION.md](AUTHENTICATION.md) |
| `STROM_SERVER_ICE_SERVERS` | STUN/TURN servers for WebRTC. For a TURN relay on one UDP port, see [CLOUD_CONNECTIVITY.md](CLOUD_CONNECTIVITY.md) |
| `STROM_SERVER_ICE_TRANSPORT_POLICY` | `all` (default) or `relay` to force WebRTC through TURN |
| `STROM_PORTS` | Port numbers the pool hands out to callers (unset = pool off) — see [PORT_POOL.md](PORT_POOL.md) |
| `STROM_INBOUND_REACHABLE` | Whether ports Strom binds can be reached from outside (default `true`). Set `false` on a bridge network (NAT) or in Kubernetes: `GET /api/capabilities` then reports SRT listener and rendezvous as unavailable, and the UI warns on them |
| `STROM_TLS_CERT` / `STROM_TLS_KEY` | Built-in TLS (PEM) |
| `STROM_SRT_RELAY_PUBLIC` | Public `host:port` of the `default` SRT relay ([srt-splice](https://github.com/Eyevinn/srt-splice)), e.g. `srt.example.com:9000`. SRT blocks with `srt_uri` `srt+relay://<id>` dial out to it instead of listening on a public port, and the other side dials it too (unset = no default relay) |
| `STROM_SRT_RELAY_INTERNAL` | `host:port` Strom dials for the `default` relay instead, when it runs next to the relay (same cluster or host, avoids hairpin NAT), e.g. `srt-splice:9000`. The public address is then only shown to the other side |
| `STROM_SRT_RELAYS` | More SRT relays by name, `name=public[\|internal]` comma-separated, e.g. `eu-north=srt-eu.example.com:9000,us=srt-us.example.com:9000\|srt-splice-us:9000`. A block picks one with `srt+relay://<id>@<name>`. `name=public` sets only the public address; an empty address after `\|` is an error |
| `STROM_MEDIA_PATH` | Media library directory (default `media/` under the data directory) |
| `STROM_LOGGING_STDOUT_LOG_FORMAT` | `json` for container log collectors |
| `STROM_SOUP_HTTP2` | `true` lets libsoup (HTTP sources, HLS/DASH segments) use HTTP/2; it also overrides a `SOUP_FORCE_HTTP1` you set. Default `false`: HTTP/1.1, because libsoup's HTTP/2 buffers whole files in memory while a player is paused |
| `RUST_LOG` | Logging level (default `info`) |

With an SRT relay, an SRT block's `srt_uri` can be `srt+relay://<id>[@<relay>][?passphrase=...]`.
Strom then connects to the named relay (`default` without `@<relay>`) as an SRT caller, and the
other side connects to the relay's public address with `srt://<public>?streamid=<id>`. Strom does
not talk to the relay otherwise, so the relay need not be up when Strom starts.
Each relay address merges on its own over `[relays.srt.<name>]` in `.strom.toml`: `STROM_SRT_RELAYS`
overrides the file, and `STROM_SRT_RELAY_PUBLIC` / `STROM_SRT_RELAY_INTERNAL` override both for
`default`. So the public address can stay in the file while compose sets only
`STROM_SRT_RELAY_INTERNAL`. An address set twice logs a startup warning naming the one used.
`GET /api/capabilities` (`protocols.srt.relays`) and the Links page show the public addresses.
When you need a relay, and how to set `public` and `internal` in Docker Compose, Kubernetes and
OSC: [SRT_RELAY.md](SRT_RELAY.md).

Volumes: mount `./data:/data` for persistent storage. The `/data` volume holds all of
Strom's own state.

In `strom-full`, the browser profiles of HTML sources (cookies, logins) live in the CEF cache
at `/tmp/cef-cache`. It survives a container restart but not a replaced container. To keep
logins across an image upgrade, mount a volume there (or point `GST_CEF_CACHE_LOCATION` at
one), one per running container.

## Docker Compose

No `docker-compose.yml` is committed to the repository — compose files are deployment-specific
and gitignored. Use the worked example in [OPEN_LIVE_SETUP.md](OPEN_LIVE_SETUP.md) §5 as a
starting point and adapt it (GPU, auth, TLS, network mode, DeckLink mounts) to your host.

## MCP in Docker

The backend serves MCP over HTTP at `/api/mcp`, so nothing extra needs to run in the
container — point your MCP client at `http://<host>:8080/api/mcp`. See [MCP.md](MCP.md).

## Building the image yourself

The [`Dockerfile`](../Dockerfile) uses a multi-stage build on Ubuntu 26.04 LTS (Resolute), which
provides GStreamer 1.28 with the nvcodec fix:

1. **Frontend builder** — builds the WASM frontend (platform-independent output).
2. **Backend builder** — builds the backend, optionally cross-compiling
   for ARM64 via Zig (targets an older glibc for broad compatibility — see
   [CROSS_COMPILE_ARM64.md](CROSS_COMPILE_ARM64.md)).
3. **Runtime** — minimal Ubuntu with the GStreamer runtime plugins and the GL/EGL libraries
   required for CUDA-GL interop.

4. **Full** — the runtime image plus HTML rendering (CEF, Xvfb), published as `strom-full`.
   It is the last stage, so a build without `--target` produces it.

```bash
docker build --target runtime -t strom:local .       # strom
docker build -t strom-full:local .                    # strom-full
docker run -p 8080:8080 -v "$(pwd)/data:/data" strom:local
```

CI builds and publishes the multi-arch images on release; building locally is only needed for
development or custom images.

## Production notes

### Reverse proxy

Terminate TLS and route to the backend with nginx, Caddy, or Traefik:

```nginx
server {
    listen 443 ssl;
    server_name strom.example.com;

    location / {
        proxy_pass http://127.0.0.1:8080;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        # WebSocket upgrade for /api/ws
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";
    }
}
```

Alternatively, terminate TLS in Strom itself with `STROM_TLS_CERT` / `STROM_TLS_KEY`. Strom
reloads the certificate when the files change.

### Logging and restart

```yaml
restart: unless-stopped
logging:
  driver: json-file
  options:
    max-size: "50m"
    max-file: "5"
```

### Stop grace period

On `docker stop` (SIGTERM) Strom lets the blocks of running flows finish their output, such
as a recorder's open fragment, for at most 10 s, while in-flight HTTP requests finish. Docker
kills the container after its default 10 s `stop_grace_period`, which can cut such a drain off.
Hosts that record should give Strom at least 15 s:

```yaml
stop_grace_period: 15s
```

With `docker run`, use `--stop-timeout 15`; in Kubernetes, `terminationGracePeriodSeconds: 15`
(the default there is 30 s). A second SIGINT or SIGTERM makes Strom exit at once.

### Backup

Strom's state lives under `/data` (plus the CEF cache in `strom-full`, see Configuration):

```bash
docker cp strom:/data ./backup/
```

## Troubleshooting

```bash
# Health endpoint (no auth required)
curl http://localhost:8080/health

# Confirm GStreamer is present in the container
docker exec strom gst-inspect-1.0 --version
```

For GPU issues see [DOCKER_GPU_SETUP.md](DOCKER_GPU_SETUP.md); for segfaults see
[DEBUGGING_SEGFAULTS_WSL2.md](DEBUGGING_SEGFAULTS_WSL2.md).

### Kubernetes: a Service named `strom`

Kubernetes gives each pod Docker-link style variables for every Service in its namespace
(`enableServiceLinks`, on by default). A Service named `strom` sets
`STROM_PORT=tcp://<cluster ip>:<port>`, where the port is the Service's first port, not
necessarily 8080. Strom up to 0.8.2 reads it as its listen port and exits. On those versions, name
the Service something else or set `enableServiceLinks: false` on the pod. Later versions ignore
such a value with a warning and take the port from `STROM_SERVER_PORT`, the config file or the
default.

## See also

- [OPEN_LIVE_SETUP.md](OPEN_LIVE_SETUP.md) — guided deployment with a compose example
- [DOCKER_GPU_SETUP.md](DOCKER_GPU_SETUP.md) — NVIDIA GPU acceleration
- [AUTHENTICATION.md](AUTHENTICATION.md) · [POSTGRESQL.md](POSTGRESQL.md) · [MCP.md](MCP.md)
