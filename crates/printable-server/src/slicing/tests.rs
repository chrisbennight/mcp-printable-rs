use super::*;
use crate::projects::{CreateParams, ProjectRequest};
use std::io::Write as _;

/// Write a stand-in program that a test runs straight away. Another process
/// writes it, because Linux refuses to run a file that is open for writing. If
/// this process wrote it, a program that another test starts at the same moment
/// could briefly hold a copy of the open file.
pub(super) fn write_program(path: &Path, script: impl AsRef<[u8]>) {
    let mut writer = std::process::Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 700 \"$1\"", "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = writer.stdin.take().unwrap();
    input.write_all(script.as_ref()).unwrap();
    drop(input);
    assert!(writer.wait().unwrap().success());
}

pub(super) fn fixture(root: &Path, delay: bool) -> Arc<SliceWorker> {
    let workspace = Arc::new(Workspace::open(Some(root), None).unwrap());
    projects::dispatch(
        &workspace,
        ProjectRequest::Create(CreateParams {
            project_id: "part".into(),
            name: "Part".into(),
            description: String::new(),
            adopt_existing: false,
            collection_id: None,
        }),
    )
    .unwrap();
    workspace
        .write_artifact(
            "projects/part/source.stl",
            b"retained original model",
            false,
        )
        .unwrap();
    let profiles = root.join("profiles");
    for (category, name, fields) in [
        (
            "machine",
            "printer",
            json!({"machine_start_gcode":"G28","nozzle_diameter":["0.4"]}),
        ),
        (
            "process",
            "process",
            json!({"compatible_printers":["printer"],"layer_height":"0.2"}),
        ),
        (
            "filament",
            "filament",
            json!({"compatible_printers":["printer"],"filament_type":["PLA"],"textured_plate_temp":["65"],"textured_plate_temp_initial_layer":["65"],"hot_plate_temp":["55"],"hot_plate_temp_initial_layer":["55"]}),
        ),
    ] {
        std::fs::create_dir_all(profiles.join(category)).unwrap();
        let mut profile = fields;
        profile["type"] = json!(category);
        profile["name"] = json!(name);
        profile["instantiation"] = json!("true");
        std::fs::write(
            profiles.join(category).join("profile.json"),
            serde_json::to_vec(&profile).unwrap(),
        )
        .unwrap();
    }
    std::fs::write(
        profiles.join("filament/filaments_color_codes.json"),
        br#"{"data":[],"total":0}"#,
    )
    .unwrap();
    let binary = root.join("fake-slicer");
    let script = if delay {
        "#!/usr/bin/python3\nimport sys,time\nwith open(sys.argv[sys.argv.index('--pipe')+1], 'w') as progress:\n progress.write('{\"message\":\"Generating supports\",\"total_percent\":25,\"plate_percent\":30,\"plate_index\":1,\"plate_count\":1}\\n')\n progress.flush()\n time.sleep(60)\n".to_owned()
    } else {
        format!(
            "#!/usr/bin/python3\nimport json,sys,pathlib\npathlib.Path({:?}).write_text(json.dumps(sys.argv))\np=pathlib.Path(sys.argv[sys.argv.index('--outputdir')+1])\n(p/'model.gcode.3mf').write_bytes(b'fake3mf')\n(p/'plate_1.gcode').write_text('M83\\n; CHANGE_LAYER\\n; FEATURE: Outer wall\\nG1 X10 E1\\n')\n",
            root.join("slicer-argv.json").to_str().unwrap()
        )
    };
    write_program(&binary, script);
    Arc::new(SliceWorker::new(
        workspace,
        Profiles::load(&profiles).unwrap(),
        binary,
    ))
}

fn params() -> PrepareParams {
    serde_json::from_value(json!({"project_id":"part","source":"source.stl","output_dir":"slice","build_plate":"Textured PEI Plate",
        "printer":{"name":"printer"},"process":{"name":"process"},"filaments":[{"name":"filament"}]})).unwrap()
}

