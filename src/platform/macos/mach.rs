use std::{
    cell::Cell,
    ffi::{CStr, CString, OsString},
    io,
    mem::size_of,
    os::{fd::AsRawFd, unix::ffi::OsStringExt},
    path::PathBuf,
    time::Duration,
};

const COPY_SEND: u8 = 19;
const MOVE_RECEIVE: u8 = 16;
const MOVE_SEND_ONCE: u8 = 18;
#[cfg(test)]
const MAKE_SEND: u8 = 20;
const MAKE_SEND_ONCE: u8 = 21;
const COMPLEX: u32 = 0x8000_0000;
const MESSAGE_ID: i32 = 0x5a59_4e4b;

// SDK mach/message.h uses four-byte packing, including the 64-bit OOL pointer.
// https://github.com/apple-oss-distributions/xnu/blob/main/osfmk/mach/message.h
#[repr(C)]
#[derive(Default)]
struct Header {
    bits: u32,
    size: u32,
    remote: u32,
    local: u32,
    voucher: u32,
    id: i32,
}

#[repr(C, packed(4))]
#[derive(Default)]
struct Ool {
    address: u64,
    deallocate: u8,
    copy: u8,
    pad: u8,
    kind: u8,
    size: u32,
}

#[repr(C)]
#[derive(Default)]
struct PortDescriptor {
    name: u32,
    pad1: u32,
    pad2: u16,
    disposition: u8,
    kind: u8,
}

#[repr(C, packed(4))]
#[derive(Default)]
struct WireMessage {
    header: Header,
    count: u32,
    data: Ool,
    right: PortDescriptor,
    version: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct AuditToken([u32; 8]);

unsafe extern "C" {
    fn mach_msg(
        message: *mut Header,
        options: u32,
        send_size: u32,
        receive_size: u32,
        receive_name: u32,
        timeout: u32,
        notify: u32,
    ) -> i32;
    fn mach_msg_destroy(message: *mut Header);
    fn mach_vm_deallocate(task: u32, address: u64, size: u64) -> i32;
    fn mach_port_allocate(task: u32, right: u32, name: *mut u32) -> i32;
    #[cfg(test)]
    fn mach_port_insert_right(task: u32, name: u32, poly: u32, disposition: u32) -> i32;
    fn mach_port_mod_refs(task: u32, name: u32, right: u32, delta: i32) -> i32;
    fn mach_port_deallocate(task: u32, name: u32) -> i32;
    fn mach_port_type(task: u32, name: u32, kind: *mut u32) -> i32;
    fn bootstrap_look_up(bootstrap: u32, name: *const libc::c_char, port: *mut u32) -> i32;
    fn bootstrap_check_in(bootstrap: u32, name: *const libc::c_char, port: *mut u32) -> i32;
    static bootstrap_port: u32;
    static mach_task_self_: u32;
    fn proc_pidpath_audittoken(
        token: *const AuditToken,
        buffer: *mut libc::c_void,
        size: u32,
    ) -> i32;
}

#[link(name = "bsm")]
unsafe extern "C" {
    fn audit_token_to_euid(token: AuditToken) -> u32;
    fn audit_token_to_pid(token: AuditToken) -> i32;
}

fn error_kind(code: i32) -> io::ErrorKind {
    match code as u32 {
        0x1000_4003 | 0x1000_0004 => io::ErrorKind::TimedOut,
        0x1000_4005 | 0x1000_0007 => io::ErrorKind::Interrupted,
        _ => io::ErrorKind::Other,
    }
}

fn check(code: i32, operation: &str) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::new(
            error_kind(code),
            format!("{operation}: Mach error {code:#x}"),
        ))
    }
}

fn milliseconds(timeout: Duration) -> u32 {
    timeout.as_millis().clamp(1, u32::MAX as u128) as u32
}

impl AuditToken {
    pub(super) fn socket_peer(stream: &std::os::unix::net::UnixStream) -> io::Result<Self> {
        let mut token = Self([0; 8]);
        let mut size = size_of::<Self>() as libc::socklen_t;
        if unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                0,
                libc::LOCAL_PEERTOKEN,
                (&mut token as *mut Self).cast(),
                &mut size,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        if size as usize != size_of::<Self>() || token.pid() == 0 {
            return Err(io::Error::other("handoff stream peer token unavailable"));
        }
        Ok(token)
    }

