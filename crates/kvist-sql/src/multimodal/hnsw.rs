//! HNSW approximate nearest-neighbor index, stored as one entry per vector plus a header.
//!
//! Two invariants keep the graph searchable after any mix of inserts and deletes:
//!
//! * **Links are mutual.** If `a` lists `b` on a layer, `b` lists `a` there. A deleted vector's
//!   own links therefore name everything that points at it, so nothing is left dangling.
//! * **Every layer stays connected.** A link is only dropped when its two ends share a neighbor,
//!   and the neighbors of a deleted vector are linked to each other.
//!
//! A vector also never keeps more than `MAX_LINKS` links, however many others are nearest to it.
//!
//! Indexes written before these rules may break both. Searches skip links to missing vectors, and
//! fall back to comparing every vector when a graph yields too few.

use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeSet, BinaryHeap, HashMap, HashSet};
use std::rc::Rc;

use kvist_store::WriteBatch;

use super::{BatchOverlayView, VectorMetric, vector_distance};
use crate::catalog::{KvView, PREFIX_VEC};
use crate::error::{SqlError, SqlResult};
use crate::types::MAX_VECTOR_DIM;

/// Links a new vector gets on each layer.
const M: usize = 16;
/// Links a vector keeps on each layer. A new one always has room to take over a link from each
/// neighbor that it fills up.
const MAX_LINKS: usize = 2 * M;
/// Candidates considered when linking a new vector.
const EF_CONSTRUCTION: usize = 64;
const MAX_LEVEL: usize = 4;

/// Row keys with their distances, nearest first.
pub type Nearest = Vec<(Vec<u8>, f64)>;

type NodeId = usize;

struct Node {
    vector: Vec<f32>,
    /// Links on each layer this vector is part of.
    layers: Vec<Vec<NodeId>>,
}

/// A vector the graph knows about, loaded from the store when first needed.
struct Slot {
    key: Rc<[u8]>,
    node: SlotState,
}

enum SlotState {
    NotLoaded,
    /// Linked to, but not in the index.
    Missing,
    Loaded(Node),
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Meta {
    entry_point: Option<Vec<u8>>,
    max_layer: usize,
    node_count: usize,
    metric: VectorMetric,
}

fn read<'a>(src: &mut &'a [u8], n: usize) -> SqlResult<&'a [u8]> {
    let (head, tail) = src
        .split_at_checked(n)
        .ok_or_else(|| SqlError::internal("truncated HNSW index entry"))?;
    *src = tail;
    Ok(head)
}

fn read_u16(src: &mut &[u8]) -> SqlResult<usize> {
    let b = read(src, 2)?;
    Ok(usize::from(u16::from_le_bytes([b[0], b[1]])))
}

impl Meta {
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(32);
        out.extend_from_slice(&(self.max_layer as u32).to_le_bytes());
        out.extend_from_slice(&(self.node_count as u64).to_le_bytes());
        let entry_point = self.entry_point.as_deref().unwrap_or_default();
        out.extend_from_slice(&(entry_point.len() as u16).to_le_bytes());
        out.extend_from_slice(entry_point);
        out.push(self.metric.tag());
        out
    }

    fn decode(mut src: &[u8]) -> SqlResult<Self> {
        let src = &mut src;
        let max_layer = u32::from_le_bytes(read(src, 4)?.try_into().unwrap()) as usize;
        let node_count = u64::from_le_bytes(read(src, 8)?.try_into().unwrap()) as usize;
        let len = read_u16(src)?;
        let entry_point = read(src, len)?;
        Ok(Self {
            entry_point: (!entry_point.is_empty()).then(|| entry_point.to_vec()),
            max_layer,
            node_count,
            // Older headers end here. Their graphs were built for L2.
            metric: match src.first() {
                None => VectorMetric::L2,
                Some(tag) => VectorMetric::from_tag(*tag)
                    .ok_or_else(|| SqlError::internal("unknown HNSW distance"))?,
            },
        })
    }
}

