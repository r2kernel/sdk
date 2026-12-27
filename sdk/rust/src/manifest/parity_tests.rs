//! The manifest cases shared with the Python and C++ SDK tests.
//! `sdk/testdata/parity` describes how each file is run.
use std::path::PathBuf;

use serde_json::Value;

use super::test_support::{child_case, run_in_child, TestDirectory};
use crate::fake_control::Script;
use crate::yaml::shared_cases;
use crate::{Options, Running};
use super::*;

const PROBE: &str = "kind: r2kernel.subsystem\nversion: 1\nsubsystem: {name: probe, role: component}\n";
const EMPTY_DEPLOYMENT: &str = "kind: r2kernel.deployment\nversion: 1\nsubsystems: {}\n";

fn text<'a>(case: &'a Value, field: &str) -> &'a str {
    case[field].as_str().unwrap_or_else(|| panic!("{field} is not text in {case}"))
}

/// Runs every case of `file` in one child process with the standard dictionary.
fn validation_cases(test: &str, file: &str, count: usize) {
    if child_case().is_none() {
        return run_in_child(test, file, |_| {});
    }
    let cases = shared_cases(file);
    let failures = cases.iter().filter_map(|case| validation_failure(case).map(|failure| format!("{}: {failure}", text(case, "name"))));
    let failures = failures.collect::<Vec<_>>();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert_eq!(cases.len(), count, "{file} has a different number of cases; check that all of them are run");
}

fn validation_failure(case: &Value) -> Option<String> {
    let directory = TestDirectory::new();
    for (file, content) in case["files"].as_object().unwrap() {
        directory.write(file, content.as_str().unwrap());
    }
    let path = directory.path().join(text(case, "path"));
    let mut warnings = None;
    let loaded = match text(case, "load") {
        "subsystem" => load_subsystem_manifest(&path, None).map(drop),
        "robot" => load_robot_platform_manifest(&path).map(drop),
        "application" => load_application_manifest(&path).map(drop),
        "deployment" => load_deployment_manifest(&path).map(|deployment| warnings = Some(unresolved_interface_warnings(&deployment))),
        other => return Some(format!("unknown loader {other}")),
    };
    match (text(case, "expect"), loaded) {
        ("accept", Ok(())) => match case.get("warnings") {
            Some(expected) if serde_json::json!(warnings) != *expected => Some(format!("warnings {warnings:?} instead of {expected}")),
            _ => None,
        },
        ("reject", Err(error)) if error.to_string().contains(text(case, "error")) => None,
        (expected, loaded) => Some(format!("expected {expected} {:?}, got {loaded:?}", case.get("error"))),
    }
}

#[test]
fn shared_manifest_validation_cases() {
    validation_cases("manifest::parity_tests::shared_manifest_validation_cases", "manifest-validation.yaml", 67);
}

#[test]
fn shared_deployment_validation_cases() {
    validation_cases("manifest::parity_tests::shared_deployment_validation_cases", "deployment-validation.yaml", 54);
}

/// Each case runs in a process of its own, which starts in the working
/// directory and with the environment of the case.
#[test]
fn shared_manifest_search_cases() {
    let cases = shared_cases("manifest-search.yaml");
    if let Some(name) = child_case() {
        let case = cases.iter().find(|case| text(case, "name") == name).unwrap();
        return check_search(case, Path::new(&std::env::var_os("HOME").unwrap()).parent().unwrap());
    }
    let mut run = 0;
    for case in &cases {
        let directory = TestDirectory::new();
        let root = directory.path();
        for file in case["files"].as_array().unwrap() {
            let file = file.as_str().unwrap();
            directory.write(file, if file.ends_with("subsystem.yaml") { PROBE } else { EMPTY_DEPLOYMENT });
        }
        let working_directory = root.join(text(case, "cwd"));
        std::fs::create_dir_all(&working_directory).unwrap();
        run_in_child("manifest::parity_tests::shared_manifest_search_cases", text(case, "name"), |command| {
            command.current_dir(working_directory).env("HOME", root.join("home"));
            for (variable, value) in case.get("env").and_then(Value::as_object).into_iter().flatten() {
                command.env(variable, below(root, value.as_str().unwrap()));
            }
        });
        run += 1;
    }
    assert_eq!(run, 16, "manifest-search.yaml has a different number of cases; check that all of them are run");
}

