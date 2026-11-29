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

use core::ops::{Deref, DerefMut};
use core::sync::atomic::{
    AtomicI32, AtomicI64, AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering,
};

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
    const DIRECT_MAP_COMPATIBLE: bool =
        cfg!(target_endian = "little") && core::mem::size_of::<Self>() == Self::PLAIN_SIZE;

    /// Deterministic all-zero instance.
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
    const DIRECT_MAP_COMPATIBLE: bool =
        cfg!(target_endian = "little") && core::mem::size_of::<Self>() == Self::PLAIN_SIZE;

    /// Create a freshly zero-initialized atomic row value (used when
    /// initializing a newly allocated chunk before publication).
    fn new_zeroed() -> Self;

    /// Reset every atomic field to zero using atomic stores through `&self`
    /// (used when re-initializing a reused slot without forming `&mut`).
    fn reset_atomic(&self);

    /// Capture a deterministic byte snapshot of the row's atomic fields (caller
    /// ensures quiescent/locked snapshot safe point).
    fn snapshot_bytes(&self, dst: &mut [u8]);

    /// Restore the row's atomic fields from deterministic snapshot bytes
    /// through `&self`.
    fn restore_bytes(&self, src: &[u8]);
}

macro_rules! impl_plain_int {
    ($($ty:ty),* $(,)?) => {
        $(
            impl Plain for $ty {
                const PLAIN_SIZE: usize = core::mem::size_of::<Self>();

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

impl Plain for () {
    const PLAIN_SIZE: usize = 0;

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

impl<T: Plain, const N: usize> Plain for [T; N] {
    const PLAIN_SIZE: usize = T::PLAIN_SIZE * N;
    const DIRECT_MAP_COMPATIBLE: bool =
        T::DIRECT_MAP_COMPATIBLE && core::mem::size_of::<T>() == T::PLAIN_SIZE;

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
            impl AtomicRow for $atomic {
                const PLAIN_SIZE: usize = core::mem::size_of::<$prim>();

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
                    self.load(Ordering::Relaxed).write_plain(dst);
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
    const DIRECT_MAP_COMPATIBLE: bool =
        A::DIRECT_MAP_COMPATIBLE && core::mem::size_of::<A>() == A::PLAIN_SIZE;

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
    const DIRECT_MAP_COMPATIBLE: bool =
        T::DIRECT_MAP_COMPATIBLE && core::mem::size_of::<T>() == T::PLAIN_SIZE;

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
    const DIRECT_MAP_COMPATIBLE: bool =
        A::DIRECT_MAP_COMPATIBLE && core::mem::size_of::<A>() == A::PLAIN_SIZE;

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

            const DIRECT_MAP_COMPATIBLE: bool = cfg!(target_endian = "little")
                && ::core::mem::size_of::<Self>() == Self::PLAIN_SIZE
                $( && <$fty as $crate::Plain>::DIRECT_MAP_COMPATIBLE )*;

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

            const DIRECT_MAP_COMPATIBLE: bool = cfg!(target_endian = "little")
                && ::core::mem::size_of::<Self>() == Self::PLAIN_SIZE
                $( && <$fty as $crate::AtomicRow>::DIRECT_MAP_COMPATIBLE )*;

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
