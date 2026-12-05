//! Tenant-scoped Named Images (`/v1/images/*`), Named Snapshots (`/v1/snapshots/*`),
//! and `ImageRecipe` build compilation for `POST /v1/image-builds`.

mod handlers;
mod json_codec;
mod recipe_codec;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use rvisor_infra_registry::{ManifestRegistry, SystemClock};

pub(crate) use handlers::{
    dispatch_named_images, dispatch_named_snapshots, handle_list_named_snapshots,
};
pub(crate) use json_codec::validate_named_object_name;
pub(crate) use recipe_codec::{ParsedRecipe, compile_recipe_for_build, parse_recipe_json};

/// Shared handle to the [`ManifestRegistry`] backing tenant-scoped named images and
/// named snapshots in `rvisor-infra-api`.
#[derive(Clone, Debug)]
pub struct NamedRegistryHandle {
    registry: Arc<ManifestRegistry>,
}

impl Default for NamedRegistryHandle {
    fn default() -> Self {
        Self::in_memory()
    }
}

impl NamedRegistryHandle {
    /// Construct a purely in-memory [`ManifestRegistry`] backed by [`SystemClock`].
    pub fn in_memory() -> Self {
        Self {
            registry: Arc::new(ManifestRegistry::in_memory(Arc::new(SystemClock))),
        }
    }

    /// Wrap a caller-supplied [`ManifestRegistry`] (durable or in-memory).
    pub fn new(registry: Arc<ManifestRegistry>) -> Self {
        Self { registry }
    }

    /// Access the underlying [`ManifestRegistry`].
    pub fn registry(&self) -> &Arc<ManifestRegistry> {
        &self.registry
    }

    /// Consume this handle and return the inner `Arc<ManifestRegistry>`.
    pub fn into_inner(self) -> Arc<ManifestRegistry> {
        self.registry
    }
}
