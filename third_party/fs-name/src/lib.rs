#![no_std]

//! Shared directory-component keys for the VFS and filesystem name indexes.
extern crate alloc;

use alloc::sync::Arc;
use core::hash::{BuildHasher, Hasher};
use foldhash::fast::FixedState;

// Both layers need the same seed, including lookups initiated inside ext4.
// FixedState is const-initialized, avoiding Lazy's atomic/fence on every call.
const HASHER: FixedState = FixedState::with_seed(0x9e37_79b9_7f4a_7c15);

#[inline(always)]
fn hash_short(word: u64) -> u64 {
    let h = word.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    h ^ (h >> 32)
}

/// A borrowed name and its digest. Only constructors in this crate can pair them.
#[derive(Clone, Copy)]
pub struct NameKey<'a> {
    text: &'a str,
    hash: u64,
    short: u64,
    verified: bool,
}

impl<'a> NameKey<'a> {
    /// Convert a NUL-terminated little-endian word to a single non-dot
    /// ASCII component. The spelling and digest come from the same value.
    #[inline(always)]
    pub fn from_ascii_leaf(word: u64, out: &'a mut [u8; 8]) -> Option<Self> {
        const HIGH: u64 = 0x8080_8080_8080_8080;
        const ONES: u64 = 0x0101_0101_0101_0101;
        let nul = word.wrapping_sub(ONES) & !word & HIGH;
        if nul == 0 { return None; }
        let before = nul.wrapping_sub(1) & !nul;
        let len = (((before & HIGH) >> 7).wrapping_mul(ONES) >> 56) as usize;
        let slash = word ^ (ONES * u64::from(b'/'));
        let bad = word | (slash.wrapping_sub(ONES) & !slash);
        // Include all bytes preceding NUL, but ignore any trailing garbage.
        if len == 0 || bad & before & HIGH != 0 { return None; }
        let leaf = word & before;
        if leaf == 0x2e || leaf == 0x2e2e { return None; }
        *out = leaf.to_le_bytes();
        // SAFETY: bad excludes every high bit preceding the first NUL.
        let text = unsafe { core::str::from_utf8_unchecked(&out[..len]) };
        Some(Self { text, hash: hash_short(leaf), short: leaf, verified: true })
    }

    /// Probe only. The result must match a complete, validated directory
    /// spelling before use. In particular this must never construct a name.
    #[inline(always)]
    pub fn probe_short(word: u64) -> Option<(u64, u64)> {
        let nul = word.wrapping_sub(0x0101_0101_0101_0101) & !word & 0x8080_8080_8080_8080;
        let leaf = word & (nul.wrapping_sub(1) & !nul);
        if nul == 0 || leaf == 0 { return None; }
        Some((leaf, hash_short(leaf)))
    }

    /// Fast variant of `from_ascii_leaf` for unlink bursts that avoids
    /// materializing `&str` or writing to a stack buffer.
    #[inline(always)]
    pub fn from_ascii_leaf_short(word: u64) -> Option<(u8, u64, u64)> {
        const HIGH: u64 = 0x8080_8080_8080_8080;
        const ONES: u64 = 0x0101_0101_0101_0101;
        let nul = word.wrapping_sub(ONES) & !word & HIGH;
        if nul == 0 { return None; }
        let before = nul.wrapping_sub(1) & !nul;
        let len = (((before & HIGH) >> 7).wrapping_mul(ONES) >> 56) as u8;
        let slash = word ^ (ONES * u64::from(b'/'));
        let bad = word | (slash.wrapping_sub(ONES) & !slash);
        if len == 0 || bad & before & HIGH != 0 { return None; }
        let leaf = word & before;
        if leaf == 0x2e || leaf == 0x2e2e { return None; }
        Some((len, leaf, hash_short(leaf)))
    }

    #[inline(always)]
    pub fn new(text: &'a str) -> Self {
        // Short components are common in temporary and build directories.
        // Pack their complete spelling once; use an aligned word load at 8 bytes.
        let bytes = text.as_bytes();
        let len = bytes.len();
        if len <= 8 {
            let short = if len == 8 && bytes.as_ptr().addr() & 7 == 0 {
                unsafe { bytes.as_ptr().cast::<u64>().read().to_le() }
            } else {
                let mut w = 0u64;
                for &byte in bytes.iter().rev() {
                    w = (w << 8) | u64::from(byte);
                }
                w
            };
            return Self { text, hash: hash_short(short), short, verified: false };
        }
        let mut state = HASHER.build_hasher();
        state.write(bytes);
        Self { text, hash: state.finish(), short: 0, verified: false }
    }

    #[inline(always)]
    pub fn is_verified_leaf(self) -> bool {
        self.verified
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

#[derive(Debug)]
enum Text {
    Short { len: u8, word: u64 },
    Inline { len: u8, bytes: [u8; INLINE] },
    Shared(Arc<str>),
}

impl Clone for Text {
    #[inline(always)]
    fn clone(&self) -> Self {
        match *self {
            Self::Short { len, word } => Self::Short { len, word },
            Self::Inline { len, bytes } => Self::Inline { len, bytes },
            Self::Shared(ref s) => Self::Shared(Arc::clone(s)),
        }
    }
}

/// Immutable spelling shared by the index, dentry and delayed inode.
#[derive(Clone, Debug)]
pub struct FileName {
    text: Text,
    hash: u64,
}

impl FileName {
    /// Nonzero only for exact, NUL-free ASCII components of 1..=7 bytes.
    /// Check the stored length too, so an embedded NUL cannot alias a key.
    #[inline]
    pub fn short_index_word(&self) -> u64 {
        if let Text::Short { len, word } = self.text {
            let word = u64::from_le(word);
            if NameKey::from_ascii_leaf_short(word) == Some((len, word, self.hash)) {
                return word;
            }
        }
        0
    }

    #[inline(always)]
    pub const fn from_short(len: u8, word: u64, hash: u64) -> Self {
        Self { text: Text::Short { len, word: word.to_le() }, hash }
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        match &self.text {
            Text::Short { len, .. } | Text::Inline { len, .. } => usize::from(*len),
            Text::Shared(s) => s.len(),
        }
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    #[inline]
    pub fn key(&self) -> NameKey<'_> {
        let short = match self.text {
            Text::Short { word, .. } => u64::from_le(word),
            _ => 0,
        };
        NameKey { text: self.as_str(), hash: self.hash, short, verified: false }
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
    pub fn matches_short(&self, len: u8, word: u64, hash: u64) -> bool {
        if self.hash != hash { return false; }
        matches!(self.text, Text::Short { len: l, word: w } if l == len && u64::from_le(w) == word)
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
