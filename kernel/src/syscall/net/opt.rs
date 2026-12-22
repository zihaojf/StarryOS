use axerrno::{AxError, AxResult, LinuxError};
use axnet::options::{Configurable, GetSocketOption, SetSocketOption};
use linux_raw_sys::net::socklen_t;

use crate::{
    file::{FileLike, Socket},
    mm::{UserConstPtr, UserPtr},
};

const PROTO_TCP: u32 = linux_raw_sys::net::IPPROTO_TCP as u32;

const PROTO_IP: u32 = linux_raw_sys::net::IPPROTO_IP as u32;

mod conv {
    use axerrno::{AxError, AxResult};
    use axnet::options::UnixCredentials;
    use linux_raw_sys::{general::timeval, net::ucred};

    use crate::time::TimeValueLike;

    pub struct Int<T>(T);

    impl<T: TryFrom<i32> + TryInto<i32>> Int<T> {
        pub fn sys_to_rust(val: i32) -> AxResult<T> {
            T::try_from(val).map_err(|_| AxError::InvalidInput)
        }

        pub fn rust_to_sys(val: T) -> AxResult<i32> {
            val.try_into().map_err(|_| AxError::InvalidInput)
        }
    }

    pub struct IntBool;

    impl IntBool {
        pub fn sys_to_rust(val: i32) -> AxResult<bool> {
            Ok(val != 0)
        }

        pub fn rust_to_sys(val: bool) -> AxResult<i32> {
            Ok(val as _)
        }
    }

    pub struct Duration;

    impl Duration {
        pub fn sys_to_rust(val: timeval) -> AxResult<core::time::Duration> {
            val.try_into_time_value()
        }

        pub fn rust_to_sys(val: core::time::Duration) -> AxResult<timeval> {
            Ok(timeval::from_time_value(val))
        }
    }

    pub struct Ucred;

    impl Ucred {
        pub fn sys_to_rust(val: ucred) -> AxResult<UnixCredentials> {
            Ok(UnixCredentials {
                pid: val.pid,
                uid: val.uid,
                gid: val.gid,
            })
        }

        pub fn rust_to_sys(val: UnixCredentials) -> AxResult<ucred> {
            Ok(ucred {
                pid: val.pid,
                uid: val.uid,
                gid: val.gid,
            })
        }
    }
}

macro_rules! call_dispatch {
    ($dispatch:ident, $pat:expr) => {{
        use conv::*;
        use linux_raw_sys::net::*;

        call_dispatch! {
            $dispatch, $pat,
            (SOL_SOCKET, SO_REUSEADDR) => ReuseAddress as IntBool,
            (SOL_SOCKET, SO_ERROR) => Error,
            (SOL_SOCKET, SO_DONTROUTE) => DontRoute as IntBool,
            (SOL_SOCKET, SO_SNDBUF) => SendBuffer as Int<usize>,
            (SOL_SOCKET, SO_RCVBUF) => ReceiveBuffer as Int<usize>,
            (SOL_SOCKET, SO_KEEPALIVE) => KeepAlive as IntBool,
            (SOL_SOCKET, SO_RCVTIMEO) => ReceiveTimeout as Duration,
            (SOL_SOCKET, SO_SNDTIMEO) => SendTimeout as Duration,
            (SOL_SOCKET, SO_PASSCRED) => PassCredentials as IntBool,
            (SOL_SOCKET, SO_PEERCRED) => PeerCredentials as Ucred,

            (PROTO_TCP, TCP_NODELAY) => NoDelay as IntBool,
            (PROTO_TCP, TCP_MAXSEG) => MaxSegment as Int<usize>,

            (PROTO_IP, IP_TTL) => Ttl as Int<u8>,
        }
    }};
    ($dispatch:ident, $in:expr, $($pat:pat => $which:ident $(as $conv:ty)?),* $(,)?) => {
        match $in {
            $(
                $pat => {
                    dispatch!($which $(as $conv)?);
                }
            )*
            _ => return Err(AxError::from(LinuxError::ENOPROTOOPT)),
        }
    }
}

