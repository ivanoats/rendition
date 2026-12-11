//! In-process transform cache.
//!
//! Caches fully-transformed image responses so that identical requests bypass
//! the libvips pipeline entirely.  The cache is keyed on a SHA-256 digest of
//! the asset path combined with the canonical serialisation of the transform
//! parameters, so two requests that differ only in URL query-parameter order
//! are treated as identical.
//!
//! # Capacity and expiry
//!
//! [`MokaTransformCache`] is backed by [`moka`]'s synchronous bounded cache.
//! Capacity and TTL are configured from [`crate::config::AppConfig`] fields
//! `cache_max_entries` and `cache_ttl_seconds`.
//!
//! # Path-based invalidation
//!
//! Each entry records its source and optional watermark. Moka invalidates entries
//! derived from either asset, including variants currently awaiting eviction.

use bytes::Bytes;
use moka::sync::Cache as MokaCache;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use crate::transform::TransformParams;

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// SHA-256 digest used as the cache key.
///
/// 32 bytes = 256 bits — collision-resistant for this workload.
pub type CacheKey = [u8; 32];

/// A fully-transformed image response ready to serve directly to a client.
#[derive(Clone)]
pub struct CachedResponse {
    /// Encoded image bytes (e.g. a WebP or AVIF buffer).
    ///
    /// Uses [`Bytes`] for O(1) reference-counted cloning — critical for a
    /// CDN where every cache hit clones the response body into the HTTP
    /// response. With `Vec<u8>` each clone would copy the entire buffer.
    pub data: Bytes,
    /// MIME type of the encoded output (e.g. `"image/webp"`).
    /// Uses `&'static str` so the HTTP header value can be built without
    /// allocation — matches what `transform::apply` returns.
    pub content_type: &'static str,
}

// ---------------------------------------------------------------------------
// TransformCache trait
// ---------------------------------------------------------------------------

/// Shared in-process transform cache.
///
/// All implementations must be `Send + Sync + 'static` so they can be placed
/// in Axum's [`State`](axum::extract::State) extractor.
pub trait TransformCache: Send + Sync + 'static {
    /// Look up a cached response by key.  Returns `None` on a miss or when the
    /// entry has expired.
    fn get(&self, key: &CacheKey) -> Option<CachedResponse>;

    /// Insert (or replace) an entry.
    ///
    /// `path` is the logical asset path (e.g. `"products/shoe.jpg"`).  It is
    /// used by [`TransformCache::invalidate_by_path`].
    fn put(&self, key: CacheKey, path: &str, response: CachedResponse);

    /// An alpha-dependent lookup requires metadata from the same source as the cached bytes.
    fn get_for_alpha(&self, _key: &CacheKey, _source_has_alpha: bool) -> Option<CachedResponse> {
        None
    }

    /// Store the source's alpha flag alongside a transformed response when supported.
    fn put_with_alpha(
        &self,
        key: CacheKey,
        path: &str,
        response: CachedResponse,
        _source_has_alpha: bool,
    ) {
        self.put(key, path, response);
    }

    /// Store a variant with its source and optional watermark dependency. Backends
    /// supporting only single-asset invalidation can cache plain transforms.
    fn put_variant(
        &self,
        key: CacheKey,
        path: &str,
        layer: Option<&str>,
        response: CachedResponse,
        source_has_alpha: bool,
    ) {
        if layer.is_none() {
            self.put_with_alpha(key, path, response, source_has_alpha);
        }
    }

    /// Take a snapshot before reading source bytes on a cache miss.
    fn generation(&self) -> u64 {
        0
    }

    /// Skip a cache write when a purge occurred after the source read began.
    fn put_variant_if_current(
        &self,
        _generation: u64,
        key: CacheKey,
        path: &str,
        layer: Option<&str>,
        response: CachedResponse,
        source_has_alpha: bool,
    ) {
        self.put_variant(key, path, layer, response, source_has_alpha);
    }

    /// Remove a single entry by key.  No-op if the key is not present.
    fn invalidate(&self, key: &CacheKey);

    /// Remove all entries derived from `path` as a source or watermark.
    ///
    /// Used by the embargo system (Unit 5) when an asset is embargoed or
    /// released.  If no entries exist for the path this is a no-op.
    fn invalidate_by_path(&self, path: &str);

    /// Current number of entries in the cache (approximate; subject to
    /// background eviction scheduling in moka).
    fn entry_count(&self) -> u64;
}

