pub(crate) mod bash;
mod cell;
#[cfg(test)]
mod golden_tests;

pub use cell::parse_ipython_bash_cell;
mod python;

pub use bash::{preview_bash_command, CodePreview, CodePreviewLanguage};
pub use python::{preview_ipython_code, python_statement_lines};
