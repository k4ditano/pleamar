//! The thread that paints. It owns the springs and the clock: it receives intentions,
//! walks through them at the screen's cadence and, when everything is still, stops
//! painting altogether.

use crate::names::NameMap;
use crate::scene::*;
use crate::gpu::{DrawList, Gpu, Sheet, HUD_HEIGHT, N_UNIFORMS};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct Options {
    pub hud: bool,
    pub naive: bool,
    /// Reduced motion: springs settle and gestures show their still face.
    pub reduced_motion: bool,
    /// Without waiting for the screen and without resting: to measure what painting costs.
    pub no_vsync: bool,
    /// What to record on every frame: properties, facts or texts, by name.
    /// It is how you check that an animation lasts as long as it says it lasts.
    pub trace: Vec<String>,
    pub start_time: Instant,
    /// Where the render's own messages arrive: what the compositor inside the
    /// scene (`windows`) is given to talk to it.
    pub to_self: std::sync::mpsc::Sender<ToRender>,
    /// The card made while the program started, for the first surface (`gpu::Early`).
    pub early: Option<crate::gpu::Early>,
}

/// A window of the compositor inside the scene, as the render knows it: where
/// the window itself is in its main surface, its pieces, and the size it was
/// last told to have.
#[derive(Default)]
struct NestWindow {
    geometry: [i32; 4],
    pieces: Vec<NestPiece>,
    ask: Option<(i32, i32)>,
    /// Whether it was last told it is maximized (`maximized:`).
    maximized: Option<bool>,
}

/// One surface of a window: its layer of the windows' texture, where it goes,
/// and what it shows —pixels kept here, or a buffer of the program's on the
/// card—, and whether that is already on its layer.
struct NestPiece {
    id: u64,
    layer: u32,
    at: (i32, i32),
    size: (u32, u32),
    /// Its pixels, and the part of them it shows (see `WindowPiece`).
    px: (u32, u32),
    src: [f32; 4],
    opaque: bool,
    pixels: Vec<u8>,
    buffer: Option<u64>,
    #[cfg(unix)]
    fresh: Option<crate::scene::DmabufPiece>,
    uploaded: bool,
}

/// The pool of the windows put aside (`send win(k) aside`): on no monitor's
/// stack, never shown, never counted. An identity no stack reaches (they
/// count up from 5), and one a fact holds exactly.
const ASIDE: u32 = 999_999;

/// The workspaces of the scene's windows: which one each window is on, which
/// one each monitor shows, and the window that last had the keyboard on each
/// (monitor, workspace), to give it back when that workspace is shown again.
/// The windows' workspaces: pools, a stack of them per monitor. A pool has
/// an identity that does not change; its number is its turn in its
/// monitor's stack. A monitor always has the one it shows; any other with no
/// window dries up, and the ones after it move up. Past the last one with
/// windows there is always one more, empty, to go to.
struct Desks {
    /// Each slot's pool (0: none yet; `ASIDE`: put aside, on none).
    pool: Vec<u32>,
    /// The slots that hold a window.
    alive: Vec<bool>,
    /// Each monitor's pools, top to bottom.
    stack: [Vec<u32>; 4],
    /// The one each monitor shows.
    shown: [u32; 4],
    /// The one each monitor stopped showing because its windows went to
    /// another monitor (one unplugged, the phone's): when they come back, it
    /// is shown again, as it was left (0: none).
    left: [u32; 4],
    /// The window that last had the keyboard in each pool.
    last: std::collections::HashMap<u32, usize>,
    next: u32,
    // ── the dock ──
    /// Each slot's program (its app id, lowercase), its icon, whether it is
    /// put away, and when it opened (the dock's order).
    apps: Vec<String>,
    icons: Vec<String>,
    names: Vec<String>,
    execs: Vec<String>,
    dialog: Vec<bool>,
    minimized: Vec<bool>,
    /// Floating over the layout (`float`): out of its count, not of the order.
    floating: Vec<bool>,
    /// Opened under `placement manual` and not yet accepted: out of the layout and of the order.
    pending: Vec<bool>,
    born: Vec<u64>,
    stamp: u64,
    focus: Option<usize>,
    /// When each slot last had the keyboard (0: never): the one a program's
    /// dock item goes to.
    touched: Vec<u64>,
    /// `dock programs` (see `Nest::programs`): the docks are one, of every
    /// program with a window anywhere.
    programs: bool,
    /// `workspaces kept` (see `Nest::kept`): an empty one stays.
    kept: bool,
    /// The programs pinned, and each monitor's dock as last worked out.
    pins: Vec<crate::scene::DockPin>,
    items: [Vec<DockItem>; 4],
}

/// An item of a monitor's dock: a program pinned, or one with windows there.
#[derive(Clone, Default)]
struct DockItem {
    key: String,
    pin: Option<usize>,
    icon: String,
    exec: String,
    name: String,
}

impl Default for Desks {
    fn default() -> Self {
        Desks { pool: Vec::new(), alive: Vec::new(), stack: [vec![1], vec![2], vec![3], vec![4]], shown: [1, 2, 3, 4], left: [0; 4], last: Default::default(), next: 5, apps: Vec::new(), icons: Vec::new(), names: Vec::new(), execs: Vec::new(), dialog: Vec::new(), minimized: Vec::new(), floating: Vec::new(), pending: Vec::new(), born: Vec::new(), stamp: 0, focus: None, touched: Vec::new(), programs: false, kept: false, pins: Vec::new(), items: Default::default() }
    }
}

impl Desks {
    fn grow(&mut self, max: usize) {
        if self.pool.len() < max {
            self.pool.resize(max, 0);
            self.alive.resize(max, false);
            self.apps.resize(max, String::new());
            self.icons.resize(max, String::new());
            self.names.resize(max, String::new());
            self.execs.resize(max, String::new());
            self.dialog.resize(max, false);
            self.minimized.resize(max, false);
            self.floating.resize(max, false);
            self.pending.resize(max, false);
            self.born.resize(max, 0);
            self.touched.resize(max, 0);
        }
    }

    /// The windows a monitor's dock is made of and counts: the ones on the
    /// workspace it shows; with `dock programs`, every one there is, on any
    /// monitor and any workspace. As they opened.
    fn docked(&self, screen: usize, screens: &[usize]) -> Vec<usize> {
        if !self.programs {
            return self.here(screen, screens);
        }
        let mut v: Vec<usize> = (0..self.pool.len()).filter(|k| self.alive(*k) && !self.dialog[*k] && self.pool[*k] != ASIDE).collect();
        v.sort_by_key(|k| self.born[*k]);
        v
    }

    /// Whether that slot's window belongs to that dock item.
    fn of_item(&self, slot: usize, item: &DockItem) -> bool {
        let key = &self.apps[slot];
        !key.is_empty() && match item.pin {
            Some(p) => self.pins.get(p).is_some_and(|pin| pin.keys.iter().any(|k| k == key)),
            None => item.key == *key,
        }
    }

    /// The windows on the workspace a monitor shows, as they opened.
    fn here(&self, screen: usize, screens: &[usize]) -> Vec<usize> {
        // (Not a dialog: a file chooser is its program's, and the portal's is nobody's to pin.)
        let mut v: Vec<usize> = (0..self.pool.len()).filter(|k| self.alive(*k) && !self.dialog[*k] && screens.get(*k).copied().unwrap_or(0).min(3) == screen && self.pool[*k] == self.shown[screen]).collect();
        v.sort_by_key(|k| self.born[*k]);
        v
    }

    /// How much is unread for an item: said by its program's name (any of the
    /// names its windows go by, or its own, or its first word: «Telegram Desktop»).
    fn badge(&self, item: &DockItem, badges: &[(String, f32)]) -> f32 {
        let first = |t: &str| t.split(|c: char| !c.is_alphanumeric()).next().unwrap_or("").to_owned();
        let name = item.name.to_lowercase();
        let keys: Vec<&String> = match item.pin {
            Some(p) => self.pins.get(p).map(|pin| pin.keys.iter().collect()).unwrap_or_default(),
            None => vec![&item.key],
        };
        badges.iter().filter(|(a, _)| keys.iter().any(|k| *k == a) || *a == name || (!first(a).is_empty() && first(a) == first(&name))).map(|(_, n)| *n).sum()
    }

    /// A monitor's dock: the programs pinned, then the others with windows
    /// on the workspace it shows, in the order they opened.
    fn work_dock(&mut self, screen: usize, screens: &[usize]) {
        let mut items: Vec<DockItem> = self.pins.iter().enumerate().map(|(k, p)| DockItem { key: p.keys.first().cloned().unwrap_or_default(), pin: Some(k), icon: p.icon.clone(), exec: p.exec.clone(), name: p.name.clone() }).collect();
        for slot in self.docked(screen, screens) {
            if self.apps[slot].is_empty() || items.iter().any(|i| self.of_item(slot, i)) {
                continue;
            }
            let icon = if self.icons[slot].is_empty() { self.apps[slot].clone() } else { self.icons[slot].clone() };
            let name = if self.names[slot].is_empty() { self.apps[slot].clone() } else { self.names[slot].clone() };
            items.push(DockItem { key: self.apps[slot].clone(), pin: None, icon, exec: self.execs[slot].clone(), name });
        }
        items.truncate(crate::scene::DOCK_ITEMS);
        self.items[screen] = items;
    }

    fn pool_of(&self, slot: usize) -> u32 {
        self.pool.get(slot).copied().unwrap_or(0)
    }

    /// Whether that slot's window is put aside (`send win(k) aside`).
    fn aside(&self, slot: usize) -> bool {
        self.pool_of(slot) == ASIDE
    }

    /// A window put aside comes back to the workspace its monitor shows (it
    /// is given the keyboard, or brought forward): true if it was aside.
    fn bring(&mut self, slot: usize, screens: &[usize]) -> bool {
        if !self.aside(slot) {
            return false;
        }
        self.pool[slot] = self.shown[screens.get(slot).copied().unwrap_or(0).min(3)];
        true
    }

    fn alive(&self, slot: usize) -> bool {
        self.alive.get(slot).copied().unwrap_or(false)
    }

    /// Its turn in the monitor's stack, from 1 (0: not there).
    fn index(&self, screen: usize, id: u32) -> usize {
        self.stack[screen.min(3)].iter().position(|p| *p == id).map_or(0, |k| k + 1)
    }

    /// Whether that slot's window is on the pool its monitor shows.
    fn shown_here(&self, slot: usize, screens: &[usize]) -> bool {
        let screen = screens.get(slot).copied().unwrap_or(0).min(3);
        self.pool_of(slot) == self.shown[screen]
    }

    fn holds(&self, screen: usize, id: u32, screens: &[usize]) -> bool {
        (0..self.pool.len()).any(|k| self.alive(k) && screens.get(k).copied().unwrap_or(0).min(3) == screen && self.pool[k] == id)
    }

    /// How many of the monitor's pools hold windows.
    fn used(&self, screen: usize, screens: &[usize]) -> usize {
        self.stack[screen.min(3)].iter().filter(|id| self.holds(screen, **id, screens)).count()
    }

    /// The pool at turn `n` of a monitor: no further than one past the last
    /// that holds windows, which is a new, empty one. (Kept, one past the
    /// last there is: empty ones count.)
    fn at(&mut self, screen: usize, n: usize, screens: &[usize]) -> u32 {
        let s = screen.min(3);
        let most = if self.kept { self.stack[s].len() } else { self.used(s, screens) };
        let n = n.clamp(1, most + 1);
        match self.stack[s].get(n - 1) {
            Some(id) => *id,
            None => {
                let id = self.next;
                self.next += 1;
                self.stack[s].push(id);
                id
            }
        }
    }

    /// The pools with no window dry up, unless shown; the one shown is always there.
    fn compact(&mut self, screens: &[usize]) {
        for s in 0..4 {
            if !self.stack[s].contains(&self.shown[s]) {
                self.stack[s].push(self.shown[s]);
            }
            // (Kept, none dries up: they go when they are closed.)
            if self.kept {
                continue;
            }
            let stack = std::mem::take(&mut self.stack[s]);
            self.stack[s] = stack.into_iter().filter(|id| *id == self.shown[s] || self.holds(s, *id, screens)).collect();
        }
        let live: Vec<u32> = self.stack.iter().flatten().copied().collect();
        self.last.retain(|id, _| live.contains(id));
    }
}

/// Each window's turn in the layout of its own monitor and workspace, how
/// many share them, and the order of the ones shown. A workspace not shown
/// is laid out all the same: its windows are in their places when it slides in.
fn nest_places(scene: &Scene, facts: &mut Facts, texts: &mut [String], to_logic: &Sender<Event>, n: &crate::scene::Nest, order: &[usize], screens: &[usize], desks: &mut Desks) {
    desks.grow(n.max);
    desks.programs = n.programs;
    desks.kept = n.kept;
    desks.compact(screens);
    for s in 0..4 {
        desks.work_dock(s, screens);
    }
    let desks = &*desks;
    let name = &n.name;
    let screen_of = |slot: usize| screens.get(slot).copied().unwrap_or(0);
    let together = |a: usize, b: usize| screen_of(a) == screen_of(b) && desks.pool_of(a) == desks.pool_of(b);
    let shown = |slot: usize| desks.shown_here(slot, screens);
    // One waiting to be accepted (`placement manual`) is in none of it yet.
    let pending = |k: usize| desks.pending.get(k).copied().unwrap_or(false);
    let visible: Vec<usize> = order.iter().copied().filter(|k| shown(*k) && !pending(*k)).collect();
    // A floating window keeps its turn for the keyboard (`order`, `rank`,
    // `count`), but the layout is shared out among the others: as a dialog.
    let floats = |k: usize| desks.floating.get(k).copied().unwrap_or(false);
    let tiled: Vec<usize> = order.iter().copied().filter(|k| !floats(*k) && !pending(*k)).collect();
    for k in 0..n.max {
        let listed = tiled.contains(&k);
        let place = if listed { tiled.iter().take_while(|s| **s != k).filter(|s| together(**s, k)).count() as f32 } else { -1.0 };
        nest_fact(scene, facts, to_logic, &format!("{name}.{k}.place"), place);
        nest_fact(scene, facts, to_logic, &format!("{name}.{k}.among"), if listed { tiled.iter().filter(|s| together(**s, k)).count() as f32 } else { 0.0 });
        nest_fact(scene, facts, to_logic, &format!("{name}.{k}.rank"), visible.iter().position(|s| *s == k).map_or(-1.0, |p| p as f32));
        nest_fact(scene, facts, to_logic, &format!("{name}.{k}.workspace"), desks.index(screen_of(k), desks.pool_of(k)) as f32);
        nest_fact(scene, facts, to_logic, &format!("{name}.{k}.pool"), desks.pool_of(k) as f32);
        nest_fact(scene, facts, to_logic, &format!("{name}.{k}.aside"), desks.aside(k) as u8 as f32);
        nest_fact(scene, facts, to_logic, &format!("{name}.{k}.pending"), pending(k) as u8 as f32);
    }
    for p in 0..n.max {
        nest_fact(scene, facts, to_logic, &format!("{name}.order.{p}"), visible.get(p).map_or(-1.0, |s| *s as f32));
    }
    for s in 0..4 {
        nest_fact(scene, facts, to_logic, &format!("{name}.on.{s}"), visible.iter().filter(|k| screen_of(**k) == s && !floats(**k)).count() as f32);
        nest_fact(scene, facts, to_logic, &format!("{name}.shown.{s}"), desks.index(s, desks.shown[s]) as f32);
        nest_fact(scene, facts, to_logic, &format!("{name}.pool.{s}"), desks.shown[s] as f32);
        nest_fact(scene, facts, to_logic, &format!("{name}.pools.{s}"), desks.stack[s].len() as f32);
        nest_fact(scene, facts, to_logic, &format!("{name}.used.{s}"), desks.used(s, screens) as f32);
    }
    nest_fact(scene, facts, to_logic, &format!("{name}.count"), visible.len() as f32);
    // The docks. What is unread, by program: `discord:3 org.telegram.desktop:1`.
    let badges: Vec<(String, f32)> = scene.texts.iter().position(|t| t.0 == format!("{name}.badges")).and_then(|k| texts.get(k)).map(|t| {
        t.split_whitespace().filter_map(|w| w.rsplit_once(':')).filter_map(|(a, n)| Some((a.to_lowercase(), n.parse::<f32>().ok()?))).collect()
    }).unwrap_or_default();
    for s in 0..4 {
        let items = &desks.items[s];
        let here = desks.here(s, screens);
        let docked = desks.docked(s, screens);
        nest_fact(scene, facts, to_logic, &format!("{name}.docks.{s}"), items.len() as f32);
        for k in 0..crate::scene::DOCK_ITEMS {
            let item = items.get(k);
            let mine: Vec<usize> = item.map(|i| docked.iter().copied().filter(|w| desks.of_item(*w, i)).collect()).unwrap_or_default();
            nest_text(scene, texts, to_logic, &format!("{name}.dock.{s}.{k}.icon"), item.map_or(String::new(), |i| i.icon.clone()));
            nest_text(scene, texts, to_logic, &format!("{name}.dock.{s}.{k}.name"), item.map_or(String::new(), |i| i.name.clone()));
            nest_fact(scene, facts, to_logic, &format!("{name}.dock.{s}.{k}.badge"), item.map_or(0.0, |i| desks.badge(i, &badges)));
            nest_fact(scene, facts, to_logic, &format!("{name}.dock.{s}.{k}.windows"), mine.len() as f32);
            nest_fact(scene, facts, to_logic, &format!("{name}.dock.{s}.{k}.focused"), mine.iter().any(|w| desks.focus == Some(*w)) as u8 as f32);
            nest_fact(scene, facts, to_logic, &format!("{name}.dock.{s}.{k}.pinned"), item.is_some_and(|i| i.pin.is_some()) as u8 as f32);
            nest_fact(scene, facts, to_logic, &format!("{name}.dock.{s}.{k}.away"), mine.iter().filter(|w| desks.minimized[**w]).count() as f32);
        }
        let away: Vec<usize> = here.iter().copied().filter(|w| desks.minimized[*w]).collect();
        nest_fact(scene, facts, to_logic, &format!("{name}.mins.{s}"), away.len() as f32);
    }
    for k in 0..n.max {
        let s = screen_of(k).min(3);
        let here = desks.shown_here(k, screens) && desks.alive(k);
        // (With `dock programs` every window has its item, shown or not.)
        let docked = if desks.programs { desks.alive(k) && !desks.dialog[k] } else { here };
        let at = if docked { desks.items[s].iter().position(|i| desks.of_item(k, i)).map_or(-1.0, |p| p as f32) } else { -1.0 };
        nest_fact(scene, facts, to_logic, &format!("{name}.{k}.dockat"), at);
        let minat = if here && desks.minimized[k] { desks.here(s, screens).iter().filter(|w| desks.minimized[**w]).position(|w| *w == k).map_or(-1.0, |p| p as f32) } else { -1.0 };
        nest_fact(scene, facts, to_logic, &format!("{name}.{k}.minat"), minat);
        // Its turn among its item's windows there (for a row of their previews).
        let turn = if docked && at >= 0.0 { desks.docked(s, screens).iter().filter(|w| desks.items[s].get(at as usize).is_some_and(|i| desks.of_item(**w, i))).position(|w| *w == k).map_or(-1.0, |p| p as f32) } else { -1.0 };
        nest_fact(scene, facts, to_logic, &format!("{name}.{k}.dockturn"), turn);
    }
}

/// `%20` and the rest of a file URI, back to the bytes they stand for.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut k = 0;
    while k < b.len() {
        if b[k] == b'%' && k + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[k + 1..k + 3], 16) {
                out.push(v);
                k += 3;
                continue;
            }
        }
        out.push(b[k]);
        k += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A fact of the scene's windows, by name: set, and told to the logic.
fn nest_fact(scene: &Scene, facts: &mut Facts, to_logic: &Sender<Event>, name: &str, v: f32) {
    if let Some(k) = scene.facts.iter().position(|h| h.0 == name) {
        if (facts[k] - v).abs() > f32::EPSILON {
            facts[k] = v;
            let _ = to_logic.send(Event::Fact(scene.facts[k].0, v));
        }
    }
}

/// Every `win.N.rule.NAME` the scene reads: the value the rules gave it, or 0.
fn nest_rules(scene: &Scene, facts: &mut Facts, to_logic: &Sender<Event>, prefix: &str, values: &[(String, f32)]) {
    for (k, h) in scene.facts.iter().enumerate() {
        let Some(rule) = h.0.strip_prefix(prefix) else { continue };
        let v = values.iter().rev().find(|(n, _)| n == rule).map_or(0.0, |(_, v)| *v);
        if (facts[k] - v).abs() > f32::EPSILON {
            facts[k] = v;
            let _ = to_logic.send(Event::Fact(h.0, v));
        }
    }
}

fn nest_text(scene: &Scene, texts: &mut [String], to_logic: &Sender<Event>, name: &str, v: String) {
    if let Some(k) = scene.texts.iter().position(|t| t.0 == name) {
        if k < texts.len() && texts[k] != v {
            texts[k] = v.clone();
            let _ = to_logic.send(Event::Text(scene.texts[k].0, v));
        }
    }
}

struct Rng(u64);
impl Rng {
    fn between(&mut self, a: f32, b: f32) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        a + (b - a) * ((self.0 >> 40) as f32 / (1u64 << 24) as f32)
    }
}

#[derive(Default)]
struct Cycle {
    dts: Vec<f32>,
    max_blocked: f32,
    frames_blocked: u32,
    /// What goes into READING the scene —evaluating its expressions and noting down what
    /// has to be painted—, against what goes into drawing it. It is always measured:
    /// it is two clocks per frame, and it is the only way for whoever writes a
    /// scene to find out they have made it too expensive.
    compose_ms: f32,
    /// What the frames waited on purpose: a slower `rate:` (`30 while input.idle > 2`), a surface
    /// the compositor is not showing. Not time the scene took.
    waited_ms: f32,
    slow_reported: bool,
}

impl Cycle {
    /// A scene that does not deliver the frames the screen asks for does not show in the
    /// log —they are isolated slow frames, one after another— and from outside it looks
    /// like the runtime has become slow. It is said ONCE, with the breakdown, as
    /// soon as there is enough to say it with: four seconds of lagging behind.
    fn watch(&mut self, period_ms: f32) {
        if self.slow_reported || self.dts.len() < 240 {
            return;
        }
        // Without what was waited on purpose: a scene at `rate: 240, 30 while input.idle > 2` went
        // at 33 ms a frame while idle, and the first touch (240 again) read that as 33 ms against 6.
        let mean = ((self.dts.iter().sum::<f32>() - self.waited_ms) / self.dts.len() as f32).max(0.0);
        if mean <= period_ms * 1.35 {
            return;
        }
        self.slow_reported = true;
        let reading = self.compose_ms / self.dts.len() as f32;
        eprintln!(
            "render · this scene does not keep up: {mean:.1} ms a frame against the {period_ms:.1} the screen gives, and {reading:.1} of those go in reading the scene, not in drawing it. Something in it is too dear to work out sixty times a second"
        );
    }

    fn close(&mut self) {
        if self.dts.len() < 8 {
            self.dts.clear();
            return;
        }
        let mut o = self.dts.clone();
        o.sort_by(|a, b| a.total_cmp(b));
        let reading = self.compose_ms / o.len() as f32;
        let mean = o.iter().sum::<f32>() / o.len() as f32;
        let p99 = o[((o.len() as f32 * 0.99) as usize).min(o.len() - 1)];
        println!(
            "cycle  · {:>4} frames · mean {:>5.2} ms · p99 {:>6.2} ms · max {:>6.2} ms · reading the scene {:.2} ms · with the logic blocked: {} frames, max {:.2} ms",
            o.len(), mean, p99, o[o.len() - 1], reading, self.frames_blocked, self.max_blocked
        );
        let reported = self.slow_reported;
        *self = Cycle::default();
        self.slow_reported = reported;
    }
}

/// The zones a walk may offer: alive, with a box, and not hidden under another zone drawn over
/// them — the settings page behind an open list, another drop-down's head. A letter for something
/// nobody sees is a letter for nothing; on a list those zones' pills fell between the rows' and
/// read as a second pill for the row beside it. It is the question a press asks
/// (`agent::reach_point`), at the same points: is some point of what is in sight of it its own —
/// on it, and with nothing drawn over it there? A rim left around a button laid on a card is still
/// the card's, and pressed as the card.
fn walkable_live(scene: &Scene, c: Ctx, live: &[bool], bounds: &[Option<[f32; 4]>]) -> Vec<bool> {
    let mut out = live.to_vec();
    let cand: Vec<usize> = (0..scene.zones.len())
        .filter(|k| out[*k] && bounds[*k].is_some() && scene.hints.iter().any(|h| h.instrs.contains(&scene.zones[*k].at)))
        //  A list is under its rows and its wheel reaches it all the same (as a press).
        .filter(|k| scene.zones[*k].scrolls.is_none())
        .collect();
    if cand.is_empty() {
        return out;
    }
    let live_list: Vec<(usize, [f32; 4])> = (0..scene.zones.len()).filter(|j| out[*j]).filter_map(|j| bounds[j].map(|b| (j, b))).collect();
    let ar = scene.z_arrange(c);
    let rank = |k: usize| ar.as_ref().map_or((k, 0u8, 0usize), |a| a.zone_rank[k]);
    for k in cand {
        let b = bounds[k].unwrap_or([0.0; 4]);
        let v = scene.visible_part(k, |j| bounds[j]).unwrap_or(b);
        //  Only what is drawn over it and meets its box can cover it: asked once, not at each
        //  point (a page of thousands of zones under a list was asked thousands of times each).
        let me = (rank(k), k);
        let over: Vec<usize> = live_list
            .iter()
            .filter(|(j, o)| (rank(*j), *j) > me && o[0] <= v[2] && o[2] >= v[0] && o[1] <= v[3] && o[3] >= v[1])
            .map(|(j, _)| *j)
            .collect();
        let covered = |x: f32, y: f32| {
            over.iter().any(|j| {
                //  A row scrolled out of its list is not drawn: it covers nothing.
                scene.visible_part(*j, |q| bounds[q]).is_some_and(|p| x >= p[0] && x <= p[2] && y >= p[1] && y <= p[3]) && scene.zones[*j].contains(c, x, y)
            })
        };
        if !crate::agent::reach_points(v).iter().any(|(x, y)| scene.zones[k].contains(c, *x, *y) && !covered(*x, *y)) {
            out[k] = false;
        }
    }
    out
}

/// Whether what the walk offered has really moved since it was read.
///
/// A hair of motion is not a move: an open shader list breathes with its outline (its group's `move`
/// is a fraction of a pixel, five times a second) and comparing the boxes exactly walked it again on
/// every breath — clearing the chord half typed, and paying a long frame each time. A settling panel
/// or a row scrolled moves many pixels; that is a move.
fn offered_moved(seen: &[Option<[f32; 4]>], now: &[Option<[f32; 4]>]) -> bool {
    const HAIR: f32 = 2.0;
    seen.len() != now.len()
        || seen.iter().zip(now.iter()).any(|(a, b)| match (a, b) {
            (Some(a), Some(b)) => (0..4).any(|i| (a[i] - b[i]).abs() > HAIR),
            (None, None) => false,
            _ => true,
        })
}

pub fn run(
    instance: wgpu::Instance,
    rx: Receiver<ToRender>,
    mut letters: crate::text::Texts,
    to_logic: Sender<Event>,
    logic_blocked: Arc<AtomicBool>,
    mut op: Options,
) {
    let mut gpu: Option<Gpu> = None;
    let mut early = op.early.take();
    let mut sheets: Vec<Sheet> = Vec::new();
    let mut draw = DrawList::default();
    // The terminals' mouse: which one is being selected in, and its clicks (`crate::terminal`).
    let mut term_hands = crate::terminal::Hands::default();
    let mut previous = crate::gpu::PreviousFrame::default();
    // What the last list was made from (see `same_scene`).
    let mut compose_memo: Option<ComposeMemo> = None;
    // `PLEAMAR_CHECK_SHORTCUTS=1`: each shortcut a round takes (work skipped
    // because nothing it would look at changed) is checked against doing the
    // work, and a difference is said. To try them on a scene; slow.
    let check_shortcuts = std::env::var_os("PLEAMAR_CHECK_SHORTCUTS").is_some();
    // `PLEAMAR_CHECK_DIRTY`: what a round leaves out because nothing it reads was written is checked against doing it.
    let check_dirty = std::env::var_os("PLEAMAR_CHECK_DIRTY").is_some();
    // What the drawing read the last time it was made.
    let mut compose_seen = crate::scene::Seen::default();
    let mut zone_memo = ZoneMemo::default();
    // The zones' hover and press springs, as they were last pointed (see where they are pointed).
    let mut zs = ZoneSprings::default();
    // What the input regions were last made from (`ZoneMemo::version`, the closed surfaces, the zones that yield).
    let mut regions_of: Option<(u64, Vec<[f32; 4]>, Vec<u32>)> = None;
    // The facts written since the drawing was last remembered (`ComposeMemo`).
    let mut memo_facts: Vec<u32> = Vec::new();
    // The facts written since the drawing's memo was last brought up to date.
    let mut memo_fact_pend: Vec<u32> = Vec::new();
    // The properties, too: the list, which of them are on it, and what was taken from `Props` this time.
    let (mut memo_pend, mut memo_marked, mut memo_take): (Vec<u32>, Vec<bool>, Vec<u32>) = Default::default();
    let mut draw_take: Vec<u32> = Vec::new();
    // Where a field's `.mention` text and `.mentioning` fact are (see where they are written).
    let mut mention_slots: ((usize, usize, usize, usize), Option<usize>, Option<usize>) = ((0, 0, 0, usize::MAX), None, None);
    // `PLEAMAR_MEMORY=1`: said again a while after the first frame (`alloc_report`).
    let mut memory_again_at: Option<Instant> = None;
    // `PLEAMAR_MEMORY=1`: what is resident a while after a reload, when what it let go has gone back.
    let mut memory_after_reload_at: Option<Instant> = None;
    // Scenes let go that this thread has collected its heap after (`from_file::collect_if_let_go`).
    let mut let_go_seen = 0u32;
    // What an agent's look needs of the scene, made at the first look and kept until it changes.
    let mut agent_index: Option<crate::agent::Index> = None;
    // The `keep: visible` behaviors, and for each the first child it saw and where that child started.
    let mut keeps: Vec<usize> = Vec::new();
    let mut kept: std::collections::HashMap<usize, (usize, f32)> = std::collections::HashMap::new();
    // The `stick: end` behaviors, and for each what its end was and whether it was shown last frame.
    let mut sticks: Vec<usize> = Vec::new();
    // (And until when it settles: its texts are measured over a few frames after it appears, and meanwhile it follows its end
    // without the spring.)
    let mut stuck: std::collections::HashMap<usize, (f32, bool, Option<std::time::Instant>)> = std::collections::HashMap::new();
    // (And whether its scroll ended the last round still at its end: then a small growth is followed in one
    // frame, not with the spring, P15.)
    let mut stuck_resting: std::collections::HashSet<usize> = std::collections::HashSet::new();
    // Where each was going the round before (its scroll's target).
    let mut stuck_going: std::collections::HashMap<usize, f32> = std::collections::HashMap::new();
    // A scene read again with more rows (`language::rows`): the properties the compiler made
    // (`·placed12`, `·along40`) are numbered by how many rows came before them, so they are
    // not found again by name. For its first frames they are where they go, not travelling
    // from 0: the list stays as it was, and the rows that came are already in their places.
    let mut settle_made: Option<(Vec<bool>, u32)> = None;
    // A list's `count` or `total` said past the rows its scene made (`language::rows`), by its
    // name: the scene in place is given the rows it has (`rows_count`), and this, what was said,
    // when the scene with more rows comes.
    let mut rows_over: std::collections::HashMap<&'static str, f32> = std::collections::HashMap::new();
    // Since when each list has stayed well under its rows, and when to look again.
    let mut let_go = crate::scenes::from_file::LetGo::default();
    let mut let_go_wake: Option<Instant>;
    // When a live view waiting to be woken is to be seen to again, and where the drawing last had each.
    let mut html_wake: Option<Instant>;
    let mut live_places: Vec<crate::gpu::LivePlace> = Vec::new();
    // Lazy conditional branches (`crate::lazy`, §13 of design-deferred-include.md): per-slot runtime state & free lists.
    let mut lazy_rt = crate::lazy::LazyRuntime::default();
    let mut unit_loader = crate::units::deferred::Loader::default();
    let mut lazy_wake: Option<Instant>;
    let mut rule_index = RuleIndex::default();
    // Facts and texts by their name, for what the logic and the outside say.
    let mut names = NameIndex::default();
    let mut awake = AwakeBehaviors::default();
    // Stretches of the drawing copied and put together (see `gpu::Kept`), for the timing report.
    let (mut stretches_copied, mut stretches_made) = (0u64, 0u64);
    let mut z_read = ReadMemo::default();
    // Who asked what the scene holds (`describe`): answered after the next
    // list is made, which is when where every text went is known.
    let mut describing: Vec<(bool, std::sync::mpsc::Sender<String>)> = Vec::new();
    // What agents asked to do by name (`press save`), one after the other, and
    // the one being done: its steps, frame by frame, as a hand would. While it
    // lasts the pointer is its hand; the user's comes back when it is done.
    let mut acts: std::collections::VecDeque<(crate::agent::Act, std::sync::mpsc::Sender<String>, u8)> = std::collections::VecDeque::new();
    let mut acting: Option<Acting> = None;
    // Screen readers (`a11y.rs`): one registration per sheet, and nothing else
    // while none listens. With one, the tree is looked at again after something
    // changed, at most every `READER_EVERY`; and what it asks is done as an agent's
    // press is, by a person's hand.
    let mut screen_readers = crate::a11y::Readers::default();
    // Sheets that wait for a card that can show on them (`Gpu::new`, R6): since when, when
    // to ask again, and the last ten seconds it was said in.
    let mut waiting_sheets: Vec<Box<crate::gpu::NewSheet>> = Vec::new();
    let mut card_waiting: Option<Instant> = None;
    let mut card_again_at: Option<Instant> = None;
    let mut card_said_at = 0u64;
    let mut reader_dirty = false;
    let mut reader_next = crate::clock::now();
    let mut reader_acts: std::collections::VecDeque<(usize, crate::a11y::Ask)> = std::collections::VecDeque::new();
    // Walking a panel by its letters: which `hints` element is on, what has
    // been typed, and the zone that was picked and waits for its press.
    let mut walking = crate::hint::Walking::default();
    let mut hint_wanted: Option<usize> = None;
    // What it walked, as its boxes were when they last moved, and when that was: once they have
    // been still a moment, the walking is done again over the new ones (a page scrolled, a list grew).
    let mut hint_seen: Vec<Option<[f32; 4]>> = Vec::new();
    let mut hint_moved: Option<Instant> = None;
    let mut hint_pick: Option<usize> = None;
    let mut hint_reply: Option<std::sync::mpsc::Receiver<String>> = None;
    // The key that picked a zone, and whether its press is one to hold: a chord is a hand's
    // press, so keeping the letter down holds the zone —its `on hold` fires— and letting go
    // lets go. `hint_hold` says which press a key let go ends.
    let mut hint_pick_key: Option<(String, u32)> = None;
    let mut hint_pick_holds = false;
    let mut hint_hold: Option<(String, u32)> = None;
    // The chord key was let go: remembered until its press ends, because a tap and the press
    // need not fall in the same frame.
    let mut hint_let_go = false;
    // The surface of the copy being walked, which the keyboard it borrowed goes to, and since
    // when the keyboard has been away from it (a walking with no keys cannot be ended).
    let mut hint_surface: Option<usize> = None;
    let mut hint_keys_gone: Option<Instant> = None;
    let mut real_pointer: Option<(f32, f32)> = None;
    // A press of an agent's seat that was not let through, by button: its release is not either.
    let mut agent_held_back = [false; 5];
    // Who waits for a condition (`wait`), and who watches what happens (`watch`).
    let mut waits: Vec<(crate::agent::Cond, Instant, Instant, std::sync::mpsc::Sender<String>)> = Vec::new();
    let mut watchers: Vec<Watcher> = Vec::new();
    // And who follows some names, for a program (`watch 0 lay.`).
    let mut tails: Vec<crate::agent::Follow> = Vec::new();
    // The zones that have already been said to have no words: once each.
    let mut unnamed_said: std::collections::HashSet<&'static str> = std::collections::HashSet::new();
    let mut changed: Vec<[f32; 4]> = Vec::new();
    let mut sheet_counts = (0u32, 0u32, 0u32);
    let no_lens = std::env::var_os("PLEAMAR_NO_LENS").is_some();
    // The compositor's notice that it wants another frame: from which sheet it is
    // expected, whether it has already arrived, how many times in a row it did not arrive, and what arrived
    // from the rest of the world while waiting (it is handled on the next round).
    let mut frame_requested: Option<u32> = None;
    let mut frame_ready = false;
    // The other sheets' frames still on their way to the screen, and since
    // when; the sheets that have ever answered (a platform that never does is
    // never waited for); and those that skipped a round waiting, to paint as
    // soon as theirs arrives. See where they are painted.
    let mut in_flight: Vec<(u32, Instant)> = Vec::new();
    // The surfaces that answered a frame since the last round (see `Sheet::unseen`).
    let mut seen_again: Vec<u32> = Vec::new();
    let mut answers: Vec<u32> = Vec::new();
    let mut owed: Vec<u32> = Vec::new();
    let mut missed_notices = 0u32;
    let mut held_back: Vec<ToRender> = Vec::new();
    // Which row slots were attached before this frame's first look: every row attached during the
    // frame has its texts shaped before the paint, whichever look attached it.
    let mut attached_before: Vec<bool> = Vec::new();
    // Whether a surface's `rate:` slows down while nobody touches the scene (see `IdlePaced`).
    let mut idle_paced = IdlePaced::default();
    let mut atlas_stale = false;
    // The pictures' and fonts' files of the scene shown, by their length and date (`text::picture_stats`).
    let mut picture_stats_were: Vec<Option<(u64, std::time::SystemTime)>> = Vec::new();
    let mut first_frame = true;
    // The scenes put in place (not a reading with more rows), and the last one while it is
    // not yet on screen: its number, and when it was put in place (the render's clock, and the
    // system's for what the log says). It is on screen when a frame of it is painted with every
    // text and picture laid out; the logic then hears `shown` (`SCENES_SHOWN`).
    let mut scenes_placed = 0u64;
    let mut shown_pending: Option<(u64, Instant, std::time::Instant)> = None;
    let mut texts = Said::default();
    let mut emptied_said = 0;
    // The language the texts are shown in right now (`locale`, with `translations`).
    let mut shown_locale: Option<usize> = None;
    let mut key_repeat: Option<(u32, u32)> = Some((400, 33));
    // Each popup of the scene: whether it is open, where, and at what size.
    let mut popups: Vec<Option<[i32; 4]>> = Vec::new();
    // The lock surfaces that are engaged (or requested).
    let mut locks: Vec<usize> = Vec::new();
    let mut uniforms = [0f32; N_UNIFORMS];
    let mut size = (720.0f32, 224.0f32);
    // If `--record` was asked for, the header is written once.
    let mut trace_header_done = false;
    let mut region: Vec<[i32; 4]> = vec![[i32::MIN; 4]];
    let mut region_yielding: Vec<[i32; 4]> = Vec::new();

    // ── state ────────────────────────────────────────────────────
    let mut scene = Scene::default();
    let mut own_screens = OwnScreens::default();
    // What the scene asks of the card's pipelines (`gpu::Wants`), worked out once per scene.
    let mut card_wants = crate::gpu::Wants::nothing();
    let mut props = Props::default();
    let mut facts = Facts::default();
    let mut inside = Under::default();
    // Whether each zone was alive last round: one that only moved under a
    // pointer that did not is not entered or left by it (see the zones, below).
    let mut was_live: Vec<bool> = Vec::new();
    // By behavior: when each blink is next, and since when it is closing (a branch stamped at run
    // time brings blinks of its own, in the middle of the walking order).
    let mut blinks: std::collections::HashMap<usize, (Instant, Option<Instant>)> = Default::default();
    // What each `follow` and `bind` last came to, and what it reads.
    let mut follows = Follows::default();
    // The facts as they were when what is bound was last computed (see the rules), and of
    // those how many are not a number (never equal to themselves: as if always changed).
    let mut facts_at_binds = FactsAtBinds::default();
    // What is bound is brought up to date before the rules whatever the facts say (a branch attached).
    let mut force_binds = false;
    // Who reads what, to ask only those whose inputs changed.
    let mut readers = Readers::default();
    let mut order_walk = OrderWalk::default();
    let mut binds_walk = BindsWalk::default();
    // Who would see what a blink, a wave or a spin moves (see `Onlookers`).
    let mut onlookers = Onlookers::default();
    let mut sleepers = Sleepers::default();
    // What is made from the scene's `time` (see `ClockFed`).
    let mut clock_fed = ClockFed::default();
    let mut pending_queries: Vec<(&'static str, std::sync::mpsc::Sender<String>)> = Vec::new();
    let mut pending: Vec<(Instant, Transition)> = Vec::new();
    let mut layers: Vec<LayerState> = Vec::new();
    let mut rules: Vec<RuleState> = Vec::new();
    let mut gesture: Option<Playback> = None;
    // What a keyframe emits is handled on the next frame.
    let mut late_signals: Vec<SignalId> = Vec::new();
    let mut pointer: Option<(f32, f32)> = None;
    // The light a click leaves on the glass: where, and how much is left. It lights up
    // on pressing and goes out by itself, slowly.
    let mut finger = (0.0f32, 0.0f32);
    let mut finger_light = 0.0f32;
    let mut finger_down = false;
    // The ring a press sends through the glass: where, and since when.
    let mut ripple: Option<((f32, f32), Instant)> = None;
    // The mouse on the whole desktop, and the monitors, when the system says.
    let mut cursor: Option<((f32, f32), Vec<(String, [i32; 4])>)> = None;
    // What is being dragged: which zone, and where the mouse was when pressed.
    let mut drag: Option<(usize, (f32, f32), Instant)> = None;
    // Since the press, the pointer has gone `DRAG_SLOP` from it.
    let mut drag_far = false;
    // The press caught a list still gliding after a fling: it only stops it, as a hand on a moving
    // list does —no zone under it is pressed, held or let go—, though it can carry the list on.
    let mut caught_glide = false;
    // Where the pointer last was while it was somewhere: a finger lifted says where it went up and
    // that it is gone in the same round, and the drag that ends there is measured to that point.
    let mut pointer_seen: Option<(f32, f32)> = None;
    // The list with `view:` the wheel is turning, while it turns (`wheel_list`).
    let mut wheel_latch: Option<WheelLatch> = None;
    // While dragging: when and how far (`drag.dx`, `drag.dy`) the pointer was at each frame it moved, the last
    // few of them. What a list that is let go goes on with (`fling_speed`). Empty, and not looked at, the rest of the time.
    let mut drag_trail: Vec<(Instant, f32, f32)> = Vec::new();
    // A window asked to be carried or stretched from its own frame (slot, 1
    // carried or 2 stretched, edges; 0 let go), and the handle pressed for it.
    let mut handle_asked: Option<(usize, u32, u32)> = None;
    let mut handle_held: Option<usize> = None;
    let mut cursor_set = Cursor::Normal;

    // The keyboard that has been asked of the compositor, whether it has the focus, and whether it has
    // been asked for exclusively (see `Effect::FocusField`).
    let mut keyboard_set: Option<Keyboard> = None;
    let mut have_keyboard = false;
    let mut keyboard_lent: Option<Instant> = None;
    // Since when the scene stopped wanting the keyboard while it was lent.
    let mut loan_grace: Option<Instant> = None;
    // The field being typed into, and the key that has been left held down.
    let mut editing: Option<Editing> = None;
    // What the input method was last told of the field being written in.
    let mut ime_told: Option<crate::platform::ImeField> = None;
    // The field that was being typed in when the keyboard went: it comes back
    // with it. Moving between two of the scene's surfaces (the finder and its
    // catcher, a copy on each monitor) the compositor says «gone» and «here»
    // in a row; forgetting the field there left it on another one.
    let mut parked: Option<Editing> = None;
    // What is selected of a text that can be (`selectable: true`), and the
    // clicks in a row on it: a second one takes a word, a third the whole text.
    let mut selection: Option<TextSelection> = None;
    let mut clicks: (Instant, (f32, f32), u32) = (crate::clock::now(), (0.0, 0.0), 0);
    // The last press of the left button on a zone, for `on double` (see `double_press`).
    let mut last_click: Option<(usize, Instant, (f32, f32))> = None;
    // A press on a `handle: self` zone that has not carried the window yet: where, and by which edges.
    // A carry (edges 0) starts only once the pointer goes `CARRY_SLOP` from there with the button
    // down, as GTK does with a title bar: a click, or the two of a double click, never carry it.
    let mut handle_pending: Option<((f32, f32), u32)> = None;
    // The zone a drag out was tried from, until the button is let go.
    let mut carry_tried: Option<usize> = None;
    let mut repeat: Option<(String, Option<String>, Mods, Instant)> = None;
    // The key held down, by its code (0: not known), to stop its repeat when it is let go.
    let mut repeat_code: u32 = 0;
    // For a logic that plays: which keys are held —by their code, since the
    // name a key has can change with Shift between going down and coming up—,
    // which buttons of the mouse, and how long since the last frame it heard of.
    let mut keys_held: Vec<(u32, String)> = Vec::new();
    // Ctrl, Alt, Shift, Super as the keyboard has them now: `key.ctrl`…
    let mut mods_held = Mods::default();
    let mut mouse_buttons = 0u8;
    let mut frame_told = crate::clock::now();
    let mut last_key = crate::clock::now();
    let mut last_pointer: Option<(f32, f32)> = None;
    let mut last_activity = crate::clock::now();
    let mut rng = Rng(0x9E3779B97F4A7C15);
    let start = crate::clock::now();

    let mut history = [0f32; 120];
    let mut cycle = Cycle::default();
    let mut last = crate::clock::now();
    let mut resting = false;
    // Memory given back once the window goes quiet (`alloc_report::IdlePurge`).
    let mut purge = crate::alloc_report::IdlePurge::new(crate::clock::now());
    let mut memory_every = crate::alloc_report::Every::new(crate::clock::now());
    let mut next_appointment: Option<Instant> = None;
    // The scene's `time`, read by what is drawn only in steps (`floor(time * 12)`) or by nothing
    // seen (a closed panel), rested: from when (the `seen` of the round that rested), and how fast it
    // turned. The next round moves it on by all that went by, not by a refresh as anything else
    // that turns, and before its rules run: `on change song.position { heard = time }` woke the
    // scene and kept the `time` of the last step, up to a second old.
    let mut clock_owed: Option<(Instant, f32)> = None;
    // (`PLEAMAR_CHECK_SHORTCUTS`, filmed: a film makes every frame.) Where the scene would have
    // rested, until when: up to there nothing drawn may change.
    let mut rests_until: Option<Instant> = None;
    let mut period_ms = 16.7f32;
    let mut last_presented = crate::clock::now();
    // When the compositor last showed a frame of the sheet that sets the
    // pace, and how often its screen refreshes: what the springs are worked
    // out for is when each frame will be seen (`seen_at`).
    let mut shown_pace: Option<(Instant, Duration)> = None;
    let mut woke = false;
    // A sheet's screen refreshes at another rate than it was told: who sets the pace is chosen again.
    let mut rates_changed = false;
    // Which edge each surface is attached to right now, so as not to ask for it twice.
    let mut levels_set: Vec<crate::scene::Level> = Vec::new();
    let mut reserves_set: Vec<i32> = Vec::new();
    // How many frames a second at most right now: `rate:`, or its lower one
    // while its `while` holds. 0 is the monitor's.
    let mut rate_now: u32 = 0;
    let mut anchors_set: Vec<crate::scene::SurfaceAnchor> = Vec::new();
    // The margins each surface has now, for those whose `margin:` changes while running.
    let mut margins_set: Vec<[i32; 4]> = Vec::new();
    // How far the surface under the pointer has been carried by its margins, and how far it had been when the drag began.
    let mut carried = (0.0f32, 0.0f32);
    let mut drag_carried: Option<(f32, f32)> = None;
    // Which monitor each surface whose `screens:` is a text fact was last sent to.
    let mut screens_set: Vec<Option<String>> = Vec::new();
    let mut layers_seen: u64 = 0;
    // The "this does not compile" banner, and the good scene with it on top.
    let mut warning: Option<Vec<Instr>> = None;
    let mut with_warning: Vec<Instr> = Vec::new();
    let mut next_frame = crate::clock::now();
    let mut frames_for_period = 0u32;
    // The compositor inside the scene (`windows`), once the scene asks for it;
    // it outlives reloads, and so do the programs in it.
    let mut nest: Option<crate::platform::NestSender> = None;
    let mut nest_windows: Vec<NestWindow> = Vec::new();
    // Which zone is which window's, the pointer as last told to it, the window
    // holding the buttons pressed on it, and the keys it was handed.
    let mut nest_zones: Vec<Option<usize>> = Vec::new();
    let mut nest_pointer: Option<(usize, f64, f64)> = None;
    let mut nest_grab: Option<usize> = None;
    let mut nest_dragging = false;
    let mut nest_buttons: Vec<u32> = Vec::new();
    let mut nest_keys: Vec<u32> = Vec::new();
    let mut nest_size: (i32, i32) = (0, 0);
    // A window drew something new: what it covers is painted again.
    // Which windows drew something new this round: what they cover is painted again.
    // A surface presented its first frame: the input regions are given again (see `Sheet::presented`).
    let mut regions_again = false;
    // A zoom just changed (`zoom:`): until this moment, a sheet is not painted while its letters
    // are still being made at the new size —it keeps showing the last frame, not one without words—.
    let mut zoom_hold: Option<Instant> = None;
    let mut nest_changed: Vec<usize> = Vec::new();
    // The live sources (`stream:`) the drawing held last round, by their pictures' numbers.
    let mut streams_drawn: Vec<u32> = Vec::new();
    let mut documents_drawn: Vec<u32> = Vec::new();
    let mut documents_seen: Vec<(u32, [u32; 4])> = Vec::new();
    // What of the program captures now —camera, screen, microphone—: pleamar's own pilot light
    // is drawn over the scene while any is (`gpu::Pilot`).
    let mut capturing_now = [false; 3];
    // A desk slot that came, went or moved (`NestEvent::DeskAt`): what it covers was not drawn in the
    // round before, so the whole picture is painted again that round (a scene at rest never showed it).
    let mut desk_moved: Vec<(usize, [f32; 3])> = Vec::new();
    let mut desk_repaint = false;
    // The windows someone is sharing: each is read back after it draws.
    let mut nest_watch: Vec<(usize, u64, std::sync::mpsc::Sender<crate::scene::WindowPicture>)> = Vec::new();
    let mut nest_watch_due: Vec<usize> = Vec::new();
    let mut nest_cursor = Cursor::Normal;
    // Which layers of the windows' texture are taken, and whether the
    // compositor already knows what the card can read straight from a program.
    let mut nest_layers: Vec<bool> = Vec::new();
    let mut nest_gpu_told = false;
    // The order of the windows, which monitor each one is on, and which one the pointer is on.
    let mut nest_order: Vec<usize> = Vec::new();
    let mut nest_screens: Vec<usize> = Vec::new();
    let mut nest_on_screen: Option<usize> = None;
    let mut desks = Desks::default();
    let mut over_later: Option<usize> = None;
    let mut pointer_later = false;
    // The last `z:` values and the arrangement they gave.
    let mut z_memo: Option<(Vec<f32>, Option<crate::scene::ZArrangement>)> = None;
    // Where the windows' instructions are, by how many instructions there were.
    // Where the scene's windows and terminals are among the instructions, and for which of them it was looked.
    let mut window_instrs = Placed::default();
    // The instructions and the behaviors that are not there this round (see `gaps`), and the rules asleep.
    let mut absent: Vec<std::ops::Range<usize>> = Vec::new();
    let mut absent_behaviors: Vec<std::ops::Range<usize>> = Vec::new();
    let mut asleep_rules: Vec<std::ops::Range<usize>> = Vec::new();
    // The buffers copied this round, and the copy to wait for before handing them back.
    let mut nest_copied: (Vec<u64>, bool) = (Vec::new(), false);
    // Programs' buffers the card is still copying, by the work they went in:
    // they go back as soon as it says it has finished, and nobody waits for it.
    let mut nest_lent: Vec<(crate::gpu::Sent, Vec<u64>)> = Vec::new();
    let mut last_card_ask = crate::clock::now();
    // Where each window was last told to be seen.
    let mut nest_shown: std::collections::HashMap<usize, (String, [i32; 4])> = Default::default();
    // Programs' buffers already destroyed that a window is still showing.
    #[cfg(target_os = "linux")]
    let mut nest_doomed: Vec<u64> = Vec::new();
    // Windows closed whose last image is kept while the scene shows them leaving.
    let mut nest_closed: Vec<usize> = Vec::new();

    // `PLEAMAR_TIMING=1`: where a frame's time goes, section by section, without the waits.
    // Measured too while `pleamar --report` asks for it (`probe`), but only said then.
    let timing = crate::gpu::timing_enabled();
    let mut profiling: bool;
    let mut probe: Option<crate::probe::Probe> = None;
    // What each mounted unit costs, while someone asks (`cost` over the socket, `crate::cost`).
    let mut meter: Option<crate::cost::Meter> = None;
    // What the pacing slept in a round: waiting for the screen, not painting.
    let mut sec_paced = 0f64;
    let mut prof = [0f64; 8];
    // The same, in the thread's own CPU time: what the wall clock counts includes waiting.
    let mut prof_cpu = [0f64; 8];
    // (`PLEAMAR_TIMING`) the rules and springs, in laps: CPU of each part, since the last report.
    let mut laps = [0f64; 28];
    // (`PLEAMAR_TIMING`) the behaviors: of their order walked, those visited, and those that act every round.
    let mut beh_counts = [0u64; 3];
    // (`PLEAMAR_TIMING`) the behaviors visited, by kind.
    let mut beh_kinds: std::collections::BTreeMap<&'static str, u64> = Default::default();
    let mut beh_names: std::collections::HashMap<String, u64> = Default::default();
    let mut lap_c = 0f64;
    macro_rules! lap {
        ($i:expr) => {
            if profiling {
                let c = thread_cpu_ms();
                laps[$i] += c - lap_c;
                lap_c = c;
            }
        };
    }
    let mut prof_c = thread_cpu_ms();
    // (`PLEAMAR_TIMING`) a round that costs much more than the others: what came in it, and why.
    let mut round_in: Vec<&'static str> = Vec::new();
    let mut round_sleep = (0usize, false, 0usize, 0u32);
    let mut round_visited = 0u64;
    let mut round_writes = 0u64;
    let mut prof_frames = 0u32;
    let mut prof_t = crate::clock::now();
    let mut prof_since = crate::clock::now();
    let mut prof_window_frames = 0u32;
    // The surface the keyboard was last given to (`ToRender::KeyboardOn`): of the copies of a
    // `screens: each`, only that one's key rules fire and its field is typed into (#156).
    let mut key_surface: Option<usize> = None;
    let mut prof_painted = 0u32;
    let mut prof_awake = [0u32; 8];
    // The thread's CPU outside the sections: taking what has arrived, at the
    // start of a round, and waiting for its turn to paint.
    let mut prof_outside = [0f64; 2];
    let mut prof_arrived = [0u32; 10];
    let mut prof_named: std::collections::HashMap<&'static str, u32> = std::collections::HashMap::new();
    let mut prof_sheets: Vec<u32> = Vec::new();
    let mut prof_moving: Option<usize> = None;
    let mut prof_alive_by: Vec<String> = Vec::new();
    let mut wakes = Wakes::default();
    // Whether the last rest ended because something was said, and not at its appointment.
    let mut woken_by_word = false;
    // (`PLEAMAR_TIMING`) the most that moved on its own in a round with nobody to see it.
    let mut prof_unseen = 0usize;
    // This round's sections, and how long it waited for its turn to paint: a
    // slow frame says them, which an average of 300 does not.
    let mut sec = [0f64; 8];
    let mut sec_wait = 0f64;
    // And what comes before the sections, at the top of a round: resting, the logic's
    // answer to the frame, and taking what has arrived (how many messages). A slow frame
    // whose sections add up to little lost its time here, or between rounds.
    let mut sec_before = [0f64; 3];
    let mut sec_messages: usize;
    let mut round_top = crate::clock::now();
    // The round before, as it was: a round that takes long is seen as a slow frame
    // in the one after it (its frame is the one that comes late), so that one says it.
    let mut before_sec = [0f64; 8];
    let mut before_wait = 0f64;
    let mut before_before = [0f64; 3];
    // Reduced motion: asked at the start (`--reduced-motion`), or said by the
    // system or from outside as the fact `motion.reduced` (where it is in the
    // scene, kept: looked for again only if the scene changes).
    let mut reduced_motion = op.reduced_motion;
    let mut reduced_at: Option<usize> = None;
    loop {
        let top = crate::clock::now();
        let rounds_apart = (top - round_top).as_secs_f64() * 1000.0;
        round_top = top;
        // Filmed (`--film`): the frame made last round is written, the virtual
        // clock goes on one frame, and the script's steps that are due arrive.
        if crate::platform::film::on() && crate::platform::film::round(&op.to_self) {
            let _ = op.to_self.send(ToRender::Quit);
        }
        let row_time = (crate::platform::film::on() && std::env::var_os("PLEAMAR_LAZY_ROWS_LOG").is_some()).then(std::time::Instant::now);
        // ── 1. what has arrived ─────────────────────────────────
        let mut block = None;
        // (which button, whether it goes down or up), the wheel notches and the keys of this frame.
        let mut buttons: Vec<(u8, bool)> = Vec::new();
        // Which of them come from an agent's own seat.
        let mut buttons_agent: Vec<bool> = Vec::new();
        let mut wheel = 0.0f32;
        // Of it, what went sideways; and how much two fingers opened (1: nothing).
        let mut wheel_x = 0.0f32;
        let mut pinch = 1.0f32;
        // The keys let go this round, by their names alone.
        let mut keys_up: Vec<String> = Vec::new();
        // What fingers moved (not a wheel): for a window as it is, already
        // counted in `wheel` as notches for the zones.
        let mut fingers = (0.0f32, 0.0f32, 0.0f32);
        let mut fingers_up = false;
        let mut keys: Vec<String> = Vec::new();
        let mut key_presses: Vec<(String, Option<String>, Mods, u32)> = Vec::new();
        let mut ime_inputs: Vec<crate::platform::ImeInput> = Vec::new();
        let mut key_releases: Vec<(String, u32)> = Vec::new();
        let mut focus_changes: Vec<bool> = Vec::new();
        let mut focus_asked = false;
        let mut drops: Vec<(String, String)> = Vec::new();
        // `drag.over` going back to 0 in the same round a drop arrives: after
        // it, so the zones only there while something is over receive it.
        if let Some(k) = over_later.take() {
            facts[k] = 0.0;
        }
        if std::mem::take(&mut pointer_later) {
            pointer = None;
            real_pointer = None;
            finger_down = false;
        }
        // (which one, whether it comes from the logic)
        let mut signals: Vec<(usize, bool, Option<f32>)> = late_signals.drain(..).map(|s| (s.0 as usize, false, None)).collect();
        // Of those, the ones with several values (`emit moved(x, y)`): by their place in `signals`.
        let mut signal_tables: Vec<(usize, Vec<(Option<&'static str>, f32)>)> = Vec::new();
        let mut gestures_asked: Vec<usize> = Vec::new();
        // What a `watch` is told of this frame besides what changed: events, and presses.
        let mut heard_events: Vec<(&str, &'static str)> = Vec::new();
        let mut incoming: Vec<ToRender> = std::mem::take(&mut held_back);
        if resting {
            // Still: not a single frame. Only a message or the next appointment wakes it
            // up: a delay that expires, a blink, a claim that runs out.
            let until = next_appointment.unwrap_or_else(|| crate::clock::now() + Duration::from_secs(3600));
            // The compositor's notice that a frame was shown does not wake it:
            // resting, there is nothing to paint after it. It woke it once per
            // frame of a window in the scene —a round for nothing, every time—.
            // Nor does one that came while the last round waited for its turn to paint and was
            // put aside: those are heard here as if they came now.
            let mut aside = std::mem::take(&mut incoming).into_iter();
            while incoming.is_empty() {
                // What a sheet holds for a while (layers, glass, canvas) is given back when
                // it has gone unused long enough, though the scene paints nothing (#147).
                let idle_at = gpu.as_ref().and_then(|_| sheets.iter().filter_map(Gpu::idle_deadline).min());
                if let (Some(g), Some(at)) = (&gpu, idle_at) {
                    if at <= crate::clock::now() {
                        sheets.iter_mut().for_each(|l| {
                            if g.release_idle(l) {
                                purge.freed();
                            }
                        });
                    }
                }
                if purge.run(crate::clock::now()) {
                    say_card(gpu.as_ref());
                }
                if memory_every.due(crate::clock::now()) {
                    crate::alloc_report::say("now", &[]);
                    say_card(gpu.as_ref());
                }
                // A program's buffer still on loan is looked at every couple of
                // milliseconds, without a round: it goes back as soon as it is copied.
                if let (Some(g), Some(send)) = (&gpu, &nest) {
                    let ask = crate::clock::since(last_card_ask) >= Duration::from_millis(5);
                    if ask && !nest_lent.is_empty() {
                        last_card_ask = crate::clock::now();
                    }
                    nest_lent.retain(|(index, buffers)| {
                        let done = index.finished() || (ask && g.is_done(index));
                        if done {
                            send(ToNest::Released(buffers.clone()));
                        }
                        !done
                    });
                }
                let wake = idle_at.filter(|at| *at > crate::clock::now()).map_or(until, |at| at.min(until));
                let wake = [purge.deadline(), memory_every.deadline()].into_iter().flatten().fold(wake, Ord::min);
                let wait = wake.saturating_duration_since(crate::clock::now());
                let wait = if nest_lent.is_empty() { wait } else { wait.min(Duration::from_millis(2)) };
                match aside.next().map_or_else(|| rx.recv_timeout(wait), Ok) {
                    // A sheet that skipped a round for it paints now: it wakes the render.
                    Ok(ToRender::Frame(id)) if owed.contains(&id) => incoming.push(ToRender::Frame(id)),
                    // Only news: it does not wake the render.
                    Ok(ToRender::Shown(id, at, refresh)) => rates_changed |= note_shown(&mut sheets, &mut shown_pace, id, at, refresh),
                    Ok(ToRender::Frame(id)) => {
                        frame_ready |= frame_requested == Some(id);
                        if !seen_again.contains(&id) {
                            seen_again.push(id);
                        }
                        in_flight.retain(|f| f.0 != id);
                        if !answers.contains(&id) {
                            answers.push(id);
                        }
                    }
                    Ok(ToRender::Thumbnails) => {
                        #[cfg(target_os = "linux")]
                        if let Some(g) = &mut gpu {
                            g.check_thumbnails();
                        }
                    }
                    Ok(m) => incoming.push(m),
                    Err(RecvTimeoutError::Timeout) if crate::clock::now() < until => {}
                    Err(RecvTimeoutError::Timeout) => break,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
            resting = false;
            last = crate::clock::now() - Duration::from_secs_f32(period_ms / 1000.0);
            woke = true;
            woken_by_word = !incoming.is_empty();
            incoming.extend(aside);
        }
        // The same on the rounds that do paint: a sheet that is not painted (a closed surface)
        // would otherwise hold what it had for ever.
        if let Some(g) = &gpu {
            sheets.iter_mut().for_each(|l| {
                if g.release_idle(l) {
                    purge.freed();
                }
            });
        }
        let rested_at = crate::clock::now();
        sec_before[0] = (rested_at - top).as_secs_f64() * 1000.0;
        // A logic that plays hears every frame before it is made: how long since
        // the last one it was told of, and where the mouse is. It is given a
        // moment to answer, so that what it says goes into this very frame
        // —where the ball is now, not where it was—; if it takes longer the
        // frame is made without it, as ever, and what it says goes into the
        // next. One at a time: while it has not finished with one, the next
        // are not queued behind it.
        // Filmed, every frame waits for the logic to be done with all it was
        // told before it: what it answers goes in the same frame every time,
        // however long it takes to think it (the logic hears its messages in
        // order, so its answer to the frame comes after the rest).
        let filming = crate::platform::film::on();
        let listened = crate::scene::FRAME_LISTENERS.load(std::sync::atomic::Ordering::Relaxed) > 0;
        let plays = filming || listened;
        // Awake only because it is being filmed: the scene itself may be at rest, and
        // the report says so (C6) —the film still makes every frame—.
        let film_only = filming && !listened;
        if plays && !crate::scene::FRAME_OWED.swap(true, std::sync::atomic::Ordering::AcqRel) {
            let now = crate::clock::now();
            let _ = to_logic.send(Event::Frame((now - frame_told).as_secs_f32().min(0.1), pointer, mouse_buttons));
            frame_told = now;
            let patience = if filming { Duration::from_secs(10) } else { FRAME_PATIENCE };
            let until = std::time::Instant::now() + patience;
            loop {
                match rx.recv_timeout(until.saturating_duration_since(std::time::Instant::now())) {
                    Ok(ToRender::FrameSeen) => break,
                    Ok(m) => incoming.push(m),
                    Err(RecvTimeoutError::Timeout) => break,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
        }
        // And for the workshop to have laid out and read all it was asked for.
        if filming && !crate::text::workshop_idle(Duration::from_secs(10)) {
            eprintln!("film   · the workshop took more than 10 s: this frame goes without what it was making");
        }
        let listened_at = crate::clock::now();
        sec_before[1] = (listened_at - rested_at).as_secs_f64() * 1000.0;
        incoming.extend(rx.try_iter());
        // Sheets waiting for a card that can show on them: asked again.
        // On the system's clock: a film's only moves with frames, and none is made until a card comes.
        if card_again_at.is_some_and(|at| std::time::Instant::now() >= at) {
            card_again_at = None;
            incoming.extend(waiting_sheets.drain(..).map(ToRender::Sheet));
        }
        sec_messages = incoming.len();
        if let (Some(g), Some(send)) = (&gpu, &nest) {
            // The card is asked at most every 5 ms from here: its notices are set
            // by whoever asks, and each monitor already does, every frame.
            let ask = crate::clock::since(last_card_ask) >= Duration::from_millis(5);
            if ask && !nest_lent.is_empty() {
                last_card_ask = crate::clock::now();
            }
            nest_lent.retain(|(index, buffers)| {
                let done = index.finished() || (ask && g.is_done(index));
                if done {
                    send(ToNest::Released(buffers.clone()));
                }
                !done
            });
        }
        // A press, and the pointer moving on in the same round (a finger that
        // presses and goes, a remote's hands that send both at once): the
        // press is the zone's under where it was pressed, the moving and what
        // follows it, the next round's.
        let mut pressed = false;
        // A list that goes past the rows its scene made (`language::rows`) is not held while the
        // scene is read again with more: what is said of it goes in as it comes. The rows made
        // take it at once (a row's text, a fold, a window's slice scrolled), the records past
        // them have their facts and texts already (every record's are the model's) and are drawn
        // when the scene with more rows arrives, which carries them by name. Only its `count` and
        // `total` are given as the rows made until then (`rows_over`). Held, the list stood still while the
        // scene was read again: seconds, on a big scene.
        if timing {
            for m in &incoming {
                let kind = match m {
                    ToRender::Frame(_) => 0,
                    ToRender::Cursor(..) => 1,
                    ToRender::Pointer(_) | ToRender::PointerOn(..) => 2,
                    ToRender::Fact(..) | ToRender::ExternalFact(..) | ToRender::ExternalFactTold(..) => 3,
                    ToRender::Text(..) => 4,
                    ToRender::Command(_) => 5,
                    ToRender::Workshop(_) => 6,
                    ToRender::Backdrop(_) => 7,
                    ToRender::Nest(_) => 8,
                    _ => 9,
                };
                prof_arrived[kind] += 1;
                if round_in.len() < 24 {
                    round_in.push(match m {
                        ToRender::Scene(_) => "scene",
                        ToRender::LiveValues(..) => "live values",
                        ToRender::Command(_) => "command",
                        ToRender::Workshop(_) => "workshop",
                        ToRender::Fact(n, _) | ToRender::ExternalFact(n, _) | ToRender::ExternalFactTold(n, _) | ToRender::Text(n, _) => n,
                        ToRender::Describe(..) => "describe",
                        ToRender::Query(..) => "query",
                        ToRender::Signal(n) | ToRender::ExternalSignal(n, _) | ToRender::ExternalSignalTold(n, _) => n,
                        ToRender::Frame(_) | ToRender::Shown(..) => "frame",
                        ToRender::Cursor(..) => "the mouse elsewhere",
                        ToRender::Pointer(_) | ToRender::PointerOn(..) => "the mouse",
                        ToRender::Backdrop(_) => "a picture of what is behind",
                        ToRender::Nest(_) => "a window",
                        ToRender::Wake => "wake",
                        _ => "other",
                    });
                }
                if let ToRender::Fact(name, _) | ToRender::ExternalFact(name, _) | ToRender::Text(name, _) = m {
                    *prof_named.entry(name).or_insert(0) += 1;
                }
            }
            wakes.begin(std::mem::take(&mut woken_by_word), round_in.first().copied());
        }
        for m in incoming {
            if pressed && matches!(m, ToRender::Pointer(_) | ToRender::PointerOn(..) | ToRender::Button(..) | ToRender::AgentButton(..)) {
                held_back.push(m);
                continue;
            }
            pressed |= matches!(m, ToRender::Button(_, true) | ToRender::AgentButton(_, true));
            match m {
                // A reload that does not go through is shown on the surface, not only on
                // a console that nobody may be looking at. It is composed
                // once, on arrival: while it lasts, the good scene is painted with the
                // banner on top.
                ToRender::ReloadError(what) => {
                    // `size: full` does not tell its width until the compositor
                    // configures it: then it is the screen's, which is `screen.width`.
                    let width = match scene.surface().width {
                        0 => facts.first().copied().unwrap_or(900.0),
                        w => w as f32,
                    };
                    warning = what.map(|m| error_banner(&m, width));
                    with_warning.clear();
                    if let Some(banner) = &warning {
                        with_warning.extend(scene.instrs.iter().cloned());
                        with_warning.extend(banner.iter().cloned());
                    }
                }
                ToRender::Scene(mut fresh) => {
                    *crate::scene::LOGIC_HEARS.lock().unwrap() = fresh.signals.iter().filter(|s| s.1).map(|s| s.0).collect();
                    let Ready { names: fresh_names, props: fresh_props, doubled_props, doubled_facts, said_facts: said } = match fresh.ready.take() {
                        Some(ready) => *ready,
                        None => {
                            let mut names = NameIndex::default();
                            names.fresh(&fresh);
                            ready_of(&fresh, names)
                        }
                    };
                    *crate::scene::SAID_FACTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = said;
                    let swapping = crate::clock::now();
                    let swapping_real = std::time::Instant::now();
                    crate::platform::release_memory();
                    //  A `hints` wants it too: which copy to walk is the one under the pointer, and
                    //  that is only known if the desktop is asked (Hyprland, pleamar-wm).
                    //  With a single one there is nothing to choose, and each move would wake the render.
                    crate::platform::CURSOR_WANTED.store(fresh.wants_cursor || fresh.hints.len() > 1, std::sync::atomic::Ordering::Relaxed);
                    // The properties with the same name survive the change. Found by name in
                    // a table: looked for along the old list, a scene of 57 000 properties
                    // compared names three billion times, and its window stood still ten
                    // seconds each time a plugin came or went.
                    // A list kept where it was (`keep: visible`) or stuck to its end (`stick: end`)
                    // carries on as it was, found by its scroll's name: taken for a list seen for the
                    // first time, it jumped to its end and every text in sight came in a frame late.
                    let lists_were: Vec<(&'static str, Option<(usize, f32)>, Option<(f32, bool, Option<Instant>)>)> = if fresh.rows.grown {
                        scene
                            .behaviors
                            .iter()
                            .enumerate()
                            .filter_map(|(k, b)| match b {
                                Behavior::Keep { scroll, .. } => Some((scene.props.get(scroll.0 as usize)?.0, kept.get(&k).copied(), None)),
                                Behavior::Stick { scroll, .. } => Some((scene.props.get(scroll.0 as usize)?.0, None, stuck.get(&k).copied())),
                                _ => None,
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                    settle_made = fresh.rows.grown.then(|| (fresh.props.iter().map(|p| p.0.starts_with('\u{b7}')).collect(), 8));
                    // A mount's copy of a value (`·margN`: an argument, a shared colour's channel) is
                    // numbered in the order the scene was read: another mount before it, and the
                    // same name is another value's. One that is a constant has nothing that sets it
                    // again, so it is the new scene's, never the old one's (a piece shown in a chat
                    // left every shared `ink` and `card` with the alpha of a tint, until a restart).
                    let bound: std::collections::HashSet<usize> =
                        fresh.behaviors.iter().filter_map(|b| match b { Behavior::Bind { prop, .. } => Some(prop.0 as usize), _ => None }).collect();
                    let constant_copy = |k: usize, name: &str| name.starts_with("\u{b7}marg") && !bound.contains(&k);
                    props = Props::new(carry_props(
                        &scene.props,
                        &props,
                        &fresh.props,
                        |name| fresh_props.get(name).copied(),
                        &doubled_props,
                        |k| constant_copy(k, fresh.props[k].0),
                    ));
                    // What was true and what the texts said also survives: on a
                    // hot reload, the scene carries on where it was.
                    let hot = !scene.props.is_empty();
                    // Whoever follows names finds them again in the new one.
                    tails.iter_mut().for_each(crate::agent::Follow::lost);
                    // (A live colour's facts are what its files say now: never what the scene before had.)
                    let live = |k: usize| fresh.facts[k].0.starts_with(crate::language::LIVE_PREFIX);
                    let mut next: Vec<f32> = fresh.facts.iter().map(|f| f.1).collect();
                    {
                        let next = std::cell::RefCell::new(&mut next);
                        carry_by_name(
                            scene.facts.len().min(facts.len()),
                            |j| scene.facts[j].0,
                            fresh.facts.len(),
                            |k| fresh.facts[k].0,
                            |name| fresh_names.facts.get(name).copied(),
                            &doubled_facts,
                            |k, j| {
                                if !live(k) {
                                    next.borrow_mut()[k] = facts[j];
                                }
                            },
                            |k, c| {
                                if !live(k) {
                                    let v = next.borrow()[c];
                                    next.borrow_mut()[k] = v;
                                }
                            },
                        );
                    }
                    facts = Facts::new(next);
                    // What is held by a zone's, a text's or an instruction's place —pressed,
                    // dragged, typed in, selected— is found again by its name: a scene read
                    // again with more rows (`language::rows`) has the places after those rows
                    // moved, and a saved one may have them moved too. Not found, it is let go.
                    {
                        let held = drag.is_some() || handle_held.is_some() || carry_tried.is_some() || last_click.is_some() || wheel_latch.is_some() || (fresh.rows.grown && inside.contains(&true));
                        let zone_named: NameMap<&str, usize> =
                            if held { fresh.zones.iter().enumerate().rev().map(|(k, z)| (z.id, k)).collect() } else { Default::default() };
                        let zone_again = |k: usize| scene.zones.get(k).and_then(|z| zone_named.get(z.id).copied());
                        drag = drag.and_then(|(k, p, t)| Some((zone_again(k)?, p, t)));
                        handle_held = handle_held.and_then(zone_again);
                        carry_tried = carry_tried.and_then(zone_again);
                        last_click = last_click.and_then(|(k, t, p)| Some((zone_again(k)?, t, p)));
                        wheel_latch = wheel_latch.and_then(|l| Some(WheelLatch { zone: zone_again(l.zone)?, ..l }));
                        // More rows made: what the pointer is over stays so (its hover does not
                        // go out and come in again).
                        let was_inside = std::mem::take(&mut inside);
                        inside = Under::new(fresh.zones.len());
                        if fresh.rows.grown {
                            for k in was_inside.iter().enumerate().filter(|(_, i)| **i).map(|(k, _)| k) {
                                if let Some(n) = zone_again(k) {
                                    inside.set(n, true);
                                }
                            }
                        }
                        let text_again = |k: usize| scene.texts.get(k).and_then(|t| fresh.texts.iter().position(|n| n.0 == t.0));
                        for e in [&mut editing, &mut parked] {
                            if let Some(f) = e.as_ref().map(|e| text_again(e.field)) {
                                match f {
                                    Some(f) => e.as_mut().unwrap().field = f,
                                    None => *e = None,
                                }
                            }
                        }
                        // A selected text: still the same instruction where it was.
                        if let Some(s) = &selection {
                            let same = match (scene.instrs.get(s.at), fresh.instrs.get(s.at)) {
                                (Some(a), Some(b)) => format!("{a:?}") == format!("{b:?}"),
                                _ => false,
                            };
                            if !same {
                                selection = None;
                            }
                        }
                    }
                    was_live = vec![false; fresh.zones.len()];
                    follows = Follows::default();
                    warning = None;
                    with_warning.clear();
                    anchors_set = fresh.surfaces.iter().map(|s| s.anchor).collect();
                    margins_set = fresh.surfaces.iter().map(|s| s.margin).collect();
                    blinks = fresh
                        .behaviors
                        .iter()
                        .enumerate()
                        .filter_map(|(k, c)| match c {
                            Behavior::Blink { every, .. } => {
                                Some((k, (crate::clock::now() + Duration::from_secs_f32(rng.between(every.0, every.1) * 0.6), None)))
                            }
                            _ => None,
                        })
                        .collect();
                    layers = fresh.layers.iter().map(|c| LayerState::new(c.claims.len(), hot)).collect();
                    rules = fresh
                        .rules
                        .iter()
                        .map(|r| {
                            let mut e = RuleState::default();
                            if let Trigger::Every { between, .. } = &r.when {
                                e.next = Some(crate::clock::now() + Duration::from_secs_f32(rng.between(between.0, between.1)));
                            }
                            e
                        })
                        .collect();
                    gesture = None;
                    pending.clear();
                    // What it measures. `full` (0) is what its monitor measures, which
                    // the surface already knows: it is kept, or a reload left the scene
                    // 0 × 0 and everything drawn from its corner —a wallpaper— went
                    // unpainted.
                    // A window measures what its compositor gave it (tiled, maximised,
                    // resized by hand), not what its scene asks for: a hot reload keeps that,
                    // or everything in it —a terminal's grid— was laid out at the scene's
                    // size until the compositor said its size again, which may be never.
                    let hud = if op.hud { HUD_HEIGHT } else { 0.0 };
                    let window_kept = hot && scene.surfaces.first().is_some_and(|s| s.window.is_some()) && fresh.surface().window.is_some();
                    if !window_kept {
                        size = (
                            if fresh.surface().width == 0 { size.0 } else { fresh.surface().width as f32 },
                            if fresh.surface().height == 0 { size.1 } else { fresh.surface().height as f32 + hud },
                        );
                    }
                    let mut old_texts = std::mem::take(&mut texts.all);
                    let mut next: Vec<Option<String>> = vec![None; fresh.texts.len()];
                    {
                        let next = std::cell::RefCell::new(&mut next);
                        carry_by_name(
                            scene.texts.len().min(old_texts.len()),
                            |j| scene.texts[j].0,
                            fresh.texts.len(),
                            |k| fresh.texts[k].0,
                            |name| fresh_names.texts.get(name).copied(),
                            &[],
                            |k, j| next.borrow_mut()[k] = Some(std::mem::take(&mut old_texts[j])),
                            |_, _| {},
                        );
                    }
                    texts.all = next.into_iter().zip(&fresh.texts).map(|(v, t)| v.unwrap_or_else(|| t.1.clone())).collect();
                    texts.said += 1;
                    shown_locale = None;
                    // Read again with more rows, its pictures and fonts are the ones it had: what the
                    // workshop laid out and made stays (made again, every text was blank for a frame).
                    // So does a scene put in place with the same pictures and fonts, whose files were not
                    // written since (a theme of the same pictures swapped, a scene given back): laid out
                    // again, every text in sight was made again before it was shown (a quarter of a second
                    // for ola's).
                    let stats_now = crate::text::picture_stats(&fresh);
                    let same_pictures = hot
                        && fresh.fonts == scene.fonts
                        && format!("{:?}", fresh.images) == format!("{:?}", scene.images)
                        && (fresh.rows.grown
                            || (stats_now == picture_stats_were
                                && crate::text::sheet_images(&fresh) == crate::text::sheet_images(&scene)
                                && crate::text::boxed_images(&fresh) == crate::text::boxed_images(&scene)));
                    picture_stats_were = stats_now;
                    atlas_stale = !same_pictures;
                    if same_pictures && !fresh.rows.grown {
                        letters.forget_places();
                    }
                    // A surface saved at another size, edge, margin, room or level
                    // changes in place: it kept its first ones until the scene
                    // started again, and what grew past them was cut off. One that
                    // became another kind of thing or went to other monitors is
                    // only made again when the scene starts again: it says so.
                    let shape = |s: &crate::scene::Surface| (s.width, s.height, s.anchor, s.margin, s.exclusive_zone, s.level);
                    for (k, (was, now)) in scene.surfaces.iter().zip(&fresh.surfaces).enumerate() {
                        if shape(was) != shape(now) {
                            crate::platform::reshape(k, now);
                        }
                        if was.window != now.window || was.lock_screen != now.lock_screen || was.screens != now.screens || was.keyboard != now.keyboard {
                            println!("reload · surface {k} is now another kind of surface, on other monitors or with another keyboard: that is applied when the scene starts again");
                        }
                    }
                    if !scene.surfaces.is_empty() && scene.surfaces.len() != fresh.surfaces.len() {
                        println!("reload · the scene now has {} surfaces instead of {}: the new ones appear when it starts again", fresh.surfaces.len(), scene.surfaces.len());
                    }
                    println!(
                        "render · scene: {} properties, {} instructions, {} facts, {} layers, {} gestures, {} rules, {} zones",
                        fresh.props.len(), fresh.instrs.len(), fresh.facts.len(), fresh.layers.len(),
                        fresh.gestures.len(), fresh.rules.len(), fresh.zones.len()
                    );
                    // The old one is let go on a thread of its own: freeing a big scene (Atalaya's 190 000
                    // instructions with their sums) took a quarter of a second here, on the thread that paints.
                    let grown = fresh.rows.grown;
                    let gone = std::mem::replace(&mut scene, fresh);
                    names = fresh_names;
                    // A page asked for (`include … while`): how long it took to come.
                    if let Some((at, def)) = let_go.asked_at
                        && let Some(p) = scene.pages.iter().find(|p| p.def == def && !p.out)
                    {
                        println!("pages  · {} on screen {:.0} ms after its condition held", p.file, at.elapsed().as_secs_f64() * 1000.0);
                        let_go.asked_at = None;
                    }
                    // A row's branch asked for (its record shows it): how long it took to come.
                    if let Some((at, key)) = &let_go.branch_asked_at
                        && scene.rows.branches.iter().any(|b| b.made && b.key == *key)
                    {
                        println!("rows   · a row's branch ({key}) on screen {:.0} ms after its record showed it", at.elapsed().as_secs_f64() * 1000.0);
                        let_go.branch_asked_at = None;
                    }
                    // A list's `count` or `total` said past the rows of the scene that was: this one may have them.
                    for (name, v) in std::mem::take(&mut rows_over) {
                        if let Some(i) = names.fact(&scene, name) {
                            facts[i] = rows_count(&scene, name, v, &mut rows_over);
                        }
                    }
                    // Or kept, to be given back if its files say the same again (`from_file::keep`).
                    // On the scenes thread, where it was read: what it held goes back to the system.
                    // (As it was read: without the branches stamped at run time.)
                    crate::scenes::from_file::let_go_shown(gone);
                    if !grown {
                        scenes_placed += 1;
                        shown_pending = Some((scenes_placed, crate::clock::now(), swapping_real));
                    }
                    // Read again with more rows: what the compiler made (layout's sums and springs)
                    // is put where it goes before the first frame, so the list is drawn as it was.
                    if let Some((made, _)) = &settle_made {
                        settle_made_now(&scene, props.all_mut(), &facts, made);
                    }
                    own_screens = OwnScreens::of(&scene);
                    card_wants = crate::gpu::Wants::of(&scene);
                    lazy_rt.reset(&scene);
                    // Read again (not grown with more rows, whose list is drawn as it was, nor in a
                    // film): unless what is being written in is one of the instances to come.
                    let written_in = editing.as_ref().is_none_or(|e| scene.instrs.iter().any(|x| matches!(x, Instr::Field(f) if f.text.0 as usize == e.field)));
                    if hot && !grown && written_in && (!filming || *row_size::SLOWLY) {
                        lazy_rt.ahead.settle();
                    }
                    unit_loader.reset(scene.lazy.deferred_units.len());
                    idle_paced = IdlePaced::default();
                    z_memo = None;
                    window_instrs = Placed::default();
                    zs = ZoneSprings::default();
                    regions_of = None;
                    sleepers = Sleepers::default();
                    draw.hidden.clear();
                    draw.new_scene();
                    // The list made from the scene that was is not this one's: a saved part whose
                    // facts, properties, texts and pages asleep are the same as before (a colour or
                    // a place written again, in an `include` or in the scene) kept showing the old
                    // drawing until something it read changed (`same_scene` compares those, not
                    // the instructions).
                    compose_memo = None;
                    zone_memo = ZoneMemo::default();
                    // A walking of the scene that was is over: its zones and its element are
                    // numbers of that scene. Its rows, which a fact carries over by its name, go
                    // down with it, and no pick of it is pressed in this one.
                    walking.forget();
                    hint_seen.clear();
                    hint_moved = None;
                    hint_pick = None;
                    hint_pick_key = None;
                    hint_pick_holds = false;
                    hint_hold = None;
                    hint_let_go = false;
                    hint_wanted = None;
                    for h in 0..scene.hints.len() {
                        crate::hint::unpublish(&scene, h, &mut facts);
                    }
                    agent_index = None;
                    keeps = scene.behaviors.iter().enumerate().filter(|(_, b)| matches!(b, Behavior::Keep { .. })).map(|(k, _)| k).collect();
                    kept.clear();
                    sticks = scene.behaviors.iter().enumerate().filter(|(_, b)| matches!(b, Behavior::Stick { .. })).map(|(k, _)| k).collect();
                    for b in &scene.behaviors {
                        match b {
                            Behavior::Stick { scroll, pinned, .. } => { lazy_rt.stick_scrolls.insert(scroll.0, *pinned); }
                            Behavior::Keep { scroll, .. } => { lazy_rt.keep_scrolls.insert(scroll.0); }
                            _ => {}
                        }
                    }
                    stuck.clear();
                    stuck_resting.clear();
                    stuck_going.clear();
                    for &k in keeps.iter().chain(&sticks) {
                        let (scroll, is_keep) = match &scene.behaviors[k] {
                            Behavior::Keep { scroll, .. } => (scroll, true),
                            Behavior::Stick { scroll, .. } => (scroll, false),
                            _ => continue,
                        };
                        let Some(name) = scene.props.get(scroll.0 as usize).map(|p| p.0) else { continue };
                        for (_, was_kept, was_stuck) in lists_were.iter().filter(|w| w.0 == name) {
                            match (is_keep, was_kept, was_stuck) {
                                (true, Some(v), _) => {
                                    kept.insert(k, *v);
                                }
                                (false, _, Some(v)) => {
                                    stuck.insert(k, *v);
                                }
                                _ => {}
                            }
                        }
                    }
                    if let Some(n) = &scene.nest {
                        if nest.is_none() {
                            nest = crate::platform::start_nest(n.max, op.to_self.clone());
                            if n.desk > 0 {
                                if let Some(send) = &nest {
                                    send(ToNest::Desk { first: n.max, count: n.desk });
                                }
                            }
                        }
                        nest_windows.resize_with(nest_windows.len().max(n.max + n.desk), NestWindow::default);
                        for w in &mut nest_windows {
                            for p in &mut w.pieces {
                                p.uploaded = false;
                            }
                            w.ask = None;
                            w.maximized = None;
                        }
                        nest_size = (0, 0);
                    }
                    // A window's zone is named like it: `win.3`, with the copy's mark if it has one.
                    nest_zones = scene
                        .zones
                        .iter()
                        .map(|z| {
                            let n = scene.nest.as_ref()?;
                            let bare = z.id.split('#').next().unwrap_or(z.id);
                            bare.strip_prefix(&format!("{}.", n.name))?.parse::<usize>().ok().filter(|k| *k < n.max)
                        })
                        .collect();
                    // Its own shaders: the pipeline is only remade if they changed.
                    if let Some(g) = gpu.as_mut() {
                        g.set_lens_image(scene.lens_image.as_deref());
                        g.set_shaders(&card_wants);
                        g.set_blur(scene.blur.as_ref());
                    }
                    if hot {
                        println!("reload · the new scene put in place in {:.1} ms", swapping_real.elapsed().as_secs_f64() * 1000.0);
                    }
                    let _ = swapping;
                }
                ToRender::Sheet(n) => {
                    let first_card = gpu.is_none();
                    if first_card && crate::gpu::timing_enabled() {
                        println!("timing · the first surface arrives {} ms after starting", crate::clock::since(op.start_time).as_millis());
                    }
                    // The card for the first surface: if none can show on it yet —a compositor
                    // that has not offered the card's buffers, as pleamar-wm in its first
                    // seconds— the sheet waits and is asked again (R6: it panicked).
                    // Its pipelines are built for the scene's shaders, picture and blur: then the
                    // three calls below find them made (`Wants`). The card made while starting is
                    // taken if it fits, and let go if not (`gpu::Early`).
                    if gpu.is_none() {
                        let first = match &n.target {
                            crate::gpu::Target::Surface(s) => Some(s),
                            crate::gpu::Target::Frames(_) => None,
                        };
                        match Gpu::for_scene(&instance, first, &card_wants, early.take()) {
                            Ok(g) => {
                                if let Some(since) = card_waiting.take() {
                                    println!("render · a card can show on the surface now, after {} ms", crate::clock::since(since).as_millis());
                                }
                                gpu = Some(g);
                            }
                            Err(crate::gpu::NotYet(why)) => {
                                let now = crate::clock::now();
                                let since = *card_waiting.get_or_insert(now);
                                let waited = now.saturating_duration_since(since);
                                if waited.is_zero() || waited.as_secs() / 10 != card_said_at {
                                    card_said_at = waited.as_secs() / 10;
                                    println!("render · {why}: asked again every {} ms", CARD_AGAIN.as_millis());
                                }
                                waiting_sheets.push(n);
                                card_again_at = Some(std::time::Instant::now() + CARD_AGAIN);
                                continue;
                            }
                        }
                    }
                    let g = gpu.as_mut().expect("the card, just made");
                    let t_scene_gpu = std::time::Instant::now();
                    g.set_lens_image(scene.lens_image.as_deref());
                    g.set_shaders(&card_wants);
                    g.set_blur(scene.blur.as_ref());
                    if first_card && crate::gpu::timing_enabled() {
                        println!("timing · the scene's own shaders and blur on the card: {} ms", t_scene_gpu.elapsed().as_millis());
                    }
                    letters.allow_atlas(g.atlas_most());
                    // A scene that asks for "the full width" measures whatever its monitor measures, and it
                    // can know it: `screen.width`.
                    // A window measures whatever the compositor has given it, and that can change.
                    let is_window = scene.surface().window.is_some();
                    let its_own = n.view.surface == 0 && n.view.popup.is_none();
                    // A named surface publishes what it measures (see `SheetSize`). A
                    // lock one has a copy per monitor, and they all share the name: the
                    // largest of them, so that a background drawn that big covers each
                    // —the last one alone gave a portrait monitor a landscape picture—.
                    let measures = if scene.surfaces.get(n.view.surface).is_some_and(|s| s.lock_screen) {
                        sheets.iter().filter(|l| l.view.surface == n.view.surface && l.view.popup.is_none()).fold((n.size.0 as f32, n.size.1 as f32), |(w, h), l| (w.max(l.view.size.0), h.max(l.view.size.1)))
                    } else {
                        (n.size.0 as f32, n.size.1 as f32)
                    };
                    if let Some((w, h)) = scene.surfaces.get(n.view.surface).and_then(|s| s.size_props).filter(|_| n.view.popup.is_none()) {
                        for (p, v) in [(w, measures.0), (h, measures.1)] {
                            props[p.0 as usize] = Animated { x: v, v: 0.0, target: v, spring: props[p.0 as usize].spring };
                        }
                    }
                    if (scene.surface().width == 0 || is_window) && its_own {
                        size.0 = n.size.0 as f32;
                    }
                    // And the whole height too: `size: full, full` measures its monitor
                    // both ways. It used to take only the width, and a scene laid out
                    // with `screen.height` —a whole desktop— got 0 for it.
                    if (scene.surface().height == 0 || is_window) && its_own {
                        size.1 = n.size.1 as f32;
                    }
                    // Only the scene's own surface says what the screen measures: a
                    // named one —a corner of 120 px— said it was the screen's height.
                    if its_own {
                        let height = if is_window || scene.surface().height == 0 { n.size.1 as f32 } else { scene.surface().height as f32 };
                        for (k, (name, _)) in scene.facts.iter().enumerate() {
                            match *name {
                                "screen.width" => facts[k] = size.0,
                                "screen.height" => facts[k] = height,
                                _ => {}
                            }
                        }
                    }
                    // With `screens: each`, each copy knows which monitor it belongs to: its name and
                    // what it measures. It is what lets it show its own things and not the other one's.
                    // Only the copies of the main one: a surface with a name —the
                    // recording corner, the lock— also has instance 0, and when it
                    // arrived later it TRAMPLED `screen.0.name` with its monitor. With the
                    // corner on DP-3, both copies said "DP-3" and the logic did not
                    // know which was which.
                    // A scene whose surfaces all have a name —a shell: a background, a bar,
                    // panels— has no main one: then the copies of its FIRST surface say it,
                    // and only those (the others would trample them as above). Without
                    // them `screen.width` was 0 inside every one of its surfaces.
                    let no_main = !scene.surfaces.iter().any(|s| s.name.is_empty());
                    let first = scene.surfaces.first().map(|s| s.name.as_str()).unwrap_or("");
                    if let Some(its_own) = scene.surfaces.get(n.view.surface).filter(|s| s.name.is_empty() || (no_main && s.name == first)) {
                        let k = its_own.instance;
                        if let Some(i) = scene.texts.iter().position(|t| t.0 == format!("screen.{k}.name")) {
                            let many = scene.texts.len().max(texts.len());
                            texts.resize(many, String::new());
                            texts[i] = n.name.clone();
                            let _ = to_logic.send(Event::Text(scene.texts[i].0, n.name.clone()));
                        }
                        for (part, v) in [("width", n.size.0 as f32), ("height", n.size.1 as f32)] {
                            if let Some(i) = scene.facts.iter().position(|h| h.0 == format!("screen.{k}.{part}")) {
                                facts[i] = v;
                            }
                        }
                    }
                    {
                        // Which surface of the scene it is, not just the sheet number: with
                        // `screens: each` there are several alike and it is worth knowing which landed where.
                        let which = scene.surfaces.get(n.view.surface).map_or(String::new(), |s| match (s.name.as_str(), s.instance) {
                            ("", 0) => String::new(),
                            ("", k) => format!(" · copy {k}"),
                            (name, 0) => format!(" · {name}"),
                            (name, k) => format!(" · {name} copy {k}"),
                        });
                        println!("render · surface {} on {} · {}×{} · scale {} · {:.0} Hz{which}", n.id, n.name, n.size.0, n.size.1, n.scale, n.mhz as f32 / 1000.0);
                    }
                    // A film has nobody to read it; a lock screen is not told (`describe`).
                    if !crate::platform::film::on() && scene.surfaces.get(n.view.surface).is_some_and(|f| !f.lock_screen) {
                        screen_readers.add(n.id, &n.name, &op.to_self);
                    }
                    sheets.push(g.sheet(*n, size));
                    if let Some(i) = scene.facts.iter().position(|h| h.0 == "screens.count") {
                        facts[i] = screens_showing(&sheets, &scene.surfaces) as f32;
                    }
                    assign_pace(g, &mut sheets, size, op.no_vsync);
                    region = vec![[i32::MIN; 4]];
                }
                ToRender::SheetGone(id) => {
                    waiting_sheets.retain(|w| w.id != id);
                    screen_readers.remove(id);
                    sheets.retain(|l| l.id != id);
                    crate::platform::sheet_released(id);
                    println!("render · surface {id} gone; {} left", sheets.len());
                    if let Some(i) = scene.facts.iter().position(|h| h.0 == "screens.count") {
                        facts[i] = screens_showing(&sheets, &scene.surfaces) as f32;
                    }
                    if let Some(g) = &gpu {
                        assign_pace(g, &mut sheets, size, op.no_vsync);
                    }
                }
                // A text laid out, an image loaded: the list is made again with
                // it. Kept as it was, a scene that does not move painted its old
                // list —made before the text was there— and never another: after
                // a reload its texts stayed unwritten.
                // (Which stretches of the drawing it changes is seen to before composing.)
                ToRender::Workshop(p) => {
                    letters.receive(*p);
                }
                // A window someone stretches: the sheet changes, and with it what the
                // scene reads in `screen.width` and `screen.height`.
                // A capture of what is behind a glass: the background is unmixed, and if
                // something has changed, that sheet is painted again. And the next one is
                // asked for, which will not arrive until something changes on screen.
                ToRender::Backdrop(d) => {
                    if let Some(g) = &gpu {
                        handle_backdrop(g, &mut sheets, d);
                    }
                }
                ToRender::Shown(id, at, refresh) => rates_changed |= note_shown(&mut sheets, &mut shown_pace, id, at, refresh),
                ToRender::Frame(id) => {
                    if frame_requested == Some(id) {
                        frame_ready = true;
                    }
                    if !seen_again.contains(&id) {
                        seen_again.push(id);
                    }
                    in_flight.retain(|f| f.0 != id);
                    if !answers.contains(&id) {
                        answers.push(id);
                    }
                }
                ToRender::SheetSize(id, new_size) => {
                    if let (Some(g), Some(l)) = (&gpu, sheets.iter_mut().find(|l| l.id == id)) {
                        // As the system measures it; the scene, its zoom times smaller.
                        l.own_size = new_size;
                        let new_size = (new_size.0 / l.zoom, new_size.1 / l.zoom);
                        sheet_measures(g, l, new_size, &scene, &mut props, &mut facts, &mut size);
                    }
                }
                ToRender::Scale(id, e) => {
                    if let (Some(g), Some(l)) = (&gpu, sheets.iter_mut().find(|l| l.id == id)) {
                        l.own_scale = e;
                        let e = e * l.zoom;
                        if (l.scale - e).abs() > 0.001 {
                            println!("render · surface {id}: scale {} → {e}", l.scale);
                            l.scale = e;
                            g.reconfigure(l, size);
                        }
                    }
                }
                ToRender::Command(Command::Animate(t)) => pending.push((crate::clock::now() + t.delay, t)),
                ToRender::Command(Command::Impulse { prop, velocity }) => props[prop.0 as usize].v += velocity,
                ToRender::Command(Command::Block(d)) => block = Some(d),
                // What is unread, told from outside (`--say wm "text win.badges discord:2"`): the docks show it.
                ToRender::Text(name, value) if scene.nest.as_ref().is_some_and(|n| name == format!("{}.badges", n.name)) => {
                    if let Some(k) = scene.texts.iter().position(|t| t.0 == name) {
                        texts[k] = value;
                    }
                    if let Some(n) = scene.nest.clone() {
                        nest_places(&scene, &mut facts, &mut texts, &to_logic, &n, &nest_order, &nest_screens, &mut desks);
                    }
                }
                ToRender::Text(name, value) => match names.text(&scene, name) {
                    Some(i) => {
                        // The field being written in, written by the logic (a mention
                        // completed, a draft restored): its cursor goes to the end of what
                        // it says now, not where it was in what it said before (C5).
                        if let Some(ed) = editing.as_mut().filter(|e| e.field == i && texts[i] != value) {
                            ed.cursor = value.len();
                            ed.anchor = value.len();
                        }
                        texts[i] = value;
                    }
                    // A canvas the logic keeps only to save (a sheet no image shows) is
                    // still told when it changes: nothing is wrong, nothing to say.
                    None if name.contains("·canvas.") => {}
                    None => eprintln!("render · I don't know the text '{name}'"),
                },
                ToRender::UnitsLoaded => unit_loader.take(&mut scene, &mut lazy_rt),
                ToRender::RefreshUnits(units) => {
                    for fresh in units {
                        if let Some((i, source)) = scene.lazy.deferred_units.iter_mut().enumerate().find(|(_, s)| s.path == fresh.path && s.component == fresh.component && s.shared == fresh.shared && s.interface == fresh.interface) {
                            *source = fresh;
                            if let Some(proto) = unit_loader.refresh(i) {
                                for (slot, state) in lazy_rt.slots.iter().enumerate() {
                                    if state.proto == Some(proto) {
                                        lazy_rt.swap_now.push((slot, proto as usize));
                                    }
                                }
                            }
                        }
                    }
                    lazy_rt.recheck();
                }
                ToRender::Units(swaps, reply) => {
                    // Only units changed (`units::reload`): their instances swapped in place, attached
                    // again from the new proto by `sync_lazy_branches` in this same frame.
                    let t0 = std::time::Instant::now();
                    let mut said = Vec::new();
                    let mut failed = None;
                    for w in &swaps {
                        match crate::units::reload::swap_in(&mut scene, &mut lazy_rt, &w.old, &w.new) {
                            Ok(n) => {
                                unit_loader.swap(w.old.key, &w.new);
                                said.push(format!("{} ({n} instance{})", w.path.display(), if n == 1 { "" } else { "s" }));
                            }
                            Err(why) => {
                                failed = Some(format!("{}: {why}", w.path.display()));
                                break;
                            }
                        }
                    }
                    match failed {
                        Some(why) => {
                            let _ = reply.send(Err(why));
                        }
                        None => {
                            scenes_placed += 1;
                            shown_pending = Some((scenes_placed, crate::clock::now(), std::time::Instant::now()));
                            let _ = reply.send(Ok(format!("{} swapped in {:.2} ms", said.join(", "), t0.elapsed().as_secs_f64() * 1000.0)));
                        }
                    }
                }
                ToRender::LiveValues(set, fonts) => {
                    // A font file replaced at its path: what is written is laid out again with it.
                    atlas_stale |= fonts;
                    for (h, v) in set {
                        if let Some(f) = facts.get_mut(h.0 as usize) {
                            *f = v;
                        }
                    }
                    scenes_placed += 1;
                    shown_pending = Some((scenes_placed, crate::clock::now(), std::time::Instant::now()));
                }
                ToRender::Fact(name, v) => match names.fact(&scene, name) {
                    Some(i) if name == "drag.over" && v == 0.0 && !drops.is_empty() => over_later = Some(i),
                    Some(i) if !scene.rows.cut.is_empty() => facts[i] = rows_count(&scene, name, v, &mut rows_over),
                    Some(i) => facts[i] = v,
                    None => eprintln!("render · I don't know the fact '{name}'"),
                },
                ToRender::Monitor((w, h)) => {
                    for (k, (name, _)) in scene.facts.iter().enumerate() {
                        match *name {
                            "monitor.width" => facts[k] = w,
                            "monitor.height" => facts[k] = h,
                            _ => {}
                        }
                    }
                }
                ToRender::LockScreen(held) => {
                    if !held {
                        // It has not granted it, or it has ended it: what was being painted is released
                        // and then the surfaces. It stays noted as requested, so as
                        // not to try again until the scene releases it itself.
                        for &k in &locks {
                            sheets.retain(|l| !(l.view.surface == k && l.view.popup.is_none()));
                        }
                        let _ = crate::platform::lock_screen(Vec::new());
                        if let Some(g) = &gpu {
                            assign_pace(g, &mut sheets, size, op.no_vsync);
                        }
                    }
                    if let Some(k) = scene.facts.iter().position(|(n, _)| *n == "lock.held") {
                        facts[k] = if held { 1.0 } else { 0.0 };
                    }
                }
                ToRender::PopupClosed(k) => {
                    // They have clicked outside: first what was painting in it is released, then it.
                    // Its children (`parent:`) go first: a popup cannot go while one of its own is open.
                    for c in (k + 1..scene.popups.len()).rev() {
                        let mut up = scene.popups[c].parent;
                        while let Some(p) = up.filter(|p| *p != k) {
                            up = scene.popups[p].parent;
                        }
                        if up == Some(k) && popups.get(c).is_some_and(Option::is_some) {
                            sheets.retain(|l| l.view.popup != Some(c));
                            crate::platform::popup(c, None);
                            popups[c] = None;
                        }
                    }
                    sheets.retain(|l| l.view.popup != Some(k));
                    crate::platform::popup(k, None);
                    if let Some(g) = &gpu {
                        assign_pace(g, &mut sheets, size, op.no_vsync);
                    }
                    if let Some(open) = popups.get_mut(k) {
                        *open = None;
                    }
                    if let Some(em) = scene.popups.get(k) {
                        let h = em.open.0 as usize;
                        facts[h] = 0.0;
                        let _ = to_logic.send(Event::Fact(scene.facts[h].0, 0.0));
                    }
                }
                // (`--say fact`, read where it was said and told to the logic there.)
                ToRender::ExternalFactTold(name, v) => match names.fact(&scene, name) {
                    Some(i) => facts[i] = v,
                    None => eprintln!("render · I don't know the fact '{name}'"),
                },
                ToRender::ExternalFact(name, written) => match names.fact(&scene, name) {
                    Some(i) => {
                        let kind = scene.types.iter().find(|(n, _)| n == name).map(|(_, t)| t);
                        let v = kind.and_then(|t| t.from_text(&written)).or_else(|| written.parse().ok()).or(match written.as_str() { "true" => Some(1.0), "false" => Some(0.0), _ => None });
                        match v {
                            Some(v) => {
                                facts[i] = v;
                                // The logic did not set it: let it know.
                                let _ = to_logic.send(Event::Fact(name, v));
                            }
                            None => eprintln!("render · '{name}' cannot be '{written}'"),
                        }
                    }
                    None => eprintln!("render · I don't know the fact '{name}'"),
                },
                ToRender::Probe(None) => probe = Some(crate::probe::Probe::new()),
                ToRender::Cost(crate::cost::Ask::Start) => meter = Some(crate::cost::Meter::new()),
                ToRender::Cost(crate::cost::Ask::Say { json, stop, to }) => {
                    let said = match meter.as_mut() {
                        Some(m) => {
                            m.asked = crate::clock::now();
                            m.report(json)
                        }
                        None if stop => "not measuring\n".to_owned(),
                        None => {
                            meter = Some(crate::cost::Meter::new());
                            "measuring: ask `cost` again for what each unit cost since\n".to_owned()
                        }
                    };
                    if stop {
                        meter = None;
                    }
                    let _ = to.send(said);
                }
                ToRender::Probe(Some(reply_to)) => {
                    let r = match probe.take() {
                        Some(p) => p.report(&crate::probe::Context {
                            card: gpu.as_ref().map_or_else(|| "none yet".into(), Gpu::describe),
                            card_memory: gpu.as_ref().and_then(|g| g.device.generate_allocator_report()).map(|r| r.total_allocated_bytes as f64 / 1e6),
                            monitors: sheets
                                .iter()
                                .map(|l| {
                                    let (w, h) = l.px();
                                    let hz = if l.mhz > 0 { format!("{:.0} Hz", l.mhz as f32 / 1000.0) } else { "refresh not told".into() };
                                    format!("{} · {w}×{h} · {hz} · scale {}{}{}", if l.name.is_empty() { "surface" } else { &l.name }, l.scale, if l.drives_pace { " · sets the pace" } else { "" }, if l.open { "" } else { " · closed" })
                                })
                                .collect(),
                            windows: nest_windows.iter().filter(|w| !w.pieces.is_empty()).count(),
                            scene: format!("{} instructions, {} properties, {} rules, {} zones", scene.instrs.len(), scene.props.len(), scene.rules.len(), scene.zones.len()),
                            rate: rate_now,
                        }),
                        None => "? it was not measuring: `probe start` first".into(),
                    };
                    let _ = reply_to.send(r);
                }
                ToRender::Act(act, reply_to) => acts.push_back((act, reply_to, 0)),
                ToRender::Wait(src, reply_to) => match crate::agent::Cond::parse(&scene, &src) {
                    Ok((cond, timeout)) => {
                        let now = crate::clock::now();
                        waits.push((cond, now, now + timeout, reply_to));
                    }
                    Err(m) => {
                        let _ = reply_to.send(format!("? {m}\n"));
                    }
                },
                ToRender::Watch(lines, until) => {
                    let c = Ctx { props: &props, facts: &facts, seen: None };
                    let _ = lines.send(format!("watching for {:.0} s", until.saturating_duration_since(crate::clock::now()).as_secs_f32()));
                    watchers.push(Watcher { lines, until, start: crate::clock::now(), before: crate::agent::before(&scene, c, &texts, open_surfaces(&scene, &sheets)) });
                }
                ToRender::Follow(mut f) => {
                    f.start(&scene, &facts, &texts);
                    tails.push(*f);
                }
                ToRender::Reader(e) => {
                    screen_readers.heard(&e);
                    match e {
                        crate::a11y::Event::Listening(_) => {
                            // Before the next frame would be, as AccessKit asks.
                            reader_dirty = true;
                            reader_next = crate::clock::now();
                        }
                        crate::a11y::Event::Act(_, node, ask) => {
                            if let Some(k) = crate::a11y::zone_of(node).filter(|k| *k < scene.zones.len()) {
                                reader_acts.push_back((k, ask));
                            }
                        }
                        crate::a11y::Event::Gone(_) => {}
                    }
                }
                ToRender::Describe(json, reply_to) => {
                    describing.push((json, reply_to));
                    draw.collect_texts = true;
                    compose_memo = None;
                }
                // Answered once a round has gone by with nothing asleep (see `Sleepers`): a property
                // nobody sees may not be what it is now.
                // Answered at the end of the rules and springs of a round with nothing asleep (see
                // `Sleepers`): a property nobody sees may not be what it is now.
                ToRender::Query(name, reply_to) => {
                    sleepers.hold = 2;
                    pending_queries.push((name, reply_to));
                }
                ToRender::Signal(name) => match scene.signals.iter().position(|s| s.0 == name) {
                    Some(i) => {
                        signals.push((i, true, None));
                        // A `hints` element answers to its own name: emitting it
                        // starts the walking, and emitting it again ends it.
                        if let Some(h) = scene.hints.iter().position(|h| h.signal.is_some_and(|s| s.0 as usize == i)) {
                            hint_wanted = Some(h);
                        }
                    }
                    None => eprintln!("render · I don't know the event '{name}'"),
                },
                ToRender::ExternalSignal(name, payload) => match scene.signals.iter().position(|s| s.0 == name) {
                    Some(i) => {
                        signals.push((i, false, payload));
                        if let Some(h) = scene.hints.iter().position(|h| h.signal.is_some_and(|s| s.0 as usize == i)) {
                            hint_wanted = Some(h);
                        }
                    }
                    None => eprintln!("render · I don't know the event '{name}'"),
                },
                // Already told to the logic, in its place among the orders: the rules run, nothing goes out again.
                ToRender::ExternalSignalTold(name, payload) => match scene.signals.iter().position(|s| s.0 == name) {
                    Some(i) => signals.push((i, true, payload)),
                    None => eprintln!("render · I don't know the event '{name}'"),
                },
                ToRender::Gesture(name) => match scene.gestures.iter().position(|g| g.name == name) {
                    Some(i) => gestures_asked.push(i),
                    None => eprintln!("render · I don't know the gesture '{name}'"),
                },
                // The mouse moving anywhere is someone there: for `idle`, it counts
                // as much as moving it over the scene. Only where the scene names
                // `cursor`: asked for a `hints` to choose its copy, it is no touch.
                ToRender::Cursor(at, monitors) => {
                    if scene.wants_cursor && cursor.as_ref().is_some_and(|c| c.0 != at) {
                        last_activity = crate::clock::now();
                    }
                    cursor = Some((at, monitors));
                }
                // Gone in the same round something is let go: after it, so the
                // zone it was let go on receives it.
                ToRender::Pointer(None) if !drops.is_empty() => pointer_later = true,
                // On a surface its margins carry: where it is on it, and how far the surface has gone.
                ToRender::PointerOn(p, by) => {
                    let p = unzoomed(&sheets, p);
                    pointer = Some(p);
                    pointer_seen = Some(p);
                    real_pointer = Some(p);
                    carried = by;
                    last_activity = crate::clock::now();
                }
                ToRender::Pointer(p) => {
                    let p = p.map(|p| unzoomed(&sheets, p));
                    pointer = p;
                    real_pointer = p;
                    // The places a pressed mouse goes through, for `mouse.trail` (a browser gives its own, coalesced).
                    if let (Some(p), true) = (p, mouse_buttons & 1 != 0) {
                        crate::scene::pointer_trail_push(p.0, p.1, 1.0);
                    }
                    if p.is_some() {
                        pointer_seen = p;
                    }
                    if p.is_some() {
                        carried = (0.0, 0.0);
                    }
                    last_activity = crate::clock::now();
                    // Gone with the button down, its release goes elsewhere: a
                    // press that changed the input region under it (a panel that
                    // opens on a click) never heard it, and its light stayed on
                    // for good —the scene drew every frame of the monitor, at rest—.
                    if p.is_none() {
                        finger_down = false;
                    }
                }
                ToRender::Button(b, down) | ToRender::AgentButton(b, down) => {
                    buttons_agent.resize(buttons.len(), false);
                    buttons_agent.push(matches!(m, ToRender::AgentButton(..)));
                    buttons.push((b, down));
                    if b < 3 {
                        mouse_buttons = if down { mouse_buttons | 1 << b } else { mouse_buttons & !(1 << b) };
                    }
                    // The mouse's side buttons are also the scene's, as the keys a
                    // keyboard has for them: `on key XF86Back`, `on key XF86Forward`
                    // —a file manager's back and forward—. A window under them still
                    // gets them as buttons, as before.
                    if down && b >= 3 && matches!(m, ToRender::Button(..)) {
                        let name = if b == 3 || b == 6 { "XF86Back" } else { "XF86Forward" };
                        key_presses.push((name.into(), None, Mods::default(), 0));
                    }
                    if b == 0 {
                        finger_down = down;
                        if let (true, Some(p)) = (down, pointer) {
                            finger = p;
                            finger_light = 1.0;
                            if !reduced_motion {
                                ripple = Some((p, crate::clock::now()));
                            }
                        }
                    }
                    last_activity = crate::clock::now();
                }
                ToRender::Wheel(d) => {
                    wheel += d;
                    last_activity = crate::clock::now();
                }
                ToRender::WheelX(d) => {
                    wheel += d;
                    wheel_x += d;
                    last_activity = crate::clock::now();
                }
                ToRender::Pinch(by) => {
                    if by.is_finite() && by > 0.0 {
                        pinch *= by;
                    }
                    last_activity = crate::clock::now();
                }
                ToRender::Mods(m) => mods_held = m,
                ToRender::Scroll { x, y, notches } => {
                    wheel += notches;
                    fingers = (fingers.0 + x, fingers.1 + y, fingers.2 + notches);
                    last_activity = crate::clock::now();
                }
                ToRender::ScrollEnd => fingers_up = true,
                ToRender::Wake | ToRender::FrameSeen => {}
                #[cfg(target_os = "linux")]
                ToRender::Thumbnails => {
                    if let Some(g) = &mut gpu {
                        g.check_thumbnails();
                    }
                }
                #[cfg(not(target_os = "linux"))]
                ToRender::Thumbnails => {}
                // A live source's frame: taken below, before the drawing is made.
                ToRender::Stream => {}
                ToRender::KeyRepeat(r) => key_repeat = r,
                ToRender::Ime(input) => {
                    last_activity = crate::clock::now();
                    ime_inputs.push(input);
                }
                ToRender::Key(name, typed, mods, code) => {
                    last_activity = crate::clock::now();
                    // If it is held down, it repeats, however this user has it set up.
                    repeat = key_repeat.map(|(delay, _)| (name.clone(), typed.clone(), mods, crate::clock::now() + Duration::from_millis(delay as u64)));
                    repeat_code = code;
                    key_presses.push((name, typed, mods, code));
                }
                ToRender::KeyReleased(name, code) => {
                    // By the key, not by what it says: Shift let go before the D,
                    // and the D was let go as a «d», and repeated on for ever.
                    if repeat.as_ref().is_some_and(|r| if code != 0 && repeat_code != 0 { code == repeat_code } else { r.0 == name }) {
                        repeat = None;
                    }
                    // A key handed to a window is released in it too: after the
                    // presses of this round, which may include its own.
                    key_releases.push((name, code));
                }
                ToRender::KeyboardOn(which) => key_surface = Some(which),
                ToRender::KeyboardFocus(yes) => {
                    focus_changes.push(yes);
                    for l in &sheets {
                        screen_readers.focused(l.id, yes);
                    }
                    if let Some(send) = &nest {
                        // What the windows had held is let go before they lose the
                        // keyboard: forgotten, it stayed held for the next one.
                        if !yes {
                            for code in nest_keys.drain(..) {
                                send(ToNest::Key { code, down: false });
                            }
                        }
                        send(ToNest::HostFocus(yes));
                    }
                }
                ToRender::WatchWindow(slot, who, to) => {
                    nest_watch.retain(|(s, w, _)| !(*s == slot && *w == who));
                    if let Some(to) = to {
                        nest_watch.push((slot, who, to));
                        nest_watch_due.push(slot);
                    }
                }
                ToRender::Nest(e) => {
                    let Some(n) = scene.nest.clone() else { continue };
                    let name = &n.name;
                    match e {
                        NestEvent::Socket(socket) => nest_text(&scene, &mut texts, &to_logic, &format!("{name}.socket"), socket),
                        NestEvent::Opened { slot, title, app, screen } => {
                            if nest_screens.len() < n.max {
                                nest_screens.resize(n.max, 0);
                            }
                            nest_screens[slot] = screen;
                            // A new program in the slot has not been told whether it is maximized.
                            if let Some(w) = nest_windows.get_mut(slot) {
                                w.maximized = None;
                            }
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.screen"), screen as f32);
                            // What the window before it in this slot looked like is not its own:
                            // the compositor says this one's next.
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.translucent"), 0.0);
                            nest_rules(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.rule."), &[]);
                            // It opens on the pool its monitor shows.
                            desks.grow(n.max);
                            desks.pool[slot] = desks.shown[screen.min(3)];
                            desks.alive[slot] = true;
                            desks.apps[slot] = app.to_lowercase();
                            desks.icons[slot] = String::new();
                            desks.names[slot] = String::new();
                            desks.execs[slot] = String::new();
                            desks.dialog[slot] = false;
                            desks.minimized[slot] = false;
                            desks.floating[slot] = false;
                            desks.pending[slot] = n.manual;
                            // It has drawn nothing yet: not the size of the window
                            // its slot held before (a scene that waits for its first
                            // frame reads `width` and `height` as 0 until it comes).
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.width"), 0.0);
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.height"), 0.0);
                            // Said with `open`, not at the next order: a rule that waits for
                            // `open` reads it as it is.
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.pending"), n.manual as u8 as f32);
                            desks.stamp += 1;
                            desks.born[slot] = desks.stamp;
                            // What the slot showed before —a window closing, still fading— is no longer it.
                            nest_closed.retain(|s| *s != slot);
                            if let Some(w) = nest_windows.get_mut(slot) {
                                let mut gone = Vec::new();
                                for p in w.pieces.drain(..) {
                                    nest_layers[p.layer as usize] = false;
                                    gone.extend(p.buffer);
                                }
                                w.geometry = [0; 4];
                                #[cfg(target_os = "linux")]
                                if let Some(g) = gpu.as_mut() {
                                    nest_doomed.retain(|b| !gone.contains(b));
                                    g.forget_dmabufs(&gone);
                                }
                            }
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.open"), 1.0);
                            nest_text(&scene, &mut texts, &to_logic, &format!("{name}.{slot}.title"), title);
                            nest_text(&scene, &mut texts, &to_logic, &format!("{name}.{slot}.app"), app);
                        }
                        NestEvent::Title(slot, t) => nest_text(&scene, &mut texts, &to_logic, &format!("{name}.{slot}.title"), t),
                        NestEvent::App(slot, t) => {
                            desks.grow(n.max);
                            if slot < n.max {
                                desks.apps[slot] = t.to_lowercase();
                            }
                            nest_text(&scene, &mut texts, &to_logic, &format!("{name}.{slot}.app"), t);
                            nest_places(&scene, &mut facts, &mut texts, &to_logic, &n, &nest_order, &nest_screens, &mut desks);
                        }
                        NestEvent::Program { slot, icon, name: program, exec } => {
                            desks.grow(n.max);
                            if slot < n.max {
                                desks.icons[slot] = icon.clone();
                                desks.names[slot] = program;
                                desks.execs[slot] = exec;
                            }
                            nest_text(&scene, &mut texts, &to_logic, &format!("{name}.{slot}.icon"), icon);
                            nest_places(&scene, &mut facts, &mut texts, &to_logic, &n, &nest_order, &nest_screens, &mut desks);
                        }
                        NestEvent::Dock(pins) => {
                            desks.pins = pins;
                            nest_places(&scene, &mut facts, &mut texts, &to_logic, &n, &nest_order, &nest_screens, &mut desks);
                        }
                        NestEvent::Fullscreen(slot, yes) => nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.fullscreen"), yes as u8 as f32),
                        NestEvent::Framed(slot, yes) => nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.framed"), yes as u8 as f32),
                        NestEvent::Urgent(slot, yes) => nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.urgent"), yes as u8 as f32),
                        NestEvent::Translucent(slot, yes) => nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.translucent"), yes as u8 as f32),
                        NestEvent::Rules(slot, values) => nest_rules(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.rule."), &values),
                        NestEvent::Held { slot, how, edges } => {
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.edges"), edges as f32);
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.held"), how as f32);
                            handle_asked = Some((slot, how, edges));
                        }
                        NestEvent::Minimized(slot, yes) => {
                            // Brought back, it comes to the workspace its monitor shows:
                            // left on the one it was put away from, it had the keyboard
                            // and could not be seen.
                            if !yes && slot < n.max {
                                desks.grow(n.max);
                                let here = desks.shown[nest_screens.get(slot).copied().unwrap_or(0).min(3)];
                                if desks.pool[slot] != here {
                                    desks.pool[slot] = here;
                                    nest_places(&scene, &mut facts, &mut texts, &to_logic, &n, &nest_order, &nest_screens, &mut desks);
                                }
                            }
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.minimized"), yes as u8 as f32);
                            desks.grow(n.max);
                            if slot < n.max {
                                desks.minimized[slot] = yes;
                            }
                            nest_places(&scene, &mut facts, &mut texts, &to_logic, &n, &nest_order, &nest_screens, &mut desks);
                        }
                        NestEvent::Floating(slot, yes) => {
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.floating"), yes as u8 as f32);
                            desks.grow(n.max);
                            if slot < n.max {
                                desks.floating[slot] = yes;
                            }
                            nest_places(&scene, &mut facts, &mut texts, &to_logic, &n, &nest_order, &nest_screens, &mut desks);
                        }
                        NestEvent::Dialog(slot, yes) => {
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.dialog"), yes as u8 as f32);
                            desks.grow(n.max);
                            if slot < n.max {
                                desks.dialog[slot] = yes;
                            }
                            nest_places(&scene, &mut facts, &mut texts, &to_logic, &n, &nest_order, &nest_screens, &mut desks);
                        }
                        NestEvent::Frame { slot, geometry, pieces } => {
                            prof_window_frames += 1;
                            if let Some(p) = &mut probe {
                                p.window_frames += 1;
                            }
                            // Buffers that were waiting to be copied and never will be.
                            #[allow(unused_mut)]
                            let mut unread: Vec<u64> = Vec::new();
                            if let Some(w) = nest_windows.get_mut(slot) {
                                let mut old = std::mem::take(&mut w.pieces);
                                for p in pieces {
                                    let kept = old.iter().position(|o| o.id == p.id).map(|k| old.remove(k));
                                    let mut piece = kept.unwrap_or_else(|| {
                                        // The first free layer, or one more.
                                        let layer = nest_layers.iter().position(|used| !used).unwrap_or(nest_layers.len());
                                        if layer == nest_layers.len() {
                                            nest_layers.push(true);
                                        }
                                        nest_layers[layer] = true;
                                        NestPiece { id: p.id, layer: layer as u32, at: p.at, size: p.size, px: p.px, src: p.src, opaque: false, pixels: Vec::new(), buffer: None, #[cfg(unix)] fresh: None, uploaded: false }
                                    });
                                    piece.at = p.at;
                                    piece.size = p.size;
                                    piece.px = p.px;
                                    piece.src = p.src;
                                    match p.content {
                                        PieceContent::Kept => {}
                                        PieceContent::Pixels(px) => {
                                            #[cfg(unix)]
                                            if let Some(before) = piece.fresh.take() {
                                                unread.push(before.buffer);
                                            }
                                            piece.pixels = px;
                                            piece.buffer = None;
                                            piece.uploaded = false;
                                        }
                                        #[cfg(unix)]
                                        PieceContent::Dmabuf(d) => {
                                            // (The card's buffers are Linux's: elsewhere nothing sends them.)
                                            #[cfg(target_os = "linux")]
                                            {
                                                piece.opaque = crate::dmabuf::opaque(d.fourcc);
                                            }
                                            // A frame on top of one not copied yet: that one goes back to
                                            // its program now. Kept, it was never handed back, and a
                                            // program with three buffers froze after losing them.
                                            if let Some(before) = piece.fresh.take() {
                                                if before.buffer != d.buffer {
                                                    unread.push(before.buffer);
                                                }
                                            }
                                            piece.pixels = Vec::new();
                                            piece.buffer = Some(d.buffer);
                                            piece.fresh = Some(d);
                                            piece.uploaded = false;
                                        }
                                    }
                                    w.pieces.push(piece);
                                }
                                for gone in old {
                                    nest_layers[gone.layer as usize] = false;
                                    #[cfg(unix)]
                                    if let Some(before) = gone.fresh {
                                        unread.push(before.buffer);
                                    }
                                }
                                if !unread.is_empty() {
                                    if let Some(send) = &nest {
                                        send(ToNest::Released(std::mem::take(&mut unread)));
                                    }
                                }
                                w.geometry = geometry;
                                nest_changed.push(slot);
                                if nest_watch.iter().any(|(s, _, _)| *s == slot) {
                                    nest_watch_due.push(slot);
                                }
                            }
                            // The buffers kept for a window that has now moved on go.
                            #[cfg(target_os = "linux")]
                            if !nest_doomed.is_empty() {
                                let shown: Vec<u64> = nest_windows.iter().flat_map(|w| w.pieces.iter().filter_map(|p| p.buffer)).collect();
                                let (still, gone): (Vec<u64>, Vec<u64>) = std::mem::take(&mut nest_doomed).into_iter().partition(|b| shown.contains(b));
                                nest_doomed = still;
                                if let Some(g) = gpu.as_mut() {
                                    g.forget_dmabufs(&gone);
                                }
                            }
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.width"), geometry[2] as f32);
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.height"), geometry[3] as f32);
                        }
                        NestEvent::DeskAt { slot, x, y, screen, open } => {
                            let now = [x, y, if open { 1.0 } else { 0.0 }];
                            let was_open = desk_moved.iter().find(|(s, _)| *s == slot).is_some_and(|(_, w)| w[2] > 0.5);
                            match desk_moved.iter_mut().find(|(s, _)| *s == slot) {
                                Some((_, was)) if *was == now => {}
                                Some((_, was)) => {
                                    *was = now;
                                    desk_repaint = true;
                                }
                                None => {
                                    desk_moved.push((slot, now));
                                    desk_repaint = true;
                                }
                            }
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.x"), x);
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.y"), y);
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.screen"), screen as f32);
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.open"), if open { 1.0 } else { 0.0 });
                            // Its image goes once it is gone and no longer drawn —not when it first comes
                            // without one yet: that dropped the first frame of a widget that drew only once—.
                            if open {
                                nest_closed.retain(|s| *s != slot);
                            } else if was_open && !nest_closed.contains(&slot) {
                                nest_closed.push(slot);
                            }
                        }
                        NestEvent::Closed(slot) => {
                            // Its pool may dry up.
                            desks.grow(n.max);
                            if slot < n.max {
                                desks.alive[slot] = false;
                                nest_places(&scene, &mut facts, &mut texts, &to_logic, &n, &nest_order, &nest_screens, &mut desks);
                            }
                            // Whoever watched it (a share, a thumbnail) stops here: its slot
                            // will be another window's, and a share went on showing that one.
                            nest_watch.retain(|(s, _, _)| *s != slot);
                            // Its last image stays: the scene may want to see it leave.
                            // It goes once the scene no longer draws it.
                            if !nest_closed.contains(&slot) {
                                nest_closed.push(slot);
                            }
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.open"), 0.0);
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.focused"), 0.0);
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.fullscreen"), 0.0);
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.dialog"), 0.0);
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.minimized"), 0.0);
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.floating"), 0.0);
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.framed"), 0.0);
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.held"), 0.0);
                            if slot < desks.floating.len() {
                                desks.floating[slot] = false;
                                desks.pending[slot] = false;
                            }
                            if nest_grab == Some(slot) {
                                nest_grab = None;
                            }
                        }
                        NestEvent::Workspace(slot, ws) => {
                            desks.grow(n.max);
                            if slot < n.max {
                                let screen = nest_screens.get(slot).copied().unwrap_or(0);
                                desks.pool[slot] = desks.at(screen, ws.max(1), &nest_screens);
                                nest_places(&scene, &mut facts, &mut texts, &to_logic, &n, &nest_order, &nest_screens, &mut desks);
                                // Sent where it is not seen (a rule: `workspace 3`) with the
                                // keyboard: the keyboard stays where it is seen —the one that
                                // last had it on that workspace, or the first there—.
                                let screen = nest_screens.get(slot).copied().unwrap_or(0).min(3);
                                let focused = facts.iter().zip(&scene.facts).find(|(_, h)| h.0 == format!("{}.focus", n.name)).map_or(-1.0, |(v, _)| *v);
                                if focused == slot as f32 && desks.pool_of(slot) != desks.shown[screen] {
                                    if let Some(send) = &nest {
                                        let shown = desks.shown[screen];
                                        let here = desks.last.get(&shown).copied().filter(|k| *k != slot && nest_order.contains(k) && desks.pool_of(*k) == shown && nest_screens.get(*k) == Some(&screen));
                                        let first = || nest_order.iter().copied().find(|k| *k != slot && desks.pool_of(*k) == shown && nest_screens.get(*k) == Some(&screen));
                                        send(match here.or_else(first) {
                                            Some(k) => ToNest::Focus(k),
                                            None => ToNest::Blur,
                                        });
                                    }
                                }
                            }
                        }
                        NestEvent::Focused(which) => {
                            if let Some(k) = which {
                                desks.last.insert(desks.pool_of(k), k);
                                desks.grow(n.max.max(k + 1));
                                desks.stamp += 1;
                                desks.touched[k] = desks.stamp;
                            }
                            desks.focus = which;
                            nest_places(&scene, &mut facts, &mut texts, &to_logic, &n, &nest_order, &nest_screens, &mut desks);
                            for k in 0..n.max {
                                nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{k}.focused"), (which == Some(k)) as u8 as f32);
                            }
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.focus"), which.map_or(-1.0, |k| k as f32));
                        }
                        NestEvent::Cursor(kind) => nest_cursor = kind,
                        // A program's drag takes the button over: the compositor
                        // drops it when it is let go, and that release never
                        // comes this way. Kept held, the window the drag began
                        // on kept the pointer for good —no other window got it,
                        // a terminal could not select any more—.
                        NestEvent::Dragging(yes) => {
                            nest_dragging = yes;
                            nest_buttons.clear();
                            nest_grab = None;
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.dnd"), if yes { 1.0 } else { 0.0 });
                        }
                        NestEvent::Pick(what) => nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.picking"), what as f32),
                        // A buffer a window is still showing is kept until it shows
                        // another: a program that resizes destroys the old one before
                        // the new frame arrives, and a copy asked for in between —the
                        // texture grew, the scene reloaded— found nothing to copy.
                        #[cfg(target_os = "linux")]
                        NestEvent::Forget(buffers) => {
                            let shown: Vec<u64> = nest_windows.iter().flat_map(|w| w.pieces.iter().filter_map(|p| p.buffer)).collect();
                            let (kept, gone): (Vec<u64>, Vec<u64>) = buffers.into_iter().partition(|b| shown.contains(b));
                            nest_doomed.extend(kept);
                            if let Some(g) = gpu.as_mut() {
                                g.forget_dmabufs(&gone);
                            }
                        }
                        #[cfg(not(target_os = "linux"))]
                        NestEvent::Forget(_) => {}
                        NestEvent::Reserved(screen, edges) => {
                            for (edge, v) in ["top", "right", "bottom", "left"].iter().zip(edges) {
                                nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.reserved.{screen}.{edge}"), v);
                            }
                        }
                        NestEvent::Screen(slot, screen) => {
                            if nest_screens.len() < n.max {
                                nest_screens.resize(n.max, 0);
                            }
                            nest_screens[slot] = screen;
                            // Carried there alone, it joins the pool shown there; its
                            // whole pool carried there (`send workspace`), it stays in it.
                            desks.grow(n.max);
                            if slot < n.max && desks.index(screen, desks.pool[slot]) == 0 && !desks.aside(slot) {
                                desks.pool[slot] = desks.shown[screen.min(3)];
                            }
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.screen"), screen as f32);
                            nest_places(&scene, &mut facts, &mut texts, &to_logic, &n, &nest_order, &nest_screens, &mut desks);
                        }
                        NestEvent::Moved(slot, screen) => {
                            if nest_screens.len() < n.max {
                                nest_screens.resize(n.max, 0);
                            }
                            desks.grow(n.max);
                            if slot < n.max {
                                let from = nest_screens[slot].min(3);
                                let to = screen.min(3);
                                nest_screens[slot] = screen;
                                let id = desks.pool[slot];
                                if id != 0 && id != ASIDE && desks.index(to, id) == 0 {
                                    desks.stack[to].push(id);
                                }
                                // Back where it was shown, and nothing shown there since:
                                // that pool is shown again.
                                if from != to && id != 0 && desks.left[to] == id && !desks.holds(to, desks.shown[to], &nest_screens) {
                                    desks.shown[to] = id;
                                    desks.left[to] = 0;
                                }
                                // Left behind with nothing in it, the one it showed there
                                // is not shown any more: the one beside it is.
                                if from != to && desks.shown[from] == id && !desks.holds(from, id, &nest_screens) {
                                    desks.left[from] = id;
                                    desks.stack[from].retain(|p| *p != id);
                                    desks.shown[from] = match desks.stack[from].first() {
                                        Some(p) => *p,
                                        None => {
                                            let p = desks.next;
                                            desks.next += 1;
                                            p
                                        }
                                    };
                                }
                            }
                            nest_fact(&scene, &mut facts, &to_logic, &format!("{name}.{slot}.screen"), screen as f32);
                            nest_places(&scene, &mut facts, &mut texts, &to_logic, &n, &nest_order, &nest_screens, &mut desks);
                        }
                        NestEvent::Reveal(slot) => {
                            desks.grow(n.max);
                            // Put aside, it comes here: to the workspace its monitor shows.
                            if slot < n.max && desks.alive(slot) && desks.bring(slot, &nest_screens) {
                                nest_places(&scene, &mut facts, &mut texts, &to_logic, &n, &nest_order, &nest_screens, &mut desks);
                            } else if slot < n.max && desks.alive(slot) {
                                let screen = nest_screens.get(slot).copied().unwrap_or(0).min(3);
                                let id = desks.pool[slot];
                                if id != 0 && desks.shown[screen] != id {
                                    desks.shown[screen] = id;
                                    nest_places(&scene, &mut facts, &mut texts, &to_logic, &n, &nest_order, &nest_screens, &mut desks);
                                }
                            }
                        }
                        NestEvent::Order(order) => {
                            nest_order = order;
                            if nest_screens.len() < n.max {
                                nest_screens.resize(n.max, 0);
                            }
                            nest_places(&scene, &mut facts, &mut texts, &to_logic, &n, &nest_order, &nest_screens, &mut desks);
                        }
                    }
                }
                // (A name that is no text may be a terminal's: `focus("term")`.)
                ToRender::FocusField(Some(name)) if !scene.texts.iter().any(|t| t.0 == name) => {
                    parked = None;
                    editing = None;
                    crate::terminal::with(|r| r.focus = Some(name));
                    focus_asked = true;
                }
                ToRender::FocusField(name) => {
                    crate::terminal::with(|r| r.focus = None);
                    parked = None;
                    editing = name.and_then(|n| scene.texts.iter().position(|t| t.0 == n)).map(|k| Editing::at(k, texts[k].len(), texts[k].len()));
                    last_key = crate::clock::now();
                    // Lent or not once this round's focus changes are in (below).
                    focus_asked = editing.is_some();
                }
                ToRender::Dropped(kind, data) => drops.push((kind, data)),
                ToRender::Repaint => {
                    for l in &mut sheets {
                        l.painted = None;
                    }
                }
                ToRender::Quit => {
                    cycle.close();
                    return;
                }
            }
        }
        // The live sources' frames ready now (`stream:NAME`), and those closed. One whose first
        // frame comes, whose size changes or that goes changes what is drawn: the drawing is made
        // again. Otherwise only the boxes it is drawn in are painted again, below. And what the
        // scene reads of those it declares (`stream.cam.live`…), set here as the facts they are,
        // in time for this round's rules.
        let streams = if gpu.is_some() { crate::stream::take() } else { Default::default() };
        if streams.reshaped {
            compose_memo = None;
            draw.forget_kept();
            previous.forget();
        }
        // The documents made meanwhile (`image mail = html from body`, src/html.rs): their strips are
        // uploaded below, before what draws them is shown, and what they measure is drawn again.
        let mut documents = if gpu.is_some() { crate::html::take() } else { Default::default() };
        html_wake = documents.wake_at;
        if documents.reshaped {
            compose_memo = None;
            draw.forget_kept();
            previous.forget();
        }
        // What the live documents said: to the logic (`on("html:NAME", …)`), and a script's `pleamar.emit` to the
        // rules of the scene too, if it declares an event of that name.
        #[cfg(feature = "html-js")]
        for (image, ev) in std::mem::take(&mut documents.live_events) {
            use crate::html_js::live::EventKind;
            match ev.kind {
                EventKind::Link => {
                    if let Some(href) = ev.data.as_str() {
                        let _ = to_logic.send(Event::Link(href.to_owned()));
                        if let Some(i) = scene.signals.iter().position(|s| s.0 == "link") {
                            signals.push((i, false, None));
                        }
                    }
                }
                kind => {
                    // `<pleamar-slot id="x">` in the page: where it is, as the facts `IMAGE.slot.x.x/.y/.width/.height`
                    // a scene may declare and place a pleamar element by.
                    if kind == EventKind::Status && ev.name == "slots" {
                        for slot in ev.data.as_array().into_iter().flatten() {
                            let Some(id) = slot.get("id").and_then(|v| v.as_str()) else { continue };
                            for key in ["x", "y", "width", "height"] {
                                if let (Some(v), Some(k)) = (slot.get(key).and_then(|v| v.as_f64()), names.fact(&scene, &format!("{}.slot.{id}.{key}", crate::scene::base_image_name(&image)))) {
                                    facts[k] = v as f32;
                                }
                            }
                        }
                    }
                    let payload = ev.data.as_f64().map(|n| n as f32);
                    let value = crate::platform::SysValue::List(vec![crate::platform::SysValue::Text(ev.name.clone()), crate::platform::files::from_json(ev.data.clone())]);
                    let _ = to_logic.send(Event::Data(format!("html:{image}"), value));
                    if kind == EventKind::Script {
                        if let Some(i) = scene.signals.iter().position(|s| s.0 == ev.name) {
                            signals.push((i, false, payload));
                        }
                    }
                }
            }
        }
        for (name, values) in &streams.states {
            for (reading, v) in crate::stream::READINGS.iter().zip(values) {
                if let Some(k) = names.fact(&scene, &format!("stream.{name}.{reading}")) {
                    facts[k] = *v;
                }
            }
        }
        // And what is being captured (`camera.on`, `screen.on`), for a scene that declares it.
        for (fact, v) in &streams.capturing {
            if let Some(k) = names.fact(&scene, fact) {
                facts[k] = *v;
            }
            if let Some(k) = crate::stream::CAPTURES.iter().position(|c| c.1 == *fact) {
                capturing_now[k] = *v > 0.5;
            }
        }
        capturing_now[2] = crate::microphone::listening();
        // A list went past the rows its `for`s made (`language::rows`): the scene is read
        // again with more, and comes back as a `ToRender::Scene`.
        // And one that has stayed well under them for a while is read again with fewer.
        let_go_wake = None;
        if !scene.rows.path.is_empty() {
            // What was said of its `count`, not the rows made the scene is given (`rows_over`).
            let count_of = |r: &crate::scene::RowsMade| {
                let said = scene.facts.get(r.count.0 as usize).and_then(|f| rows_over.get(f.0)).copied();
                said.or_else(|| facts.get(r.count.0 as usize).copied()).unwrap_or(0.0).max(0.0) as usize
            };
            // Nothing held, dragged or scrolled: a reading again is not put in place under a hand.
            let quiet = drag.is_none() && handle_held.is_none() && wheel_latch.is_none() && mouse_buttons == 0 && !finger_down;
            // A page holds while its condition does (in any copy per monitor).
            let holds = |p: &crate::scene::Page| p.when.is_true(Ctx { props: &props, facts: &facts, seen: None });
            // And a row's branch (`show:` of its record), while its condition does.
            let true_now = |e: &crate::scene::Expr| e.is_true(Ctx { props: &props, facts: &facts, seen: None });
            let_go_wake = crate::scenes::from_file::let_go_and_grow(&scene, &count_of, &holds, &true_now, quiet, &mut let_go, &op.to_self, &to_logic);
        }
        // Lazy conditional branches (`crate::lazy`, §13 of design-deferred-include.md): attach newly visible instances from
        // their compiled prototype in place, and detach hidden ones after their grace time.
        lazy_wake = None;
        let mut unit_measured = false;
        macro_rules! sync_slots {
            ($plugins:expr, $quiet:expr, $late:expr, $reader:expr, $forced:expr) => {
                sync_slots!($plugins, $quiet, $late, $reader, $forced, false)
            };
            ($plugins:expr, $quiet:expr, $late:expr, $reader:expr, $forced:expr, $parts:expr) => {
                sync_lazy_branches(
                    &mut scene,
                    &mut lazy_rt,
                    &mut unit_loader,
                    &op.to_self,
                    $plugins,
                    &mut unit_measured,
                    &mut props,
                    &mut facts,
                    &texts,
                    &mut force_binds,
                    &mut rules,
                    &mut inside,
                    &mut was_live,
                    &mut keeps,
                    &mut kept,
                    &mut sticks,
                    &mut stuck,
                    &mut stuck_resting,
                    &mut follows,
                    &mut readers,
                    &mut onlookers,
                    &mut draw,
                    &mut letters,
                    &mut zone_memo,
                    &mut zs,
                    selection.as_ref().map(|s| s.at),
                    editing.as_ref().or(parked.as_ref()).map(|e| e.field),
                    drag.map(|d| d.0),
                    &pending,
                    $reader,
                    $forced,
                    $quiet,
                    $late,
                    $parts,
                )
            };
        }
        // What the instances just stamped brought with them: a unit's texts, signals, pictures,
        // glass and logic.
        macro_rules! resources {
            () => {
                (scene.texts.len(), scene.signals.len(), scene.images.len(), scene.fonts.len(), scene.shaders.len(), scene.lazy.protos.len())
            };
        }
        macro_rules! take_new {
            ($resources:ident, $plugins:ident, $changed:ident) => {
                if scene.texts.len() > $resources.0 {
                    texts.extend(scene.texts[$resources.0..].iter().map(|(_, v)| v.clone()));
                }
                if scene.signals.len() != $resources.1 {
                    crate::scene::LOGIC_HEARS.lock().unwrap().extend(scene.signals[$resources.1..].iter().filter(|s| s.1).map(|s| s.0));
                }
                atlas_stale |= $resources.3 != scene.fonts.len() || ($resources.2 != scene.images.len() && !letters.add_documents(&scene.images));
                if $resources.4 != scene.shaders.len() || scene.lazy.protos[$resources.5..].iter().flat_map(|p| &p.instrs).any(|i| matches!(i,
                    Instr::Fill { glass_spec: Some(_), .. } | Instr::Solid { glass_spec: Some(_), .. }))
                {
                    card_wants = crate::gpu::Wants::of(&scene);
                    if let Some(g) = gpu.as_mut() {
                        g.set_shaders(&card_wants);
                    }
                }
                if $changed && !scene.lazy.deferred_units.is_empty() {
                    if let Some(banner) = &warning {
                        with_warning.clear();
                        with_warning.extend(scene.instrs.iter().cloned());
                        with_warning.extend(banner.iter().cloned());
                    }
                }
                if !$plugins.is_empty()
                    && let Event::NewScene(mut fs, mut ts, ps, ms, types, plugins, signals, services, translations) = crate::scenes::from_file::new_scene(&scene)
                {
                    for (entry, &live) in fs.iter_mut().zip(facts.iter()) {
                        entry.1 = live;
                    }
                    for (entry, live) in ts.iter_mut().zip(texts.iter()) {
                        entry.1.clone_from(live);
                    }
                    let plugins: Vec<_> = plugins.into_iter().filter(|p| $plugins.contains(&p.name)).collect();
                    let _ = to_logic.send(Event::MountPlugins(Box::new(Event::NewScene(fs, ts, ps, ms, types, plugins, signals, services, translations))));
                }
            };
        }
        // (A film does not depend on how fast the machine is: all that is near comes in.)
        lazy_rt.ahead.begin(if filming && !*row_size::SLOWLY { Duration::MAX } else { Duration::from_secs_f32(period_ms / 1000.0) });
        // What this round may wait for letters, all its looks together.
        let mut letters_left = if first_frame { 3 * LETTERS_PATIENCE } else { LETTERS_PATIENCE };
        // The heights of the rows that are not stamped, when something they read moved (`row_size`).
        // Waits for the letters of what is in sight. Whether a height changed.
        macro_rules! measure_rows {
            ($rest:expr) => {{
                let mut resized = false;
                // (Turning the wheel, the round is for what comes into view.)
                let _lap = crate::laps::lap(crate::laps::MEASURE);
                let turning = wheel_latch.is_some_and(|l| crate::clock::now().saturating_duration_since(l.at) < WHEEL_LATCH);
                for _ in 0..5 {
                    let done = row_size::measure(&scene, &mut lazy_rt, &mut props, &mut facts, &mut texts, &mut letters, &mut readers, $rest, turning, filming && !*row_size::SLOWLY);
                    resized |= done.resized;
                    unit_measured |= done.rest_resized;
                    if $rest && done.left {
                        #[allow(unused_assignments)]
                        {
                            lazy_wake = Some(crate::clock::now());
                        }
                    }
                    if !done.waiting {
                        break;
                    }
                    if !wait_for_letters(&mut letters, &rx, &mut held_back, filming, &mut letters_left) {
                        break;
                    }
                    draw.forget_kept_for(letters.take_arrived());
                }
                if $rest && turning {
                    row_size::ask_ahead(&scene, &mut lazy_rt, &props, &facts, &mut letters);
                }
                resized
            }};
        }
        if lazy_rt.active() {
            let wheel_active = wheel_latch.is_some_and(|l| crate::clock::now().saturating_duration_since(l.at) < WHEEL_LATCH);
            if !wheel_active {
                wheel_latch = None;
            }
            let quiet = drag.is_none() && handle_held.is_none() && (!wheel_active || crate::lazy::rows_enabled()) && mouse_buttons == 0 && !finger_down;
            let resources = resources!();
            let mut start_plugins = Vec::new();
            // A screen reader wants every row; an order that names a zone of a far row wants that
            // row. Both are stamped here, before the order is carried out this same round.
            let reader = screen_readers.listening() || crate::a11y::test_reader();
            let mut forced_rows: Vec<usize> = Vec::new();
            for (act, _, _) in &acts {
                if matches!(act, crate::agent::Act::Key { .. }) {
                    continue;
                }
                if let Some(row) = name_in_rows(&scene, &lazy_rt, act.name()).map(|n| n.root)
                    && !forced_rows.contains(&row)
                {
                    forced_rows.push(row);
                }
            }
            unit_loader.begin_frame();
            measure_rows!(true);
            if scene.lazy.slots.iter().any(|s| s.row) {
                attached_before.clear();
                attached_before.extend(lazy_rt.slots.iter().map(|s| s.block.is_some()));
            }
            let order_was = lazy_rt.generation;
            let first_look = crate::laps::lap(crate::laps::SYNC_FIRST); let (changed, wake) = sync_slots!(&mut start_plugins, quiet, false, reader, &forced_rows); drop(first_look);
            take_new!(resources, start_plugins, changed);
            lazy_wake = match (lazy_wake, wake) { (Some(a), Some(b)) => Some(a.min(b)), (a, b) => a.or(b) };
            if changed {
                if lazy_rt.generation != order_was {
                    z_memo = None;
                }
                compose_memo = None;
                agent_index = None;
            }
        }
        // ── an agent's hand ─────────────────────────────────────
        // What a `hints` pick answered is written where the log is, as a press by
        // name does: the zone is known, so there is no name to look up.
        if let Some(rx) = &hint_reply
            && let Ok(said) = rx.try_recv()
        {
            eprintln!("hints · {}", said.trim());
            hint_reply = None;
        }
        if acting.is_some() || !acts.is_empty() || !reader_acts.is_empty() || hint_pick.is_some() {
            let c = Ctx { props: &props, facts: &facts, seen: None };
            let mut absent: Vec<std::ops::Range<usize>> = scene.spans.iter().filter(|t| scene.surfaces.get(t.surface).is_some_and(|s| s.instance > 0) && !sheets.iter().any(|l| l.view.surface == t.surface)).map(|t| t.instrs.clone()).chain(scene.pages_asleep(c).into_iter().map(|p| p.instrs.clone())).collect();
            absent.extend(lazy_rt.held_in(&scene, &absent, c).instrs);
            let gone = |at: usize| draw.hidden.get(at).copied().unwrap_or(false) || absent.iter().any(|r| r.contains(&at));
            let rank = z_memo.as_ref().and_then(|(_, a)| a.as_ref()).map(|a| a.zone_rank.clone());
            let sight = crate::agent::Sight {
                shown: sheets.iter().filter(|s| s.open).map(|s| crate::agent::Shown { surface: s.view.surface, popup: s.view.popup, bounds: s.view.bounds(), scale: s.scale }).collect(),
                texts_seen: &[],
                documents: &[],
                gone: &gone,
                rank: rank.as_ref().map(|r| r.as_slice()),
                zones: None,
                index: None,
                person: false,
            };
            // The same look, for what a person asks through their reader.
            let person_sight = crate::agent::Sight { person: true, shown: sight.shown.clone(), ..sight };
            let now = crate::clock::now();
            // A key let go while its press waits to be made, or while it is down, is remembered
            // until the press ends: a tap must still be a tap, and the release and the press
            // need not fall in the same frame.
            if let Some((n, c)) = hint_hold.clone().or_else(|| hint_pick_key.clone())
                && key_releases.iter().any(|(rn, rc)| if *rc != 0 && c != 0 { *rc == c } else { *rn == n })
            {
                hint_let_go = true;
            }
            if acting.is_none()
                && let Some(k) = hint_pick.take()
            {
                let (tx, rx) = std::sync::mpsc::channel();
                let name = scene.zones.get(k).map(|z| z.id.split("#screen").next().unwrap_or(z.id).to_owned()).unwrap_or_default();
                // A zone with an `on hold` is held for as long as the letter is: it is while
                // it stays down. Let go before, and the press is a tap, as a quick click is.
                let hold = hint_pick_holds && !hint_let_go;
                let act = if hold { crate::agent::Act::Hold { name } } else { crate::agent::Act::Press { name, button: 0, count: 1 } };
                hint_hold = if hold { hint_pick_key.clone() } else { None };
                hint_pick_key = None;
                hint_pick_holds = false;
                if !hold {
                    hint_let_go = false;
                    if walking.on() {
                        // It was a tap: the walking ends now, as it always did on a chord.
                        walking.stop();
                    }
                }
                // A chord is a person's key: what is kept from agents (`agent: no`, a surface
                // hidden from them) is theirs to press, and no agent's cursor goes there first.
                match Acting::plan(&scene, c, &person_sight, act, tx, &texts, open_surfaces(&scene, &sheets), Some(k)) {
                    Ok(mut a) => {
                        a.person = true;
                        acting = Some(a);
                        hint_reply = Some(rx);
                    }
                    Err((_, m)) => {
                        eprintln!("hints · {}", m.trim());
                        // A press to hold that could not start never ends: the walking it kept on
                        // (taking every key, Escape too) ends here, and its keyboard goes back.
                        if hint_hold.take().is_some() {
                            walking.stop();
                        }
                        hint_pick_key = None;
                        hint_pick_holds = false;
                        hint_let_go = false;
                    }
                }
            }
            if acting.is_none()
                && let Some((act, reply, tries)) = acts.pop_front()
            {
                // Where the order says: a zone of the scene now, or one a row that went away had
                // (its block is stamped for it above, and its place in the prototype is the same).
                let name = act.name().to_owned();
                let key = matches!(act, crate::agent::Act::Key { .. });
                let at = if key {
                    None
                } else {
                    // A cleared block keeps its zones' names: only one in a block that is attached
                    // now is a zone that exists.
                    crate::agent::locate(&scene, c, &name, &sight)
                        .filter(|&z| slot_of_zone(&lazy_rt, z).is_some())
                        .or_else(|| zone_now(&scene, &lazy_rt, &name))
                };
                if !key && at.is_none() && tries < 120 && name_in_rows(&scene, &lazy_rt, &name).is_some() {
                    // Stamped this round, or its piece still on its way: try it next round.
                    acts.push_front((act, reply, tries + 1));
                    lazy_wake = Some(crate::clock::now() + Duration::from_millis(16));
                } else {
                    match Acting::plan(&scene, c, &sight, act, reply, &texts, open_surfaces(&scene, &sheets), at) {
                        Ok(a) => {
                            // Keep the row of what it acts on until the scroll to it and the press are done.
                            if let Some(slot) = slot_of_zone(&lazy_rt, a.zone) {
                                let root = row_root(&lazy_rt, slot);
                                lazy_rt.slots[root].held_until = Some(crate::clock::now() + Duration::from_secs(4));
                            }
                            acting = Some(a);
                        }
                        Err((reply, m)) => {
                            let _ = reply.send(m + "\n");
                        }
                    }
                }
            }
            if acting.is_none()
                && let Some((k, ask)) = reader_acts.pop_front()
            {
                match Acting::for_reader(&scene, c, &person_sight, k, ask, &texts, open_surfaces(&scene, &sheets)) {
                    Ok(a) => acting = Some(a),
                    Err(m) => println!("reader · {}", m.trim_start_matches("? ")),
                }
            }
            let mut failed = None;
            if let Some(a) = &mut acting {
                // The letter let go before its `on hold` fires: the press ends here, as a
                // hand's would. Only once it is down —the wait is what holds it—, so a key
                // let go on the way to the zone does not turn the press into a stray click.
                if hint_hold.is_some() && hint_let_go {
                    match a.steps.front_mut() {
                        Some(Step::Wait(until)) => *until = now,
                        Some(Step::Pause(d)) => *d = Duration::ZERO,
                        _ => {}
                    }
                }
                // One step a frame, as a hand: in, down, up, out. A wait lets frames go by.
                while let Some(step) = a.steps.front().cloned() {
                    match step {
                        Step::Cursor(trip, until) => match *trip.lock().unwrap() {
                            crate::platform::CursorTrip::Going if now < until => break,
                            crate::platform::CursorTrip::Stopped => {
                                failed = Some("? the user stopped the agent: stop here and tell them where you left it".to_owned());
                                break;
                            }
                            _ => {
                                a.hand = Some(a.from);
                                a.steps.pop_front();
                                break;
                            }
                        },
                        Step::Pause(d) => {
                            a.steps[0] = Step::Wait(now + d);
                            break;
                        }
                        Step::Wait(until) if now < until => break,
                        Step::Wait(_) => {}
                        Step::Scroll(deadline) => match crate::agent::reach_point(&scene, c, a.zone, if a.person { &person_sight } else { &sight }) {
                            Ok(None) if now < deadline => {
                                if !a.scrolled
                                    && let Some((prop, by)) = crate::agent::scroll_into_view(&scene, c, a.zone)
                                {
                                    // A list stuck to its end is unpinned by the scroll, as a hand's
                                    // wheel does: a row stamped now changed its end, and following it
                                    // would take the list back while this one is on its way. And
                                    // `keep: visible` does not pull it back as rows above attach.
                                    for (i, b) in scene.behaviors.iter().enumerate() {
                                        match b {
                                            Behavior::Stick { scroll, pinned, .. } if scroll.0 == prop.0 => {
                                                facts[pinned.0 as usize] = 0.0;
                                                let _ = to_logic.send(Event::Fact(scene.facts[pinned.0 as usize].0, 0.0));
                                            }
                                            Behavior::Keep { scroll, .. } if scroll.0 == prop.0 => {
                                                kept.remove(&i);
                                            }
                                            _ => {}
                                        }
                                    }
                                    let p = &mut props[prop.0 as usize];
                                    // From where the list is now, not where it was going: a row stamped
                                    // this round changes its end, and it may still be gliding there.
                                    p.target = (p.x + by).max(0.0);
                                    a.scrolled = true;
                                }
                                break;
                            }
                            Ok(None) => {
                                failed = Some(format!("? {} could not be brought into sight", a.said_name));
                                break;
                            }
                            Ok(Some(_)) | Err(_) => {
                                if a.scrolled {
                                    a.said.insert_str(0, &format!("scrolled {} into sight\n", a.said_name));
                                }
                            }
                        },
                        Step::Point => match crate::agent::reach_point(&scene, c, a.zone, if a.person { &person_sight } else { &sight }) {
                            // A person's reader: their own press, with no agent's cursor to show it.
                            Ok(Some(p)) if a.person => {
                                a.from = p;
                                a.hand = Some(p);
                                a.steps.pop_front();
                                break;
                            }
                            Ok(Some(p)) => {
                                a.from = p;
                                a.steps.pop_front();
                                // The agent's cursor there first, in the pixels of the window's
                                // picture; the hand comes in when it arrives, so what lights up
                                // lights up under it.
                                match sheets.iter().find(|s| s.open && s.view.popup.is_none() && crate::agent::inside_box(s.view.bounds(), p)) {
                                    Some(s) => {
                                        let (on, at) = cursor_place(&scene, s, p);
                                        a.steps.push_front(Step::Cursor(crate::platform::agent_cursor_to(on, at.0, at.1, true), now + Duration::from_millis(300)));
                                    }
                                    None => a.hand = Some(p),
                                }
                                break;
                            }
                            Ok(None) => {
                                failed = Some(format!("? {} is out of sight", a.said_name));
                                break;
                            }
                            Err(m) => {
                                failed = Some(m);
                                break;
                            }
                        },
                        Step::Move(dx, dy) => {
                            let p = (a.from.0 + dx, a.from.1 + dy);
                            a.hand = Some(p);
                            // The agent's cursor goes with the hand, step by step.
                            if let Some(s) = sheets.iter().find(|s| s.open && s.view.popup.is_none() && crate::agent::inside_box(s.view.bounds(), p)) {
                                let (on, at) = cursor_place(&scene, s, p);
                                crate::platform::agent_cursor_to(on, at.0, at.1, false);
                            }
                            a.steps.pop_front();
                            break;
                        }
                        Step::Down(b) => {
                            buttons.push((b, true));
                            if let (0, Some(p)) = (b, a.hand) {
                                finger_down = true;
                                finger = p;
                                finger_light = 1.0;
                                if !reduced_motion {
                                    ripple = Some((p, now));
                                }
                            }
                            a.steps.pop_front();
                            break;
                        }
                        Step::Up(b) => {
                            buttons.push((b, false));
                            if b == 0 {
                                finger_down = false;
                                // The press a chord started is over: the walking ends with it,
                                // and the keyboard it borrowed goes back.
                                if hint_hold.take().is_some() {
                                    hint_let_go = false;
                                    // Unless another walking started meanwhile: this press is
                                    // over, but that one is not its to end.
                                    if walking.picked() {
                                        walking.stop();
                                    }
                                }
                            }
                            a.steps.pop_front();
                            break;
                        }
                        Step::Wheel(n) => {
                            wheel += n;
                            a.steps.pop_front();
                            break;
                        }
                        Step::Leave => {
                            a.hand = None;
                            pointer = real_pointer;
                            a.steps.pop_front();
                            break;
                        }
                        Step::Type(k, text) => {
                            // As typing over what was there: all of it chosen, then the letters.
                            // In the field already being written in, its history stays: the
                            // agent's words are one step that Ctrl+Z takes back.
                            match editing.as_mut().filter(|e| e.field == k) {
                                Some(e) => e.moved_to(texts[k].len(), 0),
                                None => editing = Some(Editing::at(k, texts[k].len(), 0)),
                            }
                            last_key = now;
                            key_presses.push(if text.is_empty() { ("BackSpace".into(), None, Mods::default(), 0) } else { ("type".into(), Some(text), Mods::default(), 0) });
                            a.steps.pop_front();
                            break;
                        }
                        Step::Key(name, mods, typed) => {
                            key_presses.push((name, typed, mods, 0));
                            a.steps.pop_front();
                            break;
                        }
                    }
                    a.steps.pop_front();
                }
                if let Some(p) = a.hand {
                    pointer = Some(p);
                }
            }
            if failed.is_some() && (hint_hold.take().is_some() || hint_pick_holds) {
                hint_pick_holds = false;
                hint_pick_key = None;
                hint_let_go = false;
                walking.stop();
            }
            if let Some(m) = failed
                && let Some(a) = acting.take()
            {
                if a.hand.is_some() {
                    pointer = real_pointer;
                }
                let _ = a.reply.send(m + "\n");
            }
        }
        profiling = timing || probe.is_some();
        sec_before[2] = crate::clock::since(listened_at).as_secs_f64() * 1000.0;
        if profiling {
            prof_t = crate::clock::now();
            let c = thread_cpu_ms();
            prof_outside[0] += c - prof_c;
            prof_c = c;
        }
        // The key that is still held down counts again.
        if let Some((name, typed, mods, when)) = &mut repeat {
            if crate::clock::now() >= *when {
                // A repeat is made up here: a window repeats on its own, it is not handed one.
                key_presses.push((name.clone(), typed.clone(), *mods, 0));
                *when = crate::clock::now() + Duration::from_millis(key_repeat.map_or(33, |r| r.1) as u64);
            }
        }
        // What an input method wrote or composes, in the field drawn now that is being written in.
        for input in ime_inputs.drain(..) {
            // A live document that has the keyboard and has a field in focus is the one written in.
            if crate::html::input::ime(&crate::html::live_placed(&draw.links), input.delete, input.commit.clone(), input.preedit.clone()) {
                last_activity = crate::clock::now();
                continue;
            }
            let Some(ed) = editing.as_mut().filter(|e| draw.fields.iter().any(|f| f.text == e.field && !f.passive)) else { continue };
            let k = ed.field;
            let secret = draw.fields.iter().any(|f| f.text == k && f.secret);
            last_key = crate::clock::now();
            if ed.ime(&mut texts[k], input, secret) {
                let _ = to_logic.send(Event::Text(scene.texts[k].0, texts[k].clone()));
            }
        }
        let mut submitted: Vec<usize> = Vec::new();
        // ── walking a panel by its letters ──────────────────────
        if let Some(first) = hint_wanted.take() {
            // One `hints` element has one name, and a scene copied per monitor has
            // one per copy: the same name, each with its own group. Which copy to
            // walk: the one with a zone under the pointer — the monitor someone is
            // working on — and else the one with the most zones, so a panel that is
            // open wins over another monitor's bar, which has zones to offer too.
            let sig = scene.hints.get(first).and_then(|h| h.signal);
            if walking.current().is_some_and(|h| scene.hints.get(h).and_then(|h| h.signal) == sig) {
                walking.stop();
                eprintln!("hints · off");
            } else {
                let c = Ctx { props: &props, facts: &facts, seen: None };
                // What is not there: another monitor's copy that is not shown, and a page asleep
                // (`include … while`), whose zones a hand cannot reach either.
                let mut absent: Vec<std::ops::Range<usize>> = scene.spans.iter().filter(|t| scene.surfaces.get(t.surface).is_some_and(|s| s.instance > 0) && !sheets.iter().any(|l| l.view.surface == t.surface)).map(|t| t.instrs.clone()).chain(scene.pages_asleep(c).into_iter().map(|p| p.instrs.clone())).collect();
                absent.extend(lazy_rt.held_in(&scene, &absent, c).instrs);
                let (live, bounds) = ZoneMemo::fresh(&scene, c, &draw.hidden, &absent);
                //  What a hand would land on: a zone under another that is drawn over it is not offered
                //  (see `walkable_live`).
                let live = walkable_live(&scene, c, &live, &bounds);
                let shown: Vec<[f32; 4]> = sheets.iter().filter(|s| s.open).map(|s| s.view.bounds()).collect();
                let limit_of = |h: usize| scene.hints[h].model.as_ref().map_or(16, |m| m.rows.len());
                //  Which copy to walk: the one the pointer is over —the monitor someone is working
                //  on, whose bar's few zones are the ones they meant— and else the one with the most
                //  zones, so a panel that is open wins over another monitor's bar when the pointer
                //  was not moved to it. Between two that offer as much, the one whose surface has
                //  the keyboard (`hint::prefer_walked`).
                let surface_of = |h: usize| {
                    let at = scene.hints[h].instrs.start;
                    scene.spans.iter().find(|t| t.instrs.contains(&at)).map(|t| t.surface)
                };
                // (the zones it offers, the copy, whether it has the keyboard, whether the pointer is over it)
                let mut best: Option<(usize, usize, bool, bool)> = None;
                let cut = crate::gpu::clip_rects(&scene, Ctx { props: &props, facts: &facts, seen: None });
                for h in 0..scene.hints.len() {
                    if scene.hints[h].signal != sig {
                        continue;
                    }
                    let n = walking.start(&scene, h, &live, &bounds, &cut, &shown, limit_of(h));
                    if n == 0 {
                        continue;
                    }
                    let surf = surface_of(h);
                    let mine = key_surface.is_some_and(|s| surf == Some(s));
                    //  The sheet of that copy with the pointer in it: the bounds the compositor
                    //  put the surface at, so no notion of focus or of a monitor number is needed.
                    //  The monitor the pointer is on: the compositor tells it on every move
                    //  (`Cursor`, with each monitor's place), so it is known even while the pointer
                    //  is over a window and not over this scene. A desktop that cannot say where
                    //  the pointer is says which monitor is focused instead, which on a session
                    //  whose focus follows the pointer is the same answer (Umbriel). Each copy
                    //  says which monitor it is by name (`screen.<instance>.name`), which is how
                    //  the two are told apart.
                    let under: Option<String> = cursor
                        .as_ref()
                        .and_then(|(p, ms)| {
                            ms.iter().find(|(_, r)| p.0 >= r[0] as f32 && p.0 < (r[0] + r[2]) as f32 && p.1 >= r[1] as f32 && p.1 < (r[1] + r[3]) as f32).map(|(n, _)| n.clone())
                        })
                        .or_else(crate::platform::pointer_monitor);
                    let here = under.as_deref().is_some_and(|name| {
                        surf.is_some_and(|s| {
                            let inst = scene.surfaces[s].instance;
                            scene.texts.iter().position(|t| t.0 == format!("screen.{inst}.name")).and_then(|i| texts.get(i)).is_some_and(|its| its == name)
                        })
                    }) || pointer.is_some_and(|(x, y)| {
                        surf.is_some_and(|s| {
                            sheets.iter().filter(|l| l.view.surface == s && l.view.popup.is_none()).any(|l| {
                                let v = l.view.bounds();
                                x >= v[0] && x < v[2] && y >= v[1] && y < v[3]
                            })
                        })
                    });
                    best = crate::hint::prefer_walked(best, n, h, mine, here);
                }
                match best {
                    Some((n, h, _, _)) => {
                        // Started once more for the copy that won: the loop above
                        // left the last one it tried as the walking's own.
                        walking.start(&scene, h, &live, &bounds, &cut, &shown, limit_of(h));
                        // Its boxes as they are now: emptied, the next round took them all for
                        // moved and walked it again for nothing (forgetting a first letter typed).
                        hint_seen = walking.zones().iter().map(|k| bounds.get(*k).copied().flatten()).collect();
                        hint_moved = None;
                        // The walking needs the keyboard: with `on_demand` the compositor only
                        // gives it with a click, and a walk started from a key bind has had
                        // none —Esc did not cancel it and the letters went to the window
                        // below—. It is borrowed exclusively for the copy being walked, by that
                        // copy's own `keyboard:`, and given back when the walking ends, however
                        // it ends (`Walking::give_back`): kept «while the scene wants it», as a
                        // field's `focus` does, a scene with no `keyboard: … while` kept it for
                        // good. A loan that was already there (a field's) is not the walking's.
                        // Outside every named surface's stretch, the scene's own (number 0).
                        hint_surface = Some(surface_of(h).unwrap_or(0));
                        hint_keys_gone = None;
                        let own = hint_surface.and_then(|s| scene.surfaces.get(s)).map_or(scene.surface().keyboard, |s| s.keyboard);
                        //  Borrowed while it lasts even when the copy already seems to have it: a scene
                        //  copied per monitor may report the keyboard on another copy, and then the
                        //  walking heard nothing and ended (`the keyboard went elsewhere`) while the keys
                        //  went to a window below (#178).
                        if own == Keyboard::OnDemand && keyboard_lent.is_none() {
                            keyboard_lent = Some(Instant::now());
                            loan_grace = None;
                            walking.lend();
                        }
                        crate::hint::publish(&scene, h, &walking, &mut texts, &mut facts);
                        // The whole list is a line nobody reads past the first row
                        // of a panel that holds hundreds.
                        let shown: Vec<&str> = walking.chords().iter().take(8).map(|c| c.as_str()).collect();
                        let more = if n > shown.len() { format!(" … ({n} in all)") } else { String::new() };
                        eprintln!("hints · {n} zones · {}{more}", shown.join(" "));
                        //  Which copy walked and where the keyboard is: the pair that decides a
                        //  multi-monitor mystery (`-` when unknown).
                        let s = surface_of(h).map_or_else(|| "-".to_owned(), |s| s.to_string());
                        let k = key_surface.map_or_else(|| "-".to_owned(), |k| k.to_string());
                        eprintln!("hints · copy {h} on surface {s}, keyboard on {k}");
                    }
                    None => eprintln!("hints · nothing to walk here"),
                }
            }
        }
        if walking.on() && walking.expired() {
            // Only the half-typed chord is forgotten: the badges stay lit until
            // a chord is pressed or Escape, however long a person takes.
            walking.forget_prefix();
            if let Some(h) = walking.current() {
                crate::hint::publish(&scene, h, &walking, &mut texts, &mut facts);
            }
            eprintln!("hints · prefix forgotten");
        }
        // The keyboard gone from the walking for good (another window took it): the walking
        // ends, as nobody could type a chord or Escape to it. Not on the first moment: on
        // taking the keyboard exclusively a compositor may let it go and give it back.
        if walking.on() && !have_keyboard && hint_keys_gone.is_some_and(|t| t.elapsed() >= Duration::from_millis(300)) {
            eprintln!("hints · off (the keyboard went elsewhere)");
            walking.stop();
        }
        if let Some(h) = walking.take_stopped() {
            crate::hint::unpublish(&scene, h, &mut facts);
        }
        // What the walking borrowed, back: Escape, a chord, emitting it again, its zones gone,
        // the keyboard gone, the scene read again.
        if walking.give_back() {
            keyboard_lent = None;
            loan_grace = None;
        }
        if !walking.on() {
            hint_surface = None;
            hint_keys_gone = None;
        }
        let live_keys = crate::html::live_placed(&draw.links);
        if !buttons.is_empty() || wheel != 0.0 || wheel_x != 0.0 || !key_presses.is_empty() {
            purge.input(crate::clock::now());
        }
        for (name, typed, mods, code) in key_presses {
            // A live document that has the keyboard (it was pressed last) hears the keys: the scene's own are not.
            if !live_keys.is_empty() && crate::html::input::has_keyboard(&live_keys) && crate::html::input::key(&live_keys, &name, typed.as_deref(), mods, true) {
                last_activity = crate::clock::now();
                continue;
            }
            if walking.on() {
                match walking.answer(&scene, &name, typed.as_deref(), mods) {
                    crate::hint::Answer::Pass => {}
                    crate::hint::Answer::Taken => {
                        // What is left to type changed: the badges say it now.
                        if let Some(h) = walking.current() {
                            crate::hint::publish(&scene, h, &walking, &mut texts, &mut facts);
                        }
                        continue;
                    }
                    crate::hint::Answer::Cancel => continue,
                    crate::hint::Answer::Pick(k) => {
                        hint_pick = Some(k);
                        hint_pick_key = Some((name.clone(), code));
                        // A key let go in the frame it picked —a quick chord, as a click is
                        // one— is a tap: not a press to hold, whatever the zone does on hold.
                        hint_let_go = key_releases.iter().any(|(rn, rc)| if *rc != 0 && code != 0 { *rc == code } else { *rn == name });
                        // A zone that only acts when held: the walking stays on until that
                        // press is over, so the key let go is heard and the keyboard kept.
                        hint_pick_holds = !hint_let_go && scene.rules.iter().any(|r| matches!(&r.when, crate::scene::Trigger::Hold { zone, .. } if zone.0 as usize == k));
                        if !hint_pick_holds {
                            walking.stop();
                        }
                        continue;
                    }
                }
            }
            // A terminal with the keys takes them all —Ctrl+C is its program's—,
            // except the ones the scene has a rule for (a new tab, closing one).
            {
                let mut combo = String::new();
                for (on, prefix) in [(mods.ctrl, "Ctrl+"), (mods.alt, "Alt+"), (mods.logo, "Super+")] {
                    if on {
                        combo.push_str(prefix);
                    }
                }
                if mods.shift && (mods.ctrl || mods.alt || mods.logo || typed.is_none()) && !name.starts_with("Shift") {
                    combo.push_str("Shift+");
                }
                combo.push_str(&name);
                let scenes = scene.rules.iter().any(|r| matches!(&r.when, Trigger::Key(t) if *t == combo) && r.guard.as_ref().is_none_or(|g| g.is_true(Ctx { props: &props, facts: &facts, seen: None })));
                if editing.is_none() && crate::terminal::key(&name, typed.as_deref(), mods.ctrl, mods.alt, mods.shift, mods.logo, scenes, &draw.terminals) {
                    last_activity = crate::clock::now();
                    continue;
                }
            }
            // Escape closes a popup that took the keyboard (`keyboard: true`), the last opened
            // first, as a click outside it would.
            if name == "Escape" && !mods.ctrl && !mods.alt && !mods.logo {
                if let Some(k) = (0..scene.popups.len()).rev().find(|&k| scene.popups[k].keyboard && popups.get(k).is_some_and(Option::is_some)) {
                    // Its children first (`parent:`): a popup cannot go while one of its own is open.
                    for c in (k + 1..scene.popups.len()).rev() {
                        let mut up = scene.popups[c].parent;
                        while let Some(p) = up.filter(|p| *p != k) {
                            up = scene.popups[p].parent;
                        }
                        if up == Some(k) && popups.get(c).is_some_and(Option::is_some) {
                            sheets.retain(|l| l.view.popup != Some(c));
                            crate::platform::popup(c, None);
                            popups[c] = None;
                        }
                    }
                    sheets.retain(|l| l.view.popup != Some(k));
                    crate::platform::popup(k, None);
                    if let Some(g) = &gpu {
                        assign_pace(g, &mut sheets, size, op.no_vsync);
                    }
                    popups[k] = None;
                    let h = scene.popups[k].open.0 as usize;
                    facts[h] = 0.0;
                    let _ = to_logic.send(Event::Fact(scene.facts[h].0, 0.0));
                    continue;
                }
            }
            // Ctrl+C with something of a text selected copies it, unless the
            // field being typed into has a selection of its own.
            if mods.ctrl && !mods.alt && !mods.logo && name == "c" && editing.as_ref().is_none_or(|e| e.cursor == e.anchor) {
                if let Some(s) = selection.as_ref().filter(|s| s.anchor != s.cursor) {
                    if let Some(t) = draw.selectable.iter().find(|t| t.at == s.at) {
                        let (a, b) = s.bytes(&t.text);
                        crate::platform::clipboard_write(&t.copied(a, b));
                    }
                    continue;
                }
            }
            // The field first: whatever is typing belongs to it. The rest —Escape, a
            // shortcut— goes on to the rules and to the logic. Only a field that is
            // drawn now: a hidden one (a search that is closed) takes nothing, or
            // in a window manager no window could be typed into.
            if let Some(ed) = editing.as_mut().filter(|e| draw.fields.iter().any(|f| f.text == e.field && !f.passive)) {
                let k = ed.field;
                let placed = draw.fields.iter().find(|f| f.text == k);
                let secret = placed.is_some_and(|f| f.secret);
                // On several lines, what it laid out says where the line above and below are.
                let lines = placed.filter(|f| f.multi).map(|f| Multi { layout: f.layout.as_deref(), enter_sends: f.enter_sends });
                ed.mentions = placed.is_some_and(|f| f.mentions);
                // A paste: the logic hears what the clipboard holds now —its text,
                // whether there is a picture, the files copied— (not a secret
                // field's), read once, so the field writes what the logic heard.
                let is_paste = (mods.ctrl && !mods.alt && !mods.logo && name.eq_ignore_ascii_case("v")) || (name == "Insert" && mods.shift && !mods.ctrl);
                if is_paste && !secret {
                    let pasted = crate::platform::clipboard_pasted();
                    ed.pending_paste = Some(pasted.text.clone());
                    let _ = to_logic.send(Event::Paste(scene.texts[k].0, pasted));
                    // `paste: logic`: the field writes nothing; the logic decides.
                    if placed.is_some_and(|f| f.paste_to_logic) {
                        ed.pending_paste = None;
                        last_key = crate::clock::now();
                        continue;
                    }
                }
                match ed.handle_key(&mut texts[k], &name, typed.as_deref(), mods, secret, lines) {
                    KeyOutcome::Changed => {
                        last_key = crate::clock::now();
                        let _ = to_logic.send(Event::Text(scene.texts[k].0, texts[k].clone()));
                        continue;
                    }
                    KeyOutcome::Moved => {
                        last_key = crate::clock::now();
                        continue;
                    }
                    KeyOutcome::Submitted => {
                        // The key that sends is still a key the logic hears go down —once, and
                        // up when let go—, before the submit: `held("Return")` is true at the
                        // submits a held key repeats, and `key_down` tells a new press from them
                        // (#179). The keys the field writes or moves with stay its own.
                        let plain = plain_key(&name);
                        if !keys_held.iter().any(|(c, n)| (code != 0 && *c == code) || *n == plain) {
                            keys_held.push((code, plain.clone()));
                            let _ = to_logic.send(Event::KeyDown(plain));
                        }
                        submitted.push(k);
                        let _ = to_logic.send(Event::Submit(scene.texts[k].0, texts[k].clone()));
                        continue;
                    }
                    KeyOutcome::Unhandled => {}
                }
            }
            // Going down, once: a repeat is the same key still held.
            let plain = plain_key(&name);
            if !keys_held.iter().any(|(c, n)| (code != 0 && *c == code) || *n == plain) {
                keys_held.push((code, plain.clone()));
                let _ = to_logic.send(Event::KeyDown(plain));
            }
            let mut combo = String::new();
            for (on, prefix) in [(mods.ctrl, "Ctrl+"), (mods.alt, "Alt+"), (mods.logo, "Super+")] {
                if on {
                    combo.push_str(prefix);
                }
            }
            // Shift is said with another modifier or a key that writes nothing
            // (`Super+Shift+Left`, `Shift+F5`); alone with a letter it already
            // is in the name: `question`, `A`.
            if mods.shift && (mods.ctrl || mods.alt || mods.logo || typed.is_none()) && !name.starts_with("Shift") {
                combo.push_str("Shift+");
            }
            combo.push_str(&name);
            // `PLEAMAR_DEBUG_KEYS=1`: each key as the rules see it.
            if std::env::var_os("PLEAMAR_DEBUG_KEYS").is_some() {
                eprintln!("keys   · «{combo}» (typed {typed:?}, code {code})");
            }
            // A key the scene has no rule for belongs to the window that has
            // the keyboard. With a rule —`on key Super+Return`—, to the scene.
            // (A rule whose `while` does not hold now does not take it: `on key
            // Escape while overview` leaves Esc to the windows the rest of the time.)
            let the_scenes = scene.rules.iter().any(|r| matches!(&r.when, Trigger::Key(t) if *t == combo) && r.guard.as_ref().is_none_or(|g| g.is_true(Ctx { props: &props, facts: &facts, seen: None })));
            if let Some(send) = &nest {
                let focus = scene.nest.as_ref().and_then(|n| scene.facts.iter().position(|h| h.0 == format!("{}.focus", n.name))).map_or(-1.0, |k| facts[k]);
                if !the_scenes && code != 0 && focus >= 0.0 {
                    send(ToNest::Key { code, down: true });
                    nest_keys.push(code);
                }
            }
            let _ = to_logic.send(Event::Key(combo.clone(), typed));
            keys.push(combo);
        }
        for (name, code) in key_releases {
            let plain = plain_key(&name);
            if let Some(k) = keys_held.iter().position(|(c, n)| if code != 0 && *c != 0 { *c == code } else { *n == plain }) {
                let _ = to_logic.send(Event::KeyUp(keys_held.remove(k).1));
            }
            keys_up.push(plain);
            if let (Some(send), Some(k)) = (&nest, nest_keys.iter().position(|c| *c == code)) {
                nest_keys.remove(k);
                send(ToNest::Key { code, down: false });
            }
        }
        for gained in &focus_changes {
            have_keyboard = *gained;
            hint_keys_gone = if *gained || !walking.on() { None } else { hint_keys_gone.or(Some(Instant::now())) };
            crate::terminal::with(|r| r.window_keys = *gained);
            // Without the keyboard nothing is held: its coming up will not be heard.
            if !*gained {
                mods_held = Mods::default();
                for (_, name) in keys_held.drain(..) {
                    let _ = to_logic.send(Event::KeyUp(name));
                }
            }
            let _ = to_logic.send(Event::Focus(*gained));
            if *gained {
                // On gaining the keyboard: the field it was in when it went; if
                // none, somewhere to type that is on show —the first one drawn—.
                // Not in a window manager: there the windows are what is typed
                // into, and a field only takes the keys when a rule focuses it.
                // If a surface asked for it exclusively, the field is one of its own or
                // none: a field on another surface (the bar's, behind a sheet with no
                // field) sent the keyboard back to "on demand" there (see `elsewhere`),
                // it was lost, the field went with it, the sheet asked again… forever.
                // Nor when a terminal on show has the keys: they are its own. (A hidden field —a terminal's
                // find box— took them instead, and what was typed went nowhere until the terminal was clicked.)
                let terminal_keys = crate::terminal::with(|r| r.focus.is_some_and(|f| draw.terminals.iter().any(|t| t.name == f)));
                if editing.is_none() && scene.nest.is_none() && !terminal_keys {
                    let asking: Vec<(usize, [f32; 4])> = sheets
                        .iter()
                        .filter(|l| (l.open || l.view.popup.is_some()) && l.keyboard_mode == Some(Keyboard::Always))
                        .map(|l| (l.view.surface, l.view.bounds()))
                        .collect();
                    // Of several that ask (the copies of a `screens: each`), the one the keyboard
                    // went to: its own field, not the first copy's (#156).
                    let theirs = key_surface.filter(|ks| asking.iter().any(|(s, _)| s == ks));
                    let exclusive: Vec<[f32; 4]> = asking.iter().filter(|(s, _)| theirs.is_none_or(|ks| *s == ks)).map(|(_, b)| *b).collect();
                    let on_exclusive = |f: &&crate::gpu::PlacedField| {
                        exclusive.is_empty()
                            || scene.zones.iter().filter(|z| z.id == f.zone).filter_map(|z| z.bounds(Ctx { props: &props, facts: &facts, seen: None })).any(|b| exclusive.iter().any(|v| b[0] < v[2] && b[2] > v[0] && b[1] < v[3] && b[3] > v[1]))
                    };
                    // The one it was in, if it is there; if not, it stays parked for later.
                    let here = parked.as_ref().is_some_and(|e| exclusive.is_empty() || draw.fields.iter().filter(|f| f.text == e.field).any(|f| on_exclusive(&f)));
                    let parked_here = if here { parked.take() } else { None };
                    // Only a field that is there: one hidden (`show:` false —a viewer's page box, shown only
                    // for a PDF—, or in a hidden group, which the fallback to the scene's first field took)
                    // took the arrows, Enter and Escape from the scene's rules. Before the first frame has
                    // placed any, none: the next round looks again.
                    let shown = |zone: &str| scene.zones.iter().filter(|z| z.id == zone).any(|z| z.active.is_true(Ctx { props: &props, facts: &facts, seen: None }));
                    editing = parked_here.or_else(|| {
                        draw.fields
                            .iter()
                            .filter(|f| shown(f.zone))
                            .find(on_exclusive)
                            .map(|f| f.text)
                            .map(|k| Editing::at(k, texts[k].len(), texts[k].len()))
                    });
                }
            } else {
                parked = editing.take().or(parked.take());
                repeat = None;
            }
        }
        // A field focused from the logic (`focus("query")`) or from outside
        // (`--say … focus`) asks for the keyboard as a rule's `focus` does (see
        // `Effect::FocusField`): without the loan, the cursor showed and what was
        // typed went to another window. After the focus changes, as the rule
        // sees them: a gain arriving in the same round needs no loan.
        if focus_asked && !have_keyboard && scene.surface().keyboard == Keyboard::OnDemand {
            keyboard_lent = Some(last_key);
        }

        if let Some(d) = block {
            // Naive mode: the logic's work happens here, on the thread
            // that paints. It is what happens in QtQuick with a heavy handler.
            if op.naive {
                logic_blocked.store(true, Ordering::Relaxed);
                std::thread::sleep(d);
                logic_blocked.store(false, Ordering::Relaxed);
            }
        }

        if profiling {
            let n = crate::clock::now();
            { let d = (n - prof_t).as_secs_f64() * 1000.0; prof[0] += d; sec[0] += d; }
            prof_t = n;
            let c = thread_cpu_ms();
            prof_cpu[0] += c - prof_c;
            prof_c = c;
            lap_c = c;
        }
        // The `@name` being written in a field with `mentions:`, with its `@` (just `@`
        // when only that is typed), in `field.mention`; empty when the cursor is not at
        // the end of one: what the scene suggests, and the logic completes by writing the field.
        if let Some(ed) = editing.as_ref().filter(|e| draw.fields.iter().any(|f| f.text == e.field && f.mentions)) {
            let field = scene.texts[ed.field].0;
            let t = &texts[ed.field];
            let at = ed.cursor.min(t.len());
            let lone = t[..at].ends_with('@') && t[..at - 1].chars().next_back().is_none_or(|b| b.is_whitespace() || b == '(');
            let writing = if lone { "@".to_owned() } else { crate::markdown::mentions(t).into_iter().find(|&(a, b)| b == at && a < b).map_or(String::new(), |(a, b)| t[a..b].to_owned()) };
            // Where `field.mention` and `field.mentioning` are, looked for once for each field of a
            // scene: going through all the scene's texts and facts by name, every round the field
            // was being written in, was a third of a millisecond of ola's window.
            let slots_for = (scene.texts.as_ptr() as usize, scene.texts.len(), scene.facts.len(), ed.field);
            // (A scene read again where the last one was, same sizes: the names say whether they are still those.)
            let still = mention_slots.1.is_none_or(|k| scene.texts.get(k).and_then(|x| x.0.strip_suffix(".mention")) == Some(field))
                && mention_slots.2.is_none_or(|k| scene.facts.get(k).and_then(|x| x.0.strip_suffix(".mentioning")) == Some(field));
            if mention_slots.0 != slots_for || !still {
                let wanted = format!("{field}.mention");
                let flag = format!("{field}.mentioning");
                mention_slots = (slots_for, scene.texts.iter().position(|x| x.0 == wanted), scene.facts.iter().position(|x| x.0 == flag));
            }
            // And `field.mentioning`, 1 while one is being written: what a `show:` reads.
            let busy = !writing.is_empty();
            if let Some(k) = mention_slots.1 {
                if texts[k] != writing {
                    texts[k] = writing.clone();
                    let _ = to_logic.send(Event::Text(scene.texts[k].0, writing));
                }
            }
            if let Some(k) = mention_slots.2 {
                let v = busy as u8 as f32;
                if facts[k] != v {
                    facts[k] = v;
                    let _ = to_logic.send(Event::Fact(scene.facts[k].0, v));
                }
            }
        }
        // What the terminals say (their titles, folders, whether they live), to the scene.
        if crate::terminal::with(|r| !r.sessions.is_empty()) {
            crate::terminal::report(&scene, &mut facts, &mut texts, &to_logic, &mut term_hands);
        }
        // `surface { zoom: … }`: each sheet at the zoom its surface asks for now. It paints that
        // much finer and the scene measures it that much smaller, so it lays out again, here,
        // before this round's rules and drawing; its letters are made again at the new size
        // (the atlas follows the finest sheet), and until they are, it shows what it showed.
        lap!(10);
        if let Some(g) = &gpu {
            let c = Ctx { props: &props, facts: &facts, seen: None };
            let zooms: Vec<f32> = sheets.iter().map(|l| zoom_of(scene.surfaces.get(l.view.surface), c)).collect();
            let mut changed = false;
            for (l, z) in sheets.iter_mut().zip(zooms) {
                if l.view.popup.is_some() || (z - l.zoom).abs() < 1e-4 {
                    continue;
                }
                l.zoom = z;
                l.scale = l.own_scale * z;
                let logical = (l.own_size.0 / z, l.own_size.1 / z);
                sheet_measures(g, l, logical, &scene, &mut props, &mut facts, &mut size);
                g.reconfigure(l, size);
                // Its window never smaller than its `min_size:` in the scene's pixels.
                if let Some(min) = scene.surfaces.get(l.view.surface).and_then(|s| s.min_size) {
                    l.set_min_size(((min.0 as f32 * z).round() as u32, (min.1 as f32 * z).round() as u32));
                }
                // Its regions, again, in the system's measure.
                l.input_region = vec![[-1, -1, -1, -1]];
                l.blur_rects.clear();
                changed = true;
                println!("render · surface {}: zoom {z} · {:.0}×{:.0} · scale {}", l.id, logical.0, logical.1, l.scale);
            }
            if changed {
                regions_again = true;
                zoom_hold = Some(crate::clock::now() + Duration::from_millis(250));
            }
        }
        lap!(11);
        // ── 2. advance time ─────────────────────────────────────
        // Reduced motion from this frame on, if it was just asked for: every
        // spring settles where it was going, and from then on at once.
        if reduced_at.map_or(true, |k| scene.facts.get(k).map(|f| f.0) != Some("motion.reduced")) {
            reduced_at = scene.facts.iter().position(|f| f.0 == "motion.reduced");
        }
        let asked = op.reduced_motion || reduced_at.is_some_and(|k| facts.get(k).is_some_and(|v| *v > 0.5));
        if asked && !reduced_motion {
            props.settle_all();
        }
        reduced_motion = asked;
        let now = crate::clock::now();
        // Time moves to when this frame will be seen, not to when it is made:
        // the refresh after it is handed over (at the clock's deadline when the
        // render keeps the step, or now). Made a little earlier or later, a
        // frame still moves the springs by whole refreshes, and nothing jerks.
        let ready = if gpu.as_ref().is_some_and(|g| g.uses_mailbox()) && !op.no_vsync && !op.naive { next_frame.max(now) } else { now };
        let seen = seen_at(ready, shown_pace).unwrap_or(now).max(last);
        // The first frame after a rest: one refresh in, wherever it lands.
        if std::mem::take(&mut woke) {
            let step = shown_pace.map(|s| s.1).filter(|r| !r.is_zero()).unwrap_or(Duration::from_secs_f32(period_ms / 1000.0));
            last = seen.checked_sub(step).unwrap_or(last);
        }
        let dt = (seen - last).as_secs_f32();
        if let (Some((from, speed)), Some(p), false) = (clock_owed.take(), scene.clock, reduced_motion) {
            // All but this frame's own step, which `Advance` takes below as in any other round.
            let owed = speed * ((seen - from).as_secs_f32() - dt).max(0.0);
            let a = &mut props[p.0 as usize];
            a.x += owed;
            a.target += owed;
        }
        // `input.idle`: the seconds since the person last moved the mouse over the scene,
        // pressed, scrolled or typed in it (anywhere, in a scene that names `cursor.x`, as
        // for `on idle`). Worked out in every round that happens; it is no reason for one.
        let idle_fact = names.fact(&scene, "input.idle");
        if let Some(k) = idle_fact {
            facts[k] = now.saturating_duration_since(last_activity).as_secs_f32();
        }
        if debug_seen() {
            eprintln!("seen   · made {:.3} · for {:.3} · dt {:.2} ms", ms_since_epoch(now), ms_since_epoch(seen), dt * 1000.0);
        }
        last = seen;
        let t_total = (seen - start).as_secs_f32();
        let mut effects: Vec<Effect> = Vec::new();
        let mut ripple_target = None;
        let mut keyboard_changed = false;
        let mut appointments: Vec<Instant> = Vec::new();
        // A list waiting to have its rows let go (`from_file::let_go_and_grow`), or a lazy branch its grace time.
        appointments.extend(let_go_wake);
        appointments.extend(html_wake);
        appointments.extend(lazy_wake);
        // The walking's own moments: the keyboard away from it long enough to end it, and a
        // half-typed chord to be forgotten.
        if walking.on()
            && let Some(t) = hint_keys_gone
        {
            appointments.push(t + Duration::from_millis(300));
        }
        if let Some(t) = walking.deadline() {
            appointments.push(t);
        }
        wakes.marks.clear();
        wakes.mark(&appointments, "the lists, the keyboard's walk");

        lap!(12);
        // The copies of a `screens: each` surface for monitors that are not
        // there (see `asleep`, below): their zones catch nothing.
        let absent_spans: Vec<&crate::scene::Span> = scene.spans.iter().filter(|t| scene.surfaces.get(t.surface).is_some_and(|s| s.instance > 0) && !sheets.iter().any(|l| l.view.surface == t.surface)).collect();
        // And the pages (`include … while`) whose condition does not hold: nothing of
        // theirs is there, as nothing of a copy whose monitor is not.
        let pages_asleep: Vec<&crate::scene::Page> = scene.pages_asleep(Ctx { props: &props, facts: &facts, seen: None });
        let away: Vec<std::ops::Range<usize>> = absent_spans.iter().map(|t| t.instrs.clone()).chain(pages_asleep.iter().map(|p| p.instrs.clone())).collect();
        // (With the instances of units and rows whose site is in what is not there: their lists are in the tail.)
        let held = lazy_rt.held_in(&scene, &away, Ctx { props: &props, facts: &facts, seen: None });
        gaps(&mut absent, away.iter().chain(&held.instrs).chain(&lazy_rt.detached_instrs).cloned());
        // Nor do their `follow`s follow: nothing of theirs is seen. When the
        // monitor comes, they catch up with what changed meanwhile.
        let away_behaviors: Vec<std::ops::Range<usize>> = absent_spans.iter().map(|t| t.behaviors.clone()).chain(pages_asleep.iter().map(|p| p.behaviors.clone())).chain(held.behaviors.iter().cloned()).collect();
        gaps(&mut absent_behaviors, away_behaviors.iter().chain(&lazy_rt.detached_behaviors).cloned());
        awake.update(&scene.behaviors, &absent_behaviors, &lazy_rt);
        sleepers.patch(&scene.behaviors, &lazy_rt);
        lap!(13);
        // Zones: who has the mouse over them.
        let mut edges: Vec<(bool, usize)> = Vec::new(); // (enters, zone)
        {
            zone_memo.update(&scene, &mut facts, &mut props, (&draw.hidden, draw.hidden_version), &absent, check_shortcuts);
            let c = Ctx { props: &props, facts: &facts, seen: None };
            // Whatever it offered must still be there: a zone that went away —the panel closed,
            // the page changed, a row scrolled out— would be pressed blind, and its badge would
            // stay painted over something else. Most of it gone (the panel closed) and the walking
            // ends, badges and all (unpublished next round by `take_stopped`), and the keyboard it
            // borrowed is given back; a few gone, it is walked again once the rest settle (below).
            if walking.on() {
                let dead = walking.zones().iter().filter(|k| !zone_memo.live.get(**k).copied().unwrap_or(false)).count();
                if dead * 2 > walking.zones().len() {
                    eprintln!("hints · off (most of what it offered is gone)");
                    walking.stop();
                }
            }
            // A zone that only moved —alive before and now— under a pointer
            // that did nothing this round is not entered or left by it: the
            // person did not go anywhere. A row laid out again by a text
            // that changed width slid an island's edge back and forth under
            // a parked pointer, and every crossing was an `enter` or a
            // `leave` with its ease, long after the last real hover (issue
            // 110); and a panel that grows when hovered and moves its own
            // edge away from the pointer closed and opened again by itself.
            // It is worked out as it is the next time the pointer moves, a
            // button goes or the wheel turns —a press always lands on what
            // is under it—; a zone that appears or goes away under it is
            // entered or left at once.
            let pointer_news = pointer != last_pointer || !buttons.is_empty() || wheel != 0.0;
            was_live.resize(scene.zones.len(), false);
            inside.grow(scene.zones.len());
            // With the pointer still, only those that came to life or stopped being have anything to say.
            let turned = zone_memo.take_turned().filter(|_| !pointer_news);
            if check_shortcuts && let Some(turned) = &turned {
                let k = (0..scene.zones.len()).find(|&k| turned.binary_search(&(k as u32)).is_err() && (was_live[k] != zone_memo.live[k] || (inside[k] && !was_live[k])));
                if let Some(k) = k {
                    eprintln!("check  · a zone under a still pointer was not looked at and had something to say: '{}'", scene.zones[k].id);
                }
            }
            let all = if turned.is_none() { 0..scene.zones.len() as u32 } else { 0..0 };
            for k in all.chain(turned.into_iter().flatten()) {
                let k = k as usize;
                // Its box first: the shape is only measured when the mouse is in it.
                let in_box = |x: f32, y: f32| zone_memo.bounds[k].is_some_and(|b| x >= b[0] - 1.0 && x <= b[2] + 1.0 && y >= b[1] - 1.0 && y <= b[3] + 1.0);
                let live = zone_memo.live[k];
                let moved_only = !pointer_news && live && was_live[k];
                was_live[k] = live;
                if moved_only || (!live && !inside[k]) {
                    continue;
                }
                let z = &scene.zones[k];
                // A row of a list with `view:`: only where it is in sight. Scrolled out, it
                // is not drawn and does not take what is pressed above or below the list (#157).
                let in_sight = |x: f32, y: f32| z.within.is_none() || scene.visible_part(k, |j| zone_memo.bounds[j]).is_some_and(|p| x >= p[0] && x <= p[2] && y >= p[1] && y <= p[3]);
                let is_inside = live && pointer.is_some_and(|(x, y)| in_box(x, y) && z.contains(c, x, y) && in_sight(x, y));
                if is_inside != inside[k] {
                    inside.set(k, is_inside);
                    edges.push((is_inside, k));
                    let _ = to_logic.send(if is_inside { Event::Enter(z.id) } else { Event::Leave(z.id) });
                }
            }
        }
        // The topmost one is the last declared; or, with groups with `z:`, the
        // one drawn last.
        // Worked out again only when some `z:` changed: it walks the whole drawing.
        // And the `z:`s themselves only when something they read changed.
        let mut arrangement = {
            let c = Ctx { props: &props, facts: &facts, seen: None };
            let z_read_held = z_memo.is_some() && z_read.holds(&facts, &props);
            if !z_read_held || check_shortcuts {
                let zs: Vec<f32> = {
                    let seen = z_read.start(facts.len(), props.len());
                    scene.zblocks.iter().map(|b| b.z.eval(Ctx { seen: Some(seen), ..c })).collect()
                };
                z_read.keep(&facts, &props);
                if check_shortcuts && z_memo.as_ref().is_some_and(|(before, _)| *before != zs) && z_read_held {
                    eprintln!("check  · the z: were taken as unchanged and are not");
                }
                if z_memo.as_ref().is_none_or(|(before, _)| *before != zs) {
                    z_memo = Some((zs, lazy_rt.arrange(&scene, c)));
                }
            }
            z_memo.as_ref().and_then(|(_, a)| a.clone())
        };
        let hovered = match &arrangement {
            Some(a) => inside.on.iter().map(|k| *k as usize).max_by_key(|k| (a.zone_rank[*k], *k)),
            None => inside.on.last().map(|k| *k as usize),
        };
        if !edges.is_empty() && std::env::var_os("PLEAMAR_DEBUG_ZONES").is_some() {
            let names: Vec<String> = inside
                .iter()
                .enumerate()
                .filter(|(_, d)| **d)
                .map(|(k, _)| match &arrangement {
                    Some(a) => format!("{} {:?}", scene.zones[k].id, a.zone_rank[k]),
                    None => scene.zones[k].id.to_owned(),
                })
                .collect();
            eprintln!("zones  · under the pointer: {names:?}");
        }
        lap!(14);
        // An agent's own hand, by its pixels, on what is kept for a person's
        // (`agent: no`): its press does not get through, nor the release after it.
        if buttons_agent.iter().any(|a| *a) {
            buttons_agent.resize(buttons.len(), false);
            let mut kept = Vec::new();
            for (&(b, down), &agent) in buttons.iter().zip(&buttons_agent) {
                let slot = (b as usize).min(4);
                if agent
                    && down
                    && let Some(z) = hovered.and_then(|k| scene.zones.get(k)).filter(|z| z.reach == crate::scene::Reach::Person)
                {
                    agent_held_back[slot] = true;
                    let said = z.id.split("#screen").next().unwrap_or(z.id);
                    eprintln!("agent  · a press on '{said}' from the agent's hand was not let through: it is for a person's (agent: no)");
                    heard_events.push(("kept", z.id));
                    continue;
                }
                if agent && !down && std::mem::take(&mut agent_held_back[slot]) {
                    continue;
                }
                kept.push((b, down));
            }
            buttons = kept;
        }
        let (mut pressed, mut pressed_with, mut released) = (None, None, None);
        // The zone pressed a second time in a row (`on double`).
        let mut doubled: Option<usize> = None;
        // A drag let go with speed: the zone pressed, where, and how fast the pointer went (px/s).
        let mut thrown: Option<(usize, (f32, f32), (f32, f32))> = None;
        // A drag let go this round: where it was pressed and where it went up. `drag.dx` and
        // `drag.dy` say that drag in the round of its release, so `on release z while abs(drag.dy)
        // < 10` tells a tap from the end of a scroll (they said 0 there: every scroll was a tap).
        let mut drag_ended: Option<((f32, f32), (f32, f32))> = None;
        // The release of a press that only caught a gliding list: not a release of anything.
        let mut release_caught = false;
        let held_shift = keys_held.iter().any(|(_, n)| n.starts_with("Shift"));
        let held_ctrl = keys_held.iter().any(|(_, n)| n.starts_with("Control"));
        // The live documents drawn (`image x = html from y live`): they hear the pointer, the wheel and the keys.
        let live_placed = crate::html::live_placed(&draw.links);
        if !live_placed.is_empty() || crate::html::input::has_keyboard(&live_placed) {
            crate::html::input::pointer(&live_placed, pointer);
        }
        for (button, down) in &buttons {
            if !live_placed.is_empty() && crate::html::input::button(&live_placed, pointer.or(pointer_seen), *button, *down) {
                continue;
            }
            match (*button, *down) {
                (0, true) => {
                    // On a terminal: it takes the keys, and the press selects in it (or is its program's).
                    if let (Some(k), Some(p)) = (hovered, pointer) {
                        if let Some(t) = draw.terminals.iter().find(|t| t.zone == scene.zones[k].id) {
                            crate::terminal::press(t, p, 0, held_shift, held_ctrl, &mut term_hands);
                            editing = None;
                            parked = None;
                            selection = None;
                            pressed = hovered;
                            drag = Some((k, p, now));
                            let _ = to_logic.send(Event::Press(scene.zones[k].id));
                            continue;
                        }
                    }
                    // On a `handle: self` (a window that draws its frame, `decorations: none`): the
                    // compositor carries it, or stretches it by that edge, until the button is let go.
                    if let (Some(k), Some(p)) = (hovered, pointer) {
                        let c = Ctx { props: &props, facts: &facts, seen: None };
                        if let Some(h) = scene.zones[k].handle.as_ref().filter(|h| h.window.eval(c) < -0.5) {
                            let edges = h.edges;
                            // A second press on a header that has an `on double` (to maximize it) is
                            // that, not the start of another carry: the compositor would be carrying
                            // the window while it is asked to maximize it.
                            let twice = double_press(&mut last_click, k, p, now) && scene.rules.iter().any(|r| matches!(r.when, Trigger::Double(z) if z.0 as usize == k));
                            if twice {
                                doubled = Some(k);
                                handle_pending = None;
                            } else if edges == 0 {
                                // Carried once the pointer moves (see `handle_pending`).
                                handle_pending = Some((p, 0));
                            } else if let Some(l) = sheets.iter().filter(|l| l.view.popup.is_none()).find(|l| {
                                let v = l.view.bounds();
                                p.0 >= v[0] && p.0 < v[2] && p.1 >= v[1] && p.1 < v[3]
                            }) {
                                // An edge stretches from the press, as a frame's edge does.
                                l.begin_move(edges);
                            }
                            // A press as any other for its rules (`on press bar`), the first of a pair
                            // too: before 0.12 only the logic heard it.
                            pressed = Some(k);
                            if !watchers.is_empty() {
                                heard_events.push(("press", scene.zones[k].id));
                            }
                            let _ = to_logic.send(Event::Press(scene.zones[k].id));
                            continue;
                        }
                    }
                    // On a link of a text (`[words](where)`, `@name`): it is told to the logic,
                    // `on("link", function(href) … end)`, and to the rules if the scene has an
                    // `event link`; the press goes no further, as a button's would not.
                    if let Some(l) = pointer.and_then(|p| draw.links.iter().rev().find(|l| l.live.is_none() && p.0 >= l.rect[0] && p.0 < l.rect[2] && p.1 >= l.rect[1] && p.1 < l.rect[3])) {
                        match l.href.strip_prefix(crate::gpu::COPY_LINK) {
                            // A code block's «Copy»: its code to the clipboard, and to the logic.
                            Some(code) => {
                                crate::platform::clipboard_write(code);
                                let _ = to_logic.send(Event::Copied(code.to_owned()));
                            }
                            None => {
                                let _ = to_logic.send(Event::Link(l.href.to_string()));
                                if let Some(i) = scene.signals.iter().position(|s| s.0 == "link") {
                                    signals.push((i, false, None));
                                }
                            }
                        }
                        continue;
                    }
                    // On the letters of a text that can be selected, the press
                    // selects —unless a button, a field or something to carry
                    // out is on top of them: that one keeps its click—.
                    let keeps = hovered.and_then(|k| scene.zones.get(k)).is_some_and(|z| z.cursor_in(Ctx { props: &props, facts: &facts, seen: None }) == Cursor::Hand || z.carries.is_some() || draw.fields.iter().any(|f| f.zone == z.id));
                    let on_text = if keeps { None } else { pointer.and_then(|p| draw.selectable.iter().rev().find(|t| t.contains(p.0, p.1)).map(|t| (t, p))) };
                    if let Some((t, p)) = on_text {
                        let (lx, ly) = t.local(p.0, p.1);
                        let b = t.layout.byte_at(lx, ly).min(t.text.len());
                        let again = now.duration_since(clicks.0) < double_click() && (p.0 - clicks.1 .0).hypot(p.1 - clicks.1 .1) < 5.0;
                        clicks = (now, p, if again { clicks.2 % 3 + 1 } else { 1 });
                        let (anchor, cursor) = match clicks.2 {
                            1 => (b, b),
                            2 => word_around(&t.text, b),
                            _ => (0, t.text.len()),
                        };
                        selection = Some(TextSelection { at: t.at, anchor, cursor, dragging: clicks.2 == 1 });
                        continue;
                    }
                    selection = None;
                    pressed = hovered;
                    // A list under the press still gliding after a fling: the press stops it (its
                    // `on grab`) and is nothing else. A press is a tap on what is under it only
                    // when what is under it stands still, as on a phone.
                    caught_glide = pointer.is_some_and(|p| {
                        let c = Ctx { props: &props, facts: &facts, seen: None };
                        scene.zones.iter().any(|z| {
                            z.scrolls.is_some_and(|s| {
                                let a = &props[s.0 as usize];
                                a.spring.is_glide() && !a.at_rest() && a.v.abs() > GLIDE_CAUGHT
                            }) && z.active.is_true(c)
                                && z.contains(c, p.0, p.1)
                        })
                    });
                    if let (Some(k), Some(p)) = (hovered, pointer)
                        && !caught_glide
                        && double_press(&mut last_click, k, p, now)
                    {
                        doubled = Some(k);
                    }
                    if let Some(k) = hovered.filter(|_| !watchers.is_empty()) {
                        heard_events.push(("press", scene.zones[k].id));
                    }
                    if let (Some(k), Some(p)) = (hovered, pointer) {
                        // Clicking a field focuses it, with the cursor where the click landed.
                        let id = scene.zones[k].id;
                        if let Some(placed) = draw.fields.iter().find(|c| c.zone == id) {
                            let local = scene.zones[k].to_local(Ctx { props: &props, facts: &facts, seen: None }, p.0, p.1);
                            let b = placed.layout.as_ref().map_or(0, |m| if placed.multi { m.byte_at(local.0 - placed.x0, local.1 - placed.y0 + placed.scroll_y) } else { m.byte_at_x(local.0 - placed.x0 + placed.scroll) });
                            let b = if placed.secret { crate::gpu::unmasked_byte(&texts[placed.text], b) } else { b };
                            let b = b.min(texts[placed.text].len());
                            // A second click in a row takes the word it lands on (in «cat.png», «cat»
                            // or «png»), as on a text that can be selected; a third takes all of it.
                            let again = now.duration_since(clicks.0) < double_click() && (p.0 - clicks.1 .0).hypot(p.1 - clicks.1 .1) < 5.0;
                            clicks = (now, p, if again { clicks.2 % 3 + 1 } else { 1 });
                            // (A secret one is a single word: where its words break would say what it hides.)
                            let (anchor, cursor) = match clicks.2 {
                                1 => (b, b),
                                2 if !placed.secret => word_around(&texts[placed.text], b),
                                _ => (0, texts[placed.text].len()),
                            };
                            // Clicking again in the field being written in only moves its cursor:
                            // what it can undo stays, as it would after the arrows.
                            match editing.as_mut().filter(|e| e.field == placed.text) {
                                Some(e) => e.moved_to(cursor, anchor),
                                None => editing = Some(Editing::at(placed.text, cursor, anchor)),
                            }
                            last_key = now;
                        }
                        drag = Some((k, p, now));
                        if !caught_glide {
                            let _ = to_logic.send(Event::Press(scene.zones[k].id));
                        }
                    }
                }
                (0, false) => {
                    // Let go before it moved: it was a click on the bar, not a carry.
                    handle_pending = None;
                    crate::terminal::release(&draw.terminals, pointer, &mut term_hands);
                    if let Some(s) = &mut selection {
                        s.dragging = false;
                    }
                    if let Some((k, o, _)) = drag.take() {
                        released = Some(k);
                        // A press that caught a gliding list is only that, not a tap; but dragged on from
                        // there it is a drag, and its zone hears it end as it heard it move (a page drawn
                        // by its edge, let go, goes back: else it stayed where the finger left it).
                        release_caught = std::mem::take(&mut caught_glide) && !drag_far;
                        drag_ended = Some((o, pointer.or(pointer_seen).unwrap_or(o)));
                        if drag_far {
                            thrown = fling_speed(&drag_trail, now).map(|v| (k, o, v));
                        }
                        if let Some(z) = scene.zones.get(k).filter(|_| !release_caught) {
                            let _ = to_logic.send(Event::Release(z.id));
                        }
                    }
                }
                // The side buttons —back, forward— still go to the windows below, where a
                // browser wants them: the loop that forwards them does not look here. A scene
                // gets them as well, and only if one of its rules asks (`on press back`).
                // A mouse sends back as BTN_SIDE (3) or BTN_BACK (6), and forward as
                // BTN_EXTRA (4) or BTN_FORWARD (5): the same pairs as `key XF86Back`.
                (b, true) if b <= 2 => {
                    // The middle button pastes in a terminal; the right one is its program's if it asked for the mouse.
                    if let (Some(k), Some(p)) = (hovered, pointer) {
                        if let Some(t) = draw.terminals.iter().find(|t| t.zone == scene.zones[k].id) {
                            crate::terminal::press(t, p, if b == 1 { 1 } else { 2 }, held_shift, held_ctrl, &mut term_hands);
                        }
                    }
                    pressed_with = hovered.map(|k| (k, b))
                }
                (b, true) => pressed_with = hovered.map(|k| (k, if b == 3 || b == 6 { 3 } else { 4 })),
                _ => {}
            }
        }
        // A window that draws its own frame (a GTK 4 header bar, a browser's
        // tabs) asks to be carried from it, or stretched by one of its edges:
        // the zone that is its handle (`handle:`) is pressed for it, on the
        // copy of the scene the pointer is over, as if pressed there —its
        // rules, its drag and its release are the scene's own—, and let go
        // when the button goes up.
        if let Some((slot, how, edges)) = handle_asked.take() {
            if how == 0 {
                if let Some(k) = handle_held.take()
                    && drag.is_some_and(|d| d.0 == k)
                {
                    drag = None;
                    released = Some(k);
                    let _ = to_logic.send(Event::Release(scene.zones[k].id));
                }
            } else if let Some(p) = pointer {
                let copy = sheets
                    .iter()
                    .filter(|l| l.view.popup.is_none())
                    .find(|l| {
                        let v = l.view.bounds();
                        p.0 >= v[0] && p.0 < v[2] && p.1 >= v[1] && p.1 < v[3]
                    })
                    .and_then(|l| scene.surfaces.get(l.view.surface))
                    .map(|s| format!("#screen{}", s.instance));
                let want = if how == 1 { 0 } else { edges };
                let c = Ctx { props: &props, facts: &facts, seen: None };
                // Its handle by that edge; else the one that shares most of it
                // (a top corner asked for, the side one).
                let found = scene
                    .zones
                    .iter()
                    .enumerate()
                    .filter_map(|(k, z)| {
                        let h = z.handle.as_ref()?;
                        let mine = (h.window.eval(c) - slot as f32).abs() < 0.5;
                        let here = !z.id.contains("#screen") || copy.as_ref().is_some_and(|m| z.id.ends_with(m.as_str()));
                        let fit = if h.edges == want { 3 } else if want != 0 && h.edges & want != 0 { (h.edges & want).count_ones() } else { 0 };
                        (mine && here && fit > 0 && z.active.is_true(c)).then_some((fit, k))
                    })
                    .max_by_key(|(fit, _)| *fit)
                    .map(|(_, k)| k);
                if let Some(k) = found {
                    pressed = Some(k);
                    drag = Some((k, p, now));
                    handle_held = Some(k);
                    let _ = to_logic.send(Event::Press(scene.zones[k].id));
                }
            }
        }
        // A prototype's emergency exit —the right button closes— must not
        // steal the button from a scene that uses it. What knows whether it has landed
        // on top of something is this, which is what looks at the zones: if there was none under the
        // pointer, it closes; if there was, the click belongs to the scene.
        // The platform already closes on its own when NO surface uses the
        // right button, and then this does not even run.
        // A zone that carries something (`carries:`), dragged far enough: out
        // to another program. From then on the compositor has the pointer, so
        // the scene's own drag is over.
        let mut carried_now: Option<usize> = None;
        if let (Some((k, from, _)), Some(p)) = (drag, pointer) {
            if let Some(content) = scene.zones.get(k).and_then(|z| z.carries.as_ref()) {
                if carry_tried != Some(k) && (p.0 - from.0).hypot(p.1 - from.1) > 8.0 {
                    carry_tried = Some(k);
                    let text = crate::gpu::content_text(content, Ctx { props: &props, facts: &facts, seen: None }, &texts).into_owned();
                    let icon = scene.zones.get(k).and_then(|z| z.carry_icon.as_ref()).map(|c| crate::gpu::content_text(c, Ctx { props: &props, facts: &facts, seen: None }, &texts).into_owned());
                    if crate::platform::start_drag(&text, icon.as_deref().filter(|p| !p.is_empty())) {
                        let _ = to_logic.send(Event::Release(scene.zones[k].id));
                        drag = None;
                        carried_now = Some(k);
                    }
                }
            }
        }
        if drag.is_none() {
            carry_tried = None;
        }
        // Selecting: the end follows the mouse, even off the text.
        if let (Some(s), Some(p)) = (selection.as_mut().filter(|s| s.dragging), pointer) {
            if let Some(t) = draw.selectable.iter().find(|t| t.at == s.at) {
                let (lx, ly) = t.local(p.0, p.1);
                s.cursor = t.layout.byte_at(lx, ly).min(t.text.len());
            }
        }
        // A window's own bar pressed and the pointer gone far enough with the button down: now it is carried.
        if let (Some((from, edges)), Some(p)) = (handle_pending, pointer)
            && carry_starts(from, p)
        {
            handle_pending = None;
            if let Some(l) = sheets.iter().filter(|l| l.view.popup.is_none()).find(|l| {
                let v = l.view.bounds();
                from.0 >= v[0] && from.0 < v[2] && from.1 >= v[1] && from.1 < v[3]
            }) {
                l.begin_move(edges);
            }
        }
        let dragged = match (drag, pointer) {
            (Some((k, _, _)), Some(p)) if last_pointer != Some(p) => Some(k),
            _ => None,
        };
        // Whether the pointer has gone far enough from where it was pressed for a
        // drag to reach the zones underneath the one pressed (a list under its
        // row): a click moves the mouse a pixel or two, and that moved the list.
        match (drag, pointer) {
            (Some((_, o, _)), Some(p)) => drag_far |= (p.0 - o.0).hypot(p.1 - o.1) >= DRAG_SLOP,
            _ => drag_far = false,
        }
        last_pointer = pointer;
        // The wheel is not only for the topmost zone: it works for any zone it has
        // underneath, because a whole pill wants the wheel even if there is a button inside.
        let live_wheel = wheel != 0.0 && !live_placed.is_empty() && crate::html::input::wheel(&live_placed, pointer, wheel_x, wheel - wheel_x);
        if wheel != 0.0 && !live_wheel {
            if let Some(k) = hovered {
                match (draw.terminals.iter().find(|t| t.zone == scene.zones[k].id), pointer) {
                    (Some(t), Some(p)) => crate::terminal::wheel(t, p, wheel),
                    _ => {
                        let _ = to_logic.send(Event::Wheel(scene.zones[k].id, wheel));
                    }
                }
            }
        }
        // Selecting in a terminal, the mouse dragging.
        if term_hands.drag.is_some() {
            if let Some(p) = pointer {
                crate::terminal::motion(&draw.terminals, p, &mut term_hands);
            }
        }

        lap!(0);
        // Each zone's own springs: over it, and pressed on it.
        zs.point(&scene, &mut props, &mut inside, drag.map(|d| d.0), caught_glide, check_dirty);

        lap!(1);
        // The monitor the pointer is on —which copy of the scene it is over—:
        // new windows open there.
        if let (Some(send), Some((x, y))) = (&nest, pointer) {
            let screen = sheets
                .iter()
                .filter(|l| l.view.popup.is_none())
                .find(|l| {
                    let v = l.view.bounds();
                    x >= v[0] && x < v[2] && y >= v[1] && y < v[3]
                })
                .and_then(|l| scene.surfaces.get(l.view.surface))
                .map(|s| match s.screens {
                    Screens::Number(k) => k,
                    _ => 0,
                });
            if let Some(screen) = screen.filter(|s| nest_on_screen != Some(*s)) {
                nest_on_screen = Some(screen);
                send(ToNest::OnScreen(screen));
            }
        }
        // The windows of the scene's compositor: the one under the pointer —or
        // the one a button was pressed on, while it is held— gets the pointer,
        // in its own pixels, and the buttons and the wheel.
        if let Some(send) = &nest {
            // While a program drags something, whichever is under the pointer:
            // that is where it would be dropped.
            let hovered_window = hovered.and_then(|k| nest_zones.get(k).copied().flatten());
            let under = if nest_dragging { hovered_window } else { nest_grab.or(hovered_window) };
            // (And how many of its own pixels a unit of the scene is there: a
            // window drawn small moves further under the same fingers.)
            let mut local_scale = (1.0f32, 1.0f32);
            let local = under.zip(pointer).and_then(|(slot, (x, y))| {
                let (_, d, affine) = draw.windows_drawn.iter().rev().find(|w| w.0 == slot)?;
                let g = nest_windows.get(slot)?.geometry;
                let (lx, ly) = affine.inverse().apply(x, y);
                if d[2] > 0.0 && d[3] > 0.0 && g[2] > 0 && g[3] > 0 {
                    local_scale = (g[2] as f32 / d[2], g[3] as f32 / d[3]);
                }
                Some((slot, ((lx - d[0]) / d[2] * g[2] as f32) as f64, ((ly - d[1]) / d[3] * g[3] as f32) as f64))
            });
            match local {
                Some(p) if nest_pointer != Some(p) => {
                    send(ToNest::Pointer { slot: p.0, x: p.1, y: p.2 });
                    nest_pointer = Some(p);
                }
                None if nest_pointer.is_some() => {
                    send(ToNest::PointerOut);
                    nest_pointer = None;
                }
                _ => {}
            }
            for (button, down) in &buttons {
                // Left, right, middle, and the side ones: back and forward
                // (BTN_SIDE, BTN_EXTRA, BTN_FORWARD, BTN_BACK), for a browser.
                let code = match button {
                    0 => 0x110,
                    1 => 0x111,
                    2 => 0x112,
                    b => 0x110 + *b as u32,
                };
                // Pressed while still held for a window: its release was lost
                // on the way. The window is let go first, or it took every
                // move after for a drag (text selected, a window carried).
                if *down {
                    if let Some(k) = nest_buttons.iter().position(|c| *c == code) {
                        nest_buttons.remove(k);
                        send(ToNest::Button { code, down: false });
                    }
                }
                if *down {
                    if let Some((slot, _, _)) = local {
                        send(ToNest::Button { code, down: true });
                        nest_buttons.push(code);
                        nest_grab = Some(slot);
                    }
                } else if let Some(k) = nest_buttons.iter().position(|c| *c == code) {
                    nest_buttons.remove(k);
                    send(ToNest::Button { code, down: false });
                    if nest_buttons.is_empty() {
                        nest_grab = None;
                    }
                }
            }
            // The wheel in notches; what fingers moved, as far as they went.
            if local.is_some() {
                let turned = wheel - fingers.2;
                if turned.abs() > 1e-6 {
                    send(ToNest::Wheel(turned as f64));
                }
                if fingers.0 != 0.0 || fingers.1 != 0.0 {
                    send(ToNest::Scroll((fingers.0 * local_scale.0) as f64, (fingers.1 * local_scale.1) as f64));
                }
            }
            if fingers_up {
                send(ToNest::ScrollEnd);
            }
        }

        // What a rule can read from the mouse: where it is, where inside the zone
        // it is dealing with, how far it has dragged and how much the wheel has turned.
        {
            let focus = drag.map(|a| a.0).or(hovered);
            let (px, py) = pointer.unwrap_or((0.0, 0.0));
            // The mouse wherever it is, in the plane of the scene. It is placed
            // against a surface that is open —the one on the mouse's monitor if
            // there is one, else the first—: from there on it is just a sum, even
            // if it is on another monitor. Over the scene, the pointer itself.
            // Each open sheet placed on the desktop: which surface it is, whether
            // the mouse is on its monitor, and the mouse from its own corner.
            let placed: Vec<(usize, bool, (f32, f32))> = match (scene.wants_cursor, &cursor) {
                (true, Some(((gx, gy), monitors))) => {
                    let on = |m: &[i32; 4]| *gx >= m[0] as f32 && *gy >= m[1] as f32 && *gx < (m[0] + m[2]) as f32 && *gy < (m[1] + m[3]) as f32;
                    let under = monitors.iter().find(|m| on(&m.1)).map(|m| m.0.as_str());
                    sheets.iter().filter(|l| l.open && l.view.popup.is_none()).filter_map(|l| {
                        let (name, at) = l.desktop_place()?;
                        let m = monitors.iter().find(|m| m.0 == name)?.1;
                        let corner = ((m[0] + at.0) as f32, (m[1] + at.1) as f32);
                        Some((l.view.surface, under == Some(name.as_str()), (gx - corner.0, gy - corner.1)))
                    }).collect()
                }
                _ => Vec::new(),
            };
            // Of a set of sheets, the one on the mouse's monitor, or else the first.
            let pick = |of: &dyn Fn(usize) -> bool| placed.iter().filter(|p| of(p.0)).fold(None, |best: Option<&(usize, bool, (f32, f32))>, p| match best { Some(b) if b.1 || !p.1 => Some(b), _ => Some(p) });
            // `cursor.x` belongs to the scene's surface: its plane is the one the
            // loose drawing uses. The named ones have their own, below.
            let seen_cursor = match pointer {
                Some(p) => p,
                None => match pick(&|k| scene.surfaces.get(k).is_some_and(|s| s.name.is_empty())).or_else(|| pick(&|_| true)) {
                    // From its corner to the plane: plus where the sheet looks from.
                    Some(&(k, _, (x, y))) => {
                        let origin = sheets.iter().find(|l| l.view.surface == k && l.open).map_or((0.0, 0.0), |l| l.view.origin);
                        (origin.0 + x, origin.1 + y)
                    }
                    None => (f32::NAN, f32::NAN),
                },
            };
            // `panel.cursor.x`: from that surface's corner, which is what it draws from.
            for (k, s) in scene.surfaces.iter().enumerate() {
                let Some((px_, py_)) = s.cursor_props else { continue };
                if scene.surfaces.iter().position(|o| o.cursor_props == s.cursor_props) != Some(k) {
                    continue;
                }
                let same = |j: usize| scene.surfaces.get(j).is_some_and(|o| o.cursor_props == s.cursor_props);
                if let Some(p) = pick(&same) {
                    for (id, v) in [(px_, p.2 .0), (py_, p.2 .1)] {
                        props.set(id.0 as usize, v);
                    }
                }
            }
            // Unknown, it stays where it was.
            let seen_cursor = if seen_cursor.0.is_nan() {
                let k = |n: &str| scene.facts.iter().position(|f| f.0 == n).map_or(0.0, |k| facts[k]);
                (k("cursor.x"), k("cursor.y"))
            } else {
                seen_cursor
            };
            let local = focus.and_then(|k| scene.zones.get(k)).map_or((px, py), |z| z.to_local(Ctx { props: &props, facts: &facts, seen: None }, px, py));
            // How far the mouse went on the screen: a surface that moves under it (its `margin:`
            // follows the drag) takes the pointer back to where it was pressed, and what it moved counts.
            // (An agent's hand goes where it is told on the surface, wherever that is: nothing to add.)
            let by = if acting.as_ref().is_some_and(|a| a.hand.is_some()) { (0.0, 0.0) } else { carried };
            let from = if drag.is_some() { *drag_carried.get_or_insert(by) } else { drag_carried.take().unwrap_or(by) };
            let (dx, dy) = match (drag, drag_ended) {
                (Some((_, o, _)), _) => (px - o.0 + by.0 - from.0, py - o.1 + by.1 - from.1),
                (None, Some((o, p))) => (p.0 - o.0 + by.0 - from.0, p.1 - o.1 + by.1 - from.1),
                _ => (0.0, 0.0),
            };
            if drag.is_some() {
                if drag_trail.last().is_none_or(|l| l.1 != dx || l.2 != dy) {
                    drag_trail.retain(|l| now.saturating_duration_since(l.0) <= FLING_LOOK_BACK * 2);
                    drag_trail.push((now, dx, dy));
                }
            } else if !drag_trail.is_empty() {
                drag_trail.clear();
            }
            names.fresh(&scene);
            for &(k, name) in &names.pointer {
                match name {
                    "pointer.x" => facts[k] = px,
                    "pointer.y" => facts[k] = py,
                    "cursor.x" => facts[k] = seen_cursor.0,
                    "cursor.y" => facts[k] = seen_cursor.1,
                    "local.x" => facts[k] = local.0,
                    "local.y" => facts[k] = local.1,
                    "drag.dx" => facts[k] = dx,
                    "drag.dy" => facts[k] = dy,
                    "wheel" => facts[k] = wheel,
                    "wheel.x" => facts[k] = wheel_x,
                    "wheel.y" => facts[k] = wheel - wheel_x,
                    "pinch.scale" => facts[k] = pinch,
                    "pointer.pressure" => facts[k] = crate::scene::pointer_pressure(mouse_buttons),
                    "pointer.kind" => facts[k] = crate::scene::POINTER_KIND.load(std::sync::atomic::Ordering::Relaxed) as f32,
                    "key.ctrl" => facts[k] = mods_held.ctrl as u8 as f32,
                    "key.shift" => facts[k] = mods_held.shift as u8 as f32,
                    "key.alt" => facts[k] = mods_held.alt as u8 as f32,
                    "key.super" => facts[k] = mods_held.logo as u8 as f32,
                    _ => {}
                }
            }
        }

        for (kind, data) in &drops {
            if let Some(k) = hovered {
                let _ = to_logic.send(Event::Received(scene.zones[k].id, kind.clone(), data.clone()));
            }
        }

        if walking.on() && let Some(h) = walking.current() {
            // Still means no box went past a hair for `HINT_STILL`: a panel easing in creeps the
            // last pixels of its way a little each frame, and read again on each of them it was walked
            // again five times on its way in (a chord half typed lost each time).
            const HINT_STILL: Duration = Duration::from_millis(120);
            let boxes: Vec<Option<[f32; 4]>> = walking.zones().iter().map(|k| zone_memo.bounds.get(*k).copied().flatten()).collect();
            if offered_moved(&hint_seen, &boxes) {
                hint_seen = boxes;
                hint_moved = Some(now);
                appointments.push(now + HINT_STILL);
            } else if let Some(since) = hint_moved
                && now.duration_since(since) < HINT_STILL
            {
                appointments.push(since + HINT_STILL);
            } else if hint_moved.is_some() {
                hint_moved = None;
                //  Read again where they are now, not where they were when they last moved: the
                //  pixel or two of their way left after that is not another move.
                hint_seen = boxes;
                let limit = scene.hints.get(h).and_then(|x| x.model.as_ref()).map_or(16, |m| m.rows.len());
                let shown: Vec<[f32; 4]> = sheets.iter().filter(|s| s.open).map(|s| s.view.bounds()).collect();
                let c2 = Ctx { props: &props, facts: &facts, seen: None };
                let cut = crate::gpu::clip_rects(&scene, c2);
                let live = walkable_live(&scene, c2, &zone_memo.live, &zone_memo.bounds);
                if !walking.picked() && walking.start(&scene, h, &live, &zone_memo.bounds, &cut, &shown, limit) > 0 {
                    crate::hint::publish(&scene, h, &walking, &mut texts, &mut facts);
                    eprintln!("hints · walked again (what it offered settled)");
                }
            }
        }

        // The keyboard, only while the scene wants it: a closed launcher cannot
        // keep it. And if it asked for the focus for a field without having it,
        // exclusively until it arrives (see `Effect::FocusField`).
        // Each surface by its own `keyboard: … while`, or the scene's without one.
        let wants = |s: &crate::scene::Surface| match s.keyboard_when.as_ref().or(scene.keyboard_while.as_ref()) {
            Some(when) => when.is_true(Ctx { props: &props, facts: &facts, seen: None }),
            None => true,
        };
        let any_condition = scene.keyboard_while.is_some() || scene.surfaces.iter().any(|s| s.keyboard_when.is_some());
        // The scene wants it while an open surface does (with no condition anywhere, always).
        let keyboard_wanted = !any_condition
            || sheets.iter().filter(|l| l.open || l.view.popup.is_some()).any(|l| scene.surfaces.get(l.view.surface).is_some_and(|s| s.keyboard != Keyboard::Never && wants(s)));
        // The loan lasts while the scene wants the keyboard: giving it back on
        // receiving the focus does not work, because on going back to "on demand" Hyprland
        // gives it again to the previous window. It is what any launcher does:
        // open, the keyboard is its own; Esc closes it and releases it.
        //
        // And it outlives a short gap: the finder closes, and 180 ms later the
        // card it opened comes out. Released in between, the keyboard went back
        // to the window below and the card was left without it —Esc did not
        // reach it until the mouse went over—. So on not being wanted the loan
        // is kept 300 ms more; if something wants it again by then, it goes on.
        if !keyboard_wanted {
            if keyboard_lent.is_some() {
                let since = *loan_grace.get_or_insert(now);
                if now.duration_since(since) >= Duration::from_millis(300) {
                    keyboard_lent = None;
                    loan_grace = None;
                } else {
                    appointments.push(since + Duration::from_millis(300));
                }
            }
        } else {
            loan_grace = None;
        }
        // What each surface asks for: lent, all of it; not wanted, none; else its own.
        let mode_of = |s: &crate::scene::Surface| {
            if keyboard_lent.is_some() {
                Keyboard::Always
            } else if !wants(s) {
                Keyboard::Never
            } else {
                s.keyboard
            }
        };
        let mode = mode_of(scene.surface());
        // With no condition and no loan, the keyboard is the one asked for when creating it.
        // Each surface gets it while it is OPEN, and no other: a closed one
        // never asks for the keyboard. Handed to all of them, a closed
        // full-screen catcher or the copy on the other monitor took it —an
        // exclusive keyboard asked for by the finder went to one of them, and
        // nothing could be typed in the finder—.
        // The keyboard asked for exclusively goes to the surface where the text
        // cursor is, and no other. Asked by every open one, Hyprland gave it to
        // the last —Marea's full-screen catcher— and with it the mouse: over
        // the calendar, which puts the cursor in its field as it opens, the
        // pointer stayed on the catcher and the first click closed everything.
        // With one copy per monitor the field is there once per copy, all of
        // them the same text: the cursor is in whichever of them falls on an
        // open surface. Taking the first one found —the copy on the other
        // monitor, closed— left the open one without the keyboard.
        let typing_at: Vec<[f32; 4]> = editing
            .as_ref()
            .map(|e| {
                draw.fields
                    .iter()
                    .filter(|f| f.text == e.field)
                    .flat_map(|f| scene.zones.iter().filter(move |z| z.id == f.zone))
                    .filter_map(|z| z.bounds(Ctx { props: &props, facts: &facts, seen: None }))
                    .collect()
            })
            .unwrap_or_default();
        if keyboard_set.is_some() || any_condition || keyboard_lent.is_some() || scene.surfaces.iter().any(|s| s.keyboard != scene.surface().keyboard) {
            keyboard_set = Some(mode);
            for l in &mut sheets {
                let v = l.view.bounds();
                // With no text cursor, a walking's borrowed keyboard goes to the copy it walks.
                let elsewhere = if typing_at.is_empty() {
                    walking.on() && hint_surface.is_some_and(|s| s != l.view.surface)
                } else {
                    !typing_at.iter().any(|b| b[0] < v[2] && b[2] > v[0] && b[1] < v[3] && b[3] > v[1])
                };
                let own = scene.surfaces.get(l.view.surface).map_or(mode, &mode_of);
                let its = if !(l.open || l.view.popup.is_some()) {
                    Keyboard::Never
                } else if own == Keyboard::Always && elsewhere {
                    Keyboard::OnDemand
                } else {
                    own
                };
                if l.keyboard_mode != Some(its) {
                    l.keyboard(its);
                    l.keyboard_mode = Some(its);
                    // It is applied with the frame that gets presented: let there be one.
                    l.painted = None;
                    keyboard_changed = true;
                }
            }
        }

        // The cursor, the one of the zone it is over.
        let wanted = drag.map(|a| a.0).or(hovered).and_then(|k| scene.zones.get(k)).map_or(Cursor::Normal, |z| z.cursor_in(Ctx { props: &props, facts: &facts, seen: None }));
        // Over a link of a text, the hand: it can be pressed.
        let wanted = if drag.is_none() && pointer.is_some_and(|p| draw.links.iter().any(|l| l.live.is_none() && p.0 >= l.rect[0] && p.0 < l.rect[2] && p.1 >= l.rect[1] && p.1 < l.rect[3])) { Cursor::Hand } else { wanted };
        // Over letters that can be selected, or selecting them, the text one.
        let wanted = if selection.as_ref().is_some_and(|s| s.dragging)
            || (wanted == Cursor::Normal && drag.is_none() && pointer.is_some_and(|p| draw.selectable.iter().any(|t| t.contains(p.0, p.1))))
        {
            Cursor::Text
        } else {
            wanted
        };
        // Over a window, the one the window asks for.
        let wanted = if nest_pointer.is_some() { nest_cursor } else { wanted };
        if wanted != cursor_set {
            cursor_set = wanted;
            for l in &sheets {
                l.cursor(wanted);
            }
        }

        // With `screens: each`, the things of a copy whose surface is closed are not
        // looked at: neither its rules nor its drawing. Its behaviors YES: a `follow`
        // of its own is what opens it —`open: nothing.here > 0.01` chases a fact—,
        // and asleep it would never come back. They are cheap; the expensive part is reading the drawing.
        // Without this two copies were twice the scene per frame even if one was not
        // visible.
        // And the copies of a `screens: each` surface for monitors that are not
        // there: `each max 4` with one monitor was four times the scene's rules
        // every frame, for three copies nobody sees. The first copy always runs.
        lap!(2);
        own_screens.update(&sheets, &texts, &mut facts);
        let asleep: Vec<&crate::scene::Span> = {
            let c = Ctx { props: &props, facts: &facts, seen: None };
            let shown = |k: usize| sheets.iter().any(|l| l.view.surface == k);
            scene
                .spans
                .iter()
                .filter(|t| {
                    let Some(s) = scene.surfaces.get(t.surface) else { return false };
                    s.open.as_ref().is_some_and(|e| !e.is_true(c)) || (s.instance > 0 && !shown(t.surface))
                })
                .collect()
        };
        // A page asleep, as a copy: neither its rules nor its drawing. (Its condition
        // read again: the rules of the round before may have changed it.)
        let pages_asleep: Vec<&crate::scene::Page> = scene.pages_asleep(Ctx { props: &props, facts: &facts, seen: None });
        let mut hidden_ranges: Vec<_> = asleep.iter().map(|t| t.instrs.clone()).chain(pages_asleep.iter().map(|p| p.instrs.clone())).collect();
        // (And the instances of units and rows whose site is in them: they are in the tail, outside those ranges.)
        let held = lazy_rt.held_in(&scene, &hidden_ranges, Ctx { props: &props, facts: &facts, seen: None });
        hidden_ranges.extend(held.instrs.iter().cloned());
        let rule_asleep = |k: usize| asleep.iter().any(|t| t.rules.contains(&k)) || pages_asleep.iter().any(|t| t.rules.contains(&k)) || held.rules.iter().any(|r| r.contains(&k)) || lazy_rt.detached_rules.iter().any(|r| r.contains(&k));
        // (The meter: whose is what this round, worked out again when an instance came or went.)
        if meter.as_ref().is_some_and(crate::cost::Meter::forgotten) {
            meter = None;
        }
        if let Some(m) = meter.as_mut() {
            m.round(&scene, &lazy_rt, props.len());
        }

        // What is bound is brought up to date before the rules too, when a
        // fact has changed since it was computed. A big `let` is a property
        // computed with the behaviors, after the rules: a rule that followed a
        // fact read the `let`s made from it as they were before it changed.
        // pleamar-wm took the keyboard going to a window on the other monitor
        // for one going to a window on the same one, and a maximized window
        // went back to its tile.
        let unread = idle_fact.filter(|k| readers.facts.len() == facts.len() && readers.facts[*k].is_empty());
        let facts_moved = facts_at_binds.sync(&mut facts, unread);
        if std::mem::take(&mut force_binds) | facts_moved {
            follows.begin(&scene.behaviors);
            readers.look(0, &scene.behaviors, &mut facts, &mut props, &absent_behaviors);
            // Only those that read something that changed (and those they dirty as the walk goes), in their order.
            binds_walk.begin(&awake.binds, awake.made, &mut readers);
            let mut from = 0;
            while let Some(p) = binds_walk.next(from, &awake.binds, &mut readers) {
                from = p + 1;
                let k = awake.binds[p] as usize;
                if let Some(m) = meter.as_mut() {
                    m.behavior(k);
                }
                let behavior = &scene.behaviors[k];
                if !readers.dirty[k] || sleepers.asleep(k) {
                    continue;
                }
                if let Behavior::Bind { prop, to } = behavior {
                    if !readers.dirty[k] || in_gaps(&absent_behaviors, k) {
                        continue;
                    }
                    let v = follows.value(k, to, &props, &facts);
                    if props[prop.0 as usize].x.to_bits() != v.to_bits() {
                        readers.touch(*prop);
                    }
                    props.set(prop.0 as usize, v);
                } else if let Behavior::Sort { keys, ord, pos } = behavior {
                    if readers.dirty[k] && !in_gaps(&absent_behaviors, k) {
                        run_sort(keys, ord, pos, props.some_mut(ord.iter().chain(pos).map(|p| p.0)), &facts, |p| readers.touch(p));
                    }
                } else if let Behavior::Places { places, lengths, start, at } = behavior {
                    if readers.dirty[k] && !in_gaps(&absent_behaviors, k) {
                        crate::scene::run_places(places, lengths, start, at, props.some_mut(at.iter().map(|p| p.0)), &facts, |p| readers.touch(p));
                    }
                }
            }
            binds_walk.end(&mut readers);
            if let Some(m) = meter.as_mut() {
                m.pause();
            }
        }

        lap!(3);
        // Rules: all of this happens here, whatever state the logic is in.
        // Only the ones that can fire this round (see `RuleIndex`).
        rule_index.build(&scene.rules, &lazy_rt);
        rule_index.look(&mut facts, &mut props);
        gaps(
            &mut asleep_rules,
            asleep
                .iter()
                .map(|t| t.rules.clone())
                .chain(pages_asleep.iter().map(|p| p.rules.clone()))
                .chain(held.rules.iter().cloned())
                .chain(lazy_rt.detached_rules.iter().cloned()),
        );
        rule_index.wake(&asleep_rules);
        // Under the pointer and not covered, for `hover … for` and `away`: the
        // topmost zone there is this one, or one drawn inside it (a button in
        // its panel). A page laid over it —another part of the scene, a
        // toolbar— covers it, and a tooltip under it does not open.
        let seen_over = |k: usize| {
            inside[k]
                && hovered.is_none_or(|h| {
                    h == k || matches!((zone_memo.bounds[h], zone_memo.bounds[k]), (Some(a), Some(b)) if a[0] >= b[0] - 1.0 && a[1] >= b[1] - 1.0 && a[2] <= b[2] + 1.0 && a[3] <= b[3] + 1.0)
                })
        };
        let some_event = !edges.is_empty()
            || pressed.is_some()
            || doubled.is_some()
            || pressed_with.is_some()
            || released.is_some()
            || !keys.is_empty()
            || !submitted.is_empty()
            || !focus_changes.is_empty()
            || wheel != 0.0
            || pinch != 1.0
            || !keys_up.is_empty()
            || dragged.is_some()
            || thrown.is_some()
            || !drops.is_empty()
            || carried_now.is_some();
        // Nothing changed, nothing woke, nothing happened: the `on change`s that read only facts and properties cannot fire.
        let quiet = !some_event && !rule_index.any_changed && !rule_index.woke;
        if quiet && check_shortcuts {
            let c = Ctx { props: &props, facts: &facts, seen: None };
            for &k in &rule_index.awake_pure_changes {
                if let (Trigger::Change(x), Some(last)) = (&scene.rules[k as usize].when, rules[k as usize].last_value) {
                    let v = x.eval(c);
                    if v.to_bits() != last.to_bits() && (v - last).abs() > 0.001 {
                        eprintln!("check  · a quiet round skipped an `on change` that would fire: rule {k}, {last} → {v}");
                    }
                }
            }
        }
        if quiet {
            rule_index.carry_quiet();
        }
        let which = if some_event { 0 } else if quiet { 1 } else { 2 };
        let looked_at = std::mem::take(match which {
            0 => &mut rule_index.awake_with_events,
            1 => &mut rule_index.awake_quiet,
            _ => &mut rule_index.awake_always,
        });
        // The rules of the copies of a `screens: each` on the monitors that do not have the
        // keyboard: their keys, focus and blur are the copies' on the one that has it (#156).
        let key_away = scene.rules_away_from_keys(key_surface);
        let keys_here = |k: usize| !key_away.iter().any(|r| r.contains(&k));
        {
            let c = Ctx { props: &props, facts: &facts, seen: None };
            // The wheel moves one list with `view:` of those under the pointer, not all of them.
            let wheel_to = if wheel != 0.0 {
                wheel_list(&scene, c, &inside, wheel, wheel_x, &mut wheel_latch, now, arrangement.as_ref().map(|a| a.zone_rank.as_slice()))
            } else {
                None
            };
            let mut acted: Vec<usize> = Vec::new();
            for &k in &looked_at {
                let k = k as usize;
                if let Some(m) = meter.as_mut() {
                    m.rule(k);
                }
                let (Some(r), Some(e)) = (scene.rules.get(k), rules.get_mut(k)) else { continue };
                // (Asleep ones are not in the list: `RuleIndex::wake`.)
                debug_assert!(!rule_asleep(k));
                // Nothing it reads changed since it was worked out the round before: it is worth the same.
                let same = rule_index.unchanged(k) && e.last_value.is_some();
                rule_index.looked[k] = rule_index.round;
                if same && check_shortcuts {
                    let x = match &r.when {
                        Trigger::Change(x) => x,
                        Trigger::Still { value, .. } => value,
                        _ => unreachable!(),
                    };
                    let v = x.eval(c);
                    if e.last_value.is_some_and(|l| l.to_bits() != v.to_bits()) {
                        eprintln!("check  · an `on change` taken as unchanged is not: rule {k}, {:?} → {v}", e.last_value);
                    }
                }
                let fires = match &r.when {
                    Trigger::Enter(z) => edges.contains(&(true, z.0 as usize)),
                    Trigger::Leave(z) => edges.contains(&(false, z.0 as usize)),
                    Trigger::Press(z) => pressed == Some(z.0 as usize) && !caught_glide,
                    Trigger::Double(z) => doubled == Some(z.0 as usize),
                    Trigger::PressWith(z, b) => pressed_with == Some((z.0 as usize, *b)),
                    Trigger::Release(z) => released == Some(z.0 as usize) && !release_caught,
                    Trigger::Wheel(z) => wheel != 0.0 && inside[z.0 as usize] && (wheel_to.is_none() || wheel_to == Some(z.0 as usize) || scroll_rule(&scene, r).is_none()),
                    // Like the wheel, for any zone under the fingers.
                    Trigger::Pinch(z) => pinch != 1.0 && inside[z.0 as usize],
                    // Dragging is not only for the topmost zone, like the wheel: it works
                    // for any zone that was underneath when it was pressed. That way a list
                    // can be dragged by grabbing one of its rows.
                    Trigger::Drag(z) => {
                        dragged.is_some()
                            && match (scene.zones.get(z.0 as usize), drag) {
                                // Only if it is on: a zone switched off —another monitor's
                                // copy of a window, one hidden— that happens to hold the
                                // point pressed did not ask to be dragged.
                                // The zone pressed keeps it until the button goes up, even
                                // if it has moved away from that point (a title bar that
                                // carries its window with it); others, while they hold it.
                                (Some(zone), Some((k, o, _))) => zone.active.is_true(c) && (k == z.0 as usize || (drag_far && zone.contains(c, o.0, o.1))),
                                _ => false,
                            }
                    }
                    // Let go with speed, over a zone that was underneath when it was pressed: a list that goes on gliding.
                    // Not with reduced motion: there it stops where the hand left it.
                    Trigger::Throw(z) => {
                        !reduced_motion
                            && match (scene.zones.get(z.0 as usize), thrown) {
                                (Some(zone), Some((k, o, _))) => zone.active.is_true(c) && (k == z.0 as usize || zone.contains(c, o.0, o.1)),
                                _ => false,
                            }
                    }
                    // Pressed over it, on it or on one of its children: what a drag reaches.
                    Trigger::Grab(z) => {
                        pressed.is_some()
                            && match (scene.zones.get(z.0 as usize), drag) {
                                (Some(zone), Some((k, o, _))) => zone.active.is_true(c) && (k == z.0 as usize || zone.contains(c, o.0, o.1)),
                                _ => false,
                            }
                    }
                    Trigger::Hold { zone, duration } => {
                        // A press that stopped a gliding list is not a hold either.
                        let held = drag.is_some_and(|(k, _, _)| k == zone.0 as usize) && !caught_glide;
                        e.sustained(held, *duration, now, &mut appointments)
                    }
                    // `on change floor(list.scroll / 34) { … }`: when that changes.
                    Trigger::Change(x) => {
                        let now = if same { e.last_value.unwrap_or(0.0) } else { x.eval(c) };
                        let before = e.last_value.replace(now);
                        before.is_some_and(|v| (v - now).abs() > 0.001)
                    }
                    // `on still audio.volume for 1.1s { … }`: when that has been still for that
                    // long. Each change resets the clock to zero, so six
                    // taps in a row on the volume key are a single wait.
                    Trigger::Still { value, duration } => {
                        let value = if same { e.last_value.unwrap_or(0.0) } else { value.eval(c) };
                        let before = e.last_value.replace(value);
                        if before.is_some_and(|v| (v - value).abs() > 0.001) {
                            e.armed = true;
                            e.next = Some(now + *duration);
                        }
                        match e.next.filter(|_| e.armed) {
                            Some(p) if now >= p => {
                                e.armed = false;
                                true
                            }
                            Some(p) => {
                                appointments.push(p);
                                false
                            }
                            None => false,
                        }
                    }
                    Trigger::Key(t) => keys_here(k) && keys.iter().any(|x| x == t),
                    Trigger::KeyUp(t) => keys_here(k) && keys_up.iter().any(|x| x == t),
                    Trigger::Submit(t) => submitted.contains(&(t.0 as usize)),
                    Trigger::FocusGained => keys_here(k) && focus_changes.contains(&true),
                    Trigger::FocusLost => keys_here(k) && focus_changes.contains(&false),
                    Trigger::Receive(z) => !drops.is_empty() && inside[z.0 as usize],
                    Trigger::Carry(z) => carried_now == Some(z.0 as usize),
                    Trigger::Above { zone, also, duration } => {
                        let over = seen_over(zone.0 as usize) || also.iter().any(|z| seen_over(z.0 as usize));
                        e.sustained(over, *duration, now, &mut appointments)
                    }
                    Trigger::Away { zone, also, duration } => {
                        let is_inside = seen_over(zone.0 as usize) || also.iter().any(|z| seen_over(z.0 as usize));
                        e.armed |= is_inside;
                        let done = e.sustained(e.armed && !is_inside, *duration, now, &mut appointments);
                        if done {
                            e.armed = false;
                        }
                        done
                    }
                    Trigger::Idle { duration, during } => {
                        let left = (last_activity + *duration).saturating_duration_since(now);
                        let ready = during.is_true(c) && left.is_zero();
                        if during.is_true(c) && !left.is_zero() {
                            appointments.push(last_activity + *duration);
                        }
                        let done = ready && e.last_time != Some(last_activity);
                        if done {
                            e.last_time = Some(last_activity);
                        }
                        done
                    }
                    Trigger::Every { between, during } => {
                        // While the condition is not met, the wait does NOT count: the
                        // clock is set in full every frame, so it starts counting
                        // when it starts being true. Before, it ran on its own and
                        // `every 1s while counting` took its first step at 300 ms —whatever
                        // was left of the previous clock—, which in a countdown is
                        // a second that does not exist.
                        if !during.is_true(c) {
                            e.next = Some(now + Duration::from_secs_f32(rng.between(between.0, between.1)));
                            false
                        } else {
                            let due = e.next.is_some_and(|p| now >= p);
                            if due {
                                e.next = Some(now + Duration::from_secs_f32(rng.between(between.0, between.1)));
                            }
                            if let Some(p) = e.next {
                                appointments.push(p);
                            }
                            due
                        }
                    }
                    Trigger::On(_) => false, // handled with the signals, below
                };
                // Its twins in the other copies watched too —each one keeps its own
                // `on change`, its own `on still`—, but only the first awake acts.
                let twin = scene.twin_of.get(k).copied().unwrap_or(k);
                if fires && !acted.contains(&twin) && r.guard.as_ref().is_none_or(|guard| guard.is_true(c)) {
                    acted.push(twin);
                    effects.extend(r.effects.iter().cloned());
                }
            }
        }
        if let Some(m) = meter.as_mut() {
            m.pause();
        }
        match which {
            0 => rule_index.awake_with_events = looked_at,
            1 => rule_index.awake_quiet = looked_at,
            _ => rule_index.awake_always = looked_at,
        }

        // Effects and signals, until there are none left (with a cap: a rule
        // that fires itself does not hang the render).
        //
        // And if something has happened, it does not go to sleep yet: the rules are all looked at
        // before applying anything, so an `on change` cannot see in the same
        // frame what another rule has just changed. It sees it on the next one, and without
        // this "the next one" could be a second later —the render asleep
        // until the next appointment—, which is how a countdown skipped its
        // end.
        let something_happened = !effects.is_empty() || !signals.is_empty() || !gestures_asked.is_empty();
        let mut cap = 8;
        while (!effects.is_empty() || !signals.is_empty() || !gestures_asked.is_empty()) && cap > 0 {
            cap -= 1;
            for ef in std::mem::take(&mut effects) {
                match ef {
                    Effect::Animate(t) => pending.push((now + t.delay, t)),
                    // A fact that a rule changes is told to the logic, which otherwise
                    // would go on believing what it said itself the last time.
                    Effect::Fact(h, v) => {
                        let v = v.eval(Ctx { props: &props, facts: &facts, seen: None });
                        facts[h.0 as usize] = v;
                        let _ = to_logic.send(Event::Fact(scene.facts[h.0 as usize].0, v));
                    }
                    Effect::FactAt(hs, i, v) => {
                        let c = Ctx { props: &props, facts: &facts, seen: None };
                        let (i, v) = (i.eval(c).round(), v.eval(c));
                        if let Some(h) = (i >= 0.0).then(|| hs.get(i as usize)).flatten() {
                            facts[h.0 as usize] = v;
                            let _ = to_logic.send(Event::Fact(scene.facts[h.0 as usize].0, v));
                        }
                    }
                    Effect::Toggle(h) => {
                        let v = if facts[h.0 as usize] > 0.5 { 0.0 } else { 1.0 };
                        facts[h.0 as usize] = v;
                        let _ = to_logic.send(Event::Fact(scene.facts[h.0 as usize].0, v));
                    }
                    Effect::Signal(s, payload) => {
                        let v = payload.as_ref().map(|e| e.eval(Ctx { props: &props, facts: &facts, seen: None }));
                        signals.push((s.0 as usize, false, v));
                        // A `hints`' name is a signal of its own: emitting it from one
                        // of the scene's rules turns the walking on or off, as `--say`
                        // does from outside.
                        if let Some(h) = scene.hints.iter().position(|h| h.signal.is_some_and(|x| x.0 == s.0)) {
                            hint_wanted = Some(h);
                        }
                    }
                    Effect::SignalWith(s, values) => {
                        let c = Ctx { props: &props, facts: &facts, seen: None };
                        let values: Vec<(Option<&'static str>, f32)> = values.iter().map(|(n, e)| (*n, e.eval(c))).collect();
                        signal_tables.push((signals.len(), values.clone()));
                        signals.push((s.0 as usize, false, values.first().map(|v| v.1)));
                    }
                    Effect::Impulse(p, v) => {
                        let v = v.eval(Ctx { props: &props, facts: &facts, seen: None });
                        props[p.0 as usize].v += v;
                    }
                    // A list let go with speed goes on: its spring is a slow one that is given the
                    // pointer's speed and a target as far as that speed takes it (never past its ends).
                    Effect::Fling { prop, row, until, pinned } => {
                        if let (Some((_, _, v)), false) = (thrown, reduced_motion) {
                            let hi = until.eval(Ctx { props: &props, facts: &facts, seen: None }).max(0.0);
                            let speed = -(if row { v.0 } else { v.1 });
                            let a = &mut props[prop.0 as usize];
                            let to = (a.x + speed / Spring::GLIDE_RATE).clamp(0.0, hi);
                            a.spring = Spring::GLIDE;
                            a.target = to;
                            // With this speed that spring ends exactly at `to`, from either side and without overshooting.
                            a.v = (to - a.x) * Spring::GLIDE_RATE;
                            if let Some(f) = pinned {
                                let v = (to > hi - 2.0) as u8 as f32;
                                facts[f.0 as usize] = v;
                                let _ = to_logic.send(Event::Fact(scene.facts[f.0 as usize].0, v));
                            }
                        }
                    }
                    Effect::Halt { prop, until, pinned } => {
                        let a = &mut props[prop.0 as usize];
                        if a.spring.stiffness == Spring::GLIDE.stiffness && !a.at_rest() {
                            a.target = a.x;
                            a.v = 0.0;
                            a.spring = Spring::QUICK;
                            if let Some(f) = pinned {
                                let hi = until.eval(Ctx { props: &props, facts: &facts, seen: None }).max(0.0);
                                let v = (props[prop.0 as usize].x > hi - 2.0) as u8 as f32;
                                facts[f.0 as usize] = v;
                                let _ = to_logic.send(Event::Fact(scene.facts[f.0 as usize].0, v));
                            }
                        }
                    }
                    Effect::Ripple(z) => ripple_target = Some(z),
                    Effect::Gesture(g) => gestures_asked.push(g.0 as usize),
                    Effect::Window(action, which) => {
                        let slot = which.eval(Ctx { props: &props, facts: &facts, seen: None }).round();
                        if let (Some(send), true) = (&nest, slot >= 0.0) {
                            let slot = slot as usize;
                            // With `dock programs` a window given the keyboard is
                            // seen: the workspace it is on is shown on its monitor.
                            if let (WindowAction::Focus, Some(n)) = (action, scene.nest.clone().filter(|n| n.programs && slot < n.max)) {
                                desks.grow(n.max);
                                let screen = nest_screens.get(slot).copied().unwrap_or(0).min(3);
                                if desks.alive(slot) && desks.bring(slot, &nest_screens) {
                                    nest_places(&scene, &mut facts, &mut texts, &to_logic, &n, &nest_order, &nest_screens, &mut desks);
                                } else if desks.alive(slot) && desks.pool[slot] != 0 && desks.pool[slot] != desks.shown[screen] {
                                    desks.shown[screen] = desks.pool[slot];
                                    nest_places(&scene, &mut facts, &mut texts, &to_logic, &n, &nest_order, &nest_screens, &mut desks);
                                }
                            }
                            send(match action {
                                WindowAction::Focus => ToNest::Focus(slot),
                                WindowAction::Close => ToNest::Close(slot),
                                WindowAction::Promote => ToNest::Promote(slot),
                                WindowAction::Fullscreen => ToNest::Fullscreen(slot),
                                WindowAction::Minimize => ToNest::Minimize(slot, true),
                                WindowAction::Restore => ToNest::Minimize(slot, false),
                                WindowAction::Float => ToNest::Float(slot, true),
                                WindowAction::Tile => ToNest::Float(slot, false),
                            });
                        }
                    }
                    Effect::WindowTo(which, to) => {
                        let c = Ctx { props: &props, facts: &facts, seen: None };
                        let (slot, screen) = (which.eval(c).round(), to.eval(c).round());
                        if let (Some(send), true) = (&nest, slot >= 0.0 && screen >= 0.0) {
                            send(ToNest::Send(slot as usize, screen as usize));
                        }
                    }
                    // A workspace shown: its windows come, the others go, and the
                    // keyboard goes to the one that last had it there.
                    Effect::Workspace(ws, on) => {
                        let c = Ctx { props: &props, facts: &facts, seen: None };
                        let ws = ws.eval(c).round().max(1.0) as usize;
                        let screen = on.map_or(nest_on_screen.unwrap_or(0) as f32, |e| e.eval(c)).round().clamp(0.0, 3.0) as usize;
                        if let Some(n) = scene.nest.clone() {
                            desks.grow(n.max);
                            let id = desks.at(screen, ws, &nest_screens);
                            if desks.shown[screen] != id {
                                desks.shown[screen] = id;
                                nest_places(&scene, &mut facts, &mut texts, &to_logic, &n, &nest_order, &nest_screens, &mut desks);
                                if let Some(send) = &nest {
                                    let here = desks.last.get(&id).copied().filter(|k| nest_order.contains(k) && desks.pool_of(*k) == id && nest_screens.get(*k) == Some(&screen));
                                    let first = || nest_order.iter().copied().find(|k| desks.pool_of(*k) == id && nest_screens.get(*k) == Some(&screen));
                                    match here.or_else(first) {
                                        Some(k) => send(ToNest::Focus(k)),
                                        // Nobody there: the keyboard leaves the one that had it, now out of sight.
                                        None => {
                                            let focused = facts.iter().zip(&scene.facts).find(|(_, h)| h.0 == format!("{}.focus", n.name)).map_or(-1.0, |(v, _)| *v);
                                            if focused >= 0.0 && nest_screens.get(focused as usize) == Some(&screen) {
                                                send(ToNest::Blur);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    // A window put aside: on no workspace. With the keyboard, the keyboard
                    // stays where it is seen —the one that last had it there, or the first—.
                    Effect::WindowAside(which) => {
                        let slot = which.eval(Ctx { props: &props, facts: &facts, seen: None }).round();
                        if let (Some(n), true) = (scene.nest.clone(), slot >= 0.0) {
                            let slot = slot as usize;
                            desks.grow(n.max);
                            if slot < n.max && desks.alive(slot) && !desks.aside(slot) {
                                desks.pool[slot] = ASIDE;
                                nest_places(&scene, &mut facts, &mut texts, &to_logic, &n, &nest_order, &nest_screens, &mut desks);
                                let screen = nest_screens.get(slot).copied().unwrap_or(0).min(3);
                                let focused = facts.iter().zip(&scene.facts).find(|(_, h)| h.0 == format!("{}.focus", n.name)).map_or(-1.0, |(v, _)| *v);
                                if focused == slot as f32 {
                                    if let Some(send) = &nest {
                                        let shown = desks.shown[screen];
                                        let here = desks.last.get(&shown).copied().filter(|k| *k != slot && nest_order.contains(k) && desks.pool_of(*k) == shown && nest_screens.get(*k) == Some(&screen));
                                        let first = || nest_order.iter().copied().find(|k| *k != slot && desks.pool_of(*k) == shown && nest_screens.get(*k) == Some(&screen));
                                        send(match here.or_else(first) {
                                            Some(k) => ToNest::Focus(k),
                                            None => ToNest::Blur,
                                        });
                                    }
                                }
                            }
                        }
                    }
                    Effect::WindowToWorkspace(which, to, on) => {
                        let c = Ctx { props: &props, facts: &facts, seen: None };
                        let (slot, ws) = (which.eval(c).round(), to.eval(c).round().max(1.0) as usize);
                        let on = on.as_ref().map(|e| e.eval(c).round().clamp(0.0, 3.0) as usize);
                        if let (Some(n), true) = (scene.nest.clone(), slot >= 0.0) {
                            let slot = slot as usize;
                            desks.grow(n.max);
                            if slot < n.max {
                                let screen = nest_screens.get(slot).copied().unwrap_or(0);
                                let target = on.unwrap_or(screen);
                                let id = desks.at(target, ws, &nest_screens);
                                if desks.pool[slot] != id {
                                    desks.pool[slot] = id;
                                    // To another monitor: it goes there, and there it stays in
                                    // this pool (it is already in that monitor's stack).
                                    if target != screen {
                                        if let Some(send) = &nest {
                                            send(ToNest::Send(slot, target));
                                        }
                                    }
                                    nest_places(&scene, &mut facts, &mut texts, &to_logic, &n, &nest_order, &nest_screens, &mut desks);
                                }
                            }
                        }
                    }
                    // A dock's item: its window —the next one, if one of them has the
                    // keyboard—, brought back if it was put away; or its program started.
                    Effect::Dock(k, on, what) => {
                        let what = what.clone();
                        let c = Ctx { props: &props, facts: &facts, seen: None };
                        let k = k.eval(c).round();
                        let screen = on.map_or(nest_on_screen.unwrap_or(0) as f32, |e| e.eval(c)).round().clamp(0.0, 3.0) as usize;
                        if let (Some(n), Some(send), true) = (scene.nest.clone(), &nest, k >= 0.0) {
                            desks.grow(n.max);
                            if let Some(item) = desks.items[screen].get(k as usize).cloned() {
                                let mine: Vec<usize> = desks.docked(screen, &nest_screens).into_iter().filter(|w| desks.of_item(*w, &item)).collect();
                                // Files dropped on it: opened with it (one `sh -c`, each path quoted).
                                if what == crate::scene::DockAction::OpenDrop {
                                    let paths: Vec<String> = drops.iter().flat_map(|(_, d)| d.lines().map(str::trim).filter_map(|l| l.strip_prefix("file://")).map(percent_decode).collect::<Vec<_>>()).collect();
                                    if !paths.is_empty() && !item.exec.is_empty() {
                                        let quoted: Vec<String> = paths.iter().map(|p| format!("'{}'", p.replace('\'', "'\\''"))).collect();
                                        send(ToNest::Launch(format!("{} {}", item.exec, quoted.join(" "))));
                                    }
                                } else if what == crate::scene::DockAction::Pin || what == crate::scene::DockAction::Unpin {
                                    send(ToNest::Pin(item.key.clone(), what == crate::scene::DockAction::Pin));
                                } else if what == crate::scene::DockAction::Close {
                                    for w in &mine {
                                        send(ToNest::Close(*w));
                                    }
                                } else if what == crate::scene::DockAction::Hide {
                                    for w in mine.iter().filter(|w| !desks.minimized[**w]) {
                                        send(ToNest::Minimize(*w, true));
                                    }
                                } else if what == crate::scene::DockAction::New || mine.is_empty() {
                                    if !item.exec.is_empty() {
                                        send(ToNest::Launch(item.exec.clone()));
                                    }
                                } else {
                                    let at = desks.focus.and_then(|f| mine.iter().position(|w| *w == f));
                                    let slot = match at {
                                        Some(p) => mine[(p + 1) % mine.len()],
                                        // A program's (`dock programs`): the one that had the
                                        // keyboard last, one that is out before one put away.
                                        None if desks.programs => mine.iter().copied().max_by_key(|w| (!desks.minimized[*w], desks.touched[*w])).unwrap_or(mine[0]),
                                        None => mine.iter().copied().find(|w| !desks.minimized[*w]).unwrap_or(mine[0]),
                                    };
                                    if desks.minimized[slot] {
                                        send(ToNest::Minimize(slot, false));
                                    }
                                    // And it is seen: on another workspace, that one is shown.
                                    let at_screen = nest_screens.get(slot).copied().unwrap_or(0).min(3);
                                    if desks.programs && desks.pool[slot] != 0 && desks.pool[slot] != ASIDE && desks.pool[slot] != desks.shown[at_screen] {
                                        desks.shown[at_screen] = desks.pool[slot];
                                        nest_places(&scene, &mut facts, &mut texts, &to_logic, &n, &nest_order, &nest_screens, &mut desks);
                                    }
                                    send(ToNest::Focus(slot));
                                }
                            }
                        }
                    }
                    // A whole pool to another monitor, with its windows: it goes to the
                    // end of that one's stack and is shown there; this one shows the
                    // pool beside it.
                    // A workspace closed: its windows go to the one before it (to the
                    // next, from the first), which is shown if this one was. The
                    // only one a monitor has stays.
                    Effect::WorkspaceClose(ws, on) => {
                        let c = Ctx { props: &props, facts: &facts, seen: None };
                        let ws = ws.eval(c).round().max(1.0) as usize;
                        let screen = on.map_or(nest_on_screen.unwrap_or(0) as f32, |e| e.eval(c)).round().clamp(0.0, 3.0) as usize;
                        if let Some(n) = scene.nest.clone() {
                            desks.grow(n.max);
                            if desks.stack[screen].len() > 1 && ws <= desks.stack[screen].len() {
                                let id = desks.stack[screen].remove(ws - 1);
                                let beside = desks.stack[screen][ws.saturating_sub(2).min(desks.stack[screen].len() - 1)];
                                for k in 0..desks.pool.len() {
                                    if desks.alive(k) && desks.pool[k] == id {
                                        desks.pool[k] = beside;
                                    }
                                }
                                if let Some(k) = desks.last.remove(&id) {
                                    desks.last.entry(beside).or_insert(k);
                                }
                                if desks.shown[screen] == id {
                                    desks.shown[screen] = beside;
                                }
                                nest_places(&scene, &mut facts, &mut texts, &to_logic, &n, &nest_order, &nest_screens, &mut desks);
                            }
                        }
                    }
                    Effect::WorkspaceTo(ws, on, to) => {
                        let c = Ctx { props: &props, facts: &facts, seen: None };
                        let ws = ws.eval(c).round().max(1.0) as usize;
                        let from = on.map_or(nest_on_screen.unwrap_or(0) as f32, |e| e.eval(c)).round().clamp(0.0, 3.0) as usize;
                        let to = to.eval(c).round().clamp(0.0, 3.0) as usize;
                        if let (Some(n), Some(send), true) = (scene.nest.clone(), &nest, from != to) {
                            desks.grow(n.max);
                            if let Some(id) = desks.stack[from].get(ws - 1).copied().filter(|id| desks.holds(from, *id, &nest_screens)) {
                                let at = ws - 1;
                                desks.stack[from].retain(|p| *p != id);
                                if desks.shown[from] == id {
                                    desks.shown[from] = match desks.stack[from].get(at.saturating_sub(1)).or(desks.stack[from].first()) {
                                        Some(p) => *p,
                                        None => {
                                            let p = desks.next;
                                            desks.next += 1;
                                            p
                                        }
                                    };
                                }
                                desks.stack[to].push(id);
                                desks.shown[to] = id;
                                for k in 0..n.max {
                                    if desks.alive(k) && desks.pool_of(k) == id && nest_screens.get(k) == Some(&from) {
                                        send(ToNest::Send(k, to));
                                    }
                                }
                                nest_places(&scene, &mut facts, &mut texts, &to_logic, &n, &nest_order, &nest_screens, &mut desks);
                            }
                        }
                    }
                    Effect::WindowSwap(a, b) => {
                        let c = Ctx { props: &props, facts: &facts, seen: None };
                        let (a, b) = (a.eval(c).round(), b.eval(c).round());
                        if let (Some(send), true) = (&nest, a >= 0.0 && b >= 0.0 && a != b) {
                            send(ToNest::Swap(a as usize, b as usize));
                        }
                    }
                    Effect::Accept(which) => {
                        let slot = which.eval(Ctx { props: &props, facts: &facts, seen: None }).round();
                        if let (Some(n), true) = (scene.nest.clone(), slot >= 0.0) {
                            let slot = slot as usize;
                            if desks.pending.get(slot).copied().unwrap_or(false) {
                                desks.pending[slot] = false;
                                nest_places(&scene, &mut facts, &mut texts, &to_logic, &n, &nest_order, &nest_screens, &mut desks);
                            }
                        }
                    }
                    Effect::Pick(what) => {
                        let c = Ctx { props: &props, facts: &facts, seen: None };
                        let picked = what.as_ref().and_then(|(window, e)| {
                            let k = e.eval(c).round();
                            (k >= 0.0).then(|| if *window { crate::scene::Picked::Window(k as usize) } else { crate::scene::Picked::Screen(k as usize) })
                        });
                        if let Some(send) = &nest {
                            send(ToNest::Picked(picked));
                        }
                    }
                    Effect::Launch(command) => {
                        if let Some(send) = &nest {
                            let c = Ctx { props: &props, facts: &facts, seen: None };
                            send(ToNest::Launch(crate::gpu::content_text(&command, c, &texts).into_owned()));
                        }
                    }
                    Effect::Text(t, value) => {
                        let k = t.0 as usize;
                        let v = match value {
                            crate::scene::TextValue::Words(w) => w.clone(),
                            crate::scene::TextValue::Of(o) => texts[o.0 as usize].clone(),
                        };
                        // A field being written in keeps its cursor within what it now holds.
                        if let Some(e) = editing.as_mut().filter(|e| e.field == k) {
                            e.cursor = e.cursor.min(v.len());
                            e.anchor = e.anchor.min(v.len());
                        }
                        let _ = to_logic.send(Event::Text(scene.texts[k].0, v.clone()));
                        texts[k] = v;
                    }
                    Effect::Quit => crate::quit_from_scene(),
                    // `minimize self`, `toggle maximize self`…: the window the mouse is on (the one whose
                    // button was pressed), or else the scene's first window that is one of its own.
                    Effect::OwnWindow(what) => {
                        let said = |name: &str| scene.facts.iter().position(|(n, _)| *n == name).is_some_and(|k| facts[k] > 0.5);
                        let (maximized, fullscreen) = (said("self.maximized"), said("self.fullscreen"));
                        let under = |l: &&Sheet| {
                            pointer.is_some_and(|p| {
                                let v = l.view.bounds();
                                p.0 >= v[0] && p.0 < v[2] && p.1 >= v[1] && p.1 < v[3]
                            })
                        };
                        let windows = || sheets.iter().filter(|l| l.view.popup.is_none());
                        let done = windows().filter(under).any(|l| l.own_window(what, maximized, fullscreen)) || windows().any(|l| l.own_window(what, maximized, fullscreen));
                        if !done {
                            eprintln!("render · `{what:?}` asks for the scene's own window, and it has none the system can do that with (a panel is not one)");
                        }
                    }
                    Effect::FocusTerminal(name) => {
                        parked = None;
                        editing = None;
                        crate::terminal::with(|r| r.focus = Some(name));
                        if !have_keyboard && scene.surface().keyboard == Keyboard::OnDemand {
                            keyboard_lent = Some(now);
                        }
                    }
                    Effect::FocusField(t) => {
                        crate::terminal::with(|r| r.focus = None);
                        parked = None;
                        editing = t.map(|t| t.0 as usize).map(|k| Editing::at(k, texts[k].len(), texts[k].len()));
                        last_key = now;
                        // Focusing a field is wanting to type right away. With the keyboard "on
                        // demand", the compositor only gives it with a click, and a search box
                        // that opens with a shortcut never receives it: what is typed
                        // goes to another window and Esc does not close it. It is asked for exclusively
                        // while the scene keeps wanting the keyboard.
                        if t.is_some() && !have_keyboard && scene.surface().keyboard == Keyboard::OnDemand {
                            keyboard_lent = Some(now);
                        }
                    }
                }
            }
            let mut tables = std::mem::take(&mut signal_tables).into_iter().peekable();
            for (place, (s, from_logic, payload)) in std::mem::take(&mut signals).into_iter().enumerate() {
                let table = tables.next_if(|(k, _)| *k == place).map(|(_, t)| t);
                let id = SignalId(s as u32);
                let public = scene.lazy.public_events.get(&id.0).copied().unwrap_or(id);
                let s = public.0 as usize;
                if let Some(a) = &mut acting {
                    a.events.push(("event", scene.signals[s].0));
                }
                if !watchers.is_empty() {
                    heard_events.push(("event", scene.signals[s].0));
                }
                // When it last happened: what a `burst:` of particles starts from.
                if draw.signal_times.len() != scene.signals.len() {
                    draw.signal_times = vec![-1.0; scene.signals.len()];
                }
                draw.signal_times[s] = t_total;
                for (layer, st) in scene.layers.iter().zip(layers.iter_mut()) {
                    for (k, r) in layer.claims.iter().enumerate() {
                        match &r.when {
                            When::After { signals: ss, duration } if ss.contains(&id) => st.until[k] = Some(now + *duration),
                            When::FromUntil { from, until } => {
                                if from.contains(&id) {
                                    st.lit[k] = true;
                                } else if until.contains(&id) {
                                    st.lit[k] = false;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                let mut sig_rule = |k: usize, r: &Rule| {
                    // One signal, one answer per rule: not one per monitor.
                    if scene.twin_of.get(k).is_some_and(|&t| t != k) {
                        return;
                    }
                    if !matches!(&r.when, Trigger::On(x) if *x == id || *x == public) {
                        return;
                    }
                    let v = payload.unwrap_or(0.0);
                    let guard_ok = r.guard.as_ref().is_none_or(|guard| guard.with_payload(v).is_true(Ctx { props: &props, facts: &facts, seen: None }));
                    if guard_ok {
                        effects.extend(r.effects.iter().map(|e| if payload.is_some() { e.with_payload(v) } else { e.clone() }));
                    }
                };
                match lazy_rt.rule_order.as_deref() {
                    Some(ord) => {
                        for &k in ord {
                            if let Some(r) = scene.rules.get(k as usize) {
                                sig_rule(k as usize, r);
                            }
                        }
                    }
                    None => {
                        for (k, r) in scene.rules.iter().enumerate() {
                            sig_rule(k, r);
                        }
                    }
                }
                let (name, goes_out) = scene.signals[s];
                if goes_out && !from_logic {
                    let _ = to_logic.send(match table {
                        Some(t) => Event::SignalTable(name, t),
                        None => Event::Signal(name, payload),
                    });
                }
            }
            // Gestures: one only cuts off another of its class or lower.
            for g in std::mem::take(&mut gestures_asked) {
                let requested = &scene.gestures[g];
                let current = gesture.as_ref().map(|r| scene.gestures[r.gesture].class);
                if current.is_some_and(|c| c > requested.class) {
                    let _ = to_logic.send(Event::GestureRejected(requested.name));
                    continue;
                }
                gesture = Some(Playback::start(g, requested, &scene.pose, Ctx { props: &props, facts: &facts, seen: None }, now, reduced_motion));
            }
        }

        pending.retain(|(when, t)| {
            if *when <= now {
                // The destination is computed now, not when it was declared.
                let target = t.to.eval(Ctx { props: &props, facts: &facts, seen: None });
                let a = &mut props[t.prop.0 as usize];
                a.target = target;
                // At once: there, still, and it keeps its own spring for what comes after.
                if t.spring.is_instant() {
                    a.settle();
                    return false;
                }
                a.spring = t.spring;
                if reduced_motion {
                    a.settle();
                }
                false
            } else {
                true
            }
        });
        wakes.mark(&appointments, "a rule (`every`, `still`, `hold`…)");
        appointments.extend(pending.iter().map(|p| p.0));
        wakes.mark(&appointments, "a change after its delay");

        lap!(4);
        // Layers: the first claim that holds wins.
        for (layer, st) in scene.layers.iter().zip(layers.iter_mut()) {
            let c = Ctx { props: &props, facts: &facts, seen: None };
            let winner = layer
                .claims
                .iter()
                .enumerate()
                .position(|(k, r)| match &r.when {
                    When::Always => true,
                    When::While(e) => e.is_true(c),
                    When::After { .. } => st.until[k].is_some_and(|h| now < h),
                    When::FromUntil { .. } => st.lit[k],
                })
                .unwrap_or(layer.claims.len().saturating_sub(1));
            appointments.extend(st.until.iter().flatten().filter(|h| **h > now));
            if st.winner != Some(winner) {
                // Freshly loaded, a layer settles where it belongs. Hot reloaded,
                // no: if the file changed a destination, it goes towards it with its spring.
                let first_time = st.winner.is_none() && !st.hot;
                let silent = st.winner.is_none();
                let before = st.winner.map_or("—", |k| layer.claims[k].name);
                st.winner = Some(winner);
                let r = &layer.claims[winner];
                for (k, p) in layer.presences.iter().enumerate() {
                    let a = &mut props[p.0 as usize];
                    a.target = if k == winner { 1.0 } else { 0.0 };
                    if first_time || reduced_motion {
                        a.settle();
                    }
                }
                for t in &r.sets {
                    if first_time {
                        let v = t.to.eval(Ctx { props: &props, facts: &facts, seen: None });
                        props[t.prop.0 as usize].set(v);
                    } else {
                        pending.push((now + t.delay, t.clone()));
                    }
                }
                if !first_time && !silent {
                    println!("layer {} · {} → {}", layer.name, before, r.name);
                    let _ = to_logic.send(Event::Layer(layer.name, r.name));
                }
            }
        }

        // What a row or a piece hides and this round's rules bring out (a menu opened, a card that came)
        // is there before anything is worked out with it, and whole in this same frame. Whether any came.
        macro_rules! parts_now {
            () => {{
                let mut came = false;
                if lazy_rt.ask_parts(&mut scene, &mut props, &mut facts) {
                    let mut none = Vec::new();
                    came = sync_slots!(&mut none, false, false, false, &[], true).0;
                }
                if came {
                    gaps(&mut absent_behaviors, away_behaviors.iter().chain(&lazy_rt.detached_behaviors).cloned());
                    awake.update(&scene.behaviors, &absent_behaviors, &lazy_rt);
                    sleepers.patch(&scene.behaviors, &lazy_rt);
                    let c = Ctx { props: &props, facts: &facts, seen: None };
                    arrangement = lazy_rt.arrange(&scene, c);
                    z_memo = Some((scene.zblocks.iter().map(|b| b.z.eval(c)).collect(), arrangement.clone()));
                    compose_memo = None;
                    agent_index = None;
                    if let Some(banner) = &warning {
                        with_warning.clear();
                        with_warning.extend(scene.instrs.iter().chain(banner).cloned());
                    }
                }
                came
            }};
        }
        let mut parts_came = parts_now!();

        lap!(5);
        // Behaviors: the scene's own life. Whatever a gesture is
        // moving right now they do not touch: a gesture rules over the ambient.
        let from_a_gesture: Vec<PropId> = gesture
            .as_ref()
            .map(|r| scene.gestures[r.gesture].keyframes.iter().flat_map(|f| f.values.iter().map(|(p, _)| *p)).collect())
            .unwrap_or_default();
        let mut alive = plays && !film_only;
        // (`PLEAMAR_TIMING`) what keeps it alive, each by its name.
        let mut alive_by: Vec<String> = Vec::new();
        if timing && plays && !film_only {
            alive_by.push("the logic hears every frame".to_owned());
        }
        // What moved on its own this round —a blink, a wave, a spin, a `let` made from
        // one—: it keeps the scene going only if something sees it, which is known once
        // the drawing has been put together (below, see `Onlookers`).
        let mut moved_by: Vec<(PropId, &'static str)> = Vec::new();
        // When each blink wants the next round (it starts, it ends): an appointment only if
        // something sees what it moves, known once the drawing is put together (below). A blink
        // nobody sees opens and closes the eye whenever a round comes for something else.
        let mut blink_wakes: Vec<(PropId, Instant)> = Vec::new();
        // How fast the scene's `time` turns (1 a second, 0 with reduced motion or where only
        // shaders that are not drawn read it): what a rest will owe it (see `clock_owed`).
        let mut clock_speed = 0.0f32;
        follows.begin(&scene.behaviors);
        lap!(24);
        readers.look(1, &scene.behaviors, &mut facts, &mut props, &absent_behaviors);
        lap!(25);
        // Only the behaviors that can do something this round, in their order: those that read
        // something that changed (`readers`, also as they go: one that moves a property dirties
        // whoever reads it further on), those that act every round (a blink, a wave, a spin, a
        // gaze), and the `follow`s whose property someone else wrote (they point it again). Any
        // other would come to what it came to, and leave everything as it is.
        let n_words = scene.behaviors.len().div_ceil(64);
        let mut extra = awake.always.clone();
        extra.resize(n_words, 0);
        // The blinks, waves and binds nobody sees stay asleep (see `Sleepers`).
        sleepers.hold = sleepers.hold.saturating_sub(1);
        let sleep_allowed = waits.is_empty() && watchers.is_empty() && op.trace.is_empty() && sleepers.hold == 0 && pending_queries.is_empty();
        let fit_woken = sleepers.fit(&scene.behaviors, sleep_allowed);
        if timing {
            round_sleep = (fit_woken.len(), sleep_allowed, waits.len() + watchers.len() + pending_queries.len(), sleepers.hold);
        }
        for k in fit_woken {
            match &scene.behaviors[k] {
                b @ Behavior::Blink { .. } => {
                    blink_or_wave(b, k, &mut props, &facts, &mut blinks, &mut rng, now, dt, t_total, reduced_motion, &from_a_gesture, &mut moved_by, &mut blink_wakes, false, true);
                }
                Behavior::Bind { .. } => {
                    if let Some(d) = readers.dirty.get_mut(k) {
                        *d = true;
                        readers.bits[k >> 6] |= 1 << (k & 63);
                    }
                }
                _ => {}
            }
        }
        for (e, s) in extra.iter_mut().zip(&sleepers.bits) {
            *e &= !s;
        }
        sleepers.take_due(now, &mut extra, &scene.behaviors, &blinks);
        awake.follows_of(&readers.written, &mut extra, None);
        let mut written_seen = props.listed_for(1).len();
        let mut visited: Option<Vec<u64>> = check_dirty.then(|| vec![0; n_words]);
        let mut ord_pos = 0usize;
        let mut w = 0usize;
        let mut word = if lazy_rt.behavior_order.is_none() && n_words > 0 && !awake.bits.is_empty() { (readers.bits[0] | extra[0]) & awake.bits[0] } else { 0 };
        // In a spliced order, only the places of those that can do something are gone through
        // (see `OrderWalk`), not every one of the order.
        lap!(26);
        order_walk.begin(lazy_rt.behavior_order.as_deref(), lazy_rt.generation, &readers.bits, &extra, &awake.bits);
        lap!(27);
        if order_walk.on {
            readers.log = Some(std::mem::take(&mut order_walk.added));
        }
        loop {
            let k = if let (true, Some(ord)) = (order_walk.on, lazy_rt.behavior_order.as_deref()) {
                if let Some(l) = &mut readers.log {
                    order_walk.added.append(l);
                }
                order_walk.take_added(ord_pos);
                let mut found = None;
                while let Some(p) = order_walk.next_from(ord_pos) {
                    ord_pos = p + 1;
                    let cand = ord[p] as usize;
                    let cw = cand >> 6;
                    let cb = cand & 63;
                    if cw < awake.bits.len() && ((readers.bits[cw] | extra[cw]) & awake.bits[cw]) & (1u64 << cb) != 0 {
                        found = Some(cand);
                        break;
                    }
                }
                match found {
                    Some(k) => k,
                    None => break,
                }
            } else if let Some(ord) = lazy_rt.behavior_order.as_deref() {
                let mut found = None;
                while ord_pos < ord.len() {
                    let cand = ord[ord_pos] as usize;
                    ord_pos += 1;
                    let cw = cand >> 6;
                    let cb = cand & 63;
                    if cw < awake.bits.len() && ((readers.bits[cw] | extra[cw]) & awake.bits[cw]) & (1u64 << cb) != 0 {
                        found = Some(cand);
                        break;
                    }
                }
                match found {
                    Some(k) => k,
                    None => break,
                }
            } else {
                while word == 0 {
                    w += 1;
                    if w >= n_words.min(awake.bits.len()) {
                        break;
                    }
                    word = (readers.bits[w] | extra[w]) & awake.bits[w];
                }
                if word == 0 {
                    break;
                }
                let b = word.trailing_zeros() as usize;
                w * 64 + b
            };
            let (kw, kb) = (k >> 6, k & 63);
            if let Some(m) = meter.as_mut() {
                m.behavior(k);
            }
            if timing {
                let kind = match &scene.behaviors[k] {
                    Behavior::Bind { .. } if readers.dirty[k] => "bind (read something that changed)",
                    Behavior::Bind { .. } => "bind (nothing it reads changed)",
                    Behavior::Follow { .. } if readers.dirty[k] => "follow (read something that changed)",
                    Behavior::Follow { .. } => "follow (its property written)",
                    Behavior::Blink { .. } => "blink",
                    Behavior::Wave { .. } => "wave",
                    Behavior::Advance { .. } => "spin",
                    Behavior::Gaze { .. } => "gaze",
                    _ => "other",
                };
                *beh_kinds.entry(kind).or_default() += 1;
                if let Behavior::Bind { prop, .. } | Behavior::Advance { prop, .. } = &scene.behaviors[k] {
                    let n: &str = &scene.props[prop.0 as usize].0;
                    let n = n.split('#').next().unwrap_or(n).trim_end_matches(|c: char| c.is_ascii_digit());
                    *beh_names.entry(n.to_owned()).or_default() += 1;
                }
            }
            if profiling {
                round_visited += 1;
                beh_counts[1] += 1;
                if matches!(scene.behaviors[k], Behavior::Blink { .. } | Behavior::Wave { .. } | Behavior::Advance { .. }) {
                    beh_counts[2] += 1;
                }
            }
            if let Some(v) = &mut visited {
                v[kw] |= 1 << kb;
            }
            {
                let mut moves: Option<(PropId, [u32; 3])> = None;
                'body: {
                    let behavior = &scene.behaviors[k];
                    if sleepers.asleep(k) {
                        // A blink asleep keeps its appointments (it starts, it ends): the same
                        // draws of chance in the same rounds as if it had been seen.
                        if sleepers.due_now(k) {
                            let due = blink_or_wave(behavior, k, &mut props, &facts, &mut blinks, &mut rng, now, dt, t_total, reduced_motion, &from_a_gesture, &mut moved_by, &mut blink_wakes, true, false);
                            sleepers.queue(k, due);
                        }
                        break 'body;
                    }
                    // A `bind` nothing it reads changed for is what it was: its property
                    // (a big `let`'s) is written by nobody else.
                    if matches!(behavior, Behavior::Bind { .. }) && !readers.dirty[k] {
                        if check_shortcuts {
                            if let Behavior::Bind { prop, to } = behavior {
                                let v = to.eval(Ctx { props: &props, facts: &facts, seen: None });
                                if props[prop.0 as usize].x.to_bits() != v.to_bits() {
                                    eprintln!("check  · a bind taken as unchanged is not: {} {} → {v}", scene.props[prop.0 as usize].0, props[prop.0 as usize].x);
                                }
                            }
                        }
                        break 'body;
                    }
                    // What reads the property it moves is asked again further on (see `touch`), but only
                    // if it did move: a spin stopped (`by 0`) or a blink between its blinks leaves it as it
                    // was, and everything made from it would come to what it came to. (Some 1 800 `let`s
                    // of ola's chat rows, made from spins long stopped, were worked out again every round.)
                    if let Behavior::Blink { prop, .. } | Behavior::Wave { prop, .. } | Behavior::Advance { prop, .. } = behavior {
                        let a = &props[prop.0 as usize];
                        moves = Some((*prop, [a.x.to_bits(), a.target.to_bits(), a.v.to_bits()]));
                    }
                    match behavior {
                        Behavior::Blink { .. } | Behavior::Wave { .. } => {
                            blink_or_wave(behavior, k, &mut props, &facts, &mut blinks, &mut rng, now, dt, t_total, reduced_motion, &from_a_gesture, &mut moved_by, &mut blink_wakes, true, true);
                        }
                        Behavior::Sort { keys, ord, pos } => {
                            if readers.dirty[k] {
                                let mut moved = false;
                                run_sort(keys, ord, pos, props.some_mut(ord.iter().chain(pos).map(|p| p.0)), &facts, |p| {
                                    readers.touch(p);
                                    moved = true;
                                });
                                alive |= moved;
                                if timing && moved {
                                    alive_by.push("a sort whose keys changed".to_owned());
                                }
                            }
                        }
                        // Worked out at the end of the round, with everything laid out (see `keeps`).
                        Behavior::Keep { .. } | Behavior::Stick { .. } => {}
                        Behavior::Places { places, lengths, start, at } => {
                            if readers.dirty[k] {
                                let mut moved = false;
                                crate::scene::run_places(places, lengths, start, at, props.some_mut(at.iter().map(|p| p.0)), &facts, |p| {
                                    readers.touch(p);
                                    moved = true;
                                });
                                alive |= moved;
                                if timing && moved {
                                    alive_by.push("a keyed list whose places or lengths changed".to_owned());
                                }
                            }
                        }
                        Behavior::Follow { prop, to } => {
                            let v = follows.kept_or_value(readers.dirty[k], k, to, &props, &facts);
                            props.set_target(prop.0 as usize, v);
                        }
                        Behavior::Bind { prop, to } => {
                            let v = follows.kept_or_value(readers.dirty[k], k, to, &props, &facts);
                            if props[prop.0 as usize].x.to_bits() != v.to_bits() {
                                readers.touch(*prop);
                            }
                            if (props[prop.0 as usize].x - v).abs() > 1e-3 {
                                moved_by.push((*prop, "bound to what changes"));
                            }
                            props.set(prop.0 as usize, v);
                        }
                        Behavior::Advance { prop, per_second } => {
                            // A spin has no rest to return to: it stays where it is going.
                            if reduced_motion {
                                break 'body;
                            }
                            let v = per_second.eval(Ctx { props: &props, facts: &facts, seen: None });
                            // Stopped, it lets the property be: a rule can send it
                            // somewhere. Pinning it every frame at speed 0 undid every
                            // `x: 0` —a reading clock that was never reset—.
                            if v.abs() < 1e-9 {
                                break 'body;
                            }
                            // The clock only shaders read stands still while none of
                            // them is drawn: rain that is not falling kept a desktop
                            // going round at the monitor's pace, all day, for nothing.
                            if scene.shader_clock == Some(*prop) && !draw.timed {
                                break 'body;
                            }
                            // Turning, it carries the property and where it is going
                            // together: a rule that sends it back to 0 midway is obeyed,
                            // and it goes on turning from there.
                            let a = &mut props[prop.0 as usize];
                            if scene.clock == Some(*prop) {
                                clock_speed = v;
                            }
                            a.x += v * dt;
                            a.target += v * dt;
                            if v.abs() > 1e-4 {
                                moved_by.push((*prop, "spin"));
                            }
                        }
                        Behavior::Gaze { x, y, center, reach, distance, rest } => {
                            let c = Ctx { props: &props, facts: &facts, seen: None };
                            let (mx, my) = match pointer {
                                Some((px, py)) => {
                                    let (dx, dy) = (px - center.0.eval(c), py - center.1.eval(c));
                                    let far = dx.hypot(dy).max(1.0);
                                    let pull = (far / distance).min(1.0);
                                    (dx / far * reach.0 * pull, dy / far * reach.1 * pull)
                                }
                                None => (rest.0.eval(c), rest.1.eval(c)),
                            };
                            props.set_target(x.0 as usize, mx);
                            props.set_target(y.0 as usize, my);
                        }
                    }
                }
                if let Some((prop, was)) = moves {
                    let a = &props[prop.0 as usize];
                    if [a.x.to_bits(), a.target.to_bits(), a.v.to_bits()] != was {
                        readers.touch(prop);
                    }
                }
                // What it wrote: the `follow`s of those further on point them again.
                if props.listed_for(1).len() != written_seen {
                    awake.follows_of(&props.listed_for(1)[written_seen..], &mut extra, order_walk.on.then_some(&mut order_walk.added));
                    written_seen = props.listed_for(1).len();
                }
                if lazy_rt.behavior_order.is_none() {
                    let above = if kb == 63 { 0 } else { !0u64 << (kb + 1) };
                    word = (readers.bits[w] | extra[w]) & awake.bits[w] & above;
                }
            }
        }
        if let Some(l) = readers.log.take() {
            order_walk.added = l;
            order_walk.added.clear();
        }
        if let Some(m) = meter.as_mut() {
            m.pause();
        }
        if profiling {
            beh_counts[0] += if order_walk.on { order_walk.words_seen * 64 } else if lazy_rt.behavior_order.is_some() { ord_pos } else { w * 64 } as u64;
        }
        // (`PLEAMAR_CHECK_DIRTY`) those left out are as they would have left everything.
        if let Some(v) = &visited {
            for &k in &awake.all {
                let k = k as usize;
                if v[k >> 6] & (1 << (k & 63)) != 0 {
                    continue;
                }
                match &scene.behaviors[k] {
                    Behavior::Follow { prop, to } => {
                        let kept = follows.each.get(k).and_then(Option::as_ref).and_then(|r| r.value);
                        let now = to.eval(Ctx { props: &props, facts: &facts, seen: None });
                        if kept.map(f32::to_bits) != Some(props[prop.0 as usize].target.to_bits()) || now.to_bits() != props[prop.0 as usize].target.to_bits() {
                            eprintln!("check dirty · a follow left out does not hold: {} target {} kept {kept:?} now {now}", scene.props[prop.0 as usize].0, props[prop.0 as usize].target);
                        }
                    }
                    Behavior::Bind { .. } if sleepers.asleep(k) => {}
                    Behavior::Bind { prop, to } => {
                        let now = to.eval(Ctx { props: &props, facts: &facts, seen: None });
                        if now.to_bits() != props[prop.0 as usize].x.to_bits() {
                            eprintln!("check dirty · a bind left out does not hold: {} {} → {now}", scene.props[prop.0 as usize].0, props[prop.0 as usize].x);
                        }
                    }
                    Behavior::Blink { .. } | Behavior::Wave { .. } if sleepers.asleep(k) => {}
                    Behavior::Blink { .. } | Behavior::Wave { .. } | Behavior::Advance { .. } | Behavior::Gaze { .. } => {
                        eprintln!("check dirty · a behavior that acts every round was left out: {k}");
                    }
                    _ => {}
                }
            }
        }

        lap!(6);
        // Postures: gestures that repeat on their own while something is true.
        if gesture.is_none() {
            let c = Ctx { props: &props, facts: &facts, seen: None };
            if let Some((g, _)) = scene.postures.iter().find(|(_, e)| e.is_true(c)) {
                let k = g.0 as usize;
                gesture = Some(Playback::start(k, &scene.gestures[k], &scene.pose, Ctx { props: &props, facts: &facts, seen: None }, now, reduced_motion));
            }
        }

        // With reduced motion every spring is already where it goes: what a
        // `follow`, a hover or a `look` points it at too, not only what a rule
        // animates (those went on chasing with their springs, against what the
        // reference says).
        // Only those that may be moving: one exactly still would stay as it is.
        match meter.as_mut() {
            Some(m) => {
                let moving = props.maybe_moving().to_vec();
                let t = Instant::now();
                props.step(dt, reduced_motion);
                m.springs(&moving, t.elapsed().as_nanos() as u64);
            }
            None => props.step(dt, reduced_motion),
        }
        if let Some((made, frames)) = &mut settle_made {
            for k in 0..props.len().min(made.len()) {
                if made[k] && !exactly_still(&props[k]) {
                    props[k].settle();
                }
            }
            *frames = frames.saturating_sub(1);
            if *frames == 0 {
                settle_made = None;
            }
        }

        // The gesture leads the pose's properties by the hand; when it ends
        // it lets them go and their springs bring them back to the base.
        let mut gesture_ended = false;
        if let Some(r) = &mut gesture {
            alive = true;
            if timing {
                alive_by.push("a gesture".to_owned());
            }
            let g = &scene.gestures[r.gesture];
            loop {
                let f = &g.keyframes[r.keyframe];
                let elapsed = (now - r.started_at).as_secs_f32() * 1000.0;
                if elapsed < (f.ms + f.hold) as f32 {
                    break;
                }
                // It has arrived: whatever comes next starts from where this one ends.
                for (k, p) in scene.pose.iter().enumerate() {
                    r.from[k] = r.target(r.keyframe, *p, &props);
                }
                r.started_at += Duration::from_millis((f.ms + f.hold) as u64);
                r.keyframe += 1;
                if r.keyframe >= g.keyframes.len() {
                    break;
                }
                if let Some(s) = g.keyframes[r.keyframe].emit {
                    late_signals.push(s);
                }
            }
            if r.keyframe >= g.keyframes.len() {
                for (k, p) in scene.pose.iter().enumerate() {
                    let a = &mut props[p.0 as usize];
                    a.x = if reduced_motion { a.target } else { r.from[k] };
                    a.v = 0.0;
                }
                gesture_ended = true;
            } else {
                let f = &g.keyframes[r.keyframe];
                let t = if f.ms == 0 { 1.0 } else { (now - r.started_at).as_secs_f32() * 1000.0 / f.ms as f32 };
                let progress = if r.still.is_some() { 1.0 } else { f.curve.apply(t) };
                let of = r.still.unwrap_or(r.keyframe);
                for (k, p) in scene.pose.iter().enumerate() {
                    let to = r.target(of, *p, &props);
                    let a = &mut props[p.0 as usize];
                    a.x = r.from[k] + (to - r.from[k]) * progress;
                    a.v = 0.0;
                }
            }
        }
        if gesture_ended {
            gesture = None;
        }

        lap!(7);
        // What is bound is computed again now that the springs have moved. Read
        // only before them, a sum kept in a property —a big `let`, where the
        // children of a layout fall— went one frame behind what the drawing
        // reads straight: a row that grows, and the one under it a frame late.
        // What it reads has seldom changed, and then it is only looked at. One
        // that did change asks for another round: whatever follows it, or is
        // decided by it, read the old one above.
        readers.look(2, &scene.behaviors, &mut facts, &mut props, &absent_behaviors);
        binds_walk.begin(&awake.binds, awake.made, &mut readers);
        let mut from = 0;
        while let Some(p) = binds_walk.next(from, &awake.binds, &mut readers) {
            from = p + 1;
            let k = awake.binds[p] as usize;
            if let Some(m) = meter.as_mut() {
                m.behavior(k);
            }
            let behavior = &scene.behaviors[k];
            if !readers.dirty[k] || sleepers.asleep(k) {
                continue;
            }
            if let Behavior::Bind { prop, to } = behavior {
                if in_gaps(&absent_behaviors, k) {
                    continue;
                }
                let v = follows.kept_or_value(readers.dirty[k], k, to, &props, &facts);
                if props[prop.0 as usize].x.to_bits() != v.to_bits() {
                    readers.touch(*prop);
                }
                if (props[prop.0 as usize].x - v).abs() > 1e-3 {
                    moved_by.push((*prop, "bound to what moved"));
                }
                props.set(prop.0 as usize, v);
            } else if let Behavior::Sort { keys, ord, pos } = behavior {
                if readers.dirty[k] && !in_gaps(&absent_behaviors, k) {
                    let mut moved = false;
                    run_sort(keys, ord, pos, props.some_mut(ord.iter().chain(pos).map(|p| p.0)), &facts, |p| {
                        readers.touch(p);
                        moved = true;
                    });
                    if moved {
                        alive = true;
                        if timing {
                            alive_by.push("a sort whose keys moved".to_owned());
                        }
                    }
                }
            } else if let Behavior::Places { places, lengths, start, at } = behavior {
                if readers.dirty[k] && !in_gaps(&absent_behaviors, k) {
                    let mut moved = false;
                    crate::scene::run_places(places, lengths, start, at, props.some_mut(at.iter().map(|p| p.0)), &facts, |p| {
                        readers.touch(p);
                        moved = true;
                    });
                    if moved {
                        alive = true;
                        if timing {
                            alive_by.push("a keyed list whose places or lengths moved".to_owned());
                        }
                    }
                }
            }
        }
        binds_walk.end(&mut readers);
        if let Some(m) = meter.as_mut() {
            m.pause();
        }
        // (And what one of these springs, not a rule, has just brought out.)
        for _ in 0..4 {
            if !parts_now!() {
                break;
            }
            parts_came = true;
            rebind(&scene.behaviors, &awake, &mut binds_walk, &mut readers, &mut follows, &mut props, &mut facts, &absent_behaviors, &sleepers);
        }
        // Its zones are looked at in the next one.
        alive |= parts_came;
        facts_at_binds.sync(&mut facts, None);
        if !sleepers.allowed {
            for (name, reply_to) in pending_queries.drain(..) {
                let _ = reply_to.send(query_answer(&scene, &facts, &texts, &props, name));
            }
        }
        lap!(8);
        // `stick: end` starts at its end: the first frame it is seen, when it is shown again, or
        // when it goes from nothing to scroll to something, the scroll is put there without travelling,
        // and for half a second after it keeps to it so: what is inside is still being measured (the
        // heights of its texts come in over a few frames), and the spring would travel all that way.
        for &k in &sticks {
            let Some(Behavior::Stick { scroll, until, pinned, shown }) = scene.behaviors.get(k) else { continue };
            let c = Ctx { props: &props, facts: &facts, seen: None };
            let (u, is_shown) = (until.eval(c).max(0.0), shown.eval(c) > 0.01);
            let (was_until, was_shown, settling) = stuck.get(&k).copied().unwrap_or((0.0, false, None));
            let mut is_pinned = facts.get(pinned.0 as usize).is_some_and(|v| *v > 0.5);
            // The scene sent it away from its end (`list.scroll: 0` in a rule): it is not stuck there
            // any more, as with the wheel. Otherwise the next thing inside to grow would take it back.
            let to = props[scroll.0 as usize].target;
            if is_pinned && is_shown && was_shown && to < u.min(was_until) - 2.0 && stuck_going.get(&k).is_some_and(|before| to < before - 2.0) {
                is_pinned = false;
                facts[pinned.0 as usize] = 0.0;
                let _ = to_logic.send(Event::Fact(scene.facts[pinned.0 as usize].0, 0.0));
            }
            let starts = is_pinned && is_shown && u > 0.5 && (!was_shown || was_until <= 0.5);
            let settling = if starts { Some(seen + Duration::from_millis(500)) } else { settling.filter(|t| seen < *t && is_pinned && is_shown) };
            stuck.insert(k, (u, is_shown, settling));
            if settling.is_some() && u > 0.5 {
                let p = &mut props[scroll.0 as usize];
                if p.x != u || p.target != u {
                    p.set(u);
                    readers.touch(*scroll);
                    alive = true;
                    if timing {
                        alive_by.push("a list that starts at its end".to_owned());
                    }
                }
            } else if is_pinned && is_shown && stuck_resting.contains(&k) && (u < was_until || (u > was_until && (unit_measured || u - was_until <= STICK_FOLLOWS_AT_ONCE))) {
                // At rest at its end, it grew a line or two (a reply streaming): there it goes in this frame. With
                // the spring, each line was ~35 frames of travel, and a reply that grows a line every few hundred
                // milliseconds kept the list moving the whole time (P15: ~28 rounds a second). Where it ends is the same.
                // And one that shrank is already drawn at its new end (the shift is kept within it): its spring
                // travelled ~30 frames down to it with nothing seen moving.
                let p = &mut props[scroll.0 as usize];
                if p.x != u || p.target != u {
                    p.set(u);
                    readers.touch(*scroll);
                    if timing {
                        alive_by.push("a list following its end".to_owned());
                    }
                }
            }
            let p = &props[scroll.0 as usize];
            stuck_going.insert(k, p.target);
            if is_pinned && p.at_rest() && (p.x - u).abs() < 0.5 {
                stuck_resting.insert(k);
            } else {
                stuck_resting.remove(&k);
            }
        }
        // `keep: visible`: with everything laid out for this frame, a list whose first child seen
        // moved (what is above it grew, shrank, came or went) moves its scroll as much, and what is
        // seen stays where it was. Then the first child seen is looked for again.
        if keep_what_is_seen(&scene, &mut props, &facts, &mut readers, &keeps, &mut kept) {
            alive = true;
            if timing {
                alive_by.push("a list keeping what is seen".to_owned());
            }
        }

        // A wheel, a jump or `keep: visible` may have crossed the whole margin since the first look:
        // the rows now in sight are measured and stamped before this same paint, whole. Where their
        // true height moves the list, what is seen is looked at again (a round or two).
        if scene.lazy.slots.iter().any(|s| s.row) {
            let _lap1 = crate::laps::lap(crate::laps::SECOND_LOOK);
            let mut came_in = false;
            let order_was = lazy_rt.generation;
            for _ in 0..8 {
                let c = Ctx { props: &props, facts: &facts, seen: None };
                if !(0..lazy_rt.slots.len()).any(|i| row_lacks(&scene, &lazy_rt, i, c, &texts)) {
                    break;
                }
                crate::laps::add(crate::laps::PASSES, 0.0);
                let resized = measure_rows!(false);
                if resized {
                    settle_lists(&scene, &lazy_rt, &[], &mut props, &facts, &mut readers, &keeps, &mut kept, &sticks, &stuck, &stuck_resting);
                }
                let before: Vec<bool> = lazy_rt.slots.iter().map(|s| s.block.is_some()).collect();
                let resources = resources!();
                let mut start_plugins = Vec::new();
                let late_look = crate::laps::lap(crate::laps::SYNC_LATE); let (changed, wake) = sync_slots!(&mut start_plugins, false, true, false, &[]); drop(late_look);
                // (Some are left for the next rounds.)
                alive |= wake.is_some();
                take_new!(resources, start_plugins, changed);
                came_in |= resized || changed;
                let came = rows_with_new(&scene, &lazy_rt, &before);
                if came.is_empty() {
                    break;
                }
                // Stamped with its piece, a row may be taller than it was thought: all of it falls in
                // place now, not a frame later.
                let moved = settle_lists(&scene, &lazy_rt, &came, &mut props, &facts, &mut readers, &keeps, &mut kept, &sticks, &stuck, &stuck_resting);
                if !moved {
                    break;
                }
            }
            let came = rows_with_new(&scene, &lazy_rt, &attached_before);
            if !came.is_empty() || !lazy_rt.unshaped.is_empty() {
                // Their texts were never shaped: done before this paint, or the first frame a row is
                // seen would be its boxes with no words.
                shape_texts_of_new_rows(
                    &scene, &mut lazy_rt, &came, &props, &facts, &texts, &mut letters, &mut draw, &rx, &mut held_back, filming, &mut letters_left,
                );
            }
            if came_in || !came.is_empty() {
                // Where they go in the drawing: the order worked out above did not have them.
                if lazy_rt.generation != order_was {
                    let c = Ctx { props: &props, facts: &facts, seen: None };
                    let zs_now: Vec<f32> = scene.zblocks.iter().map(|b| b.z.eval(c)).collect();
                    arrangement = lazy_rt.arrange(&scene, c);
                    z_memo = Some((zs_now, arrangement.clone()));
                }
                compose_memo = None;
                agent_index = None;
                alive = true;
            }
        }

        // The popups: open while their fact is true, where and how their expressions
        // say. If they change place or size while open, they are remade.
        popups.resize(scene.popups.len(), None);
        // What is drawn exists if it falls on some live surface, or on some open
        // popup. A closed surface does not contribute its own: that way all of its things are discarded when
        // composing and its next frame comes out empty, which is what makes it disappear.
        let open = |k: usize| scene.surfaces.get(k).and_then(|s| s.open.as_ref()).is_none_or(|e| e.is_true(Ctx { props: &props, facts: &facts, seen: None }));
        // The lock ones are not put up: they are engaged when their `open:` becomes
        // true and removed when it stops being so. When removing them, first what was
        // being painted on them is released and then them, like a popup.
        let want: Vec<(usize, bool)> = scene.surfaces.iter().enumerate().filter(|(_, s)| s.lock_screen).map(|(k, _)| (k, open(k))).collect();
        // The copies of a lock with `screens: each` are asked all together: every monitor gets
        // its own copy's face when the lock is engaged. Only once it is really asked: a scene
        // that starts locked asks before the Wayland side is ready, and it was taken as asked
        // —the lock never came—.
        let starting: Vec<(usize, ((u32, u32), (f32, f32), Screens))> = want
            .iter()
            .filter(|(k, wants)| *wants && !locks.contains(k))
            .map(|(k, _)| {
                let s = &scene.surfaces[*k];
                (*k, ((s.width, s.height), s.origin, s.screens.clone()))
            })
            .collect();
        if !starting.is_empty() && locks.is_empty() && crate::platform::lock_screen(starting.clone()) {
            locks.extend(starting.iter().map(|(k, _)| *k));
        }
        for (k, wants) in want {
            let was = locks.contains(&k);
            if !wants && was {
                locks.retain(|x| *x != k);
                sheets.retain(|l| !(l.view.surface == k && l.view.popup.is_none()));
                if locks.is_empty() {
                    let _ = crate::platform::lock_screen(Vec::new());
                }
                if let Some(g) = &gpu {
                    assign_pace(g, &mut sheets, size, op.no_vsync);
                }
                if let Some(h) = scene.facts.iter().position(|(n, _)| *n == "lock.held") {
                    facts[h] = 0.0;
                }
            }
        }
        let open = |k: usize| scene.surfaces.get(k).and_then(|s| s.open.as_ref()).is_none_or(|e| e.is_true(Ctx { props: &props, facts: &facts, seen: None }));
        draw.views.clear();
        draw.views.extend(sheets.iter().filter(|l| open(l.view.surface)).map(|l| l.view.bounds()));
        // The pilot light, on each of the scene's surfaces shown (not its popups, which come and
        // go over a surface that has it). What it covers changes the drawing: it is made again.
        let pilot = capturing_now.iter().any(|on| *on).then(|| {
            let mut places: Vec<([f32; 4], f32)> = Vec::new();
            for l in sheets.iter().filter(|l| l.view.popup.is_none() && open(l.view.surface)) {
                let place = (l.view.bounds(), l.zoom);
                if !places.contains(&place) {
                    places.push(place);
                }
            }
            crate::gpu::Pilot { on: capturing_now, places }
        });
        if pilot != draw.pilot {
            draw.pilot = pilot;
            compose_memo = None;
        }
        // What each popup wants now: open (and where) or not. One out of another (`parent:`)
        // only while that one is open; the parent is always written above it.
        let mut wants_all: Vec<Option<[i32; 4]>> = Vec::with_capacity(scene.popups.len());
        for em in scene.popups.iter() {
            let c = Ctx { props: &props, facts: &facts, seen: None };
            let parent_open = em.parent.is_none_or(|p| wants_all.get(p).is_some_and(Option::is_some));
            wants_all.push((facts[em.open.0 as usize] > 0.5 && !sheets.is_empty() && parent_open).then(|| {
                [em.at.0.eval(c).round() as i32, em.at.1.eval(c).round() as i32, em.size.0.eval(c).round().max(1.0) as i32, em.size.1.eval(c).round().max(1.0) as i32]
            }));
        }
        // Closed from the innermost out (a popup's children go before it), opened from the outermost in.
        for k in (0..scene.popups.len()).rev() {
            if wants_all[k] != popups[k] && popups[k].is_some() {
                sheets.retain(|l| l.view.popup != Some(k));
                crate::platform::popup(k, None);
                if let Some(g) = &gpu {
                    assign_pace(g, &mut sheets, size, op.no_vsync);
                }
                popups[k] = None;
            }
        }
        for (k, em) in scene.popups.iter().enumerate() {
            if let (Some(g), None) = (wants_all[k], popups[k]) {
                {
                    let mut kb = crate::platform::KEYBOARD_POPUPS.lock().unwrap();
                    kb.retain(|p| *p != k);
                    if em.keyboard {
                        kb.push(k);
                    }
                    let mut parents = crate::platform::POPUP_PARENTS.lock().unwrap();
                    parents.retain(|(c, _)| *c != k);
                    if let Some(p) = em.parent {
                        parents.push((k, p));
                    }
                }
                crate::platform::popup(k, Some((g, em.origin)));
                popups[k] = Some(g);
            }
            if let Some(g) = popups[k] {
                draw.views.push([em.origin.0, em.origin.1, em.origin.0 + g[2] as f32, em.origin.1 + g[3] as f32]);
            }
        }

        // The language changed (`locale`): the declared texts that still say one of their
        // versions say the new one. One the logic has written something else into is its own.
        if let Some(l) = scene.locale {
            let now = facts[l.0 as usize].round().max(0.0) as usize;
            if shown_locale != Some(now) {
                for (t, versions) in &scene.text_versions {
                    let k = t.0 as usize;
                    let Some(v) = versions.get(now) else { continue };
                    if texts.get(k).is_some_and(|x| versions.contains(x)) && texts[k] != *v {
                        texts[k] = v.clone();
                        let _ = to_logic.send(Event::Text(scene.texts[k].0, v.clone()));
                    }
                }
                shown_locale = Some(now);
            }
        }

        // Every text is written by now (the logic, an effect, a field, the compositor's slots).
        if emptied_said != texts.said {
            emptied_said = texts.said;
            letters.forget_emptied(&texts);
        }

        if profiling {
            let n = crate::clock::now();
            lap!(9);
            { let d = (n - prof_t).as_secs_f64() * 1000.0; prof[1] += d; sec[1] += d; }
            prof_t = n;
            let c = thread_cpu_ms();
            prof_cpu[1] += c - prof_c;
            prof_c = c;
        }
        // ── 3. paint ────────────────────────────────────────────
        let blocked = logic_blocked.load(Ordering::Relaxed);
        let c = Ctx { props: &props, facts: &facts, seen: None };
        // Text and images are painted at the scale of the finest sheet; the
        // others see them reduced, which shows much less than enlarged. Below 1 too
        // (a window zoomed out, `zoom: 0.9`): made at 1 and shrunk, a letter's thin
        // stems fell between the screen's pixels and the firmed-up edges let them go
        // (the «I» of «Italiano» came and went with where the word was).
        let finest = sheets.iter().map(|l| l.scale).reduce(f32::max).unwrap_or(1.0).max(0.25);
        if atlas_stale || (finest - letters.scale()).abs() > 0.001 {
            letters.set_sheets(&scene.images, &crate::text::sheet_images(&scene));
            letters.reset_boxed(finest, &scene.images, &scene.fonts, &crate::text::boxed_images(&scene));
            atlas_stale = false;
        }
        // It is composed even if there is nowhere to paint yet: that way the workshop gets on with
        // the texts and the images while the GPU and the windows start up.
        // The text cursor blinks: half a second on, half off, and always on right
        // after typing. Between blinks there is no need to paint.
        let view = editing.as_ref().map(|e| {
            let t = (now - last_key).as_secs_f32();
            appointments.push(now + Duration::from_secs_f32(0.53 - t % 0.53 + 0.001));
            crate::gpu::FieldView {
                text: e.field,
                cursor: e.cursor,
                anchor: e.anchor,
                visible: (t % 1.06) < 0.53,
                preedit: e.preedit.as_ref().map(|(p, at)| (std::sync::Arc::from(p.as_str()), at.map_or(p.len(), |c| c.0))),
            }
        });
        if let Some((_, _, _, when)) = &repeat {
            appointments.push(*when);
        }
        wakes.mark(&appointments, "a layer, the text cursor, a key held");
        let mut to_paint: &[Instr] = if warning.is_some() { &with_warning } else { &scene.instrs };
        draw.set_attached_edges(scene.surface().anchor.attached_edges());
        let reading = crate::clock::now();
        draw.skip = hidden_ranges.iter().chain(&lazy_rt.detached_instrs).cloned().collect();
        // A selection whose text was not painted last frame (closed, gone) is forgotten.
        if selection.as_ref().is_some_and(|s| !draw.selectable.iter().any(|t| t.at == s.at)) {
            selection = None;
        }
        draw.selected = selection.as_ref().map(|s| (s.at, s.anchor, s.cursor));
        // Which zone is on top of which stays for `describe`, after the list is made.
        let zone_rank = arrangement.as_ref().filter(|_| draw.collect_texts).map(|a| a.zone_rank.clone());
        draw.order = arrangement.take().map(|a| a.order);
        draw.clock = t_total;
        draw.reduced_motion = reduced_motion;
        if draw.signal_times.len() != scene.signals.len() {
            draw.signal_times = vec![-1.0; scene.signals.len()];
        }
        if profiling {
            let n = crate::clock::now();
            { let d = (n - prof_t).as_secs_f64() * 1000.0; prof[2] += d; sec[2] += d; }
            prof_t = n;
            let c = thread_cpu_ms();
            prof_cpu[2] += c - prof_c;
            prof_c = c;
        }
        if nest.is_some() {
            // What the windows drew, to the card; and where each one is in it.
            if let Some(g) = gpu.as_mut() {
                #[cfg(target_os = "linux")]
                if !nest_gpu_told {
                    nest_gpu_told = true;
                    if let (Some(send), Some((device, formats))) = (&nest, g.dmabuf_formats()) {
                        println!("windows · programs can hand over their frames on the card: {} layouts", formats.len());
                        send(ToNest::Gpu { device, formats });
                    }
                }
                let mut released: Vec<u64> = Vec::new();
                let mut copied_any = false;
                let mut again = true;
                while again {
                    again = false;
                    'windows: for w in nest_windows.iter_mut() {
                        for p in w.pieces.iter_mut() {
                            if p.uploaded {
                                continue;
                            }
                            p.uploaded = true;
                            let grew = if let Some(buffer) = p.buffer {
                                #[cfg(target_os = "linux")]
                                {
                                    let fresh = p.fresh.take();
                                    let was_fresh = fresh.is_some();
                                    match g.copy_dmabuf(p.layer, p.px, buffer, fresh) {
                                        Ok(grew) => {
                                            if was_fresh {
                                                released.push(buffer);
                                            }
                                            copied_any = true;
                                            grew
                                        }
                                        Err(e) => {
                                            eprintln!("windows · a frame on the card could not be read: {e}");
                                            if was_fresh {
                                                released.push(buffer);
                                            }
                                            false
                                        }
                                    }
                                }
                                #[cfg(not(target_os = "linux"))]
                                {
                                    let _ = buffer;
                                    false
                                }
                            } else if !p.pixels.is_empty() {
                                g.upload_window(p.layer, p.px, &p.pixels)
                            } else {
                                false
                            };
                            if grew {
                                // The texture grew and the others' images were lost with it.
                                again = true;
                                break 'windows;
                            }
                        }
                    }
                    if again {
                        for p in nest_windows.iter_mut().flat_map(|w| w.pieces.iter_mut()) {
                            p.uploaded = false;
                        }
                    }
                }
                // The programs' buffers go back once the card has copied them:
                // that is waited for after painting, when it is long done.
                nest_copied.0.extend(released);
                nest_copied.1 |= copied_any;
                let (dw, dh) = g.windows_dims();
                draw.window_tex = nest_windows
                    .iter()
                    .map(|w| {
                        let pieces: Vec<(u32, [f32; 4], [f32; 4], bool)> = w
                            .pieces
                            .iter()
                            .filter(|p| p.buffer.is_some() || !p.pixels.is_empty())
                            .map(|p| {
                                // Its pixels (the part it shows) into its size, in the window's units.
                                let (pw, ph) = (p.size.0 as f32, p.size.1 as f32);
                                let s = p.src;
                                // `src` is x, y, width, height; the shader reads two corners. They differ
                                // when a viewport's source does not start at 0,0.
                                (p.layer, [s[0] / dw as f32, s[1] / dh as f32, (s[0] + s[2]) / dw as f32, (s[1] + s[3]) / dh as f32], [p.at.0 as f32, p.at.1 as f32, pw, ph], p.opaque)
                            })
                            .collect();
                        (!pieces.is_empty()).then(|| {
                            let g = w.geometry;
                            crate::gpu::WindowTex { geometry: [g[0] as f32, g[1] as f32, g[2] as f32, g[3] as f32], pieces, dims: (dw as f32, dh as f32) }
                        })
                    })
                    .collect();
                // Which program's buffer each piece is: only for a platform that may show one itself.
                draw.window_buffers.clear();
                if sheets.iter().any(|l| l.wants_sole()) {
                    draw.window_buffers.extend(nest_windows.iter().flat_map(|w| w.pieces.iter()).map(|p| crate::gpu::WindowBuffer { layer: p.layer, buffer: p.buffer, px: p.px, src: p.src }));
                }
            }
            if let Some(send) = &nest {
                // The size each window is told to have: only when it changes.
                // (Only the windows' own instructions; and not those of the
                // copies for monitors that are not there.)
                let found = &window_instrs.look(to_paint, warning.is_some(), &lazy_rt).windows;
                // Not inside a hidden group either (`show:` false —the copy of
                // another monitor—): it asked for another size too, and the
                // window was told two sizes over and over (Discord, black).
                for i in found.iter().filter(|k| !in_gaps(&absent, **k) && !draw.hidden.get(**k).copied().unwrap_or(false)).map(|k| &to_paint[*k]) {
                    let Instr::Window { slot, ask, alpha, maximized, .. } = i else { continue };
                    // Only where it is shown: with a copy of the scene per monitor,
                    // the copies where it is not would ask it for another size.
                    if alpha.eval(c) <= 0.001 {
                        continue;
                    }
                    // Maximized or not, as the scene says: only when it changes. (Said before its
                    // size, so the program has both in one configure where it can.)
                    if let (Some(m), Some(w)) = (maximized, nest_windows.get_mut(*slot)) {
                        let yes = m.eval(c) > 0.5;
                        if w.maximized != Some(yes) {
                            w.maximized = Some(yes);
                            send(ToNest::Maximized(*slot, yes));
                        }
                    }
                    // `ask: 0, 0`: the size it chooses (a dialog of its own size);
                    // `ask: -1, -1`: nothing, a picture of it (a dock's preview) that
                    // must not ask it for another size than the copy that lays it out.
                    let (aw, ah) = (ask.0.eval(c), ask.1.eval(c));
                    if aw < 0.0 || ah < 0.0 {
                        continue;
                    }
                    let wanted = (aw.round() as i32, ah.round() as i32);
                    if let Some(w) = nest_windows.get_mut(*slot) {
                        if w.ask != Some(wanted) {
                            w.ask = Some(wanted);
                            send(ToNest::Configure { slot: *slot, w: wanted.0, h: wanted.1 });
                        }
                    }
                }
                // And the monitor they believe they are on is the scene's surface.
                let own = (size.0 as i32, (size.1 - if op.hud { crate::gpu::HUD_HEIGHT } else { 0.0 }) as i32);
                if own != nest_size {
                    nest_size = own;
                    send(ToNest::Size(own.0, own.1));
                }
            }
        }
        if profiling {
            let n = crate::clock::now();
            { let d = (n - prof_t).as_secs_f64() * 1000.0; prof[7] += d; sec[7] += d; }
            prof_t = n;
            let c = thread_cpu_ms();
            prof_cpu[7] += c - prof_c;
            prof_c = c;
        }
        lap!(15);
        // Nothing the scene reads has changed —only a window drew something new
        // in its box, which is a texture and not the list—: the list is the one
        // already made, and already on the card. A browser at 165 frames a second
        // made it again every time for nothing.
        //
        // And of the facts and properties, only the ones the drawing read when
        // it was made: what it did not read cannot change it. The mouse going
        // over a desktop that draws nothing of it —no dock under it, nothing
        // carried— made the whole list again at the monitor's pace, to get the
        // same list.
        // A reader listening, and something changed since it was last told: the words
        // on screen are gathered in this round's drawing (`describe` needs them), at most
        // every `READER_EVERY`. With none listening, this is all it costs.
        let reader_on = screen_readers.listening();
        if reader_on && reader_dirty && crate::clock::now() >= reader_next {
            draw.collect_texts = true;
        }
        // `--layout`: the words as painted, every round, for the report at the end.
        if crate::layout::on() {
            draw.collect_texts = true;
        }
        // `--film … --describe FILE`: what each frame holds, the last one kept.
        if crate::platform::film::on() && crate::agent::describing_to().is_some() {
            draw.collect_texts = true;
        }
        // What the workshop delivered since the last composing: only the stretches kept that
        // asked for it are put together again (a text laid out while a reply streams made
        // the whole scene again, every stretch of it, at every line).
        draw.forget_kept_for(letters.take_arrived());
        let term_versions = crate::terminal::versions(&draw.terminals);
        // The properties written since the drawing was last put together: of what it read, only
        // those can have changed (`memo_pend`, gathered until it is put together again).
        props.take_written(LOOK_COMPOSE_MEMO, &mut memo_take);
        // (And of the facts.)
        facts.take_written(FLOOK_COMPOSE_MEMO, &mut memo_facts);
        memo_fact_pend.extend_from_slice(&memo_facts);
        if memo_fact_pend.len() > 4096 {
            memo_fact_pend.sort_unstable();
            memo_fact_pend.dedup();
        }
        // And the stretches of the drawing (`DrawList::compose`): gathered until it is put together.
        props.take_written(LOOK_DRAW, &mut draw_take);
        draw.written.extend_from_slice(&draw_take);
        facts.take_written(FLOOK_DRAW, &mut draw_take);
        draw.written_facts.extend_from_slice(&draw_take);
        // (`input.idle` is written in every round, also in those that do not put the drawing together.)
        if draw.written_facts.len() > facts.len() + 64 {
            draw.written_facts.sort_unstable();
            draw.written_facts.dedup();
        }
        draw.check_written = check_dirty;
        let c = Ctx { props: &props, facts: &facts, seen: None };
        if memo_marked.len() != props.len() {
            memo_marked = vec![false; props.len()];
            memo_pend.clear();
        }
        for &k in &memo_take {
            if !std::mem::replace(&mut memo_marked[k as usize], true) {
                memo_pend.push(k);
            }
        }
        let props_hold = |m: &ComposeMemo| memo_pend.iter().all(|&k| m.seen.read_prop(k as usize) != Some(true) || m.props[k as usize] == (props[k as usize].x, props[k as usize].v));
        #[allow(clippy::float_cmp)]
        let facts_hold = |m: &ComposeMemo| memo_fact_pend.iter().all(|&k| m.seen.read_fact(k as usize) != Some(true) || m.facts[k as usize] == facts[k as usize]);
        if check_dirty
            && let Some(m) = compose_memo.as_ref().filter(|m| m.props.len() == props.len() && m.facts.len() == facts.len())
        {
            if m.seen.facts().all(|k| m.facts[k] == facts[k]) != facts_hold(m) {
                eprintln!("check dirty · whether the drawing's facts hold: by what was written {}, by all of them {}", facts_hold(m), !facts_hold(m));
            }
            let full = m.seen.props().all(|k| m.props[k] == (props[k].x, props[k].v));
            if full != props_hold(m) {
                eprintln!("check dirty · whether the drawing's properties hold: by what was written {}, by all of them {full}", !full);
            }
        }
        clock_fed.update(&scene, &readers, lazy_rt.generation);
        // (Both taken: what arrived is in the drawing put together now.)
        let delivered = letters.take_delivered();
        let same_scene = !delivered
            && !sleepers.owed(now)
            && !draw.timed
            && !draw.particles_alive
            && draw.wake_at.is_none()
            && !draw.collect_texts
            && warning.is_none()
            && compose_memo.as_ref().is_some_and(|m: &ComposeMemo| {
                m.size == size
                    && m.view == view
                    && m.views == draw.views
                    && (m.said == texts.said || m.texts == *texts)
                    && m.window_tex == draw.window_tex
                    && m.terms == term_versions
                    && m.skip == draw.skip
                    && m.order == draw.order
                    && m.selected == draw.selected
                    && m.signal_times == draw.signal_times
                    && m.facts.len() == facts.len()
                    && m.props.len() == props.len()
                    && facts_hold(m)
                    && props_hold(m)
            });
        let mut measured_in_frame = false;
        let mut meter_drew = false;
        lap!(16);
        if !same_scene {
            // Something changed: the reader is told, now if its words are gathered, or soon.
            if reader_on && !draw.collect_texts {
                reader_dirty = true;
            }
            compose_seen.watch_clock(scene.clock.map(|p| p.0), &clock_fed.lets);
            compose_seen.reset(facts.len(), props.len());
            draw.screen_edges = sheets.iter().any(|s| s.open) && sheets.iter().filter(|s| s.open).all(|s| covers_its_monitor(&scene, &s.view));
            draw.track_written = true;
            letters.need_anew();
            draw.texts_said = Some(texts.said);
            // (The meter: the instructions of each unit worked on, and how long it took.)
            let meter_t = meter.as_ref().map(|m| {
                draw.cost_owner = Some(m.instrs.clone());
                draw.cost_made.resize(m.owners(), 0);
                Instant::now()
            });
            draw.compose(to_paint, Ctx { seen: Some(&compose_seen), ..c }, &texts, &mut letters, view.clone(), size, op.hud);
            if let (Some(m), Some(t)) = (meter.as_mut(), meter_t) {
                m.composed(&mut draw.cost_made, t.elapsed().as_nanos() as u64);
                meter_drew = true;
            }
            draw.cost_owner = None;
            if !draw.clock_readers.is_empty() {
                clock_debug_said(&scene, to_paint, &draw.clock_readers);
            }
            // A text's box is never a frame behind its text (T12). A text that changed shows its
            // new layout in the composing that measures it, and the boxes around it were worked
            // out with the old measure: they are worked out again now and the drawing put together
            // again, before it is painted. And a text whose box depends on it that had nothing yet
            // to show (a new row's) is waited for a moment —the workshop lays out a line in well
            // under a millisecond—, so the row does not come out squashed and empty first.
            let mut workshop_came = false;
            // (In a film, any: each frame has the same words however long the workshop takes.)
            if draw.measure_waiting || filming && letters.lacks_some() {
                workshop_came = wait_for_letters(&mut letters, &rx, &mut held_back, filming, &mut MEASURE_PATIENCE.min(letters_left));
                letters.take_delivered();
                if workshop_came {
                    draw.forget_kept_for(letters.take_arrived());
                }
            }
            for _ in 0..2 {
                let measured = take_measurements(&draw.measurements, &mut props);
                if !measured && !workshop_came {
                    break;
                }
                workshop_came = false;
                if measured {
                    measured_in_frame = true;
                    rebind(&scene.behaviors, &awake, &mut binds_walk, &mut readers, &mut follows, &mut props, &mut facts, &absent_behaviors, &sleepers);
                    // (What is there by the size of a text: its «more», when it is too long.)
                    to_paint = &[];
                    if parts_now!() {
                        alive = true;
                        rebind(&scene.behaviors, &awake, &mut binds_walk, &mut readers, &mut follows, &mut props, &mut facts, &absent_behaviors, &sleepers);
                        draw.order = arrangement.take().map(|a| a.order);
                        draw.skip = hidden_ranges.iter().chain(&lazy_rt.detached_instrs).cloned().collect();
                    }
                    to_paint = if warning.is_some() { &with_warning } else { &scene.instrs };
                }
                compose_seen.watch_clock(scene.clock.map(|p| p.0), &clock_fed.lets);
                compose_seen.reset(facts.len(), props.len());
                props.take_written(LOOK_DRAW, &mut draw_take);
                draw.written.extend_from_slice(&draw_take);
                facts.take_written(FLOOK_DRAW, &mut draw_take);
                draw.written_facts.extend_from_slice(&draw_take);
                draw.track_written = true;
                draw.texts_said = Some(texts.said);
                let meter_t = meter.as_ref().map(|m| {
                    draw.cost_owner = Some(m.instrs.clone());
                    draw.cost_made.resize(m.owners(), 0);
                    Instant::now()
                });
                draw.compose(to_paint, Ctx { props: &props, facts: &facts, seen: Some(&compose_seen) }, &texts, &mut letters, view.clone(), size, op.hud);
                if let (Some(m), Some(t)) = (meter.as_mut(), meter_t) {
                    m.composed(&mut draw.cost_made, t.elapsed().as_nanos() as u64);
                }
                draw.cost_owner = None;
            }
            // The drawing reads other properties than when the blinks and waves asleep were
            // worked out: worked out again, and one that something has come to see is woken —it
            // moves what it moves now, what reads that follows—, and the drawing put together
            // again, so that it is never shown a round behind.
            sleepers.patch(&scene.behaviors, &lazy_rt);
            if sleepers.late || sleepers.seen_for.as_ref().is_none_or(|w| !compose_seen.same_props(w)) {
                let woken = sleepers.look(&scene, &awake, &mut onlookers, &compose_seen, &blinks, now, &mut lazy_rt);
                if !woken.is_empty() {
                    sleepers.woken += woken.len() as u32;
                    // The binds woken, worked out in their order once the blinks and waves have moved.
                    let mut woken_binds = vec![0u64; scene.behaviors.len().div_ceil(64)];
                    for &k in &woken {
                        let b = &scene.behaviors[k];
                        if matches!(b, Behavior::Bind { .. }) {
                            woken_binds[k >> 6] |= 1 << (k & 63);
                            continue;
                        }
                        if let Behavior::Blink { prop, .. } | Behavior::Wave { prop, .. } = b {
                            readers.touch(*prop);
                        }
                        // A blink steps (unless it kept its appointment earlier in this round), and
                        // then writes what it moves as it stands: asleep, it wrote nothing (an eye
                        // that fell asleep half closed opened again only in its appointments).
                        if matches!(b, Behavior::Blink { .. }) && !sleepers.due_now(k) {
                            blink_or_wave(b, k, &mut props, &facts, &mut blinks, &mut rng, now, dt, t_total, reduced_motion, &from_a_gesture, &mut moved_by, &mut blink_wakes, true, false);
                        }
                        let step = matches!(b, Behavior::Wave { .. });
                        blink_or_wave(b, k, &mut props, &facts, &mut blinks, &mut rng, now, dt, t_total, reduced_motion, &from_a_gesture, &mut moved_by, &mut blink_wakes, step, true);
                    }
                    for &k in &awake.binds {
                        let k = k as usize;
                        if woken_binds[k >> 6] >> (k & 63) & 1 == 0 {
                            continue;
                        }
                        if let Behavior::Bind { prop, to } = &scene.behaviors[k] {
                            let v = follows.kept_or_value(true, k, to, &props, &facts);
                            if props[prop.0 as usize].x.to_bits() != v.to_bits() {
                                readers.touch(*prop);
                            }
                            props.set(prop.0 as usize, v);
                        }
                    }
                    rebind(&scene.behaviors, &awake, &mut binds_walk, &mut readers, &mut follows, &mut props, &mut facts, &absent_behaviors, &sleepers);
                    compose_seen.watch_clock(scene.clock.map(|p| p.0), &clock_fed.lets);
                    compose_seen.reset(facts.len(), props.len());
                    props.take_written(LOOK_DRAW, &mut draw_take);
                    draw.written.extend_from_slice(&draw_take);
                    facts.take_written(FLOOK_DRAW, &mut draw_take);
                    draw.written_facts.extend_from_slice(&draw_take);
                    draw.track_written = true;
                    draw.texts_said = Some(texts.said);
                    draw.compose(to_paint, Ctx { props: &props, facts: &facts, seen: Some(&compose_seen) }, &texts, &mut letters, view.clone(), size, op.hud);
                }
            }
            let c = Ctx { props: &props, facts: &facts, seen: None };
            if crate::layout::on() {
                crate::layout::texts(&draw.texts_seen, sheets.iter().filter(|s| s.open).map(|s| (s.view.bounds(), covers_its_monitor(&scene, &s.view))).collect());
            }
            lap!(17);
            stretches_copied += draw.copied.0 as u64;
            stretches_made += draw.copied.1 as u64;
            // The input method is told which field is being written in and where its
            // cursor is on its surface, so that its window opens beside it.
            let live_caret = crate::html::input::ime_caret(&crate::html::live_placed(&draw.links));
            let ime = live_caret.map(|c| {
                // A live document's field: where its cursor is, in the system's measure; its text stays with it.
                let (origin, z) = sheets.iter().filter(|s| s.open).map(|s| (s.view.bounds(), s.zoom)).find(|(b, _)| c[0] >= b[0] && c[0] <= b[2] && c[1] >= b[1] && c[1] <= b[3]).map_or(((0.0, 0.0), 1.0), |(b, z)| ((b[0], b[1]), z));
                crate::platform::ImeField {
                    caret: [((c[0] - origin.0) * z).round() as i32, ((c[1] - origin.1) * z).round() as i32, (c[2] * z).round().max(1.0) as i32, (c[3] * z).round().max(1.0) as i32],
                    around: None,
                    secret: false,
                }
            }).or_else(|| editing.as_ref().and_then(|e| {
                let f = draw.fields.iter().find(|f| f.text == e.field && !f.passive)?;
                let c = f.caret?;
                let (origin, z) = sheets.iter().filter(|s| s.open).map(|s| (s.view.bounds(), s.zoom)).find(|(b, _)| c[0] >= b[0] && c[0] <= b[2] && c[1] >= b[1] && c[1] <= b[3]).map_or(((0.0, 0.0), 1.0), |(b, z)| ((b[0], b[1]), z));
                // In the system's measure: with a zoom, that many times further and bigger.
                Some(crate::platform::ImeField {
                    caret: [((c[0] - origin.0) * z).round() as i32, ((c[1] - origin.1) * z).round() as i32, (c[2] * z).round().max(1.0) as i32, (c[3] * z).round().max(1.0) as i32],
                    around: (!f.secret).then(|| (texts[e.field].clone(), e.cursor.min(texts[e.field].len()), e.anchor.min(texts[e.field].len()))),
                    secret: f.secret,
                })
            }));
            if ime != ime_told {
                crate::platform::ime_field(ime.clone());
                ime_told = ime;
            }
            if check_shortcuts && lazy_rt.hides_what_shows(Ctx { props: &props, facts: &facts, seen: None }) {
                eprintln!("check  · something an instance hides is to be seen and is not there");
            }
            // With stretches copied: put together whole again, and compared.
            if check_shortcuts && draw.copied.0 > 0 {
                compose_seen.watch_clock(scene.clock.map(|p| p.0), &clock_fed.lets);
                compose_seen.reset(facts.len(), props.len());
                if let Some(diff) = draw.check_copy(|d| d.compose(to_paint, Ctx { seen: Some(&compose_seen), ..c }, &texts, &mut letters, view.clone(), size, op.hud)) {
                    eprintln!("check  · stretches copied from the frame before are not what putting it together gives: {diff}");
                }
            }
            let composed_at = crate::clock::now();
            if timing {
                let d = (composed_at - reading).as_secs_f64() * 1000.0;
                if d > 20.0 {
                    println!("timing · putting the drawing together took {d:.1} ms");
                }
            }
            if draw.collect_texts {
                let gone = |at: usize| draw.hidden.get(at).copied().unwrap_or(false) || absent.iter().any(|r| r.contains(&at));
                // The zones as they are now (only what changed since the round's start is
                // worked out again), and the scene's lookups: a scene of ten thousand zones
                // took a quarter of a second here, on the thread that paints, at every look.
                zone_memo.update(&scene, &mut facts, &mut props, (&draw.hidden, draw.hidden_version), &absent, check_shortcuts);
                let c = Ctx { props: &props, facts: &facts, seen: None };
                let index = agent_index.get_or_insert_with(|| crate::agent::Index::new(&scene));
                // The html documents drawn: their elements, where the scene shows them.
                let documents: Vec<crate::agent::SeenDoc> = draw.documents_seen.iter().map(crate::html::seen_document).collect();
                let sight = crate::agent::Sight {
                    shown: sheets.iter().filter(|s| s.open).map(|s| crate::agent::Shown { surface: s.view.surface, popup: s.view.popup, bounds: s.view.bounds(), scale: s.scale }).collect(),
                    texts_seen: &draw.texts_seen,
                    documents: &documents,
                    gone: &gone,
                    rank: zone_rank.as_ref().map(|r| r.as_slice()),
                    zones: Some((&zone_memo.live, &zone_memo.bounds)),
                    index: Some(index),
                    person: false,
                };
                let parts = crate::agent::describe(&scene, c, &texts, &sight);
                if let Some(to) = crate::agent::describing_to().filter(|_| crate::platform::film::on()) {
                    let _ = std::fs::write(to, crate::agent::to_json(&parts));
                }
                if check_shortcuts {
                    let alone = crate::agent::Sight { zones: None, index: None, shown: sight.shown.clone(), ..sight };
                    let (a, b) = (crate::agent::to_json(&crate::agent::describe(&scene, c, &texts, &alone)), crate::agent::to_json(&parts));
                    if a != b {
                        eprintln!("check  · an agent's look with the render's zones is not the look worked out whole:\n{a}\n{b}");
                    }
                }
                if std::env::var_os("PLEAMAR_DEBUG_DESCRIBE").is_some() {
                    let there = scene.zones.iter().filter(|z| !gone(z.at)).count();
                    let active = scene.zones.iter().filter(|z| !gone(z.at) && z.active.is_true(c)).count();
                    eprintln!("describe · {} zones, {there} there, {active} active · {} texts seen · shown {:?}", scene.zones.len(), draw.texts_seen.len(), sight.shown.iter().map(|s| (s.surface, s.bounds)).collect::<Vec<_>>());
                    for z in scene.zones.iter().filter(|z| !gone(z.at) && z.active.is_true(c)).take(12) {
                        eprintln!("describe ·   {} {:?}", z.id, z.bounds(c));
                    }
                }
                // By the name it was written with: `hit`, not each copy's `hit#r3`.
                for name in crate::agent::unnamed(&parts) {
                    let written = name.split('#').next().unwrap_or(name);
                    if unnamed_said.insert(written) {
                        eprintln!("agent  · '{written}' can be pressed, but nothing says what it is: give it a `label:`");
                    }
                }
                for (json, reply_to) in describing.drain(..) {
                    let _ = reply_to.send(if json { crate::agent::to_json(&parts) } else { crate::agent::to_text(&parts) });
                }
                // The person's reader: the same look, for them (`a11y.rs`).
                if reader_on {
                    let person = crate::agent::Sight { person: true, shown: sight.shown.clone(), ..sight };
                    let open: Vec<u32> = sheets.iter().filter(|s| s.open).map(|s| s.id).collect();
                    for part in crate::agent::describe(&scene, c, &texts, &person) {
                        // The field being written in, if it is on this surface: where the reader's attention is.
                        let focus = editing.as_ref().and_then(|e| {
                            part.nodes.iter().filter(|n| n.role == crate::agent::Role::Field).find(|n| crate::agent::field_of(&scene, &scene.zones[n.zone]).is_some_and(|f| f.0 == e.field)).map(|n| crate::a11y::node_of_zone(n.zone))
                        });
                        if let Some(id) = open.get(part.shown) {
                            // In the surface's logical pixels, as the compositor places it.
                            screen_readers.send(*id, &part, focus, 1.0);
                        }
                    }
                    reader_dirty = false;
                    reader_next = crate::clock::now() + READER_EVERY;
                }
                draw.collect_texts = false;
                draw.texts_seen.clear();
                draw.documents_seen.clear();
                let took = crate::clock::since(composed_at).as_secs_f64() * 1000.0;
                if timing && took > 5.0 {
                    println!("timing · telling an agent what the window shows took {took:.1} ms");
                }
            }
            // Written over the last one: a round composed is not a round of allocations.
            lap!(18);
            let m = compose_memo.get_or_insert_with(|| ComposeMemo {
                size,
                view: view.clone(),
                views: Vec::new(),
                facts: Vec::new(),
                texts: Vec::new(),
                said: 0,
                window_tex: Vec::new(),
                terms: Vec::new(),
                props: Vec::new(),
                seen: Default::default(),
                skip: Vec::new(),
                order: None,
                selected: None,
                signal_times: Vec::new(),
            });
            m.size = size;
            m.view = view;
            m.views.clone_from(&draw.views);
            facts.take_written(FLOOK_COMPOSE_MEMO, &mut memo_facts);
            if m.facts.len() == facts.len() {
                for &k in memo_fact_pend.iter().chain(&memo_facts) {
                    m.facts[k as usize] = facts[k as usize];
                }
            } else {
                m.facts.clear();
                m.facts.extend_from_slice(&facts);
            }
            memo_fact_pend.clear();
            let said_was = std::mem::replace(&mut m.said, texts.said);
            if said_was == texts.said && m.texts.len() == texts.len() {
                // (None written since.)
            } else if m.texts.len() == texts.len() {
                for (a, b) in m.texts.iter_mut().zip(texts.iter()) {
                    if a != b {
                        a.clone_from(b);
                    }
                }
            } else {
                m.texts.clone_from(&texts);
            }
            m.window_tex.clone_from(&draw.window_tex);
            m.terms = term_versions;
            // Only what was written since it was last brought up to date (all of them for a new scene).
            props.take_written(LOOK_COMPOSE_MEMO, &mut memo_take);
            if m.props.len() != props.len() || memo_marked.len() != props.len() {
                m.props.clear();
                m.props.extend(props.iter().map(|a| (a.x, a.v)));
            } else {
                for &k in memo_pend.iter().chain(&memo_take) {
                    m.props[k as usize] = (props[k as usize].x, props[k as usize].v);
                }
            }
            for &k in &memo_pend {
                if let Some(x) = memo_marked.get_mut(k as usize) {
                    *x = false;
                }
            }
            memo_pend.clear();
            m.seen.clone_from(&compose_seen);
            m.skip.clone_from(&draw.skip);
            m.order.clone_from(&draw.order);
            m.selected = draw.selected;
            m.signal_times.clone_from(&draw.signal_times);
            lap!(19);
        }
        // (Again: a measure taken in the composing may have moved what they read.)
        let c = Ctx { props: &props, facts: &facts, seen: None };
        // The terminals as the scene wants them now: started, ended, each at its
        // size; and what they say, told to the scene.
        if !draw.terminals.is_empty() || crate::terminal::with(|r| !r.sessions.is_empty()) {
            let found = &window_instrs.look(to_paint, warning.is_some(), &lazy_rt).terminals;
            let runs: Vec<(&'static str, bool)> = found
                .iter()
                .filter(|k| !in_gaps(&absent, **k))
                .filter_map(|&k| if let Instr::Terminal(t) = &to_paint[k] { Some((t.name, t.run.eval(c) > 0.5)) } else { None })
                .collect();
            crate::terminal::sync(&draw.terminals, &runs);
        }
        // An agent's action: when its steps are done and the scene has stopped
        // answering —its rules, its logic—, it is told what happened.
        // A scene put in place and not yet on screen: told by then, whatever is painted (`shown`).
        if let Some((_, placed, _)) = shown_pending {
            appointments.push(placed + SHOWN_PATIENCE);
        }
        if let Some(a) = &mut acting {
            appointments.push(now + Duration::from_millis(15));
            if a.steps.is_empty() {
                let done = *a.done.get_or_insert(now);
                let open = open_surfaces(&scene, &sheets);
                let heard = crate::agent::what_happened(&scene, &a.before, c, &texts, &open, &a.events);
                if heard != a.heard {
                    a.heard = heard;
                    a.quiet = now;
                }
                let settled = now - done >= Duration::from_millis(150) && now - a.quiet >= Duration::from_millis(150);
                if settled || now - done >= Duration::from_millis(1200) {
                    let a = acting.take().unwrap();
                    let _ = a.reply.send(format!("{}{}", a.said, a.heard));
                }
            }
        }
        // Conditions waited for: said as soon as they hold.
        if !waits.is_empty() {
            waits.retain(|(cond, start, deadline, reply)| {
                if cond.holds(&scene, c, &texts) {
                    let _ = reply.send(format!("yes, after {} ms\n", (now - *start).as_millis()));
                    false
                } else if now >= *deadline {
                    let _ = reply.send(format!("? not after {:.1} s: {}\n", (*deadline - *start).as_secs_f32(), cond.now(&scene, c, &texts)));
                    false
                } else {
                    appointments.push(*deadline);
                    true
                }
            });
        }
        // And what is watched: a line for each change, with when it happened.
        if !watchers.is_empty() {
            let open = open_surfaces(&scene, &sheets);
            watchers.retain_mut(|w| {
                if now >= w.until {
                    let _ = w.lines.send("done watching".into());
                    return false;
                }
                appointments.push(w.until);
                let heard = crate::agent::what_happened(&scene, &w.before, c, &texts, &open, &heard_events);
                if heard.trim() == "nothing changed" {
                    return true;
                }
                w.before = crate::agent::before(&scene, c, &texts, open.clone());
                let at = (now - w.start).as_secs_f32();
                heard.lines().all(|l| w.lines.send(format!("+{at:.2}s{l}")).is_ok())
            });
        }
        // And who follows names: a line for each one worth something else. With
        // nobody following, this is all it costs: a look at an empty list.
        if !tails.is_empty() {
            tails.retain_mut(|f| {
                if let Some(u) = f.until() {
                    appointments.push(u);
                }
                f.tell(&scene, &facts, &texts, now)
            });
        }
        wakes.mark(&appointments, "an order from outside");
        // Particles carry themselves: while one is alive, the scene does not rest.
        alive |= draw.particles_alive;
        lap!(20);
        // What moved on its own keeps it going if something sees it: the drawing just put
        // together read it, something outside the drawing names it, or it feeds one of those.
        onlookers.begin(&scene);
        let mut unseen_moving = 0;
        // (While `probe` measures: the names of what moved where something sees it.)
        let mut probe_moving: Vec<(&'static str, usize)> = Vec::new();
        for (p, what) in moved_by.drain(..) {
            if alive && !timing && probe.is_none() && meter.is_none() {
                break;
            }
            // A `let` made from the scene's `time` moves with it: what it is worth to go round for
            // is the clock's to say. (What else goes into it says its own.)
            if clock_speed > 0.0 && scene.clock != Some(p) && clock_fed.lets.has(p.0) {
                continue;
            }
            // The scene's `time`, where all that is seen of it stands still for a while (a
            // sticker's `cell: floor(time * 12)`, a blink `mod(time, 4) < 0.2`): no round until
            // some of it changes, which is an appointment. Two rounds every four seconds for that
            // blink, not the monitor's 165 each second.
            if scene.clock == Some(p) && clock_speed > 0.0 && onlookers.seen(p.0, &compose_seen) {
                match clock_fed.next(&scene, &mut onlookers, &compose_seen, &sleepers, lazy_rt.slot_props(&scene), Ctx { props: &props, facts: &facts, seen: None }) {
                    Ok(next) => {
                        if next.is_finite() {
                            let left = ((next - props[p.0 as usize].x) / clock_speed).clamp(0.0, 3600.0);
                            appointments.push(seen + Duration::from_secs_f32(left));
                        }
                        if timing {
                            alive_by.push("(not for) time, that only wakes it when something made from it changes".to_owned());
                        }
                        continue;
                    }
                    Err(who) => {
                        if timing {
                            alive_by.push(format!("{what} {} ({who})", scene.props[p.0 as usize].0));
                        }
                        alive = true;
                        if probe.is_some() && probe_moving.len() < 32 {
                            probe_moving.push((what, p.0 as usize));
                        }
                        if let Some(m) = meter.as_mut() {
                            m.awake(p.0 as usize);
                        }
                        continue;
                    }
                }
            }
            if onlookers.seen(p.0, &compose_seen) {
                alive = true;
                if timing {
                    alive_by.push(format!("{what} {}", scene.props[p.0 as usize].0));
                }
                if probe.is_some() && probe_moving.len() < 32 {
                    probe_moving.push((what, p.0 as usize));
                }
                if let Some(m) = meter.as_mut() {
                    m.awake(p.0 as usize);
                }
            } else {
                unseen_moving += 1;
            }
        }
        if timing && unseen_moving > 0 {
            prof_unseen = prof_unseen.max(unseen_moving);
        }
        wakes.mark(&appointments, "the clock");
        for (p, at) in blink_wakes.drain(..) {
            if onlookers.seen(p.0, &compose_seen) {
                appointments.push(at);
            }
        }
        // A shader that reads the clock has just been drawn: the clock goes
        // on from the next round (see `shader_clock`).
        lap!(21);
        if draw.timed && scene.shader_clock.is_some() {
            alive = true;
            if timing {
                alive_by.push("a shader that reads the time".to_owned());
            }
        }
        if timing && draw.particles_alive {
            alive_by.push("particles".to_owned());
        }
        wakes.mark(&appointments, "a blink");
        // An image that moves: wake up when it changes frame.
        if let Some(t) = draw.wake_at {
            appointments.push(start + Duration::from_secs_f32(t.max(t_total + 0.001)));
        }
        wakes.mark(&appointments, "an image that moves");
        cycle.compose_ms += crate::clock::since(reading).as_secs_f32() * 1000.0;
        // The monitors, from a text (`screens: on_screen`, its value `"DP-1"`
        // or `"DP-1, HDMI-A-1"`): the surface goes there and the scene stays as
        // it is. Before waiting for a card: a scene that starts on no monitor
        // (an empty text, a name not plugged in) has none until it goes to one.
        if screens_set.len() != scene.surfaces.len() {
            screens_set = scene.surfaces.iter().map(|s| match &s.screens {
                crate::scene::Screens::Named(v) if s.screens_from.is_some() => Some(v.join(", ")),
                _ => None,
            }).collect();
        }
        for (k, sup) in scene.surfaces.iter().enumerate() {
            // A copy for a list of monitors (#150): on monitor k, if the list names it.
            if let Some(t) = sup.on_list {
                let here = scene.texts.iter().position(|x| x.0 == format!("screen.{}.name", sup.instance)).and_then(|i| texts.get(i)).filter(|n| !n.is_empty());
                let listed = crate::scene::monitor_names(texts.get(t.0 as usize).map(String::as_str).unwrap_or(""));
                let wants = here.filter(|n| listed.iter().any(|l| l == *n)).cloned().unwrap_or_default();
                if screens_set[k].as_deref() != Some(wants.as_str()) {
                    crate::platform::rescreen(k, &wants);
                    screens_set[k] = Some(wants);
                }
                continue;
            }
            let Some(t) = sup.screens_from else { continue };
            let wants = crate::scene::monitor_names(texts.get(t.0 as usize).map(String::as_str).unwrap_or("")).join(", ");
            if screens_set[k].as_deref() != Some(wants.as_str()) {
                crate::platform::rescreen(k, &wants);
                screens_set[k] = Some(wants);
            }
        }
        let Some(g) = &mut gpu else {
            // Nowhere yet: time runs all the same, but unhurried.
            std::thread::sleep(Duration::from_millis(8));
            continue;
        };
        // `lens = image ... while`: the picture while it holds, a capture of what is behind when it does not.
        if let (Some(path), Some(when)) = (scene.lens_image.as_deref(), &scene.lens_image_while) {
            let on = when.is_true(Ctx { props: &props, facts: &facts, seen: None });
            g.set_lens_image(on.then_some(path));
            g.set_shaders(&card_wants);
        }
        // `lens every` and `lens hold while`: how often what is behind a glass is captured, and whether at all.
        let capture_interval = crate::lens::capture_interval(scene.lens_every.as_ref().map(|e| e.eval(Ctx { props: &props, facts: &facts, seen: None })));
        let capture_held = scene.lens_hold_while.as_ref().is_some_and(|e| e.is_true(Ctx { props: &props, facts: &facts, seen: None }));
        let pace = |l: &Sheet| crate::lens::Pace { interval: capture_interval, held: capture_held, warming: l.lens.as_ref().is_some_and(|x| x.warming()), since: crate::clock::since(l.capture_taken) };
        // The numbers the blur is given, worked out for this frame.
        g.blur_values = match &scene.blur {
            Some(_) => {
                let mut v = [0.0; 8];
                for (k, e) in scene.blur_values.iter().take(8).enumerate() {
                    v[k] = e.eval(Ctx { props: &props, facts: &facts, seen: None });
                }
                v
            }
            None => crate::blur::DEFAULT_VALUES,
        };
        // Buffers on the card for live windows, asked by the thumbnails service.
        #[cfg(target_os = "linux")]
        g.answer_thumbnail_wants();
        #[cfg(target_os = "linux")]
        g.check_thumbnails();
        // Where the live documents are now, for what sleeps and wakes; and the still of one that comes into sight with
        // no textures goes up with this frame, not the next.
        let places = draw.live_places();
        if places != live_places {
            if crate::html::note_places(&places) {
                crate::stream::wake_render();
            }
            live_places = places;
        }
        crate::html::uncover(&mut documents);
        // What is uploaded over something in use changes it without changing its element: with a new
        // atlas, any letter; a live picture painted again in its place. Then the frame before says
        // nothing. A letter or a picture put in free room changes nothing already drawn: what asked
        // for it was put together again above, and differs.
        // (A live document painted again in its place is such an upload too.)
        let over = letters.take_over() | documents.repainted;
        if over {
            previous.forget();
        }
        // (What is written to the card waits in memory for the next thing submitted to it.)
        let mut wrote = !documents.patches.is_empty() || !letters.pending_upload.is_empty() || !letters.pending_masks.is_empty() || !letters.pending_pictures.is_empty() || !streams.is_empty() || !documents.is_empty();
        let (rows, letter_rows) = letters.rows_used();
        g.fit_atlas(rows);
        g.fit_glyphs(letter_rows);
        g.upload_atlas(&mut letters.pending_upload);
        g.upload_glyphs(&mut letters.pending_masks);
        g.upload_pictures(&mut letters.pending_pictures, &mut letters.dropped_pictures);
        g.upload_pictures(&mut documents.uploads, &mut documents.dropped);
        g.upload_patches(&mut documents.patches);
        let streams_shown = if streams.is_empty() { Vec::new() } else { g.upload_streams(streams) };
        #[cfg(target_os = "linux")]
        g.fit_thumbnails(&mut letters.pending_fit);
        #[cfg(not(target_os = "linux"))]
        letters.pending_fit.clear();
        lap!(22);
        // (What the drawing says may have changed adds up over the composings until it is taken here.)
        // (And with something in use written over, the frame before is taken again from this one.)
        let differs = (!same_scene || over).then(|| {
            let said = draw.take_changes();
            previous.differences(&draw, &said, check_shortcuts)
        });
        if let Some(differs) = &differs {
            wrote |= g.upload(&draw, differs);
        }
        lap!(23);
        // What has changed, and where. The frame graph always changes.
        // The light of a click changes the glass without changing the list: everything is painted.
        if profiling {
            let n = crate::clock::now();
            { let d = (n - prof_t).as_secs_f64() * 1000.0; prof[3] += d; sec[3] += d; }
            prof_t = n;
            let c = thread_cpu_ms();
            prof_cpu[3] += c - prof_c;
            prof_c = c;
        }
        // Resolve after layout: a tab may have appeared or moved in this very frame.
        if let Some(z) = ripple_target.filter(|_| !reduced_motion) {
            let c = Ctx { props: &props, facts: &facts, seen: None };
            if let Some(p) = ripple_origin(&scene, z, c, &draw.hidden)
                .filter(|p| sheets.iter().any(|s| s.open && crate::agent::inside_box(s.view.bounds(), *p)))
            {
                ripple = Some((p, crate::clock::now()));
            }
        }
        // A list not composed again is the one compared last time: comparing it
        // whole, and copying it, was work for nothing in every round a window drew.
        let known = if let Some(differs) = &differs {
            previous.changed_rects(&draw, differs, &mut changed)
        } else {
            let known = previous.unchanged(&mut changed);
            if check_shortcuts {
                let mut full = Vec::new();
                let differs = previous.differences(&draw, &crate::gpu::Changes { whole: true, ..Default::default() }, false);
                let full_known = previous.changed_rects(&draw, &differs, &mut full);
                if full_known != known || !full.is_empty() {
                    eprintln!("check  · the list was taken as unchanged and is not: known {known} → {full_known}, {} pieces changed", full.len());
                }
            }
            known
        };
        if let Some(until) = rests_until.take()
            && seen + Duration::from_millis(1) < until
            && sec_messages == 0
            && !changed.is_empty()
        {
            eprintln!("check  · the scene would have rested {:.0} ms more, and {} pieces changed at {t_total:.3} s", (until - seen).as_secs_f64() * 1000.0, changed.len());
        }
        // A press's light and its ripple are seen only on the glass that catches
        // them: those boxes change, not the whole of every open sheet (issue
        // 109). With none, there is nothing to light and nothing to wait for.
        let lit = if finger_light > 0.0 || ripple.is_some() { draw.lit_by_a_press(ripple.is_some()) } else { Some(Vec::new()) };
        if lit.as_ref().is_some_and(Vec::is_empty) {
            finger_light = 0.0;
            ripple = None;
        }
        let all_changed = !known || op.hud || lit.is_none() || std::mem::take(&mut desk_repaint);
        changed.extend(lit.unwrap_or_default());
        // A live source's new frame changes the boxes it is drawn in, and nothing else; its
        // feeder is told it was painted (`seen N`), and its buffer goes back to it.
        if !streams_shown.is_empty() {
            let pages: Vec<u32> = streams_shown.iter().map(|s| s.0).collect();
            changed.extend(draw.picture_boxes(&pages));
            for (page, seq, buffer) in streams_shown {
                crate::stream::shown(page, seq, buffer);
            }
        }
        // Which sources the drawing holds: one not drawn is not decoded until it is again.
        // And which documents' strips: one that is not drawn may be let go when too many are kept.
        let drawn_documents: Vec<u32> = draw.picture_marks.iter().map(|m| m.1).filter(|p| crate::html::is_page(*p)).collect();
        // (And what of each is on the screen: a live document paints only that, and what is near it.)
        let seen_documents = draw.pictures_seen(crate::html::is_page);
        if drawn_documents != documents_drawn || seen_documents != documents_seen {
            crate::html::note_drawn(&drawn_documents, &seen_documents);
            documents_drawn = drawn_documents;
            documents_seen = seen_documents;
        }
        let drawn_streams: Vec<u32> = draw.picture_marks.iter().map(|m| m.1).filter(|p| *p > crate::stream::PAGE_BASE).collect();
        if drawn_streams != streams_drawn {
            crate::stream::note_drawn(&drawn_streams);
            streams_drawn = drawn_streams;
        }
        // A window that drew something new changes what its box covers, and nothing else.
        for slot in std::mem::take(&mut nest_changed) {
            changed.extend(draw.windows_drawn.iter().filter(|w| w.0 == slot).map(|(_, d, affine)| {
                let b = affine.bounds([d[0], d[1], d[0] + d[2], d[1] + d[3]]);
                [b[0] - 1.0, b[1] - 1.0, b[2] + 1.0, b[3] + 1.0]
            }));
        }

        // A window closed that the scene no longer draws (its leaving is over):
        // its last image goes. Kept until its slot was used again, every slot
        // ended up holding a dead window's pixels, a monitor's worth each.
        if !nest_closed.is_empty() {
            nest_closed.retain(|slot| {
                if draw.windows_drawn.iter().any(|w| w.0 == *slot) {
                    return true;
                }
                if let Some(w) = nest_windows.get_mut(*slot) {
                    let mut gone = Vec::new();
                    for p in w.pieces.drain(..) {
                        nest_layers[p.layer as usize] = false;
                        gone.extend(p.buffer);
                    }
                    #[cfg(target_os = "linux")]
                    {
                        nest_doomed.retain(|b| !gone.contains(b));
                        g.forget_dmabufs(&gone);
                    }
                }
                false
            });
        }

        // Where each window is seen, for the compositor: on which monitor and its
        // box there (the last one drawn, which is the one on top).
        if let Some(send) = &nest {
            let mut seen: Vec<usize> = Vec::new();
            for (slot, d, affine) in draw.windows_drawn.iter().rev() {
                if seen.contains(slot) {
                    continue;
                }
                seen.push(*slot);
                let b = affine.bounds([d[0], d[1], d[0] + d[2], d[1] + d[3]]);
                let (cx, cy) = ((b[0] + b[2]) / 2.0, (b[1] + b[3]) / 2.0);
                let Some(l) = sheets.iter().filter(|l| l.view.popup.is_none()).find(|l| {
                    let v = l.view.bounds();
                    cx >= v[0] && cx < v[2] && cy >= v[1] && cy < v[3]
                }) else {
                    continue;
                };
                let v = l.view.bounds();
                let rect = [((b[0] - v[0]) * l.scale).round() as i32, ((b[1] - v[1]) * l.scale).round() as i32, ((b[2] - b[0]) * l.scale).round() as i32, ((b[3] - b[1]) * l.scale).round() as i32];
                let now = (l.name.clone(), rect);
                if nest_shown.get(slot) != Some(&now) {
                    nest_shown.insert(*slot, now.clone());
                    send(ToNest::Shown { slot: *slot, monitor: now.0, rect });
                }
            }
            // And the ones no longer drawn (another workspace, put away): seen nowhere.
            let hidden: Vec<usize> = nest_shown.keys().filter(|k| !seen.contains(k)).copied().collect();
            for slot in hidden {
                nest_shown.remove(&slot);
                send(ToNest::Shown { slot, monitor: String::new(), rect: [0; 4] });
            }
        }

        // Where the mouse comes in: the active zones, and nothing else. The rest of
        // the surface is transparent for the click too.
        // Nothing can be clicked on a closed surface. Its piece of the plane is
        // the one its sheet really covers, not the size written in the scene:
        // `size: full, full` is written as 0 × 0, and a closed full-screen
        // surface kept its zones —a transparent wall over the whole desktop
        // that took every click, and with no cursor of its own, the mouse
        // vanished—.
        let closed: Vec<[f32; 4]> = sheets
            .iter()
            .filter(|l| l.view.popup.is_none())
            .filter(|l| scene.surfaces.get(l.view.surface).is_some_and(|s| s.open.as_ref().is_some_and(|e| !e.is_true(c))))
            .map(|l| l.view.bounds())
            .chain(scene.surfaces.iter().filter(|s| s.open.as_ref().is_some_and(|e| !e.is_true(c))).map(|s| [s.origin.0, s.origin.1, s.origin.0 + s.width.max(1) as f32, s.origin.1 + s.height.max(1) as f32]))
            .collect();
        // From the zones as they are now: the rules may have moved some since the mouse looked.
        zone_memo.update(&scene, &mut facts, &mut props, (&draw.hidden, draw.hidden_version), &absent, check_shortcuts);
        let c = Ctx { props: &props, facts: &facts, seen: None };
        let open = |k: usize| scene.surfaces.get(k).and_then(|s| s.open.as_ref()).is_none_or(|e| e.is_true(c));
        // Of those, the ones that yield (`yields:`): a window manager gives what is below them the press first.
        let yields: Vec<u32> = zone_memo.yielders.iter().copied().filter(|&k| scene.zones.get(k as usize).and_then(|z| z.yields.as_ref()).is_some_and(|e| e.is_true(c))).collect();
        // Made again only when a zone came, went or moved (not inside a list that scrolls), or one
        // of these did: they are what they are made from.
        let of = (zone_memo.version, closed, yields);
        let again = std::mem::take(&mut regions_again);
        let held = !again && regions_of.as_ref() == Some(&of);
        let (_, closed, yields) = &*regions_of.insert(of);
        let in_sight = |b: &[f32; 4]| !closed.iter().any(|v| b[0] < v[2] && b[2] > v[0] && b[1] < v[3] && b[3] > v[1]);
        let padded = |b: [f32; 4]| [(b[0] - 3.0).floor() as i32, (b[1] - 3.0).floor() as i32, (b[2] + 3.0).ceil() as i32, (b[3] + 3.0).ceil() as i32];
        let (mut boxes, mut yielding): (Vec<[i32; 4]>, Vec<[i32; 4]>) = (Vec::new(), Vec::new());
        if !held || check_shortcuts {
            boxes.extend(zone_memo.for_regions(&scene).filter(in_sight).map(padded));
            yielding.extend(yields.iter().filter_map(|k| zone_memo.bounds[*k as usize]).filter(in_sight).map(padded));
            if held && (boxes != region || yielding != region_yielding) {
                eprintln!("check  · the input regions were taken as unchanged and are not");
            }
        }
        // (A surface that has just presented its first frame gets its region now.)
        let region_changes = !held && (boxes != region || yielding != region_yielding || again);
        // `PLEAMAR_REGIONS=card`: and the zones whose name has that in it, with
        // where they are and whether a closed surface is hiding them.
        if region_changes {
            if let Some(which) = std::env::var_os("PLEAMAR_REGIONS").filter(|w| w.len() > 1) {
                let which = which.to_string_lossy();
                for z in scene.zones.iter().filter(|z| z.id.contains(which.as_ref())) {
                    let b = z.bounds(c);
                    let hidden = b.is_some_and(|b| closed.iter().any(|v| b[0] < v[2] && b[2] > v[0] && b[1] < v[3] && b[3] > v[1]));
                    eprintln!("regions · zone {} · active {} · {:?} · under a closed surface {hidden}", z.id, z.active.is_true(c), b);
                    if let Some(b) = b.filter(|_| hidden) {
                        for v in closed.iter().filter(|v| b[0] < v[2] && b[2] > v[0] && b[1] < v[3] && b[3] > v[1]) {
                            let who: Vec<String> = sheets.iter().filter(|l| l.view.bounds() == *v).map(|l| format!("sheet of surface {}", l.view.surface)).chain(scene.surfaces.iter().enumerate().filter(|(_, s)| s.origin.0 == v[0] && s.origin.1 == v[1]).map(|(k, s)| format!("surface {k} '{}' #{}", s.name, s.instance))).collect();
                            eprintln!("regions ·   hidden by {v:?}: {who:?}");
                        }
                    }
                }
            }
        }
        if region_changes {
            // Each surface gets the zones that fall on ITS piece of the plane, in its
            // coordinates. A popup is all its own, and carries no region.
            for l in sheets.iter_mut().filter(|l| l.view.popup.is_none()) {
                let v = l.view.bounds();
                let (dx, dy) = (l.view.origin.0 as i32, l.view.origin.1 as i32);
                let its_own: Vec<[i32; 4]> = boxes
                    .iter()
                    .filter(|b| (b[0] as f32) < v[2] && (b[2] as f32) > v[0] && (b[1] as f32) < v[3] && (b[3] as f32) > v[1])
                    .map(|b| [b[0] - dx, b[1] - dy, b[2] - dx, b[3] - dy])
                    .collect();
                // `PLEAMAR_REGIONS=1`: where each surface takes the mouse, when it
                // changes. What answers «why does this not click» —or «why does
                // everything click here»—.
                // Only if it changed for THIS surface, and then with a frame: the
                // region is committed with the next frame presented, and a
                // surface that draws nothing —a full-screen catcher— may never
                // present another, leaving its new region pending for ever.
                if l.presented && (!region_yielding.is_empty() || !yielding.is_empty()) {
                    let its_yielding: Vec<[i32; 4]> = yielding
                        .iter()
                        .filter(|b| (b[0] as f32) < v[2] && (b[2] as f32) > v[0] && (b[1] as f32) < v[3] && (b[3] as f32) > v[1])
                        .map(|b| [b[0] - dx, b[1] - dy, b[2] - dx, b[3] - dy])
                        .collect();
                    l.update_yielding_region(&its_yielding);
                }
                if l.input_region != its_own && l.presented {
                    if std::env::var_os("PLEAMAR_REGIONS").is_some() {
                        eprintln!("regions · surface {} ({}): {:?}", l.view.surface, scene.surfaces.get(l.view.surface).map_or("", |s| s.name.as_str()), its_own);
                    }
                    l.update_input_region(&its_own);
                    l.input_region = its_own;
                    l.painted = None;
                }
            }
            region = boxes;
            region_yielding = yielding;
        }
        // And behind the glass, what the compositor blurs: the strips that
        // fall on each surface's piece, in its coordinates. Only when they change.
        for l in sheets.iter_mut() {
            let v = l.view.bounds();
            let local = |b: &[f32; 4]| [(b[0].max(v[0]) - v[0]) as i32, (b[1].max(v[1]) - v[1]) as i32, (b[2].min(v[2]) - v[0]).ceil() as i32, (b[3].min(v[3]) - v[1]).ceil() as i32];
            // The ones of the glass that bends the light (`lens`), and those of the one that does not.
            // `PLEAMAR_NO_LENS=1`: none bends it, and the compositor blurs it.
            let (mut with_lens, mut without) = (Vec::new(), Vec::new());
            // Closed, it shows no glass: nothing behind it is blurred.
            // (A shader that reads what is behind is captured too, but never blurred instead.)
            let mut read = Vec::new();
            for (b, how) in draw.glass_regions.iter().filter(|_| l.open).filter(|(b, _)| b[0] < v[2] && b[2] > v[0] && b[1] < v[3] && b[3] > v[1]) {
                match how {
                    crate::gpu::Behind::Lens if !no_lens => with_lens.push(local(b)),
                    crate::gpu::Behind::Read => read.push(local(b)),
                    _ => without.push(local(b)),
                }
            }
            l.wants_lens = !with_lens.is_empty() || !read.is_empty();
            if crate::gpu::timing_enabled() {
                glass_regions_said(l.id, &with_lens, &read, l.view.size);
            }
            // Only what is needed is captured: the glass's box, with a
            // margin for frosting, rounded to 16 px so as not to remake
            // textures over one pixel. In Marea, the little ball and not the 820 × 680.
            l.glass_box = with_lens.iter().chain(&read).copied().reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]).map(|b| {
                let m = crate::lens::margin().ceil() as i32;
                let (w, h) = (l.view.size.0 as i32, l.view.size.1 as i32);
                let x0 = ((b[0] - m).max(0) / 16) * 16;
                let y0 = ((b[1] - m).max(0) / 16) * 16;
                let x1 = ((b[2] + m + 15) / 16 * 16).min(w);
                let y1 = ((b[3] + m + 15) / 16 * 16).min(h);
                [x0, y0, x1 - x0, y1 - y0]
            });
            // And the pieces of that box worth taking on their own: a frame round the screen is a box as big as
            // the screen, and four bands. Made again only when the glass (or the surface) changes.
            let mut src: Vec<[i32; 4]> = with_lens.iter().chain(&read).copied().collect();
            src.push([l.view.size.0 as i32, l.view.size.1 as i32, -1, -1]);
            if src != l.glass_src {
                src.pop();
                // What the capture on hand covers: its parts, or the box whole.
                let cover: Vec<[i32; 4]> = if l.glass_rects.is_empty() { vec![l.asked_box] } else { l.glass_rects.clone() };
                let m = crate::lens::margin().ceil() as i32;
                let covered = |b: &[i32; 4]| cover.iter().any(|c| b[0] - m.min(b[0]) >= c[0] && b[1] - m.min(b[1]) >= c[1] && (b[2] + m).min(l.view.size.0 as i32) <= c[0] + c[2] && (b[3] + m).min(l.view.size.1 as i32) <= c[1] + c[3]);
                l.glass_grew |= !src.iter().all(covered);
                l.glass_rects = if std::env::var_os("PLEAMAR_WHOLE_CAPTURE").is_some() { Vec::new() } else { crate::lens::capture_parts(&src, crate::lens::margin().ceil() as i32, l.view.size.0 as i32, l.view.size.1 as i32) };
                src.push([l.view.size.0 as i32, l.view.size.1 as i32, -1, -1]);
                l.glass_src = src;
            }
            // What the compositor blurs: the glass without a lens, and the one that has
            // it while there is still no background to show.
            // A lens that bends a picture (`lens = image`) still lets some of what is really behind through:
            // that is what the compositor blurs.
            if !l.lens.as_ref().is_some_and(|x| x.ready && x.fixed.is_none()) {
                without.extend(with_lens);
            }
            if without != l.blur_rects {
                l.update_blur_region(&without);
                l.blur_rects = without;
            }
        }

        // The 4 and the 7 are the view's origin: zero on the main one; each popup sets its own.
        uniforms[..8].copy_from_slice(&[size.0, size.1, t_total, 1.0, 0.0, period_ms, if blocked { 1.0 } else { 0.0 }, 0.0]);
        uniforms[8..128].copy_from_slice(&history);
        // While pressed, the light follows the finger; on release, it goes out in ~0.4 s.
        if finger_down {
            if let Some(p) = pointer {
                finger = p;
            }
        } else {
            finger_light *= (-dt / 0.4).exp();
        }
        let light_alive = finger_light > 0.01;
        if !light_alive {
            finger_light = 0.0;
        }
        uniforms[129..132].copy_from_slice(&[finger.0, finger.1, finger_light]);
        // It lasts 0.9 s, and while it lasts there are frames.
        if ripple.is_some_and(|(_, t)| crate::clock::since(t).as_secs_f32() > 0.9) {
            ripple = None;
        }
        uniforms[132..136].copy_from_slice(&match ripple {
            Some(((x, y), t)) => [x, y, crate::clock::since(t).as_secs_f32(), 1.0],
            None => [0.0; 4],
        });
        // The one that sets the pace goes last: it is the one that waits for the screen.
        sheets.sort_by_key(|l| l.drives_pace);
        // Has any surface decided to attach itself to another edge? The corner that
        // Marea's recording face chooses is a fact, and layer-shell lets it be
        // changed without creating anything again.
        // A monitor that came back has its layers new, with the scene's defaults:
        // what was changed is sent to them again.
        let placed_now = crate::platform::layers_placed();
        if placed_now != layers_seen {
            layers_seen = placed_now;
            anchors_set.clear();
            margins_set.clear();
            levels_set.clear();
            reserves_set.clear();
        }
        if anchors_set.len() != scene.surfaces.len() {
            anchors_set = scene.surfaces.iter().map(|s| s.anchor).collect();
        }
        // And a level of its own while something holds: above the rest while
        // it has something open, where it belongs the rest of the time.
        if levels_set.len() != scene.surfaces.len() {
            levels_set = scene.surfaces.iter().map(|s| s.level).collect();
        }
        for (k, sup) in scene.surfaces.iter().enumerate() {
            let Some((raised, when)) = &sup.level_while else { continue };
            let wants = if when.is_true(Ctx { props: &props, facts: &facts, seen: None }) { *raised } else { sup.level };
            if levels_set[k] != wants {
                levels_set[k] = wants;
                crate::platform::relayer(k, wants);
            }
        }
        // The first lower rate whose condition holds, in the order they were
        // written: `rate: 60, 20 while asleep, 5 while away` goes from the busiest
        // down, so the one that rules is the first that is true.
        // Each surface has its own pace (`rate:`), and the scene's step is that of
        // its fastest open one: 0 —the monitor's— if one of them says none.
        let paces: Vec<u32> = sheets
            .iter()
            .filter(|l| l.open && l.view.popup.is_none())
            .filter_map(|l| scene.surfaces.get(l.view.surface))
            .map(|s| surface_rate(s, Ctx { props: &props, facts: &facts, seen: None }))
            .collect();
        rate_now = if paces.is_empty() {
            surface_rate(scene.surface(), Ctx { props: &props, facts: &facts, seen: None })
        } else if paces.contains(&0) {
            0
        } else {
            paces.iter().copied().max().unwrap_or(0)
        };
        // And the room it keeps, while something holds (`reserve: n while …`).
        if reserves_set.len() != scene.surfaces.len() {
            reserves_set = scene.surfaces.iter().map(|s| if s.reserve_while.is_some() { -1 } else { s.exclusive_zone }).collect();
        }
        for (k, sup) in scene.surfaces.iter().enumerate() {
            let Some(when) = &sup.reserve_while else { continue };
            // A copy that is closed (`open:`) keeps none: Marea lives on one
            // monitor, and the other's copy left an empty strip there.
            let c = Ctx { props: &props, facts: &facts, seen: None };
            let open_here = sup.open.as_ref().is_none_or(|e| e.is_true(c));
            let wants = if when.is_true(c) && open_here { sup.exclusive_zone } else { 0 };
            if reserves_set[k] != wants {
                reserves_set[k] = wants;
                crate::platform::rezone(k, wants);
            }
        }
        for (k, sup) in scene.surfaces.iter().enumerate() {
            let Some((fact, anchors)) = &sup.anchor_from else { continue };
            let wants = anchors.get(facts[fact.0 as usize].round().max(0.0) as usize).copied();
            if let Some(a) = wants.filter(|a| anchors_set[k] != *a) {
                anchors_set[k] = a;
                crate::platform::reanchor(k, a);
            }
        }
        // And its margins, when they are worked out from facts: a widget carried over the desktop.
        if margins_set.len() != scene.surfaces.len() {
            margins_set = scene.surfaces.iter().map(|s| s.margin).collect();
        }
        for (k, sup) in scene.surfaces.iter().enumerate() {
            let Some(from) = &sup.margin_from else { continue };
            let c = Ctx { props: &props, facts: &facts, seen: None };
            let wants = [0, 1, 2, 3].map(|j| from[j].eval(c).round() as i32);
            if margins_set[k] != wants {
                margins_set[k] = wants;
                crate::platform::remargin(k, wants);
            }
        }

        // Which ones are open now. If that changes, the pace is handed out again: a
        // closed surface that set it would wait with vsync for a frame that the
        // compositor is not going to give it —what is not seen is not given any—, and with it
        // everything stopped: 300 ms in the middle of an animation of another window.
        let mut open_changed = false;
        for l in &mut sheets {
            let is_open = l.view.popup.is_some() || open(l.view.surface);
            open_changed |= is_open != l.open;
            if is_open {
                l.cleared = false;
            } else if l.lens.is_some() {
                // Closed it shows no glass: its canvas and its background, out.
                l.cancel_backdrop();
                l.lens = None;
            }
            l.open = is_open;
        }
        // A surface the compositor shows again (it answered a frame) may set
        // the pace again.
        for id in seen_again.drain(..) {
            if let Some(l) = sheets.iter_mut().find(|l| l.id == id && l.unseen) {
                l.unseen = false;
                open_changed = true;
            }
        }
        if open_changed || std::mem::take(&mut rates_changed) {
            assign_pace(g, &mut sheets, size, op.no_vsync);
            sheets.sort_by_key(|l| l.drives_pace);
        }
        if profiling {
            let n = crate::clock::now();
            { let d = (n - prof_t).as_secs_f64() * 1000.0; prof[4] += d; sec[4] += d; }
            prof_t = n;
            let c = thread_cpu_ms();
            prof_cpu[4] += c - prof_c;
            prof_c = c;
        }
        // The step. With mailbox the render sets it: an absolute deadline per period of the
        // monitor that sets the pace, so that the error of each wait does not
        // accumulate; if it arrives late —a rest, a long frame— it starts again
        // from now instead of rushing to catch up. With queued vsync the screen
        // sets it, but only when its queue is full: on waking up it
        // accepted two or three frames without waiting and the loop presented them in two
        // milliseconds; there, never more than one frame per period.
        // How long this round waits on purpose —the clock's step, which a scene's `rate:` slows, and the
        // once a second of a surface the compositor is not showing—, so that a frame is only called slow for
        // what it took itself. Not the wait for the compositor's notice of a surface it shows: a compositor
        // that is late is a slow frame on screen, and the telltale is there to see it.
        let mut paced = Duration::ZERO;
        // A frame's notice that came while this round waited for the workshop's letters was put aside
        // for the next one, and the wait for it below would run out.
        held_back.retain(|m| {
            let ToRender::Frame(k) = m else { return true };
            frame_ready |= frame_requested == Some(*k);
            if !seen_again.contains(k) {
                seen_again.push(*k);
            }
            in_flight.retain(|f| f.0 != *k);
            false
        });
        if !op.no_vsync && !op.naive {
            let right_now = crate::clock::now();
            if g.uses_mailbox() {
                let mhz = sheets.iter().find(|l| l.drives_pace).map_or(60_000, |l| l.pace_mhz());
                // With `rate:`, the scene decides the step and not the monitor: a bar
                // that breathes does not need 165 frames per second, and painting them is what
                // costs. Never faster than the screen, which would be no use.
                let screen_mhz = mhz;
                let mhz = match rate_now {
                    0 => mhz,
                    r => mhz.min(r as i32 * 1000),
                };
                // The scene asked for fewer frames than the screen gives: a capture that arrives
                // meanwhile waits for the step too (see below).
                let slowed = mhz < screen_mhz;
                let period = Duration::from_secs_f64(1000.0 / mhz as f64);
                // The clock gives the step: one deadline per period. The compositor's
                // notice is no use as a metronome —Hyprland notifies when it composes,
                // and if a frame reaches it right after, it composes again and notifies
                // straight away: two frames per refresh—, but it does say something else: whether
                // anyone is watching.
                let clock_from = crate::clock::now();
                // The deadline was set by the last round's period. If the pace has just
                // risen (a `rate: 60, 12 while idle` that stopped being idle in this round),
                // that deadline is still a slow period away: waiting it out put the first
                // moving frame a whole slow step after the one that started the animation,
                // which jumped a third of the way in one go. Never wait longer than the new period.
                if next_frame > right_now + period {
                    next_frame = right_now + period;
                }
                if next_frame > right_now {
                    // While waiting, the capture that a sheet with a lens
                    // needed in order to paint may arrive: then it is painted right away, without waiting
                    // for the clock, or its step and the compositor's drift out of phase and
                    // one out of every two gets painted.
                    let awaits_capture = sheets.iter().any(|l| l.capture == crate::gpu::BackdropCapture::AfterPresent);
                    if awaits_capture {
                        loop {
                            let left = next_frame.saturating_duration_since(crate::clock::now());
                            if left.is_zero() {
                                next_frame += period;
                                break;
                            }
                            match rx.recv_timeout(left) {
                                Ok(ToRender::Backdrop(d)) => {
                                    // Not with a `rate:` below the screen's: every capture that
                                    // came in was a frame of its own on top of the clock's, so a
                                    // glass with something moving behind it painted as often as the
                                    // compositor did whatever its scene asked (`rate: 60` on a
                                    // 165 Hz screen gave 82 frames a second, and `rate: 55`, 78).
                                    // What the capture changed is owed (`owe`), and is painted at the step.
                                    if handle_backdrop(g, &mut sheets, d) && !slowed {
                                        next_frame = crate::clock::now() + period;
                                        break;
                                    }
                                }
                                // The frame notice is waited for right after: kept for the
                                // next round, that wait would not see it and would run out.
                                Ok(ToRender::Frame(k)) => {
                                    frame_ready |= frame_requested == Some(k);
                                    if !seen_again.contains(&k) {
                                        seen_again.push(k);
                                    }
                                    in_flight.retain(|f| f.0 != k);
                                }
                                Ok(m) => held_back.push(m),
                                Err(RecvTimeoutError::Timeout) => {}
                                Err(RecvTimeoutError::Disconnected) => return,
                            }
                        }
                    } else if slowed && idle_paced.get(&scene, &mut names) {
                        // Slowed because nobody touches it (`rate: 165, 30 while input.idle > 2`):
                        // the first touch does not wait out the slow step. This round's frame goes
                        // now, and the next one, which hears it, at the full pace.
                        loop {
                            let left = next_frame.saturating_duration_since(crate::clock::now());
                            if left.is_zero() {
                                next_frame += period;
                                break;
                            }
                            match rx.recv_timeout(left) {
                                Ok(m) if touches(&m) => {
                                    held_back.push(m);
                                    next_frame = crate::clock::now();
                                    break;
                                }
                                Ok(ToRender::Frame(k)) => {
                                    frame_ready |= frame_requested == Some(k);
                                    if !seen_again.contains(&k) {
                                        seen_again.push(k);
                                    }
                                    in_flight.retain(|f| f.0 != k);
                                }
                                Ok(m) => held_back.push(m),
                                Err(RecvTimeoutError::Timeout) => {}
                                Err(RecvTimeoutError::Disconnected) => return,
                            }
                        }
                    } else {
                        std::thread::sleep(next_frame - right_now);
                        next_frame += period;
                    }
                } else {
                    next_frame = right_now + period;
                }
                paced += crate::clock::since(clock_from);
                // What it is not showing —a monitor that is off, a window on another
                // workspace— it does not notify. After three waits in vain, it paints once
                // a second instead of 60 or 165 times for nobody.
                if let Some(id) = frame_requested {
                    let patience = if missed_notices >= 3 { Duration::from_secs(1) } else { (period * 3).max(Duration::from_millis(50)) };
                    let (unseen_pace, notice_from) = (missed_notices >= 3, crate::clock::now());
                    // Not shown, the second counts from when that frame was handed over, not from now:
                    // after a rest (a minute with nothing to paint) a notice of it that has not come
                    // will not, and the first frame of whatever woke it —a key bound to `--say … emit`,
                    // a click— waited the whole second for it before painting anything.
                    let limit = if unseen_pace { last_presented + patience } else { notice_from + patience };
                    while !frame_ready {
                        let left = limit.saturating_duration_since(crate::clock::now());
                        if left.is_zero() {
                            missed_notices += 1;
                            if missed_notices == 3 {
                                // Another open surface still shown takes the pace;
                                // only with none is the scene painted once a second.
                                if let Some(l) = sheets.iter_mut().find(|l| l.id == id) {
                                    l.unseen = true;
                                }
                                assign_pace(g, &mut sheets, size, op.no_vsync);
                                sheets.sort_by_key(|l| l.drives_pace);
                                // (Only to one that is shown: with none, the one at a
                                // second, not each in turn.)
                                if sheets.iter().any(|l| l.view.popup.is_none() && l.open && !l.unseen) {
                                    println!("render · the compositor is not showing a surface: another one sets the pace until it shows it again");
                                    missed_notices = 0;
                                } else {
                                    println!("render · the compositor is not showing this surface: painting once a second until it shows it again");
                                }
                            }
                            break;
                        }
                        match rx.recv_timeout(left) {
                            Ok(ToRender::Frame(k)) => {
                                frame_ready |= k == id;
                                if !seen_again.contains(&k) {
                                    seen_again.push(k);
                                }
                                in_flight.retain(|f| f.0 != k);
                            }
                            Ok(m) => held_back.push(m),
                            Err(RecvTimeoutError::Timeout) => {}
                            Err(RecvTimeoutError::Disconnected) => return,
                        }
                    }
                    if unseen_pace {
                        paced += crate::clock::since(notice_from);
                    }
                    if frame_ready {
                        if missed_notices >= 3 {
                            println!("render · the compositor is showing it again");
                        }
                        missed_notices = 0;
                    }
                    if crate::clock::now() > next_frame {
                        next_frame = crate::clock::now() + period;
                    }
                }
            } else {
                let mut minimum = Duration::from_secs_f32(period_ms * 0.8 / 1000.0);
                // A `rate:` below the screen's holds here too: with queued vsync the screen gave
                // the step and a scene's own `rate:` was never heard (a window at `rate: 30` went
                // at the monitor's pace). A little short of it, so the present that follows lands
                // on the refresh it is due at.
                let slowed = rate_now > 0 && 1000.0 / rate_now as f32 > period_ms * 1.05;
                if slowed {
                    minimum = minimum.max(Duration::from_secs_f64(0.95 / rate_now as f64));
                }
                let since = right_now - last_presented;
                if since < minimum {
                    let until = right_now + (minimum - since);
                    if slowed && idle_paced.get(&scene, &mut names) {
                        // As with a mailbox: the first touch does not wait out the slow step.
                        loop {
                            let left = until.saturating_duration_since(crate::clock::now());
                            if left.is_zero() {
                                break;
                            }
                            match rx.recv_timeout(left) {
                                Ok(m) => {
                                    let touched = touches(&m);
                                    held_back.push(m);
                                    if touched {
                                        break;
                                    }
                                }
                                Err(RecvTimeoutError::Timeout) => {}
                                Err(RecvTimeoutError::Disconnected) => return,
                            }
                        }
                    } else {
                        std::thread::sleep(minimum - since);
                    }
                    paced += crate::clock::since(right_now);
                }
            }
        }
        let waited_ms = paced.as_secs_f32() * 1000.0;
        if profiling {
            let n = crate::clock::now();
            sec_wait = (n - prof_t).as_secs_f64() * 1000.0;
            prof_t = n;
            let c = thread_cpu_ms();
            prof_outside[1] += c - prof_c;
            prof_c = c;
        }
        let before_painting = last_presented;
        last_presented = crate::clock::now();
        let mut painted = 0;
        let mut up_to_date = 0;
        let mut waiting_for_screen = false;
        // If the one that sets the pace does not paint this time, there is no notice to wait for:
        // the clock sets the next round.
        frame_requested = None;
        frame_ready = false;
        // Painting only where something changed needs to know where: not with
        // particles, a shader that reads the time or an image that moves.
        let knows_where = !all_changed && !draw.timed && !draw.particles_alive && draw.particle_marks.is_empty() && draw.wake_at.is_none();
        // A surface found not shown while painting: the pace is given again after.
        let mut pace_again = false;
        // The refresh of the one that sets the pace: another surface only waits
        // for its last frame to be shown when its monitor is slower than that.
        let lead_mhz = lead_pace_mhz(sheets.iter().map(|l| (l.drives_pace, l.pace_mhz())));
        if zoom_hold.is_some_and(|t| crate::clock::now() >= t || !letters.awaited()) {
            zoom_hold = None;
        }
        for l in &mut sheets {
            // Closed, it is painted once, empty, and that is it: that, yes, always, whether something changes or not.
            if !l.open && std::mem::replace(&mut l.cleared, true) {
                continue;
            }
            // And what the compositor blurs behind it goes with that empty
            // frame: a region takes effect with the next frame presented, and
            // after this one there is none (a pill faded out left its blurred
            // patch on the screen until it opened again, #39).
            if !l.open && !l.blur_rects.is_empty() {
                l.update_blur_region(&[]);
                l.blur_rects.clear();
            }
            // A zoom that has just changed: what was shown stays until its letters are made.
            if let Some(t) = zoom_hold.filter(|_| l.open) {
                appointments.push(t);
                l.painted = None;
                continue;
            }
            // What it shows is already up to date: nothing of what has changed falls on its piece of the plane.
            let where_ = (l.view.bounds(), l.scale);
            let v = where_.0;
            // A lens still warming up (see `lens::WARM_UP`) whose capture has been
            // lost: the compositor answers a capture the next time it paints the
            // monitor, and with nothing moving there it does not paint. Presenting
            // again is what makes it paint. Without this, a glass or a shader
            // that stays still from its first frame never saw its background.
            // The same for a capture it owed and asked without presenting (`capture_forced`).
            let unseen = (l.capture_forced || l.lens.as_ref().is_some_and(|x| x.warming())) && l.capture == crate::gpu::BackdropCapture::AfterPresent;
            if unseen && crate::clock::since(l.capture_since()) < Duration::from_millis(100) {
                appointments.push(l.capture_since() + Duration::from_millis(101));
            }
            let nudge = unseen && crate::clock::since(l.capture_since()) >= Duration::from_millis(100);
            let mut its_turn = !l.open || all_changed || nudge || l.painted != Some(where_) || !l.owed_damage.is_empty() || changed.iter().any(|b| b[0] < v[2] && b[2] > v[0] && b[1] < v[3] && b[3] > v[1]);
            // A round it skips: what changed in it is owed, if it is known
            // where; if not, it is painted whole when its turn comes.
            let skip = |l: &mut Sheet| {
                if knows_where && l.painted == Some(where_) {
                    owe(l, changed.iter().copied().filter(|b| b[0] < v[2] && b[2] > v[0] && b[1] < v[3] && b[3] > v[1]));
                } else {
                    l.painted = None;
                }
            };
            // Open with nothing drawn on it: after a while it rests like a closed one, without its
            // frames (`rest_when_empty`, #207). Whether there is something is only looked at when
            // what it shows may have changed, and the render is woken once, when the while is over.
            let rest = if l.open && l.can_rest() {
                if its_turn {
                    let draws = l.wants_lens || !l.blur_rects.is_empty() || draw.paints_in(v);
                    l.empty_since = if draws { None } else { l.empty_since.or_else(|| Some(crate::clock::now())) };
                }
                crate::gpu::rest_when_empty(l.empty_since, crate::clock::now())
            } else {
                l.empty_since = None;
                crate::gpu::Rest::No
            };
            match rest {
                crate::gpu::Rest::At(t) => appointments.push(t),
                // Resting already, and still in the same place with nothing on it: there is nothing
                // to hand over (a new input region was committed when it changed).
                crate::gpu::Rest::Now if l.resting && l.painted == Some(where_) => {
                    l.owed_damage.clear();
                    its_turn = false;
                }
                crate::gpu::Rest::Now => its_turn = true,
                // Something to show again: whole, in frames made again.
                crate::gpu::Rest::No if l.resting => {
                    l.painted = None;
                    its_turn = true;
                }
                crate::gpu::Rest::No => {}
            }
            let rests_now = rest == crate::gpu::Rest::Now && !l.resting;
            if !its_turn {
                up_to_date += 1;
                continue;
            }
            // Its own `rate:`, slower than the scene's step (another surface goes
            // faster): it skips the rounds in between —what changed is owed, as in
            // any skipped round— and asks to be woken when its turn comes.
            if l.open && l.view.popup.is_none() {
                let r = scene.surfaces.get(l.view.surface).map_or(0, |s| surface_rate(s, Ctx { props: &props, facts: &facts, seen: None }));
                if r > 0 && (rate_now == 0 || r < rate_now) {
                    let period = Duration::from_secs_f64(1.0 / r as f64);
                    if let Some(last) = l.rate_last.filter(|t| crate::clock::since(*t) + Duration::from_millis(2) < period) {
                        skip(l);
                        appointments.push(last + period);
                        up_to_date += 1;
                        continue;
                    }
                }
            }
            // With a lens: if the capture of the last presented frame has not arrived yet, it
            // waits for it —it arrives in less than a refresh— and paints afterwards.
            // If it was only watching, that capture is forgotten and it paints.
            if l.lens.is_some() {
                match l.capture {
                    // It arrives in less than a refresh. If it takes longer, it has been lost.
                    crate::gpu::BackdropCapture::AfterPresent if crate::clock::since(l.capture_since()) < Duration::from_millis(100) => {
                        skip(l);
                        up_to_date += 1;
                        continue;
                    }
                    crate::gpu::BackdropCapture::AfterPresent => l.cancel_backdrop(),
                    crate::gpu::BackdropCapture::Watching => l.cancel_backdrop(),
                    crate::gpu::BackdropCapture::Idle => {}
                }
            }
            // Waiting for its screen (FIFO), it is handed a frame only once the
            // compositor has answered the last one: the driver holds the
            // present until then, and one that never answers —an output not
            // shown, a headless one— held the whole render there, painting
            // nothing and answering no `--say` (issue #69). It waits for that
            // answer as long as a present would, a few refreshes; past that,
            // the round goes on without it, and after three in a row it is
            // taken as not shown (`unseen`): another surface sets the pace, or
            // with none the clock does. Unseen, it does not wait at all: the
            // answer that shows it again makes it seen.
            let fifo = g.blocks_on_screen(l) && !op.no_vsync && !op.naive;
            if fifo && l.open && in_flight.iter().any(|f| f.0 == l.id) {
                if !l.unseen {
                    let period = Duration::from_secs_f64(1000.0 / l.pace_mhz() as f64);
                    let limit = crate::clock::now() + (period * 3).max(Duration::from_millis(50));
                    while in_flight.iter().any(|f| f.0 == l.id) {
                        let left = limit.saturating_duration_since(crate::clock::now());
                        if left.is_zero() {
                            break;
                        }
                        match rx.recv_timeout(left) {
                            Ok(ToRender::Frame(k)) => {
                                frame_ready |= frame_requested == Some(k);
                                if !seen_again.contains(&k) {
                                    seen_again.push(k);
                                }
                                in_flight.retain(|f| f.0 != k);
                            }
                            Ok(m) => held_back.push(m),
                            Err(RecvTimeoutError::Timeout) => {}
                            Err(RecvTimeoutError::Disconnected) => return,
                        }
                    }
                }
                if in_flight.iter().any(|f| f.0 == l.id) {
                    if !l.unseen {
                        l.missed += 1;
                        if l.missed >= 3 {
                            l.unseen = true;
                            pace_again = true;
                            println!("render · the compositor is not showing surface {}: it is not handed frames until it shows it again", l.id);
                        }
                    }
                    skip(l);
                    up_to_date += 1;
                    continue;
                }
            }
            if fifo {
                l.missed = 0;
            }
            // The one that sets the pace asks the compositor to notify when it wants another.
            let asks = l.drives_pace && g.uses_mailbox() && !op.no_vsync && !op.naive;
            // The others ask too, and while their last frame has not been
            // shown they skip the round instead of painting: on a slower
            // monitor, painting again waited until the compositor let go of a
            // buffer, and that held the whole render to that monitor's pace —a
            // scene on a 165 Hz monitor and a 60 Hz one went at 60 on both—.
            // Not beyond a while: what is not shown is never answered.
            // Only on a slower monitor, though: two monitors at the same rate
            // are never in step, and the answer for the other one tends to come
            // just after the next round starts, so it skipped every other round
            // and went at half the rate (30 fps on the second of two 60 Hz
            // monitors). At the same rate it keeps up with the pace by itself.
            let others = !l.drives_pace && g.uses_mailbox() && !op.no_vsync && !op.naive;
            if others && waits_for_its_last_frame(l.pace_mhz(), lead_mhz) && l.open && in_flight.iter().any(|f| f.0 == l.id && crate::clock::since(f.1) < Duration::from_millis(100)) {
                if !owed.contains(&l.id) {
                    owed.push(l.id);
                }
                // What changed meanwhile is not lost: it is painted when its turn comes.
                skip(l);
                up_to_date += 1;
                continue;
            }
            owed.retain(|k| *k != l.id);
            // And what it owes.
            let with_owed: Option<Vec<[f32; 4]>> = (!l.owed_damage.is_empty()).then(|| changed.iter().chain(&l.owed_damage).copied().collect());
            l.owed_damage.clear();
            l.resting = rest == crate::gpu::Rest::Now;
            // A nudge says the whole sheet changed: presented with nothing changed, the compositor has nothing to paint
            // again, so it does not paint the monitor, and the capture the nudge is for is never answered (#118).
            let was_painted = g.paint(l, &draw, &uniforms, asks || others || fifo, (knows_where && l.painted == Some(where_) && !nudge).then(|| with_owed.as_deref().unwrap_or(&changed[..])), &previous.changed_of);
            if rests_now {
                g.free_dropped();
                purge.freed();
                if timing {
                    println!("render · surface {} is open with nothing drawn on it: it lets its frames go until something is", l.id);
                }
            }
            if was_painted {
                l.rate_last = Some(crate::clock::now());
                // What the scene painted itself (not what a capture taken in owed): where the next capture may
                // differ from the last one because of us (#125). In the surface's pixels; not known, all of it.
                let o = l.view.origin;
                let ours: Option<Vec<[f32; 4]>> = (knows_where && !all_changed).then(|| changed.iter().map(|b| [b[0] - o.0, b[1] - o.1, b[2] - o.0, b[3] - o.1]).collect());
                if let Some(lens) = &mut l.lens {
                    lens.painted_ours(ours.as_deref());
                }
            }
            if was_painted && ((others && answers.contains(&l.id)) || (fifo && l.open)) {
                in_flight.retain(|f| f.0 != l.id);
                in_flight.push((l.id, crate::clock::now()));
            }
            // With a lens, what was presented is captured to keep track of what is behind.
            // Not on every frame: for Hyprland each capture costs reading the screen
            // back from the card, and at 60 per second that was 14 points of a core.
            // One every `CAPTURE_INTERVAL` (or the scene's `lens every`) at most,
            // counting the watching ones too; and when it stops painting, it
            // watches (see further down). What it paints without capturing is owed.
            if was_painted && l.lens.is_some() {
                let p = pace(l);
                // A panel grows on every frame it drops: what it uncovers is taken at most every 150 ms, not on each one.
                let grew = l.glass_grew && !p.held && p.since >= p.interval.min(std::time::Duration::from_millis(150));
                if p.after_paint(nudge) || grew {
                    l.request_backdrop(false);
                    l.capture_owed = false;
                    l.glass_grew &= l.capture != crate::gpu::BackdropCapture::AfterPresent;
                } else {
                    l.capture_owed = true;
                    // And a round when the interval is over, to take it (see the still ones, below): with nothing
                    // else waking the render, what it owes was only taken when something made it paint again, and
                    // the glass kept showing what was behind it before (#118).
                    if !p.held {
                        appointments.push(crate::clock::now() + p.interval.saturating_sub(p.since) + Duration::from_millis(1));
                    }
                }
            }
            l.painted_now = was_painted;
            if was_painted && !l.presented {
                l.presented = true;
                regions_again = true;
            }
            if asks {
                frame_requested = was_painted.then_some(l.id);
                frame_ready = false;
            }
            // Cleared, it does not show the scene's things: on reopening, it is painted no matter what.
            l.painted = (was_painted && l.open).then_some(where_);
            waiting_for_screen |= was_painted && l.drives_pace && !g.uses_mailbox();
            painted += was_painted as u32;
            if timing && was_painted {
                if prof_sheets.len() <= l.view.surface {
                    prof_sheets.resize(l.view.surface + 1, 0);
                }
                prof_sheets[l.view.surface] += 1;
            }
        }
        if pace_again {
            assign_pace(g, &mut sheets, size, op.no_vsync);
            sheets.sort_by_key(|l| l.drives_pace);
        }
        // A sheet with a lens that has not painted this round has stayed
        // still: what is behind is watched. Watching while painting is no use,
        // because our own frame already counts as a change and the capture would arrive
        // on every refresh; now it arrives only if something changes behind, and it brings the
        // last thing that was presented.
        // Watching keeps to the interval as well: a capture that arrives
        // watching counts as one, and the next waits out the interval (an
        // appointment wakes the render for it). Without that, a paint and a
        // watch each cycle made two captures per interval (issue 106).
        // A capture asked after presenting that never came is lost: nothing else asks another while one is on the way,
        // and with nothing to wake the render the glass kept what it saw last —a panel closed long ago, still in it—
        // until something made it paint (#118). The compositor did not paint the monitor after that frame, or the
        // nudge for it. It is asked again, owed; and a monitor that answers none (switched off) less and less often.
        for l in sheets.iter_mut().filter(|l| l.lens.is_some() && l.capture == crate::gpu::BackdropCapture::AfterPresent) {
            let lost_after = crate::lens::capture_lost_after(l.captures_lost);
            if crate::clock::since(l.capture_since()) < lost_after {
                appointments.push(l.capture_since() + lost_after);
                continue;
            }
            crate::lens::log_still(l.id, "a capture never answered: asked again");
            l.cancel_backdrop();
            l.captures_lost = l.captures_lost.saturating_add(1);
            l.capture_owed = true;
            // (A sheet that painted this round asks it on its next one, which this wakes.)
            appointments.push(crate::clock::now() + Duration::from_millis(1));
        }
        for l in &mut sheets {
            if l.lens.is_none() || std::mem::take(&mut l.painted_now) {
                continue;
            }
            let pace = pace(l);
            // Held: not even watching; and once it is let go, one capture straight away.
            if pace.held && !pace.warming {
                if l.capture == crate::gpu::BackdropCapture::Watching {
                    l.cancel_backdrop();
                }
                l.capture_owed = true;
                continue;
            }
            // A watch the compositor has not answered for a while: a plain capture instead, which it answers
            // the next time it paints the monitor (see `lens::WATCH_PATIENCE`, #118).
            if l.capture == crate::gpu::BackdropCapture::Watching && !crate::lens::watch_heard() {
                let due = l.capture_since() + crate::lens::WATCH_PATIENCE;
                if crate::clock::now() >= due {
                    crate::lens::log_still(l.id, "a watch not answered: a plain capture instead");
                    l.cancel_backdrop();
                    l.request_backdrop(false);
                    // (Asked without presenting: if it is not answered, the sheet presents again, see `nudge`.)
                    l.watch_replaced = l.capture == crate::gpu::BackdropCapture::AfterPresent;
                    l.capture_forced = l.watch_replaced;
                    // (And a round to do it: nothing else may wake the render.)
                    appointments.push(l.capture_since() + Duration::from_millis(101));
                } else {
                    appointments.push(due);
                }
            }
            if l.capture != crate::gpu::BackdropCapture::Idle {
                crate::lens::log_still(l.id, &format!("{:?} on the way", l.capture));
                continue;
            }
            crate::lens::log_still(l.id, &format!("{:?}", pace.still(l.capture_owed)));
            match pace.still(l.capture_owed) {
                crate::lens::Still::Nothing => {}
                crate::lens::Still::Wait(left) => appointments.push(crate::clock::now() + left),
                // What changed behind while it could not capture is not
                // waited for: it may already have happened.
                crate::lens::Still::Capture => {
                    l.request_backdrop(false);
                    if l.capture == crate::gpu::BackdropCapture::AfterPresent {
                        l.capture_owed = false;
                        l.capture_forced = true;
                        // (A round for the nudge, if it is not answered: nothing else may wake the render.)
                        appointments.push(l.capture_since() + Duration::from_millis(101));
                    }
                }
                // Watched, unless the compositor has shown it does not say what changes: then a plain capture
                // every `DEAF_EVERY` (asked without presenting, so it presents again for it if need be).
                crate::lens::Still::Watch if crate::lens::watch_deaf() => {
                    // (Or the scene's slower pace, `lens every`.)
                    let every = crate::lens::DEAF_EVERY.max(pace.interval);
                    if pace.since < every {
                        appointments.push(crate::clock::now() + (every - pace.since));
                    } else {
                        l.request_backdrop(false);
                        l.capture_forced = l.capture == crate::gpu::BackdropCapture::AfterPresent;
                        appointments.push(l.capture_since() + Duration::from_millis(101));
                    }
                }
                crate::lens::Still::Watch => {
                    l.request_backdrop(true);
                    if l.capture == crate::gpu::BackdropCapture::Watching && !crate::lens::watch_heard() {
                        appointments.push(l.capture_since() + crate::lens::WATCH_PATIENCE);
                    }
                }
            }
        }
        // Nothing was painted —what changed is not seen on any sheet—: what was
        // written for it is submitted on its own. Without this it piled up, and a
        // scene whose logic moves something hidden every frame —a game put away
        // into its corner— grew by a gigabyte an hour.
        if wrote && painted == 0 {
            g.flush();
        }
        // With queued vsync, the step was given by the wait of the one that sets the pace.
        // If it was not its turn to paint this time, the clock gives the step: a whole period.
        if painted + up_to_date > 0 && !waiting_for_screen && !g.uses_mailbox() && !op.no_vsync && !op.naive {
            let period = Duration::from_secs_f32(period_ms / 1000.0);
            let since = crate::clock::since(before_painting);
            if since < period {
                std::thread::sleep(period - since);
                sec_paced = (period - since).as_secs_f64() * 1000.0;
            }
            last_presented = crate::clock::now();
        }
        if crate::gpu::timing_enabled() && painted + up_to_date > 0 {
            sheet_counts.0 += painted;
            sheet_counts.1 += up_to_date;
            sheet_counts.2 += 1;
            if sheet_counts.2 >= 300 {
                // Which ones: a surface painted every round while nothing seems to move is what to look at.
                let which: Vec<String> = prof_sheets.iter().enumerate().filter(|(_, n)| **n > 0).map(|(k, n)| format!("{} {n}", scene.surfaces.get(k).map_or("?", |s| if s.name.is_empty() { "the scene's own" } else { s.name.as_str() }))).collect();
                println!("timing · surfaces per frame: {:.2} painted, {:.2} up to date{}", sheet_counts.0 as f32 / 300.0, sheet_counts.1 as f32 / 300.0, if which.is_empty() { String::new() } else { format!(" · painted, of 300 rounds: {}", which.join(", ")) });
                prof_sheets.clear();
                sheet_counts = (0, 0, 0);
                // What is kept for the compositor's windows: over a long
                // session, none of these should only grow.
                if nest.is_some() {
                    let pieces: usize = nest_windows.iter().map(|w| w.pieces.len()).sum();
                    let pixels: usize = nest_windows.iter().flat_map(|w| &w.pieces).map(|p| p.pixels.capacity()).sum();
                    println!(
                        "timing · kept: {} window slots, {pieces} pieces, {:.1} MB of their pixels, {} buffers to drop · {}",
                        nest_windows.len(),
                        pixels as f64 / 1e6,
                        {
                            #[cfg(target_os = "linux")]
                            let doomed = nest_doomed.len();
                            #[cfg(not(target_os = "linux"))]
                            let doomed = 0;
                            doomed
                        },
                        gpu.as_ref().map_or(String::new(), |g| g.kept())
                    );
                }
            }
        }
        if profiling {
            let n = crate::clock::now();
            { let d = (n - prof_t).as_secs_f64() * 1000.0; prof[5] += d; sec[5] += d; }
            prof_t = n;
            let c = thread_cpu_ms();
            prof_cpu[5] += c - prof_c;
            prof_c = c;
        }
        prof_painted += painted;
        wakes.painted = painted > 0;
        if let (true, Some(g)) = (std::mem::take(&mut nest_copied.1), &gpu) {
            // The copies went with the painting; if nothing was painted, on their own.
            g.flush_copies();
            let done = std::mem::take(&mut nest_copied.0);
            if let (Some(index), false) = (g.last_submission(), done.is_empty()) {
                nest_lent.push((index, done));
            }
        }
        // The windows being shared that drew something: read back, now that
        // their layers have it, and sent.
        if !nest_watch_due.is_empty() {
            if let Some(g) = &gpu {
                nest_watch_due.sort_unstable();
                nest_watch_due.dedup();
                for slot in std::mem::take(&mut nest_watch_due) {
                    let Some(w) = nest_windows.get(slot) else { continue };
                    // Its pixels per unit, from its main surface; its box, the window
                    // itself (without the shadow around it), or the whole surface.
                    let Some(main) = w.pieces.iter().find(|p| p.size.0 > 0) else { continue };
                    let s = main.px.0 as f32 / main.size.0 as f32;
                    let g_box = if w.geometry[2] > 0 && w.geometry[3] > 0 { w.geometry } else { [0, 0, main.size.0 as i32, main.size.1 as i32] };
                    let size = (((g_box[2] as f32) * s).round() as u32, ((g_box[3] as f32) * s).round() as u32);
                    // Each piece the part of its pixels it shows (`src`), stretched to
                    // its size at this density: a piece drawn at another scale than
                    // the main surface (a browser's page) fills its place.
                    let pieces: Vec<(u32, (i32, i32), [u32; 4], (u32, u32), bool)> = w
                        .pieces
                        .iter()
                        .map(|p| {
                            let src = [p.src[0].max(0.0) as u32, p.src[1].max(0.0) as u32, p.src[2].round().max(0.0) as u32, p.src[3].round().max(0.0) as u32];
                            let to = ((p.size.0 as f32 * s).round() as u32, (p.size.1 as f32 * s).round() as u32);
                            (p.layer, (((p.at.0 - g_box[0]) as f32 * s).round() as i32, ((p.at.1 - g_box[1]) as f32 * s).round() as i32), src, to, p.opaque)
                        })
                        .collect();
                    if let Some(pixels) = g.read_window(&pieces, size) {
                        // Each one watching it gets it; whoever stopped listening, out.
                        let pixels = std::sync::Arc::new(pixels);
                        nest_watch.retain(|(k, _, to)| *k != slot || to.send(crate::scene::WindowPicture { size, pixels: pixels.clone() }).is_ok());
                    }
                }
            }
        }
        // What the windows drew has been shown: they may draw the next one.
        if painted > 0 {
            if let Some(send) = &nest {
                send(ToNest::FrameDone);
            }
        }
        if painted > 0 {
            purge.frame(crate::clock::now());
        }
        // Here too: a window with something always moving never gets to rest.
        if purge.run(crate::clock::now()) {
            say_card(gpu.as_ref());
        }
        if memory_every.due(crate::clock::now()) {
            crate::alloc_report::say("now", &[]);
            say_card(gpu.as_ref());
        }
        if painted + up_to_date == 0 {
            // Nothing could be painted —the screen has not handed a buffer back
            // yet—: try again soon. Eight milliseconds were more than a whole
            // frame at 165 Hz, and every one of these naps lost one.
            std::thread::sleep(Duration::from_secs_f32((period_ms / 4.0).clamp(1.0, 8.0) / 1000.0));
        } else if painted > 0 && first_frame {
            first_frame = false;
            println!("render · first frame {} ms after starting", crate::clock::since(op.start_time).as_millis());
            if crate::alloc_report::on() {
                // `PLEAMAR_MEMORY_AT=s`: said that long after the first frame instead (3): a window
                // whose scene is read again as it starts (more rows) settles later.
                let at = std::env::var("PLEAMAR_MEMORY_AT").ok().and_then(|v| v.trim().parse::<f64>().ok()).filter(|s| *s >= 0.0).unwrap_or(3.0);
                memory_again_at = Some(crate::clock::now() + Duration::from_secs_f64(at));
                crate::alloc_report::say("the first frame", &memory_parts(&draw, &props, &facts, &texts, compose_memo.as_ref(), &zone_memo));
                say_card(gpu.as_ref());
            }
        }
        // A scene is on screen when a frame of it has been painted with nothing more asked of
        // the workshop: every text and picture in it laid out. A surface that paints nothing (a
        // window hidden) does not keep the logic waiting for ever: it is told after a while.
        if let Some((n, placed, placed_real)) = shown_pending {
            // Nothing asked of the workshop is still on its way: every text and picture this
            // frame drew was there (one not laid out yet is asked for, and drawn as it was).
            let laid_out = !letters.awaited();
            // On the system's clock: a film's moves a frame at a time, and a big scene's texts
            // take more frames to settle than a few seconds of film.
            let late = placed_real.elapsed() >= SHOWN_PATIENCE;
            let _ = placed;
            if painted > 0 && laid_out || late {
                shown_pending = None;
                crate::scene::SCENES_SHOWN.store(n, Ordering::SeqCst);
                let _ = to_logic.send(Event::Shown(n));
                if n > 1 {
                    let seen = crate::scenes::from_file::RELOAD_SEEN.lock().ok().and_then(|s| *s);
                    println!(
                        "reload · the new scene on screen{}: {:.0} ms after it was put in place{}",
                        if late && !(painted > 0 && laid_out) { " (said without a frame painted: none came)" } else { "" },
                        placed_real.elapsed().as_secs_f64() * 1000.0,
                        seen.map_or(String::new(), |s| format!(", {:.0} ms after its files changed", s.elapsed().as_secs_f64() * 1000.0))
                    );
                    // `PLEAMAR_MEMORY=1`: what is live once the new scene is on screen, and the old one let go.
                    if crate::alloc_report::on() {
                        crate::alloc_report::say("a reload", &memory_parts(&draw, &props, &facts, &texts, compose_memo.as_ref(), &zone_memo));
                        say_card(gpu.as_ref());
                        memory_after_reload_at = Some(crate::clock::now() + Duration::from_secs(15));
                    }
                }
            }
        }
        // What the render held of a scene let go (its own parts of it) goes back to the system too.
        crate::scenes::from_file::collect_if_let_go(&mut let_go_seen);
        if memory_after_reload_at.is_some_and(|at| crate::clock::now() >= at) {
            memory_after_reload_at = None;
            crate::alloc_report::say("15 s after a reload", &[]);
        }
        if memory_again_at.is_some_and(|at| crate::clock::now() >= at) {
            memory_again_at = None;
            crate::alloc_report::say("at rest, 3 s after the first frame", &memory_parts(&draw, &props, &facts, &texts, compose_memo.as_ref(), &zone_memo));
            say_card(gpu.as_ref());
            // `PLEAMAR_MEMORY=owners` (to measure only): the render lets go of what it holds, one
            // owner at a time, says what went with each, and the window ends. What is left is
            // other threads' (the text workshop, the logic, the card's driver) and statics.
            if std::env::var("PLEAMAR_MEMORY").is_ok_and(|v| v == "owners") {
                let live = || crate::alloc_report::live().unwrap_or(0) as f64 / 1048576.0;
                let mut said: Vec<(&str, f64)> = Vec::new();
                macro_rules! owner {
                    ($name:literal, $e:expr) => {{
                        let a = live();
                        drop($e);
                        said.push(($name, a - live()));
                    }};
                }
                let start = live();
                owner!("draw list (shape memo, plan, stretches kept, hidden, last frame)", std::mem::take(&mut draw));
                owner!("previous frame", std::mem::take(&mut previous));
                owner!("compose memo", compose_memo.take());
                owner!("compose seen", std::mem::take(&mut compose_seen));
                owner!("zone memo", std::mem::take(&mut zone_memo));
                owner!("z read memo", std::mem::take(&mut z_read));
                owner!("z memo (arrangement)", z_memo.take());
                owner!("readers", std::mem::take(&mut readers));
                owner!("onlookers", std::mem::take(&mut onlookers));
                owner!("props (render)", std::mem::take(&mut props));
                owner!("rule index", std::mem::take(&mut rule_index));
                owner!("rule states", std::mem::take(&mut rules));
                owner!("name index", std::mem::take(&mut names));
                owner!("awake behaviors", std::mem::take(&mut awake));
                owner!("follows", std::mem::take(&mut follows));
                owner!("layers", std::mem::take(&mut layers));
                owner!("agent index", agent_index.take());
                owner!("zone springs", std::mem::take(&mut zs));
                owner!("facts, texts, inside, was_live", (std::mem::take(&mut facts), std::mem::take(&mut texts), std::mem::take(&mut inside), std::mem::take(&mut was_live)));
                owner!("text layouts (by key, by place)", letters.let_go_layouts());
                owner!("screen readers", std::mem::take(&mut screen_readers));
                let a = live();
                let mut s = std::mem::take(&mut scene);
                let origin = s.origin.take();
                drop(s);
                said.push(("the scene (without its origin)", a - live()));
                owner!("the scene's origin (prepared, inputs)", origin);
                owner!("scenes kept to give back", crate::scenes::from_file::let_go_kept());
                owner!("sheets (windows, their gpu parts)", std::mem::take(&mut sheets));
                owner!("gpu", gpu.take());
                println!("memory · owners: {start:.1} MB live before letting go");
                for (n, mb) in &said {
                    println!("memory · owner   {n}: {mb:.2} MB");
                }
                println!("memory · owner   left (other threads, statics): {:.1} MB", live());
                std::process::exit(0);
            }
        }

        // What the texts measured goes into their properties: the coming frame,
        // the box that depends on them already knows it.
        // (Already in the composing, see T12 above; this is what changed in its last pass. A
        // measure taken in the frame keeps it awake one round more all the same: what follows
        // it with a spring has to be told where to go.)
        let measure_changed = take_measurements(&draw.measurements, &mut props) || measured_in_frame;

        if let Some(start) = row_time {
            let ms = start.elapsed().as_secs_f64() * 1000.0;
            println!("rows   · frame {t_total:.3} {ms:.3} ms, {} attached, {} measured, {} texts asked", lazy_rt.total_attaches - lazy_rt.total_detaches, lazy_rt.total_measures, letters.asked());
            let mut said = std::collections::HashSet::new();
            for s in scene.lazy.slots.iter().filter(|s| s.row).filter_map(|s| s.row_scroll) {
                if said.insert(s.0) && let Some(p) = scene.props.get(s.0 as usize) {
                    println!("rows   · list {} at {:.1} going to {:.1}", p.0, props[s.0 as usize].x, props[s.0 as usize].target);
                }
            }
        }
        // ── 4. measure ──────────────────────────────────────────
        //  What was asked to be recorded, frame by frame: it is how you check that an
        //  animation lasts as long as its contract says it lasts.
        if !op.trace.is_empty() {
            if !trace_header_done {
                trace_header_done = true;
                // A name that does not exist was recorded as "?" for the whole
                // measurement, and there was no way of knowing whether it was misspelled or
                // the scene just did not move it. Now it is said, once, with the
                // ones that resemble it: inside a copy the names carry their
                // mark (`px#Hat1`), and nobody could guess that.
                for n in &op.trace {
                    let n = n.as_str();
                    let exists = scene.props.iter().any(|p| p.0 == n) || scene.prop_aliases.iter().any(|a| a.0 == n) || scene.facts.iter().any(|h| h.0 == n) || scene.texts.iter().any(|t| t.0 == n);
                    if !exists {
                        let mut close: Vec<&str> = scene
                            .props
                            .iter()
                            .map(|p| p.0)
                            .chain(scene.facts.iter().map(|h| h.0))
                            .chain(scene.texts.iter().map(|t| t.0))
                            .filter(|c| c.contains(n) || n.contains(*c) || c.split('#').next() == Some(n))
                            .collect();
                        close.sort_unstable();
                        close.dedup();
                        close.truncate(6);
                        let hint = if close.is_empty() { String::new() } else { format!(" · there is {}", close.join(", ")) };
                        println!("record · there is nothing called '{n}'{hint}");
                    }
                }
                println!("ms\t{}", op.trace.join("\t"));
            }
            let values: Vec<String> = op
                .trace
                .iter()
                .map(|n| {
                    let n = n.as_str();
                    if let Some(i) = scene.props.iter().position(|p| p.0 == n).or_else(|| scene.prop_aliases.iter().find(|a| a.0 == n).map(|a| a.1.0 as usize)) {
                        format!("{:.4}", props[i].x)
                    } else if let Some(i) = scene.facts.iter().position(|h| h.0 == n) {
                        format!("{:.4}", facts[i])
                    } else if let Some(i) = scene.texts.iter().position(|t| t.0 == n) {
                        texts.get(i).cloned().unwrap_or_default()
                    } else {
                        "?".into()
                    }
                })
                .collect();
            println!("{:.1}\t{}", t_total * 1000.0, values.join("\t"));
        }
        if profiling {
            let n = crate::clock::now();
            { let d = (n - prof_t).as_secs_f64() * 1000.0; prof[6] += d; sec[6] += d; }
            prof_t = n;
            let c = thread_cpu_ms();
            prof_cpu[6] += c - prof_c;
            prof_c = c;
        }
        if timing {
            prof_frames += 1;
            // Why this round does not end in rest: each reason, counted.
            let moving = props.maybe_moving().iter().copied().filter(|&k| !props[k as usize].at_rest() && onlookers.seen(k, &compose_seen)).min().map(|k| k as usize);
            for (k, yes) in [alive, something_happened, finger_light != 0.0 || ripple.is_some(), blocked, region_changes, measure_changed, keyboard_changed, moving.is_some()].into_iter().enumerate() {
                prof_awake[k] += yes as u32;
            }
            if let Some(k) = moving {
                prof_moving = Some(k);
            }
            // (Why the next one begins, unless this one rests.)
            let going = if something_happened {
                "something happened".to_owned()
            } else if let Some(w) = alive_by.iter().find(|w| !w.starts_with("(not for)")).filter(|_| alive) {
                w.clone()
            } else if let Some(k) = moving {
                format!("{} moving", scene.props[k].0)
            } else if alive {
                "something alive".to_owned()
            } else {
                "a light, a region, a measure, the keyboard".to_owned()
            };
            wakes.end(going);
            for w in alive_by.drain(..) {
                if prof_alive_by.len() < 8 && !prof_alive_by.contains(&w) {
                    prof_alive_by.push(w);
                }
            }
            if prof_frames >= 300 {
                let f = prof_frames as f64;
                let why: Vec<String> = ["something alive", "something happened", "a light", "the logic busy", "regions", "a measure", "the keyboard", "a property moving"].iter().zip(prof_awake).filter(|(_, n)| *n > 0).map(|(w, n)| format!("{w} {n}")).collect();
                if !why.is_empty() {
                    println!(
                        "timing · awake, of 300 rounds: {}{}{}",
                        why.join(" · "),
                        prof_moving.take().map_or(String::new(), |k| format!(" ({})", scene.props[k].0)),
                        if prof_alive_by.is_empty() { String::new() } else { format!(" · alive: {}", std::mem::take(&mut prof_alive_by).join(", ")) }
                    );
                }
                if prof_unseen > 0 {
                    println!("timing · moving on its own with nobody to see it (it does not keep the scene awake): up to {} in a round", std::mem::take(&mut prof_unseen));
                }
                prof_awake = [0; 8];
                println!("timing · what began each of 300 rounds (and of those, how many gave a frame to the compositor): {}", wakes.said());
                println!(
                    "timing · {:.0} rounds, {:.0} windows' frames and {:.0} paintings a second · per round: input {:.2} · rules and springs {:.2} · windows' frames to the card {:.2} · compose {:.2} · regions {:.2} · paint {:.2} · rest {:.2} ms",
                    f / crate::clock::since(prof_since).as_secs_f64(), prof_window_frames as f64 / crate::clock::since(prof_since).as_secs_f64(), prof_painted as f64 / crate::clock::since(prof_since).as_secs_f64(), prof[0] / f, (prof[1] + prof[2]) / f, prof[7] / f, prof[3] / f, prof[4] / f, prof[5] / f, prof[6] / f
                );
                println!(
                    "timing · CPU per round: input {:.2} · rules and springs {:.2} · windows' frames to the card {:.2} · compose {:.2} · regions {:.2} · paint {:.2} · rest {:.2} ms",
                    prof_cpu[0] / f, (prof_cpu[1] + prof_cpu[2]) / f, prof_cpu[7] / f, prof_cpu[3] / f, prof_cpu[4] / f, prof_cpu[5] / f, prof_cpu[6] / f
                );
                println!("timing · properties written a round: {:.0}; that may be moving now: {}", props.writes as f64 / f, props.maybe_moving().len());
                props.writes = 0;
                println!("timing · compose, CPU in laps (ms a round): {}", laps[16..24].iter().map(|l| format!("{:.2}", l / f)).collect::<Vec<_>>().join(" · "));
                println!("timing · before the behaviors, CPU in laps (ms a round): {}", laps[24..28].iter().map(|l| format!("{:.2}", l / f)).collect::<Vec<_>>().join(" · "));
                println!("timing · compose inside (ms a round): {}", draw.inside_ns.iter().map(|n| format!("{:.2}", *n as f64 / 1e6 / f)).collect::<Vec<_>>().join(" · "));
                draw.inside_ns = [0; 8];
                println!("timing · rules and springs, CPU in laps (ms a round): {}", laps[..15].iter().map(|l| format!("{:.2}", l / f)).collect::<Vec<_>>().join(" · "));
                laps = [0.0; 28];
                println!("timing · behaviors a round: {:.0} of their order walked, {:.0} visited, {:.0} that act every round (of {})", beh_counts[0] as f64 / f, beh_counts[1] as f64 / f, beh_counts[2] as f64 / f, scene.behaviors.len());
                beh_counts = [0; 3];
                println!("timing · behaviors visited a round, by kind: {}", std::mem::take(&mut beh_kinds).iter().map(|(k, n)| format!("{k} {:.0}", *n as f64 / f)).collect::<Vec<_>>().join(" · "));
                let mut names: Vec<_> = std::mem::take(&mut beh_names).into_iter().collect();
                names.sort_by(|a, b| b.1.cmp(&a.1));
                println!("timing · binds and spins visited a round, by name: {}", names.iter().take(10).map(|(k, n)| format!("{k} {:.0}", *n as f64 / f)).collect::<Vec<_>>().join(" · "));
                println!("timing · nobody sees them, asleep: {} blinks and waves, {} binds (worked out again {} times in 300 rounds, {} woken)", sleepers.count, sleepers.binds_count, std::mem::take(&mut sleepers.worked_out), std::mem::take(&mut sleepers.woken));
                let mut by: Vec<_> = props.writers.drain().collect();
                by.sort_by(|a, b| b.1.cmp(&a.1));
                for (w, n) in by.iter().take(6) {
                    println!("timing · written by {}:{} {:.0} a round", w.file(), w.line(), *n as f64 / f);
                }
                // How much of the drawing was copied from the frame before instead of being put together.
                if stretches_copied + stretches_made > 0 {
                    println!(
                        "timing · stretches of the drawing, in 300 rounds: {stretches_copied} copied from the frame before, {stretches_made} put together ({:.0} % copied)",
                        100.0 * stretches_copied as f64 / (stretches_copied + stretches_made) as f64
                    );
                    (stretches_copied, stretches_made) = (0, 0);
                }
                // What the sections above leave out: a round that looks cheap and is not.
                if prof_outside[0] + prof_outside[1] > 0.3 * f {
                    let arrived: Vec<String> = ["frames shown", "the mouse elsewhere", "the mouse", "facts", "texts", "the logic's orders", "texts shaped", "pictures of what is behind", "windows", "other"].iter().zip(prof_arrived).filter(|(_, n)| *n > 0).map(|(w, n)| format!("{w} {n}")).collect();
                    println!("timing · CPU per round outside those: what has arrived {:.2} · waiting its turn {:.2} ms · arrived, in 300 rounds: {}", prof_outside[0] / f, prof_outside[1] / f, arrived.join(", "));
                }
                // The facts and texts that arrive most: a service that says the same thing
                // a hundred times a second is found by its name.
                let mut most: Vec<(&str, u32)> = prof_named.drain().filter(|(_, n)| *n >= 30).collect();
                most.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
                most.truncate(8);
                if !most.is_empty() {
                    println!("timing · told most, in 300 rounds: {}", most.iter().map(|(w, n)| format!("{w} {n}")).collect::<Vec<_>>().join(", "));
                }
                prof_arrived = [0; 10];
                prof_outside = [0.0; 2];
                prof_since = crate::clock::now();
                prof_window_frames = 0;
                prof_painted = 0;
                prof = [0.0; 8];
                prof_cpu = [0.0; 8];
                prof_frames = 0;
            }
        }
        let ms = dt * 1000.0;
        // (Measurement only, `PLEAMAR_BENCH_ROUNDS`: each round's own work, without what it waited, for p95 and max.)
        {
            static BENCH: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            if *BENCH.get_or_init(|| std::env::var_os("PLEAMAR_BENCH_ROUNDS").is_some()) && !first_frame {
                println!("bench · round {:.3} ms · sections {} · before {} · laps {}", (ms - waited_ms).max(0.0), sec.map(|x| format!("{x:.1}")).join("/"), sec_before.map(|x| format!("{x:.1}")).join("/"), crate::laps::take());
            }
        }
        // A permanent telltale: any frame that goes over two periods, with its time.
        // Not a frame that waited out a slower pace on purpose (a scene's `rate: 12` at rest, the one
        // paint a second of a surface the compositor is not showing): those filled the log with a
        // "slow frame" for every frame, tens of thousands of lines an hour, and hid the real ones.
        if ms - waited_ms > period_ms * 2.4 && !first_frame && cycle.dts.len() > 1 && !op.no_vsync && !op.naive {
            if profiling {
                println!(
                    "render · slow frame: {ms:.0} ms at {t_total:.2} s · input {:.1} · rules {:.1} · windows' frames {:.1} · compose {:.1} · regions {:.1} · waiting its turn {sec_wait:.1} · paint {:.1} · rest {:.1} ms · before it: resting {:.1} · the logic's answer {:.1} · what arrived {:.1} ({sec_messages} messages) · {rounds_apart:.1} ms since the round before, which took: before it {:.1} · input {:.1} · rules {:.1} · windows' frames {:.1} · compose {:.1} · regions {:.1} · waiting its turn {before_wait:.1} · paint {:.1} · rest {:.1} ms",
                    sec[0], sec[1] + sec[2], sec[7], sec[3], sec[4], sec[5], sec[6], sec_before[0], sec_before[1], sec_before[2],
                    before_before.iter().sum::<f64>(), before_sec[0], before_sec[1] + before_sec[2], before_sec[7], before_sec[3], before_sec[4], before_sec[5], before_sec[6]
                );
            } else {
                println!("render · slow frame: {ms:.0} ms at {t_total:.2} s");
            }
        }
        if timing {
            if sec[1] + sec[2] + sec[3] > 15.0 {
                eprintln!(
                    "timing · a long round: rules and springs {:.1} · compose {:.1} ms · came in: {:?} · sleepers woken {} (allowed {}, waits/watchers/queries {}, hold {}) · behaviors visited {} · properties written {} · stretches copied {} made {} ({}) · scene generation {}",
                    sec[1] + sec[2], sec[3], round_in, round_sleep.0, round_sleep.1, round_sleep.2, round_sleep.3, round_visited, props.writes.saturating_sub(round_writes), draw.copied.0, draw.copied.1, draw.copy_off, lazy_rt.generation
                );
            }
            round_in.clear();
            round_visited = 0;
            round_writes = props.writes;
        }
        if let Some(m) = meter.as_mut() {
            // The springs moving where something sees them kept this round going too.
            for &k in props.maybe_moving() {
                if !props[k as usize].at_rest() && onlookers.seen(k, &compose_seen) {
                    m.awake(k as usize);
                }
            }
            m.end_round(meter_drew);
        }
        if let Some(p) = &mut probe {
            // What kept this round going, by name: what moved on its own and the springs moving,
            // where something sees them; and a logic that hears every frame.
            let mut why: Vec<(&str, &str)> = probe_moving.iter().map(|&(w, k)| (w, &scene.props[k].0[..])).collect();
            for &k in props.maybe_moving() {
                if why.len() < 48 && !props[k as usize].at_rest() && onlookers.seen(k, &compose_seen) {
                    why.push(("spring", &scene.props[k as usize].0[..]));
                }
            }
            if plays && !film_only {
                why.push(("the logic", "hears every frame"));
            }
            p.moving(why);
            // What the screen gives: the monitor that sets the pace, if it says.
            let pace = sheets.iter().find(|l| l.drives_pace && l.open && l.mhz > 0).map_or(period_ms, |l| 1_000_000.0 / l.mhz as f32);
            let mut s = [0f32; crate::probe::SECTIONS];
            for (k, v) in sec.iter().enumerate() {
                s[k] = *v as f32;
            }
            s[5] = (sec[5] - sec_paced).max(0.0) as f32;
            s[8] = (sec_wait + sec_paced) as f32;
            p.round(!first_frame && !cycle.dts.is_empty() && !op.no_vsync, ms, pace, s, blocked);
        }
        before_sec = sec;
        before_wait = sec_wait;
        before_before = sec_before;
        sec = [0.0; 8];
        sec_wait = 0.0;
        sec_paced = 0.0;
        history.copy_within(1.., 0);
        history[119] = if blocked { -ms } else { ms };
        cycle.dts.push(ms);
        cycle.waited_ms += waited_ms;
        if !op.no_vsync && !op.naive && !blocked {
            // The LEARNT period is no good here: a scene that is always
            // late teaches it that the screen gives 28 ms and then it is never
            // late. It is compared with the monitor's real refresh.
            let mut real = sheets.iter().find(|l| l.drives_pace).map_or(16.7, |l| 1_000_000.0 / l.pace_mhz() as f32);
            if rate_now > 0 {
                real = real.max(1000.0 / rate_now as f32);
            }
            cycle.watch(real);
        }
        if blocked {
            cycle.frames_blocked += 1;
            cycle.max_blocked = cycle.max_blocked.max(ms);
        }
        // The screen's period, learnt from the first good frames.
        if frames_for_period < 40 && ms > 3.0 && ms < 40.0 {
            frames_for_period += 1;
            if frames_for_period == 40 {
                let mut o: Vec<f32> = cycle.dts.iter().copied().filter(|m| *m > 3.0 && *m < 40.0).collect();
                o.sort_by(|a, b| a.total_cmp(b));
                if !o.is_empty() {
                    period_ms = o[o.len() / 2];
                }
            }
        }

        // ── 5. is anything still moving? ────────────────────────
        if op.no_vsync && cycle.dts.len() >= 600 {
            cycle.close();
        }
        // A spring nobody sees does not keep it going either: it is put where it was going.
        let still = !op.no_vsync
            && !alive
            && !something_happened
            && finger_light == 0.0
            && ripple.is_none()
            && !blocked
            && !region_changes
            && !measure_changed
            && !keyboard_changed
            && props.maybe_moving().iter().all(|&k| props[k as usize].at_rest() || !onlookers.seen(k, &compose_seen));
        if still && film_only && check_shortcuts {
            rests_until = Some(appointments.iter().min().copied().unwrap_or(now + Duration::from_secs(3600)));
        }
        if still && !film_only {
            props.settle_all();
            if clock_speed > 0.0 {
                clock_owed = Some((seen, clock_speed));
            }
            cycle.close();
            next_appointment = appointments.iter().min().copied();
            // A sheet still waiting for its card: woken to ask again.
            if let Some(at) = card_again_at {
                next_appointment = Some(next_appointment.map_or(at, |a| a.min(at)));
            }
            // A reader still owed what changed: woken for it.
            if reader_dirty && screen_readers.listening() {
                next_appointment = Some(next_appointment.map_or(reader_next, |a| a.min(reader_next)));
            }
            resting = true;
            if timing {
                wakes.rest(&appointments, next_appointment);
            }
            if let Some(p) = &mut probe {
                p.rest();
            }
            // Still now: if something overflowed, this is what stays watching.
            draw.report_pending();
        }
    }
}

/// How much a list that sticks to its end (`stick: end`) may grow, at rest at its end, to follow it in one frame
/// instead of with its spring: a line or two of text (P15). A new message, a picture, travels.
const STICK_FOLLOWS_AT_ONCE: f32 = 40.0;
/// How long a frame waits for the workshop to lay out a text whose box depends on it and
/// that has nothing yet to show (T12). A line takes it well under a millisecond, a long
/// reply in markdown one or two; past this the frame goes without it, as before.
const MEASURE_PATIENCE: Duration = Duration::from_millis(4);
/// How long a scene put in place waits for a frame of it painted with its texts laid out before
/// the logic is told it is on screen all the same (a window hidden paints nothing).
const SHOWN_PATIENCE: Duration = Duration::from_secs(3);

/// What the texts measured, into their properties. Whether any changed.
fn take_measurements(measurements: &[(crate::scene::PropId, f32)], props: &mut Props) -> bool {
    let mut changed = false;
    for (p, v) in measurements {
        if (props[p.0 as usize].x - v).abs() > 0.01 {
            props[p.0 as usize].set(*v);
            changed = true;
        }
    }
    changed
}

/// What is bound (`let`s, a layout's sums, a sort, a keyed list's places), worked out again
/// for what changed since the pass after the springs: the measures a composing has just
/// taken, so the drawing put together again places the boxes around them where they go.

/// A blink's or a wave's round (they act every round, whatever changed): what it moves, now.
/// The behaviors' own walk does it, and so does a blink or a wave woken because something
/// has just come to see what it moves (`Sleepers`).
#[allow(clippy::too_many_arguments)]
fn blink_or_wave(
    behavior: &Behavior,
    k: usize,
    props: &mut Props,
    facts: &[f32],
    blinks: &mut std::collections::HashMap<usize, (Instant, Option<Instant>)>,
    rng: &mut Rng,
    now: Instant,
    dt: f32,
    t_total: f32,
    reduced_motion: bool,
    from_a_gesture: &[PropId],
    moved_by: &mut Vec<(PropId, &'static str)>,
    blink_wakes: &mut Vec<(PropId, Instant)>,
    step: bool,
    write: bool,
) -> Option<Instant> {
    match behavior {
        Behavior::Blink { prop, every, duration } => {
            if !blinks.contains_key(&k) {
                blinks.insert(k, (now + Duration::from_secs_f32(rng.between(every.0, every.1) * 0.6), None));
            }
            let (next, since) = blinks.get_mut(&k).expect("just put");
            // (`step` false: a blink asleep that kept its appointment earlier in this same round,
            // and has just been woken: only what it moves is written, as it is.)
            if !step {
                let closing = since.filter(|_| !reduced_motion && !from_a_gesture.contains(prop));
                if write && !from_a_gesture.contains(prop) {
                    props[prop.0 as usize].set(closing.map_or(1.0, |d| (2.0 * ((now - d).as_secs_f32() / duration) - 1.0).abs().powf(1.6)));
                    if closing.is_some() {
                        moved_by.push((*prop, "blink"));
                    }
                }
                let due = blink_due(behavior, &(*next, *since)).unwrap_or(*next);
                if write {
                    blink_wakes.push((*prop, due));
                }
                return Some(due);
            }
            // While a gesture is leading this same pose by the hand, the ambient
            // keeps quiet: the gesture already says what the eyelids do. And its clock
            // stops with it, so that when it ends it does not suddenly fire what was
            // due halfway through the gesture.
            if from_a_gesture.contains(prop) {
                *next += Duration::from_secs_f32(dt);
                *since = None;
                return Some(*next);
            }
            // With reduced motion the ambient keeps quiet: a blink
            // stays with the eye open. Springs settle and gestures
            // show their still face; what goes on its own and in a loop is exactly
            // what must not keep going round.
            if reduced_motion {
                *since = None;
                if write {
                    props[prop.0 as usize].set(1.0);
                }
                return Some(*next);
            }
            if since.is_none() && now >= *next {
                *since = Some(now);
            }
            if let Some(d) = *since {
                let t = (now - d).as_secs_f32() / duration;
                if t >= 1.0 {
                    *since = None;
                    // The period is counted from start to start: "every 5.2 s" is
                    // that, not 5.2 s **after** closing the eye.
                    let following = d + Duration::from_secs_f32(rng.between(every.0, every.1));
                    *next = following.max(now);
                    if write {
                        props[prop.0 as usize].set(1.0);
                    }
                } else if write {
                    props[prop.0 as usize].set((2.0 * t - 1.0).abs().powf(1.6));
                    moved_by.push((*prop, "blink"));
                }
            }
            // Halfway through, when it ends (seen, the rounds go on anyway; unseen,
            // that is when it opens the eye again); otherwise, when the next one starts.
            let due = blink_due(behavior, &(*next, *since)).unwrap_or(*next);
            if write {
                blink_wakes.push((*prop, due));
            }
            Some(due)
        }
        Behavior::Wave { prop, frequency, amplitude } => {
            if from_a_gesture.contains(prop) || !write {
                return None;
            }
            // And a wave stays at its rest —halfway through the journey—, which
            // is where it was when it started.
            if reduced_motion {
                props[prop.0 as usize].set(0.0);
                return None;
            }
            let a = amplitude.eval(Ctx { props: &*props, facts, seen: None });
            props[prop.0 as usize].set(a * (t_total * frequency).sin());
            if a.abs() > 0.01 {
                moved_by.push((*prop, "wave"));
            }
            None
        }
        _ => None,
    }
}

/// What a fact, a text or a property is worth now, as `--say NAME get` asks.
fn query_answer(scene: &Scene, facts: &[f32], texts: &[String], props: &Props, name: &str) -> String {
    let number = |v: f32| if v.fract() == 0.0 { format!("{}", v as i64) } else { format!("{v}") };
    if let Some(i) = scene.facts.iter().position(|h| h.0 == name) {
        // As it would be written: `true`, `critical`, or the number.
        match scene.types.iter().find(|(n, _)| n == name) {
            Some((_, t)) => t.to_text(facts[i]),
            None => number(facts[i]),
        }
    } else if let Some(i) = scene.texts.iter().position(|t| t.0 == name) {
        texts.get(i).cloned().unwrap_or_default()
    } else if let Some(i) = scene.props.iter().position(|p| p.0 == name) {
        number(props[i].x)
    } else {
        format!("? I don't know '{name}'")
    }
}

/// A blink's next appointment: when it ends, halfway through; otherwise, when the next one starts.
fn blink_due(behavior: &Behavior, (next, since): &(Instant, Option<Instant>)) -> Option<Instant> {
    let Behavior::Blink { duration, .. } = behavior else { return None };
    Some(match since {
        Some(d) => *d + Duration::try_from_secs_f32(*duration).unwrap_or_default(),
        None => *next,
    })
}

/// (`PLEAMAR_TIMING`) What began each round: the message or the appointment that woke it, or what
/// the round before left going; and whether it gave the compositor a frame.
#[derive(Default)]
struct Wakes {
    /// What began this round, and what will begin the next.
    began: String,
    next: String,
    painted: bool,
    /// Whose each appointment of the round is: up to how many there were, the name of those.
    marks: Vec<(usize, &'static str)>,
    by: std::collections::HashMap<String, (u32, u32)>,
}

impl Wakes {
    fn begin(&mut self, woken: bool, message: Option<&str>) {
        self.began = match message {
            Some(m) if woken => format!("told {m}"),
            _ => std::mem::take(&mut self.next),
        };
        self.painted = false;
    }
    fn mark(&mut self, appointments: &[Instant], who: &'static str) {
        self.marks.push((appointments.len(), who));
    }
    fn end(&mut self, going: String) {
        let n = self.by.entry(std::mem::take(&mut self.began)).or_default();
        *n = (n.0 + 1, n.1 + self.painted as u32);
        self.next = going;
    }
    fn rest(&mut self, appointments: &[Instant], next: Option<Instant>) {
        let at = appointments.iter().position(|a| Some(*a) == next);
        let who = at.and_then(|k| self.marks.iter().find(|m| k < m.0)).map_or("the screen or a capture", |m| m.1);
        self.next = format!("woken for {who}");
    }
    fn said(&mut self) -> String {
        let mut all: Vec<_> = self.by.drain().collect();
        all.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        all.truncate(10);
        all.iter().map(|(w, (n, p))| format!("{} {n} ({p})", if w.is_empty() { "the start" } else { w })).collect::<Vec<_>>().join(" · ")
    }
}

/// What is made from the scene's `time`: the `let`s it goes into, directly or through others, and
/// the `follow`s, sorts and keyed lists that read it or one of them. With it, how long what
/// anyone sees of the clock stands still is asked of each expression (`Expr::still_until`): the
/// soonest of them all to change is when the clock has to wake the scene, and no round before.
#[derive(Default)]
struct ClockFed {
    /// The behaviors it was worked out for, and the parts that had come and gone by then.
    of: (usize, u64, Option<PropId>),
    lets: std::sync::Arc<crate::scene::ClockLets>,
    others: Vec<u32>,
    /// All that those write.
    written: std::collections::HashSet<u32, ByNumber>,
}

impl ClockFed {
    fn update(&mut self, scene: &Scene, readers: &Readers, generation: u64) {
        let of = (readers.of, generation, scene.clock);
        if self.of == of {
            return;
        }
        self.of = of;
        self.others.clear();
        self.written.clear();
        let mut lets = crate::scene::ClockLets::default();
        let mut gone = std::collections::HashSet::<u32, ByNumber>::default();
        let mut reads: Vec<u32> = scene.clock.iter().map(|p| p.0).collect();
        while let Some(p) = reads.pop() {
            for &k in readers.props.get(p as usize).map_or(&[][..], Vec::as_slice) {
                let Some(b) = scene.behaviors.get(k as usize).filter(|_| gone.insert(k)) else { continue };
                if let Behavior::Bind { prop, to } = b {
                    lets.put(prop.0, to);
                    reads.push(prop.0);
                } else {
                    self.others.push(k);
                }
                for_each_written(b, |w| {
                    self.written.insert(w.0);
                });
            }
        }
        self.lets = std::sync::Arc::new(lets);
    }

    /// The value of the clock at which something seen of what it goes into may change; or who
    /// goes with it all the time.
    fn next(&self, scene: &Scene, onlookers: &mut Onlookers, drawn: &crate::scene::Seen, sleepers: &Sleepers, conditions: &[u32], c: Ctx) -> Result<f32, &'static str> {
        let Some(clock) = scene.clock.map(|p| p.0) else { return Ok(f32::INFINITY) };
        let (moving, mut next) = drawn.clock_reads();
        if moving {
            return Err("the drawing");
        }
        let mut still = |e: &Expr, who: &'static str| match e.still_until(c, clock, &self.lets) {
            Some((_, until)) => {
                next = next.min(until);
                Ok(())
            }
            None => Err(who),
        };
        for p in std::iter::once(clock).chain(self.lets.props()) {
            // Named by a zone, a rule, a surface; or by the condition of a branch.
            if onlookers.outside.get(p as usize).copied().unwrap_or(true) || conditions.binary_search(&p).is_ok() {
                still(&Expr::P(PropId(p)), "a zone, a rule, a surface or a branch")?;
            }
            // By a behavior that is none of these: a wave as tall as it says, a spin as fast.
            for q in onlookers.fed_by(p) {
                if !self.written.contains(&q) && onlookers.seen(q, drawn) {
                    still(&Expr::P(PropId(p)), "a wave, a spin or a gaze")?;
                }
            }
        }
        for &k in &self.others {
            if sleepers.asleep(k as usize) {
                continue;
            }
            let mut seen = false;
            for_each_written(&scene.behaviors[k as usize], |q| seen |= onlookers.seen(q.0, drawn));
            if !seen {
                continue;
            }
            const WHO: &str = "a follow or a list";
            match &scene.behaviors[k as usize] {
                Behavior::Follow { to, .. } => still(to, WHO)?,
                Behavior::Sort { keys, .. } => keys.iter().flatten().try_for_each(|e| still(e, WHO))?,
                Behavior::Places { places, lengths, start, .. } => places.iter().chain(lengths).chain([&**start]).try_for_each(|e| still(e, WHO))?,
                _ => return Err(WHO),
            }
        }
        Ok(next)
    }
}

/// How long the drawing has to have been reading the same before it is found again which of those
/// awake nobody sees (`Sleepers::look`): all of them are gone through, and in a long chat being
/// scrolled that was a frame lost five times a second.
const WORK_OUT_STILL: Duration = Duration::from_millis(200);

/// And with a drawing that never stops reading something else, how often.
const WORK_OUT_EVERY: Duration = Duration::from_secs(3);

/// The blinks and waves nobody sees: what each moves is read by nothing drawn, named by nothing
/// outside the drawing and feeds nothing that is seen. They are left asleep instead of moving
/// every hidden eyelid a round (ola: a face for each agent in each of its rows, every face it
/// could wear drawn in each, all but one hidden: thirteen thousand blinks and waves a round, and
/// as many properties written, for the one face on screen). Worked out again whenever the drawing
/// reads other properties, once rows have stopped coming; one that something comes to see is woken in that round (`look`).
/// A wave is where its clock says whenever it wakes; a blink goes on from its own appointments.
#[derive(Default)]
struct Sleepers {
    /// Up to which of the parts that came and went they have seen (`lazy::Changes`).
    changes: u64,
    /// They were looked at whole (`patch`): all awake until worked out again.
    anew: bool,
    /// The last behavior seen to write each property (`u32::MAX`: none; the one there may be
    /// another since, see `made_by`).
    writer: Vec<u32>,
    /// What the parts that came in read from outside: what makes it wakes before they are gone by.
    asked: Vec<u32>,
    /// A bit for each behavior asleep.
    bits: Vec<u64>,
    /// The properties the drawing read when they were worked out (`None`: not yet).
    seen_for: Option<Vec<u64>>,
    /// What the conditions of the lazy branches read then.
    held_for: Vec<u32>,
    /// A part came or went since the last look.
    came: bool,
    /// Only what came to be seen has been looked at since they were worked out (`look`): some
    /// awake may be seen by nothing any more.
    late: bool,
    /// When they were worked out.
    worked_at: Option<Instant>,
    /// When a part last came or went, or the drawing last read something it had not since then.
    moved_at: Option<Instant>,
    /// The appointments of the blinks asleep (when one starts or ends), soonest first; one that
    /// is no longer its blink's next is let go when it comes up.
    due: std::collections::BinaryHeap<std::cmp::Reverse<(Instant, u32)>>,
    /// Those whose appointment is this round (a bit for each).
    due_bits: Vec<u64>,
    /// (`PLEAMAR_TIMING`) how many are asleep (blinks and waves; binds), how many times they were
    /// worked out, how many woken.
    count: usize,
    binds_count: usize,
    /// Nothing sleeps while something outside reads values as they are (a wait, a watch, `--record`).
    allowed: bool,
    /// Rounds left with nothing asleep: a property asked for is answered then (`pending_queries`).
    hold: u32,
    worked_out: u32,
    woken: u32,
}

impl Sleepers {
    /// The parts that came and went since: what is there now is awake (what was there may have
    /// been asleep), and what it reads will be too (`fit`). The rest sleeps on.
    fn patch(&mut self, behaviors: &[Behavior], rt: &crate::lazy::LazyRuntime) {
        match rt.changes.since(&mut self.changes) {
            Some(parts) => {
                for p in parts {
                    self.came = true;
                    for k in p.block.behaviors.clone() {
                        if let Some(w) = self.bits.get_mut(k >> 6) {
                            *w &= !(1 << (k & 63));
                        }
                        self.note(behaviors, k);
                    }
                    self.asked.extend_from_slice(&p.reads);
                }
            }
            None => {
                self.anew = true;
                self.came = true;
                self.writer.clear();
                for k in 0..behaviors.len() {
                    self.note(behaviors, k);
                }
            }
        }
        self.bits.resize(behaviors.len().div_ceil(64), 0);
        self.due_bits.resize(self.bits.len(), 0);
    }

    /// What behavior `k` writes now.
    fn note(&mut self, behaviors: &[Behavior], k: usize) {
        // (What a part that went leaves in its place.)
        if matches!(behaviors[k], Behavior::Bind { prop: PropId(0), to: Expr::K(_) }) {
            return;
        }
        for_each_written(&behaviors[k], |p| {
            let at = p.0 as usize;
            if self.writer.len() <= at {
                self.writer.resize(at + 1, u32::MAX);
            }
            self.writer[at] = k as u32;
        });
    }

    /// The behavior that writes that property.
    fn made_by(&self, behaviors: &[Behavior], prop: u32) -> Option<usize> {
        let k = *self.writer.get(prop as usize)? as usize;
        let mut writes = false;
        for_each_written(behaviors.get(k)?, |p| writes |= p.0 == prop);
        writes.then_some(k)
    }

    /// All that makes what these read, each once: the behaviors, through the ones they read. Not
    /// past one `enough` says it is for.
    fn makers(&self, behaviors: &[Behavior], mut reads: Vec<u32>, enough: impl Fn(usize) -> bool) -> Vec<usize> {
        // (A bit for each gone by: the place of every row is read by thousands of others.)
        let (mut gone, mut looked) = (vec![0u64; behaviors.len().div_ceil(64)], vec![0u64; self.writer.len().div_ceil(64)]);
        let (mut found, mut facts) = (Vec::new(), Vec::new());
        while let Some(p) = reads.pop() {
            // (One nothing writes may be past the last one written.)
            let Some(&k) = self.writer.get(p as usize) else { continue };
            let k = k as usize;
            let w = &mut looked[p as usize >> 6];
            if *w >> (p & 63) & 1 == 1 {
                continue;
            }
            *w |= 1 << (p & 63);
            if gone.get(k >> 6).is_none_or(|w| w >> (k & 63) & 1 == 1) {
                continue;
            }
            if self.made_by(behaviors, p).is_some() && !enough(k) {
                gone[k >> 6] |= 1 << (k & 63);
                found.push(k);
                facts.clear();
                reads_of_behavior(&behaviors[k], &mut reads, &mut facts);
            }
        }
        found
    }

    /// Those to wake before the behaviors go by (a blink writes what it moves as it stands, a bind
    /// is worked out again), in their order: what a part that came in reads, with all that makes
    /// it; and every one, until worked out again, with another scene or something outside
    /// reading values (`allowed` false).
    fn fit(&mut self, behaviors: &[Behavior], allowed: bool) -> Vec<usize> {
        let mut woken = Vec::new();
        if std::mem::take(&mut self.anew) || (!allowed && self.seen_for.is_some()) {
            for (w, &word) in self.bits.iter().enumerate() {
                let mut word = word;
                while word != 0 {
                    let k = w * 64 + word.trailing_zeros() as usize;
                    word &= word - 1;
                    if k < behaviors.len() {
                        woken.push(k);
                    }
                }
            }
            self.bits.fill(0);
            self.seen_for = None;
            self.count = 0;
            self.binds_count = 0;
            self.due.clear();
            self.asked.clear();
        }
        if !self.asked.is_empty() {
            let asked = std::mem::take(&mut self.asked);
            woken.extend(self.wake(behaviors, asked));
            woken.sort_unstable();
        }
        self.allowed = allowed;
        self.due_bits.clear();
        self.due_bits.resize(self.bits.len(), 0);
        woken
    }

    /// Wakes those asleep that make what these read; which, in their order.
    fn wake(&mut self, behaviors: &[Behavior], reads: Vec<u32>) -> Vec<usize> {
        // (All that makes one awake that could sleep is awake.)
        let can_sleep = |k: usize| matches!(behaviors[k], Behavior::Bind { .. } | Behavior::Blink { .. } | Behavior::Wave { .. });
        let mut woken = self.makers(behaviors, reads, |k| can_sleep(k) && !self.asleep(k));
        woken.retain(|&k| self.asleep(k));
        woken.sort_unstable();
        for &k in &woken {
            self.bits[k >> 6] &= !(1 << (k & 63));
        }
        woken
    }

    /// The blinks asleep whose appointment has come, among those this round goes through.
    fn take_due(&mut self, now: Instant, extra: &mut [u64], behaviors: &[Behavior], blinks: &std::collections::HashMap<usize, (Instant, Option<Instant>)>) {
        while let Some(std::cmp::Reverse((at, k))) = self.due.peek().copied() {
            if at > now {
                break;
            }
            self.due.pop();
            let k = k as usize;
            if self.asleep(k) && blinks.get(&k).is_none_or(|b| Some(at) == blink_due(&behaviors[k], b)) {
                self.due_bits[k >> 6] |= 1 << (k & 63);
                if let Some(e) = extra.get_mut(k >> 6) {
                    *e |= 1 << (k & 63);
                }
            }
        }
    }

    fn due_now(&self, k: usize) -> bool {
        self.due_bits.get(k >> 6).is_some_and(|w| w >> (k & 63) & 1 == 1)
    }

    /// A blink asleep's next appointment.
    fn queue(&mut self, k: usize, at: Option<Instant>) {
        if let Some(at) = at {
            self.due.push(std::cmp::Reverse((at, k as u32)));
        }
    }

    fn asleep(&self, k: usize) -> bool {
        self.bits.get(k >> 6).is_some_and(|w| w >> (k & 63) & 1 == 1)
    }

    /// Whether it is time to find which of those awake nobody sees, put off while rows came.
    fn owed(&self, now: Instant) -> bool {
        let past = |t: Option<Instant>, long: Duration| t.is_none_or(|t| now.saturating_duration_since(t) >= long);
        self.late && (past(self.moved_at, WORK_OUT_STILL) || past(self.worked_at, WORK_OUT_EVERY))
    }

    /// With the drawing that has just been put together, which reads other properties than the last
    /// one looked at: returns those that were asleep and are seen now. Who may fall asleep is the
    /// long part (every one of them, through all that reads it), and it changes nothing on screen:
    /// until the drawing has read the same for a while, only what came to be read is looked at.
    #[allow(clippy::too_many_arguments)]
    fn look(
        &mut self,
        scene: &Scene,
        awake: &AwakeBehaviors,
        onlookers: &mut Onlookers,
        drawn: &Seen,
        blinks: &std::collections::HashMap<usize, (Instant, Option<Instant>)>,
        now: Instant,
        rt: &mut crate::lazy::LazyRuntime,
    ) -> Vec<usize> {
        let came = std::mem::take(&mut self.came);
        // (With none worked out yet all are awake, and that does not wait.)
        let all = !came && (self.seen_for.is_none() || self.owed(now));
        let from = all.then(Instant::now);
        self.late = !all;
        let Some(mut words) = self.seen_for.take() else {
            if all {
                self.worked_at = Some(now);
                onlookers.begin(scene);
                return self.work_out(&scene.behaviors, &awake.always, onlookers, drawn, scene.clock, blinks, now, &awake.binds, rt.slot_props(scene));
            }
            return Vec::new();
        };
        let mut reads = Vec::new();
        drawn.props_besides(&mut words, &mut reads);
        self.seen_for = Some(words);
        if came || !reads.is_empty() {
            self.moved_at = Some(now);
        }
        if came {
            let conditions = rt.slot_props(scene);
            reads.extend(conditions.iter().filter(|p| self.held_for.binary_search(p).is_err()));
            self.held_for.clear();
            self.held_for.extend_from_slice(conditions);
        }
        let mut woken = self.wake(&scene.behaviors, reads);
        // What came to be seen is awake already, so those still asleep go on: only the awake ones
        // are gone through (in a long chat, a few hundred of fifty thousand).
        if all {
            self.worked_at = Some(now);
            onlookers.begin(scene);
            woken.extend(self.work_out(&scene.behaviors, &awake.always, onlookers, drawn, scene.clock, blinks, now, &awake.binds, rt.slot_props(scene)));
            woken.sort_unstable();
            if let Some(t) = from.filter(|_| crate::gpu::timing_enabled()) {
                println!("timing · who may fall asleep: worked out in {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
            }
        }
        static CHECK: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var_os("PLEAMAR_CHECK_SHORTCUTS").is_some());
        if *CHECK {
            onlookers.begin(scene);
            onlookers.hold(rt.slot_props(scene));
            for (k, b) in scene.behaviors.iter().enumerate().filter(|(k, _)| self.asleep(*k)) {
                if let Behavior::Blink { prop, .. } | Behavior::Wave { prop, .. } | Behavior::Bind { prop, .. } = b
                    && onlookers.seen(prop.0, drawn)
                {
                    eprintln!("check · behavior {k} is asleep and seen");
                }
            }
            onlookers.hold(&[]);
        }
        woken
    }

    /// Which of the blinks, waves (`always`, a bit for each) and binds that are awake nobody sees,
    /// with the drawing that has just been put together: they fall asleep. Returns those that fell
    /// asleep once and are seen now (none, but for a clock's).
    #[allow(clippy::too_many_arguments)]
    fn work_out(
        &mut self,
        behaviors: &[Behavior],
        always: &[u64],
        onlookers: &mut Onlookers,
        drawn: &Seen,
        clock: Option<PropId>,
        blinks: &std::collections::HashMap<usize, (Instant, Option<Instant>)>,
        now: Instant,
        binds: &[u32],
        conditions: &[u32],
    ) -> Vec<usize> {
        let mut woken = Vec::new();
        if self.bits.len() != behaviors.len().div_ceil(64) || !self.allowed {
            return woken;
        }
        // What the conditions of the lazy branches read stays awake, with all that makes it: a
        // branch that is not there has nothing drawn that would wake it.
        onlookers.hold(conditions);
        // (Those asleep are known to be unseen: what feeds them is not followed through them.)
        for (w, &word) in self.bits.iter().enumerate() {
            let mut word = word;
            while word != 0 {
                let k = w * 64 + word.trailing_zeros() as usize;
                word &= word - 1;
                if let Some(Behavior::Bind { prop, .. } | Behavior::Blink { prop, .. } | Behavior::Wave { prop, .. }) = behaviors.get(k) {
                    onlookers.answers.insert(prop.0, false);
                }
            }
        }
        self.held_for.clear();
        self.held_for.extend_from_slice(conditions);
        self.worked_out += 1;
        // The `let`s made of what changes (`bind`s) whose property nobody sees: worked out
        // again, in their order, when something comes to see them. From the last one: each is read by
        // later ones, whose answer is known by then, and nothing is followed more than a step.
        self.binds_count = 0;
        for &k in binds.iter().rev() {
            let k = k as usize;
            let Some(Behavior::Bind { prop, .. }) = behaviors.get(k) else { continue };
            let (w, b) = (k >> 6, k & 63);
            if self.bits[w] >> b & 1 == 1 || !onlookers.seen(prop.0, drawn) {
                self.bits[w] |= 1 << b;
                self.binds_count += 1;
            }
        }
        self.count = 0;
        for (w, &word) in always.iter().enumerate().take(self.bits.len()) {
            let mut word = word;
            while word != 0 {
                let b = word.trailing_zeros() as usize;
                word &= word - 1;
                let k = w * 64 + b;
                let Some(Behavior::Blink { prop, .. } | Behavior::Wave { prop, .. }) = behaviors.get(k) else { continue };
                let was = self.bits[w] >> b & 1 == 1;
                let unseen = clock != Some(*prop) && (was || !onlookers.seen(prop.0, drawn));
                if unseen {
                    self.bits[w] |= 1 << b;
                    self.count += 1;
                    // Falling asleep, a blink keeps its next appointment (one never run yet, the
                    // next round: that is when it makes its first).
                    if !was && matches!(behaviors[k], Behavior::Blink { .. }) {
                        let at = blinks.get(&k).and_then(|b| blink_due(&behaviors[k], b)).unwrap_or(now);
                        self.due.push(std::cmp::Reverse((at, k as u32)));
                    }
                } else {
                    self.bits[w] &= !(1 << b);
                    if was {
                        woken.push(k);
                    }
                }
            }
        }
        onlookers.hold(&[]);
        let mut words = self.seen_for.take().unwrap_or_default();
        drawn.props_into(&mut words);
        self.seen_for = Some(words);
        woken
    }
}

#[allow(clippy::too_many_arguments)]
fn rebind(behaviors: &[Behavior], awake: &AwakeBehaviors, walk: &mut BindsWalk, readers: &mut Readers, follows: &mut Follows, props: &mut Props, facts: &mut Facts, absent: &[std::ops::Range<usize>], sleepers: &Sleepers) {
    readers.look(2, behaviors, facts, props, absent);
    let facts: &[f32] = facts;
    let binds = &awake.binds;
    walk.begin(binds, awake.made, readers);
    let mut from = 0;
    while let Some(p) = walk.next(from, binds, readers) {
        from = p + 1;
        let k = binds[p] as usize;
        if !readers.dirty[k] || sleepers.asleep(k) || in_gaps(absent, k) {
            continue;
        }
        match &behaviors[k] {
            Behavior::Bind { prop, to } => {
                let v = follows.kept_or_value(true, k, to, props, facts);
                if props[prop.0 as usize].x.to_bits() != v.to_bits() {
                    readers.touch(*prop);
                }
                props.set(prop.0 as usize, v);
            }
            Behavior::Sort { keys, ord, pos } => run_sort(keys, ord, pos, props.some_mut(ord.iter().chain(pos).map(|p| p.0)), facts, |p| readers.touch(p)),
            Behavior::Places { places, lengths, start, at } => crate::scene::run_places(places, lengths, start, at, props.some_mut(at.iter().map(|p| p.0)), facts, |p| readers.touch(p)),
            _ => {}
        }
    }
    walk.end(readers);
}

/// How long a frame waits for a logic that plays to say where things are now.
const FRAME_PATIENCE: Duration = Duration::from_millis(3);

/// A key by its plain name, for whoever asks what is held: a letter is the
/// same key with Shift and without it.
fn plain_key(name: &str) -> String {
    let mut letters = name.chars();
    match (letters.next(), letters.next()) {
        (Some(c), None) => c.to_lowercase().collect(),
        _ => name.to_owned(),
    }
}

/// A capture of what is behind a sheet arrives: the background is unmixed with the
/// canvas that was presented. If something has changed, it has to be painted again (and
/// after painting it another will be asked for); if not, it watches until something changes behind.
/// A field of several lines, for its keys: its layout (None while it is empty)
/// and whether Enter sends (`send: enter`).
#[derive(Clone, Copy)]
struct Multi<'a> {
    layout: Option<&'a crate::text::Layout>,
    enter_sends: bool,
}

/// Returns whether it has to paint.
/// What changed in a sheet's piece that it has not painted yet (`Sheet::owed_damage`).
/// Past a few dozen boxes, one round them all.
/// The refresh, in millihertz, of the surface that sets the pace (`drives_pace`): 60 Hz if none does.
/// The others' monitors are compared with it.
fn lead_pace_mhz(sheets: impl Iterator<Item = (bool, i32)>) -> i32 {
    sheets.into_iter().find(|s| s.0).map_or(60_000, |s| s.1)
}

/// Whether a copy that does not set the pace skips its round while its last frame has not been shown
/// (`pace_mhz`: its monitor's refresh; `lead_mhz`: that of the one that sets the pace). Only if its
/// monitor is slower, by more than 5 %: two monitors at the same rate are never in step, and
/// waiting for the other's answer made it skip every other round; 59.95 Hz and 60 Hz are the same rate.
fn waits_for_its_last_frame(pace_mhz: i32, lead_mhz: i32) -> bool {
    (pace_mhz as i64) * 100 < (lead_mhz as i64) * 95
}

fn owe(l: &mut Sheet, rects: impl Iterator<Item = [f32; 4]>) {
    l.owed_damage.extend(rects);
    if l.owed_damage.len() > 32 {
        let u = l.owed_damage.iter().fold([f32::MAX, f32::MAX, f32::MIN, f32::MIN], |u, b| [u[0].min(b[0]), u[1].min(b[1]), u[2].max(b[2]), u[3].max(b[3])]);
        l.owed_damage = vec![u];
    }
}

/// `PLEAMAR_TIMING=1`: the boxes of glass that bend (and those a shader reads) on a surface, when they change,
/// and what share of the surface they cover next to the one box that is captured for all of them.
fn glass_regions_said(sheet: impl std::fmt::Debug, bent: &[[i32; 4]], read: &[[i32; 4]], surface: (f32, f32)) {
    // What was said last, per sheet: one for all of them, every sheet's line was new after another's, and a shell of
    // many surfaces said one each frame (a thousand lines a second), glass or none.
    static PREVIOUS: std::sync::Mutex<Option<std::collections::HashMap<String, String>>> = std::sync::Mutex::new(None);
    let all: Vec<[i32; 4]> = bent.iter().chain(read).copied().collect();
    let id = format!("{sheet:?}");
    let mut previous = PREVIOUS.lock().unwrap();
    let previous = previous.get_or_insert_with(Default::default);
    // A sheet that has never had glass says nothing.
    if all.is_empty() && !previous.contains_key(&id) {
        return;
    }
    let area = |b: &[i32; 4]| (b[2] - b[0]).max(0) as f32 * (b[3] - b[1]).max(0) as f32;
    let total: f32 = all.iter().map(area).sum();
    let hull = all.iter().copied().reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]).map_or(0.0, |h| area(&h));
    let whole = (surface.0 * surface.1).max(1.0);
    let boxes: Vec<String> = all.iter().map(|b| format!("[{}, {}, {}, {}]", b[0], b[1], b[2], b[3])).collect();
    let said = format!("{} boxes · {:.1}% of the surface, their hull {:.1}% · {}", all.len(), total / whole * 100.0, hull / whole * 100.0, boxes.join(" "));
    if previous.get(&id) != Some(&said) {
        eprintln!("lens boxes · {id} · {said}");
        previous.insert(id, said);
    }
}

/// `PLEAMAR_TIMING=1`: every 5 s, how many captures of what is behind the glass arrived, how big
/// they were (real pixels, and what share of the surface), to see what a bent frame costs.
fn capture_stats(taken: u64, parts: usize, surface: (f32, f32)) {
    static STATS: std::sync::Mutex<Option<(Instant, u32, u64, f32, usize)>> = std::sync::Mutex::new(None);
    let mut s = STATS.lock().unwrap();
    let (since, n, px, share, most) = s.get_or_insert_with(|| (crate::clock::now(), 0, 0, 0.0, 0));
    *n += 1;
    *px += taken;
    *most = (*most).max(parts);
    *share += taken as f32 / (surface.0 * surface.1).max(1.0);
    if crate::clock::since(*since) >= Duration::from_secs(5) {
        let secs = crate::clock::since(*since).as_secs_f32();
        eprintln!("lens · {:.1} captures a second · {:.2} Mpx each on average · {:.2} Mpx/s · {:.0}% of the surface on average · up to {} parts", *n as f32 / secs, *px as f32 / *n as f32 / 1e6, *px as f32 / secs / 1e6, *share / *n as f32 * 100.0, *most);
        *s = None;
    }
}

fn handle_backdrop(g: &Gpu, sheets: &mut [Sheet], d: Box<crate::platform::Backdrop>) -> bool {
    let Some(l) = sheets.iter_mut().find(|l| l.id == d.sheet) else { return false };
    // The compositor can write its captures straight on the card: a buffer for the next one.
    #[cfg(target_os = "linux")]
    if let Some((fourcc, w, h)) = d.offer {
        make_card_backdrop(g, d.sheet, fourcc, (w, h));
    }
    // One that was watching counts from when it arrives: it was read back now.
    let watched = l.capture == crate::gpu::BackdropCapture::Watching;
    if watched {
        l.capture_taken = crate::clock::now();
    }
    l.capture = crate::gpu::BackdropCapture::Idle;
    l.capture_forced = false;
    l.captures_lost = 0;
    let replaced = std::mem::take(&mut l.watch_replaced);
    if l.lens.is_none() {
        return false;
    }
    if crate::gpu::timing_enabled() {
        // A capture of parts is the parts, not the box they are put together in.
        let px = if d.rects.is_empty() { d.width as u64 * d.height as u64 } else { d.rects.iter().map(|r| r[2] as u64 * r[3] as u64).sum() };
        capture_stats(px, d.rects.len(), l.view.size);
    }
    let painted = g.receive_backdrop(l, *d);
    let new = l.lens.as_ref().is_some_and(|x| x.last_new);
    if replaced {
        crate::lens::watch_replaced_came(new);
    }
    if watched {
        crate::lens::watch_came(new);
    }
    if painted {
        // Only the glass sees it, and the glass is inside the box captured.
        let (o, b) = (l.view.origin, l.asked_box);
        let r = [o.0 + b[0] as f32, o.1 + b[1] as f32, o.0 + (b[0] + b[2]) as f32, o.1 + (b[1] + b[3]) as f32];
        owe(l, [r].into_iter());
        true
    } else {
        // Nothing new: the round watches again, once the interval allows.
        false
    }
}

/// A buffer on the card of that size where the compositor leaves the captures of a sheet (see `CardBackdrop`).
/// If the card or the compositor will not, that sheet stays on shared memory.
#[cfg(target_os = "linux")]
fn make_card_backdrop(g: &Gpu, sheet: u32, fourcc: u32, size: (u32, u32)) {
    use crate::platform::{CardBackdrop, CARD_BACKDROPS, CARD_REFUSED};
    if size.0 == 0 || size.1 == 0 || crate::platform::card_refused(sheet) {
        return;
    }
    if CARD_BACKDROPS.lock().unwrap().as_ref().and_then(|m| m.get(&sheet)).is_some_and(|c| c.size == size && c.fourcc == fourcc) {
        return;
    }
    let refuse = |why: String| {
        println!("render · captures stay in shared memory ({why})");
        CARD_REFUSED.lock().unwrap().push((sheet, crate::clock::now()));
    };
    if !g.device.features().contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF) {
        return refuse("the card does not share its memory with the compositor".into());
    }
    // A buffer made on our card is one the compositor cannot copy into from its own:
    // Hyprland on the Intel of a laptop aborts in Mesa doing so (issue 133). The
    // thumbnails check the same (`answer_thumbnail_wants`).
    if g.compositor_on_another_card() == Some(true) {
        return refuse("the compositor copies on another card".into());
    }
    let layouts = crate::platform::backdrop_layouts(fourcc);
    match crate::dmabuf::export_to_capture(&g.device, size, &layouts) {
        Ok(e) => {
            println!("render · captures of a glass go straight onto the card ({}×{}), the processor never reads them", size.0, size.1);
            let card = std::sync::Arc::new(CardBackdrop { texture: e.texture, fd: e.fd, modifier: e.modifier, planes: e.planes, fourcc, size });
            CARD_BACKDROPS.lock().unwrap().get_or_insert_with(Default::default).insert(sheet, card);
        }
        Err(why) => refuse(why),
    }
}

/// The banner that says that what you have just saved does not compile, with the file, the
/// line and the message. It goes at the top of the main surface, which is where you are
/// looking, and goes away by itself when the scene is fine again. Underneath, the last good
/// scene keeps running: this stops nothing, it only tells.
fn error_banner(message: &str, width: f32) -> Vec<Instr> {
    let width = if width > 0.0 { width } else { 900.0 };
    // The first line is the one that says what is going on; the rest is the finger pointing.
    let said = message.lines().next().unwrap_or(message).trim().to_string();
    let height = 52.0;
    let rect = |x: f32, w: f32, r: f32| Shape::rect(((x + w * 0.5).into(), (height * 0.5).into()), ((w * 0.5).into(), (height * 0.5).into()), r.into());
    vec![
        Instr::Group { shadow: Some(Box::new(Shadow { offset: (0.0.into(), 6.0.into()), blur: 18.0.into(), alpha: 0.45.into(), color: None })) },
        Instr::Shape { shape: Box::new(rect(8.0, width - 16.0, 10.0)), fusion: 0.0.into(), show: None },
        Instr::Fill { paint: color(0.18, 0.05, 0.06).into(), alpha: 1.0.into(), rim: 0.05.into(), light: None, border: None, glass_spec: None },
        // A tab in the colour of errors, on the left: it is read before the text.
        Instr::Group { shadow: None },
        Instr::Shape { shape: Box::new(rect(8.0, 5.0, 2.5)), fusion: 0.0.into(), show: None },
        Instr::Fill { paint: color(0.99, 0.41, 0.33).into(), alpha: 1.0.into(), rim: 0.05.into(), light: None, border: None, glass_spec: None },
        Instr::Text {
            content: Box::new(Content::Literal("this does not compile — the last good scene is still running".into())),
            at: Box::new((26.0.into(), 17.0.into())),
            anchor: (0.0, 0.5),
            width: Some(Expr::from(width - 52.0).into()),
            style: Style::new(10.5, color(0.99, 0.41, 0.33)).weight(600).lines(1).into(),
            alpha: 1.0.into(),
            measure: None,
        },
        Instr::Text {
            content: Box::new(Content::Literal(said)),
            at: Box::new((26.0.into(), 34.0.into())),
            anchor: (0.0, 0.5),
            width: Some(Expr::from(width - 52.0).into()),
            style: Style::new(12.5, color(0.96, 0.96, 0.96)).lines(1).into(),
            alpha: 1.0.into(),
            measure: None,
        },
    ]
}

/// How many monitors are showing something right now: one for each monitor a sheet is on,
/// not one for each surface: the scene's named ones sit on the same monitor as its main
/// one and are not another monitor. The lock's are left out: they go without a
/// `SheetGone`, and their name is the monitor's with " (lock)" after it.
/// A named surface beside the copies of `screens: each` reads `NAME.screen.index`,
/// `.width` and `.height` for its `screen.*` (see the compiler): those of the copy on
/// the monitor it is shown on, which moves when its `screens:` text does. On a monitor
/// without a copy, index -1 (it is none of them) and the scene's `screen.width` and
/// `.height`. Where those names are is found once per scene, not every round.
#[derive(Default)]
struct OwnScreens {
    /// Each such surface: its number, and its three facts (index, width, height).
    surfaces: Vec<(usize, [usize; 3])>,
    /// Each copy: its `screen.K.name` text and its width and height facts.
    copies: Vec<(usize, Option<usize>, Option<usize>)>,
    /// The scene's own `screen.width` and `screen.height`.
    plain: (Option<usize>, Option<usize>),
}

impl OwnScreens {
    fn of(scene: &Scene) -> Self {
        let fact = |n: &str| scene.facts.iter().position(|h| h.0 == n);
        let surfaces = scene
            .surfaces
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.name.is_empty() && !matches!(s.screens, Screens::Number(_)) && !s.lock_screen && s.window.is_none())
            .filter_map(|(k, s)| {
                let [i, w, h] = ["index", "width", "height"].map(|part| fact(&format!("{}.screen.{part}", s.name)));
                Some((k, [i?, w?, h?]))
            })
            .collect::<Vec<_>>();
        if surfaces.is_empty() {
            return Self::default();
        }
        let copies = (0..8)
            .map_while(|c| {
                let t = scene.texts.iter().position(|t| t.0 == format!("screen.{c}.name"))?;
                Some((t, fact(&format!("screen.{c}.width")), fact(&format!("screen.{c}.height"))))
            })
            .collect();
        Self { surfaces, copies, plain: (fact("screen.width"), fact("screen.height")) }
    }

    fn update(&self, sheets: &[Sheet], texts: &[String], facts: &mut Facts) {
        for &(k, [fi, fw, fh]) in &self.surfaces {
            let Some(monitor) = sheets.iter().find(|l| l.view.surface == k && l.view.popup.is_none()).map(|l| l.name.as_str()) else { continue };
            let copy = self.copies.iter().position(|(t, _, _)| texts.get(*t).is_some_and(|v| v == monitor));
            let (index, (w, h)) = match copy {
                Some(c) => (c as f32, (self.copies[c].1, self.copies[c].2)),
                None => (-1.0, self.plain),
            };
            facts[fi] = index;
            if let Some(v) = w.and_then(|i| facts.get(i).copied()) {
                facts[fw] = v;
            }
            if let Some(v) = h.and_then(|i| facts.get(i).copied()) {
                facts[fh] = v;
            }
        }
    }
}

/// A sheet measures `new_size` in the scene's logical pixels now (the system stretched it, or its
/// zoom changed): its canvas follows, a named surface publishes it (`name.width`), and the scene's
/// own surface tells `screen.width` and `screen.height`.
fn sheet_measures(g: &Gpu, l: &mut Sheet, new_size: (f32, f32), scene: &Scene, props: &mut Props, facts: &mut Facts, size: &mut (f32, f32)) {
    // A named surface publishes what it measures.
    if let Some((w, h)) = scene.surfaces.get(l.view.surface).and_then(|s| s.size_props) {
        for (p, v) in [(w, new_size.0), (h, new_size.1)] {
            props[p.0 as usize] = Animated { x: v, v: 0.0, target: v, spring: props[p.0 as usize].spring };
        }
    }
    if l.view.size != new_size {
        l.view.size = new_size;
        g.reconfigure(l, *size);
        if l.view.surface == 0 && l.view.popup.is_none() {
            // What is painted outside the surface does not exist: if the
            // window grows, the frame has to grow with it. The same for a
            // surface that asked for the whole monitor (`size: full`) when
            // its monitor changes mode: it measures what the monitor does now.
            let is_window = scene.surface().window.is_some();
            if is_window || scene.surface().width == 0 {
                size.0 = new_size.0;
            }
            if is_window || scene.surface().height == 0 {
                size.1 = new_size.1;
            }
            let height = if is_window || scene.surface().height == 0 { new_size.1 } else { scene.surface().height as f32 };
            for (k, (name, _)) in scene.facts.iter().enumerate() {
                match *name {
                    "screen.width" => facts[k] = size.0,
                    "screen.height" => facts[k] = height,
                    _ => {}
                }
            }
        }
    }
}

/// The zoom a surface asks for now (`zoom:`): 1 without one, and never past ¼ or 4.
fn zoom_of(s: Option<&Surface>, c: Ctx) -> f32 {
    let z = s.and_then(|s| s.zoom.as_ref()).map_or(1.0, |e| e.eval(c));
    if z.is_finite() && z > 0.0 { z.clamp(0.25, 4.0) } else { 1.0 }
}

/// A point the system said, on the plane as it measures it, on the scene's plane: on a zoomed
/// sheet (`zoom:`) its distance from the sheet's corner is that many times smaller. One outside
/// every sheet (a drag that left the window) goes by the only one there is.
fn unzoomed(sheets: &[Sheet], p: (f32, f32)) -> (f32, f32) {
    if sheets.iter().all(|l| (l.zoom - 1.0).abs() < 1e-4) {
        return p;
    }
    let views: Vec<((f32, f32), (f32, f32), f32)> = sheets.iter().filter(|l| l.view.popup.is_none()).map(|l| (l.view.origin, l.view.size, l.zoom)).collect();
    unzoomed_on(&views, p)
}

/// `unzoomed` over each sheet's corner, size (the scene's) and zoom.
fn unzoomed_on(views: &[((f32, f32), (f32, f32), f32)], p: (f32, f32)) -> (f32, f32) {
    let inside = |v: &&((f32, f32), (f32, f32), f32)| {
        let ((ox, oy), (w, h), z) = **v;
        p.0 >= ox && p.1 >= oy && p.0 < ox + w * z && p.1 < oy + h * z
    };
    let v = views.iter().find(inside).or_else(|| if views.len() == 1 { views.first() } else { None });
    match v {
        Some(&((ox, oy), _, z)) if (z - 1.0).abs() > 1e-4 => (ox + (p.0 - ox) / z, oy + (p.1 - oy) / z),
        _ => p,
    }
}

fn screens_showing(sheets: &[Sheet], surfaces: &[Surface]) -> usize {
    sheets
        .iter()
        .filter(|l| l.view.popup.is_none() && !surfaces.get(l.view.surface).is_some_and(|s| s.lock_screen))
        .map(|l| l.name.as_str())
        .collect::<std::collections::HashSet<_>>()
        .len()
}

/// A single sheet waits for its screen —the one of the fastest monitor— and the others
/// present without blocking. If they all waited, a monitor at 60 Hz would hold back
/// another at 165.
fn assign_pace(g: &Gpu, sheets: &mut [Sheet], size: (f32, f32), no_vsync: bool) {
    // A popup never sets the pace: it comes and goes, and it may be covered.
    // Nor a closed one. And between equals, the first: `max_by_key` keeps the
    // last, which with two surfaces at 60 Hz was the corner one, closed.
    // Nor one the compositor stopped showing (`unseen`), while another open
    // one is shown: waiting on its frames, the whole scene went at one a
    // second, the one on screen too.
    let shown = sheets.iter().any(|l| l.view.popup.is_none() && l.open && !l.unseen);
    let mut fastest: Option<(i32, _)> = None;
    for l in sheets.iter().filter(|l| l.view.popup.is_none() && l.open && (!l.unseen || !shown)) {
        if fastest.is_none_or(|(mhz, _)| l.mhz > mhz) {
            fastest = Some((l.mhz, l.id));
        }
    }
    let fastest = fastest.map(|(_, id)| id);
    for l in sheets.iter_mut() {
        let drives = !no_vsync && Some(l.id) == fastest;
        if l.drives_pace != drives {
            l.drives_pace = drives;
            g.reconfigure(l, size);
        }
    }
}

/// What is selected of a text that can be: its instruction, and the bytes
/// where it was started and where it goes now. While the button is held, the
/// second follows the mouse.
struct TextSelection {
    at: usize,
    anchor: usize,
    cursor: usize,
    dragging: bool,
}

impl TextSelection {
    /// From and to, in order and on letter boundaries of the text as it is now.
    fn bytes(&self, t: &str) -> (usize, usize) {
        let fit = |b: usize| {
            let mut b = b.min(t.len());
            while !t.is_char_boundary(b) {
                b -= 1;
            }
            b
        };
        (fit(self.anchor.min(self.cursor)), fit(self.anchor.max(self.cursor)))
    }
}

/// The word around a byte: letters, digits and what joins them. On anything
/// else, just that character.
fn word_around(t: &str, b: usize) -> (usize, usize) {
    let is_word = |c: char| c.is_alphanumeric() || c == '_' || c == '\'' || c == '’';
    let b = (0..=b.min(t.len())).rev().find(|k| t.is_char_boundary(*k)).unwrap_or(0);
    let Some(here) = t[b..].chars().next() else { return (b, b) };
    if !is_word(here) {
        return (b, b + here.len_utf8());
    }
    let start = t[..b].char_indices().rev().take_while(|(_, c)| is_word(*c)).last().map_or(b, |(k, _)| k);
    let end = t[b..].char_indices().find(|(_, c)| !is_word(*c)).map_or(t.len(), |(k, _)| b + k);
    (start, end)
}

/// Where Ctrl+Left goes from `b` (and what Ctrl+Backspace takes): back over what
/// is not a word, then over the word before it.
fn word_left(t: &str, b: usize) -> usize {
    let is_word = |c: char| c.is_alphanumeric() || c == '_' || c == '\'' || c == '’';
    let mut k = b.min(t.len());
    let mut seen_word = false;
    for (i, c) in t[..k].char_indices().rev() {
        if is_word(c) {
            seen_word = true;
        } else if seen_word {
            break;
        }
        k = i;
    }
    k
}

/// Where Ctrl+Right goes from `b` (and what Ctrl+Delete takes): on over what is
/// not a word, then to the end of the word after it.
fn word_right(t: &str, b: usize) -> usize {
    let is_word = |c: char| c.is_alphanumeric() || c == '_' || c == '\'' || c == '’';
    let b = b.min(t.len());
    let mut seen_word = false;
    for (i, c) in t[b..].char_indices() {
        if is_word(c) {
            seen_word = true;
        } else if seen_word {
            return b + i;
        }
    }
    t.len()
}

/// The field being typed into: which text, where the cursor is and from where it was
/// selected. In bytes, always on the boundary of a letter.
struct Editing {
    field: usize,
    cursor: usize,
    anchor: usize,
    history: History,
    /// What an input method is composing at the cursor (not yet written), and
    /// its own cursor or selection inside it.
    preedit: Option<(String, Option<(usize, usize)>)>,
    /// Its `@name`s are one piece each (`mentions:`): erased whole, gone over at once.
    mentions: bool,
    /// What a paste about to be done writes: the clipboard as it was read for
    /// the logic's `paste:` (None inside: no text, nothing is written).
    pending_paste: Option<Option<String>>,
}

/// What a field can undo and redo. Letters typed in a row are one step per word,
/// deletes in a row one step, and anything else (a paste, a cut, a word deleted
/// with Ctrl, writing over a selection) a step of its own; moving the cursor
/// closes the step that was open. A secret field keeps none of it, so no copy of
/// what it hides is left behind.
#[derive(Default)]
struct History {
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    /// What the field held after the last edit made here. If it holds anything
    /// else when a key arrives, someone else (the logic, a rule) wrote it, and
    /// what is remembered would undo their words: it is forgotten.
    left: Option<String>,
    /// The step still open, which the next edit of its kind joins.
    open: Option<Run>,
    /// The kind of the edit the key being handled made, if it can join one.
    this: Option<Run>,
}

/// As many steps back as a field remembers.
const UNDO_STEPS: usize = 128;

struct Snapshot {
    text: String,
    cursor: usize,
    anchor: usize,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Run {
    /// Letters typed, and whether the last one was a space: a letter after a
    /// space starts the next word, and with it the next step.
    Typing { spaced: bool },
    Erasing,
}

enum KeyOutcome {
    Changed,
    Moved,
    Submitted,
    Unhandled,
}

impl Editing {
    fn at(field: usize, cursor: usize, anchor: usize) -> Self {
        Editing { field, cursor, anchor, history: History::default(), preedit: None, mentions: false, pending_paste: None }
    }

    /// The cursor put somewhere by hand (a click): the step that was open closes.
    fn moved_to(&mut self, cursor: usize, anchor: usize) {
        self.cursor = cursor;
        self.anchor = anchor;
        self.history.open = None;
    }

    /// What an input method did, in the protocol's order: what it takes back
    /// around the cursor, what it writes, and what it is still composing.
    /// Its writing goes through the keys' own path, so Ctrl+Z takes it back.
    /// Whether the field's text changed.
    fn ime(&mut self, t: &mut String, i: crate::platform::ImeInput, secret: bool) -> bool {
        self.preedit = None;
        let before = t.clone();
        self.cursor = self.cursor.min(t.len());
        self.anchor = self.anchor.min(t.len());
        // Taking letters back and writing others (a word corrected) is one thing
        // it did: one step, which goes back to where the cursor was.
        let one_step = (i.delete != (0, 0) && !secret).then(|| {
            let h = &mut self.history;
            h.open = None;
            // Room for the two it may push, so neither shifts the other out.
            while h.undo.len() > UNDO_STEPS - 2 {
                h.undo.remove(0);
            }
            (h.undo.len(), self.cursor, self.anchor)
        });
        if i.delete != (0, 0) {
            let mut a = self.cursor.saturating_sub(i.delete.0);
            while !t.is_char_boundary(a) {
                a -= 1;
            }
            let mut b = (self.cursor + i.delete.1).min(t.len());
            while !t.is_char_boundary(b) {
                b += 1;
            }
            self.anchor = a;
            self.cursor = b;
            self.handle_key(t, "BackSpace", None, Mods::default(), secret, None);
        }
        if let Some(c) = i.commit {
            self.handle_key(t, "type", Some(&c), Mods::default(), secret, None);
        }
        if let Some((n, cursor, anchor)) = one_step {
            let h = &mut self.history;
            h.undo.truncate(n + 1);
            if let Some(s) = h.undo.get_mut(n) {
                s.cursor = cursor;
                s.anchor = anchor;
            }
            h.open = None;
        }
        self.preedit = i.preedit;
        *t != before
    }

    /// One step back (`redo` false) or forward again.
    fn step(&mut self, t: &mut String, redo: bool) -> KeyOutcome {
        let h = &mut self.history;
        let Some(to) = (if redo { h.redo.pop() } else { h.undo.pop() }) else { return KeyOutcome::Moved };
        let here = Snapshot { text: std::mem::replace(t, to.text), cursor: self.cursor, anchor: self.anchor };
        if redo { h.undo.push(here) } else { h.redo.push(here) }
        self.cursor = to.cursor.min(t.len());
        self.anchor = to.anchor.min(t.len());
        h.open = None;
        h.left = Some(t.clone());
        KeyOutcome::Changed
    }

    /// A key, with what it changed remembered so it can be undone.
    /// `secret`: a field whose letters are hidden is one word, for Ctrl and its
    /// arrows and deletes, so that where they stop says nothing of what it holds;
    /// and it remembers nothing to undo.
    /// `lines`: a field of several lines, with its layout (None while empty) and what Enter does:
    /// Enter writes a line break, Ctrl+Enter sends, and the arrows go by line.
    fn handle_key(&mut self, t: &mut String, name: &str, typed: Option<&str>, m: Mods, secret: bool, lines: Option<Multi>) -> KeyOutcome {
        if secret || self.history.left.as_deref().is_some_and(|l| l != t.as_str()) {
            self.history = History::default();
        }
        if m.ctrl && !m.alt && !m.logo {
            match name {
                "z" | "Z" if !m.shift => return if secret { KeyOutcome::Moved } else { self.step(t, false) },
                "z" | "Z" | "y" | "Y" => return if secret { KeyOutcome::Moved } else { self.step(t, true) },
                _ => {}
            }
        }
        let before = (!secret).then(|| Snapshot { text: t.clone(), cursor: self.cursor, anchor: self.anchor });
        self.history.this = None;
        let outcome = self.apply(t, name, typed, m, secret, lines);
        let h = &mut self.history;
        let this = h.this.take();
        match (&outcome, before) {
            (KeyOutcome::Changed, Some(before)) if before.text != *t => {
                let joins = match (h.open, this) {
                    (Some(Run::Erasing), Some(Run::Erasing)) => true,
                    // A letter after a space is the next word.
                    (Some(Run::Typing { spaced }), Some(Run::Typing { spaced: now })) => !spaced || now,
                    _ => false,
                };
                if !joins {
                    if h.undo.len() == UNDO_STEPS {
                        h.undo.remove(0);
                    }
                    h.undo.push(before);
                }
                h.redo.clear();
                h.open = this;
                h.left = Some(t.clone());
            }
            (KeyOutcome::Moved, _) => h.open = None,
            _ => {}
        }
        outcome
    }

    fn selection(&self) -> (usize, usize) {
        (self.cursor.min(self.anchor), self.cursor.max(self.anchor))
    }

    fn delete_selection(&mut self, t: &mut String) -> bool {
        let (a, b) = self.selection();
        t.replace_range(a..b, "");
        self.cursor = a;
        self.anchor = a;
        b > a
    }

    /// What a key does to the field, without the history (see `handle_key`).
    fn apply(&mut self, t: &mut String, name: &str, typed: Option<&str>, m: Mods, secret: bool, lines: Option<Multi>) -> KeyOutcome {
        let word_left = |t: &str, b: usize| if secret { 0 } else { word_left(t, b) };
        let word_right = |t: &str, b: usize| if secret { t.len() } else { word_right(t, b) };
        self.cursor = self.cursor.min(t.len());
        self.anchor = self.anchor.min(t.len());
        let before = |t: &str, b: usize| t[..b].char_indices().next_back().map_or(0, |c| c.0);
        let after = |t: &str, b: usize| t[b..].chars().next().map_or(t.len(), |c| b + c.len_utf8());
        let move_to = |me: &mut Self, a: usize| {
            me.cursor = a;
            if !m.shift {
                me.anchor = a;
            }
            KeyOutcome::Moved
        };
        // With Shift down the letter comes capital (Ctrl+Shift+V, as in a terminal),
        // and Shift+Insert, Ctrl+Insert and Shift+Delete are the old way to paste,
        // copy and cut: all of them do the same here.
        let lower;
        let (name, m) = match name {
            n if m.ctrl && n.len() == 1 => {
                lower = n.to_ascii_lowercase();
                (lower.as_str(), m)
            }
            "Insert" if m.shift && !m.ctrl => ("v", Mods { ctrl: true, shift: false, ..m }),
            "Insert" if m.ctrl && !m.shift => ("c", m),
            "Delete" if m.shift && !m.ctrl => ("x", Mods { ctrl: true, shift: false, ..m }),
            n => (n, m),
        };
        match name {
            "a" if m.ctrl => {
                self.anchor = 0;
                self.cursor = t.len();
                KeyOutcome::Moved
            }
            "c" | "x" if m.ctrl => {
                let (a, b) = self.selection();
                if b > a {
                    crate::platform::clipboard_write(&t[a..b]);
                }
                if name == "x" && self.delete_selection(t) { KeyOutcome::Changed } else { KeyOutcome::Moved }
            }
            "v" if m.ctrl => {
                // Nothing to write (a picture copied): the key goes on to the
                // scene's rules and logic, which may take the picture.
                let pasted = match self.pending_paste.take() {
                    Some(read) => read,
                    None => crate::platform::clipboard_read(),
                };
                let Some(pasted) = pasted.filter(|p| !p.is_empty()) else { return KeyOutcome::Unhandled };
                // A field of one line: whatever comes with line breaks, without them; of
                // several, with them (as `\n`, whatever the system's were).
                let pasted: String = if lines.is_some() { pasted.replace("\r\n", "\n").chars().filter(|c| *c == '\n' || !c.is_control()).collect() } else { pasted.chars().filter(|c| !c.is_control()).collect() };
                self.delete_selection(t);
                t.insert_str(self.cursor, &pasted);
                self.cursor += pasted.len();
                self.anchor = self.cursor;
                KeyOutcome::Changed
            }
            // With Ctrl, a word at a time (as in any text box).
            "BackSpace" | "Delete" if m.ctrl => {
                if !self.delete_selection(t) {
                    let (a, b) = if name == "BackSpace" { (word_left(t, self.cursor), self.cursor) } else { (self.cursor, word_right(t, self.cursor)) };
                    t.replace_range(a..b, "");
                    self.cursor = a;
                    self.anchor = a;
                }
                KeyOutcome::Changed
            }
            "Left" if m.ctrl => {
                let a = word_left(t, self.cursor);
                move_to(self, a)
            }
            "Right" if m.ctrl => {
                let a = word_right(t, self.cursor);
                move_to(self, a)
            }
            // A mention (`mentions:`) goes whole: Backspace right after it, Delete right before it.
            "BackSpace" | "Delete" if self.mentions && self.cursor == self.anchor && crate::markdown::mentions(t).iter().any(|&(a, b)| if name == "BackSpace" { b == self.cursor } else { a == self.cursor }) => {
                let (a, b) = crate::markdown::mentions(t).into_iter().find(|&(a, b)| if name == "BackSpace" { b == self.cursor } else { a == self.cursor }).unwrap();
                t.replace_range(a..b, "");
                self.cursor = a;
                self.anchor = a;
                KeyOutcome::Changed
            }
            "BackSpace" | "Delete" => {
                if !self.delete_selection(t) {
                    let (a, b) = if name == "BackSpace" { (before(t, self.cursor), self.cursor) } else { (self.cursor, after(t, self.cursor)) };
                    t.replace_range(a..b, "");
                    self.cursor = a;
                    self.anchor = a;
                    self.history.this = Some(Run::Erasing);
                }
                KeyOutcome::Changed
            }
            "Left" => {
                // Over a mention at once, to its start.
                let a = crate::markdown::mentions(t).into_iter().filter(|_| self.mentions).find(|&(a, b)| b == self.cursor && a < b).map_or_else(|| before(t, self.cursor), |m| m.0);
                move_to(self, a)
            }
            "Right" => {
                let a = crate::markdown::mentions(t).into_iter().filter(|_| self.mentions).find(|&(a, _)| a == self.cursor).map_or_else(|| after(t, self.cursor), |m| m.1);
                move_to(self, a)
            }
            // On several lines: up and down a line, and Home and End to its ends
            // (with Ctrl, to the text's).
            "Up" | "Down" if lines.is_some() => {
                let a = match lines.and_then(|l| l.layout) {
                    Some(l) => l.byte_a_line_away(self.cursor, if name == "Up" { -1 } else { 1 }, t.len()).min(t.len()),
                    None => self.cursor,
                };
                move_to(self, a)
            }
            "Home" | "End" if !m.ctrl && lines.and_then(|l| l.layout).is_some() => {
                let (a, b) = lines.and_then(|l| l.layout).unwrap().line_ends(self.cursor);
                let to = if name == "Home" { a } else { b };
                move_to(self, to.min(t.len()))
            }
            "Home" => move_to(self, 0),
            "End" => {
                let a = t.len();
                move_to(self, a)
            }
            // On several lines Enter writes a line break, and Ctrl+Enter sends it; with
            // `send: enter`, Enter sends and Shift+Enter writes the break.
            "Return" | "KP_Enter" if lines.is_some_and(|l| if l.enter_sends { m.shift && !m.ctrl } else { !m.ctrl }) => {
                if !self.delete_selection(t) {
                    self.history.this = Some(Run::Typing { spaced: true });
                }
                t.insert(self.cursor, '\n');
                self.cursor += 1;
                self.anchor = self.cursor;
                KeyOutcome::Changed
            }
            "Return" | "KP_Enter" => KeyOutcome::Submitted,
            _ => match typed {
                Some(letters) if !letters.is_empty() && !m.ctrl && !m.alt && !m.logo => {
                    // Over a selection it is a step of its own; else it joins the word being typed.
                    if !self.delete_selection(t) {
                        self.history.this = Some(Run::Typing { spaced: letters.chars().all(char::is_whitespace) });
                    }
                    t.insert_str(self.cursor, letters);
                    self.cursor += letters.len();
                    self.anchor = self.cursor;
                    KeyOutcome::Changed
                }
                _ => KeyOutcome::Unhandled,
            },
        }
    }
}

struct LayerState {
    hot: bool,
    winner: Option<usize>,
    until: Vec<Option<Instant>>,
    lit: Vec<bool>,
}

impl LayerState {
    fn new(n: usize, hot: bool) -> Self {
        LayerState { hot, winner: None, until: vec![None; n], lit: vec![false; n] }
    }
}

/// The behaviors a round goes through: all but the `follow`s, `bind`s and
/// `sort`s of the copies for monitors that are not there (those are not even
/// looked at), and of those, the `bind`s and `sort`s alone (the passes before
/// the rules and after the springs). Made again when what is absent changes.
/// With `screens: each max 4` and one monitor, three quarters of every pass
/// were spent finding behaviors to skip.
#[derive(Default)]
struct AwakeBehaviors {
    /// Up to which of the parts that came and went it has seen (`lazy::Changes`), and the orders then.
    changes: u64,
    epoch: u64,
    /// What each one is (`OWNED`, `ALWAYS`, `BIND`, `FOLLOW`).
    kinds: Vec<u8>,
    absent: Vec<std::ops::Range<usize>>,
    all: Vec<u32>,
    binds: Vec<u32>,
    /// `all`, a bit for each; and of those, the ones that act every round whatever changed
    /// (a blink, a wave, a spin, a gaze).
    bits: Vec<u64>,
    always: Vec<u64>,
    /// The `follow`s awake, by the property they point (sorted): one whose property was
    /// written by someone else points it again.
    follows: Vec<(u32, u32)>,
    /// Made again how many times (`BindsWalk` knows the lists by it).
    made: u64,
}

impl AwakeBehaviors {
    const OWNED: u8 = 1;
    const ALWAYS: u8 = 2;
    const BIND: u8 = 4;
    const FOLLOW: u8 = 8;

    fn kind(b: &Behavior) -> u8 {
        match b {
            Behavior::Bind { .. } | Behavior::Sort { .. } | Behavior::Places { .. } => Self::OWNED | Self::BIND,
            Behavior::Follow { .. } => Self::OWNED | Self::FOLLOW,
            Behavior::Blink { .. } | Behavior::Wave { .. } | Behavior::Advance { .. } | Behavior::Gaze { .. } => Self::ALWAYS,
            _ => 0,
        }
    }

    fn update(&mut self, behaviors: &[Behavior], absent: &[std::ops::Range<usize>], rt: &crate::lazy::LazyRuntime) {
        let same = self.epoch == rt.generation && self.absent == absent;
        match rt.changes.since(&mut self.changes) {
            Some(parts) if self.kinds.len() <= behaviors.len() => {
                if same && parts.len() == 0 && self.kinds.len() == behaviors.len() {
                    return;
                }
                let known = self.kinds.len();
                self.kinds.extend(behaviors[known..].iter().map(Self::kind));
                for k in parts.flat_map(|p| p.block.behaviors.clone()).filter(|k| *k < known) {
                    self.kinds[k] = Self::kind(&behaviors[k]);
                }
            }
            _ => self.kinds = behaviors.iter().map(Self::kind).collect(),
        }
        self.epoch = rt.generation;
        self.made += 1;
        self.absent = absent.to_vec();
        self.all.clear();
        self.binds.clear();
        self.bits = vec![0; behaviors.len().div_ceil(64)];
        self.always = vec![0; behaviors.len().div_ceil(64)];
        self.follows.clear();
        let mut gone = vec![false; behaviors.len()];
        for r in absent {
            if let Some(g) = gone.get_mut(r.clone()) {
                g.fill(true);
            }
        }
        let mut visit = |k: usize| {
            let kind = self.kinds[k];
            if kind & Self::OWNED != 0 && gone[k] {
                return;
            }
            self.all.push(k as u32);
            self.bits[k >> 6] |= 1 << (k & 63);
            if kind & Self::ALWAYS != 0 {
                self.always[k >> 6] |= 1 << (k & 63);
            }
            if kind & Self::BIND != 0 {
                self.binds.push(k as u32);
            }
            if let (true, Behavior::Follow { prop, .. }) = (kind & Self::FOLLOW != 0, &behaviors[k]) {
                self.follows.push((prop.0, k as u32));
            }
        };
        match rt.behavior_order.as_deref() {
            Some(ord) => {
                for &k in ord {
                    let k = k as usize;
                    if k < behaviors.len() {
                        visit(k);
                    }
                }
            }
            None => {
                for k in 0..behaviors.len() {
                    visit(k);
                }
            }
        }
        self.follows.sort_unstable();
    }

    /// The `follow`s of these properties, into `to`.
    fn follows_of(&self, props: &[u32], to: &mut [u64], mut log: Option<&mut Vec<u32>>) {
        if self.follows.is_empty() {
            return;
        }
        for &p in props {
            let at = self.follows.partition_point(|f| f.0 < p);
            for &(q, k) in &self.follows[at..] {
                if q != p {
                    break;
                }
                to[k as usize >> 6] |= 1 << (k & 63);
                if let Some(l) = log.as_deref_mut() {
                    l.push(k);
                }
            }
        }
    }
}

/// The rules by when they can fire, and what each `on change` and `on still`
/// reads: a round looks at the event rules —a press, a key, a zone entered—
/// only when that kind of thing happened, and works out an `on change` again
/// only when something it reads changed since it was last worked out. A window
/// manager's scene has 12 600 rules, 4 180 of them `on change`, and a round
/// went through every one of them and evaluated every `on change` to find, most
/// rounds, that nothing had happened.
/// How far the pointer goes from where it was pressed before a drag reaches the
/// zones underneath the one pressed: a click moves the mouse a pixel or two.
const DRAG_SLOP: f32 = 4.0;

/// How fast (px/s) a list must still be gliding for a press on it to only stop it: below this its
/// glide is a last crawl the eye takes as stopped, and the press is a tap as any other.
const GLIDE_CAUGHT: f32 = 60.0;

/// How long the wheel may rest and still be the same turn of it: turned again
/// sooner, it keeps going to the list it was moving (`wheel_list`). A flick's
/// notches come a few tens of milliseconds apart; a hand that stops and turns
/// again takes longer than this.
const WHEEL_LATCH: Duration = Duration::from_millis(300);

/// The list with `view:` the wheel is turning, and when it last turned for it.
#[derive(Clone, Copy)]
struct WheelLatch {
    zone: usize,
    at: Instant,
    sideways: bool,
}

/// Which list with `view:` under the pointer the wheel moves this round, as a
/// browser does: the innermost one that can still go that way. Before, every
/// list under it moved, and the wheel over a card's own list in a chat moved
/// the card's list and the whole chat at once. A row goes first for the wheel
/// sideways and a column for the wheel up and down; a list takes the other
/// only when no list around it goes that way (a row of pictures alone still
/// scrolls with a plain wheel). The list that takes a turn keeps it until the
/// wheel rests (`WHEEL_LATCH`), at its end or not: a flick that brings the
/// inner list to its end does not run on into the chat, and the next turn,
/// begun with it at its end, goes to the list around it. `None` when none of
/// them can move: then they all hear the wheel, as they always did, and stay.
fn wheel_list(scene: &Scene, c: Ctx, inside: &[bool], wheel: f32, wheel_x: f32, latch: &mut Option<WheelLatch>, now: Instant, zone_rank: Option<&[(usize, u8, usize)]>) -> Option<usize> {
    // How many lists it is inside: the innermost first, and of lists side by side in depth the one
    // drawn on top (zones go in the order they are drawn): a list under a panel that covers it
    // is not the one the pointer is on.
    let depth = |k: usize| std::iter::successors(scene.zones[k].within, |l| scene.zones.get(l.0 as usize).and_then(|z| z.within)).take(scene.zones.len()).count();
    let mut lists: Vec<usize> = (0..scene.zones.len()).filter(|&k| inside.get(k).copied().unwrap_or(false) && scene.zones[k].scrolls.is_some()).collect();
    lists.sort_by_key(|&k| {
        let rank = zone_rank.and_then(|r| r.get(k).copied()).unwrap_or((k, 0, k));
        (std::cmp::Reverse(depth(k)), std::cmp::Reverse(rank))
    });
    let sideways = wheel_x.abs() > (wheel - wheel_x).abs();
    if lists.iter().any(|&k| scene.zones[k].sideways == sideways) {
        lists.retain(|&k| scene.zones[k].sideways == sideways);
    }
    if let Some(l) = latch.as_mut().filter(|l| now.saturating_duration_since(l.at) < WHEEL_LATCH && l.sideways == sideways && lists.contains(&l.zone)) {
        l.at = now;
        return Some(l.zone);
    }
    // It can move if its rule would take it somewhere else than where it is.
    let moves = |k: usize| scene.rules.iter().filter_map(|r| scroll_rule(scene, r)).any(|(z, t)| z == k && (t.to.eval(c) - c.props[t.prop.0 as usize].x).abs() > 0.5);
    let chosen = lists.into_iter().find(|&k| moves(k));
    *latch = chosen.map(|zone| WheelLatch { zone, at: now, sideways });
    chosen
}

/// The rule the compiler gives a list with `view:` to scroll it with the wheel:
/// its zone, and where it sends its scroll. Rules a scene writes itself for the
/// wheel (`on scroll`) are not this one, and they fire as they always did.
fn scroll_rule<'a>(scene: &Scene, r: &'a Rule) -> Option<(usize, &'a Transition)> {
    let Trigger::Wheel(z) = r.when else { return None };
    let p = scene.zones.get(z.0 as usize)?.scrolls?;
    match r.effects.first() {
        Some(Effect::Animate(t)) if t.prop == p => Some((z.0 as usize, t)),
        _ => None,
    }
}

/// How far back the speed of a drag is measured when it is let go. If the pointer has been still for most
/// of this, the hand stopped before letting go, and the list does too.
const FLING_LOOK_BACK: Duration = Duration::from_millis(100);
/// Under this speed (px/s) a list let go just stops; over `FLING_MAX` it is taken as that one.
const FLING_MIN: f32 = 50.0;
const FLING_MAX: f32 = 6000.0;

/// The speed (px/s, on `drag.dx` and `drag.dy`) a drag had in its last moments, from where the
/// pointer was at each frame it moved. `None`: it was not going anywhere when it was let go.
fn fling_speed(trail: &[(Instant, f32, f32)], now: Instant) -> Option<(f32, f32)> {
    let last = trail.last()?;
    if now.saturating_duration_since(last.0) > FLING_LOOK_BACK * 9 / 10 {
        return None;
    }
    let first = trail.iter().find(|s| now.saturating_duration_since(s.0) <= FLING_LOOK_BACK)?;
    let span = last.0.saturating_duration_since(first.0).as_secs_f32();
    if span < 0.008 {
        return None;
    }
    let v = ((last.1 - first.1) / span, (last.2 - first.2) / span);
    let speed = v.0.hypot(v.1);
    if speed < FLING_MIN {
        return None;
    }
    let k = speed.min(FLING_MAX) / speed;
    Some((v.0 * k, v.1 * k))
}

/// Where each fact and each text of the scene is, by its name: the logic
/// says them by name, and a scene like Atalaya has 26 000 facts —a model of
/// the logic's is a fact per field and row, said one by one—. Made again
/// when the scene changes.
#[derive(Default)]
struct NameIndex {
    /// The texts it was made for (where, how many), and how many facts it has gone through: a
    /// branch attached adds its own at the end, and only those are looked at.
    of: (usize, usize),
    known: usize,
    facts: NameMap<&'static str, usize>,
    texts: NameMap<&'static str, usize>,
    /// The facts the render writes every round from the mouse and the keys
    /// (`pointer.x`, `wheel`, `key.ctrl`…), where they are: not looked for
    /// among all the others each round.
    pointer: Vec<(usize, &'static str)>,
}

/// What a scene arrives with, worked out where it was read (`ready_up`).
pub struct Ready {
    names: NameIndex,
    /// Its properties by name.
    props: NameMap<&'static str, usize>,
    /// The places of a property or a fact whose name another place has too (`doubled`).
    doubled_props: Vec<(usize, usize)>,
    doubled_facts: Vec<(usize, usize)>,
    said_facts: SaidFacts,
}

type SaidFacts = Vec<(&'static str, Option<crate::scene::FactType>)>;

/// Each fact and what its words mean (`scene::SAID_FACTS`).
fn said_facts(scene: &Scene) -> SaidFacts {
    // Each fact's type found in a table: looked for along the list of types, a scene of
    // 57 000 facts compared names for seconds at every scene it was sent (a film's
    // still, a theme switch's reload).
    let mut types: NameMap<&str, &crate::scene::FactType> = NameMap::default();
    types.reserve(scene.types.len());
    for (t, ty) in &scene.types {
        types.entry(t.as_str()).or_insert(ty);
    }
    scene.facts.iter().map(|(n, _)| (*n, types.get(n).map(|t| (*t).clone()))).collect()
}

/// Works out, on the thread that read the scene, what the render would work out of it in its
/// first round: its names (the render's and the units'). It is for the scene as it is: a list
/// of it that moves after (a scene kept and made exact) is indexed again where it is used.
pub fn ready_up(scene: &mut Scene) {
    if !scene.lazy.deferred_units.is_empty() {
        let Scene { lazy, facts, texts, props, signals, .. } = scene;
        lazy.names.update(facts, texts, props, signals);
    }
    let mut names = NameIndex::default();
    names.fresh(scene);
    scene.ready = Some(Box::new(ready_of(scene, names)));
}

fn ready_of(scene: &Scene, names: NameIndex) -> Ready {
    let props: NameMap<&'static str, usize> = scene.props.iter().enumerate().map(|(k, p)| (p.0, k)).collect();
    let doubled_props = doubled(scene.props.len(), |k| scene.props[k].0, &props);
    let doubled_facts = doubled(scene.facts.len(), |k| scene.facts[k].0, &names.facts);
    Ready { names, props, doubled_props, doubled_facts, said_facts: said_facts(scene) }
}

/// The places of a name that has more than one, as (another place, the one `named` has): a scene
/// read again carries the same to all of them.
fn doubled<'a>(len: usize, name: impl Fn(usize) -> &'a str, named: &NameMap<&'static str, usize>) -> Vec<(usize, usize)> {
    if named.len() == len {
        return Vec::new();
    }
    (0..len).filter_map(|k| named.get(name(k)).filter(|&&c| c != k).map(|&c| (k, c))).collect()
}

/// The properties of a scene read again. One with the same name as before goes on where it was:
/// value, speed, destination and spring (one a transition or a list let go put on it stays). But one
/// now declared with another spring (the file saved with another `~`) takes that one: its copy kept
/// the old spring until the scene started again. `anew(k)`: the new scene's, never the old one's.
fn carry_props(
    was: &[(&'static str, f32, Spring)],
    live: &[Animated],
    now: &[(&'static str, f32, Spring)],
    named: impl Fn(&str) -> Option<usize>,
    doubled: &[(usize, usize)],
    anew: impl Fn(usize) -> bool,
) -> Vec<Animated> {
    let next = std::cell::RefCell::new(now.iter().map(|&(_, initial, spring)| Animated::at(initial, spring)).collect::<Vec<_>>());
    carry_by_name(
        was.len().min(live.len()),
        |j| was[j].0,
        now.len(),
        |k| now[k].0,
        named,
        doubled,
        |k, j| {
            if !anew(k) {
                let mut a = live[j];
                if was[j].2 != now[k].2 {
                    a.spring = now[k].2;
                }
                next.borrow_mut()[k] = a;
            }
        },
        |k, c| {
            if !anew(k) {
                let mut a = next.borrow()[c];
                if now[c].2 != now[k].2 {
                    a.spring = now[k].2;
                }
                next.borrow_mut()[k] = a;
            }
        },
    );
    next.into_inner()
}

/// Carries over to a scene read again what the one before had, by name: `put(k, j)` for each of its
/// `old_len` names (`old(j)`) that the new one has, at `k` of its `new_len` (`new(k)`). Nearly all
/// are where they were, or as far off as the one before: that is tried first, and only the rest are
/// looked up in `named`, the new names (made where the scene was read). Then `same(to, from)` for
/// each other place of a name carried (`doubled`). (A map of the old names made here, and every new one looked up in
/// it, took a tenth of a second and more of a big scene's swap.)
fn carry_by_name<'a>(
    old_len: usize,
    old: impl Fn(usize) -> &'a str,
    new_len: usize,
    new: impl Fn(usize) -> &'a str,
    named: impl Fn(&str) -> Option<usize>,
    doubled: &[(usize, usize)],
    mut put: impl FnMut(usize, usize),
    mut same: impl FnMut(usize, usize),
) {
    let mut carried = vec![false; new_len];
    let mut off = 0isize;
    for j in 0..old_len {
        let name = old(j);
        let k = match j.checked_add_signed(off).filter(|&k| k < new_len && new(k) == name) {
            Some(k) => k,
            None => {
                let Some(k) = named(name) else { continue };
                off = k as isize - j as isize;
                k
            }
        };
        carried[k] = true;
        put(k, j);
    }
    // Each to the place `named` has, and from there to every other.
    for &(k, c) in doubled {
        if carried[k] && !carried[c] {
            carried[c] = true;
            same(c, k);
        }
    }
    for &(k, c) in doubled {
        if carried[c] && !carried[k] {
            same(k, c);
        }
    }
}

/// What the render writes every round from the pointer, the wheel and the keyboard.
const POINTER_FACTS: &[&str] = &["pointer.x", "pointer.y", "pointer.pressure", "pointer.kind", "cursor.x", "cursor.y", "local.x", "local.y", "drag.dx", "drag.dy", "wheel", "wheel.x", "wheel.y", "pinch.scale", "key.ctrl", "key.shift", "key.alt", "key.super"];

impl NameIndex {
    fn fresh(&mut self, scene: &Scene) {
        let of = (scene.texts.as_ptr() as usize, scene.texts.len());
        if of != self.of || scene.facts.len() < self.known {
            *self = NameIndex { of, ..NameIndex::default() };
            for (k, t) in scene.texts.iter().enumerate() {
                self.texts.entry(t.0).or_insert(k);
            }
        }
        // The first of a name, as a search from the start would find.
        for (k, h) in scene.facts.iter().enumerate().skip(self.known) {
            self.facts.entry(h.0).or_insert(k);
            if POINTER_FACTS.contains(&h.0) {
                self.pointer.push((k, h.0));
            }
        }
        self.known = scene.facts.len();
    }
    fn fact(&mut self, scene: &Scene, name: &str) -> Option<usize> {
        self.fresh(scene);
        self.facts.get(name).copied()
    }
    fn text(&mut self, scene: &Scene, name: &str) -> Option<usize> {
        self.fresh(scene);
        self.texts.get(name).copied()
    }
}

#[derive(Default)]
struct RuleIndex {
    /// Up to which of the parts that came and went it has seen (`lazy::Changes`), and the orders then.
    changes: u64,
    epoch: u64,
    /// What each rule is (`EVERY_ROUND`, `WITH_EVENTS`, `CHANGE`).
    kinds: Vec<u8>,
    /// Rules that can fire in any round (watching a value or a clock), in order.
    always: Vec<u32>,
    /// Rules that fire only with some event, in order; and all but the signals', in order.
    with_events: Vec<u32>,
    /// What an `on change` / `on still` reads, when that is all it depends on.
    inputs: Vec<Option<(Vec<u32>, Vec<u32>)>>,
    /// The round each one was last looked at (to know whether "unchanged since last round" holds).
    looked: Vec<u64>,
    round: u64,
    /// Facts and properties at the rules of the round before (kept up to date while some `on change`
    /// or `on still` reads them), and what changed since.
    facts: Vec<f32>,
    props: Vec<(f32, f32)>,
    changed_facts: Vec<bool>,
    changed_props: Vec<bool>,
    /// Of `always` and `with_events`, those of the copies awake, for these asleep:
    /// the rules of a copy that is asleep are not even looked at.
    asleep: Vec<std::ops::Range<usize>>,
    awake_always: Vec<u32>,
    awake_with_events: Vec<u32>,
    /// Of `awake_always`, all but the `on change`s that depend only on facts and
    /// properties: in a round where none of those changed —a window drawing, a
    /// clock waiting— none of them can fire, and they are not looked at at all.
    awake_quiet: Vec<u32>,
    /// Those `on change`s, for the checks.
    awake_pure_changes: Vec<u32>,
    /// How many `on change` / `on still` read each fact and each property (`inputs`): only
    /// these are compared, nothing else can make one of them fire.
    fact_reads: Vec<u32>,
    prop_reads: Vec<u32>,
    /// The facts and the properties written since the rules last looked (`take_written`), and those
    /// marked changed in `changed_facts` and `changed_props` (cleared the next round).
    written: Vec<u32>,
    written_facts: Vec<u32>,
    changed_list: Vec<u32>,
    changed_fact_list: Vec<u32>,
    /// Something they read changed this round (`look`), or what is awake did (`wake`).
    any_changed: bool,
    woke: bool,
    /// The awake lists are still to be made for the rules `build` read.
    stale: bool,
}

impl RuleIndex {
    fn wake(&mut self, asleep: &[std::ops::Range<usize>]) {
        self.woke = false;
        if !self.stale && self.asleep == asleep {
            return;
        }
        self.stale = false;
        self.woke = true;
        self.asleep = asleep.to_vec();
        let awake = |k: &&u32| !in_gaps(asleep, **k as usize);
        self.awake_always = self.always.iter().filter(awake).copied().collect();
        self.awake_with_events = self.with_events.iter().filter(awake).copied().collect();
        let pure_change = |k: &u32| self.kinds[*k as usize] & Self::CHANGE != 0 && self.inputs[*k as usize].is_some();
        self.awake_quiet = self.awake_always.iter().copied().filter(|k| !pure_change(k)).collect();
        self.awake_pure_changes = self.awake_always.iter().copied().filter(|k| pure_change(k)).collect();
    }

    const EVERY_ROUND: u8 = 1;
    const WITH_EVENTS: u8 = 2;
    const CHANGE: u8 = 4;

    /// Reads the rules of the parts that came and went since (all of them, in another scene), and
    /// makes the lists again in the order there is now.
    fn build(&mut self, rules: &[crate::scene::Rule], rt: &crate::lazy::LazyRuntime) {
        match rt.changes.since(&mut self.changes) {
            Some(parts) if self.kinds.len() <= rules.len() => {
                if parts.len() == 0 && self.epoch == rt.generation && self.kinds.len() == rules.len() {
                    return;
                }
                let known = self.kinds.len();
                self.make_room(rules.len());
                for k in parts.flat_map(|p| p.block.rules.clone()).filter(|k| *k < known).chain(known..rules.len()) {
                    self.read(k, &rules[k]);
                }
            }
            _ => {
                *self = RuleIndex { changes: self.changes, round: self.round, ..RuleIndex::default() };
                self.make_room(rules.len());
                for (k, r) in rules.iter().enumerate() {
                    self.read(k, r);
                }
            }
        }
        self.epoch = rt.generation;
        self.always.clear();
        self.with_events.clear();
        let mut push = |k: usize| {
            if self.kinds[k] & Self::EVERY_ROUND != 0 {
                self.always.push(k as u32);
            }
            if self.kinds[k] & Self::WITH_EVENTS != 0 {
                self.with_events.push(k as u32);
            }
        };
        match rt.rule_order.as_deref() {
            Some(order) => order.iter().map(|k| *k as usize).filter(|k| *k < rules.len()).for_each(&mut push),
            None => (0..rules.len()).for_each(&mut push),
        }
        self.stale = true;
    }

    fn make_room(&mut self, n: usize) {
        self.kinds.resize(n, 0);
        self.inputs.resize_with(n, || None);
        self.looked.resize(n, 0);
    }

    /// What rule `k` is and what it reads, and not what was there before.
    fn read(&mut self, k: usize, r: &crate::scene::Rule) {
        if let Some((facts, props)) = self.inputs[k].take() {
            for h in facts { self.fact_reads[h as usize] -= 1; }
            for p in props { self.prop_reads[p as usize] -= 1; }
        }
        // (Never looked at: worked out when it is its turn.)
        self.looked[k] = 0;
        let every_round = matches!(
            r.when,
            Trigger::Change(_) | Trigger::Still { .. } | Trigger::Hold { .. } | Trigger::Above { .. } | Trigger::Away { .. } | Trigger::Idle { .. } | Trigger::Every { .. }
        );
        self.kinds[k] = u8::from(every_round) * Self::EVERY_ROUND
            + u8::from(!matches!(r.when, Trigger::On(_))) * Self::WITH_EVENTS
            + u8::from(matches!(r.when, Trigger::Change(_))) * Self::CHANGE;
        let watched = match &r.when {
            Trigger::Change(x) => Some(x),
            Trigger::Still { value, .. } => Some(value),
            _ => None,
        };
        let Some(x) = watched.filter(|x| x.only_inputs()) else { return };
        let (mut props, mut facts) = (Vec::new(), Vec::new());
        x.inputs(&mut props, &mut facts);
        // One nobody read was not compared: not a number, so the next time it is written it has changed.
        for &h in &facts {
            let h = h as usize;
            if self.fact_reads.len() <= h {
                self.fact_reads.resize(h + 1, 0);
            }
            if self.fact_reads[h] == 0 && let Some(x) = self.facts.get_mut(h) {
                *x = f32::NAN;
            }
            self.fact_reads[h] += 1;
        }
        for &p in &props {
            let p = p as usize;
            if self.prop_reads.len() <= p {
                self.prop_reads.resize(p + 1, 0);
            }
            if self.prop_reads[p] == 0 && let Some(x) = self.props.get_mut(p) {
                *x = (f32::NAN, f32::NAN);
            }
            self.prop_reads[p] += 1;
        }
        self.inputs[k] = Some((facts, props));
    }

    /// What changed since the rules of the round before.
    fn look(&mut self, facts: &mut Facts, props: &mut Props) {
        self.round += 1;
        props.take_written(LOOK_RULES, &mut self.written);
        facts.take_written(FLOOK_RULES, &mut self.written_facts);
        let props: &Props = props;
        // (What a branch attached brings is written too: it is compared below.)
        self.facts.resize(facts.len(), f32::NAN);
        self.props.resize(props.len(), (f32::NAN, f32::NAN));
        self.changed_facts.resize(facts.len(), false);
        self.changed_props.resize(props.len(), false);
        // Only what the `on change`s and `on still`s read: `unchanged` asks about nothing else,
        // and a round where none of it changed is quiet for them, whatever else moved. And of
        // that, only what was written since the round before can have changed: what was
        // marked changed then is unmarked, and what was written compared.
        for k in self.changed_fact_list.drain(..) {
            self.changed_facts[k as usize] = false;
        }
        for k in self.changed_list.drain(..) {
            self.changed_props[k as usize] = false;
        }
        for &h in &self.written_facts {
            let k = h as usize;
            if self.fact_reads.get(k).is_none_or(|n| *n == 0) || self.facts[k].to_bits() == facts[k].to_bits() {
                continue;
            }
            self.facts[k] = facts[k];
            self.changed_facts[k] = true;
            self.changed_fact_list.push(h);
        }
        for &p in &self.written {
            let k = p as usize;
            let now = (props[k].x, props[k].v);
            if self.prop_reads.get(k).is_none_or(|n| *n == 0) || (self.props[k].0.to_bits() == now.0.to_bits() && self.props[k].1.to_bits() == now.1.to_bits()) {
                continue;
            }
            self.props[k] = now;
            self.changed_props[k] = true;
            self.changed_list.push(p);
        }
        self.any_changed = !self.changed_fact_list.is_empty() || !self.changed_list.is_empty();
    }

    /// A quiet round: none of what the `on change`s read changed, so each one worked out
    /// the round before is still worth what it was, as if it had been looked at in this one.
    /// (Otherwise the next round where something does change works all of them out again.)
    fn carry_quiet(&mut self) {
        for &k in &self.awake_pure_changes {
            if let Some(r) = self.looked.get_mut(k as usize)
                && *r + 1 == self.round
            {
                *r = self.round;
            }
        }
    }

    /// An `on change` / `on still` looked at the round before, and none of what it reads changed since.
    fn unchanged(&self, k: usize) -> bool {
        self.looked.get(k).is_some_and(|r| *r + 1 == self.round)
            && self.inputs.get(k).and_then(Option::as_ref).is_some_and(|(facts, props)| {
                facts.iter().all(|h| !self.changed_facts.get(*h as usize).copied().unwrap_or(true))
                    && props.iter().all(|p| !self.changed_props.get(*p as usize).copied().unwrap_or(true))
            })
    }
}

#[derive(Default)]
struct RuleState {
    /// What the expression of an `on change` was worth the last time.
    last_value: Option<f32>,
    since: Option<Instant>,
    fired: bool,
    armed: bool,
    next: Option<Instant>,
    last_time: Option<Instant>,
}

impl RuleState {
    /// "It has been true for this long": fires once per episode.
    fn sustained(&mut self, true_now: bool, duration: Duration, now: Instant, appointments: &mut Vec<Instant>) -> bool {
        if !true_now {
            self.since = None;
            self.fired = false;
            return false;
        }
        let since = *self.since.get_or_insert(now);
        if self.fired {
            return false;
        }
        if now - since >= duration {
            self.fired = true;
            return true;
        }
        appointments.push(since + duration);
        false
    }
}

struct Playback {
    gesture: usize,
    keyframe: usize,
    started_at: Instant,
    from: Vec<f32>,
    /// With reduced motion: the keyframe that is shown, still, the whole time.
    still: Option<usize>,
    values: Vec<Vec<(PropId, f32)>>,
}

impl Playback {
    fn start(k: usize, g: &Gesture, pose: &[PropId], c: Ctx, now: Instant, reduced_motion: bool) -> Self {
        let props = c.props;
        // The values of each keyframe are fixed at the start.
        let values: Vec<Vec<(PropId, f32)>> = g.keyframes.iter().map(|f| f.values.iter().map(|(p, e)| (*p, e.eval(c))).collect()).collect();
        // The still face of a gesture is the keyframe that strays furthest from the base.
        let still = reduced_motion.then(|| {
            let score = |f: &Vec<(PropId, f32)>| -> f32 { f.iter().map(|(p, v)| (v - props[p.0 as usize].target).abs() / props[p.0 as usize].target.abs().max(1.0)).sum() };
            (0..values.len()).max_by(|a, b| score(&values[*a]).total_cmp(&score(&values[*b]))).unwrap_or(0)
        });
        Playback { gesture: k, keyframe: 0, started_at: now, from: pose.iter().map(|p| props[p.0 as usize].x).collect(), still, values }
    }

    /// Where a keyframe takes a property: to what it says, or to its base.
    fn target(&self, keyframe: usize, p: PropId, props: &[Animated]) -> f32 {
        self.values[keyframe].iter().find(|(q, _)| *q == p).map_or(props[p.0 as usize].target, |(_, v)| *v)
    }
}

/// The CPU this thread has used, in milliseconds (the wall clock also counts
/// what it spends waiting).
pub(crate) fn thread_cpu_ms() -> f64 {
    #[cfg(target_os = "linux")]
    {
        let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: a valid clock and a timespec of our own to fill.
        if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t) } == 0 {
            return t.tv_sec as f64 * 1000.0 + t.tv_nsec as f64 / 1e6;
        }
    }
    0.0
}

/// The `follow`s and `bind`s of a scene, remembered: each one is worked out
/// again only if something it reads —a fact, or a property's value or speed—
/// is not what it was when it was last worked out. A scene of windows has
/// hundreds, and a terminal's frame, which changes none of them, had them all
/// worked out again.
///
/// What it reads is what it read the last time it was worked out, not all it
/// names: `if(dock.up, … mouse.x …, 0)` with no dock up reads nothing of the
/// mouse, and the mouse moving leaves it alone. By what they name, a desktop's
/// 266 follows that name the mouse were all worked out again on every move
/// of it, for the same values.
#[derive(Default)]
struct Follows {
    /// Which scene they belong to: another one, and all of it is forgotten.
    of: usize,
    /// For each: the facts and properties it read, what they were, and what it came to.
    each: Vec<Option<Remembered>>,
    /// Where what one reads is noted while it is worked out, and for how many
    /// facts and properties it has room.
    reading: crate::scene::Seen,
    room: (usize, usize),
}

struct Remembered {
    facts: Vec<u32>,
    props: Vec<u32>,
    seen: Vec<f32>,
    value: Option<f32>,
}

impl Follows {
    fn begin(&mut self, behaviors: &[Behavior]) {
        let id = behaviors.as_ptr() as usize ^ behaviors.len();
        if self.of != id {
            self.of = id;
            self.each = behaviors
                .iter()
                .map(|b| match b {
                    Behavior::Follow { .. } | Behavior::Bind { .. } => Some(Remembered { facts: Vec::new(), props: Vec::new(), seen: Vec::new(), value: None }),
                    _ => None,
                })
                .collect();
        }
    }

    fn sync_lazy(&mut self, behaviors: &[Behavior], range: std::ops::Range<usize>, attach: bool) {
        if self.of == 0 {
            return;
        }
        self.of = behaviors.as_ptr() as usize ^ behaviors.len();
        if self.each.len() < behaviors.len() {
            self.each.resize_with(behaviors.len(), || None);
        }
        for k in range {
            self.each[k] = if attach && matches!(behaviors.get(k), Some(Behavior::Follow { .. } | Behavior::Bind { .. })) {
                Some(Remembered { facts: Vec::new(), props: Vec::new(), seen: Vec::new(), value: None })
            } else {
                None
            };
        }
    }

    fn value(&mut self, k: usize, to: &Expr, props: &[Animated], facts: &[f32]) -> f32 {
        let Some(r) = self.each.get_mut(k).and_then(Option::as_mut) else { return to.eval(Ctx { props, facts, seen: None }) };
        if let Some(v) = r.value {
            let (was_facts, was_props) = r.seen.split_at(r.facts.len());
            let same = r.facts.iter().zip(was_facts).all(|(h, w)| facts[*h as usize].to_bits() == w.to_bits())
                && r.props.iter().zip(was_props.chunks_exact(2)).all(|(p, w)| {
                    let a = &props[*p as usize];
                    a.x.to_bits() == w[0].to_bits() && a.v.to_bits() == w[1].to_bits()
                });
            if same {
                return v;
            }
        }
        if self.room != (facts.len(), props.len()) {
            self.room = (facts.len(), props.len());
            self.reading.reset(facts.len(), props.len());
        }
        let v = to.eval(Ctx { props, facts, seen: Some(&self.reading) });
        self.reading.take(&mut r.facts, &mut r.props);
        r.seen.clear();
        r.seen.extend(r.facts.iter().map(|h| facts[*h as usize]).chain(r.props.iter().flat_map(|p| [props[*p as usize].x, props[*p as usize].v])));
        r.value = Some(v);
        v
    }
}

impl Follows {
    /// What it came to last time, if what it reads has not changed since
    /// (`changed` false, see `Readers`): not even looked at. Otherwise, worked out.
    fn kept_or_value(&mut self, changed: bool, k: usize, to: &Expr, props: &[Animated], facts: &[f32]) -> f32 {
        if !changed
            && let Some(v) = self.each.get(k).and_then(Option::as_ref).and_then(|r| r.value)
        {
            return v;
        }
        self.value(k, to, props, facts)
    }
}

/// Which `follow`s and `bind`s read each fact and each property: directly, or
/// through the `bind`s they read (the properties big `let`s are computed in).
/// A round asks again only those that read something that changed. Asking
/// each one —thousands in pleamar-wm's scene— whether what it read had
/// changed was most of a round while the mouse moved, and the mouse only
/// moves `mouse.x` and `mouse.y`.
#[derive(Default)]
struct Readers {
    /// While the behaviors go by in a spliced order (see `OrderWalk`): each behavior `touch`
    /// marks, so the walk takes it in when it comes to its place.
    log: Option<Vec<u32>>,
    /// Which scene they belong to: another one, and they are found again.
    of: usize,
    facts: Vec<Vec<u32>>,
    props: Vec<Vec<u32>>,
    /// What each pass (before the rules, the behaviors, after the springs)
    /// saw last time: the facts, each property's value and speed, and the
    /// parts asleep.
    seen: [Seen3; 3],
    /// The behaviors that came in since each pass last looked: to be worked out, whatever they read.
    fresh: [Vec<std::ops::Range<usize>>; 3],
    /// This pass: whether each behavior reads something that changed.
    dirty: Vec<bool>,
    /// The same, a bit for each (to go only through those).
    bits: Vec<u64>,
    /// The properties written since this pass last looked (`Props::take_written`).
    written: Vec<u32>,
    /// The facts written since this pass last looked (`Facts::take_written`): of the facts,
    /// only these are compared, and only those someone reads.
    written_facts: Vec<u32>,
}

/// The behaviors' walk in a spliced order (`lazy::Runtime::behavior_order`, rows attached in
/// their places): a bit for each place of the order, set for the behaviors that can do
/// something this round (those that read something that changed, act every round, or whose
/// property was written), and those marked as the walk goes (`Readers::touch`, a `follow`'s
/// property written) are set at their place if it is still ahead. The walk goes from set bit
/// to set bit, in the order: the same behaviors, in the same order, as going through every
/// place of it (61 000 in ola's window, to find the 300 that do something), which it did.
#[derive(Default)]
struct OrderWalk {
    of: (usize, usize, u64),
    /// Each behavior's place in the order (`u32::MAX`: not in it).
    place: Vec<u32>,
    bits: Vec<u64>,
    /// Whether the order is one this walk can take (each behavior in it once).
    can: bool,
    /// On for this round.
    on: bool,
    /// Marked since the walk last looked.
    added: Vec<u32>,
    /// (`PLEAMAR_TIMING`) words of `bits` looked at.
    words_seen: usize,
}

impl OrderWalk {
    fn begin(&mut self, ord: Option<&[u32]>, generation: u64, readers: &[u64], extra: &[u64], awake: &[u64]) {
        self.on = false;
        self.added.clear();
        self.words_seen = 0;
        let Some(ord) = ord else { return };
        let of = (ord.as_ptr() as usize, ord.len(), generation);
        if self.of != of {
            self.of = of;
            let most = ord.iter().map(|&k| k as usize + 1).max().unwrap_or(0).max(awake.len() * 64);
            self.place = vec![u32::MAX; most];
            self.can = true;
            for (p, &k) in ord.iter().enumerate() {
                let slot = &mut self.place[k as usize];
                if *slot != u32::MAX {
                    self.can = false;
                }
                *slot = p as u32;
            }
            self.bits = vec![0; ord.len().div_ceil(64)];
        }
        if !self.can {
            return;
        }
        self.bits.fill(0);
        for (w, &a) in awake.iter().enumerate() {
            let mut word = (readers.get(w).copied().unwrap_or(0) | extra.get(w).copied().unwrap_or(0)) & a;
            while word != 0 {
                let k = w * 64 + word.trailing_zeros() as usize;
                word &= word - 1;
                if let Some(&p) = self.place.get(k).filter(|p| **p != u32::MAX) {
                    self.bits[p as usize >> 6] |= 1 << (p & 63);
                }
            }
        }
        self.on = true;
    }

    /// Those marked since, at their place if the walk has not passed it (`from`).
    fn take_added(&mut self, from: usize) {
        for k in self.added.drain(..) {
            if let Some(&p) = self.place.get(k as usize).filter(|p| **p != u32::MAX && **p as usize >= from) {
                self.bits[p as usize >> 6] |= 1 << (p & 63);
            }
        }
    }

    /// The next place set, at `from` or after, taken off.
    fn next_from(&mut self, from: usize) -> Option<usize> {
        let mut w = from >> 6;
        let mut word = self.bits.get(w)? & (!0u64 << (from & 63));
        loop {
            if word != 0 {
                let p = w * 64 + word.trailing_zeros() as usize;
                self.bits[w] &= !(1 << (p & 63));
                return Some(p);
            }
            w += 1;
            self.words_seen += 1;
            word = *self.bits.get(w)?;
        }
    }
}

/// The facts as they were when what is bound was last brought up to date (see the rules): only
/// those written since are compared and copied, not all of them twice a round.
#[derive(Default)]
struct FactsAtBinds {
    at: Vec<f32>,
    /// How many of `at` are not a number: never equal to themselves, so the facts are never
    /// the same as they were while there is one (as comparing all of them said).
    nan: usize,
    written: Vec<u32>,
}

impl FactsAtBinds {
    /// Whether the facts are not what they were (as `facts != at` said), and `at` brought up to date.
    /// `unread`: one that nothing bound reads, which says nothing (`input.idle`, written every round).
    fn sync(&mut self, facts: &mut Facts, unread: Option<usize>) -> bool {
        facts.take_written(FLOOK_AT_BINDS, &mut self.written);
        if self.at.len() != facts.len() {
            let differ = self.at[..] != **facts;
            self.at.clear();
            self.at.extend_from_slice(facts);
            self.nan = self.at.iter().filter(|v| v.is_nan()).count();
            return differ;
        }
        let mut differ = self.nan > 0;
        for &k in &self.written {
            let k = k as usize;
            let (a, b) = (facts[k], &mut self.at[k]);
            #[allow(clippy::float_cmp)]
            if a != *b && unread != Some(k) {
                differ = true;
            }
            self.nan = self.nan + a.is_nan() as usize - b.is_nan() as usize;
            *b = a;
        }
        differ
    }
}

/// The binds, sorts and keyed lists awake (`AwakeBehaviors::binds`, in the behaviors' order, which
/// may be spliced) walked as `OrderWalk` walks the behaviors: a bit for each place in the list, set
/// for those that read something that changed, and for those marked as the walk goes
/// (`Readers::touch`) if their place is still ahead. The same ones, in the same order, as going
/// through every place of the list (tens of thousands in ola's window, twice a round, to find a
/// handful). A list with one twice (never made) is gone through place by place, as before.
#[derive(Default)]
struct BindsWalk {
    of: (usize, usize, u64),
    /// Each behavior's place in the list (`u32::MAX`: not in it).
    place: Vec<u32>,
    bits: Vec<u64>,
    can: bool,
    log: Vec<u32>,
}

impl BindsWalk {
    fn begin(&mut self, binds: &[u32], made: u64, readers: &mut Readers) {
        let of = (binds.as_ptr() as usize, binds.len(), made);
        if self.of != of {
            self.of = of;
            let most = binds.iter().map(|&k| k as usize + 1).max().unwrap_or(0);
            self.place = vec![u32::MAX; most];
            self.can = true;
            for (p, &k) in binds.iter().enumerate() {
                let slot = &mut self.place[k as usize];
                if *slot != u32::MAX {
                    self.can = false;
                }
                *slot = p as u32;
            }
            self.bits = vec![0; binds.len().div_ceil(64)];
        }
        if !self.can {
            return;
        }
        self.bits.fill(0);
        for (w, &word) in readers.bits.iter().enumerate() {
            let mut word = word;
            while word != 0 {
                let k = w * 64 + word.trailing_zeros() as usize;
                word &= word - 1;
                if let Some(&p) = self.place.get(k).filter(|p| **p != u32::MAX) {
                    self.bits[p as usize >> 6] |= 1 << (p & 63);
                }
            }
        }
        self.log.clear();
        readers.log = Some(std::mem::take(&mut self.log));
    }

    /// The next place, at `from` or after, of one that read something that changed (or may have).
    fn next(&mut self, from: usize, binds: &[u32], readers: &mut Readers) -> Option<usize> {
        if !self.can {
            return (from..binds.len()).find(|&p| readers.dirty.get(binds[p] as usize).copied().unwrap_or(false));
        }
        if let Some(l) = &mut readers.log {
            for k in l.drain(..) {
                if let Some(&p) = self.place.get(k as usize).filter(|p| **p != u32::MAX && **p as usize >= from) {
                    self.bits[p as usize >> 6] |= 1 << (p & 63);
                }
            }
        }
        let mut w = from >> 6;
        let mut word = self.bits.get(w)? & (!0u64 << (from & 63));
        loop {
            if word != 0 {
                let p = w * 64 + word.trailing_zeros() as usize;
                self.bits[w] &= !(1 << (p & 63));
                return Some(p);
            }
            w += 1;
            word = *self.bits.get(w)?;
        }
    }

    fn end(&mut self, readers: &mut Readers) {
        if self.can
            && let Some(l) = readers.log.take()
        {
            self.log = l;
        }
    }
}

#[derive(Default)]
struct Seen3 {
    facts: Vec<f32>,
    props: Vec<(f32, f32)>,
    absent: Vec<std::ops::Range<usize>>,
}

/// Who reads each fact and each property, worked out for a scene before it reaches the render:
/// for one of 29 000 behaviors it took 90–125 ms, on the thread that paints, at every reload.
/// By the scene's behaviors (where they are, how many) and how many facts and properties it has.
type PreparedReaders = ((usize, usize, usize), Vec<Vec<u32>>, Vec<Vec<u32>>);
static PREPARED_READERS: std::sync::Mutex<Option<PreparedReaders>> = std::sync::Mutex::new(None);

/// Works out, where the scene was read, what the render would work out when it arrives
/// (`Readers::build`). The render takes it if it is for that scene, and makes its own if not.
/// What it worked out comes back too: a scene kept (`from_file::keep`) carries it, and when it
/// is given back it is put in place again (`put_prepared`) instead of worked out —half a
/// second for a scene of 600 000 instructions—. The scene is the same one, where it was.
pub fn prepare_readers(scene: &crate::scene::Scene) -> Prepared {
    let prepared = work_out_prepared(scene);
    put_prepared(&prepared, scene);
    prepared
}

/// What `prepare_readers` works out, not put in place: to keep it with the scene (on the disk,
/// `scene_cache`) while another scene may be on its way to the render.
pub fn work_out_prepared(scene: &crate::scene::Scene) -> Prepared {
    // The two are independent: side by side (who sees what moves takes the longest).
    let (r, onlookers) = std::thread::scope(|s| {
        let onlookers = s.spawn(|| Onlookers::prepare(scene));
        let mut r = Readers::default();
        r.build(&scene.behaviors, scene.facts.len(), scene.props.len());
        (r, onlookers.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
    });
    let id = scene.behaviors.as_ptr() as usize ^ scene.behaviors.len();
    let readers = ((id, scene.facts.len(), scene.props.len()), r.facts, r.props);
    Prepared { readers, onlookers }
}

/// What `prepare_readers` worked out for a scene: kept with it, in memory (`from_file::keep`) and
/// on the disk (`scene_cache`), and put in place again (`put_prepared`) when it comes back.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Prepared {
    readers: PreparedReaders,
    onlookers: PreparedOnlookers,
}

impl Prepared {
    /// Whether two say the same of a scene, wherever it was (tests).
    #[cfg(test)]
    pub fn same_work(&self, other: &Prepared) -> bool {
        (self.readers.1 == other.readers.1 && self.readers.2 == other.readers.2)
            && (self.onlookers.1 == other.onlookers.1 && self.onlookers.2 == other.onlookers.2 && self.onlookers.3 == other.onlookers.3)
    }
}

impl std::fmt::Debug for Prepared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Prepared")
    }
}

/// What `prepare_readers` worked out for `scene`, put where the render takes it. Said again of
/// where the scene is now: it is the same scene, but its lists may have moved since (made exact,
/// read back from the disk), and the render knows a scene by where its behaviors are.
pub fn put_prepared(p: &Prepared, scene: &crate::scene::Scene) {
    let id = scene.behaviors.as_ptr() as usize ^ scene.behaviors.len();
    if let Ok(mut s) = PREPARED_READERS.lock() {
        let mut r = p.readers.clone();
        r.0 = (id, scene.facts.len(), scene.props.len());
        *s = Some(r);
    }
    if let Ok(mut s) = PREPARED_ONLOOKERS.lock() {
        let mut o = p.onlookers.clone();
        o.0 = Onlookers::scene_id(scene);
        *s = Some(o);
    }
}

impl Readers {
    fn build(&mut self, behaviors: &[Behavior], n_facts: usize, n_props: usize) {
        let bind_of: std::collections::HashMap<u32, usize> = behaviors
            .iter()
            .enumerate()
            .flat_map(|(k, b)| match b {
                Behavior::Bind { prop, .. } => vec![(prop.0, k)],
                Behavior::Sort { ord, pos, .. } => ord.iter().chain(pos).map(|p| (p.0, k)).collect(),
                Behavior::Places { at, .. } => at.iter().map(|p| (p.0, k)).collect(),
                _ => Vec::new(),
            })
            .collect();
        let direct: Vec<Option<(Vec<u32>, Vec<u32>)>> = behaviors
            .iter()
            .map(|b| match b {
                Behavior::Follow { to, .. } | Behavior::Bind { to, .. } => {
                    let (mut props, mut facts) = (Vec::new(), Vec::new());
                    to.inputs(&mut props, &mut facts);
                    Some((facts, props))
                }
                Behavior::Sort { keys, .. } => {
                    let (mut props, mut facts) = (Vec::new(), Vec::new());
                    for e in keys.iter().flatten() {
                        e.inputs(&mut props, &mut facts);
                    }
                    Some((facts, props))
                }
                Behavior::Places { places, lengths, start, .. } => {
                    let (mut props, mut facts) = (Vec::new(), Vec::new());
                    for e in places.iter().chain(lengths).chain([&**start]) {
                        e.inputs(&mut props, &mut facts);
                    }
                    Some((facts, props))
                }
                _ => None,
            })
            .collect();
        // Through the binds: what each one reads in the end. A bind reads only
        // the ones declared before it (a `let` names what is above it); one
        // that names itself, or a later one, is taken as it is.
        let mut deep: Vec<Option<(Vec<u32>, Vec<u32>)>> = vec![None; behaviors.len()];
        for k in 0..behaviors.len() {
            let Some((f, p)) = &direct[k] else { continue };
            let (mut facts, mut props) = (f.clone(), p.clone());
            for q in p {
                if let Some(&j) = bind_of.get(q).filter(|j| **j < k)
                    && let Some((jf, jp)) = &deep[j]
                {
                    facts.extend_from_slice(jf);
                    props.extend_from_slice(jp);
                }
            }
            facts.sort_unstable();
            facts.dedup();
            props.sort_unstable();
            props.dedup();
            deep[k] = Some((facts, props));
        }
        self.facts = vec![Vec::new(); n_facts];
        self.props = vec![Vec::new(); n_props];
        for (k, d) in deep.iter().enumerate() {
            let Some((f, p)) = d else { continue };
            for h in f {
                if let Some(r) = self.facts.get_mut(*h as usize) {
                    r.push(k as u32);
                }
            }
            for q in p {
                if let Some(r) = self.props.get_mut(*q as usize) {
                    r.push(k as u32);
                }
            }
        }
    }

    /// Marks, for this pass, the behaviors that read something that changed
    /// since it last looked: all of them the first time or with a new scene, and
    /// besides, those that wake (what wakes has to catch up) or have just come in.
    fn look(&mut self, pass: usize, behaviors: &[Behavior], facts: &mut Facts, props: &mut Props, absent: &[std::ops::Range<usize>]) {
        props.take_written(pass, &mut self.written);
        facts.take_written(pass, &mut self.written_facts);
        let props: &Props = props;
        let facts: &[f32] = facts;
        let id = behaviors.as_ptr() as usize ^ behaviors.len();
        if self.of != id || self.facts.len() != facts.len() || self.props.len() != props.len() {
            // Made already on the thread that read the scene (see `prepare_readers`), or made here.
            let made = PREPARED_READERS.lock().ok().and_then(|mut p| p.take()).filter(|p| p.0 == (id, facts.len(), props.len()));
            match made {
                Some((_, by_fact, by_prop)) => (self.facts, self.props) = (by_fact, by_prop),
                None => self.build(behaviors, facts.len(), props.len()),
            }
            self.of = id;
            self.seen = Default::default();
        }
        let Readers { facts: by_fact, props: by_prop, seen, fresh, dirty, bits, written, written_facts, .. } = self;
        let s = &mut seen[pass];
        let all = s.facts.len() != facts.len() || s.props.len() != props.len();
        dirty.clear();
        dirty.resize(behaviors.len(), all);
        bits.clear();
        bits.resize(behaviors.len().div_ceil(64), if all { !0 } else { 0 });
        if all {
            s.facts.clear();
            s.facts.extend_from_slice(facts);
            s.props.clear();
            s.props.extend(props.iter().map(|a| (a.x, a.v)));
        } else {
            // Compared and brought up to date in one go: only what changed is written, and
            // only what someone reads is looked at (the rest is never compared again). Of the
            // facts and the properties, only those written since this pass last looked: no other
            // can have changed.
            for &i in written_facts.iter() {
                let i = i as usize;
                if by_fact[i].is_empty() {
                    continue;
                }
                let (a, b) = (facts[i], &mut s.facts[i]);
                if a.to_bits() != b.to_bits() {
                    *b = a;
                    for &k in &by_fact[i] {
                        dirty[k as usize] = true;
                        bits[k as usize >> 6] |= 1 << (k & 63);
                    }
                }
            }
            for &i in written.iter() {
                let i = i as usize;
                if by_prop[i].is_empty() {
                    continue;
                }
                let (a, b) = (&props[i], &mut s.props[i]);
                if a.x.to_bits() != b.0.to_bits() || a.v.to_bits() != b.1.to_bits() {
                    *b = (a.x, a.v);
                    for &k in &by_prop[i] {
                        dirty[k as usize] = true;
                        bits[k as usize >> 6] |= 1 << (k & 63);
                    }
                }
            }
        }
        let mut mark = |k: usize| {
            if let Some(d) = dirty.get_mut(k) {
                *d = true;
                bits[k >> 6] |= 1 << (k & 63);
            }
        };
        if s.absent != absent {
            for r in gaps_differ(&s.absent, absent) {
                r.filter(|&k| !in_gaps(absent, k)).for_each(&mut mark);
            }
            s.absent = absent.to_vec();
        }
        fresh[pass].drain(..).flatten().for_each(mark);
    }

    /// Ensures `Readers` is built for the current base scene (consuming `PREPARED_READERS` if
    /// present) so subsequent lazy-branch attaches can update it incrementally in O(part).
    fn ensure_base(&mut self, behaviors: &[Behavior], n_facts: usize, n_props: usize) {
        let id = behaviors.as_ptr() as usize ^ behaviors.len();
        if self.of != id || self.facts.len() != n_facts || self.props.len() != n_props {
            let made = PREPARED_READERS.lock().ok().and_then(|mut p| p.take()).filter(|p| p.0 == (id, n_facts, n_props));
            match made {
                Some((_, by_fact, by_prop)) => (self.facts, self.props) = (by_fact, by_prop),
                None => self.build(behaviors, n_facts, n_props),
            }
            self.of = id;
            self.seen = Default::default();
        }
    }

    /// Incrementally registers the newly attached behaviors in `range` without rebuilding for the
    /// whole scene. Returns `(added_facts, added_props)` for O(part) detach.
    fn attach_range(&mut self, behaviors: &[Behavior], range: std::ops::Range<usize>, reads: &crate::lazy::Reads, n_facts: usize, n_props: usize) -> (Vec<u32>, Vec<u32>) {
        if self.facts.len() < n_facts {
            self.facts.resize_with(n_facts, Vec::new);
        }
        if self.props.len() < n_props {
            self.props.resize_with(n_props, Vec::new);
        }
        if self.dirty.len() < behaviors.len() {
            self.dirty.resize(behaviors.len(), true);
        }
        let n_words = behaviors.len().div_ceil(64);
        if self.bits.len() < n_words {
            self.bits.resize(n_words, 0);
        }
        for s in &mut self.seen {
            if !s.facts.is_empty() && s.facts.len() < n_facts {
                s.facts.resize(n_facts, f32::NAN);
            }
            if !s.props.is_empty() && s.props.len() < n_props {
                s.props.resize(n_props, (f32::NAN, f32::NAN));
            }
        }
        let (mut added_facts, mut added_props) = (Vec::new(), Vec::new());
        for (off, f, p) in &reads.behaviors {
            let k = range.start + *off as usize;
            // (What nobody read was not kept up to date in what each pass saw: not a number, so
            // that the next time it is written it is taken as changed.)
            for &h in f {
                if let Some(r) = self.facts.get_mut(h as usize) {
                    if r.is_empty() {
                        for s in &mut self.seen {
                            if let Some(x) = s.facts.get_mut(h as usize) { *x = f32::NAN; }
                        }
                    }
                    r.push(k as u32);
                    added_facts.push(h);
                }
            }
            for &q in p {
                if let Some(r) = self.props.get_mut(q as usize) {
                    if r.is_empty() {
                        for s in &mut self.seen {
                            if let Some(x) = s.props.get_mut(q as usize) { *x = (f32::NAN, f32::NAN); }
                        }
                    }
                    r.push(k as u32);
                    added_props.push(q);
                }
            }
            self.dirty[k] = true;
            self.bits[k >> 6] |= 1 << (k & 63);
        }
        for fresh in &mut self.fresh {
            fresh.push(range.clone());
        }
        added_facts.sort_unstable();
        added_facts.dedup();
        added_props.sort_unstable();
        added_props.dedup();
        self.of = behaviors.as_ptr() as usize ^ behaviors.len();
        (added_facts, added_props)
    }

    fn detach_range(&mut self, behaviors: &[Behavior], range: std::ops::Range<usize>, added_facts: &[u32], added_props: &[u32]) {
        for &h in added_facts {
            if let Some(r) = self.facts.get_mut(h as usize) {
                r.retain(|&k| !range.contains(&(k as usize)));
            }
        }
        for &q in added_props {
            if let Some(r) = self.props.get_mut(q as usize) {
                r.retain(|&k| !range.contains(&(k as usize)));
            }
        }
        for k in range {
            if let Some(d) = self.dirty.get_mut(k) {
                *d = false;
            }
            if let Some(w) = self.bits.get_mut(k >> 6) {
                *w &= !(1 << (k & 63));
            }
        }
        self.of = behaviors.as_ptr() as usize ^ behaviors.len();
    }

    /// That property is changing in the middle of the pass: whoever reads it,
    /// further on in it, is asked again (a blink, a wave or a spin moves its
    /// property as the behaviors go by, and Marea's eyes, made from them, were
    /// left a frame behind).
    fn touch(&mut self, prop: PropId) {
        if let Some(r) = self.props.get(prop.0 as usize) {
            for &k in r {
                if let Some(d) = self.dirty.get_mut(k as usize) {
                    *d = true;
                    self.bits[k as usize >> 6] |= 1 << (k & 63);
                    if let Some(l) = &mut self.log {
                        l.push(k);
                    }
                }
            }
        }
    }
}

/// What the scene's texts say now, and how many times any may have been written (whoever asks for
/// them to write counts as one).
#[derive(Default)]
pub(crate) struct Said {
    all: Vec<String>,
    said: u64,
}

impl std::ops::Deref for Said {
    type Target = Vec<String>;
    fn deref(&self) -> &Vec<String> {
        &self.all
    }
}

impl std::ops::DerefMut for Said {
    fn deref_mut(&mut self) -> &mut Vec<String> {
        self.said += 1;
        &mut self.all
    }
}

/// Those that keep an eye on what the properties are (`Props::take_written`): each pass of the
/// readers (before the rules, the behaviors, after the springs), the rules' `on change`s, the
/// zones' hover and press springs, the zones' boxes (`ZoneMemo`), the stretches of the drawing
/// (`DrawList::compose`) and whether the drawing holds at all (`ComposeMemo`).
const LOOKERS: usize = 11;
const LOOK_RULES: usize = 3;
const LOOK_ZONE_SPRINGS: usize = 4;
const LOOK_ZONES: usize = 5;
const LOOK_DRAW: usize = 6;
const LOOK_COMPOSE_MEMO: usize = 7;
/// The heights of the rows not stamped (`row_size::measure`).
const LOOK_ROWS: usize = 8;
/// The conditions of the lazy slots (`lazy::ToLook`).
pub(crate) const LOOK_SLOTS: usize = 9;
/// The conditions of what the instances hide (`LazyRuntime::ask_parts`).
pub(crate) const LOOK_PARTS: usize = 10;

/// The scene's properties, and which of them were written since each one that keeps an eye on
/// them last looked. Whoever writes one goes through here (there is no other way to write them),
/// so a round compares only what was written, not the 97 000 properties of ola's window three or
/// four times over. And the springs that may be moving are kept apart: one still —at where it is
/// going, with no speed— is neither stepped nor asked whether it rests.
pub(crate) struct Props {
    all: Vec<Animated>,
    /// For each property, a bit for each looker that has it on its list.
    listed: Vec<u16>,
    lists: [Vec<u32>; LOOKERS],
    /// Every property that is not exactly still is here (and some that are).
    moving: Vec<u32>,
    in_moving: Vec<bool>,
    /// `PLEAMAR_CHECK_DIRTY`: what each looker saw, all of it, to check that nothing off its list changed.
    check: Option<Box<[Vec<(u32, u32, u32)>; LOOKERS]>>,
    /// (`PLEAMAR_CHECK_DIRTY`) how many were written, all told, since the last report.
    pub(crate) writes: u64,
    /// (`PLEAMAR_CHECK_DIRTY`) by whom.
    pub(crate) writers: std::collections::HashMap<&'static std::panic::Location<'static>, u64>,
}

const LISTED_ALL: u16 = (1 << LOOKERS) - 1;

/// Exactly still: where it is going, with no speed. A spring like this is not stepped (`Animated::step`
/// returns at once) and rests (`at_rest`); settling it changes nothing.
fn exactly_still(a: &Animated) -> bool {
    a.v.to_bits() == 0 && a.x.to_bits() == a.target.to_bits() && a.x == a.target
}

fn bits(a: &Animated) -> (u32, u32, u32) {
    (a.x.to_bits(), a.v.to_bits(), a.target.to_bits())
}

impl Default for Props {
    fn default() -> Self {
        Props::new(Vec::new())
    }
}

impl std::ops::Deref for Props {
    type Target = [Animated];
    fn deref(&self) -> &[Animated] {
        &self.all
    }
}

impl std::ops::Index<usize> for Props {
    type Output = Animated;
    fn index(&self, k: usize) -> &Animated {
        &self.all[k]
    }
}

/// Written through `props[k]`: on every list, whether it changed or not (who only might write, compares first).
impl std::ops::IndexMut<usize> for Props {
    #[track_caller]
    fn index_mut(&mut self, k: usize) -> &mut Animated {
        self.mark(k);
        &mut self.all[k]
    }
}

impl Props {
    pub(crate) fn new(all: Vec<Animated>) -> Self {
        let n = all.len();
        let check = std::env::var_os("PLEAMAR_CHECK_DIRTY").map(|_| Box::new(std::array::from_fn(|_| all.iter().map(bits).collect())));
        let moving: Vec<u32> = (0..n as u32).filter(|k| !exactly_still(&all[*k as usize])).collect();
        let mut in_moving = vec![false; n];
        for &k in &moving {
            in_moving[k as usize] = true;
        }
        Props { all, listed: vec![LISTED_ALL; n], lists: std::array::from_fn(|_| (0..n as u32).collect()), moving, in_moving, check, writes: 0, writers: Default::default() }
    }

    /// Extends (tail) or resets (reused hole) properties for an attached lazy branch slot.
    pub(crate) fn attach_range(&mut self, range: std::ops::Range<usize>, items: &[(&'static str, f32, Spring)], reused: bool) {
        if reused {
            for (k, &(_, init, spring)) in range.zip(items) {
                self.all[k] = Animated::at(init, spring);
                self.mark(k);
            }
        } else {
            for &(_, init, spring) in items {
                let k = self.all.len();
                let a = Animated::at(init, spring);
                self.all.push(a);
                self.listed.push(LISTED_ALL);
                for list in &mut self.lists {
                    list.push(k as u32);
                }
                self.in_moving.push(false);
                if let Some(c) = &mut self.check {
                    let b = bits(&a);
                    for seen in c.iter_mut() {
                        seen.push(b);
                    }
                }
            }
        }
    }

    /// The spring a property moves with from now on (one of a row given by a branch attached to it).
    pub(crate) fn set_spring(&mut self, k: usize, spring: Spring) {
        if let Some(a) = self.all.get_mut(k) {
            a.spring = spring;
        }
    }

    /// Resets detached properties to still `0.0` so they never keep the render loop awake.
    pub(crate) fn reset_still(&mut self, range: std::ops::Range<usize>) {
        for k in range {
            if let Some(a) = self.all.get_mut(k) {
                *a = Animated::at(0.0, Spring::INSTANT);
                self.mark(k);
            }
        }
    }

    /// It was (or may have been) written.
    #[inline]
    #[track_caller]
    pub(crate) fn mark(&mut self, k: usize) {
        if self.check.is_some() {
            *self.writers.entry(std::panic::Location::caller()).or_default() += 1;
        }
        let l = &mut self.listed[k];
        if *l != LISTED_ALL {
            for (b, list) in self.lists.iter_mut().enumerate() {
                if *l & (1 << b) == 0 {
                    list.push(k as u32);
                }
            }
            *l = LISTED_ALL;
        }
        if !self.in_moving[k] {
            self.in_moving[k] = true;
            self.moving.push(k as u32);
        }
        self.writes += 1;
    }

    /// Written only if it is not that already: `set`.
    #[inline]
    #[track_caller]
    pub(crate) fn set(&mut self, k: usize, x: f32) {
        let a = &self.all[k];
        if a.x.to_bits() != x.to_bits() || a.target.to_bits() != x.to_bits() || a.v.to_bits() != 0 {
            self.mark(k);
            self.all[k].set(x);
        }
    }

    /// Its target written, only if it is not that already.
    #[inline]
    #[track_caller]
    pub(crate) fn set_target(&mut self, k: usize, t: f32) {
        if self.all[k].target.to_bits() != t.to_bits() {
            self.mark(k);
            self.all[k].target = t;
        }
    }

    /// All of them, as written (a scene measured again, settled when it is read): every one on every list.
    #[track_caller]
    pub(crate) fn all_mut(&mut self) -> &mut [Animated] {
        for k in 0..self.all.len() {
            self.mark(k);
        }
        &mut self.all
    }

    /// These, to be written (a sort's slots, a keyed list's places): marked first.
    #[track_caller]
    pub(crate) fn some_mut(&mut self, which: impl IntoIterator<Item = u32>) -> &mut [Animated] {
        for k in which {
            if (k as usize) < self.all.len() {
                self.mark(k as usize);
            }
        }
        &mut self.all
    }

    /// What was written since that looker last asked, into `into` (which is cleared first); off its list.
    pub(crate) fn take_written(&mut self, looker: usize, into: &mut Vec<u32>) {
        into.clear();
        std::mem::swap(into, &mut self.lists[looker]);
        for &k in into.iter() {
            self.listed[k as usize] &= !(1 << looker);
        }
        if let Some(c) = &mut self.check {
            let seen = &mut c[looker];
            let mut on_list = vec![false; self.all.len()];
            for &k in into.iter() {
                on_list[k as usize] = true;
            }
            for (k, a) in self.all.iter().enumerate() {
                let now = bits(a);
                if seen[k] != now {
                    if !on_list[k] {
                        eprintln!("check dirty · property {k} changed off the list of looker {looker}: {:?} → {:?}", seen[k], now);
                    }
                    seen[k] = now;
                }
            }
        }
    }

    /// The springs one step on (or, with reduced motion, settled): only those that may be moving.
    pub(crate) fn step(&mut self, dt: f32, reduced_motion: bool) {
        if let Some(_c) = &self.check {
            for (k, a) in self.all.iter().enumerate() {
                if !self.in_moving[k] && !exactly_still(a) {
                    eprintln!("check dirty · property {k} is moving and was not among those that may: x {} v {} target {}", a.x, a.v, a.target);
                }
            }
        }
        let mut i = 0;
        while i < self.moving.len() {
            let k = self.moving[i] as usize;
            let a = &mut self.all[k];
            let before = bits(a);
            if reduced_motion {
                a.settle();
            } else {
                a.step(dt);
            }
            let changed = bits(a) != before;
            let still = exactly_still(a);
            if changed {
                self.mark(k);
            }
            if still {
                self.in_moving[k] = false;
                self.moving.swap_remove(i);
            } else {
                i += 1;
            }
        }
    }

    /// Every spring settled where it was going.
    pub(crate) fn settle_all(&mut self) {
        for i in 0..self.moving.len() {
            let k = self.moving[i] as usize;
            let before = bits(&self.all[k]);
            self.all[k].settle();
            if bits(&self.all[k]) != before {
                self.mark(k);
            }
        }
    }

    /// What that looker has on its list now (written since it last asked), in the order written.
    pub(crate) fn listed_for(&self, looker: usize) -> &[u32] {
        &self.lists[looker]
    }

    /// Those that may be moving (any not here is exactly still).
    pub(crate) fn maybe_moving(&self) -> &[u32] {
        &self.moving
    }
}

/// Those that keep an eye on what the facts are (`Facts::take_written`): each pass of the readers
/// (before the rules, the behaviors, after the springs: the same numbers as their passes), whether
/// what is bound has to be brought up to date before the rules (`FACTS_AT_BINDS`), and the
/// stretches of the drawing (`DrawList::compose`).
const FACT_LOOKERS: usize = 11;
const FLOOK_AT_BINDS: usize = 3;
const FLOOK_DRAW: usize = 4;
const FLOOK_ROWS: usize = 5;
const FLOOK_COMPOSE_MEMO: usize = 6;
const FLOOK_ZONES: usize = 7;
pub(crate) const FLOOK_SLOTS: usize = 8;
const FLOOK_RULES: usize = 9;
pub(crate) const FLOOK_PARTS: usize = 10;
const FACT_LISTED_ALL: u16 = (1 << FACT_LOOKERS) - 1;

/// The scene's facts, and which of them were written since each one that keeps an eye on them last
/// looked, as `Props` does for the properties: whoever writes one goes through here (`facts[k] = v`,
/// `get_mut`, `push`: there is no `&mut [f32]` to be had), so a round looks only at what was
/// written. `input.idle` is written in every round: only those that read it look at it again, not
/// every bind of the scene, nor every stretch of the drawing.
pub struct Facts {
    all: Vec<f32>,
    /// For each fact, a bit for each looker that has it on its list.
    listed: Vec<u16>,
    lists: [Vec<u32>; FACT_LOOKERS],
    /// `PLEAMAR_CHECK_DIRTY`: what each looker saw, all of it, to check that nothing off its list changed.
    check: Option<Box<[Vec<u32>; FACT_LOOKERS]>>,
}

impl Default for Facts {
    fn default() -> Self {
        Facts::new(Vec::new())
    }
}

impl std::ops::Deref for Facts {
    type Target = [f32];
    fn deref(&self) -> &[f32] {
        &self.all
    }
}

impl std::ops::Index<usize> for Facts {
    type Output = f32;
    fn index(&self, k: usize) -> &f32 {
        &self.all[k]
    }
}

/// Written through `facts[k]`: on every list, whether it changed or not (whoever looks compares).
impl std::ops::IndexMut<usize> for Facts {
    fn index_mut(&mut self, k: usize) -> &mut f32 {
        self.mark(k);
        &mut self.all[k]
    }
}

impl Facts {
    pub(crate) fn new(all: Vec<f32>) -> Self {
        let n = all.len();
        let check = std::env::var_os("PLEAMAR_CHECK_DIRTY").map(|_| Box::new(std::array::from_fn(|_| all.iter().map(|v| v.to_bits()).collect())));
        Facts { all, listed: vec![FACT_LISTED_ALL; n], lists: std::array::from_fn(|_| (0..n as u32).collect()), check }
    }

    #[inline]
    fn mark(&mut self, k: usize) {
        let l = &mut self.listed[k];
        if *l != FACT_LISTED_ALL {
            for (b, list) in self.lists.iter_mut().enumerate() {
                if *l & (1 << b) == 0 {
                    list.push(k as u32);
                }
            }
            *l = FACT_LISTED_ALL;
        }
    }

    /// That one, to be written (or not): marked.
    pub(crate) fn get_mut(&mut self, k: usize) -> Option<&mut f32> {
        if k < self.all.len() {
            self.mark(k);
        }
        self.all.get_mut(k)
    }

    /// One more (an attached branch's own facts), on every list.
    pub(crate) fn push(&mut self, v: f32) {
        let k = self.all.len();
        self.all.push(v);
        self.listed.push(FACT_LISTED_ALL);
        for list in &mut self.lists {
            list.push(k as u32);
        }
        if let Some(c) = &mut self.check {
            for seen in c.iter_mut() {
                seen.push(v.to_bits());
            }
        }
    }

    /// What was written since that looker last asked, into `into` (which is cleared first); off its list.
    pub(crate) fn take_written(&mut self, looker: usize, into: &mut Vec<u32>) {
        into.clear();
        std::mem::swap(into, &mut self.lists[looker]);
        for &k in into.iter() {
            self.listed[k as usize] &= !(1 << looker);
        }
        if let Some(c) = &mut self.check {
            let seen = &mut c[looker];
            let mut on_list = vec![false; self.all.len()];
            for &k in into.iter() {
                on_list[k as usize] = true;
            }
            seen.resize(self.all.len(), 0);
            for (k, a) in self.all.iter().enumerate() {
                let now = a.to_bits();
                if seen[k] != now {
                    if !on_list[k] {
                        eprintln!("check dirty · fact {k} changed off the list of looker {looker}: {} → {}", f32::from_bits(seen[k]), a);
                    }
                    seen[k] = now;
                }
            }
        }
    }
}

/// Who would see a property move. A blink, a wave or a spin —and a `let` or a
/// spring made from one— keeps the rounds coming only while something sees it:
/// the drawing read it the last time it was put together (`compose_seen`), or
/// something else in the scene names it —a rule, a zone, a popup's place, a
/// surface, a page's condition (`outside`)—, or it feeds, through the behaviors,
/// a property one of those reads. A sticker's `cell: floor(time * 12)` in a row
/// scrolled away, a face's blink on a page not shown, a wave whose group's
/// `show:` is false: the scene went round at the monitor's pace for them, all
/// day. They are worked out as before in every round that happens; only they no
/// longer make rounds happen. A wave is a function of the time, so it is where it
/// should be the next time it is seen; a blink keeps its own appointments; a spin
/// (and `time`) goes on from where it was, as the shaders' clock does
/// (`shader_clock`); a spring nobody sees is put where it was going when the
/// scene rests (`settle`), as it would have got there.
#[derive(Default)]
struct Onlookers {
    /// Which scene it was worked out for (its behaviors, where they are and how many, and its properties).
    of: (usize, usize),
    /// A bit for each property named anywhere but in the drawing and the behaviors.
    outside: Vec<bool>,
    /// Of those, the ones named only by what came in with a row or a mount, and not its own: by which slots.
    named_by: std::collections::HashMap<u32, Vec<usize>, ByNumber>,
    /// For each property, the properties written by the behaviors that read it:
    /// `feeds[starts[p]..starts[p + 1]]`.
    starts: Vec<u32>,
    feeds: Vec<u32>,
    /// Extra read->write edges contributed by attached lazy branch slots (O(part) attach/detach).
    extra_feeds: std::collections::HashMap<u32, Vec<u32>, ByNumber>,
    /// Seen too while it is being worked out who sleeps (`hold`).
    held: std::collections::HashSet<u32, ByNumber>,
    /// This round's answers, and the way already walked to find one.
    answers: std::collections::HashMap<u32, bool, ByNumber>,
    walked: std::collections::HashSet<u32, ByNumber>,
    stack: Vec<u32>,
}

/// A property's number looked up thousands of times a round.
type ByNumber = std::hash::BuildHasherDefault<crate::scene::KeyHasher>;

/// Worked out where the scene was read (`prepare_readers`): naming everything outside the
/// drawing takes a while in a big scene, and the thread that paints should not wait for it.
type PreparedOnlookers = ((usize, usize), Vec<bool>, Vec<u32>, Vec<u32>);
static PREPARED_ONLOOKERS: std::sync::Mutex<Option<PreparedOnlookers>> = std::sync::Mutex::new(None);

/// Notes every `PropId(n)` that goes by, as `{:?}` writes it: what anything of the
/// scene names, whatever kind of thing it is and wherever in it, read or written
/// (a written one taken as read only keeps a round going that might have rested).
struct NamesProps<F: FnMut(usize)> {
    note: F,
    /// How much of `PropId(` has just gone by, and the number after it.
    matched: usize,
    number: Option<u64>,
}

impl<F: FnMut(usize)> std::fmt::Write for NamesProps<F> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        const START: &[u8] = b"PropId(";
        for &b in s.as_bytes() {
            if self.matched == START.len() {
                if b.is_ascii_digit() {
                    self.number = Some(self.number.unwrap_or(0).saturating_mul(10).saturating_add((b - b'0') as u64));
                    continue;
                }
                if let (b')', Some(n)) = (b, self.number) {
                    (self.note)(n as usize);
                }
                self.matched = 0;
                self.number = None;
            }
            self.matched = if b == START[self.matched] {
                self.matched + 1
            } else if b == START[0] {
                1
            } else {
                0
            };
        }
        Ok(())
    }
}

/// What each behavior reads, with what the binds before it in the same stretch read for it, in
/// their own order: for each that is worked out again only when that moves.
fn reads_of_behaviors(behaviors: &[Behavior]) -> Vec<(u32, Vec<u32>, Vec<u32>)> {
    let mut bind_of: std::collections::HashMap<u32, usize> = std::collections::HashMap::new();
    for (k, b) in behaviors.iter().enumerate() {
        match b {
            Behavior::Bind { prop, .. } => { bind_of.insert(prop.0, k); }
            Behavior::Sort { ord, pos, .. } => {
                for p in ord.iter().chain(pos) { bind_of.insert(p.0, k); }
            }
            Behavior::Places { at, .. } => {
                for p in at { bind_of.insert(p.0, k); }
            }
            _ => {}
        }
    }
    let mut deep: Vec<Option<(Vec<u32>, Vec<u32>)>> = vec![None; behaviors.len()];
    for (k, b) in behaviors.iter().enumerate() {
        let (mut p, mut f) = (Vec::new(), Vec::new());
        match b {
            Behavior::Follow { to, .. } | Behavior::Bind { to, .. } => to.inputs(&mut p, &mut f),
            Behavior::Sort { keys, .. } => {
                for e in keys.iter().flatten() { e.inputs(&mut p, &mut f); }
            }
            Behavior::Places { places, lengths, start, .. } => {
                for e in places.iter().chain(lengths).chain([&**start]) { e.inputs(&mut p, &mut f); }
            }
            _ => continue,
        }
        for q in p.clone() {
            if let Some(&j) = bind_of.get(&q).filter(|&&j| j < k)
                && let Some((jf, jp)) = &deep[j]
            {
                f.extend_from_slice(jf);
                p.extend_from_slice(jp);
            }
        }
        f.sort_unstable();
        f.dedup();
        p.sort_unstable();
        p.dedup();
        deep[k] = Some((f, p));
    }
    deep.into_iter().enumerate().filter_map(|(k, d)| d.map(|(f, p)| (k as u32, f, p))).collect()
}

/// Each property that behavior writes.
fn for_each_written(b: &Behavior, mut each: impl FnMut(PropId)) {
    match b {
        Behavior::Blink { prop, .. } | Behavior::Wave { prop, .. } | Behavior::Follow { prop, .. } | Behavior::Bind { prop, .. } | Behavior::Advance { prop, .. } => each(*prop),
        Behavior::Sort { ord, pos, .. } => ord.iter().chain(pos).copied().for_each(each),
        Behavior::Places { at, .. } => at.iter().copied().for_each(each),
        Behavior::Keep { scroll, .. } | Behavior::Stick { scroll, .. } => each(*scroll),
        Behavior::Gaze { x, y, .. } => [*x, *y].into_iter().for_each(each),
    }
}

/// What that behavior reads.
fn reads_of_behavior(b: &Behavior, reads: &mut Vec<u32>, facts: &mut Vec<u32>) {
    match b {
        Behavior::Blink { .. } => {}
        Behavior::Wave { amplitude, .. } => amplitude.inputs(reads, facts),
        Behavior::Follow { to, .. } | Behavior::Bind { to, .. } => to.inputs(reads, facts),
        Behavior::Advance { per_second, .. } => per_second.inputs(reads, facts),
        Behavior::Sort { keys, .. } => keys.iter().flatten().for_each(|e| e.inputs(reads, facts)),
        Behavior::Places { places, lengths, start, .. } => places.iter().chain(lengths).chain([&**start]).for_each(|e| e.inputs(reads, facts)),
        Behavior::Keep { starts, lengths, until, .. } => starts.iter().chain(lengths).chain([&**until]).for_each(|e| e.inputs(reads, facts)),
        Behavior::Stick { until, shown, .. } => [until, shown].into_iter().for_each(|e| e.inputs(reads, facts)),
        Behavior::Gaze { center, rest, .. } => [&center.0, &center.1, &rest.0, &rest.1].into_iter().for_each(|e| e.inputs(reads, facts)),
    }
}

/// What the behaviors read and write: `(read, written)`, once for each behavior that does.
fn feeds_of_behaviors(behaviors: &[Behavior]) -> Vec<(u32, u32)> {
    let mut edges = Vec::new();
    let (mut reads, mut facts) = (Vec::new(), Vec::new());
    for b in behaviors {
        reads.clear();
        facts.clear();
        reads_of_behavior(b, &mut reads, &mut facts);
        for &r in &reads {
            for_each_written(b, |w| if w.0 != r { edges.push((r, w.0)) });
        }
    }
    edges
}

/// What zones, `z:` blocks and rules name: all the time, and only when a rule fires.
fn named_outside(zones: &[Zone], zblocks: &[crate::scene::ZBlock], zone_springs: &[(crate::scene::ZoneId, PropId, PropId)], rules: &[Rule]) -> (Vec<u32>, Vec<u32>) {
    use std::fmt::Write;
    let (mut always, mut firing) = (std::collections::BTreeSet::new(), std::collections::BTreeSet::new());
    let name = |x: &dyn std::fmt::Debug, into: &mut std::collections::BTreeSet<u32>| {
        let mut w = NamesProps { note: |n| { into.insert(n as u32); }, matched: 0, number: None };
        let _ = write!(w, "{x:?} ");
    };
    for z in zones { name(z, &mut always); }
    for z in zblocks { name(z, &mut always); }
    name(&zone_springs, &mut always);
    for r in rules {
        name(&r.when, &mut always);
        if let Some(g) = &r.guard { name(g, &mut firing); }
        for e in &r.effects {
            name(e, if matches!(e, Effect::Fling { .. } | Effect::Halt { .. }) { &mut always } else { &mut firing });
        }
    }
    (always.into_iter().collect(), firing.into_iter().collect())
}

/// `lazy::Reads` of a prototype, in its own numbers.
fn work_out_reads(p: &crate::lazy::LazyProto) -> crate::lazy::Reads {
    let (named, named_firing) = named_outside(&p.zones, &p.zblocks, &p.zone_springs, &p.rules);
    crate::lazy::Reads { behaviors: reads_of_behaviors(&p.behaviors), named, named_firing, feeds: feeds_of_behaviors(&p.behaviors) }
}

/// `PLEAMAR_LAZY_CHECK`: what was worked out from the prototype is what the instance itself says.
fn check_reads(reads: &crate::lazy::Reads, stamped: &crate::lazy::Stamped, clock: Option<u32>) {
    assert_eq!(reads.behaviors, reads_of_behaviors(&stamped.behaviors), "what an instance's behaviors read");
    let sorted = |mut v: Vec<(u32, u32)>| { v.sort_unstable(); v };
    assert_eq!(sorted(reads.feeds.clone()), sorted(feeds_of_behaviors(&stamped.behaviors)), "what an instance's behaviors feed");
    let (always, firing) = named_outside(&stamped.zones, &stamped.zblocks, &stamped.zone_springs, &stamped.rules);
    let all = |a: &[u32], b: &[u32]| a.iter().copied().chain(b.iter().copied().filter(|p| Some(*p) != clock)).collect::<std::collections::BTreeSet<u32>>();
    assert_eq!(all(&reads.named, &reads.named_firing), all(&always, &firing), "what an instance's zones and rules name");
}

impl Onlookers {
    fn scene_id(scene: &Scene) -> (usize, usize) {
        (scene.behaviors.as_ptr() as usize ^ scene.behaviors.len(), scene.props.len())
    }

    /// What reads each property outside the drawing and the behaviors, and what each behavior reads and writes.
    fn work_out(scene: &Scene) -> (Vec<bool>, Vec<u32>, Vec<u32>) {
        let t0 = crate::clock::now();
        let made = Self::work_out_now(scene);
        if crate::gpu::timing_enabled() {
            println!("timing · who would see what moves on its own: worked out in {:.1} ms", crate::clock::since(t0).as_secs_f64() * 1000.0);
        }
        made
    }

    fn work_out_now(scene: &Scene) -> (Vec<bool>, Vec<u32>, Vec<u32>) {
        use std::fmt::Write;
        let n = scene.props.len();
        let mut outside = vec![false; n];
        {
            // Everything the scene holds but its drawing (`compose_seen` says what that read)
            // and its behaviors (followed below). One at a time: a single string of a scene
            // with tens of thousands of rules would be hundreds of megabytes. Gathered first and
            // read on several threads (each item alone, so the marks are the same in any order):
            // a scene of 15 000 zones and 17 000 rules took a second on one.
            let mut all: Vec<(&(dyn std::fmt::Debug + Sync), bool)> = Vec::new();
            for x in &scene.zones {
                all.push((x, false));
            }
            for x in &scene.zblocks {
                all.push((x, false));
            }
            for x in &scene.hints {
                all.push((x, false));
            }
            all.push((&scene.zone_springs, false));
            all.push((&scene.nest, false));
            for x in &scene.layers {
                all.push((x, false));
            }
            for x in &scene.gestures {
                all.push((x, false));
            }
            all.push((&scene.pose, false));
            for x in &scene.postures {
                all.push((x, false));
            }
            // A rule's guard and effects are read when it fires, with whatever the properties are
            // worth then: they see the scene's `time` no more than a press does, and a piece that
            // notes `hit_at = time` on a press does not keep its window going round. (Its trigger
            // —`on change`, `while`— is read all the time, and a fling's `until` while it glides.)
            for x in &scene.rules {
                all.push((&x.when, false));
                if let Some(g) = &x.guard {
                    all.push((g, true));
                }
                for e in &x.effects {
                    if matches!(e, Effect::Fling { .. } | Effect::Halt { .. }) {
                        all.push((e, false));
                    } else {
                        all.push((e, true));
                    }
                }
            }
            for x in &scene.surfaces {
                all.push((x, false));
            }
            all.push((&scene.blur, false));
            all.push((&scene.blur_values, false));
            all.push((&scene.lens_image_while, false));
            all.push((&scene.lens_every, false));
            all.push((&scene.lens_hold_while, false));
            all.push((&scene.keyboard_while, false));
            all.push((&scene.permissions, false));
            for x in &scene.popups {
                all.push((x, false));
            }
            all.push((&scene.models, false));
            all.push((&scene.plugins, false));
            all.push((&scene.services, false));
            for x in &scene.pages {
                all.push((x, false));
            }
            all.push((&scene.prop_aliases, false));
            let clock = scene.clock.map(|p| p.0 as usize);
            // Each item's names marked; one read at firing leaves the clock as it found it.
            fn name_all(named: &mut Vec<bool>, items: &[(&(dyn std::fmt::Debug + Sync), bool)], clock: Option<usize>) {
                for (x, at_firing) in items {
                    let was = clock.and_then(|k| named.get(k).copied());
                    let mut w = NamesProps { note: |n| if let Some(x) = named.get_mut(n) { *x = true; }, matched: 0, number: None };
                    let _ = write!(w, "{x:?} ");
                    if let (true, Some(k), Some(was)) = (*at_firing, clock, was) {
                        named[k] = was;
                    }
                }
            }
            let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, 8);
            let chunk = all.len().div_ceil(threads).max(512);
            if all.len() <= chunk {
                name_all(&mut outside, &all, clock);
            } else {
                let parts: Vec<Vec<bool>> = std::thread::scope(|s| {
                    let running: Vec<_> = all
                        .chunks(chunk)
                        .map(|part| {
                            s.spawn(move || {
                                let mut named = vec![false; n];
                                name_all(&mut named, part, clock);
                                named
                            })
                        })
                        .collect();
                    running.into_iter().map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e))).collect()
                });
                for part in parts {
                    for (o, p) in outside.iter_mut().zip(part) {
                        *o |= p;
                    }
                }
            }
        }
        // What each behavior reads, and what it writes.
        let mut edges: Vec<(u32, u32)> = Vec::new();
        let (mut reads, mut facts) = (Vec::new(), Vec::new());
        for b in &scene.behaviors {
            reads.clear();
            let writes: Vec<PropId> = match b {
                Behavior::Blink { prop, .. } => vec![*prop],
                Behavior::Wave { prop, amplitude, .. } => {
                    amplitude.inputs(&mut reads, &mut facts);
                    vec![*prop]
                }
                Behavior::Follow { prop, to } | Behavior::Bind { prop, to } => {
                    to.inputs(&mut reads, &mut facts);
                    vec![*prop]
                }
                Behavior::Advance { prop, per_second } => {
                    per_second.inputs(&mut reads, &mut facts);
                    vec![*prop]
                }
                Behavior::Sort { keys, ord, pos } => {
                    for e in keys.iter().flatten() {
                        e.inputs(&mut reads, &mut facts);
                    }
                    ord.iter().chain(pos).copied().collect()
                }
                Behavior::Places { places, lengths, start, at } => {
                    for e in places.iter().chain(lengths).chain([&**start]) {
                        e.inputs(&mut reads, &mut facts);
                    }
                    at.to_vec()
                }
                Behavior::Keep { scroll, starts, lengths, until, .. } => {
                    for e in starts.iter().chain(lengths).chain([&**until]) {
                        e.inputs(&mut reads, &mut facts);
                    }
                    vec![*scroll]
                }
                Behavior::Stick { scroll, until, shown, .. } => {
                    until.inputs(&mut reads, &mut facts);
                    shown.inputs(&mut reads, &mut facts);
                    vec![*scroll]
                }
                Behavior::Gaze { x, y, center, rest, .. } => {
                    for e in [&center.0, &center.1, &rest.0, &rest.1] {
                        e.inputs(&mut reads, &mut facts);
                    }
                    vec![*x, *y]
                }
            };
            facts.clear();
            for r in &reads {
                for w in &writes {
                    if *r != w.0 {
                        edges.push((*r, w.0));
                    }
                }
            }
        }
        edges.sort_unstable();
        edges.dedup();
        let mut starts = vec![0u32; n + 1];
        for (r, _) in &edges {
            if let Some(s) = starts.get_mut(*r as usize + 1) {
                *s += 1;
            }
        }
        for k in 0..n {
            starts[k + 1] += starts[k];
        }
        let feeds = edges.iter().filter(|(r, _)| (*r as usize) < n).map(|(_, w)| *w).collect();
        (outside, starts, feeds)
    }

    fn prepare(scene: &Scene) -> PreparedOnlookers {
        let (outside, starts, feeds) = Self::work_out(scene);
        (Self::scene_id(scene), outside, starts, feeds)
    }

    /// For this round: what it found the round before is forgotten (the drawing may read other things now).
    fn begin(&mut self, scene: &Scene) {
        let id = Self::scene_id(scene);
        if self.of != id {
            let made = PREPARED_ONLOOKERS.lock().ok().and_then(|mut p| p.take()).filter(|p| p.0 == id);
            (self.outside, self.starts, self.feeds) = match made {
                Some((_, o, s, f)) => (o, s, f),
                None => Self::work_out(scene),
            };
            self.extra_feeds.clear();
            self.named_by.clear();
            self.of = id;
        }
        self.answers.clear();
    }

    /// Incrementally updates `Onlookers` for an attached lazy branch block (O(part), no full scan).
    fn attach_block(&mut self, scene: &Scene, slot: usize, block: &crate::lazy::SlotBlock, reads: &crate::lazy::Reads) -> Vec<(u32, u32)> {
        let n = scene.props.len();
        if self.outside.len() < n {
            self.outside.resize(n, false);
        }
        if self.starts.len() < n + 1 {
            let last = *self.starts.last().unwrap_or(&0);
            self.starts.resize(n + 1, last);
        }
        // (What a rule reads when it fires does not see the clock: see `work_out_now`.)
        let clock = scene.clock.map(|p| p.0);
        for &p in reads.named.iter().chain(reads.named_firing.iter().filter(|p| Some(**p) != clock)) {
            if let Some(o) = self.outside.get_mut(p as usize) {
                if !block.props.contains(&(p as usize)) && (!*o || self.named_by.contains_key(&p)) {
                    self.named_by.entry(p).or_default().push(slot);
                }
                *o = true;
            }
        }
        for &(r, w) in &reads.feeds {
            self.extra_feeds.entry(r).or_default().push(w);
        }
        self.answers.clear();
        self.of = Self::scene_id(scene);
        reads.feeds.clone()
    }

    fn detach_block(&mut self, scene: &Scene, slot: usize, block: &crate::lazy::SlotBlock, edges: &[(u32, u32)]) {
        for k in block.props.clone() {
            if let Some(o) = self.outside.get_mut(k) {
                *o = false;
            }
            self.named_by.remove(&(k as u32));
        }
        // What nothing else names of what is not its own: the scene's `time`, named by a zone of a row
        // long gone, had the window going round for good.
        let outside = &mut self.outside;
        self.named_by.retain(|&p, by| {
            by.retain(|s| *s != slot);
            if by.is_empty() && let Some(o) = outside.get_mut(p as usize) {
                *o = false;
            }
            !by.is_empty()
        });
        for &(r, w) in edges {
            if let Some(v) = self.extra_feeds.get_mut(&r) {
                if let Some(pos) = v.iter().position(|&x| x == w) {
                    v.swap_remove(pos);
                }
            }
        }
        self.answers.clear();
        self.of = Self::scene_id(scene);
    }

    /// From here on those properties are seen, and so is all that feeds them (what the conditions
    /// of the lazy branches read, for `Sleepers::work_out`); with none, as before.
    fn hold(&mut self, props: &[u32]) {
        self.held.clear();
        self.held.extend(props.iter().copied());
        self.answers.clear();
    }

    /// Whether something sees that property: the drawing read it (`drawn`), something
    /// outside the drawing names it, or it feeds one of those through the behaviors.
    fn seen(&mut self, prop: u32, drawn: &crate::scene::Seen) -> bool {
        self.seen_by(prop, drawn, true)
    }

    /// What the behaviors that read that property write.
    fn fed_by(&self, prop: u32) -> Vec<u32> {
        let p = prop as usize;
        let fixed = match (self.starts.get(p), self.starts.get(p + 1)) {
            (Some(a), Some(b)) => &self.feeds[*a as usize..*b as usize],
            _ => &[],
        };
        fixed.iter().chain(self.extra_feeds.get(&prop).into_iter().flatten()).copied().collect()
    }

    fn seen_by(&mut self, prop: u32, drawn: &crate::scene::Seen, own_drawn: bool) -> bool {
        let Onlookers { outside, starts, feeds, extra_feeds, held, answers, walked, stack, .. } = self;
        // Read by nothing drawn, named by nothing outside, feeding nothing: unseen, with no walk
        // (most of what sleeps, see `Sleepers`).
        let p = prop as usize;
        if own_drawn
            && p < outside.len()
            && starts.len() == outside.len() + 1
            && !outside[p]
            && drawn.read_prop(p) == Some(false)
            && starts[p] == starts[p + 1]
            && !extra_feeds.contains_key(&prop)
            && !held.contains(&prop)
        {
            return false;
        }
        if let Some(a) = answers.get(&prop).filter(|_| own_drawn) {
            return *a;
        }
        // Not worked out for this scene's properties, or a drawing put together for fewer: seen.
        let n = outside.len();
        let mut answer = n == 0 || starts.len() != n + 1 || prop as usize >= n;
        if !answer {
            walked.clear();
            stack.clear();
            stack.push(prop);
            walked.insert(prop);
            while let Some(p) = stack.pop() {
                let known = if p == prop { None } else { answers.get(&p).copied() };
                let drawn_here = (own_drawn || p != prop) && drawn.read_prop(p as usize).unwrap_or(true);
                if known == Some(true) || outside[p as usize] || drawn_here || held.contains(&p) {
                    answer = true;
                    break;
                }
                // Already found unseen, with all it feeds.
                if known == Some(false) {
                    continue;
                }
                // Too far to follow: taken as seen.
                if walked.len() > 50_000 {
                    answer = true;
                    break;
                }
                for &q in &feeds[starts[p as usize] as usize..starts[p as usize + 1] as usize] {
                    if (q as usize) < n && walked.insert(q) {
                        stack.push(q);
                    }
                }
                if let Some(extra) = extra_feeds.get(&p) {
                    for &q in extra {
                        if (q as usize) < n && walked.insert(q) {
                            stack.push(q);
                        }
                    }
                }
            }
        }
        if own_drawn {
            answers.insert(prop, answer);
        }
        answer
    }
}

/// What a draw list was made from: while all of it holds, the list holds.
/// What a result read —facts and properties, by `scene::Seen`— and what they
/// were: the result holds for as long as they do.
#[derive(Default)]
struct ReadMemo {
    valid: bool,
    seen: crate::scene::Seen,
    read_facts: Vec<u32>,
    read_props: Vec<u32>,
    facts: Vec<f32>,
    props: Vec<(f32, f32)>,
}

impl ReadMemo {
    fn holds(&self, facts: &[f32], props: &[crate::scene::Animated]) -> bool {
        self.valid
            && self.read_facts.iter().zip(&self.facts).all(|(k, v)| facts.get(*k as usize).is_some_and(|f| f.to_bits() == v.to_bits()))
            && self.read_props.iter().zip(&self.props).all(|(k, v)| props.get(*k as usize).is_some_and(|p| p.x.to_bits() == v.0.to_bits() && p.v.to_bits() == v.1.to_bits()))
    }
    /// Where to note what is read while the result is worked out.
    fn start(&mut self, facts: usize, props: usize) -> &crate::scene::Seen {
        self.seen.reset(facts, props);
        &self.seen
    }
    /// What was read, kept with what it was now.
    fn keep(&mut self, facts: &[f32], props: &[crate::scene::Animated]) {
        self.seen.take(&mut self.read_facts, &mut self.read_props);
        self.facts = self.read_facts.iter().map(|k| facts[*k as usize]).collect();
        self.props = self.read_props.iter().map(|k| (props[*k as usize].x, props[*k as usize].v)).collect();
        self.valid = true;
    }
}

/// Each zone as it was last worked out —alive (not hidden, not on a copy for a
/// monitor that is not there, `active:`) and its box—, with what that read: it
/// is worked out again only when some of that changed. A window drawing, an
/// effect turning, the mouse moving: none of them moves a zone, and every round
/// went through all of them (2600 in pleamar-wm's scene) to find the same.
#[derive(Default)]
struct ZoneMemo {
    /// The drawing's hidden instructions it was worked out with: their version and how many (`DrawList::hidden_version`).
    hidden: (u64, usize),
    /// What was not there then (`gaps`: in order, joined).
    absent: Vec<std::ops::Range<usize>>,
    live: Vec<bool>,
    bounds: Vec<Option<[f32; 4]>>,
    /// Each zone's own: whether it could be alive (not hidden, not absent),
    /// what its `active:` and its box read, and what that was. When something
    /// changed, only the zones that read it are worked out again: a panel
    /// sliding in moves its own zones, not the other two thousand.
    each: Vec<OneZone>,
    /// The zones that read each property, and each fact (with `SEEN_FACT` on). One that no longer
    /// reads it may still be there (it is found unchanged); how many are.
    readers: std::collections::HashMap<u32, Vec<u32>>,
    left: usize,
    /// The properties and the facts written since it last looked: the zones that read those are
    /// asked, no other can have changed.
    written: Vec<u32>,
    written_facts: Vec<u32>,
    /// Those to be worked out whatever they read: a block's, attached or let go.
    again: Vec<u32>,
    /// The ones with `yields:`, in order.
    yielders: Vec<u32>,
    /// Those that came to life or stopped being since the pointer last looked at them (`take_turned`);
    /// all of them with a new scene.
    turned: Vec<u32>,
    all_turned: bool,
    /// Those that some other scrolls inside (`Zone::within`).
    lists: std::collections::HashSet<u32, ByNumber>,
    /// Goes up when one that counts for a surface's regions comes to life, stops being, or has
    /// another box: any but those inside a list that is there (`in_a_list`).
    version: u64,
    seen: crate::scene::Seen,
}

#[derive(Default)]
struct OneZone {
    hidden: bool,
    absent: bool,
    /// It was inside a list that was there when last worked out (`ZoneMemo::in_a_list`).
    in_list: bool,
    reads: Vec<u32>,
    values: Vec<(f32, f32)>,
}

impl OneZone {
    fn heap(&self) -> usize {
        self.reads.capacity() * 4 + self.values.capacity() * 8
    }

    /// What it read is what it was.
    fn holds(&self, facts: &[f32], props: &[crate::scene::Animated]) -> bool {
        self.reads.iter().zip(&self.values).all(|(r, v)| {
            if r & crate::scene::SEEN_FACT != 0 {
                facts.get((r & !crate::scene::SEEN_FACT) as usize).is_some_and(|f| f.to_bits() == v.0.to_bits())
            } else {
                props.get(*r as usize).is_some_and(|p| p.x.to_bits() == v.0.to_bits() && p.v.to_bits() == v.1.to_bits())
            }
        })
    }
}

impl ZoneMemo {
    /// The zones in `range` are other ones (a block attached, at the end or where another was, or
    /// let go): dead until they are worked out.
    fn clear_range(&mut self, range: std::ops::Range<usize>) {
        if self.each.len() < range.start {
            return; // (Never worked out yet: `update` will go through all of them.)
        }
        if self.each.len() < range.end {
            self.each.resize_with(range.end, OneZone::default);
            self.live.resize(range.end, false);
            self.bounds.resize(range.end, None);
        }
        for k in range {
            self.left += self.each[k].reads.len();
            let counts = self.bounds[k].is_some() && !self.each[k].in_list;
            self.each[k] = OneZone::default();
            self.live[k] = false;
            self.version += (counts || self.lists.contains(&(k as u32))) as u64;
            self.bounds[k] = None;
            self.again.push(k as u32);
        }
    }

    /// Those that came to life or stopped being since this was last asked, in order; `None`: any may have.
    fn take_turned(&mut self) -> Option<Vec<u32>> {
        let mut turned = std::mem::take(&mut self.turned);
        turned.sort_unstable();
        turned.dedup();
        (!std::mem::take(&mut self.all_turned)).then_some(turned)
    }

    /// Whether a zone scrolls inside a list whose own box is there: it takes the pointer only
    /// where that shows it (`Scene::visible_part`), so the list's box is enough for a region, and
    /// what moves in it as it scrolls changes none.
    fn in_a_list(&self, scene: &Scene, k: usize) -> bool {
        scene.zones[k].within.is_some_and(|l| self.bounds.get(l.0 as usize).is_some_and(Option::is_some))
    }

    /// The boxes a surface's input region is made of.
    fn for_regions<'a>(&'a self, scene: &'a Scene) -> impl Iterator<Item = [f32; 4]> + 'a {
        self.bounds.iter().enumerate().filter_map(|(k, b)| b.filter(|_| !self.in_a_list(scene, k)))
    }

    /// Each zone alive or not, and its box, as they are now.
    fn fresh(scene: &Scene, c: Ctx, hidden: &[bool], absent: &[std::ops::Range<usize>]) -> (Vec<bool>, Vec<Option<[f32; 4]>>) {
        let live: Vec<bool> = scene.zones.iter().map(|z| !hidden.get(z.at).copied().unwrap_or(false) && !absent.iter().any(|r| r.contains(&z.at)) && z.active.is_true(c)).collect();
        let bounds = scene.zones.iter().zip(&live).map(|(z, l)| if *l { z.bounds(c) } else { None }).collect();
        (live, bounds)
    }

    /// Worked out again those whose reads changed. `absent`: in order and joined (`gaps`). `check`:
    /// all of them are worked out anyway and a difference is said.
    fn update(&mut self, scene: &Scene, facts: &mut Facts, props: &mut Props, (hidden, hidden_version): (&[bool], u64), absent: &[std::ops::Range<usize>], check: bool) {
        props.take_written(LOOK_ZONES, &mut self.written);
        facts.take_written(FLOOK_ZONES, &mut self.written_facts);
        let (props, facts): (&[crate::scene::Animated], &[f32]) = (props, facts);
        let n = scene.zones.len();
        let mut todo = std::mem::take(&mut self.again);
        if self.each.len() != n {
            *self = ZoneMemo { version: self.version + 1, all_turned: true, ..Default::default() };
            self.each.resize_with(n, OneZone::default);
            self.live = vec![false; n];
            self.bounds = vec![None; n];
            todo = (0..n as u32).collect();
            for (k, z) in scene.zones.iter().enumerate() {
                self.each[k].absent = in_gaps(absent, z.at);
            }
            self.absent = absent.to_vec();
        } else {
            let of_facts = self.written_facts.iter().map(|k| k | crate::scene::SEEN_FACT);
            for r in self.written.iter().copied().chain(of_facts) {
                for &k in self.readers.get(&r).map_or(&[][..], Vec::as_slice) {
                    if !self.each[k as usize].holds(facts, props) {
                        todo.push(k);
                    }
                }
            }
            for &k in &todo {
                self.each[k as usize].absent = in_gaps(absent, scene.zones[k as usize].at);
            }
            if self.absent != absent {
                // Only where one says and the other does not.
                let differ = gaps_differ(&self.absent, absent);
                for (k, z) in scene.zones.iter().enumerate() {
                    if in_gaps(&differ, z.at) {
                        self.each[k].absent = in_gaps(absent, z.at);
                        todo.push(k as u32);
                    }
                }
                self.absent.clear();
                self.absent.extend_from_slice(absent);
            }
            if self.hidden != (hidden_version, hidden.len()) {
                for (k, z) in scene.zones.iter().enumerate() {
                    if hidden.get(z.at).copied().unwrap_or(false) != self.each[k].hidden {
                        todo.push(k as u32);
                    }
                }
            }
        }
        self.hidden = (hidden_version, hidden.len());
        self.seen.reset(0, 0);
        let c = Ctx { props, facts, seen: Some(&self.seen) };
        let mut reads = Vec::new();
        for &k in &todo {
            let (z, k) = (&scene.zones[k as usize], k as usize);
            let one = &mut self.each[k];
            one.hidden = hidden.get(z.at).copied().unwrap_or(false);
            let (mut live, mut bounds) = (false, None);
            reads.clear();
            if !one.hidden && !one.absent {
                self.seen.log_from_here();
                live = z.active.is_true(c);
                bounds = if live { z.bounds(c) } else { None };
                self.seen.log_into(&mut reads);
                if z.yields.is_some()
                    && let Err(at) = self.yielders.binary_search(&(k as u32))
                {
                    self.yielders.insert(at, k as u32);
                }
            }
            if one.reads != reads {
                for r in &reads {
                    if one.reads.binary_search(r).is_err() {
                        self.readers.entry(*r).or_default().push(k as u32);
                    }
                }
                self.left += one.reads.iter().filter(|r| reads.binary_search(r).is_err()).count();
                one.reads.clone_from(&reads);
            }
            one.values.clear();
            one.values.extend(reads.iter().map(|r| {
                if r & crate::scene::SEEN_FACT != 0 {
                    (facts.get((r & !crate::scene::SEEN_FACT) as usize).copied().unwrap_or(f32::NAN), 0.0)
                } else {
                    props.get(*r as usize).map_or((f32::NAN, 0.0), |p| (p.x, p.v))
                }
            }));
            if live != self.live[k] {
                self.turned.push(k as u32);
            }
            if let Some(l) = z.within {
                self.lists.insert(l.0);
            }
            if bounds != self.bounds[k] {
                // (One that yields is in a region of its own, wherever it is. And a list that
                // comes or goes changes what its zones count for.)
                let counted = self.bounds[k].is_some() && !self.each[k].in_list;
                self.each[k].in_list = self.in_a_list(scene, k) && z.yields.is_none();
                let counts = bounds.is_some() && !self.each[k].in_list;
                let list_turned = bounds.is_some() != self.bounds[k].is_some() && self.lists.contains(&(k as u32));
                if list_turned {
                    for (j, _) in scene.zones.iter().enumerate().filter(|(_, z)| z.within.is_some_and(|l| l.0 as usize == k)) {
                        self.each[j].in_list = false;
                    }
                }
                self.version += (counted || counts || list_turned) as u64;
            }
            (self.live[k], self.bounds[k]) = (live, bounds);
        }
        // More of what they no longer read than of what they do: made again.
        if self.left > 4096 + 2 * self.each.len() {
            self.left = 0;
            self.readers.clear();
            for (k, one) in self.each.iter().enumerate() {
                for r in &one.reads {
                    self.readers.entry(*r).or_default().push(k as u32);
                }
            }
        }
        todo.clear();
        self.again = todo;
        if check {
            let (live, bounds) = Self::fresh(scene, Ctx { props, facts, seen: None }, hidden, absent);
            if live != self.live || bounds != self.bounds {
                let k = (0..live.len()).find(|k| live[*k] != self.live[*k] || bounds[*k] != self.bounds[*k]).unwrap_or(0);
                eprintln!("check  · a zone was taken as unchanged and is not: '{}' alive {} → {}, {:?} → {:?}", scene.zones[k].id, self.live[k], live[k], self.bounds[k], bounds[k]);
            }
        }
    }
}

/// The windows and the terminals among the instructions, in order: looked for once for each scene, and
/// then only in the parts that came in or went (`warned`: with a warning painted over it, all are
/// counted from another place, and looked for again when it goes).
#[derive(Default)]
struct Placed {
    changes: u64,
    warned: bool,
    windows: Vec<usize>,
    terminals: Vec<usize>,
}

impl Placed {
    fn look(&mut self, instrs: &[Instr], warned: bool, rt: &crate::lazy::LazyRuntime) -> &Self {
        let mut came = Vec::new();
        match rt.changes.since(&mut self.changes) {
            Some(parts) if self.warned == warned && (!warned || parts.len() == 0) => gaps(&mut came, parts.map(|p| p.block.instrs.clone())),
            _ => came.push(0..instrs.len()),
        }
        self.warned = warned;
        if !came.is_empty() {
            for list in [&mut self.windows, &mut self.terminals] {
                list.retain(|k| !in_gaps(&came, *k) && *k < instrs.len());
            }
            for k in came.into_iter().flatten() {
                match &instrs[k] {
                    Instr::Window { .. } => self.windows.push(k),
                    Instr::Terminal(_) => self.terminals.push(k),
                    _ => {}
                }
            }
            self.windows.sort_unstable();
            self.terminals.sort_unstable();
        }
        self
    }
}

/// Parts of a list that are not there, in order and those that touch joined: asked for a place by
/// halves (`in_gaps`), and compared with the round before's by going along both.
fn gaps(into: &mut Vec<std::ops::Range<usize>>, all: impl Iterator<Item = std::ops::Range<usize>>) {
    into.clear();
    into.extend(all.filter(|r| !r.is_empty()));
    into.sort_unstable_by_key(|r| r.start);
    into.dedup_by(|next, r| {
        let joined = next.start <= r.end;
        if joined {
            r.end = r.end.max(next.end);
        }
        joined
    });
}

fn in_gaps(gaps: &[std::ops::Range<usize>], k: usize) -> bool {
    gaps.get(gaps.partition_point(|r| r.end <= k)).is_some_and(|r| r.start <= k)
}

/// Where a place is in one of them and not in the other.
fn gaps_differ(a: &[std::ops::Range<usize>], b: &[std::ops::Range<usize>]) -> Vec<std::ops::Range<usize>> {
    // Each edge in one of them alone turns the answer over; an edge of both, twice.
    let (mut edges, mut other) = (a.iter().flat_map(|r| [r.start, r.end]).peekable(), b.iter().flat_map(|r| [r.start, r.end]).peekable());
    let mut out: Vec<std::ops::Range<usize>> = Vec::new();
    let mut from = None;
    loop {
        let at = match (edges.peek(), other.peek()) {
            (Some(x), Some(y)) if x == y => {
                edges.next();
                other.next();
                continue;
            }
            (Some(x), Some(y)) if x < y => edges.next(),
            (Some(_), None) => edges.next(),
            (_, Some(_)) => other.next(),
            (None, None) => break,
        };
        match (from.take(), at) {
            (Some(start), Some(end)) => out.push(start..end),
            (None, at) => from = at,
            _ => {}
        }
    }
    out
}

/// The zones the pointer is over: a mark for each, which they are (in order), and those that
/// changed since their springs were last pointed (`ZoneSprings`).
#[derive(Default)]
struct Under {
    marks: Vec<bool>,
    on: Vec<u32>,
    turned: Vec<u32>,
}

impl std::ops::Deref for Under {
    type Target = [bool];
    fn deref(&self) -> &[bool] {
        &self.marks
    }
}

impl Under {
    fn new(n: usize) -> Self {
        Under { marks: vec![false; n], ..Default::default() }
    }

    fn set(&mut self, k: usize, yes: bool) {
        if self.marks.get(k).is_none_or(|was| *was == yes) {
            return;
        }
        self.marks[k] = yes;
        self.turned.push(k as u32);
        match self.on.binary_search(&(k as u32)) {
            Ok(at) => _ = self.on.remove(at),
            Err(at) => self.on.insert(at, k as u32),
        }
    }

    fn grow(&mut self, n: usize) {
        if self.marks.len() < n {
            self.marks.resize(n, false);
        }
    }
}

/// The zones' hover and press springs, pointed where the zones say (`point`): each is where this
/// left it until its zone changes or someone else writes it.
#[derive(Default)]
struct ZoneSprings {
    /// How many of the scene's are in the two below.
    known: usize,
    /// The spring of each property that is one (its place and one; 0: none).
    of_prop: Vec<u32>,
    /// Those of each zone.
    of_zone: std::collections::HashMap<u32, Vec<u32>>,
    /// The zone dragged and whether a glide was caught, as they were last pointed.
    drag: (Option<usize>, bool),
    written: Vec<u32>,
    todo: Vec<u32>,
}

impl ZoneSprings {
    /// Those in `range` are other ones: a block attached (at the end, or where another was).
    fn attach(&mut self, scene: &Scene, range: std::ops::Range<usize>) {
        if self.known < range.start {
            return; // (Not looked at yet: `point` will take them all.)
        }
        self.known = self.known.max(range.end);
        self.of_prop.resize(scene.props.len().max(self.of_prop.len()), 0);
        for i in range {
            let (z, hover, pressed) = &scene.zone_springs[i];
            if z.0 == u32::MAX {
                continue;
            }
            let i = i as u32;
            for p in [hover, pressed] {
                if let Some(s) = self.of_prop.get_mut(p.0 as usize) {
                    *s = i + 1;
                }
            }
            let of = self.of_zone.entry(z.0).or_default();
            if !of.contains(&i) {
                of.push(i);
            }
            self.todo.push(i);
        }
    }

    fn point(&mut self, scene: &Scene, props: &mut Props, inside: &mut Under, drag: Option<usize>, caught: bool, check: bool) {
        if self.known < scene.zone_springs.len() {
            self.attach(scene, self.known..scene.zone_springs.len());
        }
        props.take_written(LOOK_ZONE_SPRINGS, &mut self.written);
        self.todo.extend(self.written.iter().filter_map(|p| self.of_prop.get(*p as usize)?.checked_sub(1)));
        let mut zones = std::mem::take(&mut inside.turned);
        if self.drag != (drag, caught) {
            zones.extend([self.drag.0, drag].into_iter().flatten().map(|k| k as u32));
            self.drag = (drag, caught);
        }
        for z in &zones {
            self.todo.extend(self.of_zone.get(z).into_iter().flatten());
        }
        zones.clear();
        inside.turned = zones;
        let goes = |z: u32| {
            let k = z as usize;
            (if inside.get(k).copied().unwrap_or(false) { 1.0f32 } else { 0.0 }, if drag == Some(k) && !caught { 1.0f32 } else { 0.0 })
        };
        for i in self.todo.drain(..) {
            let Some((z, hover, pressed)) = scene.zone_springs.get(i as usize).filter(|s| s.0.0 != u32::MAX) else { continue };
            let (h, p) = goes(z.0);
            props.set_target(hover.0 as usize, h);
            props.set_target(pressed.0 as usize, p);
        }
        if check {
            for (z, hover, pressed) in scene.zone_springs.iter().filter(|s| s.0.0 != u32::MAX) {
                let (h, p) = goes(z.0);
                if props[hover.0 as usize].target.to_bits() != h.to_bits() || props[pressed.0 as usize].target.to_bits() != p.to_bits() {
                    eprintln!("check dirty · a zone's springs left alone are not where they go: {}", scene.zones[z.0 as usize].id);
                }
            }
        }
    }
}

struct ComposeMemo {
    size: (f32, f32),
    view: Option<crate::gpu::FieldView>,
    /// What falls on no sheet is left out of the list: a sheet that comes
    /// (a lock screen, after its `open:` had already been read) makes it again.
    views: Vec<[f32; 4]>,
    /// The facts, and each property's value and speed, as they were; and
    /// which of them the drawing read: only those have to hold.
    facts: Vec<f32>,
    props: Vec<(f32, f32)>,
    seen: crate::scene::Seen,
    texts: Vec<String>,
    /// `Said::said` then: while it is the same, so are they.
    said: u64,
    window_tex: Vec<Option<crate::gpu::WindowTex>>,
    /// How each terminal's screen was (`crate::terminal::versions`).
    terms: Vec<(&'static str, u64)>,
    /// What else the list is made from: the parts asleep, the order of what
    /// has a `z:`, the text selected, and when each event last happened.
    skip: Vec<std::ops::Range<usize>>,
    order: Option<std::sync::Arc<Vec<usize>>>,
    selected: Option<(usize, usize, usize)>,
    signal_times: Vec<f32>,
}

fn ripple_origin(scene: &Scene, target: ZoneId, c: Ctx, hidden: &[bool]) -> Option<(f32, f32)> {
    let zone = &scene.zones[target.0 as usize];
    if hidden.get(zone.at).copied().unwrap_or(false) || !zone.active.is_true(c) {
        return None;
    }
    let [x1, y1, x2, y2] = zone.bounds(c)?;
    let p = ((x1 + x2) * 0.5, (y1 + y2) * 0.5);
    let mut within = zone.within;
    while let Some(id) = within {
        let viewport = &scene.zones[id.0 as usize];
        if !viewport.contains(c, p.0, p.1) { return None; }
        within = viewport.within;
    }
    (p.0.is_finite() && p.1.is_finite()).then_some(p)
}

/// That a sheet's frame was seen then: kept if it is the sheet that sets the
/// pace. And the rate its screen really refreshes at: a window is told of the
/// monitor it was born on, and pleamar-wm may show it on another (a 60 Hz
/// one, while it went at the 165 of the first). True if that rate changed.
fn note_shown(sheets: &mut [crate::gpu::Sheet], shown: &mut Option<(Instant, Duration)>, id: u32, at: Instant, refresh: Duration) -> bool {
    let mut changed = false;
    if let Some(l) = sheets.iter_mut().find(|l| l.id == id)
        && refresh >= Duration::from_millis(2)
        && refresh <= Duration::from_millis(100)
    {
        let mhz = (1_000_000_000_000u128 / refresh.as_nanos()) as i32;
        if (mhz - l.mhz).abs() * 100 > l.mhz.max(1) {
            println!("render · surface {id} is shown at {:.0} Hz, not {:.0}", mhz as f32 / 1000.0, l.mhz as f32 / 1000.0);
            l.mhz = mhz;
            changed = true;
        }
    }
    if sheets.iter().any(|l| l.id == id && l.drives_pace) {
        if debug_seen() {
            eprintln!("seen   · shown {:.3} · refresh {:.3} ms", ms_since_epoch(at), refresh.as_secs_f64() * 1000.0);
        }
        *shown = Some((at, refresh));
    }
    changed
}

/// `PLEAMAR_DEBUG_CLOCK=1`: each instruction that reads the scene's `time` as it is, said once
/// (with the names of the properties it reads), the first time it does.
fn clock_debug_said(scene: &Scene, instrs: &[Instr], readers: &[usize]) {
    static SAID: std::sync::Mutex<Option<std::collections::HashSet<usize>>> = std::sync::Mutex::new(None);
    let mut said = SAID.lock().unwrap();
    let said = said.get_or_insert_with(Default::default);
    for &k in readers {
        if k == usize::MAX || !said.insert(k) {
            continue;
        }
        let Some(i) = instrs.get(k) else { continue };
        let text = format!("{i:?}");
        let mut out = String::new();
        let mut rest = text.as_str();
        while let Some(at) = rest.find("PropId(") {
            out.push_str(&rest[..at]);
            let after = &rest[at + 7..];
            let end = after.find(')').unwrap_or(0);
            match after[..end].parse::<usize>().ok().and_then(|n| scene.props.get(n)) {
                Some(p) => out.push_str(&format!("«{}»", p.0)),
                None => out.push_str(&rest[at..at + 8 + end]),
            }
            rest = &after[(end + 1).min(after.len())..];
        }
        out.push_str(rest);
        let cut: String = out.chars().take(700).collect();
        eprintln!("clock  · instruction {k} reads `time` as it is: {cut}");
    }
}

/// `PLEAMAR_DEBUG_SEEN=1`: when each frame is made, the moment it is worked
/// out for, and when the compositor says it showed it.
fn debug_seen() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("PLEAMAR_DEBUG_SEEN").is_some())
}

fn ms_since_epoch(t: Instant) -> f64 {
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let e = *EPOCH.get_or_init(|| crate::clock::now() - Duration::from_secs(1));
    t.checked_duration_since(e).unwrap_or_default().as_secs_f64() * 1000.0
}

/// When a frame handed over at `ready` will be seen: the screen's first
/// refresh after it, counted in whole refreshes from the last one the
/// compositor said it showed a frame at. Nothing without that, or if it is
/// too long ago to count from (the screen's clock and this one drift).
fn seen_at(ready: Instant, shown: Option<(Instant, Duration)>) -> Option<Instant> {
    let (at, refresh) = shown?;
    if refresh < Duration::from_millis(2) || refresh > Duration::from_millis(100) {
        return None;
    }
    let since = ready.checked_duration_since(at).unwrap_or_default();
    if since > Duration::from_secs(2) {
        return None;
    }
    let n = since.as_nanos() / refresh.as_nanos() + 1;
    Some(at + refresh * n as u32)
}

/// A surface that covers its monitor (`size: full, full`): its edges are the
/// screen's. A popup never does, and neither does one with a size of its own.
fn covers_its_monitor(scene: &crate::scene::Scene, v: &crate::gpu::View) -> bool {
    v.popup.is_none() && scene.surfaces.get(v.surface).is_some_and(|f| f.width == 0 && f.height == 0)
}

#[cfg(test)]
mod monitor_tests {
    use super::*;

    #[test]
    fn only_a_full_surface_has_the_screens_edges() {
        let view = |surface, popup| crate::gpu::View { surface, popup, origin: (0.0, 0.0), size: (100.0, 100.0) };
        let (full, _) = crate::language::read_file(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/chained-lets-per-screen.plm")).unwrap();
        assert!(covers_its_monitor(&full, &view(0, None)));
        // Its popup does not, though its surface does.
        assert!(!covers_its_monitor(&full, &view(0, Some(0))));
        // A card of its own size (a widget, a desk of 100 × 100): its edges are its own.
        let (card, _) = crate::language::read_file(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/anchor-by-fact.plm")).unwrap();
        assert!(!covers_its_monitor(&card, &view(0, None)));
    }
}

#[cfg(test)]
mod ripple_tests {
    use super::*;

    #[test]
    fn feedback_targets_each_component_in_its_current_layout() {
        let (mut scene, _) = crate::language::read_file(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/ripple.plm")).unwrap();
        let mut props: Vec<Animated> = scene.props.iter().map(|(_, x, s)| Animated::at(*x, *s)).collect();
        let facts: Vec<f32> = scene.facts.iter().map(|(_, x)| *x).collect();
        for b in &scene.behaviors {
            if let Behavior::Bind { prop, to } = b {
                props[prop.0 as usize].x = to.eval(Ctx { props: &props, facts: &facts, seen: None });
            }
        }
        let targets: Vec<ZoneId> = scene.rules.iter().filter_map(|r| match r.effects.first() {
            Some(Effect::Ripple(z)) => Some(*z),
            _ => None,
        }).collect();
        // Two rules in each copy target its own zone, including one with a payload.
        assert_eq!(targets.len(), 6);
        for (i, pair) in targets.chunks(2).enumerate() {
            assert_eq!(pair[0], pair[1]);
            let c = Ctx { props: &props, facts: &facts, seen: None };
            assert_eq!(ripple_origin(&scene, pair[0], c, &[]), Some((130.0 + i as f32 * 184.0, 120.0)));
        }
        let shift = scene.props.iter().position(|p| p.0 == "shift").unwrap();
        props[shift].x = 30.0;
        let c = Ctx { props: &props, facts: &facts, seen: None };
        let target = targets[0];
        assert_eq!(ripple_origin(&scene, target, c, &[]), Some((150.0, 120.0)));
        let mut hidden = vec![false; scene.instrs.len() + 1];
        hidden[scene.zones[target.0 as usize].at] = true;
        assert_eq!(ripple_origin(&scene, target, c, &hidden), None);
        scene.zones[target.0 as usize].within = Some(targets[2]);
        assert_eq!(ripple_origin(&scene, target, c, &[]), None);
        scene.zones[target.0 as usize].within = None;
        scene.zones[target.0 as usize].active = Expr::K(0.0);
        assert_eq!(ripple_origin(&scene, target, c, &[]), None);
    }
}

#[cfg(test)]
mod zoom_tests {
    use super::*;

    /// The pointer on a zoomed sheet reaches the scene that many times nearer its corner: what
    /// is under the system's pixel is what the scene drew there.
    #[test]
    fn the_pointer_on_a_zoomed_sheet_is_where_the_scene_drew() {
        // A window 1000 × 600 on the screen, at 125 %: the scene measures it 800 × 480.
        let window = [((0.0, 0.0), (800.0, 480.0), 1.25)];
        assert_eq!(unzoomed_on(&window, (500.0, 300.0)), (400.0, 240.0));
        assert_eq!(unzoomed_on(&window, (999.0, 0.0)), (799.2, 0.0));
        // Dragged out of it, still the window's.
        assert_eq!(unzoomed_on(&window, (1100.0, -20.0)), (880.0, -16.0));
        // Not zoomed: as it was.
        assert_eq!(unzoomed_on(&[((0.0, 0.0), (800.0, 480.0), 1.0)], (500.0, 300.0)), (500.0, 300.0));
        // Two surfaces on the plane (the second one's corner at 0, 1000): each by its own.
        let two = [((0.0, 0.0), (400.0, 100.0), 1.0), ((0.0, 1000.0), (200.0, 100.0), 2.0)];
        assert_eq!(unzoomed_on(&two, (100.0, 50.0)), (100.0, 50.0));
        assert_eq!(unzoomed_on(&two, (300.0, 1100.0)), (150.0, 1050.0));
    }

    /// The zoom a surface asks for, kept to what can be painted.
    #[test]
    fn a_zoom_is_kept_between_a_quarter_and_four() {
        let props: Vec<Animated> = Vec::new();
        let facts: Vec<f32> = Vec::new();
        let c = Ctx { props: &props, facts: &facts, seen: None };
        let with = |z: f32| Surface { zoom: Some(Expr::K(z)), ..Default::default() };
        assert_eq!(zoom_of(None, c), 1.0);
        assert_eq!(zoom_of(Some(&Surface::default()), c), 1.0);
        assert_eq!(zoom_of(Some(&with(1.25)), c), 1.25);
        assert_eq!(zoom_of(Some(&with(9.0)), c), 4.0);
        assert_eq!(zoom_of(Some(&with(0.1)), c), 0.25);
        assert_eq!(zoom_of(Some(&with(-1.0)), c), 1.0);
        assert_eq!(zoom_of(Some(&with(f32::NAN)), c), 1.0);
    }
}

#[cfg(test)]
mod dock_tests {
    use super::*;

    #[test]
    fn a_dock_of_programs_counts_windows_on_any_monitor_and_workspace() {
        // Three windows: a terminal on the first monitor's workspace, a chat on
        // the second monitor, a browser on a workspace the first does not show.
        let mut desks = Desks::default();
        desks.grow(3);
        for (k, (app, pool)) in [("kitty", 1), ("telegram", 2), ("zen", 5)].into_iter().enumerate() {
            desks.alive[k] = true;
            desks.apps[k] = app.to_owned();
            desks.pool[k] = pool;
            desks.born[k] = k as u64 + 1;
        }
        desks.stack[0] = vec![1, 5];
        let screens = [0, 1, 0];
        let names = |d: &Desks| d.items[0].iter().map(|i| i.key.clone()).collect::<Vec<_>>();
        // A shore of its own monitor: only what is on the workspace it shows.
        desks.work_dock(0, &screens);
        assert_eq!(names(&desks), ["kitty"]);
        // A dock of programs: all three, as they opened, on every monitor's list.
        desks.programs = true;
        desks.work_dock(0, &screens);
        desks.work_dock(1, &screens);
        assert_eq!(names(&desks), ["kitty", "telegram", "zen"]);
        assert_eq!(desks.items[1].len(), 3);
        assert_eq!(desks.docked(0, &screens), [0, 1, 2]);
    }

    #[test]
    fn kept_workspaces_stay_while_empty_and_tide_pools_dry_up() {
        // One window on the first monitor's first workspace; a second, empty one after it.
        let fresh = |kept: bool| {
            let mut desks = Desks::default();
            desks.grow(1);
            desks.kept = kept;
            desks.alive[0] = true;
            desks.pool[0] = 1;
            desks.stack[0] = vec![1, 9];
            desks
        };
        let screens = [0];
        // A tide pool: empty and not shown, it dries up; and no further than one past the last with windows.
        let mut pools = fresh(false);
        pools.compact(&screens);
        assert_eq!(pools.stack[0], [1]);
        let second = pools.at(0, 7, &screens);
        assert_eq!(pools.index(0, second), 2);
        // Kept: it stays, and one past the last there is makes another.
        let mut kept = fresh(true);
        kept.compact(&screens);
        assert_eq!(kept.stack[0], [1, 9]);
        assert_eq!(kept.at(0, 2, &screens), 9);
        let third = kept.at(0, 9, &screens);
        assert_eq!((kept.index(0, third), kept.stack[0].len()), (3, 3));
    }

    #[test]
    fn a_window_put_aside_is_on_no_workspace_and_comes_back_to_the_one_shown() {
        // Two windows on the first monitor's only workspace; the second put aside.
        let mut desks = Desks::default();
        desks.grow(2);
        desks.alive[0] = true;
        desks.alive[1] = true;
        desks.pool[0] = 1;
        desks.pool[1] = ASIDE;
        let screens = [0, 0];
        desks.compact(&screens);
        // Not on the stack, not counted, not shown, and not in a dock of programs.
        assert_eq!(desks.stack[0], [1]);
        assert_eq!(desks.used(0, &screens), 1);
        assert_eq!(desks.index(0, desks.pool_of(1)), 0);
        assert!(!desks.shown_here(1, &screens));
        desks.programs = true;
        assert_eq!(desks.docked(0, &screens), [0]);
        // One past the last with windows is still the second: the aside one does not count.
        let second = desks.at(0, 9, &screens);
        assert_eq!(desks.index(0, second), 2);
        // Given the keyboard, it comes to the workspace shown; one not aside stays.
        desks.shown[0] = second;
        assert!(desks.bring(1, &screens));
        assert_eq!(desks.pool_of(1), second);
        assert!(!desks.bring(0, &screens));
        assert_eq!(desks.pool_of(0), 1);
    }
}

#[cfg(test)]
mod follows_tests {
    use super::*;
    use crate::scene::{FactId, PropId, Spring};

    #[test]
    fn a_follow_is_worked_out_again_only_for_what_it_read() {
        // follow p = if(fact 0, fact 1, 7): the dock's place under the mouse, with no dock up.
        let to = Expr::Mix(crate::scene::Kid::new(Expr::K(7.0)), crate::scene::Kid::new(Expr::H(FactId(1))), crate::scene::Kid::new(Expr::H(FactId(0))));
        let behaviors = vec![Behavior::Follow { prop: PropId(0), to: to.clone() }];
        let props = vec![Animated::at(0.0, Spring::LIVELY)];
        let mut follows = Follows::default();
        follows.begin(&behaviors);
        assert_eq!(follows.value(0, &to, &props, &[0.0, 5.0]), 7.0);
        let read = |f: &Follows| f.each[0].as_ref().unwrap().facts.clone();
        assert_eq!(read(&follows), [0]);
        // The mouse moves (fact 1): not read, so it is not worked out again…
        follows.each[0].as_mut().unwrap().value = Some(-1.0);
        assert_eq!(follows.value(0, &to, &props, &[0.0, 9.0]), -1.0);
        // …until the dock is up (fact 0), and then it reads the mouse and follows it.
        assert_eq!(follows.value(0, &to, &props, &[1.0, 9.0]), 9.0);
        assert_eq!(read(&follows), [0, 1]);
        assert_eq!(follows.value(0, &to, &props, &[1.0, 12.0]), 12.0);
        assert_eq!(follows.value(0, &to, &props, &[0.0, 12.0]), 7.0);
        assert_eq!(read(&follows), [0]);
    }
}

#[cfg(test)]
mod selection_tests {
    use super::*;

    /// A field of several lines (`lines: 4`): Enter writes a line break and does not
    /// send, Ctrl+Enter does, and Up goes to the line above at the same place.
    #[test]
    fn field_of_several_lines() {
        let mut t = crate::text::Typesetter::new();
        let style = crate::scene::Style::new(14.0, crate::scene::color(1.0, 1.0, 1.0));
        let lay = |t: &mut crate::text::Typesetter, s: &str| t.lay_out(&crate::text::LayoutKey::new(s, &style, Some(488.0)));
        let (mut s, mut e) = (String::new(), Editing::at(0, 0, 0));
        for piece in ["uno", "\n", "dos", "\n", "tres"] {
            let m = lay(&mut t, &s);
            let out = if piece == "\n" {
                e.handle_key(&mut s, "Return", Some("\r"), Mods::default(), false, Some(Multi { layout: Some(&m), enter_sends: false }))
            } else {
                let mut last = KeyOutcome::Unhandled;
                for c in piece.chars().map(String::from) {
                    last = e.handle_key(&mut s, &c, Some(&c), Mods::default(), false, Some(Multi { layout: Some(&m), enter_sends: false }));
                }
                last
            };
            assert!(matches!(out, KeyOutcome::Changed), "{piece:?} must write, not send");
        }
        assert_eq!(s, "uno\ndos\ntres");
        let m = lay(&mut t, &s);
        assert_eq!(m.lines.len(), 3);
        assert_eq!(m.line_of(e.cursor), 2, "the cursor on the third line");
        // Up: the second line, after its second letter as it was after the third's second… at the same x.
        e.handle_key(&mut s, "Left", None, Mods::default(), false, Some(Multi { layout: Some(&m), enter_sends: false }));
        e.handle_key(&mut s, "Left", None, Mods::default(), false, Some(Multi { layout: Some(&m), enter_sends: false }));
        let x = m.caret_at(e.cursor).0;
        e.handle_key(&mut s, "Up", None, Mods::default(), false, Some(Multi { layout: Some(&m), enter_sends: false }));
        assert_eq!(m.line_of(e.cursor), 1);
        assert!((m.caret_at(e.cursor).0 - x).abs() < 6.0, "same column: {} vs {x}", m.caret_at(e.cursor).0);
        // End: the end of that line, not of the text; Ctrl+End, of the text.
        e.handle_key(&mut s, "End", None, Mods::default(), false, Some(Multi { layout: Some(&m), enter_sends: false }));
        assert_eq!(e.cursor, "uno\ndos".len());
        e.handle_key(&mut s, "End", None, Mods { ctrl: true, ..Mods::default() }, false, Some(Multi { layout: Some(&m), enter_sends: false }));
        assert_eq!(e.cursor, s.len());
        assert!(matches!(e.handle_key(&mut s, "Return", None, Mods { ctrl: true, ..Mods::default() }, false, Some(Multi { layout: Some(&m), enter_sends: false })), KeyOutcome::Submitted));
        // `send: enter`: Enter sends, and Shift+Enter writes the line break.
        let mut chat = String::from("hola");
        let mut g = Editing::at(0, 4, 4);
        let ml = lay(&mut t, &chat);
        let sends = Some(Multi { layout: Some(&ml), enter_sends: true });
        assert!(matches!(g.handle_key(&mut chat, "Return", None, Mods { shift: true, ..Mods::default() }, false, sends), KeyOutcome::Changed));
        assert_eq!(chat, "hola\n");
        assert!(matches!(g.handle_key(&mut chat, "Return", None, Mods::default(), false, sends), KeyOutcome::Submitted));
        // `mentions:`: Backspace after a mention takes it whole, and Left goes over it.
        let mut m2 = String::from("ask @Chief");
        let mut h = Editing::at(0, m2.len(), m2.len());
        h.mentions = true;
        h.handle_key(&mut m2, "Left", None, Mods::default(), false, None);
        assert_eq!(h.cursor, 4, "to the start of @Chief at once");
        h.handle_key(&mut m2, "End", None, Mods::default(), false, None);
        h.handle_key(&mut m2, "BackSpace", None, Mods::default(), false, None);
        assert_eq!(m2, "ask ");
        // One line, as it always was: Enter sends.
        let mut one = String::from("hola");
        let mut f = Editing::at(0, 4, 4);
        assert!(matches!(f.handle_key(&mut one, "Return", None, Mods::default(), false, None), KeyOutcome::Submitted));
    }

    #[test]
    fn a_double_click_in_a_field_takes_the_word() {
        assert_eq!(word_around("cat.png", 1), (0, 3));
        assert_eq!(word_around("cat.png", 5), (4, 7));
    }

    #[test]
    fn ctrl_moves_and_deletes_a_word_at_a_time() {
        let t = "cat 1.png";
        assert_eq!(word_left(t, t.len()), 6);
        assert_eq!(word_left(t, 6), 4);
        assert_eq!(word_left(t, 4), 0);
        assert_eq!(word_right(t, 0), 3);
        assert_eq!(word_right(t, 3), 5);
        assert_eq!(word_right(t, 5), t.len());
        let mut e = Editing::at(0, 9, 9);
        let mut s = String::from(t);
        e.handle_key(&mut s, "BackSpace", None, Mods { ctrl: true, ..Mods::default() }, false, None);
        assert_eq!(s, "cat 1.");
        e.cursor = 0;
        e.anchor = 0;
        e.handle_key(&mut s, "Delete", None, Mods { ctrl: true, ..Mods::default() }, false, None);
        assert_eq!(s, " 1.");
        // A secret field is one word: Ctrl+Backspace takes all of it before the cursor.
        let mut e = Editing::at(0, 9, 9);
        let mut s = String::from("my.pass 1");
        e.handle_key(&mut s, "BackSpace", None, Mods { ctrl: true, ..Mods::default() }, true, None);
        assert_eq!(s, "");
    }

    #[test]
    fn a_field_undoes_a_word_at_a_time_and_redoes() {
        let ctrl = Mods { ctrl: true, ..Mods::default() };
        let ctrl_shift = Mods { ctrl: true, shift: true, ..Mods::default() };
        let mut e = Editing::at(0, 0, 0);
        let mut s = String::new();
        let mut type_ = |e: &mut Editing, s: &mut String, w: &str| {
            for c in w.chars() {
                let c = c.to_string();
                e.handle_key(s, &c, Some(&c), Mods::default(), false, None);
            }
        };
        type_(&mut e, &mut s, "hola que tal");
        // Typed in a row: a word per step.
        e.handle_key(&mut s, "z", None, ctrl, false, None);
        assert_eq!(s, "hola que ");
        e.handle_key(&mut s, "z", None, ctrl, false, None);
        assert_eq!(s, "hola ");
        assert_eq!((e.cursor, e.anchor), (5, 5));
        // Forward again, with Ctrl+Shift+Z or Ctrl+Y.
        e.handle_key(&mut s, "Z", None, ctrl_shift, false, None);
        assert_eq!(s, "hola que ");
        e.handle_key(&mut s, "y", None, ctrl, false, None);
        assert_eq!(s, "hola que tal");
        // Deletes in a row are one step, and moving closes it.
        for _ in 0..3 {
            e.handle_key(&mut s, "BackSpace", None, Mods::default(), false, None);
        }
        e.handle_key(&mut s, "Left", None, Mods::default(), false, None);
        e.handle_key(&mut s, "BackSpace", None, Mods::default(), false, None);
        assert_eq!(s, "hola qu ");
        e.handle_key(&mut s, "z", None, ctrl, false, None);
        assert_eq!(s, "hola que ");
        e.handle_key(&mut s, "z", None, ctrl, false, None);
        assert_eq!(s, "hola que tal");
        // A new edit forgets what could be redone.
        e.handle_key(&mut s, "End", None, Mods::default(), false, None);
        type_(&mut e, &mut s, "!");
        e.handle_key(&mut s, "y", None, ctrl, false, None);
        assert_eq!(s, "hola que tal!");
        // Writing over a selection is a step of its own.
        e.handle_key(&mut s, "a", None, ctrl, false, None);
        type_(&mut e, &mut s, "x");
        assert_eq!(s, "x");
        e.handle_key(&mut s, "z", None, ctrl, false, None);
        assert_eq!(s, "hola que tal!");
        assert_eq!((e.anchor, e.cursor), (0, 13), "the selection comes back with it");
    }

    #[test]
    fn what_someone_else_wrote_is_not_undone_and_a_secret_keeps_nothing() {
        let ctrl = Mods { ctrl: true, ..Mods::default() };
        let mut e = Editing::at(0, 0, 0);
        let mut s = String::new();
        e.handle_key(&mut s, "a", Some("a"), Mods::default(), false, None);
        // The logic writes the field: Ctrl+Z does not bring back the «a».
        s = String::from("from the logic");
        e.cursor = s.len();
        e.anchor = s.len();
        assert!(matches!(e.handle_key(&mut s, "z", None, ctrl, false, None), KeyOutcome::Moved));
        assert_eq!(s, "from the logic");
        // A secret field remembers nothing.
        let mut e = Editing::at(0, 0, 0);
        let mut s = String::new();
        e.handle_key(&mut s, "p", Some("p"), Mods::default(), true, None);
        assert!(e.history.undo.is_empty());
        e.handle_key(&mut s, "z", None, ctrl, true, None);
        assert_eq!(s, "p");
    }

    #[test]
    fn an_input_method_composes_writes_and_corrects() {
        use crate::platform::ImeInput;
        let ctrl = Mods { ctrl: true, ..Mods::default() };
        let mut e = Editing::at(0, 3, 3);
        let mut s = String::from("abc");
        // Composing writes nothing yet: it is only shown.
        assert!(!e.ime(&mut s, ImeInput { preedit: Some(("かな".into(), Some((3, 3)))), ..Default::default() }, false));
        assert_eq!(s, "abc");
        assert_eq!(e.preedit.as_ref().map(|p| p.0.as_str()), Some("かな"));
        // Written for good, at the cursor; what was composed goes.
        assert!(e.ime(&mut s, ImeInput { commit: Some("仮名".into()), ..Default::default() }, false));
        assert_eq!((s.as_str(), e.cursor, e.preedit.is_none()), ("abc仮名", 9, true));
        // A letter taken back (3 bytes before the cursor) and another written: one step.
        assert!(e.ime(&mut s, ImeInput { delete: (3, 0), commit: Some("!".into()), ..Default::default() }, false));
        assert_eq!(s, "abc仮!");
        e.handle_key(&mut s, "z", None, ctrl, false, None);
        assert_eq!((s.as_str(), e.cursor, e.anchor), ("abc仮名", 9, 9));
        e.handle_key(&mut s, "z", None, ctrl, false, None);
        assert_eq!(s, "abc");
        // Taking back more than there is, or inside a letter, stays on whole letters.
        let mut e = Editing::at(0, 3, 3);
        let mut s = String::from("é!");
        e.ime(&mut s, ImeInput { delete: (2, 0), ..Default::default() }, false);
        assert_eq!(s, "");
    }

    #[test]
    fn a_double_click_takes_the_word() {
        let t = "Hola, ¿qué tal? it's fine_ok";
        assert_eq!(&t[word_around(t, 1).0..word_around(t, 1).1], "Hola");
        let q = t.find("qué").unwrap() + 2; // inside the «é»: still that word
        let (a, b) = word_around(t, q);
        assert_eq!(&t[a..b], "qué");
        let (a, b) = word_around(t, t.find("it's").unwrap());
        assert_eq!(&t[a..b], "it's");
        let (a, b) = word_around(t, t.find("fine").unwrap());
        assert_eq!(&t[a..b], "fine_ok");
        // On a space or a sign, just that.
        let (a, b) = word_around(t, 4);
        assert_eq!(&t[a..b], ",");
        assert_eq!(word_around(t, t.len()), (t.len(), t.len()));
    }

    #[test]
    fn a_selection_stays_inside_a_text_that_shrank() {
        let s = TextSelection { at: 0, anchor: 40, cursor: 2, dragging: false };
        assert_eq!(s.bytes("ñandú"), (2, "ñandú".len()));
        let s = TextSelection { at: 0, anchor: 1, cursor: 3, dragging: false };
        assert_eq!(s.bytes("ñandú"), (0, 3));
    }
}

/// A step of an agent's hand.
#[derive(Clone)]
enum Step {
    /// Its list scrolls until it is in sight, or gives up at that moment.
    Scroll(Instant),
    /// The hand goes to the zone: to a point of it that is on top.
    Point,
    /// And from there, so far: a drag.
    Move(f32, f32),
    Down(u8),
    Up(u8),
    Wheel(f32),
    /// The session's agent cursor is on its way to the hand: the press waits
    /// for it to arrive (300 ms at most), so it is never behind the action.
    Cursor(std::sync::Arc<std::sync::Mutex<crate::platform::CursorTrip>>, Instant),
    /// So long from when it is reached: it becomes a `Wait`.
    Pause(Duration),
    Wait(Instant),
    /// The hand goes away, and the user's pointer is the pointer again.
    Leave,
    /// A field gets this, as if typed over what it had.
    Type(usize, String),
    Key(String, Mods, Option<String>),
}

/// How often a sheet that no card can show on yet asks again (`Gpu::new`, R6).
const CARD_AGAIN: Duration = Duration::from_millis(250);

/// The card's memory beside the heap's, for `PLEAMAR_MEMORY=1`.
fn say_card(gpu: Option<&Gpu>) {
    if crate::alloc_report::on()
        && let Some(said) = gpu.and_then(Gpu::card_memory)
    {
        println!("memory ·   {said}");
    }
}

/// What the render's own parts hold, for `PLEAMAR_MEMORY=1` (pleamar#153).
fn memory_parts(draw: &crate::gpu::DrawList, props: &[Animated], facts: &[f32], texts: &[String], memo: Option<&ComposeMemo>, zones: &ZoneMemo) -> Vec<(&'static str, usize)> {
    use std::mem::size_of;
    let strings = |t: &[String]| t.len() * size_of::<String>() + t.iter().map(|s| s.capacity()).sum::<usize>();
    let mut parts = draw.heap();
    parts.push(("properties (value, speed, spring)", std::mem::size_of_val(props)));
    parts.push(("facts", std::mem::size_of_val(facts)));
    parts.push(("texts", strings(texts)));
    parts.push((
        "what the last drawing read (compose memo)",
        memo.map_or(0, |m| m.facts.capacity() * 4 + m.props.capacity() * 8 + strings(&m.texts) + m.seen.heap()),
    ));
    parts.push((
        "zones: boxes, aliveness and what each read",
        zones.readers.values().map(|v| 32 + v.capacity() * 4).sum::<usize>() + zones.live.capacity() + zones.bounds.capacity() * size_of::<Option<[f32; 4]>>() + zones.each.capacity() * size_of::<OneZone>() + zones.each.iter().map(OneZone::heap).sum::<usize>() + zones.seen.heap(),
    ));
    parts
}

/// How often a screen reader is told what changed, at most (`a11y.rs`).
const READER_EVERY: Duration = Duration::from_millis(100);

/// An action an agent asked for by name, while it is being done.
struct Acting {
    reply: std::sync::mpsc::Sender<String>,
    zone: usize,
    said_name: String,
    /// What it answers before what happened: «pressed save».
    said: String,
    steps: std::collections::VecDeque<Step>,
    hand: Option<(f32, f32)>,
    from: (f32, f32),
    scrolled: bool,
    before: crate::agent::Before,
    events: Vec<(&'static str, &'static str)>,
    done: Option<Instant>,
    heard: String,
    quiet: Instant,
    /// Asked by a person's screen reader (`a11y.rs`), not by an agent: what is kept
    /// from agents can be pressed, and no agent's cursor goes there first.
    person: bool,
}

impl Acting {
    /// The steps for an action, or why it cannot be done (with whom to tell).
    #[allow(clippy::too_many_arguments, clippy::result_large_err)]
    /// The steps for an action. `at`: the zone it is for, when whoever asks
    /// already knows it — a `hints` pick does, and a name is not enough there:
    /// the same name exists on every copy of a monitor, and the first one on
    /// screen is not always the one that was meant.
    #[allow(clippy::too_many_arguments)]
    fn plan(scene: &Scene, c: Ctx, sight: &crate::agent::Sight, act: crate::agent::Act, reply: std::sync::mpsc::Sender<String>, texts: &[String], open: Vec<String>, at: Option<usize>) -> Result<Acting, (std::sync::mpsc::Sender<String>, String)> {
        use crate::agent::Act;
        let now = crate::clock::now();
        let ms = |n: u64| now + Duration::from_millis(n);
        let mut steps = std::collections::VecDeque::new();
        let mut zone = usize::MAX;
        let name = act.name().to_owned();
        if !matches!(act, Act::Key { .. }) {
            let k = match at {
                Some(k) => k,
                None => {
                    let Some(k) = crate::agent::locate(scene, c, &name, sight) else {
                        return Err((reply, format!("? there is nothing called '{name}' on screen: `describe` says what there is")));
                    };
                    k
                }
            };
            zone = k;
            if let Err(m) = crate::agent::reach_point(scene, c, k, sight) {
                return Err((reply, m));
            }
            steps.push_back(Step::Scroll(ms(1500)));
        }
        let said = match &act {
            Act::Press { button, count, .. } => {
                steps.push_back(Step::Point);
                for i in 0..*count {
                    if i > 0 {
                        steps.push_back(Step::Pause(Duration::from_millis(60)));
                    }
                    steps.push_back(Step::Down(*button));
                    steps.push_back(Step::Pause(Duration::from_millis(40)));
                    steps.push_back(Step::Up(*button));
                }
                steps.push_back(Step::Leave);
                let how = match (button, count) {
                    (0, 1) => String::new(),
                    (b, n) => format!(" ({}{})", ["left", "right", "middle", "back", "forward"][*b as usize], if *n > 1 { format!(", {n} times") } else { String::new() }),
                };
                format!("pressed {name}{how}")
            }
            Act::Hold { .. } => {
                // As long as its `on hold` asks, and a little more.
                let wait = scene.rules.iter().filter_map(|r| match &r.when { crate::scene::Trigger::Hold { zone: z, duration } if z.0 as usize == zone => Some(*duration), _ => None }).max().unwrap_or(Duration::from_millis(600));
                steps.push_back(Step::Point);
                steps.push_back(Step::Down(0));
                steps.push_back(Step::Pause(wait + Duration::from_millis(60)));
                steps.push_back(Step::Up(0));
                steps.push_back(Step::Leave);
                format!("held {name}")
            }
            Act::Drag { by, .. } => {
                steps.push_back(Step::Point);
                steps.push_back(Step::Down(0));
                for i in 1..=12 {
                    let f = i as f32 / 12.0;
                    steps.push_back(Step::Pause(Duration::from_millis(40)));
                    steps.push_back(Step::Move(by.0 * f, by.1 * f));
                }
                steps.push_back(Step::Up(0));
                steps.push_back(Step::Leave);
                format!("dragged {name} by {}, {}", by.0, by.1)
            }
            Act::Wheel { notches, .. } => {
                steps.push_back(Step::Point);
                steps.push_back(Step::Wheel(*notches));
                steps.push_back(Step::Pause(Duration::from_millis(60)));
                steps.push_back(Step::Leave);
                format!("turned the wheel {notches} over {name}")
            }
            Act::Type { text, .. } => {
                let Some((k, _, _)) = crate::agent::field_of(scene, &scene.zones[zone]) else {
                    return Err((reply, format!("? {name} is not a field: `type` writes in an `input`")));
                };
                steps.push_back(Step::Type(k, text.clone()));
                format!("typed in {name}")
            }
            Act::Key { name, mods, typed } => {
                steps.push_back(Step::Key(name.clone(), *mods, typed.clone()));
                format!("key {name}")
            }
        };
        let said_name = name.split("#screen").next().unwrap_or(&name).to_owned();
        Ok(Acting { reply, zone, said_name, said: said + "\n", steps, hand: None, from: (0.0, 0.0), scrolled: false, before: crate::agent::before(scene, c, texts, open), events: Vec::new(), done: None, heard: String::new(), quiet: now, person: false })
    }

    /// What a person's screen reader asks of zone `k`, done as their hand would:
    /// a press, a field written over, a slider a notch along. Nobody waits for
    /// an answer; the reader hears what changed in the tree.
    fn for_reader(scene: &Scene, c: Ctx, sight: &crate::agent::Sight, k: usize, ask: crate::a11y::Ask, texts: &[String], open: Vec<String>) -> Result<Acting, String> {
        use crate::a11y::Ask;
        let now = crate::clock::now();
        let z = &scene.zones[k];
        let field = crate::agent::field_of(scene, z);
        crate::agent::reach_point(scene, c, k, sight)?;
        let mut steps = std::collections::VecDeque::new();
        steps.push_back(Step::Scroll(now + Duration::from_millis(1500)));
        let press = |steps: &mut std::collections::VecDeque<Step>| {
            steps.push_back(Step::Point);
            steps.push_back(Step::Down(0));
            steps.push_back(Step::Pause(Duration::from_millis(40)));
            steps.push_back(Step::Up(0));
            steps.push_back(Step::Leave);
        };
        match ask {
            Ask::Press => press(&mut steps),
            // A field's attention is it being written in: it is pressed. Anything
            // else is only where the reader is (`Readers::heard`).
            Ask::Focus if field.is_some() => press(&mut steps),
            Ask::Focus => return Err(String::new()),
            Ask::Value(v) => match field {
                Some((t, _, false)) => steps.push_back(Step::Type(t, v)),
                _ => return Err(format!("{} is not a field it can write in", z.id)),
            },
            // A notch of the wheel, if it listens to it; if not, a drag of a twentieth of its length.
            Ask::Step(n) => {
                let wheels = scene.rules.iter().any(|r| matches!(r.when, crate::scene::Trigger::Wheel(id) if id.0 as usize == k));
                steps.push_back(Step::Point);
                if wheels {
                    steps.push_back(Step::Wheel(n));
                    steps.push_back(Step::Pause(Duration::from_millis(60)));
                } else {
                    let b = z.bounds(c).unwrap_or([0.0; 4]);
                    let (w, h) = (b[2] - b[0], b[3] - b[1]);
                    let (dx, dy) = if w >= h { (w * 0.05 * n, 0.0) } else { (0.0, -h * 0.05 * n) };
                    steps.push_back(Step::Down(0));
                    for i in 1..=4 {
                        let f = i as f32 / 4.0;
                        steps.push_back(Step::Pause(Duration::from_millis(20)));
                        steps.push_back(Step::Move(dx * f, dy * f));
                    }
                    steps.push_back(Step::Up(0));
                }
                steps.push_back(Step::Leave);
            }
        }
        let (reply, _) = std::sync::mpsc::channel();
        let said_name = z.id.split("#screen").next().unwrap_or(z.id).to_owned();
        Ok(Acting { reply, zone: k, said_name, said: String::new(), steps, hand: None, from: (0.0, 0.0), scrolled: false, before: crate::agent::before(scene, c, texts, open), events: Vec::new(), done: None, heard: String::new(), quiet: now, person: true })
    }
}

/// The surfaces and popups on screen, by name: what an action opened or closed.
fn open_surfaces(scene: &Scene, sheets: &[Sheet]) -> Vec<String> {
    let mut v: Vec<String> = sheets
        .iter()
        .filter(|s| s.open)
        .map(|s| match s.view.popup.and_then(|p| scene.popups.get(p)) {
            Some(p) => format!("popup {}", p.name),
            None => {
                let f = &scene.surfaces[s.view.surface];
                format!("surface {}", if f.name.is_empty() { "main" } else { &f.name })
            }
        })
        .collect();
    v.sort();
    v.dedup();
    v
}

/// Someone watching what happens in the scene (`watch`), until then.
struct Watcher {
    lines: std::sync::mpsc::Sender<String>,
    until: Instant,
    start: Instant,
    before: crate::agent::Before,
}

/// Where the agent's cursor goes for a point of the scene on that sheet: a
/// window's picture in its pixels, or a panel by its size, in its units.
fn cursor_place(scene: &Scene, s: &Sheet, p: (f32, f32)) -> (crate::platform::CursorOn, (f32, f32)) {
    let local = (p.0 - s.view.origin.0, p.1 - s.view.origin.1);
    match scene.surfaces.get(s.view.surface).is_some_and(|f| f.window.is_some()) {
        true => (crate::platform::CursorOn::Window, (local.0 * s.scale, local.1 * s.scale)),
        false => (crate::platform::CursorOn::Panel(s.view.size.0.round() as u32, s.view.size.1.round() as u32), local),
    }
}

/// What the person does to the scene: it sets `input.idle` back to 0.
fn touches(m: &ToRender) -> bool {
    matches!(
        m,
        ToRender::Pointer(_) | ToRender::PointerOn(..) | ToRender::Button(..) | ToRender::AgentButton(..) | ToRender::Wheel(_) | ToRender::WheelX(_) | ToRender::Scroll { .. } | ToRender::Pinch(_) | ToRender::Key(..) | ToRender::Ime(_) | ToRender::Cursor(..)
    )
}

/// Whether some surface's `rate: … while …` reads `input.idle`, itself or through a `let`
/// made from it (`let calm = input.idle > 2`): then a touch while it goes slowly does not
/// wait out the slow step. Worked out once for each scene.
#[derive(Default)]
struct IdlePaced {
    of: (usize, usize, usize),
    reads: bool,
}

impl IdlePaced {
    fn get(&mut self, scene: &Scene, names: &mut NameIndex) -> bool {
        // (A surface reads only what the scene itself declares: a row coming in changes nothing here.)
        let own = if scene.lazy.is_empty() { scene.behaviors.len() } else { scene.lazy.base_behaviors };
        let of = (scene.surfaces.as_ptr() as usize, scene.surfaces.len(), own);
        if of != self.of {
            self.of = of;
            self.reads = names.fact(scene, "input.idle").is_some_and(|idle| {
                let idle = idle as u32;
                let lets: Vec<u32> = scene.behaviors[..own].iter().filter_map(|b| match b {
                    Behavior::Bind { prop, to } if to.reads(|f| f.0 == idle) => Some(prop.0),
                    _ => None,
                }).collect();
                scene.surfaces.iter().flat_map(|s| &s.rate_while).any(|(_, e)| {
                    let (mut props, mut facts) = (Vec::new(), Vec::new());
                    e.inputs(&mut props, &mut facts);
                    facts.contains(&idle) || props.iter().any(|p| lets.contains(p))
                })
            });
        }
        self.reads
    }
}

/// A surface's pace now: the first lower `rate:` whose condition holds, from the
/// busiest down (`rate: 60, 20 while asleep, 5 while away`), or its `rate:`; 0 is
/// the monitor's own.
fn surface_rate(s: &crate::scene::Surface, c: Ctx) -> u32 {
    s.rate_while.iter().find(|(_, when)| when.is_true(c)).map_or(s.max_fps, |(low, _)| *low)
}

#[cfg(test)]
mod gaps_tests {
    use super::*;

    #[test]
    fn parts_that_are_not_there_are_joined_asked_and_compared() {
        let made = |all: &[std::ops::Range<usize>]| {
            let mut g = Vec::new();
            gaps(&mut g, all.iter().cloned());
            g
        };
        let a = made(&[30..40, 5..5, 2..4, 4..8, 35..36]);
        assert_eq!(a, [2..8, 30..40]);
        assert!([2, 7, 30, 39].iter().all(|k| in_gaps(&a, *k)) && ![0, 1, 8, 29, 40].iter().any(|k| in_gaps(&a, *k)));
        let b = made(&[2..8, 10..12, 30..33, 38..50]);
        assert_eq!(gaps_differ(&a, &b), [10..12, 33..38, 40..50]);
        assert!((0..60).all(|k| in_gaps(&gaps_differ(&a, &b), k) == (in_gaps(&a, k) != in_gaps(&b, k))));
        assert!(gaps_differ(&a, &a).is_empty());
    }

    #[test]
    fn the_zones_under_the_pointer_are_listed_and_said_once() {
        let mut u = Under::new(4);
        u.set(3, true);
        u.set(1, true);
        u.set(1, true);
        u.set(9, true);
        u.set(3, false);
        assert_eq!((&u.marks[..], &u.on[..], &u.turned[..]), (&[false, true, false, false][..], &[1][..], &[3, 1, 3][..]));
    }
}

#[cfg(test)]
mod idle_pace_tests {
    use super::*;

    fn scene(name: &str) -> Scene {
        crate::language::read_file(&format!("{}/tests/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap().0
    }

    #[test]
    fn a_rate_that_reads_input_idle_is_known_and_paced_by_it() {
        let mut names = NameIndex::default();
        for (file, reads) in [("input-idle.plm", true), ("input-idle-let.plm", true), ("input-idle-not.plm", false)] {
            let scene = scene(file);
            assert_eq!(IdlePaced::default().get(&scene, &mut names), reads, "{file}");
        }
        // The rate goes down while nobody touches it, and back up at once.
        let scene = scene("input-idle.plm");
        let idle = names.fact(&scene, "input.idle").expect("input.idle is always there");
        let props: Vec<Animated> = scene.props.iter().map(|(_, x, s)| Animated::at(*x, *s)).collect();
        let mut facts: Vec<f32> = scene.facts.iter().map(|f| f.1).collect();
        let rate = |facts: &[f32]| surface_rate(&scene.surfaces[0], Ctx { props: &props, facts, seen: None });
        assert_eq!(rate(&facts), 240);
        facts[idle] = 2.5;
        assert_eq!(rate(&facts), 30);
        facts[idle] = 0.0;
        assert_eq!(rate(&facts), 240);
    }

    #[test]
    fn what_the_person_does_touches_and_the_rest_does_not() {
        assert!(touches(&ToRender::Pointer(Some((1.0, 2.0)))));
        assert!(touches(&ToRender::Wheel(1.0)));
        assert!(!touches(&ToRender::Wake));
        assert!(!touches(&ToRender::FrameSeen));
    }
}

#[cfg(test)]
mod onlookers_tests {
    use super::*;

    #[test]
    fn props_named_are_found_across_pieces() {
        use std::fmt::Write;
        let mut named = vec![false; 20];
        let note = |k: usize| {
            if let Some(n) = named.get_mut(k) {
                *n = true;
            }
        };
        let mut w = NamesProps { note, matched: 0, number: None };
        for piece in ["Add(P(Prop", "Id(1", "2)), K(1.0)) PropId(3) PPropId(5) PropId(x) PropId(", "7) PropId(99)"] {
            w.write_str(piece).unwrap();
        }
        let found: Vec<usize> = named.iter().enumerate().filter(|(_, n)| **n).map(|(k, _)| k).collect();
        assert_eq!(found, vec![3, 5, 7, 12]);
    }

    #[test]
    fn only_what_something_sees_counts() {
        let (scene, _) = crate::language::read_file(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/unseen-motion.plm")).unwrap();
        let prop = |name: &str| scene.props.iter().position(|p| p.0 == name).unwrap_or_else(|| panic!("no {name}")) as u32;
        let mut w = Onlookers::default();
        w.begin(&scene);
        // A rule reads `angle`: it is seen whatever is drawn.
        assert!(w.outside[prop("angle") as usize]);
        for name in ["bob", "drift", "lid", "hidden", "chase"] {
            assert!(!w.outside[prop(name) as usize], "{name} is named only by the drawing and the behaviors");
        }
        // What the drawing read: `bob` and `chase`.
        let mut drawn = crate::scene::Seen::default();
        drawn.reset(scene.facts.len(), scene.props.len());
        drawn.prop(prop("bob") as usize);
        drawn.prop(prop("chase") as usize);
        assert!(w.seen(prop("bob"), &drawn));
        assert!(w.seen(prop("drift"), &drawn), "the follow that chases it is drawn");
        assert!(w.seen(prop("angle"), &drawn));
        assert!(!w.seen(prop("lid"), &drawn));
        assert!(!w.seen(prop("hidden"), &drawn));
        // Another round, nothing drawn: only what the rule reads.
        w.begin(&scene);
        let mut nothing = crate::scene::Seen::default();
        nothing.reset(scene.facts.len(), scene.props.len());
        assert!(!w.seen(prop("bob"), &nothing));
        assert!(!w.seen(prop("drift"), &nothing));
        assert!(w.seen(prop("angle"), &nothing));
        // A drawing put together for another scene (never reset for this one): taken as seen.
        w.begin(&scene);
        assert!(w.seen(prop("lid"), &crate::scene::Seen::default()));
    }

    #[test]
    fn what_scrolls_inside_a_list_changes_no_region() {
        let (scene, _) = crate::language::read_file(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/regions-in-a-list.plm")).unwrap();
        let prop = |name: &str| scene.props.iter().position(|p| p.0 == name).unwrap_or_else(|| panic!("no {name}"));
        let mut props = Props::new(scene.props.iter().map(|(_, x, s)| Animated::at(*x, *s)).collect());
        let mut facts = Facts::new(scene.facts.iter().map(|f| f.1).collect());
        let mut m = ZoneMemo::default();
        m.update(&scene, &mut facts, &mut props, (&[], 0), &[], false);
        let inside = scene.zones.iter().filter(|z| z.within.is_some()).count();
        assert!(inside >= 10, "the rows' zones scroll with the list");
        assert_eq!(m.for_regions(&scene).count(), scene.zones.len() - inside, "the list's box stands for them");
        let (at, boxes) = (m.version, m.bounds.clone());
        // It scrolls: the zones of its rows are elsewhere, and the region is the same.
        props[prop("list.scroll")].set(25.0);
        m.update(&scene, &mut facts, &mut props, (&[], 0), &[], false);
        assert_ne!(m.bounds, boxes);
        assert_eq!(m.version, at);
        // One outside moves: the region is made again.
        props[prop("slide")].set(5.0);
        m.update(&scene, &mut facts, &mut props, (&[], 0), &[], false);
        assert_ne!(m.version, at);
    }
}

#[cfg(test)]
mod rule_index_tests {
    use super::*;

    #[test]
    fn a_scene_with_only_event_rules_looks_at_them() {
        let (scene, _) = crate::language::read_file(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/press-alone.plm")).unwrap();
        let mut index = RuleIndex::default();
        index.build(&scene.rules, &crate::lazy::LazyRuntime::default());
        index.wake(&[]);
        assert_eq!(index.awake_with_events.len(), 1);
        // Waking again with nothing asleep changes nothing, and keeps it.
        index.wake(&[]);
        assert!(!index.woke);
        assert_eq!(index.awake_with_events.len(), 1);
    }
}

#[cfg(test)]
mod changes_tests {
    use super::*;

    /// A part that comes and goes is read alone, and what is known is what reading all of it says.
    #[test]
    fn a_part_that_changes_is_looked_at_and_no_more() {
        let rule = |x: Expr| crate::scene::Rule { when: Trigger::Change(x), guard: None, effects: Vec::new() };
        let bind = |p: u32, x: Expr| Behavior::Bind { prop: PropId(p), to: x };
        let mut rt = crate::lazy::LazyRuntime::default();
        let mut rules = vec![rule(Expr::H(FactId(0))), rule(Expr::P(PropId(1))), rule(Expr::P(PropId(1)))];
        let mut behaviors = vec![bind(1, Expr::P(PropId(0))), bind(2, Expr::P(PropId(1))), bind(3, Expr::P(PropId(0)))];
        let (mut index, mut awake, mut sleepers) = (RuleIndex::default(), AwakeBehaviors::default(), Sleepers::default());
        index.build(&rules, &rt);
        awake.update(&behaviors, &[], &rt);
        sleepers.patch(&behaviors, &rt);
        assert!(sleepers.fit(&behaviors, true).is_empty());
        sleepers.bits[0] = 0b111;
        // The last of each goes, and another comes to its place and to the end.
        rules[2] = rule(Expr::H(FactId(4)));
        rules.push(Rule { when: Trigger::FocusGained, guard: None, effects: Vec::new() });
        behaviors[2] = bind(5, Expr::P(PropId(2)));
        let block = crate::lazy::SlotBlock { instrs: 0..0, props: 5..6, behaviors: 2..3, zones: 0..0, rules: 2..4, zblocks: 0..0, zone_springs: 0..0, facts: 0..0, zparent_base: 0, copies_base: 0 };
        rt.changes.note(block, vec![2]);
        index.build(&rules, &rt);
        awake.update(&behaviors, &[], &rt);
        sleepers.patch(&behaviors, &rt);
        let (mut all, mut all_awake) = (RuleIndex::default(), AwakeBehaviors::default());
        all.build(&rules, &rt);
        all_awake.update(&behaviors, &[], &rt);
        assert_eq!((&index.kinds, &index.inputs, &index.always, &index.with_events), (&all.kinds, &all.inputs, &all.always, &all.with_events));
        assert!(index.fact_reads == [1, 0, 0, 0, 1] && index.prop_reads == [0, 1]);
        assert_eq!((&awake.kinds, &awake.binds, &awake.bits), (&all_awake.kinds, &all_awake.binds, &all_awake.bits));
        // It reads what the second makes of what the first makes: both wake, in their order.
        assert_eq!(sleepers.fit(&behaviors, true), [0, 1]);
        assert_eq!(sleepers.bits, [0]);
        // One that nothing writes, right after the last one written, is made by nobody.
        assert!(sleepers.makers(&behaviors, vec![6, 900], |_| false).is_empty());
        assert_eq!(sleepers.makers(&behaviors, vec![5, 5], |_| false), [2, 1, 0]);
    }
}

#[cfg(test)]
mod motion_tests {
    use super::seen_at;
    use crate::scene::{Animated, Spring};
    use std::time::Duration;

    const REFRESH: Duration = Duration::from_nanos(16_666_667);

    #[test]
    fn a_frame_is_seen_at_the_refresh_after_it_is_handed_over() {
        let t0 = crate::clock::now();
        let shown = Some((t0, REFRESH));
        assert_eq!(seen_at(t0 + Duration::from_millis(5), shown), Some(t0 + REFRESH));
        assert_eq!(seen_at(t0 + REFRESH + Duration::from_millis(1), shown), Some(t0 + REFRESH * 2));
        // Handed over before the last one seen (a notice that came late): the next.
        assert_eq!(seen_at(t0, shown), Some(t0 + REFRESH));
        // Nothing to count from: no notice, a screen that does not say, or long ago.
        assert_eq!(seen_at(t0, None), None);
        assert_eq!(seen_at(t0, Some((t0, Duration::ZERO))), None);
        assert_eq!(seen_at(t0 + Duration::from_secs(3), shown), None);
    }

    /// Frames made at uneven moments (a scene that takes 1 ms one time and 12
    /// the next) and seen at each refresh: a spring moved by the time between
    /// their refreshes is where it should be on each one; moved by the time
    /// between when they were made, it is not.
    #[test]
    fn springs_move_by_the_time_frames_are_seen_not_made() {
        let t0 = crate::clock::now();
        let start = |_: ()| {
            let mut a = Animated::at(0.0, Spring::LIVELY);
            a.target = 100.0;
            a
        };
        let (mut truth, mut by_seen, mut by_made) = (start(()), start(()), start(()));
        let (mut last_seen, mut last_made) = (t0, t0);
        let (mut worst_seen, mut worst_made) = (0f32, 0f32);
        let mut seed = 7u32;
        for k in 1..=40u32 {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let jitter = Duration::from_micros(500 + (seed >> 8) as u64 % 11_500);
            let previous = t0 + REFRESH * (k - 1);
            let made = previous + jitter;
            truth.step(REFRESH.as_secs_f32());
            let seen = seen_at(made, Some((previous, REFRESH))).unwrap();
            assert_eq!(seen, t0 + REFRESH * k);
            by_seen.step((seen - last_seen).as_secs_f32());
            by_made.step((made - last_made).as_secs_f32());
            last_seen = seen;
            last_made = made;
            worst_seen = worst_seen.max((by_seen.x - truth.x).abs());
            worst_made = worst_made.max((by_made.x - truth.x).abs());
        }
        assert!(worst_seen < 0.01, "by when seen, off by {worst_seen}");
        assert!(worst_made > 1.0, "by when made, off by only {worst_made}");
    }
}

#[cfg(test)]
mod pace_tests {
    use super::*;

    #[test]
    fn two_monitors_at_the_same_rate_do_not_wait_for_each_other() {
        assert!(!waits_for_its_last_frame(60_000, 60_000));
        // 59.95 Hz against 60 Hz is the same rate (#162): that was the half-rate copy.
        assert!(!waits_for_its_last_frame(59_950, 60_000));
        assert!(!waits_for_its_last_frame(57_000, 60_000), "exactly 5 % less still counts as the same");
    }

    #[test]
    fn a_faster_monitor_does_not_wait() {
        assert!(!waits_for_its_last_frame(165_000, 60_000));
    }

    #[test]
    fn a_slower_monitor_waits_for_its_last_frame() {
        assert!(waits_for_its_last_frame(60_000, 165_000));
        assert!(waits_for_its_last_frame(56_999, 60_000), "just under the 5 %");
        assert!(waits_for_its_last_frame(30_000, 60_000));
    }

    #[test]
    fn the_one_that_sets_the_pace_is_the_first_that_says_so_or_sixty_hertz() {
        assert_eq!(lead_pace_mhz([(false, 144_000), (true, 165_000), (true, 75_000)].into_iter()), 165_000);
        assert_eq!(lead_pace_mhz([(false, 144_000), (false, 30_000)].into_iter()), 60_000, "none sets it: 60 Hz");
        assert_eq!(lead_pace_mhz(std::iter::empty()), 60_000);
        // With no lead, a 59.95 Hz copy is the same rate as the default and a 30 Hz one is slower.
        assert!(!waits_for_its_last_frame(59_950, lead_pace_mhz(std::iter::empty())));
        assert!(waits_for_its_last_frame(30_000, lead_pace_mhz(std::iter::empty())));
    }
}

/// How far the pointer goes, button down, from a press on a window's own bar (`handle: self`)
/// before the window is carried: GTK's drag threshold.
const CARRY_SLOP: f32 = 8.0;

/// Whether a press on a window's own bar at `from` has become a carry with the pointer at `p`.
fn carry_starts(from: (f32, f32), p: (f32, f32)) -> bool {
    (p.0 - from.0).hypot(p.1 - from.1) >= CARRY_SLOP
}

/// How soon a second click has to come to make a double one: 450 ms, or what
/// `PLEAMAR_DOUBLE_CLICK_MS` says (100 to 2000), for a hand that clicks slower. For a word
/// on a text, a terminal's and `on double`.
pub(crate) fn double_click() -> Duration {
    static MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    Duration::from_millis(*MS.get_or_init(|| std::env::var("PLEAMAR_DOUBLE_CLICK_MS").ok().and_then(|v| v.trim().parse::<u64>().ok()).map_or(450, |ms| ms.clamp(100, 2000))))
}

/// Whether this press of the left button on zone `k` is the second of a pair (`on double`): on
/// the same zone as the one before, soon after it and close to it, as a double click is taken on
/// a text (`double_click`, 5 px). The pair is spent: a third press starts another.
/// What the scene in place is given of a fact, `name`, said `v`: a list's `count` or `total` past
/// the rows its scene made (`language::rows`) is given as those rows, and what was said kept in
/// `over` until the scene with more rows comes. The list stays as long as the rows it has: what is
/// laid out by them —a window the layout works out, whose length and `first` go by its `total`; a
/// `wrap` grid's lines— reached past them, and its end was drawn empty (`stick: end`) until then.
fn rows_count(scene: &Scene, name: &'static str, v: f32, over: &mut std::collections::HashMap<&'static str, f32>) -> f32 {
    let made = name
        .strip_suffix(".count")
        .or_else(|| name.strip_suffix(".total"))
        .and_then(|list| scene.rows.lists.get(list))
        .map(|&k| scene.rows.cut[k].made as f32);
    match made {
        Some(made) if v > made => {
            over.insert(name, v);
            made
        }
        Some(_) => {
            over.remove(name);
            v
        }
        None => v,
    }
}

/// A scene read again with more rows (`language::rows`), before its first frame: what is bound
/// is computed, and what the compiler made (`made`) is put where its follow or its list's places
/// send it, a few times over for what reads what. Otherwise those start at 0: the list's sums and
/// its rows' places, and the list was drawn empty for a frame and its rows came in from the top.
/// Synchronizes lazy conditional branch instances (`crate::lazy`, §13 of design-deferred-include.md): attaches newly
/// visible instances from their compiled prototype in place (reusing freed blocks from the
/// per-prototype free list when available), and detaches hidden instances after their grace
/// time while `quiet`. Never re-reads or re-prepares the whole scene.
#[allow(clippy::too_many_arguments)]
/// Lets go of the instance attached at `slot_idx` now: its block cleared and given to `proto_idx`'s
/// free list (its own proto's, or the one its unit was swapped for when their blocks are the same size).
#[allow(clippy::too_many_arguments)]
fn detach_slot(
    slot_idx: usize,
    proto_idx: usize,
    scene: &mut Scene,
    rt: &mut crate::lazy::LazyRuntime,
    props: &mut Props,
    rules: &mut Vec<RuleState>,
    inside: &mut Under,
    was_live: &mut Vec<bool>,
    keeps: &mut Vec<usize>,
    kept: &mut std::collections::HashMap<usize, (usize, f32)>,
    sticks: &mut Vec<usize>,
    stuck: &mut std::collections::HashMap<usize, (f32, bool, Option<Instant>)>,
    stuck_resting: &mut std::collections::HashSet<usize>,
    follows: &mut Follows,
    readers: &mut Readers,
    onlookers: &mut Onlookers,
    draw: &mut crate::gpu::DrawList,
    letters: &mut crate::text::Texts,
    zone_memo: &mut ZoneMemo,
) {
    // The size this instance has now, for the rows far from it whose piece is not attached (a row
    // seen once keeps exactly its height while far).
    // (What a row or a piece hides has none of its own.)
    let part = scene.lazy.slots[slot_idx].part;
    let (size_w, size_h) = (scene.lazy.slots[slot_idx].size_w, scene.lazy.slots[slot_idx].size_h);
    if !part {
        let size = [props[size_w.0 as usize].x, props[size_h.0 as usize].x];
        rt.last_sizes.insert(proto_idx as u32, size);
        if let Some(parent) = rt.slots[slot_idx].parent {
            let site = rt.slots[slot_idx].site;
            rt.slots[parent].keep_site_size(site, proto_idx as u32, size);
        }
    }
    if let Some(block) = rt.slots[slot_idx].block.clone() {
        rt.remember_zones(&*scene, slot_idx, &block);
    }
    let st = &mut rt.slots[slot_idx];
    let block = st.block.take().unwrap();
    let what = scene.lazy.slots[slot_idx].what();
    let rf = std::mem::take(&mut st.reader_facts);
    let rp = std::mem::take(&mut st.reader_props);
    let oe = std::mem::take(&mut st.onlooker_edges);
    st.hidden_since = None;
    st.attached_at = None;
    st.proto = None;
    st.choice = None;

    crate::lazy::LazyRuntime::clear_in_scene(scene, &block);
    props.reset_still(block.props.clone());
    // A site inside a row does not zero the row's properties that held its measured size: the
    // row's last height is what keeps the list's extent while the piece is away.
    if !scene.lazy.slots[slot_idx].row && rt.slots[slot_idx].parent.is_none() {
        props.set(size_w.0 as usize, 0.0);
        props.set(size_h.0 as usize, 0.0);
    }
    if !part {
        readers.touch(size_w);
        readers.touch(size_h);
    }
    for k in block.zones.clone() {
        inside.set(k, false);
        if let Some(w) = was_live.get_mut(k) { *w = false; }
    }
    for k in block.rules.clone() {
        if let Some(r) = rules.get_mut(k) { *r = RuleState::default(); }
    }
    keeps.retain(|k| !block.behaviors.contains(k));
    sticks.retain(|k| !block.behaviors.contains(k));
    for k in block.behaviors.clone() {
        kept.remove(&k);
        stuck.remove(&k);
        stuck_resting.remove(&k);
    }
    follows.sync_lazy(&scene.behaviors, block.behaviors.clone(), false);
    readers.detach_range(&scene.behaviors, block.behaviors.clone(), &rf, &rp);
    onlookers.detach_block(scene, slot_idx, &block, &oe);
    draw.invalidate_range(block.instrs.clone(), &scene.instrs);
    letters.forget_places_in(block.instrs.clone());
    zone_memo.clear_range(block.zones.clone());

    rt.changes.note(block.clone(), Vec::new());
    if scene.lazy.slots[slot_idx].row {
        rt.slot_gone(slot_idx);
    } else {
        // (Swapped for a new compile, it comes back in this same look.)
        rt.slot_came(scene, slot_idx);
    }
    rt.free_lists[proto_idx].push(block);
    rt.total_detaches += 1;
    println!("lazy   · detach slot {slot_idx} ({what}) -> free list ({} free)", rt.free_lists[proto_idx].len());
}

/// The row a slot belongs to: itself, or the row it is a site of.
fn row_root(rt: &crate::lazy::LazyRuntime, i: usize) -> usize {
    let mut k = i;
    while let Some(p) = rt.slots[k].parent {
        k = p;
    }
    k
}

/// A zone an order names, found in a row: which row to stamp, the slot that owns the block (a
/// site inside it, or the row itself), the zone's place in that block, and for a site its place
/// among the row's sites and the prototype it must be.
struct NamedZone {
    root: usize,
    slot: usize,
    child: Option<(u32, u32)>,
    rel: u32,
}

/// Where a name an order uses can be found: in the zones a row's last block had (a unit's piece
/// keeps its counter-made names there), or, for a row never stamped, in what its prototype's
/// zones are called for its copy (`hit#m10` has `hit#m0` in the prototype).
fn name_in_rows(scene: &Scene, rt: &crate::lazy::LazyRuntime, name: &str) -> Option<NamedZone> {
    for (i, st) in rt.slots.iter().enumerate() {
        if let Some(&(_, rel)) = st.zones.iter().find(|(n, _)| *n == name) {
            return Some(NamedZone { root: row_root(rt, i), slot: i, child: None, rel });
        }
        for (order, proto, ids) in &st.child_zones {
            let Some(&(_, rel)) = ids.iter().find(|(n, _)| *n == name) else { continue };
            return Some(NamedZone { root: row_root(rt, i), slot: i, child: Some((*order, *proto)), rel });
        }
    }
    // A row never stamped: its prototype's names, carried to its copy.
    let mut counters_of: std::collections::HashMap<u32, std::collections::HashMap<String, (String, usize)>> = Default::default();
    for (i, st) in rt.slots.iter().enumerate() {
        let slot = &scene.lazy.slots[i];
        if !slot.row || st.block.is_some() {
            continue;
        }
        let proto = scene.lazy.whole(slot.proto);
        let marks = [
            format!("#{}{}", proto.row_var, proto.row_k),
            format!("{}.{}", proto.row_model, proto.row_k),
            format!("#{}{}", proto.row_var, slot.row_k),
            format!("{}.{}", proto.row_model, slot.row_k),
        ];
        let counters = counters_of.entry(slot.proto).or_insert_with(|| proto.counters.iter().map(|(p, n)| (format!("{p}{n}"), (p.clone(), *n))).collect());
        for (k, z) in proto.zones.iter().enumerate() {
            let id = crate::language::carry_name(&z.id, &marks, counters, proto.src_copies, proto.src_copies);
            if id == name {
                return Some(NamedZone { root: i, slot: i, child: None, rel: k as u32 });
            }
        }
    }
    None
}

/// The zone a name has in the scene now, once the rows that can give it are stamped: its place in
/// the block the row (or the site inside it) has now.
fn zone_now(scene: &Scene, rt: &crate::lazy::LazyRuntime, name: &str) -> Option<usize> {
    let _ = scene;
    let named = name_in_rows(scene, rt, name)?;
    let of = match named.child {
        Some((order, proto)) => {
            let child = *rt.slots[named.slot].children.get(order as usize)?;
            if rt.slots[child].proto != Some(proto) {
                return None;
            }
            child
        }
        None => named.slot,
    };
    rt.zone_of(scene, of, named.rel)
}

/// The slots of what a named zone ended up in, for keeping its row until the order is done.
fn slot_of_zone(rt: &crate::lazy::LazyRuntime, zone: usize) -> Option<usize> {
    rt.slots.iter().position(|s| s.block.as_ref().is_some_and(|b| b.zones.contains(&zone)))
}

/// A few rows to stamp this round for a screen reader: the ones nearest what its list shows,
/// nearest first, leaving the rest for the next rounds.
fn nearest_rows(scene: &Scene, rt: &crate::lazy::LazyRuntime, props: &Props, facts: &Facts, want: usize) -> Vec<usize> {
    let c = Ctx { props, facts, seen: None };
    let mut anchors: std::collections::HashMap<u32, (f32, f32)> = Default::default();
    for (i, st) in rt.slots.iter().enumerate() {
        let slot = &scene.lazy.slots[i];
        if !slot.row || st.block.is_none() {
            continue;
        }
        let Some(place) = &slot.row_at else { continue };
        let at = place.eval(c);
        let len = props[slot.size_h.0 as usize].x.max(0.0);
        let a = anchors.entry(slot.proto).or_insert((at, at + len));
        a.0 = a.0.min(at);
        a.1 = a.1.max(at + len);
    }
    let mut candidates: Vec<(f32, usize)> = Vec::new();
    for (i, st) in rt.slots.iter().enumerate() {
        let slot = &scene.lazy.slots[i];
        if !slot.row || st.block.is_some() || !slot.present.as_ref().is_some_and(|p| p.is_true(c)) {
            continue;
        }
        let len = props[slot.size_h.0 as usize].x.max(0.0);
        let distance = match (&slot.row_at, anchors.get(&slot.proto)) {
            (Some(p), Some(&(a, b))) => {
                let at = p.eval(c);
                if at + len < a {
                    a - (at + len)
                } else if at > b {
                    at - b
                } else {
                    0.0
                }
            }
            (Some(p), None) => p.eval(c).abs(),
            (None, _) => slot.row_k as f32,
        };
        candidates.push((distance, i));
    }
    candidates.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    candidates.into_iter().take(want).map(|(_, i)| i).collect()
}

/// Whether a row instance holds something that keeps it from being let go while it is far
/// (§14 of `docs/design-deferred-include.md`, B): a zone hovered, dragged or pressed, the text
/// being selected, the field being written in, or a piece playing sound or video. What it had of
/// its own (a step opened, a tab chosen, a spin's rest) travels with it instead
/// (`LazyRuntime::keep_state`): a piece far away is not drawn, does not animate and asks for no
/// frames, and its state is given back when its row comes near.
fn row_holds(
    scene: &Scene,
    rt: &crate::lazy::LazyRuntime,
    root: usize,
    inside: &[bool],
    selected: Option<usize>,
    editing: Option<usize>,
    dragged: Option<usize>,
    pending: &[(Instant, crate::scene::Transition)],
) -> bool {
    let mut todo = vec![root];
    while let Some(i) = todo.pop() {
        let state = &rt.slots[i];
        if let Some(b) = &state.block {
            if dragged.is_some_and(|z| b.zones.contains(&z)) {
                return true;
            }
            if b.zones.clone().any(|z| inside.get(z) == Some(&true)) {
                return true;
            }
            if selected.is_some_and(|t| b.instrs.contains(&t)) {
                return true;
            }
            if editing.is_some_and(|t| scene.instrs[b.instrs.clone()].iter().any(|x| matches!(x, Instr::Field(f) if f.text.0 as usize == t))) {
                return true;
            }
            // An animation still on its way: letting it go now would leave a transition pointing
            // at a block another row may take.
            if pending.iter().any(|(_, t)| b.props.contains(&(t.prop.0 as usize))) {
                return true;
            }
            // What plays sound or video: a live picture fed from outside (in a row that is far, not in what hides).
            if scene.lazy.slots[root].row && scene.instrs[b.instrs.clone()].iter().any(|x| matches!(x, Instr::Image { image, .. } if matches!(scene.images.get(image.0 as usize), Some((ImageSource::Live(_), _))))) {
                return true;
            }
        }
        todo.extend(rt.inside(i));
    }
    false
}

/// The candidate a value mount shows: the one whose key the selector reads (`m.piece == 21`), or a
/// text's words. `None`: no candidate matches, so nothing is mounted (as `when` false).
fn picked_choice(slot: &crate::lazy::LazySlot, choices: &[crate::lazy::SlotChoice], c: Ctx, texts: &[String]) -> Option<usize> {
    if let Some(sel) = &slot.selector {
        let v = sel.eval(c);
        return choices.iter().position(|x| matches!(&x.key, crate::units::mount::KeyValue::Number(k) if *k == v));
    }
    if let Some(t) = slot.text_selector {
        // The live text (the logic writes it), not the declaration in `scene.texts`.
        let s = texts.get(t.0 as usize)?.as_str();
        return choices.iter().position(|x| matches!(&x.key, crate::units::mount::KeyValue::Text(k) if k == s));
    }
    None
}

/// `keep: visible`: with everything laid out, a list whose first child seen moved (what is above it
/// grew, shrank, came or went) moves its scroll as much, and what is seen stays where it was. Then
/// the first child seen is looked for again. Whether a scroll moved.
fn keep_what_is_seen(
    scene: &Scene,
    props: &mut Props,
    facts: &Facts,
    readers: &mut Readers,
    keeps: &[usize],
    kept: &mut std::collections::HashMap<usize, (usize, f32)>,
) -> bool {
    let mut any = false;
    for &k in keeps {
        let Some(Behavior::Keep { scroll, starts, lengths, until, pinned }) = scene.behaviors.get(k) else { continue };
        if pinned.is_some_and(|f| facts.get(f.0 as usize).is_some_and(|v| *v > 0.5)) {
            kept.remove(&k);
            continue;
        }
        let c = Ctx { props, facts, seen: None };
        let starts: Vec<f32> = starts.iter().map(|e| e.eval(c)).collect();
        let lengths: Vec<f32> = lengths.iter().map(|e| e.eval(c)).collect();
        if let Some(&(a, was)) = kept.get(&k)
            && lengths.get(a).is_some_and(|l| *l > 0.0)
        {
            let moved = starts[a] - was;
            if moved.abs() > 0.01 {
                let until = until.eval(c).max(0.0);
                let p = &mut props[scroll.0 as usize];
                p.x = (p.x + moved).clamp(0.0, until);
                p.target = (p.target + moved).clamp(0.0, until);
                readers.touch(*scroll);
                any = true;
            }
        }
        let at = props[scroll.0 as usize].x;
        let first_seen = (0..starts.len()).filter(|i| lengths[*i] > 0.0 && starts[*i] + lengths[*i] > at).min_by(|a, b| starts[*a].total_cmp(&starts[*b]));
        match first_seen {
            Some(a) => kept.insert(k, (a, starts[a])),
            None => kept.remove(&k),
        };
    }
    any
}

/// After rows were measured or stamped past the round's own layout: what `rows` hold (and their
/// pieces) falls in place, and where a height moved, so do the lists, the ones resting at their end
/// and the ones that keep what is seen. Whether a height moved.
#[allow(clippy::too_many_arguments)]
fn settle_lists(
    scene: &Scene,
    rt: &crate::lazy::LazyRuntime,
    rows: &[usize],
    props: &mut Props,
    facts: &Facts,
    readers: &mut Readers,
    keeps: &[usize],
    kept: &mut std::collections::HashMap<usize, (usize, f32)>,
    sticks: &[usize],
    stuck: &std::collections::HashMap<usize, (f32, bool, Option<Instant>)>,
    stuck_resting: &std::collections::HashSet<usize>,
) -> bool {
    let _lap = crate::laps::lap(crate::laps::SETTLE);
    let sizes = |props: &Props| -> Vec<f32> {
        rows.iter().flat_map(|&i| [scene.lazy.slots[i].size_w, scene.lazy.slots[i].size_h]).map(|p| props[p.0 as usize].x).collect()
    };
    let run = |behaviors: &mut dyn Iterator<Item = usize>, props: &mut Props, readers: &mut Readers| {
        for k in behaviors {
            match &scene.behaviors[k] {
                Behavior::Bind { prop, to } => {
                    let v = to.eval(Ctx { props, facts, seen: None });
                    if props[prop.0 as usize].x.to_bits() != v.to_bits() {
                        props.set(prop.0 as usize, v);
                        readers.touch(*prop);
                    }
                }
                Behavior::Places { places, lengths, start, at } => {
                    crate::scene::run_places(places, lengths, start, at, props.some_mut(at.iter().map(|p| p.0)), facts, |p| readers.touch(p));
                    for p in at {
                        if !props[p.0 as usize].at_rest() {
                            props[p.0 as usize].settle();
                        }
                    }
                }
                _ => {}
            }
        }
    };
    let before = sizes(props);
    let of_rows: Vec<Vec<usize>> = rows.iter().map(|&i| rt.behaviors_of(scene, i)).collect();
    for _ in 0..3 {
        for of in &of_rows {
            run(&mut of.iter().copied(), props, readers);
        }
    }
    if !rows.is_empty() && sizes(props) == before {
        return false;
    }
    for _ in 0..2 {
        run(&mut (0..scene.lazy.base_behaviors), props, readers);
    }
    for &k in sticks {
        if let Some(Behavior::Stick { scroll, until, pinned, shown }) = scene.behaviors.get(k)
            && facts.get(pinned.0 as usize).is_some_and(|v| *v > 0.5)
            && shown.eval(Ctx { props, facts, seen: None }) > 0.01
            && (stuck_resting.contains(&k) || stuck.get(&k).is_some_and(|s| s.2.is_some()))
        {
            let u = until.eval(Ctx { props, facts, seen: None }).max(0.0);
            let p = &props[scroll.0 as usize];
            if p.x != u || p.target != u {
                props.set(scroll.0 as usize, u);
                readers.touch(*scroll);
            }
        }
    }
    keep_what_is_seen(scene, props, facts, readers, keeps, kept);
    true
}

/// What a round may wait for the letters of the rows in sight, however many times it looks. They are
/// asked for long before (`row_size::ask_ahead`, `measure_ahead`), so it is hardly ever any of it;
/// past it the frame is painted with what came, and the rest is drawn as it comes.
const LETTERS_PATIENCE: Duration = Duration::from_millis(120);

/// Waits (for what is `left`, which it takes from) for the texts that are needed
/// (`Texts::wait_needed`); a film, for all that was asked, so that each frame has the same. Whether
/// anything arrived.
fn wait_for_letters(letters: &mut crate::text::Texts, rx: &Receiver<ToRender>, held_back: &mut Vec<ToRender>, filming: bool, left: &mut Duration) -> bool {
    if filming {
        crate::text::workshop_idle(Duration::from_secs(10));
    }
    let _lap = crate::laps::lap(crate::laps::LETTERS);
    let from = Instant::now();
    let arrived = letters.wait_needed(rx, held_back, if filming { Duration::ZERO } else { *left });
    *left = left.saturating_sub(from.elapsed());
    arrived
}

/// A text of a prototype, by its place among the instructions, or a group that may hide some:
/// where it closes, and which step comes after it.
pub(crate) struct TextStep {
    at: u32,
    group: Option<(u32, u32)>,
}

fn text_steps(instrs: &[Instr], sites: bool) -> Vec<TextStep> {
    let mut steps = Vec::new();
    let mut open = Vec::new();
    for (k, i) in instrs.iter().enumerate() {
        match i {
            Instr::Text { .. } => steps.push(TextStep { at: k as u32, group: None }),
            Instr::Opacity(Some(_)) | Instr::Effect(_) | Instr::Fade(_) => {
                open.push(steps.len());
                steps.push(TextStep { at: k as u32, group: Some((instrs.len() as u32, 0)) });
            }
            Instr::Opacity(None) => {
                let Some(from) = open.pop() else { continue };
                if steps.len() == from + 1 && !sites {
                    steps.pop(); // (Nothing in it to jump over.)
                } else {
                    steps[from].group = Some((k as u32, steps.len() as u32));
                }
            }
            _ => {}
        }
    }
    for from in open {
        steps[from].group = Some((instrs.len() as u32, steps.len() as u32));
    }
    steps
}

/// Asks for the texts of a row and of its pieces that show: those the drawing would ask for. A
/// group that is hidden is jumped over, as it does (`DrawList::compose`), with the pieces in it.
/// What is missing is left in `missing`.
#[allow(clippy::too_many_arguments)]
fn ask_texts_of_row(scene: &Scene, rt: &mut crate::lazy::LazyRuntime, root: usize, c: Ctx, texts: &[String], letters: &mut crate::text::Texts, needed: bool, missing: &mut Vec<crate::text::LayoutKey>) {
    let mut border = vec![root];
    let mut hidden: Vec<std::ops::Range<usize>> = Vec::new();
    while let Some(i) = border.pop() {
        let (Some(block), Some(proto)) = (&rt.slots[i].block, rt.slots[i].proto) else { continue };
        let steps = rt.proto_texts.entry(proto).or_insert_with(|| {
            let p = &scene.lazy.protos[proto as usize];
            text_steps(&p.instrs, !p.parts.is_empty() || scene.lazy.nested.contains_key(&proto))
        });
        let start = block.instrs.start;
        let mut k = 0;
        while let Some(step) = steps.get(k) {
            k += 1;
            let instr = &scene.instrs[start + step.at as usize];
            let shown = match instr {
                Instr::Opacity(Some(e)) | Instr::Fade(e) => e.eval(c),
                Instr::Effect(fx) => fx.alpha.eval(c),
                Instr::Text { alpha, .. } => {
                    let key = crate::gpu::measured_key(instr, c, texts);
                    // (Not shown on its own, it takes its room all the same: asked for, and not waited for.)
                    if alpha.eval(c) <= 0.001 {
                        letters.measure_ahead(key);
                    } else if needed {
                        if letters.measure(key.clone(), true).is_none() { missing.push(key); }
                    } else if !letters.measure_ahead(key.clone()) {
                        missing.push(key);
                    }
                    continue;
                }
                _ => 1.0,
            };
            if shown <= 0.001 && let Some((close, past)) = step.group {
                hidden.push(start + step.at as usize..start + close as usize + 1);
                k = past as usize;
            }
        }
        border.extend(rt.inside(i).filter(|&k| !hidden.iter().any(|h| h.contains(&scene.lazy.slots[k].at_instr))));
    }
}

/// Rows attached by the round that follows a scroll were never drawn, so their texts were never
/// shaped. Those of the rows in sight are shaped now and waited for, or their first frame would show
/// the boxes and no words: a row must be complete in the frame it is first seen, at any wheel speed
/// (`§14`). Those of the rows around it are asked for, once, and looked at again (`unshaped`) until
/// they have come: one that comes into sight before its texts is waited for in that round.
#[allow(clippy::too_many_arguments)]
fn shape_texts_of_new_rows(
    scene: &Scene,
    rt: &mut crate::lazy::LazyRuntime,
    roots: &[usize],
    props: &Props,
    facts: &Facts,
    texts: &[String],
    letters: &mut crate::text::Texts,
    draw: &mut crate::gpu::DrawList,
    rx: &Receiver<ToRender>,
    held_back: &mut Vec<ToRender>,
    filming: bool,
    letters_left: &mut Duration,
) {
    let _lap = crate::laps::lap(crate::laps::SHAPE);
    let c = Ctx { props, facts, seen: None };
    let mut rows = std::mem::take(&mut rt.unshaped);
    rows.retain(|r| rt.slots[r.0].block.is_some() && !roots.contains(&r.0));
    let in_sight = |row: usize| filming || scene.lazy.slots[row].row_in_view.as_ref().is_none_or(|e| e.is_true(c));
    letters.ahead_anew();
    for &row in roots {
        let mut missing = Vec::new();
        if !in_sight(row) {
            ask_texts_of_row(scene, rt, row, c, texts, letters, false, &mut missing);
            if missing.is_empty() { continue; }
        }
        rows.push((row, missing));
    }
    for _ in 0..5 {
        letters.need_anew();
        let mut waiting = false;
        rows.retain_mut(|(row, missing)| {
            if in_sight(*row) {
                missing.clear();
                ask_texts_of_row(scene, rt, *row, c, texts, letters, true, missing);
                waiting |= !missing.is_empty();
            } else {
                // (What came is not asked for again if it was let go since: the row would never be whole.)
                missing.retain(|key| letters.on_its_way(key) && !letters.measure_ahead(key.clone()));
            }
            !missing.is_empty()
        });
        if !waiting || !wait_for_letters(letters, rx, held_back, filming, letters_left) {
            break;
        }
        draw.forget_kept_for(letters.take_arrived());
    }
    // (One in sight that was waited for is the drawing's now: it asks for what it shows.)
    rows.retain(|r| !in_sight(r.0));
    rt.unshaped = rows;
}

fn sync_lazy_branches(
    scene: &mut Scene,
    rt: &mut crate::lazy::LazyRuntime,
    loader: &mut crate::units::deferred::Loader,
    to_self: &Sender<ToRender>,
    start_plugins: &mut Vec<String>,
    unit_measured: &mut bool,
    props: &mut Props,
    facts: &mut Facts,
    live_texts: &[String],
    force_binds: &mut bool,
    rules: &mut Vec<RuleState>,
    inside: &mut Under,
    was_live: &mut Vec<bool>,
    keeps: &mut Vec<usize>,
    kept: &mut std::collections::HashMap<usize, (usize, f32)>,
    sticks: &mut Vec<usize>,
    stuck: &mut std::collections::HashMap<usize, (f32, bool, Option<Instant>)>,
    stuck_resting: &mut std::collections::HashSet<usize>,
    follows: &mut Follows,
    readers: &mut Readers,
    onlookers: &mut Onlookers,
    draw: &mut crate::gpu::DrawList,
    letters: &mut crate::text::Texts,
    zone_memo: &mut ZoneMemo,
    zs: &mut ZoneSprings,
    selected: Option<usize>,
    editing: Option<usize>,
    dragged: Option<usize>,
    pending: &[(Instant, crate::scene::Transition)],
    reader: bool,
    forced: &[usize],
    quiet: bool,
    after_scroll: bool,
    only_parts: bool,
) -> (bool, Option<Instant>) {
    let now = crate::clock::now();
    let grace = crate::lazy::LazyRuntime::grace();
    let min_live = grace.min(Duration::from_secs(1));
    let mut changed = false;
    let mut wake: Option<Instant> = None;
    // An instance let go, and first all that is inside it.
    macro_rules! let_go {
        ($i:expr, $to:expr) => {{
            for k in rt.all_inside($i).into_iter().chain([$i]) {
                let to = if k == $i { Some($to as usize) } else { rt.slots[k].proto.map(|p| p as usize) };
                if let Some(to) = to.filter(|_| rt.slots[k].block.is_some()) {
                    detach_slot(k, to, scene, rt, props, rules, inside, was_live, keeps, kept, sticks, stuck, stuck_resting, follows, readers, onlookers, draw, letters, zone_memo);
                }
                rt.drop_sites(scene, k);
            }
        }};
    }

    // Instances of a unit swapped for its new compile (`units::reload::swap_in`): let go now, whatever
    // their grace, with what they had by name, and attached again below from the new proto.
    let swapped = if only_parts { Vec::new() } else { std::mem::take(&mut rt.swap_now) };
    for &(slot_idx, old_proto) in &swapped {
        if rt.slots[slot_idx].block.is_none() { continue }
        let mut carried = crate::lazy::Carried::default();
        for block in rt.all_inside(slot_idx).into_iter().chain([slot_idx]).filter_map(|i| rt.slots[i].block.as_ref()) {
            for k in block.props.clone() {
                let a = &props[k];
                carried.props.insert(scene.props[k].0, (a.x, a.v, a.target));
            }
            for k in block.facts.clone() {
                carried.facts.insert(scene.facts[k].0, facts[k]);
            }
        }
        rt.carry.insert(slot_idx, carried.into());
        let slot = &scene.lazy.slots[slot_idx];
        let new_proto = rt.slots[slot_idx].choice.and_then(|i| slot.choices.get(i)).map_or(slot.proto, |c| c.proto) as usize;
        let to = scene.lazy.protos.get(new_proto).filter(|new| {
            crate::units::reload::same_blocks(&scene.lazy.protos[old_proto], new)
        }).map_or(old_proto, |_| new_proto);
        let_go!(slot_idx, to);
        rt.slots[slot_idx].kept = None;
        changed = true;
    }

    // What is stamped this round: the rows an order needs, and for a reader a few more, nearest first.
    let mut force: Vec<usize> = forced.to_vec();
    if reader {
        force.extend(nearest_rows(scene, rt, props, facts, 4));
    }
    let force: std::collections::HashSet<usize> = force.into_iter().collect();
    // What the instances hide and has something to show now.
    if !after_scroll {
        rt.ask_parts(scene, props, facts);
    }
    let mut todo = rt.take_asked();
    // The first look goes only through the slots something written since may have changed, those
    // just come and those left waiting (`lazy::ToLook`); the one after the scroll, through them all.
    if !after_scroll && !only_parts {
        rt.look_from(scene, props, facts, force.iter().copied());
    }

    // What is near but not in sight comes in ahead if it fits in the round (a heavy piece would stall
    // the scroll otherwise, see `Ahead`); what is in sight comes in at once, whatever it takes.
    let mut left_ahead = false;
    // After a scroll, only the rows to come in, the nearest first, and the sites of each with it.
    let mut coming = if after_scroll { rows_coming(scene, rt, props, facts, live_texts) } else { Default::default() };
    // The instances that came in with something of what they hide.
    let mut came_with: Vec<usize> = Vec::new();
    // The rows far away that stay, since when; and what those let go have taken of the round.
    let mut away: Vec<(Instant, usize)> = Vec::new();
    let mut letting_go = Duration::ZERO;
    let mut moving: Option<Vec<u32>> = None;
    // The last one that came in and what it took, with what it hides that came in after it.
    let mut taking: Option<(u32, Duration)> = None;
    loop {
        let slot_idx = if let Some(i) = todo.pop() {
            i
        } else if let Some(i) = coming.pop_front() {
            i
        } else if !after_scroll && !only_parts && let Some(i) = rt.next_to_look() {
            i
        } else {
            break;
        };
        let is_row = scene.lazy.slots[slot_idx].row;
        let attached_already = rt.slots[slot_idx].block.is_some();
        // A row comes in once the round has put its list where this frame shows it, wheel, `stick:`
        // and `keep:` included. (Here, only one an order needs; those that went far are let go.)
        if !after_scroll && is_row && !attached_already && !force.contains(&slot_idx) {
            continue;
        }
        // (Forced, it is there whatever its condition says: next round it may be let go.)
        if force.contains(&slot_idx) {
            rt.look_again(slot_idx);
        }
        // What is shown: its `when` and, for a mount chosen by a value, the candidate the value
        // picks (none: nothing, like `when` false).
        let (holds, choice) = {
            let slot = &scene.lazy.slots[slot_idx];
            let c = Ctx { props, facts, seen: None };
            // A site inside a row is there only while its row is: a far row's piece is not
            // stamped on its own, however its record's value reads.
            let parent_attached = rt.slots[slot_idx].parent.is_none_or(|p| rt.slots[p].block.is_some());
            let when = parent_attached && (slot.when.is_true(c) || force.contains(&slot_idx));
            let choices = scene.lazy.choices(slot);
            let choice = if choices.is_empty() { Some(usize::MAX) } else { picked_choice(slot, choices, c, live_texts) };
            (when && choice.is_some(), choice)
        };
        let attached = rt.slots[slot_idx].block.is_some();
        // The value picked another candidate (or none): let go of the one shown, now.
        if attached && choice != rt.slots[slot_idx].choice {
            let old = rt.slots[slot_idx].proto.expect("attached slot has a prototype");
            let_go!(slot_idx, old);
            rt.slots[slot_idx].kept = None;
            changed = true;
        }
        let attached = rt.slots[slot_idx].block.is_some();
        // A row, or a piece inside one, that is not in sight yet.
        let is_ahead = holds && !attached && !scene.lazy.slots[slot_idx].part && {
            let root = row_root(rt, slot_idx);
            let slot = &scene.lazy.slots[root];
            slot.row && !force.contains(&root) && !slot.row_in_view.as_ref().is_some_and(|e| e.is_true(Ctx { props, facts, seen: None }))
        };
        let kind = scene.lazy.choices(&scene.lazy.slots[slot_idx]).get(choice.unwrap_or(usize::MAX)).map_or(scene.lazy.slots[slot_idx].proto, |c| c.proto);
        if is_ahead && let Some((kind, time)) = taking.take() { rt.ahead.took(kind, time); }
        if is_ahead && !rt.ahead.fits(kind) {
            left_ahead = true;
            rt.look_again(slot_idx);
            continue;
        }
        if holds && !attached && !force.contains(&slot_idx) && rt.ahead.settle_full() {
            left_ahead = true;
            rt.look_again(slot_idx);
            continue;
        }
        if holds && !attached {
            let t0 = std::time::Instant::now();
            let lap_resolve = crate::laps::lap(crate::laps::RESOLVE);
            let Some(use_slot) = loader.resolve(scene, rt, slot_idx, choice, to_self, start_plugins) else { rt.look_again(slot_idx); continue };
            drop(lap_resolve);
            let lap_stamp = crate::laps::lap(crate::laps::STAMP);
            // Incremental attach creates the runtime's parallel vectors and read indices.
            readers.ensure_base(&scene.behaviors, facts.len(), props.len());
            onlookers.begin(scene);
            let proto_idx = use_slot.proto as usize;
            let (mut block, reused) = rt.alloc_block(scene, proto_idx);
            if use_slot.part && let Some(of) = rt.slots[slot_idx].parent.and_then(|p| rt.slots[p].block.as_ref()) {
                // Its names and its `z:` groups are numbered with those of what it was cut from.
                (block.copies_base, block.zparent_base) = (of.copies_base, of.zparent_base);
            }
            let stamped = crate::lazy::stamp_instance(&scene.lazy.protos[proto_idx], &use_slot, &block);
            drop(lap_stamp);
            let lap_reads = crate::laps::lap(crate::laps::READS);
            let reads = rt.reads_of.entry(proto_idx as u32).or_insert_with(|| std::sync::Arc::new(work_out_reads(&scene.lazy.protos[proto_idx]))).clone();
            let reads = crate::lazy::reads_of_instance(&reads, &scene.lazy.protos[proto_idx], &use_slot, &block);
            if lazy_check() {
                check_reads(&reads, &stamped, scene.clock.map(|p| p.0));
            }

            drop(lap_reads);
            let lap_vectors = crate::laps::lap(crate::laps::VECTORS);
            // Extend or reset runtime parallel vectors before mutating `scene`.
            props.attach_range(block.props.clone(), &stamped.props, reused);
            for &(p, spring) in &stamped.springs {
                props.set_spring(p.0 as usize, spring);
            }
            if !block.facts.is_empty() {
                if reused {
                    for (k, &(_, v)) in block.facts.clone().zip(&stamped.facts) {
                        facts[k] = v;
                    }
                } else {
                    for &(_, v) in &stamped.facts {
                        facts.push(v);
                    }
                }
            }
            if reused {
                for k in block.rules.clone() {
                    rules[k] = RuleState::default();
                }
                for k in block.zones.clone() {
                    inside.set(k, false);
                    if let Some(w) = was_live.get_mut(k) {
                        *w = false;
                    }
                }
            } else {
                rules.resize_with(block.rules.end, RuleState::default);
                inside.grow(block.zones.end);
                was_live.resize(block.zones.end, false);
            }
            drop(lap_vectors);
            let lap_write = crate::laps::lap(crate::laps::WRITE);
            crate::lazy::LazyRuntime::write_into_scene(scene, &block, reused, stamped);
            drop(lap_write);
            let lap_indexes = crate::laps::lap(crate::laps::INDEXES);
            // Swapped for a new compile of its unit: what it had, by name, where the new one has it.
            // (What it hides takes its own once, when it first comes in.)
            let carried = match use_slot.part {
                false => rt.carry.get(&slot_idx).cloned(),
                true => rt.carried_part(scene, slot_idx),
            };
            if let Some(c) = carried {
                for k in block.props.clone() {
                    if let Some(&(x, v, target)) = c.props.get(scene.props[k].0) {
                        let a = &mut props[k];
                        a.x = x;
                        a.v = v;
                        a.target = target;
                    }
                }
                for k in block.facts.clone() {
                    if let Some(&v) = c.facts.get(scene.facts[k].0) {
                        facts[k] = v;
                    }
                }
            }

            // Track any Keep / Stick behaviors inside the newly attached block.
            for k in block.behaviors.clone() {
                match scene.behaviors[k] {
                    Behavior::Keep { .. } => {
                        if !keeps.contains(&k) {
                            keeps.push(k);
                        }
                    }
                    Behavior::Stick { .. } => {
                        if !sticks.contains(&k) {
                            sticks.push(k);
                        }
                    }
                    _ => {}
                }
            }

            // Incremental updates (O(part)): Follows, Readers, Onlookers, DrawList, Texts, ZoneMemo.
            follows.sync_lazy(&scene.behaviors, block.behaviors.clone(), true);
            let (reader_facts, reader_props) = readers.attach_range(&scene.behaviors, block.behaviors.clone(), &reads, facts.len(), props.len());
            let onlooker_edges = onlookers.attach_block(scene, slot_idx, &block, &reads);
            draw.invalidate_range(block.instrs.clone(), &scene.instrs);
            letters.forget_places_in(block.instrs.clone());
            zone_memo.clear_range(block.zones.clone());
            zs.attach(scene, block.zone_springs.clone());

            drop(lap_indexes);
            let lap_state = crate::laps::lap(crate::laps::STATE);
            // A block that comes back gets what it had of its own: a step opened, a spin's rest,
            // or a piece's counter. A site takes its share of its row's kept state.
            rt.restore_state(slot_idx, &block, proto_idx as u32, props, facts);
            // The sizes its texts were measured with: it is whole from its first frame.
            let row = rt.cut_from(scene, slot_idx);
            if scene.lazy.slots[row].row {
                let own = scene.lazy.protos[proto_idx].own.as_ref();
                for &(k, v) in &rt.slots[row].text_sizes {
                    if let Some(k) = own.map_or(Some(k), |o| o.prop(k)) { props.set(block.props.start + k, v); }
                }
            }
            // Settle this instance's own `Bind`s immediately (including `slot.size_w`/`slot.size_h`)
            // so its measured height is visible to the outer stack on this very same frame.
            for _ in 0..if use_slot.row || use_slot.part { 5 } else { 2 } {
                for k in block.behaviors.clone() {
                    if let Behavior::Bind { prop, to } = &scene.behaviors[k] {
                        let v = to.eval(Ctx { props, facts, seen: None });
                        if props[prop.0 as usize].x.to_bits() != v.to_bits() {
                            readers.touch(*prop);
                        }
                        props.set(prop.0 as usize, v);
                    }
                }
            }
            drop(lap_state);
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            if crate::laps::kinds() { crate::laps::row_kinds(scene, &block, Ctx { props, facts, seen: None }, slot_idx); }
            let _lap13 = crate::laps::lap(crate::laps::AFTER);
            crate::laps::add(crate::laps::ATTACHES, elapsed_ms);
            if !is_ahead && !use_slot.part { crate::laps::add(crate::laps::IN_SIGHT, elapsed_ms); }
            let what = use_slot.what();
            println!(
                "lazy   · attach slot {slot_idx} ({what}, {}) in {elapsed_ms:.3} ms ({} instrs, {} props)",
                if reused { "reused" } else { "tail" },
                block.instrs.len(),
                block.props.len()
            );

            let mut outer: Vec<u32> = reads.behaviors.iter().flat_map(|b| &b.2).chain(&reads.named).chain(&reads.named_firing).copied().collect();
            outer.retain(|p| !block.props.contains(&(*p as usize)));
            rt.changes.note(block.clone(), outer);
            let first_behavior = block.behaviors.start;
            let st = &mut rt.slots[slot_idx];
            st.proto = Some(proto_idx as u32);
            st.choice = choice;
            st.block = Some(block);
            st.hidden_since = None;
            st.attached_at = Some(now);
            st.reader_facts = reader_facts;
            st.reader_props = reader_props;
            st.onlooker_edges = onlooker_edges;
            st.clock.clear();
            st.by_clock = false;
            if let Some(clock) = scene.clock.map(|p| p.0) {
                st.clock.push(clock);
                // (In the order they are worked out: one made from another comes after it.)
                for &(read, made) in &reads.feeds {
                    if st.clock.contains(&read) && !st.clock.contains(&made) { st.clock.push(made); }
                }
                let of_it = |p: &u32| st.clock.contains(p);
                st.by_clock = reads.named.iter().any(of_it)
                    || reads.behaviors.iter().any(|(k, _, props)| !matches!(scene.behaviors.get(first_behavior + *k as usize), Some(Behavior::Bind { .. })) && props.iter().any(of_it));
            }
            rt.slot_came(scene, slot_idx);
            // (A row made an instance, or a unit's instance that mounts units itself: their sites.)
            if use_slot.row || (use_slot.instance.is_some() && scene.lazy.nested.contains_key(&(proto_idx as u32))) {
                rt.make_sites(scene, slot_idx);
                for &site in rt.slots[slot_idx].children.iter().rev() { coming.push_front(site); }
            }
            // What it hides and is to be seen comes in with it.
            rt.make_parts(scene, slot_idx, &use_slot, Ctx { props, facts, seen: None });
            let parts = rt.take_asked();
            if !parts.is_empty() {
                if !use_slot.part { came_with.push(slot_idx); }
                todo.extend(parts);
            }
            match &mut taking {
                Some((_, time)) if use_slot.part => *time += t0.elapsed(),
                _ => if let Some((kind, time)) = taking.replace((kind, t0.elapsed())) { rt.ahead.took(kind, time); },
            }
            rt.total_attaches += 1;
            rt.ahead.settle_came = true;
            *unit_measured |= use_slot.deferred.is_some();
            changed = true;
        } else if !holds && attached {
            let is_row = scene.lazy.slots[slot_idx].row;
            // What a hand or the logic is using keeps the instance, however far it goes (§14, B).
            let held = if is_row {
                reader
                    || rt.slots[slot_idx].held_until.is_some_and(|t| now < t)
                    || row_holds(scene, rt, slot_idx, inside, selected, editing, dragged, pending)
            } else {
                rt.slots[slot_idx].children.iter().any(|&i| rt.slots[i].block.is_some())
                    || row_holds(scene, rt, slot_idx, inside, selected, editing, dragged, pending)
            };
            let since = *rt.slots[slot_idx].hidden_since.get_or_insert(now);
            // (Looked at now and then. One that moves keeps the rounds coming: no need to wake for it.)
            let a_while = Duration::from_secs_f32(crate::lazy::MOVING_ROW_KEEP);
            if is_row && now - since >= a_while && rt.slots[slot_idx].moves.is_none_or(|(at, moves)| at < since || !moves && now - at >= a_while) {
                let moves = rt.moves(scene, slot_idx, moving.get_or_insert_with(|| draw.moving()));
                rt.slots[slot_idx].moves = Some((now, moves));
            }
            let st = &mut rt.slots[slot_idx];
            let moves = st.moves.is_some_and(|(at, moves)| moves && at >= since);
            let (grace, min_live) = if is_row { let g = Duration::from_secs_f32(crate::lazy::row_keep_secs()); (g, g.min(Duration::from_secs(1))) } else { (grace, min_live) };
            let live_until = st.attached_at.unwrap_or(now) + min_live;
            let due = if is_row && (moves || rt.too_many.contains(&slot_idx)) { now } else { (since + grace).max(live_until) };
            // (Many at once, over several rounds.)
            let later = is_row && letting_go >= ROWS_LET_GO && !rt.ahead.all();
            if now >= due && quiet && !held && !later {
                let t0 = std::time::Instant::now();
                // What a rule opened, or a spin left where it stopped, is the same when it comes back. What
                // is inside is let go whole, drawn nowhere, and its state kept with it. (A piece that hides
                // while its row stays: its state goes with the row.)
                if is_row || rt.slots[slot_idx].parent.is_some() {
                    rt.keep_state(scene, slot_idx, props, facts);
                } else {
                    rt.slots[slot_idx].kept = None;
                }
                rt.carry.remove(&slot_idx);
                let proto_idx = rt.slots[slot_idx].proto.unwrap_or(scene.lazy.slots[slot_idx].proto);
                let part = scene.lazy.slots[slot_idx].part;
                let_go!(slot_idx, proto_idx);
                if part { rt.drop_part(scene, slot_idx); }
                letting_go += t0.elapsed();
                changed = true;
            } else {
                rt.look_again(slot_idx);
                if is_row && !held { away.push((since, slot_idx)); }
                let at = if now < due { due } else if quiet && !held { now } else { now + Duration::from_secs(1) };
                wake = Some(wake.map_or(at, |w| w.min(at)));
            }
        } else if holds && attached {
            rt.slots[slot_idx].hidden_since = None;
        }
    }

    if let Some((kind, time)) = taking { rt.ahead.took(kind, time); }
    // (Every row far away is in the first look of each round: `look_again`.)
    if !after_scroll && !only_parts {
        rt.too_many.clear();
        let weight = |rt: &crate::lazy::LazyRuntime, i: usize| -> usize { rt.all_inside(i).into_iter().chain([i]).filter_map(|k| rt.slots[k].block.as_ref()).map(|b| b.weight()).sum() };
        let mut all: usize = away.iter().map(|(_, i)| weight(rt, *i)).sum();
        if all > crate::lazy::rows_kept() {
            away.sort_unstable();
            for (_, i) in away {
                if all <= crate::lazy::rows_kept() { break; }
                all -= weight(rt, i);
                rt.too_many.insert(i);
            }
            if quiet { wake = Some(now); }
        }
    }

    // Its sums read what just came in inside it: all of it falls in place now.
    for i in came_with {
        let of = rt.behaviors_of(scene, i);
        for _ in 0..3 {
            for &k in &of {
                if let Behavior::Bind { prop, to } = &scene.behaviors[k] {
                    let v = to.eval(Ctx { props, facts, seen: None });
                    if props[prop.0 as usize].x.to_bits() != v.to_bits() {
                        readers.touch(*prop);
                        props.set(prop.0 as usize, v);
                    }
                }
            }
        }
    }

    if changed {
        // (Let go as it was read: `lazy::back_to_base`.)
        let lap_orders = crate::laps::lap(crate::laps::ORDERS);
        rt.rebuild_orders(scene);
        drop(lap_orders);
        if lazy_check() {
            match rt.check(scene) {
                Ok((attached, free)) => println!("lazy   · consistent: {attached} attached, {free} free"),
                Err(w) => panic!("lazy   · the stamped tail does not add up: {w}"),
            }
        }
        // Force Pass 0 binds and `Behavior::Places` to run this round with the updated spliced order.
        *force_binds = true;
    }
    if reader
        && scene.lazy.slots.iter().zip(&rt.slots).any(|(s, st)| {
            s.row && st.block.is_none() && s.present.as_ref().is_some_and(|p| p.is_true(Ctx { props, facts, seen: None }))
        })
    {
        let next = now + Duration::from_millis(16);
        wake = Some(wake.map_or(next, |w| w.min(next)));
        changed = true;
    }
    if left_ahead {
        wake = Some(now);
        // (After a scroll nothing else of this round has to be done again for it.)
        changed |= !after_scroll;
    }
    rt.looked();
    static CHECK: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var_os("PLEAMAR_CHECK_SHORTCUTS").is_some());
    if *CHECK && !after_scroll && !only_parts {
        for (i, slot) in scene.lazy.slots.iter().enumerate() {
            let there = rt.slots[i].block.is_some();
            if rt.is_to_look(i) || (slot.row && !there) {
                continue;
            }
            let c = Ctx { props, facts, seen: None };
            let choices = scene.lazy.choices(slot);
            let choice = if choices.is_empty() { Some(usize::MAX) } else { picked_choice(slot, choices, c, live_texts) };
            let holds = rt.slots[i].parent.is_none_or(|p| rt.slots[p].block.is_some()) && slot.when.is_true(c) && choice.is_some();
            if holds != there || (there && choice != rt.slots[i].choice) {
                eprintln!("check  · a slot not looked at is not as it should be: {i} ({}) holds {holds}, attached {there}", slot.what());
            }
        }
    }
    (changed, wake)
}

/// What letting go of rows far away may take of one round.
const ROWS_LET_GO: Duration = Duration::from_millis(2);

/// What comes in before it is in sight (the rows near the view, and their pieces), so that it does
/// not have to once it is: only what fits in the round, by what others of its kind took.
#[derive(Default)]
pub(crate) struct Ahead {
    /// What a round may take of it, and when this one's ends.
    share: Duration,
    until: Option<Instant>,
    /// Whether anything came in this round, in sight or not, and in the one before.
    came: bool,
    came_before: bool,
    /// What an instance of each prototype takes to come in, the last ones weighing more.
    cost: std::collections::HashMap<u32, Duration>,
    /// Where each list was and which way it last went, by its scroll.
    heading: std::collections::HashMap<u32, (f32, f32)>,
    /// Just after a scene read again (`settle`): when this round's share of what is in sight ends,
    /// and whether one was left for the next round, or came in this one.
    settling: bool,
    settle_until: Option<Instant>,
    settle_left: bool,
    settle_came: bool,
}

/// What a round takes of the instances in sight just after a scene read again, past the first one.
const SETTLE_SHARE: Duration = Duration::from_millis(24);

impl Ahead {
    /// A scene read again is on screen: what it shows comes in over several rounds, one or what
    /// fits in `SETTLE_SHARE` each, and keys and presses are heard between them. All in one round,
    /// a window with many pieces did not answer for as long as they all took.
    fn settle(&mut self) {
        self.settling = true;
        self.settle_left = true;
    }

    /// Whether one in sight is left for the next round.
    fn settle_full(&mut self) -> bool {
        let full = self.settling && self.settle_came && self.settle_until.is_some_and(|until| Instant::now() >= until);
        self.settle_left |= full;
        full
    }

    /// A round starts: half of it at most is for what is ahead, the rest is for drawing.
    fn begin(&mut self, period: Duration) {
        // (Over once a round left nothing.)
        self.settling &= std::mem::take(&mut self.settle_left);
        if self.settling {
            (self.settle_until, self.settle_came) = (Instant::now().checked_add(SETTLE_SHARE), false);
        }
        self.share = period / 2;
        self.until = Instant::now().checked_add(self.share);
        (self.came_before, self.came) = (self.came, false);
    }

    /// Whether one more may come in this round: what one in sight took is gone from it. (None at all
    /// in a round that had to bring one in sight left light rows coming in late one after another:
    /// each was the next one in sight.) One that takes more than any round has left goes alone, with a
    /// round between two of them: kept for when it is in sight, it would come in late and with others.
    /// (Also one that takes just under a round's share: at rest it was tried, and left, every round.)
    fn fits(&self, proto: u32) -> bool {
        if self.all() { return true; }
        match self.cost.get(&proto) {
            None => !self.came,
            Some(_) if !self.came && !self.came_before => true,
            Some(cost) => *cost <= self.share && self.until.is_some_and(|until| Instant::now() + *cost <= until),
        }
    }

    /// A film: whatever is near comes in, and whatever is to go goes, however long it takes.
    fn all(&self) -> bool {
        self.until.is_none()
    }

    fn took(&mut self, proto: u32, time: Duration) {
        self.cost.entry(proto).and_modify(|c| *c = (*c * 3 + time) / 4).or_insert(time);
        self.came = true;
    }

    /// Which way a list goes: to where its scroll is going, or where it last went.
    fn heads(&mut self, scroll: u32, at: f32, target: f32) -> f32 {
        let h = self.heading.entry(scroll).or_insert((at, 0.0));
        if (target - at).abs() > 0.5 {
            h.1 = (target - at).signum();
        } else if (at - h.0).abs() > 0.5 {
            h.1 = (at - h.0).signum();
        }
        h.0 = at;
        h.1
    }
}

/// How far from what a list shows (from `scroll`, `seen` long) a row that starts at `at` is, for
/// the order they come in: what the list is going away from counts twice as far.
fn row_distance(at: f32, scroll: f32, seen: f32, heads: f32) -> f32 {
    let (off, side) = if at < scroll { (scroll - at, -1.0) } else { ((at - scroll - seen).max(0.0), 1.0) };
    if heads * side < 0.0 { off * 2.0 } else { off }
}

/// Whether slot `i` is a row that is to be attached and is not, or a piece of one that is: one that
/// did not fit in the round its row came in ahead, and may be in sight since the list moved.
fn row_lacks(scene: &Scene, rt: &crate::lazy::LazyRuntime, i: usize, c: Ctx, texts: &[String]) -> bool {
    let (slot, st) = (&scene.lazy.slots[i], &rt.slots[i]);
    if st.block.is_some() || !(slot.row || st.parent.is_some_and(|p| scene.lazy.slots[p].row && rt.slots[p].block.is_some())) || !slot.when.is_true(c) {
        return false;
    }
    let choices = scene.lazy.choices(slot);
    choices.is_empty() || picked_choice(slot, choices, c, texts).is_some()
}

/// The rows attached since `before` (which slots were), and those a piece came to.
fn rows_with_new(scene: &Scene, rt: &crate::lazy::LazyRuntime, before: &[bool]) -> Vec<usize> {
    let new = (0..rt.slots.len()).filter(|&i| rt.slots[i].block.is_some() && !before.get(i).copied().unwrap_or(false));
    let mut rows: Vec<usize> = new.map(|i| row_root(rt, i)).filter(|&i| scene.lazy.slots[i].row).collect();
    rows.sort_unstable();
    rows.dedup();
    rows
}

/// The rows near the view and not attached, and the pieces those attached lack, in the order they
/// come in: those in sight, then the nearest to it. (By their place in the list, going up, the
/// farthest came first and the next one to be seen last.)
fn rows_coming(scene: &Scene, rt: &mut crate::lazy::LazyRuntime, props: &Props, facts: &Facts, texts: &[String]) -> std::collections::VecDeque<usize> {
    let c = Ctx { props, facts, seen: None };
    let mut heads: std::collections::HashMap<u32, f32> = Default::default();
    let mut rows: Vec<(bool, f32, usize)> = Vec::new();
    for i in 0..rt.slots.len() {
        if !row_lacks(scene, rt, i, c, texts) {
            continue;
        }
        let slot = &scene.lazy.slots[row_root(rt, i)];
        let seen = slot.row_in_view.as_ref().is_some_and(|e| e.is_true(c));
        let far = match (&slot.row_at, slot.row_scroll, &slot.row_seen) {
            (Some(at), Some(s), Some(view)) => {
                let p = &props[s.0 as usize];
                let heads = *heads.entry(s.0).or_insert_with(|| rt.ahead.heads(s.0, p.x, p.target));
                row_distance(at.eval(c), p.x, view.eval(c), heads)
            }
            _ => 0.0,
        };
        rows.push((!seen, far, i));
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
    rows.into_iter().map(|r| r.2).collect()
}

#[cfg(test)]
mod reload_tests {
    use super::{carry_by_name, carry_props, Ahead};
    use crate::scene::{Animated, Scene, Spring};
    use std::time::Duration;

    /// A scene with a property that a `follow` moves, its spring as written.
    fn following(spring: &str) -> Scene {
        let source = format!("scene ReloadSpring {{\n    surface {{ size: 100, 40 }}\n    fact wide = 0\n    prop chip.w = 0 ~{spring}\n    follow chip.w = wide\n    box chip {{ from: 0, 0; size: chip.w, 10 }}\n}}\n");
        let path = std::env::temp_dir().join(format!("pleamar-reload-spring-{spring}-{:?}-{}.plm", std::thread::current().id(), std::process::id()));
        std::fs::write(&path, source).unwrap();
        let read = crate::language::read_file(path.to_str().unwrap());
        std::fs::remove_file(&path).ok();
        read.unwrap().0
    }

    /// `chip.w` of `now`, read again while the one of `was` moved as `live`.
    fn reloaded(was: &Scene, now: &Scene, live: Animated) -> Animated {
        let at = |s: &Scene| s.props.iter().position(|p| p.0 == "chip.w").expect("chip.w");
        let mut all: Vec<Animated> = was.props.iter().map(|p| Animated::at(p.1, p.2)).collect();
        all[at(was)] = live;
        let named = |n: &str| now.props.iter().position(|p| p.0 == n);
        carry_props(&was.props, &all, &now.props, named, &[], |_| false)[at(now)]
    }

    #[test]
    fn a_reload_takes_the_spring_the_file_now_says() {
        let (calm, slow) = (following("calm"), following("slow"));
        let live = Animated { x: 12.0, v: 30.0, target: 80.0, spring: Spring::CALM };
        let a = reloaded(&calm, &slow, live);
        assert_eq!((a.x, a.v, a.target), (12.0, 30.0, 80.0), "it goes on where it was");
        assert!(a.spring == Spring::SLOW, "with the new spring: {:?}", a.spring);
        // One put on it while running gives way to a new one written, too.
        let a = reloaded(&calm, &slow, Animated { spring: Spring::QUICK, ..live });
        assert!(a.spring == Spring::SLOW, "{:?}", a.spring);
    }

    #[test]
    fn a_reload_with_the_same_spring_keeps_the_one_it_runs_with() {
        let (was, now) = (following("calm"), following("calm"));
        for spring in [Spring::CALM, Spring::GLIDE] {
            let a = reloaded(&was, &now, Animated { x: 12.0, v: 30.0, target: 80.0, spring });
            assert_eq!((a.x, a.v, a.target), (12.0, 30.0, 80.0));
            assert!(a.spring == spring, "{:?}", a.spring);
        }
    }

    #[test]
    fn each_place_of_a_name_ends_with_its_own_spring() {
        let was = [("p", 0.0, Spring::CALM), ("p", 0.0, Spring::CALM)];
        let now = [("p", 0.0, Spring::SLOW), ("p", 0.0, Spring::QUICK)];
        let live = [Animated { x: 3.0, v: 1.0, target: 9.0, spring: Spring::CALM }; 2];
        let got = carry_props(&was, &live, &now, |_| Some(1), &[(0, 1)], |_| false);
        assert!(got.iter().all(|a| (a.x, a.v, a.target) == (3.0, 1.0, 9.0)));
        assert!(got[0].spring == Spring::SLOW && got[1].spring == Spring::QUICK, "{:?} {:?}", got[0].spring, got[1].spring);
    }

    /// What a scene read again takes from the one before, as a map of the old names would give it.
    fn carried<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<Option<usize>> {
        let got = std::cell::RefCell::new(vec![None; new.len()]);
        let named = |n: &str| new.iter().rposition(|x| *x == n);
        let doubled: Vec<(usize, usize)> = (0..new.len()).filter_map(|k| named(new[k]).filter(|&c| c != k).map(|c| (k, c))).collect();
        carry_by_name(old.len(), |j| old[j], new.len(), |k| new[k], named, &doubled, |k, j| got.borrow_mut()[k] = Some(j), |k, c| {
            let v = got.borrow()[c];
            got.borrow_mut()[k] = v;
        });
        got.into_inner()
    }

    #[test]
    fn what_was_is_found_by_name_wherever_it_went() {
        let same = |old: &[&str], new: &[&str]| {
            let want: Vec<Option<usize>> = new.iter().map(|n| old.iter().rposition(|o| o == n)).collect();
            assert_eq!(carried(old, new), want, "{old:?} -> {new:?}");
        };
        same(&["a", "b", "c"], &["a", "b", "c"]);
        same(&["a", "b", "c"], &["x", "y", "a", "b", "c"]);
        same(&["a", "b", "c", "d"], &["b", "d"]);
        same(&["a", "b", "c", "d"], &["d", "c", "new", "b", "a"]);
        same(&["a", "b", "a"], &["a", "b"]);
        same(&["a", "b"], &["a", "b", "a"]);
        same(&[], &["a"]);
        same(&["a"], &[]);
    }

    #[test]
    fn after_a_reload_a_round_takes_one_at_least_and_ends_when_none_is_left() {
        let mut a = Ahead::default();
        let period = Duration::from_millis(16);
        a.begin(period);
        assert!(!a.settle_full(), "not after a reload: all that is in sight");
        a.settle();
        a.begin(period);
        assert!(!a.settle_full(), "the first of the round, whatever it takes");
        a.settle_came = true;
        a.settle_until = Some(std::time::Instant::now());
        assert!(a.settle_full(), "the round's share is spent");
        a.begin(period);
        assert!(a.settling, "one was left: on it goes");
        a.begin(period);
        assert!(!a.settling, "a round left none: over");
    }
}

#[cfg(test)]
mod ahead_tests {
    use super::{row_distance, Ahead};
    use std::time::Duration;

    #[test]
    fn the_next_row_to_be_seen_comes_first() {
        // Going up from 1000, 400 long: the one above before the one below, and those before the farther.
        let up: Vec<f32> = [500.0, 900.0, 1450.0].iter().map(|at| row_distance(*at, 1000.0, 400.0, -1.0)).collect();
        assert!(up[1] < up[0] && up[1] <= up[2], "{up:?}");
        assert!(row_distance(1450.0, 1000.0, 400.0, 1.0) < row_distance(940.0, 1000.0, 400.0, 1.0), "going down");
        let mut a = Ahead::default();
        assert_eq!(a.heads(1, 1000.0, 700.0), -1.0);
        assert_eq!(a.heads(1, 700.0, 700.0), -1.0, "at rest, the way it came");
    }

    #[test]
    fn a_row_ahead_comes_in_only_if_it_fits() {
        let mut a = Ahead::default();
        let period = Duration::from_secs(60);
        a.begin(period);
        assert!(a.fits(1), "of a kind not seen yet, one");
        a.took(1, Duration::from_secs(1));
        assert!(a.fits(1) && !a.fits(2), "another that fits, none that is not known");
        a.begin(Duration::ZERO);
        assert!(!a.fits(1), "nothing is left of the round");
        a.begin(period);
        a.took(3, Duration::from_secs(40));
        a.begin(period);
        assert!(a.fits(1) && !a.fits(3), "a heavy one lets a round go by");
        a.begin(period);
        assert!(a.fits(3));
        a.took(1, Duration::ZERO);
        assert!(!a.fits(3), "and comes alone");
    }
}

/// `PLEAMAR_LAZY_CHECK`: after each attach or detach, whether the stamped tail adds up (tests).
fn lazy_check() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("PLEAMAR_LAZY_CHECK").is_some())
}

#[path = "row_size.rs"]
pub(crate) mod row_size;

fn settle_made_now(scene: &Scene, props: &mut [Animated], facts: &[f32], made: &[bool]) {
    for _ in 0..4 {
        for b in &scene.behaviors {
            match b {
                Behavior::Bind { prop, to } => {
                    let v = to.eval(Ctx { props, facts, seen: None });
                    props[prop.0 as usize].set(v);
                }
                Behavior::Follow { prop, to } if made.get(prop.0 as usize).copied().unwrap_or(false) => {
                    let v = to.eval(Ctx { props, facts, seen: None });
                    props[prop.0 as usize].set(v);
                }
                Behavior::Places { places, lengths, start, at } => {
                    crate::scene::run_places(places, lengths, start, at, props, facts, |_| {});
                    for p in at.iter().filter(|p| made.get(p.0 as usize).copied().unwrap_or(false)) {
                        props[p.0 as usize].settle();
                    }
                }
                Behavior::Sort { keys, ord, pos } => crate::scene::run_sort(keys, ord, pos, props, facts, |_| {}),
                _ => {}
            }
        }
    }
}

fn double_press(last: &mut Option<(usize, Instant, (f32, f32))>, k: usize, p: (f32, f32), now: Instant) -> bool {
    let twice = last.is_some_and(|(z, t, at)| z == k && now.duration_since(t) < double_click() && (p.0 - at.0).hypot(p.1 - at.1) < 5.0);
    *last = if twice { None } else { Some((k, now, p)) };
    twice
}

#[cfg(test)]
mod double_press_tests {
    use super::double_press;
    use std::time::{Duration, Instant};

    #[test]
    fn two_presses_close_in_time_and_place_on_one_zone_are_a_double_and_a_third_starts_again() {
        let t = Instant::now();
        let ms = |n| t + Duration::from_millis(n);
        let mut last = None;
        assert!(!double_press(&mut last, 3, (10.0, 10.0), t));
        assert!(double_press(&mut last, 3, (12.0, 11.0), ms(300)), "soon after, 2 px away");
        assert!(!double_press(&mut last, 3, (12.0, 11.0), ms(400)), "a third one is the first of another pair");
        assert!(!double_press(&mut last, 3, (12.0, 11.0), ms(900)), "too late");
        assert!(!double_press(&mut last, 4, (12.0, 11.0), ms(1000)), "on another zone");
        assert!(!double_press(&mut last, 4, (30.0, 11.0), ms(1100)), "too far");
        assert!(double_press(&mut last, 4, (31.0, 12.0), ms(1300)));
    }

    /// A press on a window's own bar carries it only once the pointer has gone GTK's 8 px.
    #[test]
    fn a_window_is_carried_from_its_bar_only_once_the_pointer_moves() {
        use super::carry_starts;
        assert!(!carry_starts((100.0, 20.0), (100.0, 20.0)), "pressed and still");
        assert!(!carry_starts((100.0, 20.0), (104.0, 23.0)), "a hand that shakes a little");
        assert!(carry_starts((100.0, 20.0), (108.0, 20.0)));
        assert!(carry_starts((100.0, 20.0), (90.0, 30.0)));
    }
}

#[cfg(test)]
mod walk_motion_tests {
    use super::*;

    #[test]
    fn a_breath_of_a_pixel_is_not_a_move_but_a_swing_of_a_row_is() {
        let start = vec![Some([10.0, 20.0, 100.0, 40.0]), None];
        // A list boiling with its outline: the whole group moves ±0.7 px.
        let breath = vec![Some([10.68, 20.68, 100.68, 40.68]), None];
        assert!(!offered_moved(&start, &breath));
        assert!(!offered_moved(&start, &start));
        // A row scrolled, a panel settled: the zone moved its own height.
        let settled = vec![Some([10.0, 64.0, 100.0, 84.0]), None];
        assert!(offered_moved(&start, &settled));
        // A zone appeared or went away.
        assert!(offered_moved(&start, &vec![Some([10.0, 20.0, 100.0, 40.0]), Some([0.0, 0.0, 1.0, 1.0])]));
        assert!(offered_moved(&start, &vec![Some([10.0, 20.0, 100.0, 40.0])]));
    }
}
