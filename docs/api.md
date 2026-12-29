# REST API

Mujina exposes an HTTP API on port 7785 (ASCII "MU") for
monitoring and control. When started directly, it listens on
`127.0.0.1:7785`. The S9 image service instead listens on all network
interfaces, `0.0.0.0:80`, by default (RC3c and later). Set
`MUJINA_API_LISTEN` to override the listen address:

```bash
MUJINA_API_LISTEN="0.0.0.0" cargo run
```

The port defaults to 7785 if not specified, or you can
override it with `MUJINA_API_LISTEN="0.0.0.0:9000"`.

The API currently has no authentication or encryption, so
binding to a non-localhost address exposes it to the network
without access control. These will be addressed later.

## Security hardening

- Every response includes OWASP baseline security headers
  (`Content-Security-Policy`, `X-Content-Type-Options: nosniff`,
  `X-Frame-Options: DENY`, `Referrer-Policy`, `Permissions-Policy`,
  `Cross-Origin-Opener-Policy`, and `Cross-Origin-Resource-Policy`),
  and `/api/*` and `/metrics` responses set `Cache-Control: no-store`.
- Request bodies are capped at 16 KiB (`413 Payload Too Large` above
  the limit) and handlers enforce a 15-second timeout.
- A `Host` header that is not an IP address, `localhost` or a
  `.local` name is rejected with `421 Misdirected Request`, which
  blocks DNS-rebinding attacks.
- Every state-changing request (`POST`, `PUT`, `PATCH`, `DELETE`)
  requires the custom CSRF header `X-Mujina-Action: 1`. Cross-site
  `Sec-Fetch-Site` values and mismatched `Origin`/`Host` headers are
  rejected with `403 Forbidden`.

These checks protect against attacks from other web pages; they are
not access control. Anyone who can reach the port can still use the API.

An OpenAPI spec is served at `/api/v0/openapi.json`. A Swagger
UI is available at `/swagger-ui` for interactive browsing.

## Antminer S9 dashboard endpoints

The Antminer S9 web UI also uses a small set of endpoints outside
`/api/v0`: `GET /api/v1/feed`, `GET /metrics`, and `POST` requests to
`/api/v1/config`, `/api/v1/fan`, `/api/v1/autotune/reset`,
`/api/v1/hashboard` and `/api/v1/reboot`. Despite the prefix they
are not a stable successor of the v0 API. They are described in
[the Antminer S9 guide](antminer-s9.md#web-ui-and-live-data-feeds).

## Versioning

All endpoints live under `/api/v0/`. The v0 prefix signals an
unstable API: breaking changes are expected until Mujina
matures. Once the API stabilizes it will move to v1, and
backwards-incompatible changes will increment the version
number from there.

## Data model

The API models the miner as a single state tree. `GET /miner`
returns the complete snapshot; endpoints like `/boards` and
`/boards/{name}` return subtrees of the same structure.
Writable fields are typically updated with PATCH, which applies
a partial update to the relevant part of the tree.

## Conventions

### Null values

Sensor readings (`rpm`, `temperature_c`, `voltage_v`, etc.) are
nullable. A null value means the hardware read failed or the
sensor is not present. Clients should treat null as "unknown,"
not zero.

Target fields (`target_percent`) are also nullable. Null means
no override has been set through the API; the miner is managing
the value on its own (e.g. a startup default or a control
algorithm). Once a client sets a value, the field reflects that
value until changed again.

### Units

All values are in raw SI-ish units. Clients are responsible for
formatting and unit conversion.

| Field suffix | Unit                   |
|--------------|------------------------|
| `_secs`      | seconds                |
| `_c`         | degrees Celsius        |
| `_v`         | volts                  |
| `_a`         | amperes                |
| `_w`         | watts                  |
| `rpm`        | revolutions per minute |
| `hashrate`   | hashes per second      |

Percentage fields (`percent`, `target_percent`) are integers
0--100.

### Naming

Boards and sources are identified by a URL-friendly `name` field
(e.g. `bitaxe-e2f56f9b`). These names appear in URL paths for
single-resource endpoints like `/api/v0/boards/{name}`.

## Endpoints

The OpenAPI spec is the authoritative endpoint reference. This
table is a summary and may not be exhaustive.

### Miner (aggregate)

| Method | Path         | Description                    |
|--------|--------------|--------------------------------|
| GET    | `/miner`     | Full state snapshot            |
| PATCH  | `/miner`     | Update miner config (pausing is not implemented, see below) |

**Pausing is not implemented.** `PATCH /miner` with `{"paused": true}`
succeeds and the status then says the miner is paused, but the
hashboards keep hashing and stay powered and hot. Never treat a
"paused" miner as safe to touch. See [the known
issue](antminer-s9.md#known-issue-the-api-pause-does-not-pause-mining).

### Boards

| Method | Path              | Description           |
|--------|-------------------|-----------------------|
| GET    | `/boards`         | List connected boards |
| GET    | `/boards/{name}`  | Single board detail   |
| GET    | `/boards/{name}/chips` | Per-chain, per-chip telemetry counters |

### Sources

| Method | Path              | Description          |
|--------|-------------------|----------------------|
| GET    | `/sources`        | List job sources     |
| GET    | `/sources/{name}` | Single source detail |

### Health

| Method | Path      | Description          |
|--------|-----------|----------------------|
| GET    | `/health` | Returns "OK"         |

All paths are relative to `/api/v0`.

## Types

The request and response types are defined in Rust in the
`api_client::types` module
(`mujina-miner/src/api_client/types.rs`). These types are the
shared contract between the server and its clients (CLI, TUI).
The OpenAPI schema is derived from them automatically.
