use alloc::vec;
use core::ffi::c_char;

use axconfig::ARCH;
use axerrno::{AxError, AxResult};
use axfs::FS_CONTEXT;
use axtask::current;
use linux_raw_sys::{
    general::{GRND_INSECURE, GRND_NONBLOCK, GRND_RANDOM},
    system::{new_utsname, sysinfo},
};
use starry_vm::{VmMutPtr, VmPtr, vm_write_slice};

use crate::task::{AsThread, Ids, processes};

pub fn sys_getuid() -> AxResult<isize> {
    Ok(current().as_thread().credentials.read().uid.real as isize)
}

pub fn sys_geteuid() -> AxResult<isize> {
    Ok(current().as_thread().credentials.read().uid.effective as isize)
}

pub fn sys_setuid(id: u32) -> AxResult<isize> {
    let curr = current();
    let mut cred = curr.as_thread().credentials.write();
    let privileged = cred.uid.effective == 0;
    cred.uid.set(id, privileged)?;
    Ok(0)
}

pub fn sys_setreuid(real: u32, effective: u32) -> AxResult<isize> {
    let curr = current();
    let mut cred = curr.as_thread().credentials.write();
    let privileged = cred.uid.effective == 0;
    cred.uid.set_re(real, effective, privileged)?;
    Ok(0)
}

pub fn sys_setresuid(real: u32, effective: u32, saved: u32) -> AxResult<isize> {
    let curr = current();
    let mut cred = curr.as_thread().credentials.write();
    let privileged = cred.uid.effective == 0;
    cred.uid.set_res(real, effective, saved, privileged)?;
    Ok(0)
}

pub fn sys_getresuid(real: *mut u32, effective: *mut u32, saved: *mut u32) -> AxResult<isize> {
    let Ids {
        real: r,
        effective: e,
        saved: s,
    } = current().as_thread().credentials.read().uid;
    real.vm_write(r)?;
    effective.vm_write(e)?;
    saved.vm_write(s)?;
    Ok(0)
}

pub fn sys_getgid() -> AxResult<isize> {
    Ok(current().as_thread().credentials.read().gid.real as isize)
}

pub fn sys_getegid() -> AxResult<isize> {
    Ok(current().as_thread().credentials.read().gid.effective as isize)
}

pub fn sys_setgid(id: u32) -> AxResult<isize> {
    let curr = current();
    let mut cred = curr.as_thread().credentials.write();
    let privileged = cred.uid.effective == 0;
    cred.gid.set(id, privileged)?;
    Ok(0)
}

pub fn sys_setregid(real: u32, effective: u32) -> AxResult<isize> {
    let curr = current();
    let mut cred = curr.as_thread().credentials.write();
    let privileged = cred.uid.effective == 0;
    cred.gid.set_re(real, effective, privileged)?;
    Ok(0)
}

pub fn sys_setresgid(real: u32, effective: u32, saved: u32) -> AxResult<isize> {
    let curr = current();
    let mut cred = curr.as_thread().credentials.write();
    let privileged = cred.uid.effective == 0;
    cred.gid.set_res(real, effective, saved, privileged)?;
    Ok(0)
}

pub fn sys_getresgid(real: *mut u32, effective: *mut u32, saved: *mut u32) -> AxResult<isize> {
    let Ids {
        real: r,
        effective: e,
        saved: s,
    } = current().as_thread().credentials.read().gid;
    real.vm_write(r)?;
    effective.vm_write(e)?;
    saved.vm_write(s)?;
    Ok(0)
}

pub fn sys_getgroups(size: usize, list: *mut u32) -> AxResult<isize> {
    let groups = current().as_thread().credentials.read().groups.clone();
    if size > i32::MAX as usize || (size != 0 && size < groups.len()) {
        return Err(AxError::InvalidInput);
    }
    if size != 0 && !groups.is_empty() {
        vm_write_slice(list, &groups)?;
    }
    Ok(groups.len() as isize)
}

