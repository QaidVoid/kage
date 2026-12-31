//! SSRF guards shared by built-in tools and plugin HTTP helpers.
//!
//! The agent's HTTP-touching surfaces resolve a hostname to its IP set
//! before issuing any request and reject non-routable addresses
//! (loopback, private, link-local, multicast, documentation, etc.). This
//! refuses common SSRF attacks where a malicious URL points at internal
//! services like `http://169.254.169.254/`.
//!
//! [`check`] vets the caller-supplied URL up front for a clear error.
//! [`guarded_agent`] builds an HTTP agent that re-applies the same policy
//! to every DNS resolution, so redirect hops and rebinding DNS answers
//! cannot reach a non-routable address either.

use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::time::{Duration, Instant};

use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};

use crate::ToolError;

/// Build a ureq agent from `config` whose every DNS lookup (the first
/// dial and each redirect hop) goes through [`is_unsafe`], so only
/// routable addresses can ever be dialed.
///
/// A refused hop fails the request with a
/// [`std::io::ErrorKind::PermissionDenied`] I/O error.
#[must_use]
pub fn guarded_agent(config: ureq::config::Config) -> ureq::Agent {
    ureq::Agent::with_parts(config, DefaultConnector::new(), SsrfResolver::default())
}

/// Like [`guarded_agent`], but lets loopback through, so a local server
/// stays reachable while every other non-routable address is still
/// refused at every DNS resolution and redirect hop.
#[must_use]
pub fn guarded_agent_allowing_loopback(config: ureq::config::Config) -> ureq::Agent {
    let resolver = SsrfResolver {
        allow_loopback: true,
        ..SsrfResolver::default()
    };
    ureq::Agent::with_parts(config, DefaultConnector::new(), resolver)
}

/// Like [`guarded_agent`], but also lets `allowed` through so tests can
/// serve from a loopback listener while every other address stays vetted.
#[cfg(test)]
pub(crate) fn guarded_agent_allowing(
    config: ureq::config::Config,
    allowed: SocketAddr,
) -> ureq::Agent {
    let resolver = SsrfResolver {
        inner: DefaultResolver::default(),
        allowed: Some(allowed),
        ..SsrfResolver::default()
    };
    ureq::Agent::with_parts(config, DefaultConnector::new(), resolver)
}

/// Wraps ureq's [`DefaultResolver`] to enforce the SSRF policy at
/// resolution time, so the transport only ever sees vetted addresses.
#[derive(Debug, Default)]
struct SsrfResolver {
    inner: DefaultResolver,
    allowed: Option<SocketAddr>,
    allow_loopback: bool,
}

impl Resolver for SsrfResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let addrs = self.inner.resolve(uri, config, timeout)?;
        let refused = addrs.iter().any(|addr| {
            let permitted =
                Some(*addr) == self.allowed || (self.allow_loopback && addr.ip().is_loopback());
            is_unsafe(&addr.ip()) && !permitted
        });
        if refused {
            return Err(ureq::Error::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("ssrf guard: refusing {uri}, it resolves to a non-routable address"),
            )));
        }
        Ok(addrs)
    }
}

/// Resolve `url` and reject if any returned address is non-routable.
///
/// `url` must already have a parsed scheme; this function only looks at
/// the host and port. It performs DNS resolution synchronously.
pub fn check(url: &url::Url) -> Result<(), ToolError> {
    check_allowing(url, |_| false)
}

/// [`check`] with an exception: an address `allow` accepts passes even
/// when [`is_unsafe`] calls it non-routable. OAuth discovery allows
/// loopback this way, so local dev servers keep working while every
/// other non-routable address stays refused.
pub fn check_allowing(url: &url::Url, allow: impl Fn(&IpAddr) -> bool) -> Result<(), ToolError> {
    let host = url
        .host_str()
        .ok_or_else(|| ToolError::InvalidInput("url has no host".into()))?;
    let port = url.port_or_known_default().unwrap_or(0);
    // An IPv6 literal arrives bracketed (`[::1]`); the brackets are URI
    // syntax, not part of the address, and the resolver rejects them.
    // Strip one pair before resolving. Policy is unchanged: the
    // resolved address still goes through `is_unsafe` below.
    let dial_host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let addrs: Vec<_> = (dial_host, port)
        .to_socket_addrs()
        .map_err(|e| ToolError::Other(format!("dns resolve failed for {host}: {e}")))?
        .collect();
    if addrs.is_empty() {
        return Err(ToolError::Other(format!("no DNS records for {host}")));
    }
    for addr in addrs {
        if is_unsafe(&addr.ip()) && !allow(&addr.ip()) {
            return Err(ToolError::InvalidInput(format!(
                "refusing to fetch {host}: resolved to non-routable address {}",
                addr.ip()
            )));
        }
    }
    Ok(())
}

