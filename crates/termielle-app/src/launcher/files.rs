use super::score::document_score;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, ReadDir};
use std::io::{BufReader, Read, Write};
use std::os::windows::{ffi::OsStrExt, fs::MetadataExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use termielle_core::LauncherConfig;
use windows::Win32::Storage::FileSystem::{
    GetDriveTypeW, GetLogicalDrives, MOVEFILE_REPLACE_EXISTING, MoveFileExW,
};

/// The most files one search returns.
const MAX_RESULTS: usize = 6;
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
};
use windows::core::PCWSTR;

const MAX_FILES: usize = 50_000;
const MAX_INDEX_BYTES: usize = 8 * 1024 * 1024;
const MAX_CACHE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_VISITED: usize = 1_000_000;
const MAX_HISTORY: usize = 512;
/// A search this long after the last scan scans again.
const RESCAN_AFTER: Duration = Duration::from_secs(300);
/// The index is dropped from memory this long after its last use; the next
/// search reads it back from the cache file.
const UNLOAD_AFTER: Duration = Duration::from_secs(60);
const SKIP_ATTRIBUTES: u32 = 0x2 | 0x4 | 0x400 | 0x1000 | 0x40000 | 0x400000;

pub(super) enum Command {
    Search(u64, String),
    Opened(PathBuf),
    /// Live profile change: rebuild roots/exclusions and rescan at once.
    Configure(FolderSettings),
}

/// The launcher profile's document-index folders. Kept comparable so the
/// window only messages the worker when a setting actually changed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct FolderSettings {
    extra_folders: Vec<String>,
    excluded_folders: Vec<String>,
}

impl FolderSettings {
    pub(crate) fn from_config(config: &LauncherConfig) -> Self {
        Self {
            extra_folders: config.extra_folders.clone(),
            excluded_folders: config.excluded_folders.clone(),
        }
    }

    fn roots(&self, paths: &crate::paths::RuntimePaths) -> (Vec<PathBuf>, Option<PathBuf>) {
        let (mut locations, priority) = roots(paths);
        let mut seen: HashSet<String> = locations
            .iter()
            .map(|path| normalize_folder(&path.to_string_lossy()))
            .collect();
        for folder in &self.extra_folders {
            let path = PathBuf::from(folder);
            let key = normalize_folder(folder);
            if path.is_dir() && seen.insert(key) {
                locations.push(path);
            }
        }
        (locations, priority)
    }

    fn policy(&self, paths: &crate::paths::RuntimePaths) -> Policy {
        let mut excluded = paths.policy_excluded_roots();
        excluded.extend(
            self.excluded_folders
                .iter()
                .map(|folder| normalize_folder(folder)),
        );
        Policy::from_excluded(excluded)
    }
}

/// Normalized comparison key for a configured folder: `\` separators, lower
/// case, no trailing slash (drive roots keep theirs).
fn normalize_folder(folder: &str) -> String {
    let mut key = folder.trim().replace('/', "\\").to_lowercase();
    while key.len() > 3 && key.ends_with('\\') {
        key.pop();
    }
    key
}

pub(super) struct Reply {
    pub generation: u64,
    /// The matching files: name and path.
    pub entries: Vec<(String, PathBuf)>,
}

#[derive(Default, Serialize, Deserialize)]
struct Usage {
    count: u32,
    last_opened: u64,
}

impl Usage {
    fn bonus(&self, now: u64) -> usize {
        let multiplier = match now.saturating_sub(self.last_opened) {
            0..=3_600 => 4,
            3_601..=86_400 => 2,
            86_401..=604_800 => 1,
            _ => 0,
        };
        (self.count.saturating_mul(multiplier).min(60)) as usize
    }
}

#[derive(Serialize, Deserialize)]
struct Cache<P = Vec<PathBuf>, H = HashMap<PathBuf, Usage>> {
    version: u32,
    paths: P,
    history: H,
    limited: bool,
}

struct Document {
    path: PathBuf,
    key: Rc<str>,
}

#[derive(Default)]
struct Index {
    documents: Vec<Document>,
    bytes: usize,
    limited: bool,
    history: HashMap<PathBuf, Usage>,
}

