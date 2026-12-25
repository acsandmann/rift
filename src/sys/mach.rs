// this is a mess and needs a heavy cleanup

#![allow(non_camel_case_types)]
#![allow(dead_code)]
#![allow(improper_ctypes)]
#![allow(unsafe_op_in_unsafe_fn)]
#![allow(non_snake_case)]
#![allow(clippy::missing_safety_doc)]

use core::mem::{MaybeUninit, size_of, zeroed};
use core::ptr::{addr_of_mut, copy_nonoverlapping, null, null_mut};
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicU32, Ordering};
use std::vec::Vec;

use tracing::{debug, error, info};

const MAX_MESSAGE_SIZE: u32 = 262_144;
const MACH_BS_NAME_FMT_PREFIX: &str = "git.";
static G_NAME: &str = "acsandmann.rift";

fn bs_name() -> CString {
    if let Ok(name) = std::env::var("RIFT_BS_NAME") {
        return CString::new(name).unwrap();
    }
    CString::new(format!("{}{}", MACH_BS_NAME_FMT_PREFIX, G_NAME)).unwrap()
}

pub fn is_mach_server_registered() -> bool {
    let bs_name = bs_name();
    unsafe {
        let service_port = mach_get_bs_port(&bs_name);
        if service_port == 0 {
            return false;
        }
        // bootstrap_look_up gives this task a send-right reference.
        let _ = mach_port_deallocate(mach_task_self(), service_port);
        true
    }
}

type kern_return_t = c_int;
type mach_port_t = u32;
type mach_port_name_t = u32;
type mach_msg_bits_t = u32;
type mach_msg_size_t = u32;
type mach_msg_option_t = u32;
type mach_msg_id_t = i32;

const KERN_SUCCESS: kern_return_t = 0;
const MACH_MSG_SUCCESS: kern_return_t = 0;

pub const MACH_SEND_MSG: u32 = 0x0000_0001;
const MACH_SEND_TIMEOUT: mach_msg_option_t = 0x0000_0010;
const MACH_SEND_TIMED_OUT: kern_return_t = 0x1000_0004;
pub const MACH_RCV_MSG: u32 = 0x0000_0002;
const MACH_RCV_TIMEOUT: mach_msg_option_t = 0x0000_0100;

pub const MACH_MSG_TIMEOUT_NONE: u32 = 0;
pub const MACH_PORT_NULL: u32 = 0;
const MACH_SEND_SYNC_OVERRIDE: u32 = 0x0010_0000;
const MACH_SEND_PROPAGATE_QOS: u32 = 0x0020_0000;
const MACH_RCV_SYNC_WAIT: u32 = 0x0000_4000;
const MACH_MSGH_BITS_REMOTE_MASK: u32 = 0x0000_001f;
const CONNECTION_SERVER_PORT_MSG_ID: i32 = 0x7468;
const CONNECTION_SERVER_PORT_RECV_SIZE: u32 = 0x48;

const MACH_MSG_TYPE_COPY_SEND: u32 = 19;
const MACH_MSG_TYPE_MOVE_SEND_ONCE: u32 = 18;
const MACH_MSG_TYPE_PORT_SEND_ONCE: u32 = MACH_MSG_TYPE_MOVE_SEND_ONCE;
const MACH_MSG_TYPE_MAKE_SEND_ONCE: u32 = 21;
const MACH_MSGH_BITS_COMPLEX: u32 = 0x8000_0000;
const MACH_MSG_TYPE_MAKE_SEND: u32 = 20;
const MACH_NOTIFY_DEAD_NAME: mach_msg_id_t = 72;

const MACH_PORT_RIGHT_RECEIVE: c_int = 1;
const MACH_PORT_RIGHT_SEND: c_int = 0;
const MACH_PORT_LIMITS_INFO: c_int = 1;
const MACH_PORT_LIMITS_INFO_COUNT: u32 = 1;
const MACH_PORT_QLIMIT_LARGE: u32 = 1024;

const TASK_BOOTSTRAP_PORT: c_int = 4;

const BOOTSTRAP_NOT_PRIVILEGED: kern_return_t = 1100;
const BOOTSTRAP_NAME_IN_USE: kern_return_t = 1101;
const BOOTSTRAP_UNKNOWN_SERVICE: kern_return_t = 1102;

#[inline]
const fn MACH_MSGH_BITS(remote: u32, local: u32) -> u32 { remote | (local << 8) }

#[inline]
const fn MACH_MSGH_BITS_SET(remote: u32, local: u32, voucher: u32, other: u32) -> u32 {
    ((remote & MACH_MSGH_BITS_REMOTE_MASK) | (local << 8) | (voucher << 16)) | other
}

#[inline]
const fn MACH_MSGH_BITS_REMOTE(bits: u32) -> u32 { bits & 0xff }

#[inline]
const fn MACH_MSGH_BITS_LOCAL(bits: u32) -> u32 { (bits >> 8) & 0xff }

type CFIndex = isize;
type CFAllocatorRef = *const c_void;
type CFStringRef = *const c_void;
type CFMachPortRef = *const c_void;
type CFRunLoopSourceRef = *const c_void;
type CFRunLoopRef = *const c_void;

#[repr(C)]
struct CFMachPortContext {
    version: CFIndex,
    info: *mut c_void,
    retain: Option<extern "C" fn(*const c_void) -> *const c_void>,
    release: Option<extern "C" fn(*const c_void)>,
    #[allow(non_snake_case)]
    copyDescription: Option<extern "C" fn(*const c_void) -> CFStringRef>,
}

