//! Token buckets and the sharded map that holds them.
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;
use tokio::sync::Semaphore;

/// How many shards every bucket map is split over.
const SHARDS: usize = 16;

/// Rate and burst of one bucket, in requests and requests per second.
#[derive(Clone, Copy, Debug)]
pub struct RateSpec {
    /// Sustained rate of the bucket in requests per second.
    pub rate_per_second: f64,
    /// Maximum tokens the bucket may hold, in requests.
    pub burst: f64,
}

/// A rejection from a bucket, carrying the whole seconds to the next token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BucketRejection {
    /// Whole seconds until the bucket holds a token again, always at least 1.
    pub retry_after: u64,
}

struct Bucket {
    tokens: f64,
    burst: f64,
    updated: Instant,
}

impl Bucket {
    fn full(burst: f64, now: Instant) -> Self {
        Self {
            tokens: burst,
            burst,
            updated: now,
        }
    }

    fn try_take(&mut self, rate_per_second: f64, now: Instant) -> Result<(), BucketRejection> {
        let elapsed = now.saturating_duration_since(self.updated).as_secs_f64();
        self.tokens = (self.tokens + elapsed * rate_per_second).min(self.burst);
        self.updated = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            return Ok(());
        }
        // `ceil()` makes the truncation exact and `max(1.0)` keeps the value
        // positive, so the cast cannot lose information.
        #[expect(
            clippy::as_conversions,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "the value was rounded up and clamped to at least 1.0"
        )]
        let retry_after = ((1.0 - self.tokens) / rate_per_second).ceil().max(1.0) as u64;
        Err(BucketRejection { retry_after })
    }
}

struct Entry {
    state: Mutex<EntryState>,
    busy: AtomicUsize,
    last_seen: Mutex<Instant>,
}

struct EntryState {
    bucket: Bucket,
    in_flight: Arc<Semaphore>,
    capacity: usize,
}

impl Entry {
    fn new(burst: f64, in_flight: usize, now: Instant) -> Self {
        Self {
            state: Mutex::new(EntryState {
                bucket: Bucket::full(burst, now),
                in_flight: Arc::new(Semaphore::new(in_flight.min(Semaphore::MAX_PERMITS))),
                capacity: in_flight,
            }),
            busy: AtomicUsize::new(0),
            last_seen: Mutex::new(now),
        }
    }

    fn busy(&self) -> usize {
        self.busy.load(Ordering::Relaxed)
    }

    fn last_seen(&self) -> Instant {
        *lock(&self.last_seen)
    }

    /// Apply a quota that changed after the entry was created.
    ///
    /// The bookshelf gate passes no override name when the org row is missing,
    /// so the same key can be acquired with the default and later with the
    /// configured quota. A rebuilt semaphore starts empty; permits still held
    /// on the old one keep counting there until they drop.
    fn retune(&self, burst: f64, in_flight: usize) {
        let mut state = lock(&self.state);
        if !state.bucket.burst.total_cmp(&burst).is_eq() {
            // A raised burst also hands out the extra tokens, so a new
            // override takes effect on the next request instead of after the
            // old bucket has refilled.
            state.bucket.tokens = if burst > state.bucket.burst {
                (state.bucket.tokens + (burst - state.bucket.burst)).min(burst)
            } else {
                state.bucket.tokens.min(burst)
            };
            state.bucket.burst = burst;
        }
        if state.capacity != in_flight {
            state.capacity = in_flight;
            state.in_flight = Arc::new(Semaphore::new(in_flight.min(Semaphore::MAX_PERMITS)));
        }
    }
}

/// A live claim on one bucket entry. Keeps the entry out of eviction until it
/// is dropped.
pub struct Slot(Arc<Entry>);

impl std::fmt::Debug for Slot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Slot")
            .field("busy", &self.0.busy())
            .finish_non_exhaustive()
    }
}

impl Slot {
    fn new(entry: Arc<Entry>) -> Self {
        entry.busy.fetch_add(1, Ordering::Relaxed);
        Self(entry)
    }

    /// Semaphore the caller waits on for an in-flight slot.
    pub fn in_flight(&self) -> Arc<Semaphore> {
        Arc::clone(&lock(&self.0.state).in_flight)
    }

