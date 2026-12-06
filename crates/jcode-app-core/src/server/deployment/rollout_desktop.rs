//! Desktop host effects and bridge provenance owned by the rollout daemon.
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

pub(super) fn register_bundle(app: &Path) {
    update_launch_services("-f", app);
}

pub(super) fn unregister_bundle(app: &Path) {
    update_launch_services("-u", app);
}

fn update_launch_services(flag: &str, app: &Path) {
    #[cfg(all(target_os = "macos", not(test)))]
    {
        let mut command = Command::new(
            "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister",
        );
        if let Err(error) = output(command.arg(flag).arg(app)) {
            crate::logging::warn(&format!("Cannot update LaunchServices: {error:#}"));
        }
    }
    #[cfg(not(all(target_os = "macos", not(test))))]
    let _ = (flag, app);
}

pub(super) fn process_table() -> Result<Vec<(u32, u32, PathBuf)>> {
    let listing = output(Command::new("ps").args(["-Ao", "uid=,pid=,ppid="]))?;
    let mut processes = Vec::new();
    for line in listing.lines() {
        let mut fields = line.split_whitespace();
        let uid: u32 = fields
            .next()
            .context("process row missing uid")?
            .parse()
            .context("invalid process uid")?;
        #[cfg(unix)]
        if uid != unsafe { libc::geteuid() } {
            continue;
        }
        #[cfg(not(unix))]
        let _ = uid; // No ownership filtering is available on this platform.
        let pid = fields
            .next()
            .context("process row missing pid")?
            .parse()
            .context("invalid process pid")?;
        let parent = fields
            .next()
            .context("process row missing parent pid")?
            .parse()
            .context("invalid process parent pid")?;
        // A process may exit between ps and the kernel executable lookup.
        if let Some(executable) = executable_of(pid) {
            processes.push((pid, parent, executable));
        }
    }
    Ok(processes)
}

fn desktop_owned_pids(processes: &[(u32, u32, PathBuf)], app: &Path, owner: u32) -> Vec<u32> {
    let desktop = app.join("Contents/MacOS/jcode-desktop");
    processes
        .iter()
        .filter(|(pid, _, exe)| *pid != owner && exe == &desktop)
        .map(|(pid, _, _)| *pid)
        .collect()
}

pub(super) fn is_running(app: &Path) -> Result<bool> {
    let desktop = app.join("Contents/MacOS/jcode-desktop");
    Ok(process_table()?.iter().any(|(_, _, exe)| exe == &desktop))
}

#[derive(Deserialize, Serialize)]
struct RestartWindow {
    pid: u32,
    window: u64,
    args: Vec<String>,
    env: Vec<(String, String)>,
    snapshot: serde_json::Value,
    #[serde(default)]
    process_env: BTreeMap<String, String>,
}

/// Desktop workspace snapshot formats a restart manifest may carry: the ones the
/// new Desktop can restore (v1 flat, v2 spaces). Keep in step with the Desktop's
/// accepted range, or a running Desktop can no longer be swapped.
const SNAPSHOT_FORMATS_RESTARTABLE: std::ops::RangeInclusive<u64> = 1..=2;

const PROFILE_ENV: &[&str] = &[
    "HOME",
    "XDG_STATE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_RUNTIME_DIR",
    "TMPDIR",
    "JCODE_HOME",
    "JCODE_RUNTIME_DIR",
    "JCODE_SOCKET",
    "JCODE_API_SOCKET",
    "JCODE_DESKTOP_RESTART_DIR",
    "JCODE_DESKTOP_CONFIG",
];

#[cfg(target_os = "macos")]
fn started_at(pid: u32) -> Result<std::time::SystemTime> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: proc_pidinfo fills at most size bytes of the supplied buffer.
    let read = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    anyhow::ensure!(read == size, "cannot determine PID {pid} start time");
    let info = unsafe { info.assume_init() };
    Ok(std::time::UNIX_EPOCH
        + Duration::from_secs(info.pbi_start_tvsec)
        + Duration::from_micros(info.pbi_start_tvusec))
}

#[cfg(not(target_os = "macos"))]
fn started_at(_pid: u32) -> Result<std::time::SystemTime> {
    bail!("Desktop rollout requires macOS process identities")
}

fn restart_dir(environment: &[String]) -> Result<PathBuf> {
    let get = |name: &str| {
        environment.iter().find_map(|entry| {
            let (key, value) = entry.split_once('=')?;
            (key == name && !value.is_empty()).then(|| PathBuf::from(value))
        })
    };
    if let Some(path) = get("JCODE_DESKTOP_RESTART_DIR") {
        return Ok(path);
    }
    if let Some(path) = get("XDG_STATE_HOME") {
        return Ok(path.join("jcode-desktop/restart"));
    }
    let home = get("HOME").context("Desktop process has no HOME")?;
    Ok(home.join("Library/Application Support/Jcode/restart"))
}

