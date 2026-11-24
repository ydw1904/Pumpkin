//! The block states of a chunk section, readable without a lock.
//!
//! Entries are palette indices packed into atomic words. A palette only grows while the
//! section is loaded: a new state goes into the next free slot before any entry points at it,
//! and a full palette or index width is replaced by a new storage that is published with one
//! atomic pointer swap. The storage it replaces stays allocated until the section is dropped,
//! so a reader that loaded the old pointer keeps reading valid, consistent data. Writers still
//! have to be serialized by the caller (the chunk's section write lock), which is what keeps
//! counts and palette slots exact.

use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicPtr, AtomicU16, AtomicU64, Ordering};

use pumpkin_data::{
    BlockState, BlockStateId,
    block_properties::{has_random_ticks, is_air, is_liquid},
};
use pumpkin_util::encompassing_bits;
use rustc_hash::FxHashMap;
use tracing::warn;

use super::format::ChunkSectionBlockStates;
use super::palette::{
    BeNetworkSerialization, NetworkPalette, NetworkSerialization, bedrock_palette_bits,
    bedrock_water_state, has_random_ticking_fluid,
};

const SIZE: usize = 16;
const VOLUME: usize = SIZE * SIZE * SIZE;

/// Index width while the palette holds at most 16 states.
const SMALL_BITS: u32 = 4;
/// Index width for up to 256 states.
const LARGE_BITS: u32 = 8;
/// Width of a storage that holds state ids instead of palette indices.
const DIRECT_BITS: u32 = 16;
const SMALL_CAPACITY: usize = 1 << SMALL_BITS;
const LARGE_CAPACITY: usize = 1 << LARGE_BITS;
/// The smallest palette a large storage starts with; it doubles up to `LARGE_CAPACITY`.
const MIN_LARGE_CAPACITY: usize = 32;

const BLOCK_DISK_MIN_BITS: u8 = 4;
const BLOCK_NETWORK_MIN_MAP_BITS: u8 = 4;
const BLOCK_NETWORK_MAX_MAP_BITS: u8 = 8;
pub const BLOCK_NETWORK_MAX_BITS: u8 = 16;

#[inline]
const fn entry_index(x: usize, y: usize, z: usize) -> usize {
    (y * SIZE + z) * SIZE + x
}

/// Packed entries and the palette they index.
///
/// Once published, a palette slot below `len` never changes, and only the section's single
/// writer appends at `len` or rewrites entries.
struct Storage {
    bits: u32,
    /// `VOLUME * bits / 64` words. A storage that only enlarges the palette shares them.
    words: Arc<[AtomicU64]>,
    /// Empty for direct storage.
    palette: Box<[AtomicU16]>,
    /// How many entries use each palette slot.
    counts: Box<[AtomicU16]>,
    len: AtomicU16,
    /// The storage this one replaced, kept for readers that may still hold it. It stays a raw
    /// pointer until this storage is dropped: a `Box` would claim it while readers use it.
    retired: AtomicPtr<Self>,
}

impl Drop for Storage {
    fn drop(&mut self) {
        let retired = *self.retired.get_mut();
        if !retired.is_null() {
            // SAFETY: `retired` came from `Box::into_raw` and only this storage holds it. A
            // published storage is dropped only with its palette, when no reader is left.
            drop(unsafe { Box::from_raw(retired) });
        }
    }
}

impl Storage {
    fn new(
        bits: u32,
        words: Arc<[AtomicU64]>,
        palette: &[BlockStateId],
        counts: &[u16],
        capacity: usize,
    ) -> Self {
        debug_assert!(palette.len() <= capacity);
        Self {
            bits,
            words,
            palette: (0..capacity)
                .map(|i| AtomicU16::new(palette.get(i).map_or(0, |state| state.as_u16())))
                .collect(),
            counts: (0..capacity)
                .map(|i| AtomicU16::new(counts.get(i).copied().unwrap_or(0)))
                .collect(),
            len: AtomicU16::new(palette.len() as u16),
            retired: AtomicPtr::new(ptr::null_mut()),
        }
    }

    /// Packs `indices` into a palette of at most 256 states, at least `min_bits` per entry.
    fn pack(palette: &[BlockStateId], indices: &[u8; VOLUME], min_bits: u32) -> Self {
        debug_assert!(palette.len() <= LARGE_CAPACITY);
        let counts = count_indices(indices, palette.len());
        let (bits, capacity) = if palette.len() <= SMALL_CAPACITY && min_bits <= SMALL_BITS {
            (SMALL_BITS, SMALL_CAPACITY)
        } else {
            (LARGE_BITS, large_capacity(palette.len()))
        };
        let words = pack_indices(bits, indices)
            .into_iter()
            .map(AtomicU64::new)
            .collect();
        Self::new(bits, words, palette, &counts, capacity)
    }

    const fn is_direct(&self) -> bool {
        self.bits == DIRECT_BITS
    }

    /// log2 of the entries per word.
    const fn entries_per_word_log(&self) -> u32 {
        6 - self.bits.trailing_zeros()
    }

    fn load_words(&self) -> Box<[u64]> {
        self.words
            .iter()
            .map(|word| word.load(Ordering::Acquire))
            .collect()
    }

