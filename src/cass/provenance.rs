//! Stable identities for cited CASS message ranges, independent of snippets.

use super::{Session, SessionMessage};
use sha2::{Digest, Sha256};

/// Build and replay use the same normalized, filtered view. Never hash a
/// rendered excerpt or the whole export: an unrelated appended turn must not
/// invalidate existing citations. Original message positions are retained.
pub(crate) fn evidence_view(session: &Session) -> Session {
    super::mining::with_secrets_redacted(&super::mining::without_tainted_messages(session, false))
}

pub(crate) fn range_hash(session: &Session, range: (u32, u32)) -> Option<String> {
    let messages = session.messages.get(range.0 as usize..=range.1 as usize)?;
    message_hash(messages)
}

/// The input is taken from a filtered build snapshot or an evidence_view.
/// Keep roles, positions, ordered calls, structured arguments and error flags.
pub(crate) fn message_hash(messages: &[SessionMessage]) -> Option<String> {
    if !messages.iter().any(|message| {
        !message.content.trim().is_empty()
            || !message.tool_calls.is_empty()
            || !message.tool_results.is_empty()
    }) {
        return None;
    }
    let mut hash = Sha256::new();
    hash.update(b"ms:cass:messages:v1\0");
    for message in messages {
        let mut value = serde_json::to_value(message).ok()?;
        value.sort_all_objects();
        // JSON escapes embedded NULs. The separator keeps records unambiguous.
        hash.update(serde_json::to_vec(&value).ok()?);
        hash.update([0]);
    }
    Some(hex::encode(hash.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(text: &str) -> Session {
        let session =
            super::super::client::session_from_export("work.jsonl", text.as_bytes()).unwrap();
        evidence_view(&session)
    }

    #[test]
    fn identity_covers_tool_arguments_and_roles_but_not_uncited_turns() {
        let session = snapshot(
            r#"[{"role":"assistant","tool_calls":[{"name":"Bash","id":"a","arguments":{"command":"cargo test","cwd":"pkg"}}]}]"#,
        );
        let hash = range_hash(&session, (0, 0)).unwrap();
        let mut extended = snapshot(
            r#"[{"role":"assistant","tool_calls":[{"id":"a","name":"Bash","arguments":{"cwd":"pkg","command":"cargo test"}}]},{"role":"user","content":"another task"}]"#,
        );
        assert_eq!(range_hash(&extended, (0, 0)).unwrap(), hash);
        assert_ne!(range_hash(&extended, (0, 1)).unwrap(), hash);
        extended.messages[0].role = "user".into();
        assert_ne!(range_hash(&extended, (0, 0)).unwrap(), hash);
        extended.messages[0].role = "assistant".into();
        extended.messages[0].tool_calls[0].arguments["command"] = "cargo check".into();
        assert_ne!(range_hash(&extended, (0, 0)).unwrap(), hash);
        assert_eq!(range_hash(&extended, (0, 2)), None);
    }

    #[test]
    fn a_result_changing_from_success_to_failure_changes_the_citation() {
        let mut session = snapshot(
            r#"[{"role":"tool","tool_results":[{"tool_call_id":"a","content":"finished","is_error":false}]}]"#,
        );
        let hash = range_hash(&session, (0, 0)).unwrap();
        session.messages[0].tool_results[0].is_error = true;
        assert_ne!(range_hash(&session, (0, 0)).unwrap(), hash);
        session.messages[0].tool_results.clear();
        assert_eq!(range_hash(&session, (0, 0)), None);
    }
}
