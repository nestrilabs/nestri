//! The overview nesvideo opens into when it was given no ticket.
//!
//! Hosts on this network, as `neslet agent --lan` announces them; on one host,
//! its running sessions and the users who play there; a PIN; the games; and a
//! wait while the chosen one boots. What comes out at the end is a ticket, and
//! from there the window streams exactly as it does when started with
//! `--ticket`. Leaving the stream comes back to the host's page.
//!
//! Every network call runs on the runtime and reports back over a channel that
//! [`Lobby::show`] drains once a frame, so a slow host never stalls drawing. A
//! result for a host the person has since left is dropped, not shown on the
//! page they went to instead.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use nesclient::lan::{EndpointId, Game, Hello, HostEvent, Lan, Session, User};
use tokio::sync::mpsc;
use winit::keyboard::KeyCode;

use crate::ui::{self, RichText};

/// What the overview asks of the app this frame.
pub enum Outcome {
    Stay,
    /// Stream from this ticket.
    Stream(nesclient::NestriTicket),
}

/// What happens once a PIN has been typed.
#[derive(Clone, Debug)]
enum Then {
    /// Show the games, and play one with this PIN.
    Games,
    Resume(String),
    Stop(String),
}

enum Page {
    Hosts,
    Host {
        host: EndpointId,
        users: Option<Vec<User>>,
        sessions: Option<Vec<Session>>,
    },
    Pin {
        host: EndpointId,
        user: String,
        digits: String,
        then: Then,
    },
    Games {
        host: EndpointId,
        user: String,
        pin: String,
        games: Option<Vec<Game>>,
    },
    Waiting {
        host: EndpointId,
        /// Where a refusal goes back to.
        user: String,
        pin: String,
        what: String,
        since: Instant,
    },
}

enum Event {
    Bound(Result<Lan, String>),
    Host(HostEvent),
    Users(EndpointId, Result<Vec<User>, String>),
    Sessions(EndpointId, Result<Vec<Session>, String>),
    Games(EndpointId, Result<Vec<Game>, String>),
    /// A play or a resume answered: the ticket, and the session it is for.
    Ticket(EndpointId, Result<(String, String), String>),
    Stopped(EndpointId, Result<(), String>),
}

pub struct Lobby {
    rt: tokio::runtime::Handle,
    lan: Option<Lan>,
    lan_error: Option<String>,
    tx: mpsc::UnboundedSender<Event>,
    rx: mpsc::UnboundedReceiver<Event>,
    hosts: Vec<(EndpointId, Hello)>,
    page: Page,
    /// The last thing that went wrong, shown until the next page.
    notice: Option<String>,
    /// The session being streamed, watched on the agent so its end is
    /// noticed at once rather than when the connection times out.
    watch: Option<Watch>,
}

/// A session being streamed, and the task asking the agent whether it is
/// still running.
struct Watch {
    ended: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// How often a streamed session is looked for in the agent's list. The agent
/// reaps a box within moments of it stopping, so this is what a person waits
/// on a frozen picture after their game quits.
const WATCH_EVERY: std::time::Duration = std::time::Duration::from_secs(2);

const WIDTH: f32 = 360.0;
const HEIGHT: f32 = 440.0;

impl Lobby {
    pub fn new(rt: tokio::runtime::Handle) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let bound = tx.clone();
        rt.spawn(async move {
            let lan = async {
                let lan = Lan::bind().await?;
                let mut hosts = lan.hosts().await?;
                let forward = bound.clone();
                tokio::spawn(async move {
                    while let Some(event) = hosts.recv().await {
                        if forward.send(Event::Host(event)).is_err() {
                            break;
                        }
                    }
                });
                anyhow::Ok(lan)
            }
            .await
            .map_err(|e| format!("{e:#}"));
            let _ = bound.send(Event::Bound(lan));
        });
        Self {
            rt,
            lan: None,
            lan_error: None,
            tx,
            rx,
            hosts: Vec::new(),
            page: Page::Hosts,
            notice: None,
            watch: None,
        }
    }

    /// Whether the session being streamed has stopped on the host -- the game
    /// quit, or someone stopped it -- as the agent's own list says.
    pub fn stream_ended(&self) -> bool {
        self.watch
            .as_ref()
            .is_some_and(|w| w.ended.load(Ordering::Relaxed))
    }

