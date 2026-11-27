use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// The role of a file under the root
pub enum Kind {
    Session,
    Plain { id: String, meta: bool },
    Journal { run: String },
    RunAgent { run: String, id: String, meta: bool },
    Script { run: String },
}

/// A file under the root, placed in its project and session
pub struct Located {
    pub project: String,
    pub session: String,
    pub kind: Kind,
}

/// Splits `agent-<id>.jsonl` or `agent-<id>.meta.json` into the id and whether it is the meta file
fn agent_file(name: &str) -> Option<(String, bool)> {
    let rest = name.strip_prefix("agent-")?;
    if let Some(id) = rest.strip_suffix(".jsonl") {
        Some((id.to_string(), false))
    } else {
        rest.strip_suffix(".meta.json").map(|id| (id.to_string(), true))
    }
}

/// Finds the role of a path under the root, or `None` for files the tool does not read
pub fn locate(root: &Path, path: &Path) -> Option<Located> {
    let rel = path.strip_prefix(root).ok()?;
    let parts: Vec<&str> = rel.iter().map(|p| p.to_str()).collect::<Option<_>>()?;
    let (project, session, kind) = match parts.as_slice() {
        [project, file] => (project, file.strip_suffix(".jsonl")?, Kind::Session),
        [project, session, "subagents", file] => {
            let (id, meta) = agent_file(file)?;
            (project, *session, Kind::Plain { id, meta })
        }
        [project, session, "subagents", "workflows", run, "journal.jsonl"] => {
            (project, *session, Kind::Journal { run: run.to_string() })
        }
        [project, session, "subagents", "workflows", run, file] => {
            let (id, meta) = agent_file(file)?;
            (
                project,
                *session,
                Kind::RunAgent {
                    run: run.to_string(),
                    id,
                    meta,
                },
            )
        }
        [project, session, "workflows", "scripts", file] => {
            let stem = file.strip_suffix(".js")?;
            let run = &stem[stem.rfind("-wf_")? + 1..];
            (project, *session, Kind::Script { run: run.to_string() })
        }
        _ => return None,
    };
    Some(Located {
        project: project.to_string(),
        session: session.to_string(),
        kind,
    })
}

/// Lists every file below a folder
pub fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(files_under(&p));
        } else {
            out.push(p);
        }
    }
    out
}

/// Modification time of a file
pub fn mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}