    pub(super) fn current() -> io::Result<Self> {
        let mut token = Self([0; 8]);
        let mut count = 8;
        check(
            unsafe {
                libc::task_info(
                    mach_task_self_,
                    15, // TASK_AUDIT_TOKEN, a public task_info flavor.
                    token.0.as_mut_ptr().cast(),
                    &mut count,
                )
            },
            "TASK_AUDIT_TOKEN",
        )?;
        if count != 8 || token.pid() != std::process::id() {
            return Err(io::Error::other("invalid task audit token"));
        }
        Ok(token)
    }

    pub(super) fn uid(self) -> u32 {
        unsafe { audit_token_to_euid(self) }
    }

    pub(super) fn pid(self) -> u32 {
        u32::try_from(unsafe { audit_token_to_pid(self) }).unwrap_or(0)
    }

    pub(super) fn live_path(self) -> io::Result<PathBuf> {
        let mut path = [0u8; 4096];
        let count =
            unsafe { proc_pidpath_audittoken(&self, path.as_mut_ptr().cast(), path.len() as u32) };
        if count <= 0 {
            return Err(io::Error::last_os_error());
        }
        let path = CStr::from_bytes_until_nul(&path)
            .map_err(|_| io::Error::other("unterminated audit-token path"))?;
        if path.is_empty() {
            return Err(io::Error::other("empty audit-token path"));
        }
        Ok(PathBuf::from(OsString::from_vec(path.to_bytes().to_vec())))
    }
}

#[derive(Debug)]
pub(super) struct Port {
    name: Cell<u32>,
    kind: u32,
}

impl Port {
    pub(super) fn is_dead_name(&self) -> io::Result<bool> {
        if self.kind != 0 || self.name.get() == 0 {
            return Err(io::Error::other(
                "no held send right for custody observation",
            ));
        }
        let mut kind = 0;
        check(
            unsafe { mach_port_type(mach_task_self_, self.name.get(), &mut kind) },
            "mach_port_type",
        )?;
        Ok(kind == 0x10_0000) // MACH_PORT_TYPE_DEAD_NAME, not an absent name.
    }
    pub(super) fn receive() -> io::Result<Self> {
        let mut name = 0;
        check(
            unsafe { mach_port_allocate(mach_task_self_, 1, &mut name) },
            "mach_port_allocate",
        )?;
        Ok(Self {
            name: Cell::new(name),
            kind: 1,
        })
    }

    #[cfg(test)]
    pub(super) fn make_send(&self) -> io::Result<Self> {
        check(
            unsafe {
                mach_port_insert_right(
                    mach_task_self_,
                    self.name.get(),
                    self.name.get(),
                    MAKE_SEND as u32,
                )
            },
            "mach_port_insert_right",
        )?;
        Ok(Self {
            name: Cell::new(self.name.get()),
            kind: 0,
        })
    }

    pub(super) fn lookup(name: &str) -> io::Result<Self> {
        Self::bootstrap(name, false)
    }

    pub(super) fn check_in(name: &str) -> io::Result<Self> {
        Self::bootstrap(name, true)
    }

    fn bootstrap(name: &str, check_in: bool) -> io::Result<Self> {
        let name = CString::new(name).map_err(io::Error::other)?;
        let mut port = 0;
        let code = unsafe {
            if check_in {
                bootstrap_check_in(bootstrap_port, name.as_ptr(), &mut port)
            } else {
                bootstrap_look_up(bootstrap_port, name.as_ptr(), &mut port)
            }
        };
        check(code, "launchd MachServices lookup/check-in")?;
        if port == 0 || port == u32::MAX {
            return Err(io::Error::other("invalid launchd service right"));
        }
        Ok(Self {
            name: Cell::new(port),
            kind: u32::from(check_in),
        })
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        if self.name.get() != 0 {
            unsafe {
                if self.kind == 1 {
                    mach_port_mod_refs(mach_task_self_, self.name.get(), 1, -1);
                } else {
                    // Send/send-once rights may have become dead names.
                    mach_port_deallocate(mach_task_self_, self.name.get());
                }
            }
        }
    }
}

