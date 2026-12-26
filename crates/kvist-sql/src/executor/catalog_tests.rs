//! The decoded catalog of a statement follows what the statement itself changes.

use std::sync::Arc;

use kvist_store::{KvistStore, SimIo, StoreConfig, SystemClock};

use super::*;

#[test]
fn names_follow_the_changes_of_the_running_statement() {
    let st = KvistStore::open_with_io(
        Arc::new(SimIo::new()),
        Arc::new(SimIo::new()),
        Arc::new(SystemClock),
        StoreConfig::default(),
    )
    .unwrap();
    let mut s = Session::new(st, "main");
    s.execute_sql("CREATE TABLE a (id INT PRIMARY KEY); BEGIN")
        .unwrap();
    s.run_statement(|s| {
        // The first change also ends the use of the catalog version.
        for name in ["b", "c"] {
            assert!(s.relation_oid("a").is_ok());
            assert!(s.relation_oid(name).is_err());
            let create = parse_sql(&format!("CREATE TABLE {name} (id SERIAL PRIMARY KEY)"))?;
            s.execute_inner(&create[0], &[])?;
            let oid = s.relation_oid(name)?;
            assert_eq!(s.relation_name(oid)?, name);
            let sequence = Value::Text(format!("public.{name}_id_seq"));
            assert_eq!(s.serial_sequence(name, "id")?, sequence);
        }
        Ok(())
    })
    .unwrap();
}
