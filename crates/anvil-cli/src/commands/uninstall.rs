use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anvil_agents::{remove_agent, Action, AgentContext, AgentId, AgentReport, RemoveOptions};
use anvil_core::paths::resolve_existing_install_dir;
use anvil_core::{InstallLayout, InstallState};
use anvil_env::{remove_user_env, unregister_uninstall_entry, EnvMode};
use anyhow::{bail, Result};
use serde_json::json;

use crate::cli::UninstallArgs;
use crate::commands::agents;
use crate::output::{confirm, Outcome};

pub fn run(args: &UninstallArgs) -> Result<Outcome> {
    let install_dir = resolve_existing_install_dir(args.dest.as_deref())?;
    let layout = InstallLayout::new(&install_dir);
    // Safety net: only ever delete directories that carry an anvil state file.
    let Some(state) = InstallState::load(&layout.state_file())? else {
        bail!(
            "no anvil installation found at {} (state.json missing); refusing to delete anything",
            install_dir.display()
        );
    };
    confirm(
        args.yes,
        args.json,
        &format!(
            "Remove anvil from {} (files anvil did not create are kept)?",
            install_dir.display()
        ),
    )?;

    let env_mode = EnvMode::from_process_env();
    let mut warnings = Vec::new();
    // Config backups must outlive the installation: they are the only copies of
    // the agent configs as they were before anvil edited them.
    let backups_dir = durable_backups_dir(&env_mode, &install_dir);
    let kept_backups = keep_install_backups(&layout, &backups_dir, &mut warnings);
    let agents = if args.keep_agents {
        None
    } else {
        remove_agents(&env_mode, &layout, &backups_dir, &mut warnings)
    };
    let agents_ok = agents.as_ref().is_none_or(|reports| reports.iter().all(|r| r.ok));

    let env_change = if args.keep_env {
        None
    } else {
        if let Err(e) = unregister_uninstall_entry(&env_mode, &layout) {
            warnings.push(format!("could not remove Programs and Features entry: {e}"));
        }
        Some(remove_user_env(&env_mode, &layout)?)
    };

    let removal = remove_install(&layout);
    if let Some(trash) = &removal.pending_delete {
        warnings.push(format!(
            "files still in use (a running `anvil mcp` server or language server?) were moved to {} and will be \
             deleted once those processes exit; close your AI agents if it stays",
            trash.display()
        ));
    }
    let removed = !install_dir.exists();
    let ok = removal.leftovers.is_empty() && agents_ok;
    let backups_present = backups_dir.is_dir();
    let doc = json!({
        "ok": ok,
        "command": "uninstall",
        "install_dir": install_dir,
        "removed": removed,
        "bundles": state.bundles.iter().map(|b| &b.id).collect::<Vec<_>>(),
        "env": env_change,
        "agents": agents.as_ref().map(|reports| json!({
            "ok": agents_ok,
            "agents": reports,
            "backups_dir": backups_present.then_some(&backups_dir),
        })),
        "backups_dir": backups_present.then_some(&backups_dir),
        "install_backups": kept_backups,
        "kept": removal.kept,
        "leftovers": removal.leftovers,
        "pending_delete": removal.pending_delete,
        "warnings": warnings,
    });

    let mut human = if removal.leftovers.is_empty() {
        format!("removed anvil from {}\n", install_dir.display())
    } else {
        format!(
            "partially removed {}; could not delete {} item(s) (in use?):\n",
            install_dir.display(),
            removal.leftovers.len()
        )
    };
    for l in &removal.leftovers {
        human.push_str(&format!("  {}\n", l.display()));
    }
    if !removal.kept.is_empty() {
        human.push_str(&format!(
            "kept {} item(s) that anvil did not create in {}: {}\n",
            removal.kept.len(),
            install_dir.display(),
            removal.kept.join(", ")
        ));
    }
    match &env_change {
        None => human.push_str("user environment left untouched (--keep-env)\n"),
        Some(c) if c.changed() => human.push_str("user PATH cleaned up\n"),
        Some(_) => {}
    }
    match &agents {
        None => human.push_str("AI agent configurations left untouched (--keep-agents)\n"),
        Some(reports) => {
            let changed: Vec<&AgentReport> = reports.iter().filter(|r| r.changed()).collect();
            for r in &changed {
                human.push_str(&agents::summarize(r));
                human.push('\n');
            }
            if !changed.is_empty() {
                human.push_str(&format!("anvil removed from {} AI agent(s)\n", changed.len()));
            }
            for r in reports.iter().filter(|r| !r.ok) {
                for e in &r.errors {
                    human.push_str(&format!("error: {}: {e}\n", r.id));
                }
            }
        }
    }
    if backups_present {
        human.push_str(&format!("agent config backups kept in {}\n", backups_dir.display()));
    }
    for w in &warnings {
        human.push_str(&format!("warning: {w}\n"));
    }
    Ok(Outcome {
        json: Some(doc),
        human,
        exit_code: if ok { 0 } else { 1 },
    })
}

