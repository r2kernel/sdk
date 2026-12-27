//! Writes the generated files of the SDK source tree from the standard spec
//! directory of the repository. With `--check` it only reports old files.
use std::collections::BTreeSet;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// The directory that belongs to the generator alone.
const OWNED: &str = "src/msg";

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let check = match arguments.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => false,
        ["--check"] => true,
        _ => {
            eprintln!("usage: r2kernel-standard-messages [--check]");
            return ExitCode::from(2);
        }
    };
    match run(check) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Returns whether the tree is current when it ends.
fn run(check: bool) -> Result<bool, Box<dyn Error>> {
    let sdk = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").canonicalize()?;
    let files = r2kernel_build::standard::generated_files(&sdk.join("../../spec"), &sdk)?;
    let mut old: BTreeSet<PathBuf> = BTreeSet::new();
    for (path, text) in &files {
        if std::fs::read_to_string(sdk.join(path)).ok().as_deref() != Some(text) {
            old.insert(path.clone());
        }
    }
    let mut existing = Vec::new();
    collect(&sdk, Path::new(OWNED), &mut existing)?;
    old.extend(existing.into_iter().filter(|path| !files.contains_key(path)));
    for path in &old {
        let file = sdk.join(path);
        if check {
            eprintln!("out of date: {}", file.display());
        } else if let Some(text) = files.get(path) {
            std::fs::create_dir_all(file.parent().unwrap_or(&sdk))?;
            std::fs::write(&file, text)?;
            println!("wrote {}", file.display());
        } else {
            std::fs::remove_file(&file)?;
            println!("removed {}", file.display());
        }
    }
    if check && !old.is_empty() {
        eprintln!("run `cargo run -p r2kernel-build --bin r2kernel-standard-messages`");
        return Ok(false);
    }
    println!("{} generated files are up to date", files.len());
    Ok(true)
}

/// The files below `directory`, by their path from `root`.
fn collect(root: &Path, directory: &Path, files: &mut Vec<PathBuf>) -> std::io::Result<()> {
    if !root.join(directory).exists() {
        return Ok(());
    }
    for entry in std::fs::read_dir(root.join(directory))? {
        let entry = entry?;
        let path = directory.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            collect(root, &path, files)?;
        } else {
            files.push(path);
        }
    }
    Ok(())
}
