//! Durable project identities and paths shared by the modeling backends.

use printable_workspace::{Workspace, WsError};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::ToolError;

pub mod card;
pub mod catalog;
pub mod collections;
pub mod cover;
mod embeddings;
mod export;
pub mod families;
pub mod index;
pub mod pictures;
pub mod requirements;
pub mod revisions;
pub use export::NativeExportParams;

/// Format written for new and updated project records. Version 1 records stay
/// readable unchanged until an explicit update rewrites them.
const FORMAT_VERSION: u32 = 2;
const MAX_TAGS: usize = 32;
const MAX_TAG_CHARS: usize = 64;

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CreateParams {
    /// Stable project identifier: lowercase letters, digits, underscores, or hyphens.
    pub project_id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Deliberately use files already present under the project directory.
    #[serde(default)]
    pub adopt_existing: bool,
    /// An existing collection to place the project in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collection_id: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProjectParams {
    pub project_id: String,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListParams {
    #[serde(default = "default_limit")]
    #[schemars(range(min = 1))]
    pub limit: usize,
    /// Only projects in this collection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collection_id: Option<String>,
    /// Only projects in no collection. Cannot be combined with collection_id.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ungrouped: bool,
}

fn default_limit() -> usize {
    100
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PathParams {
    pub project_id: String,
    /// Artifact path relative to this project's files, without parent traversal.
    pub path: String,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FilesParams {
    pub project_id: String,
    #[serde(default = "default_limit")]
    #[schemars(range(min = 1))]
    pub limit: usize,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateParams {
    pub project_id: String,
    /// The `record_version` read; the edit is refused if it has changed.
    pub expected_record_version: u64,
    /// Replacement description.
    #[serde(default)]
    pub description: Option<String>,
    /// Replacement tags, each 1 to 64 characters without control
    /// characters; at most 32 after merging case-insensitive duplicates.
    #[serde(default)]
    pub tags: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(
    tag = "action",
    content = "params",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum ProjectRequest {
    /// Create or replace one part family, guarded by its previous revision.
    FamilyPut(Box<families::PutParams>),
    /// Read one current or retained part family definition.
    Family(families::GetParams),
    /// Browse/search part families in a project and account for its files.
    Families(families::ListParams),
    /// Narrow supported combinations and verify an exact selection's files.
    FamilySelect(families::SelectParams),
    Revise(revisions::ReviseParams),
    Revision(revisions::GetParams),
    Create(CreateParams),
    Get(ProjectParams),
    List(ListParams),
    Resolve(PathParams),
    Files(FilesParams),
    Update(UpdateParams),
    Cover(cover::CoverParams),
    /// Update the library search index now.
    Reindex(index::ReindexParams),
    ExportFiles(export::ExportFilesParams),
    ExportBlender(NativeExportParams),
}

// Read-only requests to the user's own project library.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(
    tag = "action",
    content = "params",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum CatalogRequest {
    // Boxed: its filters make it far larger than the others.
    Search(Box<index::SearchParams>),
    /// One project's full card, built from its current records.
    Card(ProjectParams),
    /// The index's coverage, failures, latest pass and search methods.
    Status(index::IndexParams),
}

crate::tools::workflows::routed_request! {
    // The writing `project` tool.
    pub enum ProjectTool {
        Write Create(CreateParams) => "printable_project" as ProjectRequest::Create,
        Write Update(UpdateParams) => "printable_project" as ProjectRequest::Update,
        Write Cover(cover::CoverParams) => "printable_project_cover",
        /// Update the library search index now.
        Write Reindex(index::ReindexParams) => "printable_project_reindex",
        /// Create or replace one part family, guarded by its previous revision.
        Write FamilyPut(Box<families::PutParams>) => "printable_project" as ProjectRequest::FamilyPut,
        Write Revise(revisions::ReviseParams) => "printable_project" as ProjectRequest::Revise,
        Write ExportFiles(export::ExportFilesParams) => "printable_project" as ProjectRequest::ExportFiles,
        Write ExportBlender(NativeExportParams) => "printable_project_export_blender",
    }
}

crate::tools::workflows::routed_request! {
    // The read-only `catalog` tool for the user's own projects and collections.
    pub enum CatalogTool {
        // Boxed: its filters make it far larger than the others.
        Read Search(Box<index::SearchParams>) => "printable_project_search",
        /// One project's full card, built from its current records.
        Read Card(ProjectParams) => "printable_project_card",
        /// The index's coverage, failures, latest pass and search methods.
        Read Status(index::IndexParams) => "printable_project_index_status",
        /// One project's stored record.
        Read Get(ProjectParams) => "printable_project" as ProjectRequest::Get,
        /// Project records up to limit, without searching; limit_reached says whether more exist.
        Read List(ListParams) => "printable_project" as ProjectRequest::List,
        Read Resolve(PathParams) => "printable_project" as ProjectRequest::Resolve,
        Read Files(FilesParams) => "printable_project" as ProjectRequest::Files,
        /// Read one current or retained part family definition.
        Read Family(families::GetParams) => "printable_project" as ProjectRequest::Family,
        /// Browse/search part families in a project and account for its files.
        Read Families(families::ListParams) => "printable_project" as ProjectRequest::Families,
        /// Narrow supported combinations and verify an exact selection's files.
        Read FamilySelect(families::SelectParams) => "printable_project" as ProjectRequest::FamilySelect,
        Read Revision(revisions::GetParams) => "printable_project" as ProjectRequest::Revision,
        /// One collection and its projects.
        Read CollectionGet(collections::GetParams) => "printable_collection" as collections::CollectionRequest::Get,
        /// Every collection with its project count and a few project names.
        Read CollectionList(collections::ListParams) => "printable_collection" as collections::CollectionRequest::List,
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub format_version: u32,
    pub project_id: String,
    pub name: String,
    pub description: String,
    /// Workspace-relative directory shared by Blender, OpenSCAD, and CAD sources.
    pub root: String,
    /// Increases with every accepted update. Version 1 records report 0.
    #[serde(default)]
    pub record_version: u64,
    /// Creation time in Unix milliseconds; absent from version 1 records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_unix_ms: Option<u64>,
    /// True when the creation time was estimated from the version 1 record's
    /// file time during its first update.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub created_estimated: bool,
    /// Time of the latest accepted change in Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover: Option<cover::Cover>,
}

impl Project {
    fn valid_for(&self, id: &str) -> bool {
        let identity = self.project_id == id && self.root == project_root(id);
        let fields = match self.format_version {
            1 => {
                self.record_version == 0
                    && self.created_unix_ms.is_none()
                    && !self.created_estimated
                    && self.updated_unix_ms.is_none()
                    && self.tags.is_empty()
                    && self.cover.is_none()
            }
            FORMAT_VERSION => {
                self.record_version > 0
                    && self.created_unix_ms.is_some()
                    && self.updated_unix_ms.is_some()
                    && normalize_tags(self.tags.clone()).is_ok_and(|tags| tags == self.tags)
                    && self.cover.as_ref().is_none_or(|cover| cover.belongs_to(id))
            }
            _ => false,
        };
        identity && fields
    }
}

/// A project as the project tool reports it: the stored record and the
/// collection it belongs to. The collection is not part of the record.
#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct ProjectView {
    #[serde(flatten)]
    pub project: Project,
    /// The collection the project belongs to; null when it is in none.
    pub collection: Option<collections::CollectionRef>,
}

impl ProjectView {
    fn of(project: Project, index: &collections::Index) -> Self {
        Self {
            collection: index.membership(&project.project_id),
            project,
        }
    }
}

/// Every project ID with a record, in record file name order. Other files
/// beside the records are not projects.
pub(crate) fn ids(workspace: &Workspace) -> Result<Vec<String>, ToolError> {
    let files = match workspace.list_artifacts(".printable/projects", usize::MAX) {
        Ok(files) => files,
        Err(WsError::NotFound(_)) => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    Ok(files
        .into_iter()
        .filter_map(|file| {
            file.path
                .strip_prefix(".printable/projects/")
                .and_then(|name| name.strip_suffix(".json"))
                .filter(|id| validate_id(id).is_ok())
                .map(str::to_owned)
        })
        .collect())
}

pub(crate) fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

fn normalize_tags(tags: Vec<String>) -> Result<Vec<String>, ToolError> {
    let too_many = || ToolError::Validation(format!("a project can have at most {MAX_TAGS} tags"));
    // Duplicates may legitimately exceed the limit, but not by this much.
    if tags.len() > MAX_TAGS * 4 {
        return Err(too_many());
    }
    let mut seen = std::collections::HashSet::new();
    let mut normalized = Vec::new();
    for tag in tags {
        let tag = tag.trim();
        if tag.is_empty()
            || tag.chars().count() > MAX_TAG_CHARS
            || tag.chars().any(char::is_control)
        {
            return Err(ToolError::Validation(format!(
                "tags must be 1 to {MAX_TAG_CHARS} characters without control characters"
            )));
        }
        if seen.insert(tag.to_lowercase()) {
            normalized.push(tag.to_owned());
            if normalized.len() > MAX_TAGS {
                return Err(too_many());
            }
        }
    }
    Ok(normalized)
}

fn validate_id(id: &str) -> Result<(), ToolError> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-'))
    {
        return Err(ToolError::Validation(
            "project_id must contain lowercase letters, digits, underscores, or hyphens".into(),
        ));
    }
    Ok(())
}

fn manifest_path(id: &str) -> String {
    format!(".printable/projects/{id}.json")
}
fn project_root(id: &str) -> String {
    format!("projects/{id}")
}

/// Read a project. Version 1 records report the record file's time as their
/// creation and update times, marked as estimated; the stored file is unchanged.
pub fn get(workspace: &Workspace, id: &str) -> Result<Project, ToolError> {
    let (mut project, modified_ms) = read_record(workspace, id)?;
    if project.format_version == 1 {
        project.created_unix_ms = Some(modified_ms);
        project.updated_unix_ms = Some(modified_ms);
        project.created_estimated = true;
    }
    Ok(project)
}

/// Read a project record with the file's modification time in Unix milliseconds.
fn read_record(workspace: &Workspace, id: &str) -> Result<(Project, u64), ToolError> {
    validate_id(id)?;
    let (meta, bytes) = workspace.read_generated_bytes(&manifest_path(id))?;
    let project: Project = serde_json::from_slice(&bytes)?;
    if !project.valid_for(id) {
        return Err(ToolError::Validation(
            "project metadata has an unsupported version or inconsistent identity".into(),
        ));
    }
    let modified_ms = u64::try_from(meta.modified_ns / 1_000_000).unwrap_or(0);
    Ok((project, modified_ms))
}

/// Apply one edit to the stored record under the project's update lock.
///
/// The lock serialises cooperating server processes; the version check
/// refuses edits prepared from a record that has since changed. A version 1
/// record becomes version 2 here, with its creation time estimated from the
/// record file's modification time.
pub(crate) fn modify(
    workspace: &Workspace,
    id: &str,
    expected_record_version: u64,
    edit: impl FnOnce(&mut Project) -> Result<(), ToolError>,
) -> Result<Project, ToolError> {
    validate_id(id)?;
    let _lock = workspace
        .try_lock_reserved(&format!(".printable/projects/{id}.lock"))
        .map_err(|error| match error {
            WsError::Io(ref io) if io.kind() == std::io::ErrorKind::WouldBlock => {
                ToolError::Validation(
                    "project record update is busy; read the project again before retrying".into(),
                )
            }
            other => other.into(),
        })?;
    let (mut project, modified_ms) = read_record(workspace, id)?;
    if project.record_version != expected_record_version {
        return Err(ToolError::Validation(format!(
            "project record changed: expected record_version {expected_record_version}, found {}; read the project again before editing",
            project.record_version
        )));
    }
    if project.format_version == 1 {
        project.format_version = FORMAT_VERSION;
        project.created_unix_ms = Some(modified_ms);
        project.created_estimated = true;
    }
    edit(&mut project)?;
    project.record_version += 1;
    project.updated_unix_ms = Some(unix_ms().max(project.created_unix_ms.unwrap_or(0)));
    workspace.write_reserved_artifact(&manifest_path(id), &serde_json::to_vec(&project)?, true)?;
    Ok(project)
}

fn update(workspace: &Workspace, params: UpdateParams) -> Result<Project, ToolError> {
    if params.description.is_none() && params.tags.is_none() {
        return Err(ToolError::Validation(
            "project update requires description or tags".into(),
        ));
    }
    let tags = params.tags.map(normalize_tags).transpose()?;
    modify(
        workspace,
        &params.project_id,
        params.expected_record_version,
        |project| {
            if let Some(description) = params.description {
                project.description = description;
            }
            if let Some(tags) = tags {
                project.tags = tags;
            }
            Ok(())
        },
    )
}

pub fn resolve(workspace: &Workspace, id: &str, path: &str) -> Result<String, ToolError> {
    let project = get(workspace, id)?;
    if path.is_empty()
        || path.contains('\\')
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(ToolError::Validation(
            "project artifact path must be relative without empty, dot, or parent components"
                .into(),
        ));
    }
    let joined = format!("{}/{path}", project.root);
    workspace.validate_public_mutation_path(&joined)?;
    Ok(joined)
}

fn create(workspace: &Workspace, params: CreateParams) -> Result<Project, ToolError> {
    create_reporting(workspace, params).map(|(project, _)| project)
}

/// Create a project, or return the existing one with the same metadata. The
/// flag is true only when this call wrote the record.
fn create_reporting(
    workspace: &Workspace,
    params: CreateParams,
) -> Result<(Project, bool), ToolError> {
    validate_id(&params.project_id)?;
    if params.name.trim().is_empty() || params.name.chars().any(char::is_control) {
        return Err(ToolError::Validation(
            "project requires a nonempty name without control characters".into(),
        ));
    }
    let now = unix_ms();
    let project = Project {
        format_version: FORMAT_VERSION,
        root: project_root(&params.project_id),
        project_id: params.project_id,
        name: params.name,
        description: params.description,
        record_version: 1,
        created_unix_ms: Some(now),
        created_estimated: false,
        updated_unix_ms: Some(now),
        tags: Vec::new(),
        cover: None,
    };
    if let Some(existing) = existing_project(workspace, &project)? {
        return Ok((existing, false));
    }
    if !workspace.create_public_directory(&project.root)? && !params.adopt_existing {
        return existing_project(workspace, &project)?
            .map(|existing| (existing, false))
            .ok_or_else(|| ToolError::Validation(
                "project directory already exists; set adopt_existing to use its files, or choose another project_id".into(),
            ));
    }
    let path = manifest_path(&project.project_id);
    match workspace.write_reserved_artifact(&path, &serde_json::to_vec(&project)?, false) {
        Ok(_) => Ok((project, true)),
        Err(WsError::AlreadyExists(_)) => existing_project(workspace, &project)?
            .map(|existing| (existing, false))
            .ok_or_else(|| {
                ToolError::Validation(
                    "project metadata changed during creation; inspect before retrying".into(),
                )
            }),
        Err(error) => Err(error.into()),
    }
}

/// Create a project and, when asked, place it in an existing collection.
/// The collections are read, or the collection and any other membership are
/// checked under the collections lock, before the project is written, so a
/// refused request creates nothing.
fn create_in_collection(
    workspace: &Workspace,
    mut params: CreateParams,
) -> Result<ProjectView, ToolError> {
    let Some(collection_id) = params.collection_id.take() else {
        let index = collections::read(workspace)?;
        let project = create(workspace, params)?;
        return Ok(ProjectView::of(project, &index));
    };
    validate_id(&params.project_id)?;
    let project_id = params.project_id.clone();
    let (project, collection) =
        collections::create_project(workspace, &collection_id, &project_id, || {
            create_reporting(workspace, params)
        })?;
    Ok(ProjectView {
        project,
        collection: Some(collection),
    })
}

/// List projects in ID order, optionally only one collection's or only
/// ungrouped ones. The filter applies before the limit.
fn list(workspace: &Workspace, params: ListParams) -> Result<Value, ToolError> {
    if params.limit == 0 {
        return Err(WsError::InvalidLimit.into());
    }
    if params.collection_id.is_some() && params.ungrouped {
        return Err(ToolError::Validation(
            "choose collection_id or ungrouped, not both".into(),
        ));
    }
    let index = collections::read(workspace)?;
    let members = params
        .collection_id
        .as_deref()
        .map(|id| collections::members_of(&index, id))
        .transpose()?
        .map(|members| {
            members
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>()
        });
    let mut projects = Vec::new();
    for id in ids(workspace)? {
        if projects.len() == params.limit {
            break;
        }
        let wanted = match &members {
            Some(members) => members.contains(&id),
            None => !params.ungrouped || index.membership(&id).is_none(),
        };
        if wanted {
            projects.push(ProjectView::of(get(workspace, &id)?, &index));
        }
    }
    Ok(json!({
        "requested_limit": params.limit,
        "returned": projects.len(),
        "projects": projects,
        "limit_reached": projects.len() == params.limit,
    }))
}

fn existing_project(
    workspace: &Workspace,
    requested: &Project,
) -> Result<Option<Project>, ToolError> {
    match get(workspace, &requested.project_id) {
        Ok(existing)
            if existing.name == requested.name
                && existing.description == requested.description =>
        {
            Ok(Some(existing))
        }
        Ok(_) => Err(ToolError::Validation("project_id already exists with different metadata; use catalog.get or choose another identifier".into())),
        Err(ToolError::Workspace(WsError::NotFound(_))) => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn dispatch(workspace: &Workspace, request: ProjectRequest) -> Result<Value, ToolError> {
    match request {
        ProjectRequest::FamilyPut(params) => {
            Ok(serde_json::to_value(families::put(workspace, *params)?)?)
        }
        ProjectRequest::Family(params) => {
            Ok(serde_json::to_value(families::get(workspace, &params)?)?)
        }
        ProjectRequest::Families(params) => {
            Ok(serde_json::to_value(families::list(workspace, &params)?)?)
        }
        ProjectRequest::FamilySelect(params) => {
            Ok(serde_json::to_value(families::select(workspace, &params)?)?)
        }
        ProjectRequest::Revise(params) => revisions::revise(workspace, params),
        ProjectRequest::Revision(params) => revisions::read(workspace, params),
        ProjectRequest::ExportBlender(_) => Err(ToolError::Validation(
            "native export requires the Blender command dispatcher".into(),
        )),
        ProjectRequest::Cover(_) => Err(ToolError::Validation(
            "cover selection requires the OpenSCAD renderer".into(),
        )),
        ProjectRequest::Reindex(_) => Err(ToolError::Validation(
            "reindexing requires the server's project index".into(),
        )),
        ProjectRequest::Update(params) => {
            // Read first, so an unreadable collections file refuses the
            // update instead of failing after it was saved.
            let index = collections::read(workspace)?;
            let project = update(workspace, params)?;
            Ok(serde_json::to_value(ProjectView::of(project, &index))?)
        }
        ProjectRequest::ExportFiles(params) => Ok(serde_json::to_value(export::export_files(
            workspace, params,
        )?)?),
        ProjectRequest::Create(params) => Ok(serde_json::to_value(create_in_collection(
            workspace, params,
        )?)?),
        ProjectRequest::Get(params) => {
            let project = get(workspace, &params.project_id)?;
            let index = collections::read(workspace)?;
            Ok(serde_json::to_value(ProjectView::of(project, &index))?)
        }
        ProjectRequest::Resolve(params) => Ok(
            json!({"project_id":params.project_id,"path":resolve(workspace, &params.project_id, &params.path)?}),
        ),
        ProjectRequest::List(params) => list(workspace, params),
        ProjectRequest::Files(params) => {
            if params.limit == 0 {
                return Err(WsError::InvalidLimit.into());
            }
            let project = get(workspace, &params.project_id)?;
            let entries = match workspace.list_artifacts(&project.root, params.limit) {
                Ok(entries) => entries,
                Err(WsError::NotFound(_)) => Vec::new(),
                Err(error) => return Err(error.into()),
            };
            Ok(
                json!({"project_id":project.project_id,"requested_limit":params.limit,"returned":entries.len(),"limit_reached":entries.len() == params.limit,"entries":entries}),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_pages_report_counts_for_defaults_and_large_requests() {
        let root = tempfile::tempdir().unwrap();
        let workspace = Workspace::open(Some(root.path()), None).unwrap();
        for index in 0..1101 {
            create(
                &workspace,
                CreateParams {
                    project_id: format!("project-{index}"),
                    name: format!("Project {index}"),
                    description: String::new(),
                    adopt_existing: false,
                    collection_id: None,
                },
            )
            .unwrap();
            workspace
                .write_artifact(
                    &format!("projects/project-0/file-{index}.stl"),
                    b"fixture",
                    false,
                )
                .unwrap();
        }
        for (requested, returned) in [(100, 100), (1500, 1101), (usize::MAX, 1101)] {
            for (request, collection) in [
                (
                    ProjectRequest::List(ListParams {
                        limit: requested,
                        collection_id: None,
                        ungrouped: false,
                    }),
                    "projects",
                ),
                (
                    ProjectRequest::Files(FilesParams {
                        project_id: "project-0".into(),
                        limit: requested,
                    }),
                    "entries",
                ),
            ] {
                let output = dispatch(&workspace, request).unwrap();
                assert_eq!(output["requested_limit"], requested);
                assert_eq!(output["returned"], returned);
                assert_eq!(output[collection].as_array().unwrap().len(), returned);
                assert_eq!(output["limit_reached"], returned == requested);
            }
        }
        assert_eq!(
            serde_json::from_value::<ListParams>(json!({}))
                .unwrap()
                .limit,
            100
        );
        assert_eq!(
            serde_json::from_value::<FilesParams>(json!({"project_id":"project-0"}))
                .unwrap()
                .limit,
            100
        );
        for request in [
            ProjectRequest::List(ListParams {
                limit: 0,
                collection_id: None,
                ungrouped: false,
            }),
            ProjectRequest::Files(FilesParams {
                project_id: "project-0".into(),
                limit: 0,
            }),
        ] {
            assert_eq!(
                dispatch(&workspace, request).unwrap_err().code(),
                "invalid_limit"
            );
        }
    }

    #[test]
    fn long_project_names_and_descriptions_reach_filesystem_storage() {
        let root = tempfile::tempdir().unwrap();
        let workspace = Workspace::open(Some(root.path()), None).unwrap();
        let params = CreateParams {
            project_id: "p".repeat(65),
            name: "n".repeat(257),
            description: "d".repeat(4097),
            adopt_existing: false,
            collection_id: None,
        };
        let created = create(&workspace, params.clone()).unwrap();
        assert_eq!(get(&workspace, &params.project_id).unwrap(), created);
    }

    #[test]
    fn projects_survive_reopen_and_resolve_distinct_backend_paths() {
        let root = tempfile::tempdir().unwrap();
        let workspace = Workspace::open(Some(root.path()), None).unwrap();
        for id in ["sensor", "housing"] {
            let params = CreateParams {
                project_id: id.into(),
                name: id.into(),
                description: String::new(),
                adopt_existing: false,
                collection_id: None,
            };
            let project = create(&workspace, params.clone()).unwrap();
            assert_eq!(create(&workspace, params).unwrap(), project);
            let path = resolve(&workspace, id, "source/design.scad").unwrap();
            workspace
                .write_artifact(&path, id.as_bytes(), false)
                .unwrap();
        }
        drop(workspace);
        let workspace = Workspace::open(Some(root.path()), None).unwrap();
        assert_eq!(get(&workspace, "sensor").unwrap().root, "projects/sensor");
        assert_eq!(
            workspace
                .read_artifact(&resolve(&workspace, "housing", "source/design.scad").unwrap())
                .unwrap()
                .1,
            b"housing"
        );
        let files = dispatch(
            &workspace,
            ProjectRequest::Files(FilesParams {
                project_id: "sensor".into(),
                limit: 100,
            }),
        )
        .unwrap();
        assert_eq!(
            files["entries"][0]["path"],
            "projects/sensor/source/design.scad"
        );
        assert_eq!(
            dispatch(
                &workspace,
                ProjectRequest::List(ListParams {
                    limit: 100,
                    collection_id: None,
                    ungrouped: false
                })
            )
            .unwrap()["projects"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        for path in [
            "../housing/model.stl",
            "/model.stl",
            "nested/../../model.stl",
            "a\\b.stl",
        ] {
            assert!(resolve(&workspace, "sensor", path).is_err());
        }
        assert!(get(&workspace, "../sensor").is_err());
        assert!(
            workspace
                .write_artifact(".printable/projects/sensor.json", b"{}", true)
                .is_err()
        );
        assert!(
            create(
                &workspace,
                CreateParams {
                    project_id: "sensor".into(),
                    name: "different".into(),
                    description: String::new(),
                    adopt_existing: false,
                    collection_id: None,
                }
            )
            .is_err()
        );
    }
}

#[cfg(test)]
mod adoption_tests {
    use super::*;

    #[test]
    fn legacy_files_require_explicit_adoption_and_remain_intact() {
        let root = tempfile::tempdir().unwrap();
        let workspace = Workspace::open(Some(root.path()), None).unwrap();
        let path = "projects/sensor/source/design.scad";
        workspace.write_artifact(path, b"cube(10);", false).unwrap();
        let mut params = CreateParams {
            project_id: "sensor".into(),
            name: "Sensor".into(),
            description: String::new(),
            adopt_existing: false,
            collection_id: None,
        };
        assert!(create(&workspace, params.clone()).is_err());
        assert!(get(&workspace, "sensor").is_err());
        assert_eq!(workspace.read_artifact(path).unwrap().1, b"cube(10);");
        params.adopt_existing = true;
        let project = create(&workspace, params.clone()).unwrap();
        params.adopt_existing = false;
        assert_eq!(create(&workspace, params).unwrap(), project);
        assert_eq!(workspace.read_artifact(path).unwrap().1, b"cube(10);");
        assert!(
            !workspace
                .create_public_directory("projects/sensor")
                .unwrap()
        );
        assert!(
            workspace
                .create_public_directory(".printable/other")
                .is_err()
        );
        std::os::unix::fs::symlink(root.path(), root.path().join("alias")).unwrap();
        assert!(workspace.create_public_directory("alias").is_err());
    }
}

#[cfg(test)]
mod record_tests {
    use super::*;

    fn legacy(workspace: &Workspace) {
        workspace
            .write_reserved_artifact(
                ".printable/projects/bracket.json",
                br#"{"format_version":1,"project_id":"bracket","name":"Bracket","description":"Old","root":"projects/bracket"}"#,
                false,
            )
            .unwrap();
    }

    fn update(version: u64, description: Option<&str>, tags: Option<&[&str]>) -> ProjectRequest {
        ProjectRequest::Update(UpdateParams {
            project_id: "bracket".into(),
            expected_record_version: version,
            description: description.map(str::to_owned),
            tags: tags.map(|tags| tags.iter().map(|tag| (*tag).to_owned()).collect()),
        })
    }

    #[test]
    fn version_1_records_report_estimates_and_upgrade_on_their_first_edit() {
        let root = tempfile::tempdir().unwrap();
        let workspace = Workspace::open(Some(root.path()), None).unwrap();
        legacy(&workspace);
        let read = get(&workspace, "bracket").unwrap();
        assert_eq!((read.format_version, read.record_version), (1, 0));
        assert!(read.created_estimated && read.created_unix_ms.is_some());
        let stored = std::fs::read(root.path().join(".printable/projects/bracket.json")).unwrap();
        assert!(!String::from_utf8(stored).unwrap().contains("created"));
        let edited = dispatch(
            &workspace,
            update(0, None, Some(&[" desk ", "Desk", "storage"])),
        )
        .unwrap();
        assert_eq!(edited["format_version"], 2);
        assert_eq!(edited["record_version"], 1);
        assert_eq!(edited["created_estimated"], true);
        assert_eq!(edited["created_unix_ms"], json!(read.created_unix_ms));
        assert_eq!(edited["tags"], json!(["desk", "storage"]));
        assert_eq!(edited["description"], "Old");
        // The update response is the stored record and the project's collection.
        let mut stored = serde_json::to_value(get(&workspace, "bracket").unwrap()).unwrap();
        stored["collection"] = Value::Null;
        assert_eq!(stored, edited);
    }

    #[test]
    fn stale_busy_empty_and_invalid_edits_are_refused_without_writing() {
        let root = tempfile::tempdir().unwrap();
        let workspace = Workspace::open(Some(root.path()), None).unwrap();
        legacy(&workspace);
        dispatch(&workspace, update(0, Some("New"), None)).unwrap();
        let before = get(&workspace, "bracket").unwrap();
        let stale = dispatch(&workspace, update(0, Some("Other"), None)).unwrap_err();
        assert!(stale.to_string().contains("record changed"), "{stale}");
        let held = workspace
            .try_lock_reserved(".printable/projects/bracket.lock")
            .unwrap();
        let busy = dispatch(&workspace, update(1, Some("Other"), None)).unwrap_err();
        assert!(busy.to_string().contains("busy"), "{busy}");
        drop(held);
        for request in [
            update(1, None, None),
            update(1, None, Some(&[""])),
            update(1, None, Some(&["bad\ntag"])),
            update(1, None, Some(&[&"x".repeat(65)])),
        ] {
            assert!(dispatch(&workspace, request).is_err());
        }
        let too_many: Vec<String> = (0..33).map(|index| format!("tag-{index}")).collect();
        let too_many: Vec<&str> = too_many.iter().map(String::as_str).collect();
        assert!(dispatch(&workspace, update(1, None, Some(&too_many))).is_err());
        assert_eq!(get(&workspace, "bracket").unwrap(), before);
    }

    #[test]
    fn new_projects_start_at_version_2_and_repeat_creation_returns_them() {
        let root = tempfile::tempdir().unwrap();
        let workspace = Workspace::open(Some(root.path()), None).unwrap();
        let params = CreateParams {
            project_id: "desk".into(),
            name: "Desk".into(),
            description: "Organizer".into(),
            adopt_existing: false,
            collection_id: None,
        };
        let created = create(&workspace, params.clone()).unwrap();
        assert_eq!((created.format_version, created.record_version), (2, 1));
        assert!(!created.created_estimated);
        assert_eq!(created.created_unix_ms, created.updated_unix_ms);
        assert_eq!(create(&workspace, params).unwrap(), created);
    }
}

#[cfg(test)]
mod tag_tests {
    use super::*;

    #[test]
    fn duplicates_merge_and_oversized_lists_are_refused_early() {
        let copies = vec!["Desk".to_owned(); MAX_TAGS * 4];
        assert_eq!(normalize_tags(copies).unwrap(), ["Desk"]);
        let flood: Vec<String> = (0..=MAX_TAGS * 4)
            .map(|index| format!("t{index}"))
            .collect();
        assert!(normalize_tags(flood).is_err());
        let distinct: Vec<String> = (0..=MAX_TAGS).map(|index| format!("t{index}")).collect();
        assert!(normalize_tags(distinct).is_err());
    }
}
