//! The operator's phone, paired with the node's Ghostly profile by a QR code,
//! and talking to the POM's assistant (`crate::assistant`).
//!
//! - **Pairing.** An admin asks for it on the plugin's screen
//!   (`rpc.phone.pair`): the node's profile makes a new chat invite
//!   (`ghostly invite create`), and the screen shows its link as a QR code.
//!   The phone opens it in Ghostly (the web app at app.ghostly.tools, installed
//!   as an app), and once the contact arrived (`chat show`: a name, a live
//!   link or a message) the chat is the phone's. A new pairing removes the
//!   previous chat, and with it the old phone's access.
//! - **Listening.** `ghostly listen --turns --from <the phone's key>` runs as
//!   long as the pairing: only that chat wakes the assistant (Ghostly checks
//!   the allowlist before printing), one `agent.turn` per message, a button
//!   press included. A cursor file keeps the place across restarts.
//! - **Answering.** The assistant reacts 👀, shows what it does in the
//!   "thinking" line and answers quoting the message (`ghostly send --reply
//!   --stdin`, so nothing goes through a shell or `ps`).
//!
//! `<plugin dir>/phone.json` (mode 600) keeps the chat, its invite link while
//! it waits, the phone's key and the owner's language.

use crate::assistant::{Assistant, Job, Outbox};
use crate::chat::Chat;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const LABEL: &str = "POM phone";
const SEND_TIMEOUT: Duration = Duration::from_secs(30);
const QUICK_TIMEOUT: Duration = Duration::from_secs(10);
const CHECK_EVERY: Duration = Duration::from_secs(3);
const LIVE_EVERY: Duration = Duration::from_secs(20);
const SEEN_TURNS: usize = 200;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs() as i64)
}

/// A Ghostly chat id or key as the CLI prints them.
fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

#[derive(Clone, Default, Debug, PartialEq)]
struct Pairing {
    chat: Option<String>,
    /// The invite's link while the phone has not arrived.
    link: Option<String>,
    /// The phone's key, once it arrived.
    peer: Option<String>,
    paired: bool,
    name: Option<String>,
    language: String,
    created_at: i64,
}

impl Pairing {
    fn path(root: &Path) -> PathBuf {
        root.join("phone.json")
    }

    fn load(root: &Path) -> Self {
        let value: Value = fs::read(Self::path(root))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let text = |key: &str| value[key].as_str().map(str::to_owned);
        Self {
            chat: text("chat").filter(|chat| valid_id(chat)),
            link: text("link"),
            peer: text("peer").filter(|peer| valid_id(peer)),
            paired: value["paired"].as_bool() == Some(true),
            name: text("name"),
            language: text("language").unwrap_or_else(|| "en".into()),
            created_at: value["created_at"].as_i64().unwrap_or(0),
        }
    }

    fn store(&self, root: &Path) {
        let _ = fs::create_dir_all(root);
        let path = Self::path(root);
        let partial = path.with_extension("json.partial");
        let body = json!({
            "chat": self.chat,
            "link": self.link,
            "peer": self.peer,
            "paired": self.paired,
            "name": self.name,
            "language": self.language,
            "created_at": self.created_at,
        });
        if fs::write(&partial, body.to_string()).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&partial, fs::Permissions::from_mode(0o600));
            }
            let _ = fs::rename(&partial, &path);
        }
    }
}

/// The contact of a pending invite has arrived.
fn joined(show: &Value) -> bool {
    !show["peerName"].is_null()
        || !show["liveSince"].is_null()
        || show["live"].as_bool() == Some(true)
        || !show["lastMessageAt"].is_null()
}

/// The phone's language: `pt-BR` or `en`.
fn language(value: &str) -> String {
    if value.to_lowercase().starts_with("pt") {
        "pt-BR".into()
    } else {
        "en".into()
    }
}

/// The QR code of `link`, as an SVG document.
pub fn qr_svg(link: &str) -> Option<String> {
    let code = qrcode::QrCode::new(link.as_bytes()).ok()?;
    Some(
        code.render::<qrcode::render::svg::Color>()
            .min_dimensions(256, 256)
            .quiet_zone(true)
            .dark_color(qrcode::render::svg::Color("#000000"))
            .light_color(qrcode::render::svg::Color("#ffffff"))
            .build(),
    )
}

