//! The OpenAPI 3.1 document of `/api/v1`. Tests compare it to the router and to real responses.

use serde_json::{Map, Value, json};

/// Schema from a short type name: `"int"`, `"uuid?"` (or null), `"string[]"`, `"Branch"` (a
/// component).
fn ty(name: &str) -> Value {
    if let Some(inner) = name.strip_suffix('?') {
        return json!({ "anyOf": [ty(inner), { "type": "null" }] });
    }
    if let Some(inner) = name.strip_suffix("[]") {
        return json!({ "type": "array", "items": ty(inner) });
    }
    match name {
        "string" => json!({ "type": "string" }),
        "bool" => json!({ "type": "boolean" }),
        "int" => json!({ "type": "integer" }),
        "number" => json!({ "type": "number" }),
        "uuid" => json!({ "type": "string", "format": "uuid" }),
        "time" => json!({ "type": "string", "format": "date-time" }),
        component => json!({ "$ref": format!("#/components/schemas/{component}") }),
    }
}

fn one_of(values: &[&str]) -> Value {
    json!({ "type": "string", "enum": values })
}

/// A response object. Every field is always present.
fn object(fields: &[(&str, &str)]) -> Value {
    let properties: Map<String, Value> = fields
        .iter()
        .map(|(name, t)| ((*name).into(), ty(t)))
        .collect();
    let required: Vec<&str> = fields.iter().map(|(name, _)| *name).collect();
    json!({ "type": "object", "properties": properties, "required": required })
}

/// A request body. Fields are (name, schema, description), with `*` after the name if required.
fn body(fields: &[(&str, Value, &str)]) -> Value {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for (name, schema, description) in fields {
        let key = name.trim_end_matches('*');
        if key != *name {
            required.push(key);
        }
        let mut schema = schema.clone();
        schema["description"] = json!(description);
        properties.insert(key.into(), schema);
    }
    json!({ "type": "object", "properties": properties, "required": required })
}

