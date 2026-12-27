# misskey-egress-proxy

A minimal reverse proxy that sits between the public internet / federated
ActivityPub servers and a [Misskey](https://github.com/misskey-dev/misskey)
instance's Unix domain socket, exposing **only** the routes federation
actually needs — inbox, outbox, actor/note lookup, WebFinger, NodeInfo,
and media — and nothing else.

```
[internal users] - [Tailscale] - [Caddy]           -\
                                                        > [Misskey UDS]
[external users] - [federated AP servers] - [this proxy] -/
```

## Why

Misskey's backend is a single process that mounts everything — the
session/token-authenticated client API (`/api/*`), the WebSocket streaming
endpoint, the OAuth login flow, the admin panel, the full web client SPA,
*and* the ActivityPub federation surface — on one listener. Deployed
as-is, all of that is reachable from the public internet, when in practice
a legitimate logged-in user is fine going through an internal network
(Tailscale + Caddy here), and a federated server only ever needs a small,
well-defined slice of routes.

This project enforces that split at the network edge, since Misskey itself
can't be changed (it's distributed AGPL-3.0-only; we run the official
image unmodified). The approach is directly inspired by
[nananek/sakurasato](https://github.com/nananek/sakurasato), a solo-operator
ActivityPub server that bakes the same idea into its own router — its
public listener registers *only* federation routes, with everything
requiring authentication served from an entirely separate local socket.
Misskey isn't built that way, so this proxy exists to impose the same
shape from the outside.

The full route table — every path this proxy allows through, and why, with
citations into Misskey's own source — is in [`docs/routes.md`](docs/routes.md).

## Design

- **Pure allowlist, no business logic.** The proxy does not parse, join,
  reshape, or cache anything Misskey returns. It matches a request against
  a static route table and either forwards it — same method, same raw body
  (this matters for `/inbox`'s HTTP Signature `Digest`), and the caller's
  headers except the connection-specific and caller-asserted ones removed in
  [`src/headers.rs`](src/headers.rs) — or returns 404. The only local public
  content is the informational page at `/` and its two assets: the Misskey
  wordmark and the instance icon linked from that page as its favicon.
- **A few narrow exceptions**:
  - Three paths (`/notes/:note`, `/users/:user`, `/@:acct`) serve either
    an ActivityPub JSON object or a full HTML page from Misskey, chosen by
    the `Accept` header. This proxy rewrites that header to
    `application/activity+json` on those three paths, so the HTML variant
    is never reachable from the public internet and every non-browser
    caller — a federated server, a crawler, a link-preview fetcher — gets
    AP JSON.
    Misskey's client-only feed twins of the acct path (`/@user.rss`,
    `/@user.atom`, `/@user.json`, including percent-encoded spellings) are
    rejected outright: find-my-way routes them to the feeds before the
    ActivityPub route, regardless of `Accept`.
  - A browser that opens any ActivityPub or discovery route as a page
    (`Sec-Fetch-Dest: document`, `iframe` or `frame`) is sent to `/` with a
    `302` instead of being shown raw AP JSON: people only ever land on the
    landing page. Nothing but a browser sends that header, so federation is
    untouched; media (`/files/*`, `/proxy/*`, `/identicon/*`) is exempt,
    since browsers load it all the time. This is about what a person sees,
    not a security boundary.
  - `/files/*` and `/proxy/*` (media) redirect to the internal deployment
    instead of proxying bytes when the request's `Referer` looks internal
    — a bandwidth optimization, not a security boundary. It is scoped to
    those media routes only; a spoofed internal `Referer` on any other
    path still gets a plain 404. In the default `MEDIA_MODE=proxy`,
    `/files/*` is relayed to Misskey, but `/proxy/*?url=` is validated
    against `MEDIA_ALLOWED_PREFIXES` and the URL-schema rules and relayed
    only when allowed; otherwise it is a 404 that never reaches Misskey. An
    empty allowlist (the default) refuses every external `/proxy/*` request.
    With `MEDIA_MODE=redirect` these routes stop being a relay at all:
    nothing on them is ever forwarded to Misskey. An internal `Referer` is
    redirected to the internal deployment as before, `/proxy/*?url=` is
    redirected to the original URL when it falls under an allowed prefix
    (`MEDIA_ALLOWED_PREFIXES`) and is a 404 otherwise, and `/files/*` without
    an internal `Referer` is a 404. Every 302 and 404 that this layer answers
    itself carries `Cache-Control: no-store`, because the answer for one URL
    depends on the `Referer` and a shared cache in front must not keep it.
    See [`docs/routes.md`](docs/routes.md) for the rules.
- **No TLS in this process.** Put a TLS terminator (Caddy, Cloudflare
  Tunnel, ...) in front of it; this binary only ever speaks plain HTTP.
  It can accept that terminator's requests over a Unix socket rather than
  TCP (`LISTEN_ADDR=unix:...`), which lets the proxy container run with
  `network_mode: none` — the only things it can then reach are the two
  sockets it is handed.
- **Rust, AGPL-3.0.** The allowlist is necessarily derived from reading
  Misskey's own (AGPL-3.0-only) source — there's no clean-room public spec
  that fully determines it — so this project ships under the same license
  rather than claiming independence it doesn't have.

## Configuration

All via environment variables (see `src/config.rs`):

| Variable | Example | Meaning |
|---|---|---|
| `LISTEN_ADDR` | `0.0.0.0:8080`, `unix:/run/egress/egress.sock` | Where the proxy itself listens (plain HTTP). A `unix:` prefix listens on a Unix socket instead of TCP |
| `LISTEN_SOCKET_MODE` | `0666` (default) | Mode applied to that socket after `bind`; Unix form only |
| `MISSKEY_SOCKET` | `/run/misskey/misskey.sock` | Misskey's UDS |
| `INTERNAL_BASE_URL` | `https://misskey.your-tailnet.ts.net` | Redirect target for internal media callers. With `MEDIA_MODE=redirect` it is checked at startup: an `http(s)` origin only, no userinfo, query, fragment or path, and plain ASCII (write an IDN host as punycode). It is judged as written, and it must be in its normal form: `https://h/..`, `https://h:443`, `https://H`, `https://h:000443` and a host with an empty label (`https://.h`, `https://h..`) are refused |
| `INTERNAL_REFERER_SUFFIX` | `.your-tailnet.ts.net` | Hostname suffix that marks a `Referer` as internal. Required in both modes, and never empty or only dots: an empty suffix would make every `Referer` internal, and `.` every host written with a trailing dot, so the proxy refuses to start. Trimmed and lowercased when read, then only ASCII letters, digits, `-` and `.` are accepted (write an IDN in punycode) with no empty label (one `.` at each end is fine). With a leading dot it matches any host that ends with it; without one it matches that host and its subdomains, not `notyour-tailnet.ts.net` |
| `MEDIA_MODE` | `proxy` (default), `redirect` | `proxy` relays `/files/*` to Misskey and forwards `/proxy/*?url=` only when the URL is under `MEDIA_ALLOWED_PREFIXES` (validated first; refused locally otherwise; an internal `Referer` still gets the redirect). `redirect` never forwards either: `/proxy/*?url=` is redirected to an allowed original URL and `/files/*` is refused. See [Media mode](#media-mode). An unknown or empty value stops the proxy at startup |
| `MEDIA_ALLOWED_PREFIXES` | `https://misskey.example.com/files/,https://r2.example.net/` | Comma-separated `https://host[:port][/path-prefix]` entries that opt a `/proxy/*?url=` request in to being forwarded to Misskey in `proxy` mode or redirected to in `redirect` mode. Empty (the default) means every external `/proxy/*` request is a 404. An invalid entry stops the proxy at startup in either mode |
| `STATIC_DIR` | `/usr/local/share/misskey-egress-proxy` (default) | Directory containing optional `index.html`, `misskey.svg` and `icon.webp` overrides for the public landing page |

The image includes a default page at `/`. To replace it without rebuilding,
bind-mount a directory over `/usr/local/share/misskey-egress-proxy` (or set
`STATIC_DIR` to another mounted path). Each file may be omitted; a missing
`index.html`, `misskey.svg` or `icon.webp` falls back to the version bundled
into the binary.
The bundled wordmark is vendored from
[`packages/frontend/assets/misskey.svg`](https://github.com/misskey-dev/misskey/blob/develop/packages/frontend/assets/misskey.svg),
and the bundled icon is
[`packages/backend/assets/icons/512.png`](https://github.com/misskey-dev/misskey/blob/develop/packages/backend/assets/icons/512.png)
converted to WebP, both from the official Misskey repository.

`/assets/icon.webp` is referenced by the landing page as
`<link rel="icon">`. Misskey's instance-metadata fetcher discovers an
instance's icon from `/manifest.json`, the root HTML's `<link rel="icon">` (or
`apple-touch-icon`), or `/favicon.ico` — not from `/api/meta`. A gateway that
hides the client must still publish one of them. Without it, peers keep the
icon URL they stored earlier even after it stops resolving, and the broken
icon cannot be repaired from their side. Replace the bundled WebP with your
own instance icon (192–512 px, raster: Misskey fetches it through its
`preview.webp` media proxy) via `STATIC_DIR`.

See `docker-compose.yml` for a production reference layout.

### Media mode

`MEDIA_MODE=proxy` (the default) relays `/files/*` to Misskey and forwards
`/proxy/*?url=<URL>` only when `<URL>` is a plain `https://host[:port]/path`
under one of `MEDIA_ALLOWED_PREFIXES` and passes the same validation as in
`redirect` mode (no IP literals, no userinfo or parser-differential shapes,
path and port must match the allowed prefix). Any other `/proxy/*` request is
a `404` answered locally with `Cache-Control: no-store` and never reaches
Misskey; with `MEDIA_ALLOWED_PREFIXES` unset every external `/proxy/*` request
is refused. An internal `Referer` still gets the internal redirect in both
modes (including the operator's own UI calling `/proxy` over the tailnet).

`MEDIA_MODE=redirect` is for a deployment where something in front of this
proxy answers `/files/*`, and media that is hosted elsewhere (object storage,
a CDN) should be handed to the client instead of relayed. In that mode:

| Request | Result |
|---|---|
| Any `/files/*` or `/proxy/*` with an internal `Referer` | `302` to `INTERNAL_BASE_URL` + its own path and query (same as `proxy` mode) |
| `/proxy/*?url=<URL>` where `<URL>` is under an allowed prefix | `302` to that URL, normalised |
| `/proxy/*?url=<URL>` anywhere else, or malformed | `404` |
| `/files/*` without an internal `Referer` | `404` |

Example, with placeholder hosts:

```
MEDIA_MODE=redirect
INTERNAL_BASE_URL=https://misskey.your-tailnet.ts.net
INTERNAL_REFERER_SUFFIX=.your-tailnet.ts.net
MEDIA_ALLOWED_PREFIXES=https://misskey.example.com/files/,https://r2.example.net/
```

**Read these before turning it on:**

- **`/proxy` no longer processes anything.** It redirects to the original
  file, so Misskey's resizing, webp conversion and still-image variants
  (`static`, `avatar`, `emoji`, `preview`, `badge`) do not happen.
- **Objects behind `MEDIA_ALLOWED_PREFIXES` must be public-read, and signed
  URLs are not supported.** The `Location` is the parsed URL re-serialised,
  which can change a signature in the query, and redirecting to a URL that
  carries an expiring secret would put that secret in the response anyway.
- **On a shared S3 endpoint, name the bucket in the entry**
  (`https://s3.example.com/my-bucket/`). A host-only entry also allows every
  other tenant's bucket on that endpoint. Prefixes match on path-segment
  boundaries, so `/my-bucket/` does not allow `/my-bucket-evil/`. For your
  own domain, always include the `/files/` path.
- **A caller without an internal `Referer` cannot fetch `/files/*` from this
  proxy at all** (it is a `404`). That is meant to be answered by whatever
  sits in front; if that routing is ever wrong, `/files/*` fails loudly
  rather than reaching Misskey.
- **Only `https://` entries are accepted, and only exact host names**: no IP
  addresses, no wildcards, no trailing dot, and a port only in 1–65535 (`:0` is
  refused). A non-ASCII host is normalised to punycode and allowed as that, so
  write it in punycode: a look-alike character typed by mistake would allow a
  different host than the one intended.
- Requests it cannot vouch for are refused rather than repaired: the `url`
  must be a single, plain `https://host[:port]/path` value. The validation
  rules and why each exists are in [`docs/routes.md`](docs/routes.md).

One behaviour change applies to `proxy` mode as well: an internal-`Referer`
redirect is now only sent for a clean path, so a `/files/../x` with an
internal `Referer` is a `404` rather than a `302`. Relaying `/files/*` to
Misskey is untouched; `/proxy/*` is validated against
`MEDIA_ALLOWED_PREFIXES` as described above.

### Companion project: misskey-files-proxy

In the author's setup two projects share the media traffic. `/files/*` is
routed at the edge (cloudflared, `^/files`) to
[nananek/misskey-files-proxy](https://github.com/nananek/misskey-files-proxy)
(mfp), which answers `302` to Cloudflare R2 for files that have been migrated
and relays the rest to Misskey. Everything else, `/proxy/*` included, reaches
this proxy, which in `redirect` mode `302`s to the allowed original URL
(object storage, or the own domain's `/files/`, which the edge then hands to
mfp).

**The two are tightly coupled.** (1) The edge routing (`^/files` to mfp) is
assumed; without it this proxy's `/files/*` is a `404`. (2) The own-domain
`/files/` entry in `MEDIA_ALLOWED_PREFIXES` assumes mfp is what answers it.
(3) Neither calls the other at run time (mfp's `upstream` is Misskey itself,
not this proxy), so what mfp relays to Misskey for a `/files/:key` it does not
hold is out of this mode's control. (4) mfp is written for its author's
Misskey; it is not a general component.

This describes the author's configuration and is not something the proxy
checks: nothing in the code depends on it, and the behaviour above holds for
whatever values you put in `MEDIA_ALLOWED_PREFIXES`.

## Deployment notes

- **Timeouts and connection limits are the terminator's job.** This
  process has none of its own, by design — cloudflared/Caddy should
  provide request timeouts and concurrency limits. The one bound inside
  the proxy is the rejection drain: a rejected request reads at most
  1 MiB of its body, for at most 10s, before the 404/405 goes out
  (`src/reject.rs`).
- **Forwarding headers are stripped, not trusted.** The proxy removes
  `Forwarded`, `X-Forwarded-For`, `X-Forwarded-Host`, `X-Forwarded-Proto`,
  `X-Real-IP` and the connection-specific headers before relaying, so a
  caller cannot pick the `request.ip` or protocol Misskey's `trustProxy`
  would read, even behind a terminator that appends rather than replaces.
  The `/api/*` and sign-in rate limits that consume `request.ip` are
  unreachable through this proxy; anything that reaches Misskey outside it
  (the internal Caddy leg) still wants the terminator's own
  replace-don't-append setting.
- **Keep `allowedPrivateNetworks` unset in Misskey.** `/proxy/*` is no
  longer a public unvalidated relay: in both modes a `/proxy/*?url=`
  request without an internal `Referer` must name a URL under
  `MEDIA_ALLOWED_PREFIXES`, validated as a plain `https://` domain URL with
  no IP literals, userinfo or parser-differential shapes, and an empty
  allowlist refuses every such request locally. Misskey's own SSRF guard is
  still the second line of defence when `proxy` mode forwards an allowed URL
  to it, so keep it enabled too. With `MEDIA_MODE=redirect` `/proxy/*` is
  not even a media proxy: it never reaches Misskey and never fetches
  anything itself, it only redirects to the prefixes you allow.

## Image

CI publishes a built image to GHCR on every push to `main`, after every
test in `ci.yml` passes:

```sh
docker pull ghcr.io/nananek/misskey-egress-proxy:latest
```

Also tagged `sha-<commit>` for pinning to an exact build. Build locally
instead with `docker build .` (see `Dockerfile`) if you'd rather not pull.

## Testing

```sh
cargo test                          # allowlist / Accept-gate / redirect logic, no real Misskey needed
./tests/federation/run.sh misskey   # real Misskey <-> proxy <-> Misskey
./tests/federation/run.sh mitra     # real Mitra <-> proxy <-> Misskey (independent implementation)
./tests/federation/run.sh fedibird  # real Fedibird <-> proxy <-> Misskey (manual only, see below)
```

The federation tests are what actually matter: see
[`tests/federation/README.md`](tests/federation/README.md) for what each
one proves. `cargo test`, `misskey`, and `mitra` all run in CI
([`.github/workflows/ci.yml`](.github/workflows/ci.yml)) on every push/PR
to `main`, plus nightly to catch drift against the real images themselves.
`fedibird` has no prebuilt image and takes 30+ minutes to build from
source, so it's manual-only
([`.github/workflows/federation-fedibird.yml`](.github/workflows/federation-fedibird.yml)).
