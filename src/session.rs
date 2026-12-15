//! Numbered session store under `~/.harness/sessions/<n>/`.
//!
//! Each session directory holds:
//! - `meta.json`      — [`SessionMeta`] (project root, mode, agent names, local overrides, workspace refs)
//! - `events.jsonl`   — append-only event log (every line is a JSON object with `ts`, `kind`, ...)
//! - `approvals.json` — session-local standing approvals (`A`), see [`Approval`]
//!
//! Invariants (build plan §7):
//! - Session IDs start at 1 and increase globally (next id = max existing + 1;
//!   an id is only reused if its directory was manually deleted).
//! - Session-local overrides and approvals never touch global config.
//! - Every string written to disk is passed through the [`Redactor`].
//! - Secrets are never stored in session files.

use crate::error::{HarnessError, Result};
use crate::json::Json;
use crate::paths::{ensure_dir_private, HarnessPaths};
use crate::redact::Redactor;
use crate::types::PermissionMode;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// A standing approval (`A` answer), session-local and target-scoped
/// (build plan §2 / §6: `A` applies to `(tool + normalized target)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Approval {
    /// Tool name (`edit`, `bash`, `run_check`, `fetch`, `mcp:<server>/<tool>`, `git`, `promote`, …)
    pub tool: String,
    /// Normalized target: exact path / command string / check name / host / etc.
    pub target: String,
}

impl Approval {
    pub fn new(tool: impl Into<String>, target: impl Into<String>) -> Self {
        Approval {
            tool: tool.into(),
            target: target.into(),
        }
    }

    pub fn matches(&self, tool: &str, target: &str) -> bool {
        self.tool == tool && self.target == target
    }

    fn to_json(&self) -> Json {
        Json::obj(vec![
            ("tool", Json::str(&self.tool)),
            ("target", Json::str(&self.target)),
        ])
    }
}

/// A session-local setting override (e.g. `agent.coder.model = "..."`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Override {
    pub key: String,
    pub value: String,
}

/// Persisted metadata for one numbered session.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionMeta {
    pub id: u32,
    /// Canonical project root recorded at creation; never silently changed.
    pub project_root: String,
    /// Permission mode active for this session.
    pub mode: PermissionMode,
    /// Status string: active | complete | partial | blocked | awaiting-input
    pub status: String,
    /// Creation / last-activity timestamps (unix seconds, UTC).
    pub created_at: u64,
    pub updated_at: u64,
    /// Model/profile names in use (role → model string), for display/audit.
    pub models: Vec<(String, String)>,
    /// Session-local setting overrides; never leak to global config or other sessions.
    pub overrides: Vec<Override>,
    /// Current/known task workspace paths relative to `~/.harness`.
    pub workspaces: Vec<String>,
    /// Baseline record for conflict detection (JSON), if a task started.
    pub baseline: Option<Json>,
    /// Free-form note (e.g. goal description).
    pub note: Option<String>,
    /// Directory the session was last opened from (resume context).
    pub last_cwd: Option<String>,
    /// Unix seconds of the last open/resume (resume context).
    pub last_opened_at: Option<u64>,
}

impl SessionMeta {
    pub fn new(id: u32, project_root: impl Into<String>, mode: PermissionMode) -> SessionMeta {
        let now = now_unix();
        SessionMeta {
            id,
            project_root: project_root.into(),
            mode,
            status: "active".into(),
            created_at: now,
            updated_at: now,
            models: Vec::new(),
            overrides: Vec::new(),
            workspaces: Vec::new(),
            baseline: None,
            note: None,
            last_cwd: None,
            last_opened_at: None,
        }
    }

