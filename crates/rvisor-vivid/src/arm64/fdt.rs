//! Minimal big-endian Flattened Devicetree (DTB v17) writer.
//!
//! Format source: Devicetree Specification v0.4, Chapter 5.

use std::collections::HashMap;

use crate::error::Error;

const FDT_MAGIC: u32 = 0xd00d_feed; // Devicetree Specification v0.4 §5.2
const FDT_VERSION: u32 = 17; // Devicetree Specification v0.4 §5.2
const FDT_LAST_COMP_VERSION: u32 = 16; // Devicetree Specification v0.4 §5.2
const FDT_HEADER_SIZE: usize = 40; // Devicetree Specification v0.4 §5.2 (10 * u32)
const FDT_RSVMAP_ENTRY_SIZE: usize = 16; // Devicetree Specification v0.4 §5.3 (2 * u64)
const FDT_TOKEN_SIZE: usize = 4; // Devicetree Specification v0.4 §5.4.1
const FDT_PROP_HEADER_SIZE: usize = 12; // Devicetree Specification v0.4 §5.4.1 (token + len + nameoff)

const FDT_BEGIN_NODE: u32 = 1; // Devicetree Specification v0.4 §5.4.1
const FDT_END_NODE: u32 = 2; // Devicetree Specification v0.4 §5.4.1
const FDT_PROP: u32 = 3; // Devicetree Specification v0.4 §5.4.1
const FDT_END: u32 = 9; // Devicetree Specification v0.4 §5.4.1

const FDT_ALIGN: usize = 4; // Devicetree Specification v0.4 §5.4.1 (32-bit aligned tokens)

const _: () = {
    // Devicetree Specification v0.4 §5.3 & §5.6: rsvmap must be 8-byte aligned; struct 4-byte aligned.
    assert!(FDT_HEADER_SIZE.is_multiple_of(8));
    assert!((FDT_HEADER_SIZE + FDT_RSVMAP_ENTRY_SIZE).is_multiple_of(4));
};

fn align4(len: usize) -> Option<usize> {
    let rem = len % FDT_ALIGN;
    if rem == 0 {
        Some(len)
    } else {
        len.checked_add(FDT_ALIGN - rem)
    }
}

fn is_valid_non_root_name(name: &str) -> bool {
    !name.is_empty() && !name.as_bytes().contains(&0) && !name.as_bytes().contains(&b'/')
}

struct NodeState {
    has_child: bool,
}

/// Streaming writer for a version-17 Flattened Devicetree blob (DTB).
pub struct FdtWriter {
    max_size: usize,
    dt_struct: Vec<u8>,
    dt_strings: Vec<u8>,
    string_offsets: HashMap<String, u32>,
    open_nodes: Vec<NodeState>,
    root_closed: bool,
}

impl FdtWriter {
    /// Creates a new FDT writer whose finished blob may not exceed `max_size` bytes.
    pub fn new(max_size: usize) -> Self {
        Self {
            max_size,
            dt_struct: Vec::new(),
            dt_strings: Vec::new(),
            string_offsets: HashMap::new(),
            open_nodes: Vec::new(),
            root_closed: false,
        }
    }

    fn check_capacity(&self, added_struct: usize, added_strings: usize) -> Result<(), Error> {
        let fixed = FDT_HEADER_SIZE + FDT_RSVMAP_ENTRY_SIZE + FDT_TOKEN_SIZE;
        let struct_total =
            self.dt_struct
                .len()
                .checked_add(added_struct)
                .ok_or(Error::FdtTooLarge {
                    size: usize::MAX,
                    max: self.max_size,
                })?;
        let strings_total =
            self.dt_strings
                .len()
                .checked_add(added_strings)
                .ok_or(Error::FdtTooLarge {
                    size: usize::MAX,
                    max: self.max_size,
                })?;
        let total = fixed
            .checked_add(struct_total)
            .and_then(|v| v.checked_add(strings_total))
            .ok_or(Error::FdtTooLarge {
                size: usize::MAX,
                max: self.max_size,
            })?;
        if total > self.max_size || u32::try_from(total).is_err() {
            return Err(Error::FdtTooLarge {
                size: total,
                max: self.max_size,
            });
        }
        Ok(())
    }

