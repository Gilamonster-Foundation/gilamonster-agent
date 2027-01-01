//! Sessions of other agents, shown in this gila (#109).
//!
//! [`Hub`] asks each host for the sessions it shares, over newt's
//! [`DockClient`], and passes prompts on. The host runs them and is the only
//! one that writes its transcript. [`DockPane`] shows one host in the cockpit.
//! FleetView lists the sessions of all of them.
//!
//! Nothing here fills a gap. A host that stops answering is marked offline with
//! the time it last did, and what it said before stays marked as old.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result};
use crossterm::event::{KeyCode, KeyModifiers};
use newt_core::dock_registry::{self, DockRecord};
use newt_core::MemMessage;
use newt_identity::dock::{self, DockClient, DockRole};
use newt_identity::{DockError, PeerEndpoint};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

use crate::cowork::transcript_to_lines;
use crate::fleet::fmt_duration;
use crate::helpers::now;
use crate::pane_backend::PaneBackend;

/// How long to wait between asking a host again.
const EVERY: Duration = Duration::from_secs(2);

/// What is known about the way to a host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Link {
    /// It hasn't answered yet.
    Connecting,
    /// It answered the last request.
    Online,
    /// It didn't answer the last request.
    Offline,
    /// It answered, but not with its sessions. Holds its reason.
    Refused(String),
    /// The operator took its approval away here. It isn't asked again.
    Revoked,
}

/// One open session of a host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shared {
    /// The host's ID for it.
    pub id: String,
    /// Its title.
    pub title: String,
    /// What was said, oldest first.
    pub transcript: Vec<MemMessage>,
}

/// One approved host, as it last answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    /// The name it was approved under.
    pub name: String,
    /// Whether its approval lets this gila send prompts.
    pub may_prompt: bool,
    /// What is known about the way to it.
    pub link: Link,
    /// When it last answered, in seconds since 1970.
    pub seen: Option<u64>,
    /// Its open sessions at that time.
    pub sessions: Vec<Shared>,
    /// What became of the last prompt sent to it.
    pub note: Option<String>,
}

impl Host {
    /// How long ago it last answered, or that it never did.
    #[must_use]
    pub fn last_seen(&self, now: u64) -> String {
        match self.seen {
            Some(seen) => {
                let ago = Duration::from_secs(now.saturating_sub(seen));
                format!("last seen {} ago", fmt_duration(ago))
            }
            None => "not seen yet".to_string(),
        }
    }

    /// Take in an answer, or the lack of one.
    fn answered(&mut self, answer: Result<Vec<Shared>, DockError>, now: u64) {
        match answer {
            Ok(sessions) => {
                let length = |sessions: &[Shared]| -> usize {
                    sessions.iter().map(|s| s.transcript.len()).sum()
                };
                // The prompt's turn is in the transcript now.
                if length(&sessions) > length(&self.sessions) {
                    self.note = None;
                }
                self.sessions = sessions;
                self.link = Link::Online;
                self.seen = Some(now);
            }
            Err(DockError::Unreachable(_) | DockError::Timeout(_)) => self.link = Link::Offline,
            Err(error) => {
                let why = match error {
                    DockError::Refused(why) => format!(
                        "{why}\nApprove this gila on that machine. `gila dock key` here shows its key."
                    ),
                    error => error.to_string(),
                };
                self.close(Link::Refused(why));
                self.seen = Some(now);
            }
        }
    }

    /// This gila may not read the host: forget what it said.
    fn close(&mut self, link: Link) {
        self.link = link;
        self.sessions.clear();
        self.note = None;
    }
}

struct Prompt {
    session: String,
    text: String,
}

/// The docked hosts. Dropping it ends the connections.
pub struct Hub {
    hosts: Arc<Mutex<Vec<Host>>>,
    prompts: Vec<UnboundedSender<Prompt>>,
}

/// What tells this gila's dock key apart from those of single sessions, so a
/// host approves it once.
const INSTANCE: &str = "gila";
const NO_KEY: &str = "no key for this machine yet. `/dock server` in `gila code` creates it";

/// The public key this gila docks with.
///
/// # Errors
/// When this machine has no operator key yet.
pub fn key(root: &Path) -> Result<[u8; 32]> {
    let (_, agent) = dock::session_identity(root, DockRole::Hub, INSTANCE).context(NO_KEY)?;
    Ok(agent.public_bytes())
}