/// Bounded transform cache with path-based invalidation across all input assets.
pub struct MokaTransformCache {
    inner: MokaCache<CacheKey, Arc<CacheEntry>>,
    generation: RwLock<u64>,
}

struct CacheEntry {
    response: CachedResponse,
    source_has_alpha: Option<bool>,
    path: String,
    layer: Option<String>,
}

impl MokaTransformCache {
    pub fn new(max_capacity: u64, ttl: Duration) -> Self {
        Self {
            generation: RwLock::new(0),
            inner: MokaCache::builder()
                .max_capacity(max_capacity)
                .time_to_live(ttl)
                .support_invalidation_closures()
                .build(),
        }
    }

    pub(crate) fn invalidate_paths(&self, paths: HashSet<String>) {
        if paths.is_empty() {
            return;
        }
        let mut generation = self.generation.write().expect("cache generation lock");
        self.inner
            .invalidate_entries_if(move |_, entry| {
                paths.contains(&entry.path)
                    || entry.layer.as_ref().is_some_and(|p| paths.contains(p))
            })
            .expect("path invalidation enabled in MokaTransformCache::new");
        *generation = generation.wrapping_add(1);
    }

    /// Run pending background eviction tasks.
    ///
    /// Moka processes evictions asynchronously to amortise the cost.  In
    /// production this happens automatically; in tests we call this explicitly
    /// to assert capacity-bound behaviour without sleeping.
    #[cfg(test)]
    pub(crate) fn run_pending_tasks(&self) {
        self.inner.run_pending_tasks();
    }

    fn insert(
        &self,
        key: CacheKey,
        path: &str,
        layer: Option<&str>,
        response: CachedResponse,
        source_has_alpha: Option<bool>,
    ) {
        self.inner.insert(
            key,
            Arc::new(CacheEntry {
                response,
                source_has_alpha,
                path: path.to_owned(),
                layer: layer.map(str::to_owned),
            }),
        );
    }
}

impl TransformCache for MokaTransformCache {
    fn get(&self, key: &CacheKey) -> Option<CachedResponse> {
        self.inner.get(key).map(|entry| entry.response.clone())
    }

    fn get_for_alpha(&self, key: &CacheKey, source_has_alpha: bool) -> Option<CachedResponse> {
        self.inner
            .get(key)
            .filter(|entry| entry.source_has_alpha == Some(source_has_alpha))
            .map(|entry| entry.response.clone())
    }

    fn put(&self, key: CacheKey, path: &str, response: CachedResponse) {
        self.insert(key, path, None, response, None);
    }

    fn put_with_alpha(
        &self,
        key: CacheKey,
        path: &str,
        response: CachedResponse,
        source_has_alpha: bool,
    ) {
        self.put_variant(key, path, None, response, source_has_alpha);
    }

    fn put_variant(
        &self,
        key: CacheKey,
        path: &str,
        layer: Option<&str>,
        response: CachedResponse,
        source_has_alpha: bool,
    ) {
        self.insert(key, path, layer, response, Some(source_has_alpha));
    }

    fn invalidate(&self, key: &CacheKey) {
        self.inner.invalidate(key);
    }

    fn generation(&self) -> u64 {
        *self.generation.read().expect("cache generation lock")
    }

    fn put_variant_if_current(
        &self,
        generation: u64,
        key: CacheKey,
        path: &str,
        layer: Option<&str>,
        response: CachedResponse,
        source_has_alpha: bool,
    ) {
        // Serialize the generation check and insertion against purge registration.
        let current = self.generation.read().expect("cache generation lock");
        if *current == generation {
            self.put_variant(key, path, layer, response, source_has_alpha);
        }
    }

    fn invalidate_by_path(&self, path: &str) {
        self.invalidate_paths(HashSet::from([path.to_owned()]));
    }

    fn entry_count(&self) -> u64 {
        self.inner.entry_count()
    }
}

// ---------------------------------------------------------------------------
// Cache key computation
// ---------------------------------------------------------------------------

