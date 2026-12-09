mod git;
mod manager;
mod npm;
mod process;
pub(crate) mod resolve;
pub mod resource_config;
mod source;
mod update;

#[cfg(test)]
mod tests;

pub use manager::{
    BundledSkillsDir, ConfiguredPackage, PackageManager, PackageManagerOptions, PackageUpdate,
    ProgressAction, ProgressEvent, ProgressEventKind, UserOrProject,
};
pub use resolve::{
    DisabledBy, MetadataSource, MissingSourceAction, PathMetadata, ResolvedPaths, ResolvedResource,
    ResourceOrigin, ResourceType,
};
pub use source::{parse_git_url, GitSource, LocalSource, NpmSource, ParsedSource, SourceScope};

use std::fmt::Write as _;
use std::path::PathBuf;

pub use crate::settings::CONFIG_DIR_NAME;

pub(crate) use npm::NETWORK_TIMEOUT_MS;

pub(crate) fn is_offline_mode_enabled() -> bool {
    pa_models::offline::is_catalog_offline()
}

pub(crate) fn package_dir() -> PathBuf {
    if let Ok(env_dir) = std::env::var("PI_PACKAGE_DIR") {
        if !env_dir.is_empty() {
            return expand_tilde(&env_dir);
        }
    }
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe_dir_of(&exe))
        .unwrap_or_else(|| PathBuf::from("."))
}

// A launcher symlink (the Homebrew formula's bin link) must resolve, or the payload beside the real binary is invisible.
#[must_use]
pub fn exe_dir_of(exe: &std::path::Path) -> Option<PathBuf> {
    let is_symlink =
        std::fs::symlink_metadata(exe).is_ok_and(|metadata| metadata.file_type().is_symlink());
    let resolved = if is_symlink {
        exe.canonicalize().ok()?
    } else {
        exe.to_path_buf()
    };
    resolved.parent().map(std::path::Path::to_path_buf)
}

#[must_use]
pub fn readme_path() -> PathBuf {
    let explicit_package_dir = std::env::var("PI_PACKAGE_DIR").is_ok_and(|value| !value.is_empty());
    resolve_readme_path(
        &package_dir(),
        (!explicit_package_dir).then(source_checkout_root).flatten(),
    )
}

fn resolve_readme_path(
    package_dir: &std::path::Path,
    fallback_root: Option<&std::path::Path>,
) -> PathBuf {
    let packaged = package_dir.join("README.md");
    if packaged.is_file() {
        return packaged;
    }
    if let Some(root) = fallback_root {
        let source_checkout = root.join("README.md");
        if source_checkout.is_file() {
            return source_checkout;
        }
    }
    packaged
}

fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" {
        return home_dir();
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    PathBuf::from(path)
}

fn home_dir() -> PathBuf {
    pa_types::platform::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

pub(crate) fn source_checkout_root() -> Option<&'static std::path::Path> {
    static ROOT: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    ROOT.get_or_init(|| {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .map(std::path::Path::to_path_buf)
    })
    .as_deref()
}

#[must_use]
pub fn get_bundled_skills_dir() -> PathBuf {
    let packaged = package_dir().join("skills");
    if packaged.is_dir() {
        return packaged;
    }
    if let Some(root) = source_checkout_root() {
        let source_checkout = root.join("skills");
        if source_checkout.is_dir() {
            return source_checkout;
        }
    }
    packaged
}

pub(crate) fn temporary_dir(prefix: &str, suffix: Option<&str>) -> PathBuf {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    hasher.update(format!("{prefix}-{}", suffix.unwrap_or_default()).as_bytes());
    let digest = hasher.finalize();
    let hash: String = digest[..4].iter().fold(String::new(), |mut output, byte| {
        let _ = write!(output, "{byte:02x}");
        output
    });
    std::env::temp_dir()
        .join("pi-extensions")
        .join(prefix)
        .join(&hash)
        .join(suffix.unwrap_or_default())
}

#[cfg(test)]
pub(crate) mod test_support {
    pub(crate) static ENV_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());
}
