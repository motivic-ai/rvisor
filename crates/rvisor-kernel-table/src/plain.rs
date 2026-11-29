//! Deterministic zero-padding [`Plain`] row trait, [`AtomicRow`] trait,
//! compile-time layout macros, and [`CachePadded`] wrapper.
//!
//! Both [`Plain`] and [`AtomicRow`] are **safe** traits so downstream kernel
//! crates carrying `#![forbid(unsafe_code)]` can define their own row structs
//! using [`define_plain!`] and [`define_atomic_row!`] without writing `unsafe`.
//!
//! [`define_plain!`] statically asserts at compile time that the `#[repr(C)]`
//! struct has **zero** internal or trailing padding bytes
//! (`size_of::<Self>() == sum(size_of::<Field>())`), guaranteeing that
//! identical logical rows serialize to identical bytes and identical digests.

use core::any::TypeId;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{
    AtomicI32, AtomicI64, AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering,
};

use crate::persist::PersistError;

pub(crate) mod sealed {
    pub trait Sealed {}
}

/// Crate-sealed marker trait for dense, zero-padding types where every possible
/// bit pattern of `size_of::<Self>()` bytes is a valid instance matching the
/// type's deterministic little-endian [`Plain`] or [`AtomicRow`] encoding
/// (with no post-restore sanitization invariants).
///
/// Implemented strictly inside `rvisor-kernel-table` for primitive integers,
/// atomic integers, `()`, [`crate::Handle<K>`], [`crate::AtomicHandle<K>`],
/// fixed arrays of `DirectMapSafe` elements, and built-in zero-padding
/// container descriptors. Never implemented for `bool`, `char`, enums,
/// [`crate::SeqLock`], [`crate::OwnershipWord`], or padded types.
pub trait DirectMapSafe: sealed::Sealed {}

/// Internal macro-only witness module used strictly by [`define_plain!`] and
/// [`define_atomic_row!`].
///
/// Downstream crates MUST NEVER import or invoke items from `__seal` directly:
/// `define_plain!` and `define_atomic_row!` statically enforce `#[repr(C)]`,
/// zero internal/trailing padding (`size_of::<Self>() == PLAIN_SIZE`), and
/// that every field is itself sealed and dense before constructing an enabled
/// [`DirectMapSeal`](__seal::DirectMapSeal). Enabling one by hand takes an
/// `unsafe` block, which a `#![forbid(unsafe_code)]` crate cannot write; the
/// macros' own `unsafe` is not subject to the caller's lint level.
#[doc(hidden)]
pub mod __seal {
    use core::marker::PhantomData;

    /// Opaque internal witness proving the [`Plain`](crate::Plain) or
    /// [`AtomicRow`](crate::AtomicRow) type `T`'s direct-map eligibility was
    /// certified by `rvisor-kernel-table` (built-in [`DirectMapSafe`](super::DirectMapSafe)
    /// impls, [`CachePadded`](super::CachePadded) over a dense certified inner
    /// type, or `define_plain!` / `define_atomic_row!` on a `#[repr(C)]`
    /// zero-padding struct whose fields are all certified).
    ///
    /// External manual `impl Plain` / `impl AtomicRow` implementations inherit
    /// [`Self::DISABLED`] so safe code cannot inject raw unvalidated bytes into
    /// `UnsafeCell<T>` via `restore_mapped_base` or staged delta page overlays,
    /// nor have a zero-filled chunk published as initialized rows.
    ///
    /// Safe code cannot enable it by hand. The seal of another type is a
    /// different type:
    /// ```compile_fail,E0308
    /// use core::num::NonZeroU32;
    /// use rvisor_kernel_table::{Plain, plain::__seal::DirectMapSeal};
    ///
    /// #[derive(Copy, Clone)]
    /// struct Tag(NonZeroU32);
    ///
    /// impl Plain for Tag {
    ///     const __DIRECT_MAP_SEAL: DirectMapSeal<Self> = <u32 as Plain>::__DIRECT_MAP_SEAL;
    ///     fn zeroed() -> Self {
    ///         Tag(NonZeroU32::MIN)
    ///     }
    ///     fn write_plain(&self, _: &mut [u8]) {}
    ///     fn read_plain(_: &[u8]) -> Self {
    ///         Self::zeroed()
    ///     }
    /// }
    /// ```
    /// and the constructor the macros use is `unsafe`:
    /// ```compile_fail,E0133
    /// use core::num::NonZeroU32;
    /// use rvisor_kernel_table::{Plain, plain::__seal::DirectMapSeal};
    ///
    /// #[derive(Copy, Clone)]
    /// struct Tag(NonZeroU32);
    ///
    /// impl Plain for Tag {
    ///     const __DIRECT_MAP_SEAL: DirectMapSeal<Self> = DirectMapSeal::__from_macro_repr_c(true);
    ///     fn zeroed() -> Self {
    ///         Tag(NonZeroU32::MIN)
    ///     }
    ///     fn write_plain(&self, _: &mut [u8]) {}
    ///     fn read_plain(_: &[u8]) -> Self {
    ///         Self::zeroed()
    ///     }
    /// }
    /// ```
    pub struct DirectMapSeal<T>(bool, PhantomData<fn() -> T>);