    /// Copies out every entry of a direct storage, in `get` order.
    fn copy_ids(&self, out: &mut [u16; VOLUME]) {
        for (entries, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(self.words.iter()) {
            let mut word = word.load(Ordering::Acquire);
            for entry in entries {
                *entry = word as u16;
                word >>= DIRECT_BITS;
            }
        }
    }

    #[inline]
    fn index(&self, i: usize) -> usize {
        let log = self.entries_per_word_log();
        // Acquire pairs with `store_index`, so the palette slot the index names is visible.
        let word = self.words[i >> log].load(Ordering::Acquire);
        let shift = (i & ((1 << log) - 1)) as u32 * self.bits;
        ((word >> shift) & ((1 << self.bits) - 1)) as usize
    }

    fn store_index(&self, i: usize, index: usize) {
        let log = self.entries_per_word_log();
        let word = &self.words[i >> log];
        let shift = (i & ((1 << log) - 1)) as u32 * self.bits;
        let mask = ((1 << self.bits) - 1) << shift;
        let value = (word.load(Ordering::Relaxed) & !mask) | ((index as u64) << shift);
        word.store(value, Ordering::Release);
    }

    /// The state an index stands for, or `None` when it belongs to a larger palette that has
    /// replaced this one.
    #[inline]
    fn state(&self, index: usize) -> Option<BlockStateId> {
        if self.is_direct() {
            Some(BlockStateId::new_or_air(index as u16))
        } else {
            self.palette
                .get(index)
                .map(|state| BlockStateId::new_or_air(state.load(Ordering::Relaxed)))
        }
    }

    fn len(&self) -> usize {
        self.len.load(Ordering::Acquire) as usize
    }

    fn position(&self, state: BlockStateId) -> Option<usize> {
        self.palette[..self.len()]
            .iter()
            .position(|slot| slot.load(Ordering::Relaxed) == state.as_u16())
    }

    fn add_count(&self, index: usize, delta: u16) {
        let count = &self.counts[index];
        count.store(
            count.load(Ordering::Relaxed).wrapping_add(delta),
            Ordering::Relaxed,
        );
    }

    fn states(&self) -> Box<[BlockStateId; VOLUME]> {
        let mut states = Box::new([BlockStateId::AIR; VOLUME]);
        for (i, state) in states.iter_mut().enumerate() {
            *state = self.state(self.index(i)).unwrap_or(BlockStateId::AIR);
        }
        states
    }

    /// The storage that replaces this full one: the same words under a palette twice as large,
    /// or a wider storage. Only the writer calls this, so the entries don't change meanwhile.
    fn grown(&self) -> Self {
        let len = self.len();
        if self.bits == LARGE_BITS && self.palette.len() < LARGE_CAPACITY {
            let palette: Vec<_> = self.palette[..len]
                .iter()
                .map(|slot| BlockStateId::new_or_air(slot.load(Ordering::Relaxed)))
                .collect();
            let counts: Vec<_> = self.counts[..len]
                .iter()
                .map(|count| count.load(Ordering::Relaxed))
                .collect();
            return Self::new(
                LARGE_BITS,
                Arc::clone(&self.words),
                &palette,
                &counts,
                self.palette.len() * 2,
            );
        }
        let states = self.states();
        if self.bits == SMALL_BITS {
            // Repacking drops the slots nothing uses any more.
            if let Some((palette, indices)) = index_states(&states) {
                return Self::pack(&palette, &indices, LARGE_BITS);
            }
        }
        Self::direct(&states)
    }

    fn direct(states: &[BlockStateId; VOLUME]) -> Self {
        let ids: Vec<u16> = states.iter().map(|state| state.as_u16()).collect();
        let words = pack_longs(DIRECT_BITS, &ids).map(AtomicU64::new).collect();
        Self::new(DIRECT_BITS, words, &[], &[], 0)
    }
}

/// Unpacks 4 or 8 bit palette indices, one per byte.
fn unpack_indices(bits: u32, words: &[u64], out: &mut [u8; VOLUME]) {
    if bits == SMALL_BITS {
        for (entries, &word) in out
            .as_chunks_mut::<SMALL_CAPACITY>()
            .0
            .iter_mut()
            .zip(words)
        {
            // Byte k of `even` holds entry 2k and byte k of `odd` entry 2k + 1; spreading and
            // interleaving them gives one entry per byte.
            let even = word & 0x0F0F_0F0F_0F0F_0F0F;
            let odd = (word >> SMALL_BITS) & 0x0F0F_0F0F_0F0F_0F0F;
            let low = spread_bytes(even & 0xFFFF_FFFF) | (spread_bytes(odd & 0xFFFF_FFFF) << 8);
            let high = spread_bytes(even >> 32) | (spread_bytes(odd >> 32) << 8);
            entries[..8].copy_from_slice(&low.to_le_bytes());
            entries[8..].copy_from_slice(&high.to_le_bytes());
        }
    } else {
        // Eight-bit entries are the word's bytes, lowest first.
        for (entries, &word) in out.as_chunks_mut::<8>().0.iter_mut().zip(words) {
            *entries = word.to_le_bytes();
        }
    }
}

/// Whether any 8-bit entry in `words` is `len` or more. Each entry gets a 16-bit lane, so
/// adding `256 - len` carries into the lane's high byte exactly when it is.
fn any_byte_at_least(words: &[u64], len: usize) -> bool {
    const LANES: u64 = 0x00FF_00FF_00FF_00FF;
    let add = (LARGE_CAPACITY - len) as u64 * 0x0001_0001_0001_0001;
    words
        .iter()
        .any(|&word| (((word & LANES) + add) | (((word >> 8) & LANES) + add)) & !LANES != 0)
}

/// How many entries use each of the first `len` indices.
fn count_indices(indices: &[u8; VOLUME], len: usize) -> Vec<u16> {
    // Four tables, so a run of one index doesn't wait on its own previous increment.
    let mut tables = [[0u16; LARGE_CAPACITY]; 4];
    for entries in indices.as_chunks::<4>().0 {
        for (table, &i) in tables.iter_mut().zip(entries) {
            table[i as usize] += 1;
        }
    }
    (0..len)
        .map(|i| tables.iter().map(|table| table[i]).sum())
        .collect()
}

/// Moves byte k of the low four bytes of `x` to byte 2k.
const fn spread_bytes(x: u64) -> u64 {
    let x = (x | (x << 16)) & 0x0000_FFFF_0000_FFFF;
    (x | (x << 8)) & 0x00FF_00FF_00FF_00FF
}

const fn large_capacity(len: usize) -> usize {
    let capacity = (len + 1).next_power_of_two();
    if capacity < MIN_LARGE_CAPACITY {
        MIN_LARGE_CAPACITY
    } else if capacity > LARGE_CAPACITY {
        LARGE_CAPACITY
    } else {
        capacity
    }
}

/// The distinct states in first-seen order and each entry's index into them, or `None` when
/// there are more than 256.
fn index_states(states: &[BlockStateId; VOLUME]) -> Option<(Vec<BlockStateId>, Box<[u8; VOLUME]>)> {
    let mut palette = Vec::with_capacity(SMALL_CAPACITY);
    palette.push(states[0]);
    let mut indices = Box::new([0u8; VOLUME]);
    let mut last = (states[0], 0u8);
    for (index, &state) in indices.iter_mut().zip(states.iter()) {
        if state != last.0 {
            let position = if let Some(position) = palette.iter().position(|&s| s == state) {
                position
            } else {
                if palette.len() == LARGE_CAPACITY {
                    return None;
                }
                palette.push(state);
                palette.len() - 1
            };
            last = (state, position as u8);
        }
        *index = last.1;
    }
    Some((palette, indices))
}

/// A consistent copy of a section for the encoders.
enum Snapshot {
    Single(BlockStateId),
    /// The used palette entries in palette order, their counts and each block's index.
    Indexed {
        palette: Vec<BlockStateId>,
        counts: Vec<u16>,
        entries: Entries,
    },
    /// More than 256 states: each block's state id.
    Direct(Box<[u16; VOLUME]>),
}

/// Palette indices in `get` order: the words of a palette storage, or one byte each.
enum Entries {
    Words { bits: u32, words: Box<[u64]> },
    Bytes(Box<[u8; VOLUME]>),
}

impl Entries {
    fn bytes(&self) -> Box<[u8; VOLUME]> {
        match self {
            Self::Words { bits, words } => {
                let mut bytes = Box::new([0u8; VOLUME]);
                unpack_indices(*bits, words, &mut bytes);
                bytes
            }
            Self::Bytes(bytes) => bytes.clone(),
        }
    }

