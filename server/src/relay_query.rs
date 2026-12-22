//! The relay read an agent signs with each request. The command that signs it
//! and the service that sends it both build it here: it has to be the same
//! bytes.

/// Asks for the message that asked `agent`, when it names one, and for the
/// agent's own profile.
pub fn agent_query(agent: &str, message: Option<&str>) -> String {
    let profile = format!(r#"{{"kinds":[0],"authors":["{agent}"],"limit":1}}"#);
    match message {
        Some(id) => format!(r#"[{{"ids":["{id}"],"kinds":[9],"limit":1}},{profile}]"#),
        None => format!("[{profile}]"),
    }
}
