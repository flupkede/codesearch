//! `codesearch hooks opencode install` — installs the OpenCode plugin
//! (`integrations/opencode/codesearch.ts`) into the directory OpenCode
//! auto-loads plugins from.
//!
//! The plugin is embedded at compile time (single source of truth remains
//! `integrations/opencode/codesearch.ts`) so the shipped binary is
//! self-contained — same contract as the claude installer. Unlike the claude
//! installer nothing is merged: the plugin is one file, a rerun overwrites it.
//!
//! `<plugins_dir>` is `~/.config/opencode/plugins` (user scope) or
//! `./.opencode/plugins` (`--project`).
//!
//! A user-scope install also writes the plugin's settings file
//! (`~/.config/opencode/codesearch.json`) when it does not exist: without it
//! the plugin ran on built-in defaults, which used to be the advisory `nudge`
//! — an installed-but-unconfigured plugin never enforced. The template pins
//! the enforced mode explicitly; an existing file is never touched.
//! `--project` installs skip the write: the plugin only ever reads the
//! user-scope path.

use anyhow::{Context, Result};
use colored::Colorize;
use std::path::Path;

/// The embedded plugin source — the repo file itself, so embed and source
/// cannot drift.
static PLUGIN_TS: &str = include_str!("../../integrations/opencode/codesearch.ts");

const PLUGIN_NAME: &str = "codesearch.ts";

const SETTINGS_NAME: &str = "codesearch.json";

/// Settings template written on user-scope install when the file is missing.
/// JSONC — the plugin strips comments. `guards.mode` is pinned to the enforced
/// default so the file stays authoritative even if the plugin default moves.
const SETTINGS_JSONC: &str = r#"{
  // codesearch OpenCode plugin settings. The plugin reads this file every
  // session; delete it to fall back to the plugin's built-in defaults.
  // Full reference: README.md in the codesearch repo, integrations/opencode/.
  "guards": {
    // "off" | "nudge" | "prune" | "block" — prune hides grep/glob while the
    // serve hub is reachable and the repo is registered; everything fails
    // open when the hub is down.
    "mode": "prune"
  }
}
"#;

/// The directory the plugin resolves its settings from: `$XDG_CONFIG_HOME`
/// when set, else `$HOME/.config` — mirroring the plugin's `configDir()`.
fn plugin_config_dir() -> Result<std::path::PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Ok(std::path::PathBuf::from(xdg).join("opencode"));
    }
    Ok(dirs::home_dir()
        .context("could not determine home directory")?
        .join(".config")
        .join("opencode"))
}

/// Write the settings template when the file does not exist; `Ok(None)` when
/// it already does — an existing file is user state, never clobbered.
fn write_default_settings_if_missing(config_dir: &Path) -> Result<Option<std::path::PathBuf>> {
    std::fs::create_dir_all(config_dir)
        .with_context(|| format!("creating {}", config_dir.display()))?;
    let file = config_dir.join(SETTINGS_NAME);
    if file.exists() {
        return Ok(None);
    }
    std::fs::write(&file, SETTINGS_JSONC).with_context(|| format!("writing {}", file.display()))?;
    Ok(Some(file))
}

fn plugins_dir(project: bool) -> Result<std::path::PathBuf> {
    if project {
        Ok(std::env::current_dir()
            .context("could not determine current directory")?
            .join(".opencode")
            .join("plugins"))
    } else {
        Ok(dirs::home_dir()
            .context("could not determine home directory")?
            .join(".config")
            .join("opencode")
            .join("plugins"))
    }
}

/// Write the plugin into `plugins_dir` (created when missing); returns the
/// written file. Injected directory keeps the tests off the real home.
pub fn run_opencode_install_with(plugins_dir: &Path) -> Result<std::path::PathBuf> {
    std::fs::create_dir_all(plugins_dir)
        .with_context(|| format!("creating {}", plugins_dir.display()))?;
    let file = plugins_dir.join(PLUGIN_NAME);
    std::fs::write(&file, PLUGIN_TS).with_context(|| format!("writing {}", file.display()))?;
    Ok(file)
}

pub fn run_opencode_install(project: bool) -> Result<()> {
    let plugins = plugins_dir(project)?;
    let file = run_opencode_install_with(&plugins)?;
    eprintln!(
        "{}",
        format!("✓ OpenCode plugin installed: {}", file.display()).green()
    );
    if project {
        eprintln!("  project-scope install: the plugin reads settings from the user-scope codesearch.json");
    } else {
        match write_default_settings_if_missing(&plugin_config_dir()?)? {
            Some(path) => eprintln!(
                "{}",
                format!(
                    "✓ settings template written: {} (edit to taste; delete to fall back to plugin defaults)",
                    path.display()
                )
                .green()
            ),
            None => eprintln!("  settings file already exists — left untouched"),
        }
    }
    eprintln!("  Restart OpenCode (or start a new session) for the plugin to load.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_writes_the_plugin_and_a_rerun_is_byte_identical() {
        let dir = std::env::temp_dir().join(format!("cs-oc-install-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = run_opencode_install_with(&dir).expect("first install");
        assert!(file.ends_with(PLUGIN_NAME));
        let first = std::fs::read_to_string(&file).expect("read plugin");
        assert!(first.contains("export default"), "not the plugin source");
        run_opencode_install_with(&dir).expect("rerun");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), first);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn settings_template_written_when_missing_and_never_clobbered() {
        let dir = std::env::temp_dir().join(format!("cs-oc-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let written = write_default_settings_if_missing(&dir).expect("first write");
        let file = written.expect("a missing settings file is written");
        assert!(file.ends_with(SETTINGS_NAME));
        let content = std::fs::read_to_string(&file).expect("read template");
        assert!(
            content.contains("\"mode\": \"prune\""),
            "template pins the enforced default"
        );
        // An existing file — the user's edit — is never overwritten.
        std::fs::write(&file, "{\"guards\":{\"mode\":\"off\"}}").expect("simulate user edit");
        assert!(write_default_settings_if_missing(&dir)
            .expect("second write")
            .is_none());
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "{\"guards\":{\"mode\":\"off\"}}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