// Expose the original Linux ABI through tcpi_total_retrans. Newer callers use
// the length returned by getsockopt to detect extensions. Zero-fill statistics
// that our transport does not track, and never copy kernel padding to userspace.
fn get_tcp_info(fd: i32, optval: *mut u8, optlen: *mut socklen_t) -> AxResult<isize> {
    use core::mem::offset_of;

    use axnet::options::TcpState;
    use linux_raw_sys::net::tcp_info;
    use starry_vm::{VmMutPtr, VmPtr, vm_write_slice};

    let socket = Socket::from_fd(fd)?;
    let axnet::Socket::Tcp(tcp) = &socket.0 else {
        return Err(AxError::from(LinuxError::EOPNOTSUPP));
    };
    let requested = optlen.vm_read()?;
    if (requested as i32) < 0 {
        return Err(AxError::InvalidInput);
    }
    let info = tcp.connection_info();
    let mut bytes = [0u8; offset_of!(tcp_info, tcpi_pacing_rate)];
    bytes[offset_of!(tcp_info, tcpi_state)] = match info.state {
        TcpState::Established => 1,
        TcpState::SynSent => 2,
        TcpState::SynReceived => 3,
        TcpState::FinWait1 => 4,
        TcpState::FinWait2 => 5,
        TcpState::TimeWait => 6,
        TcpState::Closed => 7,
        TcpState::CloseWait => 8,
        TcpState::LastAck => 9,
        TcpState::Listen => 10,
        TcpState::Closing => 11,
    };
    macro_rules! put_u32 {
        ($field:ident, $value:expr) => {{
            let offset = offset_of!(tcp_info, $field);
            bytes[offset..offset + 4].copy_from_slice(&$value.to_ne_bytes());
        }};
    }
    put_u32!(tcpi_rto, info.rto_ms.saturating_mul(1000));
    put_u32!(tcpi_snd_mss, info.mss as u32);
    if let Some((rtt, variance)) = info.rtt_ms {
        put_u32!(tcpi_rtt, rtt.saturating_mul(1000));
        put_u32!(tcpi_rttvar, variance.saturating_mul(1000));
    }
    if let Some(window) = info.congestion_window {
        put_u32!(tcpi_snd_cwnd, window.div_ceil(info.mss.max(1)) as u32);
    }
    put_u32!(tcpi_total_retrans, info.total_retrans);

    let n = bytes.len().min(requested as usize);
    optlen.vm_write(n as socklen_t)?;
    if n != 0 {
        vm_write_slice(optval, &bytes[..n])?;
    }
    Ok(0)
}

// Only IP options backed by constants or atomics can run under a
// local descriptor borrow. Other options may acquire sleeping locks.
pub(crate) fn try_socket_option_irq_off(
    uctx: &axhal::uspace::UserContext,
    guard: &kernel_guard::NoPreemptIrqSave,
) -> Option<AxResult<isize>> {
    use linux_raw_sys::net::{SO_RCVBUF, SO_REUSEADDR, SO_SNDBUF, SOL_SOCKET};

    use crate::{
        file::{DescriptorFile, local_descriptor},
        mm::{read_resident_top_level, write_resident_top_level},
    };

    let name = uctx.arg2() as u32;
    let ptr = uctx.arg3();
    if uctx.arg1() as u32 != SOL_SOCKET
        || !matches!(name, SO_REUSEADDR | SO_SNDBUF | SO_RCVBUF)
        || ptr & 3 != 0
    {
        return None;
    }
    let set = uctx.sysno() == syscalls::Sysno::setsockopt as usize;
    let len = uctx.arg4();
    let mut word = [0; 4];
    let input = if set {
        if len as socklen_t != 4 || !read_resident_top_level(ptr as _, &mut word, guard) {
            return None;
        }
        Some(i32::from_ne_bytes(word))
    } else {
        // The regular ABI requires two readable, writable, aligned words.
        // Restrict the fast path to the exact size so that the first
        // store is idempotent even if the final store faults.
        if len & 3 != 0 || ptr == len
            || !read_resident_top_level(len as _, &mut word, guard)
            || u32::from_ne_bytes(word) != 4
            || !read_resident_top_level(ptr as _, &mut word, guard)
        {
            return None;
        }
        None
    };

    fn apply(socket: &Socket, name: u32, input: Option<i32>) -> AxResult<i32> {
        macro_rules! scalar {
            ($which:ident, $conv:ty) => {{
                if let Some(raw) = input {
                    let value = <$conv>::sys_to_rust(raw)?;
                    socket.set_option(SetSocketOption::$which(&value))?;
                    Ok(0)
                } else {
                    let mut value = Default::default();
                    socket.get_option(GetSocketOption::$which(&mut value))?;
                    <$conv>::rust_to_sys(value)
                }
            }};
        }
        match name {
            SO_REUSEADDR => scalar!(ReuseAddress, conv::IntBool),
            SO_SNDBUF => scalar!(SendBuffer, conv::Int<usize>),
            SO_RCVBUF => scalar!(ReceiveBuffer, conv::Int<usize>),
            _ => unreachable!(),
        }
    }

    // SAFETY: UP under the syscall IRQ guard. Only the three lock-free
    // TCP/UDP options above are allowed. No descriptor reference escapes.
    let result = unsafe {
        local_descriptor(uctx.arg0() as i32, |file| {
            let DescriptorFile::Other(file) = file else { return None };
            let socket = file.downcast_ref::<Socket>()?;
            if !matches!(&socket.0, axnet::Socket::Tcp(_) | axnet::Socket::Udp(_)) {
                return None;
            }
            Some(apply(socket, name, input))
        })
    }??;
    if set {
        // The option has already been applied. Do not replay a setter,
        // including unsupported options rejected by the transport.
        return Some(result.map(|_| 0));
    }
    let value = result.ok()?;
    if !write_resident_top_level(len as _, &4u32.to_ne_bytes(), guard)
        || !write_resident_top_level(ptr as _, &value.to_ne_bytes(), guard)
    {
        return None;
    }
    Some(Ok(0))
}

