use anyhow::{Context, Result};

pub(crate) fn editor_command() -> Option<String> {
    let configured = |name: &str| {
        std::env::var(name)
            .ok()
            .filter(|command| !command.is_empty())
    };
    configured("VISUAL").or_else(|| configured("EDITOR"))
}

pub(crate) async fn edit(command: &str, text: &str) -> Result<Option<String>> {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis())
        .unwrap_or_default();
    let path = std::env::temp_dir().join(format!("prime-agent-editor-{millis}.md"));
    // O_EXCL (`create_new`): the draft never follows or truncates a
    // pre-planted path or symlink, and 0600 keeps the prompt draft
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    // A path we did not create is not ours to delete: the cleanup runs on
    // every path past a successful create. The write handle is scoped to the
    // write: it drops before the editor child runs (a held-open handle is a
    // Windows sharing violation — the child could not rewrite the path).
    let written = (|| -> std::io::Result<()> {
        let mut file = options.open(&path)?;
        std::io::Write::write_all(&mut file, text.as_bytes())
    })();
    let outcome = if let Err(error) = written {
        Err(error).with_context(|| format!("write the editor draft to {}", path.display()))
    } else {
        // On win32 the editor child runs through the shell; elsewhere the program
        // runs directly with the temp path last.
        #[cfg(not(windows))]
        let mut editor = {
            let mut tokens = command.split(' ');
            let mut editor = tokio::process::Command::new(tokens.next().unwrap_or_default());
            editor.args(tokens);
            editor
        };
        #[cfg(windows)]
        let mut editor = {
            let mut editor = tokio::process::Command::new("cmd");
            editor.arg("/C").arg(command);
            editor
        };
        editor.arg(&path);
        match editor.status().await {
            Err(error) => {
                Err(error).with_context(|| format!("run the external editor `{command}`"))
            }
            Ok(status) if !status.success() => Ok(None),
            Ok(_) => match std::fs::read_to_string(&path) {
                Err(error) => Err(error)
                    .with_context(|| format!("read the edited draft back from {}", path.display())),
                Ok(saved) => Ok(Some(saved.strip_suffix('\n').unwrap_or(&saved).to_string())),
            },
        }
    };
    let _ = std::fs::remove_file(&path);
    outcome
}