    /// Opens a node. The root node must be named `""`; child nodes must be non-empty and free of
    /// NUL and `/`.
    pub fn begin_node(&mut self, name: &str) -> Result<(), Error> {
        if self.open_nodes.is_empty() {
            if self.root_closed {
                return Err(Error::FdtMultipleRoots);
            }
            if !name.is_empty() {
                return Err(Error::FdtInvalidName);
            }
        } else if !is_valid_non_root_name(name) {
            return Err(Error::FdtInvalidName);
        }

        let name_with_nul = name.len().checked_add(1).ok_or(Error::FdtTooLarge {
            size: usize::MAX,
            max: self.max_size,
        })?;
        let padded = align4(name_with_nul).ok_or(Error::FdtTooLarge {
            size: usize::MAX,
            max: self.max_size,
        })?;
        let added_struct = FDT_TOKEN_SIZE
            .checked_add(padded)
            .ok_or(Error::FdtTooLarge {
                size: usize::MAX,
                max: self.max_size,
            })?;
        self.check_capacity(added_struct, 0)?;

        if let Some(parent) = self.open_nodes.last_mut() {
            parent.has_child = true;
        }
        self.open_nodes.push(NodeState { has_child: false });

        self.dt_struct
            .extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
        self.dt_struct.extend_from_slice(name.as_bytes());
        self.dt_struct.push(0);
        let pad = padded - name_with_nul;
        self.dt_struct.resize(self.dt_struct.len() + pad, 0);
        Ok(())
    }

    /// Closes the innermost open node.
    pub fn end_node(&mut self) -> Result<(), Error> {
        if self.open_nodes.is_empty() {
            return Err(Error::FdtNoOpenNode);
        }
        self.check_capacity(FDT_TOKEN_SIZE, 0)?;

        self.open_nodes.pop();
        if self.open_nodes.is_empty() {
            self.root_closed = true;
        }
        self.dt_struct
            .extend_from_slice(&FDT_END_NODE.to_be_bytes());
        Ok(())
    }

    /// Validates property state, name, and size cap, emits the `FDT_PROP` header, and returns the
    /// number of zero padding bytes to append after writing `value_len` payload bytes.
    fn prepare_prop(&mut self, name: &str, value_len: usize) -> Result<usize, Error> {
        let Some(current) = self.open_nodes.last() else {
            return Err(Error::FdtNoOpenNode);
        };
        if current.has_child {
            return Err(Error::FdtPropertyAfterChild);
        }
        if !is_valid_non_root_name(name) {
            return Err(Error::FdtInvalidName);
        }

        let len_u32 = u32::try_from(value_len).map_err(|_| Error::FdtTooLarge {
            size: value_len,
            max: self.max_size,
        })?;
        let padded = align4(value_len).ok_or(Error::FdtTooLarge {
            size: usize::MAX,
            max: self.max_size,
        })?;
        let added_struct = FDT_PROP_HEADER_SIZE
            .checked_add(padded)
            .ok_or(Error::FdtTooLarge {
                size: usize::MAX,
                max: self.max_size,
            })?;
        let added_strings = if self.string_offsets.contains_key(name) {
            0
        } else {
            name.len().checked_add(1).ok_or(Error::FdtTooLarge {
                size: usize::MAX,
                max: self.max_size,
            })?
        };
        self.check_capacity(added_struct, added_strings)?;

        let nameoff = if let Some(&off) = self.string_offsets.get(name) {
            off
        } else {
            let off = u32::try_from(self.dt_strings.len()).map_err(|_| Error::FdtTooLarge {
                size: self.dt_strings.len(),
                max: self.max_size,
            })?;
            self.dt_strings.extend_from_slice(name.as_bytes());
            self.dt_strings.push(0);
            self.string_offsets.insert(name.to_owned(), off);
            off
        };

        self.dt_struct.extend_from_slice(&FDT_PROP.to_be_bytes());
        self.dt_struct.extend_from_slice(&len_u32.to_be_bytes());
        self.dt_struct.extend_from_slice(&nameoff.to_be_bytes());
        Ok(padded - value_len)
    }

    /// Appends an empty (boolean) property.
    pub fn prop_empty(&mut self, name: &str) -> Result<(), Error> {
        self.prop_bytes(name, &[])
    }

    /// Appends a single big-endian `u32` cell property.
    pub fn prop_u32(&mut self, name: &str, value: u32) -> Result<(), Error> {
        self.prop_bytes(name, &value.to_be_bytes())
    }

    /// Appends a single big-endian `u64` property (two 32-bit cells).
    pub fn prop_u64(&mut self, name: &str, value: u64) -> Result<(), Error> {
        self.prop_bytes(name, &value.to_be_bytes())
    }

    /// Appends a sequence of big-endian `u32` cells.
    pub fn prop_cells(&mut self, name: &str, cells: &[u32]) -> Result<(), Error> {
        let byte_len = cells.len().checked_mul(4).ok_or(Error::FdtTooLarge {
            size: usize::MAX,
            max: self.max_size,
        })?;
        let pad = self.prepare_prop(name, byte_len)?;
        for &cell in cells {
            self.dt_struct.extend_from_slice(&cell.to_be_bytes());
        }
        self.dt_struct.resize(self.dt_struct.len() + pad, 0);
        Ok(())
    }

