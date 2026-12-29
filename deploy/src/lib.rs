pub mod alert;
pub mod autodeploy;
mod billing;
mod cli;
mod drift;
mod export_filter;
mod handoff;
mod host;
mod inventory;
mod regen;
pub mod reload;
mod site_patch;
mod snapshot;
mod snapshot_record;

pub use cli::{main_entry, Tool};
pub use host::{health, http_get, systemctl_args, unit_active, Host};
pub(crate) use host::{normalize_mapped_ipv4, socket_address};
use serde_json::{json, Value};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    net::IpAddr,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// The inventory guard's decision on a served configuration and a candidate,
/// exposed so the release evidence test can drive it on recorded bytes without
/// a runtime or a box. It reads the same root files the deploy reads: the
/// released declarations with their hashes and the sweep's dead-model list.
#[doc(hidden)]
pub fn check_inventory(root: &Path, slot: &str, candidate: &Path) -> Result<()> {
    inventory::check(root, slot, candidate)
}

#[derive(Clone, Copy)]
pub enum ProbeModels<'a> {
    Free(&'a [String]),
    Billed(&'a str),
}

pub trait Runtime {
    fn systemctl(&mut self, action: &str, slot: &str) -> Result<Value>;
    fn check(&mut self, binary: &Path, config: &Path) -> Result<String>;
    fn health(&mut self, listen: &str) -> Result<bool>;
    fn slot_health(&mut self, listen: &str, pid: &str) -> Result<bool>;
    /// The canonical free models the active slot (alone on `listen` before
    /// any candidate starts) lists for the probe key under the free-only
    /// header. `None` when the slot cannot be read or no file-backed probe
    /// key is available: that is no evidence about a candidate.
    fn active_free_models(&mut self, listen: &str, config: &[u8]) -> Result<Option<usize>>;
    /// The same count for the candidate, through the socket its PID owns.
    fn candidate_free_models(&mut self, listen: &str, pid: &str, config: &[u8]) -> Result<usize>;
    fn slot_inference(
        &mut self,
        listen: &str,
        pid: &str,
        config: &[u8],
        live_config: &[u8],
        probes: ProbeModels<'_>,
    ) -> Result<()>;
    fn sleep(&mut self, seconds: f64);
}

fn stable_pid(state: &Value) -> Option<&str> {
    let pid = state["MainPID"].as_str()?;
    (state["ActiveState"] == "active"
        && state["NRestarts"] == "0"
        && pid.bytes().all(|c| c.is_ascii_digit())
        && pid.bytes().any(|c| c != b'0'))
    .then_some(pid)
}

pub fn atomic_write(
    path: &Path,
    writer: impl FnOnce(&mut File) -> io::Result<()>,
    mode: u32,
) -> io::Result<()> {
    let parent = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let (temporary, mut output) = loop {
        let name = temporary_path(path);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&name)
        {
            Ok(file) => break (Temporary(name), file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    writer(&mut output)?;
    output.flush()?;
    output.sync_all()?;
    output.set_permissions(fs::Permissions::from_mode(mode))?;
    drop(output);
    fs::rename(&temporary.0, path)
}
pub(crate) fn file_sha256(path: &Path) -> Result<String> {
    use sha2::Digest;
    let mut input = File::open(path)?;
    let mut hasher = sha2::Sha256::new();
    let mut block = [0_u8; 65536];
    loop {
        let count = io::Read::read(&mut input, &mut block)?;
        if count == 0 {
            break;
        }
        hasher.update(&block[..count]);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest.iter() {
        out.push_str(&format!("{byte:02x}"));
    }
    Ok(out)
}

fn temporary_path(path: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    path.with_file_name(format!(
        ".{}.{}-{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}
struct Temporary(PathBuf);
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
struct SlotFile {
    path: PathBuf,
    backup: Option<PathBuf>,
    replaced: bool,
}
impl SlotFile {
    fn preserve(path: PathBuf) -> Result<Self> {
        let backup = loop {
            let name = temporary_path(&path);
            match fs::hard_link(&path, &name) {
                Ok(()) => break Some(name),
                Err(error) if error.kind() == io::ErrorKind::NotFound => break None,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(format!(
                        "cannot preserve inactive slot file {}: {error}",
                        path.display()
                    )
                    .into());
                }
            }
        };
        Ok(Self {
            path,
            backup,
            replaced: false,
        })
    }
    fn install(
        &mut self,
        writer: impl FnOnce(&mut File) -> io::Result<()>,
        mode: u32,
    ) -> io::Result<()> {
        atomic_write(&self.path, writer, mode)?;
        self.replaced = true;
        Ok(())
    }
    fn restore(&mut self) -> Result<()> {
        if !self.replaced {
            return Ok(());
        }
        if let Some(backup) = self.backup.take() {
            fs::rename(&backup, &self.path).map_err(|error| {
                format!(
                    "{}: {error}; previous file retained at {}",
                    self.path.display(),
                    backup.display()
                )
            })?;
        } else if let Err(error) = fs::remove_file(&self.path) {
            if error.kind() != io::ErrorKind::NotFound {
                return Err(format!("{}: {error}", self.path.display()).into());
            }
        }
        Ok(())
    }
}
impl Drop for SlotFile {
    fn drop(&mut self) {
        if let Some(backup) = &self.backup {
            let _ = fs::remove_file(backup);
        }
    }
}
pub fn address_parts(listen: &str) -> Result<(IpAddr, i64)> {
    let (address, _, port) = scoped_address_parts(listen)?;
    Ok((address, port))
}
pub(crate) fn scoped_address_parts(listen: &str) -> Result<(IpAddr, Option<&str>, i64)> {
    let (host, port) = listen
        .rsplit_once(':')
        .ok_or("not enough values to unpack (expected 2, got 1)")?;
    let host = host.trim_matches(['[', ']']);
    let (ip, scope) = host
        .split_once('%')
        .map_or((host, None), |(ip, scope)| (ip, Some(scope)));
    let address: IpAddr = ip
        .parse()
        .map_err(|_| format!("'{host}' does not appear to be an IPv4 or IPv6 address"))?;
    if scope.is_some_and(|scope| scope.is_empty() || scope.contains('%'))
        || (scope.is_some() && address.is_ipv4())
    {
        return Err(format!("'{host}' does not appear to be an IPv4 or IPv6 address").into());
    }
    let unspecified = address.is_unspecified();
    let address = if unspecified {
        if address.is_ipv4() {
            IpAddr::from([127, 0, 0, 1])
        } else {
            IpAddr::from(std::net::Ipv6Addr::LOCALHOST)
        }
    } else {
        address
    };
    let port = port
        .trim()
        .parse()
        .map_err(|_| format!("invalid literal for int() with base 10: '{port}'"))?;
    Ok((address, if unspecified { None } else { scope }, port))
}
pub struct Deployment<R> {
    pub root: PathBuf,
    pub runtime: R,
}
impl<R: Runtime> Deployment<R> {
    pub fn new(root: PathBuf, runtime: R) -> Self {
        Self { root, runtime }
    }
    pub fn active_slots(&mut self) -> Result<Vec<String>> {
        let mut active = Vec::new();
        for slot in ["a", "b"] {
            if self.runtime.systemctl("is-active", slot)? == true {
                active.push(slot.into());
            }
        }
        Ok(active)
    }
    fn recorded_slot(&self) -> Option<String> {
        let record: Value =
            serde_json::from_slice(&fs::read(self.root.join("active.json")).ok()?).ok()?;
        match record["slot"].as_str() {
            Some(slot @ ("a" | "b")) => Some(slot.into()),
            _ => None,
        }
    }
    pub fn record(&self) -> Result<Option<Value>> {
        let bytes = match fs::read(self.root.join("active.json")) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let record: Value = serde_json::from_slice(&bytes)?;
        if !matches!(record["slot"].as_str(), Some("a" | "b")) {
            return Err("invalid recorded active slot".into());
        }
        address_parts(
            record["listen"]
                .as_str()
                .ok_or("invalid recorded listen address")?,
        )?;
        Ok(Some(record))
    }
    pub fn status(&mut self) -> Result<Value> {
        let record = self.record()?;
        let active = self.active_slots()?;
        let healthy = if let Some(record) = &record {
            self.runtime.health(record["listen"].as_str().unwrap())?
        } else {
            false
        };
        Ok(json!({"active":active,"recorded":record,"healthy":healthy}))
    }
    pub fn guard(&mut self) -> Result<()> {
        if !self.active_slots()?.is_empty() {
            return Ok(());
        }
        if let Some(record) = self.record()? {
            if !self.runtime.health(record["listen"].as_str().unwrap())? {
                self.runtime
                    .systemctl("start", record["slot"].as_str().unwrap())?;
            }
        }
        Ok(())
    }
    fn wait_for_slot_health(&mut self, listen: &str, pid: &str) -> Result<()> {
        for _ in 0..60 {
            if self.runtime.slot_health(listen, pid)? {
                return Ok(());
            }
            self.runtime.sleep(0.5);
        }
        Err("new slot health check timed out".into())
    }
    pub fn deploy(
        &mut self,
        binary: &Path,
        config: &Path,
        canary: f64,
        billing_acks: &[String],
        probes: ProbeModels<'_>,
        allow_free_model_drop: bool,
    ) -> Result<String> {
        let resolve = |path: &Path| -> io::Result<PathBuf> {
            Ok(fs::canonicalize(path).unwrap_or(if path.is_absolute() {
                path.to_owned()
            } else {
                std::env::current_dir()?.join(path)
            }))
        };
        let binary = resolve(binary)?;
        let config = resolve(config)?;
        let listen = self.runtime.check(&binary, &config)?;
        address_parts(&listen)?;
        let active = self.active_slots()?;
        if active.len() > 1 {
            return Err(
                "both slots are active; inspect status and stop the unwanted slot first".into(),
            );
        }
        let old = active.first().map(String::as_str);
        let candidate = fs::read(&config)?;
        // Read the active slot's free catalog before the candidate starts:
        // afterwards both slots share `listen` and a read could reach either.
        // Only a file-backed probe key resolves here: `env:` references read
        // the candidate's process, which does not exist yet, so they skip
        // the comparison rather than guess a key.
        let active_free = match (old, &probes, allow_free_model_drop) {
            (Some(_), ProbeModels::Free(_), false) => {
                self.runtime.active_free_models(&listen, &candidate)?
            }
            _ => None,
        };
        let live_config = if let Some(slot) = old {
            // Structural inventory first: a candidate that drops a served
            // model, leg or credential is a smaller catalog, not a changed
            // class, and the billing gate below would never see it.
            inventory::check(&self.root, slot, &config)?;
            let live_config = billing::check(&self.root, slot, &candidate, billing_acks)?;
            if let ProbeModels::Billed(model) = probes {
                handoff::check_billed_model(&candidate, model)?;
            }
            Some(live_config)
        } else {
            if !billing_acks.is_empty() {
                return Err("cannot acknowledge billing changes without an active slot".into());
            }
            None
        };
        let idle = match old {
            Some("a") => "b",
            Some(_) => "a",
            // With nothing running, stage over the slot the record does not
            // name so a failed deploy leaves a working recovery build.
            None => match self.recorded_slot().as_deref() {
                Some("a") => "b",
                // A record without a usable slot cannot identify a recovery
                // build; a successful deploy rewrites it, so do not block.
                _ => "a",
            },
        };
        let mut source_binary = File::open(binary)?;
        let mut target_binary =
            SlotFile::preserve(self.root.join(format!("bin/llmux-server-{idle}")))?;
        let mut target_config = SlotFile::preserve(self.root.join(format!("llmux-{idle}.toml")))?;
        let mut starting_idle = false;
        let mut stopping_old = false;
        let mut recorded_new = false;
        let result = (|| -> Result<()> {
            target_binary.install(
                |output| io::copy(&mut source_binary, output).map(|_| ()),
                0o700,
            )?;
            target_config.install(|output| output.write_all(&candidate), 0o600)?;
            if self
                .runtime
                .check(&target_binary.path, &target_config.path)?
                != listen
            {
                return Err("installed configuration changed its listen address".into());
            }
            starting_idle = true;
            self.runtime.systemctl("start", idle)?;
            let mut last_pid = None;
            for sample in 0..7 {
                if sample > 0 {
                    self.runtime.sleep(0.5);
                }
                let state = self.runtime.systemctl("show", idle)?;
                match stable_pid(&state) {
                    Some(current) if last_pid.as_deref().is_none_or(|pid| pid == current) => {
                        last_pid = Some(current.to_owned());
                    }
                    _ => {
                        return Err(
                            "new slot did not remain active without restarts during settle window"
                                .into(),
                        );
                    }
                }
            }
            let pid = last_pid.unwrap_or_default();
            self.wait_for_slot_health(&listen, &pid)?;
            if let (Some(active_free), ProbeModels::Free(_)) = (active_free, &probes) {
                let candidate_free = self
                    .runtime
                    .candidate_free_models(&listen, &pid, &candidate)?;
                // Twice compared, never divided: integer division rounded half
                // down, so 1 -> 0 and 3 -> 1 passed as "at least half".
                if candidate_free * 2 < active_free {
                    return Err(format!(
                        "new slot exposes far fewer free models than the active slot: {active_free} -> {candidate_free}"
                    )
                    .into());
                }
            }
            if let Some(live_config) = &live_config {
                self.runtime
                    .slot_inference(&listen, &pid, &candidate, live_config, probes)?;
            }
            let mut canary_left = canary;
            while canary_left > 0.0 {
                let step = canary_left.min(0.5);
                self.runtime.sleep(step);
                canary_left -= step;
                let state = self.runtime.systemctl("show", idle)?;
                if stable_pid(&state) != Some(pid.as_str()) {
                    return Err("new slot did not remain stable during the canary window".into());
                }
            }
            if let (Some(old), Some(live_config)) = (old, &live_config) {
                if canary > 0.0 {
                    self.wait_for_slot_health(&listen, &pid)?;
                    self.runtime
                        .slot_inference(&listen, &pid, &candidate, live_config, probes)?;
                }
                let state = self.runtime.systemctl("show", idle)?;
                if stable_pid(&state) != Some(pid.as_str()) {
                    return Err("new slot did not remain active through the handoff check".into());
                }
                stopping_old = true;
                self.runtime.systemctl("stop", old)?;
            }
            let record = format!(
                "{{\"slot\": {}, \"listen\": {}}}",
                serde_json::to_string(idle)?,
                serde_json::to_string(&listen)?
            );
            atomic_write(
                &self.root.join("active.json"),
                |output| output.write_all(record.as_bytes()),
                0o600,
            )?;
            recorded_new = true;
            self.runtime.systemctl("enable", idle)?;
            self.runtime
                .systemctl("disable", if idle == "a" { "b" } else { "a" })?;
            Ok(())
        })();
        if let Err(error) = result {
            if stopping_old {
                return Err(format!(
                    "handoff reached old-slot stop; new slot remains running; inspect status: {error}"
                )
                .into());
            }
            let mut error = if starting_idle {
                if let Err(cleanup) = self.runtime.systemctl("stop", idle) {
                    let mut message = format!(
                        "deployment failed: {error}; new slot cleanup also failed: {cleanup}"
                    );
                    for file in [&mut target_binary, &mut target_config] {
                        if let Some(backup) = file.backup.take() {
                            message.push_str(&format!(
                                "; previous {} retained at {}",
                                file.path.display(),
                                backup.display()
                            ));
                        }
                    }
                    return Err(message.into());
                }
                format!("deployment failed; old slot unchanged: {error}").into()
            } else {
                error
            };
            if !recorded_new {
                for file in [&mut target_binary, &mut target_config] {
                    if let Err(restore) = file.restore() {
                        error =
                            format!("{error}; inactive slot restoration failed: {restore}").into();
                    }
                }
            }
            return Err(error);
        }
        Ok(idle.into())
    }
}
mod probe;
pub use probe::probe_entry;