/// An agent for `url` under the operator's egress proxy, when the
/// environment names one.
///
/// With no proxy, `url` is vetted by [`check`] and the agent resolves
/// through the SSRF guard. With one, the proxy dials by name on its own
/// side, so the target is never resolved locally: the only vet left is
/// the literal form (see [`vet_proxied`]), and the proxy's egress policy
/// is the boundary. A host the operator exempted through `NO_PROXY`
/// rides past the vet.
///
/// A proxied agent does not follow redirects. A redirect target would
/// not have been vetted, so the 3xx response is returned to the caller.
pub fn agent_for(
    config: ureq::config::ConfigBuilder<ureq::typestate::AgentScope>,
    url: &url::Url,
    proxy: Option<ureq::Proxy>,
) -> Result<ureq::Agent, ToolError> {
    let Some(proxy) = proxy else {
        check(url)?;
        return Ok(guarded_agent(config.build()));
    };
    vet_proxy_target(url, &proxy)?;
    let config = config.proxy(Some(proxy)).max_redirects(0).build();
    Ok(ureq::Agent::with_parts(
        config,
        DefaultConnector::new(),
        DefaultResolver::default(),
    ))
}

/// [`agent_for`], also returning the proxy in use so callers can follow
/// proxy-backed redirects with [`get`] and vet each new target.
pub fn agent_and_proxy(
    config: ureq::config::ConfigBuilder<ureq::typestate::AgentScope>,
    url: &url::Url,
    proxy: Option<ureq::Proxy>,
) -> Result<(ureq::Agent, Option<ureq::Proxy>), ToolError> {
    let Some(proxy) = proxy else {
        check(url)?;
        return Ok((guarded_agent(config.build()), None));
    };
    vet_proxy_target(url, &proxy)?;
    let config = config.proxy(Some(proxy.clone())).max_redirects(0).build();
    Ok((
        ureq::Agent::with_parts(config, DefaultConnector::new(), DefaultResolver::default()),
        Some(proxy),
    ))
}

fn vet_proxy_target(url: &url::Url, proxy: &ureq::Proxy) -> Result<(), ToolError> {
    let uri: ureq::http::Uri = url
        .as_str()
        .parse()
        .map_err(|e| ToolError::InvalidInput(format!("invalid url: {e}")))?;
    if !proxy.is_no_proxy(&uri) {
        vet_proxied(url)?;
    }
    Ok(())
}

/// [`agent_for`] with the proxy read from the environment.
pub fn agent_for_url(
    config: ureq::config::ConfigBuilder<ureq::typestate::AgentScope>,
    url: &url::Url,
) -> Result<ureq::Agent, ToolError> {
    agent_for(config, url, ureq::Proxy::try_from_env())
}

/// [`agent_and_proxy`] with the proxy read from the environment.
pub fn agent_and_proxy_for_url(
    config: ureq::config::ConfigBuilder<ureq::typestate::AgentScope>,
    url: &url::Url,
) -> Result<(ureq::Agent, Option<ureq::Proxy>), ToolError> {
    agent_and_proxy(config, url, ureq::Proxy::try_from_env())
}

