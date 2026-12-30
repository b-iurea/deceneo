//! What the node can read about itself.
//!
//! Everything comes from files of the kernel, under roots that the settings
//! can move, so tests read directories of their own. What cannot be read, or
//! does not make sense, is `None`: never a guess, never a zero.
//!
//! Sensors are found by their `name`: the numbers of `hwmon4` and `card1`
//! change from one boot to the next.
//!
//! These functions block. The disks can block for ever (asking a dead disk for
//! its free space does not return), so they are asked in a thread of their own
//! that is given a limited time and is not started again while it is stuck.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use deceneo_proto::{Disk, Telemetry};

use crate::settings::Settings;

/// How long the disks may take, all together.
const DISK_LIMIT: Duration = Duration::from_secs(2);

/// What manufacturers leave in the fields they do not fill in.
const FILLERS: [&str; 8] = [
    "",
    "default string",
    "n/a",
    "none",
    "not specified",
    "system manufacturer",
    "system product name",
    "to be filled by o.e.m.",
];

/// Where to read.
#[derive(Debug, Clone)]
pub struct Sources {
    pub sysfs: PathBuf,
    pub proc: PathBuf,
    pub os_release: PathBuf,
    pub lan_interface: String,
}

impl Sources {
    pub fn new(settings: &Settings) -> Self {
        Self {
            sysfs: settings.sysfs_root.clone(),
            proc: settings.proc_root.clone(),
            os_release: settings.os_release_path.clone(),
            lan_interface: settings.lan_interface.clone(),
        }
    }

    /// Whether the network card wakes the node on a magic packet.
    pub fn wake_on_lan(&self) -> Option<bool> {
        let card = self.sysfs.join("class/net").join(&self.lan_interface);
        match read(&card.join("device/power/wakeup"))?.as_str() {
            "enabled" => Some(true),
            "disabled" => Some(false),
            _ => None,
        }
    }

    /// Seconds since the boot.
    pub fn uptime_s(&self) -> Option<u64> {
        let text = read(&self.proc.join("uptime"))?;
        let (seconds, _) = text.split_once('.')?;
        seconds.parse().ok()
    }

    pub fn hostname(&self) -> Option<String> {
        read(&self.proc.join("sys/kernel/hostname"))
    }

    pub fn kernel(&self) -> Option<String> {
        read(&self.proc.join("sys/kernel/osrelease"))
    }

    fn os(&self) -> Option<String> {
        let text = read(&self.os_release)?;
        let name = text
            .lines()
            .find_map(|line| line.strip_prefix("PRETTY_NAME="))?;
        Some(name.trim_matches('"').to_owned()).filter(|name| !name.is_empty())
    }

    /// Total and used bytes. Used is what programs could not get: the memory
    /// the kernel only borrows for its caches does not count.
    fn memory(&self) -> Option<(u64, u64)> {
        let text = read(&self.proc.join("meminfo"))?;
        let field = |name: &str| -> Option<u64> {
            let rest = text.lines().find_map(|line| line.strip_prefix(name))?;
            let kib: u64 = rest.strip_suffix("kB")?.trim().parse().ok()?;
            kib.checked_mul(1024)
        };
        let total = field("MemTotal:")?;
        Some((total, total.checked_sub(field("MemAvailable:")?)?))
    }

    /// What the processors have done since the boot.
    fn cpu_ticks(&self) -> Option<Ticks> {
        let text = read(&self.proc.join("stat"))?;
        let fields = text.lines().find_map(|line| line.strip_prefix("cpu "))?;
        // user nice system idle iowait irq softirq steal; what follows is
        // counted in the first two already.
        let fields: Vec<u64> = fields
            .split_whitespace()
            .take(8)
            .map(|field| field.parse().ok())
            .collect::<Option<_>>()?;
        Some(Ticks {
            total: fields.iter().sum(),
            idle: fields.get(3)?.checked_add(*fields.get(4)?)?,
        })
    }

    /// The directory of the sensors of the chip called `name`.
    fn chip(&self, name: &str) -> Option<PathBuf> {
        children(&self.sysfs.join("class/hwmon"))
            .into_iter()
            .find(|chip| read(&chip.join("name")).as_deref() == Some(name))
    }

