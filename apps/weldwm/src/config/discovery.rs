//! Distribution config discovery. Explicit choices never fall through on load errors.

use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};

pub(crate) fn discover(explicit: Option<&Path>) -> Result<PathBuf> {
    discover_with(explicit, &env::current_dir()?, |key| env::var_os(key))
}

fn discover_with(
    explicit: Option<&Path>,
    working_directory: &Path,
    variable: impl Fn(&str) -> Option<OsString>,
) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path.to_owned());
    }
    let nonempty = |key: &str| variable(key).filter(|value| !value.is_empty());
    if let Some(path) = nonempty("WELD_CONFIG") {
        return Ok(path.into());
    }
    let user_directory = nonempty("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            nonempty("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|home| home.join(".config"))
        });
    let system_directories = nonempty("XDG_CONFIG_DIRS")
        .map(|value| env::split_paths(&value).collect::<Vec<_>>())
        .unwrap_or_else(|| vec![PathBuf::from("/etc/xdg")]);
    let candidates = user_directory
        .into_iter()
        .chain(
            system_directories
                .into_iter()
                .filter(|path| path.is_absolute()),
        )
        .map(|directory| directory.join("weld/config"))
        .chain(std::iter::once(
            working_directory.join("examples/master.sway.config"),
        ))
        .collect::<Vec<_>>();
    for candidate in &candidates {
        if candidate
            .try_exists()
            .with_context(|| format!("checking {}", candidate.display()))?
        {
            return Ok(candidate.clone());
        }
    }
    bail!(
        "no Weld configuration found; use --config PATH or WELD_CONFIG (searched: {})",
        candidates
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    )
}
