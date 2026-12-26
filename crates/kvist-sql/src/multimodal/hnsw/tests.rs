use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use kvist_store::wal::KvOp;
use kvist_store::{KvistStore, ReadSnapshot, SimIo, StoreConfig, SystemClock};

use super::*;
use crate::Session;
use crate::catalog::{encode_row_key, load_table};

const INDEX: (u32, u32) = (1, 2);
const METRICS: [VectorMetric; 3] = [
    VectorMetric::L2,
    VectorMetric::Cosine,
    VectorMetric::InnerProduct,
];

/// Repeatable random numbers.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn vector(&mut self, dim: usize) -> Vec<f32> {
        (0..dim)
            .map(|_| (self.next() % 20_001) as f32 / 10_000.0 - 1.0)
            .collect()
    }
}

/// A store in memory that counts lookups.
#[derive(Default)]
struct Memory {
    entries: BTreeMap<Vec<u8>, Vec<u8>>,
    reads: Cell<usize>,
}

impl Memory {
    fn apply(&mut self, batch: WriteBatch) {
        for op in batch.into_ops() {
            match op {
                KvOp::Put { key, value } => self.entries.insert(key, value),
                KvOp::Delete { key } => self.entries.remove(&key),
            };
        }
    }
}

impl KvView for Memory {
    fn kv_get(&self, key: &[u8]) -> SqlResult<Option<Vec<u8>>> {
        self.reads.set(self.reads.get() + 1);
        Ok(self.entries.get(key).cloned())
    }

    fn kv_scan_prefix(&self, prefix: &[u8]) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let from_prefix = self.entries.range(prefix.to_vec()..);
        let found: Vec<_> = from_prefix
            .take_while(|(k, _)| k.starts_with(prefix))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        self.reads.set(self.reads.get() + found.len());
        Ok(found)
    }

    fn kv_range(&self, _: Option<&[u8]>, _: Option<&[u8]>) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
        unimplemented!("not used by the index")
    }

    fn kv_rough_size(&self, _: Option<&[u8]>, _: Option<&[u8]>) -> SqlResult<u64> {
        unimplemented!("not used by the index")
    }
}

/// An index next to the vectors that it should hold.
#[derive(Default)]
struct Fixture {
    store: Memory,
    vectors: BTreeMap<Vec<u8>, Vec<f32>>,
    metric: VectorMetric,
}

impl Fixture {
    fn new(metric: VectorMetric) -> Self {
        Self {
            metric,
            ..Self::default()
        }
    }

    fn with_vectors(metric: VectorMetric, count: usize, dim: usize) -> (Self, Random) {
        let mut random = Random(42);
        let mut fixture = Self::new(metric);
        for id in 0..count {
            fixture.insert(&mut WriteBatch::new("main"), id, random.vector(dim));
        }
        (fixture, random)
    }

    fn insert(&mut self, batch: &mut WriteBatch, id: usize, vector: Vec<f32>) {
        let standalone = batch.is_empty();
        self.insert_later(batch, id, vector);
        if standalone {
            self.store
                .apply(std::mem::replace(batch, WriteBatch::new("main")));
        }
    }

    /// Adds to `batch` only.
    fn insert_later(&mut self, batch: &mut WriteBatch, id: usize, vector: Vec<f32>) {
        let key = key(id);
        hnsw_insert(&self.store, batch, INDEX, self.metric, &key, &vector).unwrap();
        self.vectors.insert(key, vector);
    }

    fn delete_later(&mut self, batch: &mut WriteBatch, id: usize) {
        let key = key(id);
        hnsw_delete(&self.store, batch, INDEX.0, INDEX.1, &key).unwrap();
        self.vectors.remove(&key);
    }

    fn delete(&mut self, id: usize) {
        let mut batch = WriteBatch::new("main");
        self.delete_later(&mut batch, id);
        self.store.apply(batch);
    }

    fn check(&self) {
        let keys = check_graph(&self.store, INDEX);
        assert!(keys.iter().eq(self.vectors.keys()), "wrong set of vectors");
    }

    fn exact(&self, query: &[f32], k: usize) -> Vec<Vec<u8>> {
        let distance = |v: &[f32]| vector_distance(query, v, self.metric).unwrap();
        let mut all: Vec<_> = (self.vectors.iter())
            .map(|(key, v)| (distance(v), key.clone()))
            .collect();
        all.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        all.into_iter().take(k).map(|(_, key)| key).collect()
    }

