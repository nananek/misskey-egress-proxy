// SPDX-FileCopyrightText: misskey-egress-proxy contributors
// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::config::{Config, MediaMode};
use crate::media_target::{AllowedPrefix, Reject, internal_location, original_location};
use crate::reject;

/// Decides what happens to a request for `/files/*` or `/proxy/*`.
///
/// **Internal callers, in both modes.** These paths serve potentially large
/// media bytes, and internal callers already have a shorter, faster path
/// directly to Misskey via the internal Caddy instance. So when a request's
/// `Referer` points at our own internal hostname, redirect there
/// (`INTERNAL_BASE_URL` plus the request's own path and query) instead of
/// relaying the bytes ourselves. This is a bandwidth optimisation, not a
/// security boundary: `Referer` is trivially spoofable, but spoofing it only
/// earns the caller a redirect to a host they can't reach anyway, since the
/// internal host is only reachable over Tailscale. The redirect target is
/// checked first ([`internal_location`]); a request whose path fails the
/// check is answered 404, which is the one way `MEDIA_MODE=proxy` differs
/// from what it did before this check existed.
///
/// **Everyone else**, by `MEDIA_MODE`:
///
/// - `proxy` (the default): `/files/*` is passed on to `forward`, which
///   relays it to Misskey unchanged. `/proxy/*?url=` is validated against
///   `MEDIA_ALLOWED_PREFIXES` ([`original_location`]) first: when the URL is
///   allowed (a plain `https://host[:port]/path` under an allowed prefix, no
///   IP literal, no userinfo or parser-differential shapes) the request is
///   forwarded to Misskey; otherwise it is refused with a 404 before Misskey
///   sees it. An empty allowlist refuses every external `/proxy/*` request.
/// - `redirect`: the request never reaches Misskey. `/proxy/*?url=` is
///   answered with a 302 to the original URL if it falls under
///   `MEDIA_ALLOWED_PREFIXES` ([`original_location`]) and 404 otherwise, and
///   `/files/*` is answered 404. A `/files/*` request only gets here without
///   an internal `Referer` when something in front of this proxy was meant to
///   answer it instead (the edge routing `/files` elsewhere); a 404 makes a
///   gap in that routing obvious immediately, and cannot name the internal
///   host to a caller that has no business knowing it.
///
/// Every refusal is a 404 that drains the request body first (see
/// `src/reject.rs`), and is logged at debug level as the rule that refused
/// it: never the `url` the caller supplied.
///
/// **Caching.** The same URL is answered differently depending on the
/// `Referer` (an internal one is sent to the internal host, anyone else gets
/// the original URL or a 404), and a shared cache in front of this proxy does
/// not know that. So every 302 and 404 produced here carries
/// `Cache-Control: no-store`; otherwise an internal `Location` (with the
/// internal host name in it) could be handed to an outsider, or an outsider's
/// 404 to the operator's own UI. What `forward` returns, and what any other
/// route returns, is left exactly as it was.
pub async fn redirect_media(
    State(config): State<Arc<Config>>,
    req: Request,
    next: Next,
) -> Response {
    if referer_is_internal(&req, &config) {
        return match internal_location(&config.internal_base_url, path_and_query(&req)) {
            Ok(location) => redirect_to(req, location).await,
            Err(rule) => refuse(req, "internal redirect", rule).await,
        };
    }

    match config.media_mode {
        MediaMode::Proxy => {
            if req.uri().path().starts_with("/proxy/")
                && let Err(rule) =
                    proxy_target_allowed(&config.media_allowed_prefixes, path_and_query(&req))
            {
                return refuse(req, "media proxy url", rule).await;
            }
            next.run(req).await
        }
        MediaMode::Redirect if req.uri().path().starts_with("/files/") => {
            tracing::debug!("/files/ request without an internal Referer refused in redirect mode");
            not_found(req).await
        }
        MediaMode::Redirect => {
            match original_location(&config.media_allowed_prefixes, path_and_query(&req)) {
                Ok(location) => redirect_to(req, location).await,
                Err(rule) => refuse(req, "original url", rule).await,
            }
        }
    }
}

/// Whether a `/proxy/*?url=` request may be handed to Misskey in `proxy`
/// mode. The URL rules are the same ones `redirect` mode applies before
/// putting the URL in a `Location`; only the outcome differs (forward instead
/// of redirect). This is what keeps the default mode from being an
/// unvalidated relay that depends on Misskey's SSRF guard.
fn proxy_target_allowed(allowed: &[AllowedPrefix], path_and_query: &str) -> Result<(), Reject> {
    original_location(allowed, path_and_query).map(|_| ())
}