impl Index {
    fn insert_unique(&mut self, path: PathBuf, seen: &mut HashSet<Rc<str>>) -> bool {
        let key: Rc<str> = path
            .to_string_lossy()
            .replace('/', "\\")
            .to_lowercase()
            .into();
        if !seen.insert(key.clone()) {
            return true;
        }
        let bytes = key.len() * 2 + std::mem::size_of::<Document>() + 2 * size_of::<usize>();
        if self.documents.len() >= MAX_FILES || self.bytes + bytes > MAX_INDEX_BYTES {
            self.limited = true;
            return false;
        }
        self.bytes += bytes;
        self.documents.push(Document { path, key });
        true
    }

    fn search(&self, query: &str, now: u64) -> Vec<(String, PathBuf)> {
        let query = query.to_lowercase().replace('/', "\\");
        let tokens: Vec<_> = query.split_whitespace().collect();
        if tokens.is_empty() {
            return Vec::new();
        }
        let mut best = Vec::with_capacity(MAX_RESULTS + 1);
        for (index, document) in self.documents.iter().enumerate() {
            let score = document_score(&document.key, &tokens);
            let Some(score) = score else { continue };
            let bonus = self
                .history
                .get(&document.path)
                .map_or(0, |usage| usage.bonus(now));
            let candidate = (
                score.saturating_sub(bonus),
                std::cmp::Reverse(bonus),
                &document.key,
                index,
            );
            let position = best.partition_point(|previous| previous < &candidate);
            if position < MAX_RESULTS {
                best.insert(position, candidate);
                best.truncate(MAX_RESULTS);
            }
        }
        best.into_iter()
            .map(|(_, _, _, index)| {
                let document = &self.documents[index];
                let name = document.path.file_name().unwrap_or_default();
                (name.to_string_lossy().into_owned(), document.path.clone())
            })
            .collect()
    }

    fn opened(&mut self, path: PathBuf, now: u64) {
        if !self.history.contains_key(&path) && self.history.len() >= MAX_HISTORY {
            if let Some(oldest) = self
                .history
                .iter()
                .min_by_key(|(_, usage)| usage.last_opened)
                .map(|(path, _)| path.clone())
            {
                self.history.remove(&oldest);
            }
        }
        let usage = self.history.entry(path).or_default();
        usage.count = usage.count.saturating_add(1);
        usage.last_opened = now;
    }

    fn load(path: &Path, policy: &Policy) -> Self {
        let loaded = (|| {
            let file = fs::File::open(path).ok()?;
            if file.metadata().ok()?.len() > MAX_CACHE_BYTES {
                return None;
            }
            let reader = BufReader::new(file.take(MAX_CACHE_BYTES));
            let cache: Cache = serde_json::from_reader(reader).ok()?;
            (cache.version == 1).then_some(cache)
        })();
        let Some(cache) = loaded else {
            return Self::default();
        };
        let mut index = Self {
            limited: cache.limited,
            ..Self::default()
        };
        let mut seen = HashSet::new();
        for path in cache.paths.into_iter().take(MAX_FILES) {
            if !policy.allows(&path) || !supported(&path) {
                continue;
            }
            if !index.insert_unique(path, &mut seen) {
                break;
            }
        }
        for (path, usage) in cache.history.into_iter().take(MAX_HISTORY) {
            if policy.allows(&path) && supported(&path) {
                index.history.insert(path, usage);
            }
        }
        index
    }

    fn save(&self, path: &Path) -> std::io::Result<()> {
        let cache = Cache {
            version: 1,
            paths: self
                .documents
                .iter()
                .map(|doc| &doc.path)
                .collect::<Vec<_>>(),
            history: &self.history,
            limited: self.limited,
        };
        let bytes = serde_json::to_vec(&cache)?;
        if bytes.len() as u64 > MAX_CACHE_BYTES {
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
        let result = (|| {
            let mut file = fs::File::create(&temporary)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            let source: Vec<_> = temporary.as_os_str().encode_wide().chain(Some(0)).collect();
            let destination: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            unsafe {
                MoveFileExW(
                    PCWSTR(source.as_ptr()),
                    PCWSTR(destination.as_ptr()),
                    MOVEFILE_REPLACE_EXISTING,
                )
            }
            .map_err(std::io::Error::from)
        })();
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
        result
    }
}

struct Policy {
    excluded: Vec<String>,
}

impl Policy {
    /// Explicit policy from pre-resolved excluded roots.
    /// The caller supplies roots from [`crate::paths::RuntimePaths`]
    /// so env reads happen once at startup, not per scan.
    fn from_excluded(excluded: Vec<String>) -> Self {
        Self { excluded }
    }