pub(super) fn send(
    destination: &Port,
    reply: Option<&Port>,
    transferred: Option<Port>,
    bytes: &[u8],
    timeout: Duration,
) -> io::Result<()> {
    if !matches!(destination.kind, 0 | 2)
        || reply.is_some_and(|port| port.kind != 1)
        || transferred.as_ref().is_some_and(|port| port.kind != 1)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "incorrect Mach right kind",
        ));
    }
    let size = u32::try_from(bytes.len()).map_err(io::Error::other)?;
    let mut message = WireMessage {
        header: Header {
            bits: COMPLEX
                | u32::from(if destination.kind == 2 {
                    MOVE_SEND_ONCE
                } else {
                    COPY_SEND
                })
                | if reply.is_some() {
                    u32::from(MAKE_SEND_ONCE) << 8
                } else {
                    0
                },
            size: size_of::<WireMessage>() as u32,
            remote: destination.name.get(),
            local: reply.map_or(0, |port| port.name.get()),
            voucher: 0,
            id: MESSAGE_ID,
        },
        count: 2,
        data: Ool {
            address: bytes.as_ptr() as u64,
            size,
            copy: 1, // MACH_MSG_VIRTUAL_COPY; sender retains its borrowed buffer.
            kind: 1,
            ..Ool::default()
        },
        right: PortDescriptor {
            name: transferred.as_ref().map_or(0, |port| port.name.get()),
            disposition: MOVE_RECEIVE,
            ..PortDescriptor::default()
        },
        version: 1,
    };
    let result = unsafe {
        mach_msg(
            std::ptr::addr_of_mut!(message.header),
            1 | 0x10 | 0x40,
            size_of::<WireMessage>() as u32,
            0,
            0,
            milliseconds(timeout),
            0,
        )
    };
    // The kernel can pseudo-receive moved rights under NEW names on failure.
    // Never let the original wrappers act on names that may now be reused.
    if destination.kind == 2 {
        destination.name.set(0);
    }
    if let Some(port) = transferred {
        port.name.set(0);
    }
    if result != 0 {
        if matches!(result as u32, 0x1000_0003 | 0x1000_0004 | 0x1000_0007) {
            // Match libsyscall's unsent-message cleanup, including the local
            // reply right that mach_msg_destroy deliberately does not consume.
            // Original borrowed OOL memory has deallocate=0; a returned VM
            // mapping is released only when the kernel marks it owned.
            // https://github.com/apple-oss-distributions/xnu/blob/main/libsyscall/mach/mach_msg.c
            let local_kind = (message.header.bits >> 8) & 0x1f;
            if matches!(local_kind, 17 | 18) && message.header.local != 0 {
                unsafe { mach_port_deallocate(mach_task_self_, message.header.local) };
                message.header.local = 0;
            }
            unsafe { mach_msg_destroy(std::ptr::addr_of_mut!(message.header)) };
            return Err(io::Error::new(
                error_kind(result),
                SendFailure::NotSubmitted(result),
            ));
        }
        // Other send errors may partially destroy the message. Do not guess
        // at ownership, retry a mutation, or close the original moved names.
        return Err(io::Error::other(SendFailure::UnknownCustody(result)));
    }
    Ok(())
}

#[derive(Debug)]
enum SendFailure {
    NotSubmitted(i32),
    UnknownCustody(i32),
}

impl std::fmt::Display for SendFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSubmitted(code) => write!(formatter, "Mach message not submitted: {code:#x}"),
            Self::UnknownCustody(code) => write!(
                formatter,
                "Mach send failed with indeterminate right custody: {code:#x}"
            ),
        }
    }
}

impl std::error::Error for SendFailure {}

pub(super) fn custody_is_unknown(error: &io::Error) -> bool {
    error
        .get_ref()
        .and_then(|source| source.downcast_ref::<SendFailure>())
        .is_some_and(|failure| matches!(failure, SendFailure::UnknownCustody(_)))
}

pub(super) fn not_submitted(error: &io::Error) -> bool {
    error
        .get_ref()
        .and_then(|source| source.downcast_ref::<SendFailure>())
        .is_some_and(|failure| matches!(failure, SendFailure::NotSubmitted(_)))
}

