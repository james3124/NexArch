//! Guest process runtime: environment, command line, current directory,
//! module list, exit-code propagation and clean shutdown (WP2.4).
//!
//! A [`Process`] owns one [`Win32`] instance.  Child processes created via
//! `CreateProcessA/W` are modelled as [`ChildProcess`] records inside that
//! `Win32`: the child inherits a *snapshot* of the parent environment (or
//! an explicit guest environment block), current directory and command
//! line, receives a fresh pid plus real process/thread handles, and stays
//! `STILL_ACTIVE` until the host completes it
//! ([`Win32::complete_child_process`]) or it is terminated
//! (`TerminateProcess`).  Executing a child's PE and stepping it is the
//! session/layer above (`nexarch-core`), which drives the child through
//! the same completion hook — this layer never pretends to run guest code
//! it cannot run.
//!
//! Clean shutdown is one idempotent transition: `ExitProcess`,
//! `TerminateProcess(self)` and [`Process::shutdown`] all funnel into
//! `Win32::begin_clean_shutdown`, which records the final exit code,
//! terminates every thread (abandoning owned mutexes, running TLS
//! destruction callbacks, signaling thread handles), expires pending
//! waits and emits `ProcessExiting` exactly once.  A second shutdown call
//! is a no-op returning the original exit code.

use nexarch_common::{GuestArch, NexError, Result};

use crate::api::{Environment, Win32};

/// Inputs needed to emulate a process start.
#[derive(Clone, Debug)]
pub struct ProcessParams {
    /// Executable path as the guest sees it.
    pub executable: String,
    /// Full command line, including `argv[0]`.
    pub command_line: String,
    /// Guest pointer width reported by `GetSystemInfo`.
    pub arch: GuestArch,
    /// Initial environment block (overlaid on any inherited parent env).
    pub environment: Vec<(String, String)>,
    /// Preferred image base; `0` means the loader's default.
    pub image_base: u64,
    /// Initial current directory; empty means `C:\`.
    pub current_directory: String,
    /// Inherit `parent_environment` before applying `environment`.
    pub inherit_environment: bool,
    /// Parent environment to inherit when `inherit_environment` is set
    /// (typically a snapshot of the parent's `Win32::env`).
    pub parent_environment: Vec<(String, String)>,
}

impl Default for ProcessParams {
    fn default() -> Self {
        Self {
            executable: String::new(),
            command_line: String::new(),
            arch: GuestArch::X64,
            environment: Vec::new(),
            image_base: 0,
            current_directory: String::new(),
            inherit_environment: false,
            parent_environment: Vec::new(),
        }
    }
}

impl ProcessParams {
    /// Parameters for a child-like worker process inheriting `parent`'s
    /// environment snapshot and current directory.  Later mutations of the
    /// parent env do not leak into the child (and vice versa).
    #[must_use]
    pub fn child_of(parent: &Process, executable: &str, command_line: &str) -> Self {
        Self {
            executable: executable.to_owned(),
            command_line: command_line.to_owned(),
            arch: parent.params.arch,
            environment: Vec::new(),
            image_base: 0,
            current_directory: parent.win32.current_directory().to_owned(),
            inherit_environment: true,
            parent_environment: parent
                .win32
                .env
                .vars()
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        }
    }

    /// Effective environment after inheritance and overlay (before the
    /// `NexArch=1` marker [`Process::initialize`] adds).
    #[must_use]
    pub fn effective_environment(&self) -> Environment {
        let mut env = Environment::new();
        if self.inherit_environment {
            for (key, value) in &self.parent_environment {
                env.set(key, value);
            }
        }
        for (key, value) in &self.environment {
            env.set(key, value);
        }
        env
    }
}

/// One created child process (see module docs).
#[derive(Clone, Debug)]
pub struct ChildProcess {
    /// Guest process id assigned by `CreateProcess`.
    pub pid: u32,
    /// Executable path as passed at creation (`lpApplicationName` resolved
    /// against the command line when NULL).
    pub executable: String,
    /// Full child command line.
    pub command_line: String,
    /// Child current directory at creation.
    pub current_directory: String,
    /// Child environment snapshot (inherited or explicit block).
    pub environment: Environment,
    /// Guest thread id of the child's initial thread.
    pub thread_id: u32,
    /// Kernel handle of the child process object.
    pub process_handle: u64,
    /// Kernel handle of the child's initial thread.
    pub thread_handle: u64,
    /// Standard handles inherited from `STARTUPINFO` (`stdin`, `stdout`,
    /// `stderr`) when the caller set `STARTF_USESTDHANDLES`; zeros otherwise.
    pub std_handles: [u64; 3],
    /// Final exit code, once exited; `None` while running.
    pub exit_code: Option<u32>,
}

impl ChildProcess {
    /// Whether the child is still running.
    #[must_use]
    pub const fn is_running(&self) -> bool {
        self.exit_code.is_none()
    }
}

/// An initialized guest process.
#[derive(Debug)]
pub struct Process {
    /// Emulated Win32 state.
    pub win32: Win32,
    /// Effective image base (the preferred base unless already occupied).
    pub base: u64,
    /// Parameters used for initialization.
    pub params: ProcessParams,
}

