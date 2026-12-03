//! The desired state file of the repository: regent-sdk attributes (Regent,
//! as before), or an Ansible role stack run from the local clone.
//!
//! ```yaml
//! !Ansible
//! Path: ansible            # folder holding roles/ and requirements.yml (default: the repository's root)
//! Stack:
//!   - Role: baseline
//!     Vars: { ntp_servers: [ntp1.example.com] }
//!   - Role: nginx
//! ```

use regent_sdk::DesiredState;
use regent_sdk::engine::EngineState;
use regent_sdk::engine::ansible::{AnsibleLayer, AnsibleSource, AnsibleState};
use serde::{Deserialize, Serialize};

/// An Ansible state file: roles in run order, vars merged last wins.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
pub struct AnsibleFile {
    pub stack: Vec<AnsibleLayer>,
    /// Folder of the repository holding `roles/` and `requirements.yml`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone)]
pub enum RepoState {
    Embedded(DesiredState),
    Ansible(AnsibleFile),
}

impl RepoState {
    pub fn parse(text: &str) -> Result<Self, String> {
        let value: yaml_serde::Value = yaml_serde::from_str(text).map_err(|e| e.to_string())?;
        let ansible = match value {
            yaml_serde::Value::Tagged(tagged) if tagged.tag == "Ansible" => Some(tagged.value),
            yaml_serde::Value::Mapping(ref mapping)
                if mapping.len() == 1 && mapping.contains_key("Ansible") =>
            {
                mapping.get("Ansible").cloned()
            }
            _ => None,
        };
        match ansible {
            Some(inner) => {
                let file: AnsibleFile =
                    yaml_serde::from_value(inner).map_err(|e| format!("Ansible state: {e}"))?;
                if file.stack.is_empty() {
                    return Err("Ansible state: `Stack` lists no role".to_string());
                }
                Ok(RepoState::Ansible(file))
            }
            None => DesiredState::from_raw_yaml(text)
                .map(RepoState::Embedded)
                .map_err(|e| format!("{e:?}")),
        }
    }

    /// What the task runs: an Ansible state takes its roles from the local
    /// clone at `revision` (regent-sdk mirrors that path).
    pub fn engine_state(&self, local_path: &str, revision: Option<&str>) -> Result<EngineState, String> {
        match self {
            RepoState::Embedded(state) => Ok(EngineState::Embedded(state.clone())),
            RepoState::Ansible(file) => {
                let revision = revision.ok_or("the local clone has no commit to run")?;
                let repo = std::fs::canonicalize(local_path)
                    .map_err(|e| format!("{local_path}: {e}"))?
                    .to_string_lossy()
                    .to_string();
                Ok(EngineState::Ansible(AnsibleState {
                    source: AnsibleSource {
                        repo,
                        revision: revision.to_string(),
                        path: file.path.clone(),
                        credentials: None,
                    },
                    stack: file.stack.clone(),
                }))
            }
        }
    }

    /// Its serde JSON, as reported to regency (D28).
    pub fn to_json(&self) -> Option<String> {
        match self {
            RepoState::Embedded(state) => serde_json::to_string(state).ok(),
            RepoState::Ansible(file) => serde_json::to_string(&serde_json::json!({ "Ansible": file })).ok(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regent_or_ansible() {
        let regent = RepoState::parse("Attributes: []\n").unwrap();
        assert!(matches!(regent, RepoState::Embedded(_)));
        let tagged = "!Ansible\nPath: ansible\nStack:\n  - Role: nginx\n    Vars: { port: 8080 }\n";
        let RepoState::Ansible(file) = RepoState::parse(tagged).unwrap() else {
            panic!("not Ansible");
        };
        assert_eq!(file.stack[0].role, "nginx");
        assert_eq!(file.path.as_deref(), Some("ansible"));
        assert!(RepoState::parse("Ansible:\n  Stack:\n    - Role: a\n").is_ok());
        assert!(RepoState::parse("!Ansible\nStack: []\n").is_err());
        assert!(RepoState::parse("!Ansible\nStack:\n  - Role: a\nSource: x\n").is_err());
    }

    #[test]
    fn ansible_runs_from_the_local_clone() {
        let dir = std::env::temp_dir();
        let state = RepoState::parse("!Ansible\nStack:\n  - Role: a\n").unwrap();
        let EngineState::Ansible(run) = state
            .engine_state(dir.to_str().unwrap(), Some("0123456789abcdef0123456789abcdef01234567"))
            .unwrap()
        else {
            panic!("not Ansible");
        };
        assert_eq!(run.source.repo, std::fs::canonicalize(&dir).unwrap().to_string_lossy());
        assert!(run.source.credentials.is_none());
        assert!(state.engine_state(dir.to_str().unwrap(), None).is_err());
        assert!(state.to_json().unwrap().starts_with(r#"{"Ansible":"#));
    }
}
