//! Which nozzle prints each filament, read from OrcaSlicer's finished output.

use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufRead, BufReader},
    path::Path,
};

use serde_json::{Value, json};

use super::package;
use crate::{error::ToolError, nozzle::Nozzle};

/// The nozzles of the first `slots` filaments on every sliced plate. A caller's
/// choice must appear in each toolpath and in the package. Without one, a plate
/// whose map cannot be read is left out of the report.
pub(super) fn report(
    output: &Path,
    requested: Option<&[Nozzle]>,
    slots: usize,
    chosen_by: &str,
) -> Result<Option<Value>, ToolError> {
    let ignored = || {
        ToolError::Slice(
            "OrcaSlicer output does not use the requested nozzles; no sliced files were published"
                .into(),
        )
    };
    let mut plates = BTreeMap::new();
    for entry in std::fs::read_dir(output)? {
        let path = entry?.path();
        if path.extension().is_none_or(|x| x != "gcode") {
            continue;
        }
        let map = toolpath_map(&path, || true)?.and_then(|map| map.get(..slots).map(<[_]>::to_vec));
        if requested.is_some() && map.as_deref() != requested {
            return Err(ignored());
        }
        if let (Some(map), Some(name)) = (map, path.file_name()) {
            plates.insert(name.to_string_lossy().into_owned(), map);
        }
    }
    if let Some(requested) = requested {
        let maps = package::filament_maps(&output.join("model.gcode.3mf"))?;
        if maps.is_empty() || maps.iter().any(|map| map.get(..slots) != Some(requested)) {
            return Err(ignored());
        }
    }
    if plates.is_empty() {
        return Ok(None);
    }
    Ok(Some(if requested.is_some() {
        json!({"source":chosen_by,"plates":plates})
    } else {
        json!({"source":"orcaslicer","plates":plates,
            "note":"The request did not choose nozzles; these were not checked against a printer."})
    }))
}

/// The `filament_map` recorded in a toolpath's configuration block.
pub(super) fn toolpath_map(
    path: &Path,
    mut continue_work: impl FnMut() -> bool,
) -> Result<Option<Vec<Nozzle>>, ToolError> {
    let mut map = None;
    for line in BufReader::new(File::open(path)?).split(b'\n') {
        let line = line?;
        if !continue_work() {
            return Ok(None);
        }
        if line.trim_ascii_end() == b"; CONFIG_BLOCK_END" {
            break;
        }
        if let Some(value) = line.strip_prefix(b"; filament_map = ") {
            if map.is_some() {
                return Ok(None);
            }
            map = String::from_utf8_lossy(value)
                .split(',')
                .map(Nozzle::from_orca)
                .collect();
            if map.is_none() {
                return Ok(None);
            }
        }
    }
    Ok(map)
}