/// The parts of a stored vector entry. `links` is called for each link with its layer.
fn decode_entry(
    mut src: &[u8],
    mut links: impl FnMut(usize, &[u8]),
) -> SqlResult<(Vec<f32>, usize)> {
    let src = &mut src;
    let dim = read_u16(src)?;
    let vector = read(src, dim * 4)?
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    let layers = usize::from(read(src, 1)?[0]);
    for layer in 0..layers {
        for _ in 0..read_u16(src)? {
            let len = read_u16(src)?;
            links(layer, read(src, len)?);
        }
    }
    Ok((vector, layers))
}

pub fn hnsw_index_prefix(table_id: u32, index_id: u32) -> Vec<u8> {
    let mut k = Vec::with_capacity(10);
    k.push(PREFIX_VEC);
    k.extend_from_slice(&table_id.to_be_bytes());
    k.extend_from_slice(&index_id.to_be_bytes());
    k
}

fn meta_key(table_id: u32, index_id: u32) -> Vec<u8> {
    let mut k = hnsw_index_prefix(table_id, index_id);
    k.push(b'M');
    k
}

fn nodes_prefix(table_id: u32, index_id: u32) -> Vec<u8> {
    let mut k = hnsw_index_prefix(table_id, index_id);
    k.push(b'N');
    k
}

/// A distance and the vector it belongs to. Equal distances are ordered by row key, so results do
/// not depend on how the graph was walked.
#[derive(Clone)]
struct Candidate {
    distance: f64,
    key: Rc<[u8]>,
    id: NodeId,
}

impl Ord for Candidate {
    fn cmp(&self, other: &Self) -> Ordering {
        self.distance
            .total_cmp(&other.distance)
            .then_with(|| self.key.cmp(&other.key))
    }
}

impl PartialOrd for Candidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Candidate {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Candidate {}

/// The highest layer a vector is part of, derived from its key so that rebuilding an index gives
/// the same graph.
fn level_of(row_key: &[u8]) -> usize {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in row_key {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    let u = ((h >> 11) as f64) / ((1u64 << 53) as f64);
    let ml = 1.0 / (M as f64).ln();
    ((-u.clamp(1e-9, 1.0 - 1e-9).ln() * ml).floor() as usize).min(MAX_LEVEL)
}

/// The part of an index's graph that was looked at so far, with changes not yet written.
struct Graph<'a, V: KvView + ?Sized> {
    view: &'a V,
    prefix: Vec<u8>,
    metric: VectorMetric,
    meta: Meta,
    slots: Vec<Slot>,
    ids: HashMap<Rc<[u8]>, NodeId>,
    changed: BTreeSet<NodeId>,
}

impl<'a, V: KvView + ?Sized> Graph<'a, V> {
    fn open(view: &'a V, table_id: u32, index_id: u32) -> SqlResult<Option<Self>> {
        let Some(meta) = view.kv_get(&meta_key(table_id, index_id))? else {
            return Ok(None);
        };
        let meta = Meta::decode(&meta)?;
        Ok(Some(Self::with_meta(view, table_id, index_id, meta)))
    }

    fn with_meta(view: &'a V, table_id: u32, index_id: u32, meta: Meta) -> Self {
        Self {
            view,
            prefix: nodes_prefix(table_id, index_id),
            metric: meta.metric,
            meta,
            slots: Vec::new(),
            ids: HashMap::new(),
            changed: BTreeSet::new(),
        }
    }

    fn id_of(&mut self, key: &[u8]) -> NodeId {
        if let Some(&id) = self.ids.get(key) {
            return id;
        }
        let key: Rc<[u8]> = key.into();
        let id = self.slots.len();
        self.ids.insert(key.clone(), id);
        self.slots.push(Slot {
            key,
            node: SlotState::NotLoaded,
        });
        id
    }

    fn node_key(&self, key: &[u8]) -> Vec<u8> {
        [&self.prefix, key].concat()
    }

    fn decode_node(&mut self, raw: &[u8]) -> SqlResult<Node> {
        let mut links: Vec<Vec<NodeId>> = Vec::new();
        let (vector, layers) = decode_entry(raw, |layer, key| {
            links.resize_with(links.len().max(layer + 1), Vec::new);
            let id = self.id_of(key);
            links[layer].push(id);
        })?;
        links.resize_with(layers, Vec::new);
        Ok(Node {
            vector,
            layers: links,
        })
    }

