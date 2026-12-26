//! The list of branches that every dashboard page loads.

mod common;

use common::Server;
use serde_json::{Value, json};

fn find(list: &Value, id: impl ToString) -> &Value {
    let id = id.to_string();
    (list["branches"].as_array().unwrap().iter())
        .find(|b| b["branch"]["id"] == id.as_str())
        .unwrap()
}

/// Everything in `part` has the same value in `whole`.
fn assert_part_of(part: &Value, whole: &Value) {
    for (key, value) in part.as_object().unwrap() {
        match value {
            Value::Object(_) => assert_part_of(value, &whole[key]),
            _ => assert_eq!(value, &whole[key], "{key}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_agrees_with_get_but_holds_no_connection_details() {
    let srv = Server::start().await;
    let main = srv.project("Alpha").await;
    let dev = srv.branch(&main, "dev").await;
    let leaf = srv.branch(&dev, "Some Feature").await;
    let other = srv.project("Beta").await;
    srv.call(
        "snapshots.create",
        json!({ "branchId": dev.id, "name": "s1" }),
    )
    .await;
    srv.call("branches.stop", json!({ "id": leaf.id })).await;
    let open = dev.connect().await;

    let list = srv.call("branches.list", json!({})).await;
    assert_eq!(list["branches"].as_array().unwrap().len(), 4);
    assert_eq!(list["hasPasswords"], true);
    let text = list.to_string();
    for branch in [&main, &dev, &leaf, &other] {
        let view = srv.call("branches.get", json!({ "id": branch.id })).await;
        assert_part_of(find(&list, branch.id), &view);
        let password = view["connection"]["password"].as_str().unwrap();
        assert!(!text.contains(password), "the list holds a password");
    }
    assert!(!text.contains("postgresql://"), "{text}");
    assert_eq!(find(&list, dev.id)["snapshotCount"], 1);
    assert_eq!(find(&list, dev.id)["activeConnections"], 1);
    assert_eq!(find(&list, leaf.id)["parentSlug"], "dev");
    assert_eq!(find(&list, leaf.id)["branch"]["status"], "stopped");
    drop(open);

    // Every page load pays for this, for each branch.
    let per_branch = text.len() / 4;
    assert!(per_branch < 600, "{per_branch} bytes for each branch");

    // One project's branches, root first.
    let input = json!({ "projectId": main.project_id });
    let list = srv.call("branches.list", input).await;
    let slugs: Vec<_> = (list["branches"].as_array().unwrap().iter())
        .map(|b| b["branch"]["slug"].as_str().unwrap())
        .collect();
    assert_eq!(slugs, ["main", "dev", "some-feature"]);

    // The REST list is a public contract and still has the URIs.
    let token = srv.key(json!({})).await;
    let (status, body) = srv.rest("GET", "/branches", &token, None).await;
    assert_eq!(status, 200, "{body}");
    let uri = find(&body, dev.id)["connection"]["uri"].as_str();
    assert_eq!(uri, Some(dev.uri.as_str()));
}
