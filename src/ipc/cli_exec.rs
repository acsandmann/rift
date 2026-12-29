use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::ptr;

use nix::libc::{
    O_RDONLY, O_WRONLY, POSIX_SPAWN_CLOEXEC_DEFAULT, POSIX_SPAWN_SETPGROUP, c_char, pid_t,
    posix_spawn_file_actions_addopen, posix_spawn_file_actions_destroy,
    posix_spawn_file_actions_init, posix_spawn_file_actions_t, posix_spawnattr_destroy,
    posix_spawnattr_init, posix_spawnattr_setflags, posix_spawnattr_setpgroup, posix_spawnattr_t,
    posix_spawnp,
};

use crate::common::collections::HashMap;
use crate::ipc::subscriptions::CliSubscription;
use crate::model::broadcast::BroadcastEvent;

/// Publish already serialized bytes to each command without serializing per target.
pub(crate) fn execute_serialized_cli_subscription(
    event: &BroadcastEvent,
    event_json: &str,
    subscription: &CliSubscription,
) -> Result<i32, std::io::Error> {
    use BroadcastEvent::*;

    let mut env_vars = HashMap::default();
    let mut set = |key: &'static str, value: &dyn std::fmt::Display| -> std::io::Result<()> {
        env_vars.insert(key.as_bytes(), CString::new(format!("{key}={value}"))?);
        Ok(())
    };
    set("RIFT_EVENT_TYPE", &event.kind())?;
    set("RIFT_EVENT_JSON", &event_json)?;
    if let Some(id) = event.space_id_opt() {
        set("RIFT_SPACE_ID", &id)?;
    }
    if let Some(uuid) = event.display_uuid() {
        set("RIFT_DISPLAY_UUID", &uuid)?;
    }
    let workspace = match event {
        BindingModeChanged { previous_mode, mode } => {
            set("RIFT_PREVIOUS_BINDING_MODE", previous_mode)?;
            set("RIFT_BINDING_MODE", mode)?;
            None
        }
        DisplaysChanged => None,
        ConfigChanged { revision } => {
            set("RIFT_CONFIG_REVISION", revision)?;
            None
        }
        WorkspaceChanged {
            workspace_id, workspace_name, ..
        }
        | WindowsChanged {
            workspace_id, workspace_name, ..
        } => Some((workspace_id, workspace_name, None)),
        WindowTitleChanged {
            workspace_id,
            workspace_name,
            workspace_index,
            ..
        }
        | FocusedWindowChanged {
            workspace_id,
            workspace_name,
            workspace_index,
            ..
        }
        | StacksChanged {
            workspace_id,
            workspace_name,
            workspace_index,
            ..
        }
        | LayoutChanged {
            workspace_id,
            workspace_name,
            workspace_index,
            ..
        }
        | SelectionChanged {
            workspace_id,
            workspace_name,
            workspace_index,
            ..
        } => Some((workspace_id, workspace_name, *workspace_index)),
    };
    if let Some((id, name, index)) = workspace {
        set("RIFT_WORKSPACE_ID", id)?;
        set("RIFT_WORKSPACE_NAME", name)?;
        if let Some(index) = index {
            set("RIFT_WORKSPACE_INDEX", &index)?;
        }
    }
    match event {
        WindowsChanged { windows, .. } => {
            set("RIFT_WINDOW_COUNT", &windows.len())?;
            set("RIFT_WINDOWS", &windows.join(","))?;
        }
        WindowTitleChanged { window_id, .. } | FocusedWindowChanged { window_id, .. } => {
            set("RIFT_WINDOW_ID", &window_id.to_debug_string())?;
            if let WindowTitleChanged { previous_title, new_title, .. } = event {
                set("RIFT_PREVIOUS_WINDOW_TITLE", previous_title)?;
                set("RIFT_WINDOW_TITLE", new_title)?;
            }
        }
        StacksChanged {
            stacks,
            active_workspace_has_fullscreen,
            ..
        } => {
            set("RIFT_STACK_COUNT", &stacks.len())?;
            set(
                "RIFT_ACTIVE_WORKSPACE_HAS_FULLSCREEN",
                active_workspace_has_fullscreen,
            )?;
        }
        _ => {}
    }

    let mut argv_storage: Vec<CString> = Vec::with_capacity(2 + subscription.args.len());
    argv_storage.push(CString::new(subscription.command.as_str()).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "command contains NUL")
    })?);
    for a in subscription.args.iter().map(String::as_str).chain(std::iter::once(event_json)) {
        argv_storage.push(CString::new(a).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "arg contains NUL")
        })?);
    }
    let mut argv: Vec<*mut c_char> =
        argv_storage.iter_mut().map(|s| s.as_ptr() as *mut c_char).collect();
    argv.push(ptr::null_mut());

    let mut env_storage: Vec<CString> = Vec::new();
    for (k, v) in std::env::vars_os() {
        if env_vars.contains_key(k.as_bytes()) {
            continue;
        }
        let mut kv = k.as_bytes().to_vec();
        kv.push(b'=');
        kv.extend_from_slice(v.as_bytes());
        env_storage.push(CString::new(kv).unwrap());
    }
    env_storage.extend(env_vars.into_values());
    let mut envp: Vec<*mut c_char> =
        env_storage.iter_mut().map(|s| s.as_ptr() as *mut c_char).collect();
    envp.push(ptr::null_mut());

    let mut attr: posix_spawnattr_t = unsafe { std::mem::zeroed() };
    let rc_init = unsafe { posix_spawnattr_init(&mut attr) };
    if rc_init != 0 {
        return Err(std::io::Error::from_raw_os_error(rc_init));
    }

    let mut flags: i16 = 0;
    flags |= POSIX_SPAWN_CLOEXEC_DEFAULT as i16; // close-on-exec default
    flags |= POSIX_SPAWN_SETPGROUP as i16; // child in its own process group
    let rc_flags = unsafe { posix_spawnattr_setflags(&mut attr, flags) };
    if rc_flags != 0 {
        let _ = unsafe { posix_spawnattr_destroy(&mut attr) };
        return Err(std::io::Error::from_raw_os_error(rc_flags));
    }

    let rc_pgrp = unsafe { posix_spawnattr_setpgroup(&mut attr, 0) };
    if rc_pgrp != 0 {
        let _ = unsafe { posix_spawnattr_destroy(&mut attr) };
        return Err(std::io::Error::from_raw_os_error(rc_pgrp));
    }

    let mut fa: posix_spawn_file_actions_t = unsafe { std::mem::zeroed() };
    let rc_fa = unsafe { posix_spawn_file_actions_init(&mut fa) };
    if rc_fa != 0 {
        let _ = unsafe { posix_spawnattr_destroy(&mut attr) };
        return Err(std::io::Error::from_raw_os_error(rc_fa));
    }
    let mut child_pid: pid_t = 0;
    let rc = 'spawn: {
        for (fd, flags) in [(0, O_RDONLY), (1, O_WRONLY), (2, O_WRONLY)] {
            let rc = unsafe {
                posix_spawn_file_actions_addopen(&mut fa, fd, c"/dev/null".as_ptr(), flags, 0)
            };
            if rc != 0 {
                break 'spawn rc;
            }
        }
        unsafe {
            posix_spawnp(
                &mut child_pid as *mut pid_t,
                argv_storage[0].as_ptr(),
                &fa as *const _,
                &attr as *const _,
                argv.as_mut_ptr(),
                envp.as_mut_ptr(),
            )
        }
    };

    let _ = unsafe { posix_spawn_file_actions_destroy(&mut fa) };
    let _ = unsafe { posix_spawnattr_destroy(&mut attr) };

    if rc != 0 {
        return Err(std::io::Error::from_raw_os_error(rc));
    }

    crate::sys::dispatch::reap_on_exit_proc(child_pid);

    Ok(child_pid)
}
