//! The slicer's own warnings.

use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeSet;

#[derive(Serialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum NativeWarnings {
    Reported { items: Vec<NativeWarning> },
    Unavailable { reason: String },
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct NativeWarning {
    kind: Kind,
    /// Absent when the engine did not name the plate.
    #[serde(skip_serializing_if = "Option::is_none")]
    plate: Option<u64>,
    message: String,
}

#[derive(Clone, Copy, Serialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
// Declared in reporting order.
enum Kind {
    CollisionVolume,
    Other,
    FloatingRegions,
    FloatingCantilever,
    LargeOverhangs,
}

impl Kind {
    /// Orca gives no machine-readable reason, so its fixed wording is matched.
    /// Object names appear in the middle of the support messages; anchoring on
    /// both ends keeps a name from selecting another kind.
    fn classify(text: &str) -> Self {
        const SUPPORT: &str = " Please re-orient the object or enable support generation.";
        if let Some(finding) = text
            .strip_prefix("It seems object ")
            .and_then(|rest| rest.strip_suffix(SUPPORT))
        {
            for (ending, kind) in [
                (" has floating regions.", Self::FloatingRegions),
                (" has a floating cantilever.", Self::FloatingCantilever),
                (" has large overhangs.", Self::LargeOverhangs),
            ] {
                if finding.ends_with(ending) {
                    return kind;
                }
            }
        }
        if text.starts_with("A G-code move intersects a collision volume") {
            return Self::CollisionVolume;
        }
        Self::Other
    }
}

impl NativeWarnings {
    /// Read both places Orca records warnings: the `warnings` list, and the last
    /// warning of each plate.
    pub(super) fn read(report: &Value) -> Option<Self> {
        let plates = report["sliced_plates"].as_array();
        let mut found: BTreeSet<(Kind, Option<u64>, String)> = plates
            .into_iter()
            .flatten()
            .filter_map(|plate| Some((plate, plate["warning_message"].as_str()?)))
            .filter(|(_, text)| !text.is_empty())
            .map(|(plate, text)| (Kind::classify(text), plate["id"].as_u64(), text.to_owned()))
            .collect();
        match &report["warnings"] {
            Value::Null if found.is_empty() => return None,
            Value::Null => {}
            Value::Array(warnings) => {
                for warning in warnings {
                    if warning["class"] != "config_value_substituted" {
                        let text = warning["text"]
                            .as_str()
                            .map_or_else(|| warning.to_string(), str::to_owned);
                        found.insert((Kind::classify(&text), warning["plate_id"].as_u64(), text));
                    }
                }
            }
            other => {
                return Some(Self::Unavailable {
                    reason: format!("the slicer's warnings are not a list: {other}"),
                });
            }
        }
        Some(Self::Reported {
            items: found
                .into_iter()
                .map(|(kind, plate, message)| NativeWarning {
                    kind,
                    plate,
                    message,
                })
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SUPPORT: &str = "Please re-orient the object or enable support generation.";

    fn read(report: Value) -> Value {
        json!(NativeWarnings::read(&report))
    }

    #[test]
    fn a_warning_keeps_its_text_names_the_plate_and_counts_once() {
        let text = format!("It seems object part.stl has a floating cantilever. {SUPPORT}");
        assert_eq!(
            read(json!({
                "sliced_plates":[{"id":2,"warning_message":text}],
                "warnings":[{"class":"slicing_warning_non_critical","plate_id":2,"text":text}]})),
            json!({"state":"reported","items":[
                {"kind":"floating_cantilever","plate":2,"message":text}]})
        );
    }

    #[test]
    fn warnings_raised_while_writing_gcode_name_their_plate() {
        let collision = "A G-code move intersects a collision volume for extruder 1. This may cause a printer collision.";
        let seam = "Precise Seam: Seam Blocked modifier \"a\" of \"b\" covers an entire perimeter.";
        let result = read(json!({
            "warnings":[
                {"class":"slicing_warning_critical","plate_id":1,"text":collision},
                {"class":"slicing_warning_non_critical","plate_id":1,"text":seam}],
            "sliced_plates":[{"id":1,"warning_message":seam},{"id":2,"warning_message":""}]}));
        assert_eq!(
            result["items"],
            json!([{"kind":"collision_volume","plate":1,"message":collision},
                {"kind":"other","plate":1,"message":seam}])
        );
    }

    #[test]
    fn a_warning_without_a_plate_number_makes_no_plate_claim() {
        let result = read(json!({"warnings":[],"sliced_plates":[
            {"warning_message":"A G-code move intersects a collision volume."}]}));
        assert_eq!(result["items"][0]["kind"], "collision_volume");
        assert!(result["items"][0].get("plate").is_none());
    }

    #[test]
    fn an_object_name_does_not_select_another_kind() {
        for name in [
            format!("x has floating regions. {SUPPORT}"),
            "A G-code move intersects a collision volume".into(),
        ] {
            let text = format!("It seems object {name} has large overhangs. {SUPPORT}");
            let result = read(json!({"warnings":[{"plate_id":1,"text":text}]}));
            assert_eq!(result["items"][0]["kind"], "large_overhangs");
        }
    }

    #[test]
    fn every_warning_is_listed_and_absent_or_malformed_reports_are_distinct() {
        let text = format!("It seems object a has large overhangs. {SUPPORT}");
        let warnings: Vec<_> = (1..=5000)
            .map(|plate| json!({"class":"slicing_warning_non_critical","plate_id":plate,"text":text}))
            .collect();
        let result = read(json!({"warnings":warnings}));
        assert_eq!(result["items"].as_array().unwrap().len(), 5000);
        assert_eq!(read(json!({"return_code":0})), Value::Null);
        assert_eq!(
            read(json!({"warnings":[{"class":"config_value_substituted","key":"ironing_type"}]})),
            json!({"state":"reported","items":[]})
        );
        assert_eq!(
            read(json!({"warnings":"text"}))["reason"],
            "the slicer's warnings are not a list: \"text\""
        );
    }
}
