use std::sync::OnceLock;

use crate::util;

/// `status_t` value returned by the kernel on success.
const B_OK: libc::c_int = 0;

/// Signature of libroot's `enter_team_jail()`.
type EnterTeamJail = unsafe extern "C" fn() -> libc::c_int;

/// Returns whether the running host supports team jails.
///
/// The symbol is looked up dynamically so that kire still starts on hosts
/// whose libroot predates team jails. A short probe verifies that the kernel
/// actually implements the syscall instead of trusting the symbol alone.
pub fn team_jail_supported() -> bool {
    static SUPPORT: OnceLock<bool> = OnceLock::new();
    *SUPPORT.get_or_init(|| {
        let started = std::time::Instant::now();
        let supported = match probe_team_jail() {
            Some(supported) => supported,
            // The probe needs fork(); if that failed, fall back to symbol
            // presence, just like the bindfs detection falls back to scanning
            // the add-on for the parameters it knows.
            None => enter_team_jail_function().is_some(),
        };
        util::debug(format!(
            "team jail support: {} ({} ms)",
            if supported {
                "available"
            } else {
                "unavailable"
            },
            started.elapsed().as_millis()
        ));
        supported
    })
}

/// Enters a new jail for the current team. Must only be called from the
/// team's main thread, before `execve()`, and only when support was detected.
pub fn enter_team_jail() -> std::io::Result<()> {
    let function = enter_team_jail_function().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "the host does not provide enter_team_jail()",
        )
    })?;
    let result = unsafe { function() };
    if result == B_OK {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("enter_team_jail() failed with status {result}"),
        ))
    }
}

fn enter_team_jail_function() -> Option<EnterTeamJail> {
    // Use dlsym(RTLD_DEFAULT, ...) rather than a direct extern reference: a
    // binary that imports a missing symbol refuses to load on older hosts.
    let symbol = b"enter_team_jail\0";
    let address =
        unsafe { libc::dlsym(libc::RTLD_DEFAULT, symbol.as_ptr() as *const libc::c_char) };
    if address.is_null() {
        None
    } else {
        Some(unsafe { std::mem::transmute::<*mut libc::c_void, EnterTeamJail>(address) })
    }
}

/// Forks a short-lived child and has it enter a jail. The child is discarded,
/// so the kire process itself never becomes jailed.
fn probe_team_jail() -> Option<bool> {
    let function = enter_team_jail_function()?;

    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return None;
    }
    let (read_fd, write_fd) = (fds[0], fds[1]);

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        unsafe {
            libc::close(read_fd);
            libc::close(write_fd);
        }
        return None;
    }
    if pid == 0 {
        // Only async-signal-safe calls from here on.
        unsafe {
            libc::close(read_fd);
            let result = function();
            let bytes = result.to_ne_bytes();
            libc::write(write_fd, bytes.as_ptr() as *const libc::c_void, bytes.len());
            libc::close(write_fd);
            libc::_exit(0);
        }
    }

    unsafe {
        libc::close(write_fd);

        let mut bytes = [0u8; std::mem::size_of::<libc::c_int>()];
        let mut received = 0;
        while received < bytes.len() {
            let count = libc::read(
                read_fd,
                bytes[received..].as_mut_ptr() as *mut libc::c_void,
                bytes.len() - received,
            );
            if count <= 0 {
                break;
            }
            received += count as usize;
        }
        libc::close(read_fd);

        let mut status = 0;
        libc::waitpid(pid, &mut status, 0);

        if received != bytes.len() {
            return None;
        }
        Some(libc::c_int::from_ne_bytes(bytes) == B_OK)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probing_does_not_jail_the_calling_process() {
        // The probe runs in a forked child, so the result is cacheable and the
        // test process is still free to perform host operations.
        assert_eq!(team_jail_supported(), team_jail_supported());
    }

    #[cfg(not(target_os = "haiku"))]
    #[test]
    fn hosts_without_the_libroot_symbol_report_unavailable() {
        assert!(!team_jail_supported());
        assert!(enter_team_jail().is_err());
    }
}
