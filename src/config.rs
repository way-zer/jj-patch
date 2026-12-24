use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use jj_lib::config::{ConfigResolutionContext, ConfigSource, StackedConfig};
use jj_lib::settings::UserSettings;

use crate::Result;

pub(crate) fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub(crate) fn platform_config_dir() -> Option<PathBuf> {
    if let Some(v) = env::var_os("XDG_CONFIG_HOME") {
        if !v.is_empty() {
            return Some(PathBuf::from(v));
        }
    }
    #[cfg(windows)]
    if let Some(v) = env::var_os("APPDATA") {
        if !v.is_empty() {
            return Some(PathBuf::from(v));
        }
    }
    home_dir().map(|h| h.join(".config"))
}

pub(crate) fn load_config_file(config: &mut StackedConfig, source: ConfigSource, path: &Path) -> Result<()> {
    if path.is_dir() {
        config
            .load_dir(source, path)
            .map_err(|e| format!("load config dir {}: {e}", path.display()))
    } else if path.is_file() {
        config
            .load_file(source, path)
            .map_err(|e| format!("load config {}: {e}", path.display()))
    } else {
        Ok(())
    }
}

pub(crate) fn load_secure_config(
    config: &mut StackedConfig,
    source: ConfigSource,
    id_file: &Path,
    root_subdir: &Path,
    file_name: &str,
    legacy_file: &Path,
) -> Result<()> {
    if let Ok(id) = fs::read_to_string(id_file) {
        let id = id.trim();
        if !id.is_empty()
            && id.len() <= 64
            && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            let path = root_subdir.join(id).join(file_name);
            if path.is_file() {
                return load_config_file(config, source, &path);
            }
        }
    }
    if legacy_file.is_file() {
        return load_config_file(config, source, legacy_file);
    }
    Ok(())
}

pub(crate) fn load_settings(root: &Path, repo_dir: &Path) -> Result<UserSettings> {
    let mut config = StackedConfig::with_defaults();
    let jj_config_env = env::var_os("JJ_CONFIG");
    let cfg_dir = platform_config_dir();
    let root_config_dir = cfg_dir
        .as_ref()
        .map(|d| d.join("jj"))
        .or_else(|| home_dir().map(|h| h.join(".config").join("jj")));

    if jj_config_env.is_none() {
        #[cfg(unix)]
        {
            load_config_file(&mut config, ConfigSource::System, Path::new("/etc/jj/config.toml"))?;
            load_config_file(&mut config, ConfigSource::System, Path::new("/etc/jj/conf.d"))?;
        }
    }

    if let Some(paths) = jj_config_env {
        for p in env::split_paths(&paths) {
            if p.as_os_str().is_empty() {
                continue;
            }
            if !p.exists() {
                return Err(format!("JJ_CONFIG path does not exist: {}", p.display()));
            }
            load_config_file(&mut config, ConfigSource::User, &p)?;
        }
    } else {
        if let Some(home) = home_dir() {
            let legacy = home.join(".jjconfig.toml");
            if legacy.is_file() {
                load_config_file(&mut config, ConfigSource::User, &legacy)?;
            }
        }
        if let Some(cfg) = &cfg_dir {
            load_config_file(&mut config, ConfigSource::User, &cfg.join("jj").join("config.toml"))?;
            load_config_file(&mut config, ConfigSource::User, &cfg.join("jj").join("conf.d"))?;
        }
    }

    if let Some(root_cfg) = &root_config_dir {
        load_secure_config(
            &mut config,
            ConfigSource::Repo,
            &repo_dir.join("config-id"),
            &root_cfg.join("repos"),
            "config.toml",
            &repo_dir.join("config.toml"),
        )?;
        load_secure_config(
            &mut config,
            ConfigSource::Workspace,
            &root.join(".jj").join("workspace-config-id"),
            &root_cfg.join("workspaces"),
            "config.toml",
            &root.join(".jj").join("workspace-config.toml"),
        )?;
    }

    let env_map: HashMap<String, String> = env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect();
    let commit_backend = fs::read_to_string(repo_dir.join("store").join("type"))
        .ok()
        .map(|s| s.trim().to_string());
    let home = home_dir();
    let context = ConfigResolutionContext {
        home_dir: home.as_deref(),
        repo_path: Some(repo_dir),
        workspace_path: Some(root),
        commit_backend_name: commit_backend.as_deref(),
        command: None,
        hostname: "",
        environment: &env_map,
    };
    let resolved = jj_lib::config::resolve(&config, &context)
        .map_err(|e| format!("resolve jj config: {e}"))?;
    UserSettings::from_config_and_home_dir(resolved, home)
        .map_err(|e| format!("load jj user settings: {e}"))
}

pub(crate) fn discover_workspace_root() -> Result<PathBuf> {
    let cwd = env::current_dir().map_err(|e| format!("determine current directory: {e}"))?;
    let mut dir = cwd.as_path();
    loop {
        if dir.join(".jj").exists() {
            return Ok(dir.to_path_buf());
        }
        match dir.parent() {
            Some(parent) => dir = parent,
            None => break,
        }
    }
    Err("not inside a jj repository".to_string())
}

// ---------------------------------------------------------------------------
// App: repository + working copy operations via jj-lib
// ---------------------------------------------------------------------------