    /// Reads a vector if needed. `false` means that it is not in the index.
    fn load(&mut self, id: NodeId) -> SqlResult<bool> {
        if matches!(self.slots[id].node, SlotState::NotLoaded) {
            let raw = self.view.kv_get(&self.node_key(&self.slots[id].key))?;
            self.slots[id].node = match raw {
                None => SlotState::Missing,
                Some(raw) => SlotState::Loaded(self.decode_node(&raw)?),
            };
        }
        Ok(matches!(self.slots[id].node, SlotState::Loaded(_)))
    }

    /// A vector that [`Self::load`] found.
    fn node(&self, id: NodeId) -> &Node {
        match &self.slots[id].node {
            SlotState::Loaded(node) => node,
            _ => unreachable!("HNSW node used before it was loaded"),
        }
    }

    fn change(&mut self, id: NodeId) -> &mut Node {
        self.changed.insert(id);
        match &mut self.slots[id].node {
            SlotState::Loaded(node) => node,
            _ => unreachable!("HNSW node changed before it was loaded"),
        }
    }

    fn links(&self, id: NodeId, layer: usize) -> &[NodeId] {
        self.node(id).layers.get(layer).map_or(&[], Vec::as_slice)
    }

    /// The links of `id` that lead to vectors in the index on this layer, loaded.
    fn live_links(&mut self, id: NodeId, layer: usize) -> SqlResult<Vec<NodeId>> {
        let mut live = self.links(id, layer).to_vec();
        let mut error = None;
        live.retain(|&other| match self.load(other) {
            Ok(found) => found && layer < self.node(other).layers.len(),
            Err(e) => {
                error = Some(e);
                false
            }
        });
        error.map_or(Ok(live), Err)
    }

    fn linked(&self, a: NodeId, b: NodeId, layer: usize) -> bool {
        self.links(a, layer).contains(&b)
    }

    fn link(&mut self, a: NodeId, b: NodeId, layer: usize) {
        for (from, to) in [(a, b), (b, a)] {
            if !self.linked(from, to, layer) {
                self.change(from).layers[layer].push(to);
            }
        }
    }

    fn unlink(&mut self, a: NodeId, b: NodeId, layer: usize) {
        for (from, to) in [(a, b), (b, a)] {
            if self.linked(from, to, layer) {
                self.change(from).layers[layer].retain(|&other| other != to);
            }
        }
    }

    fn distance(&self, a: NodeId, b: NodeId) -> SqlResult<f64> {
        vector_distance(&self.node(a).vector, &self.node(b).vector, self.metric)
    }

    fn candidate(&self, query: &[f32], id: NodeId) -> SqlResult<Candidate> {
        Ok(Candidate {
            distance: vector_distance(query, &self.node(id).vector, self.metric)?,
            key: self.slots[id].key.clone(),
            id,
        })
    }

    /// Every vector of the index, whether or not the graph reaches it.
    fn load_all(&mut self) -> SqlResult<Vec<NodeId>> {
        let mut all = Vec::new();
        for (key, raw) in self.view.kv_scan_prefix(&self.prefix)? {
            let id = self.id_of(&key[self.prefix.len()..]);
            if matches!(self.slots[id].node, SlotState::NotLoaded) {
                self.slots[id].node = SlotState::Loaded(self.decode_node(&raw)?);
            }
            if self.load(id)? {
                all.push(id);
            }
        }
        Ok(all)
    }

    /// The entry point. If the header names none that exists, the graph is damaged, and the header
    /// is corrected from the vectors themselves.
    fn entry_point(&mut self) -> SqlResult<Option<NodeId>> {
        if let Some(key) = self.meta.entry_point.clone() {
            let id = self.id_of(&key);
            if self.load(id)? {
                return Ok(Some(id));
            }
        } else if self.meta.node_count == 0 {
            return Ok(None);
        }
        self.elect_entry_point()
    }

    /// Picks the vector on the highest layer as entry point and counts the vectors.
    fn elect_entry_point(&mut self) -> SqlResult<Option<NodeId>> {
        let all = self.load_all()?;
        self.meta.node_count = all.len();
        let best = all.into_iter().max_by_key(|&id| {
            (
                self.node(id).layers.len(),
                Reverse(self.slots[id].key.clone()),
            )
        });
        self.set_entry_point(best);
        Ok(best)
    }