    fn allows(&self, path: &Path) -> bool {
        if !path.is_absolute() {
            return false;
        }
        let key = path.to_string_lossy().replace('/', "\\").to_lowercase();
        if key.starts_with("\\\\")
            || self.excluded.iter().any(|root| {
                key == *root
                    || key.strip_prefix(root).is_some_and(|tail| {
                        // A drive root such as `d:\` keeps its separator.
                        tail.starts_with('\\') || root.ends_with('\\')
                    })
            })
        {
            return false;
        }
        !key.split('\\').enumerate().any(|(depth, name)| {
            name.starts_with('.')
                || name.starts_with('$')
                || matches!(
                    name,
                    "appdata"
                        | "node_modules"
                        | "target"
                        | "build"
                        | "dist"
                        | "vendor"
                        | "venv"
                        | "__pycache__"
                )
                || (depth == 1
                    && matches!(
                        name,
                        "windows"
                            | "windows.old"
                            | "program files"
                            | "program files (x86)"
                            | "programdata"
                            | "recovery"
                            | "system volume information"
                    ))
        })
    }
}

pub(super) fn supported(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "pdf"
                    | "doc"
                    | "docx"
                    | "rtf"
                    | "txt"
                    | "md"
                    | "markdown"
                    | "rst"
                    | "org"
                    | "odt"
                    | "ods"
                    | "odp"
                    | "xls"
                    | "xlsx"
                    | "csv"
                    | "ppt"
                    | "pptx"
                    | "epub"
                    | "tex"
            )
        })
}

pub(crate) fn available(path: &Path) -> bool {
    supported(path)
        && fs::symlink_metadata(path).is_ok_and(|metadata| {
            metadata.is_file() && metadata.file_attributes() & SKIP_ATTRIBUTES == 0
        })
}

struct Scanner {
    roots: VecDeque<PathBuf>,
    priority: Option<PathBuf>,
    skip_priority: bool,
    stack: Vec<ReadDir>,
    visited: usize,
    seen: HashSet<Rc<str>>,
    index: Index,
}

impl Scanner {
    fn new(roots: Vec<PathBuf>, priority: Option<PathBuf>) -> Self {
        Self {
            roots: roots.into(),
            priority,
            skip_priority: false,
            stack: Vec::new(),
            visited: 0,
            seen: HashSet::new(),
            index: Index::default(),
        }
    }

    fn step(&mut self, policy: &Policy) -> bool {
        let deadline = Instant::now() + Duration::from_millis(8);
        while Instant::now() < deadline {
            if self.stack.is_empty() {
                let Some(root) = self.roots.pop_front() else {
                    return true;
                };
                self.skip_priority = self
                    .priority
                    .as_ref()
                    .is_some_and(|priority| *priority != root);
                if policy.allows(&root) {
                    if let Ok(directory) = fs::read_dir(root) {
                        self.stack.push(directory);
                    }
                }
                continue;
            }
            let Some(entry) = self.stack.last_mut().unwrap().next() else {
                self.stack.pop();
                continue;
            };
            self.visited += 1;
            if self.visited >= MAX_VISITED {
                self.index.limited = true;
                return true;
            }
            let Ok(entry) = entry else { continue };
            let path = entry.path();
            if (self.skip_priority
                && self
                    .priority
                    .as_ref()
                    .is_some_and(|priority| path.starts_with(priority)))
                || !policy.allows(&path)
            {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.file_attributes() & SKIP_ATTRIBUTES != 0 {
                continue;
            }
            if metadata.is_dir() {
                if self.stack.len() >= 64 {
                    self.index.limited = true;
                    continue;
                }
                if let Ok(directory) = fs::read_dir(path) {
                    self.stack.push(directory);
                }
            } else if metadata.is_file()
                && supported(&path)
                && !self.index.insert_unique(path, &mut self.seen)
            {
                return true;
            }
        }
        false
    }
}

fn roots(paths: &crate::paths::RuntimePaths) -> (Vec<PathBuf>, Option<PathBuf>) {
    let home = paths.environment.userprofile.clone();
    let mut roots: Vec<_> = home.clone().into_iter().collect();
    let drives = unsafe { GetLogicalDrives() };
    for letter in b'A'..=b'Z' {
        if drives & (1 << (letter - b'A')) == 0 {
            continue;
        }
        let root = format!("{}:\\", letter as char);
        let wide: Vec<_> = root.encode_utf16().chain(Some(0)).collect();
        if unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) } == 3 {
            roots.push(PathBuf::from(root));
        }
    }
    (roots, home)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// The document index for the shell's launcher: one background worker that