    /// The indices packed `bits` wide, like vanilla's `SimpleBitStorage`.
    fn longs(&self, bits: u8) -> Box<[i64]> {
        match self {
            Self::Words { bits: own, words } if *own == u32::from(bits) => {
                words.iter().map(|&word| word as i64).collect()
            }
            _ => pack_indices(u32::from(bits), &self.bytes())
                .into_iter()
                .map(|long| long as i64)
                .collect(),
        }
    }

    fn write_bytes(&self, out: &mut Vec<u8>) {
        match self {
            Self::Words { bits, words } => {
                let start = out.len();
                out.resize(start + VOLUME, 0);
                if let Some(bytes) = out[start..].as_mut_array() {
                    unpack_indices(*bits, words, bytes);
                }
            }
            Self::Bytes(bytes) => out.extend_from_slice(&**bytes),
        }
    }
}

impl Snapshot {
    /// Drops the palette entries no block uses.
    fn compacted(palette: &[BlockStateId], mut indices: Box<[u8; VOLUME]>) -> Self {
        let counts = count_indices(&indices, palette.len());
        let mut remap = vec![0u8; palette.len()];
        let mut used = Vec::new();
        let mut used_counts = Vec::new();
        for (i, (&state, &count)) in palette.iter().zip(&counts).enumerate() {
            if count > 0 {
                remap[i] = used.len() as u8;
                used.push(state);
                used_counts.push(count);
            }
        }
        if used.len() == 1 {
            return Self::Single(used[0]);
        }
        for index in &mut *indices {
            *index = remap[*index as usize];
        }
        Self::Indexed {
            palette: used,
            counts: used_counts,
            entries: Entries::Bytes(indices),
        }
    }

    /// Indexes state ids, keeping them direct when there are more than 256 distinct ones.
    fn from_ids(ids: Box<[u16; VOLUME]>) -> Self {
        let (palette, wide) = palette_of(&ids);
        if palette.len() > LARGE_CAPACITY {
            return Self::Direct(ids);
        }
        let mut indices = Box::new([0u8; VOLUME]);
        for (index, &i) in indices.iter_mut().zip(wide.iter()) {
            *index = i as u8;
        }
        Self::compacted(&palette, indices)
    }
}

/// The distinct ids in first-seen order and each entry's index into them.
fn palette_of(ids: &[u16; VOLUME]) -> (Vec<BlockStateId>, Box<[u16; VOLUME]>) {
    let mut positions = FxHashMap::default();
    let mut palette = Vec::new();
    let mut indices = Box::new([0u16; VOLUME]);
    for (index, &id) in indices.iter_mut().zip(ids.iter()) {
        *index = *positions.entry(id).or_insert_with(|| {
            palette.push(BlockStateId::new_or_air(id));
            (palette.len() - 1) as u16
        });
    }
    (palette, indices)
}

/// Packs values `bits` wide into longs, low bits first and none split between two longs, like
/// vanilla's `SimpleBitStorage`.
fn pack_longs<T: Copy + Into<u64>>(bits: u32, values: &[T]) -> impl Iterator<Item = u64> + '_ {
    values.chunks(64 / bits as usize).map(move |chunk| {
        chunk
            .iter()
            .rev()
            .fold(0, |long, &value| (long << bits) | value.into())
    })
}

fn pack_network_longs<T: Copy + Into<u64>>(bits: u8, values: &[T]) -> Box<[i64]> {
    pack_longs(u32::from(bits), values)
        .map(|long| long as i64)
        .collect()
}

/// [`pack_longs`] for palette indices, with shortcuts for the 4 and 8 bit widths most sections
/// use.
fn pack_indices(bits: u32, indices: &[u8; VOLUME]) -> Vec<u64> {
    match bits {
        SMALL_BITS => indices
            .as_chunks::<SMALL_CAPACITY>()
            .0
            .iter()
            .map(|entries| {
                let pairs = entries.as_chunks::<2>().0;
                u64::from_le_bytes(std::array::from_fn(|i| {
                    pairs[i][0] | (pairs[i][1] << SMALL_BITS)
                }))
            })
            .collect(),
        LARGE_BITS => indices
            .as_chunks::<8>()
            .0
            .iter()
            .map(|&entries| u64::from_le_bytes(entries))
            .collect(),
        _ => pack_longs(bits, indices).collect(),
    }
}

/// Packs values `bits` wide into Bedrock's 32-bit words, taking blocks in Bedrock's x, z, y
/// order.
fn pack_be_words(bits: u8, value_at: impl Fn(usize, usize, usize) -> u16) -> Box<[u32]> {
    let mut values = Vec::with_capacity(VOLUME);
    for x in 0..SIZE {
        for z in 0..SIZE {
            for y in 0..SIZE {
                values.push(value_at(x, y, z));
            }
        }
    }
    values
        .chunks(32 / bits as usize)
        .map(|chunk| {
            chunk
                .iter()
                .rev()
                .fold(0, |word, &value| (word << bits) | u32::from(value))
        })
        .collect()
}