    fn set_entry_point(&mut self, id: Option<NodeId>) {
        self.meta.entry_point = id.map(|id| self.slots[id].key.to_vec());
        self.meta.max_layer = id.map_or(0, |id| self.node(id).layers.len().saturating_sub(1));
    }

    /// Walks to the vector nearest to `query` on one layer, as far as links lead closer.
    fn descend(&mut self, query: &[f32], from: NodeId, layer: usize) -> SqlResult<NodeId> {
        let mut best = self.candidate(query, from)?;
        loop {
            let mut next = best.clone();
            for id in self.live_links(best.id, layer)? {
                next = next.min(self.candidate(query, id)?);
            }
            if next.id == best.id {
                return Ok(best.id);
            }
            best = next;
        }
    }

    /// Finds about the `ef` nearest vectors on one layer, nearest first.
    fn search_layer(
        &mut self,
        query: &[f32],
        from: &[NodeId],
        ef: usize,
        layer: usize,
    ) -> SqlResult<Vec<Candidate>> {
        let mut seen: HashSet<NodeId> = HashSet::new();
        let mut open: BinaryHeap<Reverse<Candidate>> = BinaryHeap::new();
        let mut found: BinaryHeap<Candidate> = BinaryHeap::new();
        for &id in from {
            if seen.insert(id) {
                let candidate = self.candidate(query, id)?;
                open.push(Reverse(candidate.clone()));
                found.push(candidate);
            }
        }
        while let Some(Reverse(current)) = open.pop() {
            if found.len() >= ef && found.peek().is_some_and(|worst| current > *worst) {
                break;
            }
            for id in self.links(current.id, layer).to_vec() {
                if !seen.insert(id) || !self.load(id)? {
                    continue;
                }
                let candidate = self.candidate(query, id)?;
                if found.len() < ef || found.peek().is_some_and(|worst| candidate < *worst) {
                    open.push(Reverse(candidate.clone()));
                    found.push(candidate);
                    if found.len() > ef {
                        found.pop();
                    }
                }
            }
        }
        Ok(found.into_sorted_vec())
    }

    /// Picks up to `M` links from `candidates`, nearest first. Vectors that are closer to an
    /// already picked one than to the new vector come last, so that links lead in all directions.
    fn choose_links(&self, candidates: &[Candidate]) -> SqlResult<Vec<NodeId>> {
        let mut picked: Vec<NodeId> = Vec::with_capacity(M);
        let mut passed_over = Vec::new();
        for candidate in candidates {
            if picked.len() == M {
                break;
            }
            let mut diverse = true;
            for &other in &picked {
                if self.distance(candidate.id, other)? < candidate.distance {
                    diverse = false;
                    break;
                }
            }
            if diverse {
                picked.push(candidate.id);
            } else {
                passed_over.push(candidate.id);
            }
        }
        let missing = M - picked.len();
        picked.extend(passed_over.into_iter().take(missing));
        Ok(picked)
    }

    /// Drops links of `id` above the limit without splitting the layer.
    fn shrink(&mut self, id: NodeId, layer: usize) -> SqlResult<()> {
        // Every round may hand a link to a neighbor that is full too. Finding one with room takes
        // a few rounds at most, unless the graph has hardly any room left.
        const MAX_ROUNDS: usize = 64;

        let mut open = vec![id];
        for _ in 0..MAX_ROUNDS {
            let Some(&id) = open.last() else { break };
            match self.shrink_one(id, layer)? {
                Some(full) => open.push(full),
                None => {
                    open.pop();
                }
            }
        }
        Ok(())
    }

