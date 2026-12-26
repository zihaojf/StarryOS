//! Standalone differential tests. Run with rustc --edition 2024 --test tests/dbo.rs.
#![allow(dead_code)]
#[path = "../kernel/src/dbo/la_fill.rs"]
mod la_fill;
#[path = "../kernel/src/dbo/la_scan.rs"]
mod la_scan;
#[path = "../kernel/src/dbo/la_sum.rs"]
mod la_sum;
#[path = "../kernel/src/dbo/rv_fill.rs"]
mod rv_fill;

/// A contiguous resident prefix. The first byte outside the slice models
/// an absent page or a permission failure.
struct Memory<'a> {
    base: usize,
    bytes: &'a mut [u8],
}
impl<'a> Memory<'a> {
    fn new(base: usize, bytes: &'a mut [u8]) -> Self {
        Self { base, bytes }
    }
    fn span(&self, addr: usize, n: usize) -> &[u8] {
        let b = self
            .bytes
            .get(addr.wrapping_sub(self.base)..)
            .unwrap_or_default();
        &b[..n.min(b.len())]
    }
    fn read_word(&self, addr: usize) -> Option<usize> {
        Some(usize::from_le_bytes(self.span(addr, 8).try_into().ok()?))
    }
    fn scan(&self, addr: usize, n: usize, other: Option<u8>) -> usize {
        self.span(addr, n)
            .iter()
            .take_while(|&&b| b != 0 && Some(b) != other)
            .count()
    }
    fn sum64(&self, addr: usize, len: usize) -> (usize, usize) {
        let chunks = self.span(addr, len).chunks_exact(8);
        (
            chunks.len() * 8,
            chunks.fold(0usize, |x, b| {
                x.wrapping_add(usize::from_le_bytes(b.try_into().unwrap()))
            }),
        )
    }
    fn fill(&mut self, addr: usize, n: usize, b: u8, step: usize) -> usize {
        let k = self.span(addr, n).len() / step * step;
        if k > 0 {
            self.bytes[addr - self.base..][..k].fill(b);
        }
        k
    }
}

const SCAN_LIMIT: usize = 128 * 1024;
#[path = "../kernel/src/dbo/rv_scan.rs"]
mod rv_scan;
impl Memory<'_> {
    fn scan_carry(&self, addr: usize, n: usize, other: u8) -> usize {
        let m: usize = 0x7efe_fefe_fefe_feff;
        self.span(addr, n)
            .chunks_exact(8)
            .take_while(|bytes| {
                let x = usize::from_le_bytes((*bytes).try_into().unwrap());
                let y = x ^ usize::from_ne_bytes([other; 8]);
                (((x.wrapping_add(m) ^ x) & (y.wrapping_add(m) ^ y)) | m) == usize::MAX
            })
            .count()
            * 8
    }
}
