//! A bust as a 3MF whose triangles carry Orca filament paint.

use std::fmt::Write as _;
use std::io::{Cursor, Write as _};

use printable_geom::TriangleMesh;
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

use crate::error::ToolError;

/// Filaments a triangle can be painted with.
pub(super) const FILAMENTS: std::ops::RangeInclusive<u8> = 1..=16;

const CONTENT_TYPES: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="model" ContentType="application/vnd.ms-package.3dmanufacturing-3dmodel+xml"/></Types>"#;
const RELATIONSHIPS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Target="/3D/3dmodel.model" Id="model" Type="http://schemas.microsoft.com/3dmanufacturing/2013/01/3dmodel"/></Relationships>"#;

/// Write `mesh` in millimetres, each triangle painted with its filament.
pub fn painted_3mf(mesh: &TriangleMesh, filaments: &[u8]) -> Result<Vec<u8>, ToolError> {
    let mut model = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<model unit=\"millimeter\" xmlns=\"http://schemas.microsoft.com/3dmanufacturing/core/2015/02\"><resources><object id=\"1\" type=\"model\"><mesh><vertices>",
    );
    for [x, y, z] in &mesh.vertices {
        let _ = write!(model, "<vertex x=\"{x}\" y=\"{y}\" z=\"{z}\"/>");
    }
    model.push_str("</vertices><triangles>");
    for ([a, b, c], &filament) in mesh.triangles.iter().zip(filaments) {
        let paint = paint_code(filament);
        let _ = write!(
            model,
            "<triangle v1=\"{a}\" v2=\"{b}\" v3=\"{c}\" paint_color=\"{paint}\"/>"
        );
    }
    model.push_str(
        "</triangles></mesh></object></resources><build><item objectid=\"1\"/></build></model>",
    );
    let mut archive = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    for (name, content) in [
        ("[Content_Types].xml", CONTENT_TYPES),
        ("_rels/.rels", RELATIONSHIPS),
        ("3D/3dmodel.model", &model),
    ] {
        archive.start_file(name, options).map_err(unwritable)?;
        archive.write_all(content.as_bytes())?;
    }
    Ok(archive.finish().map_err(unwritable)?.into_inner())
}

fn unwritable(error: zip::result::ZipError) -> ToolError {
    ToolError::Validation(format!("the painted 3MF could not be written: {error}"))
}

/// Orca's paint for a whole triangle: filaments 1 and 2 in the upper two bits
/// of one digit, and the rest as their distance from 3 before a `C`.
fn paint_code(filament: u8) -> String {
    match filament {
        1 | 2 => format!("{:X}", filament << 2),
        _ => format!("{:X}C", filament - 3),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filaments_use_orca_paint_codes() {
        let codes: Vec<_> = FILAMENTS.map(paint_code).collect();
        assert_eq!(codes[..6], ["4", "8", "0C", "1C", "2C", "3C"]);
        assert_eq!(codes[15], "DC");
    }
}
