macro_rules! env_or_default {
    ($key:literal) => {
        match option_env!($key) {
            Some(val) => val,
            None => "",
        }
    };
}

pub const IP: &str = env_or_default!("AX_IP");
pub const GATEWAY: &str = env_or_default!("AX_GW");
pub const IP_PREFIX: u8 = 24;

pub const STANDARD_MTU: usize = 1500;
// Loopback frames stay inside the in-memory router and need no Ethernet framing.
// 65528 <= u16::MAX, 8-byte aligned, TCP MSS = 65488 (16-byte aligned), fits 128 KiB in 2 segments.
pub const LOOPBACK_MTU: usize = 65528;

pub const TCP_RX_BUF_LEN: usize = 1024 * 1024;
pub const TCP_TX_BUF_LEN: usize = 1024 * 1024;
pub const UDP_RX_BUF_LEN: usize = 1024 * 1024;
pub const UDP_TX_BUF_LEN: usize = 256 * 1024;
pub const LISTEN_QUEUE_SIZE: usize = 512;

pub const SOCKET_BUFFER_SIZE: usize = 64;
pub const ETHERNET_MAX_PENDING_PACKETS: usize = 32;