/// The request-target's path and query, borrowed: `proxy` mode passes almost
/// every media request straight through, so nothing here may copy it.
fn path_and_query(req: &Request) -> &str {
    req.uri().path_and_query().map_or("/", |pq| pq.as_str())
}

fn referer_is_internal(req: &Request, config: &Config) -> bool {
    req.headers()
        .get(header::REFERER)
        .and_then(|v| v.to_str().ok())
        .and_then(|referer| url::Url::parse(referer).ok())
        .and_then(|url| url.host_str().map(|h| h.to_string()))
        .map(|host| host_is_internal(&host, &config.internal_referer_suffix))
        .unwrap_or(false)
}

/// Whether a `Referer`'s host falls under the internal suffix (already
/// trimmed and lowercased by `Config::from_env`, like the host).
///
/// - A suffix that starts with `.` (`.your-tailnet.ts.net`, the documented
///   form) matches any host that ends with it, as it always has.
/// - A suffix without the leading dot (`your-tailnet.ts.net`) matches that
///   host and the hosts under it, on a label boundary: `notyour-tailnet.ts.net`
///   is not internal.
/// - An empty suffix, or one of nothing but dots, never matches. `ends_with("")`
///   is true for every host and `ends_with(".")` for every host written with a
///   trailing dot. Startup refuses such a value, but this must not be the only
///   thing standing between a misconfiguration and `Referer`s counting as
///   internal.
fn host_is_internal(host: &str, suffix: &str) -> bool {
    if suffix.bytes().all(|b| b == b'.') {
        return false;
    }
    if suffix.starts_with('.') {
        return host.ends_with(suffix);
    }
    host.strip_suffix(suffix)
        .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
}

async fn refuse(req: Request, what: &str, rule: impl std::fmt::Debug) -> Response {
    tracing::debug!(?rule, "{what} refused");
    not_found(req).await
}

