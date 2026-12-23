//! The system calls behind the Windows container.
//!
//! The container is made by four functions of `processmodel.dll`. They are
//! looked up when they are needed, so a Windows without them still starts Rune
//! and gets a refusal that says what is missing.

use std::ffi::{OsStr, OsString, c_void};
use std::io;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle, RawHandle};

use windows_sys::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation};
use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TokenIsAppContainer};
use windows_sys::Win32::System::Diagnostics::Debug::{
    SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SetErrorMode,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
    GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList, OpenProcessToken,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES,
    STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};

/// Attaches a security environment to a process as it is created: attribute
/// number 35, with the flag for one that is passed in.
const PROC_THREAD_ATTRIBUTE_SECURITY_ENVIRONMENT: usize = 0x0002_0023;

type Create = unsafe extern "system" fn(*const c_void, u32, u32, *mut HANDLE) -> i32;
type Close = unsafe extern "system" fn(HANDLE);

/// A container made from a policy. It lasts until this is dropped.
pub struct Container {
    handle: HANDLE,
    close: Close,
}

impl Container {
    /// Makes a container from a policy buffer.
    pub fn new(policy: &[u8]) -> io::Result<Self> {
        let size = u32::try_from(policy.len()).map_err(io::Error::other)?;
        let library: Vec<u16> = "processmodel.dll\0".encode_utf16().collect();
        // SAFETY: The name is a live NUL-terminated string, the second argument
        // is reserved and null, and only the system directory is searched. The
        // library is never unloaded, so its functions stay valid.
        #[allow(unsafe_code)]
        let module = unsafe {
            LoadLibraryExW(
                library.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        let missing = || {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "this Windows has no process container",
            )
        };
        if module.is_null() {
            return Err(missing());
        }
        // SAFETY: The module is loaded and both names are NUL-terminated.
        #[allow(unsafe_code)]
        let (create, close) = unsafe {
            (
                GetProcAddress(module, c"CreateProcessSecurityEnvironment".as_ptr().cast()),
                GetProcAddress(module, c"CloseProcessSecurityEnvironment".as_ptr().cast()),
            )
        };
        let (Some(create), Some(close)) = (create, close) else {
            return Err(missing());
        };
        // SAFETY: These are the published signatures of the two functions:
        // a buffer, its size, flags and an out handle; and that handle.
        #[allow(unsafe_code)]
        let (create, close) = unsafe {
            (
                std::mem::transmute::<unsafe extern "system" fn() -> isize, Create>(create),
                std::mem::transmute::<unsafe extern "system" fn() -> isize, Close>(close),
            )
        };
        let mut handle: HANDLE = std::ptr::null_mut();
        // SAFETY: The buffer is live and of the size passed, and the handle is a
        // live local the function writes on success.
        #[allow(unsafe_code)]
        let result = unsafe { create(policy.as_ptr().cast(), size, 0, &raw mut handle) };
        if result < 0 || handle.is_null() {
            return Err(io::Error::other(format!(
                "Windows refused the container policy (0x{result:08X})"
            )));
        }
        Ok(Self { handle, close })
    }

    /// Starts `argv` in the container with exactly this environment and this
    /// process's own standard streams, and returns its exit code once it ends.
    ///
    /// The process and everything it starts are in a job that ends with this
    /// process, so ending the caller ends the command.
    pub fn run(&self, argv: &[String], environment: &[(OsString, OsString)]) -> io::Result<u32> {
        let mut command = command_line(argv)?;
        let block = environment_block(environment)?;
        let streams = [
            io::stdin().as_raw_handle(),
            io::stdout().as_raw_handle(),
            io::stderr().as_raw_handle(),
        ];
        let job = crate::job::Job::new()?;
        let (process, thread) = self.start(&mut command, &block, streams)?;
        // Nothing has run yet, so a process that cannot be tied to the job is
        // ended rather than let go.
        let started = job.assign(&process).and_then(|()| {
            // SAFETY: The thread handle is live and owned here.
            #[allow(unsafe_code)]
            let resumed = unsafe { ResumeThread(thread.as_raw_handle()) };
            if resumed == u32::MAX {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
        if let Err(error) = started {
            // SAFETY: The process handle is live and owned here.
            #[allow(unsafe_code)]
            unsafe {
                TerminateProcess(process.as_raw_handle(), 1)
            };
            return Err(error);
        }
        let mut code = 0;
        // SAFETY: The process handle is live for both calls, and the code is a
        // live local the second one writes.
        #[allow(unsafe_code)]
        let read = unsafe {
            WaitForSingleObject(process.as_raw_handle(), INFINITE);
            GetExitCodeProcess(process.as_raw_handle(), &raw mut code)
        };
        if read == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(code)
    }

    /// Creates the process, suspended, in the container.
    fn start(
        &self,
        command: &mut [u16],
        environment: &[u16],
        streams: [RawHandle; 3],
    ) -> io::Result<(OwnedHandle, OwnedHandle)> {
        let mut inherited: Vec<HANDLE> = Vec::with_capacity(streams.len());
        for stream in streams {
            if stream.is_null() || inherited.contains(&stream) {
                continue;
            }
            // SAFETY: The handle is one of this process's standard streams,
            // which stay open for as long as it runs.
            #[allow(unsafe_code)]
            let set =
                unsafe { SetHandleInformation(stream, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) };
            if set == 0 {
                return Err(io::Error::last_os_error());
            }
            inherited.push(stream);
        }
        let mut attributes = Attributes::new(2)?;
        attributes.set(
            PROC_THREAD_ATTRIBUTE_SECURITY_ENVIRONMENT,
            std::slice::from_ref(&self.handle),
        )?;
        attributes.set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize, &inherited)?;
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb =
            u32::try_from(size_of::<STARTUPINFOEXW>()).map_err(io::Error::other)?;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        [
            startup.StartupInfo.hStdInput,
            startup.StartupInfo.hStdOutput,
            startup.StartupInfo.hStdError,
        ] = streams;
        startup.lpAttributeList = attributes.list();
        let mut created = PROCESS_INFORMATION::default();
        // SAFETY: The command line is a writable NUL-terminated buffer, the
        // environment a block that ends in two NULs as the flag says, and the
        // startup structure has the extended size its flag announces. All of
        // them, the attributes and what these point to outlive the call. Null
        // stands for the documented defaults, the current directory included.
        #[allow(unsafe_code)]
        let done = unsafe {
            CreateProcessW(
                std::ptr::null(),
                command.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
                // Its own hidden console, so it cannot type into the one Rune
                // asks its questions in.
                CREATE_NO_WINDOW
                    | CREATE_SUSPENDED
                    | CREATE_UNICODE_ENVIRONMENT
                    | EXTENDED_STARTUPINFO_PRESENT,
                environment.as_ptr().cast(),
                std::ptr::null(),
                (&raw const startup.StartupInfo).cast(),
                &raw mut created,
            )
        };
        if done == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: Both handles were just returned by CreateProcessW and are
        // owned by nothing else, so each is closed exactly once.
        #[allow(unsafe_code)]
        Ok(unsafe {
            (
                OwnedHandle::from_raw_handle(created.hProcess),
                OwnedHandle::from_raw_handle(created.hThread),
            )
        })
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        // SAFETY: The handle came from the matching create call and is closed
        // only here.
        #[allow(unsafe_code)]
        unsafe {
            (self.close)(self.handle);
        }
    }
}

/// A list of process attributes. The values must outlive the list.
struct Attributes<'a> {
    // Words, because the list needs the alignment of a pointer.
    storage: Vec<usize>,
    values: std::marker::PhantomData<&'a [HANDLE]>,
}

impl<'a> Attributes<'a> {
    fn new(count: u32) -> io::Result<Self> {
        let mut size = 0;
        // SAFETY: A null list asks only for the size, which is a live local.
        #[allow(unsafe_code)]
        unsafe {
            InitializeProcThreadAttributeList(std::ptr::null_mut(), count, 0, &raw mut size);
        }
        let mut storage = vec![0_usize; size.div_ceil(size_of::<usize>())];
        // SAFETY: The storage is live, aligned for pointers and holds at least
        // the size the system asked for.
        #[allow(unsafe_code)]
        let made = unsafe {
            InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), count, 0, &raw mut size)
        };
        if made == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            storage,
            values: std::marker::PhantomData,
        })
    }

    fn list(&mut self) -> *mut c_void {
        self.storage.as_mut_ptr().cast()
    }

    fn set(&mut self, attribute: usize, values: &'a [HANDLE]) -> io::Result<()> {
        // SAFETY: The list is initialized, and the values are live and of the
        // size passed for as long as the list, which the lifetime states.
        #[allow(unsafe_code)]
        let set = unsafe {
            UpdateProcThreadAttribute(
                self.list(),
                0,
                attribute,
                values.as_ptr().cast(),
                size_of_val(values),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        if set == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

impl Drop for Attributes<'_> {
    fn drop(&mut self) {
        // SAFETY: The list was initialized in `new` and is deleted only here.
        #[allow(unsafe_code)]
        unsafe {
            DeleteProcThreadAttributeList(self.list());
        }
    }
}

/// Whether this process runs in a container, as Windows itself says.
pub fn contained() -> io::Result<bool> {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: The current-process handle is always valid, and the token is a
    // live local the call writes on success.
    #[allow(unsafe_code)]
    let opened = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) };
    if opened == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: The handle was just returned by OpenProcessToken and is owned by
    // nothing else.
    #[allow(unsafe_code)]
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let (mut inside, mut written) = (0_u32, 0);
    // SAFETY: The token is live, and this class writes one 32-bit number into a
    // live local of exactly that size.
    #[allow(unsafe_code)]
    let read = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenIsAppContainer,
            (&raw mut inside).cast(),
            4,
            &raw mut written,
        )
    };
    if read == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(inside != 0)
}

