//! Learning a remote file's size and whether its server serves byte ranges.

use std::time::Duration;

use reqwest::header::{
    ACCEPT_RANGES, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, ETAG, HeaderMap, HeaderName,
    HeaderValue, LAST_MODIFIED,
};
use reqwest::{Response, StatusCode, Url};

use super::connection::{ByteRange, Context};
use super::error::{TransferError, is_transient_status};

/// Retries of a probe that failed on a passing transport or server condition.
const MAX_PROBE_RETRIES: u32 = 3;
/// Longest wait between probe attempts.
const MAX_PROBE_RETRY_DELAY: Duration = Duration::from_secs(10);
/// The probe asks for the first byte only.
const FIRST_BYTE: ByteRange = ByteRange {
    start: 0,
    end: Some(0),
};

/// What the probe learned about the remote file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteFile {
    /// The address the download was asked for.
    pub(crate) link: Url,
    /// Address after redirects; every chunk is fetched from here.
    pub(crate) url: Url,
    /// Size in bytes; `None` when unknown.
    pub(crate) size: Option<u64>,
    pub(crate) supports_ranges: bool,
    /// The strong entity tag of the file.
    pub(crate) etag: Option<HeaderValue>,
    pub(crate) last_modified: Option<HeaderValue>,
}

impl RemoteFile {
    /// Validator ranged requests send as `If-Range`, so a file that changes between requests
    /// is answered in full rather than spliced from two versions: the strong `ETag`, else
    /// `Last-Modified`.
    pub(crate) fn validator(&self) -> Option<&HeaderValue> {
        self.etag.as_ref().or(self.last_modified.as_ref())
    }
}

/// Probes `url` with a `Range: bytes=0-0` request.
///
/// Servers that refuse the range request are asked again without it. Probes failing on a
/// passing condition (a timeout, a dropped connection, throttling, overload) are retried up
/// to three times.
pub(crate) async fn probe(context: &Context, link: &Url) -> Result<RemoteFile, TransferError> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        match probe_once(context, link).await {
            Err(error) if worth_retrying(&error) && attempt <= MAX_PROBE_RETRIES => {
                wait_before_retry(context, &error, attempt).await?;
            }
            result => return result,
        }
    }
}

/// Fetches the bytes of `range` from `remote` to compare them with a copy, retrying like the
/// probe.
pub(crate) async fn fetch_sample(
    context: &Context,
    remote: &RemoteFile,
    range: ByteRange,
    len: usize,
) -> Result<Vec<u8>, TransferError> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        match fetch_sample_once(context, remote, range, len).await {
            Err(error) if worth_retrying(&error) && attempt <= MAX_PROBE_RETRIES => {
                wait_before_retry(context, &error, attempt).await?;
            }
            result => return result,
        }
    }
}

async fn fetch_sample_once(
    context: &Context,
    remote: &RemoteFile,
    range: ByteRange,
    len: usize,
) -> Result<Vec<u8>, TransferError> {
    let cancel = &context.cancel;
    let mut response = context
        .get(&remote.url, Some(range), remote.validator(), cancel)
        .await?;
    check_answer(&response, Some(range), remote)?;
    let timeout = context.config().read_timeout();
    let mut sample = Vec::with_capacity(len);
    while sample.len() < len {
        let Some(bytes) = Context::next_bytes(&mut response, timeout, cancel).await? else {
            break;
        };
        let bytes = bytes.as_ref();
        sample.extend_from_slice(&bytes[..bytes.len().min(len - sample.len())]);
    }
    Ok(sample)
}

async fn wait_before_retry(
    context: &Context,
    error: &TransferError,
    attempt: u32,
) -> Result<(), TransferError> {
    let delay = (context.config().read_timeout() * attempt)
        .min(MAX_PROBE_RETRY_DELAY)
        .max(error.retry_after());
    tracing::debug!("Probe failed ({error}), retrying in {delay:?}");
    Context::sleep(&context.cancel, delay).await
}

/// Whether a failed probe may succeed when sent again; a redirect the client could not
/// follow (no target, or too many hops) will not.
fn worth_retrying(error: &TransferError) -> bool {
    match error {
        TransferError::Status { status, .. } => {
            !status.is_redirection() && is_transient_status(*status)
        }
        TransferError::Http(error) if error.is_redirect() => false,
        error => error.is_transient(),
    }
}

fn throttled(error: &TransferError) -> bool {
    matches!(
        error,
        TransferError::Status {
            status: StatusCode::TOO_MANY_REQUESTS,
            ..
        }
    ) || !error.retry_after().is_zero()
}