/// The operator's own approval of a host, read from disk each time.
fn approval(root: &Path, peer: &PeerEndpoint) -> Option<DockRecord> {
    let (registry, _) = dock_registry::load_docks_with_identity(
        &root.join("config.toml"),
        &root.join("identity.pem"),
    );
    let id = dock_registry::agent_fingerprint_of_pubkey(&peer.agent_pubkey);
    registry
        .approved(&id)
        .filter(|record| record.scope.allows_read())
}

impl Hub {
    /// Dock the hosts at `addresses`, each `<key>@<ip>:<port>` as `/dock server`
    /// prints it.
    ///
    /// # Errors
    /// An address that can't be read, a host the operator hasn't approved, or
    /// no key for this machine.
    pub fn open(root: PathBuf, addresses: &[String]) -> Result<Self> {
        let (user, agent) =
            dock::session_identity(&root, DockRole::Hub, INSTANCE).context(NO_KEY)?;
        let mut peers = Vec::new();
        let mut hosts = Vec::new();
        for address in addresses {
            let peer = dock::parse_endpoint(address)
                .with_context(|| format!("can't dock {}", address.escape_debug()))?;
            let record = approval(&root, &peer).with_context(|| {
                let key = address.split('@').next().unwrap_or_default();
                format!("approve this host first: gila dock approve {key} --name <name>")
            })?;
            peers.push(peer);
            hosts.push(Host {
                name: record.peer_label,
                may_prompt: record.scope.allows_inject(),
                link: Link::Connecting,
                seen: None,
                sessions: Vec::new(),
                note: None,
            });
        }
        // Hosts tell gilas apart by this key, so a second one that used it would
        // cut off the first.
        let only = std::fs::File::create(root.join("gila-dock.lock"))?;
        match only.try_lock() {
            Err(std::fs::TryLockError::WouldBlock) => {
                anyhow::bail!("another gila on this machine is docking already. Close it first")
            }
            locked => locked?,
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let hosts = Arc::new(Mutex::new(hosts));
        let (prompts, queues): (Vec<_>, Vec<_>) = peers.iter().map(|_| unbounded_channel()).unzip();
        let shared = hosts.clone();
        // gila itself runs on a runtime, so this one needs its own thread.
        let (ready, bound) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("docked".into())
            .spawn(move || {
                // Held until the connections are closed.
                let _only = only;
                runtime.block_on(async {
                    let client = match DockClient::bind(&user, agent, 0, &root).await {
                        Ok(client) => Arc::new(client),
                        Err(error) => {
                            let _ = ready.send(Err(error));
                            return;
                        }
                    };
                    let _ = ready.send(Ok(()));
                    let mut watches = tokio::task::JoinSet::new();
                    for (at, (peer, queue)) in peers.into_iter().zip(queues).enumerate() {
                        let (client, root, shared) = (client.clone(), root.clone(), shared.clone());
                        watches.spawn(async move {
                            let update = |change: &mut (dyn FnMut(&mut Host) + Send)| {
                                change(&mut lock(&shared)[at]);
                            };
                            watch(&client, &root, peer, queue, update).await;
                        });
                    }
                    while watches.join_next().await.is_some() {}
                    if let Some(client) = Arc::into_inner(client) {
                        let _ = client.close().await;
                    }
                });
            })?;
        bound.recv().context("the connection thread stopped")??;
        Ok(Self { hosts, prompts })
    }

    /// Every host as it last answered, in the order of the addresses.
    #[must_use]
    pub fn hosts(&self) -> Vec<Host> {
        lock(&self.hosts).clone()
    }

    /// One host as it last answered.
    #[must_use]
    pub fn host(&self, at: usize) -> Host {
        lock(&self.hosts)[at].clone()
    }

    /// Send `text` to a session. [`Host::note`] says what became of it.
    pub fn send(&self, at: usize, session: &str, text: String) {
        lock(&self.hosts)[at].note = Some("Sending…".to_string());
        // The other end is gone only when the host was revoked.
        let _ = self.prompts[at].send(Prompt {
            session: session.to_string(),
            text,
        });
    }

    /// Wait until every host has answered or failed to, for a one-time listing.
    pub fn settle(&self) {
        while lock(&self.hosts).iter().any(|h| h.link == Link::Connecting) {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn lock(hosts: &Mutex<Vec<Host>>) -> MutexGuard<'_, Vec<Host>> {
    hosts.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Ask one host for its sessions, again and again, and pass prompts on. Ends
/// when the operator revokes the host or the hub is dropped. Each host has its
/// own, so one that is gone doesn't hold up the others.
async fn watch(
    client: &DockClient,
    root: &Path,
    peer: PeerEndpoint,
    mut prompts: UnboundedReceiver<Prompt>,
    update: impl Fn(&mut (dyn FnMut(&mut Host) + Send)),
) {
    let mut prompt = None;
    loop {
        // Read the approval before each request, so revoking it counts at once.
        let Some(record) = approval(root, &peer) else {
            update(&mut |host| host.close(Link::Revoked));
            return;
        };
        if dock::disabled(root) {
            update(&mut |host| host.close(Link::Refused("docking is turned off here".into())));
        } else {
            let may_prompt = record.scope.allows_inject();
            update(&mut |host| host.may_prompt = may_prompt);
            if let Some(Prompt { session, text }) = prompt.take() {
                let note = match may_prompt {
                    true => outcome(client.inject(peer, &session, &text).await),
                    false => "Not sent: this host is approved for reading only.".to_string(),
                };
                update(&mut |host| host.note = Some(note.clone()));
            }
            let mut answer = Some(sessions(client, peer).await);
            update(&mut |host| {
                if let Some(answer) = answer.take() {
                    host.answered(answer, now());
                }
            });
        }
        tokio::select! {
            next = prompts.recv() => match next {
                Some(next) => prompt = Some(next),
                None => return,
            },
            () = tokio::time::sleep(EVERY) => {}
        }
    }
}

/// The open sessions of a host with what was said in them.
async fn sessions(client: &DockClient, peer: PeerEndpoint) -> Result<Vec<Shared>, DockError> {
    let listed = match client.list_sessions(peer).await {
        // The host stopped sharing.
        Err(DockError::NotFound) => Vec::new(),
        listed => listed?,
    };
    let mut open = Vec::new();
    for session in listed.into_iter().filter(|session| session.live) {
        let transcript = match client.transcript(peer, &session.id).await {
            Err(DockError::NotFound) => continue,
            transcript => transcript?,
        };
        open.push(Shared {
            id: session.id,
            title: session.title,
            transcript: transcript
                .turns
                .into_iter()
                .flat_map(|turn| {
                    [
                        MemMessage::user(turn.user),
                        MemMessage::assistant(turn.assistant),
                    ]
                })
                .collect(),
        });
    }
    Ok(open)
}

/// What to tell the operator about a prompt. Only a clear no means it can be
/// sent again without the risk of running it twice.
fn outcome(sent: Result<(), DockError>) -> String {
    match sent {
        Ok(()) => "Sent. The reply shows here when it is done.".to_string(),
        Err(DockError::NotFound) => "Not sent: the session has ended.".to_string(),
        Err(DockError::Refused(why)) => format!("Not sent: {why}"),
        Err(_) => "No answer, so it may have arrived. Look before you send it again.".to_string(),
    }
}

/// A cockpit pane that shows one session of a docked host.
pub struct DockPane {
    hub: Arc<Hub>,
    at: usize,
    /// The session on screen. Only the operator changes it once it is set, so a
    /// prompt never goes to a session they weren't looking at.
    session: Option<String>,
    input: String,
    /// How many rows above the end the view is.
    back: usize,
}

impl DockPane {
    /// A pane for the host at `at` in [`Hub::hosts`].
    #[must_use]
    pub fn new(hub: Arc<Hub>, at: usize) -> Self {
        Self {
            hub,
            at,
            session: None,
            input: String::new(),
            back: 0,
        }
    }

    fn shown<'a>(&self, host: &'a Host) -> Option<&'a Shared> {
        let id = self.session.as_ref()?;
        host.sessions.iter().find(|session| session.id == *id)
    }

    fn next_session(&mut self) {
        let host = self.hub.host(self.at);
        let sessions = &host.sessions;
        let current = sessions
            .iter()
            .position(|session| Some(&session.id) == self.session.as_ref());
        let next = current.map_or(0, |at| (at + 1) % sessions.len());
        if let Some(session) = sessions.get(next) {
            self.session = Some(session.id.clone());
            self.back = 0;
        }
    }

    fn submit(&mut self) {
        let host = self.hub.host(self.at);
        let text = self.input.trim();
        let Some(session) = self.shown(&host) else {
            return;
        };
        if !text.is_empty() && host.may_prompt {
            self.hub.send(self.at, &session.id, text.to_string());
            self.input.clear();
            self.back = 0;
        }
    }

    /// What to say about the host below its conversation, if anything.
    fn status(&self, host: &Host) -> Option<(String, Color)> {
        let text = match &host.link {
            Link::Connecting => return Some(("Connecting…".into(), Color::DarkGray)),
            Link::Offline => format!("Offline, {}. Trying again.", host.last_seen(now())),
            Link::Refused(why) => why.clone(),
            Link::Revoked => "Revoked.".to_string(),
            Link::Online => match (self.shown(host), &self.session) {
                (None, None) => "It shares no open session.".to_string(),
                (None, Some(_)) => match host.sessions.len() {
                    0 => "This session is no longer shared.".to_string(),
                    _ => "This session is no longer shared. Tab shows another.".to_string(),
                },
                _ => return host.note.clone().map(|note| (note, Color::Cyan)),
            },
        };
        Some((text, Color::Yellow))
    }
}

impl PaneBackend for DockPane {
    fn title(&self) -> String {
        let host = self.hub.host(self.at);
        let link = match host.link {
            Link::Connecting => "connecting",
            Link::Online => "online",
            Link::Offline => "OFFLINE",
            Link::Refused(_) => "refused",
            Link::Revoked => "revoked",
        };
        let at = host
            .sessions
            .iter()
            .position(|session| Some(&session.id) == self.session.as_ref());
        match (self.shown(&host), at) {
            (Some(session), Some(at)) if host.sessions.len() > 1 => format!(
                "{} ({link}) {} · {}/{} Tab",
                host.name,
                session.title,
                at + 1,
                host.sessions.len()
            ),
            (Some(session), _) => format!("{} ({link}) {}", host.name, session.title),
            _ => format!("{} ({link})", host.name),
        }
    }

    fn render_lines(&mut self, width: u16, height: u16) -> Vec<Line<'static>> {
        let (width, height) = (width.max(1) as usize, height.max(1) as usize);
        let host = self.hub.host(self.at);
        let mut below = Vec::new();
        if let Some((text, color)) = self.status(&host) {
            let style = Style::default().fg(color);
            below.extend(
                wrap(&text, width)
                    .into_iter()
                    .map(|row| Line::styled(row, style)),
            );
        }
        below.push(match host.may_prompt {
            true => {
                // Keep the end of a long prompt in view.
                let room = width.saturating_sub(3);
                let skip = self.input.chars().count().saturating_sub(room);
                Line::from(vec![
                    Span::styled("▸ ", Style::default().fg(Color::Cyan)),
                    Span::raw(self.input.chars().skip(skip).collect::<String>()),
                ])
            }
            false => Line::styled("read only", Style::default().add_modifier(Modifier::DIM)),
        });

        let mut lines = self
            .shown(&host)
            .map(|session| transcript_to_lines(&session.transcript, width))
            .unwrap_or_default();
        let room = height.saturating_sub(below.len());
        self.back = self.back.min(lines.len().saturating_sub(room));
        lines.truncate(lines.len() - self.back);
        lines.drain(..lines.len().saturating_sub(room));
        lines.extend(below);
        lines
    }

    fn handle_key(&mut self, code: KeyCode, mods: KeyModifiers) {
        match code {
            KeyCode::Enter => self.submit(),
            KeyCode::Tab => self.next_session(),
            KeyCode::PageUp => self.back += 10,
            KeyCode::PageDown => self.back = self.back.saturating_sub(10),
            KeyCode::Backspace => {
                self.input.pop();
            }
            // A Ctrl chord is never text, as in a chat pane.
            KeyCode::Char(c) if !mods.contains(KeyModifiers::CONTROL) => self.input.push(c),
            _ => {}
        }
    }

    fn tick(&mut self) {
        if self.session.is_none() {
            self.next_session();
        }
    }

    fn is_closed(&mut self) -> bool {
        self.hub.host(self.at).link == Link::Revoked
    }
}

/// Break `text` into rows of at most `width` characters, at spaces if it can.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    for line in text.lines() {
        let mut row = String::new();
        for word in line.split(' ') {
            let mut word: Vec<char> = word.chars().collect();
            let used = row.chars().count();
            if used > 0 && used + 1 + word.len() > width {
                rows.push(std::mem::take(&mut row));
            } else if used > 0 {
                row.push(' ');
            }
            while row.chars().count() + word.len() > width {
                let rest = word.split_off(width);
                rows.push(word.into_iter().collect());
                word = rest;
            }
            row.extend(word);
        }
        rows.push(row);
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use newt_core::dock_registry::DockScope;
    use newt_core::ConversationStore;
    use newt_identity::{NewtDockService, UserKey};
    use std::time::Instant;
    use tempfile::TempDir;