#[test]
fn the_slicers_report_is_kept_as_it_is_with_every_substitution() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("result.json");
    let read = |text: &str| {
        std::fs::write(&path, text).unwrap();
        let (bytes, substitutions, warnings) = public_native_result(&path).unwrap();
        assert_eq!(bytes, text.as_bytes());
        (json!(substitutions), json!(warnings))
    };
    assert_eq!(read(r#"{"return_code":0}"#), (Value::Null, Value::Null));
    assert_eq!(
        read(r#"{"return_code":0,"warnings":[]}"#).0,
        json!({"state":"reported","keys":[]})
    );
    let mut warnings: Vec<_> = (0..40)
        .map(|index| json!({"class":"config_value_substituted","key":format!("setting_{index:02}"),"text":"from a to b"}))
        .collect();
    warnings.push(json!({"class":"config_value_substituted","text":"no key"}));
    let keys = read(&json!({"warnings":warnings}).to_string()).0["keys"].clone();
    assert_eq!(keys.as_array().unwrap().len(), 41);
    assert_eq!(keys[0], "setting_00");
    assert!(keys[40].as_str().unwrap().contains("no key"));
    let messages = read(&json!({"warnings":warnings}).to_string()).0["messages"].clone();
    assert_eq!(messages, json!(["from a to b", "no key"]));
    for state in [read("{").0, read("{").1] {
        assert_eq!(state["state"], "unavailable");
        assert!(state["reason"].as_str().unwrap().contains("not valid JSON"));
    }
}

#[tokio::test]
async fn successful_native_exit_retains_collision_findings_and_output_identities() {
    let directory = tempfile::tempdir().unwrap();
    let worker = fixture(directory.path(), false);
    let gcode = b"G90\nM83\nG1 X10 Y10 Z0.2\n; CHANGE_LAYER\n; LAYER_HEIGHT: 0.2\n; LINE_WIDTH: 0.4\n; FEATURE: Outer wall\nG1 X20 E1\n; FEATURE: Prime tower\nG1 X15 Y5\nG1 Y15 E1\n";
    std::fs::write(directory.path().join("fixture.gcode"), gcode).unwrap();
    let settings =
        json!({"printable_area":["0x0","100x0","100x100","0x100"],"bed_exclude_area":[]});
    let package = package::fixture::package(&[
        (
            "Metadata/project_settings.config",
            settings.to_string().as_bytes(),
        ),
        ("Metadata/plate_1.gcode", gcode),
        ("Metadata/plate_1.json", br#"{"bbox_objects":[{"id":1,"name":"part","bbox":[10,10,20,20]},{"id":1000,"name":"wipe_tower","bbox":[15,25,25,35]}]}"#),
    ]);
    std::fs::write(directory.path().join("fixture.3mf"), package).unwrap();
    write_program(
        &worker.binary,
        r#"#!/usr/bin/python3
import pathlib,shutil,sys
root=pathlib.Path(__file__).parent
output=pathlib.Path(sys.argv[sys.argv.index('--outputdir')+1])
shutil.copyfile(root/'fixture.3mf',output/'model.gcode.3mf')
shutil.copyfile(root/'fixture.gcode',output/'plate_1.gcode')
(output/'result.json').write_text('''{"return_code":0,"warnings":[
 {"class":"config_value_substituted","key":"ironing_type","file":"/private/staging/process.json","old_value":"invalid"},
 {"class":"config_value_substituted","key":"ironing_type"},
 {"class":"slicing_warning_non_critical","plate_id":1,"text":"It seems object /private/staging/a.stl has large overhangs. Please re-orient the object or enable support generation."}],
 "sliced_plates":[{"id":1,"warning_message":"It seems object /private/staging/a.stl has large overhangs. Please re-orient the object or enable support generation."}]}''')
"#,
    );
    let mut request = params();
    request.clearance.initial_position = Some(preflight::InitialPosition {
        position_mm: [0.; 3],
        source: "synthetic program start".into(),
    });
    worker.prepare(request).await.unwrap();
    let state = terminal(&worker).await;
    assert_eq!(state["status"], "completed", "{state}");
    assert_eq!(state["preflight"]["status"], "blocked");
    let plate = &state["preflight"]["plates"]["plate_1.gcode"];
    assert_eq!(plate["orca"]["path_conflicts"], "none_reported");
    assert_eq!(
        plate["orca"]["first_layer_estimate"]["nearest_object_box_gap_mm"],
        5.0
    );
    assert_eq!(plate["checks"]["tower_interference"], "failed");
    assert_eq!(plate["checks"]["bed"], "passed");
    assert_eq!(plate["checks"]["toolhead"], "unmeasured");
    assert_eq!(plate["toolpath_sha256"], provenance::digest(gcode));
    let (_, bytes) = worker
        .workspace
        .read_generated_bytes("projects/part/slice/preflight.json")
        .unwrap();
    assert_eq!(
        state["artifacts"]["preflight.json"]["sha256"],
        provenance::digest(&bytes)
    );
    let complete_report: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        state["preflight"]["report_sha256"],
        provenance::digest(&bytes)
    );
    assert_eq!(complete_report["status"], state["preflight"]["status"]);
    assert_eq!(
        complete_report["plates"]["plate_1.gcode"]["findings"],
        plate["findings"]
    );
    assert_eq!(plate["findings"].as_array().unwrap().len(), 1);
    let reference = serde_json::from_value(state["provenance"].clone()).unwrap();
    let retained = provenance::read(
        &worker.workspace,
        &reference,
        provenance::Kind::Slice,
        "part",
    )
    .unwrap();
    assert_eq!(retained.data["preflight"], state["preflight"]);
    assert_eq!(
        state["settings_substitutions"]["keys"],
        json!(["ironing_type"])
    );
    assert_eq!(
        state["native_warnings"],
        json!({"state":"reported","items":[{"kind":"large_overhangs","plate":1,
            "message":"It seems object /private/staging/a.stl has large overhangs. Please re-orient the object or enable support generation."}]})
    );
    assert_eq!(retained.data["native_warnings"], state["native_warnings"]);
    assert_eq!(
        retained.data["settings_substitutions"],
        state["settings_substitutions"]
    );
    assert_eq!(
        worker.status(handle(), false).await.unwrap()["settings_substitutions"],
        state["settings_substitutions"]
    );
    let (_, native_report) = worker
        .workspace
        .read_generated_bytes("projects/part/slice/result.json")
        .unwrap();
    let native: Value = serde_json::from_slice(&native_report).unwrap();
    assert_eq!(native["warnings"].as_array().unwrap().len(), 3);
    assert_eq!(native["warnings"][0]["old_value"], "invalid");
    assert_eq!(
        state["artifacts"]["result.json"]["sha256"],
        provenance::digest(&native_report)
    );
    // The terminal record is read through `slice_read` `status`.
    let schema = crate::tools::output::schema("slice_read");
    let schema = json!(schema.as_ref());
    assert!(jsonschema::is_valid(&schema, &state));
    let mut invalid_state = state.clone();
    invalid_state["settings_substitutions"]["keys"] = json!("ironing_type");
    assert!(!jsonschema::is_valid(&schema, &invalid_state));
    assert_eq!(
        worker.status(handle(), false).await.unwrap()["preflight"],
        state["preflight"]
    );
}

#[tokio::test]
async fn invalid_clearance_input_does_not_admit_native_work() {
    let directory = tempfile::tempdir().unwrap();
    let worker = fixture(directory.path(), false);
    let mut request = params();
    request.clearance.timeout_seconds = 0;
    assert!(worker.prepare(request).await.is_err());
    assert!(!directory.path().join("slicer-argv.json").exists());
    assert!(
        worker
            .workspace
            .read_generated_bytes("projects/part/slice/state.json")
            .is_err()
    );
}

#[tokio::test]
async fn invalid_or_stale_layout_controls_do_not_allocate_public_results_or_start_native_work() {
    for mode in ["automatic", "stl", "stale"] {
        let directory = tempfile::tempdir().unwrap();
        let worker = fixture(directory.path(), false);
        let mut request = params();
        request.layout =
            Some(serde_json::from_value(json!({"source_sha256":"a".repeat(64)})).unwrap());
        if mode == "automatic" {
            request.auto_arrange = true;
        }
        if mode == "stale" {
            worker
                .workspace
                .write_artifact("projects/part/source.3mf", b"current source bytes", false)
                .unwrap();
            request.source = "source.3mf".into();
        }
        let error = worker.prepare(request).await.unwrap_err();
        assert!(
            error.to_string().contains(match mode {
                "automatic" => "automatic arrangement and orientation",
                "stl" => "requires an authored 3MF",
                "stale" => "source changed since layout selection",
                _ => unreachable!(),
            }),
            "{error}"
        );
        assert!(!directory.path().join("slicer-argv.json").exists());
        assert!(!directory.path().join("projects/part/slice").exists());
    }
}

#[tokio::test]
async fn readiness_verifies_the_native_interface_profiles_and_busy_state() {
    use crate::worker_health::CapabilityState;
    let directory = tempfile::tempdir().unwrap();
    let worker = fixture(directory.path(), false);
    write_program(
        &worker.binary,
        "#!/bin/sh\nprintf 'OrcaSlicer-2.5.4:\\n--slice --export-3mf\\n'\n",
    );
    let startup = worker.probe_engine().await;
    assert_eq!(startup.state, CapabilityState::Ready);
    assert_eq!(startup.profile_counts.unwrap().printer, 1);
    let permit = worker.admission.acquire().await.unwrap();
    assert_eq!(worker.readiness(&startup).state, CapabilityState::Busy);
    drop(permit);
    assert_eq!(worker.readiness(&startup).state, CapabilityState::Ready);
    for script in [
        "#!/bin/sh\nprintf 'different interface\\n'\n",
        "#!/bin/sh\nprintf 'OrcaSlicer-2.5.41:\\n--slice --export-3mf\\n'\n",
    ] {
        write_program(&worker.binary, script);
        assert_eq!(
            worker.probe_engine().await.state,
            CapabilityState::Incompatible
        );
    }
}
fn handle() -> SliceHandle {
    SliceHandle {
        project_id: "part".into(),
        output_dir: "slice".into(),
    }
}

#[tokio::test]
async fn cancellation_and_retained_status_do_not_require_free_storage() {
    let directory = tempfile::tempdir().unwrap();
    let worker = fixture(directory.path(), false);
    worker
        .workspace
        .write_generated_bytes(
            "projects/part/slice/state.json",
            b"{\"status\":\"completed\"}",
            false,
        )
        .unwrap();
    let cancel = CancellationToken::new();
    *worker.active.lock().await = Some(Active {
        output: "projects/part/slice".into(),
        state: json!({"status":"running"}),
        cancel: cancel.clone(),
    });
    worker.workspace.configure_storage_budget(Some(1)).unwrap();
    let state = worker
        .dispatch(SliceRequest::Cancel(handle()))
        .await
        .unwrap();
    assert_eq!(state["cancel_requested"], true);
    assert!(cancel.is_cancelled());
    *worker.active.lock().await = None;
    assert_eq!(
        worker
            .dispatch(SliceRequest::Status(handle()))
            .await
            .unwrap()["status"],
        "completed"
    );
}

async fn terminal(worker: &Arc<SliceWorker>) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let state = worker.status(handle(), false).await.unwrap();
            if state["status"] != "running" {
                return state;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn large_material_selection_and_work_budget_reach_the_native_worker() {
    let directory = tempfile::tempdir().unwrap();
    let worker = fixture(directory.path(), false);
    let mut request = params();
    request.filaments = vec![request.filaments[0].clone(); 17];
    request.timeout_seconds = 7201;
    worker
        .prepare(request)
        .await
        .expect("native admission accepts caller budgets");
    assert_eq!(terminal(&worker).await["status"], "completed");
}

#[tokio::test]
async fn slot_colours_reach_the_native_slicer_and_invalid_colours_change_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let worker = fixture(directory.path(), false);
    let argv = || -> Vec<String> {
        serde_json::from_slice(&std::fs::read(directory.path().join("slicer-argv.json")).unwrap())
            .unwrap()
    };
    worker.prepare(params()).await.unwrap();
    assert_eq!(terminal(&worker).await["status"], "completed");
    assert!(!argv().contains(&"--filament-colour".to_owned()));

    let mut coloured = params();
    coloured.output_dir = "coloured".into();
    coloured.filaments.push(coloured.filaments[0].clone());
    coloured.filaments[1].colour = Some("c12e1fff".into());
    worker.prepare(coloured).await.unwrap();
    let state = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let state = worker
                .status(
                    SliceHandle {
                        project_id: "part".into(),
                        output_dir: "coloured".into(),
                    },
                    false,
                )
                .await
                .unwrap();
            if state["status"] != "running" {
                return state;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(state["status"], "completed", "{state}");
    assert_eq!(state["setup"]["filaments"][0]["colour"], Value::Null);
    assert_eq!(state["setup"]["filaments"][1]["colour"], "#C12E1FFF");
    let arguments = argv();
    let flag = arguments
        .iter()
        .position(|arg| arg == "--filament-colour")
        .unwrap();
    assert_eq!(arguments[flag + 1], ";#C12E1FFF");
    let (_, settings) = worker
        .workspace
        .read_generated_bytes("projects/part/coloured/settings.json")
        .unwrap();
    let settings: Value = serde_json::from_slice(&settings).unwrap();
    assert_eq!(settings["filament_colours"], json!([null, "#C12E1FFF"]));

    let mut invalid = params();
    invalid.output_dir = "invalid".into();
    invalid.filaments[0].colour = Some("blue".into());
    assert!(worker.prepare(invalid).await.is_err());
    assert!(
        worker
            .workspace
            .read_generated_bytes("projects/part/invalid/state.json")
            .is_err()
    );
}

#[tokio::test]
async fn native_conflict_blocks_before_toolpath_export() {
    let directory = tempfile::tempdir().unwrap();
    let worker = fixture(directory.path(), false);
    write_program(
        &worker.binary,
        r#"#!/usr/bin/python3
import pathlib,sys
output=pathlib.Path(sys.argv[sys.argv.index('--outputdir')+1])
(output/'result.json').write_text('{"return_code":-101,"plate_index":2,"error_string":"Conflicting paths near the rear edge"}')
sys.exit(155)
"#,
    );
    worker.prepare(params()).await.unwrap();
    let state = terminal(&worker).await;
    assert_eq!(state["status"], "failed");
    assert_eq!(state["preflight"]["status"], "blocked");
    assert_eq!(
        state["preflight"]["orca"],
        json!({"path_conflicts":"detected","plate":2,"return_code":-101})
    );
    let error = state["error"].as_str().unwrap();
    assert!(error.contains("plate 2"));
    assert!(error.contains("Conflicting paths near the rear edge"));
}

#[tokio::test]
async fn native_refusals_and_crashes_are_reported_plainly() {
    for (script, expected) in [
        (
            "#!/usr/bin/python3\nimport json,sys,pathlib\np=pathlib.Path(sys.argv[sys.argv.index('--outputdir')+1])\n(p/'result.json').write_text(json.dumps({'return_code':-64,'error_string':'source.stl is too close to exclusion area'}))\nsys.exit(192)\n",
            "OrcaSlicer refused the slice: source.stl is too close to exclusion area (return code -64)",
        ),
        (
            "#!/usr/bin/python3\nimport os\nos._exit(139)\n",
            "OrcaSlicer exited without reporting a failure (exit status: 139; result.json: No such file or directory (os error 2)), which usually means it crashed",
        ),
        (
            "#!/usr/bin/python3\nimport os\nos._exit(137)\n",
            "ran out of memory. Raise PRINTABLE_SLICER_MEMORY",
        ),
        (
            "#!/usr/bin/python3\nimport os\nos.kill(os.getpid(), 9)\n",
            "ran out of memory. Raise PRINTABLE_SLICER_MEMORY",
        ),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let worker = fixture(directory.path(), false);
        write_program(&worker.binary, script);
        worker.prepare(params()).await.unwrap();
        let state = terminal(&worker).await;
        assert_eq!(state["status"], "failed");
        let error = state["error"].as_str().unwrap();
        assert!(error.contains(expected), "{error}");
    }
}

#[tokio::test]
async fn completion_retains_source_and_rejects_duplicate_or_changed_review() {
    let directory = tempfile::tempdir().unwrap();
    let worker = fixture(directory.path(), false);
    let accepted = worker.prepare(params()).await.unwrap();
    assert_eq!(accepted["status"], "running");
    assert_eq!(accepted["setup"]["build_plate"], "Textured PEI Plate");
    assert_eq!(
        accepted["setup"]["filaments"][0]["bed_temperature_initial_layer"],
        json!(["65"])
    );
    let completed = terminal(&worker).await;
    assert_eq!(completed["status"], "completed", "{completed}");
    assert_eq!(
        completed["preflight"]["plates"]["plate_1.gcode"]["orca"]["path_conflicts"],
        "unavailable"
    );
    assert!(completed.get("settings_substitutions").is_none());
    assert!(worker.prepare(params()).await.is_err());
    let (_, source) = worker
        .workspace
        .read_artifact("projects/part/slice/source.stl")
        .unwrap();
    assert_eq!(source, b"retained original model");
    let request = || review::ReviewParams {
        slice: handle(),
        toolpath: "plate_1.gcode".into(),
        first_layer: 1,
        last_layer: 1,
        features: vec![],
        material: None,
        include_travel: false,
        camera: Some(serde_json::from_value(json!({"azimuth":45,"elevation":45})).unwrap()),
        export_segments: true,
        size: 128,
        timeout_seconds: 30,
    };
    assert_eq!(
        worker.review(request()).await.unwrap_err().code(),
        "native_capture_unavailable"
    );
    let reviewed = worker
        .review(review::ReviewParams {
            camera: None,
            ..request()
        })
        .await
        .unwrap();
    assert_eq!(reviewed["projection"], "top_xy");
    std::fs::write(
        directory.path().join("view.png"),
        package::fixture::png(128, 128),
    )
    .unwrap();
    write_program(
        &worker.binary,
        r#"#!/usr/bin/python3
import json,pathlib,sys
if '--help' in sys.argv:
 print("OrcaSlicer-2.5.4 --slice --export-3mf --capture-workspace select_lines")
 sys.exit()
assert sys.argv[1]=='--capture-workspace' and sys.argv[3].endswith('.gcode')
assert pathlib.Path("source.lines").read_bytes()==bytes([0,0,0,1])
view=json.loads(pathlib.Path(sys.argv[2]).read_text())
assert view['select_lines'] and view['coloring']=='feature'
view.update(kind='native_orca_toolpaths',representation='gcode_extrusions',
            engine=dict(name='OrcaSlicer',version='2.5.4',source_revision='fixture'),legend_rgb={'Outer wall':[10,20,30]})
pathlib.Path('capture.json').write_text(json.dumps(view))
pathlib.Path('capture.png').write_bytes(pathlib.Path(__file__).with_name('view.png').read_bytes())
"#,
    );
    let native = worker.review(request()).await.unwrap();
    assert_eq!(native["projection"], "orthographic");
    assert_eq!(native["legend_rgb"]["Outer wall"], json!([10, 20, 30]));
    assert_eq!(native["segment_sha256"], reviewed["segment_sha256"]);
    let (_, bytes) = worker
        .workspace
        .read_artifact(reviewed["segment_file"]["path"].as_str().unwrap())
        .unwrap();
    assert_eq!(reviewed["segment_sha256"], provenance::digest(&bytes));
    let moves: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        moves.as_array().unwrap().len(),
        reviewed["segments"].as_u64().unwrap() as usize
    );
    assert_eq!(moves[0]["layer"], 1);
    assert_eq!(moves[0]["to"], json!([10.0, 0.0, 0.0]));
    let contract = crate::resources::contracts::read(
        "printable://contracts/slice/review",
        crate::tools::workflows::Availability::default(),
    )
    .unwrap();
    jsonschema::validator_for(&contract["outputSchema"])
        .unwrap()
        .validate(&reviewed)
        .unwrap();
    let slice_ref = serde_json::from_value(completed["provenance"].clone()).unwrap();
    let review_ref = serde_json::from_value(reviewed["provenance"].clone()).unwrap();
    let manifest = provenance::read(
        &worker.workspace,
        &slice_ref,
        provenance::Kind::Slice,
        "part",
    )
    .unwrap();
    assert_eq!(
        manifest.data["source_sha256"],
        provenance::digest(b"retained original model")
    );
    assert_eq!(
        manifest.data["settings_sha256"],
        provenance::digest(&serde_json::to_vec(&manifest.data["settings"]).unwrap())
    );
    assert_eq!(manifest.data["engine"]["version"], ENGINE_VERSION);
    assert_eq!(manifest.data["design_evidence"]["status"], "unverified");
    let evidence = provenance::ImportEvidence {
        slice: Some(slice_ref),
        toolpath_review: Some(review_ref),
    };
    assert_eq!(
        provenance::verify_import(
            &worker.workspace,
            "part",
            &provenance::digest(b"fake3mf"),
            7,
            &evidence
        )
        .unwrap()["toolpath_review"],
        "matched_slice"
    );
    let (_, png) = worker
        .workspace
        .read_artifact(reviewed["image"]["path"].as_str().unwrap())
        .unwrap();
    let image = image::load_from_memory(&png).unwrap().to_rgb8();
    let background = image.get_pixel(0, 0);
    assert!(image.pixels().any(|pixel| pixel != background));
    worker
        .workspace
        .write_artifact("projects/part/slice/plate_1.gcode", b"changed", true)
        .unwrap();
    assert!(worker.review(request()).await.is_err());
    // A later mutable report cannot rewrite the retained review or manifest.
    let review_record = provenance::read(
        &worker.workspace,
        evidence.toolpath_review.as_ref().unwrap(),
        provenance::Kind::ToolpathReview,
        "part",
    )
    .unwrap();
    let (_, retained_png) = worker
        .workspace
        .read_artifact(
            review_record.data["image"]["artifact"]["path"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
    assert_eq!(
        provenance::digest(&retained_png),
        review_record.data["image"]["sha256"]
    );
    let restarted = Arc::new(SliceWorker::new(
        Arc::clone(&worker.workspace),
        Profiles::load(&directory.path().join("profiles")).unwrap(),
        directory.path().join("fake-slicer"),
    ));
    assert_eq!(
        restarted.status(handle(), false).await.unwrap()["status"],
        "completed"
    );
}

#[test]
fn settings_discovery_and_surface_selection_use_profile_overrides() {
    let directory = tempfile::tempdir().unwrap();
    let worker = fixture(directory.path(), false);
    let mut request = params();
    request.build_plate = setup::BuildPlate::HighTemp;
    request.filaments[0]
        .overrides
        .insert("hot_plate_temp_initial_layer".into(), json!(["60"]));
    request.filaments[0].colour = Some("#0a2ce3".into());
    let query = profiles::SettingsQuery {
        category: Category::Filament,
        profile: request.filaments[0].profile(),
        printer: None,
        query: "hot_plate_temp".into(),
        offset: 0,
        limit: 1,
    };
    let discovered = worker.profiles.settings(query).unwrap();
    assert_eq!(discovered["total"], 2);
    assert_eq!(discovered["next_offset"], 1);
    assert_eq!(discovered["settings"][0]["key"], "hot_plate_temp");
    assert_eq!(discovered["settings"][0]["overrideable"], true);
    let filament = worker
        .profiles
        .resolve(Category::Filament, &request.filaments[0].profile())
        .unwrap();
    let colours = [request.filaments[0].colour().unwrap()];
    let summary = setup::summary(&request, &json!({}), &json!({}), &[filament], &colours);
    assert_eq!(summary["project_plate"], 1);
    assert_eq!(summary["filaments"][0]["colour"], "#0A2CE3");
    assert_eq!(
        summary["filaments"][0]["bed_temperature_initial_layer"],
        json!(["60"])
    );
}

#[tokio::test]
async fn cancellation_releases_admission_and_unknown_running_state_is_interrupted() {
    let directory = tempfile::tempdir().unwrap();
    let worker = fixture(directory.path(), true);
    worker.prepare(params()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let state = worker.status(handle(), false).await.unwrap();
            if state["progress"]["total_percent"] == 25.0 {
                assert_eq!(state["status"], "running");
                assert_eq!(state["progress"]["message"], "Generating supports");
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let mut next = params();
    next.output_dir = "second".into();
    assert!(worker.prepare(next).await.is_err());
    worker
        .workspace
        .write_artifact(
            "projects/part/slice/state.json",
            b"edited invalid state",
            true,
        )
        .unwrap();
    assert_eq!(
        worker.status(handle(), false).await.unwrap()["status"],
        "running"
    );
    assert_eq!(
        worker.status(handle(), true).await.unwrap()["cancel_requested"],
        true
    );
    assert_eq!(terminal(&worker).await["status"], "cancelled");
    assert_eq!(worker.admission.available_permits(), 1);
    let interrupted = json!({"id":"orphan","status":"running","slice":handle()});
    worker
        .workspace
        .write_artifact(
            "projects/part/slice/state.json",
            &serde_json::to_vec(&interrupted).unwrap(),
            true,
        )
        .unwrap();
    assert_eq!(
        worker.status(handle(), false).await.unwrap()["status"],
        "interrupted"
    );
}

#[tokio::test]
async fn a_final_record_that_cannot_be_saved_keeps_its_outcome_and_the_cause() {
    let directory = tempfile::tempdir().unwrap();
    let worker = fixture(directory.path(), true);
    worker.prepare(params()).await.unwrap();
    // A directory in the record's place makes saving it fail.
    let record = directory.path().join("projects/part/slice/state.json");
    std::fs::remove_file(&record).unwrap();
    std::fs::create_dir(&record).unwrap();
    worker.status(handle(), true).await.unwrap();
    let state = terminal(&worker).await;
    assert_eq!(state["status"], "cancelled");
    assert_eq!(state["error"], "slice cancelled");
    let cause = worker
        .workspace
        .write_generated_bytes("projects/part/slice/state.json", b"{}", true)
        .unwrap_err()
        .to_string();
    let reported = state["persistence_error"].as_str().unwrap();
    assert!(reported.contains(&cause), "{reported} lacks {cause}");
    assert_eq!(worker.admission.available_permits(), 1);
    // A new slice in the same place replaces the kept record.
    std::fs::remove_dir_all(record.parent().unwrap()).unwrap();
    worker.prepare(params()).await.unwrap();
    worker.status(handle(), true).await.unwrap();
    let state = terminal(&worker).await;
    assert_eq!(state["status"], "cancelled");
    assert!(state.get("persistence_error").is_none(), "{state}");
}

/// Replace the fake slicer with one that exports a plate preview after
/// `delay` seconds, and otherwise slices as the fixture's does.
fn fake_preview(root: &Path, delay: f64) -> Vec<u8> {
    use base64::Engine as _;
    let mut png = Vec::new();
    image::RgbImage::from_pixel(8, 6, image::Rgb([220, 110, 70]))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    let script = format!(
        "#!/usr/bin/python3\nimport base64,json,pathlib,sys,time,zipfile\npathlib.Path({argv:?}).write_text(json.dumps(sys.argv))\np=pathlib.Path(sys.argv[sys.argv.index('--outputdir')+1])\nif 'preview.3mf' in sys.argv:\n time.sleep({delay})\n with zipfile.ZipFile(p/'preview.3mf','w') as z:\n  z.writestr('Metadata/plate_1.png', base64.b64decode({png:?}))\nelse:\n (p/'model.gcode.3mf').write_bytes(b'fake3mf')\n (p/'plate_1.gcode').write_text('M83\\n')\n",
        argv = root.join("slicer-argv.json").to_str().unwrap(),
        png = base64::engine::general_purpose::STANDARD.encode(&png),
    );
    let binary = root.join("fake-slicer");
    write_program(&binary, script);
    png
}

fn preview_params(source: &str) -> PreviewParams {
    PreviewParams {
        project_id: "part".into(),
        source: source.into(),
    }
}

#[tokio::test]
async fn previews_export_the_plate_picture_without_slicing() {
    let directory = tempfile::tempdir().unwrap();
    let worker = fixture(directory.path(), false);
    let png = fake_preview(directory.path(), 0.0);
    assert_eq!(
        worker.preview(preview_params("source.stl")).await.unwrap(),
        png
    );
    let argv: Vec<String> =
        serde_json::from_slice(&std::fs::read(directory.path().join("slicer-argv.json")).unwrap())
            .unwrap();
    assert!(!argv.iter().any(|arg| arg == "--slice"), "{argv:?}");
    let arrange = argv.iter().position(|arg| arg == "--arrange").unwrap();
    assert_eq!(argv[arrange + 1], "1", "a bare mesh is placed on the plate");
    assert_eq!(worker.admission.available_permits(), 1);
    assert!(!*worker.previewing.lock().unwrap());
    assert!(matches!(
        worker.preview(preview_params("notes.txt")).await,
        Err(PreviewError::Failed(_))
    ));
    assert!(matches!(
        worker.preview(preview_params("../outside.stl")).await,
        Err(PreviewError::Failed(_))
    ));
}

#[test]
fn cancelled_preview_keeps_admission_until_its_source_copy_finishes() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let directory = tempfile::tempdir().unwrap();
        let worker = fixture(directory.path(), false);
        let (started, waiting) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        let blocker = tokio::task::spawn_blocking(move || {
            started.send(()).unwrap();
            released.recv().unwrap();
        });
        waiting.await.unwrap();
        let pending = Arc::clone(&worker);
        let preview =
            tokio::spawn(async move { pending.preview(preview_params("source.stl")).await });
        tokio::time::timeout(Duration::from_secs(5), async {
            while !*worker.previewing.lock().unwrap() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        preview.abort();
        assert!(preview.await.unwrap_err().is_cancelled());
        assert_eq!(
            worker.admission.available_permits(),
            0,
            "the queued copy retains admission"
        );
        assert!(*worker.previewing.lock().unwrap());
        release.send(()).unwrap();
        blocker.await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while *worker.previewing.lock().unwrap() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(worker.admission.available_permits(), 1);
    });
}

#[tokio::test]
async fn previews_yield_to_slices_and_slices_wait_for_previews() {
    let directory = tempfile::tempdir().unwrap();
    // A running slice refuses a preview as busy.
    let worker = fixture(directory.path(), true);
    worker.prepare(params()).await.unwrap();
    assert_eq!(
        worker.preview(preview_params("source.stl")).await,
        Err(PreviewError::Busy)
    );
    worker.status(handle(), true).await.unwrap();
    terminal(&worker).await;

    // A slice requested during a preview waits for it instead of failing.
    fake_preview(directory.path(), 1.0);
    let previewing = Arc::clone(&worker);
    let preview =
        tokio::spawn(async move { previewing.preview(preview_params("source.stl")).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !*worker.previewing.lock().unwrap() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let mut next = params();
    next.output_dir = "second".into();
    let started = worker.prepare(next).await.unwrap();
    assert_eq!(started["status"], "running");
    assert!(preview.await.unwrap().is_ok());
}

/// A stand-in that records `chosen` nozzles when the caller chooses none, and
/// writes `toolpath` and `package` in place of a choice when they are given.
fn two_nozzle_fixture(root: &Path, toolpath: &str, package: &str) -> Arc<SliceWorker> {
    let single = fixture(root, false);
    std::fs::write(
        root.join("profiles/machine/profile.json"),
        json!({"type":"machine","name":"printer","instantiation":"true",
            "machine_start_gcode":"G28","nozzle_diameter":["0.4","0.4"]})
        .to_string(),
    )
    .unwrap();
    write_program(
        &single.binary,
        format!(
            r#"#!/usr/bin/python3
import json,pathlib,sys,zipfile
pathlib.Path({argv:?}).write_text(json.dumps(sys.argv))
out=pathlib.Path(sys.argv[sys.argv.index('--outputdir')+1])
chosen=sys.argv[sys.argv.index('--filament-map')+1] if '--filament-map' in sys.argv else '2,1'
toolpath={toolpath:?} or chosen
package={package:?} or chosen
(out/'plate_1.gcode').write_text('; filament_map = '+toolpath+'\nM83\n')
with zipfile.ZipFile(out/'model.gcode.3mf','w') as z:
    z.writestr('Metadata/slice_info.config','<config><plate><metadata key="filament_maps" value="'+package.replace(',',' ')+'"/></plate></config>')
"#,
            argv = root.join("slicer-argv.json").to_str().unwrap(),
        ),
    );
    Arc::new(SliceWorker::new(
        Arc::clone(&single.workspace),
        Profiles::load(&root.join("profiles")).unwrap(),
        single.binary.clone(),
    ))
}

fn two_filaments(nozzles: [Option<&str>; 2]) -> PrepareParams {
    let mut request = params();
    request.filaments = nozzles
        .map(|nozzle| serde_json::from_value(json!({"name":"filament","nozzle":nozzle})).unwrap())
        .to_vec();
    request
}

#[tokio::test]
async fn chosen_and_automatic_nozzles_are_reported() {
    for (nozzles, expected) in [
        (
            [Some("left"), Some("right")],
            json!({"source":"caller","plates":{"plate_1.gcode":["left","right"]}}),
        ),
        (
            [None, None],
            json!({"source":"orcaslicer","plates":{"plate_1.gcode":["right","left"]},
                "note":"The request did not choose nozzles; these were not checked against a printer."}),
        ),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let worker = two_nozzle_fixture(directory.path(), "", "");
        worker.prepare(two_filaments(nozzles)).await.unwrap();
        let state = terminal(&worker).await;
        assert_eq!(state["status"], "completed", "{state}");
        assert_eq!(state["nozzles"], expected);
        let argv: Vec<String> = serde_json::from_slice(
            &std::fs::read(directory.path().join("slicer-argv.json")).unwrap(),
        )
        .unwrap();
        let flags = argv
            .windows(4)
            .find(|w| w[0] == "--filament-map-mode")
            .map(<[_]>::to_vec);
        assert_eq!(
            flags,
            nozzles[0].map(
                |_| ["--filament-map-mode", "Manual", "--filament-map", "1,2"]
                    .map(str::to_owned)
                    .to_vec()
            )
        );
    }
}

#[tokio::test]
async fn looked_up_nozzles_are_reported_and_retained_with_the_reading() {
    let directory = tempfile::tempdir().unwrap();
    let worker = two_nozzle_fixture(directory.path(), "", "");
    let mut request = two_filaments([Some("left"), Some("right")]);
    request.loaded_on = Some(
        serde_json::from_value(json!({"printer_id":1,"ams_mapping":[4,0],"read_at_unix_ms":5}))
            .unwrap(),
    );
    worker.prepare(request).await.unwrap();
    let state = terminal(&worker).await;
    assert_eq!(state["status"], "completed", "{state}");
    assert_eq!(state["nozzles"]["source"], "printer_lookup");
    let reference = serde_json::from_value(state["provenance"].clone()).unwrap();
    let record = provenance::read(
        &worker.workspace,
        &reference,
        provenance::Kind::Slice,
        "part",
    )
    .unwrap();
    assert_eq!(
        record.data["request"]["loaded_on"],
        json!({"printer_id":1,"ams_mapping":[4,0],"read_at_unix_ms":5})
    );
}

#[tokio::test]
async fn a_slice_that_ignores_the_chosen_nozzles_publishes_nothing() {
    for (toolpath, package) in [("2,1", ""), ("", "2,1")] {
        let directory = tempfile::tempdir().unwrap();
        let worker = two_nozzle_fixture(directory.path(), toolpath, package);
        worker
            .prepare(two_filaments([Some("left"), Some("right")]))
            .await
            .unwrap();
        let state = terminal(&worker).await;
        assert_eq!(state["status"], "failed", "{state}");
        assert!(
            state["error"]
                .as_str()
                .unwrap()
                .contains("does not use the requested nozzles")
        );
        assert!(
            worker
                .workspace
                .stat_artifact("projects/part/slice/model.gcode.3mf")
                .is_err()
        );
    }
}

#[tokio::test]
async fn partial_and_single_nozzle_choices_are_refused() {
    let directory = tempfile::tempdir().unwrap();
    let single = fixture(directory.path(), false);
    let error = single
        .prepare(two_filaments([Some("left"), Some("right")]))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("two nozzles"), "{error}");

    let directory = tempfile::tempdir().unwrap();
    let twin = two_nozzle_fixture(directory.path(), "", "");
    let error = twin
        .prepare(two_filaments([Some("left"), None]))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("every filament"), "{error}");
    assert!(
        twin.workspace
            .read_generated_bytes("projects/part/slice/state.json")
            .is_err()
    );
}
