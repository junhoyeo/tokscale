//! macOS Insiders hub discovery. File-derived sessions must match a running
//! Insiders binary and its own loopback listener before a probe is sent.

use super::*;
use std::collections::HashSet;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

const MAX_RECORD_BYTES: u64 = 16 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Hub {
    pid: u32,
    http_port: Option<u16>,
    https_port: Option<u16>,
    csrf_token: String,
}

fn read_hub(path: &Path, uid: u32) -> Option<(SystemTime, Hub)> {
    // Check the *opened* file, never a pathname checked before open.
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || meta.uid() != uid
        || meta.mode() & 0o077 != 0
        || meta.len() > MAX_RECORD_BYTES
    {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_RECORD_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return None;
    }
    let hub: Hub = serde_json::from_slice(&bytes).ok()?;
    if hub.pid == 0
        || hub.pid > i32::MAX as u32
        || (hub.http_port.unwrap_or_default() == 0 && hub.https_port.unwrap_or_default() == 0)
        || !valid_csrf_token(&hub.csrf_token)
    {
        return None;
    }
    Some((meta.modified().ok()?, hub))
}

fn records(dir: &Path, uid: u32, trusted_process: impl Fn(u32) -> bool) -> Vec<Hub> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    // Keep only the newest private record per live server, even when
    // a daemon directory has accumulated stale files.
    let mut hubs = HashMap::<u32, (SystemTime, Hub)>::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with("hub_")
            || !name.ends_with(".json")
            || !entry.file_type().is_ok_and(|ty| ty.is_file())
        {
            continue;
        }
        let Some((modified, hub)) = read_hub(&entry.path(), uid) else {
            continue;
        };
        if hubs
            .get(&hub.pid)
            .is_some_and(|(time, _)| *time >= modified)
            || !trusted_process(hub.pid)
        {
            continue;
        }
        hubs.insert(hub.pid, (modified, hub));
    }
    hubs.into_values().map(|(_, hub)| hub).collect()
}

fn is_hub_binary(path: &str) -> bool {
    let Some((bundle, executable)) = path
        .strip_prefix("/Applications/")
        .and_then(|path| path.split_once(".app/Contents/"))
    else {
        return false;
    };
    is_antigravity_process(path)
        && matches!(
            bundle,
            "Antigravity Insiders" | "Antigravity - Insiders" | "Antigravity IDE Insiders"
        )
        && matches!(
            executable.rsplit('/').next(),
            Some(
                "language_server"
                    | "language_server_macos_arm"
                    | "language_server_macos_arm64"
                    | "language_server_macos_x64"
            )
        )
}

#[cfg(target_os = "macos")]
fn trusted_process(pid: u32) -> bool {
    // A live PID or matching argv alone is not evidence of the binary.
    let mut path = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: proc_pidpath writes at most the supplied buffer size.
    let n = unsafe { libc::proc_pidpath(pid as i32, path.as_mut_ptr().cast(), path.len() as u32) };
    n > 0
        && std::ffi::CStr::from_bytes_until_nul(&path)
            .ok()
            .and_then(|s| s.to_str().ok())
            .is_some_and(is_hub_binary)
}

// Only LISTEN sockets reported for this user and the exact address used
// by the RPC client. Never infer ownership from an outbound connection.
fn owned_listeners(output: &str, uid: u32) -> HashSet<(u32, u16)> {
    let mut listeners = HashSet::new();
    let mut pid: Option<u32> = None;
    let mut same_user = false;
    for field in output.lines() {
        if let Some(value) = field.strip_prefix('p') {
            pid = value.parse().ok();
            same_user = false;
        } else if let Some(value) = field.strip_prefix('u') {
            same_user = value.parse().ok() == Some(uid);
        } else if let (true, Some(pid), Some(port)) =
            (same_user, pid, field.strip_prefix("n127.0.0.1:"))
        {
            if let Ok(port) = port.parse::<u16>() {
                listeners.insert((pid, port));
            }
        }
    }
    listeners
}

fn connect(
    hub: Hub,
    listeners: &HashSet<(u32, u16)>,
    heartbeat: impl FnOnce(RpcTransport, u16, &str) -> bool,
    identity: impl Fn(RpcTransport, u16, &str, &str) -> Option<String>,
) -> Option<AntigravityConnection> {
    let pid = hub.pid;
    let (port, transport) = [
        (hub.http_port, RpcTransport::PlainHttp),
        (hub.https_port, RpcTransport::Https),
    ]
    .into_iter()
    .find_map(|(port, transport)| {
        port.filter(|&p| p != 0 && listeners.contains(&(pid, p)))
            .map(|p| (p, transport))
    })?;
    let token = hub.csrf_token;
    if !heartbeat(transport, port, &token)
        || !probe_endpoint_identity(|method| identity(transport, port, &token, method))
    {
        return None;
    }
    remember_rpc_transport(pid, port, transport);
    Some(AntigravityConnection {
        pid,
        port,
        csrf_token: token,
        fingerprint: format!("pid:{pid}:port:{port}"),
    })
}

