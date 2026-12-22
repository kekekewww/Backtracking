use std::ffi::OsString;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Stdio};

use backtracking_addon::{Error, Result};

/// The guard that runs the program. It ends the program and its descendants when its input
/// closes, also because the host crashed.
pub(in crate::addons) struct AddonProcess {
    guard: Child,
    id: u32,
    /// The guard writes the number of the process here, and its exit code at the end.
    status: BufReader<ChildStdout>,
    #[cfg(test)]
    pub(in crate::addons) fail_termination: bool,
}

impl AddonProcess {
    /// What the program prints goes to the end of `output`.
    pub(in crate::addons) fn launch(
        program: &Path,
        args: &[String],
        cwd: &Path,
        environment: &[(OsString, OsString)],
        output: Option<&File>,
    ) -> Result<Self> {
        if !program.is_absolute() || !cwd.is_absolute() {
            return Err(Error::new(
                "The add-on program and working directory must be absolute paths",
            ));
        }
        let host = std::env::current_exe()?;
        let dir = host
            .parent()
            .ok_or_else(|| Error::new("The program of the host has no folder"))?;
        #[cfg(test)]
        let dir = if dir.ends_with("deps") {
            dir.parent().unwrap()
        } else {
            dir
        };
        // The guard hands this one on to the program.
        let output = match output {
            Some(file) => Stdio::from(file.try_clone()?),
            None => Stdio::null(),
        };
        let mut guard = Command::new(dir.join("bt-addon-guard"))
            .arg(program)
            .args(args)
            .current_dir(cwd)
            .envs(environment.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(output)
            .spawn()
            .map_err(|error| Error::new(format!("Start add-on guard: {error}")))?;
        let mut line = String::new();
        let mut status = BufReader::new(guard.stdout.take().unwrap());
        let id = status
            .read_line(&mut line)
            .ok()
            .and_then(|_| line.trim().parse::<u32>().ok());
        let Some(id) = id else {
            drop(guard.stdin.take());
            let _ = guard.wait();
            // The guard says why instead. The caller says what could not be started.
            return Err(Error::new(line.trim()));
        };
        Ok(Self {
            guard,
            id,
            status,
            #[cfg(test)]
            fail_termination: false,
        })
    }

    pub(in crate::addons) fn id(&self) -> u32 {
        self.id
    }

    pub(in crate::addons) fn try_wait(&mut self) -> Result<Option<u32>> {
        if self.guard.try_wait()?.is_none() {
            return Ok(None);
        }
        let mut code = String::new();
        self.status.read_line(&mut code)?;
        Ok(Some(code.trim().parse().unwrap_or(1)))
    }

    pub(in crate::addons) fn terminate(&mut self) -> Result<()> {
        #[cfg(test)]
        if self.fail_termination {
            self.fail_termination = false;
            return Err(Error::new("Injected termination failure"));
        }
        drop(self.guard.stdin.take());
        self.guard.wait()?;
        Ok(())
    }
}

impl Drop for AddonProcess {
    fn drop(&mut self) {
        drop(self.guard.stdin.take());
        let _ = self.guard.wait();
    }
}

pub(in crate::addons) fn random_token() -> Result<String> {
    let mut token = [0_u8; 32];
    File::open("/dev/urandom")?.read_exact(&mut token)?;
    Ok(token.iter().map(|byte| format!("{byte:02x}")).collect())
}
