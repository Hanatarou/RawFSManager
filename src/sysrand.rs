//! Random bytes from the operating system, for keys and IVs: `/dev/urandom`, or
//! `BCryptGenRandom` on Windows (which has no `/dev/urandom`).

/// Fills `buf` from the system source; `false` when it gave nothing (the caller then decides).
#[cfg_attr(windows, allow(unsafe_code))] // windows-sys is raw FFI by design; the call is SAFETY-commented.
pub fn os_fill(buf: &mut [u8]) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
        let Ok(len) = u32::try_from(buf.len()) else {
            return false;
        };
        // SAFETY: `buf` is valid for `len` bytes for the whole call; a null algorithm handle with
        // BCRYPT_USE_SYSTEM_PREFERRED_RNG asks for the system generator, which keeps no pointer.
        let status = unsafe { BCryptGenRandom(std::ptr::null_mut(), buf.as_mut_ptr(), len, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
        status == 0
    }
    #[cfg(not(windows))]
    {
        use std::io::Read;
        std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(buf)).is_ok()
    }
}

/// Fills `buf` for keys and IVs: without the system source nothing is made
/// up, as a repeated IV or a guessable key would break the encryption.
pub fn fill(buf: &mut [u8]) -> std::io::Result<()> {
    if os_fill(buf) {
        Ok(())
    } else {
        Err(std::io::Error::other("the system gave no random bytes"))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_system_gives_bytes_that_differ_between_calls() {
        let (mut a, mut b) = ([0u8; 32], [0u8; 32]);
        assert!(super::os_fill(&mut a) && super::os_fill(&mut b));
        assert_ne!(a, b);
        assert_ne!(a, [0u8; 32]);
    }
}
