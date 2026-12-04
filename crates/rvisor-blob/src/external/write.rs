//! Write (`PutObject`, S3 Multipart Upload, and `DeleteObject`) operations for
//! [`ExternalRangeStore`].

use std::io::Read;

use crate::bucket_mount::{MAX_MULTIPART_PARTS, MultipartUploadConfig};
use crate::error::BlobError;
use crate::s3::{http_status_err, normalize_etag, parse_xml_tag, quote_etag, xml_escape};

use super::{
    ExternalObjectRef, ExternalPin, ExternalRangeStore, RegisteredGrant, extract_pin_from_response,
};

impl ExternalRangeStore {
    /// Write an object to an external bucket when the grant is writable (`read_only == false`).
    pub fn put_object(
        &self,
        tenant_id: u64,
        grant_id: u32,
        key: &str,
        data: &[u8],
    ) -> Result<ExternalObjectRef, BlobError> {
        let reg = self.resolve_authorized_grant(tenant_id, grant_id, key)?;
        if reg.grant.read_only {
            return Err(BlobError::Unauthorized(format!(
                "grant {grant_id} for tenant {tenant_id} is read-only"
            )));
        }
        let req = reg.endpoint.build_signed_request(
            &reg.grant.bucket,
            self.path_style,
            key,
            "PUT",
            &[],
            &[("content-type".into(), "application/octet-stream".into())],
            data.to_vec(),
            &reg.grant.region,
            &reg.grant.credentials,
        );
        let resp = self.transport.send(req)?;
        match resp.status {
            200 | 201 | 204 => {
                let pin = extract_pin_from_response(&resp, "external PUT")?;
                self.purge_key_cache(tenant_id, &reg.grant.bucket, key);
                Ok(ExternalObjectRef {
                    grant_id,
                    key: key.to_owned(),
                    pin,
                })
            }
            401 | 403 => Err(BlobError::Unauthorized(format!(
                "external bucket s3://{}/{} denied PUT (HTTP {})",
                reg.grant.bucket, key, resp.status
            ))),
            _ => Err(http_status_err(&resp)),
        }
    }

    /// Delete an object from an external bucket when the grant is writable (`read_only == false`).
    ///
    /// S3 `DeleteObject` is idempotent: HTTP `200`, `204`, and `404` all succeed and purge local
    /// cache entries for `(tenant_id, bucket, key)`.
    pub fn delete_object(&self, tenant_id: u64, grant_id: u32, key: &str) -> Result<(), BlobError> {
        let reg = self.resolve_authorized_grant(tenant_id, grant_id, key)?;
        if reg.grant.read_only {
            return Err(BlobError::Unauthorized(format!(
                "grant {grant_id} for tenant {tenant_id} is read-only"
            )));
        }
        let req = reg.endpoint.build_signed_request(
            &reg.grant.bucket,
            self.path_style,
            key,
            "DELETE",
            &[],
            &[],
            Vec::new(),
            &reg.grant.region,
            &reg.grant.credentials,
        );
        let resp = self.transport.send(req)?;
        match resp.status {
            200 | 204 | 404 => {
                self.purge_key_cache(tenant_id, &reg.grant.bucket, key);
                Ok(())
            }
            401 | 403 => Err(BlobError::Unauthorized(format!(
                "external bucket s3://{}/{} denied DELETE (HTTP {})",
                reg.grant.bucket, key, resp.status
            ))),
            _ => Err(http_status_err(&resp)),
        }
    }

