use super::{
    fs, json, new_entry_id, Context, HashMap, PathBuf, Result, Serialize, SessionEntry,
    SessionFile, SessionHeader, Value, Write,
};

impl SessionEntry {
    fn new(
        type_: &str,
        parent_id: Option<String>,
        used: &HashMap<String, usize>,
        fields: Value,
        timestamp: &str,
    ) -> Self {
        SessionEntry {
            type_: type_.to_string(),
            id: new_entry_id(used),
            parent_id,
            timestamp: timestamp.to_string(),
            fields,
        }
    }
}

impl SessionFile {
    pub(crate) fn persist_appended(&self, start: usize) -> Result<()> {
        let mut bytes = Vec::new();
        for entry in &self.entries[start..] {
            write_line(&mut bytes, entry)?;
        }
        match &self.lease {
            Some(lease) => lease.append(&self.path, &bytes)?,
            None => pa_core::session::window::append_cached(
                &self.path,
                &bytes,
                pa_core::session::window::AppendOwnership::Unleased,
            )?,
        }
        if let Some(traces) = &self.trace_upload {
            traces.persisted(&self.path);
        }
        Ok(())
    }

    pub fn append_entry(&mut self, type_: &str, fields: Value) -> String {
        let parent_id = self.leaf_id.clone();
        let mut entry = SessionEntry::new(
            type_,
            parent_id,
            &self.by_id,
            fields,
            &crate::util::now_iso(),
        );
        if self.window.is_some() {
            entry.id = uuid::Uuid::new_v4().to_string();
        }
        let id = entry.id.clone();
        self.push_index(entry);
        id
    }

    pub fn append_message(&mut self, message: &Value) -> String {
        self.append_entry("message", serde_json::json!({ "message": message }))
    }

    pub fn append_session_state(&mut self, status: &str) -> String {
        self.append_entry(
            "session_state",
            serde_json::json!({ "state": { "status": status } }),
        )
    }

    pub fn append_session_info(&mut self, name: &str) -> String {
        self.append_entry("session_info", serde_json::json!({ "name": name.trim() }))
    }

    pub fn append_model_change(&mut self, provider: &str, model_id: &str) -> String {
        self.append_entry(
            "model_change",
            serde_json::json!({ "provider": provider, "modelId": model_id }),
        )
    }

    pub fn append_thinking_level_change(&mut self, level: &str) -> String {
        self.append_entry(
            "thinking_level_change",
            serde_json::json!({ "thinkingLevel": level }),
        )
    }

    /// # Errors
    pub fn rewrite(&self) -> Result<()> {
        anyhow::ensure!(
            self.window.is_none(),
            "full history required before rewriting session"
        );
        let path = self.path.as_path();
        let Some(path) = (if path.as_os_str().is_empty() {
            None
        } else {
            Some(path)
        }) else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create session dir {}", parent.display()))?;
        }
        let temp = path.with_extension(format!("jsonl.tmp-{}", std::process::id()));
        {
            let mut options = fs::OpenOptions::new();
            options.create(true).write(true).truncate(true);
            pa_core::platform::perms::set_private_mode(&mut options);
            let file = options
                .open(&temp)
                .with_context(|| format!("create {}", temp.display()))?;
            let mut writer = std::io::BufWriter::new(file);
            write_line(&mut writer, &session_header_line(&self.header))?;
            for entry in &self.entries {
                write_line(&mut writer, entry)?;
            }
            writer.flush()?;
            writer.get_ref().sync_all()?;
        }
        pa_core::platform::rename_onto(&temp, path)
            .with_context(|| format!("persist {}", path.display()))?;
        if let Some(traces) = &self.trace_upload {
            traces.persisted(&self.path);
        }
        Ok(())
    }

    /// # Errors
    pub fn persist_entry(&mut self, entry_type: &str, fields: Value) -> Result<String> {
        self.persist_entry_at(entry_type, fields, &crate::util::now_iso())
    }

    /// # Errors
    pub fn mark_anthropic_warning_shown(&mut self) -> Result<()> {
        self.persist_entry(
            "custom",
            json!({
                "customType": pa_core::session::ANTHROPIC_WARNING_SHOWN_CUSTOM_TYPE,
                "data": { "shown": true },
            }),
        )?;
        self.anthropic_warning_shown = true;
        Ok(())
    }

    /// # Errors
    pub fn persist_entry_at(
        &mut self,
        entry_type: &str,
        fields: Value,
        timestamp: &str,
    ) -> Result<String> {
        let mut entry = SessionEntry::new(
            entry_type,
            self.leaf_id.clone(),
            &self.by_id,
            fields,
            timestamp,
        );
        // A windowed index lacks the pre-window IDs, so the short minted ID could
        // collide with unloaded history; a UUID cannot (same rule as `append_entry`).
        if self.window.is_some() {
            entry.id = uuid::Uuid::new_v4().to_string();
        }
        self.persist_built_entry(entry)
    }

    /// The durable-append core: the entry arrives fully built (its id
    /// included), its line reaches the file first, and the entry joins the
    /// index only after, so a failed append leaves no indexed row a reload
    /// would resurface as the leaf.
    ///
    /// # Errors
    ///
    /// Returns an error when the store only holds a window without a file,
    /// or the append, flush, sync, or the bootstrap rewrite fails.
    pub(super) fn persist_built_entry(&mut self, mut entry: SessionEntry) -> Result<String> {
        entry.parent_id.clone_from(&self.leaf_id);
        anyhow::ensure!(
            self.window.is_none() || self.path.exists(),
            "window-backed session file is missing"
        );
        let id = entry.id.clone();
        if !self.path.as_os_str().is_empty() && self.path.exists() {
            let mut bytes = Vec::new();
            write_line(&mut bytes, &entry)?;
            match &self.lease {
                Some(lease) => lease.append(&self.path, &bytes)?,
                None => pa_core::session::window::append_cached(
                    &self.path,
                    &bytes,
                    pa_core::session::window::AppendOwnership::Unleased,
                )
                .with_context(|| format!("append to {}", self.path.display()))?,
            }
            self.push_index(entry);
            if let Some(traces) = &self.trace_upload {
                traces.persisted(&self.path);
            }
        } else {
            let previous_leaf = self.leaf_id.clone();
            self.push_index_inner(entry, false);
            if let Err(error) = self.rewrite() {
                self.unindex_last();
                self.set_leaf(previous_leaf);
                return Err(error);
            }
            self.fold_attribution_id(&id);
        }
        if let (Some(sink), Some(entry)) = (&self.usage_row_sink.0, self.entry(&id)) {
            if let Some((usage, billed)) = crate::session_usage::store_usage_row(entry) {
                sink(&super::UsageRow {
                    session_file: &self.path,
                    id: &id,
                    usage,
                    billed,
                });
            }
        }
        Ok(id)
    }

    pub fn set_path(&mut self, path: PathBuf) {
        if self.path != path {
            self.lease = None;
        }
        self.path = path;
    }
}

#[must_use]
pub fn session_header_line(header: &SessionHeader) -> Value {
    let value = serde_json::to_value(header).unwrap_or(Value::Null);
    let Some(object) = value.as_object() else {
        return json!({ "type": "session" });
    };
    let mut ordered = serde_json::Map::new();
    ordered.insert("type".to_string(), Value::String("session".to_string()));
    ordered.extend(
        object
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    Value::Object(ordered)
}

fn write_line<T: Serialize>(writer: &mut impl Write, value: &T) -> Result<()> {
    let mut line = serde_json::to_string(value)?;
    line.push('\n');
    writer.write_all(line.as_bytes())?;
    Ok(())
}