    /// Watch `session` on `host` until the stream is left.
    fn watch(&mut self, host: EndpointId, session: String) {
        let Some(lan) = self.lan.clone() else {
            return;
        };
        let ended = Arc::new(AtomicBool::new(false));
        let flag = ended.clone();
        let task = self.rt.spawn(async move {
            loop {
                tokio::time::sleep(WATCH_EVERY).await;
                // An agent that cannot be asked says nothing either way; the
                // stream's own connection is the judge of that.
                if let Ok(sessions) = lan.sessions(host).await
                    && !sessions.iter().any(|s| s.session == session)
                {
                    flag.store(true, Ordering::Relaxed);
                    return;
                }
            }
        });
        self.watch = Some(Watch { ended, task });
    }

    /// Back to a host's page after a stream: what is running there has just
    /// changed, so it is asked again.
    pub fn back_to_host(&mut self, notice: Option<String>) {
        self.watch = None;
        self.notice = notice;
        let host = match &self.page {
            Page::Host { host, .. }
            | Page::Pin { host, .. }
            | Page::Games { host, .. }
            | Page::Waiting { host, .. } => Some(*host),
            Page::Hosts => None,
        };
        match host {
            Some(host) => self.open_host(host),
            None => self.page = Page::Hosts,
        }
    }

    /// A key typed while the overview is up: digits and Backspace on the PIN
    /// page, Enter to confirm it, Escape to go back a page.
    pub fn key(&mut self, key: KeyCode) {
        let digit = match key {
            KeyCode::Digit0 | KeyCode::Numpad0 => Some('0'),
            KeyCode::Digit1 | KeyCode::Numpad1 => Some('1'),
            KeyCode::Digit2 | KeyCode::Numpad2 => Some('2'),
            KeyCode::Digit3 | KeyCode::Numpad3 => Some('3'),
            KeyCode::Digit4 | KeyCode::Numpad4 => Some('4'),
            KeyCode::Digit5 | KeyCode::Numpad5 => Some('5'),
            KeyCode::Digit6 | KeyCode::Numpad6 => Some('6'),
            KeyCode::Digit7 | KeyCode::Numpad7 => Some('7'),
            KeyCode::Digit8 | KeyCode::Numpad8 => Some('8'),
            KeyCode::Digit9 | KeyCode::Numpad9 => Some('9'),
            _ => None,
        };
        if let Page::Pin { digits, .. } = &mut self.page {
            if let Some(d) = digit {
                push_digit(digits, d);
                return;
            }
            match key {
                KeyCode::Backspace => {
                    digits.pop();
                    return;
                }
                KeyCode::Enter | KeyCode::NumpadEnter => {
                    self.confirm_pin();
                    return;
                }
                _ => {}
            }
        }
        if key == KeyCode::Escape {
            self.back();
        }
    }

    /// Draw the overview, and say whether to start streaming.
    pub fn show(&mut self, ctx: &mut ui::Ctx) -> Outcome {
        let mut outcome = Outcome::Stay;
        while let Ok(event) = self.rx.try_recv() {
            if let Some(ticket) = self.apply(event) {
                outcome = Outcome::Stream(ticket);
            }
        }

        let screen = ctx.screen();
        let pos = [
            ((screen[0] - WIDTH) / 2.0).max(0.0),
            ((screen[1] - HEIGHT) / 3.0).max(0.0),
        ];
        let mut action = None;
        ctx.window("Nestri")
            .default_pos(pos)
            .default_size([WIDTH, HEIGHT])
            .show(ctx, |ui| action = self.page_ui(ui));
        if let Some(action) = action {
            self.act(action);
        }
        outcome
    }