    /// Stream `total_len` bytes from `reader` into an external bucket object, automatically using
    /// a single `PutObject` for objects at or below `mp_cfg.multipart_threshold` and S3 Multipart
    /// Upload (`CreateMultipartUpload` -> `UploadPart`* -> `CompleteMultipartUpload`, with
    /// best-effort `AbortMultipartUpload` on any failure) for larger objects.
    pub fn put_object_from_reader<R: Read>(
        &self,
        tenant_id: u64,
        grant_id: u32,
        key: &str,
        reader: &mut R,
        total_len: u64,
        mp_cfg: &MultipartUploadConfig,
    ) -> Result<ExternalObjectRef, BlobError> {
        let reg = self.resolve_authorized_grant(tenant_id, grant_id, key)?;
        if reg.grant.read_only {
            return Err(BlobError::Unauthorized(format!(
                "grant {grant_id} for tenant {tenant_id} is read-only"
            )));
        }
        if mp_cfg.part_size == 0 {
            return Err(BlobError::InvalidConfig(
                "multipart part_size must be non-zero".into(),
            ));
        }

        if total_len <= mp_cfg.multipart_threshold {
            let len_usize = usize::try_from(total_len).map_err(|_| {
                BlobError::InvalidConfig(format!(
                    "single-PUT length {total_len} exceeds addressable memory"
                ))
            })?;
            let mut buf = vec![0u8; len_usize];
            reader.read_exact(&mut buf)?;
            return self.put_object(tenant_id, grant_id, key, &buf);
        }

        let part_size_u64 = mp_cfg.part_size as u64;
        let part_count = total_len.div_ceil(part_size_u64);
        if part_count > u64::from(MAX_MULTIPART_PARTS) {
            return Err(BlobError::InvalidConfig(format!(
                "object length {total_len} requires {part_count} parts at part_size {}, exceeding S3 limit of {MAX_MULTIPART_PARTS}",
                mp_cfg.part_size
            )));
        }

        let upload_id = self.initiate_multipart_upload(&reg, key)?;
        let res = self.upload_and_complete_multipart(
            &reg,
            grant_id,
            key,
            &upload_id,
            reader,
            total_len,
            mp_cfg.part_size,
        );
        match res {
            Ok(obj_ref) => {
                self.purge_key_cache(tenant_id, &reg.grant.bucket, key);
                Ok(obj_ref)
            }
            Err(err) => {
                self.abort_multipart_upload(&reg, key, &upload_id);
                Err(err)
            }
        }
    }

