//! The record of every VM vitro started, and the lock that keeps two of them from
//! writing the same directory at once.
//!
//! A record is trusted only as far as the process it names still exists *and*
//! still has the start time it had when the record was written. A PID on its
//! own is a reusable number, and acting on a stale one means signalling
//! whatever inherited it.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use fs4::fs_std::FileExt;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::{Backend, Golden, Guest};

pub const RECORD_FILE: &str = "vm.json";
const LOCK_FILE: &str = "vitro.lock";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmRecord {
    pub name: String,
    /// The `[images.*]` key this VM was started from.
    pub image: String,
    pub backend: Backend,
    /// Which family of guest is inside. Defaulted rather than required so a
    /// record written before vitro tracked this still reads.
    #[serde(default)]
    pub guest: Guest,
    pub pid: u32,
    /// Guards against PID reuse: a recycled PID will not have this start time.
    pub pid_start_time: u64,
    pub ssh_host: String,
    pub ssh_port: u16,
    pub ssh_user: String,
    pub golden: Golden,
    pub dir: PathBuf,
    /// Where the monitor socket ended up. Not always inside `dir`: a deep
    /// path overflows `sun_path`, and Windows has no Unix sockets at all.
    #[serde(default)]
    pub qmp_socket: Option<PathBuf>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    Running,
    /// The record outlived its process. Safe to clean up.
    Dead,
}

/// How liveness is decided, behind a trait so the rule can be tested without
/// spawning anything.
pub trait ProcessProbe {
    /// `None` when no such process exists.
    fn start_time(&self, pid: u32) -> Option<u64>;
}

/// The real probe. `sysinfo` covers both `kill(pid, 0)` on Unix and
/// `OpenProcess` on Windows, which matters because vitro detaches its children
/// and so can never `wait` for them.
pub struct SysinfoProbe {
    system: sysinfo::System,
}

impl SysinfoProbe {
    pub fn new() -> Self {
        let mut system = sysinfo::System::new();
        // Command lines are not collected by the default refresh, and finding
        // the process behind a Lume guest is a search through them.
        system.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::All,
            true,
            sysinfo::ProcessRefreshKind::new()
                .with_cmd(sysinfo::UpdateKind::Always)
                .with_exe(sysinfo::UpdateKind::Always),
        );
        Self { system }
    }
}

impl Default for SysinfoProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessProbe for SysinfoProbe {
    fn start_time(&self, pid: u32) -> Option<u64> {
        let seen = self
            .system
            .process(sysinfo::Pid::from_u32(pid))
            .map(|p| p.start_time())
            // What sysinfo reports for a process it could not inspect.
            .filter(|start| *start != 0);
        #[cfg(target_os = "macos")]
        let seen = seen.or_else(|| kernel_start_time(pid));
        seen
    }
}