/// `<parent of ANVIL_HOME>\anvil-backups\<timestamp>` (inside the sandbox in
/// sandbox mode): outside the directory that is about to be deleted, and not
/// under `%TEMP%`, which cleanup tools purge.
fn durable_backups_dir(mode: &EnvMode, install_dir: &Path) -> PathBuf {
    let base = match mode {
        EnvMode::Sandbox(root) => root.clone(),
        EnvMode::Real => install_dir
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(std::env::temp_dir),
    };
    base.join("anvil-backups").join(anvil_agents::fsutil::timestamp())
}

/// Move `ANVIL_HOME\backups` (taken by earlier `agents setup` runs) to
/// `<backups_dir>\install-backups`. Returns the new location.
fn keep_install_backups(layout: &InstallLayout, backups_dir: &Path, warnings: &mut Vec<String>) -> Option<PathBuf> {
    let src = layout.backups_dir();
    let empty = match fs::read_dir(&src) {
        Ok(mut entries) => entries.next().is_none(),
        Err(_) => true,
    };
    if empty {
        return None;
    }
    let dest = backups_dir.join("install-backups");
    let moved = fs::create_dir_all(backups_dir)
        .and_then(|()| fs::rename(&src, &dest))
        .or_else(|_| copy_dir(&src, &dest));
    match moved {
        Ok(()) => Some(dest),
        Err(e) => {
            warnings.push(format!(
                "could not keep the agent config backups in {} ({e}); they are deleted with the installation",
                src.display()
            ));
            None
        }
    }
}

