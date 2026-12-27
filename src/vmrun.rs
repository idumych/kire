//! Running Linux containers in VMs: create, launch QEMU, relay the
//! virtio-serial channels, the ctl protocol, exec, stop. See
//! docs/linux-vm-design.md.

use anyhow::{bail, Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, IsTerminal, Read, Seek, SeekFrom, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::container::{self, ContainerState, CreateOptions, MountSpec};
use crate::store::{ImageRecord, Store};
use crate::util;
use crate::vm::{self, Arch, Drive, PortMap, VmSettings};

const SPEC_KEY: &str = "kire.vm";

// ======================================================================
// create
// ======================================================================

/// Create a Linux container: a qcow2 disk backed by the image's disk, and
/// config.json with the process and VM settings.
pub fn create(
    store: &Store,
    image: &ImageRecord,
    options: &CreateOptions,
    id: &str,
    name: &str,
    dir: &Path,
) -> Result<ContainerState> {
    let arch = vm::linux_image_arch(&image.config)?;
    let settings_in = &options.vm;
    let network = settings_in.network.clone().unwrap_or_else(|| "user".into());
    if network != "user" && network != "none" {
        bail!("--network must be user or none for Linux containers, not {network}");
    }
    let ports = settings_in
        .publish
        .iter()
        .map(|value| vm::parse_publish(value))
        .collect::<Result<Vec<_>>>()?;
    if network == "none" && !ports.is_empty() {
        bail!("-p needs a network; it can't be used with --network none");
    }
    let memory_mb = match &settings_in.memory {
        Some(value) => vm::parse_memory(value)?,
        None => vm::DEFAULT_MEMORY_MB,
    };
    let cpus = settings_in.cpus.unwrap_or(vm::DEFAULT_CPUS);
    if cpus == 0 || cpus > 64 {
        bail!("--cpus must be between 1 and 64");
    }
    let image_disk = ensure_image_disk(store, image)?;
    let _ = arch;
    fs::create_dir_all(dir.join("logs"))?;
    vm::create_qcow2(
        &dir.join("disk.qcow2"),
        vm::IMAGE_DISK_SIZE,
        Some(&image_disk),
    )?;

    let image_cfg = &image.config.config;
    let hostname = id[..id.len().min(12)].to_string();
    let mut env = container::merge_env(&image_cfg.env, &options.env);
    let defaults = [
        (
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        ),
        ("HOSTNAME", hostname.as_str()),
    ];
    for (key, value) in defaults {
        if !env.iter().any(|(existing, _)| existing == key) {
            env.push((key.to_string(), value.to_string()));
        }
    }
    if settings_in.tty && !env.iter().any(|(key, _)| key == "TERM") {
        env.push(("TERM".into(), "xterm".into()));
    }
    env.sort();
    let argv = container::resolve_argv(
        &image.config,
        &options.user_args,
        options.entrypoint.as_deref(),
    )?;
    let cwd = options
        .workdir
        .clone()
        .or_else(|| Some(image_cfg.working_dir.clone()).filter(|w| !w.is_empty()))
        .unwrap_or_else(|| "/".into());
    if !cwd.starts_with('/') {
        bail!("working directory must be absolute: {cwd}");
    }
    let user = options
        .user
        .clone()
        .unwrap_or_else(|| image_cfg.user.clone());
    let settings = VmSettings {
        memory_mb,
        cpus,
        network,
        ports,
        tty: settings_in.tty,
        interactive: settings_in.interactive,
        user: user.clone(),
        hostname: hostname.clone(),
    };
    let env_vec: Vec<String> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
    let spec = json!({
        "ociVersion": "1.0.2",
        "process": {
            "terminal": settings.tty,
            "user": {"username": user},
            "args": argv,
            "env": env_vec,
            "cwd": cwd,
        },
        "hostname": hostname,
        "mounts": options.mounts.iter().map(|m| json!({
            "destination": m.target, "type": "copy", "source": m.source,
            "options": if m.readonly { json!(["ro"]) } else { json!(["rw"]) },
        })).collect::<Vec<_>>(),
        "annotations": {
            "org.kire.image": image.digest,
            "org.kire.container": id,
            "org.kire.runtime": vm::RUNTIME_LINUX_VM,
        },
        SPEC_KEY: settings,
    });

    let state = ContainerState {
        id: id.to_string(),
        name: name.to_string(),
        image: image.digest.clone(),
        image_digest: image.digest.clone(),
        created: util::now_rfc3339(),
        created_unix: util::now_unix(),
        status: "created".to_string(),
        pid: 0,
        pgid: 0,
        supervisor_pid: 0,
        exit_code: None,
        started_at: None,
        finished_at: None,
        auto_remove: options.auto_remove,
        mounts: options.mounts.clone(),
        active_mounts: Vec::new(),
        error: None,
        rootfs: String::new(),
        runtime: vm::RUNTIME_LINUX_VM.to_string(),
    };
    util::write_json(&container::config_path(dir), &spec)?;
    container::save_state(dir, &state)?;
    Ok(state)
}

// ======================================================================
// image disks (unpack mode)
// ======================================================================

/// `<store>/images/<hex>/linux.qcow2`, made by an unpack VM the first time.
pub fn ensure_image_disk(store: &Store, image: &ImageRecord) -> Result<PathBuf> {
    let path = vm::image_disk_path(store, &image.digest)?;
    if path.is_file() {
        return Ok(path);
    }
    let arch = vm::linux_image_arch(&image.config)?;
    let mut layers = Vec::new();
    for layer in &image.manifest.layers {
        let blob = store.blob_path(&layer.digest)?;
        if !blob.is_file() {
            bail!("missing layer blob {}; pull the image again", layer.digest);
        }
        layers.push((blob, layer.media_type.clone()));
    }
    eprintln!(
        "kire: preparing the disk for {} ({} layers, once per image)",
        image.short_digest(),
        layers.len()
    );
    let tmp = path.with_file_name(format!("linux.qcow2.tmp-{}", util::random_hex(4)));
    let result = unpack_to_disk(store, arch, &tmp, None, &layers)
        .and_then(|()| fs::rename(&tmp, &path).context("installing the image disk"));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result?;
    Ok(path)
}

/// Unpack mode: make `out` (a new qcow2, optionally backed by `backing`)
/// and apply `layers` (blob path, media type) in order inside a VM.
pub fn unpack_to_disk(
    store: &Store,
    arch: Arch,
    out: &Path,
    backing: Option<&Path>,
    layers: &[(PathBuf, String)],
) -> Result<()> {
    vm::create_qcow2(out, vm::IMAGE_DISK_SIZE, backing)?;
    let mut extra = Vec::new();
    let mut entries = Vec::new();
    for (index, (blob, media_type)) in layers.iter().enumerate() {
        entries.push(json!({"dev": vm::dev_name(index + 2), "media_type": media_type}));
        extra.push(Drive {
            path: blob.clone(),
            format: "raw",
            readonly: true,
        });
    }
    let config = json!({"mode": "unpack", "layers": entries, "mkfs": backing.is_none()});
    let work = TempDir::new(store, "unpack")?;
    let launch = Launch {
        arch,
        memory_mb: vm::DEFAULT_MEMORY_MB,
        cpus: vm::DEFAULT_CPUS,
        vda: Drive {
            path: out.to_path_buf(),
            format: "qcow2",
            readonly: false,
        },
        extra,
        config,
        ports: None,
        work_dir: work.0.clone(),
        run_dir: work.0.join("run"),
    };
    match run_vm(store, &launch, Relay::Quiet, |_| Ok(()))? {
        Outcome::Done => Ok(()),
        Outcome::Error { msg, .. } => bail!("unpacking the image failed: {msg}"),
        Outcome::Exit(code) => bail!("unpacking the image failed (code {code})"),
        Outcome::NoResult(tail) => bail!("the unpack VM exited without a result{tail}"),
    }
}

/// Run one VM in the foreground with the command's stdout/stderr relayed
/// to ours (no stdin), network "user". For `kire build`.
pub fn run_foreground(
    store: &Store,
    arch: Arch,
    config: &Value,
    vda: Drive,
    extra: Vec<Drive>,
) -> Result<i32> {
    let work = TempDir::new(store, "vm")?;
    let launch = Launch {
        arch,
        memory_mb: vm::DEFAULT_MEMORY_MB,
        cpus: vm::DEFAULT_CPUS,
        vda,
        extra,
        config: config.clone(),
        ports: Some(Vec::new()),
        work_dir: work.0.clone(),
        run_dir: work.0.join("run"),
    };
    let relay = Relay::Terminal {
        interactive: false,
        tty: false,
    };
    let build = config.get("mode").and_then(Value::as_str) == Some("build");
    let tracker = Arc::new(Mutex::new(Tracker::default()));
    let outcome = run_vm_tracked(store, &launch, relay, |_| Ok(()), tracker.clone())?;
    let done = tracker.lock().unwrap().done;
    match outcome {
        Outcome::Exit(0) if build && !done => bail!("the build VM did not deliver the layer"),
        Outcome::Exit(code) => Ok(code),
        Outcome::Done => Ok(0),
        Outcome::Error { kind, msg } => {
            eprintln!("kire: {msg}");
            Ok(if kind == "notfound" { 127 } else { 126 })
        }
        Outcome::NoResult(tail) => {
            eprintln!("kire: VM exited without a result{tail}");
            Ok(125)
        }
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(store: &Store, prefix: &str) -> Result<TempDir> {
        store.ensure()?;
        // Keep socket paths short: <store>/tmp/<prefix>-<8 hex>/run/ctl.sock
        let dir = store
            .tmp_dir()
            .join(format!("{prefix}-{}", util::random_hex(4)));
        fs::create_dir_all(&dir)?;
        Ok(TempDir(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// ======================================================================
// container lifecycle
// ======================================================================

fn settings_of(spec: &Value) -> Result<VmSettings> {
    serde_json::from_value(spec.get(SPEC_KEY).cloned().unwrap_or(Value::Null))
        .context("container config has no VM settings")
}

fn process_of(spec: &Value) -> (Vec<String>, Vec<String>, String) {
    let process = spec.get("process");
    let strings = |key: &str| -> Vec<String> {
        process
            .and_then(|p| p.get(key))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    };
    let cwd = process
        .and_then(|p| p.get("cwd"))
        .and_then(Value::as_str)
        .unwrap_or("/")
        .to_string();
    (strings("args"), strings("env"), cwd)
}

fn env_pairs(env: &[String]) -> Vec<(String, String)> {
    env.iter()
        .filter_map(|item| item.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

pub fn run_dir(store: &Store, id: &str) -> PathBuf {
    store.root.join("run").join(id)
}

/// `kire run` without -d: this process is the supervisor.
pub fn start_foreground(
    store: &Store,
    dir: &Path,
    mut state: ContainerState,
) -> Result<ContainerState> {
    let spec = util::read_json::<Value>(&container::config_path(dir))?;
    let settings = settings_of(&spec)?;
    let relay = Relay::Terminal {
        interactive: settings.interactive,
        tty: settings.tty,
    };
    run_container(store, dir, &mut state, relay)?;
    if state.auto_remove {
        let _ = fs::remove_dir_all(dir);
    }
    Ok(state)
}

/// `kire __supervise` for a Linux container (detached runs).
pub fn supervise(store: &Store, dir: &Path, mut state: ContainerState) -> Result<i32> {
    run_container(
        store,
        dir,
        &mut state,
        Relay::Log(dir.join("logs/stdio.log")),
    )?;
    let code = state.exit_code.unwrap_or(0);
    if state.auto_remove {
        let _ = fs::remove_dir_all(dir);
    }
    Ok(code)
}

fn run_container(
    store: &Store,
    dir: &Path,
    state: &mut ContainerState,
    relay: Relay,
) -> Result<()> {
    let result = run_container_inner(store, dir, state, relay);
    let (code, error) = match result {
        Ok((code, error)) => (code, error),
        Err(err) => (125, Some(format!("{err:#}"))),
    };
    // A concurrent `kire stop` may have marked the container stopped.
    let stopped = container::load_state(dir)
        .map(|s| s.status == "stopped")
        .unwrap_or(false);
    state.status = if stopped { "stopped" } else { "exited" }.to_string();
    state.exit_code = Some(code);
    state.error = error;
    state.finished_at = Some(util::now_rfc3339());
    state.pid = 0;
    state.pgid = 0;
    state.supervisor_pid = 0;
    let _ = fs::remove_dir_all(run_dir(store, &state.id));
    if dir.exists() {
        container::save_state(dir, state)?;
    }
    Ok(())
}

fn run_container_inner(
    store: &Store,
    dir: &Path,
    state: &mut ContainerState,
    relay: Relay,
) -> Result<(i32, Option<String>)> {
    let spec = util::read_json::<Value>(&container::config_path(dir))?;
    let settings = settings_of(&spec)?;
    let image = store
        .load_image(&state.image_digest)
        .context("the container's image is gone")?;
    let arch = vm::linux_image_arch(&image.config)?;
    let (argv, env, cwd) = process_of(&spec);
    let disk = dir.join("disk.qcow2");
    if !disk.is_file() {
        bail!("container disk {} is missing", disk.display());
    }

    let (rows, cols) = match relay {
        Relay::Terminal { tty: true, .. } => terminal_size().unwrap_or((24, 80)),
        _ => (24, 80),
    };
    let interactive = match relay {
        // Detached with -i: stdin stays open (never EOF), like `docker run -di`.
        Relay::Log(_) => settings.interactive,
        Relay::Terminal { interactive, .. } => interactive,
        Relay::Quiet => false,
    };
    let (extra, volume_entries) = volume_drives(store, dir, &state.mounts, 2)?;
    let env_pairs: Vec<[String; 2]> = env_pairs(&env).into_iter().map(|(k, v)| [k, v]).collect();
    let config = json!({
        "mode": "run",
        "argv": argv,
        "env": env_pairs,
        "cwd": cwd,
        "user": settings.user,
        "hostname": settings.hostname,
        "tty": settings.tty,
        "stdin": interactive,
        "rows": rows,
        "cols": cols,
        "network": settings.network,
        "dns": ["10.0.2.3"],
        "volumes": volume_entries,
        "keep_running": false,
    });
    let launch = Launch {
        arch,
        memory_mb: settings.memory_mb,
        cpus: settings.cpus,
        vda: Drive {
            path: disk,
            format: "qcow2",
            readonly: false,
        },
        extra,
        config,
        ports: (settings.network == "user").then(|| settings.ports.clone()),
        work_dir: dir.to_path_buf(),
        run_dir: run_dir(store, &state.id),
    };
    let state_cell = Mutex::new(state.clone());
    let outcome = run_vm(store, &launch, relay, |pid| {
        let mut s = state_cell.lock().unwrap();
        s.status = "running".into();
        s.pid = pid as i32;
        s.pgid = 0;
        s.supervisor_pid = std::process::id() as i32;
        s.started_at = Some(util::now_rfc3339());
        s.finished_at = None;
        s.exit_code = None;
        s.error = None;
        container::save_state(dir, &s)
    });
    *state = state_cell.into_inner().unwrap();
    // Copy rw volumes back only if the guest said `exit`: it sends that after
    // writing them back and syncing. A failed copy-back is only warned about
    // (it is retried at the next start); the exit code stays the command's.
    let guest_exited = matches!(outcome, Ok(Outcome::Exit(_)));
    if let Err(err) = finish_volume_drives(dir, &state.mounts, guest_exited) {
        util::debug(format!("vm: volumes: {err:#}"));
    }
    Ok(match outcome? {
        Outcome::Exit(code) => (code, None),
        Outcome::Done => (0, None),
        Outcome::Error { kind, msg } => (if kind == "notfound" { 127 } else { 126 }, Some(msg)),
        Outcome::NoResult(tail) => (125, Some(format!("VM exited without a result{tail}"))),
    })
}

/// -v for Linux containers: copy-in/copy-out tar disks (see vmvol.rs).
fn volume_drives(
    store: &Store,
    dir: &Path,
    mounts: &[MountSpec],
    first_dev: usize,
) -> Result<(Vec<Drive>, Vec<Value>)> {
    let _ = fs::remove_file(writeback_marker(dir));
    let volumes = crate::vmvol::prepare_volumes(&dir.join("vol"), mounts, first_dev, &store.root)?;
    Ok(volumes
        .iter()
        .map(|v| {
            (
                Drive {
                    path: v.disk.clone(),
                    format: "raw",
                    readonly: v.readonly,
                },
                v.config_entry(),
            )
        })
        .unzip())
}

/// After QEMU exited: apply read-write volumes' changes to the host folders
/// if the guest reported `exit`; otherwise leave the folders alone.
fn finish_volume_drives(dir: &Path, mounts: &[MountSpec], guest_exited: bool) -> Result<()> {
    let _ = fs::remove_file(writeback_marker(dir));
    crate::vmvol::finish_mounts(&dir.join("vol"), mounts, guest_exited)
}

/// Exists while the guest writes rw volumes back (`{"t":"writeback"}`):
/// `stop` then waits for it instead of killing QEMU at the timeout.
fn writeback_marker(dir: &Path) -> PathBuf {
    dir.join("logs").join("writeback")
}

/// `kire stop` for a Linux container: ask init to signal the command,
/// then kill QEMU after the timeout.
pub fn stop(
    store: &Store,
    dir: &Path,
    mut state: ContainerState,
    timeout_secs: u64,
) -> Result<ContainerState> {
    if state.status != "running" || !util::is_alive(state.pid) {
        state.status = "stopped".into();
        state.pid = 0;
        container::save_state(dir, &state)?;
        return Ok(state);
    }
    let _ = api_send(
        store,
        &state.id,
        &json!({"t": "signal", "sig": libc::SIGTERM}),
    );
    let mut exited = crate::runtime::wait_for_pid_exit(state.pid, timeout_secs * 1000);
    if !exited && writeback_marker(dir).exists() {
        eprintln!("kire: waiting for the container to copy its volumes back");
        exited = crate::runtime::wait_for_pid_exit(state.pid, 30 * 60 * 1000);
    }
    if !exited {
        let _ = util::signal_pid(state.pid, libc::SIGKILL);
        let _ = crate::runtime::wait_for_pid_exit(state.pid, 2000);
    }
    // Let the supervisor record the exit code.
    if state.supervisor_pid > 0 && state.supervisor_pid != std::process::id() as i32 {
        crate::runtime::wait_for_pid_exit(state.supervisor_pid, 5000);
    }
    let mut current = match container::load_state(dir) {
        Ok(current) => current,
        Err(_) => state.clone(),
    };
    current.status = "stopped".into();
    current.pid = 0;
    current.pgid = 0;
    current.supervisor_pid = 0;
    if !exited || current.exit_code.is_none() {
        current.exit_code = Some(if exited { 143 } else { 137 });
    }
    current.finished_at.get_or_insert_with(util::now_rfc3339);
    if dir.exists() {
        container::save_state(dir, &current)?;
    }
    Ok(current)
}

fn api_send(store: &Store, id: &str, msg: &Value) -> Result<()> {
    let mut stream = UnixStream::connect(run_dir(store, id).join("api.sock"))?;
    writeln!(stream, "{msg}")?;
    Ok(())
}

/// `kire exec` into a running Linux container.
#[allow(clippy::too_many_arguments)]
pub fn exec(
    store: &Store,
    dir: &Path,
    state: &ContainerState,
    argv: Vec<String>,
    env_extra: Vec<(String, String)>,
    workdir: Option<String>,
    user: Option<String>,
    interactive: bool,
    tty: bool,
) -> Result<i32> {
    let spec = util::read_json::<Value>(&container::config_path(dir))?;
    let settings = settings_of(&spec)?;
    let (_, env, cwd) = process_of(&spec);
    let mut env = env_pairs(&env);
    for (key, value) in env_extra {
        env.retain(|(existing, _)| existing != &key);
        env.push((key, value));
    }
    if tty && !env.iter().any(|(k, _)| k == "TERM") {
        env.push(("TERM".into(), "xterm".into()));
    }
    let env: Vec<[String; 2]> = env.into_iter().map(|(k, v)| [k, v]).collect();
    let mut stream = UnixStream::connect(run_dir(store, &state.id).join("api.sock"))
        .with_context(|| format!("container {} is not running", state.name))?;
    let request = json!({
        "t": "exec",
        "argv": argv,
        "env": env,
        "cwd": workdir.unwrap_or(cwd),
        "user": user.unwrap_or(settings.user),
        "tty": tty,
        "stdin": interactive,
    });
    writeln!(stream, "{request}")?;
    let writer = Arc::new(Mutex::new(stream.try_clone()?));
    let _raw = if tty { RawMode::enable() } else { None };

    if interactive {
        let writer = writer.clone();
        std::thread::spawn(move || {
            let mut stdin = std::io::stdin();
            let mut buf = [0u8; 8192];
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let data = base64::engine::general_purpose::STANDARD.encode(&buf[..n]);
                        let msg = json!({"t": "exec_stdin", "data": data});
                        if send_line(&writer, &msg).is_err() {
                            return;
                        }
                    }
                }
            }
            let _ = send_line(&writer, &json!({"t": "exec_stdin_eof"}));
        });
    } else {
        send_line(&writer, &json!({"t": "exec_stdin_eof"}))?;
    }
    let signals = if tty {
        None
    } else {
        let writer = writer.clone();
        Some(SignalForwarder::install(move |sig| {
            if sig != libc::SIGWINCH {
                let _ = send_line(&writer, &json!({"t": "exec_signal", "sig": sig}));
            }
        })?)
    };

    let reader = BufReader::new(stream);
    let mut code = None;
    for line in reader.lines() {
        let Ok(line) = line else { break };
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match msg.get("t").and_then(Value::as_str).unwrap_or("") {
            "exec_out" => {
                let data = msg.get("data").and_then(Value::as_str).unwrap_or("");
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .unwrap_or_default();
                if msg.get("fd").and_then(Value::as_i64) == Some(2) {
                    let mut err = std::io::stderr();
                    let _ = err.write_all(&bytes);
                    let _ = err.flush();
                } else {
                    let _ = util::write_stdout(&bytes);
                }
            }
            "exec_exit" => {
                code = msg.get("code").and_then(Value::as_i64).map(|c| c as i32);
                break;
            }
            "error" => {
                let text = msg
                    .get("msg")
                    .and_then(Value::as_str)
                    .unwrap_or("exec failed");
                drop(_raw);
                eprintln!("kire: {text}");
                let notfound = msg.get("kind").and_then(Value::as_str) == Some("notfound");
                return Ok(if notfound { 127 } else { 126 });
            }
            _ => {}
        }
    }
    drop(signals);
    match code {
        Some(code) => Ok(code),
        None => bail!("container {} stopped during exec", state.name),
    }
}

// ======================================================================
// launching a VM
// ======================================================================

/// Where the command's stdio goes.
#[derive(Clone, Debug)]
pub enum Relay {
    /// Our own stdin/stdout/stderr (foreground run/build).
    Terminal { interactive: bool, tty: bool },
    /// Appended to a log file (detached run).
    Log(PathBuf),
    /// Discarded (stderr with KIRE_VM_DEBUG) — unpack VMs.
    Quiet,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Exit(i32),
    Error {
        kind: String,
        msg: String,
    },
    Done,
    /// QEMU exited without exit/error/done; the string is the tail of
    /// vm.log, formatted for appending to a message.
    NoResult(String),
}

pub struct Launch {
    pub arch: Arch,
    pub memory_mb: u32,
    pub cpus: u32,
    pub vda: Drive,
    /// vdc… (vdb is the config block, added by run_vm).
    pub extra: Vec<Drive>,
    pub config: Value,
    /// None: no network.
    pub ports: Option<Vec<PortMap>>,
    /// Gets config.raw, logs/vm.log, logs/qemu.log.
    pub work_dir: PathBuf,
    /// Gets the sockets (kept short).
    pub run_dir: PathBuf,
}

#[derive(Default)]
struct Tracker {
    outcome: Option<Outcome>,
    done: bool,
    /// The guest sent {"t":"ready"}: its ports are open.
    ready: bool,
}

/// Start QEMU, relay until it exits, and report how the guest ended.
/// `on_started` gets QEMU's pid once the channels are connected.
pub fn run_vm(
    store: &Store,
    launch: &Launch,
    relay: Relay,
    on_started: impl FnOnce(u32) -> Result<()>,
) -> Result<Outcome> {
    run_vm_tracked(
        store,
        launch,
        relay,
        on_started,
        Arc::new(Mutex::new(Tracker::default())),
    )
}

static TCG_WARNED: AtomicI32 = AtomicI32::new(0);

fn run_vm_tracked(
    store: &Store,
    launch: &Launch,
    relay: Relay,
    on_started: impl FnOnce(u32) -> Result<()>,
    tracker: Arc<Mutex<Tracker>>,
) -> Result<Outcome> {
    let kit = vm::ensure_kit(store, launch.arch)?;
    let qemu = vm::require_qemu(launch.arch)?;
    let accel = vm::detect_accel(launch.arch);
    if accel == vm::Accel::Tcg && TCG_WARNED.swap(1, Ordering::Relaxed) == 0 {
        let what = if cfg!(target_os = "linux") {
            "KVM"
        } else {
            "NVMM"
        };
        eprintln!("kire: warning: no hardware virtualization enabled ({what}); the VM runs under TCG and will be slow");
    }
    let debug = std::env::var_os("KIRE_VM_DEBUG").is_some();

    let logs = launch.work_dir.join("logs");
    fs::create_dir_all(&logs)?;
    let vm_log = logs.join("vm.log");
    File::create(&vm_log)?;
    let qemu_log = logs.join("qemu.log");
    let config_raw = launch.work_dir.join("config.raw");
    fs::write(&config_raw, vm::config_block(&launch.config))?;

    let _ = fs::remove_dir_all(&launch.run_dir);
    fs::create_dir_all(&launch.run_dir)?;
    let sock = |name: &str| launch.run_dir.join(format!("{name}.sock"));
    if sock("stderr").as_os_str().len() > 100 {
        bail!(
            "socket path too long ({}); use a shorter --root",
            sock("stderr").display()
        );
    }
    let mut listeners = Vec::new();
    for name in vm::CHANNELS {
        let listener = UnixListener::bind(sock(name))
            .with_context(|| format!("listening on {}", sock(name).display()))?;
        listener.set_nonblocking(true)?;
        listeners.push(listener);
    }

    let mut drives = vec![
        launch.vda.clone(),
        Drive {
            path: config_raw,
            format: "raw",
            readonly: true,
        },
    ];
    drives.extend(launch.extra.iter().cloned());
    let spec = vm::VmSpec {
        arch: launch.arch,
        accel,
        memory_mb: launch.memory_mb,
        cpus: launch.cpus,
        kernel: kit.kernel.clone(),
        initramfs: kit.initramfs.clone(),
        drives,
        sock_dir: launch.run_dir.clone(),
        console_log: vm_log.clone(),
        ports: launch.ports.clone(),
        debug,
    };
    let args = vm::qemu_args(&spec)?;
    util::debug(format!("vm: {} {}", qemu.display(), args.join(" ")));

    let mut command = Command::new(&qemu);
    command.args(&args).stdin(Stdio::null());
    if debug {
        use std::os::fd::AsFd;
        command.stdout(Stdio::from(std::io::stderr().as_fd().try_clone_to_owned()?));
        command.stderr(Stdio::inherit());
    } else {
        let log = File::create(&qemu_log)?;
        command.stdout(Stdio::from(log.try_clone()?));
        command.stderr(Stdio::from(log));
    }
    if !matches!(relay, Relay::Quiet) {
        // Own process group: the terminal's ^C goes to kire, which forwards
        // it to the command. (Unpack VMs just die with kire.)
        unsafe {
            command.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("starting {}", qemu.display()))?;

    // QEMU connects to every channel while it starts up.
    let mut streams = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    for (listener, name) in listeners.iter().zip(vm::CHANNELS) {
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false)?;
                    streams.push(stream);
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    if let Some(status) = child.try_wait()? {
                        bail!("QEMU failed to start ({status}){}", log_tail(&qemu_log, 15));
                    }
                    if Instant::now() > deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        bail!("QEMU did not connect the {name} channel");
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) => return Err(err.into()),
            }
        }
    }
    drop(listeners);
    for name in vm::CHANNELS {
        let _ = fs::remove_file(sock(name));
    }
    let stdin_sock = streams.pop().unwrap();
    let stderr_sock = streams.pop().unwrap();
    let stdout_sock = streams.pop().unwrap();
    let ctl_sock = streams.pop().unwrap();

    if let Err(err) = on_started(child.id()) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(err);
    }

    let ctl_writer = Arc::new(Mutex::new(ctl_sock.try_clone()?));
    let execs: Arc<Mutex<HashMap<String, UnixStream>>> = Arc::default();

    // Output relays.
    let sinks = Sinks::new(&relay)?;
    let out_thread = {
        let sink = sinks.stdout.clone();
        std::thread::spawn(move || copy_to_sink(stdout_sock, &sink))
    };
    let err_thread = {
        let sink = sinks.stderr.clone();
        std::thread::spawn(move || copy_to_sink(stderr_sock, &sink))
    };

    // ctl reader.
    let ctl_thread = {
        let tracker = tracker.clone();
        let execs = execs.clone();
        let vm_log = vm_log.clone();
        std::thread::spawn(move || read_ctl(ctl_sock, &tracker, &execs, &vm_log))
    };

    // stdin and signals.
    let (interactive, tty, forward) = match &relay {
        Relay::Terminal { interactive, tty } => (*interactive, *tty, true),
        Relay::Log(_) => (false, false, true),
        Relay::Quiet => (false, false, false),
    };
    let raw = if tty && interactive {
        RawMode::enable()
    } else {
        None
    };
    // The stdin socket stays open until QEMU exits: closing it makes QEMU
    // drop data it has not handed to the guest yet.
    let _stdin_keep = if interactive {
        let ctl = ctl_writer.clone();
        let mut sock = stdin_sock.try_clone()?;
        let tracker = tracker.clone();
        std::thread::spawn(move || {
            // QEMU drops bytes written before the guest opened kire.stdin.
            while !tracker.lock().unwrap().ready {
                std::thread::sleep(Duration::from_millis(5));
            }
            let mut stdin = std::io::stdin();
            let mut buf = [0u8; 16 * 1024];
            // The guest learns where stdin ends from the byte count: the
            // ctl message can overtake data still queued in the stdin port.
            let mut total: u64 = 0;
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if sock.write_all(&buf[..n]).is_err() {
                            return;
                        }
                        total += n as u64;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let _ = send_line(&ctl, &json!({"t": "stdin_eof", "bytes": total}));
        });
        stdin_sock
    } else {
        // Detached -i: stdin never ends, like `docker run -di`.
        stdin_sock
    };
    let signals = if forward {
        let ctl = ctl_writer.clone();
        let qemu_pid = child.id() as i32;
        let mut interrupts = 0;
        Some(SignalForwarder::install(move |sig| {
            if sig == libc::SIGINT {
                // A third ^C gives up on the guest.
                interrupts += 1;
                if interrupts >= 3 {
                    eprintln!("kire: killing the VM");
                    let _ = util::signal_pid(qemu_pid, libc::SIGKILL);
                    return;
                }
            }
            let msg = if sig == libc::SIGWINCH {
                if !tty {
                    return;
                }
                let Some((rows, cols)) = terminal_size() else {
                    return;
                };
                json!({"t": "resize", "rows": rows, "cols": cols})
            } else {
                json!({"t": "signal", "sig": sig})
            };
            let _ = send_line(&ctl, &msg);
        })?)
    } else {
        None
    };

    // Clients of `kire exec` and `kire stop`.
    let api_path = launch.run_dir.join("api.sock");
    if !matches!(relay, Relay::Quiet) {
        let listener = UnixListener::bind(&api_path)?;
        let ctl = ctl_writer.clone();
        let execs = execs.clone();
        std::thread::spawn(move || serve_api(listener, ctl, execs));
    }

    let status = child.wait()?;
    util::debug(format!("vm: QEMU exited ({status})"));
    let _ = ctl_thread.join();
    let _ = out_thread.join();
    let _ = err_thread.join();
    drop(signals);
    drop(raw);
    let _ = fs::remove_file(&api_path);
    let _ = fs::remove_dir_all(&launch.run_dir);

    let outcome = tracker.lock().unwrap().outcome.clone();
    Ok(match outcome {
        Some(outcome) => outcome,
        None if tracker.lock().unwrap().done => Outcome::Done,
        None => Outcome::NoResult(log_tail(&vm_log, 20)),
    })
}

fn log_tail(path: &Path, lines: usize) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    let all: Vec<&str> = text.lines().collect();
    if all.is_empty() {
        return String::new();
    }
    let start = all.len().saturating_sub(lines);
    format!(
        "; last lines of {}:\n{}",
        path.display(),
        all[start..].join("\n")
    )
}

