//! Antigravity CLI (agy).

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::{
    AgentVersion, Backend, Candidate, Garbage, Inject, Launch, Mark, Message, NameIndex, Span, Spawn,
    program,
};
use crate::poll::{AccountStatus, CredentialsFp, State};
use crate::usage::Usage;

const PROGRAM: &str = "agy";
pub(crate) const STATUS_COMMAND: &str = "antigravity-status";
const EXE_ENV: &str = "CCDESK_AGY_EXE";
const TRANSCRIPT: &str = ".system_generated/logs/transcript.jsonl";

pub(crate) struct Antigravity;

impl Backend for Antigravity {
    fn command(&self, cwd: &str, launch: Launch<'_>, inject: Option<&Inject>) -> Spawn {
        let mut cmd = program(PROGRAM);
        cmd.cwd(cwd);

        // agy passes the active conversation ID and agent state to title commands.
        // Scope the callback to this process with --settings.
        if let Some(inject) = inject {
            let executable = if cfg!(windows) {
                // agy escapes literal quotes when invoking cmd /c. Expand the quotes
                // from the environment inside cmd so paths with spaces stay intact.
                let path = inject.exe.replace('/', "\\");
                cmd.env(EXE_ENV, format!("\"{path}\""));
                format!("if defined {EXE_ENV} %{EXE_ENV}%")
            } else {
                cmd.env(EXE_ENV, inject.exe);
                format!("\"${EXE_ENV}\"")
            };
            let settings = json!({
                "title": {
                    "type": "command",
                    "command": format!("{executable} {STATUS_COMMAND}"),
                    "enabled": true,
                }
            });
            cmd.arg("--settings");
            cmd.arg(settings.to_string());
        }

        let conversation = match launch {
            Launch::New { prompt } => {
                if !prompt.is_empty() {
                    cmd.args(["--prompt-interactive", prompt]);
                }
                None
            }
            Launch::Resume { id } => {
                cmd.args(["--conversation", id]);
                Some(id.to_owned())
            }
            // With no verified ID the user can open /resume in the agy pane.
            Launch::Pick => None,
        };
        Spawn { cmd, conversation }
    }

    fn record_states(&self) -> &'static [Mark] {
        &[]
    }

    fn record_time(&self, _value: &Value) -> Option<u64> {
        None
    }

    fn version(&self) -> AgentVersion {
        let current = crate::poll::out(PROGRAM, &["--version"])
            .map(|version| version.trim().to_owned())
            .unwrap_or_default();
        AgentVersion {
            current,
            latest: None,
        }
    }

    fn update_argv(&self) -> (&'static str, &'static [&'static str]) {
        (PROGRAM, &["update"])
    }

    fn garbage(&self) -> Vec<Garbage> {
        Vec::new()
    }

    fn usage(&self) -> Usage {
        Usage::Unavailable
    }

    fn account(&self) -> AccountStatus {
        AccountStatus::Unknown
    }

    fn auth_fingerprint(&self) -> CredentialsFp {
        None
    }

    fn transcript_root(&self) -> Option<PathBuf> {
        Some(ccdesk::home()?.join(".gemini/antigravity-cli/brain"))
    }

    fn transcript_in(&self, root: &Path, conversation: &str, _cwd: &str) -> Option<PathBuf> {
        let path = root.join(transcript_suffix(conversation)?);
        path.is_file().then_some(path)
    }

    fn transcript_matches(&self, path: &Path, conversation: &str) -> bool {
        transcript_suffix(conversation).is_some_and(|suffix| path.ends_with(suffix))
    }

    fn resume_cwd(&self, cwd: &str, _transcript: Option<&Path>) -> Option<String> {
        // agy resolves the saved conversation and its project from the ID.
        Path::new(cwd).is_dir().then(|| cwd.to_owned())
    }

    fn title_records(&self) -> &'static [Candidate] {
        &[Candidate {
            marker: "USER_INPUT",
            text: user_prompt,
            span: Span::Head,
        }]
    }

    fn name_index(&self) -> Option<NameIndex> {
        None
    }

    fn message(&self, value: &Value) -> Option<Message> {
        let (from_user, text) = match value["type"].as_str()? {
            "USER_INPUT" => (true, user_prompt(value)?),
            "PLANNER_RESPONSE" if value["source"] == "MODEL" => (false, message_text(value)?),
            _ => return None,
        };
        Some(Message { from_user, text: text.to_owned() })
    }
}