fn copy_dir(src: &Path, dest: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dest)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let to = dest.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &to)?;
        } else {
            fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

/// Remove anvil's MCP entries and skills from every supported agent, but only
/// entries pointing at *this* installation. Backups go to `backups_dir`.
fn remove_agents(
    mode: &EnvMode,
    layout: &InstallLayout,
    backups_dir: &Path,
    warnings: &mut Vec<String>,
) -> Option<Vec<AgentReport>> {
    let mut ctx = match AgentContext::new(mode, layout.clone()) {
        Ok(ctx) => ctx,
        Err(e) => {
            warnings.push(format!("AI agent configurations not cleaned up: {e}"));
            return None;
        }
    };
    ctx.backups_dir = backups_dir.to_path_buf();
    let opts = RemoveOptions {
        only_this_install: true,
    };
    let reports: Vec<AgentReport> = AgentId::ALL
        .into_iter()
        .map(|id| remove_agent(&ctx, id, opts))
        .collect();
    for r in &reports {
        warnings.extend(r.errors.iter().map(|e| format!("{}: {e}", r.id)));
        for m in r.mcp.iter().filter(|m| m.action == Action::Kept) {
            if let Some(note) = &m.note {
                warnings.push(format!("{}: {note}; it was kept", r.id));
            }
        }
    }
    Some(reports)
}

#[derive(Debug, Default)]
struct Removal {
    /// Anvil files that could not be deleted.
    leftovers: Vec<PathBuf>,
    /// Entries of the install directory that anvil did not create (kept).
    kept: Vec<String>,
    /// Directory holding files that were in use; deleted after this process exits.
    pending_delete: Option<PathBuf>,
}

/// Delete anvil's own entries of the installation ([`InstallLayout::MANAGED_ENTRIES`]),
/// then the directory itself if nothing else is left in it.
///
/// Windows refuses to delete running executables (e.g. this very `anvil.exe`
/// when launched from `ANVIL_HOME\bin`) but allows renaming them, so stubborn
/// files are moved into a trash directory next to the installation, which a
/// detached helper deletes once they are free.
fn remove_install(layout: &InstallLayout) -> Removal {
    let root = layout.root();
    let mut trash = Trash::new(root);
    let mut removal = Removal::default();
    for entry in layout.managed_entries() {
        if fs::symlink_metadata(&entry).is_ok() {
            removal.leftovers.extend(remove_entry(&entry, &mut trash));
        }
    }
    removal.kept = layout.foreign_entries().unwrap_or_default();
    if removal.kept.is_empty() && removal.leftovers.is_empty() {
        for attempt in 0..3u64 {
            match fs::remove_dir(root) {
                Ok(()) => break,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(_) => std::thread::sleep(Duration::from_millis(100 * (attempt + 1))),
            }
        }
        if root.exists() {
            removal.leftovers.push(root.to_path_buf());
        }
    }
    removal.pending_delete = trash.finish();
    removal
}

/// Remove a file or directory tree. Returns paths that could not be deleted.
fn remove_entry(path: &Path, trash: &mut Trash) -> Vec<PathBuf> {
    let is_dir = fs::symlink_metadata(path).is_ok_and(|m| m.is_dir());
    let remove = || {
        if is_dir {
            fs::remove_dir_all(path)
        } else {
            fs::remove_file(path)
        }
    };
    for attempt in 0..3u64 {
        match remove() {
            Ok(()) => return Vec::new(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
            Err(_) => std::thread::sleep(Duration::from_millis(100 * (attempt + 1))),
        }
    }
    let files = if is_dir {
        remaining_files(path)
    } else {
        vec![path.to_path_buf()]
    };
    for file in files {
        if fs::remove_file(&file).is_err() {
            trash.take(&file);
        }
    }
    let _ = remove();
    if fs::symlink_metadata(path).is_err() {
        return Vec::new();
    }
    let left = if is_dir { remaining_files(path) } else { Vec::new() };
    if left.is_empty() {
        vec![path.to_path_buf()]
    } else {
        left
    }
}

/// Trash directory for files that are in use, created on first use next to the
/// installation (renames only work within a volume), falling back to `%TEMP%`.
struct Trash {
    root: PathBuf,
    dir: Option<PathBuf>,
    count: usize,
}

impl Trash {
    fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            dir: None,
            count: 0,
        }
    }

    fn dir(&mut self) -> PathBuf {
        if let Some(dir) = &self.dir {
            return dir.clone();
        }
        let name = format!(
            ".{}.anvil-trash-{}",
            self.root
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            std::process::id()
        );
        let dir = self
            .root
            .parent()
            .map(|p| p.join(&name))
            .filter(|t| fs::create_dir_all(t).is_ok())
            .unwrap_or_else(|| {
                let t = std::env::temp_dir().join(&name);
                let _ = fs::create_dir_all(&t);
                t
            });
        self.dir = Some(dir.clone());
        dir
    }

    fn take(&mut self, file: &Path) {
        let dest = self.dir().join(format!("{}.bin", self.count));
        self.count += 1;
        let _ = fs::rename(file, dest);
    }

    /// Delete the trash now if possible, otherwise schedule it. Returns it if it is still there.
    fn finish(self) -> Option<PathBuf> {
        let dir = self.dir?;
        if fs::remove_dir_all(&dir).is_ok() || !dir.exists() {
            return None;
        }
        schedule_delete_after_exit(&dir);
        Some(dir)
    }
}