    /// Drops links of `id` above the limit: the longest ones that others make redundant first,
    /// then by moving links to neighbors. Returns a neighbor that has too many links now.
    fn shrink_one(&mut self, id: NodeId, layer: usize) -> SqlResult<Option<NodeId>> {
        if self.links(id, layer).len() <= MAX_LINKS {
            return Ok(None);
        }
        let live = self.live_links(id, layer)?;
        let mut links = Vec::new();
        for &other in &live {
            links.push((self.distance(id, other)?, other));
        }
        if live.len() < self.links(id, layer).len() {
            self.change(id).layers[layer] = live;
        }
        links.sort_by(|a, b| {
            let keys = || self.slots[b.1].key.cmp(&self.slots[a.1].key);
            b.0.total_cmp(&a.0).then_with(keys)
        });
        // First links with a detour that is shorter at every step, then any with a detour.
        for shorter_only in [true, false] {
            let mut i = 0;
            while i < links.len() && links.len() > MAX_LINKS {
                let (distance, other) = links[i];
                let mut redundant = false;
                for &(via_distance, via) in &links {
                    if via != other
                        && (!shorter_only || via_distance <= distance)
                        && self.linked(other, via, layer)
                        && (!shorter_only || self.distance(other, via)? < distance)
                    {
                        redundant = true;
                        break;
                    }
                }
                if redundant {
                    self.unlink(id, other, layer);
                    links.remove(i);
                } else {
                    i += 1;
                }
            }
        }
        // No two neighbors are linked now. Reach the farthest one through another instead.
        while links.len() > MAX_LINKS {
            let has_room = |id: NodeId| self.links(id, layer).len() < MAX_LINKS;
            let with_room: Vec<NodeId> = (links.iter().map(|l| l.1))
                .filter(|&id| has_room(id))
                .collect();
            let moved = (0..links.len())
                .find(|&i| with_room.iter().any(|&id| id != links[i].1))
                .unwrap_or(0);
            let (_, other) = links.remove(moved);
            let mut via: Option<(f64, NodeId)> = None;
            for &(_, id) in &links {
                let distance = self.distance(other, id)?;
                if (with_room.is_empty() || with_room.contains(&id))
                    && via.is_none_or(|best| distance < best.0)
                {
                    via = Some((distance, id));
                }
            }
            let Some((_, via)) = via else { break };
            self.link(other, via, layer);
            self.unlink(id, other, layer);
            if self.links(via, layer).len() > MAX_LINKS {
                return Ok(Some(via));
            }
        }
        Ok(None)
    }

    fn insert(&mut self, row_key: &[u8], vector: &[f32]) -> SqlResult<()> {
        let id = self.id_of(row_key);
        if self.load(id)? {
            self.remove(id)?;
        }
        let entry_point = self.entry_point()?;
        let level = level_of(row_key);
        self.slots[id].node = SlotState::Loaded(Node {
            vector: vector.to_vec(),
            layers: vec![Vec::new(); level + 1],
        });
        self.changed.insert(id);
        self.meta.node_count += 1;
        let Some(mut nearest) = entry_point else {
            self.set_entry_point(Some(id));
            return Ok(());
        };
        let top = self.meta.max_layer;
        for layer in (level + 1..=top).rev() {
            nearest = self.descend(vector, nearest, layer)?;
        }
        let mut from = vec![nearest];
        for layer in (0..=level.min(top)).rev() {
            let candidates = self.search_layer(vector, &from, EF_CONSTRUCTION, layer)?;
            let links = self.choose_links(&candidates)?;
            for &other in &links {
                self.link(id, other, layer);
            }
            for &other in &links {
                self.shrink(other, layer)?;
            }
            from = candidates.into_iter().map(|c| c.id).collect();
        }
        if level > top {
            self.set_entry_point(Some(id));
        }
        Ok(())
    }

    /// Takes a loaded vector out of the graph.
    fn remove(&mut self, id: NodeId) -> SqlResult<()> {
        let was_entry_point = self.meta.entry_point.as_deref() == Some(&*self.slots[id].key);
        let mut heir = None;
        for layer in (0..self.node(id).layers.len()).rev() {
            let peers = self.live_links(id, layer)?;
            for &peer in &peers {
                self.unlink(id, peer, layer);
            }
            self.reconnect(&peers, layer)?;
            // Layers are connected, so the first one with a link has the highest vectors left.
            heir = heir.or_else(|| peers.first().copied());
        }
        self.slots[id].node = SlotState::Missing;
        self.changed.insert(id);
        self.meta.node_count = self.meta.node_count.saturating_sub(1);
        match heir {
            Some(heir) if self.meta.node_count > 0 => {
                if was_entry_point {
                    self.set_entry_point(Some(heir));
                }
            }
            // The last vector, unless an old index has counted wrong.
            _ => {
                self.elect_entry_point()?;
            }
        }
        Ok(())
    }