/// The block states of a 16x16x16 section.
///
/// Reads take no lock. Writes through [`Self::set_locked`] must be serialized by the caller;
/// a read during a write sees the old or the new state of that block.
pub struct BlockPalette {
    /// Null while every block is `single`.
    storage: AtomicPtr<Storage>,
    single: BlockStateId,
}

impl Default for BlockPalette {
    fn default() -> Self {
        Self::homogeneous(BlockStateId::AIR)
    }
}

impl Clone for BlockPalette {
    fn clone(&self) -> Self {
        self.storage().map_or_else(
            || Self::homogeneous(self.single),
            |storage| Self::from_states(&storage.states()),
        )
    }
}

impl Drop for BlockPalette {
    fn drop(&mut self) {
        let storage = *self.storage.get_mut();
        if !storage.is_null() {
            // SAFETY: the pointer came from `Box::into_raw` and `self` owns it. `&mut self`
            // rules out readers. Dropping it drops the storages it retired.
            drop(unsafe { Box::from_raw(storage) });
        }
    }
}

impl BlockPalette {
    pub const SIZE: usize = SIZE;
    pub const VOLUME: usize = VOLUME;

    #[must_use]
    pub const fn homogeneous(state: BlockStateId) -> Self {
        Self {
            storage: AtomicPtr::new(ptr::null_mut()),
            single: state,
        }
    }

    #[inline]
    fn storage(&self) -> Option<&Storage> {
        self.load().1
    }

    /// The current storage pointer and the storage behind it.
    #[inline]
    fn load(&self) -> (*mut Storage, Option<&Storage>) {
        let storage = self.storage.load(Ordering::Acquire);
        // SAFETY: the pointer is null or came from `Box::into_raw`, and the storage was fully
        // built before the release store that published it. A replaced storage stays reachable
        // through its replacement's `retired`, and storages are only freed when `self` drops,
        // which needs `&mut self`. So it lives as long as `self`, and only atomics in it change.
        (storage, unsafe { storage.as_ref() })
    }

    /// Swaps `expected` for `new`, keeping `expected` alive. Fails if another writer swapped
    /// first, which only happens when writers aren't serialized.
    fn publish(&self, expected: *mut Storage, new: Storage) -> bool {
        new.retired.store(expected, Ordering::Relaxed);
        let new = Box::into_raw(Box::new(new));
        if self
            .storage
            .compare_exchange(expected, new, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            // SAFETY: `new` was never published, so this is its only owner.
            let mut new = unsafe { Box::from_raw(new) };
            // `expected` belongs to whichever storage replaced it.
            *new.retired.get_mut() = ptr::null_mut();
            drop(new);
            return false;
        }
        true
    }

    #[inline]
    fn get_index(&self, i: usize) -> BlockStateId {
        loop {
            let Some(storage) = self.storage() else {
                return self.single;
            };
            if let Some(state) = storage.state(storage.index(i)) {
                return state;
            }
            // The index names a slot of a larger palette published after this storage was
            // loaded; loading again finds it.
        }
    }

    #[inline]
    #[must_use]
    pub fn get(&self, x: usize, y: usize, z: usize) -> BlockStateId {
        debug_assert!(x < SIZE && y < SIZE && z < SIZE);
        self.get_index(entry_index(x, y, z))
    }

    /// Sets a block and returns the state it replaced.
    pub fn set(&mut self, x: usize, y: usize, z: usize, state: BlockStateId) -> BlockStateId {
        self.set_locked(x, y, z, state)
    }

    /// Sets a block through a shared reference and returns the state it replaced.
    ///
    /// Callers must serialize writes to this palette, as `ChunkSections` does with its write
    /// lock. Unserialized writes stay memory safe but can lose updates.
    pub(crate) fn set_locked(
        &self,
        x: usize,
        y: usize,
        z: usize,
        state: BlockStateId,
    ) -> BlockStateId {
        debug_assert!(x < SIZE && y < SIZE && z < SIZE);
        let i = entry_index(x, y, z);
        loop {
            let (current, storage) = self.load();
            let Some(storage) = storage else {
                if state == self.single {
                    return state;
                }
                let storage = Storage::new(
                    SMALL_BITS,
                    (0..VOLUME * SMALL_BITS as usize / 64)
                        .map(|_| AtomicU64::new(0))
                        .collect(),
                    &[self.single, state],
                    &[VOLUME as u16 - 1, 1],
                    SMALL_CAPACITY,
                );
                storage.store_index(i, 1);
                if self.publish(current, storage) {
                    return self.single;
                }
                continue;
            };
            let old_index = storage.index(i);
            let Some(old) = storage.state(old_index) else {
                continue;
            };
            if old == state {
                return old;
            }
            if storage.is_direct() {
                storage.store_index(i, usize::from(state.as_u16()));
                return old;
            }
            let index = if let Some(index) = storage.position(state) {
                index
            } else {
                let len = storage.len();
                if len == storage.palette.len() {
                    self.publish(current, storage.grown());
                    continue;
                }
                storage.palette[len].store(state.as_u16(), Ordering::Relaxed);
                storage.counts[len].store(0, Ordering::Relaxed);
                // Release: a reader that sees the new length also sees the slot.
                storage.len.store(len as u16 + 1, Ordering::Release);
                len
            };
            storage.add_count(index, 1);
            storage.store_index(i, index);
            storage.add_count(old_index, u16::MAX);
            return old;
        }
    }

    /// Builds a palette from the state of every block.
    pub(crate) fn from_fn(mut value_at: impl FnMut(usize, usize, usize) -> BlockStateId) -> Self {
        let mut states = Box::new([BlockStateId::AIR; VOLUME]);
        for y in 0..SIZE {
            for z in 0..SIZE {
                for x in 0..SIZE {
                    states[entry_index(x, y, z)] = value_at(x, y, z);
                }
            }
        }
        Self::from_states(&states)
    }

    fn from_states(states: &[BlockStateId; VOLUME]) -> Self {
        match index_states(states) {
            Some((palette, _)) if palette.len() == 1 => Self::homogeneous(palette[0]),
            Some((palette, indices)) => {
                Self::from_storage(Storage::pack(&palette, &indices, SMALL_BITS))
            }
            None => Self::from_storage(Storage::direct(states)),
        }
    }

