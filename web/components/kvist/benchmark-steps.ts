/** What the benchmark measures on each engine, with the latency Kvist normally reaches. */
export type BenchmarkRow = {
  /** Matches the `id` the server reports for the step. */
  id: string;
  label: string;
  about: string;
  typicalMs: number;
};

export const POSTGRES_ROWS: BenchmarkRow[] = [
  {
    id: "warm_standby",
    label: "Branch from a warm standby",
    about: "Promotes a replica that is already in sync",
    typicalMs: 22,
  },
  {
    id: "checkpoint_cow",
    label: "Branch from the live parent",
    about: "Checkpoint, clone the files, boot",
    typicalMs: 70,
  },
  {
    id: "tier1_thaw",
    label: "Wake a frozen branch",
    about: "Until the first query returns",
    typicalMs: 1.6,
  },
  {
    id: "tier2_cold_wake",
    label: "Start a stopped branch",
    about: "Until the first query returns",
    typicalMs: 22,
  },
  { id: "cow_snapshot", label: "Take a snapshot", about: "Clones the data files", typicalMs: 7 },
  {
    id: "snapshot_rollback",
    label: "Roll back to a snapshot",
    about: "Clone the snapshot, boot, switch over",
    typicalMs: 66,
  },
];

export const NATIVE_ROWS: BenchmarkRow[] = [
  {
    id: "kvistdb_branch",
    label: "Create a branch",
    about: "Points a new branch at a commit",
    typicalMs: 0.05,
  },
  {
    id: "kvistdb_diff",
    label: "Compare two branches",
    about: "Reads only the pages that differ",
    typicalMs: 0.5,
  },
  { id: "kvistdb_snapshot", label: "Take a snapshot", about: "Pins a commit", typicalMs: 0.05 },
  {
    id: "kvistdb_rollback",
    label: "Roll back to a snapshot",
    about: "Moves the branch back to the pinned commit",
    typicalMs: 0.05,
  },
  {
    id: "kvistdb_merge",
    label: "Merge a branch",
    about: "Three-way, from the last common commit",
    typicalMs: 0.5,
  },
];
