use super::*;
use crate::settings::SETTINGS_FILE;
use std::ffi::OsString;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub runtime_dir: PathBuf,
}

/// Environment access used by [`Paths::from_env`]. The decision functions below
/// take this trait rather than reading `std::env` directly so the Windows and
/// Unix rules can be exercised on every host.
trait EnvVars {
    fn var_os(&self, key: &str) -> Option<OsString>;
}

struct ProcessEnv;

impl EnvVars for ProcessEnv {
    fn var_os(&self, key: &str) -> Option<OsString> {
        std::env::var_os(key)
    }
}

impl Paths {
    pub fn from_env() -> Result<Self, ConfigError> {
        let env = ProcessEnv;
        let config_base = config_base(&env)?;
        let runtime_base = runtime_base(&env)?;
        Ok(Self::from_dirs(
            config_base.join("limina"),
            runtime_base.join("limina"),
        ))
    }

    pub fn from_dirs(config_dir: impl Into<PathBuf>, runtime_dir: impl Into<PathBuf>) -> Self {
        Self {
            config_dir: config_dir.into(),
            runtime_dir: runtime_dir.into(),
        }
    }

    pub fn identity_path(&self) -> PathBuf {
        self.config_dir.join(IDENTITY_FILE)
    }

    pub fn peers_path(&self) -> PathBuf {
        self.config_dir.join(PEERS_FILE)
    }

    pub fn permit_path(&self) -> PathBuf {
        self.runtime_dir.join(ENABLED_FILE)
    }

    pub fn networks_path(&self) -> PathBuf {
        self.config_dir.join(NETWORKS_FILE)
    }

    pub fn settings_path(&self) -> PathBuf {
        self.config_dir.join(SETTINGS_FILE)
    }

    pub fn alignment_path(&self) -> PathBuf {
        self.config_dir.join(crate::alignment::ALIGNMENT_FILE)
    }
}

/// Default configuration directory without requiring a runtime directory.
pub fn default_config_dir() -> Result<PathBuf, ConfigError> {
    let env = ProcessEnv;
    Ok(config_base(&env)?.join("limina"))
}

fn config_base(env: &impl EnvVars) -> Result<PathBuf, ConfigError> {
    #[cfg(unix)]
    {
        unix_config_base(env)
    }
    #[cfg(windows)]
    {
        windows_config_base(env)
    }
    #[cfg(not(any(unix, windows)))]
    {
        unix_config_base(env)
    }
}

fn runtime_base(env: &impl EnvVars) -> Result<PathBuf, ConfigError> {
    #[cfg(unix)]
    {
        unix_runtime_base(env)
    }
    #[cfg(windows)]
    {
        windows_runtime_base(env)
    }
    #[cfg(not(any(unix, windows)))]
    {
        unix_runtime_base(env)
    }
}

#[cfg(any(not(windows), test))]
fn unix_config_base(env: &impl EnvVars) -> Result<PathBuf, ConfigError> {
    env.var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            env.var_os("HOME")
                .map(|home| PathBuf::from(home).join(".config"))
        })
        .ok_or(ConfigError::MissingHome)
}

#[cfg(any(not(windows), test))]
fn unix_runtime_base(env: &impl EnvVars) -> Result<PathBuf, ConfigError> {
    env.var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .ok_or(ConfigError::MissingRuntime)
}

/// Windows configuration lives under `%APPDATA%`. `HOME` is deliberately not
/// consulted first: MSYS/Git Bash sets it to a POSIX-style value that would
/// split the identity from the native PowerShell/Explorer launch.
#[cfg(any(windows, test))]
fn windows_config_base(env: &impl EnvVars) -> Result<PathBuf, ConfigError> {
    if let Some(appdata) = env.var_os("APPDATA") {
        return Ok(PathBuf::from(appdata));
    }
    if let Some(profile) = env.var_os("USERPROFILE") {
        return Ok(PathBuf::from(profile).join("AppData").join("Roaming"));
    }
    if let Some(home) = env.var_os("HOME") {
        return Ok(PathBuf::from(home).join(".config"));
    }
    Err(ConfigError::MissingHome)
}