    impl<T> DirectMapSeal<T> {
        /// Direct mapping disabled (default for all manual trait impls).
        pub const DISABLED: Self = Self(false, PhantomData);

        #[inline]
        pub(crate) const fn from_sealed() -> Self
        where
            T: super::DirectMapSafe,
        {
            Self(cfg!(target_endian = "little"), PhantomData)
        }

        #[inline]
        pub(crate) const fn from_inner(ok: bool) -> Self {
            Self(cfg!(target_endian = "little") && ok, PhantomData)
        }

        /// Internal constructor invoked ONLY by `define_plain!` and
        /// `define_atomic_row!` after verifying `#[repr(C)]`, zero padding
        /// (`size_of::<Self>() == PLAIN_SIZE`), and that every field is itself
        /// sealed and dense.
        ///
        /// # Safety
        /// When `all_fields_certified_and_no_padding` is `true`, `T` must be a
        /// `#[repr(C)]` struct without padding whose every field holds an
        /// enabled seal, and whose `zeroed()` / `new_zeroed()` is that of its
        /// fields. Unsafe code trusts an enabled seal to mean that every bit
        /// pattern of `size_of::<T>()` bytes is a valid `T` and that the
        /// all-zero one is its zero value.
        #[doc(hidden)]
        #[inline]
        pub const unsafe fn __from_macro_repr_c(all_fields_certified_and_no_padding: bool) -> Self {
            Self(
                cfg!(target_endian = "little") && all_fields_certified_and_no_padding,
                PhantomData,
            )
        }

        #[inline]
        pub const fn is_enabled(&self) -> bool {
            self.0
        }
    }
}

/// Authoritative crate-internal check for whether `T: Plain` may be attached
/// directly via `Host::map_readonly_private` or raw-byte page overlay.
#[inline]
pub(crate) const fn is_plain_direct_map_compatible<T: Plain>() -> bool {
    cfg!(target_endian = "little")
        && T::DIRECT_MAP_COMPATIBLE
        && T::__DIRECT_MAP_SEAL.is_enabled()
        && core::mem::size_of::<T>() >= T::PLAIN_SIZE
}

/// Authoritative crate-internal check for whether `A: AtomicRow` may be
/// attached directly via `Host::map_readonly_private` or raw-byte page overlay.
#[inline]
pub(crate) const fn is_atomic_direct_map_compatible<A: AtomicRow>() -> bool {
    cfg!(target_endian = "little")
        && A::DIRECT_MAP_COMPATIBLE
        && A::__DIRECT_MAP_SEAL.is_enabled()
        && core::mem::size_of::<A>() >= A::PLAIN_SIZE
}

/// Whether a zero-filled host region is already a chunk of `T::zeroed()`, so it
/// may be published without writing its slots. True only for types the crate
/// certifies for direct mapping: every bit pattern is a valid `T`, and their
/// `zeroed()` (integers, `Handle::INVALID`, and structs of those) is all-zero.
#[inline]
pub(crate) const fn is_plain_zero_fill_init<T: Plain>() -> bool {
    is_plain_direct_map_compatible::<T>()
}