    fn initiate_multipart_upload(
        &self,
        reg: &RegisteredGrant,
        key: &str,
    ) -> Result<String, BlobError> {
        let req = reg.endpoint.build_signed_request(
            &reg.grant.bucket,
            self.path_style,
            key,
            "POST",
            &[("uploads".into(), String::new())],
            &[("content-type".into(), "application/octet-stream".into())],
            Vec::new(),
            &reg.grant.region,
            &reg.grant.credentials,
        );
        let resp = self.transport.send(req)?;
        match resp.status {
            200 => {
                let xml = std::str::from_utf8(&resp.body).map_err(|e| {
                    BlobError::InvalidFormat(format!(
                        "CreateMultipartUpload response is not UTF-8: {e}"
                    ))
                })?;
                parse_xml_tag(xml, "UploadId")
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| {
                        BlobError::InvalidFormat(
                            "CreateMultipartUpload response missing <UploadId>".into(),
                        )
                    })
            }
            401 | 403 => Err(BlobError::Unauthorized(format!(
                "external bucket s3://{}/{} denied CreateMultipartUpload (HTTP {})",
                reg.grant.bucket, key, resp.status
            ))),
            _ => Err(http_status_err(&resp)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn upload_and_complete_multipart<R: Read>(
        &self,
        reg: &RegisteredGrant,
        grant_id: u32,
        key: &str,
        upload_id: &str,
        reader: &mut R,
        total_len: u64,
        part_size: usize,
    ) -> Result<ExternalObjectRef, BlobError> {
        let mut remaining = total_len;
        let mut part_number: u32 = 1;
        let mut completed_parts: Vec<(u32, String)> = Vec::new();

        while remaining > 0 {
            let chunk_len = remaining.min(part_size as u64) as usize;
            let mut buf = vec![0u8; chunk_len];
            reader.read_exact(&mut buf)?;

            let query = vec![
                ("partNumber".into(), part_number.to_string()),
                ("uploadId".into(), upload_id.to_owned()),
            ];
            let req = reg.endpoint.build_signed_request(
                &reg.grant.bucket,
                self.path_style,
                key,
                "PUT",
                &query,
                &[],
                buf,
                &reg.grant.region,
                &reg.grant.credentials,
            );
            let resp = self.transport.send(req)?;
            match resp.status {
                200 => {
                    let etag = resp
                        .header("etag")
                        .map(normalize_etag)
                        .filter(|e| !e.is_empty())
                        .ok_or_else(|| {
                            BlobError::InvalidFormat(format!(
                                "UploadPart {part_number} response missing ETag"
                            ))
                        })?;
                    completed_parts.push((part_number, etag));
                }
                401 | 403 => {
                    return Err(BlobError::Unauthorized(format!(
                        "external bucket s3://{}/{} denied UploadPart {part_number} (HTTP {})",
                        reg.grant.bucket, key, resp.status
                    )));
                }
                _ => return Err(http_status_err(&resp)),
            }

            remaining -= chunk_len as u64;
            part_number += 1;
        }

        let complete_xml = build_complete_multipart_xml(&completed_parts);
        let req = reg.endpoint.build_signed_request(
            &reg.grant.bucket,
            self.path_style,
            key,
            "POST",
            &[("uploadId".into(), upload_id.to_owned())],
            &[("content-type".into(), "application/xml".into())],
            complete_xml.into_bytes(),
            &reg.grant.region,
            &reg.grant.credentials,
        );
        let resp = self.transport.send(req)?;
        match resp.status {
            200 => {
                let xml = std::str::from_utf8(&resp.body).map_err(|e| {
                    BlobError::InvalidFormat(format!(
                        "CompleteMultipartUpload response is not UTF-8: {e}"
                    ))
                })?;
                if parse_xml_tag(xml, "Code").is_some() && parse_xml_tag(xml, "ETag").is_none() {
                    return Err(http_status_err(&resp));
                }
                let pin = if let Some(vid) = resp
                    .header("x-amz-version-id")
                    .map(str::trim)
                    .filter(|v| !v.is_empty() && *v != "null")
                {
                    ExternalPin::VersionId(vid.to_owned())
                } else if let Some(etag) = resp
                    .header("etag")
                    .map(normalize_etag)
                    .filter(|e| !e.is_empty())
                {
                    ExternalPin::Etag(etag)
                } else if let Some(etag) = parse_xml_tag(xml, "ETag")
                    .map(|e| normalize_etag(&e))
                    .filter(|e| !e.is_empty())
                {
                    ExternalPin::Etag(etag)
                } else {
                    return Err(BlobError::InvalidFormat(
                        "CompleteMultipartUpload response missing both x-amz-version-id and ETag"
                            .into(),
                    ));
                };
                Ok(ExternalObjectRef {
                    grant_id,
                    key: key.to_owned(),
                    pin,
                })
            }
            401 | 403 => Err(BlobError::Unauthorized(format!(
                "external bucket s3://{}/{} denied CompleteMultipartUpload (HTTP {})",
                reg.grant.bucket, key, resp.status
            ))),
            _ => Err(http_status_err(&resp)),
        }
    }

    fn abort_multipart_upload(&self, reg: &RegisteredGrant, key: &str, upload_id: &str) {
        let req = reg.endpoint.build_signed_request(
            &reg.grant.bucket,
            self.path_style,
            key,
            "DELETE",
            &[("uploadId".into(), upload_id.to_owned())],
            &[],
            Vec::new(),
            &reg.grant.region,
            &reg.grant.credentials,
        );
        let _ = self.transport.send(req);
    }
}

pub(super) fn build_complete_multipart_xml(parts: &[(u32, String)]) -> String {
    let mut xml = String::from("<CompleteMultipartUpload>");
    for (part_number, etag) in parts {
        xml.push_str("<Part><PartNumber>");
        xml.push_str(&part_number.to_string());
        xml.push_str("</PartNumber><ETag>");
        xml.push_str(&xml_escape(&quote_etag(etag)));
        xml.push_str("</ETag></Part>");
    }
    xml.push_str("</CompleteMultipartUpload>");
    xml
}
