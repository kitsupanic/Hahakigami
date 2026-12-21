mod access_setup;
mod allowed_locations;
#[cfg(target_os = "macos")]
mod allowed_locations_native;
#[cfg(feature = "automation")]
mod automation;
mod baseline;
mod budget;
mod cache;
mod cache_codec;
mod cache_store;
mod cleanup;
mod cleanup_queue;
#[cfg(feature = "automation")]
pub mod cli;
mod edition;
mod events;
mod explorer_preferences;
mod file_type_map;
mod file_types;
mod filters;
mod instance;
#[cfg(feature = "automation")]
mod mcp;
#[cfg(feature = "performance-benchmark")]
pub mod performance;
mod platform;
mod preview_validation;
mod quick_look;
mod safety;
mod settings;
mod slots;
mod sorting;
use cleanup::{Review, TrashResult};
use disk_scan::{NodeKind, NodeRef, ScanState, Snapshot};
use serde::{Deserialize, Serialize};
use slots::{Need, Request, Session, Slot};
use std::{
    borrow::Cow,
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicIsize, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use tauri::{ipc::Channel, Manager, State};
use tauri_plugin_dialog::DialogExt;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct NodeView {
    id: u32,
    parent_id: Option<u32>,
    name: String,
    path: String,
    path_key: String,
    kind: String,
    allocated_bytes: u64,
    raw_allocated_bytes: u64,
    verified_clone: bool,
    clone_deduction_bytes: u64,
    clone_owner: Option<bool>,
    children_count: usize,
    incomplete: bool,
    excluded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_count: Option<u64>,
}
fn path_key(path: &Path) -> String {
    use std::fmt::Write;
    let mut key = String::with_capacity(path.as_os_str().len());
    for &byte in path.as_os_str().as_encoded_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-_.!~*'()".contains(&byte) {
            key.push(char::from(byte));
        } else {
            write!(&mut key, "%{byte:02X}").unwrap();
        }
    }
    key
}
/// Whether a recorded issue lies at or under `path`. `issues` is sorted; an empty first path (see
/// `refresh_issue_index`) stands for errors the scan did not record, so every folder is incomplete.
fn is_incomplete(issues: &[PathBuf], path: &Path, directory: bool) -> bool {
    (directory && issues.first().is_some_and(|p| p.as_os_str().is_empty()))
        || issues
            .get(issues.partition_point(|p| p < path))
            .is_some_and(|p| p.starts_with(path))
}
fn view(node: &NodeRef<'_>, issues: &[PathBuf]) -> Result<NodeView, String> {
    let path = node.path()?;
    let path_key = path_key(&path);
    let incomplete = is_incomplete(issues, &path, node.identity.kind == NodeKind::Directory);
    let path = path
        .into_os_string()
        .into_string()
        .unwrap_or_else(|native| native.to_string_lossy().into_owned());
    Ok(NodeView {
        id: node.id,
        parent_id: node.parent,
        name: node.display_name().into_owned(),
        path,
        path_key,
        kind: match node.identity.kind {
            NodeKind::Directory => "directory",
            NodeKind::File => "file",
            NodeKind::Symlink => "symlink",
            NodeKind::Other => "other",
        }
        .into(),
        allocated_bytes: node.allocated_size,
        raw_allocated_bytes: node.own_allocated_size,
        verified_clone: node.clone_metadata().is_some_and(|metadata| {
            metadata.verified && metadata.clone_id != 0 && metadata.reference_count > 1
        }),
        clone_deduction_bytes: node
            .clone_attribution()
            .map_or(0, |(_, deduction)| deduction),
        clone_owner: node.clone_attribution().map(|(owner, _)| owner),
        children_count: node.children().len(),
        incomplete,
        excluded: node.excluded,
        file_type: None,
        file_count: None,
    })
}
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Summary {
    scan_id: String,
    root_id: u32,
    state: String,
    entries: u64,
    allocated_bytes: u64,
    accounting_model: disk_scan::AccountingModel,
    accounting_warnings: Vec<String>,
    elapsed_ms: u64,
    errors: u64,
    excluded: u64,
    incomplete: bool,
    restricted_system_issues: u64,
    errors_stored: usize,
    exclusions_stored: usize,
    message: Option<String>,
    workers: usize,
    qos: disk_scan::ScanQos,
    worker_stats: Vec<disk_scan::WorkerStats>,
    finalization_us: u64,
    descriptor_limit: Option<usize>,
    descriptor_peak: Option<usize>,
    started_at_ms: u64,
    completed_at_ms: Option<u64>,
    scan_mode: String,
    scan_phase: String,
    walk_ms: u64,
    reused_entries: u64,
    rescanned_directories: u64,
    fallback_reason: Option<String>,
    cache_warning: Option<String>,
}
#[derive(Clone)]
struct ScanDetails {
    actual_workers: Option<usize>,
    mode: String,
    phase: String,
    reused_entries: u64,
    rescanned_directories: u64,
    fallback_reason: Option<String>,
    cache_warning: Option<String>,
    #[cfg(feature = "performance-benchmark")]
    phase_timings_us: std::collections::BTreeMap<String, u64>,
    #[cfg(feature = "performance-benchmark")]
    map_sort_scratch: Option<MapSortScratch>,
}
impl Default for ScanDetails {
    fn default() -> Self {
        Self {
            actual_workers: None,
            mode: "full".into(),
            phase: "scanning".into(),
            reused_entries: 0,
            rescanned_directories: 0,
            fallback_reason: None,
            cache_warning: None,
            #[cfg(feature = "performance-benchmark")]
            phase_timings_us: Default::default(),
            #[cfg(feature = "performance-benchmark")]
            map_sort_scratch: None,
        }
    }
}
/// The scan state as the UI, the CLI and MCP name it.
pub(crate) fn state_name(state: ScanState) -> &'static str {
    match state {
        ScanState::Running => "running",
        ScanState::Completed => "completed",
        ScanState::Cancelled => "cancelled",
        ScanState::Failed => "failed",
    }
}
fn session_running(s: &Session) -> bool {
    s.finishing.load(Ordering::Acquire) || s.store.read().unwrap().state == ScanState::Running
}
impl Session {
    /// Cancel and the start of the cache write are ordered by the `scan_details` lock: a cancel is either
    /// refused (the write began) or stops the write (`begin_caching` finds it).
    fn request_cancel(&self) -> Result<(), String> {
        let details = self.scan_details.lock().unwrap();
        if details.phase == "caching" {
            return Err("The scan is finishing its rescan cache. Wait for completion.".into());
        }
        self.cancel.store(true, Ordering::Relaxed);
        Ok(())
    }
    /// Enters the caching phase, or returns false when the scan was cancelled and nothing may be written.
    fn begin_caching(&self) -> bool {
        let mut details = self.scan_details.lock().unwrap();
        if self.cancel.load(Ordering::Acquire) {
            return false;
        }
        details.phase = "caching".into();
        true
    }
    fn actual_workers(&self) -> usize {
        self.scan_details
            .lock()
            .unwrap()
            .actual_workers
            .unwrap_or(self.workers)
    }
    fn summary(&self) -> Summary {
        self.summary_of(&self.store.read().unwrap())
    }
    /// `summary` of `s`, the store this session's guard already holds: reading the store again on the same thread
    /// can deadlock once a writer is waiting.
    fn summary_of(&self, s: &Snapshot) -> Summary {
        if s.state != ScanState::Running {
            let _ = self.completed_at_ms.compare_exchange(
                0,
                now_ms(),
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
        let details = self.scan_details.lock().unwrap().clone();
        Summary {
            scan_mode: details.mode,
            // A finished walk holds the complete tree with raw sizes while
            // clone sharing is verified; only "scanning" is refined.
            scan_phase: if details.phase == "scanning"
                && s.state == ScanState::Running
                && s.stats.walk_ms > 0
            {
                "verifying".into()
            } else {
                details.phase
            },
            walk_ms: s.stats.walk_ms,
            reused_entries: details.reused_entries,
            rescanned_directories: details.rescanned_directories,
            fallback_reason: details.fallback_reason,
            cache_warning: details.cache_warning,
            started_at_ms: self.started_at_ms,
            completed_at_ms: match self.completed_at_ms.load(Ordering::Acquire) {
                0 => None,
                n => Some(n),
            },
            scan_id: self.id.clone(),
            root_id: 0,
            state: if self.finishing.load(Ordering::Acquire) {
                "running"
            } else {
                state_name(s.state)
            }
            .into(),
            entries: s.stats.entries,
            allocated_bytes: s.stats.allocated_bytes,
            accounting_model: s.accounting.model,
            accounting_warnings: s.accounting.warnings.clone(),
            elapsed_ms: s.stats.elapsed_ms,
            errors: s.stats.errors,
            excluded: s.stats.excluded,
            incomplete: s.stats.incomplete,
            restricted_system_issues: s.stats.restricted_system_issues,
            errors_stored: s.errors.len(),
            exclusions_stored: s.exclusions.len(),
            message: s
                .errors
                .iter()
                .find(|issue| !disk_scan::is_system_restriction(issue))
                .map(|e| format!("{}: {}", e.path.display(), e.message)),
            workers: details.actual_workers.unwrap_or(self.workers),
            qos: self.qos,
            worker_stats: s.worker_stats.clone(),
            finalization_us: s.finalization_us,
            descriptor_limit: s.descriptor_limit,
            descriptor_peak: s.descriptor_peak,
        }
    }
}
/// Rebuilds `index` (the error count and the sorted error paths) when the snapshot's errors changed.
fn refresh_issue_index(index: &mut (u64, Vec<PathBuf>), snapshot: &Snapshot) {
    // The scanner stores only the first errors; the rest are unknown, so every folder fails closed.
    let truncated = snapshot.stats.errors > snapshot.errors.len() as u64;
    let indexed_truncated = index.1.first().is_some_and(|p| p.as_os_str().is_empty());
    if index.0 != snapshot.stats.errors
        || index.1.len() != snapshot.errors.len() + usize::from(truncated)
        || indexed_truncated != truncated
    {
        index.0 = snapshot.stats.errors;
        index.1 = snapshot.errors.iter().map(|e| e.path.clone()).collect();
        if truncated {
            index.1.push(PathBuf::new());
        }
        index.1.sort_unstable();
    }
}
fn issue_index<'a>(
    session: &'a Session,
    snapshot: &Snapshot,
) -> std::sync::MutexGuard<'a, (u64, Vec<PathBuf>)> {
    let mut index = session.issues.lock().unwrap();
    refresh_issue_index(&mut index, snapshot);
    index
}