/// Whether a zero-filled host region is already a chunk of `A::new_zeroed()`.
/// True for the direct-map certified types, plus [`crate::SeqLock`] and
/// [`crate::OwnershipWord`]: one zero-initialised `AtomicU32` each, kept out of
/// direct mapping only because their restore sanitises non-zero values.
#[inline]
pub(crate) fn is_atomic_zero_fill_init<A: AtomicRow>() -> bool {
    let a = TypeId::of::<A>();
    is_atomic_direct_map_compatible::<A>()
        || a == TypeId::of::<crate::SeqLock>()
        || a == TypeId::of::<crate::OwnershipWord>()
}

/// Plain, position-independent, zero-padding column row payload.
///
/// Implementors must contain no heap pointers, references, or uninitialized
/// padding bytes. Downstream crates should use [`define_plain!`] to get a
/// compile-time zero-padding check and deterministic byte encoding.
pub trait Plain: Copy + Send + Sync + 'static {
    /// Exact serialized byte length of this row type.
    const PLAIN_SIZE: usize = core::mem::size_of::<Self>();

    /// Whether placing [`Self::PLAIN_SIZE`] little-endian serialized bytes at
    /// byte offset `0` of a zero-filled `size_of::<Self>()` slot matches the
    /// exact in-memory layout of `Self` (required for zero-copy `MAP_PRIVATE`
    /// base-mapped clone restore).
    ///
    /// Defaults to `false`. Manual external `impl Plain` implementations cannot
    /// enable direct mapping (storage also checks the sealed
    /// `__DIRECT_MAP_SEAL`), ensuring types with invalid bit patterns (`bool`,
    /// `char`, enums), `#[repr(Rust)]` layouts, or padding always go through
    /// `read_plain` / `write_plain`.
    const DIRECT_MAP_COMPATIBLE: bool = false;

    /// Internal seal checked alongside [`Self::DIRECT_MAP_COMPATIBLE`].
    #[doc(hidden)]
    const __DIRECT_MAP_SEAL: __seal::DirectMapSeal<Self> = __seal::DirectMapSeal::DISABLED;

    /// Deterministic all-zero instance: the value of every slot of a fresh
    /// chunk, and of a row when it is allocated.
    ///
    /// A fresh chunk of a type the crate certifies for direct mapping (the
    /// built-in impls and [`define_plain!`] structs of them) is zero-filled host
    /// memory published without writing each slot. For any other impl every
    /// slot is written with `zeroed()`, whose bytes need not be zero.
    fn zeroed() -> Self;

    /// Serialize `self` into `dst` (`dst.len() == Self::PLAIN_SIZE`) with
    /// deterministic little-endian bytes and zero uninitialized padding.
    fn write_plain(&self, dst: &mut [u8]);

    /// Deserialize `Self` from `src` (`src.len() == Self::PLAIN_SIZE`).
    fn read_plain(src: &[u8]) -> Self;

    /// Convenience helper returning a newly allocated `Vec<u8>` of exact
    /// deterministic bytes (primarily for hashing, tests, and diagnostics).
    fn to_plain_bytes(&self) -> Vec<u8> {
        let mut buf = vec![0u8; Self::PLAIN_SIZE];
        self.write_plain(&mut buf);
        buf
    }
}

