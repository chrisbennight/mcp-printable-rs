//! XY arcs in the slicer's plan. The original instruction and its declared
//! endpoint are authoritative. Inconsistent centres are never rotated or fitted.
use super::{
    BTreeMap, MAX_PRINT_COORDINATE_MM, PlannedMove, ProcessingLimit, Serialize, ToolError, Value,
    json, slice_error,
};
use printable_geom::print_collision::MAX_ARC_ERROR_MM;
use std::f64::consts::{FRAC_PI_2, TAU};

// Millimetre coordinates and offsets are rounded separately in Orca output.
// Share the 0.01 mm centreline error budget between that rounding and the
// chord approximation, leaving a small margin for floating point arithmetic.
const RADIUS_TOLERANCE_MM: f64 = 0.005;
const SAGITTA_MM: f64 = MAX_ARC_ERROR_MM - RADIUS_TOLERANCE_MM - 0.0001;

// A compact command may generate thousands of moves. Reserve space in the
// slicer worker for the input paths, collision index and temporary geometry.
pub(super) const MAX_ARC_SEGMENTS: u64 = 1_000_000;

#[derive(Debug)]
pub(super) struct Arc {
    centre: [f64; 2],
    radius: f64,
    start: f64,
    sweep: f64,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Gap {
    Invalid(&'static str, Option<f64>),
    Unsupported,
    Uncertain(&'static str),
}

impl Gap {
    pub fn reason(self) -> &'static str {
        match self {
            Self::Invalid(reason, _) | Self::Uncertain(reason) => reason,
            Self::Unsupported => "unsupported_arc_form",
        }
    }
}

#[derive(Default, Serialize)]
pub(super) struct ArcAnalysis {
    pub planned: u64,
    pub segments: u64,
    invalid: u64,
    radius_mismatches: u64,
    prime_tower_radius_mismatches: u64,
    first_radius_mismatch: Option<Value>,
    first_prime_tower_radius_mismatch: Option<Value>,
    unsupported: u64,
    uncertain: u64,
    first_invalid: Option<Value>,
    first_unsupported: Option<Value>,
    first_uncertain: Option<Value>,
}

impl ArcAnalysis {
    pub fn skipped(&mut self, movement: &PlannedMove, command: &'static str, gap: Gap) {
        let (count, first) = match gap {
            Gap::Invalid(..) => (&mut self.invalid, &mut self.first_invalid),
            Gap::Unsupported => (&mut self.unsupported, &mut self.first_unsupported),
            Gap::Uncertain(_) => (&mut self.uncertain, &mut self.first_uncertain),
        };
        *count += 1;
        let example = || {
            let mut evidence = json!({"source_line":movement.source_line, "layer":movement.layer,
                "command":command, "reason":gap.reason()});
            if let Gap::Invalid(_, Some(delta)) = gap {
                evidence["radius_mismatch_mm"] = json!(delta);
            }
            evidence
        };
        first.get_or_insert_with(example);
        if let Gap::Invalid(_, Some(_)) = gap {
            self.radius_mismatches += 1;
            self.first_radius_mismatch.get_or_insert_with(example);
            if movement.role == super::PathRole::PrimeTower {
                self.prime_tower_radius_mismatches += 1;
                self.first_prime_tower_radius_mismatch
                    .get_or_insert_with(example);
            }
        }
    }
}

impl Arc {
    pub fn parse(
        from: [f64; 3],
        to: [f64; 3],
        words: &BTreeMap<u8, f64>,
        ccw: bool,
    ) -> Result<Self, Gap> {
        let direction = if ccw { 1. } else { -1. };
        let full = from[..2] == to[..2];
        let has_offsets = words.contains_key(&b'I') || words.contains_key(&b'J');
        let centre = if let Some(&r) = words.get(&b'R') {
            if full || has_offsets {
                return Err(Gap::Unsupported);
            }
            let dx = to[0] - from[0];
            let dy = to[1] - from[1];
            let chord = dx.hypot(dy);
            let half = chord / 2.;
            if half > r.abs() || chord == 0. {
                return Err(Gap::Invalid("invalid_arc_radius", None));
            }
            // A negative R requests the major arc. Choose the centre on
            // the opposite side of the chord from the positive-R solution.
            let factor =
                direction * r.signum() * ((r.abs() - half) * (r.abs() + half)).sqrt() / chord;
            [
                from[0] + dx / 2. - dy * factor,
                from[1] + dy / 2. + dx * factor,
            ]
        } else if has_offsets {
            [
                from[0] + words.get(&b'I').copied().unwrap_or_default(),
                from[1] + words.get(&b'J').copied().unwrap_or_default(),
            ]
        } else {
            return Err(Gap::Unsupported);
        };
        let x = from[0] - centre[0];
        let y = from[1] - centre[1];
        let end_x = to[0] - centre[0];
        let end_y = to[1] - centre[1];
        let radius = x.hypot(y);
        let end_radius = end_x.hypot(end_y);
        if !radius.is_finite() || !end_radius.is_finite() {
            return Err(Gap::Invalid("invalid_arc_radius", None));
        }
        let mismatch = (radius - end_radius).abs();
        // Forming the centre, subtracting endpoints and taking two norms
        // can shift an exact boundary by a few coordinate-scale ulps.
        let scale = [from[0], from[1], to[0], to[1], centre[0], centre[1]]
            .into_iter()
            .map(f64::abs)
            .fold(radius.max(end_radius), f64::max);
        let rounding = 8. * f64::EPSILON * scale;
        if mismatch > RADIUS_TOLERANCE_MM + rounding {
            return Err(Gap::Invalid("invalid_arc_radius_mismatch", Some(mismatch)));
        }
        if radius == 0. || end_radius == 0. {
            return Err(Gap::Invalid("invalid_arc_radius", None));
        }
        let start = y.atan2(x);
        let sweep = if full {
            TAU
        } else {
            (direction * (end_y.atan2(end_x) - start)).rem_euclid(TAU)
        };
        if !full && (sweep == 0. || sweep == TAU) {
            return Err(Gap::Invalid("invalid_arc_sweep", None));
        }
        let arc = Self {
            centre,
            radius,
            start,
            sweep: direction * sweep,
        };
        if arc
            .extrema()
            .any(|(_, point)| point.iter().any(|v| v.abs() > MAX_PRINT_COORDINATE_MM))
        {
            return Err(Gap::Invalid("invalid_arc_extent", None));
        }
        Ok(arc)
    }

    fn extrema(&self) -> impl Iterator<Item = (f64, [f64; 2])> {
        let [x, y] = self.centre;
        let r = self.radius;
        [[x + r, y], [x, y + r], [x - r, y], [x, y - r]]
            .into_iter()
            .enumerate()
            .filter_map(move |(i, point)| {
                let angle = i as f64 * FRAC_PI_2;
                let distance = ((angle - self.start) * self.sweep.signum()).rem_euclid(TAU);
                (distance > 0. && distance < self.sweep.abs()).then_some((distance, point))
            })
    }

    fn step(&self) -> f64 {
        // The maximum gap between circle and chord is r*(1-cos(angle/2)),
        // bounded above by r*angle²/8. A helix has linear Z over that angle.
        (8. * SAGITTA_MM / self.radius).sqrt().min(FRAC_PI_2)
    }

    pub fn fits_budget(&self, used: u64) -> bool {
        // Splitting at each of the four cardinal extrema can round up by
        // one extra segment. Check the entire arc before allocating any.
        let bound = (self.sweep.abs() / self.step()).ceil() as u64 + 4;
        bound <= MAX_ARC_SEGMENTS.saturating_sub(used)
    }

    pub fn append(
        &self,
        source: &PlannedMove,
        moves: &mut Vec<PlannedMove>,
        limit: &ProcessingLimit,
    ) -> Result<(), ToolError> {
        let step = self.step();
        let mut stops = self.extrema().collect::<Vec<_>>();
        stops.sort_by(|a, b| a.0.total_cmp(&b.0));
        let [x, y, z] = source.to_mm;
        stops.push((self.sweep.abs(), [x, y]));
        let mut previous = source.from_mm;
        let mut start = 0.;
        for (end, endpoint) in stops {
            let count = ((end - start) / step).ceil().max(1.) as usize;
            moves.try_reserve(count).map_err(|error| {
                slice_error(&format!("cannot allocate planned arc segments: {error}"))
            })?;
            for n in 1..=count {
                limit.check()?;
                let progress = if n == count {
                    end
                } else {
                    start + (end - start) * n as f64 / count as f64
                };
                let [x, y] = if n == count {
                    endpoint
                } else {
                    let angle = self.start + self.sweep.signum() * progress;
                    [
                        self.centre[0] + self.radius * angle.cos(),
                        self.centre[1] + self.radius * angle.sin(),
                    ]
                };
                let next = if progress == self.sweep.abs() {
                    source.to_mm
                } else {
                    [
                        x,
                        y,
                        source.from_mm[2] + (z - source.from_mm[2]) * (progress / self.sweep.abs()),
                    ]
                };
                if previous != next {
                    moves.push(PlannedMove {
                        from_mm: previous,
                        to_mm: next,
                        arc_error_mm: Some(MAX_ARC_ERROR_MM),
                        ..source.clone()
                    });
                }
                previous = next;
            }
            start = end;
        }
        Ok(())
    }
}