#[derive(Default)]
struct AppState {
    explorer_preferences: Arc<Mutex<explorer_preferences::Preferences>>,
    sort_requests: Arc<AtomicU64>,
    preview: Arc<quick_look::Registry>,
    access_setup: Arc<Mutex<access_setup::AccessSetup>>,
    // Only the Lite edition builds it (setup); the Full edition has none and scans anywhere.
    allowed_locations: Mutex<Option<allowed_locations::AllowedLocations>>,
    targets: Mutex<HashMap<String, (platform::Target, PathBuf)>>,
    target_guards: Mutex<HashMap<String, safety::CheckedItem>>,
    // The live scans and the scan budget; commands reach scans only through it.
    scans: Arc<slots::Slots>,
    cleanup_queue: Arc<Mutex<cleanup_queue::Queue>>,
    baselines: Arc<baseline::Baselines>,
    activity: Arc<ActivityGate>,
}
fn register(
    state: &AppState,
    target: platform::Target,
    path: PathBuf,
) -> Result<platform::Target, String> {
    let guard = safety::CheckedItem {
        identity: safety::Identity::read(&path)?,
        ancestors: safety::ancestors(&path)?,
        path: path.clone(),
        volume: None,
    };
    if guard.identity.kind != 1 {
        return Err("Choose a directory, not a symbolic link.".into());
    }
    platform::ensure_local_volume(&path)?;
    Ok(retain_target(state, target, guard))
}
/// Records `target` with the `guard` its scan start validates; the path scanned is the guard's.
fn retain_target(
    state: &AppState,
    mut target: platform::Target,
    guard: safety::CheckedItem,
) -> platform::Target {
    let path = guard.path.clone();
    let mut guards = state.target_guards.lock().unwrap();
    let mut targets = state.targets.lock().unwrap();
    // One entry per location and kind, so repeated discovery and folder picks don't pile up. The same unchanged
    // folder keeps its ID, which the UI may still hold; a replaced folder gets a new one.
    let previous = targets
        .iter()
        .find(|(_, (t, p))| *p == path && t.volume == target.volume && t.home == target.home)
        .map(|(id, _)| id.clone());
    if let Some(id) = previous {
        let unchanged = guards
            .get(&id)
            .is_some_and(|old| old.identity == guard.identity && old.ancestors == guard.ancestors);
        if unchanged {
            // A picked disk root keeps the disk's listed name ("Macintosh HD", not "/").
            if target.volume {
                target.name = targets[&id].0.name.clone();
            }
            target.id = id;
        } else {
            guards.remove(&id);
            targets.remove(&id);
        }
    }
    guards.insert(target.id.clone(), guard);
    targets.insert(target.id.clone(), (target.clone(), path));
    target
}