/// One `agent.turn` line of `listen` as the assistant's job, for `chat` only.
pub fn turn_job(event: &Value, chat: &str) -> Option<(String, Job)> {
    if event["type"] != "agent.turn" || event["chat"].as_str() != Some(chat) {
        return None;
    }
    let id = event["id"].as_str()?.to_owned();
    let message_id = event["messageId"]
        .as_str()
        .filter(|id| valid_id(id))?
        .to_owned();
    let untrusted = &event["untrusted"];
    let mut text = untrusted["text"].as_str().unwrap_or_default().to_owned();
    if let Some(file) = untrusted["file"].as_object() {
        let kind = if file.get("voice").and_then(Value::as_bool) == Some(true) {
            "a voice note"
        } else {
            "a file"
        };
        text.push_str(&format!(
            "\n[the person sent {kind}: {} ({}, {} bytes); files are not read here]",
            file.get("name").and_then(Value::as_str).unwrap_or("?"),
            file.get("mime").and_then(Value::as_str).unwrap_or("?"),
            file.get("size").and_then(Value::as_u64).unwrap_or(0),
        ));
    }
    let press = event["press"]["button"].as_str().map(str::to_owned);
    if text.trim().is_empty() && press.is_none() {
        return None;
    }
    Some((
        id,
        Job::Turn {
            message_id,
            text,
            press,
        },
    ))
}

#[derive(Default)]
struct Live {
    creating: bool,
    error: Option<String>,
    live: bool,
    listening: bool,
}

pub struct Phone {
    root: PathBuf,
    chat: Arc<Chat>,
    assistant: Arc<Assistant>,
    pairing: Mutex<Pairing>,
    live: Mutex<Live>,
    listener: Mutex<Option<Child>>,
    seen: Mutex<VecDeque<String>>,
    started: AtomicBool,
    stop: Arc<AtomicBool>,
}

impl Phone {
    pub fn new(root: PathBuf, chat: Arc<Chat>, assistant: Arc<Assistant>) -> Arc<Self> {
        let phone = Arc::new(Self {
            pairing: Mutex::new(Pairing::load(&root)),
            root,
            chat,
            assistant: Arc::clone(&assistant),
            live: Mutex::new(Live::default()),
            listener: Mutex::new(None),
            seen: Mutex::new(VecDeque::new()),
            started: AtomicBool::new(false),
            stop: Arc::new(AtomicBool::new(false)),
        });
        assistant.set_outbox(Arc::clone(&phone) as Arc<dyn Outbox>);
        phone
    }