type CFMachPortCallBack =
    Option<extern "C" fn(port: CFMachPortRef, msg: *mut c_void, size: CFIndex, info: *mut c_void)>;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFMachPortCreateWithPort(
        allocator: CFAllocatorRef,
        portNum: mach_port_t,
        callout: CFMachPortCallBack,
        context: *const CFMachPortContext,
        shouldFreeInfo: u8,
    ) -> CFMachPortRef;

    fn CFMachPortCreateRunLoopSource(
        allocator: CFAllocatorRef,
        port: CFMachPortRef,
        order: c_int,
    ) -> CFRunLoopSourceRef;

    fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    fn CFRunLoopRun();

    fn CFRelease(obj: *const c_void);

    static kCFRunLoopCommonModes: CFStringRef;
    static kCFRunLoopDefaultMode: CFStringRef;
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct mach_msg_header_t {
    pub msgh_bits: mach_msg_bits_t,
    pub msgh_size: mach_msg_size_t,
    pub msgh_remote_port: mach_port_t,
    pub msgh_local_port: mach_port_t,
    pub msgh_voucher_port: mach_port_name_t,
    pub msgh_id: mach_msg_id_t,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct ndr_record_t {
    pub mig_vers: u8,
    pub if_vers: u8,
    pub reserved1: u8,
    pub mig_encoding: u8,
    pub int_rep: u8,
    pub char_rep: u8,
    pub float_rep: u8,
    pub reserved2: u8,
}

#[repr(C, packed(2))]
struct window_sub_level_info_t {
    pub header: mach_msg_header_t,
    pub NDR_record: ndr_record_t,
}

#[repr(C, packed(2))]
struct window_sub_level_payload_t {
    pub wid: i32,
}

#[repr(C, packed(2))]
struct window_sub_level_response_t {
    pub sub_level: i32,
    pub padding: i64,
}

#[repr(C, packed(2))]
struct get_window_sub_level_message_t {
    pub info: window_sub_level_info_t,
    pub payload: window_sub_level_payload_t,
    pub response: window_sub_level_response_t,
}

const _: [(); 32] = [(); size_of::<window_sub_level_info_t>()];
const _: [(); 4] = [(); size_of::<window_sub_level_payload_t>()];
const _: [(); 12] = [(); size_of::<window_sub_level_response_t>()];
const _: [(); 48] = [(); size_of::<get_window_sub_level_message_t>()];

#[repr(C, packed(2))]
struct create_connection_server_port_message_t {
    header: mach_msg_header_t,
    magic1: i32,
    server_port: mach_port_t,
    padding1: i32,
    magic2: i32,
    padding2: i64,
    magic3: i64,
    padding3: i64,
    bundle_size: i32,
    bundle_name: [u8; 0x8],
    connection_count: i32,
    launched_before_login: i32,
    is_ui_process: i32,
    context_id: i32,
}
const _: [(); 92] = [(); size_of::<create_connection_server_port_message_t>()];

#[repr(C, align(8))]
struct aligned_message_t<T>(T);

#[repr(C)]
struct mach_port_limits {
    mpl_qlimit: u32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct mach_msg_body_t {
    msgh_descriptor_count: u32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct mach_msg_ool_descriptor_t {
    address: *mut c_void,
    size: u32,
    deallocate: u8, // boolean_t
    copy: u8,       // mach_msg_copy_options_t
    pad1: u32,
    type_: u32, // MACH_MSG_OOL_DESCRIPTOR = 1
}

const MACH_MSG_OOL_DESCRIPTOR: u32 = 1;
const MACH_MSG_VIRTUAL_COPY: u8 = 1;

#[repr(C)]
struct mach_inline_message_t<const N: usize> {
    header: mach_msg_header_t,
    data: [u8; N],
}

#[repr(C)]
struct mach_receive_buffer_t<const N: usize> {
    message: mach_inline_message_t<N>,
    trailer: [u8; 512],
}

#[link(name = "System", kind = "framework")]
unsafe extern "C" {
    fn mach_task_self() -> mach_port_name_t;

    fn task_get_special_port(
        task: mach_port_name_t,
        which: c_int,
        special_port: *mut mach_port_t,
    ) -> kern_return_t;

    fn mach_port_allocate(
        task: mach_port_name_t,
        right: c_int,
        name: *mut mach_port_name_t,
    ) -> kern_return_t;

    fn mach_port_insert_right(
        task: mach_port_name_t,
        name: mach_port_name_t,
        poly: mach_port_t,
        polyPoly: c_int,
    ) -> kern_return_t;

    fn mach_port_mod_refs(
        task: mach_port_name_t,
        name: mach_port_name_t,
        right: c_int,
        delta: c_int,
    ) -> kern_return_t;

    fn mach_port_deallocate(task: mach_port_name_t, name: mach_port_name_t) -> kern_return_t;

    fn mach_port_request_notification(
        task: mach_port_name_t,
        name: mach_port_name_t,
        id: mach_msg_id_t,
        sync: u32,
        notify: mach_port_t,
        notify_type: c_int,
        previous: *mut mach_port_t,
    ) -> kern_return_t;

    fn mach_port_set_attributes(
        task: mach_port_name_t,
        name: mach_port_name_t,
        flavor: c_int,
        info: *const c_void,
        count: u32,
    ) -> kern_return_t;

    fn mach_port_type(
        task: mach_port_name_t,
        name: mach_port_name_t,
        ptype: *mut u32,
    ) -> kern_return_t;

    pub fn mach_msg(
        msg: *mut mach_msg_header_t,
        option: mach_msg_option_t,
        send_size: mach_msg_size_t,
        rcv_size: mach_msg_size_t,
        rcv_name: mach_port_name_t,
        timeout: u32,
        notify: mach_port_name_t,
    ) -> kern_return_t;

    fn mach_msg_destroy(msg: *mut mach_msg_header_t) -> kern_return_t;

    pub fn mig_get_special_reply_port() -> mach_port_name_t;
    fn mig_dealloc_special_reply_port(reply_port: mach_port_name_t);
    pub static NDR_record: ndr_record_t;

    fn bootstrap_look_up(
        bp: mach_port_t,
        service_name: *const c_char,
        sp: *mut mach_port_t,
    ) -> kern_return_t;

    fn bootstrap_check_in(
        bp: mach_port_t,
        service_name: *const c_char,
        sp: *mut mach_port_t,
    ) -> kern_return_t;

    fn bootstrap_register(
        bp: mach_port_t,
        service_name: *const c_char,
        sp: mach_port_t,
    ) -> kern_return_t;

    fn bootstrap_register2(
        bp: mach_port_t,
        service_name: *const c_char,
        sp: mach_port_t,
        flags: u64,
    ) -> kern_return_t;
}

const MAX_MESSAGE_SIZE_USIZE: usize = MAX_MESSAGE_SIZE as usize;
type mach_message_t = mach_inline_message_t<MAX_MESSAGE_SIZE_USIZE>;
type mach_buffer_t = mach_receive_buffer_t<MAX_MESSAGE_SIZE_USIZE>;

/// Initializes only the bytes that `mach_msg` will read for an inline send.
///
/// The old send paths zeroed the entire 256 KiB maximum-sized payload buffer
/// for every message, even though most IPC payloads are only a few hundred
/// bytes. Keeping the fixed-size storage avoids a heap allocation while
/// `MaybeUninit` avoids touching bytes outside the declared Mach message.
unsafe fn prepare_inline_send(
    storage: &mut MaybeUninit<mach_message_t>,
    mut header: mach_msg_header_t,
    payload: *const u8,
    payload_len: u32,
) -> *mut mach_msg_header_t {
    debug_assert!(!payload.is_null());
    debug_assert!(payload_len <= MAX_MESSAGE_SIZE);

    let aligned_len = (payload_len + 3) & !3;
    header.msgh_size = size_of::<mach_msg_header_t>() as u32 + aligned_len;

    let message = storage.as_mut_ptr();
    let header_ptr = addr_of_mut!((*message).header);
    header_ptr.write(header);

    let data = addr_of_mut!((*message).data).cast::<u8>();
    copy_nonoverlapping(payload, data, payload_len as usize);
    if aligned_len > payload_len {
        core::ptr::write_bytes(
            data.add(payload_len as usize),
            0,
            (aligned_len - payload_len) as usize,
        );
    }

    header_ptr
}

static mut g_server_port: mach_port_t = MACH_PORT_NULL;
static mut window_sub_level_error_logged: bool = false;
static mut window_sub_level_invalid_msg_logged: bool = false;

pub fn init_window_sub_level_server_port() {
    unsafe {
        g_server_port = create_connection_server_port();
    }
}

const LC_SEGMENT_64: u32 = 0x19;
const LC_SYMTAB: u32 = 0x2;

#[repr(C)]
struct mach_header_64 {
    magic: u32,
    cputype: i32,
    cpusubtype: i32,
    filetype: u32,
    ncmds: u32,
    sizeofcmds: u32,
    flags: u32,
    reserved: u32,
}

#[repr(C)]
struct load_command {
    cmd: u32,
    cmdsize: u32,
}

#[repr(C)]
struct segment_command_64 {
    cmd: u32,
    cmdsize: u32,
    segname: [c_char; 16],
    vmaddr: u64,
    vmsize: u64,
    fileoff: u64,
    filesize: u64,
    maxprot: i32,
    initprot: i32,
    nsects: u32,
    flags: u32,
}

#[repr(C)]
struct symtab_command {
    cmd: u32,
    cmdsize: u32,
    symoff: u32,
    nsyms: u32,
    stroff: u32,
    strsize: u32,
}

#[repr(C)]
struct nlist_64 {
    n_strx: u32,
    n_type: u8,
    n_sect: u8,
    n_desc: u16,
    n_value: u64,
}

unsafe extern "C" {
    fn _dyld_image_count() -> u32;
    fn _dyld_get_image_name(image_index: u32) -> *const c_char;
    fn _dyld_get_image_header(image_index: u32) -> *const mach_header_64;
    fn _dyld_get_image_vmaddr_slide(image_index: u32) -> isize;
}

fn cstr_bytes_eq(left: *const c_char, right_with_nul: &[u8]) -> bool {
    if left.is_null() || right_with_nul.is_empty() || *right_with_nul.last().unwrap() != 0 {
        return false;
    }

    let right = &right_with_nul[..right_with_nul.len() - 1];
    unsafe { CStr::from_ptr(left).to_bytes() == right }
}

fn segname_eq(segname: &[c_char; 16], rhs: &[u8]) -> bool {
    let end = segname.iter().position(|&c| c == 0).unwrap_or(segname.len());
    if end != rhs.len() {
        return false;
    }

    segname.iter().take(end).map(|&c| c as u8).eq(rhs.iter().copied())
}

unsafe fn macho_find_image_header(
    target_name: &[u8],
    slide: &mut isize,
) -> Option<*const mach_header_64> {
    let image_count = _dyld_image_count();
    for index in 0..image_count {
        let image_name = _dyld_get_image_name(index);
        if cstr_bytes_eq(image_name, target_name) {
            *slide = _dyld_get_image_vmaddr_slide(index);
            return Some(_dyld_get_image_header(index));
        }
    }

    None
}

unsafe fn macho_find_linkedit_segment(
    header: *const mach_header_64,
) -> Option<*const segment_command_64> {
    if header.is_null() {
        return None;
    }

    let header_ref = &*header;
    let mut offset = size_of::<mach_header_64>();
    for _ in 0..header_ref.ncmds {
        let cmd = (header as *const u8).add(offset) as *const load_command;
        if (*cmd).cmd == LC_SEGMENT_64 {
            let segment = cmd as *const segment_command_64;
            if segname_eq(&(*segment).segname, b"__LINKEDIT") {
                return Some(segment);
            }
        }
        offset += (*cmd).cmdsize as usize;
    }

    None
}

unsafe fn macho_find_symtab_command(
    header: *const mach_header_64,
) -> Option<*const symtab_command> {
    if header.is_null() {
        return None;
    }

    let header_ref = &*header;
    let mut offset = size_of::<mach_header_64>();
    for _ in 0..header_ref.ncmds {
        let cmd = (header as *const u8).add(offset) as *const load_command;
        if (*cmd).cmd == LC_SYMTAB {
            return Some(cmd as *const symtab_command);
        }
        offset += (*cmd).cmdsize as usize;
    }

    None
}

pub unsafe fn macho_find_symbol(
    target_image: &[u8],
    target_symbol: &[u8],
) -> Option<*const c_void> {
    if target_symbol.is_empty() || *target_symbol.last().unwrap() != 0 {
        return None;
    }

    let mut slide = 0isize;
    let header = macho_find_image_header(target_image, &mut slide)?;
    let linkedit_segment = macho_find_linkedit_segment(header)?;
    let symtab_command = macho_find_symtab_command(header)?;
    let symbol_count = (*symtab_command).nsyms as usize;
    let linkedit_base = ((*linkedit_segment).vmaddr as isize - (*linkedit_segment).fileoff as isize
        + slide) as usize;
    let symbol_str = (linkedit_base + (*symtab_command).stroff as usize) as *const c_char;
    let symbol_sym = (linkedit_base + (*symtab_command).symoff as usize) as *const nlist_64;
    let target = &target_symbol[..target_symbol.len() - 1];

    for i in 0..symbol_count {
        let list = symbol_sym.add(i);
        let symbol_name = symbol_str.add((*list).n_strx as usize);
        if CStr::from_ptr(symbol_name).to_bytes() == target {
            let sym_addr = ((*list).n_value as isize + slide) as usize;
            return Some(sym_addr as *const c_void);
        }
    }

    None
}

unsafe fn create_connection_server_port() -> mach_port_t {
    let mut msg = aligned_message_t(zeroed::<create_connection_server_port_message_t>());
    msg.0.header.msgh_bits = MACH_MSGH_BITS_SET(
        MACH_MSG_TYPE_COPY_SEND,
        MACH_MSG_TYPE_MAKE_SEND_ONCE,
        0,
        MACH_MSGH_BITS_REMOTE_MASK | MACH_MSGH_BITS_COMPLEX,
    );
    msg.0.header.msgh_local_port = mig_get_special_reply_port();
    msg.0.header.msgh_remote_port = crate::sys::skylight::SLSServerPort(core::ptr::null_mut());
    msg.0.header.msgh_size = size_of::<create_connection_server_port_message_t>() as u32;
    msg.0.header.msgh_id = CONNECTION_SERVER_PORT_MSG_ID;

    msg.0.magic1 = 2;
    msg.0.magic2 = 0x110000;
    msg.0.magic3 = 0x110000;

    let bundle = b"com.acsandmann.rift";
    let copy_len = bundle.len().min(msg.0.bundle_name.len());
    msg.0.bundle_name[..copy_len].copy_from_slice(&bundle[..copy_len]);
    msg.0.bundle_size = copy_len as i32;

    let header_ptr = core::ptr::addr_of_mut!(msg.0.header);
    let local_port = core::ptr::read_unaligned(core::ptr::addr_of!(msg.0.header.msgh_local_port));
    let _ = mach_msg(
        header_ptr,
        MACH_SEND_MSG
            | MACH_SEND_SYNC_OVERRIDE
            | MACH_SEND_PROPAGATE_QOS
            | MACH_RCV_MSG
            | MACH_RCV_SYNC_WAIT,
        size_of::<create_connection_server_port_message_t>() as u32,
        CONNECTION_SERVER_PORT_RECV_SIZE,
        local_port,
        0,
        0,
    );

    core::ptr::read_unaligned(core::ptr::addr_of!(msg.0.server_port))
}

const WINDOW_SUB_LEVEL_REQUEST_PRE_TAHOE: i32 = 0x73C3;
const WINDOW_SUB_LEVEL_REQUEST_POST_TAHOE: i32 = 0x76E3;
const WINDOW_SUB_LEVEL_RESPONSE_PRE_TAHOE: i32 = 0x7427;
const WINDOW_SUB_LEVEL_RESPONSE_POST_TAHOE: i32 = 0x7747;
pub unsafe fn mach_get_window_sub_level(wid: u32) -> c_int {
    if g_server_port == MACH_PORT_NULL {
        g_server_port = create_connection_server_port();
        if g_server_port == MACH_PORT_NULL {
            return 0;
        }
    }

    let mut request = WINDOW_SUB_LEVEL_REQUEST_PRE_TAHOE;
    let mut response = WINDOW_SUB_LEVEL_RESPONSE_PRE_TAHOE;
    if objc2::available!(macos = 26.0) {
        request = WINDOW_SUB_LEVEL_REQUEST_POST_TAHOE;
        response = WINDOW_SUB_LEVEL_RESPONSE_POST_TAHOE;
    }

    let mut msg = aligned_message_t(zeroed::<get_window_sub_level_message_t>());
    msg.0.info.NDR_record = NDR_record;
    msg.0.info.header.msgh_remote_port = g_server_port;
    msg.0.info.header.msgh_local_port = mig_get_special_reply_port();
    msg.0.info.header.msgh_bits = MACH_MSGH_BITS_SET(
        MACH_MSG_TYPE_COPY_SEND,
        MACH_MSG_TYPE_MAKE_SEND_ONCE,
        0,
        MACH_MSGH_BITS_REMOTE_MASK,
    );
    msg.0.info.header.msgh_id = request;
    msg.0.payload.wid = wid as i32;

    let send_size =
        (size_of::<window_sub_level_info_t>() + size_of::<window_sub_level_payload_t>()) as u32;
    let recv_size = size_of::<get_window_sub_level_message_t>() as u32;

    let header_ptr = core::ptr::addr_of_mut!(msg.0.info.header);
    let local_port =
        core::ptr::read_unaligned(core::ptr::addr_of!(msg.0.info.header.msgh_local_port));
    let error = mach_msg(
        header_ptr,
        MACH_SEND_MSG
            | MACH_SEND_SYNC_OVERRIDE
            | MACH_SEND_PROPAGATE_QOS
            | MACH_RCV_MSG
            | MACH_RCV_SYNC_WAIT,
        send_size,
        recv_size,
        local_port,
        MACH_MSG_TIMEOUT_NONE,
        MACH_PORT_NULL,
    );

    if error != KERN_SUCCESS {
        if !window_sub_level_error_logged {
            let server_port = g_server_port;
            eprintln!(
                "SubLevel: Error receiving message (kr={}, server_port={}).",
                error, server_port
            );
            window_sub_level_error_logged = true;
        }
        mig_dealloc_special_reply_port(local_port);
        return 0;
    }

    if msg.0.info.header.msgh_id != response {
        if !window_sub_level_invalid_msg_logged {
            let received_id =
                core::ptr::read_unaligned(core::ptr::addr_of!(msg.0.info.header.msgh_id));
            eprintln!(
                "SubLevel: Invalid message received (id=0x{:x}, expected=0x{:x}).",
                received_id, response
            );
            window_sub_level_invalid_msg_logged = true;
        }
        mach_msg_destroy(header_ptr);
        return 0;
    }

    msg.0.response.sub_level
}

unsafe fn mach_get_bs_port(bs_name: &CStr) -> mach_port_t {
    let mut bs_port: mach_port_t = 0;
    if task_get_special_port(mach_task_self(), TASK_BOOTSTRAP_PORT, &mut bs_port) != KERN_SUCCESS {
        error!("mach_get_bs_port: task_get_special_port failed");
        return 0;
    }

    let mut service_port: mach_port_t = 0;
    let result = bootstrap_look_up(bs_port, bs_name.as_ptr(), &mut service_port);
    if result != KERN_SUCCESS {
        if result != BOOTSTRAP_UNKNOWN_SERVICE {
            error!(
                "mach_get_bs_port: bootstrap_look_up failed for {} (kr={})",
                bs_name.to_string_lossy(),
                result
            );
        } else {
            debug!(
                "mach_get_bs_port: {} is not registered yet (kr={})",
                bs_name.to_string_lossy(),
                result
            );
        }
        return 0;
    }
    service_port
}

pub unsafe fn mach_allocate_reply_port() -> Option<mach_port_t> {
    let task = mach_task_self();
    let mut reply_port: mach_port_t = 0;
    if mach_port_allocate(task, MACH_PORT_RIGHT_RECEIVE, &mut reply_port) != KERN_SUCCESS {
        error!("mach_allocate_reply_port: mach_port_allocate failed");
        return None;
    }

    let limits = mach_port_limits {
        mpl_qlimit: MACH_PORT_QLIMIT_LARGE,
    };
    let _ = mach_port_set_attributes(
        task,
        reply_port,
        MACH_PORT_LIMITS_INFO,
        &limits as *const _ as *const c_void,
        MACH_PORT_LIMITS_INFO_COUNT,
    );

    let ir = mach_port_insert_right(task, reply_port, reply_port, MACH_MSG_TYPE_MAKE_SEND as c_int);
    if ir != KERN_SUCCESS {
        error!(
            "mach_allocate_reply_port: mach_port_insert_right failed for reply port (kr={})",
            ir
        );
        let _ = mach_port_mod_refs(task, reply_port, MACH_PORT_RIGHT_RECEIVE, -1);
        let _ = mach_port_deallocate(task, reply_port);
        return None;
    }

    Some(reply_port)
}

pub unsafe fn mach_deallocate_reply_port(reply_port: mach_port_t) {
    if reply_port == 0 {
        return;
    }
    let task = mach_task_self();
    let _ = mach_port_mod_refs(task, reply_port, MACH_PORT_RIGHT_RECEIVE, -1);
    let _ = mach_port_deallocate(task, reply_port);
}

pub unsafe fn mach_retain_send_right(port: mach_port_t) -> bool {
    if port == 0 {
        return false;
    }
    mach_port_mod_refs(mach_task_self(), port, MACH_PORT_RIGHT_SEND, 1) == KERN_SUCCESS
}

pub unsafe fn mach_release_send_right(port: mach_port_t) -> bool {
    if port == 0 {
        return false;
    }
    // Unlike `mach_port_mod_refs(..., MACH_PORT_RIGHT_SEND, -1)`, deallocate
    // also releases the reference after a dead-name notification has changed
    // the send right into a dead-name right.
    mach_port_deallocate(mach_task_self(), port) == KERN_SUCCESS
}

/// Requests a single dead-name notification for a send right owned by this task.
pub unsafe fn mach_watch_send_right(port: mach_port_t) -> bool {
    let notify_port = IPC_SERVER_PORT.load(Ordering::Acquire);
    if port == MACH_PORT_NULL || notify_port == MACH_PORT_NULL {
        return false;
    }

    let mut previous = MACH_PORT_NULL;
    let result = mach_port_request_notification(
        mach_task_self(),
        port,
        MACH_NOTIFY_DEAD_NAME,
        1,
        notify_port,
        MACH_MSG_TYPE_MAKE_SEND_ONCE as c_int,
        &mut previous,
    );
    if previous != MACH_PORT_NULL {
        let _ = mach_port_deallocate(mach_task_self(), previous);
    }
    result == KERN_SUCCESS
}

/// Cancels a pending dead-name notification, releasing its returned send-once right.
pub unsafe fn mach_unwatch_send_right(port: mach_port_t) {
    if port == MACH_PORT_NULL {
        return;
    }

    let mut previous = MACH_PORT_NULL;
    // MIG rejects a null disposition; a null port with MOVE_SEND_ONCE cancels.
    let _ = mach_port_request_notification(
        mach_task_self(),
        port,
        MACH_NOTIFY_DEAD_NAME,
        0,
        MACH_PORT_NULL,
        MACH_MSG_TYPE_MOVE_SEND_ONCE as c_int,
        &mut previous,
    );
    if previous != MACH_PORT_NULL {
        let _ = mach_port_deallocate(mach_task_self(), previous);
    }
}

/// A reply destination whose send right remains valid after a received Mach
/// message is destroyed.
///
/// CFMachPort owns the received message and destroys it as soon as its callback
/// returns. Retaining the send right lets a different thread reply later without
/// keeping a pointer into that callback's stack or relying on the received
/// message's lifetime.
pub struct OwnedMachReply {
    header: mach_msg_header_t,
}

impl OwnedMachReply {
    /// Copies the received header and retains its remote send right.
    ///
    /// # Safety
    ///
    /// `original_msg` must point to a valid received Mach message header for
    /// the duration of this call.
    pub unsafe fn retain(original_msg: *const mach_msg_header_t) -> Option<Self> {
        if original_msg.is_null() {
            return None;
        }

        let header = core::ptr::read_unaligned(original_msg);
        if !mach_retain_send_right(header.msgh_remote_port) {
            error!(
                "OwnedMachReply: failed to retain reply send right for port {}",
                header.msgh_remote_port
            );
            return None;
        }

        Some(Self { header })
    }

    pub fn header_mut(&mut self) -> &mut mach_msg_header_t { &mut self.header }
}

impl Drop for OwnedMachReply {
    fn drop(&mut self) {
        if !unsafe { mach_release_send_right(self.header.msgh_remote_port) } {
            error!(
                "OwnedMachReply: failed to release reply send right for port {}",
                self.header.msgh_remote_port
            );
        }
    }
}

unsafe fn receive_message_on_port(
    reply_port: mach_port_t,
    response_buf: &mut Vec<u8>,
    log_ctx: &str,
) -> bool {
    // `mach_msg` initializes the received header, payload, and trailer. Avoid
    // clearing the full maximum-sized receive buffer before handing it over.
    let mut buffer = MaybeUninit::<mach_buffer_t>::uninit();
    let buffer_ptr = buffer.as_mut_ptr();
    let header_ptr = addr_of_mut!((*buffer_ptr).message.header);
    let recv_result = mach_msg(
        header_ptr,
        MACH_RCV_MSG,
        0,
        size_of::<mach_buffer_t>() as u32,
        reply_port,
        MACH_MSG_TIMEOUT_NONE,
        0,
    );

    if recv_result != MACH_MSG_SUCCESS {
        error!(
            "{}: failed to receive response (recv_result={} reply_port={})",
            log_ctx, recv_result, reply_port
        );
        return false;
    }

    let inline_len =
        (*header_ptr).msgh_size.saturating_sub(size_of::<mach_msg_header_t>() as u32) as usize;

    response_buf.clear();
    if inline_len > 0 {
        let rsp_ptr = addr_of_mut!((*buffer_ptr).message.data).cast::<u8>();
        let slice = core::slice::from_raw_parts(rsp_ptr, inline_len);
        response_buf.extend_from_slice(slice);
    }

    mach_msg_destroy(header_ptr);
    true
}

pub unsafe fn mach_send_message(
    port: mach_port_t,
    message: *const c_char,
    len: u32,
    await_response: bool,
    response_buf: Option<&mut Vec<u8>>,
) -> bool {
    if message.is_null()
        || port == 0
        || len > MAX_MESSAGE_SIZE
        || (await_response && response_buf.is_none())
    {
        error!(
            "mach_send_message: invalid input args message={:?} port={} len={} await_response={}",
            message, port, len, await_response
        );
        return false;
    }

    let mut reply_port: mach_port_t = 0;
    let task = mach_task_self();

    if await_response {
        if mach_port_allocate(task, MACH_PORT_RIGHT_RECEIVE, &mut reply_port) != KERN_SUCCESS {
            error!("mach_send_message: mach_port_allocate failed for reply port");
            return false;
        }
        let limits = mach_port_limits { mpl_qlimit: 1 };
        let _ = mach_port_set_attributes(
            task,
            reply_port,
            MACH_PORT_LIMITS_INFO,
            &limits as *const _ as *const c_void,
            MACH_PORT_LIMITS_INFO_COUNT,
        );

        let ir =
            mach_port_insert_right(task, reply_port, reply_port, MACH_MSG_TYPE_MAKE_SEND as c_int);
        if ir != KERN_SUCCESS {
            error!(
                "mach_send_message: mach_port_insert_right failed for reply port (kr={})",
                ir
            );
            let _ = mach_port_mod_refs(task, reply_port, MACH_PORT_RIGHT_RECEIVE, -1);
            let _ = mach_port_deallocate(task, reply_port);
            return false;
        }
    }

    let header = mach_msg_header_t {
        msgh_bits: MACH_MSGH_BITS(
            MACH_MSG_TYPE_COPY_SEND,
            if await_response {
                MACH_MSG_TYPE_MAKE_SEND
            } else {
                0
            },
        ),
        msgh_size: 0,
        msgh_remote_port: port,
        msgh_local_port: if await_response { reply_port } else { 0 },
        msgh_voucher_port: 0,
        msgh_id: if await_response { reply_port as i32 } else { 0 },
    };
    let mut storage = MaybeUninit::<mach_message_t>::uninit();
    let header_ptr = prepare_inline_send(&mut storage, header, message.cast(), len);
    let send_size = (*header_ptr).msgh_size;

    let send_result = mach_msg(
        header_ptr,
        MACH_SEND_MSG,
        send_size,
        0,
        0,
        MACH_MSG_TIMEOUT_NONE,
        0,
    );

    if send_result != MACH_MSG_SUCCESS {
        error!(
            "mach_send_message: mach_msg send failed (result={} remote_port={} reply_port={})",
            send_result, port, reply_port
        );
        if await_response && reply_port != 0 {
            let _ = mach_port_mod_refs(task, reply_port, MACH_PORT_RIGHT_RECEIVE, -1);
            let _ = mach_port_deallocate(task, reply_port);
        }
        return false;
    }

    if await_response {
        let received = if let Some(buf) = response_buf {
            receive_message_on_port(reply_port, buf, "mach_send_message")
        } else {
            false
        };
        let _ = mach_port_mod_refs(task, reply_port, MACH_PORT_RIGHT_RECEIVE, -1);
        let _ = mach_port_deallocate(task, reply_port);
        if !received {
            return false;
        }
        return true;
    }

    true
}

/// Sends unless the destination queue is full. A timed-out send returns the message's
/// rights to this task, including its copied destination reference; destroy them. (These
/// messages carry no reply right, which `mach_msg_destroy` would not release.)
unsafe fn send_without_blocking(header: *mut mach_msg_header_t, size: u32) -> kern_return_t {
    let result = mach_msg(header, MACH_SEND_MSG | MACH_SEND_TIMEOUT, size, 0, 0, 0, 0);
    if result == MACH_SEND_TIMED_OUT {
        let _ = mach_msg_destroy(header);
    }
    result
}

pub unsafe fn mach_try_send_message(port: mach_port_t, message: *const c_char, len: u32) -> bool {
    if message.is_null() || port == 0 || len > MAX_MESSAGE_SIZE {
        error!(
            "mach_try_send_message: invalid input args message={:?} port={} len={}",
            message, port, len
        );
        return false;
    }

    let header = mach_msg_header_t {
        msgh_bits: MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0),
        msgh_size: 0,
        msgh_remote_port: port,
        msgh_local_port: 0,
        msgh_voucher_port: 0,
        msgh_id: 0,
    };
    let mut storage = MaybeUninit::<mach_message_t>::uninit();
    let header_ptr = prepare_inline_send(&mut storage, header, message.cast(), len);
    let send_size = (*header_ptr).msgh_size;

    let send_result = send_without_blocking(header_ptr, send_size);

    if send_result != MACH_MSG_SUCCESS {
        debug!(
            "mach_try_send_message: timed/nonblocking send failed (result={} remote_port={})",
            send_result, port
        );
        return false;
    }

    true
}

pub unsafe fn mach_send_message_with_reply_port(
    port: mach_port_t,
    message: *const c_char,
    len: u32,
    reply_port: mach_port_t,
    response_buf: &mut Vec<u8>,
) -> bool {
    if message.is_null() || port == 0 || reply_port == 0 || len > MAX_MESSAGE_SIZE {
        error!(
            "mach_send_message_with_reply_port: invalid input args message={:?} port={} len={} reply_port={}",
            message, port, len, reply_port
        );
        return false;
    }

    let header = mach_msg_header_t {
        msgh_bits: MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_COPY_SEND),
        msgh_size: 0,
        msgh_remote_port: port,
        msgh_local_port: reply_port,
        msgh_voucher_port: 0,
        msgh_id: reply_port as i32,
    };
    let mut storage = MaybeUninit::<mach_message_t>::uninit();
    let header_ptr = prepare_inline_send(&mut storage, header, message.cast(), len);
    let send_size = (*header_ptr).msgh_size;

    let send_result = mach_msg(
        header_ptr,
        MACH_SEND_MSG,
        send_size,
        0,
        0,
        MACH_MSG_TIMEOUT_NONE,
        0,
    );

    if send_result != MACH_MSG_SUCCESS {
        error!(
            "mach_send_message_with_reply_port: mach_msg send failed (result={} remote_port={} reply_port={})",
            send_result, port, reply_port
        );
        return false;
    }

    receive_message_on_port(reply_port, response_buf, "mach_send_message_with_reply_port")
}

pub unsafe fn mach_send_request(
    message: *const c_char,
    len: u32,
    response_buf: &mut Vec<u8>,
) -> bool {
    if message.is_null() || len > MAX_MESSAGE_SIZE {
        error!(
            "mach_send_request: invalid args message={:?} len={}",
            message, len
        );
        return false;
    }

    let service_name = bs_name();

    let mut service_port: mach_port_t = 0;
    let mut attempt = 0;
    while attempt < 5 {
        service_port = mach_get_bs_port(&service_name);
        if service_port != 0 {
            break;
        }
        let backoff_ms = 50u64.saturating_mul(1u64 << attempt);
        std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
        attempt += 1;
    }

    if service_port == 0 {
        error!(
            "mach_send_request: mach_get_bs_port returned 0 for {} after {} attempts",
            service_name.to_string_lossy(),
            attempt
        );
        return false;
    }

    mach_send_message(service_port, message, len, true, Some(response_buf))
}

pub unsafe fn mach_send_request_with_reply_port(
    message: *const c_char,
    len: u32,
    reply_port: mach_port_t,
    response_buf: &mut Vec<u8>,
) -> bool {
    if message.is_null() || len > MAX_MESSAGE_SIZE || reply_port == 0 {
        error!(
            "mach_send_request_with_reply_port: invalid args message={:?} len={} reply_port={}",
            message, len, reply_port
        );
        return false;
    }

    let service_name = bs_name();

    let mut service_port: mach_port_t = 0;
    let mut attempt = 0;
    while attempt < 5 {
        service_port = mach_get_bs_port(&service_name);
        if service_port != 0 {
            break;
        }
        let backoff_ms = 50u64.saturating_mul(1u64 << attempt);
        std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
        attempt += 1;
    }

    if service_port == 0 {
        error!(
            "mach_send_request_with_reply_port: mach_get_bs_port returned 0 for {} after {} attempts",
            service_name.to_string_lossy(),
            attempt
        );
        return false;
    }

    mach_send_message_with_reply_port(service_port, message, len, reply_port, response_buf)
}

pub unsafe fn mach_receive_message_on_port(
    reply_port: mach_port_t,
    response_buf: &mut Vec<u8>,
) -> bool {
    if reply_port == 0 {
        error!("mach_receive_message_on_port: invalid reply_port=0");
        return false;
    }
    receive_message_on_port(reply_port, response_buf, "mach_receive_message_on_port")
}

pub type mach_handler = unsafe extern "C" fn(
    context: *mut c_void,
    message: *mut c_char,
    len: u32,
    original_msg: *mut mach_msg_header_t,
);

pub type mach_dead_name_handler = unsafe extern "C" fn(context: *mut c_void, port: mach_port_t);

unsafe extern "C" fn ignore_dead_name(_context: *mut c_void, _port: mach_port_t) {}

static IPC_SERVER_PORT: AtomicU32 = AtomicU32::new(MACH_PORT_NULL);

#[repr(C)]
pub struct mach_server {
    is_running: bool,
    task: mach_port_name_t,
    port: mach_port_t,
    bs_port: mach_port_t,
    handler: Option<mach_handler>,
    dead_name_handler: Option<mach_dead_name_handler>,
    context: *mut c_void,
}

impl Default for mach_server {
    fn default() -> Self {
        Self {
            is_running: false,
            task: 0,
            port: 0,
            bs_port: 0,
            handler: None,
            dead_name_handler: None,
            context: null_mut(),
        }
    }
}

#[repr(C)]
struct DeadNameNotification {
    header: mach_msg_header_t,
    ndr: ndr_record_t,
    port: mach_port_name_t,
}

/// The name in a kernel dead-name notification, which only arrives through a send-once
/// right our notification requests created and carries no reply port. Client requests
/// can use any `msgh_id` but always arrive through a send right with a reply port.
unsafe fn dead_name_notification(message: *const mach_msg_header_t) -> Option<mach_port_name_t> {
    let header = core::ptr::read_unaligned(message);
    let is_notification = header.msgh_id == MACH_NOTIFY_DEAD_NAME
        && header.msgh_remote_port == MACH_PORT_NULL
        && header.msgh_bits & MACH_MSGH_BITS_COMPLEX == 0
        && MACH_MSGH_BITS_LOCAL(header.msgh_bits) == MACH_MSG_TYPE_PORT_SEND_ONCE
        && header.msgh_size as usize == size_of::<DeadNameNotification>();
    is_notification.then(|| core::ptr::read_unaligned(message.cast::<DeadNameNotification>()).port)
}

extern "C" fn mach_message_callback(
    _port: CFMachPortRef,
    message: *mut c_void,
    _size: CFIndex,
    context: *mut c_void,
) {
    unsafe {
        if context.is_null() || message.is_null() {
            return;
        }
        let mach_server = &mut *(context as *mut mach_server);
        let header_val = core::ptr::read_unaligned(message as *const mach_msg_header_t);

        if let Some(name) = dead_name_notification(message.cast()) {
            if let Some(handler) = mach_server.dead_name_handler {
                handler(mach_server.context, name);
            }
            // The notification carries its own dead-name reference; leases hold theirs.
            let _ = mach_port_deallocate(mach_task_self(), name);
            let _ = mach_msg_destroy(message as *mut mach_msg_header_t);
            return;
        }
        let header_ptr = &header_val as *const mach_msg_header_t as *mut mach_msg_header_t;
        // Without a reply port this is not a request (e.g. a send-once notice).
        if header_val.msgh_remote_port == 0 {
            let _ = mach_msg_destroy(message as *mut mach_msg_header_t);
            return;
        }

        let mut payload_ptr: *mut c_char = null_mut();
        let mut payload_len: u32 = 0;

        if (header_val.msgh_bits & MACH_MSGH_BITS_COMPLEX) != 0 {
            let body_ptr = (message as *const u8).add(size_of::<mach_msg_header_t>())
                as *const mach_msg_body_t;
            let body_val = core::ptr::read_unaligned(body_ptr);
            if body_val.msgh_descriptor_count >= 1 {
                let desc_ptr = ((body_ptr as usize + size_of::<mach_msg_body_t>() + 7) & !7)
                    as *const mach_msg_ool_descriptor_t;
                let desc_val = core::ptr::read_unaligned(desc_ptr);
                payload_ptr = desc_val.address as *mut c_char;
                payload_len = desc_val.size;
                if payload_ptr.is_null() || payload_len == 0 {
                    payload_len =
                        header_val.msgh_size.saturating_sub(size_of::<mach_msg_header_t>() as u32);
                    payload_ptr =
                        (message as *mut u8).add(size_of::<mach_msg_header_t>()) as *mut c_char;
                }
            }
        } else {
            payload_len =
                header_val.msgh_size.saturating_sub(size_of::<mach_msg_header_t>() as u32);
            payload_ptr = (message as *mut u8).add(size_of::<mach_msg_header_t>()) as *mut c_char;
        }

        if let Some(handler) = mach_server.handler {
            handler(mach_server.context, payload_ptr, payload_len, header_ptr);
        }

        let _ = mach_msg_destroy(message as *mut mach_msg_header_t);
    }
}

pub unsafe fn mach_server_begin(
    mach_server: &mut mach_server,
    context: *mut c_void,
    handler: mach_handler,
    dead_name_handler: mach_dead_name_handler,
) -> bool {
    mach_server.task = mach_task_self();

    if task_get_special_port(mach_server.task, TASK_BOOTSTRAP_PORT, &mut mach_server.bs_port)
        != KERN_SUCCESS
    {
        error!("mach_server_begin: task_get_special_port failed");
        return false;
    }

    let service_name = bs_name();

    let ar = mach_port_allocate(mach_server.task, MACH_PORT_RIGHT_RECEIVE, &mut mach_server.port);
    if ar != KERN_SUCCESS {
        error!("mach_server_begin: mach_port_allocate failed (kr={})", ar);
        return false;
    }

    let ir = mach_port_insert_right(
        mach_server.task,
        mach_server.port,
        mach_server.port,
        MACH_MSG_TYPE_MAKE_SEND as c_int,
    );
    if ir != KERN_SUCCESS {
        error!(
            "mach_server_begin: mach_port_insert_right (MAKE_SEND) failed (kr={})",
            ir
        );
        return false;
    }

    let rr = bootstrap_register(mach_server.bs_port, service_name.as_ptr(), mach_server.port);
    if rr != KERN_SUCCESS {
        match rr {
            BOOTSTRAP_NAME_IN_USE => error!(
                "mach_server_begin: bootstrap_register: name in use: {}.",
                service_name.to_string_lossy()
            ),
            BOOTSTRAP_NOT_PRIVILEGED => error!(
                "mach_server_begin: bootstrap_register: not privileged for domain (kr={}).",
                rr
            ),
            _ => error!(
                "mach_server_begin: bootstrap_register failed (kr={}) for {}",
                rr,
                service_name.to_string_lossy()
            ),
        }
        return false;
    }

    let limits = mach_port_limits {
        mpl_qlimit: MACH_PORT_QLIMIT_LARGE,
    };
    let _ = mach_port_set_attributes(
        mach_server.task,
        mach_server.port,
        MACH_PORT_LIMITS_INFO,
        &limits as *const _ as *const c_void,
        MACH_PORT_LIMITS_INFO_COUNT,
    );

    mach_server.handler = Some(handler);
    mach_server.dead_name_handler = Some(dead_name_handler);
    mach_server.context = context;
    mach_server.is_running = true;
    IPC_SERVER_PORT.store(mach_server.port, Ordering::Release);

    let cf_context = CFMachPortContext {
        version: 0,
        info: mach_server as *mut _ as *mut c_void,
        retain: None,
        release: None,
        copyDescription: None,
    };
    let cf_mach_port = CFMachPortCreateWithPort(
        null(),
        mach_server.port,
        Some(mach_message_callback),
        &cf_context,
        0,
    );
    if cf_mach_port.is_null() {
        error!(
            "mach_server_begin: CFMachPortCreateWithPort returned null (port={})",
            mach_server.port
        );
        return false;
    }
    let source = CFMachPortCreateRunLoopSource(null(), cf_mach_port, 0);
    if source.is_null() {
        error!("mach_server_begin: CFMachPortCreateRunLoopSource returned null");
        CFRelease(cf_mach_port);
        return false;
    }
    CFRunLoopAddSource(CFRunLoopGetCurrent(), source, kCFRunLoopDefaultMode);
    CFRelease(source);
    CFRelease(cf_mach_port);

    info!(
        "mach_server_begin: registered '{}' in current bootstrap domain (port={}, bs_port={})",
        bs_name().to_string_lossy(),
        mach_server.port,
        mach_server.bs_port
    );

    true
}

pub unsafe fn send_mach_reply(
    original_msg: *mut mach_msg_header_t,
    response_data: *const c_char,
    response_len: u32,
) -> bool {
    if original_msg.is_null() || response_data.is_null() || response_len > MAX_MESSAGE_SIZE {
        error!(
            "send_mach_reply: invalid args original_msg={:?} response_data={:?} response_len={}",
            original_msg, response_data, response_len
        );
        return false;
    }

    let reply_port = (*original_msg).msgh_remote_port;
    let reply_descriptor = MACH_MSG_TYPE_COPY_SEND;
    if reply_port == 0 {
        error!(
            "send_mach_reply: no available send right (remote_port={} local_port={})",
            (*original_msg).msgh_remote_port,
            (*original_msg).msgh_local_port
        );
        return false;
    };

    let header = mach_msg_header_t {
        msgh_bits: MACH_MSGH_BITS(reply_descriptor as u32, 0),
        msgh_size: 0,
        msgh_remote_port: reply_port,
        msgh_local_port: 0,
        msgh_voucher_port: 0,
        msgh_id: (*original_msg).msgh_id,
    };
    let mut storage = MaybeUninit::<mach_message_t>::uninit();
    let header_ptr = prepare_inline_send(&mut storage, header, response_data.cast(), response_len);
    let send_size = (*header_ptr).msgh_size;

    // Never let an abandoned/full client reply port block the Mach server
    // or an asynchronous reply worker indefinitely.
    let result = send_without_blocking(header_ptr, send_size);

    if result != MACH_MSG_SUCCESS {
        // Port inspection is diagnostic-only and relatively expensive. Keep
        // it off the successful reply path.
        let task = mach_task_self();
        let mut reply_port_type: u32 = 0;
        let mut local_port_type: u32 = 0;
        let _ = mach_port_type(task, reply_port, &mut reply_port_type);
        if (*original_msg).msgh_local_port != 0 {
            let _ = mach_port_type(task, (*original_msg).msgh_local_port, &mut local_port_type);
        }
        error!(
            "send_mach_reply: mach_msg failed result={} reply_port={} port_type={} descriptor={} local_port_type={} original_remote={} original_local={}",
            result,
            reply_port,
            reply_port_type,
            reply_descriptor,
            local_port_type,
            MACH_MSGH_BITS_REMOTE((*original_msg).msgh_bits),
            MACH_MSGH_BITS_LOCAL((*original_msg).msgh_bits)
        );
        return false;
    }

    true
}

#[allow(static_mut_refs)]
/// Installs the Mach receive source on the current thread's CFRunLoop without
/// starting or blocking that run loop. The caller must keep `context` valid for
/// as long as the server can receive messages.
pub unsafe fn mach_server_install(
    context: *mut c_void,
    handler: mach_handler,
    dead_name_handler: mach_dead_name_handler,
) -> bool {
    static mut SERVER: mach_server = mach_server {
        is_running: false,
        task: 0,
        port: 0,
        bs_port: 0,
        handler: None,
        dead_name_handler: None,
        context: null_mut(),
    };

    if SERVER.is_running {
        error!("mach_server_install: server is already running");
        return false;
    }
    mach_server_begin(&mut SERVER, context, handler, dead_name_handler)
}

#[allow(static_mut_refs)]
pub unsafe fn mach_server_run(context: *mut c_void, handler: mach_handler) -> bool {
    static mut SERVER: mach_server = mach_server {
        is_running: false,
        task: 0,
        port: 0,
        bs_port: 0,
        handler: None,
        dead_name_handler: None,
        context: null_mut(),
    };

    debug!(
        "mach_server_run: initial state task={} port={} bs_port={} handler_set={} context_ptr={:?}",
        SERVER.task,
        SERVER.port,
        SERVER.bs_port,
        SERVER.handler.is_some(),
        SERVER.context
    );

    if !mach_server_begin(&mut SERVER, context, handler, ignore_dead_name) {
        error!("mach_server_run: mach_server_begin failed, aborting run loop");
        return false;
    }

    debug!(
        "mach_server_run: ports ready (task={}, port={}, bs_port={})",
        SERVER.task, SERVER.port, SERVER.bs_port
    );
    CFRunLoopRun();
    true
}

/// Real-port helpers for exercising notification lifetimes in tests.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// Route dead-name requests to `port`, as the installed IPC server does.
    pub(crate) fn set_notify_port(port: mach_port_t) {
        IPC_SERVER_PORT.store(port, Ordering::Release);
    }

    /// Destroying a receive right kills every send right to its port.
    pub(crate) unsafe fn destroy_receive_right(port: mach_port_t) {
        let _ = mach_port_mod_refs(mach_task_self(), port, MACH_PORT_RIGHT_RECEIVE, -1);
    }

    /// Receive every queued notification, returning `(msgh_id, notified name)`. Like the
    /// server, drops the reference a dead-name notification carries.
    pub(crate) unsafe fn drain(port: mach_port_t) -> Vec<(mach_msg_id_t, mach_port_name_t)> {
        let mut received = Vec::new();
        loop {
            let mut buffer = [0u64; 64];
            let header = buffer.as_mut_ptr().cast::<mach_msg_header_t>();
            let options = MACH_RCV_MSG | MACH_RCV_TIMEOUT;
            if mach_msg(header, options, 0, size_of_val(&buffer) as u32, port, 10, 0)
                != MACH_MSG_SUCCESS
            {
                return received;
            }
            if let Some(name) = dead_name_notification(header) {
                let _ = mach_port_deallocate(mach_task_self(), name);
            }
            // Port-name notifications carry the name after the header and NDR record.
            let name = *buffer
                .as_ptr()
                .cast::<u8>()
                .add(size_of::<mach_msg_header_t>() + 8)
                .cast::<u32>();
            received.push(((*header).msgh_id, name));
            let _ = mach_msg_destroy(header);
        }
    }

    /// Whether this task holds no right or reference under `name`.
    pub(crate) unsafe fn is_unused(name: mach_port_name_t) -> bool {
        let mut port_type = 0;
        mach_port_type(mach_task_self(), name, &mut port_type) != KERN_SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_send_initializes_only_the_declared_message() {
        let payload = b"hello";
        let header = mach_msg_header_t {
            msgh_bits: 7,
            msgh_size: 0,
            msgh_remote_port: 11,
            msgh_local_port: 13,
            msgh_voucher_port: 0,
            msgh_id: 17,
        };
        let mut storage = MaybeUninit::<mach_message_t>::uninit();
        let header_ptr = unsafe {
            prepare_inline_send(&mut storage, header, payload.as_ptr(), payload.len() as u32)
        };

        unsafe {
            assert_eq!((*header_ptr).msgh_bits, 7);
            assert_eq!((*header_ptr).msgh_remote_port, 11);
            assert_eq!((*header_ptr).msgh_local_port, 13);
            assert_eq!((*header_ptr).msgh_id, 17);
            assert_eq!(
                (*header_ptr).msgh_size as usize,
                size_of::<mach_msg_header_t>() + 8
            );

            let data = addr_of_mut!((*storage.as_mut_ptr()).data).cast::<u8>();
            assert_eq!(core::slice::from_raw_parts(data, 8), b"hello\0\0\0");
        }
    }

    #[test]
    fn owned_mach_reply_survives_received_message_cleanup() {
        unsafe {
            let reply_port = mach_allocate_reply_port().expect("allocate reply port");
            let mut received_header = zeroed::<mach_msg_header_t>();
            received_header.msgh_remote_port = reply_port;
            received_header.msgh_id = 42;

            let mut destination =
                OwnedMachReply::retain(&received_header).expect("retain reply destination");

            // Simulate mach_msg_destroy consuming the send right carried by
            // the received message after the CFMachPort callback returns.
            assert!(mach_release_send_right(reply_port));

            let response = b"reply\0";
            assert!(send_mach_reply(
                destination.header_mut(),
                response.as_ptr().cast(),
                response.len() as u32,
            ));

            let mut received = Vec::new();
            assert!(receive_message_on_port(
                reply_port,
                &mut received,
                "owned_mach_reply_test",
            ));
            assert!(received.starts_with(response));

            drop(destination);
            mach_deallocate_reply_port(reply_port);
        }
    }

    #[test]
    fn dead_name_notifications_are_told_apart_from_requests_with_their_id() {
        #[derive(Default)]
        struct Seen {
            requests: Vec<mach_msg_id_t>,
            dead: Vec<mach_port_t>,
        }
        unsafe extern "C" fn on_request(
            context: *mut c_void,
            _: *mut c_char,
            _: u32,
            header: *mut mach_msg_header_t,
        ) {
            (*context.cast::<Seen>()).requests.push((*header).msgh_id);
        }
        unsafe extern "C" fn on_dead_name(context: *mut c_void, port: mach_port_t) {
            (*context.cast::<Seen>()).dead.push(port);
        }

        unsafe {
            let task = mach_task_self();
            let server_port = mach_allocate_reply_port().unwrap();
            let reply = mach_allocate_reply_port().unwrap();
            let client = mach_allocate_reply_port().unwrap();
            let mut previous = MACH_PORT_NULL;
            assert_eq!(
                mach_port_request_notification(
                    task,
                    client,
                    MACH_NOTIFY_DEAD_NAME,
                    1,
                    server_port,
                    MACH_MSG_TYPE_MAKE_SEND_ONCE as c_int,
                    &mut previous,
                ),
                KERN_SUCCESS
            );

            // Requests numbered 72 whose bodies mimic a notification naming `client`.
            let mut body = [0u8; 12];
            body[8..].copy_from_slice(&client.to_ne_bytes());
            for reply_port in [reply, MACH_PORT_NULL] {
                let local = if reply_port == MACH_PORT_NULL {
                    0
                } else {
                    MACH_MSG_TYPE_MAKE_SEND
                };
                let header = mach_msg_header_t {
                    msgh_bits: MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, local),
                    msgh_size: 0,
                    msgh_remote_port: server_port,
                    msgh_local_port: reply_port,
                    msgh_voucher_port: 0,
                    msgh_id: MACH_NOTIFY_DEAD_NAME,
                };
                let mut storage = MaybeUninit::<mach_message_t>::uninit();
                let message = prepare_inline_send(&mut storage, header, body.as_ptr(), 12);
                assert_eq!(
                    mach_msg(message, MACH_SEND_MSG, (*message).msgh_size, 0, 0, 0, 0),
                    MACH_MSG_SUCCESS
                );
            }
            // Destroying the receive right makes the kernel send the real notification.
            let _ = mach_port_mod_refs(task, client, MACH_PORT_RIGHT_RECEIVE, -1);

            let mut seen = Seen::default();
            let mut server = mach_server {
                handler: Some(on_request),
                dead_name_handler: Some(on_dead_name),
                context: (&raw mut seen).cast(),
                ..Default::default()
            };
            let mut buffer = [0u64; 128];
            let header = buffer.as_mut_ptr().cast::<mach_msg_header_t>();
            let options = MACH_RCV_MSG | MACH_RCV_TIMEOUT;
            for _ in 0..3 {
                assert_eq!(
                    mach_msg(header, options, 0, 1024, server_port, 0, 0),
                    MACH_MSG_SUCCESS
                );
                mach_message_callback(null(), header.cast(), 0, (&raw mut server).cast());
            }

            // Only the request with a reply port is dispatched; only the kernel's message
            // ends the client.
            assert_eq!(seen.requests, [MACH_NOTIFY_DEAD_NAME]);
            assert_eq!(seen.dead, [client]);
            // The notification's reference was dropped: releasing ours frees the name.
            assert!(mach_release_send_right(client));
            let mut port_type = 0;
            assert_ne!(mach_port_type(task, client, &mut port_type), KERN_SUCCESS);
            mach_deallocate_reply_port(reply);
            mach_deallocate_reply_port(server_port);
        }
    }
}
