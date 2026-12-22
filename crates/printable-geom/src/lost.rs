//! Which of a mesh's surface a rebuilt solid no longer has.
//!
//! The source surface is recorded as the cells of a coarse grid it passes
//! through. After the rebuild, a cell is lost when no cell next to it holds
//! the solid's surface and it lies outside the solid, so surface buried in
//! the solid is not counted. Lost cells that touch one another form a
//! piece. One piece with enough surface to be a part of the object makes the
//! solid incomplete; a long piece with little surface may be a thin part or
//! debris, so it is only pointed out.

use serde::{Deserialize, Serialize};

type Point = [f64; 3];

/// Cells along the mesh's longest side.
const CELLS: f64 = 128.0;
/// Empty cells around the mesh. Rounding can put the solid's surface one cell
/// out and the cells next to it another, which still leaves the outermost
/// cells free to connect the outside.
const MARGIN: usize = 3;
/// A lost piece is a part of the object from this share of its surface: a
/// compact part a tenth as long as the object has about 0.1 x 0.1 of it.
const PIECE_SHARE: f64 = 0.01;
/// Losing this much of the surface matters however small the pieces are.
const SURFACE_SHARE: f64 = 0.2;
/// A smaller lost piece is pointed out from this share of the longest side
/// when it touches surface the solid still has.
const JOINED_SHARE: f64 = 0.05;
/// A smaller lost piece apart from the solid is pointed out from this share.
const SEPARATE_SHARE: f64 = 0.1;

/// Surface of the source that the solid does not have; `message` says whether
/// the solid is incomplete or may lack a small part.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LostSurface {
    /// The share of the source's surface with no solid near it.
    pub surface_share: f64,
    /// The longest side of the largest missing region, in source millimetres.
    pub largest_region_mm: f64,
    /// The source's longest side, to compare the region with.
    pub source_longest_side_mm: f64,
    pub message: String,
}

/// The grid cells a surface passes through.
pub(crate) struct SurfaceCells {
    low: Point,
    cell: f64,
    size: [usize; 3],
    filled: Vec<bool>,
}

impl SurfaceCells {
    pub(crate) fn new(vertices: &[Point], triangles: &[[u32; 3]]) -> Self {
        let (mut low, mut high) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
        for vertex in triangles.iter().flatten().map(|&i| vertices[i as usize]) {
            for axis in 0..3 {
                low[axis] = low[axis].min(vertex[axis]);
                high[axis] = high[axis].max(vertex[axis]);
            }
        }
        let extent = (0..3)
            .map(|axis| high[axis] - low[axis])
            .fold(0.0, f64::max);
        let cell = (extent / CELLS).max(f64::MIN_POSITIVE);
        let size = [0, 1, 2]
            .map(|axis| ((high[axis] - low[axis]) / cell).floor() as usize + 1 + 2 * MARGIN);
        let mut cells = Self {
            low: low.map(|value| value - MARGIN as f64 * cell),
            cell,
            size,
            filled: Vec::new(),
        };
        cells.filled = cells.passed(triangles.iter().map(|t| t.map(|i| vertices[i as usize])));
        cells
    }

    /// The cells the triangles pass through, from points at most half a cell
    /// apart on each. Points outside the grid are skipped.
    fn passed(&self, triangles: impl Iterator<Item = [Point; 3]>) -> Vec<bool> {
        let mut filled = vec![false; self.size.iter().product()];
        for [a, b, c] in triangles {
            let length =
                |p: Point, q: Point| (0..3).map(|k| (p[k] - q[k]).powi(2)).sum::<f64>().sqrt();
            let steps = |length: f64| (length / (0.5 * self.cell)).ceil().max(1.0) as usize;
            // Rows parallel to the shortest side, so that a long thin
            // triangle takes few points across.
            let [a, b, c] = [[a, b, c], [b, c, a], [c, a, b]]
                .into_iter()
                .min_by(|s, t| length(s[1], s[2]).total_cmp(&length(t[1], t[2])))
                .unwrap_or([a, b, c]);
            let rows = steps(length(a, b).max(length(a, c)));
            for i in 0..=rows {
                let along = i as f64 / rows as f64;
                let across = steps(along * length(b, c));
                for j in 0..=across {
                    let v = along * j as f64 / across as f64;
                    let u = along - v;
                    let point = [0, 1, 2].map(|k| a[k] + u * (b[k] - a[k]) + v * (c[k] - a[k]));
                    let at = [0, 1, 2].map(|k| (point[k] - self.low[k]) / self.cell);
                    if (0..3).all(|k| at[k] >= 0.0 && at[k] < self.size[k] as f64) {
                        filled[self.index(at.map(|value| value as usize))] = true;
                    }
                }
            }
        }
        filled
    }

