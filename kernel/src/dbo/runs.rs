//! Reuse one successful predicate for aligned runs of identical words.
//! A failed equality comparison never truncates a scan. Resume ordinary
//! per-word evaluation on the first different value.
#[inline(always)]
pub(super) fn accepted(mut words: &[usize], pass: impl Fn(usize) -> bool) -> usize {
    let initial = words.len();
    while let Some((&word, tail)) = words.split_first() {
        if !pass(word) {
            break;
        }
        words = tail;
        if words.len() < 8 || words[0] != word {
            continue;
        }
        while words.len() >= 8 {
            // Unroll the common run. Do not skip any unmatched value.
            if words[0] != word
                || words[1] != word
                || words[2] != word
                || words[3] != word
                || words[4] != word
                || words[5] != word
                || words[6] != word
                || words[7] != word
            {
                break;
            }
            words = &words[8..];
        }
        while words.first() == Some(&word) {
            words = &words[1..];
        }
    }
    initial - words.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accepts_whole_predicate_runs_and_stops_at_exact_first_miss() {
        for period in [1, 2, 3, 7, 8, 9, 16, 99, 512] {
            let mut v: [usize; 512] = core::array::from_fn(|i| 1 + i / period);
            for i in 0..=v.len() {
                assert_eq!(accepted(&v[..i], |x| x != 0), i);
                if i == v.len() {
                    break;
                }
                let prev = v[i];
                v[i] = 0;
                assert_eq!(accepted(&v, |x| x != 0), i);
                v[i] = prev;
            }
        }
    }
    #[test]
    fn differential_for_word_masks_and_carries() {
        let mut seed = 17usize;
        let mut v = [0usize; 512];
        for len in 0..=512 {
            for x in &mut v[..len] {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                *x = if seed & 3 == 0 {
                    seed
                } else {
                    0x8080_8080_8080_8080
                };
            }
            for pattern in [0, 0x8080_8080_8080_8080, usize::MAX] {
                let has = |x: usize| {
                    x.wrapping_sub(0x0101_0101_0101_0101) & !x & 0x8080_8080_8080_8080 == 0
                };
                let pass = |x: usize| has(x) && has(x ^ pattern);
                assert_eq!(
                    accepted(&v[..len], pass),
                    v[..len].iter().take_while(|&&x| pass(x)).count()
                );
            }
        }
    }
}