    /// `host.configure`: the worker starts on the first one.
    pub fn configure(self: &Arc<Self>, request: &Value) {
        self.assistant.configure(request);
        if !self.started.swap(true, Ordering::AcqRel) {
            let phone = Arc::clone(self);
            let _ = thread::Builder::new()
                .name("ghostly-phone".into())
                .spawn(move || phone.run());
        }
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn run(self: Arc<Self>) {
        let mut next_live = Instant::now();
        while !self.stopped() {
            thread::sleep(CHECK_EVERY);
            if !self.chat.online() {
                continue;
            }
            let pairing = lock(&self.pairing).clone();
            let Some(chat) = pairing.chat.clone() else {
                continue;
            };
            if !pairing.paired {
                self.check_arrival(&chat);
                continue;
            }
            if Instant::now() >= next_live {
                next_live = Instant::now() + LIVE_EVERY;
                if let Ok(show) =
                    self.chat
                        .cli_within(&["chat", "show", &chat], None, QUICK_TIMEOUT)
                {
                    lock(&self.live).live = show["live"].as_bool() == Some(true);
                    if let Some(name) = show["peerName"].as_str() {
                        let mut current = lock(&self.pairing);
                        if current.name.as_deref() != Some(name) {
                            current.name = Some(name.to_owned());
                            current.store(&self.root);
                        }
                    }
                }
            }
            self.ensure_listener();
        }
        self.stop_listener();
    }

    /// A pending invite: has the phone arrived?
    fn check_arrival(&self, chat: &str) {
        let Ok(show) = self
            .chat
            .cli_within(&["chat", "show", chat], None, QUICK_TIMEOUT)
        else {
            return;
        };
        if !joined(&show) {
            return;
        }
        let Some(peer) = show["peer"].as_str().filter(|peer| valid_id(peer)) else {
            return;
        };
        let welcome = {
            let mut pairing = lock(&self.pairing);
            if pairing.chat.as_deref() != Some(chat) {
                return;
            }
            pairing.peer = Some(peer.to_owned());
            pairing.paired = true;
            pairing.link = None;
            pairing.name = show["peerName"].as_str().map(str::to_owned);
            pairing.store(&self.root);
            welcome_text(&pairing.language, &self.node_name())
        };
        let _ = fs::remove_file(self.cursor());
        self.assistant.reset();
        let _ = self.send_text(chat, &welcome, None, &[]);
    }

    fn cursor(&self) -> PathBuf {
        self.root.join("phone.cursor")
    }

    fn ensure_listener(self: &Arc<Self>) {
        {
            let mut listener = lock(&self.listener);
            if let Some(child) = listener.as_mut() {
                if matches!(child.try_wait(), Ok(None)) {
                    return;
                }
                *listener = None;
            }
        }
        lock(&self.live).listening = false;
        let (chat, peer) = {
            let pairing = lock(&self.pairing);
            match (&pairing.chat, &pairing.peer, pairing.paired) {
                (Some(chat), Some(peer), true) => (chat.clone(), peer.clone()),
                _ => return,
            }
        };
        let Some(mut command) = self.chat.command() else {
            return;
        };
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root.join("listen.log"));
        let cursor = self.cursor();
        command
            .args(["listen", "--turns", "--from", &peer, "--cursor"])
            .arg(&cursor)
            .stdout(Stdio::piped())
            .stderr(log.map_or_else(|_| Stdio::null(), Stdio::from));
        let Ok(mut child) = command.spawn() else {
            return;
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            return;
        };
        *lock(&self.listener) = Some(child);
        lock(&self.live).listening = true;
        let phone = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("ghostly-phone-listen".into())
            .spawn(move || {
                for line in BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    let Ok(event) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    let Some((id, job)) = turn_job(&event, &chat) else {
                        continue;
                    };
                    {
                        let mut seen = lock(&phone.seen);
                        if seen.contains(&id) {
                            continue;
                        }
                        seen.push_back(id);
                        if seen.len() > SEEN_TURNS {
                            seen.pop_front();
                        }
                    }
                    phone.assistant.submit(job);
                }
            });
    }

    fn stop_listener(&self) {
        if let Some(mut child) = lock(&self.listener).take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        lock(&self.live).listening = false;
    }

    /// `rpc.phone.pair`: a new invite; the previous phone's chat goes.
    pub fn pair(self: &Arc<Self>, owner_language: &str) -> Result<Value, String> {
        if !self.chat.online() {
            return Err("Ghostly is not running on this node yet".into());
        }
        {
            let mut live = lock(&self.live);
            if live.creating {
                return Ok(self.state(true));
            }
            live.creating = true;
            live.error = None;
        }
        let phone = Arc::clone(self);
        let owner_language = language(owner_language);
        let _ = thread::Builder::new()
            .name("ghostly-phone-pair".into())
            .spawn(move || {
                let result = phone.make_invite(&owner_language);
                let mut live = lock(&phone.live);
                live.creating = false;
                live.error = result.err();
            });
        Ok(self.state(true))
    }

    fn make_invite(&self, owner_language: &str) -> Result<(), String> {
        let old = lock(&self.pairing).chat.clone();
        self.forget_chat(old);
        let invite = self.chat.cli_within(
            &["invite", "create", "--label", LABEL],
            None,
            Duration::from_secs(60),
        )?;
        let chat = invite["chat"]
            .as_str()
            .filter(|chat| valid_id(chat))
            .ok_or("ghostly made no chat")?;
        let link = invite["link"]
            .as_str()
            .filter(|link| link.starts_with("https://"))
            .ok_or("ghostly made no invite link")?;
        let pairing = Pairing {
            chat: Some(chat.to_owned()),
            link: Some(link.to_owned()),
            language: owner_language.to_owned(),
            created_at: unix_now(),
            ..Pairing::default()
        };
        pairing.store(&self.root);
        *lock(&self.pairing) = pairing;
        Ok(())
    }

    /// Stops listening and removes the `old` chat from the node's profile.
    fn forget_chat(&self, old: Option<String>) {
        self.stop_listener();
        if let Some(old) = old {
            let _ = self.chat.cli_within(
                &["chat", "remove", &old, "--yes", "--force"],
                None,
                QUICK_TIMEOUT,
            );
        }
        let _ = fs::remove_file(self.cursor());
        let cleared = Pairing::default();
        cleared.store(&self.root);
        *lock(&self.pairing) = cleared;
    }

    /// `rpc.phone.unpair`.
    pub fn unpair(self: &Arc<Self>) -> Result<Value, String> {
        let old = std::mem::take(&mut *lock(&self.pairing)).chat;
        let phone = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("ghostly-phone-unpair".into())
            .spawn(move || {
                phone.forget_chat(old);
                phone.assistant.reset();
            });
        Ok(self.state(true))
    }

    /// `rpc.phone`: what the screen shows. Only an admin sees the invite.
    pub fn state(&self, admin: bool) -> Value {
        let pairing = lock(&self.pairing).clone();
        let live = lock(&self.live);
        let status = if live.creating {
            "creating"
        } else if pairing.paired {
            "paired"
        } else if pairing.chat.is_some() {
            "waiting"
        } else {
            "none"
        };
        let mut state = json!({
            "status": status,
            "admin": admin,
            "name": pairing.name,
            "live": pairing.paired && live.live,
            "listening": live.listening,
            "language": pairing.language,
            "error": live.error,
            "ghostly": self.chat.online(),
            "assistant": self.assistant.status(),
        });
        if admin && status == "waiting" {
            if let Some(link) = &pairing.link {
                state["link"] = json!(link);
                state["qr_svg"] = json!(qr_svg(link));
            }
        }
        state
    }

    fn paired_chat(&self) -> Option<String> {
        let pairing = lock(&self.pairing);
        pairing.paired.then(|| pairing.chat.clone()).flatten()
    }

    fn send_text(
        &self,
        chat: &str,
        text: &str,
        reply_to: Option<&str>,
        extra: &[&str],
    ) -> Result<Value, String> {
        let mut args = vec!["send", chat, "--stdin"];
        if let Some(reply_to) = reply_to.filter(|id| valid_id(id)) {
            args.extend(["--reply", reply_to]);
        }
        args.extend_from_slice(extra);
        self.chat.cli_within(&args, Some(text), SEND_TIMEOUT)
    }

    /// `send_to_phone`: a message from another program of the POM.
    pub fn send_from_tool(&self, text: &str) -> Result<Value, String> {
        let chat = self
            .paired_chat()
            .ok_or("no phone is paired with this node's Ghostly")?;
        let answer = self.chat.cli_within(
            &["send", &chat, "--stdin"],
            Some(text),
            Duration::from_secs(8),
        )?;
        self.assistant.note_sent(text);
        Ok(json!({"status": "sent", "message": answer["messageId"]}))
    }

    /// The models the assistant may use (the node's `/v1/models`).
    pub fn models(&self) -> Result<Vec<String>, String> {
        self.assistant.models()
    }

    pub fn set_model(&self, model: Option<String>) {
        self.assistant.set_model(model);
    }

    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Release);
        self.stop_listener();
        self.assistant.shutdown();
    }
}

