use super::{EXTENSION, SkillPackage};
use crate::{
    McpServer, ProjectId, SessionId,
    diagnostics::{
        Diagnostics, Surface,
        mcp::{DiagnosticTransport, Observer},
    },
};
use rmcp::{
    RoleServer, ServiceExt,
    transport::{IntoTransport, async_rw::TransportAdapterAsyncRW},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{path::Path, sync::Arc};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufStream, DuplexStream},
    task::JoinHandle,
};

const ENTRY: &str = "---\nname: sample\ndescription: Synthetic fixture\nmetadata:\n  channel: example\n---\n\nOpen [the reference](references/task-sync-manual.md).\n";
const FIRST_REFERENCE: &str = "# First synthetic reference\n";
const SECOND_REFERENCE: &str = "# Second synthetic reference\n";

struct Consumer {
    io: BufStream<DuplexStream>,
    next_id: u32,
}

impl Consumer {
    async fn send(&mut self, mut message: Value) {
        message["jsonrpc"] = json!("2.0");
        let line = format!("{message}\n");
        self.io.write_all(line.as_bytes()).await.unwrap();
        self.io.flush().await.unwrap();
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({"id": id, "method": method, "params": params}))
            .await;
        let mut response = String::new();
        assert_ne!(self.io.read_line(&mut response).await.unwrap(), 0);
        let response: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["id"], id);
        response
    }

    async fn modern(&mut self, method: &str, mut params: Value) -> Value {
        params["_meta"] = modern_meta();
        self.request(method, params).await
    }
}

fn modern_meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "fixture", "version": "1"},
        "io.modelcontextprotocol/clientCapabilities": {"extensions": {EXTENSION: {}}},
    })
}