/// Send a GET for `url` and follow every redirect.
///
/// Every hop is requested here, one at a time, and vetted before it is
/// sent: with a proxy each target goes through [`vet_proxied`] unless
/// the operator exempted it through `NO_PROXY`, and without one the
/// guarded resolver vets the address at connect time. `timeout` bounds
/// the whole chain, not each hop, and `max_redirects` caps the chain.
///
/// `authorization` and `cookie` are dropped on every redirect. A
/// cross-origin redirect also drops every other caller header except
/// `user-agent` and `accept`, so a provider key cannot follow a
/// redirect to another host.
///
/// # Errors
///
/// The transport error ureq reports, including
/// [`ureq::Error::TooManyRedirects`] and a
/// [`std::io::ErrorKind::PermissionDenied`] I/O error for a refused
/// redirect target.
pub fn get(
    agent: &ureq::Agent,
    proxy: Option<&ureq::Proxy>,
    url: &url::Url,
    headers: &[(&str, &str)],
    timeout: Duration,
    max_redirects: u32,
) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
    chase(agent, proxy, url, headers, timeout, max_redirects, |_| {
        false
    })
    .map(|(response, _)| response)
}

/// [`get`], following only the redirects that stay on the host of `url`.
/// One that leaves it is not requested: its response comes back with the
/// address it leads to.
///
/// # Errors
///
/// As [`get`].
pub fn get_on_host(
    agent: &ureq::Agent,
    proxy: Option<&ureq::Proxy>,
    url: &url::Url,
    headers: &[(&str, &str)],
    timeout: Duration,
    max_redirects: u32,
) -> Result<(ureq::http::Response<ureq::Body>, Option<url::Url>), ureq::Error> {
    chase(agent, proxy, url, headers, timeout, max_redirects, |next| {
        next.host() != url.host()
    })
}

/// Requests `url` and the redirects from it, up to one that `leaves`
/// refuses to follow.
fn chase(
    agent: &ureq::Agent,
    proxy: Option<&ureq::Proxy>,
    url: &url::Url,
    headers: &[(&str, &str)],
    timeout: Duration,
    max_redirects: u32,
    leaves: impl Fn(&url::Url) -> bool,
) -> Result<(ureq::http::Response<ureq::Body>, Option<url::Url>), ureq::Error> {
    let Some(deadline) = Instant::now().checked_add(timeout) else {
        return Err(ureq::Error::Timeout(ureq::Timeout::Global));
    };
    let mut current = url.clone();
    let mut headers = headers.to_vec();
    let mut redirects = 0u32;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ureq::Error::Timeout(ureq::Timeout::Global));
        }
        let mut request = agent.get(current.as_str());
        for (name, value) in &headers {
            request = request.header(*name, *value);
        }
        let request = request
            .config()
            .timeout_global(Some(remaining))
            .max_redirects(0)
            .build();
        let response = request.call()?;

        if max_redirects == 0
            || !response.status().is_redirection()
            || response.status().as_u16() == 304
        {
            return Ok((response, None));
        }
        if redirects >= max_redirects {
            return Err(ureq::Error::TooManyRedirects);
        }
        let location = response
            .headers()
            .get("location")
            .and_then(|value| value.to_str().ok())
            .ok_or(ureq::Error::RedirectFailed)?;
        let next = current
            .join(location)
            .map_err(|_| ureq::Error::RedirectFailed)?;
        if !matches!(next.scheme(), "http" | "https") {
            return Err(ureq::Error::RedirectFailed);
        }
        if leaves(&next) {
            return Ok((response, Some(next)));
        }
        if let Some(proxy) = proxy {
            let uri: ureq::http::Uri = next
                .as_str()
                .parse()
                .map_err(|_| ureq::Error::RedirectFailed)?;
            if !proxy.is_no_proxy(&uri) {
                vet_proxied(&next).map_err(|e| {
                    ureq::Error::Io(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        e.to_string(),
                    ))
                })?;
            }
        }
        let same_origin = current.origin() == next.origin();
        headers.retain(|(name, _)| {
            if name.eq_ignore_ascii_case("authorization") || name.eq_ignore_ascii_case("cookie") {
                return false;
            }
            same_origin
                || name.eq_ignore_ascii_case("user-agent")
                || name.eq_ignore_ascii_case("accept")
        });
        redirects += 1;
        current = next;
    }
}

