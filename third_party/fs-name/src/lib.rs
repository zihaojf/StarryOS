#![no_std]

//! Shared directory-component keys for the VFS and filesystem name indexes.
extern crate alloc;

use alloc::sync::Arc;
use core::hash::{BuildHasher, Hasher};
use foldhash::fast::FixedState;

// Both layers need the same seed, including lookups initiated inside ext4.
// FixedState is const-initialized, avoiding Lazy's atomic/fence on every call.
const HASHER: FixedState = FixedState::with_seed(0x9e37_79b9_7f4a_7c15);

/// A borrowed name and its digest. Only constructors in this crate can pair them.
#[derive(Clone, Copy)]
pub struct NameKey<'a> {
    text: &'a str,
    hash: u64,
    short: u64,
}

impl<'a> NameKey<'a> {
    #[inline(always)]
    pub fn new(text: &'a str) -> Self {
        let mut state = HASHER.build_hasher();
        // Short components are common in temporary and build directories.
        // Pack their complete spelling once; use an aligned word load at 8 bytes.
        let bytes = text.as_bytes();
        let len = bytes.len();
        let mut short = 0u64;
        if len <= 8 {
            if len == 8 && bytes.as_ptr().addr() & 7 == 0 {
                short = unsafe { bytes.as_ptr().cast::<u64>().read().to_le() };
            } else {
                for &byte in bytes.iter().rev() {
                    short = (short << 8) | u64::from(byte);
                }
            }
            state.write_u64(short);
        } else {
            state.write(bytes);
        }
        Self { text, hash: state.finish(), short }
    }

    #[inline]
    pub fn text(self) -> &'a str {
        self.text
    }

    #[inline]
    pub fn hash(self) -> u64 {
        self.hash
    }

    /// Include the directory identity in a mount-wide index. A digest hit
    /// still requires a full name and parent comparison.
    #[inline]
    pub fn in_dir(self, parent: u32) -> u64 {
        self.hash ^ u64::from(parent).wrapping_mul(0x9e37_79b9_7f4a_7c15)
    }

    #[inline]
    pub fn owned(self) -> FileName {
        let text = if self.text.len() <= 8 {
            Text::Short { len: self.text.len() as u8, word: self.short.to_le() }
        } else if self.text.len() <= INLINE {
            let mut bytes = [0; INLINE];
            bytes[..self.text.len()].copy_from_slice(self.text.as_bytes());
            Text::Inline { len: self.text.len() as u8, bytes }
        } else {
            Text::Shared(Arc::from(self.text))
        };
        FileName { text, hash: self.hash }
    }
}

const INLINE: usize = 16;

#[derive(Clone, Debug)]
enum Text {
    Short { len: u8, word: u64 },
    Inline { len: u8, bytes: [u8; INLINE] },
    Shared(Arc<str>),
}

/// Immutable spelling shared by the index, dentry and delayed inode.
#[derive(Clone, Debug)]
pub struct FileName {
    text: Text,
    hash: u64,
}

impl FileName {
    #[inline]
    pub fn key(&self) -> NameKey<'_> {
        let short = match self.text {
            Text::Short { word, .. } => u64::from_le(word),
            _ => 0,
        };
        NameKey { text: self.as_str(), hash: self.hash, short }
    }

    #[inline]
    pub fn hash(&self) -> u64 {
        self.hash
    }

    #[inline]
    pub fn matches(&self, key: NameKey<'_>) -> bool {
        if self.hash != key.hash { return false; }
        match self.text {
            Text::Short { len, word } => usize::from(len) == key.text.len()
                && u64::from_le(word) == key.short,
            _ => self.as_str() == key.text,
        }
    }

    #[inline(always)]
    pub fn is_shared(&self) -> bool {
        matches!(self.text, Text::Shared(_))
    }

    #[inline(always)]
    pub fn as_str(&self) -> &str {
        match &self.text {
            Text::Short { len, word } => {
                // SAFETY: owned() stores every byte of a valid str of length
                // at most eight in little-endian memory order, with zero tail.
                unsafe {
                    let bytes = core::slice::from_raw_parts(
                        core::ptr::from_ref(word).cast::<u8>(), usize::from(*len),
                    );
                    core::str::from_utf8_unchecked(bytes)
                }
            }
            Text::Inline { len, bytes } => {
                // SAFETY: owned() copies one complete str and stores its byte length.
                unsafe { core::str::from_utf8_unchecked(&bytes[..usize::from(*len)]) }
            }
            Text::Shared(text) => text,
        }
    }
}
