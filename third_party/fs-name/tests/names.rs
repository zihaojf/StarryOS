use fs_name::{FileName, NameKey};
use hashbrown::HashTable;

#[test]
fn inline_and_shared_storage() {
    for len in [0, 1, 15, 16, 17, 63, 255] {
        let text = "x".repeat(len);
        let key = NameKey::new(&text);
        let original = key.owned();
        let clones = [original.clone(), original.clone(), original.clone()];
        for name in &clones {
            assert!(name.matches(key));
            assert_eq!(name.key().hash(), NameKey::new(&text).hash());
            assert_eq!(
                name.as_str().as_ptr() == original.as_str().as_ptr(),
                len > 16
            );
        }
        drop(original);
        assert_eq!(clones[0].as_str(), text);
    }
}

#[test]
fn rehash_preserves_parent_and_spelling() {
    let mut entries = HashTable::new();
    let hash = |(parent, name): &(u32, FileName)| name.key().in_dir(*parent);
    for parent in 0..256 {
        for suffix in ["a", "b", "目录"] {
            let name = NameKey::new(&format!("prefix-0123456789-{suffix}")).owned();
            let entry = (parent, name);
            entries.insert_unique(hash(&entry), entry, hash);
        }
    }
    for parent in (0..256).rev() {
        for suffix in ["a", "b", "目录"] {
            let text = format!("prefix-0123456789-{suffix}");
            let key = NameKey::new(&text);
            let slot = entries
                .find_entry(key.in_dir(parent), |(p, name)| {
                    *p == parent && name.matches(key)
                })
                .unwrap();
            let _ = slot.remove();
        }
    }
    assert!(entries.is_empty());
}