fn schemas() -> Value {
    json!({
        "Error": object(&[("error", "string")]),
        "Project": {
            "type": "object",
            "properties": {
                "id": ty("uuid"),
                "slug": ty("string"),
                "name": ty("string"),
                "pgVersion": ty("string"),
                "defaultDatabase": ty("string"),
                "warmPoolEnabled": ty("bool"),
                "autoScaleToZero": ty("bool"),
                "createdAt": ty("time"),
                "updatedAt": ty("time"),
                "walLevel": one_of(&["replica", "logical"]),
            },
            "required": [
                "id", "slug", "name", "pgVersion", "defaultDatabase", "warmPoolEnabled",
                "autoScaleToZero", "createdAt", "updatedAt", "walLevel",
            ],
        },
        "Branch": object(&[
            ("id", "uuid"),
            ("projectId", "uuid"),
            ("parentBranchId", "uuid?"),
            ("slug", "string"),
            ("name", "string"),
            ("isRoot", "bool"),
            ("status", "BranchStatus"),
            ("cloneStrategy", "CloneStrategy"),
            ("backendPort", "int?"),
            ("lastCreateMs", "number?"),
            ("lastWakeMs", "number?"),
            ("logicalBytes", "int"),
            ("autoScaleToZero", "bool"),
            ("expiresAt", "time?"),
            ("lastActiveAt", "time"),
            ("createdAt", "time"),
            ("updatedAt", "time"),
            ("protected", "bool"),
            ("durable", "bool"),
            ("passwordVersion", "int"),
            ("passwordRotatedAt", "time?"),
            ("storeBranchId", "int?"),
        ]),
        "BranchStatus": one_of(&["creating", "running", "frozen", "stopped", "error"]),
        "CloneStrategy": one_of(&["warm_standby", "clean_snapshot", "checkpoint_cow", "crash_cow"]),
        "BranchView": object(&[
            ("branch", "Branch"),
            ("projectSlug", "string"),
            ("parentSlug", "string?"),
            ("activeConnections", "int"),
            ("totalConnections", "int"),
            ("wakeCount", "int"),
            ("snapshotCount", "int"),
            ("warmStandbyReady", "bool"),
            ("connection", "Connection"),
        ]),
        "Connection": {
            "type": "object",
            "description": "Connection details of a branch. For a key with the `read` role, `password` is null and the URLs have no password.",
            "properties": {
                "proxyHost": ty("string"),
                "proxyPort": ty("int"),
                "routeKey": ty("string"),
                "password": ty("string?"),
                "passwordVersion": ty("int"),
                "uri": ty("string"),
                "neonUri": ty("string"),
                "psqlCommand": ty("string"),
            },
            "required": [
                "proxyHost", "proxyPort", "routeKey", "password", "passwordVersion", "uri",
                "neonUri", "psqlCommand",
            ],
        },
        "Timings": object(&[
            ("storage_driver", "string"),
            ("strategy", "string"),
            ("quiesce_ms", "number"),
            ("clone_ms", "number"),
            ("prepare_ms", "number"),
            ("spawn_ms", "number"),
            ("ready_ms", "number"),
            ("total_ms", "number"),
        ]),
        "Snapshot": object(&[
            ("id", "uuid"),
            ("projectId", "uuid"),
            ("branchId", "uuid"),
            ("name", "string"),
            ("captureMs", "number"),
            ("logicalBytes", "int"),
            ("createdAt", "time"),
        ]),
        "DiffLine": object(&[
            ("kind", "string"),
            ("content", "string"),
            ("baseLine", "int?"),
            ("targetLine", "int?"),
        ]),
        "SchemaDiff": object(&[
            ("baseLabel", "string"),
            ("targetLabel", "string"),
            ("database", "string"),
            ("identical", "bool"),
            ("addedLines", "int"),
            ("removedLines", "int"),
            ("durationMs", "number"),
            ("lines", "DiffLine[]"),
            ("unifiedDiff", "string"),
        ]),
        "DataDiffRow": object(&[
            ("kind", "string"),
            ("tableName", "string"),
            ("change", "string"),
            ("oldValue", "string?"),
            ("newValue", "string?"),
        ]),
        "MergeConflict": object(&[
            ("kind", "string"),
            ("tableName", "string"),
            ("keyDesc", "string"),
            ("baseValue", "string?"),
            ("targetValue", "string?"),
            ("sourceValue", "string?"),
        ]),
        "DataDiff": object(&[
            ("available", "bool"),
            ("sourceSlug", "string"),
            ("targetSlug", "string"),
            ("sourceCommit", "int"),
            ("targetCommit", "int"),
            ("durationMs", "number"),
            ("rows", "DataDiffRow[]"),
            ("truncated", "bool"),
            ("schemaMerges", "int"),
            ("columnMerges", "int"),
            ("conflicts", "MergeConflict[]"),
        ]),
        "MergeResult": object(&[
            ("newCommit", "int"),
            ("applied", "int"),
            ("schemaMerges", "int"),
            ("columnMerges", "int"),
            ("conflicts", "MergeConflict[]"),
            ("durationMs", "number"),
        ]),
        "QueryResult": object(&[
            ("columns", "string[]"),
            ("rows", "string?[][]"),
            ("row_count", "int"),
            ("truncated", "bool"),
            ("command", "string"),
            ("duration_ms", "number"),
        ]),
        "ActiveSession": object(&[
            ("pid", "int"),
            ("username", "string"),
            ("database", "string"),
            ("state", "string"),
            ("applicationName", "string"),
            ("clientAddr", "string?"),
            ("query", "string"),
            ("querySeq", "int"),
            ("waitingForLock", "bool"),
            ("connectedAt", "time"),
            ("queryStartedAt", "time?"),
            ("durationMs", "number"),
            ("transactionMs", "number?"),
        ]),
        "Metrics": object(&[
            ("database", "string"),
            ("databaseSizeBytes", "int"),
            ("freeBytes", "int"),
            ("walBytes", "int"),
            ("walLsn", "string"),
            ("commitCount", "int"),
            ("headCommit", "int"),
            ("lastCommitAt", "time?"),
            ("inRecovery", "bool"),
            ("activeBackends", "int"),
            ("idleBackends", "int"),
            ("idleInTransactionBackends", "int"),
            ("waitingBackends", "int"),
            ("maxConnections", "int"),
            ("cacheHitRatio", "number?"),
            ("countersSince", "time?"),
            ("xactCommit", "int"),
            ("xactRollback", "int"),
            ("tupFetched", "int"),
            ("tupInserted", "int"),
            ("tupUpdated", "int"),
            ("tupDeleted", "int"),
            ("errors", "int"),
            ("conflicts", "int"),
            ("deadlocks", "int"),
            ("tempBytes", "int"),
            ("sessions", "ActiveSession[]"),
        ]),
        "LogEntry": object(&[
            ("id", "int"),
            ("timestamp", "time"),
            ("level", "string"),
            ("message", "string"),
            ("sqlstate", "string?"),
            ("durationMs", "number"),
            ("query", "string"),
            ("queryId", "string"),
            ("database", "string"),
            ("username", "string"),
            ("applicationName", "string"),
            ("pid", "int"),
        ]),
        "Role": object(&[
            ("name", "string"),
            ("superuser", "bool"),
            ("canLogin", "bool"),
            ("canCreateDb", "bool"),
            ("replication", "bool"),
            ("connectionLimit", "int"),
        ]),
        "Database": object(&[
            ("name", "string"),
            ("owner", "string"),
            ("sizeBytes", "int"),
            ("encoding", "string"),
        ]),
        "Health": object(&[
            ("status", "string"),
            ("engine", "string"),
            ("sqlite", "bool"),
            ("rootBranchesTotal", "int"),
            ("rootBranchesHealthy", "int"),
            ("diskOk", "bool"),
            ("diskAvailableBytes", "int?"),
            ("diskUsedPercent", "number?"),
            ("activeProxyConnections", "int"),
        ]),
        "Deleted": object(&[("deleted", "bool"), ("slug", "string")]),
        "CreateProject": body(&[
            ("name*", ty("string"), "Display name."),
            ("slug", ty("string?"), "Name in URLs. Made from `name` by default."),
            ("seedDemoData", ty("bool?"), "Add a few example tables."),
            ("walLevel", json!({ "enum": ["replica", "logical", null] }), "PostgreSQL `wal_level`."),
        ]),
        "CreateBranch": body(&[
            ("name*", ty("string"), "Branch name, at most 63 characters. Its slug is the lowercase form."),
            ("project", ty("string?"), "Project slug. Default: the key's own project, else the first one."),
            ("parent", ty("string?"), "Branch to copy. Default: the root branch."),
            ("snapshotId", ty("uuid?"), "Copy a snapshot. Not together with `parent`, `atTimestamp` or `atCommit`."),
            ("atTimestamp", ty("time?"), "Copy the parent as it was at this time. Must be inside the point-in-time recovery window of the project's backup policy."),
            ("atCommit", ty("int?"), "Copy the parent as it was at this commit in its history. Not together with `atTimestamp`."),
            ("ttlHours", ty("number?"), "Delete the branch after this many hours."),
            ("strategy", json!({ "enum": ["warm_standby", "clean_snapshot", "checkpoint_cow", "crash_cow", null] }), "Kept for older clients. Has no effect."),
            ("durable", ty("bool?"), "Kept for older clients. Branches are always durable."),
        ]),
        "UpdateBranch": body(&[
            ("expiresAt", ty("time?"), "When to delete the branch. `null` keeps it."),
            ("ttlHours", ty("number?"), "Delete the branch this many hours from now. Not together with `expiresAt`."),
            ("protected", ty("bool?"), "Refuse to reset or delete the branch. Needs the `admin` role."),
        ]),
        "CreateSnapshot": body(&[("name", ty("string?"), "Default: the current time.")]),
        "Merge": body(&[
            ("target", ty("string?"), "Branch to merge into. Default: the parent."),
            ("strategy", one_of(&["abort", "source", "target"]), "What to do with rows changed on both sides. `abort` (the default) answers 409 and changes nothing; the others keep that side."),
            ("confirmProtectedWrite", ty("bool"), "Must be true if the target is protected."),
        ]),
        "Query": body(&[
            ("sql*", ty("string"), "One or more SQL statements."),
            ("database", ty("string?"), "Default: the project's default database."),
            ("readOnly", ty("bool"), "Refuse SQL that is not a plain read. Always so for a key with the `read` role."),
            ("confirmProtectedWrite", ty("bool"), "Must be true to write to a protected branch."),
            ("asOfCommit", ty("int?"), "Read the branch as it was at this commit in its history."),
        ]),
    })
}

