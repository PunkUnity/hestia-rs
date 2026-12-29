//! Reused byte buffers for reassembled access units.
//!
//! A 4K frame is 300 KB to 2.4 MB, so every assembled frame used to take the
//! allocator's large-object path: mmap, then munmap when the decoder dropped
//! it, plus first-touch page faults on the way in. Sixty of those a second is
//! most of the receive thread's allocator traffic, and the fault burst is
//! visible as the latency spike on keyframes. The assembler hands out buffers
//! from a small ring instead; the buffer returns to the ring when the last
//! owner drops it, which is normally right after the decoder copied it into a
//! codec input buffer.

use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex};

/// How many buffers the ring keeps. The receive thread, the decode queue and
/// the decoder each hold one at most, so this covers a whole pipeline.
const MAX_POOLED: usize = 4;
/// Buffers above this size are dropped instead of pooled: a one-off huge
/// keyframe should not push the steady-state buffers out of the ring.
const MAX_POOLED_CAPACITY: usize = 4 << 20;

#[derive(Debug, Default)]
struct Ring {
    buffers: Vec<Vec<u8>>,
}

/// The owner of a set of reusable buffers. Cheap to clone (an `Arc`).
#[derive(Debug, Default, Clone)]
pub struct BufferPool {
    ring: Arc<Mutex<Ring>>,
}

impl BufferPool {
    /// A buffer at least `len` bytes long, taken from the ring when one fits.
    /// A recycled buffer keeps its pages and comes back empty.
    pub fn take(&self, len: usize) -> PooledBytes {
        let mut ring = self.ring.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let buffer = ring
            .buffers
            .iter()
            .rposition(|buffer| buffer.capacity() >= len)
            .map(|index| ring.buffers.remove(index))
            .unwrap_or_else(|| Vec::with_capacity(len));
        drop(ring);
        let mut buffer = buffer;
        buffer.clear();
        PooledBytes {
            buffer,
            pool: Some(self.clone()),
        }
    }

    fn give(&self, buffer: Vec<u8>) {
        if buffer.capacity() > MAX_POOLED_CAPACITY {
            return;
        }
        let mut ring = self.ring.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if ring.buffers.len() < MAX_POOLED {
            ring.buffers.push(buffer);
        } else if let Some(smallest) = ring.buffers.iter_mut().min_by_key(|kept| kept.capacity())
            && smallest.capacity() < buffer.capacity()
        {
            // Frames grew, as when a game starts: small buffers left from the
            // desktop would never fit one again.
            *smallest = buffer;
        }
    }
}

/// A byte buffer that returns itself to its [`BufferPool`] when dropped.
///
/// It reads as a `Vec<u8>`: everything that only inspects the access unit
/// (`&frame.data`, `frame.data.len()`, slicing) works unchanged. Cloning makes
/// a plain copy rather than a second owner, because two live views of one
/// buffer would be handed to two different decoders.
pub struct PooledBytes {
    buffer: Vec<u8>,
    pool: Option<BufferPool>,
}

impl PooledBytes {
    /// A buffer that is not part of any pool.
    pub fn owned(buffer: Vec<u8>) -> Self {
        Self { buffer, pool: None }
    }

    /// Give up the buffer, e.g. to an API that wants the `Vec` itself.
    pub fn into_vec(mut self) -> Vec<u8> {
        std::mem::take(&mut self.buffer)
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.buffer
    }
}

impl Default for PooledBytes {
    fn default() -> Self {
        Self::owned(Vec::new())
    }
}

impl Deref for PooledBytes {
    type Target = Vec<u8>;

    fn deref(&self) -> &Self::Target {
        &self.buffer
    }
}

impl DerefMut for PooledBytes {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.buffer
    }
}

impl Drop for PooledBytes {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            let buffer = std::mem::take(&mut self.buffer);
            if !buffer.is_empty() {
                pool.give(buffer);
            }
        }
    }
}

impl Clone for PooledBytes {
    fn clone(&self) -> Self {
        Self::owned(self.buffer.clone())
    }
}

impl From<Vec<u8>> for PooledBytes {
    fn from(buffer: Vec<u8>) -> Self {
        Self::owned(buffer)
    }
}

impl PartialEq for PooledBytes {
    fn eq(&self, other: &Self) -> bool {
        self.buffer == other.buffer
    }
}

impl Eq for PooledBytes {}

impl PartialEq<Vec<u8>> for PooledBytes {
    fn eq(&self, other: &Vec<u8>) -> bool {
        self.buffer == *other
    }
}

impl PartialEq<[u8]> for PooledBytes {
    fn eq(&self, other: &[u8]) -> bool {
        self.buffer.as_slice() == other
    }
}

impl<const N: usize> PartialEq<[u8; N]> for PooledBytes {
    fn eq(&self, other: &[u8; N]) -> bool {
        self.buffer.as_slice() == other
    }
}

impl std::fmt::Debug for PooledBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PooledBytes({} bytes)", self.buffer.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffers_come_back_to_the_ring() {
        let pool = BufferPool::default();
        let first = pool.take(1024).into_vec();
        let reused = pool.take(1024);
        assert!(reused.capacity() >= first.capacity());
    }

    #[test]
    fn a_bigger_request_gets_a_bigger_buffer() {
        let pool = BufferPool::default();
        let small = pool.take(64);
        drop(small);
        let big = pool.take(1 << 20);
        assert!(big.capacity() >= 1 << 20);
    }

    #[test]
    fn a_full_ring_follows_frames_that_grow() {
        let pool = BufferPool::default();
        let filled = |len: usize| {
            let mut buffer = pool.take(len);
            buffer.resize(len, 1);
            buffer
        };
        let largest = || {
            let ring = pool.ring.lock().unwrap();
            assert_eq!(ring.buffers.len(), MAX_POOLED);
            ring.buffers.iter().map(Vec::capacity).max().unwrap()
        };
        let desktop: Vec<_> = (0..MAX_POOLED).map(|_| filled(1000)).collect();
        drop(desktop);
        assert!(largest() < 500_000);
        drop(filled(500_000));
        assert!(largest() >= 500_000);
        // Small frames don't push the large buffer out again.
        let small: Vec<_> = (0..=MAX_POOLED).map(|_| filled(10)).collect();
        drop(small);
        assert!(largest() >= 500_000);
    }

    #[test]
    fn an_oversized_buffer_is_not_pooled() {
        let pool = BufferPool::default();
        let huge = pool.take(MAX_POOLED_CAPACITY + 1);
        assert!(huge.capacity() > MAX_POOLED_CAPACITY);
        drop(huge);
        assert!(pool.ring.lock().unwrap().buffers.is_empty());
    }

    #[test]
    fn the_ring_does_not_grow_past_its_cap() {
        let pool = BufferPool::default();
        // Held at the same time, so dropping them cannot reuse one another.
        let live: Vec<_> = (0..(MAX_POOLED + 4))
            .map(|_| {
                let mut buffer = pool.take(256);
                buffer.extend_from_slice(&[7; 256]);
                buffer
            })
            .collect();
        drop(live);
        assert_eq!(pool.ring.lock().unwrap().buffers.len(), MAX_POOLED);
    }

    #[test]
    fn a_clone_holds_its_own_copy() {
        let pool = BufferPool::default();
        let mut buffer = pool.take(8);
        buffer.extend_from_slice(&[1, 2, 3]);
        let copy = buffer.clone();
        assert_eq!(copy.as_slice(), &[1, 2, 3]);
        assert!(copy.pool.is_none());
        drop(buffer);
        assert_eq!(copy.as_slice(), &[1, 2, 3]);
    }
}