fn read_restart_windows(
    dir: &Path,
    pid: u32,
    start: std::time::SystemTime,
) -> Result<Vec<RestartWindow>> {
    let missing =
        || format!("Desktop PID {pid} has no valid restart manifest; leaving Desktop running");
    let mut windows = BTreeMap::new();
    for entry in std::fs::read_dir(dir.join("windows")).with_context(missing)? {
        let path = entry?.path();
        let Some((owner, window)) = path
            .file_stem()
            .and_then(|name| name.to_str())
            .and_then(|name| name.split_once('-'))
        else {
            continue;
        };
        if path.extension().is_none_or(|ext| ext != "json") || owner.parse() != Ok(pid) {
            continue;
        }
        let result = (|| -> Result<Option<RestartWindow>> {
            let file = std::fs::File::open(&path)?;
            // Check the owner's generation, not how long the window has been idle.
            if file.metadata()?.modified()? < start {
                return Ok(None);
            }
            let saved: RestartWindow = serde_json::from_reader(file)?;
            anyhow::ensure!(saved.pid == pid && window.parse() == Ok(saved.window));
            anyhow::ensure!(
                saved.snapshot["format_version"]
                    .as_u64()
                    .is_some_and(|version| SNAPSHOT_FORMATS_RESTARTABLE.contains(&version))
            );
            let tabs = saved.snapshot["slots"].as_array().context("missing tabs")?;
            anyhow::ensure!(saved.snapshot["active"].is_u64());
            anyhow::ensure!(tabs.iter().all(|tab| {
                tab["panel"]["session_id"].is_string() && tab["panel"]["draft"].is_object()
            }));
            Ok(Some(saved))
        })();
        let Some(saved) = result.map_err(|_| anyhow::anyhow!("{}", missing()))? else {
            continue;
        };
        anyhow::ensure!(
            windows.insert(saved.window, saved).is_none(),
            "{}",
            missing()
        );
    }
    anyhow::ensure!(!windows.is_empty(), "{}", missing());
    Ok(windows.into_values().collect())
}

pub(super) fn stage_windows(
    app: &Path,
    handoff: &Path,
) -> Result<Vec<(u32, std::time::SystemTime)>> {
    let mut pids = desktop_owned_pids(&process_table()?, app, std::process::id());
    pids.sort_unstable();
    if pids.is_empty() {
        return Ok(Vec::new());
    }
    let mut windows = Vec::new();
    let mut owners = Vec::new();
    for &pid in &pids {
        let start = started_at(pid)?;
        let environment = process_environment(pid).with_context(|| {
            format!("cannot inspect Desktop PID {pid}; leaving Desktop running")
        })?;
        let profile: BTreeMap<_, _> = environment
            .iter()
            .filter_map(|entry| entry.split_once('='))
            .filter(|(key, _)| PROFILE_ENV.contains(key))
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect();
        let captured = read_restart_windows(&restart_dir(&environment)?, pid, start)?;
        windows.extend(captured.into_iter().map(|mut window| {
            window.process_env = profile.clone();
            window
        }));
        owners.push((pid, start));
    }
    std::fs::create_dir_all(handoff.parent().context("invalid Desktop handoff path")?)?;
    for (index, window) in windows.iter().enumerate() {
        super::rollout_fs::save_at(&restore_file(handoff, index), &window.snapshot)?;
    }
    super::rollout_fs::save_at(handoff, &windows)?;
    Ok(owners)
}