/// The DNS-free vet of a proxied target: the proxy resolves the name on
/// its own side, so the check is over the literal form only. An IP
/// naming a non-routable range, or the loopback name, is refused even
/// through the proxy; anything else rides the operator's egress policy.
pub fn vet_proxied(url: &url::Url) -> Result<(), ToolError> {
    let host = url
        .host_str()
        .ok_or_else(|| ToolError::InvalidInput("url has no host".into()))?;
    let literal = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = literal.parse::<std::net::IpAddr>()
        && is_unsafe(&ip)
    {
        return Err(ToolError::InvalidInput(format!(
            "refusing to fetch {host}: a proxied request must not name a non-routable address"
        )));
    }
    if host.eq_ignore_ascii_case("localhost") {
        return Err(ToolError::InvalidInput(
            "refusing to fetch localhost: a proxied request must not name the proxy's own loopback"
                .into(),
        ));
    }
    Ok(())
}

/// True if `ip` is non-routable (loopback, private, multicast, etc.).
#[must_use]
pub fn is_unsafe(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_multicast()
                // This network 0.0.0.0/8: dialing 0.x commonly lands
                // on loopback.
                || o[0] == 0
                // CGNAT 100.64.0.0/10 (Tailscale and friends).
                || (o[0] == 100 && (64..=127).contains(&o[1]))
                // IETF protocol assignments 192.0.0.0/24.
                || o[0..3] == [192, 0, 0]
                // Benchmarking 198.18.0.0/15.
                || (o[0] == 198 && (18..=19).contains(&o[1]))
                // Reserved 240.0.0.0/4.
                || o[0] >= 240
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
                return true;
            }
            let segs = v6.segments();
            // Unique local fc00::/7
            if segs[0] & 0xfe00 == 0xfc00 {
                return true;
            }
            // Link-local fe80::/10
            if segs[0] & 0xffc0 == 0xfe80 {
                return true;
            }
            // Documentation 2001:db8::/32.
            if segs[0] == 0x2001 && segs[1] == 0x0db8 {
                return true;
            }
            // Discard-only 100::/64.
            if segs[0] == 0x0100 && segs[1..4] == [0, 0, 0] {
                return true;
            }
            // 6to4 2002::/16 carries an IPv4 address in segs[1..3];
            // vet it by the IPv4 rules like the embedded forms below.
            if segs[0] == 0x2002 {
                let v4 = std::net::Ipv4Addr::new(
                    (segs[1] >> 8) as u8,
                    (segs[1] & 0xff) as u8,
                    (segs[2] >> 8) as u8,
                    (segs[2] & 0xff) as u8,
                );
                return is_unsafe(&IpAddr::V4(v4));
            }
            // Teredo 2001:0000::/32; never a legitimate fetch target.
            if segs[0] == 0x2001 && segs[1] == 0 {
                return true;
            }
            // IPv4-mapped ::ffff:0:0/96, NAT64 64:ff9b::/96, and the
            // deprecated IPv4-compatible ::/96 all carry an IPv4
            // address in their last 32 bits; vet it by the IPv4 rules.
            let mapped = segs[0..6] == [0, 0, 0, 0, 0, 0xffff];
            let nat64 = segs[0..6] == [0x64, 0xff9b, 0, 0, 0, 0];
            let compatible = segs[0..6] == [0, 0, 0, 0, 0, 0];
            if mapped || nat64 || compatible {
                return is_unsafe(&IpAddr::V4(embedded_v4(segs)));
            }
            false
        }
    }
}

