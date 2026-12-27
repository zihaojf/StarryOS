use axerrno::AxResult;

use crate::task::do_exit;

#[inline]
pub(crate) fn sys_exit_current(
    curr: &axtask::CurrentTask, thr: &crate::task::Thread, exit_code: i32,
) -> AxResult<isize> {
    crate::task::do_exit_current(curr, thr, exit_code << 8, false);
    Ok(0)
}

pub fn sys_exit(exit_code: i32) -> AxResult<isize> {
    do_exit(exit_code << 8, false);
    Ok(0)
}

pub fn sys_exit_group(exit_code: i32) -> AxResult<isize> {
    do_exit(exit_code << 8, true);
    Ok(0)
}
