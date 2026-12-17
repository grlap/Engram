//! Immutable public skill packages for the MCP Skills extension.

#[cfg(test)]
mod tests;

use rmcp::{
    ErrorData,
    model::{
        CacheScope, ClientRequest, CustomRequest, CustomResult, GetMeta,
        ListResourceTemplatesResult, ListResourcesResult, PaginatedRequestParams, ProtocolVersion,
        ReadResourceResult, RequestMetaObject, Resource, ResourceContents,
    },
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::sync::LazyLock;

pub(super) const EXTENSION: &str = "io.modelcontextprotocol/skills";
const ENTRY_PATH: &str = "SKILL.md";
const REFERENCE_PATH: &str = "references/task-sync-manual.md";
const MARKDOWN: &str = "text/markdown";
const TTL_MS: u64 = 300_000;

pub(super) fn supports_skills(meta: &RequestMetaObject) -> bool {
    meta.protocol_version()
        .is_some_and(|version| version.as_str() >= ProtocolVersion::V_2026_07_28.as_str())
}

pub(crate) fn is_skills_request(request: &ClientRequest) -> bool {
    let skill_method = match request {
        ClientRequest::DiscoverRequest(_)
        | ClientRequest::ReadResourceRequest(_)
        | ClientRequest::ListResourcesRequest(_)
        | ClientRequest::ListResourceTemplatesRequest(_) => true,
        ClientRequest::CustomRequest(request) => matches!(
            request.method.as_str(),
            "skills/list"
                | "skills/get"
                | "resources/read"
                | "resources/list"
                | "resources/templates/list"
        ),
        _ => false,
    };
    let meta = request.get_meta();
    // Lifecycle failures happen before the handler and still need diagnostics.
    skill_method
        && supports_skills(meta)
        && meta
            .missing_required_keys(&ProtocolVersion::V_2026_07_28)
            .is_empty()
}

// The allowlist is compiled into the server. Requests never resolve a local path.
static PUBLISHED: LazyLock<Option<SkillPackage>> = LazyLock::new(|| {
    let package = SkillPackage::new(
        "engram-use",
        include_str!("../../docs/skills/engram-use/SKILL.md"),
        include_str!("../../docs/skills/engram-use/references/task-sync-manual.md"),
    );
    if package.is_none() {
        eprintln!(
            "Engram MCP: embedded engram-use frontmatter is invalid; skill discovery is unavailable"
        );
    }
    package
});

pub(super) fn published() -> Option<&'static SkillPackage> {
    PUBLISHED.as_ref()
}

#[derive(Debug)]
pub(super) struct SkillPackage {
    entry: Value,
    files: [SkillFile; 2],
}

#[derive(Debug)]
struct SkillFile {
    path: &'static str,
    uri: String,
    body: &'static str,
}

impl SkillPackage {
    fn new(name: &str, entry: &'static str, reference: &'static str) -> Option<Self> {
        let frontmatter = frontmatter(entry)?;
        if frontmatter.get("name")?.as_str()? != name
            || frontmatter.get("description")?.as_str()?.trim().is_empty()
        {
            return None;
        }

        // Digest the embedded bytes, never on-disk files. Both file digests
        // contribute to the revision so a changed reference also moves SKILL.md.
        let entry_digest = Sha256::digest(entry.as_bytes());
        let reference_digest = Sha256::digest(reference.as_bytes());
        let mut revision = Sha256::new();
        revision.update(entry_digest);
        revision.update(reference_digest);
        let root = format!("skill://engram/{:x}/{name}", revision.finalize());
        let files = [
            SkillFile {
                path: ENTRY_PATH,
                uri: format!("{root}/{ENTRY_PATH}"),
                body: entry,
            },
            SkillFile {
                path: REFERENCE_PATH,
                uri: format!("{root}/{REFERENCE_PATH}"),
                body: reference,
            },
        ];
        let manifest: Vec<_> = files
            .iter()
            .zip([entry_digest, reference_digest])
            .map(|(file, digest)| {
                json!({"uri": file.uri, "digest": format!("sha256:{digest:x}"), "size": file.body.len()})
            })
            .collect();
        Some(Self {
            entry: json!({"uri": files[0].uri, "frontmatter": frontmatter, "resources": manifest}),
            files,
        })
    }

