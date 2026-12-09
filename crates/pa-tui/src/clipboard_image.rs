use std::time::Duration;

use tokio::process::Command;

use crate::image_load::{LoadedImage, SUPPORTED_IMAGE_MIME_TYPES};

const DEFAULT_LIST_TIMEOUT: Duration = Duration::from_secs(1);
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(3);
const DEFAULT_POWERSHELL_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_MAX_BUFFER_BYTES: usize = 50 * 1024 * 1024;

pub type ClipboardImage = LoadedImage;

fn base_mime_type(mime_type: &str) -> String {
    mime_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase()
}

fn select_supported_image_mime_type(types: &[String]) -> Option<String> {
    let normalized: Vec<String> = types
        .iter()
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .map(base_mime_type)
        .collect();
    for preferred in SUPPORTED_IMAGE_MIME_TYPES {
        if let Some(found) = normalized.iter().find(|t| t.as_str() == preferred) {
            return Some(found.clone());
        }
    }
    None
}

async fn run_command(program: &str, args: &[&str], timeout: Duration) -> Option<Vec<u8>> {
    let child = Command::new(program)
        .args(args)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let Ok(Ok(output)) = tokio::time::timeout(timeout, child.wait_with_output()).await else {
        return None;
    };
    if !output.status.success() {
        return None;
    }
    if output.stdout.len() > DEFAULT_MAX_BUFFER_BYTES {
        return None;
    }
    Some(output.stdout)
}

fn is_wsl() -> bool {
    if std::env::var_os("WSL_DISTRO_NAME").is_some() || std::env::var_os("WSLENV").is_some() {
        return true;
    }
    std::fs::read_to_string("/proc/version").is_ok_and(|version| {
        version.contains("microsoft") || version.contains("Microsoft") || version.contains("WSL")
    })
}

fn is_wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var("XDG_SESSION_TYPE").as_deref() == Ok("wayland")
}

fn stdout_lines(stdout: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(stdout)
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect()
}

async fn read_via_wl_paste() -> Option<ClipboardImage> {
    let types =
        stdout_lines(&run_command("wl-paste", &["--list-types"], DEFAULT_LIST_TIMEOUT).await?);
    let selected = select_supported_image_mime_type(&types)?;
    let bytes = run_command(
        "wl-paste",
        &["--type", &selected, "--no-newline"],
        DEFAULT_READ_TIMEOUT,
    )
    .await?;
    clipboard_image_from_bytes(bytes)
}

async fn read_via_xclip() -> Option<ClipboardImage> {
    let targets = run_command(
        "xclip",
        &["-selection", "clipboard", "-t", "TARGETS", "-o"],
        DEFAULT_LIST_TIMEOUT,
    )
    .await
    .map(|stdout| stdout_lines(&stdout))
    .unwrap_or_default();
    let mut candidates: Vec<String> = Vec::new();
    if let Some(preferred) = select_supported_image_mime_type(&targets) {
        candidates.push(preferred);
    }
    candidates.extend(SUPPORTED_IMAGE_MIME_TYPES.iter().map(ToString::to_string));
    for mime_type in candidates {
        let bytes = run_command(
            "xclip",
            &["-selection", "clipboard", "-t", &mime_type, "-o"],
            DEFAULT_READ_TIMEOUT,
        )
        .await
        .filter(|bytes| !bytes.is_empty());
        if let Some(image) = bytes.and_then(clipboard_image_from_bytes) {
            return Some(image);
        }
    }
    None
}

fn clipboard_image_from_bytes(bytes: Vec<u8>) -> Option<ClipboardImage> {
    use base64::Engine;
    if bytes.is_empty() {
        return None;
    }
    let mime_type = crate::image_load::detect_supported_image_mime_from_bytes(&bytes)?;
    Some(ClipboardImage {
        data: base64::engine::general_purpose::STANDARD.encode(bytes),
        mime_type: mime_type.to_string(),
    })
}