fn welcome_text(language: &str, node: &str) -> String {
    if language.starts_with("pt") {
        format!("👋 Pareado com o POM *{node}*. Escreva o que precisa: respondo usando as tools de todos os plugins do POM e aviso aqui quando um trabalho longo terminar.")
    } else {
        format!("👋 Paired with the POM *{node}*. Write what you need: I answer with the tools of every POM plugin and tell you here when long work finishes.")
    }
}

impl Outbox for Phone {
    fn send(&self, text: &str, reply_to: Option<&str>) -> Result<(), String> {
        let chat = self.paired_chat().ok_or("no phone is paired")?;
        match self.send_text(&chat, text, reply_to, &[]) {
            Ok(_) => Ok(()),
            Err(error) => {
                // Ghostly refuses text that looks like a key or a seed: say so instead.
                let notice = if self.language().starts_with("pt") {
                    format!("⚠️ A resposta não pôde ser enviada: {error}")
                } else {
                    format!("⚠️ The answer could not be sent: {error}")
                };
                let _ = self.send_text(&chat, &notice, reply_to, &[]);
                Err(error)
            }
        }
    }

    fn ask(&self, text: &str, reply_to: Option<&str>) -> Result<(), String> {
        let chat = self.paired_chat().ok_or("no phone is paired")?;
        let (yes, no) = if self.language().starts_with("pt") {
            ("yes:Sim", "no:Não")
        } else {
            ("yes:Yes", "no:No")
        };
        self.send_text(
            &chat,
            text,
            reply_to,
            &[
                "--button",
                yes,
                "--button",
                no,
                "--style",
                "yes=primary",
                "--once",
            ],
        )
        .or_else(|_| self.send_text(&chat, text, reply_to, &[]))
        .map(|_| ())
    }

