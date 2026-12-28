#![windows_subsystem = "windows"]

fn main() -> std::process::ExitCode {
    use openwave::vdev::ipc::{Attach, run_helper_all};

    let Ok(args) =
        std::env::args_os().skip(1).map(|arg| arg.into_string()).collect::<Result<Vec<_>, _>>()
    else {
        return std::process::ExitCode::FAILURE;
    };
    // One elevated run attaches every device it is given (multicat: one UAC prompt, not one per channel).
    match Attach::parse_many(args).and_then(run_helper_all) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(_) => std::process::ExitCode::FAILURE,
    }
}