pub(super) struct Received {
    pub(super) bytes: Vec<u8>,
    pub(super) audit: AuditToken,
    pub(super) reply: Option<Port>,
    pub(super) right: Option<Port>,
}

#[repr(C, align(8))]
struct ReceiveBuffer {
    bytes: [u8; 256],
    received: bool,
}

impl Drop for ReceiveBuffer {
    fn drop(&mut self) {
        if self.received {
            // Every kernel-delivered OOL mapping belongs to this receiver, even
            // PHYSICAL_COPY (deallocate=0) and VOLATILE (ignored by destroy).
            // Port-array rights and their mapping stay together for destroy.
            let header = unsafe { &*self.bytes.as_ptr().cast::<Header>() };
            let end = (header.size as usize).min(self.bytes.len());
            if header.bits & COMPLEX != 0 && end >= size_of::<Header>() + 4 {
                let count =
                    u32::from_ne_bytes(self.bytes[24..28].try_into().unwrap_or_default()) as usize;
                let mut offset = 28;
                for _ in 0..count.min((end - offset) / size_of::<PortDescriptor>()) {
                    let Some(kind) = self.bytes.get(offset + 11).copied() else {
                        break;
                    };
                    let length = match kind {
                        0 => size_of::<PortDescriptor>(),
                        1..=4 => size_of::<Ool>(),
                        _ => break,
                    };
                    if offset + length > end {
                        break;
                    }
                    if matches!(kind, 1 | 3) {
                        let data =
                            unsafe { &mut *self.bytes.as_mut_ptr().add(offset).cast::<Ool>() };
                        if data.address != 0 && data.size != 0 {
                            unsafe {
                                mach_vm_deallocate(
                                    mach_task_self_,
                                    data.address,
                                    u64::from(data.size),
                                )
                            };
                        }
                        data.address = 0;
                        data.size = 0;
                    } else if kind == 2 {
                        // mach_msg_destroy releases every port and then this
                        // received array; never unmap it before the port walk.
                        self.bytes[offset + 8] = 1;
                    }
                    offset += length;
                }
            }
            unsafe { mach_msg_destroy(self.bytes.as_mut_ptr().cast()) };
        }
    }
}

pub(super) fn receive(port: &Port, max_bytes: usize, timeout: Duration) -> io::Result<Received> {
    let mut raw = ReceiveBuffer {
        bytes: [0; 256],
        received: false,
    };
    let result = unsafe {
        mach_msg(
            raw.bytes.as_mut_ptr().cast(),
            2 | 0x100 | 0x400 | (3 << 24),
            0,
            raw.bytes.len() as u32,
            port.name.get(),
            milliseconds(timeout),
            0,
        )
    };
    finish_receive(&mut raw, result)?;
    decode_received(&mut raw, max_bytes)
}

fn decode_received(raw: &mut ReceiveBuffer, max_bytes: usize) -> io::Result<Received> {
    let message = unsafe { &mut *raw.bytes.as_mut_ptr().cast::<WireMessage>() };
    if message.header.size as usize != size_of::<WireMessage>()
        || message.header.bits & COMPLEX == 0
        || message.header.id != MESSAGE_ID
        || message.header.voucher != 0
        || message.count != 2
        || message.version != 1
        || message.data.kind != 1
        || message.data.size as usize > max_bytes
        || message.right.kind != 0
        || message.right.pad1 != 0
        || message.right.pad2 != 0
        || message.right.name != 0 && message.right.disposition != MOVE_RECEIVE
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid or oversized Mach envelope",
        ));
    }
    let offset = size_of::<WireMessage>();
    let trailer = &raw.bytes[offset..offset + 52];
    let word = |index: usize| {
        u32::from_ne_bytes(
            trailer[index * 4..index * 4 + 4]
                .try_into()
                .unwrap_or_default(),
        )
    };
    if word(0) != 0 || word(1) != 52 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "missing kernel audit trailer",
        ));
    }
    let audit = AuditToken(std::array::from_fn(|index| word(index + 5)));
    let message = unsafe { &mut *raw.bytes.as_mut_ptr().cast::<WireMessage>() };
    let bytes = if message.data.size == 0 {
        Vec::new()
    } else if message.data.address == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing OOL data",
        ));
    } else {
        unsafe {
            std::slice::from_raw_parts(
                message.data.address as *const u8,
                message.data.size as usize,
            )
            .to_vec()
        }
    };
    let reply = if message.header.remote == 0 {
        None
    } else {
        if message.header.bits & 0xff != u32::from(MOVE_SEND_ONCE) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected reply right",
            ));
        }
        let name = message.header.remote;
        message.header.remote = 0;
        Some(Port {
            name: Cell::new(name),
            kind: 2,
        })
    };
    let right = if message.right.name == 0 {
        None
    } else {
        let name = message.right.name;
        message.right.name = 0;
        Some(Port {
            name: Cell::new(name),
            kind: 1,
        })
    };
    Ok(Received {
        bytes,
        audit,
        reply,
        right,
    })
}

