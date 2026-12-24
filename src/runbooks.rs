//! Runbooks (regent-sdk 0.33.0, D63): read from the repository's runbooks
//! folder, and the remediation counts of `RemediationLimit`, kept in
//! `remediations.json` of regops' state directory between passes.
//!
//! regops plays no runner's part: a `From: Runner` runbook is refused (the
//! attribute naming it stays non-compliant, its reason in the report).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use regent_sdk::Runbook;
use regent_sdk::runbook::RemediationHistory;
use tracing::warn;

/// The runbooks of `dir` (`*.yaml`, `*.yml`; scripts and the files they
/// include relative to `scripts`, or to each runbook without it); none when
/// `dir` does not exist.
pub fn load(dir: &Path, scripts: Option<&Path>) -> Result<Vec<Runbook>, String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .is_some_and(|ext| ext == "yaml" || ext == "yml")
        })
        .collect();
    files.sort();
    let mut runbooks: Vec<Runbook> = Vec::new();
    for file in files {
        let runbook = read(&file, scripts).map_err(|e| format!("{}: {e}", file.display()))?;
        runbook
            .check()
            .map_err(|e| format!("{}: {e}", file.display()))?;
        if runbooks.iter().any(|known| known.name == runbook.name) {
            return Err(format!(
                "{}: a runbook named {} is defined twice",
                file.display(),
                runbook.name
            ));
        }
        runbooks.push(runbook);
    }
    Ok(runbooks)
}

fn read(file: &Path, scripts: Option<&Path>) -> Result<Runbook, String> {
    let Some(scripts) = scripts else {
        return Runbook::from_file(file).map_err(|e| e.to_string());
    };
    let raw = std::fs::read_to_string(file).map_err(|e| e.to_string())?;
    let mut runbook = Runbook::from_yaml(&raw).map_err(|e| e.to_string())?;
    runbook.load_files(scripts).map_err(|e| e.to_string())?;
    Ok(runbook)
}

/// Serializes the read-modify-write of the counts file (tasks run in
/// parallel).
static COUNTS: Mutex<()> = Mutex::new(());

/// Remediation counts per desired state: `git` for the repository's, the
/// assignment for regency's.
pub struct Counts {
    path: PathBuf,
}

type Stored = BTreeMap<String, RemediationHistory>;

impl Counts {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn in_state_dir() -> Self {
        Self::new(crate::common::state_dir().join("remediations.json"))
    }

    fn read(&self) -> Stored {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
                warn!(path = %self.path.display(), error = %e, "Remediation counts unreadable, starting from none");
                Stored::new()
            }),
            Err(_) => Stored::new(),
        }
    }

    pub fn get(&self, key: &str) -> RemediationHistory {
        let _guard = COUNTS.lock().expect("counts lock");
        self.read().remove(key).unwrap_or_default()
    }

    pub fn keep(&self, key: &str, history: &RemediationHistory) -> Result<(), String> {
        let _guard = COUNTS.lock().expect("counts lock");
        let mut stored = self.read();
        if history.is_empty() {
            stored.remove(key);
        } else {
            stored.insert(key.to_string(), history.clone());
        }
        let text = serde_json::to_string_pretty(&stored).map_err(|e| e.to_string())?;
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let temp = self.path.with_extension("json.tmp");
        std::fs::write(&temp, text).map_err(|e| format!("{}: {e}", temp.display()))?;
        std::fs::rename(&temp, &self.path).map_err(|e| format!("{}: {e}", self.path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("regops-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn runbooks_come_from_the_folder() {
        let dir = temp("runbooks");
        assert!(load(&dir.join("absent"), None).unwrap().is_empty());
        let restart = |include: &str| {
            format!(
                "Name: restart\nFrom: Host\nActions:\n  - Detail: !Script {{ Interpreter: Sh, Entrypoint: restart.sh, Include: ['{include}'] }}\n"
            )
        };
        std::fs::create_dir_all(dir.join("lib")).unwrap();
        std::fs::write(dir.join("restart.sh"), ". lib/common.sh\n").unwrap();
        std::fs::write(dir.join("lib/common.sh"), "true\n").unwrap();
        std::fs::write(dir.join("restart.yaml"), restart("libs/**")).unwrap();
        assert!(load(&dir, None).unwrap_err().contains("libs/**"));
        std::fs::write(dir.join("restart.yaml"), restart("lib/**")).unwrap();
        std::fs::write(dir.join("notes.txt"), "not a runbook").unwrap();
        let runbooks = load(&dir, None).unwrap();
        assert_eq!(runbooks.len(), 1);
        assert_eq!(runbooks[0].name, "restart");
        assert!(runbooks[0].is_resolved());
        std::fs::write(
            dir.join("twice.yml"),
            "Name: restart\nFrom: Host\nActions:\n  - Detail: !Command { Cmd: 'true' }\n",
        )
        .unwrap();
        assert!(load(&dir, None).unwrap_err().contains("defined twice"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scripts_can_live_elsewhere_in_the_repository() {
        let dir = temp("scripts");
        for folder in ["runbooks", "tools/lib", ".git"] {
            std::fs::create_dir_all(dir.join(folder)).unwrap();
        }
        std::fs::write(dir.join("tools/purge.sh"), "true\n").unwrap();
        std::fs::write(dir.join("tools/lib/common.sh"), "true\n").unwrap();
        std::fs::write(dir.join(".git/hook.sh"), "true\n").unwrap();
        std::fs::write(
            dir.join("runbooks/purge.yaml"),
            "Name: purge\nFrom: Host\nActions:\n  - Detail: !Script { Interpreter: Sh, Entrypoint: tools/purge.sh, Include: ['**/*.sh'] }\n",
        )
        .unwrap();
        let runbooks = load(&dir.join("runbooks"), Some(&dir)).unwrap();
        let files: Vec<&String> = runbooks[0]
            .scripts()
            .flat_map(|script| script.files.keys())
            .collect();
        assert_eq!(files, ["tools/lib/common.sh", "tools/purge.sh"]);
        assert!(load(&dir.join("runbooks"), None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn counts_survive_between_passes() {
        let dir = temp("counts");
        let counts = Counts::new(dir.join("remediations.json"));
        assert!(counts.get("git").is_empty());
        let mut history = RemediationHistory::new();
        history.failed("app answers", chrono::Utc::now());
        counts.keep("git", &history).unwrap();
        counts
            .keep("web/baseline", &RemediationHistory::new())
            .unwrap();
        assert_eq!(counts.get("git"), history);
        assert!(counts.get("web/baseline").is_empty());
        counts.keep("git", &RemediationHistory::new()).unwrap();
        assert!(counts.get("git").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
