//! `anvil env`: environment snippets for interactive shells and agents.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::str::FromStr;

use anvil_core::InstallLayout;
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    PowerShell,
    Json,
}

impl Shell {
    pub const NAMES: [&'static str; 2] = ["powershell", "json"];

    pub fn detect() -> Shell {
        Shell::PowerShell
    }
}

impl FromStr for Shell {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "powershell" | "pwsh" | "ps" => Ok(Shell::PowerShell),
            "json" => Ok(Shell::Json),
            other => Err(format!(
                "unknown shell '{other}' (expected one of: {})",
                Shell::NAMES.join(", ")
            )),
        }
    }
}

/// Session environment for interactive use: shims first on PATH plus the
/// variables build systems look at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionEnv {
    pub install_dir: PathBuf,
    pub path_prepend: Vec<PathBuf>,
    /// Ordered `NAME = value` pairs (excluding PATH).
    pub vars: Vec<(String, String)>,
}

impl SessionEnv {
    pub fn for_layout(layout: &InstallLayout) -> Self {
        let mut vars = vec![
            ("ANVIL_HOME".to_string(), layout.root().display().to_string()),
            ("CARGO_HOME".to_string(), layout.cargo_home().display().to_string()),
            ("CMAKE_GENERATOR".to_string(), "Ninja".to_string()),
        ];
        for (var, tool) in [("CC", "clang"), ("CXX", "clang++")] {
            let shim = layout.shim_path(tool);
            if shim.exists() {
                vars.push((var.to_string(), shim.display().to_string()));
            }
        }
        Self {
            install_dir: layout.root().to_path_buf(),
            path_prepend: vec![layout.bin_dir()],
            vars,
        }
    }

    /// `{ install_dir, installed, path_prepend, path_separator, vars: {NAME: value} }`.
    pub fn to_json(&self) -> serde_json::Value {
        let vars: serde_json::Map<String, serde_json::Value> = self
            .vars
            .iter()
            .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
            .collect();
        serde_json::json!({
            "install_dir": self.install_dir,
            "installed": self.install_dir.join(anvil_core::STATE_FILE).is_file(),
            "path_prepend": self.path_prepend,
            "path_separator": ";",
            "vars": vars,
        })
    }

    /// The snippet for `shell`. Both forms are pure ASCII: PowerShell decodes the output of
    /// a native command with `[Console]::OutputEncoding` (the OEM code page by default), so
    /// UTF-8 bytes of a path such as `C:\Users\João` would be mangled in
    /// `anvil env | Invoke-Expression`.
    pub fn render(&self, shell: Shell) -> String {
        let mut out = String::new();
        match shell {
            Shell::Json => {
                out = to_ascii_json_pretty(&self.to_json());
                out.push('\n');
            }
            Shell::PowerShell => {
                for (k, v) in &self.vars {
                    let _ = writeln!(out, "$env:{k} = {}", ps_string(v));
                }
                // Move each directory to the front even when it is already on PATH (behind
                // the machine PATH, for example): drop every spelling of it, then prepend.
                for dir in self.path_prepend.iter().rev() {
                    let dir = dir.display().to_string();
                    let trimmed = dir.trim_end_matches('\\');
                    let _ = writeln!(
                        out,
                        "$env:PATH = (@({d}) + @($env:PATH -split ';' | Where-Object {{ $_ -and $_.TrimEnd('\\') -ne {t} }})) -join ';'",
                        d = ps_string(&dir),
                        t = ps_string(if trimmed.is_empty() { &dir } else { trimmed }),
                    );
                }
            }
        }
        out
    }
}

/// Pretty JSON with every non-ASCII character written as `\uXXXX` (one escape per UTF-16
/// unit). Non-ASCII text can only occur inside JSON strings, so the document stays valid
/// and decodes to the same value whatever code page the reader assumes.
pub fn to_ascii_json_pretty(value: &serde_json::Value) -> String {
    ascii_escape_json(&serde_json::to_string_pretty(value).expect("serializable"))
}

/// Replace every non-ASCII character of serialized JSON with `\uXXXX` escapes.
pub fn ascii_escape_json(json: &str) -> String {
    if json.is_ascii() {
        return json.to_string();
    }
    let mut out = String::with_capacity(json.len() + 16);
    for c in json.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                let _ = write!(out, "\\u{unit:04x}");
            }
        }
    }
    out
}

/// PowerShell expression for the string `s`, written in pure ASCII: runs of ASCII
/// characters become single-quoted literals ([`ps_quote`]) and every other character
/// `[char]0xNNNN` (one per UTF-16 unit), joined with `+` inside parentheses so it also
/// works as a command argument. All-ASCII strings stay a plain literal.
pub fn ps_string(s: &str) -> String {
    if s.is_ascii() {
        return ps_quote(s);
    }
    let mut parts: Vec<String> = Vec::new();
    let mut run = String::new();
    // `[char] + [char]` adds numbers in PowerShell: start with a string.
    if !s.starts_with(|c: char| c.is_ascii()) {
        parts.push("''".to_string());
    }
    for c in s.chars() {
        if c.is_ascii() {
            run.push(c);
            continue;
        }
        if !run.is_empty() {
            parts.push(ps_quote(&run));
            run.clear();
        }
        let mut units = [0u16; 2];
        for unit in c.encode_utf16(&mut units) {
            parts.push(format!("[char]0x{unit:04X}"));
        }
    }
    if !run.is_empty() {
        parts.push(ps_quote(&run));
    }
    format!("({})", parts.join(" + "))
}

