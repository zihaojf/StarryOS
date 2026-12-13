// Standalone host test, compiled with rustc --edition=2024 --test.
// Supply only the block-device types used by the production cache.
extern crate alloc;
extern crate self as lwext4_rust;

#[path = "../../vendor/axfs-ng-0.3.0-preview.2/src/bytes.rs"]
mod bytes;
use bytes::equal_bytes;

#[test]
fn prefix_comparison_covers_word_boundaries_and_unaligned_inputs() {
    let data: Vec<u8> = (0..160).map(|i| i as u8).collect();
    let mut other = [0; 160];
    for len in [0, 1, 7, 8, 9, 15, 16, 17, 31, 64, 127, 128, 129] {
        for a in 0..8 {
            for b in 0..8 {
                let left = &data[a..a + len];
                let right = &mut other[b..b + len + 1];
                right[..len].copy_from_slice(left);
                assert!(!equal_bytes(left, right));
                assert!(equal_bytes(left, &right[..len]));
                for i in 0..len {
                    right[i] ^= 0xff;
                    assert!(!equal_bytes(left, &right[..len]));
                    right[i] ^= 0xff;
                }
            }
        }
    }
}

pub const EXT4_DEV_BSIZE: usize = 512;
pub type Ext4Result<T> = Result<T, ()>;

#[allow(dead_code)]
mod cache {
    include!("../../vendor/axfs-ng-0.3.0-preview.2/src/fs/ext4/block_cache.rs");

    fn put(cache: &mut BlockCache, page: u64, value: u8) {
        assert!(
            cache
                .write_back(
                    page * SECTORS_PER_PAGE,
                    &[value; PAGE_BYTES],
                    |_, _| panic!("unexpected write")
                )
                .unwrap()
        );
    }

    #[test]
    fn failed_collision_keeps_every_dirty_page_for_retry() {
        let mut c = BlockCache::new();
        for i in 0..3 {
            put(&mut c, i, i as u8 + 1);
        }
        let conflict = CACHE_PAGES as u64 * SECTORS_PER_PAGE;
        assert!(
            c.write_back(conflict, &[42; PAGE_BYTES], |s, b| {
                assert_eq!((s, b.len()), (0, 3 * PAGE_BYTES));
                Err(())
            })
            .is_err()
        );
        assert_eq!(c.dirty_count, 3);
        for i in 0..3 {
            assert!(c.matches(i * SECTORS_PER_PAGE, &[i as u8 + 1; PAGE_BYTES]));
        }
        assert!(
            c.write_back(conflict, &[42; PAGE_BYTES], |s, b| {
                assert_eq!((s, b.len()), (0, 3 * PAGE_BYTES));
                for (n, page) in b.chunks_exact(PAGE_BYTES).enumerate() {
                    assert!(page.iter().all(|&v| v == n as u8 + 1));
                }
                Ok(())
            })
            .unwrap()
        );
        assert_eq!(c.dirty_count, 1);
        c.flush_all(|s, b| {
            assert_eq!(s, conflict);
            assert_eq!(b, &[42; PAGE_BYTES]);
            Ok(())
        })
        .unwrap();
        assert_eq!(c.dirty_count, 0);
    }

    #[test]
    fn runs_stop_on_holes_aliases_clean_pages_and_size_limit() {
        let mut c = BlockCache::new();
        let n = WRITEBACK_PAGES as u64;
        for i in 0..n + 2 {
            put(&mut c, i, 7);
        }
        put(&mut c, n + 2 + CACHE_PAGES as u64, 3);
        put(&mut c, n + 4, 4);
        c.remember((n + 5) * SECTORS_PER_PAGE, &[6; PAGE_BYTES], |_, _| Err(()))
            .unwrap();
        put(&mut c, n + 6, 5);
        let mut runs = Vec::new();
        c.flush_all(|s, b| {
            runs.push((s / SECTORS_PER_PAGE, b.len() / PAGE_BYTES));
            Ok(())
        })
        .unwrap();
        assert_eq!(
            runs,
            [
                (0, WRITEBACK_PAGES),
                (n, 2),
                (n + 2 + CACHE_PAGES as u64, 1),
                (n + 4, 1),
                (n + 6, 1)
            ]
        );
        assert_eq!(c.dirty_count, 0);
    }

