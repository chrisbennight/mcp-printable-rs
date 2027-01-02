//! The `photo` workflow: estimates from a workspace photograph, made by the
//! photograph worker.

use super::*;

/// Estimate relative depth, and optionally surface normals, for a workspace
/// photograph with Marigold V2.
pub(super) async fn depth(
    workspace: Arc<Workspace>,
    settings: &Settings,
    request: crate::recon::DepthRequest,
) -> Result<Value, ToolError> {
    request.validate()?;
    let client = settings
        .recon
        .as_ref()
        .ok_or_else(|| ToolError::Validation("the photograph worker is not configured".into()))?;
    workspace.stat_artifact(&request.image)?;
    validate_scad_destination(&workspace, &request.depth_path, ".png", request.overwrite)?;
    if let Some(normals) = &request.normals_path {
        validate_scad_destination(&workspace, normals, ".png", request.overwrite)?;
        if workspace.resolve(normals, false)? == workspace.resolve(&request.depth_path, false)? {
            return Err(ToolError::Validation(
                "normals_path and depth_path name the same file".into(),
            ));
        }
    }
    client.estimate_depth(&request).await
}

/// Generate the 3D shape of the object in a workspace photograph with
/// the selected generator, written as a binary STL.
pub(super) async fn object(
    workspace: Arc<Workspace>,
    settings: &Settings,
    request: crate::recon::ObjectRequest,
) -> Result<Value, ToolError> {
    request.validate()?;
    let client = settings
        .recon
        .as_ref()
        .ok_or_else(|| ToolError::Validation("the photograph worker is not configured".into()))?;
    if !client.object_models().contains(&request.model) {
        let model = serde_json::to_value(request.model)?;
        return Err(ToolError::Reconstruction {
            code: "unavailable",
            message: format!(
                "`object` with model {model} is unavailable: the photograph worker has not \
                 reported that model ready; `status` lists the ready ones in object.models"
            ),
        });
    }
    workspace.stat_artifact(&request.image)?;
    validate_scad_destination(&workspace, &request.mesh_path, ".stl", request.overwrite)?;
    client.generate_object(&request).await
}

/// Return the cached analysis of a workspace photograph, or start a retained
/// job that makes it with the photograph geometry models.
pub(super) async fn analyze(
    workspace: Arc<Workspace>,
    settings: &Settings,
    request: crate::recon::AnalyzeRequest,
) -> Result<Value, ToolError> {
    request.validate()?;
    let client = settings
        .recon
        .as_ref()
        .ok_or_else(|| ToolError::Validation("the photograph worker is not configured".into()))?;
    workspace.stat_artifact(&request.image)?;
    client.analyze(&request).await
}

/// The client of the CPU planner for Image to 3D.
pub(super) fn planner(settings: &Settings) -> Result<&crate::recon::ReconClient, ToolError> {
    settings
        .recon
        .as_deref()
        .filter(|client| client.can_plan_image())
        .ok_or_else(|| ToolError::Reconstruction {
            code: "unavailable",
            message: "Image to 3D needs the CPU planner and photograph job history".into(),
        })
}

pub(super) async fn job_status(
    settings: &Settings,
    request: crate::recon::PhotoJobRequest,
) -> Result<Value, ToolError> {
    let client = settings
        .recon
        .as_ref()
        .ok_or_else(|| ToolError::Validation("the photograph worker is not configured".into()))?;
    client.photo_job_status(&request).await
}

pub(super) async fn job_list(
    settings: &Settings,
    request: crate::recon::PhotoJobListRequest,
) -> Result<Value, ToolError> {
    let client = settings
        .recon
        .as_ref()
        .ok_or_else(|| ToolError::Validation("the photograph worker is not configured".into()))?;
    client.list_photo_jobs(&request).await
}

pub(super) async fn job_cancel(
    settings: &Settings,
    request: crate::recon::PhotoJobRequest,
) -> Result<Value, ToolError> {
    let client = settings
        .recon
        .as_ref()
        .ok_or_else(|| ToolError::Validation("the photograph worker is not configured".into()))?;
    client.cancel_photo_job(&request).await
}
