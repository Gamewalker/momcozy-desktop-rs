//! Platform specifics (port of the `*_unix.go` / `*_windows.go` files).
use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::process::{Child, Command};

#[cfg(unix)]
mod imp {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    use std::os::unix::process::CommandExt;

    /// Own process group, so a terminal Ctrl+C reaches only the supervisor.
    pub fn configure_child(cmd: &mut Command) {
        cmd.process_group(0);
    }

    pub fn interrupt_child(child: &mut Child) {
        if let Ok(pid) = i32::try_from(child.id()) {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGTERM,
            );
        }
    }

    /// Kill the helper's whole process group (browser, adb) after it exits.
    pub fn kill_group(pid: u32) {
        if let Ok(pid) = i32::try_from(pid) {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
    }

    pub fn protect_directory(path: &Path) -> io::Result<()> {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
    }

    pub fn protect_file(file: &File) -> io::Result<()> {
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
    }

    pub fn create_private_dir_all(path: &Path) -> io::Result<()> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
    }

    pub(super) fn private_open(options: &mut OpenOptions) {
        options.mode(0o600);
    }

    pub fn open_browser(url: &str) -> io::Result<()> {
        let program = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let status = Command::new(program).arg(url).status()?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other("browser launcher failed"))
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    pub fn configure_child(cmd: &mut Command) {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    pub fn interrupt_child(child: &mut Child) {
        let _ = child.kill();
    }

    /// Current user's SID, as Go's `user.Current().Uid` returns it on Windows.
    fn current_sid() -> io::Result<String> {
        let mut cmd = Command::new("whoami");
        cmd.args(["/user", "/fo", "csv", "/nh"])
            .creation_flags(CREATE_NO_WINDOW);
        let output = cmd.output()?;
        let text = String::from_utf8_lossy(&output.stdout);
        text.trim()
            .rsplit(',')
            .next()
            .map(|sid| sid.trim_matches('"').to_string())
            .filter(|sid| sid.starts_with("S-1-"))
            .ok_or_else(|| io::Error::other("cannot determine user SID"))
    }

    /// Protected DACL granting only the current user full control, like
    /// `D:P(A;OICI;FA;;;<SID>)`.
    pub fn protect_directory(path: &Path) -> io::Result<()> {
        let sid = current_sid()?;
        let mut cmd = Command::new("icacls");
        cmd.arg(path)
            .args(["/inheritance:r", "/grant:r"])
            .arg(format!("*{sid}:(OI)(CI)F"))
            .creation_flags(CREATE_NO_WINDOW);
        let output = cmd.output()?;
        if output.status.success() {
            Ok(())
        } else {
            Err(io::Error::other("icacls failed"))
        }
    }

    /// Go's `File.Chmod(0600)` only clears the read-only attribute on Windows.
    pub fn protect_file(file: &File) -> io::Result<()> {
        let mut permissions = file.metadata()?.permissions();
        #[expect(
            clippy::permissions_set_readonly_false,
            reason = "mirrors Go's Chmod(0600) on Windows"
        )]
        permissions.set_readonly(false);
        file.set_permissions(permissions)
    }

    pub fn create_private_dir_all(path: &Path) -> io::Result<()> {
        std::fs::create_dir_all(path)
    }

    pub(super) fn private_open(_options: &mut OpenOptions) {}

    pub fn open_browser(url: &str) -> io::Result<()> {
        let mut cmd = Command::new("rundll32.exe");
        cmd.args(["url.dll,FileProtocolHandler", url]);
        configure_child(&mut cmd);
        let status = cmd.status()?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other("browser launcher failed"))
        }
    }
}

pub use imp::*;

/// `os.OpenFile(path, O_CREATE|O_TRUNC|O_WRONLY, 0600)`.
pub fn create_private_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).truncate(true).write(true);
    imp::private_open(&mut options);
    options.open(path)
}
