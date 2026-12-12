//! The ordinary daemon needs CAP_NET_RAW for HCI. The case controller and
//! its authenticated Python worker run without capabilities.
use std::io;
use std::os::unix::process::CommandExt as _;
use std::process::Command;

use anyhow::{Context as _, Result};

#[repr(C)]
struct CapHeader {
    version: u32,
    pid: libc::pid_t,
}

pub(super) fn unprivileged() -> Result<()> {
    // linux/capability.h v3: two words each of effective, permitted and
    // inheritable caps. PID zero names the calling thread, before Tokio starts.
    let mut header = CapHeader {
        version: 0x2008_0522,
        pid: 0,
    };
    let mut caps = [[0u32; 3]; 2];
    let cvt = |rc: libc::c_long| {
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(rc)
        }
    };

    let zero: libc::c_ulong = 0;

    // SAFETY: both buffers have the v3 kernel layout and remain live for the call.
    cvt(unsafe { libc::syscall(libc::SYS_capget, &raw mut header, &raw mut caps) })
        .context("reading controller capabilities")?;
    // SAFETY: prctl takes scalar arguments only for this operation.
    let locked =
        cvt(unsafe { libc::prctl(libc::PR_GET_NO_NEW_PRIVS, zero, zero, zero, zero) } as _)?;
    if locked == 1 && caps == [[0; 3]; 2] {
        return Ok(());
    }

    // SAFETY: prctl takes scalar arguments; dropping all capability sets
    // also clears any ambient capabilities before our descriptors are created.
    cvt(unsafe {
        libc::prctl(
            libc::PR_SET_NO_NEW_PRIVS,
            1 as libc::c_ulong,
            zero,
            zero,
            zero,
        )
    } as _)?;
    caps = [[0; 3]; 2];
    // SAFETY: capset reads the same v3 buffers as capget.
    cvt(unsafe { libc::syscall(libc::SYS_capset, &raw mut header, &raw const caps) })
        .context("dropping controller capabilities")?;
    // Linux resets dumpability on exec. The worker can now authenticate our
    // executable via procfs without making a privileged process inspectable.
    Err(Command::new("/proc/self/exe")
        .args(std::env::args_os().skip(1))
        .exec())
    .context("re-executing the unprivileged case controller")
}