/// The start time the kernel's process table holds, for a process `sysinfo`
/// cannot see.
///
/// A macOS sandbox refuses `proc_pidinfo`, which `sysinfo` relies on, for every
/// process the sandboxed command did not start. A running guest then looks
/// gone, and a guest that looks gone loses its record and its disk while QEMU
/// keeps its memory. The process table stays readable in there, and holds the
/// same start time.
#[cfg(target_os = "macos")]
fn kernel_start_time(pid: u32) -> Option<u64> {
    use std::ffi::{c_int, c_uint, c_void};

    extern "C" {
        fn sysctl(
            name: *mut c_int,
            name_len: c_uint,
            old: *mut c_void,
            old_len: *mut usize,
            new: *mut c_void,
            new_len: usize,
        ) -> c_int;
    }
    const CTL_KERN: c_int = 1;
    const KERN_PROC: c_int = 14;
    const KERN_PROC_PID: c_int = 1;
    // `struct kinfo_proc` from <sys/sysctl.h> on 64-bit macOS, which the libc
    // crate does not define: its size, and where two of its fields sit.
    const SIZE: usize = 648;
    const START_SECONDS: std::ops::Range<usize> = 0..8;
    const STATUS: usize = 36;
    const ZOMBIE: u8 = 5;

    let mut name = [
        CTL_KERN,
        KERN_PROC,
        KERN_PROC_PID,
        c_int::try_from(pid).ok()?,
    ];
    let mut info = [0u8; SIZE];
    let mut len = SIZE;
    // SAFETY: `name` and `info` outlive the call, and both lengths are theirs.
    let status = unsafe {
        sysctl(
            name.as_mut_ptr(),
            name.len() as c_uint,
            info.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    // A PID nobody has is a success that returns nothing.
    if status != 0 || len != SIZE || info[STATUS] == ZOMBIE {
        return None;
    }
    let seconds = i64::from_ne_bytes(info[START_SECONDS].try_into().ok()?);
    u64::try_from(seconds).ok()
}

impl SysinfoProbe {
    /// The newest process whose command line contains every one of `arguments`
    /// as an argument of its own.
    ///
    /// For a guest vitro did not start itself: `lume` detaches and reports no
    /// PID, but the process holding the VM is still there to be found, and
    /// finding it is what lets a Lume guest use the same liveness rules as
    /// every other one. Newest, because a name may have been used before.
    ///
    /// Whole arguments rather than a substring of the joined line: a VM called
    /// `mac` would otherwise match the process running `mac-test`, and vitro
    /// would record another VM's PID as its own.
    pub fn find_by_command(&self, arguments: &[&str]) -> Option<(u32, u64)> {
        self.system
            .processes()
            .values()
            .filter(|process| {
                let argv: Vec<String> = process
                    .cmd()
                    .iter()
                    .map(|part| part.to_string_lossy().into_owned())
                    .collect();
                arguments.iter().all(|wanted| {
                    argv.iter().any(|arg| {
                        // The program itself arrives as a path.
                        arg == wanted
                            || Path::new(arg)
                                .file_name()
                                .is_some_and(|name| name == *wanted)
                    })
                })
            })
            .max_by_key(|process| process.start_time())
            .map(|process| (process.pid().as_u32(), process.start_time()))
    }
}

impl VmRecord {
    pub fn liveness(&self, probe: &impl ProcessProbe) -> Liveness {
        match probe.start_time(self.pid) {
            Some(start) if start == self.pid_start_time => Liveness::Running,
            _ => Liveness::Dead,
        }
    }

    pub fn ssh_target(&self) -> String {
        format!("{}@{}:{}", self.ssh_user, self.ssh_host, self.ssh_port)
    }
}

/// What a scan of the state directory found. A directory whose record cannot
/// be read is still reported, because it is exactly the debris `prune` exists
/// to remove — dropping it silently would leave disk in use and no way to see
/// why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Vm(VmRecord),
    Unreadable {
        name: String,
        dir: PathBuf,
        reason: String,
    },
}

impl Entry {
    pub fn name(&self) -> &str {
        match self {
            Entry::Vm(record) => &record.name,
            Entry::Unreadable { name, .. } => name,
        }
    }

    pub fn dir(&self) -> &Path {
        match self {
            Entry::Vm(record) => &record.dir,
            Entry::Unreadable { dir, .. } => dir,
        }
    }
}

/// Reads and writes the per-VM records under the state directory.
pub struct Store {
    vms_dir: PathBuf,
    state_dir: PathBuf,
}

impl Store {
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        let state_dir = state_dir.into();
        Self {
            vms_dir: state_dir.join("vms"),
            state_dir,
        }
    }

    pub fn vms_dir(&self) -> &Path {
        &self.vms_dir
    }

    pub fn vm_dir(&self, name: impl AsRef<str>) -> PathBuf {
        self.vms_dir.join(name.as_ref())
    }

    /// Every VM directory, sorted by name so output is stable between runs.
    /// A missing state directory is an empty list, not an error: that is what
    /// a fresh installation looks like.
    pub fn list(&self) -> Result<Vec<Entry>> {
        let read_dir = match fs::read_dir(&self.vms_dir) {
            Ok(iter) => iter,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                return Err(e).with_context(|| format!("cannot read {}", self.vms_dir.display()))
            }
        };

        let mut entries = Vec::new();
        for item in read_dir {
            let item = item.with_context(|| format!("cannot read {}", self.vms_dir.display()))?;
            if !item.file_type()?.is_dir() {
                continue;
            }
            let dir = item.path();
            let name = item.file_name().to_string_lossy().into_owned();
            entries.push(match self.read_record(&dir) {
                Ok(record) => Entry::Vm(record),
                Err(reason) => Entry::Unreadable {
                    name,
                    dir,
                    reason: reason.to_string(),
                },
            });
        }
        entries.sort_by(|a, b| a.name().cmp(b.name()));
        Ok(entries)
    }

    pub fn load(&self, name: impl AsRef<str>) -> Result<VmRecord> {
        let name = name.as_ref();
        let dir = self.vm_dir(name);
        self.read_record(&dir)
            .with_context(|| format!("no usable record for VM {name:?}"))
    }

    /// Turn what the user typed into a VM name.
    ///
    /// An exact name wins, then the image a VM was started from, then an
    /// unambiguous prefix — a generated name ends in six hex digits, and nobody
    /// wants to type them. Anything that matches several lists the candidates
    /// instead of picking one: these names are arguments to `destroy`.
    pub fn resolve(&self, name: impl AsRef<str>) -> Result<String> {
        let name = name.as_ref();
        match self.find(name)? {
            Some(found) => Ok(found),
            None => bail!("no VM is called {name:?}; `vitro ls` shows what there is"),
        }
    }

    /// [`Store::resolve`], with "nothing matched" as `None` rather than an
    /// error, so a caller can try the word as something else.
    fn find(&self, name: &str) -> Result<Option<String>> {
        let entries = self.list()?;

        if entries.iter().any(|entry| entry.name() == name) {
            return Ok(Some(name.to_owned()));
        }
        let from_image: Vec<String> = entries
            .iter()
            .filter(|entry| matches!(entry, Entry::Vm(record) if record.image == name))
            .map(|entry| entry.name().to_owned())
            .collect();
        if !from_image.is_empty() {
            return only_one(name, from_image).map(Some);
        }
        let prefixed: Vec<String> = entries
            .iter()
            .map(Entry::name)
            .filter(|known| known.starts_with(name))
            .map(str::to_owned)
            .collect();
        if prefixed.is_empty() {
            return Ok(None);
        }
        only_one(name, prefixed).map(Some)
    }

    /// Split `<vm> <command>…` where the VM may be left out.
    ///
    /// The first word is the VM when it names one; otherwise every word is the
    /// command, and it goes to the one VM that is running. A word that names
    /// several VMs is refused rather than run, because a command that happens
    /// to share a VM's prefix should not be guessed into either role.
    ///
    /// A `--` between the VM and the command is the separator `run` asks for,
    /// and is dropped: it would otherwise reach the guest's shell as the start
    /// of the line, where bash and zsh both read it as an option of their own.
    /// Without a VM the parser has already taken the separator, so a `--`
    /// still in front is a word the user meant to pass on.
    pub fn split_leading_vm(
        &self,
        words: &[String],
        probe: &impl ProcessProbe,
    ) -> Result<(String, Vec<String>)> {
        if let [first, rest @ ..] = words {
            if !rest.is_empty() {
                if let Some(name) = self.find(first)? {
                    let command = after_separator(rest);
                    if command.is_empty() {
                        bail!("nothing to run after `--`");
                    }
                    return Ok((name, command.to_vec()));
                }
            }
        }
        Ok((self.resolve_or_sole(None, probe)?, words.to_vec()))
    }

    /// [`Store::split_leading_vm`] for words that may be empty after the VM,
    /// such as a script's arguments: a lone word that names a VM is the VM.
    pub fn split_optional_vm(
        &self,
        words: &[String],
        probe: &impl ProcessProbe,
    ) -> Result<(String, Vec<String>)> {
        if let [first, rest @ ..] = words {
            if let Some(name) = self.find(first)? {
                return Ok((name, after_separator(rest).to_vec()));
            }
        }
        Ok((self.resolve_or_sole(None, probe)?, words.to_vec()))
    }

    /// [`Store::resolve`] when a name was given, and otherwise the one VM that
    /// is running.
    ///
    /// Only running VMs count: a dead record is not something anyone means,
    /// and counting it would make the shortcut fail for a reason `ls --prune`
    /// exists to clear.
    pub fn resolve_or_sole(&self, name: Option<&str>, probe: &impl ProcessProbe) -> Result<String> {
        if let Some(name) = name {
            return self.resolve(name);
        }
        let running: Vec<String> = self
            .list()?
            .into_iter()
            .filter_map(|entry| match entry {
                Entry::Vm(record) if record.liveness(probe) == Liveness::Running => {
                    Some(record.name)
                }
                _ => None,
            })
            .collect();
        match running.as_slice() {
            [] => bail!("no VM is running; `vitro run <image>` starts one"),
            [only] => Ok(only.clone()),
            several => bail!("{} are running; say which one", several.join(", ")),
        }
    }

    fn read_record(&self, dir: &Path) -> Result<VmRecord> {
        let path = dir.join(RECORD_FILE);
        let text =
            fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
        serde_json::from_str(&text).with_context(|| format!("cannot parse {}", path.display()))
    }

    /// Write the record, creating the VM directory if needed.
    ///
    /// The write goes to a temporary file in the same directory and is then
    /// renamed, so a crash mid-write leaves the previous record intact rather
    /// than a truncated one that would read as debris.
    pub fn save(&self, record: &VmRecord) -> Result<()> {
        let dir = self.vm_dir(&record.name);
        fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;

        let json = serde_json::to_string_pretty(record)?;
        let mut temp = tempfile::NamedTempFile::new_in(&dir)
            .with_context(|| format!("cannot create a temporary file in {}", dir.display()))?;
        temp.write_all(json.as_bytes())?;
        temp.write_all(b"\n")?;
        temp.as_file().sync_all()?;

        let path = dir.join(RECORD_FILE);
        temp.persist(&path)
            .map_err(|e| e.error)
            .with_context(|| format!("cannot write {}", path.display()))?;
        Ok(())
    }

    /// Missing is success: the caller wanted it gone.
    pub fn remove(&self, name: impl AsRef<str>) -> Result<()> {
        let dir = self.vm_dir(name);
        match fs::remove_dir_all(&dir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| format!("cannot remove {}", dir.display())),
        }
    }

    /// Serialise record creation and removal across processes.
    ///
    /// Held only around state changes. A VM's whole lifetime, or a build that
    /// runs for hours, must never sit inside this.
    pub fn lock(&self) -> Result<StateLock> {
        fs::create_dir_all(&self.state_dir)
            .with_context(|| format!("cannot create {}", self.state_dir.display()))?;
        let path = self.state_dir.join(LOCK_FILE);
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("cannot open {}", path.display()))?;

        // `try_lock_exclusive` reports "someone else holds it" as an error,
        // not as `Ok(false)`. Letting that propagate untranslated would turn a
        // second vitro running normally into an I/O failure.
        match file.try_lock_exclusive() {
            Ok(()) => Ok(StateLock { _file: file }),
            Err(e) if is_already_held(&e) => {
                bail!("another vitro is using {}", self.state_dir.display())
            }
            Err(e) => Err(e).with_context(|| format!("cannot lock {}", path.display())),
        }
    }
}

