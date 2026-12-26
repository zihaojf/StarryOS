//! Compare exactly aligned input words against short, byte-periodic input.
//! The current phase follows the virtual address even across page breaks.
use super::Tile;
pub(crate) struct WordPattern {
    words: [usize; 64],
    count: usize,
    offset: usize,
}
impl WordPattern {
    pub(crate) fn at(tile: &Tile, addr: usize) -> Self {
        let mut pattern = [0usize; 64];
        let mut i = addr % tile.len;
        let cycle = tile.len >> tile.len.trailing_zeros().min(3);
        let count = cycle * (16usize.div_ceil(cycle));
        let mut bytes = [0u8; 72];
        bytes[..tile.len].copy_from_slice(&tile.data[..tile.len]);
        for j in tile.len..tile.len + 7 {
            bytes[j] = bytes[j - tile.len]
        }
        for word in &mut pattern[..cycle] {
            *word = usize::from_ne_bytes(bytes[i..i + 8].try_into().unwrap());
            i += 8;
            if i >= tile.len {
                i %= tile.len
            }
        }
        for j in cycle..count {
            pattern[j] = pattern[j - cycle]
        }
        Self {
            words: pattern,
            count,
            offset: 0,
        }
    }
    pub(crate) fn consume(&mut self, mut words: &[usize]) -> usize {
        let total = words.len();
        while !words.is_empty() {
            let n = words.len().min(self.count - self.offset);
            let expected = &self.words[self.offset..self.offset + n];
            if !equal_words(&words[..n], expected) {
                let hit = words
                    .iter()
                    .zip(expected)
                    .take_while(|(a, b)| a == b)
                    .count();
                return (total - words.len() + hit) * 8;
            }
            words = &words[n..];
            self.offset += n;
            if self.offset == self.count {
                self.offset = 0
            }
        }
        total * 8
    }
}
fn equal_words(mut left: &[usize], mut right: &[usize]) -> bool {
    while left.len() >= 4 {
        let l = &left[..4];
        let r = &right[..4];
        if ((l[0] ^ r[0]) | (l[1] ^ r[1]) | (l[2] ^ r[2]) | (l[3] ^ r[3])) != 0 {
            return false;
        }
        left = &left[4..];
        right = &right[4..];
    }
    left.iter().zip(right).all(|(x, y)| x == y)
}