    /// The share of the true `k` nearest vectors that searches find.
    fn recall(&self, random: &mut Random, k: usize) -> f64 {
        const QUERIES: usize = 20;
        let dim = self.vectors.values().next().map_or(1, Vec::len);
        let mut hits = 0;
        for _ in 0..QUERIES {
            let query = random.vector(dim);
            let found = hnsw_search(&self.store, INDEX.0, INDEX.1, &query, k, self.metric).unwrap();
            assert_eq!(found.len(), k.min(self.vectors.len()));
            assert!(found.is_sorted_by(|a, b| a.1 <= b.1));
            let exact = self.exact(&query, k);
            hits += found.iter().filter(|(key, _)| exact.contains(key)).count();
        }
        hits as f64 / (QUERIES * k.min(self.vectors.len())) as f64
    }

    fn entry_point(&self) -> usize {
        let meta = self.store.kv_get(&meta_key(INDEX.0, INDEX.1)).unwrap();
        let key = Meta::decode(&meta.unwrap()).unwrap().entry_point.unwrap();
        usize::from_be_bytes(key.try_into().unwrap())
    }
}

fn key(id: usize) -> Vec<u8> {
    id.to_be_bytes().to_vec()
}

/// Panics if an index breaks an invariant. Returns the keys of all vectors in it.
fn check_graph(view: &impl KvView, (table_id, index_id): (u32, u32)) -> Vec<Vec<u8>> {
    let prefix = nodes_prefix(table_id, index_id);
    let mut nodes: BTreeMap<Vec<u8>, Vec<Vec<Vec<u8>>>> = BTreeMap::new();
    for (key, raw) in view.kv_scan_prefix(&prefix).unwrap() {
        let mut links: Vec<Vec<Vec<u8>>> = vec![Vec::new(); MAX_LEVEL + 1];
        let (_, layers) = decode_entry(&raw, |layer, key| links[layer].push(key.to_vec())).unwrap();
        links.truncate(layers);
        nodes.insert(key[prefix.len()..].to_vec(), links);
    }
    let Some(meta) = view.kv_get(&meta_key(table_id, index_id)).unwrap() else {
        assert!(nodes.is_empty(), "vectors without a header");
        return Vec::new();
    };
    let meta = Meta::decode(&meta).unwrap();
    assert_eq!(meta.node_count, nodes.len(), "wrong count");
    let top = nodes
        .values()
        .map(Vec::len)
        .max()
        .expect("a header without vectors")
        - 1;
    assert_eq!(meta.max_layer, top, "wrong top layer");
    let entry_point = &nodes[meta.entry_point.as_ref().unwrap()];
    assert_eq!(
        entry_point.len(),
        top + 1,
        "entry point is not on the top layer"
    );

    for layer in 0..=top {
        let members: BTreeSet<_> = (nodes.iter().filter(|(_, l)| l.len() > layer))
            .map(|(key, _)| key)
            .collect();
        for &key in &members {
            let links = &nodes[key][layer];
            let distinct: BTreeSet<_> = links.iter().collect();
            assert_eq!(distinct.len(), links.len(), "double link");
            assert!(!distinct.contains(key), "link to itself");
            assert!(links.len() <= MAX_LINKS, "{} links", links.len());
            for other in links {
                assert!(members.contains(other), "dangling link on layer {layer}");
                assert!(
                    nodes[other][layer].contains(key),
                    "one-way link on layer {layer}"
                );
            }
        }
        let mut reached = BTreeSet::new();
        let mut open: Vec<_> = members.first().copied().into_iter().collect();
        while let Some(key) = open.pop() {
            if reached.insert(key) {
                open.extend(&nodes[key][layer]);
            }
        }
        assert_eq!(reached.len(), members.len(), "layer {layer} is split");
    }
    nodes.into_keys().collect()
}

#[test]
fn finds_the_nearest_vectors_for_every_metric() {
    for metric in METRICS {
        let (fixture, mut random) = Fixture::with_vectors(metric, 400, 12);
        fixture.check();
        let recall = fixture.recall(&mut random, 10);
        assert!(recall >= 0.97, "{metric:?}: recall {recall}");
        assert_eq!(fixture.recall(&mut random, 400), 1.0);
    }
}