fn diagnostic_events(home: &Path) -> Vec<Value> {
    std::fs::read_to_string(home.join("diagnostics/engram-0.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["event"].take())
        .collect()
}

fn open(database: &Path, reference: &'static str, read_only: bool) -> (Consumer, JoinHandle<()>) {
    let constructor = if read_only {
        McpServer::new_read_only_with_actor_context
    } else {
        McpServer::new_with_actor_context
    };
    let mut server = constructor(
        database.to_path_buf(),
        ProjectId("skills-fixture".into()),
        "consumer".into(),
        SessionId("consumer".into()),
        None,
        None,
    );
    server.skill_package = Some(Arc::new(
        SkillPackage::new("sample", ENTRY, reference).unwrap(),
    ));
    let (consumer, server_io) = tokio::io::duplex(4096);
    let sink = Diagnostics::start(database.parent().unwrap(), "consumer", Surface::Mcp);
    let task = tokio::spawn(async move {
        let observer = Observer::new(sink.clone());
        let transport =
            IntoTransport::<RoleServer, std::io::Error, TransportAdapterAsyncRW>::into_transport(
                tokio::io::split(server_io),
            );
        let transport = DiagnosticTransport::new(transport, Arc::clone(&observer));
        let server = server
            .with_diagnostics(Arc::clone(&observer))
            .serve(transport)
            .await
            .unwrap();
        server.waiting().await.unwrap();
        observer.finished();
        if observer.needs_exit_summary() {
            assert!(sink.flush_unbounded());
        }
    });
    (
        Consumer {
            io: BufStream::new(consumer),
            next_id: 0,
        },
        task,
    )
}

#[tokio::test]
async fn mcp_skills_discovers_and_reads_one_immutable_package_without_a_store() {
    let directory = crate::test_support::temp_home().unwrap();
    let database = directory.path().join("never-created.sqlite3");
    let (mut consumer, server) = open(&database, FIRST_REFERENCE, true);
    let discovery = consumer.modern("server/discover", json!({})).await;
    let capabilities = &discovery["result"]["capabilities"];
    assert!(
        capabilities["extensions"][EXTENSION].is_object(),
        "{discovery}"
    );
    assert!(capabilities["resources"].is_object());

    let listing = consumer.modern("skills/list", json!({})).await;
    let entry = listing["result"]["skills"][0].clone();
    assert_eq!(listing["result"]["resultType"], "complete");
    assert_eq!(listing["result"]["cacheScope"], "public");
    assert_eq!(entry["frontmatter"]["name"], "sample");
    assert_eq!(entry["frontmatter"]["description"], "Synthetic fixture");
    assert_eq!(entry["frontmatter"]["metadata"]["channel"], "example");
    assert!(!listing.to_string().contains("Open [the reference]"));
    assert!(!listing.to_string().contains(FIRST_REFERENCE.trim()));
    let entry_uri = entry["uri"].as_str().unwrap().to_owned();
    let fetched = consumer
        .modern("skills/get", json!({"uri": entry_uri}))
        .await;
    assert_eq!(fetched["result"]["skill"], entry);

    let root = entry_uri.strip_suffix("/SKILL.md").unwrap();
    let reference_uri = format!("{root}/references/task-sync-manual.md");
    for (uri, body, item) in [
        (&entry_uri, ENTRY, &entry["resources"][0]),
        (&reference_uri, FIRST_REFERENCE, &entry["resources"][1]),
    ] {
        assert_eq!(item["uri"], *uri);
        assert_eq!(item["size"], body.len());
        assert_eq!(
            item["digest"],
            format!("sha256:{:x}", Sha256::digest(body.as_bytes()))
        );
        let response = consumer.modern("resources/read", json!({"uri": uri})).await;
        assert_eq!(response["result"]["contents"][0]["text"], body);
        assert_eq!(
            response["result"]["contents"][0]["mimeType"],
            "text/markdown"
        );
    }
    let resources = consumer.modern("resources/list", json!({})).await;
    assert_eq!(
        resources["result"]["resources"].as_array().unwrap().len(),
        2
    );
    let templates = consumer.modern("resources/templates/list", json!({})).await;
    assert_eq!(templates["result"]["resourceTemplates"], json!([]));
    for (method, params) in [
        ("resources/read", json!({})),
        ("resources/read", json!({"uri": 1})),
        ("resources/list", json!({"cursor": 1})),
        ("resources/templates/list", json!({"cursor": 1})),
    ] {
        let error = consumer.modern(method, params).await;
        assert_eq!(error["error"]["code"], -32602);
    }
    for path in [
        "/unknown.md",
        "/../private.md",
        "/%2e%2e/private.md",
        "/SKILL.md?old",
    ] {
        let uri = format!("{root}{path}");
        let error = consumer.modern("resources/read", json!({"uri": uri})).await;
        assert_eq!(error["error"]["code"], -32602);
        assert!(error.get("result").is_none());
    }
    drop(consumer);
    server.await.unwrap();

    let (mut upgraded, server) = open(&database, SECOND_REFERENCE, false);
    upgraded.modern("server/discover", json!({})).await;
    let discovery = upgraded.modern("skills/list", json!({})).await;
    let upgraded_entry = &discovery["result"]["skills"][0];
    assert_ne!(upgraded_entry["uri"], entry_uri);
    assert_eq!(
        upgraded_entry["resources"][0]["digest"],
        entry["resources"][0]["digest"]
    );
    for uri in [&entry_uri, &reference_uri] {
        let stale = upgraded.modern("resources/read", json!({"uri": uri})).await;
        assert_eq!(stale["error"]["code"], -32602);
    }
    let stale = upgraded
        .modern("skills/get", json!({"uri": entry_uri}))
        .await;
    assert_eq!(stale["error"]["code"], -32602);
    let updated = upgraded
        .modern(
            "resources/read",
            json!({"uri": upgraded_entry["resources"][1]["uri"]}),
        )
        .await;
    assert_eq!(updated["result"]["contents"][0]["text"], SECOND_REFERENCE);
    drop(upgraded);
    server.await.unwrap();
    assert!(!database.exists());
    assert!(!directory.path().join("diagnostics").exists());
}

#[tokio::test]
async fn mcp_skills_unrelated_rpc_error_keeps_transport_diagnostics() {
    let directory = crate::test_support::temp_home().unwrap();
    let database = directory.path().join("unused.sqlite3");
    let (mut consumer, server) = open(&database, FIRST_REFERENCE, true);
    let unsupported = consumer.modern("resources/directory/read", json!({})).await;
    assert_eq!(unsupported["error"]["code"], -32601);
    drop(consumer);
    server.await.unwrap();
    assert!(
        diagnostic_events(directory.path())
            .iter()
            .any(|event| event["code"] == "rpc_error")
    );
    assert!(!database.exists());
}

#[tokio::test]
async fn mcp_skills_logs_invalid_request_metadata_but_not_expected_refusals() {
    let directory = crate::test_support::temp_home().unwrap();
    let database = directory.path().join("unused.sqlite3");
    let (mut consumer, server) = open(&database, FIRST_REFERENCE, true);
    consumer.modern("server/discover", json!({})).await;
    let listing = consumer.modern("skills/list", json!({})).await;
    let uri = &listing["result"]["skills"][0]["uri"];
    assert!(uri.is_string());
    let mut rpc_ids = Vec::new();
    let key = "io.modelcontextprotocol/clientCapabilities";
    for capabilities in [None, Some(json!(12))] {
        let mut meta = modern_meta();
        if let Some(value) = capabilities {
            meta[key] = value;
        } else {
            meta.as_object_mut().unwrap().remove(key);
        }
        let response = consumer
            .request("resources/read", json!({"uri": uri, "_meta": meta}))
            .await;
        assert_eq!(response["error"]["code"], -32602);
        rpc_ids.push(response["id"].clone());
    }
    let response = consumer.modern("resources/read", json!({"uri": 12})).await;
    assert_eq!(response["error"]["code"], -32602);
    drop(consumer);
    server.await.unwrap();
    let logged: Vec<_> = diagnostic_events(directory.path())
        .into_iter()
        .filter(|event| event["code"] == "rpc_error")
        .map(|event| event["request_id"].clone())
        .collect();
    assert_eq!(logged, rpc_ids);
    assert!(!database.exists());
}

#[tokio::test]
async fn mcp_skills_flushes_real_diagnostics_on_a_skills_only_connection() {
    let directory = crate::test_support::temp_home().unwrap();
    let database = directory.path().join("unused.sqlite3");
    let (mut consumer, server) = open(&database, FIRST_REFERENCE, true);
    consumer.modern("server/discover", json!({})).await;
    consumer
        .send(json!({
            "method": "notifications/cancelled",
            "params": {"requestId": 91},
        }))
        .await;
    let listing = consumer.modern("skills/list", json!({})).await;
    assert!(listing["result"]["skills"].is_array());
    drop(consumer);
    server.await.unwrap();
    let events = diagnostic_events(directory.path());
    assert!(
        events
            .iter()
            .any(|event| event["code"] == "cancel_requested" && event["request_id"] == 91)
    );
    assert_eq!(events.last().unwrap()["code"], "loss_summary");
    assert!(!database.exists());
}

#[tokio::test]
async fn mcp_skills_preserves_tools_only_legacy_connections() {
    let directory = crate::test_support::temp_home().unwrap();
    let (mut consumer, server) = open(
        &directory.path().join("unused.sqlite3"),
        FIRST_REFERENCE,
        false,
    );
    let initialized = consumer
        .request(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "clientInfo": {"name": "legacy-fixture", "version": "1"},
                "capabilities": {}
            }),
        )
        .await;
    assert_eq!(initialized["result"]["protocolVersion"], "2025-11-25");
    let capabilities = &initialized["result"]["capabilities"];
    assert!(capabilities["tools"].is_object());
    assert!(capabilities.get("extensions").is_none());
    assert!(capabilities.get("resources").is_none());
    consumer
        .send(json!({"method": "notifications/initialized"}))
        .await;
    let tools = consumer.request("tools/list", json!({})).await;
    assert!(
        tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "next")
    );
    let skills = consumer.request("skills/list", json!({})).await;
    assert_eq!(skills["error"]["code"], -32601);
    drop(consumer);
    server.await.unwrap();
}