struct Op {
    method: &'static str,
    /// Below the branch URL for branch operations, else below `/api/v1`.
    path: &'static str,
    id: &'static str,
    summary: &'static str,
    role: &'static str,
    /// (name, type, description)
    query: &'static [(&'static str, &'static str, &'static str)],
    body: Option<(&'static str, bool)>,
    status: &'static str,
    response: Value,
    errors: &'static [u16],
}

impl Op {
    fn new(
        method: &'static str,
        path: &'static str,
        id: &'static str,
        summary: &'static str,
        role: &'static str,
        response: Value,
    ) -> Self {
        Self {
            method,
            path,
            id,
            summary,
            role,
            query: &[],
            body: None,
            status: "200",
            response,
            errors: &[],
        }
    }

    fn query(mut self, query: &'static [(&'static str, &'static str, &'static str)]) -> Self {
        self.query = query;
        self
    }

    fn body(mut self, schema: &'static str) -> Self {
        self.body = Some((schema, true));
        self
    }

    fn optional_body(mut self, schema: &'static str) -> Self {
        self.body = Some((schema, false));
        self
    }

    fn created(mut self) -> Self {
        self.status = "201";
        self
    }

    fn errors(mut self, errors: &'static [u16]) -> Self {
        self.errors = errors;
        self
    }

    /// `prefix` is put before the path and `suffix` after the id, to list an operation twice.
    fn write(&self, paths: &mut Map<String, Value>, prefix: &str, id_suffix: &str) {
        let path = format!("{prefix}{}", self.path);
        let mut parameters: Vec<Value> = path
            .split('/')
            .filter_map(|part| part.strip_prefix('{')?.strip_suffix('}'))
            .map(|name| {
                let description = match name {
                    "slug" if path.starts_with("/projects") => "Project slug.",
                    _ => "Branch slug.",
                };
                json!({
                    "name": name, "in": "path", "required": true,
                    "description": description, "schema": ty("string"),
                })
            })
            .collect();
        if prefix == "/branches/{slug}" {
            parameters.push(json!({ "$ref": "#/components/parameters/project" }));
        }
        for (name, t, description) in self.query {
            parameters.push(json!({
                "name": name, "in": "query", "required": false,
                "description": description, "schema": ty(t),
            }));
        }

        let mut responses = Map::new();
        responses.insert(
            self.status.into(),
            json!({
                "description": "Success",
                "content": { "application/json": { "schema": self.response } },
            }),
        );
        let public = self.role == "none";
        let mut errors: Vec<u16> = self.errors.to_vec();
        if !public {
            errors.extend([401, 403, 500]);
            if !parameters.is_empty() || self.body.is_some() {
                errors.push(400);
            }
            if path.contains('{') {
                errors.push(404);
            }
            if self.body.is_some() {
                errors.extend([413, 415, 422]);
            }
        }
        for status in errors {
            responses.insert(
                status.to_string(),
                json!({ "$ref": format!("#/components/responses/{status}") }),
            );
        }

        let mut op = json!({
            "operationId": format!("{}{id_suffix}", self.id),
            "summary": self.summary,
            "parameters": parameters,
            "responses": responses,
        });
        if public {
            op["security"] = json!([]);
        } else {
            op["description"] = json!(format!("Needs the `{}` role.", self.role));
            op["x-required-role"] = json!(self.role);
        }
        if let Some((schema, required)) = self.body {
            op["requestBody"] = json!({
                "required": required,
                "content": { "application/json": { "schema": ty(schema) } },
            });
        }
        let methods = paths.entry(path).or_insert_with(|| json!({}));
        methods[self.method] = op;
    }
}

