//! Applying LSP `WorkspaceEdit`s to files on disk.
//!
//! LSP positions count UTF-16 code units from 0; everything returned to agents is
//! 1-based (see [`EditItem`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

use crate::error::{LspError, Result};
use crate::uri::uri_to_path;

/// One text edit in LSP coordinates (0-based line, UTF-16 character).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawEdit {
    pub start_line: u32,
    pub start_char: u32,
    pub end_line: u32,
    pub end_char: u32,
    pub new_text: String,
}

/// An edit as shown to agents (1-based, `end_col` exclusive).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EditItem {
    pub file: PathBuf,
    pub line: u32,
    pub col: u32,
    pub end_line: u32,
    pub end_col: u32,
    pub new_text: String,
}

/// Per-file result of applying (or planning) a workspace edit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileChange {
    pub file: PathBuf,
    /// `edit`, `create`, `rename` or `delete`.
    pub kind: String,
    pub edits: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_file: Option<PathBuf>,
}

/// A planned workspace change, in application order.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    Edit {
        file: PathBuf,
        edits: Vec<RawEdit>,
    },
    Create {
        file: PathBuf,
        overwrite: bool,
    },
    Rename {
        from: PathBuf,
        to: PathBuf,
        overwrite: bool,
    },
    Delete {
        file: PathBuf,
    },
}

fn pos(v: &Value, key: &str) -> Option<(u32, u32)> {
    let p = v.get(key)?;
    Some((p.get("line")?.as_u64()? as u32, p.get("character")?.as_u64()? as u32))
}

fn parse_text_edit(v: &Value) -> Option<RawEdit> {
    let range = v.get("range")?;
    let (start_line, start_char) = pos(range, "start")?;
    let (end_line, end_char) = pos(range, "end")?;
    Some(RawEdit {
        start_line,
        start_char,
        end_line,
        end_char,
        new_text: v.get("newText")?.as_str()?.to_string(),
    })
}

fn uri_path(v: Option<&Value>) -> Result<PathBuf> {
    let uri = v
        .and_then(Value::as_str)
        .ok_or_else(|| LspError::InvalidPath("workspace edit without uri".into()))?;
    uri_to_path(uri).ok_or_else(|| LspError::InvalidPath(format!("unsupported uri in workspace edit: {uri}")))
}

fn edits_of(arr: Option<&Value>) -> Vec<RawEdit> {
    arr.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(parse_text_edit).collect())
        .unwrap_or_default()
}

/// Flatten a `WorkspaceEdit` (`documentChanges` or `changes`) into ordered changes.
pub fn plan_workspace_edit(edit: &Value) -> Result<Vec<Change>> {
    let mut out = Vec::new();
    if let Some(doc_changes) = edit.get("documentChanges").and_then(Value::as_array) {
        for dc in doc_changes {
            let overwrite = dc
                .pointer("/options/overwrite")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            match dc.get("kind").and_then(Value::as_str) {
                Some("create") => out.push(Change::Create {
                    file: uri_path(dc.get("uri"))?,
                    overwrite,
                }),
                Some("rename") => out.push(Change::Rename {
                    from: uri_path(dc.get("oldUri"))?,
                    to: uri_path(dc.get("newUri"))?,
                    overwrite,
                }),
                Some("delete") => out.push(Change::Delete {
                    file: uri_path(dc.get("uri"))?,
                }),
                _ => out.push(Change::Edit {
                    file: uri_path(dc.pointer("/textDocument/uri"))?,
                    edits: edits_of(dc.get("edits")),
                }),
            }
        }
        return Ok(out);
    }
    if let Some(changes) = edit.get("changes").and_then(Value::as_object) {
        // Deterministic order for agents and tests.
        let sorted: BTreeMap<&String, &Value> = changes.iter().collect();
        for (uri, edits) in sorted {
            out.push(Change::Edit {
                file: uri_path(Some(&Value::String(uri.clone())))?,
                edits: edits_of(Some(edits)),
            });
        }
    }
    Ok(out)
}