async fn probe_once(context: &Context, link: &Url) -> Result<RemoteFile, TransferError> {
    let cancel = &context.cancel;
    match context.get(link, Some(FIRST_BYTE), None, cancel).await {
        Ok(response) => Ok(describe(link, &response)),
        // A cooldown applies to the plain GET too. Hand it back to the
        // cancellable retry loop instead of trying to bypass the range.
        Err(error) if throttled(&error) => Err(error),
        // Some servers refuse range requests (403, 404, 416, 503…) although the file
        // downloads fine without one.
        Err(TransferError::Status { status, .. }) if !status.is_redirection() => {
            let plain = describe(link, &context.get(link, None, None, cancel).await?);
            if !(status.is_server_error() || is_transient_status(status)) {
                return Ok(plain);
            }
            // A passing server error says nothing about range support: ask once more.
            match context.get(link, Some(FIRST_BYTE), None, cancel).await {
                Ok(response) => Ok(describe(link, &response)),
                Err(TransferError::Cancelled) => Err(TransferError::Cancelled),
                Err(error) if throttled(&error) => Err(error),
                Err(_) => Ok(plain),
            }
        }
        Err(error) => Err(error),
    }
}

fn describe(link: &Url, response: &Response) -> RemoteFile {
    let headers = response.headers();
    let (size, supports_ranges) = size_and_range_support(headers);
    RemoteFile {
        link: link.clone(),
        url: response.url().clone(),
        size,
        supports_ranges,
        etag: strong_etag(headers).cloned(),
        last_modified: headers.get(LAST_MODIFIED).cloned(),
    }
}

/// The `ETag` unless it is weak: `If-Range` does not accept those.
fn strong_etag(headers: &HeaderMap) -> Option<&HeaderValue> {
    headers
        .get(ETAG)
        .filter(|tag| !tag.as_bytes().starts_with(b"W/"))
}

/// Checks that `response` carries what was asked for, the bytes from the start of `range` on or
/// (`None`) the whole file, and that it comes from the version of the file the probe saw.
pub(crate) fn check_answer(
    response: &Response,
    range: Option<ByteRange>,
    remote: &RemoteFile,
) -> Result<(), TransferError> {
    let headers = response.headers();
    if response.status() == StatusCode::PARTIAL_CONTENT {
        return range.map_or(Ok(()), |range| check_partial(headers, range.start, remote));
    }
    // `If-Range` turns the answer into the whole file when the file changed.
    if range.is_some()
        && let Some(validator) = remote.validator()
        && strong_etag(headers).or(headers.get(LAST_MODIFIED)) != Some(validator)
    {
        return Err(TransferError::FileChanged);
    }
    if range.is_some_and(|range| range.start > 0) {
        return Err(TransferError::RangeIgnored);
    }
    // An error page sent as a success must not pass for the start of the file.
    match (remote.size, response.content_length()) {
        (Some(expected), Some(actual)) if actual != expected => {
            Err(TransferError::WrongSize { expected, actual })
        }
        _ => Ok(()),
    }
}

/// Checks that a partial response starts at `offset` of the file the probe saw.
fn check_partial(
    headers: &HeaderMap,
    offset: u64,
    remote: &RemoteFile,
) -> Result<(), TransferError> {
    let content_range = header_text(headers, &CONTENT_RANGE);
    if content_range.and_then(start_from_content_range) != Some(offset) {
        return Err(TransferError::RangeMismatch {
            offset,
            content_range: content_range.map(str::to_owned),
        });
    }
    let total = content_range.and_then(total_from_content_range);
    let resized = total.is_some() && remote.size.is_some() && total != remote.size;
    let retagged = strong_etag(headers)
        .zip(remote.etag.as_ref())
        .is_some_and(|(tag, known)| tag != known);
    if resized || retagged {
        return Err(TransferError::FileChanged);
    }
    Ok(())
}

/// Reads the file size and range support from probe response headers.
///
/// A compressed representation has neither a usable size nor usable ranges. Sizes of one
/// byte or less count as unknown.
fn size_and_range_support(headers: &HeaderMap) -> (Option<u64>, bool) {
    let text = |name: HeaderName| header_text(headers, &name);
    if text(CONTENT_ENCODING).is_some_and(|encoding| !encoding.eq_ignore_ascii_case("identity")) {
        return (None, false);
    }
    let refuses_ranges =
        text(ACCEPT_RANGES).is_some_and(|value| value.eq_ignore_ascii_case("none"));
    let content_range = text(CONTENT_RANGE);
    let supports_ranges = !refuses_ranges && content_range.is_some();
    let size = if supports_ranges {
        content_range.and_then(total_from_content_range)
    } else {
        text(CONTENT_LENGTH).and_then(|length| length.parse().ok())
    };
    (size.filter(|size| *size > 1), supports_ranges)
}

/// The trimmed, non-empty text of header `name`.
fn header_text<'map>(headers: &'map HeaderMap, name: &HeaderName) -> Option<&'map str> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// Extracts the complete length from a `Content-Range` value like `bytes 0-0/1234`.
fn total_from_content_range(value: &str) -> Option<u64> {
    let rest = value.trim().strip_prefix("bytes")?;
    let (_, total) = rest.split_once('/')?;
    total.trim().parse().ok()
}

