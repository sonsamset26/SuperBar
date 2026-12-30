//! What is playing, from whichever app plays it.
use crate::image::{self, Pixels};
use crate::Post;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};
use windows::core::*;
use windows::Foundation::TypedEventHandler;
use windows::Media::Control::*;
use windows::Storage::Streams::*;
use windows_future::{AsyncStatus, IAsyncOperation};

type Session = GlobalSystemMediaTransportControlsSession;
type Manager = GlobalSystemMediaTransportControlsSessionManager;

#[derive(Clone, Debug)]
pub struct Track {
    pub app: String,
    pub title: String,
    pub artist: String,
    pub cover: Option<Arc<Pixels>>,
    pub playing: bool,
    /// Seconds at the moment `at`.
    pub position: f64,
    pub duration: f64,
    pub at: Instant,
    pub can_next: bool,
    pub can_prev: bool,
    pub can_seek: bool,
    /// Its place among all that offer something to play, and how many these are.
    pub source: Option<usize>,
    pub sources: usize,
}
impl Track {
    pub fn now(&self) -> f64 {
        let p = self.position + if self.playing { self.at.elapsed().as_secs_f64() } else { 0.0 };
        if self.duration > 0.0 {
            p.min(self.duration)
        } else {
            p
        }
    }
}
impl PartialEq for Track {
    fn eq(&self, o: &Self) -> bool {
        let same_cover = match (&self.cover, &o.cover) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (a, b) => a.is_none() && b.is_none(),
        };
        same_cover
            && (&self.app, &self.title, &self.artist, self.playing, self.duration, self.can_next, self.can_prev, self.can_seek)
                == (&o.app, &o.title, &o.artist, o.playing, o.duration, o.can_next, o.can_prev, o.can_seek)
            && (self.source, self.sources) == (o.source, o.sources)
            && (self.now() - o.now()).abs() < 1.5
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cmd {
    /// Sessions came or went; look again.
    Sessions,
    /// Something about the current one changed.
    Changed,
    /// Title or cover changed.
    Song,
    Toggle,
    Next,
    Prev,
    Seek(f64),
    /// Follow the one in this place.
    Source(usize),
    Players,
    Preview(u64, Button),
    Stop,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Button {
    Previous,
    Play,
    Pause,
    Next,
}

/// Window previews need only the transport state, even for players that are not current.
#[derive(Clone, Debug, PartialEq)]
pub struct Player {
    pub key: u64,
    pub app: String,
    pub playing: bool,
    pub can_play_pause: bool,
    pub can_prev: bool,
    pub can_next: bool,
}

struct Transport {
    key: u64,
    app: String,
    session: Session,
    token: i64,
}
impl Transport {
    fn new(key: u64, session: Session, tx: &Sender<Cmd>) -> Result<Self> {
        let app = session.SourceAppUserModelId()?.to_string();
        let tx = tx.clone();
        let token = session.PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
            let _ = tx.send(Cmd::Players);
            Ok(())
        }))?;
        Ok(Self { key, app, session, token })
    }

    fn state(&self) -> Result<Player> {
        let info = self.session.GetPlaybackInfo()?;
        let c = info.Controls()?;
        let playing = info.PlaybackStatus()? == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing;
        Ok(Player {
            key: self.key,
            app: self.app.clone(),
            playing,
            can_play_pause: c.IsPlayPauseToggleEnabled()? || if playing { c.IsPauseEnabled()? } else { c.IsPlayEnabled()? },
            can_prev: c.IsPreviousEnabled()?,
            can_next: c.IsNextEnabled()?,
        })
    }

    fn press(&self, button: Button) -> Result<()> {
        let s = &self.session;
        let info = s.GetPlaybackInfo()?;
        let c = info.Controls()?;
        let playing = info.PlaybackStatus()? == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing;
        match button {
            Button::Previous if c.IsPreviousEnabled()? => {
                s.TrySkipPreviousAsync()?;
            }
            Button::Next if c.IsNextEnabled()? => {
                s.TrySkipNextAsync()?;
            }
            Button::Pause if playing && c.IsPauseEnabled()? => {
                s.TryPauseAsync()?;
            }
            Button::Play if !playing && c.IsPlayEnabled()? => {
                s.TryPlayAsync()?;
            }
            Button::Play | Button::Pause if playing == (button == Button::Pause) && c.IsPlayPauseToggleEnabled()? => {
                s.TryTogglePlayPauseAsync()?;
            }
            _ => {}
        }
        Ok(())
    }
}
impl Drop for Transport {
    fn drop(&mut self) {
        let _ = self.session.RemovePlaybackInfoChanged(self.token);
    }
}

