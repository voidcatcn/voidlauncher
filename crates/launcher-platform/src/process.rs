use process_wrap::tokio::ChildWrapper;
use std::process::ExitStatus;
use tokio::process::{ChildStderr, ChildStdout};

use crate::{ProcessError, ProcessOutput, SpawnRequest};

/// A spawned child process whose process group can be terminated as a unit.
///
/// The handle deliberately does not install a kill-on-drop policy: closing the
/// launcher must leave a running game alive. Explicit termination still stops
/// the whole Windows Job Object or Unix process group.
pub struct ManagedProcess {
    inner: Box<dyn ChildWrapper>,
    control: ProcessControl,
}

/// A cloneable handle that can terminate the spawned process tree without
/// borrowing the wait handle. On Windows this is a Job Object handle; on Unix
/// it targets the process group leader PID.
#[derive(Clone, Debug)]
pub struct ProcessControl {
    #[cfg(windows)]
    job: process_wrap::tokio::JobObjectHandle,
    #[cfg(unix)]
    process_group: i32,
}

impl ProcessControl {
    pub fn terminate(&self) -> std::io::Result<()> {
        #[cfg(windows)]
        {
            self.job
                .terminate(1)
                .map_err(|error| std::io::Error::other(error.to_string()))
        }
        #[cfg(unix)]
        {
            let result = unsafe { libc::kill(-self.process_group, libc::SIGKILL) };
            if result == 0 {
                Ok(())
            } else {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::ESRCH) {
                    Ok(())
                } else {
                    Err(error)
                }
            }
        }
    }
}

impl std::fmt::Debug for ManagedProcess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagedProcess")
            .field("pid", &self.id())
            .finish()
    }
}

impl ManagedProcess {
    pub fn spawn(request: SpawnRequest) -> Result<Self, ProcessError> {
        let SpawnRequest {
            program,
            args,
            working_directory,
            env,
            output,
        } = request;

        let mut command = process_wrap::tokio::CommandWrap::with_new(&program, |command| {
            command.args(&args);
            command.current_dir(&working_directory);
            for (key, value) in &env {
                command.env(key, value);
            }
            command.stdin(std::process::Stdio::null());
            configure_outputs(command, output);
        });

        #[cfg(windows)]
        command.wrap(process_wrap::tokio::JobObject);
        #[cfg(unix)]
        command.wrap(process_wrap::tokio::ProcessGroup::leader());

        let inner = command
            .spawn()
            .map_err(|source| ProcessError::Spawn { source })?;

        #[cfg(windows)]
        let control = {
            use std::any::Any;
            let job = (inner.as_ref() as &dyn Any)
                .downcast_ref::<process_wrap::tokio::JobObjectChild>()
                .ok_or_else(|| ProcessError::Spawn {
                    source: std::io::Error::other(
                        "spawned process is missing its Job Object wrapper",
                    ),
                })?
                .job_handle()
                .clone();
            ProcessControl { job }
        };
        #[cfg(unix)]
        let control = ProcessControl {
            process_group: inner.id().ok_or_else(|| ProcessError::Spawn {
                source: std::io::Error::other("spawned process has no PID"),
            })? as i32,
        };

        Ok(Self { inner, control })
    }

    pub fn id(&self) -> Option<u32> {
        self.inner.id()
    }

    pub fn control(&self) -> ProcessControl {
        self.control.clone()
    }

    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.inner.stdout().take()
    }

    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.inner.stderr().take()
    }

    pub async fn wait(&mut self) -> Result<ExitStatus, ProcessError> {
        self.inner
            .wait()
            .await
            .map_err(|source| ProcessError::Wait { source })
    }

    pub async fn terminate(&mut self) -> Result<(), ProcessError> {
        self.inner
            .start_kill()
            .map_err(|source| ProcessError::Terminate { source })?;
        self.inner
            .wait()
            .await
            .map_err(|source| ProcessError::Wait { source })?;
        Ok(())
    }
}

fn configure_outputs(command: &mut tokio::process::Command, output: ProcessOutput) {
    match output {
        ProcessOutput::Piped => {
            command.stdout(std::process::Stdio::piped());
            command.stderr(std::process::Stdio::piped());
        }
        ProcessOutput::Null => {
            command.stdout(std::process::Stdio::null());
            command.stderr(std::process::Stdio::null());
        }
        ProcessOutput::CombinedFile(path) => {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            match std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
            {
                Ok(stdout) => {
                    command.stdout(std::process::Stdio::from(stdout));
                    match std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&path)
                    {
                        Ok(stderr) => {
                            command.stderr(std::process::Stdio::from(stderr));
                        }
                        Err(_) => {
                            command.stderr(std::process::Stdio::null());
                        }
                    }
                }
                Err(_) => {
                    command.stdout(std::process::Stdio::null());
                    command.stderr(std::process::Stdio::null());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::path::PathBuf;

    #[tokio::test]
    async fn can_spawn_and_wait_for_a_process() {
        #[cfg(windows)]
        let (program, args) = (
            OsString::from("cmd.exe"),
            vec![
                OsString::from("/C"),
                OsString::from("exit"),
                OsString::from("0"),
            ],
        );
        #[cfg(unix)]
        let (program, args) = (
            OsString::from("sh"),
            vec![OsString::from("-c"), OsString::from("exit 0")],
        );

        let mut process = ManagedProcess::spawn(SpawnRequest {
            program: PathBuf::from(program),
            args,
            working_directory: std::env::current_dir().expect("cwd"),
            env: BTreeMap::new(),
            output: ProcessOutput::Null,
        })
        .expect("spawn");
        let status = process.wait().await.expect("wait");
        assert!(status.success());
    }
}