/// The IPv4 address embedded in the last 32 bits of `segs`.
fn embedded_v4(segs: [u16; 8]) -> std::net::Ipv4Addr {
    std::net::Ipv4Addr::new(
        (segs[6] >> 8) as u8,
        (segs[6] & 0xff) as u8,
        (segs[7] >> 8) as u8,
        (segs[7] & 0xff) as u8,
    )
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read as _, Write as _};
    use std::net::{Ipv4Addr, Ipv6Addr, TcpListener};
    use std::sync::{Arc, Mutex};

    use super::*;

    fn read_head(reader: &mut BufReader<std::net::TcpStream>) -> Option<String> {
        let mut head = String::new();
        if reader.read_line(&mut head).is_err() {
            return None;
        }
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => return None,
                Ok(n) if n <= 2 => return Some(head),
                Ok(_) => head.push_str(&line),
            }
        }
    }

    fn serve_proxy(
        responses: Vec<String>,
    ) -> (
        SocketAddr,
        Arc<Mutex<Vec<String>>>,
        std::thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let handle = std::thread::spawn(move || {
            for response in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let Some(connect) = read_head(&mut reader) else {
                    return;
                };
                log.lock().unwrap().push(connect);
                if stream
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .is_err()
                {
                    return;
                }
                let Some(request) = read_head(&mut reader) else {
                    return;
                };
                log.lock().unwrap().push(request);
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (addr, seen, handle)
    }

    fn redirect_response(location: &str) -> String {
        format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\
             Connection: close\r\n\r\n"
        )
    }

    fn ok_response(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn proxy_agent(url: &url::Url, addr: SocketAddr) -> (ureq::Agent, ureq::Proxy) {
        let proxy = ureq::Proxy::new(&format!("http://{addr}")).unwrap();
        let (agent, _) = agent_and_proxy(
            ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(5))),
            url,
            Some(proxy.clone()),
        )
        .unwrap();
        (agent, proxy)
    }

    fn serve_one(response: String) -> (SocketAddr, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let _ = read_head(&mut reader);
            let _ = stream.write_all(response.as_bytes());
        });
        (addr, handle)
    }

    fn serve_capturing(
        response: String,
    ) -> (
        SocketAddr,
        Arc<Mutex<Vec<String>>>,
        std::thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let handle = std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            if let Some(head) = read_head(&mut reader) {
                log.lock().unwrap().push(head);
            }
            let _ = stream.write_all(response.as_bytes());
        });
        (addr, seen, handle)
    }

    #[test]
    fn a_proxied_redirect_to_a_forbidden_literal_is_refused() {
        let (addr, seen, handle) =
            serve_proxy(vec![redirect_response("http://127.0.0.1:9/private")]);
        let url = url::Url::parse("http://example.com/start").unwrap();
        let (agent, proxy) = proxy_agent(&url, addr);

        let err = get(&agent, Some(&proxy), &url, &[], Duration::from_secs(5), 5).unwrap_err();

        let ureq::Error::Io(io) = &err else {
            panic!("{err:?}");
        };
        assert_eq!(io.kind(), std::io::ErrorKind::PermissionDenied);
        handle.join().unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(seen[0].contains("example.com"), "{seen:?}");
        assert!(
            !seen.iter().any(|line| line.contains("127.0.0.1")),
            "{seen:?}"
        );
    }

    #[test]
    fn a_proxied_forbidden_literal_is_refused_before_the_proxy() {
        let (addr, seen, handle) = serve_proxy(Vec::new());
        let url = url::Url::parse("http://127.0.0.1:9/private").unwrap();
        let proxy = ureq::Proxy::new(&format!("http://{addr}")).unwrap();

        let err = agent_and_proxy(
            ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(5))),
            &url,
            Some(proxy),
        )
        .unwrap_err();

        assert!(err.to_string().contains("non-routable"), "{err}");
        handle.join().unwrap();
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn a_proxied_redirect_to_an_allowed_target_is_followed() {
        let (addr, seen, handle) = serve_proxy(vec![
            redirect_response("http://example.com/final"),
            ok_response("done"),
        ]);
        let url = url::Url::parse("http://example.com/start").unwrap();
        let (agent, proxy) = proxy_agent(&url, addr);

        let response = get(&agent, Some(&proxy), &url, &[], Duration::from_secs(5), 5).unwrap();

        assert_eq!(response.status().as_u16(), 200);
        let mut body = String::new();
        response
            .into_body()
            .into_reader()
            .read_to_string(&mut body)
            .unwrap();
        assert_eq!(body, "done");
        handle.join().unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 4, "{seen:?}");
        assert!(seen.iter().any(|line| line.contains("/final")), "{seen:?}");
    }

    #[test]
    fn a_proxied_redirect_drops_authorization_and_cookie() {
        let (addr, seen, handle) = serve_proxy(vec![
            redirect_response("http://example.com/final"),
            ok_response("done"),
        ]);
        let url = url::Url::parse("http://example.com/start").unwrap();
        let (agent, proxy) = proxy_agent(&url, addr);
        let headers = [
            ("authorization", "Bearer secret"),
            ("cookie", "session=1"),
            ("x-keep", "yes"),
        ];

        get(
            &agent,
            Some(&proxy),
            &url,
            &headers,
            Duration::from_secs(5),
            5,
        )
        .unwrap();

        handle.join().unwrap();
        let seen = seen.lock().unwrap();
        let first = seen[1].to_ascii_lowercase();
        assert!(first.contains("authorization: bearer secret"), "{seen:?}");
        assert!(first.contains("cookie: session=1"), "{seen:?}");
        let redirected = seen[3].to_ascii_lowercase();
        assert!(!redirected.contains("authorization"), "{seen:?}");
        assert!(!redirected.contains("cookie"), "{seen:?}");
        assert!(redirected.contains("x-keep: yes"), "{seen:?}");
    }

    #[test]
    fn a_proxied_cross_origin_redirect_drops_custom_secret_headers() {
        let (addr, seen, handle) = serve_proxy(vec![
            redirect_response("http://other.example/final"),
            ok_response("done"),
        ]);
        let url = url::Url::parse("http://example.com/start").unwrap();
        let (agent, proxy) = proxy_agent(&url, addr);
        let headers = [
            ("x-subscription-token", "secret"),
            ("accept", "application/json"),
            ("user-agent", "test"),
        ];

        get(
            &agent,
            Some(&proxy),
            &url,
            &headers,
            Duration::from_secs(5),
            5,
        )
        .unwrap();

        handle.join().unwrap();
        let seen = seen.lock().unwrap();
        let redirected = seen[3].to_ascii_lowercase();
        assert!(!redirected.contains("x-subscription-token"), "{seen:?}");
        assert!(redirected.contains("accept: application/json"), "{seen:?}");
        assert!(redirected.contains("user-agent: test"), "{seen:?}");
    }

    #[test]
    fn a_direct_cross_origin_redirect_drops_custom_secret_headers() {
        let (final_addr, seen, final_handle) = serve_capturing(ok_response("done"));
        let (start_addr, start_handle) =
            serve_one(redirect_response(&format!("http://{final_addr}/final")));
        let url = url::Url::parse(&format!("http://{start_addr}/start")).unwrap();
        let agent = guarded_agent_allowing_loopback(
            ureq::Agent::config_builder()
                .timeout_global(Some(Duration::from_secs(5)))
                .build(),
        );
        let headers = [
            ("authorization", "Bearer secret"),
            ("cookie", "session=1"),
            ("x-subscription-token", "secret"),
            ("accept", "application/json"),
        ];

        let response = get(&agent, None, &url, &headers, Duration::from_secs(5), 5).unwrap();

        assert_eq!(response.status().as_u16(), 200);
        start_handle.join().unwrap();
        final_handle.join().unwrap();
        let seen = seen.lock().unwrap();
        let head = seen[0].to_ascii_lowercase();
        assert!(!head.contains("authorization"), "{seen:?}");
        assert!(!head.contains("cookie"), "{seen:?}");
        assert!(!head.contains("x-subscription-token"), "{seen:?}");
        assert!(head.contains("accept: application/json"), "{seen:?}");
    }

    #[test]
    fn a_proxied_redirect_chain_stops_at_the_cap() {
        let (addr, seen, handle) = serve_proxy(vec![
            redirect_response("http://example.com/two"),
            redirect_response("http://example.com/three"),
        ]);
        let url = url::Url::parse("http://example.com/one").unwrap();
        let (agent, proxy) = proxy_agent(&url, addr);

        let err = get(&agent, Some(&proxy), &url, &[], Duration::from_secs(5), 1).unwrap_err();

        assert!(matches!(err, ureq::Error::TooManyRedirects), "{err:?}");
        handle.join().unwrap();
        assert_eq!(seen.lock().unwrap().len(), 4);
    }

    #[test]
    fn loopback_v4_is_unsafe() {
        assert!(is_unsafe(&IpAddr::V4(Ipv4Addr::LOCALHOST)));
    }

    #[test]
    fn private_v4_is_unsafe() {
        assert!(is_unsafe(&IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))));
        assert!(is_unsafe(&IpAddr::V4(Ipv4Addr::new(192, 168, 0, 1))));
        assert!(is_unsafe(&IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1))));
    }

    #[test]
    fn link_local_v4_is_unsafe() {
        assert!(is_unsafe(&IpAddr::V4(Ipv4Addr::new(169, 254, 0, 1))));
    }

    #[test]
    fn public_v4_is_safe() {
        assert!(!is_unsafe(&IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
        assert!(!is_unsafe(&IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
    }

    #[test]
    fn loopback_v6_is_unsafe() {
        assert!(is_unsafe(&IpAddr::V6(Ipv6Addr::LOCALHOST)));
    }

    #[test]
    fn bracketed_global_ipv6_literal_passes_check() {
        let url =
            url::Url::parse("http://[2400:1a00:5b2f:6cb2:869e:56ff:fe03:2b71]:18080/x").unwrap();
        assert!(check(&url).is_ok());
    }

    #[test]
    fn bracketed_loopback_ipv6_literal_stays_refused() {
        let url = url::Url::parse("http://[::1]:18080/x").unwrap();
        assert!(check(&url).is_err());
    }

    #[test]
    fn ssrf_resolver_refuses_disallowed_addrs() {
        let resolver = SsrfResolver::default();
        let config = ureq::config::Config::default();
        let timeout = NextTimeout {
            after: ureq::unversioned::transport::time::Duration::from_secs(2),
            reason: ureq::Timeout::Resolve,
        };
        let resolve = |uri: &'static str| {
            Resolver::resolve(&resolver, &uri.parse().unwrap(), &config, timeout)
        };

        let addrs = resolve("http://1.1.1.1/x").unwrap();
        assert!(addrs.iter().any(|a| a.ip() == IpAddr::from([1, 1, 1, 1])));

        for uri in [
            "http://127.0.0.1/x",
            "http://10.0.0.1/x",
            "http://169.254.169.254/x",
            "http://[::1]/x",
        ] {
            let err = resolve(uri).unwrap_err();
            let ureq::Error::Io(io) = &err else {
                panic!("{uri}: {err:?}");
            };
            assert_eq!(io.kind(), std::io::ErrorKind::PermissionDenied, "{uri}");
            assert!(io.to_string().contains("ssrf guard"), "{uri}: {io}");
        }
    }

    #[test]
    fn documentation_and_discard_only_v6_are_unsafe() {
        // Documentation 2001:db8::/32.
        assert!(is_unsafe(&IpAddr::V6(Ipv6Addr::new(
            0x2001, 0x0db8, 0, 0, 0, 0, 0, 1
        ))));
        assert!(
            check(&url::Url::parse("https://[2001:db8::1]/x").unwrap()).is_err(),
            "a documentation address must be refused"
        );
        // The neighbours outside the range stay safe.
        assert!(!is_unsafe(&IpAddr::V6(Ipv6Addr::new(
            0x2001, 0x0db7, 0, 0, 0, 0, 0, 1
        ))));
        assert!(!is_unsafe(&IpAddr::V6(Ipv6Addr::new(
            0x2001, 0x0db9, 0, 0, 0, 0, 0, 1
        ))));
        // Discard-only 100::/64.
        assert!(is_unsafe(&IpAddr::V6(Ipv6Addr::new(
            0x0100, 0, 0, 0, 0, 0, 0, 1
        ))));
        // Just outside 100::/64 the address is a normal global one.
        assert!(!is_unsafe(&IpAddr::V6(Ipv6Addr::new(
            0x0100, 0, 0, 1, 0, 0, 0, 1
        ))));
    }

    #[test]
    fn check_allowing_spares_only_the_allowed_addresses() {
        let loopback = url::Url::parse("http://127.0.0.1:18080/x").unwrap();
        assert!(check(&loopback).is_err());
        assert!(
            check_allowing(&loopback, std::net::IpAddr::is_loopback).is_ok(),
            "the loopback exception must let a dev server through"
        );
        let private = url::Url::parse("https://10.0.0.1/x").unwrap();
        assert!(check_allowing(&private, std::net::IpAddr::is_loopback).is_err());
        let public = url::Url::parse("https://1.1.1.1/x").unwrap();
        assert!(check_allowing(&public, std::net::IpAddr::is_loopback).is_ok());
    }

    #[test]
    fn unique_local_v6_is_unsafe() {
        assert!(is_unsafe(&IpAddr::V6(Ipv6Addr::new(
            0xfd00, 0, 0, 0, 0, 0, 0, 1
        ))));
    }

    #[test]
    fn shared_and_reserved_v4_ranges_are_unsafe() {
        // CGNAT 100.64.0.0/10.
        assert!(is_unsafe(&IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        assert!(is_unsafe(&IpAddr::V4(Ipv4Addr::new(100, 127, 255, 254))));
        assert!(!is_unsafe(&IpAddr::V4(Ipv4Addr::new(100, 63, 255, 254))));
        assert!(!is_unsafe(&IpAddr::V4(Ipv4Addr::new(100, 128, 0, 1))));
        // Benchmarking 198.18.0.0/15.
        assert!(is_unsafe(&IpAddr::V4(Ipv4Addr::new(198, 18, 0, 1))));
        assert!(is_unsafe(&IpAddr::V4(Ipv4Addr::new(198, 19, 255, 254))));
        assert!(!is_unsafe(&IpAddr::V4(Ipv4Addr::new(198, 20, 0, 1))));
        // IETF protocol assignments 192.0.0.0/24.
        assert!(is_unsafe(&IpAddr::V4(Ipv4Addr::new(192, 0, 0, 9))));
        assert!(!is_unsafe(&IpAddr::V4(Ipv4Addr::new(192, 0, 1, 1))));
        // Reserved 240.0.0.0/4.
        assert!(is_unsafe(&IpAddr::V4(Ipv4Addr::new(240, 0, 0, 1))));
        assert!(is_unsafe(&IpAddr::V4(Ipv4Addr::new(254, 1, 2, 3))));
        // This network 0.0.0.0/8.
        assert!(is_unsafe(&IpAddr::V4(Ipv4Addr::new(0, 1, 2, 3))));
    }

    #[test]
    fn ipv4_embedded_v6_forms_are_vetted_by_the_ipv4_rules() {
        // NAT64 64:ff9b::/96.
        assert!(is_unsafe(&IpAddr::V6(Ipv6Addr::new(
            0x64, 0xff9b, 0, 0, 0, 0, 0x7f00, 1
        ))));
        assert!(is_unsafe(&IpAddr::V6(Ipv6Addr::new(
            0x64, 0xff9b, 0, 0, 0, 0, 0x0a00, 1
        ))));
        assert!(!is_unsafe(&IpAddr::V6(Ipv6Addr::new(
            0x64, 0xff9b, 0, 0, 0, 0, 0x0808, 0x0808
        ))));
        // Deprecated IPv4-compatible ::/96.
        assert!(is_unsafe(&IpAddr::V6(Ipv6Addr::new(
            0, 0, 0, 0, 0, 0, 0x0a00, 1
        ))));
        // A global address outside the embedded forms stays safe.
        assert!(!is_unsafe(&IpAddr::V6(Ipv6Addr::new(
            0x2606, 0x4700, 0, 0, 0, 0, 0x6810, 0x85e3
        ))));
    }

    #[test]
    fn six_to_four_and_teredo_embeddings_are_vetted() {
        // 6to4 2002::/16 wrapping 127.0.0.1 and 10.0.0.1.
        assert!(is_unsafe(&IpAddr::V6(Ipv6Addr::new(
            0x2002, 0x7f00, 0x0001, 0, 0, 0, 0, 0
        ))));
        assert!(is_unsafe(&IpAddr::V6(Ipv6Addr::new(
            0x2002, 0x0a00, 0x0001, 0, 0, 0, 0, 0
        ))));
        // Control: 6to4 wrapping 8.8.8.8 stays public.
        assert!(!is_unsafe(&IpAddr::V6(Ipv6Addr::new(
            0x2002, 0x0808, 0x0808, 0, 0, 0, 0, 0
        ))));
        // Teredo 2001:0000::/32, bare and with a server address.
        assert!(is_unsafe(&IpAddr::V6(Ipv6Addr::new(
            0x2001, 0, 0, 0, 0, 0, 0, 0
        ))));
        assert!(is_unsafe(&IpAddr::V6(Ipv6Addr::new(
            0x2001, 0, 0x1234, 0x5678, 0, 0, 0xf726, 0x816b
        ))));
    }
}