fn send_line(stream: &Arc<Mutex<UnixStream>>, msg: &Value) -> std::io::Result<()> {
    let mut line = msg.to_string();
    line.push('\n');
    stream.lock().unwrap().write_all(line.as_bytes())
}

fn read_ctl(
    sock: UnixStream,
    tracker: &Mutex<Tracker>,
    execs: &Mutex<HashMap<String, UnixStream>>,
    vm_log: &Path,
) {
    let reader = BufReader::new(sock);
    for line in reader.lines() {
        let Ok(line) = line else { break };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(line) else {
            util::debug(format!("vm: bad ctl line: {line}"));
            continue;
        };
        let kind = msg.get("t").and_then(Value::as_str).unwrap_or("");
        if let Some(id) = msg.get("id").and_then(Value::as_str) {
            let mut map = execs.lock().unwrap();
            if let Some(client) = map.get_mut(id) {
                let mut forwarded = msg.clone();
                if let Some(obj) = forwarded.as_object_mut() {
                    obj.remove("id");
                }
                let _ = writeln!(client, "{forwarded}");
            }
            if kind == "exec_exit" || kind == "error" {
                map.remove(id);
            }
            continue;
        }
        util::debug(format!("vm: ctl {line}"));
        let mut t = tracker.lock().unwrap();
        match kind {
            "exit" => {
                let code = msg.get("code").and_then(Value::as_i64).unwrap_or(1) as i32;
                t.outcome = Some(Outcome::Exit(code));
            }
            "error" => {
                t.outcome = Some(Outcome::Error {
                    kind: msg
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("other")
                        .into(),
                    msg: msg
                        .get("msg")
                        .and_then(Value::as_str)
                        .unwrap_or("error")
                        .into(),
                });
            }
            "ready" => t.ready = true,
            // vm_log is <container>/logs/vm.log: see writeback_marker.
            "writeback" => {
                let _ = File::create(vm_log.with_file_name("writeback"));
            }
            "done" => {
                t.done = true;
                if t.outcome.is_none() {
                    t.outcome = Some(Outcome::Done);
                }
            }
            "log" => {
                let text = msg.get("msg").and_then(Value::as_str).unwrap_or("");
                if let Ok(mut file) = OpenOptions::new().append(true).open(vm_log) {
                    let _ = writeln!(file, "init: {text}");
                }
            }
            _ => {}
        }
    }
}

