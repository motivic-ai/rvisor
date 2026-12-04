//! S3 `ListObjectsV2` support for [`ExternalRangeStore`].

use crate::bucket_mount::{ExternalListEntry, ExternalListPage};
use crate::error::BlobError;
use crate::s3::{http_status_err, iter_xml_blocks, normalize_etag, parse_xml_tag};
use crate::sigv4::parse_iso8601_utc_ms;

use super::{ExternalRangeStore, validate_key_within_prefix, validate_prefix_within_grant};

impl ExternalRangeStore {
    /// List objects under `prefix` within the tenant's authorized [`super::BucketMountGrant`]
    /// using S3 `ListObjectsV2`.
    ///
    /// An empty `prefix` lists from `grant.prefix`. Non-empty `prefix` values are validated to
    /// stay strictly within `grant.prefix` (rejecting traversal and prefix escapes with
    /// [`BlobError::Unauthorized`]).
    pub fn list_objects(
        &self,
        tenant_id: u64,
        grant_id: u32,
        prefix: &str,
        delimiter: Option<&str>,
        continuation_token: Option<&str>,
        max_keys: Option<u32>,
    ) -> Result<ExternalListPage, BlobError> {
        let reg = self.resolve_grant_only(tenant_id, grant_id)?;
        let effective_prefix = validate_prefix_within_grant(&reg.normalized_prefix, prefix)?;

        let mut query: Vec<(String, String)> = vec![("list-type".into(), "2".into())];
        if !effective_prefix.is_empty() {
            query.push(("prefix".into(), effective_prefix));
        }
        if let Some(delim) = delimiter
            && !delim.is_empty()
        {
            query.push(("delimiter".into(), delim.to_owned()));
        }
        if let Some(tok) = continuation_token
            && !tok.is_empty()
        {
            query.push(("continuation-token".into(), tok.to_owned()));
        }
        if let Some(max) = max_keys {
            query.push(("max-keys".into(), max.max(1).to_string()));
        }

        let req = reg.endpoint.build_signed_request(
            &reg.grant.bucket,
            self.path_style,
            "",
            "GET",
            &query,
            &[],
            Vec::new(),
            &reg.grant.region,
            &reg.grant.credentials,
        );
        let resp = self.transport.send(req)?;
        match resp.status {
            200 => {
                let xml = std::str::from_utf8(&resp.body).map_err(|e| {
                    BlobError::InvalidFormat(format!(
                        "external ListObjectsV2 XML is not UTF-8: {e}"
                    ))
                })?;
                parse_list_objects_v2_xml(xml, &reg.normalized_prefix)
            }
            404 => Err(BlobError::ExternalNotFound {
                bucket: reg.grant.bucket,
                key: prefix.to_owned(),
            }),
            401 | 403 => Err(BlobError::Unauthorized(format!(
                "external bucket s3://{} denied ListObjectsV2 (HTTP {})",
                reg.grant.bucket, resp.status
            ))),
            _ => Err(http_status_err(&resp)),
        }
    }
}

pub(super) fn parse_list_objects_v2_xml(
    xml: &str,
    grant_prefix: &str,
) -> Result<ExternalListPage, BlobError> {
    let mut entries = Vec::new();
    for block in iter_xml_blocks(xml, "Contents") {
        let Some(key) = parse_xml_tag(block, "Key") else {
            continue;
        };
        // Defense in depth: never surface keys outside the authorized grant prefix.
        if validate_key_within_prefix(grant_prefix, &key).is_err() {
            continue;
        }
        let size = parse_xml_tag(block, "Size")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let etag = parse_xml_tag(block, "ETag")
            .map(|e| normalize_etag(&e))
            .filter(|e| !e.is_empty());
        let last_modified_unix_ms =
            parse_xml_tag(block, "LastModified").and_then(|s| parse_iso8601_utc_ms(&s));
        entries.push(ExternalListEntry {
            key,
            size,
            etag,
            last_modified_unix_ms,
        });
    }

    let mut common_prefixes = Vec::new();
    for block in iter_xml_blocks(xml, "CommonPrefixes") {
        let Some(p) = parse_xml_tag(block, "Prefix") else {
            continue;
        };
        // Defense in depth: never surface common prefixes outside the authorized grant prefix.
        if validate_prefix_within_grant(grant_prefix, &p).is_err() {
            continue;
        }
        common_prefixes.push(p);
    }

    let is_truncated =
        parse_xml_tag(xml, "IsTruncated").is_some_and(|v| v.eq_ignore_ascii_case("true"));
    let next_continuation_token =
        parse_xml_tag(xml, "NextContinuationToken").filter(|s| !s.is_empty());

    Ok(ExternalListPage {
        entries,
        common_prefixes,
        next_continuation_token,
        is_truncated,
    })
}