#[test]
fn a_search_with_another_metric_is_exact() {
    let (mut fixture, mut random) = Fixture::with_vectors(VectorMetric::L2, 400, 8);
    for metric in [VectorMetric::Cosine, VectorMetric::InnerProduct] {
        fixture.metric = metric;
        assert_eq!(fixture.recall(&mut random, 10), 1.0, "{metric:?}");
    }
}

#[test]
fn a_search_looks_at_a_small_part_of_the_index() {
    let (fixture, mut random) = Fixture::with_vectors(VectorMetric::L2, 1_500, 4);
    fixture.store.reads.set(0);
    let query = random.vector(4);
    hnsw_search(
        &fixture.store,
        INDEX.0,
        INDEX.1,
        &query,
        5,
        VectorMetric::L2,
    )
    .unwrap();
    let reads = fixture.store.reads.get();
    assert!(reads < 600, "{reads} entries read");
}

#[test]
fn stays_whole_when_vectors_are_deleted_one_by_one() {
    for metric in METRICS {
        let (mut fixture, mut random) = Fixture::with_vectors(metric, 160, 8);
        let mut left: Vec<usize> = (0..160).collect();
        while left.len() > 1 {
            let id = left.swap_remove(random.below(left.len()));
            fixture.delete(id);
            if left.len().is_multiple_of(25) {
                fixture.check();
                let recall = fixture.recall(&mut random, 10);
                assert!(
                    recall >= 0.95,
                    "{metric:?}, {} left: recall {recall}",
                    left.len()
                );
            }
        }
        fixture.check();
        fixture.delete(left[0]);
        fixture.check();
        assert!(
            fixture.store.entries.is_empty(),
            "the last delete leaves nothing behind"
        );
    }
}

#[test]
fn deleting_the_entry_point_elects_another() {
    let (mut fixture, mut random) = Fixture::with_vectors(VectorMetric::L2, 120, 6);
    while fixture.vectors.len() > 1 {
        fixture.delete(fixture.entry_point());
        fixture.check();
    }
    fixture.insert(&mut WriteBatch::new("main"), 900, random.vector(6));
    fixture.check();
}

#[test]
fn one_batch_sees_its_own_changes() {
    let (mut fixture, mut random) = Fixture::with_vectors(VectorMetric::Cosine, 200, 6);
    let mut batch = WriteBatch::new("main");
    // Every other vector including the entry point, then replacements for some.
    fixture.delete_later(&mut batch, fixture.entry_point());
    for id in (0..200).step_by(2) {
        fixture.delete_later(&mut batch, id);
    }
    for id in (0..300).step_by(3) {
        fixture.insert_later(&mut batch, id, random.vector(6));
    }
    fixture.store.apply(batch);
    fixture.check();
    assert!(fixture.recall(&mut random, 10) >= 0.95);

    // Delete everything and start over.
    let mut batch = WriteBatch::new("main");
    for id in 0..300 {
        fixture.delete_later(&mut batch, id);
    }
    for id in 50..150 {
        fixture.insert_later(&mut batch, id, random.vector(6));
    }
    fixture.store.apply(batch);
    fixture.check();
    assert_eq!(fixture.vectors.len(), 100);
    assert!(fixture.recall(&mut random, 10) >= 0.95);

    let mut batch = WriteBatch::new("main");
    for id in 50..150 {
        fixture.delete_later(&mut batch, id);
    }
    fixture.store.apply(batch);
    assert!(fixture.store.entries.is_empty());
}

#[test]
fn random_batches_keep_the_graph_whole() {
    for seed in 1..=6 {
        let mut random = Random(seed);
        let mut fixture = Fixture::new(METRICS[seed as usize % 3]);
        for _ in 0..40 {
            let mut batch = WriteBatch::new("main");
            for _ in 0..random.below(20) {
                let id = random.below(80);
                if random.below(5) < 2 {
                    fixture.delete_later(&mut batch, id);
                } else {
                    // Few values, so that many vectors are equal.
                    let vector = (0..2).map(|_| random.below(4) as f32 - 1.0).collect();
                    fixture.insert_later(&mut batch, id, vector);
                }
            }
            fixture.store.apply(batch);
            fixture.check();
        }
    }
}