async fn read_via_powershell() -> Option<ClipboardImage> {
    let temp_dir = std::env::temp_dir();
    std::fs::create_dir_all(&temp_dir).ok()?;
    let temp_path = temp_dir.join(format!("prime-agent-clip-{}.png", unique_suffix()));
    let windows_path = String::from_utf8_lossy(
        &run_command(
            "wslpath",
            &["-w", temp_path.to_str()?],
            DEFAULT_LIST_TIMEOUT,
        )
        .await?,
    )
    .trim()
    .to_string();
    if windows_path.is_empty() {
        return None;
    }
    let escaped_path = windows_path.replace('\'', "''");
    let script = [
        "Add-Type -AssemblyName System.Windows.Forms",
        "Add-Type -AssemblyName System.Drawing",
        format!("$path = '{escaped_path}'").as_str(),
        "$img = [System.Windows.Forms.Clipboard]::GetImage()",
        "if ($img) { $img.Save($path, [System.Drawing.Imaging.ImageFormat]::Png); Write-Output 'ok' } else { Write-Output 'empty' }",
    ]
    .join("; ");
    let output = run_command(
        "powershell.exe",
        &["-NoProfile", "-Command", &script],
        DEFAULT_POWERSHELL_TIMEOUT,
    )
    .await?;
    if String::from_utf8_lossy(&output).trim() != "ok" {
        return None;
    }
    let image = crate::image_load::load_image_from_path(&temp_path)
        .ok()
        .flatten();
    let _ = std::fs::remove_file(&temp_path);
    image
}

fn unique_suffix() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64),
    );
    hasher.write_u32(std::process::id());
    format!("{:016x}", hasher.finish())
}

async fn read_via_osascript() -> Option<ClipboardImage> {
    let temp_dir = std::env::temp_dir();
    std::fs::create_dir_all(&temp_dir).ok()?;
    let temp_path = temp_dir.join(format!("prime-agent-clip-{}.png", unique_suffix()));
    let path_str = temp_path.to_str()?.to_string();
    let script = format!(
        r"ObjC.import('Cocoa');
const pb = $.NSPasteboard.generalPasteboard;
const types = pb.types.allObjects;
if (!types.containsObject($.NSPasteboardTypePNG)) {{
    'empty'
}} else {{
    const data = pb.dataForType($.NSPasteboardTypePNG);
    const text = $.NSString.alloc.initWithDataEncoding(data, $.NSISOLatin1StringEncoding);
    text.writeToFileAtomicallyEncodingError('{path_str}', false, $.NSISOLatin1StringEncoding, null);
    'ok'
}}"
    );
    let output = run_command(
        "osascript",
        &["-l", "JavaScript", "-e", &script],
        DEFAULT_READ_TIMEOUT,
    )
    .await?;
    if String::from_utf8_lossy(&output).trim() != "ok" {
        return None;
    }
    let image = crate::image_load::load_image_from_path(&temp_path)
        .ok()
        .flatten();
    let _ = std::fs::remove_file(&temp_path);
    image
}

pub async fn read_clipboard_image() -> Option<ClipboardImage> {
    if let Some(path) = std::env::var_os("PRIME_AGENT_TEST_CLIPBOARD_IMAGE") {
        return std::fs::read(path)
            .ok()
            .and_then(clipboard_image_from_bytes);
    }
    if std::env::var_os("TERMUX_VERSION").is_some() {
        return None;
    }
    match std::env::consts::OS {
        "linux" => {
            let wsl = is_wsl();
            let wayland = is_wayland_session();
            let mut image = None;
            if wayland || wsl {
                image = read_via_wl_paste().await;
                if image.is_none() {
                    image = read_via_xclip().await;
                }
            }
            if image.is_none() && wsl {
                image = read_via_powershell().await;
            }
            if image.is_none() && !wayland {
                image = read_via_xclip().await;
            }
            image
        }
        "macos" => read_via_osascript().await,
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_mime_strips_parameters() {
        assert_eq!(base_mime_type(" image/PNG; charset=utf8 "), "image/png");
    }

    #[test]
    fn supported_type_selection_prefers_png_over_other_images() {
        let types = vec!["text/plain".to_string(), "image/webp".to_string()];
        assert_eq!(
            select_supported_image_mime_type(&types),
            Some("image/webp".to_string())
        );
        let mixed = vec![
            "image/webp".to_string(),
            "image/png".to_string(),
            "image/jpeg".to_string(),
        ];
        assert_eq!(
            select_supported_image_mime_type(&mixed),
            Some("image/png".to_string())
        );
        assert_eq!(
            select_supported_image_mime_type(&["image/bmp".to_string()]),
            None
        );
        assert_eq!(
            select_supported_image_mime_type(&["text/plain".to_string()]),
            None
        );
        assert_eq!(select_supported_image_mime_type(&[]), None);
    }

    #[test]
    fn stdout_lines_trim_and_drop_empty() {
        let stdout = b"image/png\r\ntext/plain\n\n\r\n";
        assert_eq!(stdout_lines(stdout), vec!["image/png", "text/plain"]);
    }

    #[test]
    fn unique_suffix_is_unique() {
        let a = unique_suffix();
        let b = unique_suffix();
        assert_ne!(a, b);
    }
}