    /// The temperature labelled `label`, or the first one of the chip.
    fn temperature(&self, chip: &str, label: &str) -> Option<f64> {
        let chip = self.chip(chip)?;
        let labelled = children(&chip).into_iter().find_map(|file| {
            let name = file.file_name()?.to_str()?;
            let sensor = name.strip_prefix("temp")?.strip_suffix("_label")?;
            (read(&file)? == label).then(|| format!("temp{sensor}_input"))
        });
        let file = labelled.unwrap_or_else(|| "temp1_input".to_owned());
        let millidegrees: f64 = number(&chip.join(file))?;
        Some(millidegrees / 1000.0)
    }

    /// The power of the package in watts, and the sensor it comes from.
    fn package_power(&self) -> Option<(f64, String)> {
        let chip = self.chip("amdgpu")?;
        let label = read(&chip.join("power1_label")).map_or_else(String::new, |label| label + " ");
        ["power1_average", "power1_input"]
            .into_iter()
            .find_map(|file| {
                let microwatts: f64 = number(&chip.join(file))?;
                Some((microwatts / 1e6, format!("amdgpu {label}({file})")))
            })
    }

    fn gpu_busy_percent(&self) -> Option<f64> {
        children(&self.sysfs.join("class/drm"))
            .into_iter()
            // `card1`, not its connectors (`card1-DP-1`).
            .filter(|card| {
                let name = card.file_name().and_then(|name| name.to_str());
                let number = name.and_then(|name| name.strip_prefix("card"));
                number.is_some_and(|number| number.parse::<u32>().is_ok())
            })
            .find_map(|card| number(&card.join("device/gpu_busy_percent")))
    }

    /// A field of the firmware's description, unless it is a filler.
    fn dmi(&self, field: &str) -> Option<String> {
        let text = read(&self.sysfs.join("class/dmi/id").join(field))?;
        let is_filler = FILLERS.contains(&text.to_lowercase().as_str());
        (!is_filler).then_some(text)
    }

    fn board(&self) -> Option<String> {
        match (self.dmi("board_vendor"), self.dmi("board_name")) {
            (Some(vendor), Some(name)) => Some(format!("{vendor} {name}")),
            (vendor, name) => vendor.or(name),
        }
    }

    fn bios(&self) -> Option<String> {
        let version = self.dmi("bios_version")?;
        Some(match self.dmi("bios_date") {
            Some(date) => format!("{version} ({date})"),
            None => version,
        })
    }
}

/// The text of a small file, without the spaces around it.
fn read(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    Some(text.trim().to_owned())
}

fn number<T: std::str::FromStr>(path: &Path) -> Option<T> {
    read(path)?.parse().ok()
}

/// What is in a directory, in the order of the names: the same choice at
/// every reading.
fn children(directory: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path()))
        .collect();
    paths.sort();
    paths
}

#[derive(Debug, Clone, Copy)]
struct Ticks {
    total: u64,
    idle: u64,
}

/// The share of time spent working between two readings.
fn busy_percent(before: Ticks, now: Ticks) -> Option<f64> {
    let total = now.total.checked_sub(before.total)?;
    let idle = now.idle.checked_sub(before.idle)?;
    let busy = total.checked_sub(idle)?;
    #[allow(
        clippy::cast_precision_loss,
        reason = "ticks between two readings, far below 2^52"
    )]
    let percent = 100.0 * busy as f64 / total as f64;
    (total > 0).then_some(percent)
}

/// Reads the sensors, remembering what it needs from one time to the next.
pub struct Reader {
    sources: Sources,
    ticks: Option<Ticks>,
    disks: Disks,
}

impl Reader {
    pub fn new(sources: Sources) -> Self {
        Self {
            sources,
            ticks: None,
            disks: Disks::default(),
        }
    }

