#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
#![allow(clippy::too_many_lines)]
#![allow(clippy::struct_excessive_bools, clippy::fn_params_excessive_bools)]
#![allow(clippy::large_futures)]
#![allow(clippy::unnecessary_wraps)]

use anyhow::{Context, Result};
use clap::Parser;
use pa_tui::app::{render_frame_text, run_app, AppOptions};
use pa_tui::session::{JsonlSessionStream, SessionStream, TranscriptItem};
use pa_tui::theme::{ColorMode, Theme};
use pa_tui::view::AgentView;

#[derive(Parser, Debug)]
#[command(
    name = "pa-tui-replay",
    about = "Replay a prime-agent session in the TUI"
)]
struct Args {
    session: Option<String>,
    #[arg(long, default_value = "prime")]
    theme: String,
    #[arg(long)]
    frame: Option<String>,
    #[arg(long, default_value_t = false)]
    color: bool,
    #[arg(long, default_value_t = false)]
    show_thinking: bool,
    #[arg(long, default_value_t = false)]
    panic_exit: bool,
}

fn newest_session() -> Result<std::path::PathBuf> {
    let dir = pa_types::platform::home_dir()
        .context("home directory not found (HOME, or USERPROFILE on Windows)")?
        .join(".prime/agent/sessions");
    let mut best: Option<(std::time::SystemTime, std::path::PathBuf)> = None;
    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let mtime = entry.metadata()?.modified()?;
        if best.as_ref().is_none_or(|(t, _)| mtime > *t) {
            best = Some((mtime, path));
        }
    }
    best.map(|(_, p)| p)
        .context("no session files found in ~/.prime/agent/sessions")
}

fn main() -> Result<()> {
    if let Err(error) = replay() {
        pa_types::platform::console_restore();
        return Err(error);
    }
    pa_types::platform::console_restore();
    Ok(())
}

fn replay() -> Result<()> {
    let args = Args::parse();
    let path = match &args.session {
        Some(p) => std::path::PathBuf::from(p),
        None => newest_session()?,
    };
    let stream = JsonlSessionStream::from_path(&path)?;
    let _ = args.show_thinking;

    if let Some(size) = &args.frame {
        let (w, h) = size
            .split_once('x')
            .and_then(|(w, h)| Some((w.parse::<u16>().ok()?, h.parse::<u16>().ok()?)))
            .context("--frame expects WxH, e.g. 80x24")?;
        let theme = Theme::builtin(&args.theme, ColorMode::TrueColor);
        let mut view = AgentView::new(theme);
        let mut stream: Box<dyn SessionStream> = Box::new(stream);
        while let pa_tui::session::SessionEvent::Item(item) = stream.poll()? {
            if let TranscriptItem::ModelChange { provider, model_id } = &item {
                view.chrome.model_id = Some(model_id.clone());
                view.chrome.model_provider = Some(provider.clone());
            }
            view.push(item);
        }
        for line in render_frame_text(&mut view, w, h) {
            println!("{line}");
        }
        let _ = &args.color;
        return Ok(());
    }

    let options = AppOptions {
        theme: args.theme.clone(),
        panic_after_frame: args.panic_exit,
        ..Default::default()
    };
    run_app(
        Box::new(stream),
        &options,
        Box::new(|text| {
            let _ = text;
        }),
    )
}
