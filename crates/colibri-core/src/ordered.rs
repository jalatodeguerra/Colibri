//! An insertion-ordered hash map of values, the storage of `Map` and `Set` (DESIGN §5.2).
//!
//! Entries live in a vector in insertion order, each with the hash of its key; an open-addressing
//! index (`u32` positions; a few linear probes, then CPython's perturbed walk) finds the position of the
//! entry for a hash. Removing an entry leaves a tombstone so the other
//! positions stay valid (an iteration holds positions while the mutation guard blocks any
//! removal); the vector is compacted when tombstones outnumber live entries. Lookup, insert and
//! remove are O(1) on average. Keys are compared with the structural equality of
//! `crate::compare::values_equal`, so a key is stored once, in the entry, and the index holds
//! no second reference to it.
//!
//! This module is pure data structure code: it never runs Colibri code.

use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::OnceLock;

use crate::compare::KeyLookup;
use crate::value::Value;

/// Hashing gives up (and returns a constant) below this nesting, which only costs speed.
const MAX_HASH_DEPTH: u32 = 64;

/// Hashing stops feeding the hasher after this many nodes (a constant of the value, so equal
/// values still hash equally). Values that share their parts are cheap to build and, as a tree,
/// huge; the hash of a key is computed with no engine to charge for the walk. Keys that differ
/// only past this point collide, which costs speed and nothing else.
const MAX_HASH_NODES: u32 = 4096;

/// Compacts when more than this many tombstones exist and they outnumber live entries.
const COMPACT_MIN: usize = 32;

/// The hash of a key value. Equal keys hash equally: strings by content, aggregates by their
/// parts, class objects by identity. (The checker only lets hashable types be keys; anything
/// else still hashes without panicking.)
#[inline]
#[cfg(test)]
pub(crate) fn hash_value(v: &Value) -> u64 {
    hash_seeded(v, 0)
}

/// The hash a `Map` or `Set` files a key under: [`hash_value`], started from a seed that is
/// picked at random once per process. The tables are fed keys that come from outside (the
/// fields of a decoded JSON object, a query string), and an unseeded hash would let someone
/// choose keys that all land in one probe run and make every insert linear. `x.hash()` is not
/// this: it stays the same on every run and every machine, which scripts may rely on. The
/// order of iteration is not affected either, because entries are kept in insertion order and
/// the hash only picks a place in the index.
#[inline]
pub(crate) fn table_hash(v: &Value) -> u64 {
    match v {
        Value::Int(i) => int_table_hash(*i, table_seed()),
        _ => hash_seeded(v, table_seed()),
    }
}

/// How many low bits of an `int` key are hashed as the key itself. Keys that share the bits
/// above them are a run of 2^24 consecutive keys; the run decides a random offset.
const INT_RUN_BITS: u32 = 24;

/// The table hash of an `int` key: `i + mix(i >> 24, seed)`. Counting up (or down) through keys
/// then walks the index and the entry vector in order instead of touching a random cache line
/// and page per key, which is what a full avalanche of every key costs once the table is larger
/// than the cache (3 million keys: a 32 MiB index and 170 MiB of entries). Consecutive keys
/// inside one block of 2^24 never collide: `(i + offset) & mask` is a bijection on them. A
/// range that crosses 0 or a multiple of 2^24 is two blocks, which collide like random keys.
///
/// What this gives up against chosen keys (the reason for the seed), measured by the tests
/// below:
///
/// - Keys that differ in bit 24 or above get independent seeded random offsets, so families
///   spaced by 2^24 or more (or by a table size above that) behave as with a fully mixed hash,
///   and an attacker without the seed cannot make keys of different blocks collide in full
///   (unlike CPython, whose int hash is the key). No growth worse than linear in the number of
///   keys is reachable without the seed.
/// - Inside one block the attacker knows the layout up to the (secret) offset: the start slot
///   moves with the offset, but which keys share a start slot, and, up to carries, which keep
///   sharing the slots of the walk, does not depend on it. Keys spaced by 2^k (multiples of
///   the table size) therefore do collide, and cost about 5 to 15 times the probes per insert
///   that random keys do (an average of up to 12 against 2.3, a longest probe of up to 72
///   against 41, in the tests). That is a bounded constant factor: such a class holds at most
///   2^(24-k) keys, the walk ([`Probe`]) feeds every bit of the hash into the slot after a
///   few steps and so parts them, and a table can hold only so many blocks.
/// - This is better than CPython (which offers no seed) and weaker than the full avalanche
///   this replaced, which had no such family at all.
/// - A stride that is a small power of two (multiples of 16, 1024, 4096) fills a lattice of
///   the index and probes a few neighbors more than random keys do; the first probes are
///   adjacent slots on one cache line. At about 1M keys that costs 10 to 25 percent over the
///   old hash for strides of 1024 and 4096. Xoring bits 12 to 23 into the low 12 bits removes
///   that, but costs the sequential case 10 percent and strides of 3 and 16 more (measured),
///   so it is not done.
///
/// Only the table uses this hash: `x.hash()` is unchanged.
#[inline]
fn int_table_hash(i: i64, seed: u64) -> u64 {
    let run = (i >> INT_RUN_BITS) as u64;
    (i as u64).wrapping_add(mix64(run ^ seed))
}

/// MurmurHash3's 64-bit finalizer: every input bit changes every output bit with probability
/// one half.
#[inline]
fn mix64(mut x: u64) -> u64 {
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x = x.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    x ^ (x >> 33)
}

/// The seed of [`table_hash`]: random bytes from the system, fixed for the life of the process
/// (a hash is stored with each entry, so it may not change while a table exists).
///
/// `std`'s `RandomState` takes them from the operating system. On `wasm32-unknown-unknown`
/// `std` has no source and gives a constant, so the web build asks the host page
/// (`crypto.getRandomValues`) through [`set_table_seed`] before the first table is made.
#[inline]
fn table_seed() -> u64 {
    *TABLE_SEED.get_or_init(|| {
        use std::hash::BuildHasher;
        std::collections::hash_map::RandomState::new().hash_one(0u64)
    })
}

static TABLE_SEED: OnceLock<u64> = OnceLock::new();

/// Draws the seed of the table hash now, if no table has: the first `Map` or `Set` of the
/// process otherwise reads the operating system's randomness (a system call, and a first
/// touch of the thread's key) on whatever thread makes it. A host that will run a `Vm` where
/// that must not happen (a real-time thread) calls this once, early, on any thread; a `Vm`
/// that was moved there never pays it. Idempotent; it does not change a seed that is set.
pub fn prime_table_seed() {
    let _ = table_seed();
}

/// Whether the seed of the table hash is set (by [`prime_table_seed`], by
/// [`set_table_seed`], or by the first table of the process).
#[doc(hidden)]
pub fn table_seed_is_set() -> bool {
    TABLE_SEED.get().is_some()
}

