//! Adapter tests. Everything runs inside a `TempDir` through
//! `EnvMode::Sandbox`, so the real user configuration is never touched.

use std::fs;
use std::path::{Path, PathBuf};

use anvil_agents::skills::{is_managed, managed_names};
use anvil_agents::{
    detect_agent, embedded_skill, remove_agent, setup_agent, Action, AgentContext, AgentId, RemoveOptions, SetupOptions,
};
use anvil_core::{EnvMode, InstallLayout};
use serde_json::{json, Value};

struct Env {
    _tmp: tempfile::TempDir,
    ctx: AgentContext,
}

impl Env {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let layout = InstallLayout::new(tmp.path().join("anvil home"));
        let ctx = AgentContext::new(&EnvMode::Sandbox(tmp.path().join("sandbox")), layout).unwrap();
        assert!(ctx.sandbox);
        Self { _tmp: tmp, ctx }
    }

    fn home(&self) -> &Path {
        &self.ctx.paths.home
    }

    fn exe(&self) -> String {
        self.ctx.anvil_exe().unwrap().display().to_string()
    }

    fn install_dir(&self) -> String {
        self.ctx.install_dir().unwrap().display().to_string()
    }

    fn backups(&self) -> Vec<PathBuf> {
        match fs::read_dir(self.ctx.layout.backups_dir()) {
            Ok(entries) => {
                let mut v: Vec<_> = entries.map(|e| e.unwrap().path()).collect();
                v.sort();
                v
            }
            Err(_) => Vec::new(),
        }
    }
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

fn actions(report: &anvil_agents::AgentReport) -> Vec<Action> {
    report.mcp.iter().map(|m| m.action).collect()
}

const DEFAULT: SetupOptions = SetupOptions {
    force_all_targets: false,
    skip_skills: false,
    skip_mcp: false,
};