    fn take(&self, rate_per_second: f64, now: Instant) -> Result<(), BucketRejection> {
        lock(&self.0.state).bucket.try_take(rate_per_second, now)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.busy.fetch_sub(1, Ordering::Relaxed);
    }
}

type Shard<K> = Mutex<HashMap<K, Arc<Entry>>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn hash_of<K: Hash>(key: &K) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut hasher);
    hasher.finish()
}

/// A bounded map of bucket entries, split over shards so unrelated keys do not
/// contend on one lock.
///
/// Every shard holds at most `max_entries / 16` entries in the steady state.
/// When a shard grows past that, it evicts its oldest idle entries. Entries
/// with a live [`Slot`] are skipped, so a map with nothing idle may temporarily
/// grow past `max_entries` instead of doubling a limit with a fresh bucket.
pub struct ShardedMap<K> {
    shards: Box<[Shard<K>]>,
    shard_capacity: usize,
}

impl<K> std::fmt::Debug for ShardedMap<K> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShardedMap")
            .field("shards", &self.shards.len())
            .field("shard_capacity", &self.shard_capacity)
            .finish_non_exhaustive()
    }
}

impl<K: Hash + Eq + Clone> ShardedMap<K> {
    /// A map bounded to roughly `max_entries` bucket entries.
    pub fn new(max_entries: usize) -> Self {
        Self::with_shards(max_entries, SHARDS)
    }

    fn with_shards(max_entries: usize, shards: usize) -> Self {
        let shards = shards.max(1);
        Self {
            shards: (0..shards)
                .map(|_| Mutex::new(HashMap::new()))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            shard_capacity: max_entries.div_ceil(shards).max(1),
        }
    }

    fn shard(&self, key: &K) -> &Mutex<HashMap<K, Arc<Entry>>> {
        let shards = u64::try_from(self.shards.len()).expect("the shard count fits into a u64");
        let index =
            usize::try_from(hash_of(key) % shards).expect("the remainder is below the shard count");
        &self.shards[index]
    }

    /// Claim the entry for `key`, taking one token. The returned [`Slot`] must
    /// be held until the request is done; the caller still has to acquire the
    /// returned semaphore to count the request as in flight.
    ///
    /// # Errors
    ///
    /// Returns a [`BucketRejection`] when the bucket has no token left.
    pub fn acquire(
        &self,
        key: &K,
        spec: RateSpec,
        in_flight: usize,
        now: Instant,
    ) -> Result<(Slot, Arc<Semaphore>), BucketRejection> {
        let mut shard = lock(self.shard(key));
        let entry = Arc::clone(
            shard
                .entry(key.clone())
                .or_insert_with(|| Arc::new(Entry::new(spec.burst, in_flight, now))),
        );
        *lock(&entry.last_seen) = now;
        entry.retune(spec.burst, in_flight);

        if shard.len() > self.shard_capacity {
            Self::evict(&mut shard, key);
        }

        let slot = Slot::new(entry);
        let in_flight = slot.in_flight();
        drop(shard);

        slot.take(spec.rate_per_second, now)
            .map(|()| (slot, in_flight))
    }