fn finish_receive(raw: &mut ReceiveBuffer, result: i32) -> io::Result<()> {
    // BODY_ERROR (with optional resource-shortage flags) still transfers the
    // successful descriptors. Only timeouts/header failures own no body.
    raw.received = result == 0 || (result as u32 & !0x3e00) == 0x1000_400c;
    check(result, "mach_msg receive")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    unsafe extern "C" {
        fn mach_port_type(task: u32, name: u32, kind: *mut u32) -> i32;
        fn mach_port_allocate_name(task: u32, kind: u32, name: u32) -> i32;
        fn mach_port_get_refs(task: u32, name: u32, kind: u32, refs: *mut u32) -> i32;
        fn mach_vm_region(
            task: u32,
            address: *mut u64,
            size: *mut u64,
            flavor: i32,
            info: *mut i32,
            count: *mut u32,
            object: *mut u32,
        ) -> i32;
    }

    fn test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn port_type(name: u32) -> (i32, u32) {
        let mut kind = 0;
        let code = unsafe { mach_port_type(mach_task_self_, name, &mut kind) };
        (code, kind)
    }

    fn mapping_contains(address: u64) -> bool {
        let mut start = address;
        let mut length = 0;
        let mut info = [0; 32];
        let mut count = info.len() as u32;
        let mut object = 0;
        let result = unsafe {
            mach_vm_region(
                mach_task_self_,
                &mut start,
                &mut length,
                9,
                info.as_mut_ptr(),
                &mut count,
                &mut object,
            )
        };
        if object != 0 {
            unsafe { mach_port_deallocate(mach_task_self_, object) };
        }
        assert!(matches!(result, 0 | 1), "VM region query: {result}");
        result == 0 && start <= address && address < start + length
    }

    #[test]
    fn mach_payload_has_kernel_sender_and_bounded_ool_bytes() {
        let _lock = test_lock();
        let receiver = Port::receive().unwrap();
        let sender = receiver.make_send().unwrap();
        let own = AuditToken::current().unwrap();
        assert_eq!(own.pid(), std::process::id());
        assert_eq!(own.uid(), unsafe { libc::geteuid() });
        assert!(own.live_path().is_ok());
        let bytes = vec![b'x'; 600 * 1024];
        send(&sender, None, None, &bytes, Duration::from_secs(1)).unwrap();
        let received = receive(&receiver, bytes.len(), Duration::from_secs(1)).unwrap();
        assert_eq!(received.audit, own);
        assert_eq!(received.bytes, bytes);
        assert!(received.reply.is_none());
        assert!(received.right.is_none());
        let mut changed = own;
        changed.0[7] ^= 1;
        assert!(changed.live_path().is_err());
    }

    #[test]
    fn mach_oversize_ool_is_refused_before_copy_and_next_message_survives() {
        let _lock = test_lock();
        let receiver = Port::receive().unwrap();
        let sender = receiver.make_send().unwrap();
        send(&sender, None, None, &[0; 1025], Duration::from_secs(1)).unwrap();
        assert!(receive(&receiver, 1024, Duration::from_secs(1)).is_err());
        send(&sender, None, None, b"next", Duration::from_secs(1)).unwrap();
        assert_eq!(
            receive(&receiver, 1024, Duration::from_secs(1))
                .unwrap()
                .bytes,
            b"next"
        );
    }

    fn assert_physical_copy_mapping_is_released(kind: u8, oversized: bool) {
        let _lock = test_lock();
        let receiver = Port::receive().unwrap();
        let sender = receiver.make_send().unwrap();
        let payload = vec![0x5a; if oversized { 2048 } else { 512 }];
        let mut message = WireMessage {
            header: Header {
                bits: COMPLEX | u32::from(COPY_SEND),
                size: size_of::<WireMessage>() as u32,
                remote: sender.name.get(),
                id: MESSAGE_ID,
                ..Header::default()
            },
            count: 2,
            data: Ool {
                address: payload.as_ptr() as u64,
                size: payload.len() as u32,
                copy: 0, // MACH_MSG_PHYSICAL_COPY, never sender-owned after receive.
                kind,
                ..Ool::default()
            },
            right: PortDescriptor {
                disposition: MOVE_RECEIVE,
                ..PortDescriptor::default()
            },
            version: 1,
        };
        check(
            unsafe {
                mach_msg(
                    std::ptr::addr_of_mut!(message.header),
                    1 | 0x10,
                    size_of::<WireMessage>() as u32,
                    0,
                    0,
                    1000,
                    0,
                )
            },
            "test physical-copy send",
        )
        .unwrap();
        let mut raw = ReceiveBuffer {
            bytes: [0; 256],
            received: false,
        };
        let result = unsafe {
            mach_msg(
                raw.bytes.as_mut_ptr().cast(),
                2 | 0x100 | (3 << 24),
                0,
                256,
                receiver.name.get(),
                1000,
                0,
            )
        };
        finish_receive(&mut raw, result).unwrap();
        let message = unsafe { &*raw.bytes.as_ptr().cast::<WireMessage>() };
        assert_eq!(message.header.id, MESSAGE_ID);
        assert_eq!(
            message.data.deallocate, 0,
            "fixture must expose the missing ownership bit"
        );
        let address = message.data.address;
        let size = message.data.size;
        assert_eq!(size as usize > 1024, oversized);
        assert!(
            mapping_contains(address),
            "kernel-delivered OOL was not mapped"
        );
        let decoded = decode_received(&mut raw, 1024);
        if kind == 1 && !oversized {
            assert_eq!(decoded.unwrap().bytes, payload);
        } else {
            assert!(decoded.is_err(), "invalid envelope was accepted");
        }
        // Both accepted and oversized envelopes take this exact owner Drop;
        // rejection must not leave a kernel-delivered mapping behind either.
        drop(raw);
        let still_mapped = mapping_contains(address);
        // Red runs also release the fixture's own mapping before asserting.
        if still_mapped {
            check(
                unsafe { mach_vm_deallocate(mach_task_self_, address, u64::from(size)) },
                "test leaked mapping cleanup",
            )
            .unwrap();
        }
        assert!(
            !still_mapped,
            "received physical-copy OOL mapping leaked: kind={kind} oversized={oversized}"
        );
    }

    #[test]
    fn mach_physical_copy_accepted_ool_is_unmapped_by_receiver() {
        assert_physical_copy_mapping_is_released(1, false);
    }

    #[test]
    fn mach_physical_copy_oversized_ool_is_unmapped_by_receiver() {
        assert_physical_copy_mapping_is_released(1, true);
    }

    #[test]
    fn mach_physical_copy_volatile_ool_is_unmapped_by_receiver() {
        assert_physical_copy_mapping_is_released(3, true);
    }

    #[test]
    fn mach_rejected_ool_port_array_releases_mapping_and_rights_once() {
        let _lock = test_lock();
        let receiver = Port::receive().unwrap();
        let sender = receiver.make_send().unwrap();
        let exported = Port::receive().unwrap();
        let borrowed = exported.make_send().unwrap();
        let refs = || {
            let mut count = 0;
            check(
                unsafe { mach_port_get_refs(mach_task_self_, borrowed.name.get(), 0, &mut count) },
                "test send references",
            )
            .unwrap();
            count
        };
        let before = refs();
        let ports = [borrowed.name.get()];
        let mut message = WireMessage {
            header: Header {
                bits: COMPLEX | u32::from(COPY_SEND),
                size: size_of::<WireMessage>() as u32,
                remote: sender.name.get(),
                id: MESSAGE_ID,
                ..Header::default()
            },
            count: 2,
            data: Ool {
                address: ports.as_ptr() as u64,
                size: 1,
                copy: 0,
                pad: COPY_SEND,
                kind: 2,
                ..Ool::default()
            },
            right: PortDescriptor {
                disposition: MOVE_RECEIVE,
                ..PortDescriptor::default()
            },
            version: 1,
        };
        check(
            unsafe {
                mach_msg(
                    std::ptr::addr_of_mut!(message.header),
                    1 | 0x10,
                    size_of::<WireMessage>() as u32,
                    0,
                    0,
                    1000,
                    0,
                )
            },
            "test OOL ports send",
        )
        .unwrap();
        let mut raw = ReceiveBuffer {
            bytes: [0; 256],
            received: false,
        };
        let result = unsafe {
            mach_msg(
                raw.bytes.as_mut_ptr().cast(),
                2 | 0x100 | (3 << 24),
                0,
                256,
                receiver.name.get(),
                1000,
                0,
            )
        };
        finish_receive(&mut raw, result).unwrap();
        let address = unsafe { (*raw.bytes.as_ptr().cast::<WireMessage>()).data.address };
        assert!(mapping_contains(address));
        assert_eq!(refs(), before + 1);
        assert!(decode_received(&mut raw, 1024).is_err());
        drop(raw);
        assert!(
            !mapping_contains(address),
            "received port array mapping leaked"
        );
        assert_eq!(
            refs(),
            before,
            "port-array right was leaked or released twice"
        );
    }

    #[test]
    fn mach_reply_ool_preserves_exactly_eight_mib_and_refuses_one_more_byte() {
        let _lock = test_lock();
        let receiver = Port::receive().unwrap();
        let sender = receiver.make_send().unwrap();
        let limit = crate::api::authority::MAX_REPLY_BYTES;
        let bytes = vec![0x5a; limit];
        send(&sender, None, None, &bytes, Duration::from_secs(1)).unwrap();
        let message = receive(&receiver, limit, Duration::from_secs(1)).unwrap();
        assert_eq!(message.audit, AuditToken::current().unwrap());
        assert_eq!(message.bytes, bytes);
        drop(message);
        send(
            &sender,
            None,
            None,
            &vec![0x5a; limit + 1],
            Duration::from_secs(1),
        )
        .unwrap();
        assert!(receive(&receiver, limit, Duration::from_secs(1)).is_err());
        send(
            &sender,
            None,
            None,
            b"after-oversize",
            Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(
            receive(&receiver, limit, Duration::from_secs(1))
                .unwrap()
                .bytes,
            b"after-oversize"
        );
    }

    #[test]
    fn mach_receive_right_transfer_preserves_cached_senders_and_reply() {
        let _lock = test_lock();
        let service = Port::receive().unwrap();
        let cached_sender = service.make_send().unwrap();
        let offer = Port::receive().unwrap();
        let offer_sender = offer.make_send().unwrap();
        send(
            &offer_sender,
            None,
            Some(service),
            b"transfer",
            Duration::from_secs(1),
        )
        .unwrap();
        let new_receiver = receive(&offer, 1024, Duration::from_secs(1))
            .unwrap()
            .right
            .unwrap();
        let reply = Port::receive().unwrap();
        send(
            &cached_sender,
            Some(&reply),
            None,
            b"request",
            Duration::from_secs(1),
        )
        .unwrap();
        let request = receive(&new_receiver, 1024, Duration::from_secs(1)).unwrap();
        let once = request.reply.unwrap();
        send(&once, None, None, b"reply", Duration::from_secs(1)).unwrap();
        assert_eq!(
            receive(&reply, 1024, Duration::from_secs(1)).unwrap().bytes,
            b"reply"
        );
    }

    #[test]
    fn mach_move_receive_refuses_a_send_wrapper_without_stealing_its_receiver() {
        let _lock = test_lock();
        let receiver = Port::receive().unwrap();
        let wrong_kind = receiver.make_send().unwrap();
        let offer = Port::receive().unwrap();
        let destination = offer.make_send().unwrap();
        let error = send(
            &destination,
            None,
            Some(wrong_kind),
            b"wrong",
            Duration::from_secs(1),
        );
        assert!(
            error.is_err(),
            "send wrapper moved somebody else's receive right"
        );
        assert_eq!(port_type(receiver.name.get()).0, 0);
        assert_ne!(port_type(receiver.name.get()).1 & (1 << 17), 0);
    }

    #[test]
    fn mach_dropping_a_dead_sender_releases_its_dead_name() {
        let _lock = test_lock();
        let receiver = Port::receive().unwrap();
        let sender = receiver.make_send().unwrap();
        let name = sender.name.get();
        drop(receiver);
        assert_ne!(port_type(name).1 & (1 << 20), 0);
        drop(sender);
        assert_eq!(port_type(name).0, 15, "dead-name reference leaked");
    }

    #[test]
    fn mach_timeout_does_not_destroy_a_reused_original_receive_name() {
        // This deliberately reuses a numeric name in the task-wide Mach port
        // table. Isolate it from libdispatch/posix_spawn in sibling tests.
        if std::env::var_os("ZYNK_TEST_MACH_REUSE_INNER").is_none() {
            use std::os::unix::process::CommandExt as _;
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "platform::macos::mach::tests::mach_timeout_does_not_destroy_a_reused_original_receive_name", "--nocapture", "--test-threads=1"])
                .env("ZYNK_TEST_MACH_REUSE_INNER", "1")
                .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped())
                .process_group(0).spawn().unwrap();
            let result = crate::platform::wait_for_plugin_startup(
                &mut child,
                Duration::from_secs(10),
                64 * 1024,
            );
            assert!(
                result.status.is_ok_and(|status| status.success()),
                "stdout={} stderr={}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            return;
        }
        let _lock = test_lock();
        let queue = Port::receive().unwrap();
        let destination = queue.make_send().unwrap();
        for _ in 0..5 {
            send(&destination, None, None, b"", Duration::from_secs(1)).unwrap();
        }
        let moved = Port::receive().unwrap();
        let old_name = moved.name.get();
        let worker = std::thread::spawn(move || {
            send(&destination, None, Some(moved), b"", Duration::from_secs(3)).unwrap_err()
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while port_type(old_name).0 == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "receive right never entered the blocked send"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        check(
            unsafe { mach_port_allocate_name(mach_task_self_, 1, old_name) },
            "test replacement receive name",
        )
        .unwrap();
        let replacement = Port {
            name: Cell::new(old_name),
            kind: 1,
        };
        assert_eq!(worker.join().unwrap().kind(), io::ErrorKind::TimedOut);
        assert_ne!(
            port_type(replacement.name.get()).1 & (1 << 17),
            0,
            "failed send destroyed the unrelated replacement"
        );
    }

    #[test]
    fn mach_partial_body_error_destroys_resources_already_delivered_by_kernel() {
        let _lock = test_lock();
        let mailbox = Port::receive().unwrap();
        let destination = mailbox.make_send().unwrap();
        let moved = Port::receive().unwrap();
        let cached_sender = moved.make_send().unwrap();
        send(
            &destination,
            None,
            Some(moved),
            b"mapped OOL",
            Duration::from_secs(1),
        )
        .unwrap();
        let mut raw = ReceiveBuffer {
            bytes: [0; 256],
            received: false,
        };
        check(
            unsafe {
                mach_msg(
                    raw.bytes.as_mut_ptr().cast(),
                    2 | 0x100 | (3 << 24),
                    0,
                    256,
                    mailbox.name.get(),
                    1000,
                    0,
                )
            },
            "test native receive",
        )
        .unwrap();
        // Inject only the result classification over a real resource-bearing
        // receive, without inducing system-wide Mach/VM resource exhaustion.
        assert!(finish_receive(&mut raw, 0x1000_400c | 0x2000).is_err());
        drop(raw);
        assert_ne!(
            port_type(cached_sender.name.get()).1 & (1 << 20),
            0,
            "partial receive retained its receive right"
        );
    }
}