    pub fn read(&mut self) -> Telemetry {
        let sources = &self.sources;
        let ticks = sources.cpu_ticks();
        let before = std::mem::replace(&mut self.ticks, ticks);
        let memory = sources.memory();
        let power = sources.package_power();
        let mounts = read(&sources.proc.join("mounts"));
        Telemetry {
            cpu_percent: before
                .zip(ticks)
                .and_then(|(before, now)| busy_percent(before, now)),
            mem_total_bytes: memory.map(|(total, _)| total),
            mem_used_bytes: memory.map(|(_, used)| used),
            cpu_temp_c: sources.temperature("k10temp", "Tctl"),
            gpu_temp_c: sources.temperature("amdgpu", "edge"),
            gpu_busy_percent: sources.gpu_busy_percent(),
            package_power_w: power.as_ref().map(|(watts, _)| *watts),
            power_source: power.map(|(_, source)| source),
            disks: mounts
                .and_then(|mounts| self.disks.read(local_mounts(&mounts), DISK_LIMIT, space)),
            kernel: sources.kernel(),
            os: sources.os(),
            board: sources.board(),
            bios: sources.bios(),
            uptime_s: sources.uptime_s(),
            wake_on_lan: sources.wake_on_lan(),
        }
    }
}

/// The disks, each asked by a thread of its own.
#[derive(Default)]
struct Disks {
    /// The ones that have not answered yet: not asked again until they do, or
    /// a dead disk would collect one thread at every reading.
    stuck: BTreeMap<PathBuf, mpsc::Receiver<Option<Disk>>>,
}

impl Disks {
    /// Asks every disk with `ask` and waits at most `limit` in all. A disk
    /// that cannot be read is left out; `None` if there are disks and none
    /// could be read.
    fn read(
        &mut self,
        mounts: Vec<PathBuf>,
        limit: Duration,
        ask: impl Fn(&Path) -> Option<Disk> + Clone + Send + 'static,
    ) -> Option<Vec<Disk>> {
        self.stuck
            .retain(|_, answer| matches!(answer.try_recv(), Err(mpsc::TryRecvError::Empty)));
        let deadline = Instant::now() + limit;
        let there_are_disks = !mounts.is_empty();
        let mut asked = Vec::new();
        for mount in mounts {
            if self.stuck.contains_key(&mount) {
                continue;
            }
            let (sender, answer) = mpsc::channel();
            let path = mount.clone();
            let ask = ask.clone();
            // Without a thread there is no answer, and `sender` is dropped.
            let _ = std::thread::Builder::new().spawn(move || {
                // Nobody listens any more if it took too long.
                let _ = sender.send(ask(&path));
            });
            asked.push((mount, answer));
        }
        let mut disks = Vec::new();
        for (mount, answer) in asked {
            match answer.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(disk) => disks.extend(disk),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    tracing::warn!(mount = %mount.display(), "a disk does not answer");
                    self.stuck.insert(mount, answer);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {}
            }
        }
        (!disks.is_empty() || !there_are_disks).then_some(disks)
    }
}

fn space(mount: &Path) -> Option<Disk> {
    let space = rustix::fs::statvfs(mount).ok()?;
    let total_bytes = space.f_blocks.checked_mul(space.f_frsize)?;
    let free_bytes = space.f_bfree.checked_mul(space.f_frsize)?;
    Some(Disk {
        mount: mount.to_str()?.to_owned(),
        total_bytes,
        used_bytes: total_bytes.checked_sub(free_bytes)?,
    })
}

/// The mounted file systems that are on a disk of this machine, each device
/// once, from the text of `/proc/mounts`.
fn local_mounts(mounts: &str) -> Vec<PathBuf> {
    let mut devices = Vec::new();
    let mut paths = Vec::new();
    for line in mounts.lines() {
        let mut fields = line.split(' ');
        let (Some(device), Some(mount)) = (fields.next(), fields.next()) else {
            continue;
        };
        // A loop device is a file of a disk that is listed already, and
        // `/dev/fuse` is a program.
        let is_disk = device.starts_with("/dev/")
            && !device.starts_with("/dev/loop")
            && device != "/dev/fuse";
        // The first mount of a device is the one people know it by; the others
        // are parts of it (the ones systemd makes to protect a service).
        if is_disk && !devices.contains(&device) {
            devices.push(device);
            paths.push(unescape(mount));
        }
    }
    paths
}