/// The 404 of this layer: `reject::not_found`, marked uncacheable.
async fn not_found(req: Request) -> Response {
    no_store(reject::not_found(req).await)
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// `location` has already been through `media_target`, so it is printable
/// ASCII and always a valid header value; the fallback keeps that from being
/// a panic or a 500 if it ever is not.
async fn redirect_to(req: Request, location: String) -> Response {
    let Ok(location) = HeaderValue::try_from(location) else {
        return not_found(req).await;
    };

    // A caller still writing a body would otherwise see the connection die
    // under it when this response closes the request; see `src/reject.rs`.
    reject::drain_body(req.into_body()).await;

    let mut response = StatusCode::FOUND.into_response();
    response.headers_mut().insert(header::LOCATION, location);
    no_store(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_target::parse_allowed_prefixes;

    #[test]
    fn an_empty_suffix_matches_no_host() {
        for host in ["", "example.com", "misskey.internal.example.ts.net"] {
            assert!(!host_is_internal(host, ""), "{host:?}");
        }
    }

    /// `.` is a dotted suffix that `ends_with` would match against every host
    /// written with a trailing dot.
    #[test]
    fn a_suffix_of_only_dots_matches_no_host() {
        for suffix in [".", "..", "..."] {
            for host in ["", "evil.example.", "evil.example..", "."] {
                assert!(!host_is_internal(host, suffix), "{suffix:?} {host:?}");
            }
        }
    }

    /// The documented form: matched as `ends_with`, exactly as before.
    #[test]
    fn a_dotted_suffix_matches_the_hosts_under_it() {
        let suffix = ".internal.example.ts.net";
        for (host, expected) in [
            ("misskey.internal.example.ts.net", true),
            ("a.b.internal.example.ts.net", true),
            // The bare name is not "under" a dotted suffix.
            ("internal.example.ts.net", false),
            ("notinternal.example.ts.net", false),
            ("internal.example.ts.net.evil.example", false),
            ("evil.example", false),
            ("", false),
        ] {
            assert_eq!(host_is_internal(host, suffix), expected, "{host:?}");
        }
    }

    #[test]
    fn a_suffix_without_a_dot_matches_the_host_and_its_subdomains_only() {
        let suffix = "internal.example.ts.net";
        for (host, expected) in [
            ("internal.example.ts.net", true),
            ("misskey.internal.example.ts.net", true),
            ("a.b.internal.example.ts.net", true),
            ("notinternal.example.ts.net", false),
            ("xinternal.example.ts.net", false),
            ("internal.example.ts.net.evil.example", false),
            ("example.ts.net", false),
            ("evil.example", false),
            ("", false),
        ] {
            assert_eq!(host_is_internal(host, suffix), expected, "{host:?}");
        }
    }

    // -- proxy-mode `/proxy/*?url=` opt-in (allowlist) ----------------------

    fn allowed() -> Vec<AllowedPrefix> {
        let raw = "https://s3.example.com/bucket/,https://r2.example.net/";
        parse_allowed_prefixes(Some(raw)).unwrap()
    }

    #[test]
    fn an_empty_allowlist_refuses_every_proxy_url_in_proxy_mode() {
        for target in [
            "/proxy/image.webp?url=https%3A%2F%2Fs3.example.com%2Fbucket%2Fa.png",
            "/proxy/image.webp?url=https%3A%2F%2Fexample.com%2Fa.png",
            "/proxy/somekey",
        ] {
            assert!(proxy_target_allowed(&[], target).is_err(), "{target:?}");
        }
    }

    #[test]
    fn proxy_mode_only_allows_urls_under_the_allowlist() {
        let allowed = allowed();
        for target in [
            "/proxy/image.webp?url=https%3A%2F%2Fs3.example.com%2Fbucket%2Fa.png",
            "/proxy/avatar.webp?url=https%3A%2F%2Fr2.example.net%2Fa.png&avatar=1",
        ] {
            assert_eq!(proxy_target_allowed(&allowed, target), Ok(()), "{target:?}");
        }
        for target in [
            // Other host / other port / path outside the prefix.
            "/proxy/image.webp?url=https%3A%2F%2Fevil.example%2Fa.png",
            "/proxy/image.webp?url=https%3A%2F%2Fs3.example.com%3A8443%2Fbucket%2Fa.png",
            "/proxy/image.webp?url=https%3A%2F%2Fs3.example.com%2Fother%2Fa.png",
            // Misskey's legacy path form carries no `url` parameter.
            "/proxy/s3.example.com/bucket/a.png",
        ] {
            assert!(
                proxy_target_allowed(&allowed, target).is_err(),
                "{target:?}"
            );
        }
    }

    #[test]
    fn proxy_mode_refuses_private_literals_and_other_unsafe_urls() {
        let allowed = allowed();
        for target in [
            // Literal loopback, link-local, private and metadata addresses.
            "/proxy/image.webp?url=http%3A%2F%2F127.0.0.1%3A8080%2F",
            "/proxy/image.webp?url=https%3A%2F%2F127.0.0.1%2F",
            "/proxy/image.webp?url=http%3A%2F%2F169.254.169.254%2Flatest%2Fmeta-data%2F",
            "/proxy/image.webp?url=https%3A%2F%2F10.0.0.1%2F",
            "/proxy/image.webp?url=https%3A%2F%2F100.64.0.1%2F",
            "/proxy/image.webp?url=https%3A%2F%2F%5B%3A%3A1%5D%2F",
            "/proxy/image.webp?url=https%3A%2F%2F%5Bfe80%3A%3A1%5D%2F",
            "/proxy/image.webp?url=https%3A%2F%2F%5B%3A%3Affff%3A127.0.0.1%5D%2F",
            // Numeric spellings that parsers turn into loopback IPv4.
            "/proxy/image.webp?url=https%3A%2F%2F2130706433%2F",
            "/proxy/image.webp?url=https%3A%2F%2F0x7f.1%2F",
            "/proxy/image.webp?url=https%3A%2F%2F0177.0.0.1%2F",
            // Non-https, localhost, userinfo and a dangerous port.
            "/proxy/image.webp?url=http%3A%2F%2Fs3.example.com%2Fbucket%2Fa.png",
            "/proxy/image.webp?url=https%3A%2F%2Flocalhost%2F",
            "/proxy/image.webp?url=https%3A%2F%2Fs3.example.com%40evil.example%2Fbucket%2Fa.png",
            "/proxy/image.webp?url=https%3A%2F%2Fs3.example.com%3A22%2Fbucket%2Fa.png",
            // Duplicate or wrongly named `url` parameters.
            "/proxy/image.webp?url=https%3A%2F%2Fs3.example.com%2Fbucket%2Fa.png&url=https%3A%2F%2Fevil.example%2Fa.png",
            "/proxy/image.webp?URL=https%3A%2F%2Fs3.example.com%2Fbucket%2Fa.png",
            "/proxy/image.webp",
        ] {
            assert!(
                proxy_target_allowed(&allowed, target).is_err(),
                "{target:?}"
            );
        }
    }
}
