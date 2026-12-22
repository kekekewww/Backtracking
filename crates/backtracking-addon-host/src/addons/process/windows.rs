use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::mem::{size_of, size_of_val};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::{null, null_mut};

use backtracking_addon::{Error, Result};
use windows_sys::Win32::Foundation::{
    GENERIC_READ, GENERIC_WRITE, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
    SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess,
    InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_INFORMATION,
    ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute,
    WaitForSingleObject,
};

/// Owns the process and its descendants. The non-inherited job handle closes
/// even when the host crashes, so a child cannot outlive the host.
pub(in crate::addons) struct AddonProcess {
    process: OwnedHandle,
    job: OwnedHandle,
    id: u32,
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
        let program_wide = terminated(program.as_os_str())?;
        let cwd_wide = terminated(cwd.as_os_str())?;
        let mut command_line = quote_argument(program.as_os_str())?;
        for argument in args {
            command_line.push(b' ' as u16);
            command_line.extend(quote_argument(OsStr::new(argument))?);
        }
        command_line.push(0);
        if command_line.len() > 32_767 {
            return Err(Error::new("The add-on command line is too long"));
        }
        let environment = environment_block(environment)?;

        // The job is assigned by CreateProcess itself. Assigning it only after
        // creation would leave an orphan if the host crashed in between.
        let job = owned(
            unsafe { CreateJobObjectW(null(), null()) },
            "Create add-on job",
        )?;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        } == 0
        {
            return Err(last_error("Set add-on job limits"));
        }

        let security = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: null_mut(),
            bInheritHandle: 1,
        };
        let null_name = [b'N' as u16, b'U' as u16, b'L' as u16, 0];
        let null_stream = owned(
            unsafe {
                CreateFileW(
                    null_name.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    &security,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    null_mut(),
                )
            },
            "Open add-on standard streams",
        )?;
        let output = output.map(inheritable).transpose()?;
        let jobs = [job.as_raw_handle()];
        let mut streams = vec![null_stream.as_raw_handle()];
        streams.extend(output.as_ref().map(AsRawHandle::as_raw_handle));
        let mut attributes = Attributes::new(2)?;
        attributes.set(PROC_THREAD_ATTRIBUTE_JOB_LIST as usize, &jobs)?;
        // Restrict inheritance to these, rather than passing unrelated host handles.
        attributes.set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize, &streams)?;
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = streams[0];
        startup.StartupInfo.hStdOutput = streams[streams.len() - 1];
        startup.StartupInfo.hStdError = streams[streams.len() - 1];
        startup.lpAttributeList = attributes.as_mut_ptr();
        let mut information = PROCESS_INFORMATION::default();
        let created = unsafe {
            CreateProcessW(
                program_wide.as_ptr(),
                command_line.as_mut_ptr(),
                null(),
                null(),
                1,
                CREATE_NO_WINDOW
                    | CREATE_SUSPENDED
                    | CREATE_UNICODE_ENVIRONMENT
                    | EXTENDED_STARTUPINFO_PRESENT,
                environment.as_ptr().cast(),
                cwd_wide.as_ptr(),
                &startup.StartupInfo,
                &mut information,
            )
        };
        if created == 0 {
            // The caller says what could not be started.
            return Err(io::Error::last_os_error().into());
        }
        // CreateProcess succeeded, so both handles are owned and valid.
        let process = unsafe { OwnedHandle::from_raw_handle(information.hProcess) };
        let thread = unsafe { OwnedHandle::from_raw_handle(information.hThread) };
        let child = Self {
            process,
            job,
            id: information.dwProcessId,
            #[cfg(test)]
            fail_termination: false,
        };
        if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
            return Err(last_error("Resume add-on"));
        }
        Ok(child)
    }

    pub(in crate::addons) fn id(&self) -> u32 {
        self.id
    }

    pub(in crate::addons) fn try_wait(&mut self) -> Result<Option<u32>> {
        match unsafe { WaitForSingleObject(self.process.as_raw_handle(), 0) } {
            WAIT_TIMEOUT => Ok(None),
            WAIT_OBJECT_0 => {
                let mut code = 0;
                if unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &mut code) } == 0 {
                    return Err(last_error("Read add-on exit status"));
                }
                Ok(Some(code))
            }
            _ => Err(last_error("Check add-on process")),
        }
    }

    pub(in crate::addons) fn terminate(&mut self) -> Result<()> {
        #[cfg(test)]
        if self.fail_termination {
            return Err(Error::new("Injected termination failure"));
        }
        if unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) } == 0 {
            return Err(last_error("End add-on process tree"));
        }
        match unsafe { WaitForSingleObject(self.process.as_raw_handle(), 2_000) } {
            WAIT_OBJECT_0 => Ok(()),
            WAIT_TIMEOUT => Err(Error::new("The add-on did not end after termination")),
            _ => Err(last_error("Wait for add-on termination")),
        }
    }
}

