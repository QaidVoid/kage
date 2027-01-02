//! Where the curated model catalog is published.
//!
//! Every crate that reads the catalog has to agree on its address: the
//! CLI that refreshes it, the provider crate that parses it, and the
//! GUI, which loads a provider's logo from the same origin.

/// The curated catalog, published by
/// [`kage-models`](https://github.com/QaidVoid/kage-models). It merges
/// models.dev with the model lists and plans the other providers
/// publish, so kage never fetches an upstream itself. Override with
/// [`CATALOG_URL_ENV`] to pin a revision or read a local file.
pub const CATALOG_URL: &str = "https://models.kage.qaidvoid.dev/";

/// The directory on the same origin holding one SVG per provider, which
/// kage-models publishes beside the catalog.
pub const LOGOS_PATH: &str = "logos";

/// Environment variable overriding [`CATALOG_URL`].
pub const CATALOG_URL_ENV: &str = "KAGE_CATALOG_URL";

/// The curated catalog URL, honouring [`CATALOG_URL_ENV`].
///
/// An unset or empty variable falls back to the published default, so
/// an exported-but-blank override does not break the refresh.
#[must_use]
pub fn catalog_url() -> String {
    std::env::var(CATALOG_URL_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| CATALOG_URL.to_owned())
}

/// The origin of [`catalog_url`], when it is one a browser can fetch.
///
/// This is what a server's Content-Security-Policy has to allow, and
/// keeping the extraction here means the policy and the URL cannot
/// disagree about which origin that is. `None` for anything a page
/// cannot fetch: a `file://` catalog is read by the engine, a malformed
/// override has no origin, and `ftp://` is not a fetch scheme.
#[must_use]
pub fn catalog_origin() -> Option<String> {
    let url = catalog_url();
    let (scheme, rest) = url.split_once("://")?;
    if !matches!(scheme, "http" | "https") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    (!host.is_empty()).then(|| format!("{scheme}://{host}"))
}

/// The URL one provider's logo is read from, on the origin the catalog
/// itself comes from.
///
/// A `file://` catalog reads from the `logos/` directory beside the
/// file, and an HTTP catalog whose path ends in a file segment (no
/// trailing slash) likewise, so a single override pins the catalog and
/// its logos together.
#[must_use]
pub fn logo_url(id: &str) -> String {
    let base = catalog_url();
    if let Some(path) = base.strip_prefix("file://") {
        let dir = std::path::Path::new(path)
            .parent()
            .unwrap_or(std::path::Path::new("."));
        return format!("file://{}/{LOGOS_PATH}/{id}.svg", dir.display());
    }
    // A trailing slash names the logo directory itself; otherwise the
    // last segment is the catalog file and the logos sit beside it.
    let dir = if let Some(dir) = base.strip_suffix('/') {
        dir
    } else if let Some((dir, _)) = base.rsplit_once('/') {
        dir
    } else {
        base.as_str()
    };
    format!("{dir}/{LOGOS_PATH}/{id}.svg")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `test` with the catalog at `url`.
    fn at(url: &str, test: impl FnOnce()) {
        temp_env::with_var(CATALOG_URL_ENV, Some(url), test);
    }

    #[test]
    fn an_http_catalog_yields_the_origin_a_page_may_fetch() {
        at(CATALOG_URL, || {
            assert_eq!(
                catalog_origin(),
                Some("https://models.kage.qaidvoid.dev".to_owned())
            );
        });
    }

    #[test]
    fn only_the_origin_is_allowed_and_a_subpath_is_dropped() {
        at("https://example.com/feed/", || {
            assert_eq!(catalog_origin(), Some("https://example.com".to_owned()));
        });
        at("http://127.0.0.1:8787/catalog.json", || {
            assert_eq!(catalog_origin(), Some("http://127.0.0.1:8787".to_owned()));
        });
    }

    #[test]
    fn userinfo_is_stripped_from_the_origin() {
        at("https://user:pass@example.com:8443/feed/", || {
            assert_eq!(
                catalog_origin(),
                Some("https://example.com:8443".to_owned())
            );
        });
        at("http://user@example.com/catalog.json", || {
            assert_eq!(catalog_origin(), Some("http://example.com".to_owned()));
        });
    }

    #[test]
    fn a_query_or_fragment_is_not_part_of_the_origin() {
        for (url, expected) in [
            ("https://example.com#@evil", "https://example.com"),
            ("https://example.com?next=@evil", "https://example.com"),
            (
                "https://user:pass@example.com:8443/feed/?next=@evil#@evil",
                "https://example.com:8443",
            ),
        ] {
            at(url, || {
                assert_eq!(catalog_origin().as_deref(), Some(expected), "{url:?}");
            });
        }
    }

    #[test]
    fn a_local_catalog_allows_no_origin() {
        at("file:///tmp/catalog.json", || {
            assert_eq!(catalog_origin(), None);
        });
    }

    #[test]
    fn a_malformed_override_allows_no_origin() {
        for bad in [
            "not-a-url",
            "https://",
            "://example.com",
            "ftp://example.com/x",
        ] {
            at(bad, || {
                assert_eq!(catalog_origin(), None, "{bad:?} must allow nothing");
            });
        }
    }

    #[test]
    fn a_logo_sits_beside_the_catalog_on_the_same_origin() {
        at(CATALOG_URL, || {
            assert_eq!(
                logo_url("groq"),
                "https://models.kage.qaidvoid.dev/logos/groq.svg"
            );
            assert_eq!(catalog_url(), CATALOG_URL);
        });
    }

    #[test]
    fn a_trailing_slash_on_the_override_does_not_double() {
        at("https://example.com/feed/", || {
            assert_eq!(logo_url("groq"), "https://example.com/feed/logos/groq.svg");
        });
    }

    #[test]
    fn a_file_shaped_http_url_reads_the_logos_beside_the_catalog() {
        at("http://127.0.0.1:8787/catalog.json", || {
            assert_eq!(logo_url("groq"), "http://127.0.0.1:8787/logos/groq.svg");
        });
    }

    #[test]
    fn a_file_catalog_reads_the_logos_beside_it() {
        at("file:///srv/models/catalog.json", || {
            assert_eq!(logo_url("groq"), "file:///srv/models/logos/groq.svg");
        });
    }

    #[test]
    fn a_blank_override_falls_back_to_the_published_catalog() {
        for blank in ["", "   "] {
            at(blank, || {
                assert_eq!(catalog_url(), CATALOG_URL, "blank: {blank:?}");
                assert_eq!(
                    logo_url("groq"),
                    "https://models.kage.qaidvoid.dev/logos/groq.svg"
                );
            });
        }
    }
}