/// One line-JSON client per connection: `{"t":"exec",...}` then
/// exec_stdin/exec_stdin_eof/exec_signal, or a single `{"t":"signal"}`.
fn serve_api(
    listener: UnixListener,
    ctl: Arc<Mutex<UnixStream>>,
    execs: Arc<Mutex<HashMap<String, UnixStream>>>,
) {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    for client in listener.incoming() {
        let Ok(client) = client else { continue };
        let ctl = ctl.clone();
        let execs = execs.clone();
        std::thread::spawn(move || {
            let Ok(writer) = client.try_clone() else {
                return;
            };
            let mut id: Option<String> = None;
            for line in BufReader::new(client).lines() {
                let Ok(line) = line else { break };
                let Ok(mut msg) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let kind = msg
                    .get("t")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                match kind.as_str() {
                    "signal" => {
                        let _ = send_line(&ctl, &msg);
                    }
                    "exec" if id.is_none() => {
                        let new_id = format!("e{}", NEXT.fetch_add(1, Ordering::Relaxed));
                        let Ok(w) = writer.try_clone() else { return };
                        execs.lock().unwrap().insert(new_id.clone(), w);
                        msg["id"] = json!(new_id);
                        id = Some(new_id);
                        let _ = send_line(&ctl, &msg);
                    }
                    "exec_stdin" | "exec_stdin_eof" | "exec_signal" => {
                        if let Some(id) = &id {
                            msg["id"] = json!(id);
                            let _ = send_line(&ctl, &msg);
                        }
                    }
                    _ => {}
                }
            }
            // Client went away: hang up its process if it is still running.
            if let Some(id) = id {
                if execs.lock().unwrap().remove(&id).is_some() {
                    let _ = send_line(
                        &ctl,
                        &json!({"t": "exec_signal", "id": id, "sig": libc::SIGHUP}),
                    );
                }
            }
        });
    }
}

