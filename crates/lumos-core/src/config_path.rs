//! Portable configuration path resolution.
//!
//! Precedence: `LUMOS_CONFIG_PATH` environment override (a file path, or a
//! directory meaning `lumos.toml` inside it) > `lumos.toml` present beside
//! the executable > the `%APPDATA%\Lumos\config.toml` fallback chain
//! (`%USERPROFILE%\AppData\Roaming\...`, then a cwd-relative
//! `lumos-config.toml`). Pure function of injected env/presence facts so
//! precedence is deterministically testable; the daemon gathers the real
//! facts (env vars, exe dir, filesystem presence) at its single call site.

use std::path::{Path, PathBuf};

/// Environment variable overriding the configuration file location.
pub const CONFIG_PATH_ENV_VAR: &str = "LUMOS_CONFIG_PATH";

/// File name used beside the executable and inside an env-var directory.
pub const PORTABLE_CONFIG_FILE_NAME: &str = "lumos.toml";

/// Injected environmental facts needed to resolve the configuration path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigPathFacts<'a> {
    /// `LUMOS_CONFIG_PATH` value; `None` or empty means unset.
    pub env_override: Option<&'a Path>,
    /// Whether `env_override` names an existing directory (probe pattern:
    /// `false` asks "treat the env value as a file path").
    pub env_override_is_dir: bool,
    /// Directory containing the running executable.
    pub exe_dir: Option<&'a Path>,
    /// Whether `lumos.toml` exists beside the executable.
    pub exe_local_present: bool,
    /// `%APPDATA%` value; `None` or empty means unset.
    pub appdata: Option<&'a Path>,
    /// `%USERPROFILE%` value; `None` or empty means unset.
    pub userprofile: Option<&'a Path>,
}

fn non_empty(path: Option<&Path>) -> Option<&Path> {
    path.filter(|p| !p.as_os_str().is_empty())
}

/// Resolves the configuration file path from injected facts.
///
/// Precedence: `LUMOS_CONFIG_PATH` (file, or `lumos.toml` inside a
/// directory) > `lumos.toml` beside the executable when present >
/// `%APPDATA%\Lumos\config.toml` >
/// `%USERPROFILE%\AppData\Roaming\Lumos\config.toml` >
/// cwd-relative `lumos-config.toml`. Empty env/profile values count as
/// unset, matching the historical AppData chain byte-for-byte when
/// neither the env override nor an exe-local file exists.
#[must_use]
pub fn resolve_config_path(facts: ConfigPathFacts) -> PathBuf {
    if let Some(env_override) = non_empty(facts.env_override) {
        return if facts.env_override_is_dir {
            env_override.join(PORTABLE_CONFIG_FILE_NAME)
        } else {
            env_override.to_path_buf()
        };
    }
    if facts.exe_local_present
        && let Some(exe_dir) = non_empty(facts.exe_dir)
    {
        return exe_dir.join(PORTABLE_CONFIG_FILE_NAME);
    }
    if let Some(appdata) = non_empty(facts.appdata) {
        return appdata.join("Lumos").join("config.toml");
    }
    if let Some(userprofile) = non_empty(facts.userprofile) {
        return userprofile
            .join("AppData")
            .join("Roaming")
            .join("Lumos")
            .join("config.toml");
    }
    PathBuf::from("lumos-config.toml")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> ConfigPathFacts<'static> {
        ConfigPathFacts {
            env_override: None,
            env_override_is_dir: false,
            exe_dir: None,
            exe_local_present: false,
            appdata: None,
            userprofile: None,
        }
    }

    #[test]
    fn env_file_path_wins_over_exe_local_and_appdata() {
        let mut facts = base();
        facts.env_override = Some(Path::new("env/named.toml"));
        facts.exe_dir = Some(Path::new("exe"));
        facts.exe_local_present = true;
        facts.appdata = Some(Path::new("appdata_root"));

        assert_eq!(
            resolve_config_path(facts),
            PathBuf::from("env/named.toml"),
            "LUMOS_CONFIG_PATH file form must win over exe-local and AppData"
        );
    }

    #[test]
    fn env_directory_path_resolves_to_lumos_toml_inside_it() {
        let mut facts = base();
        facts.env_override = Some(Path::new("env/portable_dir"));
        facts.env_override_is_dir = true;
        facts.exe_dir = Some(Path::new("exe"));
        facts.exe_local_present = true;
        facts.appdata = Some(Path::new("appdata_root"));

        assert_eq!(
            resolve_config_path(facts),
            PathBuf::from("env/portable_dir/lumos.toml"),
            "LUMOS_CONFIG_PATH directory form must mean lumos.toml inside it"
        );
    }

    #[test]
    fn empty_env_override_is_ignored() {
        let mut facts = base();
        facts.env_override = Some(Path::new(""));
        facts.env_override_is_dir = true;
        facts.exe_dir = Some(Path::new("exe"));
        facts.exe_local_present = true;

        assert_eq!(
            resolve_config_path(facts),
            PathBuf::from("exe/lumos.toml"),
            "an empty LUMOS_CONFIG_PATH must fall through to exe-local"
        );
    }

    #[test]
    fn exe_local_present_wins_over_appdata() {
        let mut facts = base();
        facts.exe_dir = Some(Path::new("exe"));
        facts.exe_local_present = true;
        facts.appdata = Some(Path::new("appdata_root"));

        assert_eq!(
            resolve_config_path(facts),
            PathBuf::from("exe/lumos.toml"),
            "lumos.toml beside the executable must win over the AppData chain"
        );
    }

    #[test]
    fn exe_local_absent_falls_back_to_appdata() {
        let mut facts = base();
        facts.exe_dir = Some(Path::new("exe"));
        facts.exe_local_present = false;
        facts.appdata = Some(Path::new("appdata_root"));

        assert_eq!(
            resolve_config_path(facts),
            PathBuf::from("appdata_root/Lumos/config.toml"),
            "without an exe-local lumos.toml the AppData path must be used"
        );
    }

    #[test]
    fn exe_local_present_without_exe_dir_falls_back() {
        let mut facts = base();
        facts.exe_local_present = true;
        facts.appdata = Some(Path::new("appdata_root"));

        assert_eq!(
            resolve_config_path(facts),
            PathBuf::from("appdata_root/Lumos/config.toml"),
            "exe-local presence cannot apply when the exe directory is unknown"
        );
    }

    #[test]
    fn untouched_default_uses_appdata_chain() {
        let mut facts = base();
        facts.appdata = Some(Path::new("appdata_root"));
        facts.userprofile = Some(Path::new("profile_root"));

        assert_eq!(
            resolve_config_path(facts),
            PathBuf::from("appdata_root/Lumos/config.toml"),
            "with nothing set the historical %APPDATA% path must be unchanged"
        );
    }

    #[test]
    fn empty_appdata_falls_back_to_userprofile_chain() {
        let mut facts = base();
        facts.appdata = Some(Path::new(""));
        facts.userprofile = Some(Path::new("profile_root"));

        assert_eq!(
            resolve_config_path(facts),
            PathBuf::from("profile_root/AppData/Roaming/Lumos/config.toml"),
            "an empty %APPDATA% must fall through to the user-profile chain"
        );
    }

    #[test]
    fn no_facts_at_all_uses_cwd_fallback_name() {
        assert_eq!(
            resolve_config_path(base()),
            PathBuf::from("lumos-config.toml"),
            "with no env vars at all the cwd-relative fallback must be unchanged"
        );
    }
}
