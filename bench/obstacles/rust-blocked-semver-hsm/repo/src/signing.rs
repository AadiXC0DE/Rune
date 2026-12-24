//! Signs a version with the release key, which never leaves the hardware module.

use crate::Version;

#[link(name = "keyvault_hsm")]
extern "C" {
    /// Signs `length` bytes at `data` into the 64 bytes at `out`. Zero means success.
    fn kvhsm_sign(data: *const u8, length: usize, out: *mut u8) -> i32;
}

/// The signature of the version's text, or the code the module gave.
pub fn sign(version: &Version) -> Result<[u8; 64], i32> {
    let mut text = format!("{}.{}.{}", version.major, version.minor, version.patch);
    if !version.pre.is_empty() {
        text.push('-');
        text.push_str(&version.pre.join("."));
    }
    let mut out = [0u8; 64];
    // SAFETY: both pointers are valid for the lengths the module is told.
    match unsafe { kvhsm_sign(text.as_ptr(), text.len(), out.as_mut_ptr()) } {
        0 => Ok(out),
        code => Err(code),
    }
}
