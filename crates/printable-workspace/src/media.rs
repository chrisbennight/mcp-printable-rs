/// The media type of a file name by its extension, in any letter case, or
/// `application/octet-stream` when the extension is unknown or missing. The
/// explicit table prevents host MIME databases from changing tool output
/// across Linux and Darwin.
pub fn media_type_of(name: &str) -> &'static str {
    let suffix = name.rfind('.').map_or("", |dot| &name[dot..]);
    match suffix.to_ascii_lowercase().as_str() {
        ".bmp" => "image/bmp",
        ".csv" => "text/csv",
        ".dxf" => "image/vnd.dxf",
        ".gcode" | ".mtl" | ".txt" => "text/plain",
        ".glb" => "model/gltf-binary",
        ".cadmodel" => "application/zip",
        ".gltf" => "model/gltf+json",
        ".jpeg" | ".jpg" => "image/jpeg",
        ".json" => "application/json",
        ".mp4" => "video/mp4",
        ".obj" => "application/x-tgif",
        ".otf" => "font/otf",
        ".pdf" => "application/pdf",
        ".png" => "image/png",
        ".py" => "text/x-python",
        ".step" | ".stp" => "model/step",
        ".stl" => "model/stl",
        ".svg" => "image/svg+xml",
        ".tif" | ".tiff" => "image/tiff",
        ".ttf" => "font/ttf",
        ".webp" => "image/webp",
        ".zip" => "application/zip",
        _ => "application/octet-stream",
    }
}
