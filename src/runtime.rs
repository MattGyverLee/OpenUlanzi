//! The deck loop, shared by the GUI and the headless runner.
use crate::accessory::Accessories;
use crate::config::{Action, Config, Display, PluginView, Visual};
use crate::device::{self, Deck};
use crate::engine::Engine;
use crate::obs::{Obs, ObsState};
use crate::plugin::{PluginState, Plugins};
use crate::protocol::{self, Input, CMD_BRIGHTNESS, CMD_LOCK, CMD_SMALL_WINDOW, CMD_UNLOCK, WIDE};
use crate::{browser, platform, render::Renderer};
use anyhow::Result;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

const KEEP_ALIVE: Duration = Duration::from_secs(5);
const HOUSEKEEPING: Duration = Duration::from_secs(1);
const LOCK_CHECK: Duration = Duration::from_millis(100);
/// Pressing the deck can't turn the screens on, so it stays usable this long without them.
const DECK_ONLY_AWAKE: Duration = Duration::from_secs(30);
/// The D200X answers the sleep command with reports Windows counts as user input, so input
/// this soon after the deck went to sleep is the deck's own echo, not someone coming back.
const SLEEP_ECHO: Duration = Duration::from_secs(2);
const STATS_REFRESH: Duration = Duration::from_secs(2);
/// Time a bundle gets to land before the next write. The deck sends no reply when it is done.
const BUNDLE_SETTLE: Duration = Duration::from_millis(300);
/// How often to try the deck again while it is away.
const DECK_RETRY: Duration = Duration::from_secs(2);
/// Between passes while there is no deck, whose reads pace the loop otherwise.
const DECKLESS_POLL: Duration = Duration::from_millis(10);

/// What the deck is doing, for anyone watching it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Status {
    /// Which deck this is about; empty for the headless runner.
    pub device: String,
    pub connected: bool,
    pub locked: bool,
    /// Dark because nobody is at the PC, as opposed to locked.
    pub asleep: bool,
    pub profile: String,
    pub page: String,
    /// Layers currently held, oldest first.
    pub layers: Vec<String>,
    pub view: Vec<(u8, Visual)>,
    pub volume: Option<VolumePopup>,
    pub obs: ObsState,
    pub plugins: Vec<PluginState>,
    /// Kinds of accessory this deck is reading, like `vibekey`.
    pub accessories: Vec<String>,
    /// Whether the browser extension that finds open tabs is connected.
    pub browser: bool,
}

/// The latest app volume change, for the on-screen popup.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct VolumePopup {
    /// Grows with every change, so the same level twice still shows.
    pub id: u64,
    pub exe: String,
    /// Percent, or None when the app has no audio session yet.
    pub level: Option<u8>,
}

/// Popup ids are shared by all decks, so the newest change is always the highest.
static POPUP_ID: AtomicU64 = AtomicU64::new(0);

struct App<F> {
    device: Option<String>,
    path: PathBuf,
    modified: Option<SystemTime>,
    engine: Engine,
    renderer: Renderer,
    started: Instant,
    brightness: u8,
    locked: bool,
    asleep: bool,
    /// When idle put the deck to sleep.
    slept_at: Option<Instant>,
    last_deck_input: Instant,
    wake: Arc<AtomicBool>,
    on_status: F,
    published: Option<Status>,
    /// Steps of running sequences, and whether their sequence blocks input.
    steps: (Sender<(Action, bool)>, Receiver<(Action, bool)>),
    volume: Option<VolumePopup>,
    obs: Obs,
    plugins: Arc<Plugins>,
    /// The plugin views last reported as on this deck.
    plugin_views: HashSet<PluginView>,
    /// Which of the plugins' drawings the engine has.
    surfaces_seen: u64,
    wide: Option<Display>,
    /// A bundle the firmware may still be unpacking.
    in_flight: Option<Instant>,
    /// The wide screen needs its small-window command once that bundle lands.
    wide_due: bool,
    wide_shown: String,
    last_stats: Instant,
    stats: platform::Stats,
    /// They add controls to this deck's profiles, and work while it is away too.
    accessories: Option<Accessories>,
}