    pub(super) fn request(&self, request: &CustomRequest) -> Result<CustomResult, ErrorData> {
        let mut result = json!({"resultType": "complete", "ttlMs": TTL_MS, "cacheScope": "public"});
        match request.method.as_str() {
            "skills/list" => {
                let params: ListParams = request
                    .params_as()
                    .map_err(invalid_params)?
                    .unwrap_or_default();
                check_cursor(params.cursor.as_deref())?;
                result["skills"] = json!([&self.entry]);
            }
            "skills/get" => {
                let params: GetParams = request
                    .params_as()
                    .map_err(invalid_params)?
                    .ok_or_else(|| ErrorData::invalid_params("A skill URI is required", None))?;
                if params.uri != self.files[0].uri {
                    return Err(ErrorData::invalid_params("Skill not found", None));
                }
                result["skill"] = self.entry.clone();
            }
            // rmcp falls back to CustomRequest when a known method's parameters
            // fail typed deserialization. Those methods are still supported.
            "resources/read" | "resources/list" | "resources/templates/list" => {
                return Err(invalid_resource_params());
            }
            _ => return Err(method_not_found(&request.method)),
        }
        Ok(CustomResult::new(result))
    }

    pub(super) fn list_resources(&self) -> ListResourcesResult {
        ListResourcesResult::with_all_items(
            self.files
                .iter()
                .map(|file| Resource::new(&file.uri, file.path).with_mime_type(MARKDOWN))
                .collect(),
        )
        .with_ttl_ms(TTL_MS)
        .with_cache_scope(CacheScope::Public)
    }

    pub(super) fn read(&self, uri: &str) -> Result<ReadResourceResult, ErrorData> {
        let file = self
            .files
            .iter()
            .find(|file| file.uri == uri)
            .ok_or_else(|| ErrorData::invalid_params("Skill resource not found", None))?;
        Ok(ReadResourceResult::new(vec![
            ResourceContents::text(file.body, &file.uri).with_mime_type(MARKDOWN),
        ])
        .with_ttl_ms(TTL_MS)
        .with_cache_scope(CacheScope::Public))
    }
}

#[derive(Default, Deserialize)]
struct ListParams {
    cursor: Option<String>,
}

#[derive(Deserialize)]
struct GetParams {
    uri: String,
}

pub(super) fn check_resource_list_params(
    params: Option<&PaginatedRequestParams>,
) -> Result<(), ErrorData> {
    // rmcp can decode malformed pagination fields as absent typed parameters.
    // A valid modern request with only metadata still has a parameter object.
    let params = params.ok_or_else(invalid_resource_params)?;
    check_cursor(params.cursor.as_deref())
}

fn invalid_resource_params() -> ErrorData {
    ErrorData::invalid_params("Invalid resource request parameters", None)
}

fn check_cursor(cursor: Option<&str>) -> Result<(), ErrorData> {
    if cursor.is_some() {
        return Err(ErrorData::invalid_params(
            "No continuation cursor was issued",
            None,
        ));
    }
    Ok(())
}

pub(super) fn empty_resource_templates() -> ListResourceTemplatesResult {
    ListResourceTemplatesResult::default()
        .with_ttl_ms(TTL_MS)
        .with_cache_scope(CacheScope::Public)
}

pub(super) fn method_not_found(method: &str) -> ErrorData {
    ErrorData::new(
        rmcp::model::ErrorCode::METHOD_NOT_FOUND,
        method.to_owned(),
        None,
    )
}

fn invalid_params(_: serde_json::Error) -> ErrorData {
    ErrorData::invalid_params("Invalid skill request parameters", None)
}

fn frontmatter(entry: &str) -> Option<Map<String, Value>> {
    let (_, body) = entry.split_once('\n')?;
    if entry.lines().next()? != "---" {
        return None;
    }
    let mut end = 0;
    for line in body.split_inclusive('\n') {
        if line.trim_end_matches(['\r', '\n']) == "---" {
            return serde_saphyr::from_str(&body[..end]).ok();
        }
        end += line.len();
    }
    None
}
