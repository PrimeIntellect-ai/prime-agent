fn main() {
    pa_types::memory_release::cap_thread_arenas();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) != Some("worker") {
        pa_daemon::worker::strip_inherited_worker_env();
    }
    let code = pa_cli::main_with_runtime(&args, &pa_cli::PrintRuntime);
    // Restore the Windows VT bit before process exit.
    pa_types::platform::console_restore();
    std::process::exit(code);
}
