use anyhow::{Result, bail};
use dialoguer::{Confirm, Input, Select, theme::ColorfulTheme};
use serde::{Deserialize, Serialize};

use super::storage::{config_path, load_settings, save_settings};

const MAX_FILE_SIZE_MB: u64 = 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub quick_recovery_directory: String,
    pub deep_recovery_directory: String,
    pub max_file_size_mb: u64,
    pub recover_jpeg: bool,
    pub recover_png: bool,
    pub recover_pdf: bool,
    pub overwrite_protection: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            quick_recovery_directory: "recovered".to_string(),
            deep_recovery_directory: "deep-recovered".to_string(),
            max_file_size_mb: 64,
            recover_jpeg: true,
            recover_png: true,
            recover_pdf: true,
            overwrite_protection: true,
        }
    }
}

impl Settings {
    pub fn validate(&self) -> Result<()> {
        if self.quick_recovery_directory.trim().is_empty() {
            bail!("Quick Recovery output directory cannot be empty.");
        }

        if self.deep_recovery_directory.trim().is_empty() {
            bail!("Deep Recovery output directory cannot be empty.");
        }

        if !(1..=MAX_FILE_SIZE_MB).contains(&self.max_file_size_mb) {
            bail!("Maximum file size must be between 1 and {MAX_FILE_SIZE_MB} MB.");
        }

        if !self.recover_jpeg && !self.recover_png && !self.recover_pdf {
            bail!("At least one Deep Recovery file format must be enabled.");
        }

        if !self.overwrite_protection {
            bail!("Overwrite protection is mandatory and cannot be disabled.");
        }

        Ok(())
    }

    pub fn max_file_size_bytes(&self) -> Result<usize> {
        self.validate()?;

        let bytes = self
            .max_file_size_mb
            .checked_mul(1024 * 1024)
            .ok_or_else(|| anyhow::anyhow!("Maximum file size overflow"))?;

        usize::try_from(bytes)
            .map_err(|_| anyhow::anyhow!("Maximum file size is not supported on this platform"))
    }
}

fn show_settings(settings: &Settings) {
    println!("\n========== CURRENT SETTINGS ==========");
    println!(
        "Quick Recovery directory : {}",
        settings.quick_recovery_directory
    );
    println!(
        "Deep Recovery directory  : {}",
        settings.deep_recovery_directory
    );
    println!(
        "Maximum file size         : {} MB",
        settings.max_file_size_mb
    );
    println!(
        "JPEG                      : {}",
        enabled(settings.recover_jpeg)
    );
    println!(
        "PNG                       : {}",
        enabled(settings.recover_png)
    );
    println!(
        "PDF                       : {}",
        enabled(settings.recover_pdf)
    );
    println!("Overwrite protection      : ALWAYS ENABLED");
    println!("Config file               : {}", config_path().display());
}

fn enabled(value: bool) -> &'static str {
    if value { "Enabled" } else { "Disabled" }
}

pub fn run() -> Result<()> {
    let theme = ColorfulTheme::default();
    let mut settings = load_settings()?;

    loop {
        show_settings(&settings);

        let options = [
            "Change Quick Recovery directory",
            "Change Deep Recovery directory",
            "Change maximum file size",
            "Toggle JPEG recovery",
            "Toggle PNG recovery",
            "Toggle PDF recovery",
            "Save settings",
            "Reset to defaults",
            "Back",
        ];

        let selection = Select::with_theme(&theme)
            .with_prompt("Settings")
            .items(options)
            .default(0)
            .interact()?;

        match selection {
            0 => {
                let value: String = Input::with_theme(&theme)
                    .with_prompt("Quick Recovery output directory")
                    .default(settings.quick_recovery_directory.clone())
                    .interact_text()?;

                if !value.trim().is_empty() {
                    settings.quick_recovery_directory = value.trim().to_string();
                } else {
                    println!("Directory cannot be empty.");
                }
            }
            1 => {
                let value: String = Input::with_theme(&theme)
                    .with_prompt("Deep Recovery output directory")
                    .default(settings.deep_recovery_directory.clone())
                    .interact_text()?;

                if !value.trim().is_empty() {
                    settings.deep_recovery_directory = value.trim().to_string();
                } else {
                    println!("Directory cannot be empty.");
                }
            }
            2 => {
                let value: u64 = Input::with_theme(&theme)
                    .with_prompt("Maximum file size in MB (1-1024)")
                    .default(settings.max_file_size_mb)
                    .validate_with(|value: &u64| {
                        if (1..=MAX_FILE_SIZE_MB).contains(value) {
                            Ok(())
                        } else {
                            Err("Enter a value between 1 and 1024.")
                        }
                    })
                    .interact_text()?;

                settings.max_file_size_mb = value;
            }
            3 => {
                settings.recover_jpeg = Confirm::with_theme(&theme)
                    .with_prompt("Enable JPEG recovery?")
                    .default(settings.recover_jpeg)
                    .interact()?;
            }
            4 => {
                settings.recover_png = Confirm::with_theme(&theme)
                    .with_prompt("Enable PNG recovery?")
                    .default(settings.recover_png)
                    .interact()?;
            }
            5 => {
                settings.recover_pdf = Confirm::with_theme(&theme)
                    .with_prompt("Enable PDF recovery?")
                    .default(settings.recover_pdf)
                    .interact()?;
            }
            6 => match save_settings(&settings) {
                Ok(()) => println!("\nSettings saved successfully."),
                Err(error) => eprintln!("\nFailed to save settings: {error:#}"),
            },
            7 => {
                if Confirm::with_theme(&theme)
                    .with_prompt("Reset all settings to defaults and save?")
                    .default(false)
                    .interact()?
                {
                    settings = Settings::default();
                    save_settings(&settings)?;
                    println!("\nSettings reset successfully.");
                }
            }
            _ => break,
        }
    }

    Ok(())
}