/// What Windows announced since the last look.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct News {
    sessions: bool,
    players: bool,
    song: bool,
}
/// Players announce every change several times over, and Windows does it on threads of its own that are still busy with the session
/// when the first word arrives. So let it finish before asking the same session about it.
const SETTLE: Duration = Duration::from_millis(40);

/// All the news of a moment, up to the first thing the user wants, which does not wait.
fn gather(first: Cmd, rx: &Receiver<Cmd>) -> (News, Option<Cmd>) {
    let (mut news, mut next, until) = (News::default(), first, Instant::now() + SETTLE);
    loop {
        match next {
            Cmd::Sessions => news.sessions = true,
            Cmd::Players => news.players = true,
            Cmd::Song => news.song = true,
            Cmd::Changed => {}
            wish => return (news, Some(wish)),
        }
        match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(c) => next = c,
            Err(_) => return (news, None),
        }
    }
}

/// The answer of a player or of Windows. One that hangs must not keep this thread for ever.
fn answer<T: RuntimeType + 'static>(asked: Result<IAsyncOperation<T>>, stop: &AtomicBool) -> Result<T> {
    let (asked, until) = (asked?, Instant::now() + Duration::from_secs(3));
    while asked.Status()? == AsyncStatus::Started {
        if stop.load(Ordering::Acquire) || Instant::now() > until {
            let _ = asked.Cancel();
            return Err(Error::from_hresult(windows::Win32::Foundation::E_ABORT));
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    asked.GetResults()
}
/// Windows refuses while players come and go. Without another try there would be no music until the next start.
fn wait_retry(wait: Duration, stop: &AtomicBool) -> bool {
    let until = Instant::now() + wait;
    while !stop.load(Ordering::Acquire) && Instant::now() < until {
        std::thread::park_timeout(until.saturating_duration_since(Instant::now()));
    }
    !stop.load(Ordering::Acquire)
}
fn manager(stop: &AtomicBool) -> Option<Manager> {
    for wait in [0, 1, 2, 5, 15, 60, 300] {
        if !wait_retry(Duration::from_secs(wait), stop) {
            return None;
        }
        if let Ok(m) = answer(Manager::RequestAsync(), stop) {
            return Some(m);
        }
    }
    None
}

const TICKS: f64 = 1e7;

fn cover(r: &IRandomAccessStreamReference, stop: &AtomicBool) -> Option<Pixels> {
    let s = answer(r.OpenReadAsync(), stop).ok()?;
    let rd = DataReader::CreateDataReader(&s.GetInputStreamAt(0).ok()?).ok()?;
    // Some players do not know the size beforehand, or hand it over in pieces.
    let mut b = vec![];
    loop {
        let (at, n) = (b.len(), answer::<u32>(rd.LoadAsync(1 << 16).and_then(|a| a.cast()), stop).ok()? as usize);
        if n == 0 {
            return image::decode(&b, 400).ok();
        }
        if at + n > 20_000_000 {
            return None;
        }
        b.resize(at + n, 0);
        rd.ReadBytes(&mut b[at..]).ok()?;
    }
}

static QUIET: Mutex<Vec<String>> = Mutex::new(vec![]);
/// These players only come up when no other one plays. `Cmd::Sessions` makes it count at once.
pub fn quiet(players: &[String]) {
    *QUIET.lock().unwrap() = players.to_vec();
}
/// Whose music to follow. Windows says who is `current`; if that is a quiet one, whoever plays comes first, or the one `before`.
fn follow<'a>(current: &'a str, before: &'a str, players: &'a [Player], quiet: &[String]) -> &'a str {
    let loud = |p: &&Player| !quiet.contains(&p.app);
    if !quiet.iter().any(|q| q == current) {
        return current;
    }
    let plays = players.iter().filter(loud).find(|p| p.playing);
    plays.or_else(|| players.iter().filter(loud).find(|p| p.app == before)).map_or(current, |p| &p.app)
}

