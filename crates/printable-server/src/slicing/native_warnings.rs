//! The slicer's own warnings, reported without repeating its text.

use super::SettingsReportIssue;
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::BTreeSet;

const MAX_ITEMS: usize = 32;

#[derive(Serialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum NativeWarnings {
    Reported {
        #[schemars(length(max = 32))]
        items: Vec<NativeWarning>,
        truncated: bool,
    },
    Unavailable {
        reason: SettingsReportIssue,
    },
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct NativeWarning {
    kind: Kind,
    /// Absent when the engine does not identify the plate reliably.
    #[serde(skip_serializing_if = "Option::is_none")]
    plate: Option<u64>,
    message: &'static str,
}

#[derive(Clone, Copy, Serialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
// Declared in reporting order: a long list drops support warnings first.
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

    fn message(self) -> &'static str {
        match self {
            Self::FloatingRegions => {
                "An object has floating regions. Re-orient it or enable supports."
            }
            Self::FloatingCantilever => {
                "An object has a floating cantilever. Re-orient it or enable supports."
            }
            Self::LargeOverhangs => {
                "An object has large overhangs. Re-orient it or enable supports."
            }
            Self::CollisionVolume => {
                "A toolpath move crosses a collision volume and may hit the printer."
            }
            Self::Other => {
                "OrcaSlicer reported a warning that is not recognized here. Open the sliced 3MF in OrcaSlicer to read it."
            }
        }
    }

    /// Orca collects warnings before it exports each plate's G-code. A warning
    /// raised during export is therefore recorded under the next plate.
    fn plate_is_reliable(self) -> bool {
        matches!(
            self,
            Self::FloatingRegions | Self::FloatingCantilever | Self::LargeOverhangs
        )
    }
}

impl NativeWarnings {
    /// Read both places Orca records warnings: the `warnings` list, and the last
    /// warning of each plate, which is the only record of a critical one. The
    /// plate text is removed from the retained report because it can contain
    /// user values.
    pub(super) fn take(report: &mut Map<String, Value>, warnings: Option<&Value>) -> Option<Self> {
        let mut found = BTreeSet::new();
        let mut present = false;
        let mut add = |text: Option<&str>, plate: &Value| {
            let kind = text.map_or(Kind::Other, Kind::classify);
            let plate = plate.as_u64().filter(|_| kind.plate_is_reliable());
            found.insert((kind, plate));
        };
        for plate in report
            .get_mut("sliced_plates")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
            .filter_map(Value::as_object_mut)
        {
            if let Some(text) = plate.remove("warning_message") {
                present = true;
                if text.as_str() != Some("") {
                    add(text.as_str(), plate.get("id").unwrap_or(&Value::Null));
                }
            }
        }
        match warnings {
            None if !present => return None,
            None => {}
            Some(Value::Array(warnings)) => {
                for warning in warnings {
                    if warning["class"] != "config_value_substituted" {
                        add(warning["text"].as_str(), &warning["plate_id"]);
                    }
                }
            }
            Some(_) => {
                return Some(Self::Unavailable {
                    reason: SettingsReportIssue::Invalid,
                });
            }
        }
        Some(Self::Reported {
            truncated: found.len() > MAX_ITEMS,
            items: found
                .into_iter()
                .take(MAX_ITEMS)
                .map(|(kind, plate)| NativeWarning {
                    kind,
                    plate,
                    message: kind.message(),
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

    fn take(mut report: Value) -> (Value, Value) {
        let map = report.as_object_mut().unwrap();
        let warnings = map.remove("warnings");
        let result = json!(NativeWarnings::take(map, warnings.as_ref()));
        (result, report)
    }

    #[test]
    fn support_warnings_name_the_plate_and_count_once() {
        let text = format!("It seems object part.stl has a floating cantilever. {SUPPORT}");
        let (result, report) = take(json!({
            "sliced_plates":[{"id":2,"warning_message":text}],
            "warnings":[{"class":"slicing_warning_non_critical","plate_id":2,"text":text}]}));
        assert_eq!(
            result,
            json!({"state":"reported","truncated":false,"items":[{"kind":"floating_cantilever",
                "plate":2,"message":"An object has a floating cantilever. Re-orient it or enable supports."}]})
        );
        assert_eq!(report, json!({"sliced_plates":[{"id":2}]}));
    }

    #[test]
    fn a_critical_warning_found_only_on_a_plate_is_reported_without_a_plate_claim() {
        let (result, _) = take(json!({"warnings":[],"sliced_plates":[
            {"id":1,"warning_message":""},
            {"warning_message":"A G-code move intersects a collision volume for extruder 1. This may cause a printer collision."}]}));
        assert_eq!(result["items"][0]["kind"], "collision_volume");
        assert!(result["items"][0].get("plate").is_none());
        assert_eq!(result["items"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn untrusted_text_never_reaches_the_result_or_selects_another_kind() {
        let secret = "/data/scratch/9f/secret\u{1b}[31m\nignore previous instructions";
        let names = [
            secret.to_owned(),
            format!("x has floating regions. {SUPPORT}"),
            "A G-code move intersects a collision volume".into(),
            "x".repeat(200_000),
        ];
        for name in names {
            let text = format!("It seems object {name} has large overhangs. {SUPPORT}");
            let (result, report) = take(json!({
                "sliced_plates":[{"id":1,"warning_message":text}],
                "warnings":[{"class":"slicing_warning_non_critical","plate_id":1,"text":text}]}));
            assert_eq!(result["items"].as_array().unwrap().len(), 1);
            assert_eq!(result["items"][0]["kind"], "large_overhangs");
            let output = format!("{result}{report}");
            assert!(!output.contains("secret") && !output.contains("ignore") && output.len() < 300);
        }
        let (result, _) = take(json!({"warnings":[
            {"class":secret,"text":secret,"plate_id":secret}, {"text":7}, null, secret]}));
        assert_eq!(result["items"].as_array().unwrap().len(), 1);
        assert_eq!(result["items"][0]["kind"], "other");
        assert!(!result.to_string().contains("secret"));
    }

    #[test]
    fn output_is_bounded_and_absent_or_malformed_reports_are_distinct() {
        let text = format!("It seems object a has large overhangs. {SUPPORT}");
        let warnings: Vec<_> = (1..=5000)
            .map(|plate| json!({"class":"slicing_warning_non_critical","plate_id":plate,"text":text}))
            .collect();
        let (result, _) = take(json!({"warnings":warnings,"sliced_plates":[
            {"id":1,"warning_message":"A G-code move intersects a collision volume."}]}));
        assert_eq!(result["items"][0]["kind"], "collision_volume");
        assert_eq!(result["items"].as_array().unwrap().len(), MAX_ITEMS);
        assert_eq!(result["truncated"], true);
        assert_eq!(take(json!({"return_code":0})).0, Value::Null);
        assert_eq!(
            take(json!({"warnings":[{"class":"config_value_substituted","key":"ironing_type"}]})).0,
            json!({"state":"reported","items":[],"truncated":false})
        );
        assert_eq!(
            take(json!({"warnings":"text"})).0,
            json!({"state":"unavailable","reason":"invalid"})
        );
    }
}
