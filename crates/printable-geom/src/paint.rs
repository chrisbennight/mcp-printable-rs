//! Named parts of a head carried over to the finished bust's triangles, so
//! that each part can be printed in its own filament.

use std::collections::HashMap;

use parry3d_f64::math::Vector;
use parry3d_f64::query::PointQueryWithLocation;
use parry3d_f64::shape::TriMesh;
use serde::{Deserialize, Serialize};

use crate::{GeometryError, TriangleMesh, limit};

/// A patch of one part smaller than this is joined to its neighbour: it would
/// cost filament changes and hardly show.
const SMALLEST_PATCH_MM2: f64 = 1.0;
/// Rounds of evening out the borders between parts.
const BORDER_ROUNDS: usize = 6;

/// The part of the head at each vertex, and below the head.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeadParts {
    /// One label for each of the request's vertices.
    pub vertices: Vec<u8>,
    /// The label for a body and plinth.
    pub base: u8,
}

/// What each part covers on the finished bust.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PartsReport {
    pub parts: Vec<PartArea>,
    /// The label of each of the bust's triangles, in order.
    #[serde(skip)]
    pub triangles: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PartArea {
    pub label: u8,
    pub area_mm2: f64,
    /// Separate patches of the surface.
    pub patches: usize,
}

/// Label each triangle of `mesh` with the part of the nearest point of the
/// head, whose `vertices` are placed on the bust, or with the base's label
/// where it lies below `neck`. Borders are evened out and tiny patches joined
/// to their neighbours.
pub(crate) fn label(
    mesh: &TriangleMesh,
    vertices: &[[f64; 3]],
    triangles: &[[u32; 3]],
    parts: &HeadParts,
    neck: f64,
) -> Result<PartsReport, GeometryError> {
    let head = TriMesh::new(
        vertices.iter().map(|&vertex| vertex.into()).collect(),
        triangles.to_vec(),
    )
    .map_err(|error| GeometryError::Kernel(format!("the head surface is invalid: {error}")))?;
    let mut labels = Vec::with_capacity(mesh.triangles.len());
    let mut areas = Vec::with_capacity(mesh.triangles.len());
    for triangle in &mesh.triangles {
        limit::check()?;
        let [a, b, c] = triangle.map(|index| Vector::from(mesh.vertices[index as usize]));
        areas.push((b - a).cross(c - a).length() / 2.0);
        let centre = (a + b + c) / 3.0;
        if centre.z < neck {
            labels.push(parts.base);
            continue;
        }
        let (_, (face, place)) = head.project_local_point_and_get_location(centre, false);
        let weights = place.barycentric_coordinates().unwrap_or([1.0, 0.0, 0.0]);
        let corners = triangles[face as usize].map(|index| parts.vertices[index as usize]);
        let share = |label: u8| -> f64 {
            corners
                .iter()
                .zip(weights)
                .filter(|(corner, _)| **corner == label)
                .map(|(_, weight)| weight)
                .sum()
        };
        labels.push(
            corners
                .into_iter()
                .max_by(|&a, &b| share(a).total_cmp(&share(b)))
                .expect("a triangle has corners"),
        );
    }
    let neighbours = neighbours(mesh);
    for _ in 0..BORDER_ROUNDS {
        limit::check()?;
        labels = labels
            .iter()
            .zip(&neighbours)
            .map(|(&label, around)| {
                let border = |other: u8| -> f64 {
                    let shared = around.iter().filter(|(at, _)| labels[*at] == other);
                    shared.map(|(_, length)| length).sum()
                };
                let whole: f64 = around.iter().map(|(_, length)| length).sum();
                around
                    .iter()
                    .map(|(at, _)| labels[*at])
                    .find(|&other| other != label && border(other) > 0.5 * whole)
                    .unwrap_or(label)
            })
            .collect();
    }
    // Joining patches only ever makes the others larger, so this ends.
    let mut patches = patches(&labels, &areas, &neighbours);
    loop {
        limit::check()?;
        let smallest = patches
            .iter()
            .filter(|patch| patch.area < SMALLEST_PATCH_MM2 && !patch.border.is_empty())
            .min_by(|a, b| a.area.total_cmp(&b.area));
        let Some(patch) = smallest else { break };
        let (&into, _) = patch
            .border
            .iter()
            .max_by(|a, b| a.1.total_cmp(b.1).then(b.0.cmp(a.0)))
            .expect("the patch has a border");
        for &triangle in &patch.triangles {
            labels[triangle] = into;
        }
        patches = self::patches(&labels, &areas, &neighbours);
    }
    let mut found: Vec<u8> = labels.clone();
    found.sort_unstable();
    found.dedup();
    let parts = found
        .into_iter()
        .map(|label| {
            let mine = patches.iter().filter(|patch| patch.label == label);
            PartArea {
                label,
                area_mm2: mine.clone().map(|patch| patch.area).sum(),
                patches: mine.count(),
            }
        })
        .collect();
    Ok(PartsReport {
        parts,
        triangles: labels,
    })
}