/// What the wide face shows of `now`; when it changes, the face is due again. The digital faces
/// only draw the time they were sent, while the dial keeps its own and blinks when re-sent.
fn shown(display: Display, now: &platform::Now) -> String {
    match display {
        Display::Time | Display::TimeDate | Display::TimeWeekday | Display::DateTimeWeekday => {
            format!("{} {}", now.date, &now.time[..5])
        }
        _ => now.date.clone(),
    }
}

/// The last PC input came within SLEEP_ECHO of the deck going to sleep `asleep_for` ago.
fn sleep_echo(asleep_for: Duration, pc_idle: Duration) -> bool {
    asleep_for.saturating_sub(pc_idle) < SLEEP_ECHO
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn set_brightness(deck: &mut Deck, value: u8) -> Result<()> {
    deck.command(CMD_BRIGHTNESS, value.to_string().as_bytes())
}

impl<F: FnMut(&Status)> App<F> {
    fn now(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn publish(&mut self, connected: bool) {
        let status = Status {
            device: self.device.clone().unwrap_or_default(),
            connected,
            locked: self.locked,
            asleep: self.asleep,
            profile: self.engine.profile_name().to_string(),
            page: self.engine.page_name().to_string(),
            layers: self.engine.active_layers(),
            view: self.engine.view(),
            volume: self.volume.clone(),
            obs: self.obs.state(),
            plugins: self.plugins.state(),
            accessories: self.accessories.as_ref().map(Accessories::connected).unwrap_or_default(),
            browser: browser::connected(),
        };
        if self.published.as_ref() != Some(&status) {
            (self.on_status)(&status);
            self.published = Some(status);
        }
    }

    fn change_app_volume(&mut self, change: impl Fn(&str) -> Result<Option<u8>>) -> Result<()> {
        let Some(window) = platform::foreground_window() else { return Ok(()) };
        let level = change(&window.exe)?;
        let id = POPUP_ID.fetch_add(1, Ordering::Relaxed) + 1;
        self.volume = Some(VolumePopup { id, exe: window.exe, level });
        Ok(())
    }

    /// `deck` is None while only accessories are connected; deck commands are then skipped.
    fn run_action(&mut self, deck: Option<&mut Deck>, action: Action) -> Result<()> {
        // An action failing is the user's to read about, not a reason to drop the deck.
        let outcome = match &action {
            Action::Hotkey(h) => platform::send_hotkey(h.keys(), h.gap()),
            Action::KeyDown(keys) => platform::key_down(keys),
            Action::KeyUp(keys) => platform::key_up(keys),
            Action::ReleaseKeys => platform::release_held(),
            Action::Open(open) if browser::is_web(open.target()) => {
                let (target, cfg) = (open.target(), &self.engine.cfg);
                let tab = if cfg.switch_to_open_tab && open.may_switch() { browser::switch_to(target) } else { None };
                match tab {
                    Some(title) => {
                        // Waits for the window's title to follow the tab, so not on the deck's thread.
                        let browser = cfg.browser.clone();
                        std::thread::spawn(move || platform::raise_browser(&title, &browser));
                        Ok(())
                    }
                    None => platform::open_web(browser::address(target), &cfg.browser),
                }
            }
            Action::Open(open) => platform::open(open.target()),
            Action::Brightness(delta) => {
                self.brightness = (self.brightness as i32 + delta).clamp(0, 100) as u8;
                let value = self.brightness;
                return deck.map_or(Ok(()), |deck| set_brightness(deck, value));
            }
            Action::Text(text) => platform::send_text(text),
            Action::ScrollUp(notches) => platform::scroll(*notches as i32, false),
            Action::ScrollDown(notches) => platform::scroll(-(*notches as i32), false),
            Action::ScrollLeft(notches) => platform::scroll(-(*notches as i32), true),
            Action::ScrollRight(notches) => platform::scroll(*notches as i32, true),
            Action::Close(program) => platform::close(program),
            Action::AppVolume(percent) => self.change_app_volume(|exe| platform::step_app_volume(exe, *percent)),
            Action::AppVolumeReset => self.change_app_volume(platform::reset_app_volume),
            Action::PlaySound(path) => platform::play_sound(path),
            Action::StopSound => {
                platform::stop_sound();
                Ok(())
            }
            Action::Obs(request) => {
                self.obs.run(request.clone());
                Ok(())
            }
            Action::Plugin { id, action, params } => {
                self.plugins.run(id, action, params);
                Ok(())
            }
            Action::Sequence(steps) => {
                // Delays must not stall the deck, so only the waiting happens on this thread.
                let (steps, sender) = (steps.clone(), self.steps.0.clone());
                // shortcut: a sequence nested in a blocking one does not inherit it; pass the flag
                // along if nested sequences ever need to run past a block.
                let blocker = steps.iter().any(|s| s.runs(&Action::BlockInput));
                // shortcut: a nested sequence without key_down never lets go of the outer one's keys,
                // but one with key_down lets go of all of them when it ends.
                let holds = steps.iter().any(|s| matches!(s, Action::KeyDown(_)));
                std::thread::spawn(move || {
                    for step in steps {
                        if let Action::Delay(ms) = step {
                            std::thread::sleep(Duration::from_millis(ms));
                        } else if sender.send((step, blocker)).is_err() {
                            break;
                        }
                    }
                    // Through the deck's thread, after the steps queued before it.
                    if holds && sender.send((Action::ReleaseKeys, blocker)).is_err() {
                        let _ = platform::release_held();
                    }
                });
                Ok(())
            }
            _ => Ok(()), // pages, toggles and the like end in the engine
        };
        if let Err(e) = outcome {
            eprintln!("action failed: {e:#}");
        }
        Ok(())
    }

    /// Repaint only cells that differ from what the deck shows, one bundle at a time: anything that
    /// changes meanwhile is picked up by the next call, so the latest state wins.
    fn paint(&mut self, deck: &mut Deck, painted: &mut HashMap<u8, Visual>) -> Result<()> {
        if let Some(sent) = self.in_flight {
            if sent.elapsed() < BUNDLE_SETTLE {
                return Ok(());
            }
            self.in_flight = None;
            if std::mem::take(&mut self.wide_due) {
                self.send_wide(deck)?;
            }
        }
        let black = Visual { background: "#000000".into(), ..Default::default() };
        let mut view: HashMap<u8, Visual> = self.engine.view().into_iter().collect();
        let mut wide = view.remove(&WIDE).unwrap_or_default();
        if self.locked {
            view.values_mut().for_each(|v| *v = black.clone());
            wide = painted.get(&WIDE).cloned().unwrap_or(wide);
        }
        let changed: Vec<(u8, Visual)> = view.into_iter().filter(|(i, v)| painted.get(i) != Some(v)).collect();
        if changed.is_empty() && painted.get(&WIDE) == Some(&wide) {
            return Ok(());
        }

        let mut pngs = Vec::with_capacity(changed.len());
        for (index, visual) in &changed {
            pngs.push((*index, self.renderer.png(visual, false)?.to_vec()));
        }
        let cells: Vec<(u8, &[u8])> = pngs.iter().map(|(i, p)| (*i, p.as_slice())).collect();
        let firmware = wide.display.mode() != Display::Image.mode();
        let image = if !firmware {
            Some(self.renderer.png(&wide, true)?.to_vec())
        } else if !wide.image.is_empty() {
            // The firmware draws its clock over the picture, so only the picture goes under it.
            let under = Visual { image: wide.image.clone(), image_crop: wide.image_crop, background: wide.background.clone(), ..Default::default() };
            Some(self.renderer.png(&under, true)?.to_vec())
        } else {
            None
        };
        let cell = protocol::Wide { mode: wide.display.mode(), image: image.as_deref() };
        deck.bundle(&protocol::build_bundle(&cells, cell)?, painted.is_empty())?;
        self.in_flight = Some(Instant::now());
        // A firmware face has to be re-sent after any bundle, since the bundle names its cell.
        self.wide_due = firmware || self.wide != Some(wide.display);
        self.wide = Some(wide.display);
        painted.extend(changed);
        painted.insert(WIDE, wide);
        Ok(())
    }

    fn sync_plugins(&mut self) {
        let views = self.engine.plugin_views();
        if views != self.plugin_views {
            self.plugin_views = views.clone();
            self.plugins.show(self.device.as_deref().unwrap_or_default(), views);
        }
        if let Some(surfaces) = self.plugins.surfaces(&mut self.surfaces_seen) {
            self.engine.set_surfaces(surfaces);
        }
    }

    fn clock(&self) -> platform::Now {
        let cfg = &self.engine.cfg;
        platform::now(&cfg.date_format, &cfg.weekday_format)
    }

    fn send_wide(&mut self, deck: &mut Deck) -> Result<()> {
        let display = self.wide.unwrap_or_default();
        let now = self.clock();
        let suffix = match display {
            Display::DateTimeWeekday => format!("{} {}", now.date, now.weekday),
            Display::TimeWeekday => now.weekday.clone(),
            Display::TimeDate => now.date.clone(),
            _ => String::new(),
        };
        let (cpu, ram) = self.stats.sample();
        let twelve = self.engine.cfg.twelve_hour;
        self.wide_shown = shown(display, &now);
        self.last_stats = Instant::now();
        deck.command(CMD_SMALL_WINDOW, &protocol::small_window(display.mode(), cpu, ram, &now.time, twelve, &suffix))
    }

    fn reload_if_changed(&mut self) {
        let stamp = modified(&self.path);
        if stamp == self.modified {
            return;
        }
        self.modified = stamp;
        match Config::load(&self.path) {
            Ok(cfg) => {
                self.renderer.forget_images(); // an icon file may have changed behind the same path
                // Only a changed setting applies, so saving anything else keeps what the knobs set.
                if cfg.brightness != self.engine.cfg.brightness {
                    self.brightness = cfg.brightness;
                }
                if cfg.obs != self.engine.cfg.obs {
                    self.obs.configure(cfg.obs.clone());
                }
                self.engine.reload(cfg);
                println!("config reloaded");
            }
            Err(e) => eprintln!("config not reloaded, keeping the old one: {e:#}"),
        }
    }

    fn takeover(&mut self, deck: &mut Deck) -> Result<HashMap<u8, Visual>> {
        set_brightness(deck, self.current_brightness())?;
        self.wide = None;
        self.in_flight = None;
        self.wide_due = false;
        Ok(HashMap::new())
    }

    fn housekeeping(&mut self, deck: &mut Deck, painted: &mut HashMap<u8, Visual>) -> Result<()> {
        let clock_style = |cfg: &Config| (cfg.twelve_hour, cfg.date_format.clone(), cfg.weekday_format.clone());
        let style = clock_style(&self.engine.cfg);
        let brightness = self.current_brightness();
        self.reload_if_changed();
        if self.current_brightness() != brightness {
            set_brightness(deck, self.current_brightness())?;
        }
        if clock_style(&self.engine.cfg) != style {
            *painted = self.takeover(deck)?;
        }
        let stale_stats = self.wide == Some(Display::Stats) && self.last_stats.elapsed() >= STATS_REFRESH;
        if stale_stats || self.wide.is_some_and(|d| shown(d, &self.clock()) != self.wide_shown) {
            self.send_wide(deck)?;
        }
        if deck.last_write.elapsed() >= KEEP_ALIVE {
            set_brightness(deck, self.current_brightness())?;
        }
        Ok(())
    }

    fn current_brightness(&self) -> u8 {
        if self.locked { self.engine.cfg.locked_brightness } else { self.brightness }
    }

    fn check_lock(&mut self, deck: Option<&mut Deck>) -> Result<()> {
        let Some(deck) = deck else {
            // Without a deck there are no screens to darken, so only a locked PC counts, and the
            // first press after a while away still does what it says.
            self.slept_at = None;
            self.asleep = false;
            let locked = platform::session_locked();
            if locked != self.locked {
                self.locked = locked;
                self.engine.release_all();
                let _ = platform::release_held();
            }
            return Ok(());
        };
        let limit = Duration::from_secs(self.engine.cfg.sleep_minutes as u64 * 60);
        let mut pc_idle = platform::idle_time();
        if self.slept_at.is_some_and(|at| sleep_echo(at.elapsed(), pc_idle)) {
            pc_idle = pc_idle.max(limit);
        }
        let idle = pc_idle.min(self.last_deck_input.elapsed());
        let screens_off = self.engine.cfg.sleep_with_display
            && platform::display_off()
            && self.last_deck_input.elapsed() >= DECK_ONLY_AWAKE;
        let idle_sleep = !limit.is_zero() && idle >= limit;
        self.slept_at = if idle_sleep { self.slept_at.or(Some(Instant::now())) } else { None };
        self.asleep = screens_off || idle_sleep;
        let locked = platform::session_locked() || self.asleep;
        if locked != self.locked {
            self.locked = locked;
            self.engine.release_all();
            let _ = platform::release_held(); // a button's release will no longer reach its keys
            deck.command(if locked { CMD_LOCK } else { CMD_UNLOCK }, &[])?;
            set_brightness(deck, self.current_brightness())?;
        }
        Ok(())
    }

    fn follow_focus(&mut self) {
        // Editing the deck in our own window must not change what's on it.
        let window = platform::foreground_window().filter(|w| !w.exe.ends_with("openulanzi-app.exe"));
        if let Some(window) = window {
            self.engine.focus_changed(&window);
        }
    }

    fn run_steps(&mut self, mut deck: Option<&mut Deck>) -> Result<()> {
        while let Ok((step, blocker)) = self.steps.1.try_recv() {
            // Past the engine, which would drop it while input is blocked and leave keys down.
            if step == Action::ReleaseKeys {
                self.run_action(deck.as_deref_mut(), step)?;
                continue;
            }
            for action in self.engine.perform(step, blocker) {
                self.run_action(deck.as_deref_mut(), action)?;
            }
        }
        Ok(())
    }

    /// A press on the deck or an accessory. While locked it only counts as someone being back.
    fn handle_input(&mut self, mut deck: Option<&mut Deck>, input: Input) -> Result<()> {
        self.last_deck_input = Instant::now();
        if !self.locked {
            for action in self.engine.input(input, self.now(), &platform::foreground_window) {
                self.run_action(deck.as_deref_mut(), action)?;
            }
        }
        Ok(())
    }

    /// Until it is time to look for the deck again. Accessories work without it, following the
    /// focused app's profile as usual, but only while no deck at all is plugged in: one that is
    /// gets them instead.
    fn without_deck(&mut self, wait: Duration) {
        if device::list().unwrap_or_default().is_empty() {
            self.accessories.get_or_insert_with(Accessories::start);
        } else {
            self.accessories = None;
        }
        let end = Instant::now() + wait;
        let mut last_housekeeping = Instant::now();
        let _ = self.check_lock(None);
        let mut last_lock_check = Instant::now();
        while Instant::now() < end {
            // Errors here are only ever an action's, and those are reported where they happen.
            for input in self.accessories.as_ref().map(Accessories::inputs).unwrap_or_default() {
                let _ = self.handle_input(None, input);
            }
            if last_lock_check.elapsed() >= LOCK_CHECK {
                last_lock_check = Instant::now();
                let _ = self.check_lock(None);
                self.follow_focus();
            }
            let _ = self.run_steps(None);
            for action in self.engine.tick(self.now(), &platform::foreground_window) {
                let _ = self.run_action(None, action);
            }
            self.sync_plugins();
            self.publish(false);
            if self.wake.swap(false, Ordering::Relaxed) || last_housekeeping.elapsed() >= HOUSEKEEPING {
                last_housekeeping = Instant::now();
                self.reload_if_changed();
            }
            std::thread::sleep(DECKLESS_POLL);
        }
    }

    /// Runs until the deck errors out, which usually means it was unplugged or the PC slept.
    fn session(&mut self, deck: &mut Deck) -> Result<()> {
        let mut painted = self.takeover(deck)?;
        self.stats.sample();
        let mut last_housekeeping = Instant::now();
        let mut last_lock_check = Instant::now();
        loop {
            // Drain everything queued, then paint once: latest state wins, never a backlog.
            let mut next = deck.read(10)?;
            while let Some(input) = next {
                if self.locked {
                    // The firmware lights the screen again on any press.
                    set_brightness(deck, self.current_brightness())?;
                }
                self.handle_input(Some(&mut *deck), input)?;
                next = deck.read(0)?;
            }
            for input in self.accessories.as_ref().map(Accessories::inputs).unwrap_or_default() {
                self.handle_input(Some(&mut *deck), input)?;
            }
            if last_lock_check.elapsed() >= LOCK_CHECK {
                last_lock_check = Instant::now();
                self.check_lock(Some(&mut *deck))?;
                self.follow_focus();
            }
            self.run_steps(Some(&mut *deck))?;
            for action in self.engine.tick(self.now(), &platform::foreground_window) {
                self.run_action(Some(&mut *deck), action)?;
            }
            self.sync_plugins();
            self.paint(deck, &mut painted)?;
            self.publish(true);
            if self.wake.swap(false, Ordering::Relaxed) || last_housekeeping.elapsed() >= HOUSEKEEPING {
                last_housekeeping = Instant::now();
                self.housekeeping(deck, &mut painted)?;
            }
        }
    }
}

/// Owns the deck forever, reconnecting as needed. Set `wake` after saving the config to apply it
/// at once instead of on the next poll. Returns only if the config can't be read at startup.
pub fn run(
    path: PathBuf,
    device: Option<String>,
    plugins: Arc<Plugins>,
    wake: Arc<AtomicBool>,
    on_status: impl FnMut(&Status),
) -> Result<()> {
    let cfg = Config::load(&path)?;
    platform::watch_display();
    // Always on, so the extension is already connected by the time the setting is switched on.
    browser::listen();
    let mut app = App {
        device,
        modified: modified(&path),
        renderer: Renderer::new(path.parent().unwrap_or(Path::new(".")).to_path_buf()),
        brightness: cfg.brightness,
        obs: Obs::start(cfg.obs.clone()),
        plugins,
        plugin_views: HashSet::new(),
        surfaces_seen: 0,
        engine: Engine::new(cfg),
        started: Instant::now(),
        path,
        locked: false,
        asleep: false,
        slept_at: None,
        last_deck_input: Instant::now(),
        wake,
        on_status,
        published: None,
        steps: mpsc::channel(),
        volume: None,
        wide: None,
        in_flight: None,
        wide_due: false,
        wide_shown: String::new(),
        last_stats: Instant::now(),
        stats: platform::Stats::default(),
        accessories: None,
    };
    let mut reported = false;
    loop {
        match Deck::open(app.device.as_deref()) {
            Ok(mut deck) => {
                println!("deck connected");
                reported = false;
                // Kept from before the deck came, if they were open: a new reader would find them
                // still claimed by the old one and miss them until its next scan.
                app.accessories.get_or_insert_with(Accessories::start);
                if let Err(e) = app.session(&mut deck) {
                    eprintln!("deck lost: {e:#}");
                }
                app.engine.release_all();
                let _ = platform::release_held();
                app.plugin_views.clear();
                app.plugins.show(app.device.as_deref().unwrap_or_default(), HashSet::new());
            }
            Err(e) if !reported => {
                eprintln!("waiting for deck ({e:#}). Is Ulanzi Studio closed?");
                reported = true;
            }
            Err(_) => {}
        }
        app.reload_if_changed();
        app.without_deck(DECK_RETRY);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_decks_reply_to_sleep_does_not_wake_it() {
        let s = Duration::from_secs;
        assert!(sleep_echo(s(60), s(59)), "input 1 s after sleeping is the deck's reply");
        assert!(!sleep_echo(s(60), s(10)), "input 50 s after sleeping is someone back");
    }

    #[test]
    fn digital_faces_are_due_each_minute_and_the_dial_each_day() {
        let at = |time: &str, date: &str| platform::Now { time: time.into(), date: date.into(), weekday: String::new() };
        let digital = |a, b| shown(Display::TimeDate, &a) != shown(Display::TimeDate, &b);
        let dial = |a, b| shown(Display::Dial, &a) != shown(Display::Dial, &b);
        assert!(!digital(at("10:00:01", "d1"), at("10:00:59", "d1")));
        assert!(digital(at("10:00:59", "d1"), at("10:01:00", "d1")));
        assert!(!dial(at("10:00:59", "d1"), at("10:01:00", "d1")));
        assert!(dial(at("23:59:59", "d1"), at("00:00:00", "d2")));
    }
}
