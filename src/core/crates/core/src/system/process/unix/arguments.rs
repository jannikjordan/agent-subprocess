//! The exact argument and environment block of an `execve`, and its limits.

use super::Spec;
use crate::base::failure::Failure;
use std::ffi::{CString, OsStr};
use std::io;
use std::os::unix::ffi::OsStrExt;

pub(super) fn nul_free(value: &OsStr) -> io::Result<CString> {
    CString::new(value.as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
}

pub(super) struct ExecArguments {
    pub(super) argv: Vec<CString>,
    pub(super) env: Vec<CString>,
}

impl ExecArguments {
    pub(super) fn encode(spec: &Spec) -> io::Result<Self> {
        let argv = spec
            .argv
            .iter()
            .map(|argument| nul_free(argument))
            .collect::<io::Result<_>>()?;
        let env = spec
            .env
            .iter()
            .map(|(key, value)| {
                nul_free(OsStr::from_bytes(
                    &[key.as_bytes(), b"=", value.as_bytes()].concat(),
                ))
            })
            .collect::<io::Result<_>>()?;
        Ok(Self { argv, env })
    }

    pub(super) fn check_size(&self, arg_max: usize) -> Result<(), Failure> {
        const HEADROOM: usize = 4 * 1024;
        const POINTER: usize = size_of::<*const libc::c_char>();
        #[cfg(target_os = "linux")]
        let string_max = 32 * launch_limit(libc::_SC_PAGESIZE)?;
        // The extra space covers OS-supplied data. Both pointer arrays end
        // in a null pointer in addition to the NUL on each string.
        let mut remaining = arg_max
            .checked_sub(HEADROOM + 2 * POINTER)
            .ok_or_else(super::argument_size_failure)?;
        for value in self.argv.iter().chain(&self.env) {
            let bytes = value.as_bytes_with_nul().len();
            #[cfg(target_os = "linux")]
            if bytes > string_max {
                return Err(super::argument_size_failure());
            }
            remaining = remaining
                .checked_sub(bytes + POINTER)
                .ok_or_else(super::argument_size_failure)?;
        }
        Ok(())
    }
}

pub(super) fn launch_limit(name: libc::c_int) -> Result<usize, Failure> {
    // SAFETY: the selector is constant and sysconf takes no pointers.
    let value = unsafe { libc::sysconf(name) };
    usize::try_from(value)
        .ok()
        .filter(|&value| value > 0)
        .ok_or_else(launch_limit_failure)
}

fn launch_limit_failure() -> Failure {
    Failure::new(
        "provider_error",
        "The core could not read a host launch limit.",
    )
}

#[cfg(any(test, target_os = "linux"))]
pub(super) fn linux_argument_limit(stack: u128) -> usize {
    // Linux execve uses a fixed 128 KiB floor even on hosts with larger pages.
    // Its separate per-string limit is 32 native pages.
    (stack / 4).clamp(128 * 1024, 6 * 1024 * 1024) as usize
}

pub(crate) fn argument_limit() -> Result<usize, Failure> {
    #[cfg(target_os = "linux")]
    {
        let mut stack = std::mem::MaybeUninit::<libc::rlimit>::uninit();
        // SAFETY: getrlimit initializes the structure when it succeeds.
        if unsafe { libc::getrlimit(libc::RLIMIT_STACK, stack.as_mut_ptr()) } != 0 {
            return Err(launch_limit_failure());
        }
        // SAFETY: the successful call initialized both fields.
        Ok(linux_argument_limit(u128::from(
            unsafe { stack.assume_init() }.rlim_cur,
        )))
    }
    #[cfg(not(target_os = "linux"))]
    launch_limit(libc::_SC_ARG_MAX)
}

pub(in crate::system::process) fn check_argument_size(spec: &Spec) -> crate::base::failure::Result<()> {
    let arg_max = argument_limit()?;
    Ok(ExecArguments::encode(spec)?.check_size(arg_max)?)
}
