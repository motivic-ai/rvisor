#![forbid(unsafe_code)]

//! Worker-side Bring-Your-Own-Bucket (BYOB) cloud bucket mount specs, out-of-guest
//! credential resolution, and [`rvisor_blob::BucketMountGrant`] construction for
//! S3 (`s3://`), Cloudflare R2 (`r2://`), and Google Cloud Storage (`gs://`).

pub mod spec;

#[cfg(test)]
mod tests;

pub use spec::{
    BucketCredentialResolver, BucketMountError, CloudBucketCredentials, CloudBucketMountSpec,
    MAX_MOUNT_PATH_BYTES, MAX_SECRET_NAME_LEN, StaticBucketCredentialResolver,
    resolve_bucket_grant, resolve_bucket_grants, validate_mount_path,
};