#[test]
fn kiro_cli_merge_backup_folder_skills_and_clean_removal() {
    let env = Env::new();
    let dir = env.home().join(".kiro");
    let config = dir.join("settings/mcp.json");
    write(
        &config,
        r#"{
  "mcpServers": { "fs": { "command": "fs-mcp", "args": ["--root", "/"] } },
  "powers": { "keep": true }
}"#,
    );
    let user_skill = dir.join("skills/my-notes/SKILL.md");
    write(&user_skill, "---\nname: my-notes\ndescription: x\n---\n");
    // A user-authored skill that happens to share a managed name: never overwritten.
    let clash = dir.join("skills/rust-systems/SKILL.md");
    write(&clash, "# My Rust rules\n");

    assert!(env.ctx.is_detected(AgentId::KiroCli));
    let report = setup_agent(&env.ctx, AgentId::KiroCli, DEFAULT);
    assert!(report.ok, "{:?}", report.errors);
    assert_eq!(actions(&report), vec![Action::Updated]);
    let backup = report.mcp[0].backup.clone().expect("backup taken");
    assert!(backup.starts_with(env.ctx.layout.backups_dir()));
    assert!(backup
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("kiro-cli-mcp.json-"));
    assert!(fs::read_to_string(&backup).unwrap().contains("fs-mcp"));

    let v = read_json(&config);
    assert_eq!(v["powers"], json!({"keep": true}));
    assert_eq!(v["mcpServers"]["fs"]["args"], json!(["--root", "/"]));
    assert_eq!(
        v["mcpServers"]["anvil"],
        json!({"command": env.exe(), "args": ["mcp"], "env": {"ANVIL_HOME": env.install_dir()}})
    );
    assert!(Path::new(&env.exe()).is_absolute());

    let skills = &report.skills[0];
    assert_eq!(skills.user_owned, vec!["rust-systems"]);
    assert_eq!(skills.written.len(), managed_names().len() - 1);
    let toolkit = fs::read_to_string(dir.join("skills/anvil-toolkit/SKILL.md")).unwrap();
    assert!(toolkit.starts_with("---\n"), "{toolkit}");
    assert_eq!(fs::read_to_string(&clash).unwrap(), "# My Rust rules\n");

    // Idempotent: nothing written, no new backup.
    let before = fs::read_to_string(&config).unwrap();
    let again = setup_agent(&env.ctx, AgentId::KiroCli, DEFAULT);
    assert_eq!(actions(&again), vec![Action::Unchanged]);
    assert!(!again.changed());
    assert_eq!(fs::read_to_string(&config).unwrap(), before);
    assert_eq!(env.backups().len(), 1);

    let status = detect_agent(&env.ctx, AgentId::KiroCli);
    assert!(status.detected && status.configured);
    assert!(status.mcp[0].points_to_this_install);
    assert_eq!(status.skills_synced(), managed_names().len() - 1);
    assert_eq!(status.skills[0].user_owned, vec!["rust-systems"]);

    // Removal: only the anvil key and anvil's own skills.
    let removed = remove_agent(&env.ctx, AgentId::KiroCli, RemoveOptions::default());
    assert!(removed.ok, "{:?}", removed.errors);
    assert_eq!(actions(&removed), vec![Action::Removed]);
    let v = read_json(&config);
    assert!(v["mcpServers"].get("anvil").is_none());
    assert_eq!(v["mcpServers"]["fs"]["command"], "fs-mcp");
    assert_eq!(v["powers"], json!({"keep": true}));
    assert!(!dir.join("skills/anvil-toolkit").exists());
    assert!(user_skill.is_file());
    assert_eq!(fs::read_to_string(&clash).unwrap(), "# My Rust rules\n");
    assert_eq!(env.backups().len(), 2, "removal backs up too");

    let twice = remove_agent(&env.ctx, AgentId::KiroCli, RemoveOptions::default());
    assert_eq!(actions(&twice), vec![Action::Absent]);
    assert!(!twice.changed());
}
#[test]
fn claude_cli_desktop_and_folder_skills() {
    let env = Env::new();
    let cli = env.home().join(".claude.json");
    write(
        &cli,
        r#"{"numStartups": 42, "projects": {"/w": {"allowedTools": []}}, "mcpServers": {"gh": {"type": "stdio", "command": "gh-mcp"}}}"#,
    );
    let desktop_dir = env.ctx.paths.claude_desktop_dir();
    let desktop = desktop_dir.join("claude_desktop_config.json");
    write(&desktop, r#"{"globalShortcut": "Ctrl+Space"}"#);
    let user_skill = env.home().join(".claude/skills/mine/SKILL.md");
    write(&user_skill, "---\nname: mine\ndescription: x\n---\n");

    let report = setup_agent(&env.ctx, AgentId::Claude, DEFAULT);
    assert!(report.ok, "{:?}", report.errors);
    assert_eq!(actions(&report), vec![Action::Updated, Action::Updated]);

    let v = read_json(&cli);
    assert_eq!(v["numStartups"], 42);
    assert!(v["projects"]["/w"].is_object());
    assert_eq!(v["mcpServers"]["gh"]["command"], "gh-mcp");
    assert_eq!(
        v["mcpServers"]["anvil"],
        json!({"type": "stdio", "command": env.exe(), "args": ["mcp"], "env": {"ANVIL_HOME": env.install_dir()}})
    );
    let d = read_json(&desktop);
    assert_eq!(d["globalShortcut"], "Ctrl+Space");
    assert_eq!(
        d["mcpServers"]["anvil"],
        json!({"command": env.exe(), "args": ["mcp"], "env": {"ANVIL_HOME": env.install_dir()}})
    );

    for name in managed_names() {
        let text = fs::read_to_string(env.home().join(format!(".claude/skills/{name}/SKILL.md"))).unwrap();
        assert!(text.starts_with(&format!("---\nname: {name}\ndescription: ")), "{text}");
        assert!(is_managed(&text));
    }
    assert_eq!(env.backups().len(), 2);

    let again = setup_agent(&env.ctx, AgentId::Claude, DEFAULT);
    assert_eq!(actions(&again), vec![Action::Unchanged, Action::Unchanged]);
    assert!(!again.changed());
    assert_eq!(env.backups().len(), 2);
    assert!(detect_agent(&env.ctx, AgentId::Claude).configured);

    let removed = remove_agent(&env.ctx, AgentId::Claude, RemoveOptions::default());
    assert_eq!(actions(&removed), vec![Action::Removed, Action::Removed]);
    assert!(read_json(&cli)["mcpServers"].get("anvil").is_none());
    assert_eq!(read_json(&cli)["mcpServers"]["gh"]["command"], "gh-mcp");
    assert_eq!(read_json(&desktop)["globalShortcut"], "Ctrl+Space");
    assert!(
        !env.home().join(".claude/skills/rust-systems").exists(),
        "empty folder removed"
    );
    assert!(user_skill.is_file(), "user skill untouched");
}

#[test]
fn claude_desktop_only_when_installed_or_forced() {
    let env = Env::new();
    write(&env.home().join(".claude.json"), "{}");
    let desktop = env.ctx.paths.claude_desktop_dir().join("claude_desktop_config.json");

    let report = setup_agent(&env.ctx, AgentId::Claude, DEFAULT);
    assert_eq!(actions(&report), vec![Action::Updated, Action::Skipped]);
    assert!(!desktop.exists());
    assert!(
        detect_agent(&env.ctx, AgentId::Claude).configured,
        "skipped target is not required"
    );

    let forced = setup_agent(
        &env.ctx,
        AgentId::Claude,
        SetupOptions {
            force_all_targets: true,
            ..DEFAULT
        },
    );
    assert_eq!(actions(&forced), vec![Action::Unchanged, Action::Created]);
    assert!(desktop.is_file());
}

const CODEX_TOML: &str = r#"# My Codex settings — keep this comment
model = "o4-mini"
approval_policy = "on-request" # trailing comment

[mcp_servers.search]
command = "search-mcp"
args = ["--fast"]

[profiles.deep]
model = "o3"
"#;

#[test]
fn codex_toml_edit_preserves_comments_and_shared_agents_skills() {
    let env = Env::new();
    let config = env.home().join(".codex/config.toml");
    write(&config, CODEX_TOML);
    fs::create_dir_all(env.home().join(".agents")).unwrap();

    let report = setup_agent(&env.ctx, AgentId::Codex, DEFAULT);
    assert!(report.ok, "{:?}", report.errors);
    assert_eq!(actions(&report), vec![Action::Updated]);
    let text = fs::read_to_string(&config).unwrap();
    for line in CODEX_TOML.lines() {
        assert!(text.lines().any(|l| l == line), "lost {line:?}:\n{text}");
    }
    let doc: toml_edit::DocumentMut = text.parse().unwrap();
    assert_eq!(
        doc["mcp_servers"]["anvil"]["command"].as_str(),
        Some(env.exe().as_str())
    );
    assert_eq!(doc["mcp_servers"]["anvil"]["args"][0].as_str(), Some("mcp"));
    assert_eq!(
        doc["mcp_servers"]["anvil"]["env"]["ANVIL_HOME"].as_str(),
        Some(env.install_dir().as_str())
    );
    assert_eq!(doc["mcp_servers"]["search"]["command"].as_str(), Some("search-mcp"));

    for root in [".codex/skills", ".agents/skills"] {
        let skill = env.home().join(root).join("cpp-modern/SKILL.md");
        assert!(skill.is_file(), "{}", skill.display());
    }

    let again = setup_agent(&env.ctx, AgentId::Codex, DEFAULT);
    assert_eq!(actions(&again), vec![Action::Unchanged]);
    assert!(!again.changed());
    assert_eq!(fs::read_to_string(&config).unwrap(), text);

    let removed = remove_agent(&env.ctx, AgentId::Codex, RemoveOptions::default());
    assert_eq!(actions(&removed), vec![Action::Removed]);
    assert_eq!(
        fs::read_to_string(&config).unwrap(),
        CODEX_TOML,
        "byte-for-byte restore"
    );
    assert!(!env.home().join(".agents/skills/cpp-modern").exists());
    assert!(!env.home().join(".codex/skills/cpp-modern").exists());
}

#[test]
fn codex_without_shared_agents_dir_does_not_create_it() {
    let env = Env::new();
    fs::create_dir_all(env.home().join(".codex")).unwrap();
    let report = setup_agent(&env.ctx, AgentId::Codex, DEFAULT);
    assert_eq!(actions(&report), vec![Action::Created]);
    assert!(report.skills[1].skipped);
    assert!(!env.home().join(".agents").exists());
    let text = fs::read_to_string(env.home().join(".codex/config.toml")).unwrap();
    assert!(text.starts_with("[mcp_servers.anvil]\n"), "{text}");
}

#[test]
fn antigravity_merge_and_removal() {
    let env = Env::new();
    let global = env.home().join(".gemini/config/mcp_config.json");
    let legacy = env.home().join(".gemini/antigravity/mcp_config.json");
    write(
        &legacy,
        r#"{"mcpServers": {"browser": {"command": "b", "env": {"K": "V"}}}}"#,
    );

    let report = setup_agent(&env.ctx, AgentId::Antigravity, DEFAULT);
    assert!(report.ok, "{:?}", report.errors);
    assert_eq!(actions(&report), vec![Action::Created, Action::Updated]);
    let vg = read_json(&global);
    assert_eq!(vg["mcpServers"]["anvil"]["command"], env.exe());
    assert_eq!(vg["mcpServers"]["anvil"]["env"]["ANVIL_HOME"], env.install_dir());
    let vl = read_json(&legacy);
    assert_eq!(vl["mcpServers"]["browser"]["env"]["K"], "V");
    assert_eq!(vl["mcpServers"]["anvil"]["command"], env.exe());
    assert_eq!(vl["mcpServers"]["anvil"]["env"]["ANVIL_HOME"], env.install_dir());
    assert!(env
        .home()
        .join(".gemini/config/skills/cmake-ninja-debug/SKILL.md")
        .is_file());
    assert!(env
        .home()
        .join(".gemini/antigravity/skills/cmake-ninja-debug/SKILL.md")
        .is_file());

    assert!(!setup_agent(&env.ctx, AgentId::Antigravity, DEFAULT).changed());

    // A stale entry (anvil moved) is updated in place and detected beforehand.
    let mut stale = read_json(&legacy);
    stale["mcpServers"]["anvil"]["command"] = json!("/old/place/anvil");
    write(&legacy, &serde_json::to_string(&stale).unwrap());
    let status = detect_agent(&env.ctx, AgentId::Antigravity);
    assert!(!status.configured);
    assert!(
        status.problems().iter().any(|p| p.contains("missing executable")),
        "{:?}",
        status.problems()
    );
    assert_eq!(
        actions(&setup_agent(&env.ctx, AgentId::Antigravity, DEFAULT)),
        vec![Action::Unchanged, Action::Updated]
    );
    assert!(detect_agent(&env.ctx, AgentId::Antigravity).configured);

    let removed = remove_agent(&env.ctx, AgentId::Antigravity, RemoveOptions::default());
    assert_eq!(actions(&removed), vec![Action::Removed, Action::Removed]);
    let vl = read_json(&legacy);
    assert_eq!(
        vl,
        json!({"mcpServers": {"browser": {"command": "b", "env": {"K": "V"}}}})
    );
    assert!(read_json(&global)["mcpServers"].get("anvil").is_none());
    assert!(!env.home().join(".gemini/config/skills/cmake-ninja-debug").exists());
    assert!(!env.home().join(".gemini/antigravity/skills/cmake-ninja-debug").exists());
}

#[test]
fn malformed_configs_are_reported_and_never_modified() {
    let env = Env::new();
    let bad_json = "{ \"apiKey\": \"keep-me\", \"mcpServers\": { ";
    let bad_toml = "model = \"x\"\n[mcp_servers.anvil\ncommand = 1\n";
    let kiro = env.home().join(".kiro/settings/mcp.json");
    let codex = env.home().join(".codex/config.toml");
    let claude = env.home().join(".claude.json");
    write(&kiro, bad_json);
    write(&codex, bad_toml);
    write(&claude, r#"{"mcpServers": "not an object"}"#);

    for (id, path, original, needle) in [
        (AgentId::KiroCli, &kiro, bad_json, "JSON"),
        (AgentId::Codex, &codex, bad_toml, "TOML"),
        (
            AgentId::Claude,
            &claude,
            r#"{"mcpServers": "not an object"}"#,
            "mcpServers",
        ),
    ] {
        let report = setup_agent(&env.ctx, id, DEFAULT);
        assert!(!report.ok, "{id}");
        assert_eq!(report.mcp[0].action, Action::Failed);
        let err = report.mcp[0].error.as_deref().unwrap();
        assert!(err.contains(needle) && err.contains("untouched"), "{err}");
        assert_eq!(report.mcp[0].path, path.components().collect::<PathBuf>(), "{err}");
        assert!(err.contains(&*path.file_name().unwrap().to_string_lossy()), "{err}");
        // Skills do not depend on the broken config file and are still written.
        assert!(report
            .skills
            .iter()
            .all(|s| s.error.is_none() && (s.skipped || !s.written.is_empty())));
        assert_eq!(fs::read_to_string(path).unwrap(), original, "{id}: file modified");

        let removal = remove_agent(&env.ctx, id, RemoveOptions::default());
        assert!(!removal.ok);
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            original,
            "{id}: file modified by remove"
        );

        let status = detect_agent(&env.ctx, id);
        assert!(status.mcp[0].error.is_some());
        assert!(!status.problems().is_empty());
    }
    assert!(env.backups().is_empty(), "no backup when nothing was written");
}

#[test]
fn uninstall_mode_keeps_entries_of_other_installations() {
    let env = Env::new();
    let config = env.home().join(".gemini/antigravity/mcp_config.json");
    write(
        &config,
        r#"{"mcpServers": {"anvil": {"command": "/somewhere/else/bin/anvil", "args": ["mcp"]}}}"#,
    );
    let user_owned_skills = env.home().join(".gemini/antigravity/skills/c-modern/SKILL.md");
    let managed = embedded_skill("c-modern").unwrap().render_folder();
    write(&user_owned_skills, &managed);

    let opts = RemoveOptions {
        only_this_install: true,
    };
    let report = remove_agent(&env.ctx, AgentId::Antigravity, opts);
    assert_eq!(actions(&report), vec![Action::Absent, Action::Kept]);
    assert!(report.skills[0].skipped, "skills belong to the other installation");
    assert!(user_owned_skills.is_file());
    assert!(read_json(&config)["mcpServers"]["anvil"].is_object());

    // Our own entry is removed in the same mode.
    setup_agent(&env.ctx, AgentId::Antigravity, DEFAULT);
    let report = remove_agent(&env.ctx, AgentId::Antigravity, opts);
    assert_eq!(actions(&report), vec![Action::Removed, Action::Removed]);
    assert!(!user_owned_skills.exists());
}

#[test]
fn nothing_is_detected_in_an_empty_sandbox_and_detection_creates_nothing() {
    let env = Env::new();
    assert!(env.ctx.detected().is_empty());
    for id in AgentId::ALL {
        let s = detect_agent(&env.ctx, id);
        assert!(!s.detected && !s.configured);
        assert_eq!(s.skills_synced(), 0);
    }
    assert!(!env.home().exists(), "detection must be read-only");
}

#[test]
fn cursor_vscode_gemini_cli_windsurf_and_opencode_adapters() {
    let env = Env::new();
    // Seed all five newly supported agents.
    let cursor_mcp = env.home().join(".cursor/mcp.json");
    write(&cursor_mcp, r#"{"mcpServers":{"other":{"command":"x"}}}"#);
    let vscode_mcp = env.ctx.paths.vscode_user_dir().join("mcp.json");
    write(&vscode_mcp, r#"{"servers":{"gh":{"type":"stdio","command":"gh"}}}"#);
    let copilot_mcp = env.home().join(".copilot/mcp-config.json");
    write(&copilot_mcp, r#"{"mcpServers":{}}"#);
    let gemini_settings = env.home().join(".gemini/settings.json");
    write(&gemini_settings, r#"{"selectedAuthType":"oauth"}"#);
    let windsurf_mcp = env.home().join(".codeium/windsurf/mcp_config.json");
    write(&windsurf_mcp, r#"{"mcpServers":{}}"#);
    let opencode_cfg = env.home().join(".config/opencode/opencode.json");
    write(
        &opencode_cfg,
        r#"{"$schema":"https://opencode.ai/config.json","mcp":{"servers":{"other":{"type":"local","command":["x"]}}}}"#,
    );

    // Antigravity must NOT be falsely detected by Gemini CLI's settings.json.
    assert!(!env.ctx.is_detected(AgentId::Antigravity));
    for id in [
        AgentId::Cursor,
        AgentId::VsCode,
        AgentId::GeminiCli,
        AgentId::Windsurf,
        AgentId::OpenCode,
    ] {
        assert!(env.ctx.is_detected(id), "{id} should be detected");
        let rep = setup_agent(&env.ctx, id, DEFAULT);
        assert!(rep.ok, "{id}: {:?}", rep.errors);
        assert!(detect_agent(&env.ctx, id).configured, "{id} should be configured");
        assert!(
            !setup_agent(&env.ctx, id, DEFAULT).changed(),
            "{id} should be idempotent"
        );
    }

    // Verify VS Code `servers` + Copilot `mcpServers` + OpenCode `mcp` formats.
    let vs = read_json(&vscode_mcp);
    assert_eq!(vs["servers"]["gh"]["command"], "gh");
    assert_eq!(vs["servers"]["anvil"]["type"], "stdio");
    assert_eq!(vs["servers"]["anvil"]["command"], env.exe());
    assert_eq!(read_json(&copilot_mcp)["mcpServers"]["anvil"]["command"], env.exe());
    assert!(env.home().join(".copilot/skills/rust-systems/SKILL.md").is_file());
    assert!(env.home().join(".cursor/skills/rust-systems/SKILL.md").is_file());
    assert!(env.home().join(".gemini/skills/rust-systems/SKILL.md").is_file());
    assert!(env
        .home()
        .join(".codeium/windsurf/skills/rust-systems/SKILL.md")
        .is_file());
    assert!(env
        .home()
        .join(".config/opencode/skills/rust-systems/SKILL.md")
        .is_file());

    let oc = read_json(&opencode_cfg);
    assert_eq!(oc["$schema"], "https://opencode.ai/config.json");
    assert_eq!(oc["mcp"]["servers"]["anvil"]["type"], "local");
    assert_eq!(oc["mcp"]["servers"]["anvil"]["command"], json!([env.exe(), "mcp"]));
    assert_eq!(
        oc["mcp"]["servers"]["anvil"]["environment"]["ANVIL_HOME"],
        env.install_dir()
    );

    // Surgical removal leaves other servers & settings untouched.
    for id in [
        AgentId::Cursor,
        AgentId::VsCode,
        AgentId::GeminiCli,
        AgentId::Windsurf,
        AgentId::OpenCode,
    ] {
        let rem = remove_agent(
            &env.ctx,
            id,
            RemoveOptions {
                only_this_install: true,
            },
        );
        assert!(rem.ok, "{id}: {:?}", rem.errors);
    }
    assert!(read_json(&cursor_mcp)["mcpServers"].get("anvil").is_none());
    assert_eq!(read_json(&cursor_mcp)["mcpServers"]["other"]["command"], "x");
    assert!(read_json(&vscode_mcp)["servers"].get("anvil").is_none());
    assert_eq!(read_json(&vscode_mcp)["servers"]["gh"]["command"], "gh");
    assert_eq!(read_json(&gemini_settings)["selectedAuthType"], "oauth");
    assert!(read_json(&opencode_cfg)["mcp"]["servers"].get("anvil").is_none());
    assert_eq!(
        read_json(&opencode_cfg)["mcp"]["servers"]["other"]["command"],
        json!(["x"])
    );
}

#[test]
fn uninstalled_vscode_with_leftover_copilot_skills_is_not_detected() {
    let env = Env::new();
    let user_dir = env.ctx.paths.vscode_user_dir();
    fs::create_dir_all(&user_dir).unwrap();
    let rep = setup_agent(&env.ctx, AgentId::VsCode, DEFAULT);
    assert!(rep.ok, "{:?}", rep.errors);
    assert!(env.home().join(".copilot/skills/anvil-toolkit/SKILL.md").is_file());
    assert!(!env.home().join(".copilot/mcp-config.json").exists());

    // User uninstalls VS Code (removes %APPDATA%\Code\User); Anvil's ~/.copilot/skills/ remains.
    fs::remove_dir_all(&user_dir).unwrap();
    assert!(
        !env.ctx.is_detected(AgentId::VsCode),
        "leftover ~/.copilot/skills alone must not detect VS Code / Copilot CLI"
    );
}

#[test]
fn opencode_v2_adapter_detect_setup_and_remove() {
    let env = Env::new();
    write(&env.ctx.anvil_exe().unwrap(), "stub");
    let opencode_cfg = env.home().join(".config/opencode/opencode.json");
    write(
        &opencode_cfg,
        r#"{"$schema":"https://opencode.ai/config.json","mcp":{"servers":{"brave":{"type":"local","command":["npx"]}}}}"#,
    );

    assert!(env.ctx.is_detected(AgentId::OpenCode));
    let rep = setup_agent(&env.ctx, AgentId::OpenCode, DEFAULT);
    assert!(rep.ok, "{:?}", rep.errors);
    let status = detect_agent(&env.ctx, AgentId::OpenCode);
    assert!(status.configured, "{status:?}");
    assert!(status.problems().is_empty(), "{:?}", status.problems());
    assert!(!setup_agent(&env.ctx, AgentId::OpenCode, DEFAULT).changed());

    let oc = read_json(&opencode_cfg);
    assert!(oc["mcp"].get("anvil").is_none());
    assert_eq!(oc["mcp"]["servers"]["brave"]["command"], json!(["npx"]));
    assert_eq!(oc["mcp"]["servers"]["anvil"]["type"], "local");
    assert_eq!(oc["mcp"]["servers"]["anvil"]["command"], json!([env.exe(), "mcp"]));
    assert_eq!(
        oc["mcp"]["servers"]["anvil"]["environment"]["ANVIL_HOME"],
        env.install_dir()
    );

    let rem = remove_agent(
        &env.ctx,
        AgentId::OpenCode,
        RemoveOptions {
            only_this_install: true,
        },
    );
    assert!(rem.ok, "{:?}", rem.errors);
    let after = read_json(&opencode_cfg);
    assert!(after["mcp"]["servers"].get("anvil").is_none());
    assert_eq!(after["mcp"]["servers"]["brave"]["command"], json!(["npx"]));
}

#[test]
fn antigravity_dir_alone_does_not_detect_gemini_cli() {
    let env = Env::new();
    fs::create_dir_all(env.home().join(".gemini/antigravity")).unwrap();
    fs::create_dir_all(env.home().join(".gemini/config")).unwrap();
    assert!(env.ctx.is_detected(AgentId::Antigravity));
    assert!(!env.ctx.is_detected(AgentId::GeminiCli));
}

#[test]
fn copilot_cli_only_does_not_create_phantom_vscode_user_dir() {
    let env = Env::new();
    let copilot_dir = env.home().join(".copilot");
    fs::create_dir_all(&copilot_dir).unwrap();
    assert!(env.ctx.is_detected(AgentId::VsCode));
    let rep = setup_agent(&env.ctx, AgentId::VsCode, DEFAULT);
    assert!(rep.ok, "{:?}", rep.errors);
    assert_eq!(actions(&rep), vec![Action::Skipped, Action::Created]);
    assert!(!env.ctx.paths.vscode_user_dir().exists());
    assert!(copilot_dir.join("mcp-config.json").is_file());
    assert!(detect_agent(&env.ctx, AgentId::VsCode).configured);
}

#[test]
fn vscode_only_setup_is_configured_and_idempotent_without_phantom_copilot_mcp() {
    let env = Env::new();
    let user_dir = env.ctx.paths.vscode_user_dir();
    fs::create_dir_all(&user_dir).unwrap();
    assert!(env.ctx.is_detected(AgentId::VsCode));

    let rep1 = setup_agent(&env.ctx, AgentId::VsCode, DEFAULT);
    assert!(rep1.ok, "{:?}", rep1.errors);
    assert_eq!(actions(&rep1), vec![Action::Created, Action::Skipped]);
    assert!(user_dir.join("mcp.json").is_file());
    assert!(env.home().join(".copilot/skills/rust-systems/SKILL.md").is_file());
    assert!(!env.home().join(".copilot/mcp-config.json").exists());

    // Writing ~/.copilot/skills must not make detect_agent think Copilot CLI MCP is unconfigured.
    assert!(detect_agent(&env.ctx, AgentId::VsCode).configured);

    // Re-running setup must remain strictly idempotent (no phantom mcp-config.json on run 2).
    let rep2 = setup_agent(&env.ctx, AgentId::VsCode, DEFAULT);
    assert!(rep2.ok, "{:?}", rep2.errors);
    assert!(!rep2.changed(), "second VS Code setup should be idempotent: {rep2:?}");
    assert_eq!(actions(&rep2), vec![Action::Unchanged, Action::Skipped]);
    assert!(!env.home().join(".copilot/mcp-config.json").exists());

    // Once Copilot CLI itself creates state under ~/.copilot, setup configures it too.
    write(&env.home().join(".copilot/config.json"), "{}");
    let rep3 = setup_agent(&env.ctx, AgentId::VsCode, DEFAULT);
    assert!(rep3.ok, "{:?}", rep3.errors);
    assert_eq!(actions(&rep3), vec![Action::Unchanged, Action::Created]);
    assert!(env.home().join(".copilot/mcp-config.json").is_file());
    assert!(detect_agent(&env.ctx, AgentId::VsCode).configured);
}

#[test]
fn a_users_own_server_named_anvil_is_never_edited_or_removed() {
    let env = Env::new();
    let config = env.home().join(".cursor/mcp.json");
    let own = r#"{"mcpServers":{"anvil":{"command":"node","args":["C:\\work\\anvil-game\\mcp.js"]}}}"#;
    write(&config, own);

    let report = setup_agent(&env.ctx, AgentId::Cursor, DEFAULT);
    assert!(!report.ok);
    assert_eq!(actions(&report), [Action::Failed]);
    assert!(report.errors[0].contains("does not run anvil"), "{:?}", report.errors);
    assert_eq!(
        fs::read_to_string(&config).unwrap(),
        own,
        "setup must not merge into it"
    );

    let report = remove_agent(&env.ctx, AgentId::Cursor, RemoveOptions::default());
    assert!(report.ok, "{:?}", report.errors);
    assert_eq!(actions(&report), [Action::Kept]);
    assert!(report.mcp[0].note.as_deref().unwrap().contains("node"));
    assert_eq!(fs::read_to_string(&config).unwrap(), own, "remove must not delete it");
    assert!(env.backups().is_empty());

    let status = detect_agent(&env.ctx, AgentId::Cursor);
    assert!(!status.mcp[0].runs_anvil);
    assert!(
        status.problems()[0].contains("does not run anvil"),
        "{:?}",
        status.problems()
    );
}

#[test]
fn another_installs_entry_is_removed_by_default_but_kept_for_this_install_only() {
    let env = Env::new();
    let config = env.home().join(".cursor/mcp.json");
    let other = r#"{"mcpServers":{"anvil":{"command":"D:\\other\\bin\\anvil.exe","args":["mcp"]}}}"#;
    write(&config, other);
    let only_this = RemoveOptions {
        only_this_install: true,
    };
    let report = remove_agent(&env.ctx, AgentId::Cursor, only_this);
    assert_eq!(actions(&report), [Action::Kept]);
    assert!(report.mcp[0].other_install);
    assert_eq!(fs::read_to_string(&config).unwrap(), other);

    let report = remove_agent(&env.ctx, AgentId::Cursor, RemoveOptions::default());
    assert_eq!(actions(&report), [Action::Removed]);
    assert_eq!(read_json(&config), json!({"mcpServers": {}}));
}

#[test]
fn rewrites_keep_crlf_and_bom() {
    let env = Env::new();
    let config = env.home().join(".codex/config.toml");
    let original = "\u{feff}# my settings\r\nmodel = \"gpt-5\"\r\n";
    write(&config, original);
    let report = setup_agent(
        &env.ctx,
        AgentId::Codex,
        SetupOptions {
            skip_skills: true,
            ..DEFAULT
        },
    );
    assert!(report.ok, "{:?}", report.errors);
    let bytes = fs::read(&config).unwrap();
    let text = String::from_utf8(bytes).unwrap();
    assert!(text.starts_with('\u{feff}'), "BOM kept: {text:?}");
    assert!(
        !text.replace("\r\n", "").contains('\n'),
        "only CRLF line breaks: {text:?}"
    );
    assert!(text.contains("[mcp_servers.anvil]\r\n"), "{text:?}");

    remove_agent(&env.ctx, AgentId::Codex, RemoveOptions::default());
    assert_eq!(
        fs::read_to_string(&config).unwrap(),
        original,
        "removal restores the original bytes"
    );
}

#[test]
// Windows has no Unix permission bits to get wrong: clearing read-only is what is meant here.
#[allow(clippy::permissions_set_readonly_false)]
fn a_failed_write_leaves_no_orphan_backup() {
    let env = Env::new();
    let config = env.home().join(".cursor/mcp.json");
    write(&config, "{}");
    let mut perms = fs::metadata(&config).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(&config, perms.clone()).unwrap();
    let report = setup_agent(&env.ctx, AgentId::Cursor, DEFAULT);
    perms.set_readonly(false);
    fs::set_permissions(&config, perms).unwrap();
    assert_eq!(actions(&report), [Action::Failed]);
    assert!(env.backups().is_empty(), "{:?}", env.backups());
}
