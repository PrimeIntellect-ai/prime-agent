use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use pa_agent::types::ImageContent;

const DEFAULT_MAX_BYTES: usize = 4_500_000;

#[derive(Debug, Default, Clone, PartialEq)]
pub struct ProcessedFiles {
    pub text: String,
    pub images: Vec<ImageContent>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FileProcessingError {
    pub message: String,
}

pub fn process_file_arguments(
    file_args: &[String],
    cwd: &Path,
    auto_resize_images: bool,
) -> Result<ProcessedFiles, FileProcessingError> {
    let mut processed = ProcessedFiles::default();
    for file_arg in file_args {
        let resolved = pa_core::resolve_read_path(file_arg, &cwd.to_string_lossy());
        let absolute_path = PathBuf::from(&resolved);
        let metadata = std::fs::metadata(&absolute_path).map_err(|_| FileProcessingError {
            message: format!("Error: File not found: {resolved}"),
        })?;
        if metadata.len() == 0 {
            continue;
        }
        match pa_tui::image_load::load_image_from_path(&absolute_path) {
            Ok(Some(image)) => {
                if auto_resize_images && image.data.len() > DEFAULT_MAX_BYTES {
                    let _ = writeln!(
                    processed.text,
                    "<file name=\"{resolved}\">[Image omitted: could not be resized below the inline image size limit.]</file>"
                );
                    continue;
                }
                processed.images.push(ImageContent {
                    data: image.data,
                    mime_type: image.mime_type,
                });
                let _ = writeln!(processed.text, "<file name=\"{resolved}\"></file>");
            }
            // Not an image: embed the content in a file block (Node's utf-8 read decodes
            // invalid sequences lossily, so binary non-image files embed instead of failing).
            Ok(None) => {
                let bytes = std::fs::read(&absolute_path).map_err(|error| FileProcessingError {
                    message: format!("Error: Could not read file {resolved}: {error}"),
                })?;
                let content = String::from_utf8_lossy(&bytes);
                let _ = writeln!(
                    processed.text,
                    "<file name=\"{resolved}\">\n{content}\n</file>"
                );
            }
            Err(error) => {
                return Err(FileProcessingError {
                    message: format!("Error: Could not read file {resolved}: {error}"),
                });
            }
        }
    }
    Ok(processed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().to_path_buf();
        (dir, path)
    }

    #[test]
    fn text_files_embed_in_file_blocks() {
        let (_guard, dir) = temp_dir();
        let file = dir.join("notes.md");
        std::fs::write(&file, "the content").expect("write fixture");
        let processed = process_file_arguments(&[file.to_string_lossy().to_string()], &dir, true)
            .expect("process");
        assert_eq!(processed.images, Vec::new());
        assert_eq!(
            processed.text,
            format!(
                "<file name=\"{}\">\nthe content\n</file>\n",
                file.to_string_lossy()
            )
        );
    }

    #[test]
    fn relative_paths_resolve_against_the_cwd() {
        let (_guard, dir) = temp_dir();
        std::fs::write(dir.join("a.txt"), "relative").expect("write fixture");
        let processed =
            process_file_arguments(&["a.txt".to_string()], &dir, true).expect("process");
        assert!(processed.text.contains("relative"));
        assert!(processed.text.contains(&format!(
            "<file name=\"{}\">",
            dir.join("a.txt").to_string_lossy()
        )));
    }

    #[test]
    fn missing_file_fails_with_the_ts_error() {
        let (_guard, dir) = temp_dir();
        let missing = dir.join("nope.txt").to_string_lossy().to_string();
        let error = process_file_arguments(std::slice::from_ref(&missing), &dir, true).unwrap_err();
        assert_eq!(error.message, format!("Error: File not found: {missing}"));
    }

    #[test]
    fn empty_files_are_skipped() {
        let (_guard, dir) = temp_dir();
        let file = dir.join("empty.txt");
        std::fs::write(&file, "").expect("write fixture");
        let processed = process_file_arguments(&[file.to_string_lossy().to_string()], &dir, true)
            .expect("process");
        assert_eq!(processed, ProcessedFiles::default());
    }

    #[test]
    fn images_attach_as_base64_content() {
        let (_guard, dir) = temp_dir();
        let png: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
        ];
        let file = dir.join("pixel.png");
        std::fs::write(&file, png).expect("write fixture");
        let processed = process_file_arguments(&[file.to_string_lossy().to_string()], &dir, true)
            .expect("process");
        assert_eq!(processed.images.len(), 1);
        assert_eq!(processed.images[0].mime_type, "image/png");
        assert!(processed.text.contains(&format!(
            "<file name=\"{}\"></file>",
            file.to_string_lossy()
        )));
    }

    #[test]
    fn oversized_images_under_auto_resize_get_the_omitted_note() {
        let (_guard, dir) = temp_dir();
        let mut png = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend(std::iter::repeat_n(0u8, 4_000_000));
        let file = dir.join("huge.png");
        std::fs::write(&file, &png).expect("write fixture");
        let processed = process_file_arguments(&[file.to_string_lossy().to_string()], &dir, true)
            .expect("process");
        assert_eq!(processed.images, Vec::new());
        assert!(processed
            .text
            .contains("[Image omitted: could not be resized below the inline image size limit.]"));
    }

    #[test]
    fn non_utf8_files_embed_lossily() {
        let (_guard, dir) = temp_dir();
        let file = dir.join("blob.bin");
        std::fs::write(&file, [0xff, 0xfe, b'x']).expect("write fixture");
        let processed = process_file_arguments(&[file.to_string_lossy().to_string()], &dir, true)
            .expect("process");
        assert!(processed.text.contains('x'));
        assert!(processed.text.contains('\u{fffd}'));
        assert_eq!(processed.images, Vec::new());
    }

    #[test]
    fn auto_resize_off_attaches_the_raw_payload() {
        let (_guard, dir) = temp_dir();
        let mut png = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend(std::iter::repeat_n(0u8, 4_000_000));
        let file = dir.join("huge.png");
        std::fs::write(&file, &png).expect("write fixture");
        let processed = process_file_arguments(&[file.to_string_lossy().to_string()], &dir, false)
            .expect("process");
        assert_eq!(processed.images.len(), 1);
    }
}