    /// Appends a NUL-terminated string property.
    pub fn prop_str(&mut self, name: &str, value: &str) -> Result<(), Error> {
        if value.as_bytes().contains(&0) {
            return Err(Error::FdtStringContainsNul);
        }
        let byte_len = value.len().checked_add(1).ok_or(Error::FdtTooLarge {
            size: usize::MAX,
            max: self.max_size,
        })?;
        let pad = self.prepare_prop(name, byte_len)?;
        self.dt_struct.extend_from_slice(value.as_bytes());
        self.dt_struct.push(0);
        self.dt_struct.resize(self.dt_struct.len() + pad, 0);
        Ok(())
    }

    /// Appends a concatenated list of NUL-terminated strings.
    pub fn prop_str_list(&mut self, name: &str, values: &[&str]) -> Result<(), Error> {
        let mut byte_len = 0usize;
        for &s in values {
            if s.as_bytes().contains(&0) {
                return Err(Error::FdtStringContainsNul);
            }
            let elem_len = s.len().checked_add(1).ok_or(Error::FdtTooLarge {
                size: usize::MAX,
                max: self.max_size,
            })?;
            byte_len = byte_len.checked_add(elem_len).ok_or(Error::FdtTooLarge {
                size: usize::MAX,
                max: self.max_size,
            })?;
        }
        let pad = self.prepare_prop(name, byte_len)?;
        for &s in values {
            self.dt_struct.extend_from_slice(s.as_bytes());
            self.dt_struct.push(0);
        }
        self.dt_struct.resize(self.dt_struct.len() + pad, 0);
        Ok(())
    }

    /// Appends a raw byte-slice property.
    pub fn prop_bytes(&mut self, name: &str, value: &[u8]) -> Result<(), Error> {
        let pad = self.prepare_prop(name, value.len())?;
        self.dt_struct.extend_from_slice(value);
        self.dt_struct.resize(self.dt_struct.len() + pad, 0);
        Ok(())
    }

    /// Finalizes the DTB header, memory-reservation terminator, structure block, and strings block.
    pub fn finish(mut self, boot_cpuid_phys: u32) -> Result<Vec<u8>, Error> {
        if !self.open_nodes.is_empty() {
            return Err(Error::FdtUnclosedNode);
        }
        if !self.root_closed {
            return Err(Error::FdtMissingRoot);
        }
        self.check_capacity(0, 0)?;

        self.dt_struct.extend_from_slice(&FDT_END.to_be_bytes());

        let off_mem_rsvmap = FDT_HEADER_SIZE;
        let off_dt_struct = off_mem_rsvmap + FDT_RSVMAP_ENTRY_SIZE;
        let size_dt_struct = self.dt_struct.len();
        let off_dt_strings =
            off_dt_struct
                .checked_add(size_dt_struct)
                .ok_or(Error::FdtTooLarge {
                    size: usize::MAX,
                    max: self.max_size,
                })?;
        let size_dt_strings = self.dt_strings.len();
        let totalsize = off_dt_strings
            .checked_add(size_dt_strings)
            .ok_or(Error::FdtTooLarge {
                size: usize::MAX,
                max: self.max_size,
            })?;

        if totalsize > self.max_size {
            return Err(Error::FdtTooLarge {
                size: totalsize,
                max: self.max_size,
            });
        }

        let to_u32 = |v: usize| -> Result<u32, Error> {
            u32::try_from(v).map_err(|_| Error::FdtTooLarge {
                size: totalsize,
                max: self.max_size,
            })
        };

        let header = [
            FDT_MAGIC,
            to_u32(totalsize)?,
            to_u32(off_dt_struct)?,
            to_u32(off_dt_strings)?,
            to_u32(off_mem_rsvmap)?,
            FDT_VERSION,
            FDT_LAST_COMP_VERSION,
            boot_cpuid_phys,
            to_u32(size_dt_strings)?,
            to_u32(size_dt_struct)?,
        ];

        let mut out = Vec::with_capacity(totalsize);
        for word in header {
            out.extend_from_slice(&word.to_be_bytes());
        }
        out.extend_from_slice(&[0u8; FDT_RSVMAP_ENTRY_SIZE]);
        out.extend_from_slice(&self.dt_struct);
        out.extend_from_slice(&self.dt_strings);
        Ok(out)
    }
}

#[cfg(test)]
#[path = "fdt_tests.rs"]
mod tests;

#[cfg(test)]
pub(super) use tests::test_reader;