struct Watch {
    session: Session,
    tokens: [Option<i64>; 3],
}
impl Watch {
    fn new(session: Session, tx: &Sender<Cmd>) -> Result<Watch> {
        let send = |c: Cmd| {
            let tx = tx.clone();
            move || {
                let _ = tx.send(c);
                Ok(())
            }
        };
        let (a, b, c) = (send(Cmd::Song), send(Cmd::Changed), send(Cmd::Changed));
        let mut watch = Watch { session, tokens: [None; 3] };
        watch.tokens[0] = Some(watch.session.MediaPropertiesChanged(&TypedEventHandler::new(move |_, _| a()))?);
        watch.tokens[1] = Some(watch.session.PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| b()))?);
        watch.tokens[2] = Some(watch.session.TimelinePropertiesChanged(&TypedEventHandler::new(move |_, _| c()))?);
        Ok(watch)
    }
}
impl Drop for Watch {
    fn drop(&mut self) {
        if let Some(t) = self.tokens[0] {
            let _ = self.session.RemoveMediaPropertiesChanged(t);
        }
        if let Some(t) = self.tokens[1] {
            let _ = self.session.RemovePlaybackInfoChanged(t);
        }
        if let Some(t) = self.tokens[2] {
            let _ = self.session.RemoveTimelinePropertiesChanged(t);
        }
    }
}

fn name(s: &Session) -> String {
    s.SourceAppUserModelId().map(|h| h.to_string()).unwrap_or_default()
}
/// The place of a player among all of them. Windows may hand out another object for the same one; then its name tells, if it is
/// the only one of that name. A browser can have several.
fn place<T: PartialEq>(all: &[T], one: &T, app: &str, name: impl Fn(&T) -> String) -> Option<usize> {
    all.iter().position(|x| x == one).or_else(|| {
        let mut same = (0..all.len()).filter(|i| name(&all[*i]) == app);
        same.next().filter(|_| same.next().is_none())
    })
}

fn read(s: &Session, song: &(String, String, Option<Arc<Pixels>>), all: &[Session]) -> Result<Track> {
    let i = s.GetPlaybackInfo()?;
    let c = i.Controls()?;
    let t = s.GetTimelineProperties()?;
    let playing = i.PlaybackStatus()? == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing;
    let end = t.EndTime()?.Duration as f64 / TICKS - t.StartTime()?.Duration as f64 / TICKS;
    // The position is as old as its timestamp says.
    let stamp = t.LastUpdatedTime()?.UniversalTime as f64 / TICKS - 11_644_473_600.0;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    let age = if playing && stamp > 1e9 { (now - stamp).clamp(0.0, 6.0 * 3600.0) } else { 0.0 };
    Ok(Track {
        app: name(s),
        title: song.0.clone(),
        artist: song.1.clone(),
        cover: song.2.clone(),
        playing,
        position: (t.Position()?.Duration as f64 / TICKS + age).max(0.0),
        duration: end.max(0.0),
        at: Instant::now(),
        can_next: c.IsNextEnabled()?,
        can_prev: c.IsPreviousEnabled()?,
        can_seek: c.IsPlaybackPositionEnabled()? && end > 0.0,
        source: place(all, s, &name(s), name),
        sources: all.len(),
    })
}

pub struct Worker {
    pub id: u64,
    tx: Sender<Cmd>,
    stopping: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}
impl Worker {
    pub fn stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }
    pub fn finished(&self) -> bool {
        self.join.as_ref().is_none_or(|j| j.is_finished())
    }
    pub fn send(&self, cmd: Cmd) {
        if !self.stopping() {
            let _ = self.tx.send(cmd);
        }
    }
    pub fn stop(&self) {
        if !self.stopping.swap(true, Ordering::AcqRel) {
            let _ = self.tx.send(Cmd::Stop);
            if let Some(join) = &self.join {
                join.thread().unpark();
            }
        }
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.stop();
    }
}
static WORKER_ID: AtomicU64 = AtomicU64::new(0);
static PLAYER_ID: AtomicU64 = AtomicU64::new(0);