/// PowerShell single-quoted literal. PowerShell also ends single-quoted strings at
/// the typographic quotes `‘ ’ ‚ ‛` (U+2018..U+201B), so those are doubled as well:
/// a path such as `C:\Users\O’Brien` must not break out of the string.
pub fn ps_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn powershell_quoting_covers_typographic_quotes() {
        assert_eq!(ps_quote(r"C:\it's"), r"'C:\it''s'");
        assert_eq!(ps_quote("C:\\O\u{2019}Brien\\x"), "'C:\\O\u{2019}\u{2019}Brien\\x'");
        assert_eq!(
            ps_quote("\u{2018}a\u{201A}b\u{201B}"),
            "'\u{2018}\u{2018}a\u{201A}\u{201A}b\u{201B}\u{201B}'"
        );
        assert_eq!(ps_quote(""), "''");
    }

    fn env() -> SessionEnv {
        SessionEnv::for_layout(&InstallLayout::new(PathBuf::from(r"C:\it's anvil")))
    }

    #[test]
    fn parses_shell_names() {
        for name in Shell::NAMES {
            assert!(name.parse::<Shell>().is_ok());
        }
        assert_eq!("PWSH".parse::<Shell>().unwrap(), Shell::PowerShell);
        assert!("cmd".parse::<Shell>().is_err());
        assert!("bash".parse::<Shell>().is_err());
    }

    #[test]
    fn renders_powershell_and_json() {
        let e = env();
        let ps = e.render(Shell::PowerShell);
        assert!(ps.contains(r"$env:ANVIL_HOME = 'C:\it''s anvil'"), "{ps}");
        assert!(ps.contains("$env:CMAKE_GENERATOR = 'Ninja'"));

        let json: serde_json::Value = serde_json::from_str(&e.render(Shell::Json)).unwrap();
        assert_eq!(json["vars"]["CMAKE_GENERATOR"], "Ninja");
        assert_eq!(json["path_separator"], ";");
        assert_eq!(json["path_prepend"].as_array().unwrap().len(), 1);
        assert!(json["vars"].get("CC").is_none(), "no clang shim installed");
    }

    #[test]
    fn non_ascii_paths_render_as_ascii() {
        let root = "C:\\Users\\Jo\u{e3}o O\u{2019}Brien \u{1F600}\\anvil";
        let e = SessionEnv::for_layout(&InstallLayout::new(PathBuf::from(root)));
        let ps = e.render(Shell::PowerShell);
        assert!(ps.is_ascii(), "{ps}");
        assert!(
            ps.contains(
                "$env:ANVIL_HOME = ('C:\\Users\\Jo' + [char]0x00E3 + 'o O' + [char]0x2019 + 'Brien ' + \
                 [char]0xD83D + [char]0xDE00 + '\\anvil')"
            ),
            "{ps}"
        );
        assert_eq!(ps_string("\u{e9}t\u{e9}"), "('' + [char]0x00E9 + 't' + [char]0x00E9)");
        assert_eq!(ps_string("it's"), "'it''s'");

        let json = e.render(Shell::Json);
        assert!(json.is_ascii(), "{json}");
        assert!(json.contains(r"Jo\u00e3o O\u2019Brien \ud83d\ude00"), "{json}");
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["vars"]["ANVIL_HOME"], root);
        assert_eq!(ascii_escape_json(r#"{"a":"b"}"#), r#"{"a":"b"}"#);
    }

    #[test]
    fn powershell_moves_bin_to_the_front_of_path() {
        let e = SessionEnv::for_layout(&InstallLayout::new(PathBuf::from(r"C:\anvil")));
        let ps = e.render(Shell::PowerShell);
        let line = ps.lines().find(|l| l.starts_with("$env:PATH")).unwrap();
        assert_eq!(
            line,
            r"$env:PATH = (@('C:\anvil\bin') + @($env:PATH -split ';' | Where-Object { $_ -and $_.TrimEnd('\') -ne 'C:\anvil\bin' })) -join ';'"
        );
    }

    /// Runs the generated script in Windows PowerShell with `ANVIL_HOME\bin` already on PATH
    /// behind another directory (the values are compared inside PowerShell, so no console
    /// code page is involved in reading the results).
    #[test]
    fn powershell_script_sets_non_ascii_values_and_moves_bin_first() {
        let system = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let powershell = std::path::Path::new(&system).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        if !powershell.is_file() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("Jo\u{e3}o O\u{2019}Brien");
        let e = SessionEnv::for_layout(&InstallLayout::new(&root));
        let script = tmp.path().join("env.ps1");
        // ASCII only, so the file reads the same in every encoding.
        std::fs::write(&script, e.render(Shell::PowerShell)).unwrap();
        let bin = root.join("bin").display().to_string();
        let out = std::process::Command::new(powershell)
            .args(["-NoProfile", "-NonInteractive", "-Command"])
            .arg(format!(
                ". '{}'; $p = @($env:PATH -split ';'); \
                 ($env:ANVIL_HOME -ceq $env:EXPECT_HOME); ($p[0] -ceq $env:EXPECT_BIN); \
                 ($p[1] -ceq 'C:\\Other\\bin'); ($p.Count -eq 3)",
                script.display()
            ))
            .env("EXPECT_HOME", &root)
            .env("EXPECT_BIN", &bin)
            .env("PATH", format!(r"C:\Other\bin;{bin}\;C:\Windows\System32"))
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let lines: Vec<&str> = text.lines().map(str::trim).collect();
        assert_eq!(lines, ["True"; 4], "{text} {}", String::from_utf8_lossy(&out.stderr));
    }
}
