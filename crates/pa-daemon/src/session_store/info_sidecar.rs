use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::info::{session_info_cache, SessionScanState};

const INFO_SIDECAR_VERSION: u32 = 4;

#[derive(Serialize, Deserialize)]
struct InfoSidecar {
    version: u32,
    state: SessionScanState,
}

fn sidecar_path(path: &Path) -> PathBuf {
    path.with_extension("info-cache.json")
}

#[must_use]
pub(super) fn load(path: &Path) -> Option<SessionScanState> {
    let data = std::fs::read(sidecar_path(path)).ok()?;
    let sidecar: InfoSidecar = serde_json::from_slice(&data).ok()?;
    (sidecar.version == INFO_SIDECAR_VERSION).then_some(sidecar.state)
}

pub(crate) fn persist_info_sidecar(path: &Path) {
    let Some(state) = session_info_cache().lock().ok().and_then(|cache| {
        cache
            .states
            .get(path)
            .map(SessionScanState::clone_for_resume)
    }) else {
        return;
    };
    let temp = path.with_extension(format!("info-cache-{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        pa_core::platform::perms::set_private_mode(&mut options);
        let mut file = io::BufWriter::new(options.open(&temp)?);
        serde_json::to_writer(
            &mut file,
            &InfoSidecar {
                version: INFO_SIDECAR_VERSION,
                state,
            },
        )?;
        file.flush()?;
        pa_core::platform::rename_onto(&temp, &sidecar_path(path))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
}