pub fn start(post: Post<(u64, Option<Track>)>, post_players: Post<(u64, Vec<Player>)>) -> Worker {
    let id = WORKER_ID.fetch_add(1, Ordering::Relaxed) + 1;
    let (tx, rx) = channel();
    let own = tx.clone();
    let stopping = Arc::new(AtomicBool::new(false));
    let stop = stopping.clone();
    let join = std::thread::Builder::new()
        .name("media".into())
        .stack_size(512 * 1024)
        .spawn(move || {
            struct ComGuard;
            impl Drop for ComGuard {
                fn drop(&mut self) {
                    unsafe {
                        windows::Win32::System::Com::CoUninitialize();
                    }
                }
            }
            if unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED) }.is_err() {
                return;
            }
            let _com = ComGuard;
            if stop.load(Ordering::Acquire) {
                return;
            }
            let Some(m) = manager(&stop) else { return };
            let send = own.clone();
            let tok_cur = m.CurrentSessionChanged(&TypedEventHandler::new(move |_, _| {
                let _ = send.send(Cmd::Sessions);
                Ok(())
            }));
            let send = own.clone();
            let tok_all = m.SessionsChanged(&TypedEventHandler::new(move |_, _| {
                let _ = send.send(Cmd::Sessions);
                Ok(())
            }));
            let mut watch: Option<Watch> = None;
            let mut picked: Option<(Session, String)> = None;
            let mut song = (String::new(), String::new(), None);
            // Has a missing cover been asked for a second time?
            let mut again = false;
            let mut last: Option<Track> = None;
            let (mut news, mut wish) = (News { sessions: true, ..Default::default() }, None);
            let mut transports = Vec::new();
            let mut players = Vec::new();
            let mut all: Vec<Session> = vec![];
            while !stop.load(Ordering::Acquire) {
                if news.sessions {
                    all = m.GetSessions().map(|v| v.into_iter().collect()).unwrap_or_default();
                    // Windows also says so when only the current player changes: a session that is still there keeps its key
                    // and its subscription. A stale preview click must never control a replacement session.
                    let mut old = std::mem::take(&mut transports);
                    transports = all
                        .iter()
                        .filter_map(|s| match old.iter().position(|t: &Transport| t.session == *s) {
                            Some(i) => Some(old.swap_remove(i)),
                            None => {
                                let key = PLAYER_ID.fetch_add(1, Ordering::Relaxed) + 1;
                                Transport::new(key, s.clone(), &own).ok()
                            }
                        })
                        .collect();
                }
                if let Some(Cmd::Preview(key, button)) = wish {
                    if let Some(p) = transports.iter().find(|p| p.key == key) {
                        let _ = p.press(button);
                    }
                }
                if news.sessions || news.players {
                    let next: Vec<_> = transports.iter().filter_map(|p| p.state().ok()).collect();
                    if players != next {
                        players = next;
                        if !stop.load(Ordering::Acquire) {
                            post_players((id, players.clone()));
                        }
                    }
                }
                let other = match wish {
                    Some(Cmd::Source(i)) => all.get(i).map(|s| (s.clone(), name(s))),
                    _ => None,
                };
                let turn = other.is_some();
                picked = other.or(picked);
                let quiet = QUIET.lock().unwrap().clone();
                if news.sessions || turn || watch.is_none() || news.players && !quiet.is_empty() {
                    let of = |app: &str| all.iter().find(|s| name(s) == app).cloned();
                    let before = watch.as_ref().map(|w| name(&w.session)).unwrap_or_default();
                    let chosen = picked.as_ref().and_then(|(s, app)| Some(all[place(&all, s, app, name)?].clone())).or_else(|| {
                        let current = m.GetCurrentSession().ok()?;
                        let id = name(&current);
                        let app = follow(&id, &before, &players, &quiet);
                        if app == id {
                            Some(current)
                        } else {
                            of(app)
                        }
                    });
                    // Without news of sessions they are the ones they were, whatever object Windows hands out for them.
                    let same = matches!((&watch, &chosen), (Some(w), Some(c)) if w.session == *c || !news.sessions && !turn && name(c) == before);
                    if !same {
                        watch = chosen.and_then(|c| Watch::new(c, &own).ok());
                        news.song = true;
                    }
                }
                if let Some(w) = &watch {
                    let s = &w.session;
                    let _ = match wish {
                        Some(Cmd::Toggle) => s.TryTogglePlayPauseAsync().map(|_| ()),
                        Some(Cmd::Next) => s.TrySkipNextAsync().map(|_| ()),
                        Some(Cmd::Prev) => s.TrySkipPreviousAsync().map(|_| ()),
                        Some(Cmd::Seek(t)) => s.TryChangePlaybackPositionAsync((t * TICKS) as i64).map(|_| ()),
                        _ => Ok(()),
                    };
                    if !(news.song || again || song.0.is_empty()) && song.2.is_none() {
                        (news.song, again) = (true, true);
                    }
                    if news.song {
                        if let Ok(p) = answer(s.TryGetMediaPropertiesAsync(), &stop) {
                            let title = p.Title().map(|t| t.to_string()).unwrap_or_default();
                            let artist = p.Artist().map(|t| t.to_string()).unwrap_or_default();
                            let new = p.Thumbnail().ok().and_then(|t| cover(&t, &stop));
                            // Keep the same picture object when nothing changed, so nothing is redrawn.
                            let keep = song.0 == title && song.1 == artist && song.2.as_deref() == new.as_ref();
                            if !keep {
                                again &= song.0 == title && song.1 == artist;
                                song = (title, artist, new.map(Arc::new));
                            }
                        }
                    }
                } else {
                    song = Default::default();
                }
                let now = watch.as_ref().and_then(|w| read(&w.session, &song, &all).ok()).filter(|t| !t.title.is_empty());
                if now != last {
                    last = now.clone();
                    if !stop.load(Ordering::Acquire) {
                        post((id, now));
                    }
                }
                (news, wish) = match rx.recv() {
                    Ok(Cmd::Stop) | Err(_) => break,
                    Ok(c) => gather(c, &rx),
                };
            }
            drop(watch);
            drop(transports);
            if let Ok(t) = tok_cur {
                let _ = m.RemoveCurrentSessionChanged(t);
            }
            if let Ok(t) = tok_all {
                let _ = m.RemoveSessionsChanged(t);
            }
        })
        .ok();
    Worker { id, tx, stopping, join }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stop_wakes_backoff_even_with_an_internal_sender() {
        let (tx, rx) = channel();
        let own = tx.clone();
        let stopping = Arc::new(AtomicBool::new(false));
        let stop = stopping.clone();
        let join = std::thread::spawn(move || {
            let _own = own;
            assert!(!wait_retry(Duration::from_secs(300), &stop));
            assert_eq!(rx.recv_timeout(Duration::from_secs(1)), Ok(Cmd::Stop));
        });
        let mut w = Worker { id: 1, tx, stopping, join: Some(join) };
        w.stop();
        w.stop();
        assert!(w.stopping());
        w.join.take().unwrap().join().unwrap();
    }

    #[test]
    fn a_quiet_player_leaves_the_place_to_another() {
        let player = |app: &str, playing| Player { key: 0, app: app.into(), playing, can_play_pause: true, can_prev: true, can_next: true };
        let quiet = ["video".to_string()];
        let both = [player("video", true), player("songs", true)];
        assert_eq!(follow("video", "", &both, &[]), "video");
        assert_eq!(follow("video", "", &both, &quiet), "songs");
        assert_eq!(follow("songs", "", &both, &quiet), "songs");
        // Paused, it stays until something else plays.
        let paused = [player("video", true), player("songs", false), player("radio", false)];
        assert_eq!(follow("video", "songs", &paused, &quiet), "songs");
        assert_eq!(follow("video", "", &paused, &quiet), "video");
    }
    #[test]
    fn a_player_is_found_by_its_name_only_if_that_is_its_own() {
        let name = |s: &(i32, &str)| s.1.to_string();
        let all = [(1, "browser"), (2, "browser"), (3, "songs")];
        assert_eq!(place(&all, &(2, "browser"), "browser", name), Some(1));
        assert_eq!(place(&all, &(7, "songs"), "songs", name), Some(2));
        assert_eq!(place(&all, &(7, "browser"), "browser", name), None);
        assert_eq!(place(&all, &(7, "radio"), "radio", name), None);
    }
    #[test]
    fn news_come_together_and_wishes_at_once() {
        let (tx, rx) = channel();
        [Cmd::Players, Cmd::Changed, Cmd::Song, Cmd::Changed].iter().for_each(|c| tx.send(*c).unwrap());
        assert_eq!(gather(Cmd::Changed, &rx), (News { players: true, song: true, sessions: false }, None));
        [Cmd::Toggle, Cmd::Changed].iter().for_each(|c| tx.send(*c).unwrap());
        assert_eq!(gather(Cmd::Sessions, &rx), (News { sessions: true, ..Default::default() }, Some(Cmd::Toggle)));
        assert_eq!(rx.try_recv(), Ok(Cmd::Changed), "what came later is still there");
    }
}