    /// Drop roughly the oldest tenth of a shard, but only idle entries and
    /// never the key being acquired.
    fn evict(shard: &mut HashMap<K, Arc<Entry>>, current: &K) {
        let candidates = shard.len() / 10;
        let candidates = candidates.max(1);
        let mut idle: Vec<(K, Instant)> = shard
            .iter()
            .filter(|(key, entry)| *key != current && entry.busy() == 0)
            .map(|(key, entry)| (key.clone(), entry.last_seen()))
            .collect();
        if idle.is_empty() {
            return;
        }
        idle.sort_by_key(|(_, seen)| *seen);
        for (key, _) in idle.into_iter().take(candidates) {
            shard.remove(&key);
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.shards.iter().map(|shard| lock(shard).len()).sum()
    }

    #[cfg(test)]
    fn contains(&self, key: &K) -> bool {
        lock(self.shard(key)).contains_key(key)
    }

    #[cfg(test)]
    fn busy(&self, key: &K) -> usize {
        lock(self.shard(key))
            .get(key)
            .map_or(0, |entry| entry.busy())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn spec(rate_per_second: f64, burst: f64) -> RateSpec {
        RateSpec {
            rate_per_second,
            burst,
        }
    }

    #[test]
    fn burst_is_capped_and_rejection_names_a_retry_after() {
        let map = ShardedMap::<u32>::new(100);
        let spec = spec(1.0, 2.0);
        let now = Instant::now();
        assert!(map.acquire(&1, spec, 1, now).is_ok());
        assert!(map.acquire(&1, spec, 1, now).is_ok());
        let rejection = map.acquire(&1, spec, 1, now).err().unwrap();
        assert!(rejection.retry_after >= 1);
        assert!(map
            .acquire(&1, spec, 1, now + Duration::from_secs(3))
            .is_ok());
    }

    #[test]
    fn tokens_refill_continuously_up_to_the_burst() {
        let map = ShardedMap::<u32>::new(100);
        let spec = spec(2.0, 2.0);
        let now = Instant::now();
        assert!(map.acquire(&1, spec, 1, now).is_ok());
        assert!(map.acquire(&1, spec, 1, now).is_ok());
        assert!(map.acquire(&1, spec, 1, now).is_err());

        // 250 ms at two tokens per second is half a token.
        let half = map
            .acquire(&1, spec, 1, now + Duration::from_millis(250))
            .err()
            .unwrap();
        assert_eq!(half.retry_after, 1);

        // Another 250 ms completes the token.
        assert!(map
            .acquire(&1, spec, 1, now + Duration::from_millis(500))
            .is_ok());

        // Refilling far past the burst caps the bucket.
        let later = now + Duration::from_secs(60);
        assert!(map.acquire(&1, spec, 1, later).is_ok());
        assert!(map.acquire(&1, spec, 1, later).is_ok());
        assert!(map.acquire(&1, spec, 1, later).is_err());
    }

    #[test]
    fn eviction_removes_the_oldest_idle_entry_and_keeps_a_busy_one() {
        let map = ShardedMap::<u32>::with_shards(1, 1);
        let spec = spec(100.0, 100.0);
        let now = Instant::now();

        let busy = map.acquire(&1, spec, 1, now).unwrap().0;
        drop(map.acquire(&2, spec, 1, now));
        assert_eq!(map.len(), 2);

        let _new = map.acquire(&3, spec, 1, now).unwrap().0;
        assert!(map.contains(&1));
        assert!(!map.contains(&2));
        drop(busy);
    }

    #[test]
    fn a_map_full_of_busy_entries_grows_past_max_entries() {
        let map = ShardedMap::<u32>::with_shards(1, 1);
        let spec = spec(100.0, 100.0);
        let now = Instant::now();

        let _a = map.acquire(&1, spec, 1, now).unwrap().0;
        let _b = map.acquire(&2, spec, 1, now).unwrap().0;
        let _c = map.acquire(&3, spec, 1, now).unwrap().0;

        assert_eq!(map.len(), 3);
        assert!(map.len() > 1);
    }

    #[test]
    fn a_changed_burst_applies_to_a_live_entry() {
        let map = ShardedMap::<u32>::new(100);
        let now = Instant::now();
        let _first = map.acquire(&1, spec(10.0, 1.0), 1, now).unwrap().0;
        assert!(map.acquire(&1, spec(10.0, 1.0), 1, now).is_err());

        // A wider burst takes effect on the entry that already exists.
        assert!(map.acquire(&1, spec(10.0, 5.0), 1, now).is_ok());
    }

    #[test]
    fn a_changed_in_flight_cap_rebuilds_the_semaphore() {
        let map = ShardedMap::<u32>::with_shards(16, 1);
        let now = Instant::now();
        let (slot, semaphore) = map.acquire(&1, spec(10.0, 10.0), 1, now).unwrap();
        assert_eq!(semaphore.available_permits(), 1);
        drop(slot);

        let (_, semaphore) = map.acquire(&1, spec(10.0, 10.0), 3, now).unwrap();
        assert_eq!(semaphore.available_permits(), 3);
    }

    #[test]
    fn dropping_a_slot_releases_the_busy_marker() {
        let map = ShardedMap::<u32>::with_shards(16, 1);
        let spec = spec(100.0, 100.0);
        let now = Instant::now();

        let slot = map.acquire(&7, spec, 1, now).unwrap().0;
        assert_eq!(map.busy(&7), 1);
        drop(slot);
        assert_eq!(map.busy(&7), 0);
    }
}