impl Process {
    /// Initialize Win32 state and reserve a region for the executable image.
    pub fn initialize(params: ProcessParams) -> Result<Self> {
        if params.executable.is_empty() && params.command_line.is_empty() {
            return Err(NexError::InvalidConfig("process needs an executable path"));
        }
        let mut win32 = Win32::new();
        win32.set_arch(params.arch);
        if !params.executable.is_empty() {
            win32.set_executable_path(&params.executable);
        }
        win32.set_command_line(&params.command_line)?;
        if params.inherit_environment {
            for (key, value) in &params.parent_environment {
                win32.env.set(key, value);
            }
        }
        for (key, value) in &params.environment {
            win32.env.set(key, value);
        }
        win32.env.set("NexArch", "1");
        if !params.current_directory.is_empty() {
            win32.set_current_directory_str(&params.current_directory);
        }

        let base = if params.image_base == 0 {
            win32
                .memory
                .allocate(0x20_0000, nexarch_common::Protect::ReadExecute)?
        } else {
            let aligned = nexarch_common::align_up(params.image_base, win32.memory.page_size());
            win32.memory.reserve(aligned, 0x20_0000).unwrap_or(aligned)
        };

        Ok(Self {
            win32,
            base,
            params,
        })
    }

    /// Command line address in guest memory.
    #[must_use]
    pub fn command_line_address(&self) -> u64 {
        self.win32.command_line_address()
    }

    /// Final process exit code once shutdown began (`STILL_ACTIVE`-style
    /// `None` while running).
    #[must_use]
    pub const fn exit_code(&self) -> Option<u32> {
        self.win32.exit_code()
    }

    /// Whether clean shutdown has begun.
    #[must_use]
    pub const fn is_exiting(&self) -> bool {
        self.win32.exited
    }

    /// Clean shutdown with exit code 0.  Idempotent: later calls return
    /// the original exit code without re-terminating anything.
    pub fn shutdown(&mut self) -> u32 {
        self.shutdown_with_exit_code(0)
    }

    /// Clean shutdown with an explicit exit code (see module docs).
    pub fn shutdown_with_exit_code(&mut self, exit_code: u32) -> u32 {
        self.win32.begin_clean_shutdown(exit_code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initializes_environment_and_image_region() {
        let params = ProcessParams {
            executable: "C:\\games\\tiny.exe".to_owned(),
            command_line: "tiny.exe --fullscreen".to_owned(),
            arch: GuestArch::X86,
            environment: vec![("PATH".to_owned(), "C:\\Windows".to_owned())],
            image_base: 0,
            ..ProcessParams::default()
        };
        let process = Process::initialize(params).unwrap();
        assert_eq!(process.win32.arch(), GuestArch::X86);
        assert_eq!(process.win32.env.get("PATH"), Some("C:\\Windows"));
        assert_eq!(process.win32.env.get("NexArch"), Some("1"));
        assert!(process.win32.memory.is_executable(process.base));
        assert_eq!(
            process.command_line_address(),
            process.win32.command_line_address()
        );
        assert_eq!(process.win32.executable_path(), "C:\\games\\tiny.exe");
        assert_eq!(process.win32.current_directory(), "C:\\");
        assert_eq!(process.exit_code(), None);
        assert!(!process.is_exiting());
    }

    #[test]
    fn rejects_empty_process() {
        assert!(Process::initialize(ProcessParams::default()).is_err());
    }

    #[test]
    fn environment_inheritance_snapshot_and_overlay() {
        let mut parent = Process::initialize(ProcessParams {
            executable: "parent.exe".into(),
            command_line: "parent.exe".into(),
            environment: vec![
                ("SHARED".into(), "parent".into()),
                ("ONLY_PARENT".into(), "1".into()),
            ],
            ..ProcessParams::default()
        })
        .unwrap();
        parent.win32.env.set("LATE", "added-after-init");
        let mut child_params = ProcessParams::child_of(&parent, "worker.exe", "worker.exe -job 7");
        child_params.environment = vec![("SHARED".into(), "child".into())];
        let mut child = Process::initialize(child_params).unwrap();
        // inherited + overlay wins for SHARED; late parent additions were in
        // the snapshot because child_of ran after they were set
        assert_eq!(child.win32.env.get("SHARED"), Some("child"));
        assert_eq!(child.win32.env.get("ONLY_PARENT"), Some("1"));
        assert_eq!(child.win32.env.get("LATE"), Some("added-after-init"));
        assert_eq!(child.win32.env.get("NexArch"), Some("1"));
        // snapshots are independent in both directions
        parent.win32.env.set("SHARED", "mutated");
        child.win32.env.set("CHILD_ONLY", "x");
        assert_eq!(child.win32.env.get("SHARED"), Some("child"));
        assert_eq!(parent.win32.env.get("CHILD_ONLY"), None);
        // non-inheriting params do not see the parent at all
        let orphan = Process::initialize(ProcessParams {
            executable: "orphan.exe".into(),
            command_line: "orphan.exe".into(),
            ..ProcessParams::default()
        })
        .unwrap();
        assert_eq!(orphan.win32.env.get("ONLY_PARENT"), None);
    }

    #[test]
    fn clean_shutdown_is_idempotent_and_propagates_exit_code() {
        let mut process = Process::initialize(ProcessParams {
            executable: "app.exe".into(),
            command_line: "app.exe".into(),
            ..ProcessParams::default()
        })
        .unwrap();
        // a worker thread that will be terminated by shutdown
        let worker = process
            .win32
            .call(crate::api::ApiFn::CreateThread, &[0, 0, 0x1000, 0, 0, 0]);
        assert_ne!(worker, 0);
        assert_eq!(process.shutdown_with_exit_code(23), 23);
        assert!(process.is_exiting());
        assert_eq!(process.exit_code(), Some(23));
        assert!(process.win32.threads.all_terminated());
        // second shutdown is a no-op preserving the original code
        assert_eq!(process.shutdown_with_exit_code(99), 23);
        assert_eq!(process.exit_code(), Some(23));
    }
}