/// Fixes the seed of the table hash to `seed`, if it has not been used yet. Returns whether it
/// took: once any table exists the seed stays what it was. For hosts where `std` cannot get
/// random bytes (the web build); others never need it.
pub fn set_table_seed(seed: u64) -> bool {
    TABLE_SEED.set(seed).is_ok()
}

// Not inlined: `table_hash` is small enough to be inlined into every probe of a map, and stays
// so only while this is a call.
#[inline(never)]
fn hash_seeded(v: &Value, seed: u64) -> u64 {
    // The commonest keys, without the walk over a value that aggregates need (same hash).
    match v {
        Value::Int(i) => {
            let mut h = KeyHasher { state: seed };
            std::mem::discriminant(v).hash(&mut h);
            i.hash(&mut h);
            h.finish()
        }
        Value::Str(s) => {
            let mut h = KeyHasher { state: seed };
            std::mem::discriminant(v).hash(&mut h);
            s.hash(&mut h);
            h.finish()
        }
        _ => hash_aggregate(v, seed),
    }
}

/// The hash of a key that is not an `int` or a `str`, kept out of line so that the two commonest
/// kinds stay as small as they were.
#[inline(never)]
fn hash_aggregate(v: &Value, seed: u64) -> u64 {
    let mut h = KeyHasher { state: seed };
    feed(v, &mut h, 0, &mut 0, &mut |_| None);
    h.finish()
}

/// [`hash_value`] and how many nodes it visited.
pub(crate) fn hash_value_counted(v: &Value) -> (u64, u32) {
    let mut h = KeyHasher::default();
    let mut nodes = 0;
    feed(v, &mut h, 0, &mut nodes, &mut |_| None);
    (h.finish(), nodes)
}

/// [`hash_value`], where `host` may give the hash of an object of a host class (at any depth)
/// in place of its handle. Used for the `hash()` that scripts see: an object that a host class
/// compares by its own `==` must hash by what that `==` looks at.
pub(crate) fn hash_value_with(
    v: &Value,
    host: &mut dyn FnMut(&Value) -> Option<u64>,
) -> (u64, u32) {
    let mut h = KeyHasher::default();
    let mut nodes = 0;
    feed(v, &mut h, 0, &mut nodes, host);
    (h.finish(), nodes)
}

/// The hasher of keys. Keys are small (integers, short strings, tuples of them), so SipHash's
/// cost buys little. Each word is folded in as the two halves of a 128-bit product, xored:
/// `x = (state ^ word) * odd constant; state = lo(x) ^ hi(x)` (one multiply instruction). The
/// plain FxHash step (`rotl(state, 5) ^ word`, times a constant) only carries differences
/// upward, so a change in the top byte of one 8-byte chunk could be cancelled by the next
/// chunk's low byte, and it collided on ordinary strings that cross an 8-byte boundary; a
/// 64-bit multiply followed by `x ^ (x >> 32)` still left a few pairs of 15-byte strings
/// equal. The index below uses the hash as it is, so [`KeyHasher::finish`] runs a
/// full-avalanche finalizer (the MurmurHash3 64-bit mix) to spread the low bits that pick an
/// index slot. The hash is not a secret: `x.hash()` returns it
/// to scripts, which is why the tables start from a per-process seed ([`table_hash`]) and
/// `x.hash()` does not. A collision only costs speed, because buckets compare keys with
/// [`values_equal`]. The tests below count full
/// 64-bit collisions and slot loads for several families of keys.
#[derive(Default)]
struct KeyHasher {
    state: u64,
}

/// The FxHash multiplier (an odd constant with well-spread bits).
const FX_SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;

impl KeyHasher {
    #[inline]
    fn add(&mut self, word: u64) {
        let x = u128::from(self.state ^ word) * u128::from(FX_SEED);
        self.state = (x as u64) ^ ((x >> 64) as u64);
    }
}

impl Hasher for KeyHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (words, tail) = bytes.as_chunks::<8>();
        for word in words {
            self.add(u64::from_le_bytes(*word));
        }
        if !tail.is_empty() {
            let mut word = 0u64;
            for (i, b) in tail.iter().enumerate() {
                word |= u64::from(*b) << (8 * i);
            }
            // The length goes in the top byte (a tail has at most 7 bytes), so "a" and "a\0"
            // differ.
            self.add(word | ((tail.len() as u64) << 56));
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add(u64::from(i));
    }

    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.add(u64::from(i));
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add(u64::from(i));
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add(i as u64);
    }

    #[inline]
    fn write_i8(&mut self, i: i8) {
        self.add(i as u64);
    }

    #[inline]
    fn write_i16(&mut self, i: i16) {
        self.add(i as u64);
    }

    #[inline]
    fn write_i32(&mut self, i: i32) {
        self.add(i as u64);
    }

    #[inline]
    fn write_i64(&mut self, i: i64) {
        self.add(i as u64);
    }

    #[inline]
    fn write_isize(&mut self, i: isize) {
        self.add(i as u64);
    }

    #[inline]
    fn finish(&self) -> u64 {
        // MurmurHash3 fmix64.
        let mut x = self.state;
        x ^= x >> 33;
        x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
        x ^= x >> 33;
        x = x.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
        x ^ (x >> 33)
    }
}

fn feed(
    v: &Value,
    h: &mut KeyHasher,
    depth: u32,
    nodes: &mut u32,
    host: &mut dyn FnMut(&Value) -> Option<u64>,
) {
    if let Value::SomeObj(_) = v {
        // Hashes as the boxed `some(obj)` it stands for, and counts as its nodes do (an equal
        // value in the other form must stop feeding at the same point).
        return feed(&v.unsugar(), h, depth, nodes, host);
    }
    *nodes = nodes.saturating_add(1);
    if depth > MAX_HASH_DEPTH || *nodes > MAX_HASH_NODES {
        return;
    }
    std::mem::discriminant(v).hash(h);
    match v {
        Value::Unit
        | Value::Weak(_)
        | Value::Closure(_)
        | Value::Cell(_)
        | Value::ByteBuf(_)
        | Value::Iter(_) => {}
        Value::Fn(f, _) => f.0.hash(h),
        Value::Range(r) => {
            r.start.hash(h);
            r.end.hash(h);
            r.inclusive.hash(h);
        }
        Value::Bool(b) => b.hash(h),
        Value::Int(i) => i.hash(h),
        Value::U64(i) => i.hash(h),
        Value::Ptr(p) => p.hash(h),
        // `-0.0 == 0.0`, so they must hash alike: both go in as the bits of `0.0`.
        Value::Float(x) => (if *x == 0.0 { 0.0 } else { *x }).to_bits().hash(h),
        Value::F32(x) => (if *x == 0.0 { 0.0 } else { *x }).to_bits().hash(h),
        Value::Char(c) => c.hash(h),
        Value::Str(s) => s.hash(h),
        Value::Bytes(b) => b.hash(h),
        Value::Tuple(items) => items
            .iter()
            .for_each(|x| feed(x, h, depth + 1, nodes, host)),
        Value::Struct(s) => {
            s.ty.hash(h);
            s.fields
                .iter()
                .for_each(|x| feed(x, h, depth + 1, nodes, host));
        }
        Value::Enum(e) => {
            e.ty.hash(h);
            e.variant.hash(h);
            e.payload
                .iter()
                .for_each(|x| feed(x, h, depth + 1, nodes, host));
        }
        Value::Obj(rc) => (Rc::as_ptr(rc) as usize).hash(h),
        // Equal by identity, like an object.
        Value::Buf(b) => (Rc::as_ptr(b) as usize).hash(h),
        // Equal when on the same cell, so hashed by the cell.
        Value::Sync(s) => s.payload_addr().hash(h),
        Value::SomeObj(_) => unreachable!("unsugared above"),
        Value::Host(r) => match host(v) {
            Some(own) => own.hash(h),
            None => (r.index, r.generation).hash(h),
        },
        Value::Dyn(d) => feed(&d.val, h, depth + 1, nodes, host),
        Value::List(l) => l.len().hash(h),
        Value::Map(m) => m.len().hash(h),
        Value::Set(s) => s.len().hash(h),
    }
}