#[tauri::command]
async fn discover_targets(app: tauri::AppHandle) -> Result<Vec<platform::Target>, String> {
    #[cfg(feature = "performance-benchmark")]
    if let Some(config) = performance::app_config() {
        return Ok(vec![register(
            &app.state::<AppState>(),
            platform::target(&config.root, "Benchmark location".into()),
            config.root.clone(),
        )?]);
    }
    // statvfs/lstat can hang on an unresponsive mount; keep it off the async workers.
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        lose_missing_locations(&state);
        register_all(&state, platform::discover())
    })
    .await
    .map_err(|e| e.to_string())
}
/// The mounts changed: a disk that was ejected is no longer allowed, so a lookup resolves its bookmark again and
/// finds it when it comes back, possibly under another name (Lite).
fn lose_missing_locations(state: &AppState) {
    if let Some(allowed) = state.allowed_locations.lock().unwrap().as_mut() {
        allowed.lose_missing(Path::exists);
    }
}
/// A volume that fails to register (a damaged stick, a vanished mount) is left out; the rest still list.
fn register_all(
    state: &AppState,
    found: Vec<(platform::Target, PathBuf)>,
) -> Vec<platform::Target> {
    found
        .into_iter()
        .filter_map(|(t, p)| register(state, t, p).ok())
        .collect()
}
/// Paths `discover_targets` would list as disks. Reads the mount table only: no capacity probe, no registration.
#[tauri::command]
async fn mounted_volumes() -> Vec<String> {
    platform::local_volume_paths()
        .into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect()
}
/// Registers a picked folder. A disk root is flagged like the Disks list does, so it shares the disk's slot and id.
fn register_picked(state: &AppState, path: PathBuf) -> Result<platform::Target, String> {
    let path = plain_spelling(path);
    let mut target = platform::target(&path, platform::folder_name(&path));
    target.volume = platform::is_disk_path(&path);
    register(state, target, path)
}
/// A pick under `/System/Volumes/Data` is the same folder as its plain `/Users/...` spelling, but the protection
/// rules block everything under `/System`, so nothing in that scan could be trashed. Uses the plain spelling when
/// both read as one directory.
fn plain_spelling(path: PathBuf) -> PathBuf {
    let plain = events::namespace(&path);
    match (
        safety::Identity::read(&path),
        safety::Identity::read(&plain),
    ) {
        // Canonical too: a plain spelling through a symlinked ancestor (synthetic.conf) would fail registration.
        (Ok(a), Ok(b))
            if plain != path
                && a == b
                && std::fs::canonicalize(&plain).is_ok_and(|c| c == plain) =>
        {
            plain
        }
        _ => path,
    }
}
/// Registers a folder the person picked. Where the edition needs it, the folder becomes an Allowed location.
fn pick_folder(state: &AppState, path: PathBuf) -> Result<platform::Target, String> {
    let target = register_picked(state, path)?;
    // The registered spelling is what scans are checked against.
    if let Some(allowed) = state.allowed_locations.lock().unwrap().as_mut() {
        allowed.remember(Path::new(&target.path))?;
    }
    Ok(target)
}
/// Refuses a Scan target outside every Allowed location with the "needs access" error. The Full edition has no
/// store and allows every target.
fn require_allowed_location(state: &AppState, root: &Path) -> Result<(), String> {
    match state.allowed_locations.lock().unwrap().as_mut() {
        Some(allowed) => allowed.require_allowed(root),
        None => Ok(()),
    }
}
/// The ids of the registered targets the app may read: every one in the Full edition, those inside an Allowed
/// location in Lite. A disk that was away comes back allowed here, because the lookup tries its bookmark again.
fn allowed_ids(state: &AppState) -> Vec<String> {
    let listed: Vec<(String, PathBuf)> = state
        .targets
        .lock()
        .unwrap()
        .iter()
        .map(|(id, (_, path))| (id.clone(), path.clone()))
        .collect();
    let mut ids: Vec<String> = listed
        .into_iter()
        .filter(|(_, path)| require_allowed_location(state, path).is_ok())
        .map(|(id, _)| id)
        .collect();
    ids.sort();
    ids
}
/// The registered target `target_id` and the path it scans.
fn registered_target(
    state: &AppState,
    target_id: &str,
) -> Result<(platform::Target, PathBuf), String> {
    state
        .targets
        .lock()
        .unwrap()
        .get(target_id)
        .cloned()
        .ok_or_else(|| "Choose a registered folder or volume first.".to_string())
}
/// Allows the folder the person picked in the Open dialog of the registered target `target_id`. Any folder will do:
/// the dialog suggests the home folder, not the startup disk (`dialog_start`), so accepting it must work. The target
/// itself is allowed only if the pick is that target or contains it.
fn allow_picked(
    state: &AppState,
    target_id: &str,
    picked: PathBuf,
) -> Result<platform::Target, String> {
    registered_target(state, target_id)?;
    pick_folder(state, picked)
}
/// Where the Open dialog for `target` starts: at the target, but never above the home folder. App Review guideline
/// 2.4.5(v) rejects a dialog that suggests `/`.
fn dialog_start(target: &Path, home: Option<PathBuf>) -> PathBuf {
    home.filter(|home| home.starts_with(target))
        .unwrap_or_else(|| target.to_path_buf())
}
/// Forgets the Allowed location that is the registered target `target_id` and ends access to it. A scan already
/// done stays where it is; only the next scan needs access again. A target allowed only through an outer location
/// is refused, since forgetting it would change nothing.
fn remove_access_to(state: &AppState, target_id: &str) -> Result<(), String> {
    let (target, path) = registered_target(state, target_id)?;
    let name = target.name;
    let mut guard = state.allowed_locations.lock().unwrap();
    let allowed = guard
        .as_mut()
        .ok_or("This edition does not restrict access, so there is none to remove.")?;
    // Refused before anything changes: forgetting the target's own entry would leave it allowed through `outer`.
    if let Some(outer) = allowed.outer(&path) {
        return Err(format!(
            "{name} is allowed through {}. Remove access to that location instead.",
            outer.display()
        ));
    }
    allowed.remove(&path);
    Ok(())
}
/// Removes access to a target (Lite). Returns the allowed ids afterwards.
#[tauri::command]
async fn remove_access(app: tauri::AppHandle, target_id: String) -> Result<Vec<String>, String> {
    // Ending access and rewriting the store can stall on an unresponsive mount.
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        remove_access_to(&state, &target_id)?;
        Ok(allowed_ids(&state))
    })
    .await
    .map_err(|e| e.to_string())?
}
/// What "Allow access…" did: the ids allowed afterwards and the folder picked, `None` when the dialog was cancelled.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct AllowedAccess {
    allowed_ids: Vec<String>,
    picked: Option<platform::Target>,
}
/// Opens the Open dialog for a target that is not allowed yet and allows the folder picked in it.
#[tauri::command]
async fn allow_access(app: tauri::AppHandle, target_id: String) -> Result<AllowedAccess, String> {
    // The dialog, canonicalize and the bookmark calls can hang on an unresponsive mount, like the picker itself.
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let (target, path) = registered_target(&state, &target_id)?;
        let picked = app
            .dialog()
            .file()
            .set_title(if target.volume {
                format!(
                    "Choose a folder to scan. To scan the whole disk, choose {}.",
                    target.name
                )
            } else {
                format!("Choose {} or another folder to scan.", target.name)
            })
            .set_directory(dialog_start(&path, platform::home_dir()))
            .blocking_pick_folder();
        let picked = match picked {
            Some(file) => {
                let picked = file.into_path().map_err(|e| e.to_string())?;
                let picked = std::fs::canonicalize(picked).map_err(|e| e.to_string())?;
                Some(allow_picked(&state, &target_id, picked)?)
            }
            None => None,
        };
        Ok(AllowedAccess {
            allowed_ids: allowed_ids(&state),
            picked,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}
/// The ids of the listed targets the app may read.
#[tauri::command]
async fn allowed_target_ids(app: tauri::AppHandle) -> Result<Vec<String>, String> {
    // Resolving a bookmark can stall on an unresponsive mount.
    tauri::async_runtime::spawn_blocking(move || allowed_ids(&app.state::<AppState>()))
        .await
        .map_err(|e| e.to_string())
}
#[tauri::command]
async fn choose_folder(app: tauri::AppHandle) -> Result<Option<platform::Target>, String> {
    // canonicalize, statvfs and register's lstat/statfs can hang on an unresponsive mount, like the picker itself.
    tauri::async_runtime::spawn_blocking(move || {
        let mut dialog = app.dialog().file();
        // Without a start folder macOS reopens the last one used, which in Lite may be `/` (see `dialog_start`).
        if edition::CURRENT.scan_targets_require_allowed_location {
            if let Some(home) = platform::home_dir() {
                dialog = dialog.set_directory(home);
            }
        }
        let Some(file) = dialog.blocking_pick_folder() else {
            return Ok(None);
        };
        let path = file.into_path().map_err(|e| e.to_string())?;
        let path = std::fs::canonicalize(path).map_err(|e| e.to_string())?;
        pick_folder(&app.state::<AppState>(), path).map(Some)
    })
    .await
    .map_err(|e| e.to_string())?
}
/// Checks `guard` against the disk. Returns it as the disk numbers it now: a queue entry's root on a disk plugged in
/// again can have a new device number (`CheckedItem::renumbered`), so the scan start must use that one. A guard
/// without a volume (a picked or discovered target) or with one that is not the same UUID stays strict.
fn validate_target(guard: &safety::CheckedItem) -> Result<safety::CheckedItem, String> {
    let now = safety::Identity::read(&guard.path)?;
    // The volume is read only when the device differs, so an unchanged target never needs it.
    let volume = (guard.volume.is_some() && now.device != guard.identity.device)
        .then(|| safety::Volume::read(&guard.path).ok())
        .flatten();
    let guard = guard.renumbered(volume.as_ref(), now.device);
    if now != guard.identity
        || std::fs::canonicalize(&guard.path).map_err(|e| e.to_string())? != guard.path
    {
        return Err("The chosen folder changed. Choose it again before scanning.".into());
    }
    if !safety::ancestors_unchanged(&guard.ancestors)? {
        return Err("A scan target ancestor changed. Choose the folder again.".into());
    }
    Ok(guard)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
// Owned guard can cross the blocking-task boundary. All session mutations reserve
// it before acquiring other locks.
// Exclusive holders (cleanup, queue edits, restart) refuse each other and every scan start.
// Scan starts only share it, so scans on different slots can begin at the same time.
#[derive(Default)]
struct ActivityGate {
    // -1: one exclusive holder; n >= 0: n scan starts in flight.
    state: AtomicIsize,
}
impl ActivityGate {
    #[cfg(test)]
    fn busy(&self) -> bool {
        self.state.load(Ordering::Acquire) != 0
    }
}
struct Activity {
    gate: Arc<ActivityGate>,
    shared: bool,
}
impl Activity {
    const BUSY: &'static str = "Another operation is in progress. Wait for it to finish.";
    fn begin(gate: &Arc<ActivityGate>) -> Result<Self, String> {
        gate.state
            .compare_exchange(0, -1, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| Self::BUSY.to_string())?;
        Ok(Self {
            gate: gate.clone(),
            shared: false,
        })
    }
    fn begin_shared(gate: &Arc<ActivityGate>) -> Result<Self, String> {
        gate.state
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n >= 0).then_some(n + 1)
            })
            .map_err(|_| Self::BUSY.to_string())?;
        Ok(Self {
            gate: gate.clone(),
            shared: true,
        })
    }
}
impl Drop for Activity {
    fn drop(&mut self) {
        if self.shared {
            self.gate.state.fetch_sub(1, Ordering::Release);
        } else {
            self.gate.state.store(0, Ordering::Release);
        }
    }
}
#[tauri::command]
async fn start_scan<R: tauri::Runtime>(
    state: State<'_, AppState>,
    target_id: String,
    on_event: Channel<Summary>,
    app: tauri::AppHandle<R>,
) -> Result<String, String> {
    // validate_target/ScanRoot::open can hang on an unresponsive mount. They run first, off the async workers
    // and before the gate, so a stalled disk never keeps every exclusive operation refused: those wait only for
    // starts in flight (ADR 0004). They touch no scan state.
    let opened = {
        let app = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            open_scan_target(&app.state::<AppState>(), target_id)
        })
        .await
        .map_err(|e| e.to_string())?
    };
    // Starts share the gate, so scans on different slots can begin at the same time.
    let _activity = Activity::begin_shared(&state.activity)?;
    quick_look::close(app.clone(), state.preview.clone()).await?;
    // A target that failed to open is reported only now, so every start attempt still closes Quick Look.
    let opened = opened?;
    // `_activity` stays held here until the blocking start returns.
    tauri::async_runtime::spawn_blocking(move || {
        register_scan(&app.state::<AppState>(), opened, on_event)
    })
    .await
    .map_err(|e| e.to_string())?
}
fn mark_failed(snapshot: &mut Snapshot, message: String) {
    if snapshot.state != ScanState::Failed {
        snapshot.state = ScanState::Failed;
        snapshot.stats.incomplete = true;
        snapshot.stats.errors += 1;
        let path = snapshot.root.clone();
        snapshot.errors.push(disk_scan::ScanIssue {
            error_kind: None,
            raw_os_error: None,
            path,
            message,
        });
    }
}
// A panic in a scan thread would leave its session running forever and every "no scan at all" gate
// closed. Ends it instead: Failed if it had not finished (a finished one keeps its results).
fn end_panicked_scan(s: &Session, channel: &impl Progress) {
    // The panic may have poisoned these; the session is ending and they hold plain data.
    s.store.clear_poison();
    s.scan_details.clear_poison();
    let finished = {
        let mut snapshot = s.store.write().unwrap();
        let running = snapshot.state == ScanState::Running;
        if running {
            mark_failed(&mut snapshot, "The scan stopped unexpectedly.".into());
        }
        !running
    };
    {
        let mut details = s.scan_details.lock().unwrap();
        details.phase = "done".into();
        if finished {
            details.cache_warning.get_or_insert(
                "Could not keep the rescan cache: the scan stopped unexpectedly.".into(),
            );
        }
    }
    s.finishing.store(false, Ordering::Release);
    channel.report(s.summary());
}
/// Why a finished scan cannot start the next rescan, when its accounting is the reason. It asks the test
/// `baseline::eligible` starts with, so no case of it ends without a word.
fn reuse_note(snapshot: &Snapshot) -> Option<&'static str> {
    (!snapshot.incremental_accounting_eligible()).then_some("Clone sharing or uncertain accounting requires a full scan; incremental reuse is disabled for these results.")
}
/// The volume of each region a scan walked, read once as the scan ends (never from code the UI polls), keyed by
/// the region's root node. A region starts at the scan root, at a device change (a mount) and at a firmlink: a scan
/// of "/" spans the System and Data volumes under one `st_dev`, so devices alone would give Data items the System
/// volume. Excluded nodes are skipped, so no mount the scan did not enter is touched; a region whose volume cannot
/// be read is left out, and its items then fail closed against the enclosing region's volume.
fn read_volumes(regions: Vec<(u32, PathBuf)>) -> HashMap<u32, safety::Volume> {
    regions
        .into_iter()
        .filter_map(|(id, path)| Some((id, safety::Volume::read(&path).ok()?)))
        .collect()
}
/// The path of each region's root node, taken from the results so that `read_volumes` touches the disk (a mount
/// that hangs) with no lock on them.
fn volume_paths(snapshot: &Snapshot) -> Vec<(u32, PathBuf)> {
    volume_regions(snapshot, &disk_scan::firmlink_paths())
        .into_iter()
        .filter_map(|id| Some((id, snapshot.path(id).ok()?)))
        .collect()
}
fn volume_regions(snapshot: &Snapshot, firmlinks: &[PathBuf]) -> Vec<u32> {
    let mut regions: Vec<u32> = snapshot
        .iter_nodes()
        .filter(|node| {
            !node.excluded
                && node.parent.is_none_or(|parent| {
                    snapshot
                        .node(parent)
                        .is_some_and(|p| p.identity.device != node.identity.device)
                })
        })
        .map(|node| node.id)
        .collect();
    regions.extend(
        firmlinks
            .iter()
            .filter_map(|path| safety::node_at(snapshot, path))
            .filter(|&id| snapshot.node(id).is_some_and(|node| !node.excluded)),
    );
    regions
}
/// Where a scan run reports its summary: on every progress step and once more, with phase "done", as it ends.
/// `report` returns false once nobody listens any more, which cancels the scan.
trait Progress: Clone + Send + Sync + 'static {
    fn report(&self, summary: Summary) -> bool;
}
/// The app's adapter: the frontend channel of the start.
impl Progress for Channel<Summary> {
    fn report(&self, summary: Summary) -> bool {
        self.send(summary).is_ok()
    }
}
fn run_scan(
    s: Arc<Session>,
    root: disk_scan::ScanRoot,
    previous: Option<baseline::Taken>,
    baselines: Arc<baseline::Baselines>,
    channel: impl Progress,
    grant: budget::Grant,
) {
    let pipeline_started = Instant::now();
    let options = disk_scan::ScanOptions {
        workers: s.workers,
        qos: s.qos,
        descriptor_limit: s.descriptor_limit,
        ..Default::default()
    };
    #[cfg(feature = "performance-benchmark")]
    let timing = |phase: &'static str, began: Instant| performance::record(&s, phase, began);
    let (start, ticket) = baselines.acquire(
        &baseline::Fsevents,
        baseline::Request {
            root: &root,
            previous,
            started_at_ms: s.started_at_ms,
            cancel: &s.cancel,
            options,
            #[cfg(feature = "performance-benchmark")]
            timing: &timing,
        },
        || {
            channel.report(s.summary());
        },
    );
    let (seed, prepared_rescan, fallback) = match start {
        baseline::Start::Prepared {
            snapshot,
            stats,
            seed,
        } => (Some(*seed), Some((snapshot, stats)), None),
        baseline::Start::Seed(seed) => (Some(seed), None, None),
        baseline::Start::Full(reason) => (None, None, Some(reason)),
    };
    {
        let mut details = s.scan_details.lock().unwrap();
        details.phase = "scanning".into();
        details.mode = if seed.is_some() {
            "incremental"
        } else {
            "full"
        }
        .into();
        details.fallback_reason = fallback;
    }
    let callback = |_| {
        if !channel.report(s.summary()) {
            s.cancel.store(true, Ordering::Relaxed);
        }
    };
    #[cfg(feature = "performance-benchmark")]
    performance::record(&s, "cache_checks_total", pipeline_started);
    #[cfg(feature = "performance-benchmark")]
    let scanning_started = Instant::now();
    let result = if let Some((snapshot, stats)) =
        prepared_rescan.filter(|_| !s.cancel.load(Ordering::Acquire))
    {
        drop(seed);
        *s.store.write().unwrap() = snapshot;
        callback(disk_scan::Progress {
            entries: 0,
            directories: 0,
            errors: 0,
            excluded: 0,
            elapsed_ms: 0,
        });
        Ok(stats)
    } else if let Some(seed) = seed {
        disk_scan::scan_live_incremental_authorized_with_validation_workers(
            root,
            options,
            s.cancel.clone(),
            s.store.clone(),
            callback,
            seed,
            s.cached_validation_workers,
            |workers| s.scan_details.lock().unwrap().actual_workers = Some(workers),
        )
    } else {
        disk_scan::scan_live_authorized(root, options, s.cancel.clone(), s.store.clone(), callback)
            .map(|_| disk_scan::ReuseStats {
                rescanned_directories: s.store.read().unwrap().worker_directories(),
                ..Default::default()
            })
    };
    #[cfg(feature = "performance-benchmark")]
    performance::record(&s, "scan_and_aggregation", scanning_started);
    let mut scanned = baseline::Scanned::default();
    match result {
        Ok(stats) => {
            scanned = baseline::Scanned {
                fell_back: stats.fallback_reason.is_some(),
                unchanged_metadata: stats.unchanged_metadata,
            };
            let mut details = s.scan_details.lock().unwrap();
            details.reused_entries = stats.reused_entries;
            details.rescanned_directories = stats.rescanned_directories;
            if let Some(reason) = stats.fallback_reason {
                details.mode = "full".into();
                details.fallback_reason = Some(reason);
            }
        }
        Err(e) => mark_failed(&mut s.store.write().unwrap(), e.to_string()),
    }
    if let Some(ticket) = ticket {
        let snapshot = s.store.read().unwrap();
        let published = ticket.publish(
            &snapshot,
            &s.cancel,
            scanned,
            || {
                if !s.begin_caching() {
                    return None;
                }
                channel.report(s.summary_of(&snapshot));
                s.completed_at_ms.store(now_ms(), Ordering::Release);
                Some(cache_store::ScanMetadata {
                    started_at_ms: s.started_at_ms,
                    workers: s.actual_workers(),
                })
            },
            #[cfg(feature = "performance-benchmark")]
            &timing,
        );
        if let Some(published) = published {
            if let Some(warning) = published.warning {
                s.scan_details.lock().unwrap().cache_warning = Some(warning);
            }
            *s.cache_token.lock().unwrap() = Some(published.token);
        }
    }
    let (reuse_note, regions) = {
        let snapshot = s.store.read().unwrap();
        (
            reuse_note(&snapshot),
            (snapshot.state == ScanState::Completed).then(|| volume_paths(&snapshot)),
        )
    };
    if let Some(note) = reuse_note {
        s.scan_details.lock().unwrap().fallback_reason = Some(note.into());
    }
    // After the results are released: reading a volume can hang on a stuck mount.
    if let Some(regions) = regions {
        let _ = s.volumes.set(read_volumes(regions));
    }
    s.store.write().unwrap().stats.elapsed_ms = pipeline_started.elapsed().as_millis() as u64;
    s.scan_details.lock().unwrap().phase = "done".into();
    // Give the share back before the scan reads as ended, so a start on the next event finds it free.
    drop(grant);
    s.finishing.store(false, Ordering::Release);
    channel.report(s.summary());
}
/// A scan target read from the disk and bound to a held descriptor, ready to register as a scan.
struct OpenedTarget {
    root: PathBuf,
    disk: bool,
    root_ancestors: Vec<(PathBuf, safety::Identity)>,
    authorized_root: disk_scan::ScanRoot,
    auto_scope: settings::AutoScope,
}
/// The part of a start that reads the disk, and can hang on an unresponsive mount: it holds no scan lock and
/// touches no session, so it runs before the Activity gate. What registration needs is re-checked by
/// `register_scan` under its own locks: the access gate, then `Slots::replace` (which refuses a slot that is
/// scanning). The held descriptor, not the path, is what the scan walks, so the target changing meanwhile cannot
/// redirect it.
fn open_scan_target(state: &AppState, target_id: String) -> Result<OpenedTarget, String> {
    // Refuse before the target is touched (opening a protected folder can prompt). Checked again before
    // registration, under the lock that registration holds.
    state.access_setup.lock().unwrap().require_scan_allowed()?;
    let (target, root) = registered_target(state, &target_id)?;
    let (resolved_id, disk) = (target_id, target.volume);
    // Before the disk is touched: a location the person has not allowed is not ours to read.
    require_allowed_location(state, &root)?;
    // Cloned out so no lock is held while the disk is read: on an unresponsive mount validate_target and
    // ScanRoot::open stall, and would hold up every other start, discovery and setup call.
    let guard = state
        .target_guards
        .lock()
        .unwrap()
        .get(&resolved_id)
        .cloned()
        .ok_or("Choose the scan target again.")?;
    let guard = validate_target(&guard)?;
    let expected = disk_scan::Identity {
        device: guard.identity.device,
        inode: guard.identity.inode,
        kind: NodeKind::Directory,
    };
    let root_ancestors = guard.ancestors;
    // Bind the selected object to a held no-follow descriptor BEFORE the worker
    // handoff. A later rename can never authorize a different root object.
    let authorized_root =
        disk_scan::ScanRoot::open(root.clone(), expected).map_err(|e| e.to_string())?;
    let auto_scope = if platform::is_volume_root(&authorized_root) {
        settings::AutoScope::Volume
    } else {
        settings::AutoScope::Folder
    };
    Ok(OpenedTarget {
        root,
        disk,
        root_ancestors,
        authorized_root,
        auto_scope,
    })
}
/// Opens the target and registers its scan, as `start_scan` does past the Activity gate and Quick Look close.
#[cfg(test)]
fn start_scan_impl(
    state: &AppState,
    target_id: String,
    on_event: impl Progress,
) -> Result<String, String> {
    register_scan(state, open_scan_target(state, target_id)?, on_event)
}
/// Registers the scan of an opened target in its slot and starts its thread. Call it holding the Activity gate.
fn register_scan(
    state: &AppState,
    opened: OpenedTarget,
    on_event: impl Progress,
) -> Result<String, String> {
    let OpenedTarget {
        root,
        disk,
        root_ancestors,
        authorized_root,
        auto_scope,
    } = opened;
    let scheduling_conditions = platform::scheduling_conditions();
    let (workers, cached_validation_workers) =
        settings::ScanSettings::default().resolve_scan_workers(auto_scope, scheduling_conditions);
    // Hold through session registration, so restart cannot race a scan.
    let access = state.access_setup.lock().unwrap();
    access.require_scan_allowed()?;
    // Only this scan's own slot is replaced and used as the rescan baseline; other disks keep theirs.
    let key = if disk {
        Slot::Disk(root.clone())
    } else {
        Slot::Folder
    };
    let mut started = state.scans.replace(
        key,
        Request {
            root,
            root_ancestors,
            workers,
            cached_validation_workers,
            qos: disk_scan::ScanQos::Automatic,
        },
    )?;
    // The session is registered and counts as running, so restart and setup refuse without this lock. Taking
    // the old results is not part of the access status, so other starts and the status need not wait for it.
    drop(access);
    let previous = started.take_previous();
    let slots::Started {
        session: s, grant, ..
    } = started;
    let baselines = state.baselines.clone();
    let id = s.id.clone();
    let (unstarted, unstarted_events) = (s.clone(), on_event.clone());
    std::thread::Builder::new()
        .name("scan".into())
        .spawn(move || {
            let (session, events) = (s.clone(), on_event.clone());
            let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_scan(s, authorized_root, previous, baselines, on_event, grant)
            }));
            // The grant went back as the closure unwound.
            if ended.is_err() {
                end_panicked_scan(&session, &events);
            }
        })
        .map_err(|e| {
            // The OS refused the thread. The session is already registered as running and nothing else would
            // end it; the refused closure was dropped, which returned the grant.
            end_panicked_scan(&unstarted, &unstarted_events);
            format!("Could not start the scan: {e}")
        })?;
    Ok(id)
}
#[tauri::command]
fn cancel_scan(state: State<'_, AppState>, scan_id: String) -> Result<(), String> {
    state.scans.find(&scan_id)?.request_cancel()
}
/// Drops a live scan whose disk was ejected: stops it if it is running, then frees its slot.
/// A scan that has not ended yet keeps counting as running until it does.
#[tauri::command]
fn discard_scan(state: State<'_, AppState>, scan_id: String) {
    state.scans.discard(&scan_id);
}
#[tauri::command]
async fn scan_summary(state: State<'_, AppState>, scan_id: String) -> Result<Summary, String> {
    let s = state.scans.find(&scan_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        let summary = s.summary();
        s.check_valid()?;
        Ok(summary)
    })
    .await
    .map_err(|e| e.to_string())?
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum IssueKind {
    Errors,
    Restricted,
    Other,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct IssueView {
    category: &'static str,
    path: String,
    message: String,
    error_kind: Option<String>,
    raw_os_error: Option<i32>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct IssuePage {
    scan_id: String,
    // Details belong to the scan root; paths are display-only, never action inputs.
    node_id: u32,
    kind: IssueKind,
    total: u64,
    retained_total: usize,
    offset: usize,
    items: Vec<IssueView>,
}
#[tauri::command]
async fn get_scan_issues(
    state: State<'_, AppState>,
    scan_id: String,
    kind: IssueKind,
    offset: usize,
    limit: usize,
) -> Result<IssuePage, String> {
    if !(1..=100).contains(&limit) {
        return Err("Request between 1 and 100 scan details.".into());
    }
    let s = state.scans.find(&scan_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        let snapshot = s.store.read().unwrap();
        s.check_valid()?;
        let (details, total) = match kind {
            IssueKind::Errors => (&snapshot.errors, snapshot.stats.errors),
            IssueKind::Restricted => (&snapshot.errors, snapshot.stats.restricted_system_issues),
            IssueKind::Other => (
                &snapshot.errors,
                snapshot
                    .stats
                    .errors
                    .saturating_sub(snapshot.stats.restricted_system_issues),
            ),
        };
        let included = |issue: &disk_scan::ScanIssue| match kind {
            IssueKind::Restricted => disk_scan::is_system_restriction(issue),
            IssueKind::Other => !disk_scan::is_system_restriction(issue),
            IssueKind::Errors => true,
        };
        let retained_total = match kind {
            IssueKind::Restricted | IssueKind::Other => {
                details.iter().filter(|issue| included(issue)).count()
            }
            IssueKind::Errors => details.len(),
        };
        let page = IssuePage {
            scan_id,
            node_id: 0,
            kind,
            total,
            retained_total,
            offset,
            items: details
                .iter()
                .filter(|issue| included(issue))
                .skip(offset)
                .take(limit)
                .map(|issue| IssueView {
                    category: if disk_scan::is_system_restriction(issue) {
                        "restrictedSystem"
                    } else {
                        "other"
                    },
                    path: issue.path.to_string_lossy().into_owned(),
                    message: issue.message.clone(),
                    error_kind: issue.error_kind.clone(),
                    raw_os_error: issue.raw_os_error,
                })
                .collect(),
        };
        s.check_valid()?;
        Ok(page)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn get_node(
    state: State<'_, AppState>,
    scan_id: String,
    node_id: u32,
) -> Result<NodeView, String> {
    let s = state.scans.find(&scan_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        let snapshot = s.store.read().unwrap();
        s.check_valid()?;
        let issues = issue_index(&s, &snapshot);
        let n = snapshot.node(node_id).ok_or("Node not yet available")?;
        let node = view(&n, &issues.1)?;
        s.check_valid()?;
        Ok(node)
    })
    .await
    .map_err(|e| e.to_string())?
}
#[derive(Serialize)]
struct Page {
    items: Vec<NodeView>,
    total: usize,
}
struct MapSortKey<'a> {
    size: u64,
    display_name: Cow<'a, str>,
}
#[cfg(any(test, feature = "performance-benchmark"))]
#[derive(Clone, Copy, Default, Serialize)]
struct MapSortScratch {
    key_vector: disk_scan::BufferStorage,
    owned_lossy_names: disk_scan::BufferStorage,
    temporary_ids: disk_scan::BufferStorage,
}
#[cfg(any(test, feature = "performance-benchmark"))]
impl MapSortScratch {
    fn from_keys(keys: &Vec<MapSortKey<'_>>) -> Self {
        let mut owned_lossy_names = disk_scan::BufferStorage::default();
        for key in keys {
            if let Cow::Owned(name) = &key.display_name {
                owned_lossy_names.length_bytes += name.len();
                owned_lossy_names.capacity_bytes += name.capacity();
            }
        }
        Self {
            key_vector: disk_scan::BufferStorage {
                length_bytes: keys.len() * std::mem::size_of::<MapSortKey<'_>>(),
                capacity_bytes: keys.capacity() * std::mem::size_of::<MapSortKey<'_>>(),
            },
            owned_lossy_names,
            temporary_ids: disk_scan::BufferStorage::default(),
        }
    }
    fn capacity_bytes(self) -> usize {
        self.key_vector.capacity_bytes
            + self.owned_lossy_names.capacity_bytes
            + self.temporary_ids.capacity_bytes
    }
}
struct MapChildOrder {
    ids: Vec<u32>,
    #[cfg(any(test, feature = "performance-benchmark"))]
    scratch: MapSortScratch,
}
fn sort_all_map_children(snapshot: &Snapshot, children: &[u32]) -> Result<MapChildOrder, String> {
    let mut keys = Vec::with_capacity(children.len());
    let mut positions = Vec::with_capacity(children.len());
    for (position, &id) in children.iter().enumerate() {
        let node = snapshot.node(id).ok_or("Unknown map child")?;
        positions.push(u32::try_from(position).map_err(|_| "Too many map children")?);
        keys.push(MapSortKey {
            size: node.allocated_size,
            display_name: snapshot.display_name(id)?,
        });
    }
    #[cfg(any(test, feature = "performance-benchmark"))]
    let scratch = MapSortScratch::from_keys(&keys);
    // Keep the original u32 sorting representation and comparison outcomes.
    // Position indirection preserves the old unstable permutation for equal
    // keys, including repeated IDs; no ID or directory-kind tie is added.
    positions.sort_unstable_by(|&a, &b| {
        keys[b as usize]
            .size
            .cmp(&keys[a as usize].size)
            .then_with(|| {
                keys[a as usize]
                    .display_name
                    .cmp(&keys[b as usize].display_name)
            })
    });
    for position in &mut positions {
        *position = children[*position as usize];
    }
    // Borrowed keys and any owned lossy strings drop here; caches retain IDs.
    Ok(MapChildOrder {
        ids: positions,
        #[cfg(any(test, feature = "performance-benchmark"))]
        scratch,
    })
}
// Map queries omit zero-sized children. Keep those entries out of retained caches
// and usually out of sort scratch as well. Unstable sorting can permute equal
// positive keys differently when zeros are removed, so ties use the original
// full ordering before filtering. This preserves historical aggregate cutoffs.
fn sort_map_children(snapshot: &Snapshot, children: &[u32]) -> Result<MapChildOrder, String> {
    let mut positive_count = 0;
    for &id in children {
        let node = snapshot.node(id).ok_or("Unknown map child")?;
        positive_count += usize::from(node.allocated_size > 0);
    }
    if positive_count == children.len() {
        return sort_all_map_children(snapshot, children);
    }
    let mut keys = Vec::with_capacity(positive_count);
    let mut ids = Vec::with_capacity(positive_count);
    for &id in children {
        let node = snapshot.node(id).ok_or("Unknown map child")?;
        let size = node.allocated_size;
        if size > 0 {
            ids.push(id);
            keys.push(MapSortKey {
                size,
                display_name: snapshot.display_name(id)?,
            });
        }
    }
    let mut positions = Vec::with_capacity(positive_count);
    for position in 0..positive_count {
        positions.push(u32::try_from(position).map_err(|_| "Too many map children")?);
    }
    let compare = |&a: &u32, &b: &u32| {
        let (a, b) = (a as usize, b as usize);
        keys[b]
            .size
            .cmp(&keys[a].size)
            .then_with(|| keys[a].display_name.cmp(&keys[b].display_name))
    };
    positions.sort_unstable_by(compare);
    #[cfg(any(test, feature = "performance-benchmark"))]
    let scratch = MapSortScratch {
        temporary_ids: disk_scan::BufferStorage {
            length_bytes: ids.len() * std::mem::size_of::<u32>(),
            capacity_bytes: ids.capacity() * std::mem::size_of::<u32>(),
        },
        ..MapSortScratch::from_keys(&keys)
    };
    if positions
        .windows(2)
        .any(|pair| compare(&pair[0], &pair[1]).is_eq())
    {
        // Drop sparse temporary buffers before allocating legacy tie scratch.
        drop(positions);
        drop(keys);
        drop(ids);
        let mut order = sort_all_map_children(snapshot, children)?;
        order
            .ids
            .retain(|&id| snapshot.node(id).unwrap().allocated_size > 0);
        // A filtered Vec otherwise retains the full directory's capacity.
        order.ids.shrink_to_fit();
        #[cfg(any(test, feature = "performance-benchmark"))]
        if scratch.capacity_bytes() > order.scratch.capacity_bytes() {
            order.scratch = scratch;
        }
        return Ok(order);
    }
    for position in &mut positions {
        *position = ids[*position as usize];
    }
    Ok(MapChildOrder {
        ids: positions,
        #[cfg(any(test, feature = "performance-benchmark"))]
        scratch,
    })
}
fn sorted_children(s: &Session, snapshot: &Snapshot, id: u32) -> Result<Arc<[u32]>, String> {
    let n = snapshot.node(id).ok_or("Unknown node")?;
    let mut cache = s.sorts.lock().unwrap();
    if snapshot.state != ScanState::Running {
        if let Some(ids) = cache.get(&id) {
            return Ok(Arc::clone(ids));
        }
    }
    let order = sort_map_children(snapshot, n.children())?;
    let ids: Arc<[u32]> = order.ids.into();
    if snapshot.state != ScanState::Running {
        cache.insert(id, Arc::clone(&ids));
    }
    drop(cache);
    #[cfg(feature = "performance-benchmark")]
    {
        let mut details = s.scan_details.lock().unwrap();
        // One actual sort sample with the largest combined requested capacity;
        // category maxima are not summed across unrelated/concurrent queries.
        if details
            .map_sort_scratch
            .is_none_or(|sample| order.scratch.capacity_bytes() > sample.capacity_bytes())
        {
            details.map_sort_scratch = Some(order.scratch);
        }
    }

    Ok(ids)
}
async fn list_page(
    s: Arc<Session>,
    select: impl FnOnce(&Session, &Snapshot) -> Result<(Vec<u32>, usize), String> + Send + 'static,
) -> Result<Page, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let snapshot = s.store.read().unwrap();
        s.check_valid()?;
        let (ids, total) = select(&s, &snapshot)?;
        let issues = issue_index(&s, &snapshot);
        let page = Page {
            total,
            items: ids
                .into_iter()
                .map(|id| view(&snapshot.node(id).ok_or("Unknown node")?, &issues.1))
                .collect::<Result<Vec<_>, String>>()?,
        };
        s.check_valid()?;
        Ok(page)
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
async fn get_children(
    state: State<'_, AppState>,
    scan_id: String,
    node_id: u32,
    offset: usize,
    limit: usize,
    sort: Option<String>,
) -> Result<Page, String> {
    let s = state.scans.find(&scan_id)?;
    let order = sorting::Order::parse(sort.as_deref())?;
    list_page(s, move |s, snapshot| {
        s.list_folder
            .lock()
            .unwrap()
            .page(snapshot, node_id, order, offset, limit)
    })
    .await
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MapData {
    nodes: Vec<NodeView>,
    root_id: u32,
}
#[tauri::command]
async fn get_map(
    state: State<'_, AppState>,
    scan_id: String,
    node_id: u32,
    limit: usize,
    color_mode: Option<String>,
) -> Result<MapData, String> {
    let s = state.scans.find(&scan_id)?;
    match color_mode.as_deref() {
        None | Some("folder") => {}
        Some("fileType") => {
            return tauri::async_runtime::spawn_blocking(move || {
                let snapshot = s.store.read().unwrap();
                s.check_valid()?;
                let issues = issue_index(&s, &snapshot);
                let result = file_type_map::build(&snapshot, node_id, limit, &issues.1)?;
                s.check_valid()?;
                Ok(result)
            })
            .await
            .map_err(|e| e.to_string())?;
        }
        _ => return Err("Unknown map color mode".into()),
    }
    tauri::async_runtime::spawn_blocking(move || {
        let snapshot = s.store.read().unwrap();
        s.check_valid()?;
        let issues = issue_index(&s, &snapshot);
        let root = snapshot.node(node_id).ok_or("Unknown node")?;
        let budget = limit.clamp(2, 5000);
        let mut nodes = vec![view(&root, &issues.1)?];
        let mut queue = VecDeque::from([node_id]);
        let mut aggregate_id = 0x80000000u32;
        while let Some(id) = queue.pop_front() {
            if nodes.len() >= budget {
                break;
            }
            let positive = sorted_children(&s, &snapshot, id)?;
            let remaining = budget - nodes.len();
            let take = if positive.len() > remaining {
                remaining.saturating_sub(1)
            } else {
                positive.len()
            };
            for child in positive.iter().take(take) {
                let n = snapshot.node(*child).ok_or("Unknown node")?;
                nodes.push(view(&n, &issues.1)?);
                if n.is_directory {
                    queue.push_back(*child);
                }
            }
            if take < positive.len() {
                let allocated = positive.iter().skip(take).try_fold(0u64, |a, i| {
                    let n = snapshot.node(*i).ok_or("Unknown node")?;
                    Ok::<_, String>(a.saturating_add(n.allocated_size))
                })?;
                nodes.push(NodeView {
                    id: aggregate_id,
                    parent_id: Some(id),
                    name: format!("{} smaller items", positive.len() - take),
                    path: String::new(),
                    path_key: String::new(),
                    kind: "aggregate".into(),
                    allocated_bytes: allocated,
                    raw_allocated_bytes: 0,
                    verified_clone: false,
                    clone_deduction_bytes: 0,
                    clone_owner: None,
                    // The items it groups; the map writes the count in the user's locale.
                    children_count: positive.len() - take,
                    incomplete: false,
                    excluded: false,
                    file_type: None,
                    file_count: None,
                });
                aggregate_id += 1;
            }
        }
        s.check_valid()?;
        Ok(MapData {
            nodes,
            root_id: node_id,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
async fn search_nodes(
    state: State<'_, AppState>,
    scan_id: String,
    query: String,
    offset: usize,
    limit: usize,
    sort: Option<String>,
) -> Result<Page, String> {
    let s = state.scans.find(&scan_id)?;
    let order = sorting::Order::parse(sort.as_deref())?;
    let query = filters::Query::search(query, order)?;
    list_page(s, move |s, snapshot| {
        s.filters
            .lock()
            .unwrap()
            .page(snapshot, &query, offset, limit)
    })
    .await
}
#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn filter_nodes(
    state: State<'_, AppState>,
    scan_id: String,
    query: String,
    category: String,
    min_bytes: Option<u64>,
    max_bytes: Option<u64>,
    offset: usize,
    limit: usize,
    sort: Option<String>,
    extension: Option<String>,
    scope_id: Option<u32>,
) -> Result<Page, String> {
    let s = state.scans.find(&scan_id)?;
    let order = sorting::Order::parse(sort.as_deref())?;
    let query = filters::Query::with_order(query, category, min_bytes, max_bytes, order)?
        .with_file_type(extension, scope_id);
    list_page(s, move |s, snapshot| {
        s.filters
            .lock()
            .unwrap()
            .page(snapshot, &query, offset, limit)
    })
    .await
}
#[tauri::command]
async fn get_file_types(
    state: State<'_, AppState>,
    scan_id: String,
    node_id: u32,
) -> Result<file_types::Summary, String> {
    let s = state.scans.find(&scan_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        let snapshot = s.store.read().unwrap();
        s.check_valid()?;
        let mut result = file_types::summarize(&snapshot, node_id)?;
        let scope = snapshot.node(node_id).ok_or("Unknown scope node")?;
        let directory = scope.identity.kind == NodeKind::Directory;
        let path = scope.path()?;
        let issues = issue_index(&s, &snapshot);
        result.incomplete = is_incomplete(&issues.1, &path, directory);
        s.check_valid()?;
        Ok(result)
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
async fn get_file_type_highlights(
    state: State<'_, AppState>,
    scan_id: String,
    node_id: u32,
    extension: String,
    node_ids: Vec<u32>,
) -> Result<Vec<u32>, String> {
    if node_ids.len() > 5000 {
        return Err("At most 5000 visible nodes may be highlighted".into());
    }
    let s = state.scans.find(&scan_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        let snapshot = s.store.read().unwrap();
        s.check_valid()?;
        let result = file_types::highlights(&snapshot, node_id, &extension, &node_ids)?;
        s.check_valid()?;
        Ok(result)
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
async fn get_explorer_preferences(
    state: State<'_, AppState>,
) -> Result<explorer_preferences::View, String> {
    Ok(state.explorer_preferences.lock().unwrap().view())
}
#[tauri::command]
async fn set_explorer_sort(
    state: State<'_, AppState>,
    sort: String,
) -> Result<explorer_preferences::View, String> {
    let order = sorting::Order::parse(Some(&sort))?;
    // Reserve ordering before dispatch; blocking jobs may run out of order.
    let mut prior = state.sort_requests.load(Ordering::Acquire);
    let request = loop {
        let next = prior
            .checked_add(1)
            .ok_or("Sort request limit exceeded. Restart the app.")?;
        match state.sort_requests.compare_exchange_weak(
            prior,
            next,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break next,
            Err(current) => prior = current,
        }
    };
    let preferences = state.explorer_preferences.clone();
    let requests = state.sort_requests.clone();
    tauri::async_runtime::spawn_blocking(move || {
        save_sort_request(&preferences, &requests, request, order)
    })
    .await
    .map_err(|e| e.to_string())?
}
fn save_sort_request(
    preferences: &Mutex<explorer_preferences::Preferences>,
    requests: &AtomicU64,
    request: u64,
    order: sorting::Order,
) -> Result<explorer_preferences::View, String> {
    let mut preferences = preferences.lock().unwrap();
    if request != requests.load(Ordering::Acquire) {
        return Err("A newer sort choice superseded this request.".into());
    }
    preferences.save(order)
}
fn preview_item(s: &Session, node_id: u32) -> Result<preview_validation::Item, String> {
    let snapshot = s.peek_completed()?;
    preview_validation::Item::from_snapshot(&snapshot, node_id, &s.root_ancestors)
}
#[tauri::command]
async fn quick_look_node<R: tauri::Runtime>(
    state: State<'_, AppState>,
    scan_id: String,
    node_id: u32,
    app: tauri::AppHandle<R>,
) -> Result<quick_look::Status, String> {
    let activity = Activity::begin(&state.activity)?;
    let s = state.scans.find(&scan_id)?;
    let registry = state.preview.clone();
    let current = registry.status();
    if current.open
        && current.scan_id.as_deref() == Some(&scan_id)
        && current.node_id == Some(node_id)
    {
        return quick_look::close(app, registry).await;
    }
    let item = preview_item(&s, node_id)?;
    let revision = registry.begin()?;
    let result = async {
        let scans = state.scans.clone();
        let work_s = s.clone();
        let work_registry = registry.clone();
        let path = item.path.clone();
        let (check, refresh) = tauri::async_runtime::spawn_blocking(
            move || -> Result<(quick_look::Check, quick_look::Check), String> {
                let held = work_s.hold(Need::Live)?;
                let held_file = Arc::new(item.open_checked()?);
                // Final filesystem validation runs immediately before dispatch on
                // this blocking worker. Main-thread callbacks check authority only;
                // the documented path-URL race includes the main-queue handoff.
                let _fresh = item.open_checked()?;
                drop(held);
                let weak_session = Arc::downgrade(&work_s);
                let weak_scans = Arc::downgrade(&scans);
                let check: quick_look::Check = Arc::new(move || {
                    if !work_registry.is_current(revision) {
                        return Err("Quick Look request was dismissed.".into());
                    }
                    let current_session = weak_session
                        .upgrade()
                        .ok_or("Preview session was released.")?;
                    let scans = weak_scans.upgrade().ok_or("Preview host was released.")?;
                    if !scans.is_live(&current_session) {
                        return Err("Preview session changed. Select a current file.".into());
                    }
                    drop(current_session.peek_completed()?);
                    let _keep_inode_alive = &held_file;
                    Ok(())
                });
                check()?;
                let authority = check.clone();
                let refresh: quick_look::Check = Arc::new(move || {
                    authority()?;
                    // Repeat identity validation after deliberate native waits,
                    // on a blocking worker immediately before each dispatch.
                    let _fresh = item.open_checked()?;
                    Ok(())
                });
                Ok((check, refresh))
            },
        )
        .await
        .map_err(|e| e.to_string())??;
        let window = app
            .get_webview_window("main")
            .ok_or("The main preview window is unavailable.")?;
        quick_look::present(
            app.clone(),
            window,
            registry.clone(),
            revision,
            scan_id,
            node_id,
            path,
            check,
            refresh,
        )
        .await
    }
    .await;
    if result.is_err() && registry.is_current(revision) {
        // A failed current request cannot leave old controller authority live.
        quick_look::close(app, registry).await?;
    }
    drop(activity);
    result
}
#[tauri::command]
async fn close_quick_look<R: tauri::Runtime>(
    state: State<'_, AppState>,
    app: tauri::AppHandle<R>,
) -> Result<quick_look::Status, String> {
    quick_look::close(app, state.preview.clone()).await
}
#[tauri::command]
async fn reveal_node(
    state: State<'_, AppState>,
    scan_id: String,
    node_id: u32,
) -> Result<(), String> {
    let _activity = Activity::begin(&state.activity)?;
    let s = state.scans.find(&scan_id)?;
    tauri::async_runtime::spawn_blocking(move || reveal_in(&s, node_id, platform::reveal))
        .await
        .map_err(|e| e.to_string())?
}
/// Shows node `node_id` of `s` with `reveal`, once the item and its ancestors on disk are still what the scan
/// recorded: a path now holding another item is not shown as this one.
fn reveal_in(
    s: &Session,
    node_id: u32,
    reveal: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    let _held = s.hold(Need::Live)?;
    // Copied out so the store is not read-locked while Finder opens, which can take seconds.
    let item = {
        let snapshot = s.store.read().map_err(|e| e.to_string())?;
        preview_validation::Item::for_reveal(&snapshot, node_id, &s.root_ancestors)?
    };
    item.verify_paths()?;
    reveal(&item.path)
}
#[tauri::command]
async fn prepare_trash(
    state: State<'_, AppState>,
    scan_id: String,
    node_ids: Vec<u32>,
) -> Result<Review, String> {
    let _activity = Activity::begin(&state.activity)?;
    let s = state.scans.find(&scan_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        cleanup::review(&s, cleanup::Pick::Nodes(&node_ids))
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
async fn commit_trash<R: tauri::Runtime>(
    state: State<'_, AppState>,
    scan_id: String,
    token: String,
    app: tauri::AppHandle<R>,
) -> Result<TrashResult, String> {
    commit_cleanup(state, scan_id, token, app, false).await
}
async fn commit_cleanup<R: tauri::Runtime>(
    state: State<'_, AppState>,
    scan_id: String,
    token: String,
    app: tauri::AppHandle<R>,
    queued: bool,
) -> Result<TrashResult, String> {
    // Nothing moves before the blocking task, so these refusals say so like `cleanup::commit`'s; a task that panics
    // may have moved something, and its error keeps no prefix.
    let activity = Activity::begin(&state.activity).map_err(cleanup::nothing_moved)?;
    quick_look::close(app.clone(), state.preview.clone())
        .await
        .map_err(cleanup::nothing_moved)?;
    let s = state.scans.find(&scan_id).map_err(cleanup::nothing_moved)?;
    let access_setup = state.access_setup.clone();
    let queue = state.cleanup_queue.clone();
    let others: Vec<_> = state.scans.sessions().into_iter().map(|(_, o)| o).collect();
    tauri::async_runtime::spawn_blocking(move || {
        let _activity = activity;
        // Restart waits for an in-flight native cleanup.
        let _access = access_setup.lock().unwrap();
        cleanup::commit(&s, &queue, &token, queued, &others, cleanup::native_trash)
    })
    .await
    .map_err(|e| e.to_string())?
}
async fn queue_response(state: &AppState) -> Result<cleanup_queue::View, String> {
    let sessions = state.scans.sessions();
    let queue = state.cleanup_queue.clone();
    tauri::async_runtime::spawn_blocking(move || cleanup::queue_view(&queue, &sessions))
        .await
        .map_err(|e| e.to_string())
}
#[tauri::command]
async fn list_cleanup_queue(state: State<'_, AppState>) -> Result<cleanup_queue::View, String> {
    queue_response(&state).await
}
#[tauri::command]
async fn add_cleanup_queue(
    state: State<'_, AppState>,
    scan_id: String,
    node_ids: Vec<u32>,
) -> Result<cleanup_queue::View, String> {
    let activity = Activity::begin(&state.activity)?;
    if node_ids.len() > 100_000 {
        return Err("Add at most 100,000 selection references at a time.".into());
    }
    let s = state.scans.find(&scan_id)?;
    let queue = state.cleanup_queue.clone();
    tauri::async_runtime::spawn_blocking(move || cleanup::add(&s, &queue, &node_ids))
        .await
        .map_err(|e| e.to_string())??;
    // The view checks the disk, which can hang: it must not hold the gate.
    drop(activity);
    queue_response(&state).await
}
#[tauri::command]
async fn remove_cleanup_queue(
    state: State<'_, AppState>,
    entry_ids: Vec<String>,
) -> Result<cleanup_queue::View, String> {
    let activity = Activity::begin(&state.activity)?;
    let queue = state.cleanup_queue.clone();
    tauri::async_runtime::spawn_blocking(move || queue.lock().unwrap().remove(&entry_ids))
        .await
        .map_err(|e| e.to_string())??;
    drop(activity);
    queue_response(&state).await
}
#[tauri::command]
async fn clear_cleanup_queue(state: State<'_, AppState>) -> Result<cleanup_queue::View, String> {
    let activity = Activity::begin(&state.activity)?;
    let queue = state.cleanup_queue.clone();
    tauri::async_runtime::spawn_blocking(move || queue.lock().unwrap().clear())
        .await
        .map_err(|e| e.to_string())??;
    drop(activity);
    queue_response(&state).await
}
/// The recorded root of a queue entry, for a rescan of it.
fn queued_root(state: &AppState, entry_id: &str) -> Result<safety::CheckedItem, String> {
    let q = state.cleanup_queue.lock().unwrap();
    q.require_mutable()?;
    Ok(q.entries
        .iter()
        .find(|c| c.id == entry_id)
        .ok_or("Unknown cleanup queue entry.")?
        .root_checked())
}
#[tauri::command]
async fn cleanup_queue_target(
    state: State<'_, AppState>,
    entry_id: String,
) -> Result<platform::Target, String> {
    // validate_target, statfs and statvfs can hang on an unresponsive mount: they run off the async workers and
    // before the gate, so a stalled disk never keeps every other operation refused.
    let root = queued_root(&state, &entry_id)?;
    let (root, guard, target) = tauri::async_runtime::spawn_blocking(move || {
        let guard = validate_target(&root)?;
        platform::ensure_local_volume(&root.path)?;
        let name = platform::folder_name(&root.path);
        // Flag a disk root like the Disks list does, so its scan uses the disk's own slot.
        let mut target = platform::target(&root.path, name);
        target.volume = platform::is_disk_path(&root.path);
        Ok::<_, String>((root, guard, target))
    })
    .await
    .map_err(|e| e.to_string())??;
    let _activity = Activity::begin(&state.activity)?;
    // The queue may have changed while the disk was read; the exclusive gate now keeps it from changing.
    let recorded = queued_root(&state, &entry_id)?;
    if recorded.path != root.path || recorded.identity != root.identity {
        return Err("Unknown cleanup queue entry.".into());
    }
    // Retain the recorded guard, with the device numbers validation just read when the disk was numbered anew.
    // register() rereads authority and could accept a replacement occurring between validation and registration;
    // start_scan validates this original guard.
    Ok(retain_target(&state, target, guard))
}
#[tauri::command]
async fn prepare_cleanup_queue(
    state: State<'_, AppState>,
    scan_id: String,
) -> Result<Review, String> {
    let _activity = Activity::begin(&state.activity)?;
    let s = state.scans.find(&scan_id)?;
    let scans = state.scans.sessions();
    let queue = state.cleanup_queue.clone();
    tauri::async_runtime::spawn_blocking(move || {
        cleanup::review(&s, cleanup::Pick::Queue(&queue, &scans))
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
async fn commit_cleanup_queue<R: tauri::Runtime>(
    state: State<'_, AppState>,
    scan_id: String,
    token: String,
    app: tauri::AppHandle<R>,
) -> Result<TrashResult, String> {
    commit_cleanup(state, scan_id, token, app, true).await
}
#[tauri::command]
fn get_edition() -> edition::Edition {
    edition::CURRENT
}
// Off the main thread: opening System Settings can block.
#[tauri::command]
async fn open_full_disk_access() -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(platform::full_disk_access)
        .await
        .map_err(|e| e.to_string())?
}
// Off the async workers: the lock is held across a native cleanup, which can hang on a slow disk.
#[tauri::command]
async fn full_disk_access_status(
    state: State<'_, AppState>,
) -> Result<access_setup::SetupInfo, String> {
    let access_setup = state.access_setup.clone();
    tauri::async_runtime::spawn_blocking(move || access_setup.lock().unwrap().info())
        .await
        .map_err(|e| e.to_string())
}
#[tauri::command]
async fn scan_without_full_disk_access(
    state: State<'_, AppState>,
) -> Result<access_setup::SetupInfo, String> {
    let access_setup = state.access_setup.clone();
    tauri::async_runtime::spawn_blocking(move || access_setup.lock().unwrap().allow_scan_anyway())
        .await
        .map_err(|e| e.to_string())
}
fn setup_idle(state: &AppState) -> Result<(), String> {
    state
        .scans
        .require_idle("Wait for the current scan to stop before restarting.")
}
#[tauri::command]
async fn restart_app<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let _activity = Activity::begin(&state.activity)?;
    {
        let _access = state.access_setup.lock().unwrap();
        setup_idle(&state)?;
    }
    quick_look::close(app.clone(), state.preview.clone()).await?;
    // Restart launches the replacement before this process exits.
    if let Some(lock) = app.try_state::<std::fs::File>() {
        lock.unlock().map_err(|error| error.to_string())?;
    }
    app.restart()
}
pub fn run() {
    // Before AppState reads the limit: scans split what this process may hold open.
    budget::raise_descriptor_limit();
    #[cfg(feature = "performance-benchmark")]
    let benchmark_config = performance::read_config().unwrap_or_else(|error| {
        eprintln!("{error}");
        std::process::exit(2);
    });
    tauri::Builder::default()
        .manage(AppState::default())
        .setup(move |app| {
            #[cfg(feature = "performance-benchmark")]
            let data = benchmark_config.state_dir.clone();
            #[cfg(not(feature = "performance-benchmark"))]
            let data = app.path().app_data_dir()?;
            app.manage(instance::acquire(&data)?);
            cleanup::set_app_data(&data);
            // Restoring starts access to every Allowed location for the app's lifetime.
            #[cfg(target_os = "macos")]
            if edition::CURRENT.scan_targets_require_allowed_location {
                *app.state::<AppState>().allowed_locations.lock().unwrap() =
                    Some(allowed_locations::AllowedLocations::restore_all(
                        Box::new(allowed_locations_native::NativeBookmarks::default()),
                        data.join("allowed-locations.json"),
                    ));
            }
            #[cfg(feature = "performance-benchmark")]
            {
                performance::install(app, benchmark_config).map_err(std::io::Error::other)?;
                Ok(())
            }
            #[cfg(not(feature = "performance-benchmark"))]
            {
            let config = app.path().app_config_dir()?;
            *app.state::<AppState>().explorer_preferences.lock().unwrap() =
                explorer_preferences::Preferences::load(&config);
            app.state::<AppState>().baselines.configure(data.join("rescan-cache"));
            *app.state::<AppState>().cleanup_queue.lock().unwrap() = cleanup_queue::Queue::load(data.join("cleanup-queue"));
            *app.state::<AppState>().access_setup.lock().unwrap() =
                access_setup::AccessSetup::new(&std::env::current_exe()?);
            Ok(())
            }
        })
        .on_page_load(|webview, payload| {
            #[cfg(feature = "performance-benchmark")]
            if payload.event() == tauri::webview::PageLoadEvent::Finished {
                if let Some(config) = performance::app_config() {
                    let data = serde_json::json!({"root":config.root,"mode":config.mode,"interactions":config.interactions});
                    let _ = webview.eval(format!(r#"window.__PERFORMANCE_BENCHMARK__ = {data}; window.dispatchEvent(new Event("performance-config"));"#));
                }
            }
            #[cfg(not(feature = "performance-benchmark"))]
            let _ = (webview, payload);
        })
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .invoke_handler(tauri::generate_handler![
            discover_targets,
            mounted_volumes,
            choose_folder,
            allow_access,
            remove_access,
            allowed_target_ids,
            start_scan,
            cancel_scan,
            discard_scan,
            scan_summary,
            get_scan_issues,
            get_node,
            get_children,
            get_map,
            search_nodes,
            filter_nodes,
            get_file_types,
            get_file_type_highlights,
            get_explorer_preferences,
            set_explorer_sort,
            quick_look_node,
            close_quick_look,
            reveal_node,
            list_cleanup_queue,
            add_cleanup_queue,
            remove_cleanup_queue,
            clear_cleanup_queue,
            cleanup_queue_target,
            prepare_cleanup_queue,
            commit_cleanup_queue,
            prepare_trash,
            commit_trash,
            open_full_disk_access,
            full_disk_access_status,
            scan_without_full_disk_access,
            restart_app,
            get_edition
        ])
        .on_window_event(|window, event| {
            if window.label() == "main" && matches!(event, tauri::WindowEvent::Destroyed) {
                window.state::<AppState>().preview.invalidate();
            }
        })
        .run(tauri::generate_context!())
        .unwrap_or_else(|error| {
            // A second instance fails in setup; show that message, not a panic report.
            eprintln!("{error}");
            std::process::exit(1);
        });
}

#[cfg(test)]
mod tests;
