//! `claude-duo`: the product's command. All the work is done by the `hcom`
//! executable installed next to it, under `hcom duo`; an unrelated hcom
//! elsewhere on PATH is never used.

use std::process::{Command, exit};

#[path = "../duo/stdio.rs"]
mod stdio;

/// Ctrl-C reaches both processes. The engine decides what it means; the
/// launcher only has to outlive it, to pass its exit code on.
#[cfg(windows)]
fn leave_ctrl_c_to_the_engine() {
    unsafe extern "system" fn ignore(_: u32) -> i32 {
        1
    }
    // SAFETY: the handler is a plain function that touches nothing.
    unsafe {
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(ignore), 1);
    }
}

fn main() {
    stdio::keep_private();
    #[cfg(windows)]
    leave_ctrl_c_to_the_engine();
    let engine = std::env::current_exe()
        .and_then(|exe| exe.canonicalize())
        .map(|exe| exe.with_file_name(format!("hcom{}", std::env::consts::EXE_SUFFIX)));
    let engine = match engine {
        Ok(path) if path.is_file() => path,
        Ok(path) => {
            eprintln!(
                "Error: {} is missing. Reinstall Claude Duo: both executables must stay together.",
                path.display()
            );
            exit(1);
        }
        Err(error) => {
            eprintln!("Error: cannot locate Claude Duo's own folder: {error}");
            exit(1);
        }
    };
    let mut command = Command::new(engine);
    command.arg("duo").args(std::env::args_os().skip(1));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let error = command.exec();
        eprintln!("Error: cannot run Claude Duo's engine: {error}");
        exit(1);
    }
    #[cfg(not(unix))]
    match command.status() {
        Ok(status) => exit(status.code().unwrap_or(1)),
        Err(error) => {
            eprintln!("Error: cannot run Claude Duo's engine: {error}");
            exit(1);
        }
    }
}