/// Atomic-only column row payload.
///
/// Every field in an `AtomicRow` is an atomic primitive (or [`crate::AtomicHandle`]
/// or [`crate::SeqLock`]). Writers never form `&mut` over an `AtomicColumn`; all
/// updates go through shared `&self` atomic operations.
pub trait AtomicRow: Sized + Send + Sync + 'static {
    /// Deterministic serialized byte width for snapshotting this row.
    const PLAIN_SIZE: usize;

    /// Whether placing [`Self::PLAIN_SIZE`] little-endian serialized bytes at
    /// byte offset `0` of a zero-filled `size_of::<Self>()` slot matches the
    /// exact in-memory layout of `Self` (required for zero-copy `MAP_PRIVATE`
    /// base-mapped clone restore).
    ///
    /// Defaults to `false` (and is always `false` for [`crate::SeqLock`],
    /// [`crate::OwnershipWord`], padded structs, and manual external impls).
    const DIRECT_MAP_COMPATIBLE: bool = false;

    /// Internal seal checked alongside [`Self::DIRECT_MAP_COMPATIBLE`].
    #[doc(hidden)]
    const __DIRECT_MAP_SEAL: __seal::DirectMapSeal<Self> = __seal::DirectMapSeal::DISABLED;

    /// Create a freshly zero-initialized atomic row value: the value of every
    /// slot of a fresh chunk.
    ///
    /// A fresh chunk of a type the crate certifies (the built-in impls and
    /// [`define_atomic_row!`] structs of direct-map certified fields) is
    /// zero-filled host memory published without writing each slot. For any
    /// other impl every slot is written with `new_zeroed()`, whose bytes need
    /// not be zero.
    fn new_zeroed() -> Self;

    /// Reset every atomic field to zero using atomic stores through `&self`
    /// (used when re-initializing a reused slot without forming `&mut`).
    fn reset_atomic(&self);

    /// Capture a deterministic byte snapshot of the row's atomic fields using
    /// `Ordering::Acquire` loads.
    fn snapshot_bytes(&self, dst: &mut [u8]);

    /// Validate serialized bytes (`src.len() == Self::PLAIN_SIZE`) prior to
    /// restoring into a live slot. Overridden by types with restricted value
    /// domains (such as [`crate::OwnershipWord`]) so corrupt snapshots return
    /// `Err(PersistError::CorruptImage(_))` instead of panicking.
    #[inline]
    fn validate_bytes(src: &[u8]) -> Result<(), PersistError> {
        let _ = src;
        Ok(())
    }

    /// Restore the row's atomic fields from deterministic snapshot bytes
    /// through `&self`.
    fn restore_bytes(&self, src: &[u8]);
}

macro_rules! impl_plain_int {
    ($($ty:ty),* $(,)?) => {
        $(
            impl sealed::Sealed for $ty {}
            impl DirectMapSafe for $ty {}

            impl Plain for $ty {
                const PLAIN_SIZE: usize = core::mem::size_of::<Self>();
                const __DIRECT_MAP_SEAL: __seal::DirectMapSeal<Self> =
                    __seal::DirectMapSeal::from_sealed();
                const DIRECT_MAP_COMPATIBLE: bool = Self::__DIRECT_MAP_SEAL.is_enabled();

                #[inline]
                fn zeroed() -> Self {
                    0
                }

                #[inline]
                fn write_plain(&self, dst: &mut [u8]) {
                    debug_assert_eq!(dst.len(), Self::PLAIN_SIZE);
                    dst.copy_from_slice(&self.to_le_bytes());
                }

                #[inline]
                fn read_plain(src: &[u8]) -> Self {
                    debug_assert_eq!(src.len(), Self::PLAIN_SIZE);
                    let mut arr = [0u8; core::mem::size_of::<Self>()];
                    arr.copy_from_slice(src);
                    Self::from_le_bytes(arr)
                }
            }
        )*
    };
}

impl_plain_int!(
    u8, u16, u32, u64, u128, i8, i16, i32, i64, i128, usize, isize
);

impl sealed::Sealed for () {}
impl DirectMapSafe for () {}

impl Plain for () {
    const PLAIN_SIZE: usize = 0;
    const __DIRECT_MAP_SEAL: __seal::DirectMapSeal<Self> = __seal::DirectMapSeal::from_sealed();
    const DIRECT_MAP_COMPATIBLE: bool = Self::__DIRECT_MAP_SEAL.is_enabled();

    #[inline]
    fn zeroed() -> Self {}

    #[inline]
    fn write_plain(&self, dst: &mut [u8]) {
        debug_assert_eq!(dst.len(), 0);
    }

    #[inline]
    fn read_plain(src: &[u8]) -> Self {
        debug_assert_eq!(src.len(), 0);
    }
}

impl<T: DirectMapSafe, const N: usize> sealed::Sealed for [T; N] {}
impl<T: DirectMapSafe, const N: usize> DirectMapSafe for [T; N] {}

