//! Being told that the console wants this program to end.
//!
//! Windows ends a program on Ctrl-C at once, unless it has a handler. The handler runs
//! on a thread that Windows starts for it.

use std::sync::Mutex;

use windows_sys::Win32::Foundation::{FALSE, TRUE};
use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler};
use windows_sys::core::BOOL;

/// Is told whether the window closes, or the user signs out, and otherwise Ctrl-C or
/// Ctrl-Break was pressed.
type Told = Box<dyn Fn(bool) + Send>;

static TOLD: Mutex<Option<Told>> = Mutex::new(None);

/// Windows ends the program when the handler of a closing window returns, or 5 seconds
/// after it was called. Until then what runs can finish.
const CLOSING: std::time::Duration = std::time::Duration::from_secs(10);

extern "system" fn handler(event: u32) -> BOOL {
    let closing = !matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT);
    {
        let told = TOLD
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(told) = told.as_ref() else {
            return FALSE;
        };
        told(closing);
    }
    if closing {
        std::thread::sleep(CLOSING);
    }
    TRUE
}

/// Has the program end as it does without one when it is dropped.
#[derive(Debug)]
pub struct Interrupts(());

/// Calls `told` whenever Ctrl-C or Ctrl-Break is pressed in the console, or it closes.
/// There is one at a time: another takes the place of the first.
#[allow(
    unsafe_code,
    reason = "a handler can only be given to Windows by a call to it"
)]
pub fn interrupts(told: impl Fn(bool) + Send + 'static) -> std::io::Result<Interrupts> {
    *TOLD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Box::new(told));
    // SAFETY: the handler is a function of this program, there for as long as it runs.
    if unsafe { SetConsoleCtrlHandler(Some(handler), TRUE) } == FALSE {
        return Err(std::io::Error::last_os_error());
    }
    Ok(Interrupts(()))
}

impl Drop for Interrupts {
    #[allow(
        unsafe_code,
        reason = "a handler can only be taken back by a call to Windows"
    )]
    fn drop(&mut self) {
        // SAFETY: as above.
        unsafe { SetConsoleCtrlHandler(Some(handler), FALSE) };
        TOLD.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }
}
