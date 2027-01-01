macro_rules! resources {
    () => {
        fn acp_mcp_manager(
            &self,
        ) -> Option<std::sync::Arc<std::sync::Mutex<pa_core::mcp::McpManager>>> {
            Some(std::sync::Arc::clone(&self.mcp))
        }

        /// The built session's assembled prompt (the export embeds it).
        fn export_system_prompt(
            &self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send + '_>> {
            Box::pin(async move {
                let session = self.session.lock().await.clone()?;
                Some(session.system_prompt().await)
            })
        }

        /// The built session's live tool registry mapped to the export's tools
        /// section (TS `state.tools`).
        fn export_tools(
            &self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<Vec<Value>>> + Send + '_>> {
            Box::pin(async move {
                let model = self.resolve_model().ok()?;
                self.ensure_core_session_async(&model).await.ok()?;
                let session = self.session.lock().await.clone()?;
                let state = session.session.agent().state().await;
                Some(pa_core::export_html::tools_section(&state.tools))
            })
        }

        /// The export's custom-tool pre-render, against the same registry as [`Self::export_tools`].
        fn export_rendered_tools(
            &self,
            entries: &[Value],
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<Value>> + Send + '_>> {
            let entries = entries.to_vec();
            Box::pin(async move {
                let model = self.resolve_model().ok()?;
                self.ensure_core_session_async(&model).await.ok()?;
                let session = self.session.lock().await.clone()?;
                let state = session.session.agent().state().await;
                let renderer = crate::session_export::ExportToolRenderer {
                    tools: &state.tools,
                };
                pa_core::export_html::pre_render_custom_tools(&entries, &renderer)
            })
        }

        fn connection_commands(
            &self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Vec<Value>> + Send + '_>> {
            Box::pin(async move {
                // This port builds the core session lazily; a read before any turn builds it now.
                if let Ok(model) = self.resolve_model() {
                    if let Err(error) = self.ensure_core_session_async(&model).await {
                        eprintln!("get_commands session build failed: {error:#}");
                        return Vec::new();
                    }
                }
                let guard = self.session.lock().await;
                let Some(engine) = guard.as_deref() else {
                    return Vec::new();
                };
                // Order: prompt templates, then skills.
                let mut commands = Vec::new();
                for template in engine.prompt_templates_snapshot() {
                    let mut entry = json!({
                        "name": template.name,
                        "source": "prompt",
                        "sourceInfo": template.source_info,
                    });
                    if let Some(hint) = &template.argument_hint {
                        entry["argumentHint"] = json!(hint);
                    }
                    if !template.description.is_empty() {
                        entry["description"] = json!(template.description);
                    }
                    commands.push(entry);
                }
                for skill in engine.skills_snapshot() {
                    let mut entry = json!({
                        "name": format!("skill:{}", skill.name),
                        "source": "skill",
                        "sourceInfo": skill.source_info,
                    });
                    if !skill.description.is_empty() {
                        entry["description"] = json!(skill.description);
                    }
                    commands.push(entry);
                }
                commands
            })
        }

        fn resource_snapshot(
            &self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Value> + Send + '_>> {
            Box::pin(async move {
                let session_id = {
                    let guard = self.session.lock().await;
                    match guard.as_deref() {
                        Some(engine) => engine.session.session_id().await,
                        None => {
                            return crate::engine::empty_resource_snapshot();
                        }
                    }
                };
                let guard = self.session.lock().await;
                let Some(engine) = guard.as_deref() else {
                    return crate::engine::empty_resource_snapshot();
                };
                let cwd = self.cwd().display().to_string();
                let mut skills = Vec::new();
                for skill in engine.skills_snapshot() {
                    let mut entry = json!({
                        "name": skill.name,
                        "filePath": skill.file_path.display().to_string(),
                        "sourceInfo": skill.source_info,
                    });
                    if !skill.description.is_empty() {
                        entry["description"] = json!(skill.description);
                    }
                    if let Some(artifact) = artifact_reference(
                        &session_id,
                        &cwd,
                        "skill",
                        &skill.file_path.display().to_string(),
                    ) {
                        entry["artifact"] = artifact;
                    }
                    skills.push(entry);
                }
                let mut prompts = Vec::new();
                for template in engine.prompt_templates_snapshot() {
                    let mut entry = json!({
                        "name": template.name,
                        "filePath": template.file_path,
                        "sourceInfo": template.source_info,
                    });
                    if !template.description.is_empty() {
                        entry["description"] = json!(template.description);
                    }
                    if let Some(hint) = &template.argument_hint {
                        entry["argumentHint"] = json!(hint);
                    }
                    if let Some(artifact) =
                        artifact_reference(&session_id, &cwd, "prompt", &template.file_path)
                    {
                        entry["artifact"] = artifact;
                    }
                    prompts.push(entry);
                }
                let mut context_files = Vec::new();
                for file in &engine.agents_files {
                    let mut entry = json!({ "path": file.path.display().to_string() });
                    if let Some(artifact) = artifact_reference(
                        &session_id,
                        &cwd,
                        "context_file",
                        &file.path.display().to_string(),
                    ) {
                        entry["artifact"] = artifact;
                    }
                    context_files.push(entry);
                }
                json!({
                    "contextFiles": context_files,
                    "skills": skills,
                    "prompts": prompts,
                    "themes": [],
                    "diagnostics": {
                        "skills": engine.skill_diagnostics_snapshot(),
                        "prompts": [],
                        "themes": [],
                    },
                })
            })
        }

        fn system_prompt(
            &self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<String>> + Send + '_>>
        {
            Box::pin(async move {
                // The core session builds lazily; a prompt read before any turn
                // builds it on the async path (the caller's runtime).
                let model = self.resolve_model()?;
                self.ensure_core_session_async(&model).await?;
                let engine = self
                    .session
                    .lock()
                    .await
                    .clone()
                    .expect("session built above");
                Ok(engine.system_prompt().await)
            })
        }

        fn tool_definition(
            &self,
            name: &str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<Value>> + Send + '_>> {
            let name = name.to_string();
            Box::pin(async move {
                let guard = self.session.lock().await;
                let engine = guard.as_deref()?;
                let state = engine.session.agent().state().await;
                let tool = state.tools.iter().find(|tool| tool.name() == name)?;
                Some(json!({
                    "name": tool.name(),
                    "label": tool.label(),
                    "description": tool.description(),
                    "parameters": tool.parameters(),
                }))
            })
        }
    };
}

pub(super) use resources;
