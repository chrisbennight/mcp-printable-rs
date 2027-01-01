use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq)]
pub struct FilamentDeficit {
    pub slot_id: u32,
    pub ams_id: Option<u32>,
    pub tray_id: Option<u32>,
    pub filament_type: String,
    pub required_grams: f64,
    pub remaining_grams: Option<f64>,
}
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, PartialEq)]
pub struct Rejection {
    pub status: u16,
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub deficit: Vec<FilamentDeficit>,
    /// Filaments the print needs that no loaded tray matches, as Bambuddy describes them.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub missing: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub fields: Vec<String>,
}
impl std::fmt::Display for Rejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl Rejection {
    /// Keep Bambuddy's own reason as the message and add a code for the
    /// refusals a caller can act on.
    pub(crate) fn decode(status: u16, bytes: &[u8]) -> Self {
        let mut result = Self {
            status,
            code: "upstream_rejected".into(),
            message: reason(bytes),
            deficit: vec![],
            missing: vec![],
            fields: vec![],
        };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
            return result;
        };
        let detail = &value["detail"];
        if status == 409 && detail["code"] == "insufficient_filament" {
            if let Ok(deficit) = serde_json::from_value(detail["deficit"].clone()) {
                result.code = "insufficient_filament".into();
                result.deficit = deficit;
            }
        } else if status == 409 && detail["code"] == "unmatched_filament" {
            if let Ok(missing) = serde_json::from_value(detail["missing"].clone()) {
                result.code = "unmatched_filament".into();
                result.missing = missing;
            }
        } else if status == 422 {
            result.code = "invalid_options".into();
            result.fields = detail
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|error| error["loc"].as_array())
                .flatten()
                .filter_map(|part| part.as_str().map(str::to_owned))
                .collect();
        } else if let Some(message) = detail.as_str() {
            if message.starts_with("Can only start pending items") {
                result.code = "queue_item_not_pending".into();
            } else if message.starts_with("Printer is not awaiting plate-clear") {
                result.code = "plate_clear_not_pending".into();
            } else if message == "Printer not connected" {
                result.code = "printer_not_connected".into();
            }
        }
        result
    }
}

/// The reason in an error body: FastAPI's `detail`, or else the body itself.
pub(crate) fn reason(bytes: &[u8]) -> String {
    let detail = serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()
        .and_then(|value| value.get("detail").cloned());
    match detail {
        Some(serde_json::Value::String(text)) => text,
        Some(detail) => detail.to_string(),
        None if bytes.is_empty() => "no reason given".into(),
        None => String::from_utf8_lossy(bytes).into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejections_keep_the_printer_service_reason() {
        for (message, expected) in [
            ("Printer not connected", "printer_not_connected"),
            (
                "Can only start pending items, current status: 'skipped'",
                "queue_item_not_pending",
            ),
            (
                "Printer is not awaiting plate-clear acknowledgment (state=RUNNING)",
                "plate_clear_not_pending",
            ),
            ("Nozzle too cold", "upstream_rejected"),
        ] {
            let bytes = serde_json::to_vec(&serde_json::json!({"detail":message})).unwrap();
            let rejection = Rejection::decode(400, &bytes);
            assert_eq!(rejection.code, expected);
            assert_eq!(rejection.message, message);
        }
        assert_eq!(Rejection::decode(409, b"not JSON").message, "not JSON");
    }
    #[test]
    fn filament_and_validation_refusals_are_structured() {
        let rejection=Rejection::decode(409,br#"{"detail":{"code":"insufficient_filament","deficit":[{"slot_id":1,"ams_id":0,"tray_id":2,"filament_type":"PLA","required_grams":25,"remaining_grams":null}]}}"#);
        assert_eq!(rejection.code, "insufficient_filament");
        assert_eq!(rejection.deficit[0].required_grams, 25.0);
        let unmatched = Rejection::decode(
            409,
            br#"{"detail":{"code":"unmatched_filament","missing":["PETG #000000 (left nozzle)"]}}"#,
        );
        assert_eq!(unmatched.code, "unmatched_filament");
        assert_eq!(unmatched.missing, vec!["PETG #000000 (left nozzle)"]);
        let validation = Rejection::decode(
            422,
            br#"{"detail":[{"loc":["body","ams_mapping"],"msg":"wrong length"}]}"#,
        );
        assert_eq!(validation.fields, vec!["body", "ams_mapping"]);
        assert!(validation.message.contains("wrong length"));
    }
}