// Closing `job` kills any descendants, even when the main process already exited.
// All handles are non-inherited except the explicitly listed handles of the standard streams.

pub(in crate::addons) fn random_token() -> Result<String> {
    let mut bytes = [0_u8; 32];
    let status = unsafe {
        BCryptGenRandom(
            null_mut(),
            bytes.as_mut_ptr(),
            bytes.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status < 0 {
        return Err(Error::new(format!(
            "Generate add-on token: Windows status 0x{status:08x}"
        )));
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut token = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        token.push(HEX[usize::from(byte >> 4)] as char);
        token.push(HEX[usize::from(byte & 15)] as char);
    }
    Ok(token)
}

struct Attributes {
    // usize gives the allocation the alignment required by the Windows API.
    storage: Vec<usize>,
}

impl Attributes {
    fn new(count: u32) -> Result<Self> {
        let mut bytes = 0;
        unsafe { InitializeProcThreadAttributeList(null_mut(), count, 0, &mut bytes) };
        if bytes == 0 {
            return Err(last_error("Size add-on process attributes"));
        }
        let mut attributes = Self {
            storage: vec![0; bytes.div_ceil(size_of::<usize>())],
        };
        if unsafe {
            InitializeProcThreadAttributeList(attributes.as_mut_ptr(), count, 0, &mut bytes)
        } == 0
        {
            // DeleteProcThreadAttributeList requires successful initialization.
            let error = last_error("Initialize add-on process attributes");
            attributes.storage.clear();
            return Err(error);
        }
        Ok(attributes)
    }

    fn as_mut_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.storage.as_mut_ptr().cast()
    }

    /// The list keeps only a pointer to the handles.
    fn set(&mut self, kind: usize, handles: &[HANDLE]) -> Result<()> {
        if unsafe {
            UpdateProcThreadAttribute(
                self.as_mut_ptr(),
                0,
                kind,
                handles.as_ptr().cast(),
                size_of_val(handles),
                null_mut(),
                null(),
            )
        } == 0
        {
            return Err(last_error("Set add-on process attribute"));
        }
        Ok(())
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        if !self.storage.is_empty() {
            unsafe { DeleteProcThreadAttributeList(self.as_mut_ptr()) };
        }
    }
}

fn owned(handle: HANDLE, operation: &str) -> Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        Err(last_error(operation))
    } else {
        // The creating API transferred this handle to the caller.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }
}

/// Another handle for the file, which a new process can be given.
fn inheritable(file: &File) -> Result<File> {
    let copy = file.try_clone()?;
    let handle = copy.as_raw_handle();
    if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0 {
        return Err(last_error("Hand the log to the add-on"));
    }
    Ok(copy)
}

fn last_error(operation: &str) -> Error {
    Error::new(format!("{operation}: {}", io::Error::last_os_error()))
}

fn terminated(value: &OsStr) -> Result<Vec<u16>> {
    let mut result: Vec<_> = value.encode_wide().collect();
    if result.contains(&0) {
        return Err(contains_nul());
    }
    result.push(0);
    Ok(result)
}

fn contains_nul() -> Error {
    Error::new("An add-on process argument contains a NUL character")
}

/// Quote one argument using the Windows C runtime's backslash/quote rules.
fn quote_argument(argument: &OsStr) -> Result<Vec<u16>> {
    let mut result = vec![b'"' as u16];
    let mut backslashes = 0;
    for value in argument.encode_wide() {
        match value {
            0 => return Err(contains_nul()),
            92 => backslashes += 1,
            34 => {
                result.extend(std::iter::repeat_n(92, backslashes * 2 + 1));
                result.push(34);
                backslashes = 0;
            }
            value => {
                result.extend(std::iter::repeat_n(92, backslashes));
                result.push(value);
                backslashes = 0;
            }
        }
    }
    result.extend(std::iter::repeat_n(92, backslashes * 2));
    result.push(34);
    Ok(result)
}

