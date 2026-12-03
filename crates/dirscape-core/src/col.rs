//! Column storage for the struct-of-arrays index.
//!
//! A `Col<T>` is a growable array of plain-old-data values. It lives either on the heap or in a
//! private copy-on-write file mapping created by `store::IndexStore::load`. Mapped columns cost
//! no heap memory: untouched pages stay file-backed (the OS can drop and re-read them), and a
//! write copies only the touched page. Each saved column carries spare capacity, so a few
//! appends after a load still land in the mapping; growing past it moves the column to the heap,
//! like `Vec` reallocation.

use bytemuck::Pod;
use memmap2::MmapMut;
use std::marker::PhantomData;
use std::mem::size_of;

pub(crate) enum Col<T: Pod> {
    Heap(Vec<T>),
    /// `map.len()` is a multiple of `size_of::<T>()` and the mapping is aligned for `T`
    /// (checked by `from_map`). `len` elements are in use; the rest is spare capacity.
    Map { map: MmapMut, len: usize, _t: PhantomData<T> },
}

impl<T: Pod> Default for Col<T> {
    fn default() -> Self {
        Col::Heap(Vec::new())
    }
}

impl<T: Pod> Clone for Col<T> {
    fn clone(&self) -> Self {
        Col::Heap(self.as_slice().to_vec())
    }
}

impl<T: Pod> From<Vec<T>> for Col<T> {
    fn from(v: Vec<T>) -> Self {
        Col::Heap(v)
    }
}

impl<T: Pod> Col<T> {
    /// Wrap a mapping. Fails (returns the reason) when the mapping is misaligned for `T`, its
    /// length is not a whole number of elements, or `len` exceeds its capacity.
    pub fn from_map(map: MmapMut, len: usize) -> Result<Self, String> {
        let cap = bytemuck::try_cast_slice::<u8, T>(&map[..])
            .map_err(|e| format!("column mapping not usable: {e:?}"))?
            .len();
        if len > cap {
            return Err(format!("column length {len} exceeds mapped capacity {cap}"));
        }
        Ok(Col::Map { map, len, _t: PhantomData })
    }

    #[inline]
    pub fn len(&self) -> usize {
        match self {
            Col::Heap(v) => v.len(),
            Col::Map { len, .. } => *len,
        }
    }

    #[inline]
    pub fn as_slice(&self) -> &[T] {
        match self {
            Col::Heap(v) => v,
            // Invariants from `from_map` make this cast infallible.
            Col::Map { map, len, .. } => &bytemuck::cast_slice::<u8, T>(&map[..])[..*len],
        }
    }

    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [T] {
        match self {
            Col::Heap(v) => v,
            Col::Map { map, len, .. } => {
                &mut bytemuck::cast_slice_mut::<u8, T>(&mut map[..])[..*len]
            }
        }
    }

    #[inline]
    pub fn get(&self, i: usize) -> T {
        self.as_slice()[i]
    }

    #[inline]
    pub fn set(&mut self, i: usize, v: T) {
        self.as_mut_slice()[i] = v;
    }

    pub fn push(&mut self, v: T) {
        match self {
            Col::Heap(vec) => vec.push(v),
            Col::Map { map, len, .. } => {
                let all = bytemuck::cast_slice_mut::<u8, T>(&mut map[..]);
                if *len < all.len() {
                    all[*len] = v;
                    *len += 1;
                } else {
                    let mut vec = Vec::with_capacity(*len + *len / 2 + 16);
                    vec.extend_from_slice(&all[..*len]);
                    vec.push(v);
                    *self = Col::Heap(vec);
                }
            }
        }
    }

    pub fn extend_from_slice(&mut self, vals: &[T]) {
        match self {
            Col::Heap(vec) => vec.extend_from_slice(vals),
            Col::Map { map, len, .. } => {
                let all = bytemuck::cast_slice_mut::<u8, T>(&mut map[..]);
                if *len + vals.len() <= all.len() {
                    all[*len..*len + vals.len()].copy_from_slice(vals);
                    *len += vals.len();
                } else {
                    let want = *len + vals.len();
                    let mut vec = Vec::with_capacity(want + want / 2 + 16);
                    vec.extend_from_slice(&all[..*len]);
                    vec.extend_from_slice(vals);
                    *self = Col::Heap(vec);
                }
            }
        }
    }

    /// Bytes of heap memory reserved by this column.
    pub fn heap_bytes(&self) -> usize {
        match self {
            Col::Heap(v) => v.capacity() * size_of::<T>(),
            Col::Map { .. } => 0,
        }
    }

    /// Bytes of the file mapping in use (resident only when touched).
    pub fn mapped_bytes(&self) -> usize {
        match self {
            Col::Heap(_) => 0,
            Col::Map { len, .. } => len * size_of::<T>(),
        }
    }

    /// Bytes in use (len * element size), wherever they live.
    pub fn used_bytes(&self) -> usize {
        self.len() * size_of::<T>()
    }

    /// Every byte backing the column: the whole mapping (spare capacity included) or the used
    /// part of a heap column.
    pub fn raw_capacity_bytes(&self) -> &[u8] {
        match self {
            Col::Heap(v) => bytemuck::cast_slice(v),
            Col::Map { map, .. } => &map[..],
        }
    }

    #[cfg(test)]
    pub fn is_mapped(&self) -> bool {
        matches!(self, Col::Map { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heap_push_and_slice() {
        let mut c: Col<u32> = Col::default();
        for i in 0..10 {
            c.push(i);
        }
        c.set(3, 99);
        assert_eq!(c.len(), 10);
        assert_eq!(c.get(3), 99);
        assert_eq!(c.as_slice()[9], 9);
        c.extend_from_slice(&[1, 2]);
        assert_eq!(c.len(), 12);
    }

    #[test]
    fn mapped_push_spills_to_heap() {
        let mut m = MmapMut::map_anon(16).unwrap();
        m[..4].copy_from_slice(&7u32.to_le_bytes());
        let mut c: Col<u32> = Col::from_map(m, 1).unwrap();
        assert!(c.is_mapped());
        assert_eq!(c.as_slice(), &[7]);
        c.push(8);
        c.push(9);
        c.push(10);
        assert!(c.is_mapped(), "fits in spare capacity");
        c.push(11);
        assert!(!c.is_mapped(), "spilled to the heap");
        assert_eq!(c.as_slice(), &[7, 8, 9, 10, 11]);
        assert!(Col::<u64>::from_map(MmapMut::map_anon(12).unwrap(), 0).is_err());
    }
}