#[derive(Clone)]
enum Sink {
    Stdout,
    Stderr,
    File(Arc<Mutex<File>>),
    Discard,
}

struct Sinks {
    stdout: Sink,
    stderr: Sink,
}

impl Sinks {
    fn new(relay: &Relay) -> Result<Sinks> {
        Ok(match relay {
            Relay::Terminal { .. } => Sinks {
                stdout: Sink::Stdout,
                stderr: Sink::Stderr,
            },
            Relay::Log(path) => {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                let file = OpenOptions::new().create(true).append(true).open(path)?;
                let file = Arc::new(Mutex::new(file));
                Sinks {
                    stdout: Sink::File(file.clone()),
                    stderr: Sink::File(file),
                }
            }
            Relay::Quiet => {
                let sink = if std::env::var_os("KIRE_VM_DEBUG").is_some() {
                    Sink::Stderr
                } else {
                    Sink::Discard
                };
                Sinks {
                    stdout: sink.clone(),
                    stderr: sink,
                }
            }
        })
    }
}

fn copy_to_sink(mut sock: UnixStream, sink: &Sink) {
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = match sock.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        };
        let data = &buf[..n];
        let _ = match sink {
            Sink::Stdout => {
                let mut out = std::io::stdout().lock();
                out.write_all(data).and_then(|_| out.flush())
            }
            Sink::Stderr => {
                let mut err = std::io::stderr().lock();
                err.write_all(data).and_then(|_| err.flush())
            }
            Sink::File(file) => {
                let mut file = file.lock().unwrap();
                file.seek(SeekFrom::End(0))
                    .and_then(|_| file.write_all(data))
            }
            Sink::Discard => Ok(()),
        };
    }
}

