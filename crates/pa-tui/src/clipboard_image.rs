//! Reading an image from the system clipboard for editor paste: prefer a supported
//! image type (PNG, JPEG, GIF, WebP) and hand back the payload plus its mime type.
//! Every reader is best-effort: a missing tool, an empty clipboard, or an unsupported
//! type returns `None` (dropped, never sent). Native Windows and WSL use the
//! Windows clipboard through Windows PowerShell; the other platforms use local
//! clipboard helpers.

use std::time::Duration;

use tokio::process::Command;

use crate::image_load::{LoadedImage, SUPPORTED_IMAGE_MIME_TYPES};

const DEFAULT_LIST_TIMEOUT: Duration = Duration::from_secs(1);
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(3);
const DEFAULT_POWERSHELL_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_MAX_BUFFER_BYTES: usize = 50 * 1024 * 1024;

/// The Windows clipboard-to-PNG reader. `.NET` exposes the clipboard's `PNG`
/// stream, a copied image file, and the bitmap a screenshot places there; each
/// is written to the shell-quoted `$path` so Rust can sniff the bytes and detect
/// the actual type. The path is substituted by
/// [`powershell_clipboard_image_script`].
const POWERSHELL_CLIPBOARD_IMAGE_SCRIPT: &str = r"
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$path = '__PRIME_AGENT_CLIPBOARD_PATH__'
$data = [System.Windows.Forms.Clipboard]::GetDataObject()
if ($null -ne $data -and $data.GetDataPresent('PNG')) {
    $png = $data.GetData('PNG')
    if ($png -is [System.IO.MemoryStream]) {
        [System.IO.File]::WriteAllBytes($path, $png.ToArray())
        Write-Output 'ok'
        exit 0
    }
    if ($png -is [byte[]]) {
        [System.IO.File]::WriteAllBytes($path, $png)
        Write-Output 'ok'
        exit 0
    }
}
if ($null -ne $data -and $data.GetDataPresent([System.Windows.Forms.DataFormats]::FileDrop)) {
    $files = $data.GetData([System.Windows.Forms.DataFormats]::FileDrop)
    foreach ($file in $files) {
        if (($file -match '\.(png|jpe?g|gif|webp)$') -and (Test-Path -LiteralPath $file -PathType Leaf)) {
            try {
                [System.IO.File]::Copy($file, $path, $true)
                Write-Output 'ok'
                exit 0
            } catch {
            }
        }
    }
}
$image = [System.Windows.Forms.Clipboard]::GetImage()
if ($null -ne $image) {
    $image.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
    Write-Output 'ok'
    exit 0
}
Write-Output 'empty'
";

/// One clipboard image: the base64 payload plus its sniffed mime type.
pub type ClipboardImage = LoadedImage;

/// The clipboard-to-PNG PowerShell script for one Windows temp path.
fn powershell_clipboard_image_script(windows_path: &str) -> String {
    let escaped = windows_path.replace('\'', "''");
    POWERSHELL_CLIPBOARD_IMAGE_SCRIPT.replace("__PRIME_AGENT_CLIPBOARD_PATH__", &escaped)
}

/// Strip parameters from a mime type (`image/png; charset=...`).
fn base_mime_type(mime_type: &str) -> String {
    mime_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase()
}

/// The supported image type among `types`, in the `SUPPORTED_IMAGE_MIME_TYPES` order;
/// any other `image/*` type loses to `None` (it cannot be sent without a converter).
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

/// Run one command with a hard timeout; `None` on spawn failure, nonzero
/// exit, or timeout.
async fn run_command(program: &str, args: &[&str], timeout: Duration) -> Option<Vec<u8>> {
    let child = Command::new(program)
        .args(args)
        // Without the drop-kill, a hung converter keeps running past the
        // deadline — an orphaned direct child of the TUI.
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

/// Whether this is a WSL session.
fn is_wsl() -> bool {
    if std::env::var_os("WSL_DISTRO_NAME").is_some() || std::env::var_os("WSLENV").is_some() {
        return true;
    }
    std::fs::read_to_string("/proc/version").is_ok_and(|version| {
        version.contains("microsoft") || version.contains("Microsoft") || version.contains("WSL")
    })
}

/// Whether this is a Wayland session.
fn is_wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var("XDG_SESSION_TYPE").as_deref() == Ok("wayland")
}

