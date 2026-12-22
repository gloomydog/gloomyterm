//! Child processes on pseudo terminals.

use std::ffi::{CString, OsStr};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;

pub struct Pty {
    pub master: OwnedFd,
    pub pidfd: OwnedFd,
    pub pid: i32,
}

pub fn winsize(cols: usize, rows: usize, cell: (usize, usize)) -> libc::winsize {
    libc::winsize {
        ws_col: cols as u16,
        ws_row: rows as u16,
        ws_xpixel: (cols * cell.0) as u16,
        ws_ypixel: (rows * cell.1) as u16,
    }
}

fn cstr(s: &OsStr) -> CString {
    CString::new(s.as_bytes().iter().copied().filter(|b| *b != 0).collect::<Vec<_>>()).unwrap()
}

impl Pty {
    pub fn spawn(argv: &[String], login: bool, term: &str, cwd: Option<&str>, ws: libc::winsize) -> io::Result<Pty> {
        // Everything that allocates happens before fork().
        let file = cstr(argv[0].as_ref());
        let mut args: Vec<CString> = argv.iter().map(|a| cstr(a.as_ref())).collect();
        if login {
            let base = argv[0].rsplit('/').next().unwrap_or("sh");
            args[0] = cstr(format!("-{base}").as_ref());
        }
        let mut env: Vec<CString> = std::env::vars_os()
            .filter(|(k, _)| {
                !matches!(
                    k.to_str(),
                    Some("TERM" | "COLORTERM" | "TERM_PROGRAM" | "TERM_PROGRAM_VERSION" | "TMUX" | "TMUX_PANE" | "COLUMNS" | "LINES")
                )
            })
            .map(|(mut k, v)| {
                k.push("=");
                k.push(v);
                cstr(&k)
            })
            .collect();
        env.push(cstr(format!("TERM={term}").as_ref()));
        env.push(c"COLORTERM=truecolor".into());
        env.push(c"TERM_PROGRAM=gloomyterm".into());
        let ptrs = |v: &[CString]| -> Vec<*const libc::c_char> {
            v.iter().map(|s| s.as_ptr()).chain([std::ptr::null()]).collect()
        };
        let (argp, envp) = (ptrs(&args), ptrs(&env));
        let dir = cwd.map(|d| cstr(d.as_ref()));
        let home = std::env::var_os("HOME").map(|d| cstr(&d));
        unsafe {
            let mut fd: RawFd = -1;
            let pid = libc::forkpty(&mut fd, std::ptr::null_mut(), std::ptr::null(), &ws);
            if pid < 0 {
                return Err(io::Error::last_os_error());
            }
            if pid == 0 {
                for s in 1..32 {
                    libc::signal(s, libc::SIG_DFL);
                }
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::sigprocmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
                if dir.as_ref().is_none_or(|d| libc::chdir(d.as_ptr()) != 0) && cwd.is_some() {
                    if let Some(h) = &home {
                        libc::chdir(h.as_ptr());
                    }
                }
                libc::execvpe(file.as_ptr(), argp.as_ptr(), envp.as_ptr());
                let msg = b"gloomyterm: cannot execute the shell\r\n";
                libc::write(2, msg.as_ptr().cast(), msg.len());
                libc::sleep(2);
                libc::_exit(127);
            }
            let master = OwnedFd::from_raw_fd(fd);
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(fd, libc::F_SETFL, libc::O_RDWR | libc::O_NONBLOCK);
            let p = libc::syscall(libc::SYS_pidfd_open, pid, 0) as RawFd;
            if p < 0 {
                let e = io::Error::last_os_error();
                libc::kill(pid, libc::SIGHUP);
                return Err(e);
            }
            Ok(Pty { master, pidfd: OwnedFd::from_raw_fd(p), pid })
        }
    }

    pub fn resize(&self, ws: libc::winsize) {
        unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &ws) };
    }

    /// Process group currently in the foreground.
    fn foreground(&self) -> i32 {
        let p = unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) };
        if p > 0 { p } else { self.pid }
    }

    pub fn command_name(&self) -> Option<String> {
        let s = std::fs::read_to_string(format!("/proc/{}/comm", self.foreground())).ok()?;
        Some(s.trim_end().to_string())
    }

    pub fn cwd(&self) -> Option<String> {
        let get = |p: i32| std::fs::read_link(format!("/proc/{p}/cwd")).ok()?.into_os_string().into_string().ok();
        get(self.foreground()).or_else(|| get(self.pid))
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        unsafe {
            // Same as closing a tmux pane: hang up the session, then reap if already dead.
            let mut st = 0;
            if libc::waitpid(self.pid, &mut st, libc::WNOHANG) == 0 {
                libc::kill(-self.pid, libc::SIGHUP);
                libc::kill(self.pid, libc::SIGCONT);
            }
        }
    }
}

/// Collect children whose panes were closed before they exited.
pub fn reap() {
    unsafe { while libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) > 0 {} }
}