// ======================================================================
// terminal and signals
// ======================================================================

fn terminal_size() -> Option<(u16, u16)> {
    for fd in [libc::STDIN_FILENO, libc::STDOUT_FILENO] {
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ as _, &mut size) } == 0 && size.ws_row > 0 {
            return Some((size.ws_row, size.ws_col));
        }
    }
    None
}

/// Puts stdin in raw mode while alive.
struct RawMode(libc::termios);

impl RawMode {
    fn enable() -> Option<RawMode> {
        if !std::io::stdin().is_terminal() {
            return None;
        }
        let fd = libc::STDIN_FILENO;
        let mut term: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut term) } != 0 {
            return None;
        }
        let saved = term;
        term.c_iflag &= !(libc::IGNBRK
            | libc::BRKINT
            | libc::PARMRK
            | libc::ISTRIP
            | libc::INLCR
            | libc::IGNCR
            | libc::ICRNL
            | libc::IXON);
        term.c_oflag &= !libc::OPOST;
        term.c_lflag &= !(libc::ECHO | libc::ECHONL | libc::ICANON | libc::ISIG | libc::IEXTEN);
        term.c_cflag &= !(libc::CSIZE | libc::PARENB);
        term.c_cflag |= libc::CS8;
        term.c_cc[libc::VMIN] = 1;
        term.c_cc[libc::VTIME] = 0;
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &term) };
        Some(RawMode(saved))
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.0) };
    }
}