    pub fn to_json(&self) -> Json {
        Json::obj(vec![
            ("id", Json::uint(self.id as usize)),
            ("project_root", Json::str(&self.project_root)),
            ("mode", Json::str(self.mode.key())),
            ("status", Json::str(&self.status)),
            ("created_at", Json::uint(self.created_at as usize)),
            ("updated_at", Json::uint(self.updated_at as usize)),
            (
                "models",
                Json::Obj(
                    self.models
                        .iter()
                        .map(|(k, v)| (k.clone(), Json::str(v)))
                        .collect(),
                ),
            ),
            (
                "overrides",
                Json::Arr(
                    self.overrides
                        .iter()
                        .map(|o| Json::obj(vec![("key", Json::str(&o.key)), ("value", Json::str(&o.value))]))
                        .collect(),
                ),
            ),
            (
                "workspaces",
                Json::Arr(self.workspaces.iter().map(Json::str).collect()),
            ),
            ("baseline", self.baseline.clone().unwrap_or(Json::Null)),
            (
                "note",
                match &self.note {
                    Some(n) => Json::str(n),
                    None => Json::Null,
                },
            ),
            (
                "last_cwd",
                match &self.last_cwd {
                    Some(c) => Json::str(c),
                    None => Json::Null,
                },
            ),
            (
                "last_opened_at",
                match self.last_opened_at {
                    Some(t) => Json::uint(t as usize),
                    None => Json::Null,
                },
            ),
        ])
    }

    pub fn from_json(v: &Json) -> Result<SessionMeta> {
        let id = v
            .get("id")
            .and_then(|x| x.as_u64())
            .ok_or_else(|| HarnessError::Session("meta.json: missing id".into()))?
            as u32;
        let project_root = v
            .get("project_root")
            .and_then(|x| x.as_str())
            .ok_or_else(|| HarnessError::Session("meta.json: missing project_root".into()))?
            .to_string();
        let mode_str = v.get("mode").and_then(|x| x.as_str()).unwrap_or("ask");
        let mode: PermissionMode = mode_str.parse().map_err(|e: HarnessError| {
            HarnessError::Session(format!("meta.json: bad mode: {e}"))
        })?;
        let status = v
            .get("status")
            .and_then(|x| x.as_str())
            .unwrap_or("active")
            .to_string();
        let created_at = v.get("created_at").and_then(|x| x.as_u64()).unwrap_or(0);
        let updated_at = v.get("updated_at").and_then(|x| x.as_u64()).unwrap_or(0);
        let mut models = Vec::new();
        if let Some(Json::Obj(pairs)) = v.get("models") {
            for (k, val) in pairs {
                if let Some(s) = val.as_str() {
                    models.push((k.clone(), s.to_string()));
                }
            }
        }
        let mut overrides = Vec::new();
        if let Some(arr) = v.get("overrides").and_then(|x| x.as_arr()) {
            for item in arr {
                if let (Some(k), Some(val)) = (
                    item.get("key").and_then(|x| x.as_str()),
                    item.get("value").and_then(|x| x.as_str()),
                ) {
                    overrides.push(Override {
                        key: k.to_string(),
                        value: val.to_string(),
                    });
                }
            }
        }
        let workspaces = v
            .get("workspaces")
            .and_then(|x| x.as_arr())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let baseline = match v.get("baseline") {
            Some(b) if !b.is_null() => Some(b.clone()),
            _ => None,
        };
        let note = v
            .get("note")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string());
        let last_cwd = v
            .get("last_cwd")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string());
        let last_opened_at = v.get("last_opened_at").and_then(|x| x.as_u64());
        Ok(SessionMeta {
            id,
            project_root,
            mode,
            status,
            created_at,
            updated_at,
            models,
            overrides,
            workspaces,
            baseline,
            note,
            last_cwd,
            last_opened_at,
        })
    }
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Session store operating on a [`HarnessPaths`] root.
#[derive(Debug, Clone)]
pub struct SessionStore {
    pub paths: HarnessPaths,
    pub redactor: Redactor,
}

impl SessionStore {
    pub fn new(paths: HarnessPaths, redactor: Redactor) -> SessionStore {
        SessionStore { paths, redactor }
    }

    /// Allocate the next session ID (max existing + 1, starting at 1).
    pub fn next_id(&self) -> Result<u32> {
        let dir = self.paths.sessions_dir();
        let mut max = 0u32;
        if let Ok(entries) = fs::read_dir(&dir) {
            for e in entries.flatten() {
                if let Some(name) = e.file_name().to_str() {
                    if let Ok(n) = name.parse::<u32>() {
                        if n > max {
                            max = n;
                        }
                    }
                }
            }
        }
        Ok(max + 1)
    }

