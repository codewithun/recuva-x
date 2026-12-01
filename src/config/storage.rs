use anyhow::{Context, Result, bail};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

use super::settings::Settings;

pub fn config_path() -> PathBuf {
    let base = if cfg!(target_os = "windows") {
        env::var_os("APPDATA")
            .map(PathBuf::from)
            .or_else(|| env::var_os("USERPROFILE").map(PathBuf::from))
    } else if let Some(xdg) = env::var_os("XDG_CONFIG_HOME") {
        Some(PathBuf::from(xdg))
    } else {
        env::var_os("HOME").map(|home| PathBuf::from(home).join(".config"))
    };

    base.unwrap_or_else(|| PathBuf::from("."))
        .join("recuva-x")
        .join("settings.json")
}

pub fn load_settings() -> Result<Settings> {
    let path = config_path();

    if !path.exists() {
        return Ok(Settings::default());
    }

    let contents = fs::read_to_string(&path)
        .with_context(|| format!("Failed to read settings file: {}", path.display()))?;

    let settings: Settings = serde_json::from_str(&contents).with_context(|| {
        format!(
            "Settings file is invalid JSON: {}. The original file was not modified.",
            path.display()
        )
    })?;

    settings
        .validate()
        .with_context(|| format!("Invalid settings in: {}", path.display()))?;

    Ok(settings)
}

pub fn save_settings(settings: &Settings) -> Result<()> {
    settings.validate()?;

    let path = config_path();
    let parent = path.parent().context("Invalid settings directory")?;

    fs::create_dir_all(parent)
        .with_context(|| format!("Failed to create config directory: {}", parent.display()))?;

    let contents = serde_json::to_vec_pretty(settings).context("Failed to serialize settings")?;

    let temporary_path = path.with_extension(format!("{}.tmp", std::process::id()));

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary_path)
        .with_context(|| {
            format!(
                "Cannot create temporary settings file: {}",
                temporary_path.display()
            )
        })?;

    let write_result = (|| -> Result<()> {
        file.write_all(&contents)
            .context("Failed to write temporary settings")?;

        file.sync_all()
            .context("Failed to sync temporary settings")?;

        Ok(())
    })();

    if let Err(error) = write_result {
        drop(file);
        let _ = fs::remove_file(&temporary_path);
        return Err(error);
    }

    drop(file);

    if let Err(error) = fs::rename(&temporary_path, &path) {
        let _ = fs::remove_file(&temporary_path);

        return Err(error)
            .with_context(|| format!("Failed to replace settings file: {}", path.display()));
    }

    Ok(())
}