fn below(root: &Path, value: &str) -> String {
    value.replace("<root>", root.to_str().unwrap())
}

fn check_search(case: &Value, root: &Path) {
    let user_data = text(case, "user_data");
    let user_data = if user_data.starts_with("./") { user_data.into() } else { root.join(user_data) };
    let option = |name: &str| case.get(name).and_then(Value::as_str).map(|path| PathBuf::from(below(root, path)));
    let subsystem = ManifestLoader::new(&RuntimeLibrary).unwrap().load_required_subsystem_manifest("probe", &user_data, option("manifest_path").as_deref());
    if let Some(expected) = case.get("error").and_then(Value::as_str) {
        let error = subsystem.unwrap_err().to_string();
        return assert!(error.contains(expected), "{error}");
    }
    let subsystem = subsystem.unwrap();
    assert_eq!(subsystem.path, root.join(text(case, "subsystem_manifest")));
    let deployment = ManifestLoader::new(&RuntimeLibrary).unwrap().load_deployment_manifest_if_needed(&subsystem, option("deployment_manifest_path").as_deref()).unwrap();
    assert_eq!(deployment.map(|deployment| deployment.path), case["deployment_manifest"].as_str().map(|path| root.join(path)));
}

/// Each case runs in a process of its own, as those of the manifest search.
#[test]
fn shared_user_data_cases() {
    let cases = shared_cases("user-data-folder.yaml");
    if let Some(name) = child_case() {
        let case = cases.iter().find(|case| text(case, "name") == name).unwrap();
        return check_user_data(case, std::env::current_dir().unwrap().parent().unwrap());
    }
    for case in &cases {
        let directory = TestDirectory::new();
        let root = directory.path();
        directory.write("work/subsystem.yaml", PROBE);
        for (file, content) in packaged_files(case) {
            directory.write(file, content);
        }
        run_in_child("manifest::parity_tests::shared_user_data_cases", text(case, "name"), |command| {
            command.current_dir(root.join("work"));
            if let Some(folder) = case.get("runtime_dir").and_then(Value::as_str) {
                command.env("R2KERNEL_PACKAGE_RUNTIME_DIR", below(root, folder));
            }
        });
    }
    assert_eq!(cases.len(), 7, "user-data-folder.yaml has a different number of cases; check that all of them are run");
}

fn packaged_files(case: &Value) -> impl Iterator<Item = (&str, &str)> {
    case.get("files").and_then(Value::as_object).into_iter().flatten().map(|(file, content)| (file.as_str(), content.as_str().unwrap()))
}

fn check_user_data(case: &Value, root: &Path) {
    let start = || {
        let mut options = Options::new("probe");
        options.user_data_path = case.get("user_data").and_then(Value::as_str).map(|path| below(root, path).into());
        Running::new(options, Script::default()).unwrap()
    };
    let config = root.join(text(case, "folder")).join("config");
    let mut settings = case["settings"].as_object().unwrap().clone();
    let subsystem = start();
    let ctx = subsystem.context();
    assert_eq!(ctx.config_data(), settings);
    assert_eq!(ctx.user_data_path(), config.parent().unwrap());
    assert_eq!(config.exists(), case["is_created"].as_bool().unwrap());
    assert!(config.with_file_name("log").is_dir());
    ctx.reload_config().unwrap();
    assert_eq!(ctx.config_data(), settings);
    ctx.set_config("saved", 1);
    ctx.save_config().unwrap();
    settings.insert("saved".into(), 1.into());
    assert_eq!(start().context().config_data(), settings);
    for (file, content) in packaged_files(case).filter(|(file, _)| root.join(file) != config) {
        assert_eq!(std::fs::read_to_string(root.join(file)).unwrap(), content);
    }
    for folder in ["work", "run", "data"] {
        let file = root.join(folder).join("userdata/config");
        let is_expected = file == config || packaged_files(case).any(|(name, _)| root.join(name) == file);
        assert_eq!(file.exists(), is_expected, "{}", file.display());
    }
}