/// Windows runtime state stays local to the machine. `LOCALAPPDATA` is
/// preferred over `TEMP`/`TMP`, which may point at a roaming or redirected
/// directory, and `USERPROFILE` is the last-resort local path.
#[cfg(any(windows, test))]
fn windows_runtime_base(env: &impl EnvVars) -> Result<PathBuf, ConfigError> {
    if let Some(local) = env.var_os("LOCALAPPDATA") {
        return Ok(PathBuf::from(local).join("Temp"));
    }
    if let Some(temp) = env.var_os("TEMP") {
        return Ok(PathBuf::from(temp));
    }
    if let Some(temp) = env.var_os("TMP") {
        return Ok(PathBuf::from(temp));
    }
    if let Some(profile) = env.var_os("USERPROFILE") {
        return Ok(PathBuf::from(profile)
            .join("AppData")
            .join("Local")
            .join("Temp"));
    }
    Err(ConfigError::MissingRuntime)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[derive(Default)]
    struct TestEnv(HashMap<&'static str, OsString>);

    impl TestEnv {
        fn new(pairs: &[(&'static str, &str)]) -> Self {
            Self(
                pairs
                    .iter()
                    .map(|(key, value)| (*key, OsString::from(value)))
                    .collect(),
            )
        }
    }

    impl EnvVars for TestEnv {
        fn var_os(&self, key: &str) -> Option<OsString> {
            self.0.get(key).cloned()
        }
    }

    fn path(value: &str) -> PathBuf {
        PathBuf::from(value)
    }

    #[test]
    fn windows_config_prefers_appdata_over_home() {
        let env = TestEnv::new(&[
            ("APPDATA", "C:/Users/a/AppData/Roaming"),
            ("HOME", "/home/a"),
        ]);
        assert_eq!(
            windows_config_base(&env),
            Ok(path("C:/Users/a/AppData/Roaming"))
        );
    }

    #[test]
    fn windows_config_falls_back_to_userprofile() {
        let env = TestEnv::new(&[("USERPROFILE", "C:/Users/a")]);
        assert_eq!(
            windows_config_base(&env),
            Ok(path("C:/Users/a/AppData/Roaming"))
        );
    }

    #[test]
    fn windows_config_falls_back_to_home_and_never_requires_it() {
        assert_eq!(
            windows_config_base(&TestEnv::new(&[("HOME", "/home/a")])),
            Ok(path("/home/a/.config"))
        );
        assert_eq!(
            windows_config_base(&TestEnv::new(&[])),
            Err(ConfigError::MissingHome)
        );
    }

    #[test]
    fn windows_runtime_prefers_localappdata() {
        let env = TestEnv::new(&[
            ("LOCALAPPDATA", "C:/Users/a/AppData/Local"),
            ("TEMP", "C:/Temp"),
            ("HOME", "/home/a"),
        ]);
        assert_eq!(
            windows_runtime_base(&env),
            Ok(path("C:/Users/a/AppData/Local/Temp"))
        );
    }

    #[test]
    fn windows_runtime_falls_back_to_temp_then_userprofile() {
        assert_eq!(
            windows_runtime_base(&TestEnv::new(&[("TEMP", "C:/Temp")])),
            Ok(path("C:/Temp"))
        );
        assert_eq!(
            windows_runtime_base(&TestEnv::new(&[("TMP", "C:/Tmp")])),
            Ok(path("C:/Tmp"))
        );
        assert_eq!(
            windows_runtime_base(&TestEnv::new(&[("USERPROFILE", "C:/Users/a")])),
            Ok(path("C:/Users/a/AppData/Local/Temp"))
        );
        assert_eq!(
            windows_runtime_base(&TestEnv::new(&[])),
            Err(ConfigError::MissingRuntime)
        );
    }

    #[test]
    fn windows_paths_do_not_need_home() {
        let env = TestEnv::new(&[
            ("APPDATA", "C:/Users/a/AppData/Roaming"),
            ("TEMP", "C:/Temp"),
        ]);
        assert_eq!(
            windows_config_base(&env).map(|base| base.join("limina")),
            Ok(path("C:/Users/a/AppData/Roaming/limina"))
        );
        assert_eq!(
            windows_runtime_base(&env).map(|base| base.join("limina")),
            Ok(path("C:/Temp/limina"))
        );
    }

    #[test]
    fn unix_keeps_xdg_rules() {
        let env = TestEnv::new(&[
            ("XDG_CONFIG_HOME", "/cfg"),
            ("HOME", "/home/a"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
        ]);
        assert_eq!(unix_config_base(&env), Ok(path("/cfg")));
        assert_eq!(unix_runtime_base(&env), Ok(path("/run/user/1000")));
        assert_eq!(
            unix_config_base(&TestEnv::new(&[("HOME", "/home/a")])),
            Ok(path("/home/a/.config"))
        );
        assert_eq!(
            unix_runtime_base(&TestEnv::new(&[])),
            Err(ConfigError::MissingRuntime)
        );
    }
}