/// Split a command's textual stdout into trimmed lines.
fn stdout_lines(stdout: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(stdout)
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect()
}

/// `wl-paste` (Wayland): list the offered types, pick the preferred
/// supported image type, read it without a trailing newline.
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

/// `xclip` (X11): enumerate `TARGETS`, then read the preferred supported
/// image type (trying each in order when no target matched).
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

/// Validate clipboard bytes by content (the clipboard-reported type may be wrong and
/// there is no converter to fall back on — content sniffing is this port's equivalent of
/// TS's Photon conversion). Returns the payload with the sniffed mime type, or `None`.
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

/// Reserve a fresh temp file for a clipboard image. The reader creates and
/// removes the file; WSL's Windows process writes it through the translated path.
fn clipboard_image_temp_path() -> Option<std::path::PathBuf> {
    let temp_dir = std::env::temp_dir();
    std::fs::create_dir_all(&temp_dir).ok()?;
    Some(temp_dir.join(format!("prime-agent-clip-{}.png", unique_suffix())))
}

/// Read the Windows clipboard image with PowerShell into `temp_path`, then
/// remove the temp file. `windows_path` is the path as the Windows process sees
/// it: the direct temp path on Windows, a `wslpath -w` translation under WSL.
async fn read_via_powershell_to(
    temp_path: &std::path::Path,
    windows_path: &str,
) -> Option<ClipboardImage> {
    let script = powershell_clipboard_image_script(windows_path);
    let output = run_command(
        "powershell.exe",
        &["-NoProfile", "-NonInteractive", "-STA", "-Command", &script],
        DEFAULT_POWERSHELL_TIMEOUT,
    )
    .await;
    let image = output
        .filter(|output| String::from_utf8_lossy(output).trim() == "ok")
        .and_then(|_| {
            crate::image_load::load_image_from_path(temp_path)
                .ok()
                .flatten()
        });
    let _ = std::fs::remove_file(temp_path);
    image
}

/// WSL: the Linux process reads the Windows clipboard through `powershell.exe`.
async fn read_via_powershell() -> Option<ClipboardImage> {
    let temp_path = clipboard_image_temp_path()?;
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
    read_via_powershell_to(&temp_path, &windows_path).await
}

/// Native Windows: PowerShell reads the local clipboard and writes its image
/// into the local temp path.
async fn read_via_windows_powershell() -> Option<ClipboardImage> {
    let temp_path = clipboard_image_temp_path()?;
    let windows_path = temp_path.to_str()?.to_string();
    read_via_powershell_to(&temp_path, &windows_path).await
}

/// A unique temp-file suffix: the per-process random hasher seeded by the
/// OS plus the current nanosecond clock.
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

/// macOS: a JavaScript-for-Automation script reads the pasteboard's PNG data and
/// writes it to a temp file, which we read back and remove. Non-PNG flavors are not read.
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

/// Read an image from the system clipboard, if one of the supported types is present.
/// Wayland tries `wl-paste` then `xclip`; WSL additionally falls through to PowerShell;
/// X11 uses `xclip`; macOS reads through osascript; native Windows uses PowerShell.
/// Termux exposes no clipboard image path.
pub async fn read_clipboard_image() -> Option<ClipboardImage> {
    // Verification seam (never set by the product): a harness without a display server
    // cannot drive the real clipboard readers, so a fixture file stands in for the
    // clipboard and travels the exact paste path from there.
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
        "windows" => read_via_windows_powershell().await,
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
    fn powershell_script_quotes_the_windows_path() {
        let script = powershell_clipboard_image_script(r"C:\Temp\it's shot.png");
        assert!(script.contains(r"$path = 'C:\Temp\it''s shot.png'"));
        assert!(!script.contains("__PRIME_AGENT_CLIPBOARD_PATH__"));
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
        // An unsupported image type is never selected.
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