    /// Links the former neighbors of a removed vector so that they still reach each other.
    fn reconnect(&mut self, peers: &[NodeId], layer: usize) -> SqlResult<()> {
        fn root(group: &mut [usize], mut i: usize) -> usize {
            while group[i] != i {
                group[i] = group[group[i]];
                i = group[i];
            }
            i
        }
        let mut group: Vec<usize> = (0..peers.len()).collect();
        let mut pairs = Vec::new();
        for (i, &a) in peers.iter().enumerate() {
            for (j, &b) in peers.iter().enumerate().skip(i + 1) {
                if self.linked(a, b, layer) {
                    let (a, b) = (root(&mut group, i), root(&mut group, j));
                    group[a] = b;
                } else {
                    pairs.push((self.distance(a, b)?, i, j));
                }
            }
        }
        // `peers` is ordered the same way in every run, so sorting by distance is deterministic.
        pairs.sort_by(|a, b| a.0.total_cmp(&b.0));
        pairs.retain(|&(_, i, j)| {
            let (a, b) = (root(&mut group, i), root(&mut group, j));
            if a == b {
                return true;
            }
            group[a] = b;
            self.link(peers[i], peers[j], layer);
            false
        });
        // Replace the lost link of peers that have room, or deletes would thin out the graph.
        let mut gained = vec![false; peers.len()];
        for (_, i, j) in pairs {
            let room = |id| self.links(id, layer).len() < MAX_LINKS;
            if (!gained[i] || !gained[j]) && room(peers[i]) && room(peers[j]) {
                self.link(peers[i], peers[j], layer);
                gained[i] = true;
                gained[j] = true;
            }
        }
        for &peer in peers {
            self.shrink(peer, layer)?;
        }
        Ok(())
    }

    /// The changed entries, ready to be written.
    fn into_changes(self) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
        self.changed
            .iter()
            .map(|&id| {
                let value = match &self.slots[id].node {
                    SlotState::Loaded(node) => Some(self.encode_node(node)),
                    _ => None,
                };
                (self.node_key(&self.slots[id].key), value)
            })
            .collect()
    }

    fn encode_node(&self, node: &Node) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + node.vector.len() * 4 + 64);
        out.extend_from_slice(&(node.vector.len() as u16).to_le_bytes());
        for v in &node.vector {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.push(node.layers.len() as u8);
        for links in &node.layers {
            out.extend_from_slice(&(links.len() as u16).to_le_bytes());
            for &id in links {
                let key = &self.slots[id].key;
                out.extend_from_slice(&(key.len() as u16).to_le_bytes());
                out.extend_from_slice(key);
            }
        }
        out
    }
}

/// Adds a vector to an index built for `metric`, or replaces the one the row had.
pub fn hnsw_insert<V: KvView + ?Sized>(
    view: &V,
    batch: &mut WriteBatch,
    (table_id, index_id): (u32, u32),
    metric: VectorMetric,
    row_key: &[u8],
    vector: &[f32],
) -> SqlResult<()> {
    // Nodes hold the number of dimensions in 16 bits.
    if vector.len() > MAX_VECTOR_DIM {
        return Err(SqlError::Pg {
            code: "54000",
            message: format!("vector cannot have more than {MAX_VECTOR_DIM} dimensions"),
        });
    }
    batch.enable_lookup_index();
    let (changes, meta) = {
        let view = BatchOverlayView { base: view, batch };
        let mut graph = Graph::open(&view, table_id, index_id)?.unwrap_or_else(|| {
            let meta = Meta {
                metric,
                ..Meta::default()
            };
            Graph::with_meta(&view, table_id, index_id, meta)
        });
        graph.insert(row_key, vector)?;
        let meta = graph.meta.encode();
        (graph.into_changes(), meta)
    };
    write_changes(batch, changes);
    batch.put(meta_key(table_id, index_id), meta);
    Ok(())
}