    pub fn exists(&self, id: u32) -> bool {
        self.paths.session_meta_file(id).is_file()
    }

    pub fn list_ids(&self) -> Result<Vec<u32>> {
        let dir = self.paths.sessions_dir();
        let mut ids = Vec::new();
        if let Ok(entries) = fs::read_dir(&dir) {
            for e in entries.flatten() {
                if let Some(name) = e.file_name().to_str() {
                    if let Ok(n) = name.parse::<u32>() {
                        if self.exists(n) {
                            ids.push(n);
                        }
                    }
                }
            }
        }
        ids.sort_unstable();
        Ok(ids)
    }

    /// Create a new session directory and metadata record.
    pub fn create(&self, project_root: &Path, mode: PermissionMode) -> Result<SessionMeta> {
        let id = self.next_id()?;
        let dir = self.paths.session_dir(id);
        ensure_dir_private(&self.paths.sessions_dir())?;
        ensure_dir_private(&dir)?;
        let root = fs::canonicalize(project_root).map_err(|e| {
            HarnessError::io(format!("canonicalize {}", project_root.display()), e)
        })?;
        let mut meta = SessionMeta::new(id, root.display().to_string(), mode);
        meta.last_cwd = Some(root.display().to_string());
        meta.last_opened_at = Some(now_unix());
        self.write_meta(&meta)?;
        let events = self.paths.session_events_file(id);
        fs::write(&events, "").map_err(|e| HarnessError::io("create events.jsonl", e))?;
        self.write_approvals(id, &[])?;
        Ok(meta)
    }