/// Byte offset of LSP position `(line, utf16_char)` in `text` (clamped to the line end).
fn byte_offset(text: &str, line_starts: &[usize], line: u32, character: u32) -> usize {
    let Some(&start) = line_starts.get(line as usize) else {
        return text.len();
    };
    let line_end = text[start..].find('\n').map_or(text.len(), |i| start + i);
    let mut units = 0u32;
    for (i, ch) in text[start..line_end].char_indices() {
        if units >= character {
            return start + i;
        }
        units += ch.len_utf16() as u32;
    }
    line_end
}

fn line_starts(text: &str) -> Vec<usize> {
    std::iter::once(0)
        .chain(text.match_indices('\n').map(|(i, _)| i + 1))
        .collect()
}

/// Apply LSP text edits to `text` (edits must not overlap).
pub fn apply_text_edits(text: &str, edits: &[RawEdit]) -> Result<String> {
    let starts = line_starts(text);
    let mut spans: Vec<(usize, usize, &str)> = edits
        .iter()
        .map(|e| {
            let a = byte_offset(text, &starts, e.start_line, e.start_char);
            let b = byte_offset(text, &starts, e.end_line, e.end_char);
            (a.min(b), a.max(b), e.new_text.as_str())
        })
        .collect();
    // Order zero-length insertions before non-empty replacements at the same start
    // position, while keeping the server's order among equal-span insertions.
    spans.sort_by_key(|s| (s.0, s.1));
    for w in spans.windows(2) {
        if w[0].1 > w[1].0 {
            return Err(LspError::Edit("overlapping text edits in workspace edit".into()));
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for (a, b, new_text) in spans {
        out.push_str(&text[cursor..a]);
        out.push_str(new_text);
        cursor = b;
    }
    out.push_str(&text[cursor..]);
    Ok(out)
}

/// 1-based, agent-facing view of a planned change's edits.
pub fn edit_items(changes: &[Change]) -> Vec<EditItem> {
    let mut items = Vec::new();
    for c in changes {
        if let Change::Edit { file, edits } = c {
            for e in edits {
                items.push(EditItem {
                    file: file.clone(),
                    line: e.start_line + 1,
                    col: e.start_char + 1,
                    end_line: e.end_line + 1,
                    end_col: e.end_char + 1,
                    new_text: e.new_text.clone(),
                });
            }
        }
    }
    items
}

/// Per-file summary of planned changes (also the result of [`apply_changes`]).
pub fn describe_changes(changes: &[Change]) -> Vec<FileChange> {
    changes
        .iter()
        .map(|c| match c {
            Change::Edit { file, edits } => FileChange {
                file: file.clone(),
                kind: "edit".into(),
                edits: edits.len(),
                new_file: None,
            },
            Change::Create { file, .. } => FileChange {
                file: file.clone(),
                kind: "create".into(),
                edits: 0,
                new_file: None,
            },
            Change::Rename { from, to, .. } => FileChange {
                file: from.clone(),
                kind: "rename".into(),
                edits: 0,
                new_file: Some(to.clone()),
            },
            Change::Delete { file } => FileChange {
                file: file.clone(),
                kind: "delete".into(),
                edits: 0,
                new_file: None,
            },
        })
        .collect()
}

/// Apply planned changes to disk, in order. Text edits on files that already exist
/// are validated before anything is written, so a malformed edit (overlapping
/// ranges) leaves all files untouched.
pub fn apply_changes(changes: &[Change]) -> Result<Vec<FileChange>> {
    for c in changes {
        if let Change::Edit { file, edits } = c {
            if let Ok(text) = std::fs::read_to_string(file) {
                apply_text_edits(&text, edits)?;
            }
        }
    }
    for c in changes {
        match c {
            Change::Edit { file, edits } => {
                let text = std::fs::read_to_string(file)?;
                std::fs::write(file, apply_text_edits(&text, edits)?)?;
            }
            Change::Create { file, overwrite } => {
                if *overwrite || !file.exists() {
                    if let Some(parent) = file.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::write(file, "")?;
                }
            }
            Change::Rename { from, to, overwrite } => {
                if to.exists() && !overwrite {
                    return Err(LspError::Edit(format!("rename target exists: {}", to.display())));
                }
                if let Some(parent) = to.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::rename(from, to)?;
            }
            Change::Delete { file } => {
                if file.is_dir() {
                    std::fs::remove_dir_all(file)?;
                } else if file.exists() {
                    std::fs::remove_file(file)?;
                }
            }
        }
    }
    Ok(describe_changes(changes))
}

/// Plan + apply a raw `WorkspaceEdit`.
pub fn apply_workspace_edit(edit: &Value) -> Result<Vec<FileChange>> {
    apply_changes(&plan_workspace_edit(edit)?)
}

/// Files whose content a set of changes touches (for re-syncing open documents).
pub fn touched_files(changes: &[FileChange]) -> Vec<&Path> {
    changes
        .iter()
        .flat_map(|c| std::iter::once(c.file.as_path()).chain(c.new_file.as_deref()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uri::path_to_uri;
    use serde_json::json;

    fn e(sl: u32, sc: u32, el: u32, ec: u32, t: &str) -> RawEdit {
        RawEdit {
            start_line: sl,
            start_char: sc,
            end_line: el,
            end_char: ec,
            new_text: t.into(),
        }
    }

    #[test]
    fn applies_edits_in_utf16_coordinates() {
        // 'é' is 1 UTF-16 unit / 2 bytes; '😀' is 2 units / 4 bytes.
        let text = "let é = 1;\r\nlet 😀x = é;\n";
        let out = apply_text_edits(text, &[e(0, 4, 0, 5, "a"), e(1, 6, 1, 7, "y"), e(1, 10, 1, 11, "a")]).unwrap();
        assert_eq!(out, "let a = 1;\r\nlet 😀y = a;\n");
        // Insertion and past-the-end clamping.
        let out = apply_text_edits("ab\ncd", &[e(0, 0, 0, 0, "// x\n"), e(1, 1, 1, 99, "")]).unwrap();
        assert_eq!(out, "// x\nab\nc");
        // Insertion at the start of a replacement works regardless of edit order.
        let out = apply_text_edits("abc", &[e(0, 0, 0, 3, "rep"), e(0, 0, 0, 0, "pre")]).unwrap();
        assert_eq!(out, "prerep");
        assert!(apply_text_edits("abc", &[e(0, 0, 0, 2, "x"), e(0, 1, 0, 3, "y")]).is_err());
    }

    #[test]
    fn plans_and_applies_changes_and_document_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a.rs");
        let b = tmp.path().join("b.rs");
        std::fs::write(&a, "fn old() {}\n").unwrap();
        std::fs::write(&b, "use crate::old;\nfn main() { old(); }\n").unwrap();
        let edit = json!({ "changes": {
            path_to_uri(&a).unwrap(): [{ "range": {"start":{"line":0,"character":3},"end":{"line":0,"character":6}}, "newText": "new" }],
            path_to_uri(&b).unwrap(): [
                { "range": {"start":{"line":0,"character":11},"end":{"line":0,"character":14}}, "newText": "new" },
                { "range": {"start":{"line":1,"character":12},"end":{"line":1,"character":15}}, "newText": "new" }
            ]
        }});
        let plan = plan_workspace_edit(&edit).unwrap();
        assert_eq!(edit_items(&plan).len(), 3);
        assert_eq!(edit_items(&plan)[0].col, 4, "1-based for agents");
        let changed = apply_changes(&plan).unwrap();
        assert_eq!(changed.iter().map(|c| c.edits).sum::<usize>(), 3);
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "fn new() {}\n");
        assert_eq!(
            std::fs::read_to_string(&b).unwrap(),
            "use crate::new;\nfn main() { new(); }\n"
        );

        let c = tmp.path().join("sub").join("c.rs");
        let doc_changes = json!({ "documentChanges": [
            { "kind": "rename", "oldUri": path_to_uri(&a).unwrap(), "newUri": path_to_uri(&c).unwrap() },
            { "textDocument": { "uri": path_to_uri(&c).unwrap(), "version": null },
              "edits": [{ "range": {"start":{"line":0,"character":0},"end":{"line":0,"character":0}}, "newText": "// moved\n" }] }
        ]});
        let changed = apply_workspace_edit(&doc_changes).unwrap();
        assert_eq!(changed[0].kind, "rename");
        assert!(!a.exists());
        assert_eq!(std::fs::read_to_string(&c).unwrap(), "// moved\nfn new() {}\n");
        assert_eq!(touched_files(&changed).len(), 3);
    }
}