#[cfg(target_os = "macos")]
pub(super) fn discover(connections: &mut Vec<AntigravityConnection>) {
    let Ok(home) = home_dir() else { return };
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let hubs = records(
        &home.join(".gemini/antigravity-insiders/daemon"),
        uid,
        |pid| !connections.iter().any(|c| c.pid == pid) && trusted_process(pid),
    );
    if hubs.is_empty() {
        return;
    }
    // One PID-filtered query, not a subprocess per record. The usual
    // find_listening_ports fallback includes non-listeners, so fail closed.
    let pids = hubs
        .iter()
        .map(|h| h.pid.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let mut query = Command::new("/usr/sbin/lsof");
    query.args(["-Pan", "-p", &pids, "-i4TCP", "-sTCP:LISTEN", "-Fpun"]);
    let Ok(output) =
        crate::commands::report::run_command_with_timeout(query, Duration::from_secs(2), None)
    else {
        return;
    };
    if !output.status.success() {
        return;
    }
    let listeners = owned_listeners(&String::from_utf8_lossy(&output.stdout), uid);
    for hub in hubs {
        // A PID may have been recycled while collecting the listener list.
        if !trusted_process(hub.pid) {
            continue;
        }
        if let Some(connection) = connect(
            hub,
            &listeners,
            |transport, port, token| match transport {
                RpcTransport::PlainHttp => probe_plain_http_heartbeat(port, token),
                RpcTransport::Https => probe_https_heartbeat(port, token),
            },
            |transport, port, token, method| match transport {
                RpcTransport::PlainHttp => plain_http_identity_probe_request(port, token, method),
                RpcTransport::Https => https_identity_probe_request(port, token, method),
            },
        ) {
            connections.push(connection);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    const HUB: &str = r#"{"pid":42,"httpPort":453,"httpsPort":452,"csrfToken":"0123456789abcdef0123456789abcdef"}"#;
    const LISTENERS: &str = "p42\nu501\nf8\nn127.0.0.1:452\nf9\nn127.0.0.1:453\n";

    #[test]
    fn reads_only_private_bounded_records_for_live_servers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub_453.json");
        fs::write(&path, HUB).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let uid = path.metadata().unwrap().uid();
        let stale = dir.path().join("hub_400.json");
        fs::write(&stale, HUB.replace("453", "400")).unwrap();
        fs::set_permissions(&stale, fs::Permissions::from_mode(0o600)).unwrap();
        fs::File::options()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(UNIX_EPOCH)
            .unwrap();
        let hubs = records(dir.path(), uid, |pid| pid == 42);
        assert_eq!(hubs.len(), 1);
        assert_eq!(hubs[0].http_port, Some(453));
        assert!(records(dir.path(), uid, |_| false).is_empty());
        assert!(read_hub(&path, uid.wrapping_add(1)).is_none());
        let link = dir.path().join("hub_link.json");
        symlink(&path, &link).unwrap();
        assert!(read_hub(&link, uid).is_none());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        assert!(read_hub(&path, uid).is_none());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&path, HUB.replace("42", "0")).unwrap();
        assert!(read_hub(&path, uid).is_none());
        fs::write(&path, HUB.replace("0123456789abcdef", "bad")).unwrap();
        assert!(read_hub(&path, uid).is_none());
        fs::write(
            &path,
            format!("{HUB}{}", " ".repeat(MAX_RECORD_BYTES as usize)),
        )
        .unwrap();
        assert!(read_hub(&path, uid).is_none());
    }

    #[test]
    fn no_credentials_for_an_unverified_listener() {
        assert!(is_hub_binary("/Applications/Antigravity Insiders.app/Contents/Resources/app/extensions/antigravity/bin/language_server_macos_arm"));
        assert!(!is_hub_binary(
            "/tmp/Antigravity Insiders.app/Contents/MacOS/language_server"
        ));
        assert!(!is_hub_binary(
            "/Applications/Antigravity Insiders.app/Contents/MacOS/editor"
        ));
        let listeners = owned_listeners(
            "p42\nu502\nn127.0.0.1:453\np43\nu501\nn127.0.0.1:453\np42\nu501\nn127.0.0.1:454\nn*:452\nn127.0.0.1:450->127.0.0.1:453\n", 501,
        );
        assert!(connect(
            serde_json::from_str(HUB).unwrap(),
            &listeners,
            |_, _, _| panic!("heartbeat sent to unverified listener"),
            |_, _, _, _| panic!("identity request sent to unverified listener"),
        )
        .is_none());
    }

    #[test]
    fn requires_marker_on_the_declared_transport_before_caching() {
        let listeners = owned_listeners(LISTENERS, 501);
        for (http, port, expected) in [
            (Some(453), 453, RpcTransport::PlainHttp),
            (None, 452, RpcTransport::Https),
        ] {
            rpc_transport_cache().lock().unwrap().remove(&port);
            for (response, valid) in [
                (r#"{"ok":true}"#, false),
                (
                    r#"{"trajectorySummaries":{"fixture":{"cascadeId":"fixture"}}}"#,
                    true,
                ),
            ] {
                let mut hub: Hub = serde_json::from_str(HUB).unwrap();
                hub.http_port = http;
                let found = connect(
                    hub,
                    &listeners,
                    |transport, p, _| {
                        assert_eq!((transport, p), (expected, port));
                        true
                    },
                    |transport, p, _, _| {
                        assert_eq!((transport, p), (expected, port));
                        Some(response.to_string())
                    },
                );
                assert_eq!(found.map(|c| c.port), valid.then_some(port));
                assert_eq!(cached_rpc_transport(42, port), valid.then_some(expected));
            }
            rpc_transport_cache().lock().unwrap().remove(&port);
        }
    }
}
