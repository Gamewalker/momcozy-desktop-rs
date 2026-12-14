//! `play_download.google_url`, `GoogleRedirect` and `download_file`.
use crate::Fail;
use base64::Engine;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use flate2::read::MultiGzDecoder;
use momcozy_common::SetupError;
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

pub(crate) const MAX_APK: u64 = 768 * 1024 * 1024;

/// The download fields of a goopdl `DeliveryResult` or `SplitInfo`
/// (`size` is `download_size` for the base APK).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct FileSpec {
    pub size: u64,
    pub url: String,
    pub gzipped_url: String,
    pub sha1: String,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cookie {
    pub name: String,
    pub value: String,
}

fn unsupported() -> Fail {
    Fail::Setup(SetupError::new(
        "play_download",
        "Google Play returned an unsupported download address.",
    ))
}

fn integrity(message: &str) -> Fail {
    Fail::Setup(SetupError::new("play_integrity", message))
}

/// Python 3.14 `urlsplit(url)` reduced to what `google_url` reads:
/// (scheme, netloc). `ValueError` (bad brackets) becomes `Fail::Other`.
fn split(url: &str) -> Result<(String, String), Fail> {
    let url: String = url
        .trim_start_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let mut rest = url.as_str();
    let mut scheme = String::new();
    if let Some(i) = rest.find(':')
        && i > 0
        && rest.as_bytes()[0].is_ascii_alphabetic()
        && rest[..i]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
    {
        scheme = rest[..i].to_ascii_lowercase();
        rest = &rest[i + 1..];
    }
    let mut netloc = "";
    if let Some(after) = rest.strip_prefix("//") {
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        netloc = &after[..end];
        if netloc.contains('[') != netloc.contains(']') {
            return Err(Fail::Other);
        }
    }
    Ok((scheme, netloc.to_owned()))
}

/// `urlsplit(url).hostname` (lowercased, `None` when empty).
pub(crate) fn hostname(url: &str) -> Result<Option<String>, Fail> {
    let (_, netloc) = split(url)?;
    Ok(host_port(&netloc).0)
}

fn host_port(netloc: &str) -> (Option<String>, &str) {
    let hostinfo = netloc.rsplit_once('@').map_or(netloc, |(_, h)| h);
    let (host, port) = if let Some(bracketed) = hostinfo.strip_prefix('[') {
        let (host, after) = bracketed.split_once(']').unwrap_or((bracketed, ""));
        (host, after.split_once(':').map_or("", |(_, p)| p))
    } else {
        hostinfo.split_once(':').unwrap_or((hostinfo, ""))
    };
    ((!host.is_empty()).then(|| host.to_lowercase()), port)
}

/// `play_download.google_url`.
pub(crate) fn google_url(url: &str) -> Result<(), Fail> {
    let (scheme, netloc) = split(url)?;
    let userinfo = netloc.rsplit_once('@').map(|(u, _)| u);
    let has_credentials = userinfo.is_some_and(|u| {
        let (user, password) = u.split_once(':').map_or((u, None), |(a, b)| (a, Some(b)));
        !user.is_empty() || password.is_some_and(|p| !p.is_empty())
    });
    let (host, port) = host_port(&netloc);
    let port = if port.is_empty() {
        None
    } else if port.bytes().all(|b| b.is_ascii_digit()) {
        match port.parse::<u32>() {
            Ok(p) if p <= 65535 => Some(p),
            _ => return Err(Fail::Other), // "Port out of range"
        }
    } else {
        return Err(Fail::Other); // "Port could not be cast to integer value"
    };
    let host = host.unwrap_or_default();
    let google = [
        "google.com",
        "googleapis.com",
        "googleusercontent.com",
        "ggpht.com",
        "gvt1.com",
    ]
    .iter()
    .any(|s| host == *s || host.ends_with(&format!(".{s}")));
    if scheme != "https" || has_credentials || !matches!(port, None | Some(443)) || !google {
        return Err(unsupported());
    }
    // reqwest resolves the URL with WHATWG rules (e.g. `\` as a path
    // separator); refuse anything that would connect elsewhere.
    let parsed = reqwest::Url::parse(url).map_err(|_| unsupported())?;
    let real_host = parsed.host_str().unwrap_or_default();
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port_or_known_default() != Some(443)
        || real_host != host
    {
        return Err(unsupported());
    }
    Ok(())
}

/// The `urllib` opener of `download_file`: no proxy, 45 s socket timeouts,
/// every redirect target checked with `check`, at most 10 redirects, no
/// content decoding. reqwest drops `Cookie` when a redirect changes host
/// (or port), like `GoogleRedirect`.
pub(crate) fn opener(
    check: fn(&str) -> Result<(), Fail>,
) -> Result<reqwest::blocking::Client, Fail> {
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if let Err(fail) = check(attempt.url().as_str()) {
            return attempt.error(Rejected(fail));
        }
        if attempt.previous().len() > 10 {
            return attempt.error(Rejected(Fail::Other));
        }
        attempt.follow()
    });
    reqwest::blocking::Client::builder()
        .no_proxy()
        .no_gzip()
        .no_deflate()
        .redirect(policy)
        .connect_timeout(Duration::from_secs(45))
        .timeout(Duration::from_secs(45))
        .build()
        .map_err(|_| Fail::Other)
}

