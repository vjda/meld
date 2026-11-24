//! Temporary exclusions of one folder comparison tab (S2, S4, S10).
//!
//! An exclusion is a row key: the names of the entries from the root
//! down, as the scan builds them. The tab stores the keys, and the
//! folder scan hides them in every pane (meld-files). This module keeps
//! the stored set in canonical shape: no empty key, no duplicate, and
//! no key below another stored key, so one stored folder stands for its
//! whole subtree (S4).

/// Adds `key` to `excluded`
///
/// Ignores the empty key, which names the root row that is never
/// excluded (S3), and a key below a stored key, which is already
/// hidden. A stored key below `key` is absorbed: the new folder hides
/// its subtree, so its children leave the stored set (S4). The key is
/// never stored twice.
pub fn absorb(excluded: &mut Vec<Vec<String>>, key: &[String]) {
    if key.is_empty() || excluded.iter().any(|stored| above(stored, key)) {
        return;
    }
    excluded.retain(|stored| !above(key, stored));
    // A stored copy keeps its place; a repeated copy is dropped
    let mut stored = false;
    excluded.retain(|existing| {
        let same = existing.as_slice() == key;
        let keep = !same || !stored;
        stored |= same;
        keep
    });
    if !stored {
        excluded.push(key.to_vec());
    }
}

/// Removes `key` from `excluded`, and only that exact key
///
/// A child key that this exclusion absorbed is not restored: the tab
/// never stored it.
pub fn restore(excluded: &mut Vec<Vec<String>>, key: &[String]) {
    excluded.retain(|stored| stored.as_slice() != key);
}

/// Whether `key` is a proper ancestor of `other`
fn above(key: &[String], other: &[String]) -> bool {
    key.len() < other.len() && other[..key.len()] == *key
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn absorb_adds_one_key() {
        let mut excluded = Vec::new();
        absorb(&mut excluded, &key(&["noise.log"]));
        assert_eq!(excluded, [key(&["noise.log"])]);

        let mut excluded = vec![key(&["noise.log"])];
        absorb(&mut excluded, &key(&["build", "cache"]));
        assert_eq!(excluded, [key(&["noise.log"]), key(&["build", "cache"])]);
    }

    #[test]
    fn absorb_removes_the_stored_keys_below_the_new_key() {
        let mut excluded = vec![
            key(&["skip", "deep"]),
            key(&["other"]),
            key(&["skip", "deeper", "deepest"]),
        ];
        absorb(&mut excluded, &key(&["skip"]));
        assert_eq!(
            excluded,
            [key(&["other"]), key(&["skip"])],
            "a folder absorbs its stored children (S4)"
        );
    }

    #[test]
    fn absorb_ignores_the_empty_key() {
        let mut excluded = vec![key(&["noise.log"])];
        absorb(&mut excluded, &[]);
        assert_eq!(
            excluded,
            [key(&["noise.log"])],
            "the root is never excluded (S3)"
        );

        let mut excluded = Vec::new();
        absorb(&mut excluded, &[]);
        assert!(excluded.is_empty());
    }

    #[test]
    fn absorb_ignores_a_key_below_a_stored_ancestor() {
        let mut excluded = vec![key(&["skip"])];
        absorb(&mut excluded, &key(&["skip", "deep"]));
        assert_eq!(
            excluded,
            [key(&["skip"])],
            "a stored folder already hides the key (S4)"
        );
    }

    #[test]
    fn absorb_never_stores_duplicates() {
        let mut excluded = Vec::new();
        absorb(&mut excluded, &key(&["noise.log"]));
        absorb(&mut excluded, &key(&["noise.log"]));
        assert_eq!(excluded, [key(&["noise.log"])]);

        let mut excluded = vec![key(&["noise.log"]), key(&["noise.log"])];
        absorb(&mut excluded, &key(&["noise.log"]));
        assert_eq!(excluded, [key(&["noise.log"])]);
    }

    #[test]
    fn restore_removes_exact_keys_only() {
        let mut excluded = vec![key(&["skip", "deep"]), key(&["skip"]), key(&["noise.log"])];
        restore(&mut excluded, &key(&["skip"]));
        assert_eq!(
            excluded,
            [key(&["skip", "deep"]), key(&["noise.log"])],
            "restore removes the exact key, not its children or parent"
        );

        restore(&mut excluded, &key(&["absent"]));
        assert_eq!(excluded, [key(&["skip", "deep"]), key(&["noise.log"])]);
    }
}
