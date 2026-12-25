//! Each filament's nozzle, read from the spool loaded on a printer.

use super::{PrinterService, observations::now_ms};
use crate::{error::ToolError, nozzle::Nozzle, slicing::SliceRequest};

/// Fill the nozzles of a preparation that names loaded trays. The slicer then
/// treats them as the caller's choice; nothing here falls back to automatic.
pub(crate) async fn fill_loaded_nozzles(
    printers: Option<&PrinterService>,
    request: &mut SliceRequest,
) -> Result<(), ToolError> {
    let SliceRequest::Prepare(params) = request else {
        return Ok(());
    };
    let Some(loaded_on) = &mut params.loaded_on else {
        return Ok(());
    };
    let refuse = |reason: String| ToolError::Validation(format!("loaded_on: {reason}"));
    let manual = "set nozzle on each filament instead";
    let printers = printers
        .ok_or_else(|| refuse(format!("printer integration is not configured; {manual}")))?;
    if loaded_on.ams_mapping.len() != params.filaments.len() {
        return Err(refuse("ams_mapping needs one tray ID per filament".into()));
    }
    let loaded = printers
        .loaded_materials(loaded_on.printer_id, true)
        .await?;
    if !loaded.status.connected {
        return Err(refuse(format!("the printer is disconnected; {manual}")));
    }
    // With a switch installed a tray can feed either nozzle, and a side reported
    // before it was added may still be listed.
    let switch = loaded.status.fila_switch.as_ref();
    if switch.is_some_and(|switch| switch.installed == Some(true)) {
        return Err(refuse(format!(
            "a filament track switch is installed; {manual}"
        )));
    }
    for (filament, &tray) in params.filaments.iter_mut().zip(&loaded_on.ams_mapping) {
        let material = loaded
            .materials
            .iter()
            .find(|material| {
                material.mapping_id.map(i64::from) == Some(tray.into())
                    && material.material_type.is_some()
            })
            .ok_or_else(|| refuse(format!("no spool is reported in tray {tray}")))?;
        let nozzle = material
            .detail
            .as_ref()
            .and_then(|detail| detail.extruder)
            .and_then(Nozzle::from_bambuddy)
            .ok_or_else(|| {
                refuse(format!(
                    "the printer does not report which nozzle tray {tray} feeds; {manual}"
                ))
            })?;
        if filament.nozzle.is_some_and(|chosen| chosen != nozzle) {
            return Err(refuse(format!(
                "tray {tray} feeds the {} nozzle, not the one requested",
                nozzle.name()
            )));
        }
        filament.nozzle = Some(nozzle);
    }
    loaded_on.read_at_unix_ms = Some(now_ms());
    Ok(())
}