pub fn sys_setgroups(size: usize, list: *const u32) -> AxResult<isize> {
    let curr = current();
    if curr.as_thread().credentials.read().uid.effective != 0 {
        return Err(AxError::OperationNotPermitted);
    }
    if size > 65536 {
        return Err(AxError::InvalidInput);
    }
    let mut groups = alloc::vec::Vec::with_capacity(size);
    for i in 0..size {
        let gid = list.wrapping_add(i).vm_read()?;
        if gid == u32::MAX {
            return Err(AxError::InvalidInput);
        }
        groups.push(gid);
    }
    groups.sort_unstable();
    curr.as_thread().credentials.write().groups = groups.into();
    Ok(0)
}

const fn pad_str(info: &str) -> [c_char; 65] {
    let mut data: [c_char; 65] = [0; 65];
    // this needs #![feature(const_copy_from_slice)]
    // data[..info.len()].copy_from_slice(info.as_bytes());
    unsafe {
        core::ptr::copy_nonoverlapping(info.as_ptr().cast(), data.as_mut_ptr(), info.len());
    }
    data
}

const UTSNAME: new_utsname = new_utsname {
    sysname: pad_str("Linux"),
    nodename: pad_str("starry"),
    release: pad_str("10.0.0"),
    version: pad_str("10.0.0"),
    machine: pad_str(ARCH),
    domainname: pad_str("https://github.com/Starry-OS/StarryOS"),
};

pub fn sys_uname(name: *mut new_utsname) -> AxResult<isize> {
    name.vm_write(UTSNAME)?;
    Ok(0)
}

pub fn sys_sysinfo(info: *mut sysinfo) -> AxResult<isize> {
    // FIXME: Zeroable
    let mut kinfo: sysinfo = unsafe { core::mem::zeroed() };
    kinfo.procs = processes().len() as _;
    kinfo.mem_unit = 1;
    info.vm_write(kinfo)?;
    Ok(0)
}

pub fn sys_syslog(_type: i32, _buf: *mut c_char, _len: usize) -> AxResult<isize> {
    Ok(0)
}

bitflags::bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct GetRandomFlags: u32 {
        const NONBLOCK = GRND_NONBLOCK;
        const RANDOM = GRND_RANDOM;
        const INSECURE = GRND_INSECURE;
    }
}

pub fn sys_getrandom(buf: *mut u8, len: usize, flags: u32) -> AxResult<isize> {
    let flags = GetRandomFlags::from_bits(flags).ok_or(AxError::InvalidInput)?;
    if flags.contains(GetRandomFlags::RANDOM | GetRandomFlags::INSECURE) {
        return Err(AxError::InvalidInput);
    }
    if len == 0 {
        return Ok(0);
    }

    debug!("sys_getrandom <= buf: {buf:p}, len: {len}, flags: {flags:?}");

    let path = if flags.contains(GetRandomFlags::RANDOM) {
        "/dev/random"
    } else {
        "/dev/urandom"
    };

    let f = FS_CONTEXT.lock().resolve(path)?;
    let mut kbuf = vec![0; len];
    let len = f.entry().as_file()?.read_at(&mut kbuf, 0)?;

    vm_write_slice(buf, &kbuf)?;

    Ok(len as _)
}

pub fn sys_seccomp(_op: u32, _flags: u32, _args: *const ()) -> AxResult<isize> {
    warn!("dummy sys_seccomp");
    Ok(0)
}

pub fn sys_reboot(_magic: u32, _magic2: u32, cmd: u32, _arg: usize) -> AxResult<isize> {
    info!("sys_reboot <= cmd: {cmd:#x}");
    // All reboot commands (power-off, halt, restart) terminate the machine in a
    // QEMU based evaluation environment.
    axhal::power::system_off();
}

#[cfg(target_arch = "riscv64")]
pub fn sys_riscv_flush_icache() -> AxResult<isize> {
    riscv::asm::fence_i();
    Ok(0)
}