impl<T: Plain, const N: usize> Plain for [T; N] {
    const PLAIN_SIZE: usize = T::PLAIN_SIZE * N;
    const __DIRECT_MAP_SEAL: __seal::DirectMapSeal<Self> = __seal::DirectMapSeal::from_inner(
        T::DIRECT_MAP_COMPATIBLE
            && T::__DIRECT_MAP_SEAL.is_enabled()
            && core::mem::size_of::<T>() == T::PLAIN_SIZE,
    );
    const DIRECT_MAP_COMPATIBLE: bool = Self::__DIRECT_MAP_SEAL.is_enabled();

    #[inline]
    fn zeroed() -> Self {
        [T::zeroed(); N]
    }

    #[inline]
    fn write_plain(&self, dst: &mut [u8]) {
        debug_assert_eq!(dst.len(), Self::PLAIN_SIZE);
        let elem = T::PLAIN_SIZE;
        for (i, item) in self.iter().enumerate() {
            item.write_plain(&mut dst[i * elem..(i + 1) * elem]);
        }
    }

    #[inline]
    fn read_plain(src: &[u8]) -> Self {
        debug_assert_eq!(src.len(), Self::PLAIN_SIZE);
        let elem = T::PLAIN_SIZE;
        core::array::from_fn(|i| T::read_plain(&src[i * elem..(i + 1) * elem]))
    }
}

macro_rules! impl_atomic_int {
    ($($atomic:ty => $prim:ty),* $(,)?) => {
        $(
            impl sealed::Sealed for $atomic {}
            impl DirectMapSafe for $atomic {}

            impl AtomicRow for $atomic {
                const PLAIN_SIZE: usize = core::mem::size_of::<$prim>();
                const __DIRECT_MAP_SEAL: __seal::DirectMapSeal<Self> =
                    __seal::DirectMapSeal::from_sealed();
                const DIRECT_MAP_COMPATIBLE: bool = Self::__DIRECT_MAP_SEAL.is_enabled();

                #[inline]
                fn new_zeroed() -> Self {
                    Self::new(0)
                }

                #[inline]
                fn reset_atomic(&self) {
                    self.store(0, Ordering::Relaxed);
                }

                #[inline]
                fn snapshot_bytes(&self, dst: &mut [u8]) {
                    self.load(Ordering::Acquire).write_plain(dst);
                }

                #[inline]
                fn restore_bytes(&self, src: &[u8]) {
                    self.store(<$prim as Plain>::read_plain(src), Ordering::Relaxed);
                }
            }
        )*
    };
}

impl_atomic_int!(
    AtomicU8 => u8,
    AtomicU16 => u16,
    AtomicU32 => u32,
    AtomicU64 => u64,
    AtomicI32 => i32,
    AtomicI64 => i64,
);

impl<A: AtomicRow, const N: usize> AtomicRow for [A; N] {
    const PLAIN_SIZE: usize = A::PLAIN_SIZE * N;
    const __DIRECT_MAP_SEAL: __seal::DirectMapSeal<Self> = __seal::DirectMapSeal::from_inner(
        A::DIRECT_MAP_COMPATIBLE
            && A::__DIRECT_MAP_SEAL.is_enabled()
            && core::mem::size_of::<A>() == A::PLAIN_SIZE,
    );
    const DIRECT_MAP_COMPATIBLE: bool = Self::__DIRECT_MAP_SEAL.is_enabled();

    #[inline]
    fn new_zeroed() -> Self {
        core::array::from_fn(|_| A::new_zeroed())
    }

    #[inline]
    fn reset_atomic(&self) {
        for item in self {
            item.reset_atomic();
        }
    }

    #[inline]
    fn snapshot_bytes(&self, dst: &mut [u8]) {
        debug_assert_eq!(dst.len(), Self::PLAIN_SIZE);
        let elem = A::PLAIN_SIZE;
        for (i, item) in self.iter().enumerate() {
            item.snapshot_bytes(&mut dst[i * elem..(i + 1) * elem]);
        }
    }