    fn index(&self, [x, y, z]: [usize; 3]) -> usize {
        (z * self.size[1] + y) * self.size[0] + x
    }

    /// The cells touching cell `index` at a face, edge or corner.
    fn around(&self, index: usize) -> impl Iterator<Item = usize> + '_ {
        let position = self.position(index);
        (0..27).filter(|&step| step != 13).filter_map(move |step| {
            let offsets = [step % 3, step / 3 % 3, step / 9];
            let mut next = [0; 3];
            for axis in 0..3 {
                next[axis] = (position[axis] + offsets[axis])
                    .checked_sub(1)
                    .filter(|&value| value < self.size[axis])?;
            }
            Some(self.index(next))
        })
    }

    fn position(&self, index: usize) -> [usize; 3] {
        [
            index % self.size[0],
            index / self.size[0] % self.size[1],
            index / (self.size[0] * self.size[1]),
        ]
    }

    /// What `solid`, in the same place and scale, lacks of this surface, when
    /// it is more than debris.
    pub(crate) fn lost_from(&self, solid: &manifold_csg::Manifold) -> Option<LostSurface> {
        let (flat, properties, indices) = solid.to_mesh_f64();
        let mut near = vec![false; self.filled.len()];
        let kept = self.passed(indices.chunks_exact(3).map(|corners| {
            [0, 1, 2].map(|corner| {
                let start = corners[corner] as usize * properties;
                [flat[start], flat[start + 1], flat[start + 2]]
            })
        }));
        for index in (0..kept.len()).filter(|&index| kept[index]) {
            near[index] = true;
            for next in self.around(index) {
                near[next] = true;
            }
        }
        let is_far = |index: usize| self.filled[index] && !near[index];
        let mut open = Vec::new();
        let mut seen = vec![false; near.len()];
        let (mut lost, mut most, mut longest, mut longest_joined) = (0, 0, 0.0f64, 0.0f64);
        for start in 0..near.len() {
            if seen[start] || !is_far(start) {
                continue;
            }
            let (mut low, mut high) = ([usize::MAX; 3], [0; 3]);
            let (mut joined, mut count) = (false, 0);
            seen[start] = true;
            open.push(start);
            while let Some(index) = open.pop() {
                count += 1;
                let position = self.position(index);
                for axis in 0..3 {
                    low[axis] = low[axis].min(position[axis]);
                    high[axis] = high[axis].max(position[axis]);
                }
                for next in self.around(index) {
                    if !is_far(next) {
                        joined |= self.filled[next];
                    } else if !seen[next] {
                        seen[next] = true;
                        open.push(next);
                    }
                }
            }
            // The solid's surface crosses no region, so one point tells whether
            // the whole region is buried in it: a line from there out of the
            // grid then crosses the surface an odd number of times.
            let position = self.position(start);
            let from = [0, 1, 2].map(|k| self.low[k] + (position[k] as f64 + 0.5) * self.cell);
            if solid.ray_cast(from, [self.low[0], from[1], from[2]]).len() % 2 == 1 {
                continue;
            }
            lost += count;
            most = most.max(count);
            let cells = (0..3).map(|axis| high[axis] - low[axis] + 1).max();
            let length = cells.unwrap_or(0) as f64 / CELLS;
            longest = longest.max(length);
            if joined {
                longest_joined = longest_joined.max(length);
            }
        }
        let surface = self.filled.iter().filter(|filled| **filled).count().max(1) as f64;
        let share = lost as f64 / surface;
        let incomplete = most as f64 >= PIECE_SHARE * surface || share >= SURFACE_SHARE;
        if !incomplete && longest_joined < JOINED_SHARE && longest < SEPARATE_SHARE {
            return None;
        }
        let extent = self.cell * CELLS;
        Some(LostSurface {
            surface_share: share,
            largest_region_mm: longest * extent,
            source_longest_side_mm: extent,
            message: if incomplete {
                format!(
                    "This solid is incomplete: about {:.0}% of the source's surface is missing, including a region {:.0}% as long as the whole source. Compare it with the source before printing.",
                    100.0 * share,
                    100.0 * longest,
                )
            } else {
                format!(
                    "A small part may be missing, up to {:.0}% as long as the whole source. Compare thin parts such as handles, legs and spokes with the source.",
                    100.0 * longest,
                )
            },
        })
    }
}
