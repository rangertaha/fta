//! Port contract suites.
//!
//! Each function takes a factory for a **fresh, empty** instance of a port implementation and
//! panics with a descriptive message on the first violation. Adapter crates call these from their
//! own tests:
//!
//! ```
//! fta_testkit::contract::kv_store(fta_testkit::MemKvStore::default);
//! ```

use fta_core::ContentHash;
use fta_spi::ports::{BlobStore, Clock, KvStore};
use pollster::block_on;

/// The [`Clock`] contract: successive readings never go backwards.
pub fn clock<C: Clock>(clock: &C) {
    let mut last = clock.now();
    for _ in 0..1_000 {
        let now = clock.now();
        assert!(now >= last, "clock went backwards: {last} -> {now}");
        last = now;
    }
}

/// The [`BlobStore`] contract.
pub fn blob_store<S: BlobStore>(make: impl Fn() -> S) {
    block_on(async {
        let store = make();
        let data = b"fta blob contract".to_vec();
        let expected = ContentHash::of(&data);

        assert!(
            !store.contains(&expected).await.expect("contains"),
            "empty store reports a blob"
        );
        assert_eq!(
            store.get(&expected).await.expect("get"),
            None,
            "empty store returned bytes"
        );

        let h = store.put(&data).await.expect("put");
        assert_eq!(h, expected, "put must return the SHA-256 of the bytes");
        assert!(
            store.contains(&h).await.expect("contains"),
            "stored blob not found"
        );
        assert_eq!(
            store.get(&h).await.expect("get").as_deref(),
            Some(&data[..]),
            "bytes differ"
        );

        let again = store.put(&data).await.expect("idempotent put");
        assert_eq!(again, h, "put is not idempotent");

        let empty = store.put(b"").await.expect("put empty");
        assert_eq!(empty, ContentHash::of(b""));
        assert_eq!(
            store.get(&empty).await.expect("get empty").as_deref(),
            Some(&b""[..])
        );

        let big: Vec<u8> = (0..1_000_000u32).map(|i| (i % 251) as u8).collect();
        let hb = store.put(&big).await.expect("put large");
        assert_eq!(
            store.get(&hb).await.expect("get large").as_deref(),
            Some(&big[..])
        );
    });
}

/// The [`KvStore`] contract.
pub fn kv_store<S: KvStore>(make: impl Fn() -> S) {
    block_on(async {
        let kv = make();
        assert_eq!(
            kv.get(b"a").await.expect("get"),
            None,
            "empty store returned a value"
        );

        kv.put(b"a", b"1").await.expect("put");
        assert_eq!(kv.get(b"a").await.expect("get").as_deref(), Some(&b"1"[..]));
        kv.put(b"a", b"2").await.expect("overwrite");
        assert_eq!(
            kv.get(b"a").await.expect("get").as_deref(),
            Some(&b"2"[..]),
            "put must overwrite"
        );

        for key in [&b"p/2"[..], b"p/1", b"p/10", b"q/1", b"p"] {
            kv.put(key, key).await.expect("put");
        }
        let scanned: Vec<Vec<u8>> = kv
            .scan_prefix(b"p/")
            .await
            .expect("scan")
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        assert_eq!(
            scanned,
            vec![b"p/1".to_vec(), b"p/10".to_vec(), b"p/2".to_vec()],
            "scan must be prefix-only and sorted"
        );
        assert_eq!(kv.scan_prefix(b"zzz").await.expect("scan").len(), 0);

        assert!(
            kv.delete(b"a").await.expect("delete"),
            "delete of an existing key must return true"
        );
        assert!(
            !kv.delete(b"a").await.expect("delete"),
            "delete of a missing key must return false"
        );
        assert_eq!(kv.get(b"a").await.expect("get"), None);

        kv.put(b"", b"empty key").await.expect("empty key");
        assert_eq!(
            kv.get(b"").await.expect("get").as_deref(),
            Some(&b"empty key"[..])
        );
    });
}