    /// What one page shows, and what was clicked on it.
    fn page_ui(&self, ui: &mut ui::Ui) -> Option<Action> {
        let mut action = None;
        if let Some(notice) = &self.notice {
            ui.label(RichText::new(notice.as_str()).color(nespaint::Rgba::rgb8(255, 140, 120)));
            ui.separator();
        }
        match &self.page {
            Page::Hosts => {
                ui.label("Hosts on this network");
                ui.separator();
                if let Some(e) = &self.lan_error {
                    ui.label(format!("Cannot look for hosts: {e}"));
                } else if self.lan.is_none() {
                    ui.label(RichText::new("Starting…").weak());
                } else if self.hosts.is_empty() {
                    ui.label(RichText::new("Looking for hosts on this network…").weak());
                    ui.label(
                        RichText::new("A host appears here once its agent runs with --lan.").weak(),
                    );
                }
                for (id, hello) in &self.hosts {
                    ui.horizontal(|ui| {
                        if ui.button("Connect").clicked() {
                            action = Some(Action::OpenHost(*id));
                        }
                        ui.label(hello.name.as_str());
                    });
                }
            }
            Page::Host {
                host,
                users,
                sessions,
            } => {
                ui.horizontal(|ui| {
                    if ui.button("Back").clicked() {
                        action = Some(Action::Back);
                    }
                    if ui.button("Refresh").clicked() {
                        action = Some(Action::OpenHost(*host));
                    }
                    ui.label(self.host_name(*host));
                });
                ui.separator();
                ui.label("Running");
                match sessions {
                    None => {
                        ui.label(RichText::new("Asking…").weak());
                    }
                    Some(s) if s.is_empty() => {
                        ui.label(RichText::new("Nothing running").weak());
                    }
                    Some(s) => {
                        for session in s {
                            ui.horizontal(|ui| {
                                if ui.button("Resume").clicked() {
                                    action = Some(Action::Pin(
                                        session.user_id.clone(),
                                        Then::Resume(session.session.clone()),
                                    ));
                                }
                                if ui.button("Stop").clicked() {
                                    action = Some(Action::Pin(
                                        session.user_id.clone(),
                                        Then::Stop(session.session.clone()),
                                    ));
                                }
                                ui.label(format!("{} ({})", session.game, session.user_id));
                            });
                        }
                    }
                }
                ui.separator();
                ui.label("Play as");
                match users {
                    None => {
                        ui.label(RichText::new("Asking…").weak());
                    }
                    Some(u) if u.is_empty() => {
                        ui.label(RichText::new("Nobody plays on this host yet").weak());
                    }
                    Some(u) => {
                        for user in u {
                            ui.horizontal(|ui| {
                                if ui.add_enabled_button(user.has_pin, &user.user_id).clicked() {
                                    action = Some(Action::Pin(user.user_id.clone(), Then::Games));
                                }
                                if !user.has_pin {
                                    ui.label(RichText::new("no PIN set on the host").weak());
                                }
                            });
                        }
                    }
                }
            }
            Page::Pin {
                user, digits, then, ..
            } => {
                ui.horizontal(|ui| {
                    if ui.button("Back").clicked() {
                        action = Some(Action::Back);
                    }
                    ui.label(match then {
                        Then::Games => format!("PIN for {user}"),
                        Then::Resume(_) => format!("PIN for {user}, to resume"),
                        Then::Stop(_) => format!("PIN for {user}, to stop"),
                    });
                });
                ui.separator();
                let shown: String = if digits.is_empty() {
                    "_".into()
                } else {
                    "• ".repeat(digits.len()).trim_end().to_string()
                };
                ui.label(shown);
                ui.add_space(4.0);
                for row in [['1', '2', '3'], ['4', '5', '6'], ['7', '8', '9']] {
                    ui.horizontal(|ui| {
                        for d in row {
                            if ui.button(&format!("  {d}  ")).clicked() {
                                action = Some(Action::Digit(d));
                            }
                        }
                    });
                }
                ui.horizontal(|ui| {
                    if ui.button(" Del ").clicked() {
                        action = Some(Action::Delete);
                    }
                    if ui.button("  0  ").clicked() {
                        action = Some(Action::Digit('0'));
                    }
                    if ui
                        .add_enabled_button(neslan::is_pin_shaped(digits), " OK ")
                        .clicked()
                    {
                        action = Some(Action::ConfirmPin);
                    }
                });
            }
            Page::Games { games, .. } => {
                ui.horizontal(|ui| {
                    if ui.button("Back").clicked() {
                        action = Some(Action::Back);
                    }
                    ui.label("Games");
                });
                ui.separator();
                match games {
                    None => {
                        ui.label(RichText::new("Asking…").weak());
                    }
                    Some(g) if g.is_empty() => {
                        ui.label(RichText::new("No games are installed on this host").weak());
                    }
                    Some(g) => ui.scroll_area(|ui| {
                        for game in g {
                            ui.horizontal(|ui| {
                                if ui.add_enabled_button(game.launchable, "Play").clicked() {
                                    action =
                                        Some(Action::Play(game.game.clone(), game.name.clone()));
                                }
                                ui.label(game.name.as_str());
                            });
                            if let Some(why) = &game.why_not {
                                ui.label(RichText::new(why.as_str()).weak());
                            }
                        }
                    }),
                }
            }
            Page::Waiting { what, since, .. } => {
                ui.label(what.as_str());
                ui.label(RichText::new(format!("{} s", since.elapsed().as_secs())).weak());
                ui.label(
                    RichText::new("A game's box takes a while to boot the first time.").weak(),
                );
            }
        }
        action
    }

