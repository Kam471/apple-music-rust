//! An ID belongs to one position added to this queue. Song IDs still identify
//! music. Two positions can refer to the same song, including the one playing.

use am_core::Track;
use rand::Rng;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Entries {
    #[serde(default)]
    current: Vec<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    original: Vec<u64>,
    next: u64,
}

impl Entries {
    pub(crate) fn empty(&self) -> bool {
        self.current.is_empty() && self.original.is_empty()
    }

    /// A list of consecutive keys ending at next can be recovered from
    /// the queue length. Only rearranged or shortened lists need an array.
    pub(crate) fn write<S: serde::Serializer>(&self, output: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = output.serialize_map(None)?;
        map.serialize_entry("next", &self.next)?;
        for (name, keys) in [("current", &self.current), ("original", &self.original)] {
            let first = self.next.saturating_sub(keys.len() as u64);
            if !keys.iter().copied().eq(first..self.next) {
                map.serialize_entry(name, keys)?;
            }
        }
        map.end()
    }

    pub(crate) fn read<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Saved {
            Entries(Entries),
            Unknown(serde::de::IgnoredAny),
        }
        Ok(match Saved::deserialize(input)? {
            Saved::Entries(entries) => entries,
            Saved::Unknown(_) => Self::default(),
        })
    }

    fn allocate(&mut self, count: usize) -> std::ops::Range<u64> {
        let from = self.next;
        self.next += count as u64;
        from..self.next
    }

    pub(super) fn replace(&mut self, count: usize) {
        self.original.clear();
        self.current = self.allocate(count).collect();
    }

    pub(super) fn aligned(&self, queue: &[Track], original: Option<&[Track]>) -> bool {
        self.current.len() == queue.len()
            && self.original.len() == original.map_or(0, <[Track]>::len)
    }

    /// Validate on restore only. Neither a damaged mapping nor an older
    /// snapshot should prevent the rest of the session from loading.
    pub(crate) fn restored(&self, queue: &[Track], original: Option<&[Track]>) -> Self {
        if original.is_none() && self.empty() {
            // The ordinary snapshot needs only a range. Avoid building an
            // index or scanning song metadata on this startup path.
            let count = queue.len() as u64;
            let next = if (count..=u64::MAX / 2).contains(&self.next) {
                self.next
            } else {
                count
            };
            return Self {
                current: (next - count..next).collect(),
                original: Vec::new(),
                next,
            };
        }
        let mut saved = self.clone();
        let expand = |keys: &mut Vec<u64>, count: usize| {
            if keys.is_empty() && self.next >= count as u64 {
                *keys = (self.next - count as u64..self.next).collect();
            }
        };
        expand(&mut saved.current, queue.len());
        expand(&mut saved.original, original.map_or(0, <[Track]>::len));
        if saved.aligned(queue, original) && saved.valid(queue, original) {
            return saved;
        }
        let mut entries = Self::default();
        let Some(original) = original else {
            entries.replace(queue.len());
            return entries;
        };
        // Older saves have no occurrence IDs. Match copies of each song in
        // order, consuming a different slot for every match.
        entries.original = entries.allocate(original.len()).collect();
        let mut positions: HashMap<&str, Vec<u64>> = HashMap::new();
        for (track, &key) in original.iter().zip(&entries.original).rev() {
            positions.entry(track.id.as_str()).or_default().push(key);
        }
        for song in queue {
            let key = positions.get_mut(song.id.as_str()).and_then(Vec::pop);
            let key = key.unwrap_or_else(|| {
                let key = entries.next;
                entries.next += 1;
                key
            });
            entries.current.push(key);
        }
        entries
    }

    fn valid(&self, queue: &[Track], original: Option<&[Track]>) -> bool {
        if self.next > u64::MAX / 2 {
            return false;
        }
        let Some(original) = original else {
            let mut seen = HashSet::with_capacity(self.current.len());
            return self
                .current
                .iter()
                .all(|&id| id < self.next && seen.insert(id));
        };
        let mut by_key = HashMap::with_capacity(original.len());
        for (&key, song) in self.original.iter().zip(original) {
            if key >= self.next || by_key.insert(key, &song.id).is_some() {
                return false;
            }
        }
        self.current
            .iter()
            .zip(queue)
            .all(|(key, song)| by_key.remove(key) == Some(&song.id))
    }

    pub(super) fn remember(&mut self) {
        self.original.clone_from(&self.current);
    }

    pub(super) fn original_index(&self, at: usize) -> Option<usize> {
        let key = self.current.get(at)?;
        self.original.iter().position(|id| id == key)
    }

    pub(super) fn restore_order(&mut self, at: usize) -> Option<usize> {
        let index = self.original_index(at);
        let original = std::mem::take(&mut self.original);
        if index.is_some() {
            self.current = original;
        }
        index
    }

    /// Each draw moves the song and its identity together.
    pub(super) fn shuffle(&mut self, queue: &mut [Track], start: usize, first: usize) {
        queue.swap(first, start);
        self.current.swap(first, start);
        let mut rng = rand::thread_rng();
        for i in (first + 2..queue.len()).rev() {
            let j = rng.gen_range(first + 1..=i);
            queue.swap(i, j);
            self.current.swap(i, j);
        }
    }

    pub(super) fn spread_artists(&mut self, queue: &mut [Track], first: usize) {
        super::spacing::spread(&mut queue[first..], &mut self.current[first..]);
    }

    pub(super) fn move_to(&mut self, from: usize, to: usize) {
        let key = self.current.remove(from);
        self.current.insert(to, key);
    }

    pub(super) fn insert(&mut self, at: usize, original_at: Option<usize>, count: usize) {
        let keys = self.allocate(count);
        if let Some(index) = original_at {
            self.original.splice(index..index, keys.clone());
        }
        self.current.splice(at..at, keys);
    }

    pub(super) fn remove(&mut self, index: usize, original: Option<&mut Vec<Track>>) {
        if let Some(original) = original {
            if let Some(at) = self.original_index(index) {
                self.original.remove(at);
                original.remove(at);
            }
        }
        self.current.remove(index);
    }

    pub(super) fn prune(&mut self, count: usize, original: Option<&mut Vec<Track>>) {
        let gone = self.current.drain(..count);
        if let Some(original) = original {
            let gone: HashSet<_> = gone.collect();
            retain(original, &mut self.original, |_, id, _| !gone.contains(&id));
        }
    }

    pub(super) fn filter(
        &mut self,
        queue: &mut Vec<Track>,
        original: Option<&mut Vec<Track>>,
        first: usize,
        gone: impl Fn(&Track) -> bool,
    ) {
        retain(queue, &mut self.current, |i, _, song| {
            i < first || !gone(song)
        });
        if let Some(original) = original {
            let past: HashSet<_> = self.current.iter().take(first).copied().collect();
            retain(original, &mut self.original, |_, id, song| {
                past.contains(&id) || !gone(song)
            });
        }
    }
}

fn retain(
    tracks: &mut Vec<Track>,
    keys: &mut Vec<u64>,
    mut keep: impl FnMut(usize, u64, &Track) -> bool,
) {
    let (mut row, mut kept) = (0, 0);
    tracks.retain(|track| {
        let key = keys[row];
        let yes = keep(row, key, track);
        row += 1;
        if yes {
            keys[kept] = key;
            kept += 1;
        }
        yes
    });
    keys.truncate(kept);
}