static SIGNAL_PIPE: AtomicI32 = AtomicI32::new(-1);
const FORWARDED_SIGNALS: [libc::c_int; 4] =
    [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGWINCH];

extern "C" fn on_signal(sig: libc::c_int) {
    let fd = SIGNAL_PIPE.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = sig as u8;
        unsafe { libc::write(fd, &byte as *const u8 as *const libc::c_void, 1) };
    }
}

/// Calls `handler` (on a thread) for SIGINT, SIGTERM, SIGHUP and SIGWINCH
/// until dropped; then the default dispositions come back.
struct SignalForwarder;

impl SignalForwarder {
    fn install(mut handler: impl FnMut(libc::c_int) + Send + 'static) -> Result<SignalForwarder> {
        let mut fds = [0 as libc::c_int; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            bail!("pipe: {}", std::io::Error::last_os_error());
        }
        SIGNAL_PIPE.store(fds[1], Ordering::Relaxed);
        for sig in FORWARDED_SIGNALS {
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
                action.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut action.sa_mask);
                libc::sigaction(sig, &action, std::ptr::null_mut());
            }
        }
        let read_fd = fds[0];
        std::thread::spawn(move || {
            let mut byte = 0u8;
            loop {
                let n =
                    unsafe { libc::read(read_fd, &mut byte as *mut u8 as *mut libc::c_void, 1) };
                if n == 1 {
                    if byte == 0 {
                        break;
                    }
                    handler(byte as libc::c_int);
                } else if n == 0
                    || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
                {
                    break;
                }
            }
            unsafe { libc::close(read_fd) };
        });
        Ok(SignalForwarder)
    }
}