    #[inline]
    fn validate_bytes(src: &[u8]) -> Result<(), PersistError> {
        debug_assert_eq!(src.len(), Self::PLAIN_SIZE);
        let elem = A::PLAIN_SIZE;
        for i in 0..N {
            A::validate_bytes(&src[i * elem..(i + 1) * elem])?;
        }
        Ok(())
    }

    #[inline]
    fn restore_bytes(&self, src: &[u8]) {
        debug_assert_eq!(src.len(), Self::PLAIN_SIZE);
        let elem = A::PLAIN_SIZE;
        for (i, item) in self.iter().enumerate() {
            item.restore_bytes(&src[i * elem..(i + 1) * elem]);
        }
    }
}

/// Cache-line-padded wrapper (`#[repr(C, align(64))]`) for hot columns.
///
/// On target Linux servers (64-byte cache lines), wrapping a hot atomic or lock
/// column in `CachePadded<T>` eliminates false sharing across neighbouring rows
/// at the cost of higher memory footprint and more private pages dirtied per
/// clone on read-mostly workloads.
///
/// Note that [`Plain`] / [`AtomicRow`] serialization of `CachePadded<T>` emits
/// only the inner `T::PLAIN_SIZE` bytes (deterministic, no trailing padding
/// bytes exposed).
#[repr(C, align(64))]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct CachePadded<T> {
    pub value: T,
}

impl<T> CachePadded<T> {
    #[inline]
    pub const fn new(value: T) -> Self {
        Self { value }
    }

    #[inline]
    pub fn into_inner(self) -> T {
        self.value
    }
}

impl<T> Deref for CachePadded<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

impl<T> DerefMut for CachePadded<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.value
    }
}

impl<T: Plain> Plain for CachePadded<T> {
    const PLAIN_SIZE: usize = T::PLAIN_SIZE;
    const __DIRECT_MAP_SEAL: __seal::DirectMapSeal<Self> = __seal::DirectMapSeal::from_inner(
        T::DIRECT_MAP_COMPATIBLE
            && T::__DIRECT_MAP_SEAL.is_enabled()
            && core::mem::size_of::<T>() == T::PLAIN_SIZE,
    );
    const DIRECT_MAP_COMPATIBLE: bool = Self::__DIRECT_MAP_SEAL.is_enabled();

    #[inline]
    fn zeroed() -> Self {
        Self { value: T::zeroed() }
    }

    #[inline]
    fn write_plain(&self, dst: &mut [u8]) {
        self.value.write_plain(dst);
    }

    #[inline]
    fn read_plain(src: &[u8]) -> Self {
        Self {
            value: T::read_plain(src),
        }
    }
}

impl<A: AtomicRow> AtomicRow for CachePadded<A> {
    const PLAIN_SIZE: usize = A::PLAIN_SIZE;
    const __DIRECT_MAP_SEAL: __seal::DirectMapSeal<Self> = __seal::DirectMapSeal::from_inner(
        A::DIRECT_MAP_COMPATIBLE
            && A::__DIRECT_MAP_SEAL.is_enabled()
            && core::mem::size_of::<A>() == A::PLAIN_SIZE,
    );
    const DIRECT_MAP_COMPATIBLE: bool = Self::__DIRECT_MAP_SEAL.is_enabled();

    #[inline]
    fn new_zeroed() -> Self {
        Self {
            value: A::new_zeroed(),
        }
    }

    #[inline]
    fn reset_atomic(&self) {
        self.value.reset_atomic();
    }

    #[inline]
    fn snapshot_bytes(&self, dst: &mut [u8]) {
        self.value.snapshot_bytes(dst);
    }

    #[inline]
    fn validate_bytes(src: &[u8]) -> Result<(), PersistError> {
        A::validate_bytes(src)
    }

    #[inline]
    fn restore_bytes(&self, src: &[u8]) {
        self.value.restore_bytes(src);
    }
}