fn environment_block(overrides: &[(OsString, OsString)]) -> Result<Vec<u16>> {
    let mut entries: Vec<_> = std::env::vars_os().collect();
    for (key, value) in overrides {
        let name = key.to_string_lossy();
        if name.is_empty() || name.contains('=') || name.contains('\0') {
            return Err(Error::new(
                "An add-on environment variable has an invalid name",
            ));
        }
        entries.retain(|(existing, _)| !existing.to_string_lossy().eq_ignore_ascii_case(&name));
        entries.push((key.clone(), value.clone()));
    }
    entries.sort_by_cached_key(|(key, _)| key.to_string_lossy().to_uppercase());
    let mut block = Vec::new();
    for (key, value) in entries {
        let mut entry = key;
        entry.push("=");
        entry.push(value);
        block.extend(terminated(&entry)?);
    }
    block.push(0);
    if block.len() == 1 {
        block.push(0);
    }
    Ok(block)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::addons::testing::{TestDir, child};
    use std::path::PathBuf;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};

    const HOST_FLAG: &str = "BACKTRACKING_PROCESS_UNIT_TEST_HOST";

    #[test]
    fn arguments_preserve_spaces_quotes_and_trailing_slashes() {
        let quoted =
            |value: &str| String::from_utf16(&quote_argument(OsStr::new(value)).unwrap()).unwrap();
        assert_eq!(quoted(""), "\"\"");
        assert_eq!(quoted("a b"), "\"a b\"");
        assert_eq!(quoted("a\"b"), "\"a\\\"b\"");
        assert_eq!(quoted("a\\"), "\"a\\\\\"");
        assert!(quote_argument(OsStr::new("a\0b")).is_err());
    }

    #[test]
    fn environment_override_does_not_change_the_host() {
        let before = std::env::var_os(HOST_FLAG);
        let block = environment_block(&[(HOST_FLAG.into(), "isolated".into())]).unwrap();
        let text = String::from_utf16(&block).unwrap();
        assert!(text.contains(&format!("{HOST_FLAG}=isolated\0")));
        assert!(text.ends_with("\0\0"));
        assert_eq!(std::env::var_os(HOST_FLAG), before);
    }

    /// Not a test by itself: the last test runs this program again as a host that crashes.
    #[test]
    fn helper_host() {
        let Some(directory) = std::env::var_os(HOST_FLAG).map(PathBuf::from) else {
            return;
        };
        let child = child();
        std::fs::write(directory.join("child-pid"), child.id().to_string()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !directory.join("crash-now").exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        // This exits without running AddonProcess's field destructors.
        std::process::exit(31);
    }

    #[test]
    fn terminate_ends_an_owned_process() {
        let mut child = child();
        std::thread::sleep(Duration::from_millis(100));
        assert!(child.id() > 0);
        assert_eq!(child.try_wait().unwrap(), None);
        child.terminate().unwrap();
        assert!(child.try_wait().unwrap().is_some());
    }

    #[test]
    fn closing_the_job_ends_the_process() {
        let child = child();
        let process = child.process.try_clone().unwrap();
        drop(child);
        assert_eq!(
            unsafe { WaitForSingleObject(process.as_raw_handle(), 2_000) },
            WAIT_OBJECT_0
        );
    }

    #[test]
    fn abrupt_host_exit_ends_the_addon() {
        let directory = TestDir::new();
        let executable = std::env::current_exe().unwrap();
        let parent = AddonProcess::launch(
            &executable,
            &[
                "--exact".into(),
                "addons::process::windows::tests::helper_host".into(),
            ],
            executable.parent().unwrap(),
            &[(HOST_FLAG.into(), directory.0.as_os_str().to_owned())],
            None,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let pid = loop {
            if let Ok(contents) = std::fs::read_to_string(directory.0.join("child-pid"))
                && let Ok(pid) = contents.parse::<u32>()
            {
                break pid;
            }
            assert!(Instant::now() < deadline, "The child did not start");
            std::thread::sleep(Duration::from_millis(10));
        };
        let child_process = owned(
            unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) },
            "Open test child process",
        )
        .unwrap();
        assert_eq!(
            unsafe { WaitForSingleObject(child_process.as_raw_handle(), 0) },
            WAIT_TIMEOUT
        );
        std::fs::write(directory.0.join("crash-now"), b"").unwrap();
        assert_eq!(
            unsafe { WaitForSingleObject(parent.process.as_raw_handle(), 2_000) },
            WAIT_OBJECT_0
        );
        // Keep the outer job open: only the crashed parent's job can have ended
        // this child, rather than cleanup by the test's own outer job.
        assert_eq!(
            unsafe { WaitForSingleObject(child_process.as_raw_handle(), 2_000) },
            WAIT_OBJECT_0
        );
    }
}