    /// One machine: its own settings folder, all with the same operator key.
    struct Machine {
        dir: TempDir,
    }

    impl Machine {
        fn new(user: &UserKey) -> Self {
            let dir = tempfile::tempdir().unwrap();
            user.save(&dir.path().join("identity.pem")).unwrap();
            Self { dir }
        }

        fn approve(&self, key: &[u8; 32], name: &str, scope: DockScope) {
            let hex: String = key.iter().map(|byte| format!("{byte:02x}")).collect();
            dock_registry::approve_dock_with_identity(
                &self.dir.path().join("config.toml"),
                &self.dir.path().join("identity.pem"),
                &dock_registry::agent_fingerprint_of_pubkey(key),
                name,
                &hex,
                scope,
                "test",
            )
            .unwrap();
        }

        fn revoke(&self, key: &[u8; 32]) {
            let id = dock_registry::agent_fingerprint_of_pubkey(key);
            let user = UserKey::load(&self.dir.path().join("identity.pem")).unwrap();
            dock_registry::revoke_dock(&self.dir.path().join("config.toml"), &id, &user).unwrap();
        }

        fn store(&self) -> ConversationStore {
            ConversationStore::new(self.dir.path(), self.dir.path(), 10).unwrap()
        }

        /// An open session in which something was said.
        fn session(&self, store: &ConversationStore, said: &str) -> String {
            let id = store.create("Work", None).unwrap();
            store.claim(&id).unwrap();
            store.append_turn(&id, "question", said).unwrap();
            id
        }