/// Define a `#[repr(C)]` [`Plain`] struct with a **compile-time zero-padding
/// check** and deterministic little-endian byte serialization.
///
/// Compilation fails if any field introduces alignment or trailing padding
/// (`size_of::<Struct>() != sum(size_of::<Field>())`), or if any field does
/// not implement [`Plain`]. Works in `#![forbid(unsafe_code)]` crates.
///
/// # Example
/// ```
/// use rvisor_kernel_table::{define_plain, Plain};
///
/// define_plain! {
///     #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
///     pub struct ExampleRow {
///         pub id: u64,
///         pub flags: u32,
///         pub mode: u32,
///     }
/// }
///
/// let row = ExampleRow { id: 7, flags: 1, mode: 0o644 };
/// assert_eq!(row.to_plain_bytes().len(), 16);
/// ```
#[macro_export]
macro_rules! define_plain {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident $(< $($gen:ident : $bound:path),+ $(,)? >)? {
            $(
                $(#[$fmeta:meta])*
                $fvis:vis $fname:ident : $fty:ty
            ),* $(,)?
        }
    ) => {
        $(#[$meta])*
        #[repr(C)]
        $vis struct $name $(< $($gen : $bound),+ >)? {
            $(
                $(#[$fmeta])*
                $fvis $fname : $fty,
            )*
        }

        impl $(< $($gen : $bound),+ >)? $crate::Plain for $name $(< $($gen),+ >)? {
            const PLAIN_SIZE: usize = {
                let sum = 0usize $( + <$fty as $crate::Plain>::PLAIN_SIZE )*;
                let mem_sum = 0usize $( + ::core::mem::size_of::<$fty>() )*;
                assert!(
                    ::core::mem::size_of::<Self>() == mem_sum,
                    concat!(
                        "Plain struct `",
                        stringify!($name),
                        "` contains implicit padding bytes; reorder fields or add explicit zeroed `_pad` fields"
                    )
                );
                assert!(
                    sum == mem_sum,
                    concat!(
                        "Plain struct `",
                        stringify!($name),
                        "` field PLAIN_SIZE mismatch"
                    )
                );
                sum
            };

            #[doc(hidden)]
            const __DIRECT_MAP_SEAL: $crate::plain::__seal::DirectMapSeal<Self> =
                // SAFETY: `Self` is the `#[repr(C)]` struct declared above from
                // exactly these fields, and `zeroed()` below is fieldwise; the
                // argument is true only without padding and with every field sealed.
                unsafe {
                    $crate::plain::__seal::DirectMapSeal::__from_macro_repr_c(
                        ::core::mem::size_of::<Self>() == <Self as $crate::Plain>::PLAIN_SIZE
                            $(
                                && <$fty as $crate::Plain>::DIRECT_MAP_COMPATIBLE
                                && <$fty as $crate::Plain>::__DIRECT_MAP_SEAL.is_enabled()
                                && ::core::mem::size_of::<$fty>() == <$fty as $crate::Plain>::PLAIN_SIZE
                            )*
                    )
                };

            const DIRECT_MAP_COMPATIBLE: bool =
                <Self as $crate::Plain>::__DIRECT_MAP_SEAL.is_enabled();

            #[inline]
            fn zeroed() -> Self {
                let _ = <Self as $crate::Plain>::PLAIN_SIZE;
                Self {
                    $(
                        $fname: <$fty as $crate::Plain>::zeroed(),
                    )*
                }
            }

            #[inline]
            fn write_plain(&self, dst: &mut [u8]) {
                debug_assert_eq!(dst.len(), <Self as $crate::Plain>::PLAIN_SIZE);
                let mut _off = 0usize;
                $(
                    let _len = <$fty as $crate::Plain>::PLAIN_SIZE;
                    <$fty as $crate::Plain>::write_plain(&self.$fname, &mut dst[_off.._off + _len]);
                    _off += _len;
                )*
                let _ = _off;
            }

            #[inline]
            fn read_plain(src: &[u8]) -> Self {
                debug_assert_eq!(src.len(), <Self as $crate::Plain>::PLAIN_SIZE);
                let mut _off = 0usize;
                $(
                    let _len = <$fty as $crate::Plain>::PLAIN_SIZE;
                    let $fname = <$fty as $crate::Plain>::read_plain(&src[_off.._off + _len]);
                    _off += _len;
                )*
                let _ = _off;
                Self {
                    $( $fname, )*
                }
            }
        }
    };
}

/// Define a `#[repr(C)]` [`AtomicRow`] struct whose fields are all [`AtomicRow`]
/// primitives (`AtomicU32`, `AtomicU64`, `AtomicHandle<K>`, `SeqLock`, etc.).
///
/// Works in `#![forbid(unsafe_code)]` crates.
#[macro_export]
macro_rules! define_atomic_row {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident $(< $($gen:ident : $bound:path),+ $(,)? >)? {
            $(
                $(#[$fmeta:meta])*
                $fvis:vis $fname:ident : $fty:ty
            ),* $(,)?
        }
    ) => {
        $(#[$meta])*
        #[repr(C)]
        $vis struct $name $(< $($gen : $bound),+ >)? {
            $(
                $(#[$fmeta])*
                $fvis $fname : $fty,
            )*
        }

        impl $(< $($gen : $bound),+ >)? $crate::AtomicRow for $name $(< $($gen),+ >)? {
            const PLAIN_SIZE: usize = 0usize $( + <$fty as $crate::AtomicRow>::PLAIN_SIZE )*;

            #[doc(hidden)]
            const __DIRECT_MAP_SEAL: $crate::plain::__seal::DirectMapSeal<Self> =
                // SAFETY: `Self` is the `#[repr(C)]` struct declared above from
                // exactly these fields, and `new_zeroed()` below is fieldwise; the
                // argument is true only without padding and with every field sealed.
                unsafe {
                    $crate::plain::__seal::DirectMapSeal::__from_macro_repr_c(
                        ::core::mem::size_of::<Self>() == <Self as $crate::AtomicRow>::PLAIN_SIZE
                            $(
                                && <$fty as $crate::AtomicRow>::DIRECT_MAP_COMPATIBLE
                                && <$fty as $crate::AtomicRow>::__DIRECT_MAP_SEAL.is_enabled()
                                && ::core::mem::size_of::<$fty>() == <$fty as $crate::AtomicRow>::PLAIN_SIZE
                            )*
                    )
                };

            const DIRECT_MAP_COMPATIBLE: bool =
                <Self as $crate::AtomicRow>::__DIRECT_MAP_SEAL.is_enabled();

            #[inline]
            fn new_zeroed() -> Self {
                Self {
                    $(
                        $fname: <$fty as $crate::AtomicRow>::new_zeroed(),
                    )*
                }
            }

            #[inline]
            fn reset_atomic(&self) {
                $(
                    <$fty as $crate::AtomicRow>::reset_atomic(&self.$fname);
                )*
            }

            #[inline]
            fn snapshot_bytes(&self, dst: &mut [u8]) {
                debug_assert_eq!(dst.len(), <Self as $crate::AtomicRow>::PLAIN_SIZE);
                let mut _off = 0usize;
                $(
                    let _len = <$fty as $crate::AtomicRow>::PLAIN_SIZE;
                    <$fty as $crate::AtomicRow>::snapshot_bytes(&self.$fname, &mut dst[_off.._off + _len]);
                    _off += _len;
                )*
                let _ = _off;
            }

            #[inline]
            fn validate_bytes(src: &[u8]) -> ::core::result::Result<(), $crate::PersistError> {
                debug_assert_eq!(src.len(), <Self as $crate::AtomicRow>::PLAIN_SIZE);
                let mut _off = 0usize;
                $(
                    let _len = <$fty as $crate::AtomicRow>::PLAIN_SIZE;
                    <$fty as $crate::AtomicRow>::validate_bytes(&src[_off.._off + _len])?;
                    _off += _len;
                )*
                let _ = _off;
                ::core::result::Result::Ok(())
            }

            #[inline]
            fn restore_bytes(&self, src: &[u8]) {
                debug_assert_eq!(src.len(), <Self as $crate::AtomicRow>::PLAIN_SIZE);
                let mut _off = 0usize;
                $(
                    let _len = <$fty as $crate::AtomicRow>::PLAIN_SIZE;
                    <$fty as $crate::AtomicRow>::restore_bytes(&self.$fname, &src[_off.._off + _len]);
                    _off += _len;
                )*
                let _ = _off;
            }
        }
    };
}