/// `/proc/mounts` writes spaces and backslashes as `\040`.
fn unescape(field: &str) -> PathBuf {
    let mut rest = field.as_bytes();
    let mut path = Vec::with_capacity(rest.len());
    while let Some((&first, tail)) = rest.split_first() {
        let code = tail
            .get(..3)
            .filter(|_| first == b'\\')
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        match code {
            Some(byte) => {
                path.push(byte);
                rest = tail.get(3..).unwrap_or_default();
            }
            None => {
                path.push(first);
                rest = tail;
            }
        }
    }
    PathBuf::from(OsString::from_vec(path))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests")]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[test]
    fn a_device_is_listed_once_and_only_if_it_is_a_local_disk() {
        let mounts = "\
sysfs /sys sysfs rw 0 0
/dev/nvme1n1p2 / ext4 rw,relatime 0 0
/dev/nvme1n1p2 /var/lib/deceneo ext4 rw 0 0
tmpfs /run tmpfs rw 0 0
/dev/nvme0n1p1 /mnt/models ext4 rw 0 0
/dev/nvme1n1p1 /boot/efi vfat rw 0 0
/dev/loop3 /snap/core/1 squashfs ro 0 0
nas:/share /mnt/nas nfs4 rw 0 0
//nas/share /mnt/smb cifs rw 0 0
/dev/fuse /run/user/1000/doc fuse.portal rw 0 0
/dev/mapper/vg-data /mnt/with\\040space\\134 xfs rw 0 0
overlay /var/lib/containers/x overlay rw 0 0
broken
";
        assert_eq!(
            local_mounts(mounts),
            ["/", "/mnt/models", "/boot/efi", "/mnt/with space\\"].map(PathBuf::from)
        );
    }

    #[test]
    fn the_space_of_a_disk_is_total_and_used() {
        let root = space(Path::new("/")).unwrap();
        assert_eq!(root.mount, "/");
        assert!(root.total_bytes > 0);
        assert!(root.used_bytes <= root.total_bytes);
        assert_eq!(space(Path::new("/nonexistent")), None);
    }

    /// Asks a disk, but `/dead` does not answer as long as the test holds
    /// `gate`.
    fn behind(gate: &Arc<Mutex<()>>) -> impl Fn(&Path) -> Option<Disk> + Clone + 'static {
        let gate = Arc::clone(gate);
        move |mount| {
            let _open = (mount == Path::new("/dead")).then(|| gate.lock().unwrap());
            Some(Disk {
                mount: mount.to_str()?.to_owned(),
                total_bytes: 2,
                used_bytes: 1,
            })
        }
    }

    fn names(disks: Option<Vec<Disk>>) -> Vec<String> {
        disks.unwrap().into_iter().map(|disk| disk.mount).collect()
    }

    #[test]
    fn a_disk_that_hangs_costs_only_its_own_value() {
        let mounts = || ["/dead", "/a", "/b"].map(PathBuf::from).to_vec();
        let gate = Arc::new(Mutex::new(()));
        let closed = gate.lock().unwrap();
        let ask = behind(&gate);
        let mut disks = Disks::default();
        // This one waits as long as it may: enough for the others to answer.
        let limit = Duration::from_secs(1);
        assert_eq!(
            names(disks.read(mounts(), limit, ask.clone())),
            ["/a", "/b"]
        );
        // Still hanging: not asked again, and nobody waits for it.
        let limit = Duration::from_secs(20);
        let started = Instant::now();
        assert_eq!(
            names(disks.read(mounts(), limit, ask.clone())),
            ["/a", "/b"]
        );
        assert!(started.elapsed() < limit / 2);
        assert_eq!(disks.stuck.len(), 1);
        // It comes back.
        drop(closed);
        while disks
            .stuck
            .values()
            .any(|answer| answer.try_recv().is_err())
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            names(disks.read(mounts(), limit, ask)),
            ["/dead", "/a", "/b"]
        );
    }

    #[test]
    fn disks_that_all_hang_are_not_an_empty_list() {
        let gate = Arc::new(Mutex::new(()));
        let _closed = gate.lock().unwrap();
        let ask = behind(&gate);
        let mut disks = Disks::default();
        let mounts = vec![PathBuf::from("/dead")];
        let limit = Duration::from_millis(5);
        assert_eq!(disks.read(mounts, limit, ask.clone()), None);
        assert_eq!(disks.read(Vec::new(), DISK_LIMIT, ask), Some(Vec::new()));
    }
}
