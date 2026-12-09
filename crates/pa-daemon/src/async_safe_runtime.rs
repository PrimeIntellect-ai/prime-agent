use std::ops::Deref;

pub(crate) struct AsyncSafeRuntime {
    runtime: Option<tokio::runtime::Runtime>,
}

impl AsyncSafeRuntime {
    pub(crate) fn new_multi_thread() -> anyhow::Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        Ok(Self {
            runtime: Some(runtime),
        })
    }

    pub(crate) fn new_current_thread() -> anyhow::Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        Ok(Self {
            runtime: Some(runtime),
        })
    }
}

impl Deref for AsyncSafeRuntime {
    type Target = tokio::runtime::Runtime;

    fn deref(&self) -> &Self::Target {
        self.runtime.as_ref().expect("engine runtime present")
    }
}

impl Drop for AsyncSafeRuntime {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            std::thread::Builder::new()
                .name("engine-runtime-drop".to_string())
                .spawn(move || drop(runtime))
                .ok();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_from_an_async_context_does_not_panic() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        rt.block_on(async {
            let engine_runtime = AsyncSafeRuntime::new_multi_thread().expect("engine runtime");
            engine_runtime.spawn(async {});
            drop(engine_runtime);
        });
    }
}