fn transcript_suffix(conversation: &str) -> Option<PathBuf> {
    uuid::Uuid::parse_str(conversation).ok()?;
    Some(Path::new(conversation).join(TRANSCRIPT))
}

fn user_prompt(value: &Value) -> Option<&str> {
    if value["type"] != "USER_INPUT" || value["source"] != "USER_EXPLICIT" {
        return None;
    }
    let text = message_text(value)?;
    // agy may wrap the prompt with workspace context before storing it.
    let prompt = text
        .strip_prefix("<USER_REQUEST>\n")
        .and_then(|body| body.rsplit_once("\n</USER_REQUEST>\n<ADDITIONAL_METADATA>"))
        .map_or(text, |(prompt, _)| prompt);
    (!prompt.trim().is_empty()).then_some(prompt)
}

fn message_text(value: &Value) -> Option<&str> {
    let text = value["content"].as_str()?;
    (!text.trim().is_empty()).then_some(text)
}

/// The documented title callback sends a snapshot, including when no conversation is open.
pub(crate) fn status(value: &Value) -> Option<(State, Option<String>)> {
    let state = if value["tool_confirmation_pending"].as_bool() == Some(true) {
        State::Waiting
    } else {
        match value["agent_state"].as_str()? {
            "working" | "tool_use" | "initializing" => State::Working,
            "reviewing" | "authenticating" => State::Waiting,
            "idle" | "error" => State::Idle,
            _ => return None,
        }
    };
    let conversation = value["conversation_id"]
        .as_str()
        .filter(|id| uuid::Uuid::parse_str(id).is_ok())
        .map(str::to_owned);
    Some((state, conversation))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agy_mints_new_ids_and_resumes_by_conversation_id() {
        let prompt = "preserve \"quotes\" and spaces";
        let spawned = Antigravity.command(".", Launch::New { prompt }, None);
        assert_eq!(
            &spawned.cmd.get_argv()[1..],
            ["--prompt-interactive", prompt]
        );
        assert_eq!(spawned.conversation, None);

        let spawned = Antigravity.command(".", Launch::Resume { id: "conversation" }, None);
        assert_eq!(
            &spawned.cmd.get_argv()[1..],
            ["--conversation", "conversation"]
        );
        assert_eq!(spawned.conversation.as_deref(), Some("conversation"));
    }

    #[test]
    fn confirmation_takes_priority_over_the_reported_agent_state() {
        let id = "ec33ebf9-0cba-4100-8142-c61503f6c587";
        assert_eq!(
            status(&json!({
                "agent_state": "tool_use",
                "tool_confirmation_pending": true,
                "conversation_id": id,
            })),
            Some((State::Waiting, Some(id.to_owned())))
        );
        assert_eq!(
            status(&json!({"agent_state": "idle", "conversation_id": ""})),
            Some((State::Idle, None))
        );
        assert_eq!(
            status(&json!({"agent_state": "unknown", "conversation_id": id})),
            None
        );
    }

    #[test]
    fn transcript_paths_and_messages_belong_to_the_active_conversation() {
        let id = "ec33ebf9-0cba-4100-8142-c61503f6c587";
        let path = Path::new("brain").join(id).join(TRANSCRIPT);
        assert!(Antigravity.transcript_matches(&path, id));
        assert!(!Antigravity.transcript_matches(&path, "f808cfbf-5580-47e9-a2a3-3359971070da"));
        assert!(transcript_suffix("../other").is_none());

        let prompt = json!({"type": "USER_INPUT", "source": "USER_EXPLICIT", "content": "Hello"});
        let answer = json!({"type": "PLANNER_RESPONSE", "source": "MODEL", "content": "Hi"});
        assert_eq!(user_prompt(&prompt), Some("Hello"));
        assert_eq!(Antigravity.message(&prompt).unwrap().speaker(), "user");
        assert_eq!(Antigravity.message(&answer).unwrap().speaker(), "agent");
        assert!(Antigravity.message(&json!({"type": "PLANNER_RESPONSE", "tool_calls": []})).is_none());

        let wrapped = json!({
            "type": "USER_INPUT",
            "source": "USER_EXPLICIT",
            "content": "<USER_REQUEST>\nHello\n</USER_REQUEST>\n<ADDITIONAL_METADATA>workspace context</ADDITIONAL_METADATA>",
        });
        assert_eq!(user_prompt(&wrapped), Some("Hello"));
        assert_eq!(Antigravity.message(&wrapped).unwrap().text, "Hello");
    }
}
