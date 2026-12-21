use crate::types::FolderOp;
use regex::Regex;
use std::path::Path;
use std::sync::LazyLock;

static RESERVED_WIN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:CON|PRN|AUX|NUL|COM[1-9]|LPT[1-9])(?:\.|$)").unwrap());

pub const FOLDER_POLICY: &str = r#"{"op":"mkdir","name":"exact folder name"} create one direct subfolder in the focused folder.
{"op":"rename","from":"exact existing filename","to":"exact new filename"} rename one direct child file (same extension, never overwrite).
{"op":"copy","from":"exact existing filename","to":"exact target filename or subfolder"} copy one direct child file into a new name or existing subfolder (never overwrite).
Use exact literal names from the user's speech only. Never use paths with slashes or '..'."#;

pub fn is_safe_child_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed != name || trimmed.len() > 120 {
        return false;
    }
    if trimmed == "." || trimmed == ".." || trimmed.ends_with('.') || trimmed.ends_with(' ') {
        return false;
    }
    if trimmed
        .chars()
        .any(|c| matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c < ' ')
    {
        return false;
    }
    !RESERVED_WIN_RE.is_match(trimmed)
}

pub fn validate_folder_plan(plan: &serde_json::Value, spoken: &str) -> Option<FolderOp> {
    let op = plan.get("op")?.as_str()?;
    let low_spoken = spoken.to_lowercase();
    let spoken_has = |name: &str| {
        let low = name.to_lowercase();
        low_spoken.contains(&low)
            || low_spoken
                .replace(' ', "")
                .contains(&low.replace(' ', ""))
    };
    match op {
        "mkdir" => {
            let name = plan.get("name")?.as_str()?;
            if !is_safe_child_name(name) || !spoken_has(name) {
                return None;
            }
            Some(FolderOp {
                op: "mkdir".into(),
                name: Some(name.into()),
                from: None,
                to: None,
                dest: None,
            })
        }
        "rename" => {
            let from = plan.get("from")?.as_str()?;
            let to = plan.get("to")?.as_str()?;
            if !is_safe_child_name(from) || !is_safe_child_name(to) || from.eq_ignore_ascii_case(to)
            {
                return None;
            }
            // Prevent silent extension changes
            let ext_a = Path::new(from).extension().and_then(|e| e.to_str()).unwrap_or("");
            let ext_b = Path::new(to).extension().and_then(|e| e.to_str()).unwrap_or("");
            if !ext_a.eq_ignore_ascii_case(ext_b) {
                return None;
            }
            if !spoken_has(from) || !spoken_has(to) {
                return None;
            }
            Some(FolderOp {
                op: "rename".into(),
                name: None,
                from: Some(from.into()),
                to: Some(to.into()),
                dest: None,
            })
        }
        "copy" => {
            let from = plan.get("from")?.as_str()?;
            let to = plan
                .get("to")
                .or_else(|| plan.get("dest"))
                .and_then(|v| v.as_str())?;
            if !is_safe_child_name(from) || !is_safe_child_name(to) || from.eq_ignore_ascii_case(to)
            {
                return None;
            }
            if !spoken_has(from) || !spoken_has(to) {
                return None;
            }
            Some(FolderOp {
                op: "copy".into(),
                name: None,
                from: Some(from.into()),
                to: Some(to.into()),
                dest: None,
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn blocks_traversal_reserved_names_and_extension_changes() {
        assert!(!is_safe_child_name("../evil.txt"));
        assert!(!is_safe_child_name("CON.txt"));
        assert!(!is_safe_child_name("a/b"));
        assert!(is_safe_child_name("final_draft.txt"));

        assert!(validate_folder_plan(
            &json!({"op":"rename","from":"a.txt","to":"a.exe"}),
            "把 a.txt 改成 a.exe"
        )
        .is_none());
        let ok = validate_folder_plan(
            &json!({"op":"copy","from":"final_draft.txt","to":"reports"}),
            "把 final_draft.txt 复制到 reports 文件夹里",
        );
        assert!(ok.is_some());
    }
}
