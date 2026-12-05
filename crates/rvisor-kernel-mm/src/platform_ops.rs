#![forbid(unsafe_code)]

//! Thin boundary isolating all [`rvisor_kernel_core::Platform`] calls in one module.
//!
//! All interaction between `rvisor-kernel-mm` and the execution platform passes
//! through [`PlatformOps`]. Keeping platform calls localized here ensures that
//! adapting to future `Platform` contract evolutions (such as object-safe
//! `&dyn Platform` and `RegionId`-keyed extents) stays mechanical and confined
//! to this file.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use rvisor_kernel_arch::AddressSpaceLayout;
use rvisor_kernel_core::{
    DeviceRange, ExtentRun, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot,
    SpaceId,
};

/// Thin wrapper over a [`Platform`] implementation exposing only the
/// memory-mapping operations needed by `rvisor-kernel-mm`.
pub(crate) struct PlatformOps<P: Platform> {
    inner: Arc<P>,
    refused: Arc<Refused>,
}

/// Spaces on which the platform refused an `unmap` or `protect`: what it maps there
/// no longer matches what the memory manager recorded.
#[derive(Default)]
struct Refused {
    any: AtomicBool,
    by_space: Mutex<HashMap<SpaceId, PlatformError>>,
}

impl<P: Platform> Clone for PlatformOps<P> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            refused: Arc::clone(&self.refused),
        }
    }
}

impl<P: Platform> PlatformOps<P> {
    #[inline]
    pub(crate) fn new(platform: Arc<P>) -> Self {
        Self {
            inner: platform,
            refused: Arc::default(),
        }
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
        if self.refused.any.load(Ordering::Acquire) {
            let mut by_space = self
                .refused
                .by_space
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            by_space.remove(&space);
            self.refused
                .any
                .store(!by_space.is_empty(), Ordering::Release);
        }
        self.inner.destroy_address_space(space)
    }

    /// The first `unmap` or `protect` the platform refused on `space`, if any.
    #[inline]
    pub(crate) fn refusal(&self, space: SpaceId) -> Option<PlatformError> {
        if !self.refused.any.load(Ordering::Acquire) {
            return None;
        }
        let by_space = self
            .refused
            .by_space
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        by_space.get(&space).copied()
    }

    fn note(&self, space: SpaceId, res: Result<(), PlatformError>) -> Result<(), PlatformError> {
        if let Err(err) = res {
            let mut by_space = self
                .refused
                .by_space
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            by_space.entry(space).or_insert(err);
            self.refused.any.store(true, Ordering::Release);
        }
        res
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
        self.note(space, self.inner.protect(space, at, prot))
    }

    #[inline]
    pub(crate) fn unmap(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
        self.note(space, self.inner.unmap(space, at))
    }

    #[inline]
    pub(crate) fn quiesce(&self, space: SpaceId) -> Result<(), PlatformError> {
        self.inner.quiesce(space)
    }
}