/// Keeps Windows from opening an error window when a program cannot start.
/// The programs this process starts inherit it.
pub fn no_error_windows() {
    // SAFETY: The call takes flags only and changes this process's error mode.
    #[allow(unsafe_code)]
    unsafe {
        SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
    }
}

/// Writes an argv as the one string Windows passes to a program, quoted by the
/// rules its programs split it with.
fn command_line(argv: &[String]) -> io::Result<Vec<u16>> {
    let mut line = String::new();
    for argument in argv {
        if !line.is_empty() {
            line.push(' ');
        }
        line.push('"');
        let mut slashes = 0_usize;
        for ch in argument.chars() {
            if ch == '\\' {
                slashes = slashes.saturating_add(1);
                continue;
            }
            // Backslashes are doubled only in front of a quote.
            let written = if ch == '"' {
                slashes.saturating_mul(2).saturating_add(1)
            } else {
                slashes
            };
            line.extend(std::iter::repeat_n('\\', written));
            slashes = 0;
            line.push(ch);
        }
        line.extend(std::iter::repeat_n('\\', slashes.saturating_mul(2)));
        line.push('"');
    }
    let mut wide = without_nul(OsStr::new(&line))?;
    wide.push(0);
    Ok(wide)
}

/// Writes variables as a Windows environment block, sorted by name.
fn environment_block(environment: &[(OsString, OsString)]) -> io::Result<Vec<u16>> {
    let mut sorted: Vec<&(OsString, OsString)> = Vec::with_capacity(environment.len());
    for pair in environment {
        let name = pair.0.to_ascii_uppercase();
        let at = sorted.partition_point(|(known, _)| known.to_ascii_uppercase() < name);
        sorted.insert(at, pair);
    }
    let mut block = Vec::new();
    for (name, value) in sorted {
        block.extend(without_nul(name)?);
        block.push(u16::from(b'='));
        block.extend(without_nul(value)?);
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

fn without_nul(text: &OsStr) -> io::Result<Vec<u16>> {
    let wide: Vec<u16> = text.encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "an argument or a variable contains NUL",
        ));
    }
    Ok(wide)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_argv_survives_the_command_line() {
        for (argument, quoted) in [
            ("plain", r#""plain""#),
            ("", r#""""#),
            (r"C:\a b\", r#""C:\a b\\""#),
            (r#"say "hi""#, r#""say \"hi\"""#),
            (r#"end\""#, r#""end\\\"""#),
        ] {
            let mut expected: Vec<u16> = format!("\"x\" {quoted}").encode_utf16().collect();
            expected.push(0);
            let argv = ["x".to_owned(), argument.to_owned()];
            assert_eq!(command_line(&argv).expect("line"), expected, "{argument}");
        }
        assert!(command_line(&["a\0b".to_owned()]).is_err());
    }

    #[test]
    fn an_environment_block_is_sorted_and_ends_twice() {
        let pair = |name: &str, value: &str| (OsString::from(name), OsString::from(value));
        let block = environment_block(&[pair("b", "2"), pair("A", "1")]).expect("block");
        assert_eq!(String::from_utf16(&block).expect("text"), "A=1\0b=2\0\0");
        assert_eq!(environment_block(&[]).expect("block"), [0, 0]);
    }
}
