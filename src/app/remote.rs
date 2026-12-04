//! Desktop coordinator and remote worker. All transport goes through the
//! machine already registered with herdr-core; nvim sockets never leave it.
//!
//! Existing app commands run on the target. Their small window requests go
//! through a private mailbox, serviced by the local coordinator. The same
//! mailbox carries nvim/picker callbacks after the initiating command exits.

use std::{
    env, fs,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{cli, rpc};

const PROTOCOL: u32 = 1;
const CHUNK: usize = 512 * 1024;
pub const PREFIX: &str = "--remote-worker";
const ROOT_ENV: &str = "HERDR_NVIM_REMOTE_ROOT";

pub fn worker_root() -> Option<PathBuf> {
    env::var_os(ROOT_ENV).map(PathBuf::from)
}

/// Run before host selection or threads. This prefix also crosses terminal.run.
pub fn take_prefix(args: &mut Vec<std::ffi::OsString>) -> Result<()> {
    if args.get(1).is_some_and(|a| a == PREFIX) {
        let root = args
            .get(2)
            .context("--remote-worker needs a runtime folder")?
            .clone();
        env::set_var(ROOT_ENV, &root);
        env::set_var("HERDR_NVIM_HOST", "app");
        env::set_var("HERDR_NVIM_PLUGIN_ROOT", &root);
        env::set_var("HERDR_APP_HOME", &root);
        args.drain(1..3);
    }
    Ok(())
}

pub fn self_argv() -> Option<Vec<String>> {
    let root = worker_root()?;
    Some(vec![
        env::current_exe().ok()?.to_string_lossy().into_owned(),
        PREFIX.into(),
        root.to_string_lossy().into_owned(),
    ])
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Runtime {
    protocol: u32,
    machine: String,
    root: String,
    stamp: String,
}

fn cache_dir() -> Result<PathBuf> {
    let home = crate::home::home_dir().context("no home directory")?;
    let client = crate::osfs::sha256_hex(super::env::home_from_env().to_string_lossy().as_bytes());
    let dir = home.join(".cache/herdr-nvim/remote").join(&client[..16]);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn cache_file(machine: &str) -> Result<PathBuf> {
    Ok(cache_dir()?.join(format!(
        "{}.json",
        crate::osfs::sha256_hex(machine.as_bytes())
    )))
}

fn local_stamp() -> Result<String> {
    let root = crate::daemon::plugin_root()?;
    if let Some(stamp) = crate::daemon::runtime_stamp(&root) {
        return Ok(stamp);
    }
    let exe = env::current_exe()?;
    let meta = fs::metadata(exe)?;
    Ok(
        crate::osfs::sha256_hex(format!("{}:{:?}", meta.len(), meta.modified()?).as_bytes())[..16]
            .to_owned(),
    )
}

fn cached(machine: &str) -> Result<Option<Runtime>> {
    Ok(fs::read(cache_file(machine)?)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok()))
}

fn exec(machine: &str, argv: &[String], input: Option<&[u8]>, timeout: u32) -> Result<Output> {
    let mut c = rpc::hc();
    c.args(["exec", "--on", machine, "--timeout", &timeout.to_string()]);
    if input.is_some() {
        c.arg("-i");
    }
    c.arg("--")
        .args(argv)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    c.stdin(if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let mut child = c
        .spawn()
        .with_context(|| format!("cannot reach {machine}"))?;
    if let Some(bytes) = input {
        child
            .stdin
            .take()
            .context("no worker stdin")?
            .write_all(bytes)?;
    }
    child
        .wait_with_output()
        .with_context(|| format!("{machine}: remote command failed"))
}

fn checked(machine: &str, argv: &[String], input: Option<&[u8]>, timeout: u32) -> Result<Vec<u8>> {
    let out = exec(machine, argv, input, timeout)?;
    if !out.status.success() {
        bail!("{machine}: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout)
}

fn shell(machine: &str, script: &str, args: &[String], input: Option<&[u8]>) -> Result<Vec<u8>> {
    let mut argv = vec!["sh".into(), "-c".into(), script.into(), "herdr-nvim".into()];
    argv.extend_from_slice(args);
    checked(machine, &argv, input, 60)
}

fn worker_argv(runtime: &Runtime, op: &str) -> Vec<String> {
    vec![
        format!("{}/bin/herdr-nvim", runtime.root),
        PREFIX.into(),
        runtime.root.clone(),
        "app-remote".into(),
        op.into(),
    ]
}

fn worker(runtime: &Runtime, op: &str, request: Value) -> Result<Value> {
    let bytes = checked(
        &runtime.machine,
        &worker_argv(runtime, op),
        Some(&serde_json::to_vec(&request)?),
        30,
    )?;
    serde_json::from_slice(&bytes)
        .with_context(|| format!("{}: invalid worker response", runtime.machine))
}

/// Runtime setup is serialized per machine/client. Content-addressed runtimes
/// are never overwritten or pruned while remote daemons could still use them.
fn ensure(machine: &str) -> Result<Runtime> {
    let lock_path = cache_file(machine)?.with_extension("lock");
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path)?;
    lock.lock()?;
    let stamp = local_stamp()?;
    if let Some(runtime) = cached(machine)?.filter(|r| r.protocol == PROTOCOL && r.stamp == stamp) {
        let ready = shell(
            machine,
            "test -f \"$1/remote-ready\"",
            &[runtime.root.clone()],
            None,
        );
        if ready.is_ok() {
            sync_settings(&runtime)?;
            return Ok(runtime);
        }
    }
    let facts = shell(
        machine,
        "printf '%s\\n' \"$HOME\"; uname -s; uname -m",
        &[],
        None,
    )?;
    let facts = String::from_utf8(facts)?;
    let mut lines = facts.lines();
    let home = lines
        .next()
        .filter(|s| s.starts_with('/'))
        .context("remote HOME is not absolute")?;
    let os = lines.next().unwrap_or_default();
    let arch = lines.next().unwrap_or_default();
    if os != "Linux" || !matches!(arch, "x86_64" | "aarch64" | "arm64") {
        bail!(
            "{machine}: remote desktop support requires Linux x86_64 or ARM64 (found {os} {arch})"
        );
    }
    let arch = if arch == "arm64" { "aarch64" } else { arch };
    let root = crate::daemon::plugin_root()?;
    let stage = cache_dir()?.join(crate::osfs::unique(".bundle-"));
    fs::create_dir_all(stage.join("bin"))?;
    let packed = (|| -> Result<Vec<u8>> {
        let binary = if cfg!(target_os = "linux") && arch == env::consts::ARCH {
            env::current_exe()?
        } else {
            root.join("remote-bins")
                .join(format!("{arch}-unknown-linux-gnu/herdr-nvim"))
        };
        if !binary.is_file() {
            bail!(
                "no matching remote binary at {}; build the Linux remote bundles first",
                binary.display()
            );
        }
        fs::copy(binary, stage.join("bin/herdr-nvim"))?;
        crate::osfs::copy_tree(&root.join("lua"), &stage.join("lua"))?;
        crate::osfs::copy_tree(&root.join("plugin"), &stage.join("plugin"))?;
        fs::write(stage.join("runtime-stamp"), &stamp)?;
        let out = Command::new("tar")
            .arg("-czf")
            .arg("-")
            .arg("-C")
            .arg(&stage)
            .args(["bin", "lua", "plugin", "runtime-stamp"])
            .output()?;
        if !out.status.success() {
            bail!(
                "cannot pack remote runtime: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        Ok(out.stdout)
    })();
    let _ = fs::remove_dir_all(&stage);
    let bytes = packed?;
    let sum = crate::osfs::sha256_hex(&bytes);
    let client = crate::osfs::sha256_hex(super::env::home_from_env().to_string_lossy().as_bytes());
    let remote_root = format!(
        "{home}/.local/share/herdr-nvim/remote/{}/{}",
        &client[..16],
        &sum[..16]
    );
    let upload = format!("{remote_root}.{}", crate::osfs::unique("upload-"));
    shell(
        machine,
        "umask 077; mkdir -p \"${1%/*}\"; : > \"$1\"",
        &[upload.clone()],
        None,
    )?;
    for (i, chunk) in bytes.chunks(CHUNK).enumerate() {
        shell(
            machine,
            "dd of=\"$1\" bs=524288 seek=\"$2\" conv=notrunc 2>/dev/null",
            &[upload.clone(), i.to_string()],
            Some(chunk),
        )?;
    }
    // sha256 before extraction; the archive is generated locally with fixed members.
    shell(
        machine,
        r#"set -eu; umask 077
test "$(sha256sum "$1" | cut -d ' ' -f 1)" = "$2"
stage="$1.dir"; mkdir "$stage"
trap 'rm -rf "$stage"; rm -f "$1"' EXIT
tar -xzf "$1" -C "$stage"
chmod +x "$stage/bin/herdr-nvim"
"$stage/bin/herdr-nvim" --remote-worker "$stage" app-remote hello > /dev/null
printf '1\n' > "$stage/remote-ready"
if test ! -d "$3"; then mv "$stage" "$3"; fi
"#,
        &[upload, sum, remote_root.clone()],
        None,
    )?;
    let runtime = Runtime {
        protocol: PROTOCOL,
        machine: machine.into(),
        root: remote_root,
        stamp,
    };
    fs::write(cache_file(machine)?, serde_json::to_vec(&runtime)?)?;
    sync_settings(&runtime)?;
    Ok(runtime)
}

fn sync_settings(runtime: &Runtime) -> Result<()> {
    let config = crate::config::load();
    worker(
        runtime,
        "settings",
        json!({"tree":config.app.tree.as_str(), "tree_key":config.app.tree_key,
        "position": match config.sidebar.position { crate::config::SidebarPosition::Bottom | crate::config::SidebarPosition::Top => "bottom", _ => "right" }}),
    )?;
    Ok(())
}

pub fn integration_settings() -> Option<Value> {
    let root = worker_root()?;
    fs::read(root.join("app-settings.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
}

/// Only identity fields cross the namespace boundary. Paths, labels, argv,
/// preview filenames and arbitrary mod props must never be rewritten.
fn map_ids(value: &mut Value, machine: &str, qualify: bool) {
    match value {
        Value::Object(map) => {
            for (key, v) in map {
                if matches!(
                    key.as_str(),
                    "space"
                        | "tab"
                        | "terminal"
                        | "pane"
                        | "focused_pane"
                        | "agent"
                        | "closed"
                        | "closed_preview"
                        | "preview"
                ) {
                    if let Some(s) = v.as_str() {
                        let raw = s.strip_prefix(&format!("{machine}/")).unwrap_or(s);
                        if !raw.is_empty() && !raw.starts_with('/') && !raw.contains('/') {
                            *v = json!(if qualify {
                                format!("{machine}/{raw}")
                            } else {
                                raw.to_owned()
                            });
                        }
                    }
                } else if key != "argv" && key != "labels" {
                    map_ids(v, machine, qualify);
                }
            }
        }
        Value::Array(items) => {
            for v in items {
                map_ids(v, machine, qualify);
            }
        }
        _ => {}
    }
}

fn qualified_command(command: &str, machine: &str) -> String {
    for verb in ["reveal", "toggle", "swap"] {
        let prefix = format!("herdr-nvim.{verb}:");
        if let Some(rest) = command.strip_prefix(&prefix) {
            return format!("{prefix}{machine}/{rest}");
        }
    }
    command.into()
}

#[derive(Serialize, Deserialize)]
struct WindowRequest {
    id: String,
    command: String,
    args: Value,
    expires: u64,
    #[serde(default)]
    no_reply: bool,
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn mailbox() -> Result<PathBuf> {
    let root = worker_root().context("not a remote worker")?;
    // Shared across runtime upgrades, isolated by desktop app home.
    let dir = root
        .parent()
        .context("no remote runtime parent")?
        .join("bridge");
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn atomic_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let temp = path.with_extension(crate::osfs::unique("tmp-"));
    fs::write(&temp, serde_json::to_vec(value)?)?;
    fs::rename(&temp, path)?;
    Ok(())
}

pub fn window_call(command: &str, args: &Value) -> Result<Value> {
    let dir = mailbox()?;
    let id = crate::osfs::unique("request-");
    let request = dir.join(format!("{id}.request"));
    let reply = dir.join(format!("{id}.reply"));
    let no_reply = command.starts_with("herdr-nvim.");
    atomic_json(
        &request,
        &WindowRequest {
            id,
            command: command.into(),
            args: args.clone(),
            expires: now() + if no_reply { 600 } else { 25 },
            no_reply,
        },
    )?;
    if no_reply {
        return Ok(Value::Null);
    }
    let until = Instant::now() + Duration::from_secs(24);
    while Instant::now() < until {
        if let Ok(bytes) = fs::read(&reply) {
            let _ = fs::remove_file(&reply);
            let value: Value = serde_json::from_slice(&bytes)?;
            if let Some(error) = value.get("error").and_then(Value::as_str) {
                bail!("{error}");
            }
            return Ok(value["result"].clone());
        }
        thread::sleep(Duration::from_millis(40));
    }
    let _ = fs::remove_file(request);
    bail!("desktop window is disconnected or did not answer {command}; remote nvim is kept")
}

fn pump(runtime: &Runtime) -> Result<()> {
    // Cross-process lock: the mod's background poll and active commands must
    // not apply a split or a toggle twice.
    let path = cache_file(&runtime.machine)?.with_extension("pump-lock");
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    if lock.try_lock().is_err() {
        return Ok(());
    }
    let requests = worker(runtime, "poll", json!({}))?;
    for value in requests.as_array().context("invalid window request list")? {
        let request: WindowRequest = serde_json::from_value(value.clone())?;
        let receipts = cache_dir()?
            .join("receipts")
            .join(crate::osfs::sha256_hex(runtime.machine.as_bytes()));
        fs::create_dir_all(&receipts)?;
        let receipt = receipts.join(&request.id);
        if let Ok(bytes) = fs::read(&receipt) {
            let reply: Value = serde_json::from_slice(&bytes)?;
            worker(
                runtime,
                "reply",
                json!({"id":request.id,"reply":reply,"no_reply":request.no_reply}),
            )?;
            continue;
        }
        // Claim before applying a structural action. A coordinator crash must
        // not replay a split or toggle whose result is uncertain.
        atomic_json(
            &receipt,
            &json!({"error":"desktop coordinator was interrupted; inspect the tab and retry the action"}),
        )?;
        let mut args = request.args;
        map_ids(&mut args, &runtime.machine, true);
        let result = if request.command == "status" {
            cli::app_status()
        } else if request.command.starts_with("herdr-nvim.")
            || matches!(
                request.command.as_str(),
                "pane.split" | "pane.close" | "pane.focus" | "terminal.kill"
            )
        {
            cli::app_do(
                &qualified_command(&request.command, &runtime.machine),
                &args,
            )
        } else {
            Err(anyhow::anyhow!(
                "unsupported remote window command {}",
                request.command
            ))
        };
        let reply = match result {
            Ok(mut result) => {
                map_ids(&mut result, &runtime.machine, false);
                json!({"result":result})
            }
            Err(e) => json!({"error":format!("{e:#}")}),
        };
        atomic_json(&receipt, &reply)?;
        worker(
            runtime,
            "reply",
            json!({"id":request.id,"reply":reply,"no_reply":request.no_reply}),
        )?;
    }
    Ok(())
}

/// Target only saved remote spaces. Never infer a machine from an agent
/// temporarily displayed in a local space.
fn target(args: &[String]) -> Result<Option<(String, Vec<String>)>> {
    let explicit = cli::flag(args, "--on")?;
    let ctx = cli::ctx_from_args(args)?;
    let named_tab = cli::flag(args, "--tab")?;
    let mut machine = explicit
        .map(str::to_owned)
        .or_else(|| ctx.as_ref().and_then(|c| c.machine.clone()));
    if machine.is_none() {
        let id = ctx.as_ref().map(|c| c.space.as_str()).or(named_tab);
        machine = id.and_then(|s| s.split_once('/').map(|(m, _)| m.to_owned()));
    }
    let mut rewritten = args.to_vec();
    let contextual = args
        .first()
        .is_some_and(|mode| matches!(mode.as_str(), "toggle" | "open" | "open-link" | "pick-file"));
    if contextual && machine.is_none() && ctx.is_none() && explicit.is_none() && named_tab.is_none()
    {
        let status = cli::app_status()?;
        let id = status
            .get("space")
            .and_then(Value::as_str)
            .unwrap_or_default();
        machine = id.split_once('/').map(|(m, _)| m.to_owned());
        if machine.is_some() {
            rewritten.extend([
                "--ctx".into(),
                json!({"space":status["space"], "tab":status["tab"], "terminal":status["agent"]})
                    .to_string(),
            ]);
        }
    }
    let Some(machine) = machine else {
        return Ok(None);
    };
    if machine.is_empty() || machine.contains('/') {
        bail!("invalid machine name");
    }
    if let Some(ctx) = &ctx {
        for id in [
            Some(ctx.space.as_str()),
            Some(ctx.tab.as_str()),
            ctx.terminal.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if let Some((owner, _)) = id.split_once('/') {
                if owner != machine {
                    bail!("context mixes machines {machine} and {owner}");
                }
            }
        }
    }
    let mut i = 0;
    while i < rewritten.len() {
        if rewritten[i] == "--on" {
            rewritten.drain(i..i + 2);
            continue;
        }
        if rewritten[i] == "--ctx" && i + 1 < rewritten.len() {
            let mut ctx: Value = serde_json::from_str(&rewritten[i + 1])?;
            map_ids(&mut ctx, &machine, false);
            ctx.as_object_mut()
                .context("invalid context")?
                .remove("machine");
            rewritten[i + 1] = ctx.to_string();
            i += 2;
        } else {
            if i > 0 && matches!(rewritten[i - 1].as_str(), "--tab" | "--space") {
                if let Some(raw) = rewritten[i].strip_prefix(&format!("{machine}/")) {
                    rewritten[i] = raw.into();
                }
            }
            i += 1;
        }
    }
    Ok(Some((machine, rewritten)))
}

pub fn dispatch(mode: &str) -> Result<Option<i32>> {
    if worker_root().is_some() {
        return Ok(None);
    }
    if !matches!(
        mode,
        "toggle"
            | "open"
            | "open-link"
            | "fs"
            | "app-find"
            | "app-current"
            | "app-preview"
            | "pick-file"
            | "app-list"
            | "app-remote-poll"
            | "app-remote-stage"
            | "app-remote-stat"
            | "app-remote-install-nvim"
    ) {
        return Ok(None);
    }
    let args: Vec<String> = crate::argv::args().skip(1).collect();
    let Some((machine, args)) = target(&args)? else {
        return Ok(None);
    };
    if mode == "app-remote-poll" {
        if let Some(runtime) = cached(&machine)? {
            pump(&runtime)?;
        }
        return Ok(Some(0));
    }
    let runtime = ensure(&machine)?;
    if mode == "app-remote-stat" {
        let file = cli::flag(&args, "--file")?.context("--file is required")?;
        println!("{}", worker(&runtime, "stat", json!({"path":file}))?);
        return Ok(Some(0));
    }
    if mode == "app-remote-stage" {
        stage_preview(&runtime, &args)?;
        return Ok(Some(0));
    }
    let args = if mode == "app-remote-install-nvim" {
        vec!["app-install-nvim".into()]
    } else {
        args
    };
    let request = serde_json::to_vec(&json!({"protocol":PROTOCOL,"args":args}))?;
    let argv = worker_argv(&runtime, "run");
    let remote_machine = machine.clone();
    let thread = thread::spawn(move || exec(&remote_machine, &argv, Some(&request), 600));
    let mut pump_error = None;
    while !thread.is_finished() {
        if let Err(e) = pump(&runtime) {
            pump_error = Some(e);
        }
        thread::sleep(Duration::from_millis(100));
    }
    let out = thread
        .join()
        .map_err(|_| anyhow::anyhow!("remote execution thread panicked"))??;
    if !out.status.success() {
        if let Some(e) = pump_error {
            eprintln!("herdr-nvim: {e:#}");
        }
        bail!("{machine}: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let reply: Value =
        serde_json::from_slice(&out.stdout).context("invalid remote command response")?;
    let mut stdout = reply["stdout"].as_str().unwrap_or_default().to_owned();
    if let Ok(mut value) = serde_json::from_str::<Value>(&stdout) {
        map_ids(&mut value, &machine, true);
        if value.get("nvim_missing").is_some() {
            value["nvim_missing"]["machine"] = json!(machine);
            value["nvim_missing"]["runtime"] = json!(runtime.root);
        }
        stdout = format!("{value}\n");
    }
    print!("{stdout}");
    eprint!("{}", reply["stderr"].as_str().unwrap_or_default());
    Ok(Some(reply["code"].as_i64().unwrap_or(1) as i32))
}

fn stage_preview(runtime: &Runtime, args: &[String]) -> Result<()> {
    let file = cli::flag(args, "--file")?.context("--file is required")?;
    let meta = worker(runtime, "stat", json!({"path":file}))?;
    let size = meta["size"].as_u64().context("file has no size")?;
    let limit: u64 = cli::flag(args, "--limit")?.unwrap_or("31457280").parse()?;
    if size > limit {
        bail!("{}: file is too big to preview", runtime.machine);
    }
    let dir = super::launch_record::mod_dir(&super::env::home_from_env()).join(".cache");
    fs::create_dir_all(&dir)?;
    let path = dir.join(crate::osfs::unique(".remote-"));
    let downloaded = (|| -> Result<()> {
        let mut output = fs::File::create(&path)?;
        for offset in (0..size).step_by(CHUNK) {
            let mut argv = worker_argv(runtime, "chunk");
            argv.extend([file.into(), offset.to_string(), CHUNK.to_string()]);
            let bytes = checked(&runtime.machine, &argv, None, 30)?;
            let wanted = (size - offset).min(CHUNK as u64) as usize;
            if bytes.len() != wanted {
                bail!("remote file changed during transfer; retry preview");
            }
            output.write_all(&bytes)?;
        }
        if worker(runtime, "stat", json!({"path":file}))? != meta {
            bail!("remote file changed during transfer; retry preview");
        }
        Ok(())
    })();
    if let Err(e) = downloaded {
        let _ = fs::remove_file(&path);
        return Err(e);
    }
    println!("{}", path.display());
    Ok(())
}

/// One worker request per invocation. stdout is exclusively its response.
pub fn worker_cmd() -> Result<()> {
    let args: Vec<String> = crate::argv::args().skip(2).collect();
    let op = args.first().map(String::as_str).unwrap_or_default();
    if op == "hello" {
        println!("{}", json!({"protocol":PROTOCOL}));
        return Ok(());
    }
    if op == "chunk" {
        let mut file = fs::File::open(args.get(1).context("no file")?)?;
        file.seek(SeekFrom::Start(args.get(2).context("no offset")?.parse()?))?;
        let count: usize = args.get(3).context("no count")?.parse()?;
        if count > CHUNK {
            bail!("chunk is too large");
        }
        std::io::copy(&mut file.take(count as u64), &mut std::io::stdout())?;
        return Ok(());
    }
    let request: Value =
        serde_json::from_reader(std::io::stdin().lock().take((8 * 1024 * 1024) + 1))?;
    let result = match op {
        "settings" => {
            atomic_json(
                &worker_root()
                    .context("no runtime")?
                    .join("app-settings.json"),
                &request,
            )?;
            json!({})
        }
        "run" => {
            if request["protocol"].as_u64() != Some(PROTOCOL as u64) {
                bail!("incompatible desktop/worker protocol");
            }
            let argv: Vec<String> = serde_json::from_value(request["args"].clone())?;
            let mut command = Command::new(env::current_exe()?);
            command
                .args(self_argv().context("no runtime")?.into_iter().skip(1))
                .args(argv)
                .stdin(Stdio::null());
            let out = command.output()?;
            json!({"code":out.status.code().unwrap_or(1),"stdout":String::from_utf8_lossy(&out.stdout),"stderr":String::from_utf8_lossy(&out.stderr)})
        }
        "poll" => {
            let mut requests = Vec::new();
            for entry in fs::read_dir(mailbox()?)?.flatten() {
                if entry.path().extension().is_none_or(|e| e != "request") {
                    continue;
                }
                let value: WindowRequest = serde_json::from_slice(&fs::read(entry.path())?)?;
                if value.expires < now() {
                    let _ = fs::remove_file(entry.path());
                    continue;
                }
                requests.push(serde_json::to_value(value)?);
            }
            json!(requests)
        }
        "reply" => {
            let id = request["id"].as_str().context("no request id")?;
            if !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                bail!("invalid request id");
            }
            let dir = mailbox()?;
            if request["no_reply"] != true {
                atomic_json(&dir.join(format!("{id}.reply")), &request["reply"])?;
            }
            let _ = fs::remove_file(dir.join(format!("{id}.request")));
            json!({})
        }
        "stat" => {
            let path = request["path"].as_str().context("no path")?;
            let m = fs::metadata(path).with_context(|| format!("cannot read {path}"))?;
            if !m.is_file() {
                bail!("not a regular file: {path}");
            }
            json!({"size":m.len(),"modified":format!("{:?}",m.modified()?)})
        }
        _ => bail!("unknown app-remote operation {op}"),
    };
    println!("{result}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespace_round_trip_preserves_paths_argv_and_labels() {
        let original = json!({"pane":"p1","terminal":"t1","props":{"tab":"tb1","preview":"/repo/a:b.png"},"argv":["/bin/nvim"],"labels":{"herdr.tab":"tb1"}});
        let mut value = original.clone();
        map_ids(&mut value, "box", true);
        assert_eq!(value["terminal"], "box/t1");
        assert_eq!(value["props"]["tab"], "box/tb1");
        assert_eq!(value["props"]["preview"], "/repo/a:b.png");
        map_ids(&mut value, "box", false);
        assert_eq!(value, original);
        assert_eq!(
            qualified_command("herdr-nvim.swap:tb1:%2Fa.png", "box"),
            "herdr-nvim.swap:box/tb1:%2Fa.png"
        );
    }

    #[test]
    fn remote_context_is_explicit_and_conflicting_machines_are_refused() {
        assert!(target(&["app-list".into(), "/local".into()])
            .unwrap()
            .is_none());
        let args = vec![
            "open".into(),
            "/same/path".into(),
            "--ctx".into(),
            json!({"space":"box/sp","tab":"box/tb","terminal":"box/t1","machine":"box"})
                .to_string(),
        ];
        let (machine, rewritten) = target(&args).unwrap().unwrap();
        assert_eq!(machine, "box");
        let ctx: Value = serde_json::from_str(&rewritten[3]).unwrap();
        assert_eq!(ctx["space"], "sp");
        assert_eq!(ctx["terminal"], "t1");
        let local = vec![
            "open".into(),
            "--ctx".into(),
            json!({"space":"sp","tab":"tb","terminal":"box/t1"}).to_string(),
        ];
        assert!(
            target(&local).unwrap().is_none(),
            "a remote agent does not move a local space"
        );
        let mixed = vec![
            "open".into(),
            "--ctx".into(),
            json!({"space":"box/sp","tab":"other/tb"}).to_string(),
        ];
        assert!(target(&mixed).is_err());
    }
}
