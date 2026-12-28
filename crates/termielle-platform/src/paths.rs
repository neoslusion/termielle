//! Every filesystem location the app touches, resolved once at startup.
//!
//! No helper here falls back to the current directory: without a data
//! directory, callers get `None`.

use std::path::PathBuf;

/// One snapshot of every OS-provided location input.
///
/// Read once at startup; never consulted again deep inside helpers.
#[derive(Clone, Debug, Default)]
pub struct Environment {
    pub userprofile: Option<PathBuf>,
    pub localappdata: Option<PathBuf>,
    pub home: Option<PathBuf>,
    pub system_root: Option<PathBuf>,
    pub program_files: Option<PathBuf>,
    pub program_files_x86: Option<PathBuf>,
    pub program_data: Option<PathBuf>,
    pub appdata: Option<PathBuf>,
}

impl Environment {
    pub fn from_env() -> Self {
        Self {
            userprofile: std::env::var_os("USERPROFILE").map(PathBuf::from),
            localappdata: std::env::var_os("LOCALAPPDATA").map(PathBuf::from),
            home: std::env::var_os("HOME").map(PathBuf::from),
            system_root: std::env::var_os("SystemRoot").map(PathBuf::from),
            program_files: std::env::var_os("ProgramFiles").map(PathBuf::from),
            program_files_x86: std::env::var_os("ProgramFiles(x86)").map(PathBuf::from),
            program_data: std::env::var_os("ProgramData").map(PathBuf::from),
            appdata: std::env::var_os("APPDATA").map(PathBuf::from),
        }
    }
}

/// Every user-facing path, resolved up front.
///
/// `data_dir` is `None` only when no `USERPROFILE`
/// and no `HOME/.termielle` candidate exists — diagnostics then run
/// without persistence instead of writing to the process CWD.
#[derive(Clone, Debug)]
pub struct RuntimePaths {
    pub environment: Environment,
    /// User data directory, `~/.termielle` (the same
    /// dot-directory convention as `~/.claude`). Installed binaries stay under
    /// `%LOCALAPPDATA%\Termielle\bin`.
    pub data_dir: Option<PathBuf>,
    /// Legacy `%LOCALAPPDATA%\Termielle` (pre-0.2 migration source).
    pub legacy_data_dir: Option<PathBuf>,
}

impl RuntimePaths {
    pub fn from_environment(environment: Environment) -> Self {
        let data_dir = environment
            .userprofile
            .as_ref()
            .map(|home| home.join(".termielle"))
            .or_else(|| {
                environment
                    .home
                    .as_ref()
                    .map(|home| home.join(".termielle"))
            });
        let legacy_data_dir = environment
            .localappdata
            .as_ref()
            .map(|local| local.join("Termielle"));
        Self {
            environment,
            data_dir,
            legacy_data_dir,
        }
    }

    /// The paths of this process, from the OS environment.
    pub fn current() -> Self {
        Self::from_environment(Environment::from_env())
    }

    pub fn config_path(&self) -> Option<PathBuf> {
        self.data_dir.as_ref().map(|dir| dir.join("config.json"))
    }

    pub fn log_path(&self) -> Option<PathBuf> {
        self.data_dir.as_ref().map(|dir| dir.join("termielle.log"))
    }

    /// Where the character's animations are looked for: the user's own copies,
    /// then those installed beside the program.
    pub fn asset_roots(&self) -> Vec<PathBuf> {
        let installed = std::env::current_exe()
            .ok()
            .and_then(|exe| Some(exe.parent()?.join("assets")));
        self.data_dir
            .iter()
            .map(|dir| dir.join("assets"))
            .chain(installed)
            .collect()
    }

    pub fn power_directory(&self) -> Option<PathBuf> {
        self.data_dir.clone()
    }

    pub fn launcher_cache_path(&self) -> Option<PathBuf> {
        self.data_dir
            .as_ref()
            .map(|dir| dir.join("launcher-files.json"))
    }

    /// Excluded system roots for the document indexer.
    pub fn policy_excluded_roots(&self) -> Vec<String> {
        [
            self.environment.system_root.clone(),
            self.environment.program_files.clone(),
            self.environment.program_files_x86.clone(),
            self.environment.program_data.clone(),
            self.environment.localappdata.clone(),
            self.environment.appdata.clone(),
        ]
        .into_iter()
        .flatten()
        .map(|path| {
            path.to_string_lossy()
                .replace('/', "\\")
                .trim_end_matches('\\')
                .to_lowercase()
        })
        .collect()
    }
}