/// The slots to try for a hash, in order: a few neighbors (they share a cache line with the
/// first, and it is what keeps string keys, whose hashes are random, cheap), then CPython's
/// walk `i = 5 * i + 1 + (perturb >>= 5)`, in which every bit of the hash ends up deciding the
/// slot, so keys whose hashes agree in the low bits (and so start on one slot) part ways
/// within a few steps. (On wasm32 `perturb as usize` drops the high bits of the hash. That
/// only changes which bits decide the slot: `perturb` still shifts down to 0, after which the
/// walk is `5 * i + 1`, which visits every slot, so a probe still ends.)
struct Probe {
    i: usize,
    mask: usize,
    perturb: u64,
    linear: u32,
}

/// How many neighbors are tried before the walk that uses the whole hash.
const LINEAR_STEPS: u32 = 4;

impl Probe {
    #[inline(always)]
    fn new(hash: u64, mask: usize) -> Self {
        Probe {
            i: hash as usize & mask,
            mask,
            perturb: hash,
            linear: LINEAR_STEPS,
        }
    }

    /// The slot to try first.
    #[inline(always)]
    fn slot(&self) -> usize {
        self.i
    }

    /// Moves on to the next slot and returns it.
    #[inline(always)]
    fn advance(&mut self) -> usize {
        if self.linear > 0 {
            self.linear -= 1;
            self.i = (self.i + 1) & self.mask;
        } else {
            self.perturb >>= 5;
            self.i = self
                .i
                .wrapping_mul(5)
                .wrapping_add(1)
                .wrapping_add(self.perturb as usize)
                & self.mask;
        }
        self.i
    }
}

/// An index slot that has never held a position.
const EMPTY: u32 = u32::MAX;
/// An index slot whose entry was removed; probing continues past it.
const DUMMY: u32 = u32::MAX - 1;

/// One position of the entry vector: the key's hash, and the pair unless it was removed.
#[derive(Debug)]
struct Entry {
    hash: u64,
    kv: Option<(Value, Value)>,
}

/// An insertion-ordered map from values to values.
///
/// `index` is empty or a power-of-two number of slots, each [`EMPTY`], [`DUMMY`] or a position
/// in `entries`. Every position of `entries` (live or removed) owns one slot that is not
/// `EMPTY` until the index is rebuilt, and `used` counts those, so the index is never more than
/// two thirds full and a probe always ends at an `EMPTY` slot.
#[derive(Debug, Default)]
pub struct OrderedMap {
    entries: Vec<Entry>,
    index: Vec<u32>,
    /// Slots that are not `EMPTY`: live entries plus `DUMMY`s.
    used: usize,
    live: usize,
}

