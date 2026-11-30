#![forbid(unsafe_code)]

//! Thin boundary isolating all [`rvisor_kernel_core::Platform`] calls in one module.
//!
//! All interaction between `rvisor-kernel-mm` and the execution platform passes
//! through [`PlatformOps`]. Keeping platform calls localized here ensures that
//! adapting to future `Platform` contract evolutions (such as object-safe
//! `&dyn Platform` and `RegionId`-keyed extents) stays mechanical and confined
//! to this file.

use std::sync::Arc;

use rvisor_kernel_arch::AddressSpaceLayout;
use rvisor_kernel_core::{
    DeviceRange, ExtentRun, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot,
    SpaceId,
};

/// Thin wrapper over a [`Platform`] implementation exposing only the
/// memory-mapping operations needed by `rvisor-kernel-mm`.
pub(crate) struct PlatformOps<P: Platform> {
    inner: Arc<P>,
}

impl<P: Platform> Clone for PlatformOps<P> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<P: Platform> PlatformOps<P> {
    #[inline]
    pub(crate) fn new(platform: Arc<P>) -> Self {
        Self { inner: platform }
    }

    #[inline]
    pub(crate) fn inner(&self) -> &Arc<P> {
        &self.inner
    }

    #[inline]
    pub(crate) fn caps(&self) -> PlatformCaps {
        self.inner.caps()
    }

    #[inline]
    pub(crate) fn layout(&self) -> AddressSpaceLayout {
        self.inner.layout()
    }

    #[inline]
    pub(crate) fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        self.inner.new_address_space()
    }

    #[inline]
    pub(crate) fn destroy_address_space(&self, space: SpaceId) -> Result<(), PlatformError> {
        self.inner.destroy_address_space(space)
    }

    #[inline]
    pub(crate) fn map_extent(
        &self,
        space: SpaceId,
        at: GuestRange,
        run: ExtentRun,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        self.inner.map(space, at, MapSource::Extents(run), prot)
    }

    #[inline]
    pub(crate) fn map_device(
        &self,
        space: SpaceId,
        at: GuestRange,
        dev: DeviceRange,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        self.inner.map(space, at, MapSource::Device(dev), prot)
    }

    #[inline]
    pub(crate) fn protect(
        &self,
        space: SpaceId,
        at: GuestRange,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        self.inner.protect(space, at, prot)
    }

    #[inline]
    pub(crate) fn unmap(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
        self.inner.unmap(space, at)
    }
}
