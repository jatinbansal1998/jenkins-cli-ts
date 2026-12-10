//! Job URL helpers, ported from `src/job-url.ts`, plus the JS URI component
//! codecs the TS code relies on.

/// Trimmed, without trailing slashes: the form job URLs are compared in.
pub fn normalize_job_url(value: &str) -> String {
    value.trim().trim_end_matches('/').to_string()
}

/// Jenkins's own form of a job URL, with the trailing slash its API returns.
/// Every job URL in `--json` output goes through this, so the same job reads
/// identically from the cache, a fresh fetch, or a flag.
pub fn canonical_job_url(value: &str) -> String {
    format!("{}/", normalize_job_url(value))
}

pub fn normalize_optional_job_url(value: Option<&str>) -> Option<String> {
    let normalized = normalize_job_url(value?);
    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

pub fn job_url_key(value: Option<&str>) -> Option<String> {
    normalize_optional_job_url(value).map(|url| url.to_lowercase())
}

pub fn are_same_job_urls(left: Option<&str>, right: Option<&str>) -> bool {
    let left = job_url_key(left);
    left.is_some() && left == job_url_key(right)
}

/// An item's full name (`folder/job`) from the segment after each `/job/`,
/// so controllers served under a path prefix still resolve.
pub fn job_url_to_full_name(job_url: &str) -> Option<String> {
    let parsed = url::Url::parse(job_url).ok()?;
    let segments: Vec<&str> = parsed.path().split('/').filter(|s| !s.is_empty()).collect();
    let mut names = Vec::new();
    let mut index = 0;
    while index + 1 < segments.len() {
        if segments[index] == "job" {
            names.push(decode_uri_component(segments[index + 1])?);
            index += 1;
        }
        index += 1;
    }
    if names.is_empty() {
        None
    } else {
        Some(names.join("/"))
    }
}

/// The job a build URL belongs to: the URL minus its last path segment.
pub fn job_url_from_build_url(build_url: Option<&str>) -> Option<String> {
    let normalized = normalize_optional_job_url(build_url)?;
    let parsed = url::Url::parse(&normalized).ok()?;
    let path = parsed.path().trim_end_matches('/');
    let job_path = match path.rfind('/') {
        Some(index) => &path[..index],
        None => "",
    };
    if job_path.is_empty() {
        return None;
    }
    normalize_optional_job_url(Some(&format!("{}{job_path}", origin(&parsed))))
}

/// `URL.origin`: scheme, host and a non-default port.
pub fn origin(url: &url::Url) -> String {
    let host = url.host_str().unwrap_or_default();
    match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    }
}

/// JS `encodeURIComponent`: everything but `A-Z a-z 0-9 - _ . ! ~ * ' ( )`
/// is percent-encoded as UTF-8.
pub fn encode_uri_component(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// JS `decodeURIComponent`; `None` where JS throws (bad escape, bad UTF-8).
pub fn decode_uri_component(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = value.get(index + 1..index + 3)?;
            // `from_str_radix` also takes a leading `+`, which JS rejects.
            if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return None;
            }
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_urls_compare_without_case_or_slashes() {
        assert_eq!(
            canonical_job_url(" https://ci/job/a// "),
            "https://ci/job/a/"
        );
        assert!(are_same_job_urls(
            Some("https://CI/job/A/"),
            Some("https://ci/job/a")
        ));
        assert!(!are_same_job_urls(None, None));
    }

    #[test]
    fn full_names_come_from_job_segments() {
        assert_eq!(
            job_url_to_full_name("https://ci/prefix/job/team/job/api%20v2/").as_deref(),
            Some("team/api v2")
        );
        assert_eq!(job_url_to_full_name("https://ci/view/all/"), None);
        assert_eq!(job_url_to_full_name("https://ci/job/%E0%A4%A/"), None);
    }

    #[test]
    fn build_urls_map_to_their_job() {
        assert_eq!(
            job_url_from_build_url(Some("https://ci:8443/job/a/12/")).as_deref(),
            Some("https://ci:8443/job/a")
        );
        assert_eq!(job_url_from_build_url(Some("https://ci/12")), None);
    }

    #[test]
    fn uri_components_round_trip_like_js() {
        assert_eq!(encode_uri_component("a b/ü(1)"), "a%20b%2F%C3%BC(1)");
        assert_eq!(
            decode_uri_component("a%20b%2F%C3%BC").as_deref(),
            Some("a b/ü")
        );
        assert_eq!(decode_uri_component("%zz"), None);
        assert_eq!(decode_uri_component("%+A"), None);
    }
}