#[derive(Debug)]
struct Rejected(Fail);

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("redirect rejected")
    }
}

impl std::error::Error for Rejected {}

/// Open `url` with `headers`; non-2xx final responses fail like `HTTPError`.
pub(crate) fn open(
    client: &reqwest::blocking::Client,
    url: &str,
    headers: &[(&str, String)],
) -> Result<Box<dyn Read>, Fail> {
    let mut request = client.get(url);
    for (name, value) in headers {
        request = request.header(*name, value);
    }
    let response = request.send().map_err(|error| {
        let mut source: Option<&dyn std::error::Error> = Some(&error);
        while let Some(current) = source {
            if let Some(Rejected(fail)) = current.downcast_ref::<Rejected>() {
                return fail.clone();
            }
            source = current.source();
        }
        Fail::Other
    })?;
    if !response.status().is_success() {
        return Err(Fail::Other);
    }
    Ok(Box::new(response))
}

/// `base64.b64decode(encoded + padding, altchars=b"-_", validate=True)`,
/// empty on error.
fn digest(encoded: &str) -> Vec<u8> {
    let padded = format!("{encoded}{}", "=".repeat((4 - encoded.len() % 4) % 4));
    let standard = padded.replace('-', "+").replace('_', "/");
    let engine = GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_decode_allow_trailing_bits(true)
            .with_decode_padding_mode(DecodePaddingMode::RequireCanonical),
    );
    engine.decode(standard).unwrap_or_default()
}

enum Hasher {
    Sha1(Sha1),
    Sha256(Sha256),
}

/// `play_download.download_file` with the opener injected.
pub(crate) fn download_with(
    item: &FileSpec,
    destination: &Path,
    cookies: &[Cookie],
    check: fn(&str) -> Result<(), Fail>,
    open: impl FnOnce(&str, &[(&str, String)]) -> Result<Box<dyn Read>, Fail>,
) -> Result<(), Fail> {
    let compressed = item.url.is_empty();
    let url = if compressed {
        &item.gzipped_url
    } else {
        &item.url
    };
    check(url)?;
    let (mut hasher, encoded, digest_size) = if item.sha256.is_empty() {
        (Hasher::Sha1(Sha1::new()), &item.sha1, 20)
    } else {
        (Hasher::Sha256(Sha256::new()), &item.sha256, 32)
    };
    let expected = digest(encoded);
    let size = item.size;
    if !(1..=MAX_APK).contains(&size) || expected.len() != digest_size {
        return Err(integrity(
            "Google Play did not provide valid size/checksum metadata.",
        ));
    }
    let mut headers = vec![("Accept-Encoding", "identity".to_owned())];
    if !cookies.is_empty() {
        let joined: Vec<String> = cookies
            .iter()
            .map(|c| format!("{}={}", c.name, c.value))
            .collect();
        headers.push(("Cookie", joined.join("; ")));
    }
    let partial = destination.with_extension("part");
    let result = (|| {
        let response = open(url, &headers)?;
        let mut source: Box<dyn Read> = if compressed {
            Box::new(MultiGzDecoder::new(response))
        } else {
            response
        };
        let mut output = File::create(&partial).map_err(|_| Fail::Other)?;
        let mut buffer = vec![0u8; 1024 * 1024];
        let mut written = 0u64;
        loop {
            let want = (size - written + 1).min(buffer.len() as u64) as usize;
            let read = source.read(&mut buffer[..want]).map_err(|_| Fail::Other)?;
            if read == 0 {
                break;
            }
            written += read as u64;
            if written > size {
                return Err(integrity("Downloaded APK exceeds its declared size."));
            }
            let chunk = &buffer[..read];
            match &mut hasher {
                Hasher::Sha1(h) => h.update(chunk),
                Hasher::Sha256(h) => h.update(chunk),
            }
            output.write_all(chunk).map_err(|_| Fail::Other)?;
        }
        drop(output);
        let calculated = match hasher {
            Hasher::Sha1(h) => h.finalize().to_vec(),
            Hasher::Sha256(h) => h.finalize().to_vec(),
        };
        // hmac.compare_digest: constant time over equal-length digests.
        let same = calculated
            .iter()
            .zip(&expected)
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0;
        if written != size || !same {
            return Err(integrity("Downloaded APK failed its Google Play checksum."));
        }
        std::fs::rename(&partial, destination).map_err(|_| Fail::Other)
    })();
    let _ = std::fs::remove_file(&partial);
    result
}

/// `play_download.download_file(item, destination, cookies)`.
pub(crate) fn download_file(
    item: &FileSpec,
    destination: &Path,
    cookies: &[Cookie],
) -> Result<(), Fail> {
    download_with(item, destination, cookies, google_url, |url, headers| {
        open(&opener(google_url)?, url, headers)
    })
}