/// sleeps until the first search. Replies carry each match's name and path.
pub(crate) struct FileSearch {
    sender: std::sync::mpsc::Sender<Command>,
    settings: FolderSettings,
}

impl FileSearch {
    pub(crate) fn spawn(
        settings: FolderSettings,
        publish: impl Fn(u64, Vec<(String, PathBuf)>) + Send + 'static,
    ) -> Self {
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker = settings.clone();
        let _ = std::thread::Builder::new()
            .name("termielle-files".into())
            .spawn(move || {
                run(receiver, worker, |reply| {
                    publish(reply.generation, reply.entries);
                });
            });
        Self { sender, settings }
    }

    pub(crate) fn search(&self, generation: u64, query: &str) {
        let _ = self
            .sender
            .send(Command::Search(generation, query.to_owned()));
    }

    /// Opened files rank higher in later searches.
    pub(crate) fn opened(&self, path: PathBuf) {
        let _ = self.sender.send(Command::Opened(path));
    }

    pub(crate) fn configure(&mut self, settings: &FolderSettings) {
        if *settings != self.settings {
            self.settings = settings.clone();
            let _ = self.sender.send(Command::Configure(settings.clone()));
        }
    }
}

pub(super) fn run(receiver: Receiver<Command>, settings: FolderSettings, publish: impl Fn(Reply)) {
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) };
    let paths = crate::paths::RuntimePaths::current();
    let cache_path = paths.launcher_cache_path();
    let locations = settings.roots(&paths);
    run_with(
        receiver,
        publish,
        locations,
        cache_path,
        &paths,
        settings,
        FolderSettings::roots,
        UNLOAD_AFTER,
    );
}