    /// Builds a palette that keeps the order of `palette`, which holds at most 256 states.
    /// Every index must be in range.
    fn from_indices(palette: &[BlockStateId], indices: &[u8; VOLUME]) -> Self {
        let first = indices[0];
        if indices.iter().all(|&i| i == first) {
            return Self::homogeneous(palette[first as usize]);
        }
        Self::from_storage(Storage::pack(palette, indices, SMALL_BITS))
    }

    fn from_storage(storage: Storage) -> Self {
        Self {
            storage: AtomicPtr::new(Box::into_raw(Box::new(storage))),
            single: BlockStateId::AIR,
        }
    }

    /// The state of every block when the palette has only ever held one.
    #[must_use]
    pub fn single_state(&self) -> Option<BlockStateId> {
        self.storage().is_none().then_some(self.single)
    }

    pub fn iter(&self) -> impl Iterator<Item = BlockStateId> + '_ {
        (0..VOLUME).map(|i| self.get_index(i))
    }

    /// Calls `f` with each used state and how many blocks have it. Direct storage reports
    /// every block on its own.
    fn try_for_each_count<B>(
        &self,
        mut f: impl FnMut(BlockStateId, u16) -> std::ops::ControlFlow<B>,
    ) -> std::ops::ControlFlow<B> {
        match self.storage() {
            None => f(self.single, VOLUME as u16),
            Some(storage) if storage.is_direct() => {
                (0..VOLUME).try_for_each(|i| f(self.get_index(i), 1))
            }
            Some(storage) => {
                let len = storage.len();
                storage.palette[..len]
                    .iter()
                    .zip(&storage.counts[..len])
                    .try_for_each(|(state, count)| {
                        let count = count.load(Ordering::Relaxed);
                        if count == 0 {
                            std::ops::ControlFlow::Continue(())
                        } else {
                            f(
                                BlockStateId::new_or_air(state.load(Ordering::Relaxed)),
                                count,
                            )
                        }
                    })
            }
        }
    }

    fn count_matching(&self, mut predicate: impl FnMut(BlockStateId) -> bool) -> u16 {
        let mut total = 0u16;
        let _ = self.try_for_each_count::<()>(|state, count| {
            if predicate(state) {
                total = total.saturating_add(count);
            }
            std::ops::ControlFlow::Continue(())
        });
        total
    }

    /// Returns whether any stored value matches the predicate.
    #[must_use]
    pub fn contains_matching(&self, mut predicate: impl FnMut(BlockStateId) -> bool) -> bool {
        self.try_for_each_count(|state, _| {
            if predicate(state) {
                std::ops::ControlFlow::Break(())
            } else {
                std::ops::ControlFlow::Continue(())
            }
        })
        .is_break()
    }

    /// Check if the entire chunk is filled with only air
    #[must_use]
    pub fn has_only_air(&self) -> bool {
        !self.contains_matching(|state| !is_air(state))
    }

    #[must_use]
    pub fn random_ticking_counts(&self) -> (u16, u16) {
        let mut counts = (0u16, 0u16);
        let _ = self.try_for_each_count::<()>(|state, count| {
            if has_random_ticks(state) {
                counts.0 = counts.0.saturating_add(count);
            }
            if has_random_ticking_fluid(state) {
                counts.1 = counts.1.saturating_add(count);
            }
            std::ops::ControlFlow::Continue(())
        });
        counts
    }

    #[must_use]
    pub fn non_air_block_count(&self) -> u16 {
        self.count_matching(|state| !is_air(state))
    }

    #[must_use]
    pub fn liquid_block_count(&self) -> u16 {
        self.count_matching(is_liquid)
    }

    fn snapshot(&self) -> Snapshot {
        loop {
            let Some(storage) = self.storage() else {
                return Snapshot::Single(self.single);
            };
            if storage.is_direct() {
                let mut ids = Box::new([0u16; VOLUME]);
                storage.copy_ids(&mut ids);
                return Snapshot::from_ids(ids);
            }
            let words = storage.load_words();
            // Read after the entries, so it covers every index seen in them. Larger indices
            // only come from a full large palette replaced by a larger one over the same words.
            let len = storage.len();
            if storage.bits == LARGE_BITS
                && len == storage.palette.len()
                && len < LARGE_CAPACITY
                && any_byte_at_least(&words, len)
            {
                continue;
            }
            let palette: Vec<_> = storage.palette[..len]
                .iter()
                .map(|slot| BlockStateId::new_or_air(slot.load(Ordering::Relaxed)))
                .collect();
            let counts: Vec<_> = storage.counts[..len]
                .iter()
                .map(|count| count.load(Ordering::Relaxed))
                .collect();
            let entries = Entries::Words {
                bits: storage.bits,
                words,
            };
            if counts.contains(&0) {
                return Snapshot::compacted(&palette, entries.bytes());
            }
            return Snapshot::Indexed {
                palette,
                counts,
                entries,
            };
        }
    }

    /// Builds Bedrock's secondary water storage for blocks whose Java state also contains water.
    ///
    /// Bedrock expects mixed secondary storages to use a one-bit, air-first palette. The first
    /// entry is the default for every position not occupied by water.
    #[must_use]
    pub fn convert_be_water_network(&self) -> Option<BeNetworkSerialization<u32>> {
        let air = pumpkin_data::Block::AIR.default_state.id;
        let water = pumpkin_data::Block::WATER.default_state.id;
        let mixed = |packed_data| BeNetworkSerialization {
            bits_per_entry: 1,
            palette: NetworkPalette::Indirect(Box::new([
                BlockState::to_be_network_id(air),
                BlockState::to_be_network_id(water),
            ])),
            packed_data,
        };
        match self.snapshot() {
            Snapshot::Single(id) => {
                (bedrock_water_state(id) != air).then_some(BeNetworkSerialization {
                    bits_per_entry: 0,
                    palette: NetworkPalette::Single(BlockState::to_be_network_id(water)),
                    packed_data: Box::new([]),
                })
            }
            Snapshot::Indexed {
                palette, entries, ..
            } => {
                let indices = entries.bytes();
                let water_states = palette
                    .iter()
                    .map(|&id| bedrock_water_state(id) != air)
                    .collect::<Vec<_>>();
                if !water_states.contains(&true) {
                    return None;
                }
                Some(mixed(pack_be_words(1, |x, y, z| {
                    u16::from(water_states[indices[entry_index(x, y, z)] as usize])
                })))
            }
            Snapshot::Direct(ids) => {
                let has_water = |id: u16| bedrock_water_state(BlockStateId::new_or_air(id)) != air;
                if !ids.iter().any(|&id| has_water(id)) {
                    return None;
                }
                Some(mixed(pack_be_words(1, |x, y, z| {
                    u16::from(has_water(ids[entry_index(x, y, z)]))
                })))
            }
        }
    }

    #[must_use]
    pub fn convert_network(&self) -> NetworkSerialization<u16> {
        match self.snapshot() {
            Snapshot::Single(id) => NetworkSerialization {
                bits_per_entry: 0,
                palette: NetworkPalette::Single(id.as_u16()),
                packed_data: Box::new([]),
            },
            Snapshot::Indexed {
                palette, entries, ..
            } => {
                let raw_bits_per_entry = encompassing_bits(palette.len());
                debug_assert!(raw_bits_per_entry <= BLOCK_NETWORK_MAX_MAP_BITS);
                let bits_per_entry = raw_bits_per_entry.max(BLOCK_NETWORK_MIN_MAP_BITS);
                NetworkSerialization {
                    bits_per_entry,
                    palette: NetworkPalette::Indirect(
                        palette.iter().map(|id| id.as_u16()).collect(),
                    ),
                    packed_data: entries.longs(bits_per_entry),
                }
            }
            Snapshot::Direct(ids) => NetworkSerialization {
                bits_per_entry: BLOCK_NETWORK_MAX_BITS,
                palette: NetworkPalette::Direct,
                packed_data: pack_network_longs(BLOCK_NETWORK_MAX_BITS, &*ids),
            },
        }
    }

    #[must_use]
    pub fn convert_be_network(&self) -> BeNetworkSerialization<u32> {
        let indirect = |palette: &[BlockStateId], index_at: &dyn Fn(usize) -> u16| {
            let bits_per_entry = bedrock_palette_bits(palette.len());
            BeNetworkSerialization {
                bits_per_entry,
                packed_data: pack_be_words(bits_per_entry, |x, y, z| {
                    index_at(entry_index(x, y, z))
                }),
                palette: NetworkPalette::Indirect(
                    palette
                        .iter()
                        .map(|&id| BlockState::to_be_network_id(id))
                        .collect(),
                ),
            }
        };
        match self.snapshot() {
            Snapshot::Single(id) => BeNetworkSerialization {
                bits_per_entry: 0,
                palette: NetworkPalette::Single(BlockState::to_be_network_id(id)),
                packed_data: Box::new([]),
            },
            Snapshot::Indexed {
                palette, entries, ..
            } => {
                let indices = entries.bytes();
                indirect(&palette, &|i| u16::from(indices[i]))
            }
            Snapshot::Direct(ids) => {
                let (palette, indices) = palette_of(&ids);
                indirect(&palette, &|i| indices[i])
            }
        }
    }

    #[must_use]
    pub fn from_disk_nbt(nbt: ChunkSectionBlockStates) -> Self {
        let palette = nbt.palette;
        let packed_data = nbt.data.unwrap_or_default();
        if palette.is_empty() {
            warn!("No palette data! Defaulting...");
            return Self::default();
        }
        if palette.len() == 1 {
            return Self::homogeneous(palette[0]);
        }

        let bits = encompassing_bits(palette.len()).max(BLOCK_DISK_MIN_BITS);
        let mask = (1u64 << bits) - 1;
        let mut indices = Box::new([0u16; VOLUME]);
        let mut out_of_bounds = false;
        // Entries past the end of a short array stay 0.
        for (entries, &long) in indices.chunks_mut(64 / bits as usize).zip(&packed_data) {
            let mut long = long as u64;
            for index in entries {
                let value = long & mask;
                long >>= bits;
                if (value as usize) < palette.len() {
                    *index = value as u16;
                } else {
                    out_of_bounds = true;
                }
            }
        }
        if out_of_bounds {
            warn!("Lookup index out of bounds! Defaulting...");
        }
        if palette.len() > LARGE_CAPACITY {
            let mut states = Box::new([BlockStateId::AIR; VOLUME]);
            for (state, &i) in states.iter_mut().zip(indices.iter()) {
                *state = palette[i as usize];
            }
            return Self::from_states(&states);
        }
        let mut narrow = Box::new([0u8; VOLUME]);
        for (narrow, &i) in narrow.iter_mut().zip(indices.iter()) {
            *narrow = i as u8;
        }
        Self::from_indices(&palette, &narrow)
    }

    #[must_use]
    pub fn to_disk_nbt(&self) -> ChunkSectionBlockStates {
        match self.snapshot() {
            Snapshot::Single(id) => ChunkSectionBlockStates {
                data: None,
                palette: Box::new([id]),
            },
            Snapshot::Indexed {
                palette, entries, ..
            } => {
                let bits = encompassing_bits(palette.len()).max(BLOCK_DISK_MIN_BITS);
                ChunkSectionBlockStates {
                    data: Some(entries.longs(bits)),
                    palette: palette.into_boxed_slice(),
                }
            }
            Snapshot::Direct(ids) => {
                let (palette, indices) = palette_of(&ids);
                let bits = encompassing_bits(palette.len());
                ChunkSectionBlockStates {
                    data: Some(pack_network_longs(bits, &*indices)),
                    palette: palette.into_boxed_slice(),
                }
            }
        }
    }

    pub(crate) fn write_pump_binary(&self, out: &mut Vec<u8>) {
        use bytes::BufMut;

        match self.snapshot() {
            Snapshot::Single(id) => {
                out.put_u8(0);
                out.put_u16(id.as_u16());
            }
            Snapshot::Indexed {
                palette,
                counts,
                entries,
            } => {
                out.put_u8(1);
                out.put_u16(palette.len() as u16);
                for (&id, &count) in palette.iter().zip(&counts) {
                    out.put_u16(id.as_u16());
                    out.put_u16(count);
                }
                entries.write_bytes(out);
            }
            Snapshot::Direct(ids) => {
                out.put_u8(2);
                for &id in &*ids {
                    out.put_u16(id);
                }
            }
        }
    }

    pub(crate) fn read_pump_binary(buf: &mut &[u8]) -> Result<Self, super::ChunkParsingError> {
        use bytes::Buf;

        if !buf.has_remaining() {
            return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                "Unexpected EOF reading block palette mode".into(),
            ));
        }
        match buf.get_u8() {
            0 => {
                if buf.remaining() < 2 {
                    return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                        "Unexpected EOF reading homogeneous block palette".into(),
                    ));
                }
                Ok(Self::homogeneous(BlockStateId::new_or_air(buf.get_u16())))
            }
            1 => {
                if buf.remaining() < 2 {
                    return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                        "Unexpected EOF reading indexed block palette length".into(),
                    ));
                }
                let palette_len = buf.get_u16() as usize;
                if !(1..=LARGE_CAPACITY).contains(&palette_len)
                    || buf.remaining() < palette_len * 4 + VOLUME
                {
                    return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                        "Invalid indexed block palette length".into(),
                    ));
                }
                let mut palette = Vec::with_capacity(palette_len);
                for _ in 0..palette_len {
                    palette.push(BlockStateId::new_or_air(buf.get_u16()));
                    // Counts are rebuilt from the indices.
                    buf.advance(2);
                }
                let mut indices = Box::new([0u8; VOLUME]);
                indices.copy_from_slice(&buf[..VOLUME]);
                buf.advance(VOLUME);
                if usize::from(indices.iter().fold(0, |max, &i| max.max(i))) >= palette_len {
                    for index in &mut *indices {
                        if usize::from(*index) >= palette_len {
                            *index = 0;
                        }
                    }
                }
                Ok(Self::from_indices(&palette, &indices))
            }
            2 => {
                if buf.remaining() < VOLUME * 2 {
                    return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                        "Unexpected EOF reading dense block palette".into(),
                    ));
                }
                let mut states = Box::new([BlockStateId::AIR; VOLUME]);
                for slot in &mut *states {
                    *slot = BlockStateId::new_or_air(buf.get_u16());
                }
                Ok(Self::from_states(&states))
            }
            mode => Err(super::ChunkParsingError::ErrorDeserializingChunk(format!(
                "Unknown block palette mode {mode}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{BlockPalette, NetworkPalette, NetworkSerialization, SIZE, VOLUME};
    use pumpkin_data::{Block, BlockStateId};
    use std::sync::atomic::{AtomicBool, Ordering};

    fn state(id: usize) -> BlockStateId {
        BlockStateId::new_or_air(id as u16)
    }

    const fn position(index: usize) -> (usize, usize, usize) {
        (index % SIZE, index / (SIZE * SIZE), (index / SIZE) % SIZE)
    }

    /// The state of every block, decoded from a Java chunk data section.
    fn decode_network(network: &NetworkSerialization<u16>) -> Vec<u16> {
        let bits = network.bits_per_entry as usize;
        if let NetworkPalette::Single(id) = network.palette {
            return vec![id; VOLUME];
        }
        let per_long = 64 / bits;
        (0..VOLUME)
            .map(|i| {
                let long = network.packed_data[i / per_long] as u64;
                let value = ((long >> ((i % per_long) * bits)) & ((1 << bits) - 1)) as u16;
                match &network.palette {
                    NetworkPalette::Indirect(palette) => palette[value as usize],
                    _ => value,
                }
            })
            .collect()
    }

    fn assert_holds(palette: &BlockPalette, expected: &[BlockStateId]) {
        let expected_ids: Vec<u16> = expected.iter().map(|s| s.as_u16()).collect();
        assert_eq!(palette.iter().collect::<Vec<_>>(), expected);
        assert_eq!(decode_network(&palette.convert_network()), expected_ids);
        let from_disk = BlockPalette::from_disk_nbt(palette.to_disk_nbt());
        assert_eq!(from_disk.iter().collect::<Vec<_>>(), expected);
        let mut pump = Vec::new();
        palette.write_pump_binary(&mut pump);
        let from_pump = BlockPalette::read_pump_binary(&mut pump.as_slice()).unwrap();
        assert_eq!(from_pump.iter().collect::<Vec<_>>(), expected);
        let non_air = expected.iter().filter(|s| !s.to_state().is_air()).count();
        assert_eq!(usize::from(palette.non_air_block_count()), non_air);
    }

    #[test]
    fn matching_visits_distinct_values_after_mutations() {
        let mut palette = BlockPalette::default();
        let plate = Block::STONE_PRESSURE_PLATE.default_state.id;
        assert!(!palette.contains_matching(|state| state == plate));
        palette.set(1, 2, 3, plate);
        assert!(palette.contains_matching(|state| state == plate));
        let mut visited = Vec::new();
        assert!(!palette.contains_matching(|state| {
            visited.push(state);
            false
        }));
        assert_eq!(visited.len(), 2);
        palette.set(1, 2, 3, Block::AIR.default_state.id);
        assert!(!palette.contains_matching(|state| state == plate));
        assert!(palette.has_only_air());
    }

    #[test]
    fn matching_uses_stored_indices_when_binary_counts_are_incorrect()
    -> Result<(), Box<dyn std::error::Error>> {
        use bytes::BufMut;

        let plate = Block::STONE_PRESSURE_PLATE.default_state.id;
        let air = Block::AIR.default_state.id;
        let mut encoded = vec![1, 0, 2];
        encoded.put_u16(plate.as_u16());
        encoded.put_u16(0);
        encoded.put_u16(air.as_u16());
        encoded.put_u16(BlockPalette::VOLUME as u16);
        encoded.resize(encoded.len() + BlockPalette::VOLUME, 0);
        let palette = BlockPalette::read_pump_binary(&mut encoded.as_slice())?;
        assert!(palette.iter().all(|value| value == plate));
        assert!(palette.contains_matching(|value| value == plate));
        assert!(!palette.contains_matching(|value| value == air));
        Ok(())
    }

    fn assert_bulk_matches_mutations(value_at: impl Fn(usize, usize, usize) -> BlockStateId) {
        let mut mutated = BlockPalette::default();
        for y in 0..SIZE {
            for z in 0..SIZE {
                for x in 0..SIZE {
                    mutated.set(x, y, z, value_at(x, y, z));
                }
            }
        }
        let bulk = BlockPalette::from_fn(&value_at);

        assert_eq!(
            mutated.iter().collect::<Vec<_>>(),
            bulk.iter().collect::<Vec<_>>()
        );
        assert_eq!(
            mutated.random_ticking_counts(),
            bulk.random_ticking_counts()
        );
        assert_eq!(mutated.non_air_block_count(), bulk.non_air_block_count());
        assert_eq!(mutated.liquid_block_count(), bulk.liquid_block_count());

        let mutated_network = mutated.convert_network();
        let bulk_network = bulk.convert_network();
        assert_eq!(mutated_network.bits_per_entry, bulk_network.bits_per_entry);
        assert_eq!(mutated_network.packed_data, bulk_network.packed_data);
        assert_eq!(
            decode_network(&mutated_network),
            decode_network(&bulk_network)
        );
    }

    #[test]
    fn bulk_palette_matches_individual_mutations() {
        let states = [
            Block::AIR.default_state.id,
            Block::STONE.default_state.id,
            Block::WATER.default_state.id,
            Block::LAVA.default_state.id,
        ];
        assert_bulk_matches_mutations(|x, y, z| states[(x + y + z) % states.len()]);
    }

    #[test]
    fn bulk_palette_handles_homogeneous_sections() {
        assert_bulk_matches_mutations(|_, _, _| Block::STONE.default_state.id);
    }

    #[test]
    fn bulk_palette_handles_direct_network_palettes() {
        assert_bulk_matches_mutations(|x, y, z| state((y * 256 + z * 16 + x) % 300));
    }

    #[test]
    fn every_storage_width_keeps_blocks_and_codecs() {
        // Walks a section through the small palette, each large palette size and direct
        // storage, then down to a few states, checking every codec on the way.
        let mut palette = BlockPalette::default();
        let mut expected = vec![BlockStateId::AIR; VOLUME];
        let mut distinct = std::collections::HashSet::from([BlockStateId::AIR]);
        let mut i = 0usize;
        for target in [2, 16, 17, 33, 65, 129, 256, 257, 400] {
            while distinct.len() < target {
                let index = (i * 2_654_435_761) % VOLUME;
                let new = state(1 + i % 1000);
                let (x, y, z) = position(index);
                assert_eq!(palette.set(x, y, z, new), expected[index]);
                expected[index] = new;
                distinct = expected.iter().copied().collect();
                i += 1;
            }
            assert_holds(&palette, &expected);
        }
        for (index, expected) in expected.iter_mut().enumerate() {
            let (x, y, z) = position(index);
            *expected = state(1 + index % 3);
            palette.set(x, y, z, *expected);
        }
        assert_holds(&palette, &expected);
        assert_eq!(palette.clone().iter().collect::<Vec<_>>(), expected);
    }

    #[test]
    fn concurrent_reads_only_see_written_states() {
        // Reads and encodes racing writes that take the palette through every storage width
        // must only see states the block held at some point.
        let (rounds, reads, encodes) = if cfg!(miri) {
            (6, 2_000, 3)
        } else {
            (40, 400_000, 200)
        };
        let positions: Vec<usize> = (0..64).map(|p| (p * 977) % VOLUME).collect();
        let written = |p: usize, round: usize| state(1 + (p * 7 + round * 13) % 600);
        let held = |p: Option<usize>, seen: BlockStateId| {
            seen == BlockStateId::AIR
                || p.is_some_and(|p| (0..rounds).any(|round| written(p, round) == seen))
        };
        let palette = BlockPalette::default();
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let (palette, positions, done) = (&palette, &positions, &done);
            scope.spawn(move || {
                for _ in 0..encodes {
                    let ids = decode_network(&palette.convert_network());
                    for (index, &id) in ids.iter().enumerate() {
                        let p = positions.iter().position(|&i| i == index);
                        assert!(held(p, state(id.into())), "encoded {id} at {index}");
                    }
                }
            });
            for seed in 1..=2u64 {
                scope.spawn(move || {
                    let mut n = seed;
                    let mut count = 0;
                    while count < reads || !done.load(Ordering::Relaxed) {
                        n = n
                            .wrapping_mul(6_364_136_223_846_793_005)
                            .wrapping_add(1_442_695_040_888_963_407);
                        let p = (n >> 33) as usize % positions.len();
                        let (x, y, z) = position(positions[p]);
                        let seen = palette.get(x, y, z);
                        assert!(held(Some(p), seen), "read {seen:?}, never written there");
                        count += 1;
                    }
                });
            }
            for round in 0..rounds {
                for (p, &index) in positions.iter().enumerate() {
                    let (x, y, z) = position(index);
                    palette.set_locked(x, y, z, written(p, round));
                }
            }
            done.store(true, Ordering::Relaxed);
        });
        for (p, &index) in positions.iter().enumerate() {
            let (x, y, z) = position(index);
            assert_eq!(palette.get(x, y, z), written(p, rounds - 1));
        }
    }

    #[test]
    fn byte_bound_check_finds_large_indices() {
        let words = [0x1F1F_1F1F_1F1F_1F1Fu64; 4];
        assert!(!super::any_byte_at_least(&words, 32));
        assert!(super::any_byte_at_least(&words, 31));
        let mut words = [0x0102_0304_0506_0708u64; 4];
        assert!(!super::any_byte_at_least(&words, 9));
        words[3] |= 0xFF << 40;
        assert!(super::any_byte_at_least(&words, 255));
    }

    #[test]
    fn bedrock_palette_uses_supported_bit_widths() {
        let palette = BlockPalette::from_fn(|x, y, z| state((y * 256 + z * 16 + x) % 65));
        let network = palette.convert_be_network();

        assert_eq!(network.bits_per_entry, 8);
        assert_eq!(network.packed_data.len(), 1024);
        assert!(matches!(network.palette, NetworkPalette::Indirect(values) if values.len() == 65));
    }

    #[test]
    fn bedrock_water_palette_uses_bedrock_block_order() {
        let mut palette = BlockPalette::default();
        palette.set(1, 2, 3, Block::SEAGRASS.default_state.id);

        let network = palette.convert_be_water_network().unwrap();
        let (x, y, z) = (1, 2, 3);
        let bedrock_index = x * 256 + z * 16 + y;

        assert_eq!(network.bits_per_entry, 1);
        assert_eq!(
            network.packed_data[bedrock_index / 32],
            1 << (bedrock_index % 32)
        );
        assert_eq!(
            network
                .packed_data
                .iter()
                .filter(|&&word| word != 0)
                .count(),
            1
        );
    }
}