impl Drop for SignalForwarder {
    fn drop(&mut self) {
        for sig in FORWARDED_SIGNALS {
            unsafe { libc::signal(sig, libc::SIG_DFL) };
        }
        let fd = SIGNAL_PIPE.swap(-1, Ordering::Relaxed);
        if fd >= 0 {
            let stop = 0u8;
            unsafe {
                libc::write(fd, &stop as *const u8 as *const libc::c_void, 1);
                libc::close(fd);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctl_messages_set_outcome_and_route_exec_output() {
        let (guest, host) = UnixStream::pair().unwrap();
        let (client_host, mut client) = UnixStream::pair().unwrap();
        let tracker = Mutex::new(Tracker::default());
        let execs = Mutex::new(HashMap::new());
        execs.lock().unwrap().insert("e1".to_string(), client_host);
        let log = std::env::temp_dir().join(format!("kire-vmlog-{}", util::random_hex(4)));
        File::create(&log).unwrap();
        {
            let mut guest = guest;
            writeln!(guest, r#"{{"t":"ready"}}"#).unwrap();
            writeln!(guest, r#"{{"t":"log","msg":"hello"}}"#).unwrap();
            writeln!(
                guest,
                r#"{{"t":"exec_out","id":"e1","fd":1,"data":"aGk="}}"#
            )
            .unwrap();
            writeln!(guest, r#"{{"t":"exec_exit","id":"e1","code":3}}"#).unwrap();
            writeln!(guest, r#"{{"t":"exit","code":7}}"#).unwrap();
        }
        read_ctl(host, &tracker, &execs, &log);
        assert_eq!(tracker.lock().unwrap().outcome, Some(Outcome::Exit(7)));
        assert!(execs.lock().unwrap().is_empty());
        assert_eq!(fs::read_to_string(&log).unwrap(), "init: hello\n");
        let mut got = String::new();
        client
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut reader = BufReader::new(&mut client);
        reader.read_line(&mut got).unwrap();
        assert_eq!(got.trim(), r#"{"data":"aGk=","fd":1,"t":"exec_out"}"#);
        let _ = fs::remove_file(log);
    }

    #[test]
    fn error_message_outcome() {
        let (mut guest, host) = UnixStream::pair().unwrap();
        writeln!(
            guest,
            r#"{{"t":"error","kind":"notfound","msg":"nope: not found"}}"#
        )
        .unwrap();
        drop(guest);
        let tracker = Mutex::new(Tracker::default());
        read_ctl(
            host,
            &tracker,
            &Mutex::new(HashMap::new()),
            Path::new("/nonexistent"),
        );
        assert_eq!(
            tracker.lock().unwrap().outcome,
            Some(Outcome::Error {
                kind: "notfound".into(),
                msg: "nope: not found".into()
            })
        );
    }
}
