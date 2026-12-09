use std::sync::Arc;

use crate::models::ResolvedImageModel;

pub type ImageRouteDecisionFn = Arc<
    dyn Fn(bool, pa_types::ai::ModelThinkingLevel) -> Result<Option<ResolvedImageModel>, String>
        + Send
        + Sync,
>;

pub type ImageRouteTargetSwapFn = Arc<dyn Fn(Option<&ResolvedImageModel>) + Send + Sync>;

#[derive(Clone)]
pub struct ImageModelRouter {
    pub decide: ImageRouteDecisionFn,
    pub swap_target: ImageRouteTargetSwapFn,
}

impl std::fmt::Debug for ImageModelRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImageModelRouter").finish_non_exhaustive()
    }
}
