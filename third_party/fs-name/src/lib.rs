#![no_std]

//! Shared directory-component keys for the VFS and filesystem name indexes.
extern crate alloc;

use alloc::sync::Arc;
use core::hash::{BuildHasher, Hasher};
use hashbrown::DefaultHashBuilder;
use spin::Lazy;

// Both layers need the same seed, including lookups initiated inside ext4.
static HASHER: Lazy<DefaultHashBuilder> = Lazy::new(DefaultHashBuilder::default);

/// A borrowed name and its digest. Only constructors in this crate can pair them.
#[derive(Clone, Copy)]
pub struct NameKey<'a> {
    text: &'a str,
    hash: u64,
}

impl<'a> NameKey<'a> {
    #[inline]
    pub fn new(text: &'a str) -> Self {
        let mut state = HASHER.build_hasher();
        state.write(text.as_bytes());
        Self { text, hash: state.finish() }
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
        let text = if self.text.len() <= INLINE {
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
        NameKey { text: self.as_str(), hash: self.hash }
    }

    #[inline]
    pub fn hash(&self) -> u64 {
        self.hash
    }

    #[inline]
    pub fn matches(&self, key: NameKey<'_>) -> bool {
        self.hash == key.hash && self.as_str() == key.text
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        match &self.text {
            Text::Inline { len, bytes } => {
                // SAFETY: owned() copies one complete str and stores its byte length.
                unsafe { core::str::from_utf8_unchecked(&bytes[..usize::from(*len)]) }
            }
            Text::Shared(text) => text,
        }
    }
}