    fn react(&self, message_id: &str, emoji: &str) {
        if let Some(chat) = self.paired_chat() {
            let _ = self
                .chat
                .cli_within(&["react", &chat, message_id, emoji], None, QUICK_TIMEOUT);
        }
    }

    fn typing(&self, status: Option<&str>) {
        let Some(chat) = self.paired_chat() else {
            return;
        };
        let _ = match status {
            Some(status) => self.chat.cli_within(
                &[
                    "typing", &chat, "--kind", "thinking", "--status", status, "--for", "600",
                ],
                None,
                QUICK_TIMEOUT,
            ),
            None => self
                .chat
                .cli_within(&["typing", &chat, "--stop"], None, QUICK_TIMEOUT),
        };
    }

    fn language(&self) -> String {
        lock(&self.pairing).language.clone()
    }

    fn node_name(&self) -> String {
        self.chat.node_name()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_turns_of_the_paired_chat_wake_the_assistant() {
        let event = json!({"seq": 41, "id": "agent.turn:x", "type": "agent.turn", "chat": "abc",
            "messageId": "t_5d0c", "untrusted": {"text": "hello"}});
        let (id, job) = turn_job(&event, "abc").unwrap();
        assert_eq!(id, "agent.turn:x");
        match job {
            Job::Turn {
                message_id,
                text,
                press,
            } => {
                assert_eq!(message_id, "t_5d0c");
                assert_eq!(text, "hello");
                assert!(press.is_none());
            }
            Job::Event(_) => panic!("a turn"),
        }
        assert!(turn_job(&event, "other").is_none());
        let gap = json!({"type": "events.gap", "chat": "abc"});
        assert!(turn_job(&gap, "abc").is_none());
    }

    #[test]
    fn a_press_is_a_turn_with_its_button() {
        let event = json!({"id": "e1", "type": "agent.turn", "chat": "abc", "messageId": "t_1",
            "untrusted": {"text": "Sim"}, "press": {"button": "yes", "label": "Sim"}});
        match turn_job(&event, "abc").unwrap().1 {
            Job::Turn { press, .. } => assert_eq!(press.as_deref(), Some("yes")),
            Job::Event(_) => panic!("a turn"),
        }
    }

    #[test]
    fn a_contact_has_arrived_once_it_shows_itself() {
        assert!(!joined(
            &json!({"peerName": null, "live": false, "liveSince": null, "lastMessageAt": null})
        ));
        assert!(joined(&json!({"peerName": "Ana", "live": false})));
        assert!(joined(&json!({"peerName": null, "live": true})));
    }

    #[test]
    fn the_pairing_survives_a_restart_privately() {
        let root = std::env::temp_dir().join(format!("ghostly-phone-{}", std::process::id()));
        let pairing = Pairing {
            chat: Some("f9a8ohirhb7bsgmi".into()),
            peer: Some("y36pec9e".into()),
            paired: true,
            language: "pt-BR".into(),
            ..Pairing::default()
        };
        pairing.store(&root);
        assert_eq!(Pairing::load(&root), pairing);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(Pairing::path(&root))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn the_invite_link_becomes_a_qr_code() {
        let svg = qr_svg("https://ghostly.tools/#ghostly1abc").unwrap();
        assert!(svg.contains("<svg"));
        assert_eq!(language("pt-BR"), "pt-BR");
        assert_eq!(language("en-US"), "en");
    }
}