        fn serve(&self, runtime: &tokio::runtime::Runtime) -> (NewtDockService, [u8; 32]) {
            let (user, agent) =
                dock::session_identity(self.dir.path(), DockRole::Host, "test").unwrap();
            let root = self.dir.path().to_path_buf();
            let service = runtime
                .block_on(NewtDockService::bind(&user, agent, root, 0))
                .unwrap();
            let key = service.agent_pubkey();
            (service, key)
        }
    }

    fn address(service: &NewtDockService, key: &[u8; 32]) -> String {
        let hex: String = key.iter().map(|byte| format!("{byte:02x}")).collect();
        format!("{hex}@127.0.0.1:{}", service.local_port())
    }

    fn until(what: &str, mut done: impl FnMut() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(
                start.elapsed() < Duration::from_secs(40),
                "waited for {what}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn text(pane: &mut DockPane) -> String {
        let lines = pane.render_lines(60, 20);
        lines.iter().map(|line| format!("{line}\n")).collect()
    }

    fn say(pane: &mut DockPane, text: &str) {
        for c in text.chars() {
            pane.handle_key(KeyCode::Char(c), KeyModifiers::NONE);
        }
        pane.handle_key(KeyCode::Enter, KeyModifiers::NONE);
    }

    #[test]
    fn two_hosts_are_read_and_prompted_apart_and_losing_or_revoking_one_leaves_the_other() {
        let owner = UserKey::generate();
        let [here, one, two] = [(); 3].map(|()| Machine::new(&owner));
        let gila = key(here.dir.path()).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let stores = [one.store(), two.store()];
        let ids = [
            one.session(&stores[0], "apple"),
            two.session(&stores[1], "banana"),
        ];
        let (first, first_key) = one.serve(&runtime);
        let (second, second_key) = two.serve(&runtime);
        let addresses = [address(&first, &first_key), address(&second, &second_key)];

        let unapproved = Hub::open(here.dir.path().into(), &addresses).err().unwrap();
        assert!(format!("{unapproved:#}").contains("gila dock approve"));
        here.approve(&first_key, "one", DockScope::MirrorInject);
        here.approve(&second_key, "two", DockScope::MirrorInject);
        two.approve(&gila, "gila", DockScope::MirrorInject);
        let hub = {
            // gila opens it from inside its own runtime.
            let open = async { Hub::open(here.dir.path().into(), &addresses) };
            Arc::new(runtime.block_on(open).unwrap())
        };
        let mut panes = [0, 1].map(|at| DockPane::new(hub.clone(), at));
        let second = Hub::open(here.dir.path().into(), &addresses).err().unwrap();
        assert!(second.to_string().contains("docking already"), "{second}");

        // Each side approves the other. The first host hasn't yet.
        hub.settle();
        let refused = text(&mut panes[0]);
        assert!(refused.contains("gila dock key"), "{refused}");
        one.approve(&gila, "gila", DockScope::MirrorInject);
        for (pane, said) in panes.iter_mut().zip(["apple", "banana"]) {
            until(said, || {
                pane.tick();
                text(pane).contains(said)
            });
        }

        for ((pane, store), (id, prompt)) in panes
            .iter_mut()
            .zip(&stores)
            .zip(ids.iter().zip(["for one", "for two"]))
        {
            say(pane, prompt);
            until("the prompt to be taken", || text(pane).contains("Sent."));
            let taken = store.take_injected_prompt(id).unwrap().unwrap();
            assert_eq!(taken.body, prompt);
        }

        runtime.block_on(first.close()).unwrap();
        until("the lost host to be marked", || {
            hub.host(0).link == Link::Offline
        });
        let lost = text(&mut panes[0]);
        assert!(lost.contains("Offline, last seen"), "{lost}");
        assert!(lost.contains("apple"), "what it said stays: {lost}");
        stores[1].append_turn(&ids[1], "more", "cherry").unwrap();
        until("the other host", || text(&mut panes[1]).contains("cherry"));

        here.revoke(&second_key);
        until("the revoked pane to close", || panes[1].is_closed());
        assert!(!text(&mut panes[1]).contains("cherry"));
        assert!(!panes[0].is_closed());
    }

    fn hub_of(host: Host) -> Arc<Hub> {
        let (sender, _) = unbounded_channel();
        Arc::new(Hub {
            hosts: Arc::new(Mutex::new(vec![host])),
            prompts: vec![sender],
        })
    }

    fn host(sessions: &[&str]) -> Host {
        let session = |id: &&str| Shared {
            id: (*id).to_string(),
            title: format!("title {id}"),
            transcript: vec![
                MemMessage::user("q"),
                MemMessage::assistant(format!("said {id}")),
            ],
        };
        Host {
            name: "desk".into(),
            may_prompt: true,
            link: Link::Online,
            seen: Some(now()),
            sessions: sessions.iter().map(session).collect(),
            note: None,
        }
    }

    #[test]
    fn a_prompt_never_moves_to_another_session_by_itself() {
        let hub = hub_of(host(&["a", "b"]));
        let mut pane = DockPane::new(hub.clone(), 0);
        pane.tick();
        assert!(pane.title().contains("title a · 1/2"), "{}", pane.title());
        lock(&hub.hosts)[0].sessions.remove(0);
        pane.tick();
        say(&mut pane, "do it");
        assert_eq!(hub.host(0).note, None, "nothing was sent");
        assert!(text(&mut pane).contains("no longer shared"));
        assert!(text(&mut pane).contains("do it"), "the text is kept");
        pane.handle_key(KeyCode::Tab, KeyModifiers::NONE);
        assert!(text(&mut pane).contains("said b"));
        pane.handle_key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(hub.host(0).note.is_some());
    }

    #[test]
    fn a_host_approved_for_reading_takes_no_prompt() {
        let hub = hub_of(Host {
            may_prompt: false,
            ..host(&["a"])
        });
        let mut pane = DockPane::new(hub.clone(), 0);
        pane.tick();
        say(&mut pane, "do it");
        assert_eq!(hub.host(0).note, None);
        assert!(text(&mut pane).contains("read only"));
    }

    #[test]
    fn only_a_clear_no_is_reported_as_not_sent() {
        for no in [DockError::NotFound, DockError::Refused("full".into())] {
            assert!(outcome(Err(no)).starts_with("Not sent"));
        }
        for unsure in [
            DockError::Timeout("5s".into()),
            DockError::unreachable("gone"),
            DockError::Error("odd".into()),
        ] {
            assert!(outcome(Err(unsure)).contains("may have arrived"));
        }
    }

    #[test]
    fn a_host_that_refuses_or_fails_is_not_shown_as_it_was() {
        let mut lost = host(&["a"]);
        lost.answered(Err(DockError::Timeout("5s".into())), now());
        assert_eq!((lost.link.clone(), lost.sessions.len()), (Link::Offline, 1));
        let mut refusing = host(&["a"]);
        refusing.answered(Err(DockError::Refused("no".into())), now());
        assert!(matches!(refusing.link, Link::Refused(_)));
        assert!(refusing.sessions.is_empty());
    }

    #[test]
    fn rows_break_at_spaces_and_inside_long_words() {
        assert_eq!(wrap("one two three", 7), ["one two", "three"]);
        assert_eq!(wrap("a abcdefgh\nb", 4), ["a", "abcd", "efgh", "b"]);
    }
}
