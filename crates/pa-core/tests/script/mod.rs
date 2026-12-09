use std::path::Path;

pub fn write_executable(path: &Path, contents: &str) {
    let status = std::process::Command::new("sh")
        .args(["-c", "printf %s \"$1\" > \"$0\" && chmod 700 \"$0\""])
        .arg(path)
        .arg(contents)
        .status()
        .expect("spawn sh");
    assert!(status.success(), "write {}", path.display());
}
