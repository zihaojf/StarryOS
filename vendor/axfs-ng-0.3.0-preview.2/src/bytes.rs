// Avoid the freestanding bytewise memcmp for aligned paths and sectors.
#[inline]
pub(crate) fn equal_bytes(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    // SAFETY: u64 admits all bit patterns. Both inputs are immutable, and
    // align_to separates any unaligned head and incomplete trailing word.
    let (lh, lw, lt) = unsafe { left.align_to::<u64>() };
    let (rh, rw, rt) = unsafe { right.align_to::<u64>() };
    if lh.len() != rh.len() {
        return left == right;
    }
    lw.iter().zip(rw).all(|(a, b)| a == b) && lh == rh && lt == rt
}
