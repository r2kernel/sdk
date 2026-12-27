//! Files and processes for the tests of manifests and resources.
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Names the case that a child process runs.
const CASE_ENV: &str = "R2KERNEL_RUST_TEST_CASE";
const SPEC_ROOT_ENV: &str = "R2KERNEL_SPEC_ROOT";

/// The dictionary next to this crate.
pub fn standard_dictionary() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec").canonicalize().unwrap()
}

/// A directory that is removed at the end of a test.
pub struct TestDirectory(PathBuf);

impl TestDirectory {
    pub fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!("r2kernel-manifest-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn write(&self, relative: &str, text: &str) -> PathBuf {
        let path = self.0.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The case this process was started for by [`run_in_child`].
pub fn child_case() -> Option<String> {
    std::env::var(CASE_ENV).ok()
}

/// Runs `test` of this file again in a process of its own, where
/// [`child_case`] is `case`. The environment and the working directory belong
/// to the whole process, so a test that needs its own must not share one.
pub fn run_in_child(test: &str, case: &str, prepare: impl FnOnce(&mut Command)) {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", test, "--nocapture", "--test-threads=1"]).env(CASE_ENV, case).env(SPEC_ROOT_ENV, standard_dictionary());
    for variable in ["R2KERNEL_SUBSYSTEM_MANIFEST", "R2KERNEL_DEPLOYMENT_MANIFEST", "R2KERNEL_SPEC_PATH", "R2KERNEL_CONTRACT_SPEC_ROOTS",
                     "R2KERNEL_BINDINGS", "R2KERNEL_PACKAGE_RUNTIME_DIR"] {
        command.env_remove(variable);
    }
    prepare(&mut command);
    let output = command.output().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success() && text.contains("1 passed"), "{test}, case {case}:\n{text}");
}