fn after_separator(words: &[String]) -> &[String] {
    match words {
        [first, rest @ ..] if first == "--" => rest,
        _ => words,
    }
}

fn only_one(typed: &str, mut candidates: Vec<String>) -> Result<String> {
    if candidates.len() == 1 {
        return Ok(candidates.remove(0));
    }
    candidates.sort();
    bail!("{typed:?} matches {}; say which one", candidates.join(", "))
}

/// Whether a refused lock means somebody else is holding it.
///
/// Unix reports `WouldBlock`. Windows reports `ERROR_LOCK_VIOLATION`, which
/// Rust does not map to it, so matching on the kind alone turned a second vitro
/// running perfectly normally into an I/O failure there — the exact translation
/// the caller is trying to avoid.
fn is_already_held(error: &std::io::Error) -> bool {
    if error.kind() == ErrorKind::WouldBlock {
        return true;
    }
    #[cfg(windows)]
    {
        const ERROR_SHARING_VIOLATION: i32 = 32;
        const ERROR_LOCK_VIOLATION: i32 = 33;
        matches!(
            error.raw_os_error(),
            Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION)
        )
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Releases the state lock when dropped, including on an early return.
#[derive(Debug)]
pub struct StateLock {
    _file: fs::File,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// A probe with whatever processes a test says exist.
    struct FakeProbe(HashMap<u32, u64>);

    impl FakeProbe {
        fn with(pid: u32, start_time: u64) -> Self {
            Self(HashMap::from([(pid, start_time)]))
        }

        fn empty() -> Self {
            Self(HashMap::new())
        }
    }

    impl ProcessProbe for FakeProbe {
        fn start_time(&self, pid: u32) -> Option<u64> {
            self.0.get(&pid).copied()
        }
    }

    fn record(name: &str) -> VmRecord {
        VmRecord {
            name: name.to_string(),
            image: "linux".into(),
            backend: Backend::Qemu,
            guest: Default::default(),
            pid: 4242,
            pid_start_time: 1_700_000_000,
            ssh_host: "127.0.0.1".into(),
            ssh_port: 53422,
            ssh_user: "dev".into(),
            golden: Golden::Image(PathBuf::from("/srv/linux.qcow2")),
            dir: PathBuf::from("/state/vms").join(name),
            qmp_socket: None,
            created_at: OffsetDateTime::UNIX_EPOCH,
        }
    }

    #[test]
    fn a_live_pid_with_the_recorded_start_time_is_running() {
        let record = record("linux-7f3a2c");
        let probe = FakeProbe::with(record.pid, record.pid_start_time);

        assert_eq!(record.liveness(&probe), Liveness::Running);
    }

    #[test]
    fn a_vanished_pid_is_dead() {
        let record = record("linux-7f3a2c");

        assert_eq!(record.liveness(&FakeProbe::empty()), Liveness::Dead);
    }

    /// PID 1 stands in for a guest seen from inside a sandbox: in both cases
    /// macOS refuses `proc_pidinfo` for a process that is running.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_process_that_may_not_be_inspected_still_has_a_start_time() {
        let start = SysinfoProbe::new().start_time(1);

        assert!(start.is_some_and(|start| start > 0), "{start:?}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_process_nobody_has_waited_for_is_gone() {
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let pid = child.id();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while kernel_start_time(pid).is_some() {
            assert!(std::time::Instant::now() < deadline, "{pid} never exited");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        child.wait().unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_kernel_and_sysinfo_agree_on_a_start_time() {
        // Records hold sysinfo's number, so the fallback must give the same one.
        let pid = std::process::id();

        let probe = SysinfoProbe::new();
        let sysinfo = probe.system.process(sysinfo::Pid::from_u32(pid)).unwrap();

        assert_eq!(kernel_start_time(pid), Some(sysinfo.start_time()));
    }

    #[test]
    fn a_reused_pid_is_dead_because_the_start_time_differs() {
        // The whole reason the start time is recorded: this process is not ours.
        let record = record("linux-7f3a2c");
        let probe = FakeProbe::with(record.pid, record.pid_start_time + 1);

        assert_eq!(record.liveness(&probe), Liveness::Dead);
    }

    #[test]
    fn a_record_survives_a_round_trip_through_disk() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());
        let original = record("linux-7f3a2c");

        store.save(&original).unwrap();
        let loaded = store.load("linux-7f3a2c").unwrap();

        assert_eq!(loaded, original);
    }

    #[test]
    fn listing_a_state_dir_that_does_not_exist_yet_is_empty() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("never-created"));

        assert_eq!(store.list().unwrap(), Vec::new());
    }

    #[test]
    fn listing_is_sorted_by_name() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());
        for name in ["windows-01", "linux-02", "linux-01"] {
            store.save(&record(name)).unwrap();
        }

        let entries = store.list().unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name()).collect();

        assert_eq!(names, ["linux-01", "linux-02", "windows-01"]);
    }

    #[test]
    fn a_directory_with_an_unreadable_record_is_listed_as_debris() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());
        store.save(&record("good")).unwrap();
        let broken = store.vm_dir("broken");
        fs::create_dir_all(&broken).unwrap();
        fs::write(broken.join(RECORD_FILE), "{ not json").unwrap();

        let entries = store.list().unwrap();

        assert_eq!(entries.len(), 2);
        assert!(matches!(entries[0], Entry::Unreadable { .. }));
        assert_eq!(entries[0].name(), "broken");
        assert!(matches!(entries[1], Entry::Vm(_)));
    }

    #[test]
    fn a_directory_with_no_record_at_all_is_also_debris() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());
        fs::create_dir_all(store.vm_dir("empty")).unwrap();

        let entries = store.list().unwrap();

        assert!(matches!(entries[0], Entry::Unreadable { .. }));
    }

    #[test]
    fn saving_twice_replaces_the_record_without_leaving_scratch_files() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());
        let mut r = record("linux-7f3a2c");
        store.save(&r).unwrap();
        r.ssh_port = 40000;
        store.save(&r).unwrap();

        assert_eq!(store.load("linux-7f3a2c").unwrap().ssh_port, 40000);
        let files: Vec<_> = fs::read_dir(store.vm_dir("linux-7f3a2c"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(files, [RECORD_FILE]);
    }

    #[test]
    fn removing_a_vm_that_is_already_gone_succeeds() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());

        store.remove("never-existed").unwrap();
    }

    #[test]
    fn removing_a_vm_takes_its_directory_with_it() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());
        store.save(&record("linux-7f3a2c")).unwrap();

        store.remove("linux-7f3a2c").unwrap();

        assert!(!store.vm_dir("linux-7f3a2c").exists());
        assert_eq!(store.list().unwrap(), Vec::new());
    }

    fn record_from(name: &str, image: &str, pid: u32) -> VmRecord {
        VmRecord {
            image: image.into(),
            pid,
            ..record(name)
        }
    }

    #[test]
    fn an_image_key_names_the_only_vm_started_from_it() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());
        store
            .save(&record_from("linux-7f3a2c", "linux", 1))
            .unwrap();
        store
            .save(&record_from("windows-01aa02", "windows", 2))
            .unwrap();

        assert_eq!(store.resolve("windows").unwrap(), "windows-01aa02");
    }

    #[test]
    fn an_image_key_shared_by_several_vms_lists_them_instead_of_guessing() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());
        store.save(&record_from("box-a", "linux", 1)).unwrap();
        store.save(&record_from("box-b", "linux", 2)).unwrap();

        let err = store.resolve("linux").unwrap_err().to_string();

        assert!(err.contains("box-a, box-b"), "{err}");
    }

    #[test]
    fn an_exact_name_wins_over_an_image_key() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());
        store.save(&record_from("linux", "debian", 1)).unwrap();
        store
            .save(&record_from("linux-7f3a2c", "linux", 2))
            .unwrap();

        assert_eq!(store.resolve("linux").unwrap(), "linux");
    }

    #[test]
    fn an_image_key_wins_over_a_prefix_of_another_images_vm() {
        // `win` is a prefix of `windows-…` too, but the user named an image.
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());
        store.save(&record_from("win-aaaaaa", "win", 1)).unwrap();
        store
            .save(&record_from("windows-bbbbbb", "windows", 2))
            .unwrap();

        assert_eq!(store.resolve("win").unwrap(), "win-aaaaaa");
    }

    #[test]
    fn the_only_running_vm_is_chosen_when_none_is_named() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());
        store
            .save(&record_from("linux-alive", "linux", 100))
            .unwrap();
        store
            .save(&record_from("linux-gone", "linux", 200))
            .unwrap();
        let probe = FakeProbe::with(100, record("x").pid_start_time);

        assert_eq!(store.resolve_or_sole(None, &probe).unwrap(), "linux-alive");
    }

    #[test]
    fn a_named_vm_is_resolved_as_usual_even_when_another_is_the_only_one_running() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());
        store
            .save(&record_from("linux-7f3a2c", "linux", 100))
            .unwrap();

        assert_eq!(
            store
                .resolve_or_sole(Some("linux-7f"), &FakeProbe::empty())
                .unwrap(),
            "linux-7f3a2c"
        );
    }

    #[test]
    fn leaving_the_name_out_with_nothing_running_says_how_to_start_one() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());

        let err = store
            .resolve_or_sole(None, &FakeProbe::empty())
            .unwrap_err()
            .to_string();

        assert!(err.contains("vitro run"), "{err}");
    }

    #[test]
    fn leaving_the_name_out_with_several_running_lists_them() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());
        let start = record("x").pid_start_time;
        store.save(&record_from("linux-a", "linux", 100)).unwrap();
        store.save(&record_from("linux-b", "linux", 200)).unwrap();
        let probe = FakeProbe(HashMap::from([(100, start), (200, start)]));

        let err = store.resolve_or_sole(None, &probe).unwrap_err().to_string();

        assert!(err.contains("linux-a, linux-b"), "{err}");
    }

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn a_leading_word_that_names_a_vm_is_the_vm_and_the_rest_is_the_command() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());
        store
            .save(&record_from("linux-7f3a2c", "linux", 100))
            .unwrap();

        let (name, command) = store
            .split_leading_vm(&words("linux cargo test"), &FakeProbe::empty())
            .unwrap();

        assert_eq!(name, "linux-7f3a2c");
        assert_eq!(command, ["cargo", "test"]);
    }

    #[test]
    fn a_leading_word_that_names_no_vm_is_the_command_for_the_only_running_one() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());
        store
            .save(&record_from("linux-7f3a2c", "linux", 100))
            .unwrap();
        let probe = FakeProbe::with(100, record("x").pid_start_time);

        let (name, command) = store
            .split_leading_vm(&words("cargo test"), &probe)
            .unwrap();

        assert_eq!(name, "linux-7f3a2c");
        assert_eq!(command, ["cargo", "test"]);
    }

    #[test]
    fn a_lone_word_is_always_a_command_since_a_vm_alone_runs_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());
        store.save(&record_from("hostname", "linux", 100)).unwrap();
        let probe = FakeProbe::with(100, record("x").pid_start_time);

        let (name, command) = store.split_leading_vm(&words("hostname"), &probe).unwrap();

        assert_eq!(name, "hostname");
        assert_eq!(command, ["hostname"]);
    }

    #[test]
    fn an_ambiguous_leading_word_is_refused_rather_than_run_as_a_command() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());
        store.save(&record_from("linux-a", "linux", 100)).unwrap();
        store.save(&record_from("linux-b", "linux", 200)).unwrap();

        let err = store
            .split_leading_vm(&words("linux uname"), &FakeProbe::empty())
            .unwrap_err()
            .to_string();

        assert!(err.contains("linux-a, linux-b"), "{err}");
    }

    #[test]
    fn a_separator_after_the_vm_parts_it_from_the_command_and_reaches_no_guest() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());
        store
            .save(&record_from("linux-7f3a2c", "linux", 100))
            .unwrap();

        let (name, command) = store
            .split_leading_vm(&words("linux -- cargo test -- -q"), &FakeProbe::empty())
            .unwrap();

        assert_eq!(name, "linux-7f3a2c");
        assert_eq!(command, ["cargo", "test", "--", "-q"]);
    }

    #[test]
    fn a_separator_left_when_the_vm_is_omitted_is_the_users_own_word() {
        // The parser has already taken the separator in front of the first
        // word, so a `--` still there was typed a second time on purpose.
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());
        store
            .save(&record_from("linux-7f3a2c", "linux", 100))
            .unwrap();
        let probe = FakeProbe::with(100, record("x").pid_start_time);

        let (_, command) = store
            .split_leading_vm(&words("-- cargo test"), &probe)
            .unwrap();
        let (_, arguments) = store
            .split_optional_vm(&words("-- -input"), &probe)
            .unwrap();

        assert_eq!(command, ["--", "cargo", "test"]);
        assert_eq!(arguments, ["--", "-input"]);
    }

    #[test]
    fn a_separator_with_no_command_after_it_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());
        store
            .save(&record_from("linux-7f3a2c", "linux", 100))
            .unwrap();

        let err = store
            .split_leading_vm(&words("linux --"), &FakeProbe::empty())
            .unwrap_err()
            .to_string();

        assert!(err.contains("--"), "{err}");
    }

    #[test]
    fn a_separator_after_the_vm_is_not_one_of_a_scripts_arguments() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());
        store
            .save(&record_from("linux-7f3a2c", "linux", 100))
            .unwrap();

        let (name, rest) = store
            .split_optional_vm(&words("linux -- --verbose"), &FakeProbe::empty())
            .unwrap();

        assert_eq!(name, "linux-7f3a2c");
        assert_eq!(rest, ["--verbose"]);
    }

    #[test]
    fn a_lone_word_that_names_a_vm_is_the_vm_when_nothing_has_to_follow() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());
        store
            .save(&record_from("linux-7f3a2c", "linux", 100))
            .unwrap();

        let (name, rest) = store
            .split_optional_vm(&words("linux"), &FakeProbe::empty())
            .unwrap();

        assert_eq!(name, "linux-7f3a2c");
        assert!(rest.is_empty());
    }

    #[test]
    fn with_no_words_at_all_the_only_running_vm_is_chosen() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());
        store
            .save(&record_from("linux-7f3a2c", "linux", 100))
            .unwrap();
        let probe = FakeProbe::with(100, record("x").pid_start_time);

        let (name, rest) = store.split_optional_vm(&[], &probe).unwrap();

        assert_eq!(name, "linux-7f3a2c");
        assert!(rest.is_empty());
    }

    #[test]
    fn a_second_lock_is_refused_while_the_first_is_held() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());

        let held = store.lock().unwrap();
        let err = store.lock().unwrap_err().to_string();
        assert!(err.contains("another vitro"), "{err}");

        drop(held);
        store
            .lock()
            .expect("the lock is free once the guard is dropped");
    }
}