const BASE: (&str, &str, &str) = (
    "base",
    "string",
    "Branch to compare with. Default: the parent.",
);

pub fn spec() -> Value {
    let list = |name: &str, t: &str| object(&[(name, &format!("{t}[]"))]);
    let branch = || object(&[("branch", "BranchView")]);
    let changed = || object(&[("branch", "BranchView"), ("timings", "Timings")]);

    let top = [
        Op::new(
            "get",
            "/health",
            "getHealth",
            "Check that the server is ready",
            "none",
            ty("Health"),
        )
        .errors(&[503]),
        Op::new(
            "get",
            "/openapi.json",
            "getOpenApi",
            "This document",
            "none",
            json!({ "type": "object" }),
        ),
        Op::new(
            "get",
            "/projects",
            "listProjects",
            "List the projects this key can see",
            "read",
            list("projects", "Project"),
        ),
        Op::new(
            "post",
            "/projects",
            "createProject",
            "Create a project. The key must not be limited to a project or branch prefix",
            "admin",
            object(&[
                ("project", "Project"),
                ("rootBranch", "Branch"),
                ("connection", "Connection"),
                ("createMs", "number"),
            ]),
        )
        .body("CreateProject")
        .created()
        .errors(&[409]),
        Op::new(
            "get",
            "/projects/{slug}",
            "getProject",
            "Get a project",
            "read",
            object(&[("project", "Project")]),
        ),
        Op::new(
            "delete",
            "/projects/{slug}",
            "deleteProject",
            "Delete a project with all its branches, snapshots and API keys. The key must not be limited to a branch prefix",
            "admin",
            ty("Deleted"),
        ),
        Op::new(
            "get",
            "/branches",
            "listBranches",
            "List the branches this key can see, in all projects or one",
            "read",
            list("branches", "BranchView"),
        )
        .query(&[("project", "string", "Project slug.")])
        .errors(&[404]),
        Op::new(
            "post",
            "/branches",
            "createBranch",
            "Create a branch from another branch, a snapshot, or a point in time",
            "write",
            changed(),
        )
        .body("CreateBranch")
        .created()
        .errors(&[404, 409]),
        Op::new(
            "get",
            "/projects/{slug}/branches",
            "listProjectBranches",
            "List the branches of a project this key can see",
            "read",
            list("branches", "BranchView"),
        ),
        Op::new(
            "post",
            "/projects/{slug}/branches",
            "createProjectBranch",
            "Create a branch from another branch, a snapshot, or a point in time",
            "write",
            changed(),
        )
        .body("CreateBranch")
        .created()
        .errors(&[409]),
    ];
    let on_branch = [
        Op::new("get", "", "getBranch", "Get a branch", "read", branch()),
        Op::new("patch", "", "updateBranch", "Change when a branch expires, or its protection", "write", branch())
            .body("UpdateBranch"),
        Op::new("delete", "", "deleteBranch", "Delete a branch. Not for root and protected branches, or branches with children", "write", ty("Deleted"))
            .query(&[("expectedId", "uuid", "Answer 409 if the branch has another id, because it was deleted and created again.")])
            .errors(&[409]),
        Op::new("get", "/connection", "getConnection", "Get connection strings with the branch's password", "write", ty("Connection"))
            .query(&[("database", "string", "Database name to put in the URLs.")]),
        Op::new("post", "/rotate-password", "rotatePassword", "Give a branch a new database password and close its open sessions", "write",
            object(&[("branch", "BranchView"), ("connection", "Connection")])),
        Op::new("post", "/reset", "resetBranch", "Make a branch equal to its parent again. Its connection string stays the same", "write", changed())
            .errors(&[409]),
        Op::new("get", "/snapshots", "listSnapshots", "List the snapshots of a branch", "read", list("snapshots", "Snapshot")),
        Op::new("post", "/snapshots", "createSnapshot", "Take a snapshot of a branch", "write",
            object(&[("snapshot", "Snapshot"), ("timings", "Timings")]))
            .optional_body("CreateSnapshot").created(),
        Op::new("get", "/schema-diff", "getSchemaDiff", "Compare the schema of a branch with another branch", "read", ty("SchemaDiff"))
            .query(&[BASE, ("database", "string", "Name to show in the result. The diff covers all databases.")]),
        Op::new("get", "/data-diff", "getDataDiff", "List the rows a branch changed compared to another branch (at most 500), and what a merge would conflict on", "read", ty("DataDiff"))
            .query(&[BASE]),
        Op::new("post", "/merge", "mergeBranch", "Merge a branch into its parent or another branch", "write", ty("MergeResult"))
            .optional_body("Merge").errors(&[409]),
        Op::new("post", "/query", "queryBranch", "Run SQL on a branch. The `read` role is enough for plain reads", "write", object(&[("result", "QueryResult")]))
            .body("Query"),
        Op::new("get", "/metrics", "getMetrics", "Get database statistics of a branch", "read", ty("Metrics")),
        Op::new("get", "/logs", "getLogs", "Get slow and failed queries of a branch", "read", list("entries", "LogEntry")),
        Op::new("get", "/roles", "listRoles", "List the database roles of a branch", "read", list("roles", "Role")),
        Op::new("get", "/databases", "listDatabases", "List the databases of a branch", "read", list("databases", "Database")),
    ];

    let mut paths = Map::new();
    for op in &top {
        op.write(&mut paths, "", "");
    }
    for op in &on_branch {
        op.write(
            &mut paths,
            "/projects/{slug}/branches/{branch}",
            "InProject",
        );
        op.write(&mut paths, "/branches/{slug}", "");
    }

    let mut responses: Map<String, Value> = [
        (400, "The request is not valid, or not allowed for this branch"),
        (401, "The API key is missing, unknown, revoked or expired"),
        (403, "The API key's role or scope does not allow this, or a write to a protected branch was not confirmed"),
        (404, "The project, branch or snapshot does not exist"),
        (409, "The name is taken, or the state of the branch does not allow this"),
        (413, "The request body is too large"),
        (415, "The content type is not `application/json`"),
        (422, "The request body does not match the schema"),
        (500, "The server failed"),
    ]
    .into_iter()
    .map(|(status, description): (u16, &str)| {
        let content = json!({ "application/json": { "schema": ty("Error") } });
        (
            status.to_string(),
            json!({ "description": description, "content": content }),
        )
    })
    .collect();
    let content = json!({ "application/json": { "schema": ty("Health") } });
    responses.insert(
        "503".into(),
        json!({ "description": "The server is not ready", "content": content }),
    );

    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "Kvist v3 API",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Self-hosted copy-on-write PostgreSQL branching. API keys have a role (`read`, `write` or `admin`, each including the ones before) and can be limited to a project, to branches whose slug starts with a prefix, and in time.",
        },
        "servers": [{ "url": "/api/v1" }],
        "security": [{ "apiKey": [] }],
        "paths": paths,
        "components": {
            "securitySchemes": {
                "apiKey": { "type": "http", "scheme": "bearer", "description": "An API key: `kvist_...`" },
            },
            "parameters": {
                "project": {
                    "name": "project", "in": "query", "required": false,
                    "description": "Project slug. Default: the key's own project, else the first one.",
                    "schema": ty("string"),
                },
            },
            "responses": responses,
            "schemas": schemas(),
        },
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn spec_lists_exactly_the_routes() {
        let spec = spec();
        let documented: BTreeSet<(String, String)> = spec["paths"]
            .as_object()
            .unwrap()
            .iter()
            .flat_map(|(path, ops)| {
                let methods = ops.as_object().unwrap().keys();
                methods.map(move |m| (path.clone(), m.clone()))
            })
            .collect();
        let mut served: BTreeSet<(String, String)> = super::super::routes()
            .into_iter()
            .map(|(method, path, _)| (path, method.to_string()))
            .collect();
        // Served next to `/metrics`.
        served.insert(("/health".into(), "get".into()));
        assert_eq!(documented, served);
    }

    #[test]
    fn references_resolve_and_operation_ids_are_unique() {
        fn walk(node: &Value, spec: &Value, ids: &mut Vec<String>) {
            match node {
                Value::Object(map) => {
                    if let Some(target) = map.get("$ref") {
                        let target = target.as_str().unwrap();
                        assert!(spec.pointer(&target[1..]).is_some(), "{target}");
                    }
                    if let Some(Value::String(id)) = map.get("operationId") {
                        ids.push(id.clone());
                    }
                    map.values().for_each(|v| walk(v, spec, ids));
                }
                Value::Array(items) => items.iter().for_each(|v| walk(v, spec, ids)),
                _ => {}
            }
        }
        let spec = spec();
        let mut ids = Vec::new();
        walk(&spec, &spec, &mut ids);
        let unique: BTreeSet<&String> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len());
    }
}
