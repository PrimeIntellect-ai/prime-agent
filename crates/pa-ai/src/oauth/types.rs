use std::future::Future;
use std::pin::Pin;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthPrompt {
    pub message: String,
    pub placeholder: Option<String>,
    pub allow_empty: bool,
}

pub trait OAuthLoginUi: Send + Sync {
    fn on_auth(&self, url: &str, instructions: Option<&str>);
    fn on_prompt(
        &self,
        prompt: &OAuthPrompt,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + '_>>;
    fn on_progress(&self, message: &str);
    fn on_manual_code_input(
        &self,
    ) -> Option<Pin<Box<dyn Future<Output = Option<String>> + Send + '_>>>;
    fn is_cancelled(&self) -> bool {
        false
    }
}
