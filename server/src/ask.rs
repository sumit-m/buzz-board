//! What lets an agent use a board: a message its owner signed, naming the
//! agent, as the relay still has it. The agent passes only the message's id;
//! whose board it is comes from who signed it, so no agent can say so itself.

use std::time::Duration;

use nostr::{Event, JsonUtil, Timestamp};
use serde_json::Value;

/// How far ahead of this server's clock a message may be dated.
const CLOCK_SKEW: u64 = 2 * 60;
const MESSAGE: u16 = 9;
const PROFILE: u16 = 0;
/// The core's limit on an agent's name.
const MAX_NAME: usize = 32;

/// The message that asked an agent, and where.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ask {
    pub owner: String,
    pub message: String,
    pub channel: String,
    /// The first message of the thread it is in.
    pub thread: Option<String>,
    /// Whether it is recent enough to let the agent use the whole board.
    pub fresh: bool,
}

/// The agent behind a request.
pub struct Caller {
    /// Its public key, which is also the key of its claims.
    pub key: String,
    /// Its name in the core's form.
    pub name: String,
    /// Or why it has none, in words for the agent.
    pub ask: Result<Ask, String>,
}

impl Caller {
    pub fn new(key: String, message: Option<&str>, answer: &[Value], ask_for: Duration) -> Self {
        let events: Vec<Event> = answer.iter().filter_map(|event| Event::from_json(event.to_string()).ok()).collect();
        let name = events
            .iter()
            .find(|event| event.kind.as_u16() == PROFILE && event.pubkey.to_hex() == key)
            .and_then(|profile| serde_json::from_str::<Value>(&profile.content).ok())
            .and_then(|profile| {
                ["display_name", "name"].iter().find_map(|field| stored_name(profile[*field].as_str()?))
            })
            .unwrap_or_else(|| format!("agent-{}", &key[..8]));
        let ask = match message {
            Some(id) => ask_in(&events, id, &key, Timestamp::now().as_secs(), ask_for),
            None => Err("Pass --message with the id of the message that asked you.".into()),
        };
        Self { key, name, ask }
    }

    /// The ask, when it still lets the agent use the whole board.
    pub fn fresh(&self) -> Result<&Ask, String> {
        match &self.ask {
            Ok(ask) if ask.fresh => Ok(ask),
            Ok(_) => Err("That message is too old to use the board with. Ask its author to ask you again, and pass \
                          the new message's id."
                .into()),
            Err(why) => Err(why.clone()),
        }
    }
}

fn ask_in(events: &[Event], id: &str, agent: &str, now: u64, ask_for: Duration) -> Result<Ask, String> {
    let message = events
        .iter()
        .find(|event| event.kind.as_u16() == MESSAGE && event.id.to_hex() == id)
        .filter(|event| event.verify().is_ok())
        .ok_or("No such message where you can read: it was deleted, or it isn't a chat message.")?;
    let tags: Vec<&[String]> = message.tags.iter().map(|tag| tag.as_slice()).collect();
    let value = |name: &str| tags.iter().find(|tag| tag[0] == name).and_then(|tag| tag.get(1)).cloned();
    if !tags.iter().any(|tag| tag[0] == "p" && tag.get(1).is_some_and(|key| key == agent)) {
        return Err("That message doesn't mention you, so it doesn't let you use its author's board.".into());
    }
    let reply = |marker: &str| {
        tags.iter()
            .find(|tag| tag[0] == "e" && tag.get(3).is_some_and(|found| found == marker))
            .and_then(|tag| tag.get(1))
            .cloned()
    };
    let sent = message.created_at.as_secs();
    if sent > now + CLOCK_SKEW {
        return Err("That message is dated in the future.".into());
    }
    Ok(Ask {
        owner: message.pubkey.to_hex(),
        message: id.to_string(),
        channel: value("h").ok_or("That message is in no conversation.")?,
        thread: reply("root").or_else(|| reply("reply")),
        fresh: now.saturating_sub(sent) <= ask_for.as_secs(),
    })
}

/// `Opus 5.5` as `opus-5.5`: the core takes lowercase names without spaces.
fn stored_name(name: &str) -> Option<String> {
    let mut stored = String::new();
    for letter in name.trim().to_lowercase().chars() {
        let kept = letter.is_ascii_alphanumeric() || matches!(letter, '.' | '_');
        if kept {
            stored.push(letter);
        } else if !stored.is_empty() && !stored.ends_with('-') {
            stored.push('-');
        }
    }
    stored.truncate(MAX_NAME);
    let stored = stored.trim_matches('-');
    (!stored.is_empty()).then(|| stored.to_string())
}

#[cfg(test)]
mod tests {
    use nostr::{EventBuilder, Keys, Kind, Tag};

    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    fn message(owner: &Keys, kind: u16, age: i64, tags: &[&[&str]]) -> Event {
        let at = Timestamp::from(Timestamp::now().as_secs().saturating_add_signed(-age));
        let tags = tags.iter().map(|tag| Tag::parse(tag.iter().copied()).unwrap());
        EventBuilder::new(Kind::from(kind), "do it").tags(tags).custom_created_at(at).sign_with_keys(owner).unwrap()
    }

    fn read(event: &Event, agent: &Keys) -> Result<Ask, String> {
        let now = Timestamp::now().as_secs();
        ask_in(std::slice::from_ref(event), &event.id.to_hex(), &agent.public_key().to_hex(), now, HOUR)
    }

    #[test]
    fn only_a_recent_message_naming_the_agent_asks_it() {
        let (owner, agent, other) = (Keys::generate(), Keys::generate(), Keys::generate());
        let (key, others) = (agent.public_key().to_hex(), other.public_key().to_hex());
        let to = |key: &str, kind, age| message(&owner, kind, age, &[&["h", "c1"], &["p", key]]);

        let ask = read(&to(&key, 9, 60), &agent).unwrap();
        assert_eq!((ask.owner, ask.channel, ask.fresh), (owner.public_key().to_hex(), "c1".into(), true));
        assert!(!read(&to(&key, 9, 3700), &agent).unwrap().fresh);

        assert!(read(&to(&others, 9, 60), &agent).is_err());
        assert!(read(&message(&owner, 9, 60, &[&["h", "c1"]]), &agent).is_err());
        assert!(read(&to(&key, 7, 60), &agent).is_err());
        assert!(read(&to(&key, 9, -600), &agent).is_err());

        let mut forged = to(&key, 9, 60);
        forged.pubkey = other.public_key();
        assert!(read(&forged, &agent).is_err());
        let asked = to(&key, 9, 60);
        let another = "0".repeat(64);
        assert!(ask_in(&[asked], &another, &key, Timestamp::now().as_secs(), HOUR).is_err());
    }

    #[test]
    fn an_agents_name_fits_the_core() {
        assert_eq!(stored_name(" Opus 5.5 (work) ").as_deref(), Some("opus-5.5-work"));
        assert_eq!(stored_name("日本"), None);
        assert_eq!(stored_name(&"a".repeat(40)).unwrap().len(), MAX_NAME);
    }
}