/// Removes the vector of a row, if it has one.
pub fn hnsw_delete<V: KvView + ?Sized>(
    view: &V,
    batch: &mut WriteBatch,
    table_id: u32,
    index_id: u32,
    row_key: &[u8],
) -> SqlResult<()> {
    batch.enable_lookup_index();
    let (changes, meta) = {
        let view = BatchOverlayView { base: view, batch };
        let Some(mut graph) = Graph::open(&view, table_id, index_id)? else {
            return Ok(());
        };
        let id = graph.id_of(row_key);
        if !graph.load(id)? {
            return Ok(());
        }
        graph.remove(id)?;
        let meta = (graph.meta.node_count > 0).then(|| graph.meta.encode());
        (graph.into_changes(), meta)
    };
    write_changes(batch, changes);
    match meta {
        Some(meta) => batch.put(meta_key(table_id, index_id), meta),
        None => batch.delete(meta_key(table_id, index_id)),
    };
    Ok(())
}

fn write_changes(batch: &mut WriteBatch, changes: Vec<(Vec<u8>, Option<Vec<u8>>)>) {
    for (key, value) in changes {
        match value {
            Some(value) => batch.put(key, value),
            None => batch.delete(key),
        };
    }
}

/// A nearest-neighbor search that can be asked for more and more results.
pub struct HnswSearch<'a, V: KvView + ?Sized> {
    /// `None` when the index is empty.
    graph: Option<Graph<'a, V>>,
    query: &'a [f32],
    metric: VectorMetric,
}

impl<'a, V: KvView + ?Sized> HnswSearch<'a, V> {
    pub fn new(
        view: &'a V,
        table_id: u32,
        index_id: u32,
        query: &'a [f32],
        metric: VectorMetric,
    ) -> SqlResult<Self> {
        Ok(Self {
            graph: Graph::open(view, table_id, index_id)?,
            query,
            metric,
        })
    }

    /// Number of vectors in the index.
    pub fn len(&self) -> usize {
        self.graph.as_ref().map_or(0, |g| g.meta.node_count)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// About the `ef` nearest vectors, nearest first. All of them, exactly, when there are no
    /// more than that or when the index was built for another distance.
    pub fn nearest(&mut self, ef: usize) -> SqlResult<Nearest> {
        let Some(graph) = &mut self.graph else {
            return Ok(Vec::new());
        };
        let count = graph.meta.node_count;
        if ef < count
            && graph.metric == self.metric
            && let Some(mut from) = graph.entry_point()?
        {
            for layer in (1..=graph.meta.max_layer).rev() {
                from = graph.descend(self.query, from, layer)?;
            }
            let found = graph.search_layer(self.query, &[from], ef, 0)?;
            // A graph that yields fewer is damaged and cannot be trusted.
            if found.len() >= ef.min(graph.meta.node_count) {
                return Ok(found
                    .into_iter()
                    .map(|c| (c.key.to_vec(), c.distance))
                    .collect());
            }
        }
        self.exact(ef)
    }

    /// The `limit` nearest vectors, by comparing all of them.
    fn exact(&self, limit: usize) -> SqlResult<Nearest> {
        let Some(graph) = &self.graph else {
            return Ok(Vec::new());
        };
        let mut all = Nearest::new();
        for (key, raw) in graph.view.kv_scan_prefix(&graph.prefix)? {
            let (vector, _) = decode_entry(&raw, |_, _| {})?;
            let distance = vector_distance(self.query, &vector, self.metric)?;
            all.push((key[graph.prefix.len()..].to_vec(), distance));
        }
        all.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        all.truncate(limit);
        Ok(all)
    }
}

/// The candidates a search for `k` results looks at.
pub fn hnsw_search_width(k: usize) -> usize {
    k.saturating_mul(8).max(64)
}

/// The `k` nearest vectors.
pub fn hnsw_search<V: KvView + ?Sized>(
    view: &V,
    table_id: u32,
    index_id: u32,
    query: &[f32],
    k: usize,
    metric: VectorMetric,
) -> SqlResult<Nearest> {
    let mut search = HnswSearch::new(view, table_id, index_id, query, metric)?;
    let mut nearest = search.nearest(hnsw_search_width(k))?;
    nearest.truncate(k);
    Ok(nearest)
}

#[cfg(test)]
mod tests;
