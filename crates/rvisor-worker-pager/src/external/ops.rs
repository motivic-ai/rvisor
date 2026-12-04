//! Metadata (`head`), listing (`list`), and write (`put_from_fd`, `delete`) operations on
//! [`ExternalCache`].

use std::fs::File;

use rvisor_blob::{
    BucketMountGrant, ExternalListPage, ExternalObjectMeta, ExternalObjectRef,
    validate_key_within_prefix, validate_prefix_within_grant,
};

use crate::error::PagerError;

use super::{ExternalCache, SandboxRegistration};

impl ExternalCache {
    /// Register a single [`BucketMountGrant`] for `reg` with the underlying fetcher after
    /// verifying tenant ownership.
    pub fn register_grant_for_sandbox(
        &self,
        reg: &SandboxRegistration,
        grant: &BucketMountGrant,
    ) -> Result<(), PagerError> {
        if grant.tenant_id != reg.tenant_id {
            return Err(PagerError::Unauthorized(format!(
                "grant {} tenant {} does not match sandbox {:?} tenant {}",
                grant.grant_id, grant.tenant_id, reg.job_id, reg.tenant_id
            )));
        }
        self.fetcher.register_grant(grant.clone())?;
        Ok(())
    }

    /// Issue an authorized `HeadObject` for `(grant_id, key)` to resolve its byte length, content
    /// pin (`VersionId` or `ETag`), and optional last-modified timestamp.
    pub fn head(
        &self,
        reg: &SandboxRegistration,
        grant_id: u32,
        key: &str,
    ) -> Result<(ExternalObjectRef, ExternalObjectMeta), PagerError> {
        let grant = authorize_grant(reg, grant_id)?;
        validate_key_within_prefix(&grant.prefix, key)?;
        Ok(self.fetcher.head_object(grant, key)?)
    }

    /// Issue an authorized `ListObjectsV2` under `prefix` within `grant_id`.
    pub fn list(
        &self,
        reg: &SandboxRegistration,
        grant_id: u32,
        prefix: &str,
        delimiter: Option<&str>,
        continuation_token: Option<&str>,
        max_keys: Option<u32>,
    ) -> Result<ExternalListPage, PagerError> {
        let grant = authorize_grant(reg, grant_id)?;
        let effective_prefix = validate_prefix_within_grant(&grant.prefix, prefix)?;
        Ok(self.fetcher.list_objects(
            grant,
            &effective_prefix,
            delimiter,
            continuation_token,
            max_keys,
        )?)
    }

    /// Stream `[offset, offset + len)` from `file` into `(grant_id, key)` and invalidate any
    /// locally cached entries for `(tenant_id, bucket, key)`.
    pub fn put_from_fd(
        &self,
        reg: &SandboxRegistration,
        grant_id: u32,
        key: &str,
        file: &File,
        offset: u64,
        len: u64,
    ) -> Result<ExternalObjectRef, PagerError> {
        let grant = authorize_grant(reg, grant_id)?;
        if grant.read_only {
            return Err(PagerError::Unauthorized(format!(
                "external grant {grant_id} for sandbox {:?} (tenant {}) is read-only",
                reg.job_id, reg.tenant_id
            )));
        }
        validate_key_within_prefix(&grant.prefix, key)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(PagerError::InvalidRequest(
                "PutExternal descriptor must refer to a regular file".into(),
            ));
        }
        let total = meta.len();
        let Some(end) = offset.checked_add(len) else {
            return Err(PagerError::OutOfBounds { offset, len, total });
        };
        if end > total {
            return Err(PagerError::OutOfBounds { offset, len, total });
        }
        let obj_ref = self
            .fetcher
            .put_object_file(grant, key, file, offset, len)?;
        self.invalidate_object(reg.tenant_id, &grant.bucket, key);
        Ok(obj_ref)
    }

    /// Delete `(grant_id, key)` from the external bucket and invalidate any locally cached entries
    /// for `(tenant_id, bucket, key)`.
    pub fn delete(
        &self,
        reg: &SandboxRegistration,
        grant_id: u32,
        key: &str,
    ) -> Result<(), PagerError> {
        let grant = authorize_grant(reg, grant_id)?;
        if grant.read_only {
            return Err(PagerError::Unauthorized(format!(
                "external grant {grant_id} for sandbox {:?} (tenant {}) is read-only",
                reg.job_id, reg.tenant_id
            )));
        }
        validate_key_within_prefix(&grant.prefix, key)?;
        self.fetcher.delete_object(grant, key)?;
        self.invalidate_object(reg.tenant_id, &grant.bucket, key);
        Ok(())
    }
}

fn authorize_grant(
    reg: &SandboxRegistration,
    grant_id: u32,
) -> Result<&BucketMountGrant, PagerError> {
    reg.find_grant(grant_id).ok_or_else(|| {
        PagerError::Unauthorized(format!(
            "sandbox {:?} (tenant {}) is not authorized for external grant {grant_id}",
            reg.job_id, reg.tenant_id
        ))
    })
}
