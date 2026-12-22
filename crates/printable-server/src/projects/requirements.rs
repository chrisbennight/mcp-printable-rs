//! Declared design requirements and the limits of native geometric evidence.

use crate::error::ToolError;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Unit {
    Mm,
    Inch,
    Degrees,
    Scalar,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Parameter {
    pub value: f64,
    pub unit: Unit,
    pub minimum: f64,
    pub maximum: f64,
    pub description: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Requirement {
    Dimensions {
        size_mm: [f64; 3],
        tolerance_mm: f64,
    },
    /// Vertical cylindrical inner walls at these XY positions, in model coordinates.
    /// A mesh hole matches only when its radius over the whole wall lies within
    /// the tolerance. Without `through` or `depth_mm`, a blind or blocked hole
    /// also passes. This does not establish thread or fastener fit.
    HolePattern {
        centers_mm: Vec<[f64; 2]>,
        radius_mm: f64,
        tolerance_mm: f64,
        /// Require a straight pin of this radius to pass through the whole part.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        through: bool,
        /// Require this wall length along Z at this radius, open from a side.
        /// A counterbore is not counted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        depth_mm: Option<f64>,
    },
    BuildEnvelope {
        size_mm: [f64; 3],
    },
    /// Retained but unmeasured by the CAD report's current geometry checks.
    Clearance {
        minimum_mm: f64,
        description: String,
    },
    PhysicalTest {
        description: String,
    },
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub format_version: u32,
    /// Modeling coordinates must be explicitly declared in millimetres.
    pub units: LengthUnit,
    #[serde(default)]
    pub parameters: BTreeMap<String, Parameter>,
    #[serde(default)]
    pub requirements: BTreeMap<String, Requirement>,
    /// Descriptive notes only; never executed or interpreted as tool instructions.
    #[serde(default)]
    pub assumptions: Vec<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LengthUnit {
    Mm,
}

fn positive(v: f64) -> bool {
    v.is_finite() && v > 0.0
}
fn tolerance(v: f64) -> bool {
    v.is_finite() && v >= 0.0
}
fn description(v: &str) -> bool {
    !v.trim().is_empty()
}

#[derive(Clone, Default, Deserialize)]
struct Hole {
    center_mm: [f64; 2],
    radius_mm: f64,
    /// The smallest and largest radius over the wall, when measured from a
    /// mesh rather than an exact cylinder.
    #[serde(default)]
    radius_range_mm: Option<[f64; 2]>,
    /// The largest pin on the hole's axis that passes through the whole part.
    #[serde(default)]
    through_radius_mm: f64,
    #[serde(default)]
    sections: Vec<Section>,
}

/// A stretch of the hole's wall with a clear path along it.
#[derive(Clone, Deserialize)]
struct Section {
    z_mm: [f64; 2],
    /// The largest pin that fills the section from outside the part.
    open_radius_mm: f64,
}

impl Hole {
    fn extends(&self, radius: f64, tolerance: f64, through: bool, depth: Option<f64>) -> bool {
        // However loose the tolerance, a hole blocked on its axis is not open.
        let pin = (radius - tolerance).max(1e-6);
        (!through || self.through_radius_mm >= pin)
            && depth.is_none_or(|depth| {
                self.sections.iter().any(|section| {
                    let [low, high] = section.z_mm;
                    (high - low - depth).abs() <= tolerance && section.open_radius_mm >= pin
                })
            })
    }
}

fn match_holes(expected: &[[f64; 2]], radius: f64, tolerance: f64, measured: &[Hole]) -> bool {
    let candidates: Vec<Vec<usize>> = expected
        .iter()
        .map(|center| {
            measured
                .iter()
                .enumerate()
                .filter(|(_, hole)| {
                    center
                        .iter()
                        .zip(hole.center_mm)
                        .all(|(a, b)| (a - b).abs() <= tolerance)
                        && (radius - hole.radius_mm).abs() <= tolerance
                        && hole.radius_range_mm.is_none_or(|range| {
                            range.iter().all(|end| (radius - end).abs() <= tolerance)
                        })
                })
                .map(|(i, _)| i)
                .collect()
        })
        .collect();
    fn assign(
        row: usize,
        edges: &[Vec<usize>],
        owners: &mut [Option<usize>],
        visited: &mut [bool],
    ) -> bool {
        for &column in &edges[row] {
            if visited[column] {
                continue;
            }
            visited[column] = true;
            if owners[column].is_none_or(|previous| assign(previous, edges, owners, visited)) {
                owners[column] = Some(row);
                return true;
            }
        }
        false
    }
    let mut owners = vec![None; measured.len()];
    (0..expected.len()).all(|row| {
        assign(
            row,
            &candidates,
            &mut owners,
            &mut vec![false; measured.len()],
        )
    })
}
pub(super) fn name(v: &str) -> bool {
    !v.is_empty()
        && v.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
}

impl Manifest {
    pub fn validate(&self) -> Result<(), ToolError> {
        let valid = self.format_version == 1
            && self.assumptions.iter().all(|s| description(s))
            && self.parameters.iter().all(|(key, p)| {
                name(key)
                    && description(&p.description)
                    && [p.value, p.minimum, p.maximum]
                        .iter()
                        .all(|n| n.is_finite())
                    && p.minimum <= p.value
                    && p.value <= p.maximum
            })
            && self.requirements.iter().all(|(key, requirement)| {
                name(key)
                    && match requirement {
                        Requirement::Dimensions {
                            size_mm,
                            tolerance_mm,
                        } => size_mm.iter().all(|v| positive(*v)) && tolerance(*tolerance_mm),
                        Requirement::HolePattern {
                            centers_mm,
                            radius_mm,
                            tolerance_mm,
                            depth_mm,
                            through: _,
                        } => {
                            !centers_mm.is_empty()
                                && positive(*radius_mm)
                                && tolerance(*tolerance_mm)
                                && depth_mm.is_none_or(positive)
                                && centers_mm.iter().flatten().all(|n| n.is_finite())
                                && centers_mm
                                    .iter()
                                    .enumerate()
                                    .all(|(i, p)| !centers_mm[..i].contains(p))
                        }
                        Requirement::BuildEnvelope { size_mm } => {
                            size_mm.iter().all(|v| positive(*v))
                        }
                        Requirement::Clearance {
                            minimum_mm,
                            description: text,
                        } => positive(*minimum_mm) && description(text),
                        Requirement::PhysicalTest { description: text } => description(text),
                    }
            });
        if !valid {
            return Err(ToolError::Validation("manifest requires version 1, finite parameter values within their declared ranges, finite millimetre requirements, and nonempty descriptions and notes".into()));
        }
        Ok(())
    }

    /// Every declared hole as its centre in X and Y and its radius.
    pub fn declared_holes(&self) -> Vec<([f64; 2], f64)> {
        self.requirements
            .values()
            .filter_map(|requirement| match requirement {
                Requirement::HolePattern {
                    centers_mm,
                    radius_mm,
                    ..
                } => Some(centers_mm.iter().map(|center| (*center, *radius_mm))),
                _ => None,
            })
            .flatten()
            .collect()
    }

    /// Values remain in their declared parameter units; no hidden conversion.
    pub fn values(&self) -> BTreeMap<String, Value> {
        self.parameters
            .iter()
            .map(|(key, p)| (key.clone(), json!(p.value)))
            .collect()
    }

    pub fn assess(&self, report: &Value) -> Value {
        let dimensions: Option<[f64; 3]> =
            serde_json::from_value(report["bounds_mm"]["size"].clone()).ok();
        let dimensions = dimensions.filter(|v| v.iter().all(|n| positive(*n)));
        let known_mm = report["units"] == "mm";
        let holes: Option<Vec<Hole>> =
            serde_json::from_value(report["vertical_holes"]["holes"].clone()).ok();
        let holes = holes.filter(|holes| {
            report["vertical_holes"]["status"] == "measured"
                && report["valid"] == true
                && known_mm
                && holes.iter().all(|h| {
                    positive(h.radius_mm)
                        && h.center_mm.iter().all(|n| n.is_finite())
                        && h.radius_range_mm
                            .is_none_or(|range| range.iter().all(|n| positive(*n)))
                })
        });
        let checked = |pass: bool, evidence: &str| json!({"status":if pass {"passed"} else {"failed"}, "evidence":evidence});
        let unmeasured = || json!({"status":"unmeasured"});
        let criteria: BTreeMap<_, _> = self
            .requirements
            .iter()
            .map(|(id, r)| {
                let result = match r {
                    Requirement::Dimensions {
                        size_mm,
                        tolerance_mm,
                    } => dimensions
                        .filter(|_| known_mm)
                        .map(|d| {
                            checked(
                                d.iter()
                                    .zip(size_mm)
                                    .all(|(a, b)| (a - b).abs() <= *tolerance_mm),
                                "/bounds_mm/size",
                            )
                        })
                        .unwrap_or_else(unmeasured),
                    Requirement::BuildEnvelope { size_mm } => dimensions
                        .filter(|_| known_mm)
                        .map(|d| {
                            checked(
                                d.iter().zip(size_mm).all(|(a, b)| a <= b),
                                "/bounds_mm/size",
                            )
                        })
                        .unwrap_or_else(unmeasured),
                    Requirement::HolePattern {
                        centers_mm,
                        radius_mm,
                        tolerance_mm,
                        through,
                        depth_mm,
                    } => holes
                        .as_ref()
                        .map(|holes| {
                            let holes: Vec<_> = holes
                                .iter()
                                .filter(|hole| {
                                    hole.extends(*radius_mm, *tolerance_mm, *through, *depth_mm)
                                })
                                .cloned()
                                .collect();
                            let fits = match_holes(centers_mm, *radius_mm, *tolerance_mm, &holes);
                            let mut result = checked(fits, "/vertical_holes");
                            if !through && depth_mm.is_none() {
                                result["depth"] = json!("not_checked");
                            }
                            result
                        })
                        .unwrap_or_else(unmeasured),
                    Requirement::Clearance { .. } => unmeasured(),
                    Requirement::PhysicalTest { .. } => json!({"status":"physical_test_required"}),
                };
                (id, result)
            })
            .collect();
        let status = if criteria.values().any(|v| v["status"] == "failed") {
            "failed"
        } else if criteria.is_empty() || criteria.values().any(|v| v["status"] != "passed") {
            "incomplete"
        } else {
            "passed"
        };
        json!({"scope":"declared_requirements", "status":status, "criteria":criteria})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn large_manifests_and_measured_inventories_keep_their_evidence() {
        let mut manifest: Manifest = serde_json::from_value(json!({"format_version":1,"units":"mm","requirements":{
            "mounts":{"kind":"hole_pattern","centers_mm":[[0,0]],"radius_mm":2,"tolerance_mm":0.05}}})).unwrap();
        for index in 0..65 {
            manifest.parameters.insert(
                format!("parameter_{index}"),
                Parameter {
                    value: 1.,
                    unit: Unit::Scalar,
                    minimum: 0.,
                    maximum: 2.,
                    description: "x".repeat(2048),
                },
            );
            manifest.assumptions.push("x".repeat(2048));
        }
        manifest.validate().unwrap();
        let holes: Vec<_> = (0..4097)
            .map(|index| json!({"center_mm":[index,0],"radius_mm":2}))
            .collect();
        let report =
            json!({"units":"mm","valid":true,"vertical_holes":{"status":"measured","holes":holes}});
        assert_eq!(
            manifest.assess(&report)["criteria"]["mounts"]["status"],
            "passed"
        );
        let mut pattern = manifest.clone();
        pattern.requirements.insert(
            "large_pattern".into(),
            Requirement::HolePattern {
                centers_mm: (0..65).map(|index| [index as f64, 0.]).collect(),
                radius_mm: 2.,
                tolerance_mm: 20.,
                through: false,
                depth_mm: None,
            },
        );
        pattern.validate().unwrap();
    }

    #[test]
    fn hole_assignment_handles_overlapping_tolerances_without_reusing_a_hole() {
        let holes = vec![
            Hole {
                center_mm: [0.0, 0.0],
                radius_mm: 1.0,
                ..Hole::default()
            },
            Hole {
                center_mm: [0.1, 0.0],
                radius_mm: 1.0,
                ..Hole::default()
            },
        ];
        assert!(match_holes(&[[0.05, 0.0], [-0.05, 0.0]], 1.0, 0.06, &holes));
        assert!(!match_holes(
            &[[0.0, 0.0], [0.01, 0.0]],
            1.0,
            0.06,
            &holes[..1]
        ));
    }

    #[test]
    fn a_hole_states_whether_it_goes_through_or_how_deep_it_is() {
        // A bore through 10 mm, a 6 mm blind hole, one blocked by a web, a
        // 3 mm counterbore above a 2 mm bore, and a hole that never opens.
        let report = |through: f64, sections: &[[f64; 3]]| {
            let sections: Vec<_> = sections
                .iter()
                .map(|[low, high, open]| json!({"z_mm":[low, high],"open_radius_mm":open}))
                .collect();
            json!({"units":"mm","valid":true,"vertical_holes":{"status":"measured","holes":[
                {"center_mm":[0,0],"radius_mm":2,"through_radius_mm":through,"sections":sections}]}})
        };
        let through = report(2., &[[0., 10., 2.]]);
        let blind = report(0., &[[4., 10., 2.]]);
        let blocked = report(0., &[[0., 4., 2.], [5., 10., 2.]]);
        let recess = report(1., &[[7., 10., 2.]]);
        let sealed = report(0., &[[2., 8., 0.]]);
        let base =
            json!({"kind":"hole_pattern","centers_mm":[[0,0]],"radius_mm":2,"tolerance_mm":0.05});
        let assess = |extra: Value, report: &Value| {
            let mut requirement = base.clone();
            for (key, value) in extra.as_object().unwrap() {
                requirement[key] = value.clone();
            }
            let manifest: Manifest = serde_json::from_value(
                json!({"format_version":1,"units":"mm","requirements":{"hole":requirement}}),
            )
            .unwrap();
            manifest.validate().unwrap();
            // A requirement keeps the form it was stored in.
            assert_eq!(
                serde_json::to_value(&manifest).unwrap()["requirements"]["hole"]
                    .as_object()
                    .unwrap()
                    .len(),
                requirement.as_object().unwrap().len()
            );
            manifest.assess(report)["criteria"]["hole"].clone()
        };
        for report in [&through, &blind, &blocked, &recess, &sealed] {
            let result = assess(json!({}), report);
            assert_eq!(result["status"], "passed");
            assert_eq!(result["depth"], "not_checked");
        }
        for (extra, report, status) in [
            (json!({"through":true}), &through, "passed"),
            (json!({"through":true}), &blind, "failed"),
            (json!({"through":true}), &blocked, "failed"),
            (json!({"through":true,"tolerance_mm":2}), &blocked, "failed"),
            (json!({"through":true}), &recess, "failed"),
            (json!({"depth_mm":10}), &through, "passed"),
            (json!({"depth_mm":6}), &through, "failed"),
            (json!({"depth_mm":6}), &blind, "passed"),
            (json!({"depth_mm":10}), &blocked, "failed"),
            (json!({"depth_mm":3}), &recess, "passed"),
            (json!({"depth_mm":6}), &sealed, "failed"),
            (json!({"through":true,"depth_mm":10}), &through, "passed"),
        ] {
            let result = assess(extra.clone(), report);
            assert_eq!(result["status"], status, "{extra} {report}");
            assert!(result.get("depth").is_none());
        }
    }

    #[test]
    fn a_mesh_hole_matches_only_when_its_whole_radius_range_does() {
        let hole = |radius_range_mm| Hole {
            center_mm: [0.0, 0.0],
            radius_mm: 2.0,
            radius_range_mm,
            ..Hole::default()
        };
        assert!(match_holes(
            &[[0.0, 0.0]],
            2.0,
            0.05,
            &[hole(Some([1.99, 2.0]))]
        ));
        // A taper whose fitted radius matches but whose ends do not.
        assert!(!match_holes(
            &[[0.0, 0.0]],
            2.0,
            0.05,
            &[hole(Some([1.9, 2.1]))]
        ));
    }
    #[test]
    fn wider_part_keeps_hole_grid_but_a_moved_hole_fails_despite_valid_solids() {
        let manifest:Manifest=serde_json::from_value(json!({"format_version":1,"units":"mm","requirements":{
            "mounts":{"kind":"hole_pattern","centers_mm":[[-12,-8],[-12,8],[12,-8],[12,8]],"radius_mm":2,"tolerance_mm":0.05},
            "envelope":{"kind":"build_envelope","size_mm":[80,40,20]},
            "fit":{"kind":"clearance","minimum_mm":0.3,"description":"lid clearance"},
            "load":{"kind":"physical_test","description":"test mounting load"}}})).unwrap();
        manifest.validate().unwrap();
        let holes: Vec<_> = [[-12, -8], [-12, 8], [12, -8], [12, 8]]
            .into_iter()
            .map(|p| json!({"center_mm":p,"radius_mm":2}))
            .collect();
        let mut report = json!({"units":"mm","valid":true,"bounds_mm":{"size":[40,30,5]},"vertical_holes":{"status":"measured","holes":holes}});
        for width in [40, 60] {
            report["bounds_mm"]["size"][0] = json!(width);
            let assessment = manifest.assess(&report);
            assert_eq!(assessment["criteria"]["mounts"]["status"], "passed");
            assert_eq!(assessment["criteria"]["fit"]["status"], "unmeasured");
            assert_eq!(
                assessment["criteria"]["load"]["status"],
                "physical_test_required"
            );
            assert_eq!(assessment["status"], "incomplete");
        }
        report["vertical_holes"]["holes"][0]["center_mm"][0] = json!(-10);
        assert_eq!(
            manifest.assess(&report)["criteria"]["mounts"]["status"],
            "failed"
        );
        report["vertical_holes"]["status"] = json!("unmeasured");
        assert_eq!(
            manifest.assess(&report)["criteria"]["mounts"]["status"],
            "unmeasured"
        );
    }
}