    pub fn load_meta(&self, id: u32) -> Result<SessionMeta> {
        let path = self.paths.session_meta_file(id);
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(HarnessError::Session(format!(
                    "session {id} does not exist (no {})",
                    path.display()
                )))
            }
            Err(e) => return Err(HarnessError::io(format!("read {}", path.display()), e)),
        };
        let v = crate::json::parse(&text)?;
        SessionMeta::from_json(&v)
    }

    pub fn write_meta(&self, meta: &SessionMeta) -> Result<()> {
        let mut meta = meta.clone();
        meta.updated_at = now_unix();
        let dir = self.paths.session_dir(meta.id);
        ensure_dir_private(&dir)?;
        let path = self.paths.session_meta_file(meta.id);
        // Redact every string in the metadata before writing.
        let json = redact_json(&meta.to_json(), &self.redactor);
        let text = self.redactor.redact(&json.to_string_pretty());
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, text).map_err(|e| HarnessError::io("write meta.json.tmp", e))?;
        fs::rename(&tmp, &path).map_err(|e| HarnessError::io("rename meta.json", e))?;
        Ok(())
    }

    /// Append one event to `events.jsonl` (redacted).
    pub fn append_event(&self, id: u32, kind: &str, mut fields: Json) -> Result<()> {
        if !matches!(fields, Json::Obj(_)) {
            fields = Json::obj(vec![("value", fields)]);
        }
        fields.set("ts", Json::uint(now_unix() as usize));
        fields.set("kind", Json::str(kind));
        let json = redact_json(&fields, &self.redactor);
        let line = self.redactor.redact(&json.to_string_compact());
        let path = self.paths.session_events_file(id);
        if let Some(parent) = path.parent() {
            ensure_dir_private(parent)?;
        }
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| HarnessError::io(format!("open {}", path.display()), e))?;
        writeln!(f, "{line}").map_err(|e| HarnessError::io("append event", e))?;
        Ok(())
    }

    /// Read all events (redacted lines already on disk); malformed lines are skipped with a warning entry.
    pub fn read_events(&self, id: u32) -> Result<Vec<Json>> {
        let path = self.paths.session_events_file(id);
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(HarnessError::Session(format!("session {id} has no event log")))
            }
            Err(e) => return Err(HarnessError::io(format!("read {}", path.display()), e)),
        };
        let mut out = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            match crate::json::parse(line) {
                Ok(v) => out.push(v),
                Err(_) => out.push(Json::obj(vec![
                    ("kind", Json::str("corrupt")),
                    ("raw", Json::str(line)),
                ])),
            }
        }
        Ok(out)
    }

    // ---- approvals (session-local `A` answers) ---------------------------

    pub fn load_approvals(&self, id: u32) -> Result<Vec<Approval>> {
        let path = self.paths.session_approvals_file(id);
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(HarnessError::io(format!("read {}", path.display()), e)),
        };
        if text.trim().is_empty() {
            return Ok(Vec::new());
        }
        let v = crate::json::parse(&text)?;
        let arr = v
            .as_arr()
            .ok_or_else(|| HarnessError::Session("approvals.json must be an array".into()))?;
        let mut out = Vec::new();
        for item in arr {
            if let (Some(tool), Some(target)) = (
                item.get("tool").and_then(|x| x.as_str()),
                item.get("target").and_then(|x| x.as_str()),
            ) {
                out.push(Approval::new(tool, target));
            }
        }
        Ok(out)
    }

    pub fn write_approvals(&self, id: u32, approvals: &[Approval]) -> Result<()> {
        let dir = self.paths.session_dir(id);
        ensure_dir_private(&dir)?;
        let path = self.paths.session_approvals_file(id);
        let json = Json::Arr(approvals.iter().map(|a| a.to_json()).collect());
        let json = redact_json(&json, &self.redactor);
        let text = self.redactor.redact(&json.to_string_pretty());
        fs::write(&path, text).map_err(|e| HarnessError::io("write approvals.json", e))?;
        Ok(())
    }

    /// Record a session-local `A` approval (idempotent) and return whether it was new.
    pub fn add_approval(&self, id: u32, approval: Approval) -> Result<bool> {
        let mut list = self.load_approvals(id)?;
        if list
            .iter()
            .any(|a| a.matches(&approval.tool, &approval.target))
        {
            return Ok(false);
        }
        list.push(approval);
        self.write_approvals(id, &list)?;
        Ok(true)
    }

    pub fn is_approved(&self, id: u32, tool: &str, target: &str) -> Result<bool> {
        Ok(self
            .load_approvals(id)?
            .iter()
            .any(|a| a.matches(tool, target)))
    }

    // ---- resume context and workspace references --------------------------

    /// Record that the session was opened from `cwd` (resume context).
    pub fn touch_open(&self, id: u32, cwd: &Path) -> Result<SessionMeta> {
        let mut meta = self.load_meta(id)?;
        let cwd_canon = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        meta.last_cwd = Some(cwd_canon.display().to_string());
        meta.last_opened_at = Some(now_unix());
        meta.updated_at = now_unix();
        self.write_meta(&meta)?;
        Ok(meta)
    }

    /// Record a task workspace path with the session (stored relative to the
    /// harness root when possible, e.g. `workspaces/1/task-1`).
    pub fn record_workspace(&self, id: u32, task_dir: &Path) -> Result<()> {
        let mut meta = self.load_meta(id)?;
        let rel = task_dir
            .strip_prefix(&self.paths.root)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| task_dir.display().to_string());
        if !meta.workspaces.iter().any(|w| w == &rel) {
            meta.workspaces.push(rel);
            self.write_meta(&meta)?;
        }
        Ok(())
    }

    /// Drop a workspace reference from the session record (after cleanup).
    pub fn forget_workspace(&self, id: u32, task_dir: &Path) -> Result<()> {
        let mut meta = self.load_meta(id)?;
        let rel = task_dir
            .strip_prefix(&self.paths.root)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| task_dir.display().to_string());
        let before = meta.workspaces.len();
        meta.workspaces.retain(|w| w != &rel);
        if meta.workspaces.len() != before {
            self.write_meta(&meta)?;
        }
        Ok(())
    }

    /// Store the baseline record (JSON) with the session metadata.
    pub fn set_baseline(&self, id: u32, baseline: Json) -> Result<()> {
        let mut meta = self.load_meta(id)?;
        meta.baseline = Some(baseline);
        self.write_meta(&meta)?;
        Ok(())
    }
}