pub fn sys_getsockopt(
    fd: i32,
    level: u32,
    optname: u32,
    optval: UserPtr<u8>,
    optlen: UserPtr<socklen_t>,
) -> AxResult<isize> {
    if level == PROTO_TCP && optname == linux_raw_sys::net::TCP_INFO {
        return get_tcp_info(
            fd,
            optval.address().as_mut_ptr(),
            optlen.address().as_mut_ptr_of(),
        );
    }
    let optlen = optlen.get_as_mut()?;
    debug!(
        "sys_getsockopt <= fd: {}, level: {}, optname: {}, optval: {:?}, optlen: {}",
        fd,
        level,
        optname,
        optval.address(),
        optlen,
    );

    fn get<'a, T: 'static>(val: UserPtr<u8>, len: &mut socklen_t) -> AxResult<&'a mut T> {
        if (*len as usize) < size_of::<T>() {
            return Err(AxError::InvalidInput);
        }
        *len = size_of::<T>() as socklen_t;
        val.cast().get_as_mut()
    }

    let socket = Socket::from_fd(fd)?;
    macro_rules! dispatch {
        ($which:ident) => {
            socket.get_option(GetSocketOption::$which(get(optval, optlen)?))?;
        };
        ($which:ident as $conv:ty) => {
            let mut val = Default::default();
            socket.get_option(GetSocketOption::$which(&mut val))?;
            *get(optval, optlen)? = <$conv>::rust_to_sys(val)?;
        };
    }
    call_dispatch!(dispatch, (level, optname));

    Ok(0)
}

pub fn sys_setsockopt(
    fd: i32,
    level: u32,
    optname: u32,
    optval: UserConstPtr<u8>,
    optlen: socklen_t,
) -> AxResult<isize> {
    debug!(
        "sys_setsockopt <= fd: {}, level: {}, optname: {}, optval: {:?}, optlen: {}",
        fd,
        level,
        optname,
        optval.address(),
        optlen
    );

    fn get<'a, T: 'static>(val: UserConstPtr<u8>, len: socklen_t) -> AxResult<&'a T> {
        if len as usize != size_of::<T>() {
            return Err(AxError::InvalidInput);
        }
        val.cast().get_as_ref()
    }

    let socket = Socket::from_fd(fd)?;
    if level == PROTO_TCP
        && optname == linux_raw_sys::net::TCP_INFO
        && matches!(socket.0, axnet::Socket::Unix(_))
    {
        return Err(AxError::from(LinuxError::EOPNOTSUPP));
    }
    macro_rules! dispatch {
        ($which:ident) => {
            socket.set_option(SetSocketOption::$which(get(optval, optlen)?))?;
        };
        ($which:ident as $conv:ty) => {
            let mut val = <$conv>::sys_to_rust(*get(optval, optlen)?)?;
            socket.set_option(SetSocketOption::$which(&mut val))?;
        };
    }
    call_dispatch!(dispatch, (level, optname));

    Ok(0)
}
