//! Which of a mesh's surface a rebuilt solid no longer has.
//!
//! The source surface is recorded as the cells of a coarse grid it passes
//! through. After the rebuild, a cell is lost when no cell next to it holds
//! the solid's surface and it lies outside the solid, so surface buried in
//! the solid is not counted. Lost cells that touch one another form a
//! region. A region that touches surface the solid still has was part of the
//! same object, such as a wheel whose spokes were too thin; one that does
//! not was separate, as generator debris is.

use serde::{Deserialize, Serialize};

type Point = [f64; 3];

/// Cells along the mesh's longest side.
const CELLS: f64 = 128.0;
/// Empty cells around the mesh. Rounding can put the solid's surface one cell
/// out and the cells next to it another, which still leaves the outermost
/// cells free to connect the outside.
const MARGIN: usize = 3;
/// A lost region joined to the kept solid matters when it is this share of
/// the mesh's longest side.
const JOINED_SHARE: f64 = 0.05;
/// A separate lost piece is taken for debris below this share.
const SEPARATE_SHARE: f64 = 0.1;
/// Losing this much of the surface matters however small the pieces are.
const SURFACE_SHARE: f64 = 0.2;

/// A major part of the source that the solid does not have.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LostSurface {
    /// The share of the source's surface with no solid near it.
    pub surface_share: f64,
    /// The longest side of the largest missing region, in source millimetres.
    pub largest_region_mm: f64,
    /// The source's longest side, to compare the region with.
    pub source_longest_side_mm: f64,
    /// Whether missing surface was joined to the kept solid, so that finer
    /// facets may keep it.
    pub finer_may_help: bool,
    /// The facet edge used, in source millimetres.
    pub source_edge_length_mm: f64,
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
    /// it is more than debris. `edge` is the facet edge the solid was built
    /// with.
    pub(crate) fn lost_from(
        &self,
        solid: &manifold_csg::Manifold,
        edge: f64,
    ) -> Option<LostSurface> {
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
        let (mut lost, mut largest, mut largest_joined) = (0usize, 0.0f64, 0.0f64);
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
            let cells = (0..3).map(|axis| high[axis] - low[axis] + 1).max();
            let length = cells.unwrap_or(0) as f64 / CELLS;
            largest = largest.max(length);
            if joined {
                largest_joined = largest_joined.max(length);
            }
        }
        let surface = self.filled.iter().filter(|filled| **filled).count();
        let share = lost as f64 / surface.max(1) as f64;
        if largest_joined < JOINED_SHARE && largest < SEPARATE_SHARE && share < SURFACE_SHARE {
            return None;
        }
        let finer_may_help = largest_joined >= JOINED_SHARE;
        let extent = self.cell * CELLS;
        Some(LostSurface {
            surface_share: share,
            largest_region_mm: largest * extent,
            source_longest_side_mm: extent,
            finer_may_help,
            source_edge_length_mm: edge,
            message: format!(
                "This solid is incomplete: about {:.0}% of the source's surface is missing, including a region {:.0}% as long as the whole source. Compare it with the source before printing.{}",
                100.0 * share,
                100.0 * largest,
                if finer_may_help {
                    " A smaller edge_length_mm may keep more."
                } else {
                    ""
                },
            ),
        })
    }
}