    fn host_name(&self, host: EndpointId) -> String {
        self.hosts
            .iter()
            .find(|(id, _)| *id == host)
            .map(|(_, hello)| hello.name.clone())
            .unwrap_or_else(|| host.fmt_short().to_string())
    }

    /// Fold one network result into the page. A ticket that arrived is
    /// handed back to start the stream.
    fn apply(&mut self, event: Event) -> Option<nesclient::NestriTicket> {
        match event {
            Event::Bound(Ok(lan)) => self.lan = Some(lan),
            Event::Bound(Err(e)) => self.lan_error = Some(e),
            Event::Host(HostEvent::Found { id, hello }) => {
                self.hosts.retain(|(known, _)| *known != id);
                self.hosts.push((id, hello));
                self.hosts.sort_by(|a, b| a.1.name.cmp(&b.1.name));
            }
            Event::Host(HostEvent::Lost { id }) => self.hosts.retain(|(known, _)| *known != id),
            Event::Users(from, result) => {
                if let Page::Host { host, users, .. } = &mut self.page
                    && *host == from
                {
                    match result {
                        Ok(u) => *users = Some(u),
                        Err(e) => {
                            *users = Some(Vec::new());
                            self.notice = Some(e);
                        }
                    }
                }
            }
            Event::Sessions(from, result) => {
                if let Page::Host { host, sessions, .. } = &mut self.page
                    && *host == from
                {
                    match result {
                        Ok(s) => *sessions = Some(s),
                        Err(e) => {
                            *sessions = Some(Vec::new());
                            self.notice = Some(e);
                        }
                    }
                }
            }
            Event::Games(from, result) => {
                if let Page::Games { host, games, .. } = &mut self.page
                    && *host == from
                {
                    match result {
                        Ok(g) => *games = Some(g),
                        Err(e) => {
                            *games = Some(Vec::new());
                            self.notice = Some(e);
                        }
                    }
                }
            }
            Event::Ticket(from, result) => {
                let Page::Waiting {
                    host, user, pin, ..
                } = &self.page
                else {
                    return None;
                };
                if *host != from {
                    return None;
                }
                let (host, user, pin) = (*host, user.clone(), pin.clone());
                match result.and_then(|(t, session)| {
                    nesclient::NestriTicket::decode(&t)
                        .map(|ticket| (ticket, session))
                        .ok_or_else(|| "the host sent something that is not a ticket".to_string())
                }) {
                    Ok((ticket, session)) => {
                        // Where leaving the stream comes back to.
                        self.page = Page::Host {
                            host,
                            users: None,
                            sessions: None,
                        };
                        self.watch(host, session);
                        return Some(ticket);
                    }
                    // A PIN refused goes back to the PIN; anything else goes
                    // back to the games, where it can be tried again.
                    Err(e) if e.contains("PIN") => {
                        self.notice = Some(e);
                        self.page = Page::Pin {
                            host,
                            user,
                            digits: String::new(),
                            then: Then::Games,
                        };
                    }
                    Err(e) => {
                        self.notice = Some(e);
                        self.open_games(host, user, pin);
                    }
                }
            }
            Event::Stopped(from, result) => {
                if let Page::Waiting { host, .. } = &self.page
                    && *host == from
                {
                    if let Err(e) = result {
                        self.notice = Some(e);
                    }
                    self.open_host(from);
                }
            }
        }
        None
    }

    fn act(&mut self, action: Action) {
        match action {
            Action::OpenHost(host) => {
                self.notice = None;
                self.open_host(host);
            }
            Action::Back => self.back(),
            Action::Pin(user, then) => {
                let Some(host) = self.current_host() else {
                    return;
                };
                self.notice = None;
                self.page = Page::Pin {
                    host,
                    user,
                    digits: String::new(),
                    then,
                };
            }
            Action::Digit(d) => {
                if let Page::Pin { digits, .. } = &mut self.page {
                    push_digit(digits, d);
                }
            }
            Action::Delete => {
                if let Page::Pin { digits, .. } = &mut self.page {
                    digits.pop();
                }
            }
            Action::ConfirmPin => self.confirm_pin(),
            Action::Play(game, name) => {
                let Page::Games {
                    host, user, pin, ..
                } = &self.page
                else {
                    return;
                };
                let (host, user, pin) = (*host, user.clone(), pin.clone());
                self.notice = None;
                self.page = Page::Waiting {
                    host,
                    user: user.clone(),
                    pin: pin.clone(),
                    what: format!("Starting {name}…"),
                    since: Instant::now(),
                };
                self.call(move |lan, tx| async move {
                    let result = lan
                        .play(host, &game, &user, &pin)
                        .await
                        .map(|p| (p.ticket, p.session))
                        .map_err(|e| format!("{e:#}"));
                    let _ = tx.send(Event::Ticket(host, result));
                });
            }
        }
    }