pub(super) async fn quit(app: &Path, owners: &[(u32, std::time::SystemTime)]) -> Result<()> {
    let mut current = desktop_owned_pids(&process_table()?, app, std::process::id());
    current.sort_unstable();
    anyhow::ensure!(
        current == owners.iter().map(|(pid, _)| *pid).collect::<Vec<_>>(),
        "Desktop processes changed before quit; leaving Desktop running"
    );
    for &(pid, start) in owners {
        anyhow::ensure!(
            started_at(pid)? == start,
            "Desktop PID {pid} changed before quit"
        );
    }
    for &(pid, _) in owners {
        #[cfg(unix)]
        if unsafe { libc::kill(pid as i32, libc::SIGTERM) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(error.into());
            }
        }
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while is_running(app)? {
        if tokio::time::Instant::now() >= deadline {
            bail!("Desktop processes did not stop for {}", app.display());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

pub(super) async fn launch(app: &Path, handoff: &Path) -> Result<()> {
    if let Some(windows) = crate::rollout_journal::load_json::<Vec<RestartWindow>>(handoff)? {
        return launch_windows(app, handoff, windows).await;
    }
    if is_running(app)? {
        return Ok(());
    }
    let command = launch_command(app);
    if app == Path::new("/Applications/Jcode.app") {
        // `open` returns once launch services accepted the app.
        let status = tokio::process::Command::from(command).status().await?;
        if !status.success() {
            bail!("Desktop launch failed: {status}");
        }
    } else {
        // The Desktop binary itself runs until quit; do not wait for it.
        spawn_desktop(command)?;
    }
    Ok(())
}

fn restore_file(handoff: &Path, index: usize) -> PathBuf {
    handoff.with_extension(format!("window-{index}.json"))
}

async fn launch_windows(app: &Path, handoff: &Path, windows: Vec<RestartWindow>) -> Result<()> {
    let reset = !is_running(app)?;
    for (index, window) in windows.into_iter().enumerate() {
        let state = restore_file(handoff, index);
        if !state.try_exists()? {
            if !reset {
                // A previous launch already consumed this window's staged copy.
                continue;
            }
            super::rollout_fs::save_at(&state, &window.snapshot)?;
        }
        let mut command = direct_launch_command(app);
        command.args(window.args.iter().filter_map(|arg| match arg.as_str() {
            "--single-panel" | "--no-sidebar" | "--workspace" => Some(arg.as_str()),
            "--resume" => Some("--single-panel"),
            _ => None,
        }));
        for key in PROFILE_ENV {
            if let Some(value) = window.process_env.get(*key) {
                command.env(key, value);
            } else {
                command.env_remove(key);
            }
        }
        command.envs(
            window
                .env
                .iter()
                .filter(|(key, _)| {
                    matches!(
                        key.as_str(),
                        "JCODE_DESKTOP_WORKING_DIR" | "JCODE_DESKTOP_STATE"
                    )
                })
                .map(|(key, value)| (key, value)),
        );
        command.arg(format!("--restore-state={}", state.display()));
        spawn_desktop(command)?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while state.try_exists()? {
            if tokio::time::Instant::now() >= deadline {
                bail!(
                    "Desktop did not restore window {}; saved handoff retained",
                    index + 1
                );
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    Ok(())
}

fn spawn_desktop(command: Command) -> Result<()> {
    let mut child = tokio::process::Command::from(command).spawn()?;
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    Ok(())
}

/// The daemon's own runtime pin must not reach Desktop: `open` passes the
/// caller's environment to the app, Desktop passes it to its bundled
/// `jcode api-bridge`, and that bridge refuses to start because its image is
/// not the daemon's pinned binary. The rollout then saw no bundle bridge,
/// failed verification and rolled back.
fn launch_command(app: &Path) -> Command {
    let mut command = if app == Path::new("/Applications/Jcode.app") {
        let mut open = Command::new("open");
        open.arg(app);
        open
    } else {
        // An overridden Applications path never invokes global launch services.
        return direct_launch_command(app);
    };
    clear_runtime_pin(&mut command);
    command
}

fn direct_launch_command(app: &Path) -> Command {
    let mut command = Command::new(app.join("Contents/MacOS/jcode-desktop"));
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    clear_runtime_pin(&mut command);
    command
}

fn clear_runtime_pin(command: &mut Command) {
    command
        .env_remove(jcode_build_support::runtime_generation::TARGET_ENV)
        .env_remove(jcode_build_support::runtime_generation::RELOAD_ID_ENV)
        .env_remove(jcode_build_support::runtime_generation::GENERATION_ENV);
}

#[path = "rollout_desktop/verification.rs"]
mod verification;
pub(super) use verification::{validate_bundle_replacement, verify};

fn same_path(a: &Path, b: &Path) -> bool {
    // Failed resolution must never prove that a foreign executable is owned.
    a == b
        || std::fs::canonicalize(a)
            .ok()
            .zip(std::fs::canonicalize(b).ok())
            .is_some_and(|(a, b)| a == b)
}

#[derive(Debug, Clone)]
struct BridgeProcess {
    pid: u32,
    parent_pid: u32,
    executable: PathBuf,
    #[cfg(target_os = "macos")]
    start: std::time::SystemTime,
    sockets: Vec<PathBuf>,
    devices: Vec<String>,
}

#[cfg(target_os = "macos")]
impl BridgeProcess {
    fn is_live(&self) -> Result<bool> {
        self.is_live_with(
            || {
                if unsafe { libc::kill(self.pid as libc::pid_t, 0) } == 0 {
                    return Ok(true);
                }
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::ESRCH) {
                    Ok(false)
                } else {
                    Err(error.into())
                }
            },
            || (started_at(self.pid), executable_of(self.pid)),
            std::thread::sleep,
        )
    }

    fn is_live_with(
        &self,
        mut exists: impl FnMut() -> Result<bool>,
        mut identity: impl FnMut() -> (Result<std::time::SystemTime>, Option<PathBuf>),
        mut wait: impl FnMut(Duration),
    ) -> Result<bool> {
        for attempt in 0..=5 {
            if !exists()? {
                return Ok(false);
            }
            let (start, executable) = identity();
            anyhow::ensure!(
                start.as_ref().map_or(true, |start| *start == self.start)
                    && executable
                        .as_ref()
                        .is_none_or(|path| same_path(path, &self.executable)),
                "bridge process {} identity changed since discovery",
                self.pid
            );
            match (start, executable) {
                (Ok(_), Some(_)) => return Ok(true),
                (start, executable) if attempt == 5 => {
                    if !exists()? {
                        return Ok(false);
                    }
                    start?;
                    let _ = executable;
                    bail!("cannot inspect bridge {} executable", self.pid);
                }
                _ => wait(Duration::from_millis(100)),
            }
        }
        unreachable!()
    }
}

#[derive(Default)]
struct UnixSockets {
    paths: Vec<PathBuf>,
    devices: Vec<String>,
    peers: Vec<String>,
    descriptors: usize,
}

fn parse_unix_sockets(listing: &str) -> UnixSockets {
    let mut sockets = UnixSockets::default();
    for line in listing.lines() {
        if line.starts_with('f') {
            sockets.descriptors += 1;
        } else if let Some(device) = line.strip_prefix('d') {
            sockets.devices.push(device.to_owned());
        } else if let Some(name) = line.strip_prefix('n') {
            if let Some(peer) = name.strip_prefix("->") {
                sockets.peers.push(peer.to_owned());
            } else if Path::new(name).is_absolute() {
                sockets.paths.push(PathBuf::from(name));
            }
        }
    }
    sockets
}

fn unix_sockets(pid: u32) -> Result<UnixSockets> {
    let listing =
        output(Command::new("lsof").args(["-nP", "-a", "-p", &pid.to_string(), "-U", "-Ffdn"]))?;
    Ok(parse_unix_sockets(&listing))
}

#[cfg(target_os = "macos")]
fn only_listener(sockets: &UnixSockets, socket: &Path) -> bool {
    sockets.descriptors == 1
        && sockets.peers.is_empty()
        && sockets.paths.len() == 1
        && same_path(&sockets.paths[0], socket)
        && sockets.devices.len() == sockets.descriptors
        && sockets.paths.len() + sockets.peers.len() == sockets.descriptors
}

fn desktop_bridge_process<'a>(
    peers: &[String],
    bridges: &'a [BridgeProcess],
    target: &Path,
) -> Result<Option<&'a BridgeProcess>> {
    let mut matching = None;
    for bridge in bridges {
        if !bridge.devices.iter().any(|device| peers.contains(device)) {
            continue;
        }
        if !same_path(&bridge.executable, target) {
            bail!(
                "Desktop is connected to foreign bridge {} ({}); inspect clients with `lsof -nP -a -p {} -U`",
                bridge.pid,
                bridge.executable.display(),
                bridge.pid
            );
        }
        matching = Some(bridge);
    }
    Ok(matching)
}

fn desktop_uses_bundle_bridge(
    app: &Path,
    home: &Path,
    runtime: &Path,
    socket: &Path,
) -> Result<bool> {
    let target = app.join("Contents/MacOS/jcode");
    let desktop = app.join("Contents/MacOS/jcode-desktop");
    let bridges = user_bridge_processes(home, runtime)?;
    let mut desktops = Vec::new();
    for (pid, _, executable) in process_table()? {
        if !same_path(&executable, &desktop) || !process_has_user_environment(pid, home, runtime)? {
            continue;
        }
        let sockets = match unix_sockets(pid) {
            Ok(sockets) => sockets,
            Err(_) if !process_exists(pid) => continue,
            Err(error) => {
                return Err(error.context(format!("cannot inspect Desktop {pid} Unix sockets")));
            }
        };
        desktops.push(sockets);
    }
    verify_desktop_connections(&desktops, &bridges, &target, socket)
}

fn verify_desktop_connections(
    desktops: &[UnixSockets],
    bridges: &[BridgeProcess],
    target: &Path,
    socket: &Path,
) -> Result<bool> {
    let mut all_connected = true;
    for sockets in desktops {
        let bridge = desktop_bridge_process(&sockets.peers, bridges, target)?;
        all_connected &=
            bridge.is_some_and(|bridge| bridge.sockets.iter().any(|path| same_path(path, socket)));
    }
    let foreign_remains = bridges
        .iter()
        .any(|bridge| !same_path(&bridge.executable, target));
    Ok(!desktops.is_empty() && all_connected && !foreign_remains)
}

/// A running Desktop the rollout does not own, with its Unix socket endpoints.
#[cfg(target_os = "macos")]
struct DesktopClient {
    pid: u32,
    executable: PathBuf,
    sockets: UnixSockets,
}

/// Refuse a rollout while a Desktop other than the installed one is a client
/// of a bridge in the rollout census. The swap retires every such bridge, and
/// a retiring bridge drains until its clients leave: it cannot exit while that
/// Desktop holds its streams, and cutting them would break a Desktop the
/// rollout neither quits nor relaunches.
#[cfg(target_os = "macos")]
fn refuse_foreign_desktop_clients(
    desktops: &[DesktopClient],
    bridges: &[BridgeProcess],
    app: &Path,
) -> Result<()> {
    let installed = app.join("Contents/MacOS/jcode-desktop");
    for desktop in desktops {
        if same_path(&desktop.executable, &installed) {
            continue;
        }
        let Some(bridge) = bridges.iter().find(|bridge| {
            bridge
                .devices
                .iter()
                .any(|device| desktop.sockets.peers.contains(device))
        }) else {
            continue;
        };
        bail!(
            "Desktop {} ({}) is not {} and is connected to bridge {} ({}), which this rollout must retire; quit that Desktop and retry",
            desktop.pid,
            desktop.executable.display(),
            installed.display(),
            bridge.pid,
            bridge.executable.display()
        );
    }
    Ok(())
}

/// Preflight for a Desktop rollout: runs before `exec` and before the
/// installed Desktop is quit, so a refusal leaves the owner's Desktop alone.
#[cfg(target_os = "macos")]
pub(super) fn refuse_foreign_desktops(app: &Path) -> Result<()> {
    let (home, runtime) = bridge_context(app)?;
    let bridges = user_bridge_processes(&home, &runtime)?;
    if bridges.is_empty() {
        return Ok(());
    }
    let mut desktops = Vec::new();
    for (pid, _, executable) in process_table()? {
        if executable
            .file_name()
            .is_none_or(|name| name != "jcode-desktop")
        {
            continue;
        }
        let sockets = match unix_sockets(pid) {
            Ok(sockets) => sockets,
            Err(_) if !process_exists(pid) => continue,
            Err(error) => {
                return Err(error.context(format!("cannot inspect Desktop {pid} Unix sockets")));
            }
        };
        desktops.push(DesktopClient {
            pid,
            executable,
            sockets,
        });
    }
    refuse_foreign_desktop_clients(&desktops, &bridges, app)
}

#[cfg(not(target_os = "macos"))]
pub(super) fn refuse_foreign_desktops(_app: &Path) -> Result<()> {
    Ok(())
}

/// Census rounds before a reappearing foreign bridge blocks the rollout.
const RETIREMENT_ROUNDS: usize = 3;

/// Retire foreign bridges until a fresh census finds none. A client can spawn
/// a successor on a retired bridge's path, so one pass is not proof.
fn retire_until_settled(
    mut census: impl FnMut() -> Result<Vec<BridgeProcess>>,
    target: &Path,
    mut retire: impl FnMut(&BridgeProcess) -> Result<()>,
) -> Result<()> {
    for _ in 0..RETIREMENT_ROUNDS {
        let processes = census()?;
        if processes
            .iter()
            .all(|process| same_path(&process.executable, target))
        {
            return Ok(());
        }
        retire_foreign_bridges(&processes, target, &mut retire)?;
    }
    if let Some(process) = census()?
        .into_iter()
        .find(|process| !same_path(&process.executable, target))
    {
        bail!(
            "foreign bridge {} ({}) reappeared after {RETIREMENT_ROUNDS} retirements; inspect clients with `lsof -nP -a -p {} -U`",
            process.pid,
            process.executable.display(),
            process.pid
        );
    }
    Ok(())
}

fn retire_foreign_bridges(
    processes: &[BridgeProcess],
    target: &Path,
    mut retire: impl FnMut(&BridgeProcess) -> Result<()>,
) -> Result<()> {
    for process in processes {
        if !same_path(&process.executable, target) {
            retire(process)?;
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
trait BridgeRetirement {
    fn request(&mut self) -> jcode_sdk::Result<()>;
    fn alive(&mut self) -> Result<bool>;
    fn no_clients(&mut self) -> Result<bool>;
    fn signal(&mut self, signal: i32) -> Result<()>;
    fn wait(&mut self, duration: Duration);
}

#[cfg(target_os = "macos")]
fn wait_for_bridge_exit(ops: &mut impl BridgeRetirement) -> Result<bool> {
    for _ in 0..50 {
        if !ops.alive()? {
            return Ok(true);
        }
        ops.wait(Duration::from_millis(100));
    }
    Ok(!ops.alive()?)
}

/// Re-reads of an inconclusive bridge inspection before it blocks the rollout.
#[cfg(target_os = "macos")]
const INSPECTION_ATTEMPTS: usize = 5;

/// A draining bridge withdraws its listener and a client may bind a successor
/// on the same path, so an inconclusive inspection is re-read, not fatal.
#[cfg(target_os = "macos")]
fn confirm_idle_bridge(ops: &mut impl BridgeRetirement, blocked: &str) -> Result<bool> {
    for attempt in 1.. {
        let inspection = ops.no_clients();
        if !ops.alive()? {
            return Ok(false);
        }
        match inspection {
            Ok(idle) => {
                anyhow::ensure!(idle, "{blocked}");
                return Ok(true);
            }
            Err(error) if attempt == INSPECTION_ATTEMPTS => return Err(error),
            Err(_) => ops.wait(Duration::from_millis(200)),
        }
    }
    unreachable!()
}

#[cfg(target_os = "macos")]
fn retire_with_fallback(process: &BridgeProcess, ops: &mut impl BridgeRetirement) -> Result<()> {
    let result = (|| -> Result<()> {
        if !ops.alive()? {
            return Ok(());
        }
        match ops.request() {
            Ok(())
            | Err(jcode_sdk::Error {
                kind: jcode_sdk::ErrorKind::Timeout,
                ..
            }) => {
                if wait_for_bridge_exit(ops)? {
                    return Ok(());
                }
            }
            Err(error) if error.kind == jcode_sdk::ErrorKind::UnsupportedCapability => {}
            Err(error)
                if matches!(
                    error.kind,
                    jcode_sdk::ErrorKind::Transport | jcode_sdk::ErrorKind::HandshakeFailed
                ) =>
            {
                // A draining bridge can unlink its listener before exiting, and a
                // client can then bind a successor on the same path (the peer
                // check fails). Neither proves the PID is gone or safe to signal.
                if wait_for_bridge_exit(ops)? {
                    return Ok(());
                }
                return Err(error.into());
            }
            Err(error) => return Err(error.into()),
        }
        if !ops.alive()? {
            return Ok(());
        }
        if !confirm_idle_bridge(
            ops,
            "bridge has clients or socket inspection is inconclusive",
        )? {
            return Ok(());
        }
        ops.wait(Duration::from_secs(1));
        if !ops.alive()? {
            return Ok(());
        }
        if !confirm_idle_bridge(
            ops,
            "bridge gained clients or socket inspection is inconclusive",
        )? {
            return Ok(());
        }
        ops.signal(libc::SIGTERM)?;
        for _ in 0..50 {
            if !ops.alive()? {
                return Ok(());
            }
            ops.wait(Duration::from_millis(100));
        }
        if !ops.alive()? {
            return Ok(());
        }
        if !confirm_idle_bridge(
            ops,
            "bridge has clients or socket inspection is inconclusive after SIGTERM",
        )? {
            return Ok(());
        }
        ops.signal(libc::SIGKILL)?;
        for _ in 0..50 {
            if !ops.alive()? {
                return Ok(());
            }
            ops.wait(Duration::from_millis(100));
        }
        bail!("bridge did not exit after SIGKILL")
    })();
    result.with_context(|| {
        format!(
            "foreign bridge {} ({}); inspect clients with `lsof -nP -a -p {} -U`",
            process.pid,
            process.executable.display(),
            process.pid
        )
    })
}

#[cfg(target_os = "macos")]
struct SystemBridgeRetirement<'a> {
    process: &'a BridgeProcess,
    socket: &'a Path,
}

#[cfg(target_os = "macos")]
impl BridgeRetirement for SystemBridgeRetirement<'_> {
    fn request(&mut self) -> jcode_sdk::Result<()> {
        jcode_sdk::bundle_bridge::retire_bridge_if_pid(
            self.socket,
            self.process.pid,
            Duration::from_secs(1),
        )
    }
    fn alive(&mut self) -> Result<bool> {
        self.process.is_live()
    }
    fn no_clients(&mut self) -> Result<bool> {
        if !self.alive()? {
            bail!("bridge exited during inspection");
        }
        let listening = listens_on(self.socket, self.process.pid)?;
        let sockets = unix_sockets(self.process.pid)?;
        Ok(if listening {
            only_listener(&sockets, self.socket)
        } else {
            // A withdrawn bridge only drains clients: idle means no sockets.
            sockets.descriptors == 0
        })
    }
    fn signal(&mut self, signal: i32) -> Result<()> {
        if !self.alive()? {
            return Ok(());
        }
        if unsafe { libc::kill(self.process.pid as i32, signal) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(error.into());
            }
        }
        Ok(())
    }
    fn wait(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// Whether `pid` still serves `socket`. Retirement unlinks the listener before
/// draining, and a client may then bind a successor on the same path: both
/// mean this PID withdrew, not that its state is unknown.
#[cfg(target_os = "macos")]
fn listens_on(socket: &Path, pid: u32) -> Result<bool> {
    match std::os::unix::net::UnixStream::connect(socket) {
        Ok(peer) => match jcode_build_support::runtime_generation::socket_peer_pid(&peer) {
            Some(peer) => Ok(peer == pid),
            None => bail!("cannot identify bridge listener peer {}", socket.display()),
        },
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(false)
        }
        Err(error) => {
            Err(error).with_context(|| format!("connect to bridge listener {}", socket.display()))
        }
    }
}

fn user_bridge_processes(home: &Path, runtime: &Path) -> Result<Vec<BridgeProcess>> {
    #[cfg(target_os = "macos")]
    let shared_state = crate::storage::jcode_dir()?;
    user_bridge_processes_with_state(
        home,
        runtime,
        #[cfg(target_os = "macos")]
        &shared_state,
    )
}

fn user_bridge_processes_with_state(
    home: &Path,
    runtime: &Path,
    #[cfg(target_os = "macos")] shared_state: &Path,
) -> Result<Vec<BridgeProcess>> {
    let listing = output(Command::new("ps").args(["-ww", "-Ao", "uid=,pid=,ppid=,command="]))?;
    #[cfg(unix)]
    let uid = unsafe { libc::geteuid() };
    #[cfg(not(unix))]
    let uid = 0;
    bridges_from_listing(&listing, uid, std::process::id(), |pid, parent_pid| {
        #[cfg(target_os = "macos")]
        let start = match started_at(pid) {
            Ok(start) => start,
            Err(_) if !process_exists(pid) => return Ok(None),
            Err(error) => return Err(error),
        };
        if !process_has_user_environment(pid, home, runtime)? {
            return Ok(None);
        }
        let executable = match executable_of(pid) {
            Some(executable) => executable,
            None if !process_exists(pid) => return Ok(None),
            None => bail!("cannot inspect bridge {pid} executable"),
        };
        let observed = match unix_sockets(pid) {
            Ok(observed) => observed,
            Err(_) if !process_exists(pid) => return Ok(None),
            Err(error) => {
                return Err(error.context(format!(
                    "cannot inspect bridge {pid} ({}); inspect clients with `lsof -nP -a -p {pid} -U`",
                    executable.display()
                )));
            }
        };
        #[cfg(target_os = "macos")]
        let complete = observed.devices.len() == observed.descriptors
            && observed.paths.len() + observed.peers.len() == observed.descriptors;
        let mut sockets = observed.paths;
        sockets.sort();
        sockets.dedup();
        let bridge = BridgeProcess {
            pid,
            parent_pid,
            executable,
            #[cfg(target_os = "macos")]
            start,
            sockets,
            devices: observed.devices,
        };
        #[cfg(target_os = "macos")]
        {
            let private_seat = complete && private_seat_bridge(&bridge, shared_state);
            if !bridge.is_live()? || private_seat {
                return Ok(None);
            }
        }
        Ok(Some(bridge))
    })
}

#[cfg(target_os = "macos")]
fn private_seat_bridge(bridge: &BridgeProcess, shared_state: &Path) -> bool {
    // Desktop starts standalone private OpenRig bridges on a dedicated endpoint.
    // A different JCODE_HOME alone never exempts a shared listener.
    let [socket] = bridge.sockets.as_slice() else {
        return false;
    };
    bridge
        .executable
        .file_name()
        .is_some_and(|name| name == "jcode-harness-api-bridge")
        && socket.file_name().is_some_and(|name| name == "api.sock")
        && socket
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("jc-seat-"))
        && process_environment(bridge.pid)
            .and_then(|env| {
                env.into_iter()
                    .find_map(|entry| entry.strip_prefix("JCODE_HOME=").map(PathBuf::from))
            })
            .filter(|path| path.is_absolute())
            .and_then(|path| path.canonicalize().ok())
            .zip(shared_state.canonicalize().ok())
            .is_some_and(|(private, shared)| private != shared)
}

fn bridges_from_listing(
    listing: &str,
    owner_uid: u32,
    owner_pid: u32,
    mut inspect: impl FnMut(u32, u32) -> Result<Option<BridgeProcess>>,
) -> Result<Vec<BridgeProcess>> {
    let mut processes = Vec::new();
    for line in listing.lines() {
        let mut parts = line.split_whitespace();
        let uid: u32 = parts
            .next()
            .context("bridge row missing uid")?
            .parse()
            .context("invalid bridge uid")?;
        let pid = parts
            .next()
            .context("bridge row missing pid")?
            .parse()
            .context("invalid bridge pid")?;
        let parent_pid = parts
            .next()
            .context("bridge row missing parent pid")?
            .parse()
            .context("invalid bridge parent pid")?;
        if uid != owner_uid {
            continue;
        }
        if pid == owner_pid
            || !parts.any(|arg| {
                arg == "api-bridge"
                    || arg == "jcode-harness-api-bridge"
                    || arg.ends_with("/jcode-harness-api-bridge")
            })
        {
            continue;
        }
        if let Some(process) = inspect(pid, parent_pid)? {
            processes.push(process);
        }
    }
    Ok(processes)
}

fn bridge_context(app: &Path) -> Result<(PathBuf, PathBuf)> {
    if app != Path::new("/Applications/Jcode.app") {
        Ok((
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .context("no isolated HOME")?,
            crate::storage::runtime_dir(),
        ))
    } else {
        Ok((system_user_home()?, user_runtime_dir()?))
    }
}

pub(super) async fn retire_stale_bridges(app: &Path, target_app: &Path) -> Result<()> {
    let app = app.to_path_buf();
    let target = target_app.join("Contents/MacOS/jcode");
    tokio::task::spawn_blocking(move || {
        let (home, runtime) = bridge_context(&app)?;
        retire_until_settled(
            || user_bridge_processes(&home, &runtime),
            &target,
            |process| {
                crate::logging::info(&format!(
                    "rollout: retiring foreign bridge {} (parent {})",
                    process.pid, process.parent_pid
                ));
                let context = || {
                    format!(
                        "foreign bridge {} ({}); inspect clients with `lsof -nP -a -p {} -U`",
                        process.pid,
                        process.executable.display(),
                        process.pid
                    )
                };
                let [socket] = process.sockets.as_slice() else {
                    bail!("{}: cannot identify a single listener", context());
                };
                #[cfg(target_os = "macos")]
                {
                    retire_with_fallback(process, &mut SystemBridgeRetirement { process, socket })
                }
                #[cfg(not(target_os = "macos"))]
                {
                    let _ = socket;
                    bail!(
                        "{}: safe client detection is unavailable on this platform",
                        context()
                    )
                }
            },
        )
    })
    .await?
}

// Missing, unreadable, or non-UTF-8 ownership fields fail closed below. Other
// unrecognised environment entries are irrelevant to ownership.
fn process_has_user_environment(pid: u32, home: &Path, runtime: &Path) -> Result<bool> {
    process_has_user_environment_with(pid, home, runtime, process_environment, process_exists)
}

/// A process listed by `ps` can exit before its environment is read: an old
/// Desktop's bridge does exactly that while a rollout quits it. A process
/// that is gone owns nothing, so only a live process with an unreadable
/// environment fails closed.
fn process_has_user_environment_with(
    pid: u32,
    home: &Path,
    runtime: &Path,
    read_environment: impl Fn(u32) -> Option<Vec<String>>,
    exists: impl Fn(u32) -> bool,
) -> Result<bool> {
    let Some(environment) = read_environment(pid) else {
        if !exists(pid) {
            return Ok(false);
        }
        bail!("cannot inspect process {pid} environment");
    };
    let process_home = environment
        .iter()
        .find_map(|entry| entry.strip_prefix("HOME="))
        .with_context(|| format!("cannot determine process {pid} home directory"))?;
    let explicit = |key: &str| {
        let prefix = format!("{key}=");
        environment
            .iter()
            .find_map(|entry| entry.strip_prefix(&prefix))
            .map(PathBuf::from)
    };
    // Same rule as `storage::runtime_dir`: explicit overrides first; on macOS
    // the per-user Darwin temp dir, never `$TMPDIR` (jcode points TMPDIR of
    // the processes it spawns, including a Desktop started by a rollout, at a
    // scratch dir, and that Desktop still serves the user's runtime).
    let runtime_value = explicit("JCODE_RUNTIME_DIR")
        .or_else(|| explicit("XDG_RUNTIME_DIR"))
        .or_else(|| default_runtime_dir(|| explicit("TMPDIR")));
    if !same_path(Path::new(process_home), home) {
        return Ok(false);
    }
    let runtime_value = runtime_value
        .with_context(|| format!("cannot determine process {pid} runtime directory"))?;
    Ok(same_path(&runtime_value, runtime))
}

/// The runtime dir a process without explicit overrides uses: on macOS the
/// user's Darwin temp dir (the same for every process of the user), elsewhere
/// its `$TMPDIR`.
fn default_runtime_dir(tmpdir: impl FnOnce() -> Option<PathBuf>) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        user_runtime_dir().ok().or_else(tmpdir)
    }
    #[cfg(not(target_os = "macos"))]
    {
        tmpdir()
    }
}

#[cfg(unix)]
fn process_exists(pid: u32) -> bool {
    // EPERM still means the pid exists (owned by someone else).
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(not(unix))]
fn process_exists(_pid: u32) -> bool {
    true
}

#[cfg(target_os = "macos")]
fn process_environment(pid: u32) -> Option<Vec<String>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    let mut size: libc::size_t = 0;
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
        || size < 4
    {
        return None;
    }
    let mut bytes = vec![0u8; size];
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            bytes.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    bytes.truncate(size);
    let argc = i32::from_ne_bytes(bytes.get(..4)?.try_into().ok()?);
    if argc < 0 {
        return None;
    }
    let mut offset = 4 + bytes.get(4..)?.iter().position(|b| *b == 0)? + 1;
    while bytes.get(offset) == Some(&0) {
        offset += 1;
    }
    for _ in 0..argc {
        offset += bytes.get(offset..)?.iter().position(|b| *b == 0)? + 1;
    }
    Some(
        bytes
            .get(offset..)?
            .split(|b| *b == 0)
            .filter_map(|entry| std::str::from_utf8(entry).ok().map(str::to_owned))
            .collect(),
    )
}