/// Delete `dir` from a detached `cmd.exe` once its files are free: it retries
/// every ~5 s for ~2 minutes (running executables, such as this `anvil.exe` or
/// an agent's `anvil mcp` server, cannot be deleted while they run).
///
/// The path reaches `cmd` through an environment variable: `cmd` expands `%...%`
/// once, so a directory name containing `%VAR%` (or `!`, with delayed expansion
/// off) cannot turn into a different path to delete.
fn schedule_delete_after_exit(dir: &Path) {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DIR_VAR: &str = "ANVIL_TRASH_DIR";
    let system_cmd = std::env::var_os("SystemRoot")
        .map(|root| Path::new(&root).join("System32").join("cmd.exe"))
        .filter(|p| p.is_file());
    let cmd = system_cmd.unwrap_or_else(|| PathBuf::from("cmd.exe"));
    let script = format!(
        r#"/D /V:OFF /C "for /L %i in (1,1,24) do @if exist "%{DIR_VAR}%" (ping -n 6 127.0.0.1 >NUL & rmdir /S /Q "%{DIR_VAR}%" 2>NUL)""#
    );
    let _ = std::process::Command::new(cmd)
        .raw_arg(script)
        .env(DIR_VAR, dir)
        .current_dir(std::env::temp_dir())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW)
        .spawn();
}

fn remaining_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() => stack.push(path),
                _ => out.push(path),
            }
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_delete_removes_directory_after_exit() {
        let tmp = tempfile::tempdir().unwrap();
        // `%TEMP%` would expand to another directory if the path were pasted into the command line.
        let dir = tmp.path().join("trash with space & amp %TEMP% !x! (x86)");
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub").join("a.bin"), b"x").unwrap();
        let sibling = tmp.path().join("keep");
        fs::create_dir_all(&sibling).unwrap();
        schedule_delete_after_exit(&dir);
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while dir.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(200));
        }
        assert!(!dir.exists(), "{} still exists", dir.display());
        assert!(sibling.is_dir());
    }

    #[test]
    fn delayed_delete_retries_until_the_files_are_free() {
        use std::os::windows::fs::OpenOptionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("busy");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("in-use.bin");
        fs::write(&file, b"x").unwrap();
        // No delete sharing: the first rmdir attempt fails.
        let handle = fs::OpenOptions::new().read(true).share_mode(1).open(&file).unwrap();
        schedule_delete_after_exit(&dir);
        std::thread::sleep(Duration::from_secs(7));
        assert!(dir.exists(), "deleted while the file was open");
        drop(handle);
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while dir.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(200));
        }
        assert!(
            !dir.exists(),
            "{} was not deleted after the file was closed",
            dir.display()
        );
    }

    #[test]
    fn only_anvil_entries_are_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("anvil");
        let layout = InstallLayout::new(&root);
        fs::create_dir_all(layout.bin_dir()).unwrap();
        fs::write(layout.bin_dir().join("cargo.exe"), b"x").unwrap();
        fs::create_dir_all(layout.toolchain_dir("llvm")).unwrap();
        fs::write(layout.state_file(), b"{}").unwrap();
        fs::write(root.join("my-notes.txt"), b"mine").unwrap();
        let removal = remove_install(&layout);
        assert!(removal.leftovers.is_empty(), "{:?}", removal.leftovers);
        assert_eq!(removal.kept, ["my-notes.txt"]);
        assert!(!layout.bin_dir().exists() && !layout.toolchains_dir().exists() && !layout.state_file().exists());
        assert_eq!(fs::read(root.join("my-notes.txt")).unwrap(), b"mine");

        fs::remove_file(root.join("my-notes.txt")).unwrap();
        fs::write(layout.state_file(), b"{}").unwrap();
        let removal = remove_install(&layout);
        assert!(removal.leftovers.is_empty() && removal.kept.is_empty());
        assert!(!root.exists(), "an empty install dir is removed");
    }

    #[test]
    fn install_backups_are_moved_out() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = InstallLayout::new(tmp.path().join("anvil"));
        fs::create_dir_all(layout.backups_dir()).unwrap();
        fs::write(layout.backups_dir().join("cursor-mcp.json-1.bak"), b"{}").unwrap();
        let dest = tmp.path().join("anvil-backups").join("ts");
        let mut warnings = Vec::new();
        let moved = keep_install_backups(&layout, &dest, &mut warnings).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(fs::read(moved.join("cursor-mcp.json-1.bak")).unwrap(), b"{}");
        assert!(!layout.backups_dir().exists());
        assert_eq!(
            keep_install_backups(&layout, &dest, &mut warnings),
            None,
            "nothing left to move"
        );
    }
}
