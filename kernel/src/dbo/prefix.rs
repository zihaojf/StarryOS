//! Sub-page wrapping sums for an immutable 4 KiB frame. Only a prefix
//! shared by the same pinned bytes can be reused. No address or data
//! fingerprint serves as evidence of equality.
const WORDS: usize = 4096 / 8;
const STRIPE: usize = 32;

#[derive(Clone, Copy)]
pub(super) struct Prefix([usize; WORDS / STRIPE + 1]);

impl Prefix {
    pub(super) fn new(words: &[usize; WORDS]) -> Self {
        let mut sums = [0usize; WORDS / STRIPE + 1];
        for (i, chunk) in words.chunks_exact(STRIPE).enumerate() {
            let block = chunk.iter().fold(0usize, |s, w| s.wrapping_add(*w));
            sums[i + 1] = sums[i].wrapping_add(block);
        }
        Self(sums)
    }

    #[inline]
    pub(super) fn total(&self) -> usize {
        self.0[WORDS / STRIPE]
    }

    #[inline]
    pub(super) fn through(&self, words: &[usize; WORDS], n: usize) -> usize {
        let line = n / STRIPE;
        words[line * STRIPE..n]
            .iter()
            .fold(self.0[line], |s, w| s.wrapping_add(*w))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_subspan_including_empty_and_overflow() {
        let data = core::array::from_fn(|i| {
            ((i as usize).wrapping_mul(0xabcd_0123_fedc_4567)) ^ usize::MAX
        });
        let p = Prefix::new(&data);
        for lo in 0..=WORDS {
            let start = p.through(&data, lo);
            let mut exact = 0usize;
            for hi in lo..=WORDS {
                assert_eq!(p.through(&data, hi).wrapping_sub(start), exact);
                if hi < WORDS {
                    exact = exact.wrapping_add(data[hi]);
                }
            }
        }
        assert_eq!(p.total(), p.through(&data, WORDS));
    }
}
