//! `cc_build` for projects with a Makefile (`mingw32-make`).

use std::path::Path;
use std::process::Command;

use anvil_core::InstallLayout;
use anvil_env::dispatch::ToolEnv;

use crate::diag::{absolutize_diagnostics, parse_clang_diagnostics};

use super::artifacts::{built_executables, crt_mix_warnings, standalone_warning};
use super::cc_build::CcBuildRequest;
use super::link::{attach_link_notes, retry_or_diagnose_output_lock};
use super::report::{finish_report, RunParts, ToolchainRunReport};
use super::{apply_extra_env, full_command, path_fallback_warning, resolve_tool, CallContext, ToolchainSource};

pub(super) fn has_makefile(workspace: &Path) -> bool {
    ["GNUmakefile", "makefile", "Makefile"]
        .iter()
        .any(|name| workspace.join(name).is_file())
}

pub(super) fn run_make_build(
    layout: &InstallLayout,
    req: &CcBuildRequest,
    ctx: &CallContext,
) -> Result<ToolchainRunReport, String> {
    let make = resolve_tool(layout, "mingw32-make")
        .or_else(|| resolve_tool(layout, "make"))
        .ok_or_else(|| "required tool `mingw32-make` not found in Anvil installation or PATH".to_string())?;
    let mut warnings: Vec<String> = path_fallback_warning(layout, "mingw32-make", &make)
        .into_iter()
        .collect();
    if !req.sanitizers.is_empty() {
        warnings.push(
            "`sanitizers` is not auto-injected for Makefile builds; pass sanitizer flags via `extra_args` (e.g. CFLAGS=...)"
                .into(),
        );
    }
    if req.static_link.is_some() {
        warnings
            .push("`static_link` is not auto-injected for Makefile builds; pass linker flags via `extra_args`".into());
    }
    let mut args = Vec::new();
    if let Some(target) = &req.target {
        if !target.trim().is_empty() {
            args.push(target.clone());
        }
    }
    args.extend(req.extra_args.iter().cloned());

    let env = ToolEnv::for_layout(layout);
    let make_cmd = || {
        let mut cmd = Command::new(&make.path);
        cmd.args(&args).current_dir(&req.workspace);
        if make.source == ToolchainSource::Anvil {
            env.apply(&mut cmd);
        }
        apply_extra_env(&mut cmd, &req.env);
        cmd
    };
    let mut out = ctx
        .run(&mut make_cmd(), req.timeout, "mingw32-make", None)
        .map_err(|e| format!("failed to run mingw32-make: {e}"))?;
    let lock_notes = if !out.success() {
        retry_or_diagnose_output_lock(
            &mut out,
            &[&req.workspace],
            None,
            &req.workspace,
            &mut warnings,
            ctx,
            || {
                ctx.run(&mut make_cmd(), req.timeout, "mingw32-make (retry)", None)
                    .map_err(|e| format!("failed to run mingw32-make: {e}"))
            },
        )?
    } else {
        Vec::new()
    };

    let combined = format!("{}\n{}", out.stdout, out.stderr);
    let mut diagnostics = parse_clang_diagnostics(&combined);
    absolutize_diagnostics(&mut diagnostics, &[&req.workspace]);
    let built_exes = if out.success() {
        let exes = built_executables(&req.workspace);
        warnings.extend(standalone_warning(layout, &exes));
        warnings.extend(crt_mix_warnings(&exes));
        exes
    } else {
        attach_link_notes(
            layout,
            &mut diagnostics,
            &mut warnings,
            &lock_notes,
            &req.extra_args,
            &combined,
            &[&req.workspace],
        );
        Vec::new()
    };
    let mut parts =
        RunParts::new("mingw32-make", "mingw32-make", make.source, &req.workspace).captured(&out, req.timeout);
    parts.warnings = warnings;
    parts.command = full_command(&make.path, &args);
    parts.diagnostics = diagnostics;
    parts.set_executables(built_exes);
    Ok(finish_report(ctx, parts))
}