impl OrderedMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// How many entries are present.
    #[inline]
    pub fn len(&self) -> usize {
        self.live
    }

    /// Whether no entry is present.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    /// How many positions exist, live or removed: the bound of `OrderedMap::entry_at`.
    #[inline]
    pub fn slots(&self) -> usize {
        self.entries.len()
    }

    /// The entry at a position, if it is live.
    #[inline]
    pub(crate) fn entry_at(&self, slot: usize) -> Option<&(Value, Value)> {
        self.entries.get(slot).and_then(|e| e.kv.as_ref())
    }

    /// The position of the entry for `key`, or the index slot where it would be inserted.
    #[inline]
    fn probe(&self, hash: u64, key: &Value) -> Result<usize, usize> {
        let lookup = KeyLookup::new();
        let found = self.probe_with(hash, |k| lookup.equal(k, key));
        lookup.done();
        found
    }

    /// [`OrderedMap::probe`] with the comparison of a stored key given by the caller.
    #[inline(always)]
    fn probe_with(&self, hash: u64, same: impl Fn(&Value) -> bool) -> Result<usize, usize> {
        let mask = self.index.len().wrapping_sub(1);
        if self.index.is_empty() {
            return Err(0);
        }
        let mut probe = Probe::new(hash, mask);
        let mut i = probe.slot();
        let mut free = usize::MAX;
        loop {
            match self.index[i] {
                EMPTY => return Err(if free == usize::MAX { i } else { free }),
                DUMMY => {
                    if free == usize::MAX {
                        free = i;
                    }
                }
                p => {
                    let e = &self.entries[p as usize];
                    if e.hash == hash
                        && let Some((k, _)) = &e.kv
                        && same(k)
                    {
                        return Ok(p as usize);
                    }
                }
            }
            i = probe.advance();
        }
    }

    /// The value for a key that is an `int` or a `str`, which compare without the generic
    /// walk; `None` (outer) for any other kind of key, which the caller looks up as usual.
    #[inline]
    pub fn get_plain(&self, key: &Value) -> Option<Option<&Value>> {
        let hash = table_hash(key);
        let found = match key {
            Value::Int(i) => self.probe_with(hash, |k| matches!(k, Value::Int(j) if j == i)),
            Value::Str(s) => self.probe_with(hash, |k| matches!(k, Value::Str(t) if **t == **s)),
            _ => return None,
        };
        Some(match found {
            Ok(p) => self.entries[p].kv.as_ref().map(|(_, v)| v),
            Err(_) => None,
        })
    }

    /// `insert` for a key that is an `int` or a `str`: replaces the value of an existing key
    /// (returning the old one; the stored key stays and `key` is not cloned), or adds the entry
    /// with a clone of `key`. Gives `value` back for any other kind of key.
    #[inline]
    pub fn insert_plain(&mut self, key: &Value, value: Value) -> Result<Option<Value>, Value> {
        let hash = table_hash(key);
        let found = match key {
            Value::Int(i) => self.probe_with(hash, |k| matches!(k, Value::Int(j) if j == i)),
            Value::Str(s) => self.probe_with(hash, |k| matches!(k, Value::Str(t) if **t == **s)),
            _ => return Err(value),
        };
        if let Ok(p) = found {
            if let Some((_, old)) = self.entries[p].kv.as_mut() {
                return Ok(Some(std::mem::replace(old, value)));
            }
            unreachable!("the index names a removed entry");
        }
        self.insert_new(hash, found.unwrap_err(), key.dup(), value);
        Ok(None)
    }

    #[inline]
    fn find(&self, hash: u64, key: &Value) -> Option<usize> {
        self.probe(hash, key).ok()
    }

    #[inline]
    pub fn get(&self, key: &Value) -> Option<&Value> {
        let p = self.find(table_hash(key), key)?;
        self.entries[p].kv.as_ref().map(|(_, v)| v)
    }

    #[inline]
    pub fn get_mut(&mut self, key: &Value) -> Option<&mut Value> {
        let p = self.find(table_hash(key), key)?;
        self.entries[p].kv.as_mut().map(|(_, v)| v)
    }

    #[inline]
    pub fn contains(&self, key: &Value) -> bool {
        self.find(table_hash(key), key).is_some()
    }

    /// Adds or replaces an entry. A replaced entry keeps its position and its original key.
    /// Returns the previous value and, in that case, the new key that was not needed; the
    /// caller releases both.
    #[inline]
    pub fn insert(&mut self, key: Value, value: Value) -> (Option<Value>, Option<Value>) {
        let hash = table_hash(&key);
        self.insert_hashed(hash, key, value)
    }

    /// [`OrderedMap::insert`] with the hash of `key` already computed (tests pass chosen
    /// hashes to force collisions).
    fn insert_hashed(
        &mut self,
        hash: u64,
        key: Value,
        value: Value,
    ) -> (Option<Value>, Option<Value>) {
        let slot = match self.probe(hash, &key) {
            Ok(p) => {
                if let Some((_, old)) = self.entries[p].kv.as_mut() {
                    return (Some(std::mem::replace(old, value)), Some(key));
                }
                unreachable!("the index names a removed entry");
            }
            Err(slot) => slot,
        };
        self.insert_new(hash, slot, key, value);
        (None, None)
    }

    /// Adds an entry for a key known to be absent; `slot` is where its probe ended.
    #[inline]
    fn insert_new(&mut self, hash: u64, mut slot: usize, key: Value, value: Value) {
        if (self.used + 1) * 3 > self.index.len() * 2 {
            self.rebuild_index();
            slot = self.free_slot(hash);
        }
        let pos = self.entries.len();
        assert!(pos < DUMMY as usize, "map too large");
        if self.index.get(slot) == Some(&EMPTY) {
            self.used += 1;
        }
        self.index[slot] = pos as u32;
        self.entries.push(Entry {
            hash,
            kv: Some((key, value)),
        });
        self.live += 1;
    }

    /// The first non-live slot on the probe path of `hash` (the key is known to be absent).
    #[inline]
    fn free_slot(&self, hash: u64) -> usize {
        let mut probe = Probe::new(hash, self.index.len() - 1);
        let mut i = probe.slot();
        while self.index[i] < DUMMY {
            i = probe.advance();
        }
        i
    }

    /// Makes an index sized for the live entries (at most half full after it), dropping the
    /// `DUMMY`s. Positions do not change.
    fn rebuild_index(&mut self) {
        let cap = ((self.live + 1) * 2).next_power_of_two().max(8);
        self.fill_index(cap);
    }

    fn fill_index(&mut self, cap: usize) {
        self.index.clear();
        self.index.resize(cap, EMPTY);
        let mask = cap - 1;
        for (p, e) in self.entries.iter().enumerate() {
            if e.kv.is_some() {
                let mut probe = Probe::new(e.hash, mask);
                let mut i = probe.slot();
                while self.index[i] != EMPTY {
                    i = probe.advance();
                }
                self.index[i] = p as u32;
            }
        }
        self.used = self.live;
    }

    /// Removes an entry, returning its key and value.
    #[inline]
    pub fn remove(&mut self, key: &Value) -> Option<(Value, Value)> {
        self.remove_hashed(table_hash(key), key)
    }

    fn remove_hashed(&mut self, hash: u64, key: &Value) -> Option<(Value, Value)> {
        let p = self.find(hash, key)?;
        let removed = self.entries[p].kv.take();
        self.live -= 1;
        // Turn the slot that names `p` into a DUMMY.
        let mut probe = Probe::new(hash, self.index.len() - 1);
        let mut i = probe.slot();
        while self.index[i] != p as u32 {
            i = probe.advance();
        }
        self.index[i] = DUMMY;
        if self.entries.len() - self.live > COMPACT_MIN && self.entries.len() > 2 * self.live {
            self.compact();
        }
        removed
    }

    /// Drops the tombstones and renumbers the index.
    fn compact(&mut self) {
        self.entries.retain(|e| e.kv.is_some());
        let cap = ((self.live + 1) * 2).next_power_of_two().max(8);
        self.fill_index(cap);
    }

    /// Tests: how many index slots the probe for `hash` looks at before it ends on an `EMPTY`
    /// one (the cost of an insert or a miss).
    #[cfg(test)]
    fn probe_len(&self, hash: u64) -> usize {
        if self.index.is_empty() {
            return 1;
        }
        let mut probe = Probe::new(hash, self.index.len() - 1);
        let mut i = probe.slot();
        let mut n = 1;
        while self.index[i] != EMPTY {
            i = probe.advance();
            n += 1;
        }
        n
    }

    /// Tests: how many distinct hashes the entries hold and the most entries sharing one.
    #[cfg(test)]
    fn collision_stats(&self) -> (usize, usize) {
        let mut counts = std::collections::HashMap::new();
        for e in self.entries.iter().filter(|e| e.kv.is_some()) {
            *counts.entry(e.hash).or_insert(0usize) += 1;
        }
        (counts.len(), counts.values().copied().max().unwrap_or(0))
    }

    /// Live entries in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = &(Value, Value)> {
        self.entries.iter().filter_map(|e| e.kv.as_ref())
    }

    /// Removes and returns every entry in insertion order.
    pub(crate) fn take_all(&mut self) -> Vec<(Value, Value)> {
        self.index = Vec::new();
        self.used = 0;
        self.live = 0;
        std::mem::take(&mut self.entries)
            .into_iter()
            .filter_map(|e| e.kv)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// Two handles on one cell are equal keys, so they hash alike (by the payload's address, not
    /// by the `Rc` of the handle); another cell hashes on its own.
    #[test]
    fn sync_handles_hash_by_their_payload() {
        use crate::sync::{AtomicCell, KIND_INT, SyncHandle};
        let cell = AtomicCell::new(1);
        let a = Value::Sync(SyncHandle::atomic(KIND_INT, Arc::clone(&cell)).unwrap());
        let b = Value::Sync(SyncHandle::atomic(KIND_INT, cell).unwrap());
        let c = Value::Sync(SyncHandle::atomic_with(KIND_INT, &Value::Int(1)).unwrap());
        assert_eq!(hash_value_counted(&a), hash_value_counted(&b));
        assert_ne!(hash_value_counted(&a), hash_value_counted(&c));
    }

    fn int(i: i64) -> Value {
        Value::Int(i)
    }

    /// The hash stops feeding after a number of nodes; `some(obj)` in its short form must count
    /// as the boxed form does, or two equal keys would stop at different points.
    #[test]
    fn equal_keys_stop_hashing_at_the_same_node_in_either_form_of_some_obj() {
        use colibri_check::types::TypeId;
        let obj = crate::value::ClassObj::new(TypeId(3), vec![int(1)]);
        // Marked released: a class object that is dropped otherwise is a bug the debug build says.
        drop(obj.take_fields());
        let key = |some: Value| {
            let mut items: Vec<Value> = (0..i64::from(MAX_HASH_NODES) - 4).map(int).collect();
            items.push(some);
            items.push(int(5));
            Value::tuple(items)
        };
        let short = key(Value::SomeObj(Rc::clone(&obj)));
        let boxed = key(Value::option(Some(Value::Obj(Rc::clone(&obj)))));
        assert_eq!(crate::compare::values_equal(&short, &boxed), Ok(true));
        assert_eq!(hash_value(&short), hash_value(&boxed));
        assert_eq!(table_hash(&short), table_hash(&boxed));
        // The last element is fed in both: changing it changes the hash.
        let mut other: Vec<Value> = (0..i64::from(MAX_HASH_NODES) - 4).map(int).collect();
        other.push(Value::SomeObj(Rc::clone(&obj)));
        other.push(int(6));
        assert_ne!(hash_value(&short), hash_value(&Value::tuple(other)));
    }

    #[test]
    fn tables_hash_with_a_seed_and_scripts_hash_without_one() {
        let keys = [int(1), string("a"), Value::tuple(vec![int(1), int(2)])];
        for k in &keys {
            // Stable within the process (a table keeps the hash of each entry), and not the
            // hash `x.hash()` gives, which is the same on every run.
            assert_eq!(table_hash(k), table_hash(k));
            assert_ne!(table_hash(k), hash_value(k));
            assert_eq!(hash_value(k), hash_value_with(k, &mut |_| None).0);
        }
        // The seed is fixed once it has been used.
        assert!(!set_table_seed(1));
        // The seed changes the hash, not the order of iteration.
        let mut m = OrderedMap::new();
        for i in [5, 3, 9, 1, 7] {
            m.insert(int(i), int(i));
            m.insert(string(&format!("k{i}")), int(i));
        }
        let order: Vec<i64> = m
            .iter()
            .filter_map(|(k, _)| match k {
                Value::Int(i) => Some(*i),
                _ => None,
            })
            .collect();
        assert_eq!(order, [5, 3, 9, 1, 7]);
    }

    #[test]
    fn keeps_insertion_order_and_replaces_in_place() {
        let mut m = OrderedMap::new();
        for k in [3, 1, 2] {
            assert_eq!(m.insert(int(k), int(k * 10)), (None, None));
        }
        assert_eq!(m.insert(int(1), int(99)), (Some(int(10)), Some(int(1))));
        let keys: Vec<i64> = m
            .iter()
            .map(|(k, _)| if let Value::Int(i) = k { *i } else { -1 })
            .collect();
        assert_eq!(keys, [3, 1, 2]);
        assert_eq!(m.get(&int(1)), Some(&int(99)));
        assert_eq!(m.len(), 3);
    }

    #[test]
    fn removal_leaves_order_and_survives_compaction() {
        let mut m = OrderedMap::new();
        for k in 0..200 {
            m.insert(int(k), int(k));
        }
        for k in 0..150 {
            assert_eq!(m.remove(&int(k)), Some((int(k), int(k))));
        }
        assert_eq!(m.len(), 50);
        assert_eq!(m.remove(&int(0)), None);
        let first = m.iter().next().map(|(k, _)| k.clone());
        assert_eq!(first, Some(int(150)));
        assert_eq!(m.get(&int(199)), Some(&int(199)));
        m.insert(int(5), int(5));
        assert_eq!(m.iter().last().map(|(k, _)| k.clone()), Some(int(5)));
    }

    #[test]
    fn composite_keys_compare_structurally() {
        let mut m = OrderedMap::new();
        let key = |a: i64, b: &str| Value::tuple(vec![int(a), Value::str(b)]);
        m.insert(key(1, "a"), int(1));
        m.insert(key(1, "b"), int(2));
        assert_eq!(m.get(&key(1, "b")), Some(&int(2)));
        assert_eq!(m.get(&key(2, "a")), None);
        assert_eq!(m.insert(key(1, "a"), int(3)).0, Some(int(1)));
        assert_eq!(m.len(), 2);
    }

    fn string(s: &str) -> Value {
        Value::str(s)
    }

    fn keys_of(m: &OrderedMap) -> Vec<Value> {
        m.iter().map(|(k, _)| k.clone()).collect()
    }

    /// The largest number of keys that land on one slot of a power-of-two table of `bits` bits,
    /// by the low bits of the hash (what the inner table uses to pick a slot).
    fn max_slot_load(keys: &[Value], bits: u32) -> usize {
        let mut load = std::collections::HashMap::new();
        for k in keys {
            *load
                .entry(hash_value(k) & ((1 << bits) - 1))
                .or_insert(0usize) += 1;
        }
        load.into_values().max().unwrap_or(0)
    }

    #[test]
    fn many_integer_keys_get_distinct_hashes_and_stay_findable() {
        let mut m = OrderedMap::new();
        for k in 0..100_000 {
            m.insert(int(k), int(-k));
        }
        assert_eq!(m.len(), 100_000);
        // One entry per hash: no bucket needs a second position.
        assert_eq!(m.collision_stats(), (100_000, 1));
        for k in (0..100_000).step_by(7) {
            assert_eq!(m.get(&int(k)), Some(&int(-k)));
        }
        assert_eq!(m.get(&int(100_000)), None);
        assert_eq!(m.get(&int(-1)), None);
    }

    /// Fixed seeds for the probe-count tests (the process seed is random, which would make the
    /// counts differ from run to run): well spread 64-bit values from splitmix64.
    fn test_seeds() -> Vec<u64> {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        (0..SEEDS)
            .map(|_| {
                x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
                let mut z = x;
                z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                z ^ (z >> 31)
            })
            .collect()
    }

    const SEEDS: usize = 64;

    /// Inserts `keys` under the table hash of `seed` and returns `(total, worst, count)`: the
    /// sum and the maximum of the probe lengths of the inserts, and how many keys went in.
    fn insert_probes(keys: impl Iterator<Item = i64>, seed: u64) -> (usize, usize, usize) {
        let mut m = OrderedMap::new();
        let (mut total, mut worst, mut n) = (0, 0, 0);
        for k in keys {
            let hash = int_table_hash(k, seed);
            let len = m.probe_len(hash);
            total += len;
            worst = worst.max(len);
            n += 1;
            m.insert_hashed(hash, int(k), int(k));
        }
        assert_eq!(m.len(), n);
        (total, worst, n)
    }

    /// The largest `(total, worst)` of [`insert_probes`] over every test seed.
    fn worst_over_seeds(keys: impl Fn() -> Box<dyn Iterator<Item = i64>>) -> (usize, usize) {
        let mut out = (0, 0);
        for seed in test_seeds().into_iter().take(16) {
            let (total, worst, _) = insert_probes(keys(), seed);
            out = (out.0.max(total), out.1.max(worst));
        }
        out
    }

    #[test]
    fn the_table_hash_of_an_int_is_the_block_hash() {
        // The tests above call `int_table_hash` with chosen seeds; this ties it to what tables
        // use, so that putting ints back on the general hash is noticed.
        for k in [
            0,
            1,
            4095,
            -1,
            -7,
            16_777_215,
            16_777_216,
            -16_777_217,
            1 << 40,
            i64::MIN,
        ] {
            assert_eq!(table_hash(&int(k)), int_table_hash(k, table_seed()), "{k}");
        }
    }

    #[test]
    fn counting_up_through_int_keys_never_collides() {
        // Each range lies inside one block of 2^24 keys, where the hash is the key plus one
        // offset: every key gets its own slot whatever the seed.
        for seed in test_seeds().into_iter().take(3) {
            for (start, step) in [(0i64, 1i64), (-500_000, 1), (1 << 40, 1), (3_000_000, -1)] {
                let (total, worst, n) = insert_probes((0..100_000).map(|j| start + step * j), seed);
                // Each insert looks at exactly one slot.
                assert_eq!((total, worst), (n, 1), "start {start} step {step}");
            }
        }
    }

    #[test]
    fn int_keys_spaced_by_a_power_of_two_stay_cheap_to_insert() {
        // Keys that agree in their low bits (multiples of the table size, of 2^20, 2^40, ...)
        // would all start on one slot of an unmixed hash. Count probes, not time, under 64
        // fixed seeds (the first 16 of 64 run here; the limits come from all 64). Measured (20,000 keys, worst case of the 64): spacings of
        // 2^24 and more cost under 3 probes per insert on average and 41 for the longest;
        // the families below 2^24 cost up to 11.9 on average and 72 for the longest. The limits
        // keep about a factor of 1.5 to 2 over that, and sit far below the thousands (or, with
        // linear probing only, 164 for the longest and a far larger average) that sharing one
        // start slot costs.
        let n = 20_000;
        for bits in [1, 4, 10, 13, 16, 20, 23, 24, 25, 30, 40] {
            for sign in [1i64, -1] {
                let (total, worst) =
                    worst_over_seeds(|| Box::new((0..n).map(move |j| sign * (j << bits))));
                let (avg_max, worst_max) = if bits >= 24 { (4, 80) } else { (16, 128) };
                assert!(
                    total < avg_max * n as usize && worst < worst_max,
                    "{sign} * j << {bits}: total {total} worst {worst}"
                );
            }
        }
        // Spaced by the size of the index while it fills (the sizes are powers of two).
        for cap in [1 << 12, 1 << 15, 1 << 18, 1 << 21, 1 << 26] {
            let (total, worst) = worst_over_seeds(|| Box::new((0..n).map(move |j| j * cap + 7)));
            assert!(
                total < 16 * n as usize && worst < 128,
                "spaced by {cap}: total {total} worst {worst}"
            );
        }
    }

    #[test]
    fn many_string_keys_get_distinct_hashes_and_stay_findable() {
        let mut m = OrderedMap::new();
        for k in 0..50_000 {
            m.insert(string(&format!("key{k}")), int(k));
        }
        assert_eq!(m.collision_stats(), (50_000, 1));
        for k in (0..50_000).step_by(11) {
            assert_eq!(m.get(&string(&format!("key{k}"))), Some(&int(k)));
        }
        // Strings that differ only in a short tail, a length, or a trailing NUL.
        let tricky = [
            "",
            "a",
            "a\0",
            "a\0\0",
            "ab",
            "b",
            "aaaaaaaa",
            "aaaaaaaa\0",
            "aaaaaaaab",
        ];
        let hashes: std::collections::HashSet<u64> =
            tricky.iter().map(|s| hash_value(&string(s))).collect();
        assert_eq!(hashes.len(), tricky.len());
    }

    /// The hash of a string as `Value::Str` computes it, without building a value.
    fn hs(s: &str) -> u64 {
        let mut h = KeyHasher::default();
        s.hash(&mut h);
        h.finish()
    }

    /// How many keys of a family share a full 64-bit hash with an earlier one.
    fn full_collisions(hashes: impl Iterator<Item = u64>) -> usize {
        let mut seen = std::collections::HashSet::new();
        hashes.filter(|h| !seen.insert(*h)).count()
    }

    /// Slot load (low bits) and tag spread (top 7 bits) of hashes, as the inner table sees them.
    fn check_spread(name: &str, hashes: &[u64]) {
        let n = hashes.len();
        let bits = (usize::BITS - n.leading_zeros()).clamp(4, 22);
        let mut load = std::collections::HashMap::new();
        for h in hashes {
            *load.entry(h & ((1 << bits) - 1)).or_insert(0usize) += 1;
        }
        let max = load.into_values().max().unwrap_or(0);
        assert!(max <= 16, "{name}: {max} keys on one slot of 2^{bits}");
        let mut tags = [0usize; 128];
        for h in hashes {
            tags[(h >> 57) as usize] += 1;
        }
        let top = tags.into_iter().max().unwrap_or(0);
        assert!(
            top <= n / 128 * 2 + 16,
            "{name}: {top} of {n} keys share one top-7-bit tag"
        );
    }

    #[test]
    fn string_families_have_no_full_hash_collisions_and_spread_over_slots() {
        // (a) the plain counter keys, which collided 46,824 times at 2M with the Fx step.
        let a: Vec<u64> = (0..2_000_000).map(|i| hs(&format!("key{i}"))).collect();
        assert_eq!(full_collisions(a.iter().copied()), 0, "key{{i}}");
        check_spread("key{i}", &a);
        // (b) two varying alphanumerics after a 7-byte prefix: the 8-byte boundary falls
        // between them.
        let alnum: Vec<char> = ('0'..='9').chain('a'..='z').chain('A'..='Z').collect();
        let mut b = Vec::new();
        for x in &alnum {
            for y in &alnum {
                b.push(hs(&format!("abcdefg{x}{y}")));
            }
        }
        assert_eq!(b.len(), 62 * 62);
        assert_eq!(full_collisions(b.iter().copied()), 0, "abcdefg{{x}}{{y}}");
        check_spread("abcdefg{x}{y}", &b);
        // (c) other counter-like names.
        let n = 300_000;
        type Family = (&'static str, fn(usize) -> String);
        let families: [Family; 3] = [
            ("user_{i:06}", |i| format!("user_{i:06}")),
            ("/path/to/file_{i}.txt", |i| {
                format!("/path/to/file_{i}.txt")
            }),
            ("abcd{i:08x}", |i| format!("abcd{i:08x}")),
        ];
        for (name, make) in families {
            let c: Vec<u64> = (0..n).map(|i| hs(&make(i))).collect();
            assert_eq!(full_collisions(c.iter().copied()), 0, "{name}");
            check_spread(name, &c);
        }
        // (d) strings of 9, 15, 16, 17 and 24 bytes that differ in one or two bytes at every
        // position (printable ASCII, so the varying byte is rarely the top byte of a word).
        for len in [9usize, 15, 16, 17, 24] {
            let base = vec![b'a'; len];
            let mut d = Vec::new();
            for p in 0..len {
                for q in p..len {
                    for x in b'0'..=b'z' {
                        for y in *b"0Az" {
                            let mut s = base.clone();
                            s[p] = x;
                            if q != p {
                                s[q] = y;
                            }
                            d.push(String::from_utf8(s).expect("ascii"));
                        }
                    }
                }
            }
            d.sort();
            d.dedup();
            let hashes: Vec<u64> = d.iter().map(|s| hs(s)).collect();
            assert_eq!(
                full_collisions(hashes.iter().copied()),
                0,
                "{len}-byte strings"
            );
        }
        // Dense two-character tails at the end of a 9-byte string (91% collided with Fx).
        let mut tails = Vec::new();
        for x in 0x20u8..0x7f {
            for y in 0x20u8..0x7f {
                tails.push(hs(&format!("abcdefgh{}{}", x as char, y as char)));
            }
        }
        assert_eq!(full_collisions(tails.iter().copied()), 0, "9-byte tails");
        check_spread("9-byte tails", &tails);
    }

    #[test]
    fn integer_pairs_and_struct_like_keys_have_no_full_hash_collisions() {
        // (e) tuples of two integers on a grid, and pairs (i << 32, j).
        let pair = |a: i64, b: i64| hash_value(&Value::tuple(vec![int(a), int(b)]));
        let grid: Vec<u64> = (0..1000)
            .flat_map(|i| (0..1000).map(move |j| (i, j)))
            .map(|(i, j)| pair(i, j))
            .collect();
        assert_eq!(full_collisions(grid.iter().copied()), 0, "1000x1000 grid");
        check_spread("grid", &grid);
        let wide: Vec<u64> = (0..500i64)
            .flat_map(|i| (0..500i64).map(move |j| (i, j)))
            .map(|(i, j)| pair(i << 32, j))
            .collect();
        assert_eq!(full_collisions(wide.iter().copied()), 0, "(i << 32, j)");
        check_spread("(i << 32, j)", &wide);
        // (f) a struct-like key of several small fields, each fed as a word.
        let mut fields = Vec::new();
        for a in 0..12u64 {
            for b in 0..12u64 {
                for c in 0..12u64 {
                    for d in 0..12u64 {
                        let mut h = KeyHasher::default();
                        for w in [a, b, c, d, a ^ d] {
                            h.write_u64(w);
                        }
                        fields.push(h.finish());
                    }
                }
            }
        }
        assert_eq!(full_collisions(fields.iter().copied()), 0, "struct-like");
        check_spread("struct-like", &fields);
    }

    #[test]
    fn sequential_and_power_of_two_multiples_spread_over_the_table() {
        // 2^17 slots for 100k keys: a good hash has a longest chain of about 10; a hash with weak
        // low bits piles every key of a stride onto a few slots.
        let sequential: Vec<Value> = (0..100_000).map(int).collect();
        assert!(max_slot_load(&sequential, 17) <= 16);
        for shift in [4, 8, 16, 24, 32, 40, 48, 56] {
            let strided: Vec<Value> = (0..20_000i64.min(1 << (64 - shift)))
                .map(|i| int(i.wrapping_shl(shift)))
                .collect();
            let load = max_slot_load(&strided, 15);
            assert!(load <= 14, "keys i << {shift}: {load} on one slot");
            // And the high bits (the control tag of the table) vary as well.
            let tags: std::collections::HashSet<u64> =
                strided.iter().map(|k| hash_value(k) >> 57).collect();
            assert!(
                tags.len() >= strided.len().min(128) * 3 / 4,
                "keys i << {shift}: {} tags",
                tags.len()
            );
        }
        let mut m = OrderedMap::new();
        for i in 0..20_000i64 {
            m.insert(int(i << 20), int(i));
        }
        assert_eq!(m.collision_stats(), (20_000, 1));
        assert_eq!(m.get(&int(777 << 20)), Some(&int(777)));
    }

    #[test]
    fn keys_of_different_kinds_do_not_collide_by_kind_alone() {
        let hashes: std::collections::HashSet<u64> = [
            int(1),
            Value::U64(1),
            Value::Bool(true),
            Value::Float(1.0),
            Value::Char('\u{1}'),
            string("\u{1}"),
        ]
        .iter()
        .map(hash_value)
        .collect();
        assert_eq!(hashes.len(), 6);
    }

    #[test]
    fn negative_zero_hashes_and_finds_like_zero() {
        // `==` says `-0.0` and `0.0` are equal, so a key may not hash differently.
        assert_eq!(
            hash_value(&Value::Float(-0.0)),
            hash_value(&Value::Float(0.0))
        );
        assert_eq!(hash_value(&Value::F32(-0.0)), hash_value(&Value::F32(0.0)));
        assert_ne!(
            hash_value(&Value::Float(1.0)),
            hash_value(&Value::Float(-1.0))
        );
        let mut m = OrderedMap::new();
        m.insert(Value::Float(0.0), int(1));
        m.insert(Value::Float(-0.0), int(2));
        assert_eq!(m.len(), 1);
        assert_eq!(m.get(&Value::Float(-0.0)), Some(&int(2)));
    }

    #[test]
    fn insertion_order_survives_removals_reinsertions_and_compaction() {
        let mut m = OrderedMap::new();
        for k in 0..300 {
            m.insert(string(&format!("k{k}")), int(k));
        }
        for k in (0..300).filter(|k| k % 3 != 0) {
            assert!(m.remove(&string(&format!("k{k}"))).is_some());
        }
        // 200 removals of 300 compacted the vector; the survivors keep their order.
        let survivors: Vec<Value> = (0..300)
            .filter(|k| k % 3 == 0)
            .map(|k| string(&format!("k{k}")))
            .collect();
        assert_eq!(keys_of(&m), survivors);
        // A removed key comes back at the end; a replaced one keeps its place.
        m.insert(string("k1"), int(1));
        m.insert(string("k0"), int(1000));
        let mut expected = survivors;
        expected.push(string("k1"));
        assert_eq!(keys_of(&m), expected);
        assert_eq!(m.get(&string("k0")), Some(&int(1000)));
        assert_eq!(m.take_all().len(), 101);
        assert_eq!(m.len(), 0);
        assert_eq!(m.get(&string("k0")), None);
    }

    /// A reference model: a vector of pairs in insertion order, searched linearly.
    #[derive(Default)]
    struct Model(Vec<(i64, i64)>);

    impl Model {
        fn insert(&mut self, k: i64, v: i64) -> Option<i64> {
            match self.0.iter_mut().find(|(a, _)| *a == k) {
                Some(e) => Some(std::mem::replace(&mut e.1, v)),
                None => {
                    self.0.push((k, v));
                    None
                }
            }
        }
        fn remove(&mut self, k: i64) -> Option<i64> {
            let i = self.0.iter().position(|(a, _)| *a == k)?;
            Some(self.0.remove(i).1)
        }
        fn get(&self, k: i64) -> Option<i64> {
            self.0.iter().find(|(a, _)| *a == k).map(|e| e.1)
        }
    }

    fn pairs_of(m: &OrderedMap) -> Vec<(i64, i64)> {
        m.iter()
            .map(|(k, v)| match (k, v) {
                (Value::Int(k), Value::Int(v)) => (*k, *v),
                _ => panic!("not ints"),
            })
            .collect()
    }

    /// Checks the index invariants: every live entry is reachable from its own hash, `used`
    /// counts the non-empty slots, and the index is at most two thirds full.
    fn check_invariants(m: &OrderedMap) {
        let non_empty = m.index.iter().filter(|&&s| s != EMPTY).count();
        assert_eq!(non_empty, m.used);
        assert!(m.index.is_empty() || m.used * 3 <= m.index.len() * 2);
        assert_eq!(m.entries.iter().filter(|e| e.kv.is_some()).count(), m.live);
        for (p, e) in m.entries.iter().enumerate() {
            if let Some((k, _)) = &e.kv {
                assert_eq!(m.find(e.hash, k), Some(p));
            }
        }
    }

    /// Deterministic xorshift, so the test is the same on every run.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    #[test]
    fn random_operations_match_a_reference_model() {
        for (seed, key_space) in [(1u64, 16u64), (2, 100), (3, 1000), (4, 5)] {
            let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ seed);
            let mut m = OrderedMap::new();
            let mut model = Model::default();
            for step in 0..20_000 {
                let k = (rng.next() % key_space) as i64;
                let v = rng.next() as i64;
                match rng.next() % 10 {
                    0..=4 => {
                        let (old, spare) = m.insert(int(k), int(v));
                        assert_eq!(old, model.insert(k, v).map(int), "insert {k}");
                        assert_eq!(spare.is_some(), old.is_some());
                    }
                    5..=7 => {
                        let got = m.remove(&int(k)).map(|(_, v)| v);
                        assert_eq!(got, model.remove(k).map(int), "remove {k}");
                    }
                    _ => assert_eq!(m.get(&int(k)), model.get(k).map(int).as_ref()),
                }
                assert_eq!(m.len(), model.0.len());
                if step % 997 == 0 {
                    assert_eq!(pairs_of(&m), model.0);
                    check_invariants(&m);
                }
            }
            assert_eq!(pairs_of(&m), model.0);
            check_invariants(&m);
        }
    }

    #[test]
    fn every_key_with_one_hash_is_still_found_removed_and_ordered() {
        // All 300 keys hash alike: one probe run of 300 slots, with removals in the middle.
        let mut m = OrderedMap::new();
        for k in 0..300 {
            assert_eq!(m.insert_hashed(7, int(k), int(k)), (None, None));
        }
        check_invariants(&m);
        for k in 0..300 {
            assert_eq!(m.find(7, &int(k)), Some(k as usize));
        }
        assert_eq!(m.find(7, &int(300)), None);
        // Remove every other key (not through `remove`, so the hash stays 7).
        for k in (0..300).step_by(2) {
            assert_eq!(m.remove_hashed(7, &int(k)), Some((int(k), int(k))));
        }
        for k in (1..300).step_by(2) {
            assert!(
                m.find(7, &int(k)).is_some(),
                "lost {k} behind a removed slot"
            );
        }
        // A replaced key keeps its place; a removed key comes back at the end.
        assert_eq!(m.insert_hashed(7, int(1), int(-1)).0, Some(int(1)));
        m.insert_hashed(7, int(0), int(0));
        assert_eq!(m.iter().last().map(|(k, _)| k.clone()), Some(int(0)));
        assert_eq!(m.iter().next().map(|(k, _)| k.clone()), Some(int(1)));
        check_invariants(&m);
    }

    #[test]
    fn index_grows_and_keeps_every_key_through_each_size() {
        let mut m = OrderedMap::new();
        let mut sizes = std::collections::BTreeSet::new();
        for k in 0..5000 {
            m.insert(int(k), int(k));
            sizes.insert(m.index.len());
            if k % 61 == 0 {
                check_invariants(&m);
            }
        }
        // 8, 16, ... 8192 slots: grown by doubling, never above two thirds full.
        assert!(sizes.len() >= 9, "{sizes:?}");
        assert!(sizes.iter().all(|n| n.is_power_of_two()));
        for k in 0..5000 {
            assert_eq!(m.get(&int(k)), Some(&int(k)));
        }
    }

    #[test]
    fn heavy_churn_without_growth_keeps_the_index_usable() {
        // A window of 20 live keys that slides over 100,000 keys: thousands of removals and
        // insertions. Dummies must be reclaimed (rebuilds or compaction) so that the index
        // never fills and a probe for an absent key always ends.
        let mut m = OrderedMap::new();
        for k in 0..20 {
            m.insert(int(k), int(k));
        }
        for k in 20..100_000 {
            assert!(m.remove(&int(k - 20)).is_some());
            m.insert(int(k), int(k));
            assert_eq!(m.get(&int(k - 20)), None);
            if k % 5003 == 0 {
                check_invariants(&m);
            }
        }
        assert_eq!(m.len(), 20);
        assert!(m.index.len() <= 64, "index grew to {}", m.index.len());
        assert!(m.slots() <= 100, "entries grew to {}", m.slots());
        let keys: Vec<i64> = pairs_of(&m).into_iter().map(|p| p.0).collect();
        assert_eq!(keys, (99_980..100_000).collect::<Vec<_>>());
    }

    #[test]
    fn emptying_and_refilling_a_map_works() {
        let mut m = OrderedMap::new();
        for round in 0..3 {
            for k in 0..100 {
                m.insert(int(k), int(round));
            }
            assert_eq!(m.len(), 100);
            if round == 1 {
                assert_eq!(m.take_all().len(), 100);
            } else {
                for k in 0..100 {
                    assert!(m.remove(&int(k)).is_some());
                }
            }
            assert!(m.is_empty());
            assert_eq!(m.get(&int(5)), None);
            assert_eq!(m.remove(&int(5)), None);
            check_invariants(&m);
        }
    }
}