/// Extracts the first byte position from a `Content-Range` value like `bytes 100-199/1234`.
fn start_from_content_range(value: &str) -> Option<u64> {
    let rest = value.trim().strip_prefix("bytes")?;
    let (start, _) = rest.split_once('-')?;
    start.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(HeaderName, &str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(name, value)| {
                (
                    name.clone(),
                    HeaderValue::from_str(value).expect("header value"),
                )
            })
            .collect()
    }

    #[test]
    fn content_range_gives_size_and_range_support() {
        let map = headers(&[(CONTENT_RANGE, "bytes 0-0/12345"), (CONTENT_LENGTH, "1")]);
        assert_eq!(size_and_range_support(&map), (Some(12345), true));
    }

    #[test]
    fn plain_response_gives_content_length_without_ranges() {
        let map = headers(&[(CONTENT_LENGTH, "4096")]);
        assert_eq!(size_and_range_support(&map), (Some(4096), false));
    }

    #[test]
    fn accept_ranges_none_disables_ranges() {
        let map = headers(&[
            (ACCEPT_RANGES, "none"),
            (CONTENT_RANGE, "bytes 0-0/100"),
            (CONTENT_LENGTH, "100"),
        ]);
        assert_eq!(size_and_range_support(&map), (Some(100), false));
    }

    #[test]
    fn compressed_representation_has_unknown_size_and_no_ranges() {
        let map = headers(&[(CONTENT_ENCODING, "gzip"), (CONTENT_RANGE, "bytes 0-0/100")]);
        assert_eq!(size_and_range_support(&map), (None, false));
        let map = headers(&[(CONTENT_ENCODING, "identity"), (CONTENT_LENGTH, "100")]);
        assert_eq!(size_and_range_support(&map), (Some(100), false));
    }

    #[test]
    fn unknown_or_tiny_sizes_count_as_unknown() {
        assert_eq!(size_and_range_support(&headers(&[])), (None, false));
        let map = headers(&[(CONTENT_RANGE, "bytes 0-0/*")]);
        assert_eq!(size_and_range_support(&map), (None, true));
        let map = headers(&[(CONTENT_LENGTH, "1")]);
        assert_eq!(size_and_range_support(&map), (None, false));
    }

    #[test]
    fn parses_content_range_totals() {
        assert_eq!(total_from_content_range("bytes 0-0/77"), Some(77));
        assert_eq!(total_from_content_range("bytes 5 - 9 / 10"), Some(10));
        assert_eq!(total_from_content_range("bytes */42"), Some(42));
        assert_eq!(total_from_content_range("items 0-0/10"), None);
        assert_eq!(total_from_content_range("bytes 0-0"), None);
    }

    #[test]
    fn parses_content_range_starts() {
        assert_eq!(start_from_content_range("bytes 100-199/1234"), Some(100));
        assert_eq!(start_from_content_range("bytes 5 - 9 / 10"), Some(5));
        assert_eq!(start_from_content_range("bytes */42"), None);
        assert_eq!(start_from_content_range("items 0-0/10"), None);
    }

    fn remote(map: &HeaderMap) -> RemoteFile {
        let link = Url::parse("https://host/file").expect("link");
        RemoteFile {
            url: link.clone(),
            link,
            size: Some(1234),
            supports_ranges: true,
            etag: strong_etag(map).cloned(),
            last_modified: map.get(LAST_MODIFIED).cloned(),
        }
    }

    #[test]
    fn ranges_are_validated_by_a_strong_etag_or_the_modification_date() {
        let date = "Wed, 21 Oct 2015 07:28:00 GMT";
        let strong = remote(&headers(&[(ETAG, "\"v1\""), (LAST_MODIFIED, date)]));
        assert_eq!(
            strong.validator(),
            Some(&HeaderValue::from_static("\"v1\""))
        );
        let weak = remote(&headers(&[(ETAG, "W/\"v1\""), (LAST_MODIFIED, date)]));
        assert_eq!(weak.validator(), Some(&HeaderValue::from_static(date)));
        let unusable = remote(&headers(&[(ETAG, "W/\"v1\"")]));
        assert_eq!(unusable.validator(), None);
    }

    #[test]
    fn partial_answers_must_come_from_the_probed_version() {
        let known = remote(&headers(&[(ETAG, "\"v1\"")]));
        let check = |pairs: &[(HeaderName, &str)]| check_partial(&headers(pairs), 100, &known);
        let range = "bytes 100-199/1234";
        assert!(check(&[(CONTENT_RANGE, range), (ETAG, "\"v1\"")]).is_ok());
        assert!(check(&[(CONTENT_RANGE, range)]).is_ok());
        assert!(check(&[(CONTENT_RANGE, "bytes 100-199/*")]).is_ok());
        assert!(matches!(
            check(&[(CONTENT_RANGE, range), (ETAG, "\"v2\"")]),
            Err(TransferError::FileChanged)
        ));
        assert!(matches!(
            check(&[(CONTENT_RANGE, "bytes 100-199/1235")]),
            Err(TransferError::FileChanged)
        ));
        for wrong in [None, Some("bytes 0-99/1234"), Some("bytes */1234")] {
            let pairs: Vec<_> = wrong
                .map(|range| (CONTENT_RANGE, range))
                .into_iter()
                .collect();
            assert!(matches!(
                check(&pairs),
                Err(TransferError::RangeMismatch { .. })
            ));
        }
    }
}