/// Recursively redact every string in a JSON tree.
pub fn redact_json(v: &Json, r: &Redactor) -> Json {
    match v {
        Json::Str(s) => Json::Str(r.redact(s)),
        Json::Arr(items) => Json::Arr(items.iter().map(|x| redact_json(x, r)).collect()),
        Json::Obj(pairs) => Json::Obj(
            pairs
                .iter()
                .map(|(k, val)| (r.redact(k), redact_json(val, r)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Ensure the session's workspace directory exists: `~/.harness/workspaces/<id>/`.
pub fn session_workspaces_path(paths: &HarnessPaths, session: u32) -> PathBuf {
    paths.session_workspaces_dir(session)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::init_layout;

    fn store(tag: &str) -> (SessionStore, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "harness-session-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let paths = HarnessPaths::at(&root);
        init_layout(&paths).unwrap();
        let mut r = Redactor::new();
        r.add("topsecret-value-123");
        (SessionStore::new(paths, r), root)
    }

    fn project(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "harness-proj-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn create_numbers_sequentially() {
        let (st, root) = store("seq");
        let proj = project("seq");
        let m1 = st.create(&proj, PermissionMode::Ask).unwrap();
        let m2 = st.create(&proj, PermissionMode::Ask).unwrap();
        let m3 = st.create(&proj, PermissionMode::Ask).unwrap();
        assert_eq!((m1.id, m2.id, m3.id), (1, 2, 3));
        // Next id is max(existing)+1: deleting the newest directory frees its id.
        fs::remove_dir_all(st.paths.session_dir(3)).unwrap();
        assert_eq!(st.next_id().unwrap(), 3);
        // Deleting an older one keeps counting from the newest.
        fs::remove_dir_all(st.paths.session_dir(1)).unwrap();
        assert_eq!(st.next_id().unwrap(), 3);
        fs::remove_dir_all(&root).ok();
        fs::remove_dir_all(&proj).ok();
    }

    #[test]
    fn create_and_resume_meta() {
        let (st, root) = store("meta");
        let proj = project("meta");
        let m1 = st.create(&proj, PermissionMode::Ask).unwrap();
        assert_eq!(m1.id, 1);
        let m2 = st.create(&proj, PermissionMode::NonDestructive).unwrap();
        assert_eq!(m2.id, 2);
        assert_eq!(st.next_id().unwrap(), 3);
        assert_eq!(st.list_ids().unwrap(), vec![1, 2]);

        let loaded = st.load_meta(1).unwrap();
        assert_eq!(loaded.project_root, fs::canonicalize(&proj).unwrap().display().to_string());
        assert_eq!(loaded.mode, PermissionMode::Ask);
        assert_eq!(loaded.status, "active");

        // session-local overrides round-trip
        let mut meta = st.load_meta(2).unwrap();
        meta.mode = PermissionMode::Auto;
        meta.overrides.push(Override {
            key: "agent.coder.model".into(),
            value: "krave-coder:latest".into(),
        });
        meta.models.push(("coder".into(), "explore:latest".into()));
        meta.workspaces.push("workspaces/2/task-1".into());
        meta.status = "partial".into();
        st.write_meta(&meta).unwrap();
        let again = st.load_meta(2).unwrap();
        assert_eq!(again.mode, PermissionMode::Auto);
        assert_eq!(again.overrides.len(), 1);
        assert_eq!(again.overrides[0].value, "krave-coder:latest");
        assert_eq!(again.models, vec![("coder".to_string(), "explore:latest".to_string())]);
        assert_eq!(again.workspaces, vec!["workspaces/2/task-1".to_string()]);
        assert_eq!(again.status, "partial");

        // Session 1 untouched by session 2's overrides (no leakage).
        let s1 = st.load_meta(1).unwrap();
        assert_eq!(s1.mode, PermissionMode::Ask);
        assert!(s1.overrides.is_empty());

        fs::remove_dir_all(&root).ok();
        fs::remove_dir_all(&proj).ok();
    }

    #[test]
    fn missing_session_errors_clearly() {
        let (st, root) = store("missing");
        let e = st.load_meta(42).unwrap_err().to_string();
        assert!(e.contains("session 42 does not exist"), "{e}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn events_are_redacted_and_append_only() {
        let (st, root) = store("events");
        let proj = project("events");
        let m = st.create(&proj, PermissionMode::Ask).unwrap();
        st.append_event(
            m.id,
            "model_call",
            Json::obj(vec![
                ("role", Json::str("coder")),
                ("detail", Json::str("sent key topsecret-value-123 to host")),
            ]),
        )
        .unwrap();
        st.append_event(m.id, "status", Json::obj(vec![("text", Json::str("ok"))]))
            .unwrap();
        let raw = fs::read_to_string(st.paths.session_events_file(m.id)).unwrap();
        assert!(!raw.contains("topsecret-value-123"), "secret leaked to event log");
        assert!(raw.contains("[REDACTED]"));
        let evs = st.read_events(m.id).unwrap();
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].get("kind").unwrap().as_str(), Some("model_call"));
        assert_eq!(evs[1].get("kind").unwrap().as_str(), Some("status"));
        assert!(evs[0].get("ts").unwrap().as_u64().unwrap() > 0);
        fs::remove_dir_all(&root).ok();
        fs::remove_dir_all(&proj).ok();
    }

    #[test]
    fn meta_is_redacted_on_write() {
        let (st, root) = store("metared");
        let proj = project("metared");
        let mut m = st.create(&proj, PermissionMode::Ask).unwrap();
        m.note = Some("token topsecret-value-123 was used".into());
        st.write_meta(&m).unwrap();
        let raw = fs::read_to_string(st.paths.session_meta_file(m.id)).unwrap();
        assert!(!raw.contains("topsecret-value-123"));
        assert!(raw.contains("[REDACTED]"));
        fs::remove_dir_all(&root).ok();
        fs::remove_dir_all(&proj).ok();
    }

    #[test]
    fn approvals_are_session_scoped_and_idempotent() {
        let (st, root) = store("approvals");
        let proj = project("approvals");
        let m1 = st.create(&proj, PermissionMode::Ask).unwrap();
        let m2 = st.create(&proj, PermissionMode::Ask).unwrap();

        assert!(!st.is_approved(m1.id, "edit", "src/main.rs").unwrap());
        let added = st
            .add_approval(m1.id, Approval::new("edit", "src/main.rs"))
            .unwrap();
        assert!(added);
        assert!(st.is_approved(m1.id, "edit", "src/main.rs").unwrap());
        // exact-path: no match for other paths or other tools
        assert!(!st.is_approved(m1.id, "edit", "src/lib.rs").unwrap());
        assert!(!st.is_approved(m1.id, "write", "src/main.rs").unwrap());
        // duplicate add is a no-op
        let added_again = st
            .add_approval(m1.id, Approval::new("edit", "src/main.rs"))
            .unwrap();
        assert!(!added_again);
        assert_eq!(st.load_approvals(m1.id).unwrap().len(), 1);

        // other session unaffected
        assert!(!st.is_approved(m2.id, "edit", "src/main.rs").unwrap());
        assert!(st.load_approvals(m2.id).unwrap().is_empty());

        fs::remove_dir_all(&root).ok();
        fs::remove_dir_all(&proj).ok();
    }

    #[test]
    fn redact_json_handles_nested_and_keys() {
        let mut r = Redactor::new();
        r.add("secret-abcdef");
        let v = Json::obj(vec![
            ("a", Json::Arr(vec![Json::str("x secret-abcdef y")])),
            ("secret-abcdef", Json::int(1)),
        ]);
        let out = redact_json(&v, &r);
        let s = out.to_string_compact();
        assert!(!s.contains("secret-abcdef"), "{s}");
        assert!(s.contains("[REDACTED]"));
    }
}
