//! Names of the functions that are built in. All others are looked up in the catalog.

use std::collections::HashSet;
use std::sync::LazyLock;

use crate::executor::is_agg_name;
use crate::{encoding, extensions, geo, tsearch};

static NAMES: LazyLock<HashSet<&str>> = LazyLock::new(|| {
    "abs acldefault aclexplode array_append array_cat array_length array_lower array_position array_prepend
    array_to_string array_upper bm25_score btrim cardinality ceil ceiling char_length
    character_length clock_timestamp coalesce col_description concat concat_ws cume_dist
    current_branch current_database current_date current_schema current_schemas current_setting
    current_user currval date_part date_trunc dense_rank extract first_value floor format
    format_type fts_match gen_random_uuid gen_uuid_v7 generate_series generate_subscripts greatest
    has_database_privilege has_function_privilege has_schema_privilege has_sequence_privilege
    has_table_privilege json_array_length json_build_array json_build_object json_extract_path
    json_extract_path_text json_strip_nulls json_typeof jsonb_array_length jsonb_build_array
    jsonb_build_object jsonb_extract_path jsonb_extract_path_text jsonb_set jsonb_strip_nulls
    jsonb_typeof kvist_branch kvist_current_commit kvist_last_commit kvist_register_read_set
    kvist_unregister_read_set kvist_unregister_read_sets_by_prefix lag last_value lastval lead least
    left length lower ltrim nextval now nth_value ntile nullif obj_description octet_length
    percent_rank pg_advisory_lock pg_advisory_unlock pg_advisory_unlock_all pg_advisory_xact_lock
    pg_backend_pid pg_collation_is_visible pg_current_wal_lsn pg_current_xact_id pg_database_size
    pg_encoding_to_char pg_function_is_visible pg_get_constraintdef pg_get_expr
    pg_get_function_arguments pg_get_function_identity_arguments pg_get_function_result
    pg_get_functiondef pg_get_indexdef pg_get_partkeydef pg_get_ruledef pg_get_serial_sequence pg_get_statisticsobjdef_columns
    pg_get_triggerdef pg_get_userbyid pg_get_viewdef pg_is_in_recovery pg_last_wal_replay_lsn
    pg_partition_ancestors pg_partition_tree pg_postmaster_start_time pg_relation_is_publishable pg_relation_size
    pg_sequence_last_value pg_size_pretty pg_table_is_visible pg_table_size pg_total_relation_size
    pg_trigger_depth pg_try_advisory_lock pg_try_advisory_xact_lock pg_type_is_visible pg_typeof position pow power
    quote_ident quote_literal quote_nullable random rank replace right round row row_number
    row_to_json rrf_score rtrim session_user set_config set_limit setval shobj_description split_part sqrt
    statement_timestamp string_to_array strpos substr substring timezone to_json to_jsonb
    transaction_timestamp trim trunc txid_current unnest upper uuid_generate_v4 uuidv7 version"
        .split_whitespace()
        .collect()
});

/// Whether `name`, which has no schema, is a function that needs no catalog.
pub(crate) fn is_builtin(name: &str) -> bool {
    let known = |name: &str| {
        NAMES.contains(name)
            || name.starts_with("__kvist_")
            || is_agg_name(name)
            || tsearch::functions::result_type(name).is_some()
            || extensions::result_type(name).is_some()
            || encoding::result_type(name).is_some()
            || geo::functions::is_function(name)
    };
    match name.bytes().any(|b| b.is_ascii_uppercase()) {
        true => known(&name.to_ascii_lowercase()),
        false => known(name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name that is missing above would be looked up in the catalog instead.
    #[test]
    fn all_functions_are_listed() {
        let source = include_str!("eval.rs");
        let start = source.find("fn eval_scalar_function").unwrap();
        let end = start + source[start..].find("\n}\n").unwrap();
        // The arms of the outermost `match`: `"name"` or `| "name"` at its indentation.
        let mut found = 0;
        for line in source[start..end].lines() {
            let Some(arm) = line.strip_prefix("        ") else {
                continue;
            };
            if !arm.starts_with(['"', '|']) {
                continue;
            }
            for name in arm.split("=>").next().unwrap().split('|') {
                let name = name.trim().trim_matches('"');
                if !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    assert!(is_builtin(name), "{name} is not listed");
                    found += 1;
                }
            }
        }
        assert!(found > 100, "found only {found} functions");
    }
}