/// The triangles that share an edge with each triangle, and its length.
fn neighbours(mesh: &TriangleMesh) -> Vec<Vec<(usize, f64)>> {
    let mut open: HashMap<(u32, u32), usize> = HashMap::with_capacity(mesh.triangles.len());
    let mut neighbours = vec![Vec::with_capacity(3); mesh.triangles.len()];
    for (index, &[a, b, c]) in mesh.triangles.iter().enumerate() {
        for (from, to) in [(a, b), (b, c), (c, a)] {
            let Some(other) = open.remove(&(to, from)) else {
                open.insert((from, to), index);
                continue;
            };
            let [p, q] = [from, to].map(|at| Vector::from(mesh.vertices[at as usize]));
            let length = (q - p).length();
            neighbours[index].push((other, length));
            neighbours[other].push((index, length));
        }
    }
    neighbours
}

struct Patch {
    label: u8,
    area: f64,
    triangles: Vec<usize>,
    /// The length shared with each neighbouring label.
    border: HashMap<u8, f64>,
}

fn patches(labels: &[u8], areas: &[f64], neighbours: &[Vec<(usize, f64)>]) -> Vec<Patch> {
    let mut seen = vec![false; labels.len()];
    let mut patches = Vec::new();
    for start in 0..labels.len() {
        if std::mem::replace(&mut seen[start], true) {
            continue;
        }
        let mut patch = Patch {
            label: labels[start],
            area: 0.0,
            triangles: vec![start],
            border: HashMap::new(),
        };
        let mut next = 0;
        while let Some(&at) = patch.triangles.get(next) {
            next += 1;
            patch.area += areas[at];
            for &(other, length) in &neighbours[at] {
                if labels[other] != patch.label {
                    *patch.border.entry(labels[other]).or_default() += length;
                } else if !std::mem::replace(&mut seen[other], true) {
                    patch.triangles.push(other);
                }
            }
        }
        patches.push(patch);
    }
    patches
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A flat square of `count` by `count` cells, two triangles each.
    fn sheet(count: u32, cell: f64) -> TriangleMesh {
        let row = count + 1;
        TriangleMesh {
            vertices: (0..row * row)
                .map(|at| [f64::from(at % row) * cell, f64::from(at / row) * cell, 0.0])
                .collect(),
            triangles: (0..count * count)
                .map(|cell| cell / count * row + cell % count)
                .flat_map(|at| [[at, at + 1, at + row + 1], [at, at + row + 1, at + row]])
                .collect(),
        }
    }

    #[test]
    fn parts_follow_the_head_with_even_borders_and_no_specks() {
        let head = sheet(4, 5.0);
        // Label 1 holds the right half; label 2 one vertex in the left half.
        let mut parts = HeadParts {
            vertices: head
                .vertices
                .iter()
                .map(|point| (point[0] >= 10.0).into())
                .collect(),
            base: 3,
        };
        parts.vertices[11] = 2;
        let fine = sheet(40, 0.5);
        let report = label(&fine, &head.vertices, &head.triangles, &parts, -1.0).unwrap();
        let found: Vec<_> = report
            .parts
            .iter()
            .map(|part| (part.label, part.patches))
            .collect();
        assert_eq!(found, [(0, 1), (1, 1), (2, 1)]);
        let area: f64 = report.parts.iter().map(|part| part.area_mm2).sum();
        assert!((area - 400.0).abs() < 1e-6, "{area}");
        // The border lies halfway between the vertices it separates.
        assert!(
            (report.parts[1].area_mm2 - 250.0).abs() < 10.0,
            "{:?}",
            report.parts
        );

        // The same patch is a speck on a head a tenth of the size.
        let small = |mesh: &TriangleMesh| TriangleMesh {
            vertices: mesh
                .vertices
                .iter()
                .map(|point| point.map(|at| at / 10.0))
                .collect(),
            triangles: mesh.triangles.clone(),
        };
        let (fine, head) = (small(&fine), small(&head));
        let report = label(&fine, &head.vertices, &head.triangles, &parts, -1.0).unwrap();
        let found: Vec<_> = report.parts.iter().map(|part| part.label).collect();
        assert_eq!(found, [0, 1]);

        // Everything below the neck is the base.
        let report = label(&fine, &head.vertices, &head.triangles, &parts, 1.0).unwrap();
        assert_eq!(report.triangles, vec![3; fine.triangles.len()]);
    }
}