/// Compute a [`CacheKey`] as `SHA-256(path ∥ NUL ∥ canonical_params_bytes)`.
///
/// The NUL byte separates the path from the params to prevent a path like
/// `"a"` with params `"b=1"` colliding with path `"ab"` and params `"=1"`.
///
/// The key is stable regardless of the order in which query parameters were
/// supplied — [`TransformParams::canonical_bytes`] serialises all fields in
/// alphabetical order.
///
/// Returns `None` if canonical_bytes fails (e.g. serialization error),
/// so callers can fall back to a cache miss instead of panicking.
pub fn compute_cache_key(path: &str, params: &TransformParams) -> Option<CacheKey> {
    let canonical = params.canonical_bytes()?;
    let mut hasher = Sha256::new();
    hasher.update(path.as_bytes());
    hasher.update(b"\x00"); // NUL separator
    hasher.update(&canonical);
    Some(hasher.finalize().into())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::sync::Arc;
    use std::thread;

    // -- Test helpers --------------------------------------------------------

    fn make_cache() -> MokaTransformCache {
        MokaTransformCache::new(100, Duration::from_secs(3600))
    }

    fn params_with_fmt(fmt: &str) -> TransformParams {
        TransformParams {
            fmt: Some(fmt.to_owned()),
            ..Default::default()
        }
    }

    fn params_with_wid(wid: u32) -> TransformParams {
        TransformParams {
            wid: Some(wid),
            ..Default::default()
        }
    }

    fn sample_response() -> CachedResponse {
        CachedResponse {
            data: Bytes::from_static(b"transformed image bytes"),
            content_type: "image/jpeg",
        }
    }

    fn cache_key(path: &str, params: &TransformParams) -> CacheKey {
        compute_cache_key(path, params).expect("test params should serialize")
    }

    #[test]
    fn racing_purge_and_publish_leave_the_target_absent() {
        let cache = make_cache();
        let unrelated = [2; 32];
        cache.put(unrelated, "other", sample_response());
        let key = [1; 32];
        let generation = cache.generation();
        let start = std::sync::Barrier::new(2);
        thread::scope(|scope| {
            scope.spawn(|| {
                start.wait();
                cache.put_variant_if_current(
                    generation,
                    key,
                    "base",
                    Some("logo"),
                    sample_response(),
                    false,
                );
            });
            start.wait();
            cache.invalidate_by_path("logo");
        });
        assert!(cache.get(&key).is_none());
        assert!(cache.get(&unrelated).is_some());
    }

    proptest! {
        #[test]
        fn purge_sequences_agree_with_a_generation_model(
            commands in prop::collection::vec((0u8..4,0usize..3),1..64)
        ) {
            let cache = make_cache();
            let sources = ["base","other","logo"];
            let layers = [Some("logo"),None,None];
            let mut snapshots = [0;3];
            let mut present = [false;3];
            let mut generation = 0;
            for (op, i) in commands {
                let key = [i as u8;32];
                match op {
                    0 => snapshots[i] = cache.generation(),
                    1 => {
                        cache.put_variant_if_current(snapshots[i],key,sources[i],layers[i],sample_response(),false);
                        if snapshots[i] == generation {present[i] = true;}
                    }
                    2 => {
                        cache.invalidate_by_path(sources[i]);
                        generation += 1;
                        for j in 0..3 {
                            if sources[j] == sources[i] || layers[j] == Some(sources[i]) {present[j]=false;}
                        }
                    }
                    _ => prop_assert_eq!(cache.get(&key).is_some(),present[i]),
                }
                prop_assert_eq!(cache.generation(),generation);
                for (j, expected) in present.iter().enumerate() {
                    prop_assert_eq!(cache.get(&[j as u8;32]).is_some(),*expected);
                }
            }
        }
    }

    // -- Basic get/put -------------------------------------------------------

    #[test]
    fn a_transform_started_before_purge_cannot_repopulate_the_cache() {
        let cache = MokaTransformCache::new(16, Duration::from_secs(60));
        let key = [1; 32];
        let started = cache.generation();
        cache.invalidate_by_path("mark.png");
        cache.put_variant_if_current(
            started,
            key,
            "base.png",
            Some("mark.png"),
            sample_response(),
            false,
        );
        assert!(cache.get(&key).is_none());
        cache.put_variant_if_current(
            cache.generation(),
            key,
            "base.png",
            Some("mark.png"),
            sample_response(),
            false,
        );
        assert!(cache.get(&key).is_some());
    }

    #[test]
    fn get_returns_none_on_empty_cache() {
        let cache = make_cache();
        let key = cache_key("photo.jpg", &TransformParams::default());
        assert!(cache.get(&key).is_none());
    }

    #[test]
    fn put_then_get_returns_correct_response() {
        let cache = make_cache();
        let key = cache_key("photo.jpg", &TransformParams::default());
        cache.put(key, "photo.jpg", sample_response());

        let hit = cache.get(&key).expect("expected cache hit");
        assert_eq!(hit.data.as_ref(), b"transformed image bytes");
        assert_eq!(hit.content_type, "image/jpeg");
    }

    #[test]
    fn put_overwrites_existing_entry() {
        let cache = make_cache();
        let key = cache_key("photo.jpg", &TransformParams::default());

        cache.put(
            key,
            "photo.jpg",
            CachedResponse {
                data: Bytes::from_static(b"v1"),
                content_type: "image/jpeg",
            },
        );
        cache.put(
            key,
            "photo.jpg",
            CachedResponse {
                data: Bytes::from_static(b"v2"),
                content_type: "image/webp",
            },
        );

        let hit = cache.get(&key).expect("expected cache hit");
        assert_eq!(hit.data.as_ref(), b"v2");
    }

    // -- Invalidation --------------------------------------------------------

    #[test]
    fn invalidate_removes_entry() {
        let cache = make_cache();
        let key = cache_key("photo.jpg", &TransformParams::default());
        cache.put(key, "photo.jpg", sample_response());
        cache.invalidate(&key);
        cache.run_pending_tasks();
        assert!(
            cache.get(&key).is_none(),
            "entry should be gone after invalidate"
        );
    }

    #[test]
    fn invalidate_nonexistent_key_is_noop() {
        let cache = make_cache();
        let key = cache_key("ghost.jpg", &TransformParams::default());
        cache.invalidate(&key);
    }

    #[test]
    fn invalidate_by_path_removes_all_variants_for_that_path() {
        let cache = make_cache();

        let key_default = cache_key("photo.jpg", &TransformParams::default());
        let key_webp = cache_key("photo.jpg", &params_with_fmt("webp"));
        let key_other = cache_key("banner.png", &TransformParams::default());

        cache.put(key_default, "photo.jpg", sample_response());
        cache.put(key_webp, "photo.jpg", sample_response());
        cache.put(key_other, "banner.png", sample_response());

        cache.invalidate_by_path("photo.jpg");
        cache.run_pending_tasks();

        assert!(
            cache.get(&key_default).is_none(),
            "default variant should be evicted"
        );
        assert!(
            cache.get(&key_webp).is_none(),
            "webp variant should be evicted"
        );
        assert!(
            cache.get(&key_other).is_some(),
            "unrelated path must not be evicted"
        );
    }

    #[test]
    fn invalidate_by_path_on_unknown_path_is_noop() {
        let cache = make_cache();
        cache.invalidate_by_path("does-not-exist.jpg");
    }

    #[test]
    fn purging_a_watermark_invalidates_only_dependent_variants() {
        let cache = make_cache();
        let plain = [1; 32];
        let branded = [2; 32];
        let second_source = [3; 32];
        cache.put(plain, "photo", sample_response());
        cache.put_variant(branded, "photo", Some("logo"), sample_response(), true);
        cache.put_variant(
            second_source,
            "banner",
            Some("logo"),
            sample_response(),
            false,
        );
        cache.invalidate_by_path("logo");
        assert!(cache.get(&plain).is_some());
        assert!(cache.get_for_alpha(&branded, true).is_none());
        assert!(cache.get(&second_source).is_none());

        cache.put_variant(branded, "photo", Some("logo"), sample_response(), true);
        assert!(cache.get(&branded).is_some());
        cache.invalidate_by_path("photo");
        assert!(cache.get(&branded).is_none());
        assert!(cache.get(&plain).is_none());
    }

    // -- Bounded capacity (eviction) ----------------------------------------

    #[test]
    fn cache_does_not_exceed_max_capacity() {
        let max = 10u64;
        let cache = MokaTransformCache::new(max, Duration::from_secs(3600));

        for i in 0..max * 3 {
            let key = cache_key("photo.jpg", &params_with_wid(i as u32));
            cache.put(
                key,
                "photo.jpg",
                CachedResponse {
                    data: Bytes::from(vec![i as u8]),
                    content_type: "image/jpeg",
                },
            );
        }

        cache.run_pending_tasks();

        assert!(
            cache.entry_count() <= max + 2,
            "entry count {} should not exceed max capacity {} (±2 margin for moka's batching)",
            cache.entry_count(),
            max
        );
    }

    // -- TTL expiration ------------------------------------------------------

    #[test]
    fn entries_expire_after_ttl() {
        let cache = MokaTransformCache::new(100, Duration::from_millis(50));
        let key = cache_key("photo.jpg", &TransformParams::default());

        cache.put(key, "photo.jpg", sample_response());
        assert!(
            cache.get(&key).is_some(),
            "entry should be present immediately"
        );

        thread::sleep(Duration::from_millis(150));

        assert!(
            cache.get(&key).is_none(),
            "entry should have expired after TTL elapsed"
        );
    }

    // -- Concurrent access ---------------------------------------------------

    #[test]
    fn concurrent_puts_and_gets_do_not_panic() {
        let cache = Arc::new(MokaTransformCache::new(50, Duration::from_secs(3600)));
        let mut handles = Vec::new();

        for i in 0u32..16 {
            let c = Arc::clone(&cache);
            let h = thread::spawn(move || {
                let key = cache_key("photo.jpg", &params_with_wid(i));
                c.put(
                    key,
                    "photo.jpg",
                    CachedResponse {
                        data: Bytes::from(vec![i as u8]),
                        content_type: "image/jpeg",
                    },
                );
                let _ = c.get(&key);
            });
            handles.push(h);
        }

        for h in handles {
            h.join()
                .expect("thread panicked during concurrent cache access");
        }
    }

    // -- Cache key properties ------------------------------------------------

    #[test]
    fn same_inputs_produce_same_key() {
        let p = params_with_fmt("webp");
        assert_eq!(cache_key("photo.jpg", &p), cache_key("photo.jpg", &p));
    }

    #[test]
    fn different_paths_produce_different_keys() {
        let p = TransformParams::default();
        assert_ne!(cache_key("photo.jpg", &p), cache_key("banner.png", &p));
    }

    #[test]
    fn different_fmt_params_produce_different_keys() {
        let path = "photo.jpg";
        assert_ne!(
            cache_key(path, &params_with_fmt("jpeg")),
            cache_key(path, &params_with_fmt("webp")),
        );
    }

    #[test]
    fn different_wid_params_produce_different_keys() {
        let path = "photo.jpg";
        assert_ne!(
            cache_key(path, &params_with_wid(800)),
            cache_key(path, &params_with_wid(400)),
        );
    }

    // -- Property-based tests (PBT-03 / NFR-02) ------------------------------

    fn arb_params() -> impl Strategy<Value = TransformParams> {
        (
            proptest::option::of(1u32..=4096u32),
            proptest::option::of(1u32..=4096u32),
            proptest::option::of(proptest::sample::select(vec![
                "crop".to_owned(),
                "constrain".to_owned(),
                "fill".to_owned(),
                "stretch".to_owned(),
            ])),
            proptest::option::of(proptest::sample::select(vec![
                "jpeg".to_owned(),
                "webp".to_owned(),
                "png".to_owned(),
                "avif".to_owned(),
            ])),
            proptest::option::of(1u8..=100u8),
        )
            .prop_map(|(wid, hei, fit, fmt, qlt)| TransformParams {
                wid,
                hei,
                fit,
                fmt,
                qlt,
                ..Default::default()
            })
    }

    fn arb_path() -> impl Strategy<Value = String> {
        proptest::string::string_regex("[a-z]{2,8}/[a-z]{2,8}\\.(jpg|png|webp)")
            .expect("valid path regex")
    }

    proptest! {
        #[test]
        fn prop_cache_key_is_deterministic(
            path in arb_path(),
            params in arb_params(),
        ) {
            let key1 = compute_cache_key(&path, &params);
            let key2 = compute_cache_key(&path, &params);
            prop_assert_eq!(key1, key2, "cache key must be deterministic for identical inputs");
        }

        #[test]
        fn prop_distinct_paths_produce_distinct_keys(
            path1 in arb_path(),
            path2 in arb_path(),
            params in arb_params(),
        ) {
            prop_assume!(path1 != path2);
            let key1 = compute_cache_key(&path1, &params);
            let key2 = compute_cache_key(&path2, &params);
            prop_assert_ne!(key1, key2, "distinct paths must produce distinct keys");
        }

        #[test]
        fn prop_distinct_params_produce_distinct_keys(
            path in arb_path(),
            params1 in arb_params(),
            params2 in arb_params(),
        ) {
            prop_assume!(params1.canonical_bytes() != params2.canonical_bytes());
            let key1 = compute_cache_key(&path, &params1);
            let key2 = compute_cache_key(&path, &params2);
            prop_assert_ne!(key1, key2, "distinct params must produce distinct keys");
        }
    }
}
