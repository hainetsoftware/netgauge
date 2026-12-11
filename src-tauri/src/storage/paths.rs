use std::path::PathBuf;

use directories::ProjectDirs;

#[derive(Debug, Clone)]
pub struct AppPaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub db_path: PathBuf,
}

impl AppPaths {
    pub fn resolve() -> Result<Self, String> {
        #[cfg(target_os = "windows")]
        {
            if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
                let base = PathBuf::from(local_app_data).join("NetGauge");
                return Ok(Self {
                    config_dir: base.join("config"),
                    data_dir: base.join("data"),
                    cache_dir: base.join("cache"),
                    db_path: base.join("data").join("netgauge.sqlite"),
                });
            }
        }

        if let Some(dirs) = ProjectDirs::from("io.github", "hainetsoftware", "NetGauge") {
            let config_dir = dirs.config_dir().to_path_buf();
            let data_dir = dirs.data_local_dir().to_path_buf();
            let cache_dir = dirs.cache_dir().to_path_buf();
            let db_path = data_dir.join("netgauge.sqlite");
            return Ok(Self {
                config_dir,
                data_dir,
                cache_dir,
                db_path,
            });
        }

        Err("unable to resolve platform application directories".to_string())
    }

    pub fn from_root(root: PathBuf) -> Self {
        Self {
            config_dir: root.join("config"),
            data_dir: root.join("data"),
            cache_dir: root.join("cache"),
            db_path: root.join("data").join("netgauge.sqlite"),
        }
    }
}

pub fn ensure_private_dir(path: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub fn default_legacy_speedgtk_paths() -> (Option<PathBuf>, Option<PathBuf>) {
    #[cfg(target_os = "linux")]
    {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let config_home = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".config")));
        let data_home = std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".local/share")));
        (
            config_home.map(|d| d.join("speedgtk").join("settings.json")),
            data_home.map(|d| d.join("speedgtk").join("history.json")),
        )
    }

    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let config_home = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".config")));
        let data_home = std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".local/share")));
        (
            config_home.map(|d| d.join("speedgtk").join("settings.json")),
            data_home.map(|d| d.join("speedgtk").join("history.json")),
        )
    }

    #[cfg(target_os = "windows")]
    {
        let config_home = std::env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let data_home = std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        (
            config_home.map(|d| d.join("speedgtk").join("settings.json")),
            data_home.map(|d| d.join("speedgtk").join("history.json")),
        )
    }
}
