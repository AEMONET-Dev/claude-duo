//! Shared by the engine and the `claude-duo` launcher, which are separate
//! executables.

/// Keep this process's own stdin, stdout and stderr out of its descendants.
///
/// On Windows a child inherits every inheritable handle of its parent, wanted
/// or not. Whoever captures the output of `claude-duo start --detach` would
/// then wait for as long as the agents live, because they hold its pipe open.
/// Children that are meant to share our stdio still do: Rust hands them
/// duplicates.
pub fn keep_private() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
        use windows_sys::Win32::System::Console::{
            GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        };
        for kind in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: borrowed handles of this process; only a flag changes,
            // and an invalid handle just makes the call fail.
            unsafe {
                SetHandleInformation(GetStdHandle(kind), HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}