#[test]
fn equal_vectors_do_not_split_the_graph() {
    let mut fixture = Fixture::new(VectorMetric::L2);
    let mut batch = WriteBatch::new("main");
    for id in 0..200 {
        fixture.insert_later(&mut batch, id, vec![1.0, 1.0]);
    }
    for id in 200..210 {
        fixture.insert_later(&mut batch, id, vec![5.0, id as f32]);
    }
    fixture.store.apply(batch);
    fixture.check();
    let found = hnsw_search(&fixture.store, 1, 2, &[5.0, 200.0], 3, VectorMetric::L2).unwrap();
    let found: Vec<_> = found.into_iter().map(|(k, _)| k).collect();
    assert_eq!(found, [key(200), key(201), key(202)]);
    for id in 0..199 {
        fixture.delete(id);
    }
    fixture.check();
}

#[test]
fn popular_vectors_do_not_collect_links() {
    // All vectors are nearest to the same few, which are the first or the longest ones.
    for metric in METRICS {
        let mut fixture = Fixture::new(metric);
        let mut random = Random(9);
        let mut batch = WriteBatch::new("main");
        for id in 0..400 {
            let scale = if id < 20 { 1_000.0 } else { 1.0 };
            let vector = match metric {
                VectorMetric::InnerProduct => random.vector(3).iter().map(|v| v * scale).collect(),
                _ => vec![1.0, 0.0, 0.0],
            };
            fixture.insert_later(&mut batch, id, vector);
        }
        fixture.store.apply(batch);
        fixture.check();
        for id in 0..100 {
            fixture.delete(id);
        }
        fixture.check();
    }
}

#[test]
fn deleting_an_unknown_vector_changes_nothing() {
    let (mut fixture, _) = Fixture::with_vectors(VectorMetric::L2, 20, 3);
    let before = fixture.store.entries.clone();
    fixture.delete(99);
    assert_eq!(fixture.store.entries, before);
}

/// Older versions left links to deleted vectors, and headers that name a deleted entry point.
#[test]
fn damaged_graphs_still_give_full_results() {
    let (mut fixture, mut random) = Fixture::with_vectors(VectorMetric::L2, 200, 4);
    let mut gone = vec![fixture.entry_point()];
    gone.extend(0..60);
    for id in gone {
        let mut node = nodes_prefix(INDEX.0, INDEX.1);
        node.extend(key(id));
        fixture.store.entries.remove(&node);
        fixture.vectors.remove(&key(id));
    }
    assert!(fixture.recall(&mut random, 10) >= 0.9);
    // Changes work, and the header is repaired.
    fixture.insert(&mut WriteBatch::new("main"), 500, random.vector(4));
    for id in 60..199 {
        fixture.delete(id);
    }
    assert_eq!(fixture.recall(&mut random, 10), 1.0);
    assert!(fixture.vectors.contains_key(&key(fixture.entry_point())));
}

#[test]
fn headers_without_a_metric_mean_l2() {
    let meta = Meta {
        entry_point: Some(key(7)),
        max_layer: 2,
        node_count: 9,
        metric: VectorMetric::L2,
    };
    let mut raw = meta.encode();
    assert_eq!(Meta::decode(&raw).unwrap(), meta);
    raw.pop();
    assert_eq!(Meta::decode(&raw).unwrap(), meta);
}

fn session() -> (KvistStore, Session) {
    let store = KvistStore::open_with_io(
        Arc::new(SimIo::new()),
        Arc::new(SimIo::new()),
        Arc::new(SystemClock),
        StoreConfig::default(),
    )
    .unwrap();
    let mut session = Session::new(store.clone(), "main");
    let sql = "CREATE TABLE items (id INT PRIMARY KEY, grp INT, emb VECTOR(4));
        CREATE INDEX items_emb ON items USING hnsw (emb vector_cosine_ops)";
    session.execute_sql(sql).unwrap();
    (store, session)
}

/// Checks the index of `items` on a branch, and that it holds exactly the rows with a vector.
fn check_table(store: &KvistStore, branch: &str) -> usize {
    let snapshot: ReadSnapshot = store.read_branch(branch).unwrap();
    let mut session = Session::new(store.clone(), branch);
    let schema = load_table(&snapshot, "items").unwrap().unwrap();
    let index = schema
        .indexes
        .iter()
        .find(|i| i.name == "items_emb")
        .unwrap();
    assert_eq!(index.metric, VectorMetric::Cosine);
    let keys = check_graph(&snapshot, (schema.id, index.id));
    let rows = session
        .execute_sql("SELECT id FROM items WHERE emb IS NOT NULL ORDER BY id")
        .unwrap();
    let expected: BTreeSet<_> = (rows[0].rows.iter())
        .map(|row| encode_row_key(schema.id, &row[..1]))
        .collect();
    assert_eq!(keys.into_iter().collect::<BTreeSet<_>>(), expected);
    expected.len()
}