    fn confirm_pin(&mut self) {
        let Page::Pin {
            host,
            user,
            digits,
            then,
        } = &self.page
        else {
            return;
        };
        if !neslan::is_pin_shaped(digits) {
            return;
        }
        let (host, user, pin, then) = (*host, user.clone(), digits.clone(), then.clone());
        self.notice = None;
        match then {
            // Checked when a game is played rather than now: there is no
            // request that only checks a PIN, and a wrong one comes back here.
            Then::Games => self.open_games(host, user, pin),
            Then::Resume(session) => {
                self.page = Page::Waiting {
                    host,
                    user: user.clone(),
                    pin: pin.clone(),
                    what: "Resuming…".into(),
                    since: Instant::now(),
                };
                self.call(move |lan, tx| async move {
                    let result = lan
                        .resume(host, &session, &user, &pin)
                        .await
                        .map(|r| (r.ticket, session.clone()))
                        .map_err(|e| format!("{e:#}"));
                    let _ = tx.send(Event::Ticket(host, result));
                });
            }
            Then::Stop(session) => {
                self.page = Page::Waiting {
                    host,
                    user: user.clone(),
                    pin: pin.clone(),
                    what: "Stopping…".into(),
                    since: Instant::now(),
                };
                self.call(move |lan, tx| async move {
                    let result = lan
                        .stop(host, &session, &user, &pin)
                        .await
                        .map_err(|e| format!("{e:#}"));
                    let _ = tx.send(Event::Stopped(host, result));
                });
            }
        }
    }

    fn back(&mut self) {
        self.notice = None;
        match &self.page {
            Page::Hosts => {}
            Page::Host { .. } => self.page = Page::Hosts,
            Page::Pin { host, .. } | Page::Games { host, .. } => self.open_host(*host),
            // Nothing to cancel: the host goes on starting the game, and its
            // page will list it once it is running.
            Page::Waiting { host, .. } => self.open_host(*host),
        }
    }

    fn current_host(&self) -> Option<EndpointId> {
        match &self.page {
            Page::Hosts => None,
            Page::Host { host, .. }
            | Page::Pin { host, .. }
            | Page::Games { host, .. }
            | Page::Waiting { host, .. } => Some(*host),
        }
    }

    fn open_host(&mut self, host: EndpointId) {
        self.page = Page::Host {
            host,
            users: None,
            sessions: None,
        };
        self.call(move |lan, tx| async move {
            let users = lan.users(host).await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(Event::Users(host, users));
            let sessions = lan.sessions(host).await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(Event::Sessions(host, sessions));
        });
    }

    fn open_games(&mut self, host: EndpointId, user: String, pin: String) {
        self.page = Page::Games {
            host,
            user,
            pin,
            games: None,
        };
        self.call(move |lan, tx| async move {
            let games = lan.games(host).await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(Event::Games(host, games));
        });
    }

    /// Run one network call on the runtime, if there is a LAN to call on.
    fn call<F, Fut>(&self, f: F)
    where
        F: FnOnce(Lan, mpsc::UnboundedSender<Event>) -> Fut,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let Some(lan) = self.lan.clone() else {
            return;
        };
        self.rt.spawn(f(lan, self.tx.clone()));
    }
}

enum Action {
    OpenHost(EndpointId),
    Back,
    Pin(String, Then),
    Digit(char),
    Delete,
    ConfirmPin,
    Play(String, String),
}

fn push_digit(digits: &mut String, d: char) {
    if digits.len() < *neslan::PIN_DIGITS.end() {
        digits.push(d);
    }
}

#[cfg(test)]
mod tests {
    use super::push_digit;

    #[test]
    fn a_pin_stops_growing_at_the_longest_allowed() {
        let mut digits = String::new();
        for _ in 0..20 {
            push_digit(&mut digits, '7');
        }
        assert_eq!(digits.len(), *neslan::PIN_DIGITS.end());
    }
}