#[allow(clippy::too_many_arguments)] // `run` passes the real values, the test its own.
fn run_with(
    receiver: Receiver<Command>,
    publish: impl Fn(Reply),
    mut locations: (Vec<PathBuf>, Option<PathBuf>),
    cache_path: Option<PathBuf>,
    paths: &crate::paths::RuntimePaths,
    mut settings: FolderSettings,
    resolve_roots: impl Fn(
        &FolderSettings,
        &crate::paths::RuntimePaths,
    ) -> (Vec<PathBuf>, Option<PathBuf>),
    unload_after: Duration,
) {
    let mut policy = settings.policy(paths);
    let mut index = Index::default();
    let mut scanner: Option<Scanner> = None;
    let mut loaded = false;
    // What is in the cache file is what is in memory.
    let mut saved = false;
    let mut last_scan: Option<Instant> = None;
    let mut last_publish = Instant::now();
    let mut request = (0, String::new());
    loop {
        let command = if scanner.is_some() {
            receiver.recv_timeout(Duration::from_millis(8))
        } else if loaded && saved {
            match receiver.recv_timeout(unload_after) {
                Err(RecvTimeoutError::Timeout) => {
                    index = Index::default();
                    loaded = false;
                    continue;
                }
                command => command,
            }
        } else {
            receiver.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };
        let mut changed = false;
        let mut opened = false;
        // Before the commands run, so an opened file joins the saved history.
        if !loaded && command.is_ok() {
            if let Some(path) = &cache_path {
                index = Index::load(path, &policy);
            }
            loaded = true;
            if index.documents.is_empty() {
                last_scan = None;
            }
        }
        match command {
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
            Ok(first) => {
                for command in std::iter::once(first).chain(receiver.try_iter().take(63)) {
                    match command {
                        Command::Search(generation, query) => {
                            request = (generation, query);
                            changed = true;
                        }
                        Command::Opened(path) => {
                            index.opened(path, now());
                            opened = true;
                        }
                        Command::Configure(next) => {
                            if next != settings {
                                settings = next;
                                policy = settings.policy(paths);
                                locations = resolve_roots(&settings, paths);
                                // The old on-disk and in-memory indexes were
                                // built for different folders: drop paths and
                                // rescan now, while keeping allowed usage history.
                                let mut history = std::mem::take(&mut index.history);
                                history.retain(|path, _| policy.allows(path) && supported(path));
                                index = Index {
                                    history,
                                    ..Index::default()
                                };
                                scanner =
                                    Some(Scanner::new(locations.0.clone(), locations.1.clone()));
                                changed = true;
                            }
                        }
                    }
                }
            }
        }
        let stale = last_scan.is_none_or(|at| at.elapsed() >= RESCAN_AFTER);
        if changed && scanner.is_none() && stale {
            scanner = Some(Scanner::new(locations.0.clone(), locations.1.clone()));
        }
        if scanner.as_mut().is_some_and(|scan| scan.step(&policy)) {
            let mut completed = scanner.take().unwrap().index;
            completed.history = std::mem::take(&mut index.history);
            index = completed;
            last_scan = Some(Instant::now());
            saved = cache_path
                .as_ref()
                .is_some_and(|path| index.save(path).is_ok());
            changed = true;
        } else if opened && scanner.is_none() {
            saved = cache_path
                .as_ref()
                .is_some_and(|path| index.save(path).is_ok());
        }
        if changed || (scanner.is_some() && last_publish.elapsed() >= Duration::from_millis(500)) {
            let source = if index.documents.is_empty() {
                scanner.as_ref().map_or(&index, |scan| &scan.index)
            } else {
                &index
            };
            publish(Reply {
                generation: request.0,
                entries: source.search(&request.1, now()),
            });
            last_publish = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    #[test]
    fn an_unloaded_index_still_finds_files_and_keeps_history() {
        // The index skips AppData and `target`, so not the temp folder.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("files-test-{}", std::process::id()));
        let docs = dir.join("docs");
        fs::create_dir_all(&docs).unwrap();
        fs::write(docs.join("unloadtest.txt"), "x").unwrap();
        let cache = dir.join("cache.json");
        let (sender, receiver) = channel();
        let (replies, results) = channel();
        let (roots, cache_file) = (vec![docs.clone()], cache.clone());
        let worker = std::thread::spawn(move || {
            run_with(
                receiver,
                move |reply| {
                    let _ = replies.send((reply.generation, reply.entries.len()));
                },
                (roots.clone(), None),
                Some(cache_file),
                &crate::paths::RuntimePaths::current(),
                FolderSettings {
                    extra_folders: Vec::new(),
                    excluded_folders: Vec::new(),
                },
                move |_, _| (roots.clone(), None),
                Duration::from_millis(20),
            );
        });
        let found = |generation| {
            while let Ok(reply) = results.recv_timeout(Duration::from_secs(10)) {
                if reply == (generation, 1) {
                    return true;
                }
            }
            false
        };
        sender
            .send(Command::Search(1, "unloadtest".into()))
            .unwrap();
        let first = found(1);
        std::thread::sleep(Duration::from_millis(200));
        sender
            .send(Command::Opened(docs.join("unloadtest.txt")))
            .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        sender
            .send(Command::Search(2, "unloadtest".into()))
            .unwrap();
        let after_unload = found(2);
        drop(sender);
        worker.join().unwrap();
        let saved: Cache = serde_json::from_slice(&fs::read(&cache).unwrap()).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert!(first && after_unload);
        assert_eq!((saved.paths.len(), saved.history.len()), (1, 1));
    }
}