fn values(random: &mut Random, ids: impl Iterator<Item = usize>) -> String {
    ids.map(|id| format!("({id}, {}, '{:?}')", id % 10, random.vector(4)))
        .collect::<Vec<_>>()
        .join(", ")
}

#[test]
fn sql_changes_and_rollbacks_keep_the_graph_whole() {
    let (store, mut session) = session();
    let mut random = Random(3);
    let mut run = |sql: &str| {
        session
            .execute_sql(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    };
    run(&format!(
        "INSERT INTO items VALUES {}",
        values(&mut random, 0..150)
    ));
    assert_eq!(check_table(&store, "main"), 150);

    run("BEGIN");
    run("DELETE FROM items WHERE grp < 5");
    run(&format!(
        "INSERT INTO items VALUES {}",
        values(&mut random, 150..200)
    ));
    run("SAVEPOINT s");
    run("DELETE FROM items");
    run("ROLLBACK TO s");
    run("UPDATE items SET emb = '[1,2,3,4]' WHERE grp = 7");
    run("UPDATE items SET emb = NULL WHERE grp = 8");
    run("COMMIT");
    assert_eq!(check_table(&store, "main"), 75 + 50 - 15 - 5);

    run("BEGIN");
    run("DELETE FROM items");
    run("INSERT INTO items VALUES (1, 1, '[1,0,0,0]')");
    run("ROLLBACK");
    assert_eq!(check_table(&store, "main"), 105);

    run("BEGIN");
    run("DELETE FROM items");
    run("INSERT INTO items VALUES (1, 1, '[1,0,0,0]'), (2, 1, '[0,1,0,0]')");
    run("COMMIT");
    assert_eq!(check_table(&store, "main"), 2);
    run("DELETE FROM items");
    assert_eq!(check_table(&store, "main"), 0);
}

#[test]
fn branches_have_their_own_graph() {
    let (store, mut main) = session();
    let mut random = Random(5);
    let rows = values(&mut random, 0..120);
    main.execute_sql(&format!("INSERT INTO items VALUES {rows}"))
        .unwrap();
    store.create_branch("dev", "main").unwrap();
    let mut dev = Session::new(store.clone(), "dev");
    dev.execute_sql("DELETE FROM items WHERE id < 100").unwrap();
    let rows = values(&mut random, 200..230);
    main.execute_sql(&format!("INSERT INTO items VALUES {rows}"))
        .unwrap();
    assert_eq!(check_table(&store, "main"), 150);
    assert_eq!(check_table(&store, "dev"), 20);

    // Both sides change the graph, so merging has to bring them together.
    let strategy = kvist_store::MergeStrategy::AbortOnConflict;
    crate::sql_three_way_merge(&store, "dev", "main", strategy).unwrap();
    assert_eq!(check_table(&store, "main"), 50);
}

#[test]
fn concurrent_writers_keep_the_graph_whole() {
    let (store, _) = session();
    std::thread::scope(|scope| {
        for thread in 0..4 {
            let mut session = Session::new(store.clone(), "main");
            scope.spawn(move || {
                let mut random = Random(thread as u64 + 1);
                for id in 0..25 {
                    let row = values(&mut random, std::iter::once(thread * 100 + id));
                    session
                        .execute_sql(&format!("INSERT INTO items VALUES {row}"))
                        .unwrap();
                    if id % 5 == 4 {
                        let id = thread * 100 + id - 2;
                        session
                            .execute_sql(&format!("DELETE FROM items WHERE id = {id}"))
                            .unwrap();
                    }
                }
            });
        }
    });
    assert_eq!(check_table(&store, "main"), 4 * 20);
}

#[test]
fn an_empty_search_finds_nothing() {
    let store = Memory::default();
    assert!(
        hnsw_search(&store, 1, 2, &[1.0], 5, VectorMetric::L2)
            .unwrap()
            .is_empty()
    );
    let (fixture, _) = Fixture::with_vectors(VectorMetric::L2, 3, 2);
    assert!(
        hnsw_search(&fixture.store, 1, 2, &[1.0, 1.0], 0, VectorMetric::L2)
            .unwrap()
            .is_empty()
    );
}