    #[test]
    fn mixed_read_and_eviction_preserve_dirty_data() {
        let mut c = BlockCache::new();
        let last = CACHE_PAGES as u64 - 1;
        put(&mut c, last, 91);
        put(&mut c, last + 1, 92);
        let start = (last - 1) * SECTORS_PER_PAGE;
        let mut b = vec![0; 2 * PAGE_BYTES];
        assert!(!c.read(start, &mut b));
        assert!(c.prepare_read(start, b.len(), |_, _| Err(())).is_err());
        assert_eq!(c.dirty_count, 2);
        c.prepare_read(start, b.len(), |s, d| {
            assert_eq!(s, last * SECTORS_PER_PAGE);
            assert_eq!(d, &[91; PAGE_BYTES]);
            Ok(())
        })
        .unwrap();
        assert_eq!(c.dirty_count, 1);
        c.remember(0, &[6; PAGE_BYTES], |s, d| {
            assert_eq!(s, (last + 1) * SECTORS_PER_PAGE);
            assert_eq!(d, &[92; PAGE_BYTES]);
            Ok(())
        })
        .unwrap();
        assert_eq!(c.dirty_count, 0);
    }

    #[test]
    fn overlapping_writes_and_reads_match_a_plain_device() {
        // Use the same low slot numbers in two distant device ranges.
        let mut cache = BlockCache::new();
        let mut disk = vec![0u8; (CACHE_PAGES + 64) * PAGE_BYTES];
        let mut expected = disk.clone();
        let mut seed = 42u32;
        for step in 0..2048 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let page = (seed as usize % 48) + ((seed >> 31) as usize * CACHE_PAGES);
            let offset = if step % 4 == 0 {
                ((seed >> 7) % 8) as usize
            } else {
                0
            };
            let sector = page as u64 * SECTORS_PER_PAGE + offset as u64;
            let len = if step % 4 == 0 {
                (1 + ((seed >> 11) % 63) as usize) * EXT4_DEV_BSIZE
            } else {
                (1 + ((seed >> 11) % 12) as usize) * PAGE_BYTES
            };
            let start = sector as usize * EXT4_DEV_BSIZE;
            let range = start..start + len;
            let write = |dst: &mut [u8], s: u64, bytes: &[u8]| {
                let i = s as usize * EXT4_DEV_BSIZE;
                dst[i..i + bytes.len()].copy_from_slice(bytes);
                Ok(())
            };
            if step % 3 == 0 {
                let mut data = vec![0; len];
                if !cache.read(sector, &mut data) {
                    cache
                        .prepare_read(sector, len, |s, b| write(&mut disk, s, b))
                        .unwrap();
                    data.copy_from_slice(&disk[range.clone()]);
                    cache
                        .remember(sector, &data, |s, b| write(&mut disk, s, b))
                        .unwrap();
                }
                assert!(data == expected[range], "read mismatch at step {step}");
            } else {
                let data = vec![(seed >> 19) as u8; len];
                expected[range.clone()].copy_from_slice(&data);
                if !cache
                    .write_back(sector, &data, |s, b| write(&mut disk, s, b))
                    .unwrap()
                {
                    disk[range].copy_from_slice(&data);
                    cache
                        .remember(sector, &data, |s, b| write(&mut disk, s, b))
                        .unwrap();
                }
            }
        }
        cache
            .flush_all(|s, bytes| {
                let i = s as usize * EXT4_DEV_BSIZE;
                disk[i..i + bytes.len()].copy_from_slice(bytes);
                Ok(())
            })
            .unwrap();
        assert!(disk == expected);
    }
}
