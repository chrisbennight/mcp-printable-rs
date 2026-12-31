//! On-demand contracts derived from the same schemas used for tool discovery.

use std::collections::BTreeSet;

use serde_json::{Map, Value, json};

use crate::tools::{output, workflows};

pub const ROOT: &str = "printable://contracts";

fn action_name(variant: &Value) -> Option<&str> {
    let action = &variant["properties"]["action"];
    action["const"].as_str().or_else(|| {
        let values = action["enum"].as_array()?;
        (values.len() == 1).then(|| values[0].as_str()).flatten()
    })
}

/// The actions a tool's input schema offers; none for a tool that takes its
/// parameters directly.
pub fn actions(schema: &Map<String, Value>) -> Vec<&str> {
    schema
        .get("oneOf")
        .or_else(|| schema.get("anyOf"))
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .filter_map(action_name)
        .collect()
}

fn variants(schema: &Value) -> &[Value] {
    schema
        .get("oneOf")
        .or_else(|| schema.get("anyOf"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn references(value: &Value, names: &mut BTreeSet<String>) {
    match value {
        Value::Object(object) => {
            if let Some(name) = object
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(|reference| reference.strip_prefix("#/$defs/"))
            {
                names.insert(name.to_string());
            }
            for child in object.values() {
                references(child, names);
            }
        }
        Value::Array(values) => {
            for child in values {
                references(child, names);
            }
        }
        _ => {}
    }
}

fn selected_schema(schema: &Value, action: &str) -> Option<Value> {
    let mut selected = variants(schema)
        .iter()
        .find(|variant| action_name(variant) == Some(action))?
        .clone();
    let mut pending = BTreeSet::new();
    let mut definitions = Map::new();
    references(&selected, &mut pending);
    while let Some(name) = pending.pop_first() {
        if definitions.contains_key(&name) {
            continue;
        }
        let definition = schema.get("$defs")?.get(&name)?.clone();
        references(&definition, &mut pending);
        definitions.insert(name, definition);
    }
    if !definitions.is_empty() {
        selected["$defs"] = Value::Object(definitions);
    }
    if let Some(dialect) = schema.get("$schema") {
        selected["$schema"] = dialect.clone();
    }
    Some(selected)
}

/// Return only server-owned schemas; URI segments never access the filesystem.
/// Contracts cover the same tools the server advertises.
pub fn read(uri: &str, available: workflows::Availability) -> Option<Value> {
    if uri == ROOT {
        let tools: Vec<_> = workflows::advertised(available)
            .map(|tool| {
                json!({"tool": tool.name, "actions": actions(&(tool.schema)()),
                    "uri": format!("{ROOT}/{}", tool.name)})
            })
            .collect();
        return Some(json!({"tools": tools,
            "action_uri": "printable://contracts/{tool}/{action}",
            "note": "Read one action contract when available. These are discovery resources, not execution or authorization endpoints."}));
    }
    let mut segments = uri.strip_prefix(&format!("{ROOT}/"))?.split('/');
    let name = segments.next()?;
    let action = segments.next();
    if segments.next().is_some() || action == Some("") {
        return None;
    }
    let tool = workflows::advertised(available).find(|tool| tool.name == name)?;
    let full_schema = Value::Object((tool.schema)().as_ref().clone());
    let input = match action {
        Some(action) => selected_schema(&full_schema, action)?,
        None => full_schema,
    };
    let selected_output = action.and_then(|action| output::action_schema(name, action));
    let output_scope = if selected_output.is_some() {
        "action"
    } else {
        "tool"
    };
    let output_schema =
        selected_output.unwrap_or_else(|| Value::Object(output::schema(name).as_ref().clone()));
    let selected_annotations =
        action.and_then(|action| workflows::action_annotations(name, action));
    let annotations_scope = if selected_annotations.is_some() {
        "action"
    } else {
        "tool"
    };
    let annotations = selected_annotations.unwrap_or_else(|| (tool.annotations)());
    Some(json!({
        "tool": name,
        "action": action,
        "description": tool.description,
        "inputSchema": input,
        "outputSchema": output_schema,
        "output_schema_scope": output_scope,
        "annotations": annotations,
        "annotations_scope": annotations_scope,
        "note": "Invoke the advertised tool with this input. annotations_scope is action when the annotations describe this action alone and tool when they are the tool-wide set. Annotations are hints, not an authorization boundary. output_schema_scope identifies the output selection; failures may set isError."
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_contracts_keep_task_discovery_vocabulary() {
        for (tool, action, terms) in [
            (
                "blender_execute",
                None,
                &[
                    "organic",
                    "procedural",
                    "modeling",
                    "materials",
                    "animation",
                ][..],
            ),
            ("view", Some("section"), &["section", "cutaway"][..]),
            ("compare_renders", None, &["comparison", "same view"][..]),
            ("catalog", Some("resolve"), &["project", "resolve"][..]),
            ("scene", Some("checkpoint"), &["checkpoint"][..]),
            ("artifact", Some("publish"), &["publish", "ingest"][..]),
            ("artifact_read", Some("transfer_status"), &["transfer"][..]),
        ] {
            let uri = match action {
                Some(action) => format!("{ROOT}/{tool}/{action}"),
                None => format!("{ROOT}/{tool}"),
            };
            let contract = read(&uri, workflows::Availability::default()).unwrap();
            let description = contract["description"].as_str().unwrap();
            assert_eq!(description, workflows::lookup(tool).unwrap().description);
            for term in terms {
                assert!(description.contains(term), "{uri} omits {term}");
            }
        }
    }

    #[test]
    fn every_advertised_action_has_a_self_contained_contract() {
        for available in [
            workflows::Availability::default(),
            workflows::Availability {
                head: true,
                reconstruct: false,
                depth: false,
                object: false,
                analyze: false,
                image_to_3d: false,
                photo_jobs: crate::recon::PhotoJobHistory::Empty,
                library: false,
            },
            workflows::Availability {
                head: true,
                reconstruct: true,
                depth: true,
                object: true,
                analyze: true,
                image_to_3d: true,
                photo_jobs: crate::recon::PhotoJobHistory::Retained,
                library: true,
            },
            workflows::Availability {
                object: true,
                ..workflows::Availability::default()
            },
        ] {
            let index = read(ROOT, available).unwrap();
            for entry in index["tools"].as_array().unwrap() {
                let uri = entry["uri"].as_str().unwrap();
                assert!(read(uri, available).is_some());
                for action in entry["actions"].as_array().unwrap() {
                    let action_uri = format!("{uri}/{}", action.as_str().unwrap());
                    let contract = read(&action_uri, available).unwrap();
                    jsonschema::validator_for(&contract["inputSchema"]).unwrap();
                    jsonschema::validator_for(&contract["outputSchema"]).unwrap();
                    let action = action.as_str().unwrap();
                    if matches!(
                        entry["tool"].as_str(),
                        Some("printer" | "print" | "catalog")
                    ) || (entry["tool"] == "project"
                        && matches!(action, "update" | "cover" | "reindex"))
                    {
                        assert_eq!(contract["output_schema_scope"], "action", "{action_uri}");
                    }
                }
            }
        }
        let render = read(
            "printable://contracts/render/product",
            workflows::Availability::default(),
        )
        .unwrap();
        let validator = jsonschema::validator_for(&render["inputSchema"]).unwrap();
        assert!(validator.is_valid(&json!({"action":"product","params":{
            "path":"render.png","objects":["OrganicForm"],
            "presentation":{"profile":"studio_neutral"}
        }})));
        assert!(!validator.is_valid(&json!({"action":"scene","params":{"path":"render.png"}})));
        assert!(
            !render["inputSchema"]["$defs"]
                .as_object()
                .unwrap()
                .contains_key("RenderGalleryParams")
        );
    }

    #[test]
    fn action_contracts_carry_their_own_operation_annotations() {
        let available = workflows::Availability {
            head: true,
            ..workflows::Availability::default()
        };
        for (uri, scope, read_only, destructive) in [
            ("printable://contracts/job_read/list", "action", true, false),
            ("printable://contracts/job/submit", "action", false, true),
            (
                "printable://contracts/artifact_read/stat",
                "action",
                true,
                false,
            ),
            ("printable://contracts/catalog/get", "action", true, false),
            ("printable://contracts/project/update", "tool", false, true),
            ("printable://contracts/head/create", "tool", false, true),
            ("printable://contracts/status", "tool", true, false),
        ] {
            let contract = read(uri, available).unwrap();
            assert_eq!(contract["annotations_scope"], scope, "{uri}");
            assert_eq!(contract["annotations"]["readOnlyHint"], read_only, "{uri}");
            assert_eq!(
                contract["annotations"]["destructiveHint"], destructive,
                "{uri}"
            );
        }
        let search = read("printable://contracts/catalog/search", available).unwrap();
        assert_eq!(search["annotations"]["openWorldHint"], true);
    }

    #[test]
    fn head_contracts_follow_model_configuration_not_readiness() {
        let none = workflows::Availability::default();
        let head = workflows::Availability { head: true, ..none };
        let reconstruct = workflows::Availability {
            head: true,
            reconstruct: true,
            ..none
        };
        let listed = |available| {
            read(ROOT, available).unwrap()["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["tool"] == "head")
        };
        assert!(!listed(none));
        assert!(listed(head));
        assert!(read("printable://contracts/head/create", none).is_none());
        assert!(read("printable://contracts/head/create", head).is_some());
        assert_eq!(
            read("printable://contracts/head/reconstruct", head),
            read("printable://contracts/head/reconstruct", reconstruct)
        );
        assert!(read("printable://contracts/head/reconstruct", head).is_some());
    }

    #[test]
    fn photo_contracts_do_not_depend_on_model_readiness() {
        let none = workflows::Availability::default();
        let depth = workflows::Availability {
            depth: true,
            ..none
        };
        let object = workflows::Availability {
            object: true,
            ..none
        };
        let both = workflows::Availability {
            depth: true,
            object: true,
            ..none
        };
        let listed = |available| {
            read(ROOT, available).unwrap()["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["tool"] == "photo")
        };
        assert!(listed(none));
        assert!(listed(depth));
        assert!(listed(object));
        assert!(read("printable://contracts/photo/lithophane", none).is_some());
        for (tool, action) in [
            ("photo_read", "status"),
            ("photo", "cancel"),
            ("photo", "relief"),
            ("photo", "depth"),
            ("photo", "object"),
            ("photo", "analyze"),
            ("photo", "image_to_3d"),
            ("photo", "compare"),
        ] {
            let uri = format!("printable://contracts/{tool}/{action}");
            assert!(read(&uri, none).is_some(), "{action}");
            assert_eq!(read(&uri, none), read(&uri, both), "{action}");
        }
        assert_eq!(
            read("printable://contracts/photo/object", depth),
            read("printable://contracts/photo/object", object)
        );
        let contract = read("printable://contracts/photo/depth", both).unwrap();
        let validator = jsonschema::validator_for(&contract["inputSchema"]).unwrap();
        assert!(validator.is_valid(&json!({"action": "depth", "params": {
            "image": "photo.jpg", "depth_path": "depth.png", "normals_path": "normals.png", "max_side": 1536
        }})));
        assert!(!validator.is_valid(&json!({"action": "depth", "params": {"image": "photo.jpg"}})));
        let contract = read("printable://contracts/photo/object", object).unwrap();
        let validator = jsonschema::validator_for(&contract["inputSchema"]).unwrap();
        assert!(validator.is_valid(&json!({"action": "object", "params": {
            "image": "figure.jpg", "mesh_path": "figure.stl", "resolution": 512, "steps": 8,
            "seed": 3, "fov_degrees": 30.0, "size_mm": 80.0
        }})));
        assert!(
            !validator.is_valid(&json!({"action": "object", "params": {"image": "figure.jpg"}}))
        );
        assert!(!validator.is_valid(&json!({"action": "depth", "params": {
            "image": "photo.jpg", "depth_path": "depth.png"
        }})));
    }

    #[test]
    fn contract_lookup_rejects_unknown_or_ambiguous_paths() {
        for uri in [
            "printable://contracts/",
            "printable://contracts/nope",
            "printable://contracts/render/",
            "printable://contracts/render/nope",
            "printable://contracts/render/product/extra",
            "printable://contracts/../render",
            "printable://contracts/status/product",
        ] {
            assert!(
                read(
                    uri,
                    workflows::Availability {
                        head: true,
                        reconstruct: true,
                        depth: true,
                        object: true,
                        analyze: true,
                        image_to_3d: true,
                        photo_jobs: crate::recon::PhotoJobHistory::Retained,
                        library: true,
                    }
                )
                .is_none(),
                "accepted {uri}"
            );
        }
    }
}
