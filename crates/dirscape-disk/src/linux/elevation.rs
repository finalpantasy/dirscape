//! Choosing how to get root on Linux.

use std::path::PathBuf;

use crate::runner::{AlreadyElevated, Elevation, PrefixElevation};

/// Is `program` somewhere on `PATH`?
pub fn on_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| {
        std::env::split_paths(&p).any(|d: PathBuf| d.join(program).is_file())
    })
}

fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

/// Root already: run directly. A graphical session with `pkexec`: polkit dialog (one prompt per
/// command, because polkit does not cache `pkexec` authorizations by default). Otherwise
/// `sudo -n --`, which works after the user ran `sudo -v` in the same terminal and fails fast
/// instead of hanging on a prompt nobody sees.
pub fn default_elevation() -> Box<dyn Elevation> {
    if is_root() {
        return Box::new(AlreadyElevated);
    }
    let graphical = std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some();
    if graphical && on_path("pkexec") {
        return Box::new(PrefixElevation::pkexec());
    }
    Box::new(PrefixElevation::sudo_non_interactive())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_sh_on_path() {
        assert!(on_path("sh"));
        assert!(!on_path("definitely-not-a-program-name"));
    }
}