#[cfg(not(target_os = "macos"))]
fn process_environment(pid: u32) -> Option<Vec<String>> {
    let bytes = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    Some(
        bytes
            .split(|b| *b == 0)
            .filter_map(|entry| std::str::from_utf8(entry).ok().map(str::to_owned))
            .collect(),
    )
}

#[cfg(unix)]
fn system_user_home() -> Result<PathBuf> {
    use std::ffi::CStr;
    use std::os::unix::ffi::OsStrExt;
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buffer = vec![0u8; 65536];
    let mut result = std::ptr::null_mut();
    let rc = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            &mut pwd,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut result,
        )
    };
    if rc != 0 || result.is_null() || pwd.pw_dir.is_null() {
        bail!("cannot determine user's home directory");
    }
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(
        unsafe { CStr::from_ptr(pwd.pw_dir) }.to_bytes(),
    )))
}

#[cfg(not(unix))]
fn system_user_home() -> Result<PathBuf> {
    dirs::home_dir().context("no home directory")
}

fn user_runtime_dir() -> Result<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let len = unsafe { libc::confstr(libc::_CS_DARWIN_USER_TEMP_DIR, std::ptr::null_mut(), 0) };
        if len == 0 {
            bail!("cannot determine macOS user runtime directory");
        }
        let mut buf = vec![0u8; len];
        let written = unsafe {
            libc::confstr(
                libc::_CS_DARWIN_USER_TEMP_DIR,
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        if written == 0 || written > buf.len() {
            bail!("cannot read macOS user runtime directory");
        }
        use std::os::unix::ffi::OsStringExt;
        buf.truncate(written - 1);
        Ok(PathBuf::from(std::ffi::OsString::from_vec(buf)))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(crate::storage::runtime_dir())
    }
}

fn output(command: &mut Command) -> Result<String> {
    let result = command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .with_context(|| format!("failed to start {command:?}"))?;
    if !result.status.success() {
        bail!("{command:?} exited with {}", result.status);
    }
    Ok(String::from_utf8_lossy(&result.stdout).into_owned())
}

/// The executable a process runs, from the kernel rather than its argv.
#[cfg(target_os = "macos")]
fn executable_of(pid: u32) -> Option<PathBuf> {
    let mut buffer = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let length = unsafe {
        libc::proc_pidpath(
            pid as libc::c_int,
            buffer.as_mut_ptr().cast(),
            buffer.len() as u32,
        )
    };
    if length <= 0 {
        return None;
    }
    buffer.truncate(length as usize);
    use std::os::unix::ffi::OsStringExt;
    Some(PathBuf::from(std::ffi::OsString::from_vec(buffer)))
}

#[cfg(not(target_os = "macos"))]
fn executable_of(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

#[cfg(all(test, target_os = "macos"))]
#[path = "rollout_desktop_tests.rs"]
mod tests;
