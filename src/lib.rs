//! pleamar — prototype of a shell where animating does not depend on the logic.
//!
//! A library as well as a program: `pleamar::run()` is the whole program, and
//! what builds on it —a compositor that fills the scene's `windows`— hands
//! itself over before calling it (`provide_windows`).
//!
//! Three threads: this one, which the platform keeps (the windows of each
//! monitor, their scale and the mouse); the logic one, which decides; and the render one, which is the
//! only one that animates.

// What pleamar says on its standard output and error output, and nothing else, if they are gone. `println!`
// panics when its write fails, and a program started by another with its error output into a pipe —Fhinder
// opening a picture in Mirilla— had that pipe closed under it when the other one ended: the next line said
// panicked the thread saying it, with a mutex taken, and the cleanup found that mutex poisoned and aborted.
// These shadow the standard ones in every module below (they are declared before any of them).
macro_rules! println {
    () => {{ use std::io::Write as _; let _ = writeln!(std::io::stdout()); }};
    ($($t:tt)*) => {{ use std::io::Write as _; let _ = writeln!(std::io::stdout(), $($t)*); }};
}
macro_rules! eprintln {
    () => {{ use std::io::Write as _; let _ = writeln!(std::io::stderr()); }};
    ($($t:tt)*) => {{ use std::io::Write as _; let _ = writeln!(std::io::stderr(), $($t)*); }};
}
macro_rules! print {
    ($($t:tt)*) => {{ use std::io::Write as _; let _ = write!(std::io::stdout(), $($t)*); }};
}
macro_rules! eprint {
    ($($t:tt)*) => {{ use std::io::Write as _; let _ = write!(std::io::stderr(), $($t)*); }};
}

pub mod scene;
mod scenes;
mod scene_disk;
mod scene_cache;
mod clock;
mod skill;
mod shaders;
mod blur;
mod shapes;
mod soften;
mod lsp;
mod luau_types;
pub mod gpu;
mod agent;
mod alloc_report;
mod a11y;
mod hint;
#[cfg(target_os = "linux")]
pub mod dmabuf;
mod film_server;
mod layout;
pub mod lazy;
mod names;
pub mod units;
mod lens;
mod markdown;
mod language;
mod logic;
#[cfg(feature = "luau")]
mod logic_luau;
#[cfg(feature = "luau")]
mod logic_canvas;
mod permissions;
mod picture;
mod pixel;
mod stream;
mod html;
#[cfg(feature = "html")]
mod html_fonts;
#[cfg(feature = "html-js")]
mod html_js;
/// The DOM layer of `html-js` and the types it shares with the view, for the tests and the example that run it
/// without a view (tests/html-js/harness.rs). Not an API.
#[cfg(feature = "html-js")]
#[doc(hidden)]
pub mod html_js_testing {
    pub use crate::html_js::dom::{self, Bindings};
    pub use crate::html_js::{DocHandle, FaultKind, HostHooks, JsFault, LogLevel};
}
mod microphone;
mod platform;
mod laps;
mod probe;
pub mod cost;
mod report;
mod render;
pub mod terminal;

pub use platform::{host_keymap, provide_layer_hooks, provide_platform, provide_windows, set_host_keymap, LayerHooks, NestSender, Platform, PlatformWindow};
pub use gpu::{Frames, NewSheet, Sent, SoleWindow, Target, View};
/// The same wgpu the render paints with, for a platform that lends it textures.
pub use wgpu;
pub use scenes::from_file::read as read_scene;

/// How many of each a scene has: properties, instructions, rules, zones, facts, texts
/// (`examples/scene-memory.rs`, pleamar#153).
pub fn scene_counts(s: &scene::Scene) -> (usize, usize, usize, usize, usize, usize) {
    (s.props.len(), s.instrs.len(), s.rules.len(), s.zones.len(), s.facts.len(), s.texts.len())
}

/// Bytes live in Rust's heap now: only with the `alloc-report` feature (`examples/scene-bytes.rs`).
pub fn heap_live() -> Option<usize> {
    alloc_report::live()
}

/// What the live blocks take with the heap's size classes (`alloc-report`, mimalloc).
pub fn heap_usable() -> Option<usize> {
    alloc_report::usable()
}

/// Live blocks by size with what rounding adds (`alloc_report::by_size`).
pub fn heap_by_size() -> Vec<(usize, usize, usize)> {
    alloc_report::by_size()
}

/// Blocks over 1 KB: bytes asked, bytes the heap gave (`alloc-report`).
pub fn heap_big() -> Option<(usize, usize)> {
    alloc_report::big()
}

/// Gives the system back what the heap holds free (`alloc_report::collect`).
pub fn heap_collect() {
    alloc_report::collect()
}

/// The most bytes live at once since the last call (`alloc-report`), and it starts again.
pub fn heap_peak_take() -> Option<usize> {
    alloc_report::peak_take()
}

/// Lets go of each of the scene's parts in turn and says what went with it, in MB, and the
/// MB of the part's own buffer (its capacity): `examples/scene-bytes.rs`, with `alloc-report`.
pub fn scene_parts_bytes(s: &mut scene::Scene) -> Vec<(String, f64, f64)> {
    let mb = |b: usize| b as f64 / (1024.0 * 1024.0);
    let mut out = Vec::new();
    macro_rules! part {
        ($($f:ident),*) => {$(
            let buffer = vec_buffer(&s.$f);
            let a = alloc_report::live().unwrap_or(0);
            drop(std::mem::take(&mut s.$f));
            let b = alloc_report::live().unwrap_or(0);
            out.push((stringify!($f).to_string(), mb(a.saturating_sub(b)), mb(buffer)));
        )*};
    }
    trait Buffer {
        fn buffer(&self) -> usize;
    }
    impl<T> Buffer for Vec<T> {
        fn buffer(&self) -> usize {
            self.capacity() * std::mem::size_of::<T>()
        }
    }
    impl<T> Buffer for Option<T> {
        fn buffer(&self) -> usize {
            0
        }
    }
    impl Buffer for scene::Rows {
        fn buffer(&self) -> usize {
            0
        }
    }
    impl Buffer for scene::Permissions {
        fn buffer(&self) -> usize {
            0
        }
    }
    fn vec_buffer<T: Buffer>(v: &T) -> usize {
        v.buffer()
    }
    // What the render works out of it, as a window keeps it with the scene (and once more where
    // the render takes it, `render::put_prepared`).
    let a = alloc_report::live().unwrap_or(0);
    scenes::from_file::prepare(s);
    let b = alloc_report::live().unwrap_or(0);
    out.push(("prepared (+its copy put)".into(), mb(b.saturating_sub(a)), 0.0));
    let a = alloc_report::live().unwrap_or(0);
    drop(s.origin.as_mut().and_then(|o| o.prepared.take()));
    let b = alloc_report::live().unwrap_or(0);
    out.push(("prepared kept".into(), mb(a.saturating_sub(b)), 0.0));
    // How many of the expressions written inline in shapes, colours and texts' places are leaves
    // (a number, a property, a fact: a `Kid` holds them in its 8 bytes) and how many are trees
    // (a `Kid` would need a node of their own).
    {
        use scene::{Expr, Instr};
        use shapes::Shape;
        let mut n = [[0usize; 2]; 4];
        let mut count = |k: usize, e: &Expr| n[k][usize::from(!matches!(e, Expr::K(_) | Expr::P(_) | Expr::H(_) | Expr::Vel(_) | Expr::Target(_)))] += 1;
        fn shape_exprs<'a>(s: &'a Shape, out: &mut Vec<&'a scene::Kid>) {
            match s {
                Shape::Ellipse { center, radius, scale } => out.extend([&center.0, &center.1, radius, &scale.0, &scale.1]),
                Shape::Rect { center, half_size, radius } => out.extend([&center.0, &center.1, &half_size.0, &half_size.1, radius]),
                Shape::Arc { center, radius, opening, thickness } => out.extend([&center.0, &center.1, radius, opening, thickness]),
                Shape::Segment { from, to, thickness } => out.extend([&from.0, &from.1, &to.0, &to.1, thickness]),
                Shape::Rotated(s, e) | Shape::Stroke(s, e) | Shape::Stepped(s, e) => {
                    out.push(e);
                    shape_exprs(s, out)
                }
                Shape::Path { origin, .. } => out.extend([&origin.0, &origin.1]),
            }
        }
        let mut v = Vec::new();
        for i in &s.instrs {
            v.clear();
            match i {
                Instr::Solid { shape, color, .. } => {
                    shape_exprs(shape, &mut v);
                    v.iter().for_each(|e| count(0, &e.get()));
                    color.iter().for_each(|e| count(1, &e.get()));
                }
                Instr::Text { at, style, .. } => {
                    count(2, &at.0);
                    count(2, &at.1);
                    style.color.iter().for_each(|e| count(1, &e.get()));
                }
                _ => {}
            }
        }
        for z in &s.zones {
            v.clear();
            shape_exprs(&z.shape, &mut v);
            v.iter().for_each(|e| count(3, &e.get()));
        }
        for (k, name) in ["  exprs in solids' shapes", "  exprs in colours (solid, text)", "  exprs in texts' places", "  exprs in zones' shapes"].iter().enumerate() {
            out.push((format!("{name}: {} leaves, {} trees", n[k][0], n[k][1]), 0.0, 0.0));
        }
    }
    // The behaviors by kind, and the inner vectors' lengths, as the instructions below.
    {
        use scene::Behavior as B;
        let kind = |b: &B| match b {
            B::Blink { .. } => "Blink",
            B::Wave { .. } => "Wave",
            B::Follow { .. } => "Follow",
            B::Bind { .. } => "Bind",
            B::Sort { .. } => "Sort",
            B::Places { .. } => "Places",
            B::Keep { .. } => "Keep",
            B::Stick { .. } => "Stick",
            B::Advance { .. } => "Advance",
            B::Gaze { .. } => "Gaze",
        };
        let inner = |b: &B| match b {
            B::Sort { keys, ord, pos } => keys.iter().map(Vec::len).sum::<usize>() + ord.len() + pos.len(),
            B::Places { places, lengths, at, .. } => places.len() + lengths.len() + at.len(),
            B::Keep { starts, lengths, .. } => starts.len() + lengths.len(),
            _ => 0,
        };
        let all = std::mem::take(&mut s.behaviors);
        let mut by: Vec<(&'static str, Vec<B>)> = Vec::new();
        for b in all {
            let k = kind(&b);
            match by.iter_mut().find(|x| x.0 == k) {
                Some(x) => x.1.push(b),
                None => by.push((k, vec![b])),
            }
        }
        for (k, v) in by {
            let name = format!("  behavior {k} ×{} ({} inner items)", v.len(), v.iter().map(inner).sum::<usize>());
            let own = v.capacity() * std::mem::size_of::<B>();
            let a = alloc_report::live().unwrap_or(0);
            drop(v);
            let b = alloc_report::live().unwrap_or(0);
            out.push((name, mb(a.saturating_sub(b)), mb(own)));
        }
    }
    // The rules: their effects, guards and triggers.
    {
        let rules = std::mem::take(&mut s.rules);
        let effects: usize = rules.iter().map(|r| r.effects.len()).sum();
        let guards = rules.iter().filter(|r| r.guard.is_some()).count();
        let n = rules.len();
        let own = rules.capacity() * std::mem::size_of::<scene::Rule>();
        let mut effects_own = 0;
        for r in &rules {
            effects_own += r.effects.capacity() * std::mem::size_of::<scene::Effect>();
        }
        let a = alloc_report::live().unwrap_or(0);
        drop(rules);
        let b = alloc_report::live().unwrap_or(0);
        out.push((format!("  rules ×{n} with {effects} effects ({:.1} MB their buffers), {guards} guards", mb(effects_own)), mb(a.saturating_sub(b)), mb(own)));
    }
    // The instructions by kind: how many, and what letting go of each kind's took (a tree shared
    // between kinds goes with the last kind that holds it).
    {
        use scene::Instr as I;
        let kind = |i: &I| match i {
            I::Group { .. } => "Group",
            I::Shape { .. } => "Shape",
            I::Fill { .. } => "Fill",
            I::Clip(_) => "Clip",
            I::Transform(_) => "Transform",
            I::Opacity(_) => "Opacity",
            I::Particles(_) => "Particles",
            I::TextFx(_) => "TextFx",
            I::Selectable(_) => "Selectable",
            I::Effect(_) => "Effect",
            I::Fade(_) => "Fade",
            I::Solid { .. } => "Solid",
            I::Shader { .. } => "Shader",
            I::Text { .. } => "Text",
            I::Field { .. } => "Field",
            I::Image { .. } => "Image",
            I::Html(_) => "Html",
            I::Window { .. } => "Window",
            I::Terminal(_) => "Terminal",
        };
        let all = std::mem::take(&mut s.instrs);
        let buffer = all.capacity() * std::mem::size_of::<I>();
        let mut by: Vec<(&'static str, Vec<I>)> = Vec::new();
        for i in all {
            let k = kind(&i);
            match by.iter_mut().find(|b| b.0 == k) {
                Some(b) => b.1.push(i),
                None => by.push((k, vec![i])),
            }
        }
        for (k, v) in by {
            let name = format!("  instr {k} ×{}", v.len());
            let own = v.capacity() * std::mem::size_of::<I>();
            let a = alloc_report::live().unwrap_or(0);
            drop(v);
            let b = alloc_report::live().unwrap_or(0);
            out.push((name, mb(a.saturating_sub(b).saturating_sub(own)), 0.0));
        }
        out.push(("instrs (buffer as read)".into(), mb(buffer), mb(buffer)));
    }
    // The zones by field: what letting go of that field in every zone took.
    {
        macro_rules! zone_field {
            ($name:literal, $z:ident => $take:expr) => {
                let a = alloc_report::live().unwrap_or(0);
                for $z in s.zones.iter_mut() {
                    drop($take);
                }
                let b = alloc_report::live().unwrap_or(0);
                out.push((concat!("  zones.", $name).into(), mb(a.saturating_sub(b)), 0.0));
            };
        }
        zone_field!("under", z => std::mem::take(&mut z.under));
        zone_field!("label", z => z.label.take());
        zone_field!("rare", z => z.rare.take());
        zone_field!("active", z => std::mem::replace(&mut z.active, scene::Expr::K(0.0)));
        zone_field!("shape", z => std::mem::replace(&mut z.shape, shapes::Shape::Path { origin: (0.0.into(), 0.0.into()), steps: Vec::new(), closed: false, starts_on_first: false }));
    }
    part!(instrs, rules, zones, props, behaviors, facts, texts, prop_aliases, sources, live, zblocks, hints, zone_springs, nest, images, fonts, signals, layers, gestures, pose, postures, surfaces, attachments, shaders, blur_values, popups, models, types, translations, text_versions, plugins, services, spans, copy_rules, pages, twin_of, rows, origin, brought, scenes, libraries, permissions);
    out
}

/// How big the scene's own types are, in bytes (`examples/scene-memory.rs`).
pub fn scene_type_sizes() -> Vec<(&'static str, usize)> {
    use std::mem::size_of;
    vec![
        ("Instr", size_of::<scene::Instr>()),
        ("Expr", size_of::<scene::Expr>()),
        ("Content", size_of::<scene::Content>()),
        ("Zone", size_of::<scene::Zone>()),
        ("Rule", size_of::<scene::Rule>()),
        ("Effect", size_of::<scene::Effect>()),
        ("Trigger", size_of::<scene::Trigger>()),
        ("Style", size_of::<scene::Style>()),
        ("Shape", size_of::<shapes::Shape>()),
        ("Paint", size_of::<scene::Paint>()),
        ("Glass", size_of::<scene::Glass>()),
        ("Point", size_of::<scene::Point>()),
        ("Color", size_of::<scene::Color>()),
        ("Light", size_of::<scene::Light>()),
        ("Shadow", size_of::<scene::Shadow>()),
    ]
}
#[cfg(target_os = "linux")]
mod font_families;
mod fonts;
mod text;

use scene::*;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const HELP: &str = "pleamar [options]
  --scene FILE        the scene to open (.plm); it reloads itself when you save it. The test
                      benches written in Rust also work: marea, island, face, showcase, swarm
  --check FILE        reads a scene, says whether it is fine (and which installed libraries
                      it uses, from where), and exits; a unit (a library with its component) is
                      checked alone, with `--share SHARED.plm` for the names a host shares with it
  --check-html FILE   makes a live HTML document (one with scripts), lets it run, and says, with no window, what its
                      scripts did: their mistakes with the line, what it asked for and was refused (the network, a
                      file outside its folder), the cuts, the memory, its size; `--width N` (420), `--seconds S` (2),
                      `--still OUT.png` for its picture
  --html FILE         a shell written only in HTML: the page's `<meta name=\"pleamar-surface\" …>` tags say where it
                      goes (`size`, `anchor`, `level`, `reserve`, `screens: each`…), `pleamar-permissions` what it
                      asks for (`services: \"audio\"; run: \"date\"`), `pleamar-hosts` the network it may reach;
                      with `--print-scene` it writes the .plm that means, and runs nothing
  --permissions FILE  says, in plain words and without running anything, what a .plm or an HTML shell asks for
                      (⚠ on what captures the person or reaches any host)
  --lib DIR           looks for installed libraries (`import \"lib:name/file\"`) in DIR first;
                      it can be said several times, anywhere, also as --lib=DIR. Then PLEAMAR_LIB_PATH, lib/ next to the scene,
                      ~/.local/share/pleamar/lib and $XDG_DATA_DIRS/pleamar/lib
  lib vendor SCENE --to DIR   copies the installed libraries a scene uses into DIR/name/
  lib path [SCENE]    where installed libraries are looked for, in order
  --approve SCENE     shows what the plugins of a scene ask for, and asks whether to approve them
                      (with --yes after it, it does not ask). Unapproved, a plugin runs touching nothing.
                      «--plugin NAME» only that one; «--json» asks nothing and writes, as JSON, what
                      each asks for and whether it is approved (after approving them, with --yes)
  --host-only         with --check, read mount interfaces and skip mounted bodies
  --grammar           the words the language accepts, exactly as the compiler consults them
  --luau-types [SCENE] a definitions file for luau-lsp: the globals a logic is given, typed, and with
                      a scene its own facts, texts, models and events, so an editor completes them
  --js-types          the types (pleamar.d.ts) of what a live HTML document is given: pleamar.sys, run, spawn, fetch…
  --docs [TOPIC]      the documentation of this version: reference, guide, recipes, logic, measuring
  --install-skill     teaches the AI agents installed (Claude Code, Codex, OpenCode) to build with
                      pleamar: writes its skill for each. It refreshes itself when pleamar updates
  --autostart         starts what ~/.config/pleamar/autostart says (your shells), one command a
                      line, and exits: `exec-once = pleamar --autostart` on Hyprland. Lines
                      that start with `wm:` are for pleamar-wm's own session and are skipped
  --lsp               a language server on stdio: mistakes as you type, what fits here, and what
                      each word means. For any editor that speaks LSP
  --highlight EDITOR  writes the syntax file for 'vim' or 'vscode', made from the vocabulary
  --version           the version of the program and of the language it understands
  --report [SCENES]   measures the scenes running (all of them, or those named) for a while
                      —use the desktop as usual meanwhile— and writes what it saw, with the
                      machine's details, to a file to send us when something stutters.
                      «--seconds N» (30), «--out FILE»
  --say [SCENE] CMD…  says something to a running scene and exits; several commands, in order. Commands:
                      «emit event [n]», «fact name value», «text name whatever it says», «submit input what»
                      (as if typed there and Enter pressed), «focus input», «get name» (answers), «quit»
  --screen NAMES      «all», or monitors separated by commas (by default, whatever the scene asks for).
                      A repeated name gives two surfaces on the same monitor.
  --stall MS          how long the logic blocks after every decision (600)
  --naive             the logic blocks the painting thread, as in QtQuick
  --demo              opens and closes by itself, with no mouse
  --mouse SCRIPT      fake mouse: «360,90@1000 click@2500 down@… up@… wheel+@… out@4000» (ms;
                      also «wheel<@…» sideways, «pinch:1.1@…» two fingers, «mods:ctrl+shift@…» held);
                      and keys: «key:Escape@1200 keydown:Left@1500 keyup:Left@2500 type:hello@3000»
                      (`_` types a space; `type:@Chief@600` an @: the time is after the last one);
                      and events: «emit:toggle@500 emit:pick=3@900»
  --seconds N         exits by itself after N seconds
  --margin PX         top margin, instead of the scene\u{2019}s
  --no-hud            without the frame graph
  --answer-as NAME    `--say NAME …` reaches it, instead of its scene's name
  --record NAMES      prints what those properties, facts or texts are worth on every
                      frame, as «ms<tab>value…», to check an animation against its
                      contract: «--record lid,body.y --seconds 20 > log.tsv». A list's
                      scroll by its name: «--record chat.scroll,chat.content»
  --no-vsync          paint without waiting for the screen, to measure what a frame costs
  --reduced-motion    springs settle at once and gestures show their still face
  --film OUT          films the scene with no screen, on a virtual clock: each frame is a 60th of a
                      second however long it takes to paint, so the same scene and --mouse script
                      give the same frames anywhere. OUT is a folder (PNG frames) or a video
                      (.mp4 .webm .mkv .mov .gif, with ffmpeg); the keys pressed, the clicks and the
                      pointer are drawn on it. As long as --seconds says, or the script plus a second
                      (given up, ending with 1, when nobody reads what it says any more or no frame
                      comes for 30 s: PLEAMAR_FILM_PATIENCE=S)
  --fps N             frames per second of a film (60)
  --describe FILE     with --film: what the last frame holds, as `describe json` (each zone with
                      `at`, the file:line it was written in), written to FILE: a still to point at
  --no-permissions    the scene's logic has none, whatever it declares (no run, spawn or service:
                      no network either), and its terminals start nothing: to look at a scene
                      nobody approved yet
  --film-server       stays, and films what it is asked on its input (a JSON line each: scene, the
                      options after it, where what it says goes), each scene compiled once and
                      kept: many stills of a few scenes for the price of one compile each (Unix)
  --layout SCENE      (with no permissions) paints the scene a moment with no screen and says, as the last line (JSON),
                      how it is laid out: texts over each other, past their surface, hard to read,
                      a shadow or a drawing its surface cuts
Right-click closes it, if the scene does not use the right button for anything.";

struct Args {
    scene: String,
    screen: Option<String>,
    stall: u64,
    naive: bool,
    demo: bool,
    mouse: Option<String>,
    seconds: Option<f64>,
    margin: Option<i32>,
    hud: bool,
    reduced: bool,
    no_vsync: bool,
    /// Which properties, facts or texts to record on every frame.
    record: Vec<String>,
    /// The name `--say` reaches it by, instead of its scene's (a program that
    /// opens several windows of the same scene tells each apart).
    answer_as: Option<String>,
    /// `--film OUT`: filmed on a virtual clock, to a folder of PNGs or a video.
    film: Option<String>,
    /// `--layout SCENE`: filmed a moment to say how it is laid out (layout.rs).
    layout: bool,
    fps: u32,
    /// Whether `--stall` was said: a film does not stall unless asked.
    stall_said: bool,
}

fn args(given: Vec<String>) -> Args {
    let mut a = Args { scene: String::new(), screen: None, stall: 600, naive: false, demo: false, mouse: None, seconds: None, margin: None, hud: true, reduced: false, no_vsync: false, record: Vec::new(), answer_as: None, film: None, layout: false, fps: 60, stall_said: false };
    // `--lib` taken out first, wherever it is: `--check scene.plm --lib DIR` checks right away
    // and would never have seen the one after it.
    let given = match take_lib_dirs(given) {
        Ok((rest, dirs)) => {
            dirs.into_iter().for_each(language::libs::add_dir);
            rest
        }
        Err(m) => {
            eprintln!("{m}");
            std::process::exit(2)
        }
    };
    // `--share FILE` (with `--check` of a unit): the names a host would share with it (units, track G).
    let mut given = given;
    let mut share: Option<String> = None;
    let host_only = given.iter().any(|a| a == "--host-only");
    if host_only && !given.iter().any(|a| a == "--check") {
        eprintln!("--host-only requires --check");
        std::process::exit(2);
    }
    given.retain(|a| a != "--host-only");

    if let Some(k) = given.iter().position(|a| a == "--share") {
        if k + 1 >= given.len() {
            eprintln!("--share takes a shared file: `pleamar --check piece.plm --share shared.plm`");
            std::process::exit(2);
        }
        share = Some(given.remove(k + 1));
        given.remove(k);
    }
    let print_scene = given.iter().any(|a| a == "--print-scene");
    // `--html FILE --permissions`: what the page asks for, said and nothing run.
    let html_permissions = given.iter().any(|a| a == "--html") && given.iter().any(|a| a == "--permissions");
    let mut it = given.into_iter();
    while let Some(op) = it.next() {
        let mut value = || it.next().unwrap_or_else(|| { eprintln!("{HELP}"); std::process::exit(2) });
        match op.as_str() {
            "--scene" => a.scene = value(),
            // A shell that is only a page: the scene its tags mean (html_js/shell/manifest.rs).
            "--html" => {
                let file = value();
                #[cfg(feature = "html-js")]
                {
                    if print_scene {
                        std::process::exit(html_js::shell::manifest::print_scene(&file));
                    }
                    if html_permissions {
                        std::process::exit(html_js::shell::manifest::permissions_command(&file));
                    }
                    match html_js::shell::manifest::prepare(&file) {
                        Ok(scene) => a.scene = scene,
                        Err(e) => {
                            eprintln!("{e}");
                            std::process::exit(1);
                        }
                    }
                }
                #[cfg(not(feature = "html-js"))]
                {
                    let _ = (print_scene, html_permissions);
                    eprintln!("--html {file}: this build of pleamar has no scripts for documents (built without the `html-js` feature)");
                    std::process::exit(2);
                }
            }
            "--print-scene" => {}
            "--permissions" if html_permissions => {}
            "--permissions" => {
                let file = value();
                let lower = file.to_ascii_lowercase();
                if lower.ends_with(".html") || lower.ends_with(".htm") {
                    #[cfg(feature = "html-js")]
                    std::process::exit(html_js::shell::manifest::permissions_command(&file));
                    #[cfg(not(feature = "html-js"))]
                    {
                        eprintln!("--permissions {file}: this build of pleamar has no scripts for documents (built without the `html-js` feature)");
                        std::process::exit(2);
                    }
                }
                std::process::exit(match scenes::from_file::read(&file) {
                    Ok(e) => {
                        println!("{file} · {}", permissions::describe(&e.permissions));
                        for p in &e.plugins {
                            println!("plugin '{}' · {}", p.name, permissions::describe(&p.permissions));
                        }
                        0
                    }
                    Err(m) => {
                        eprintln!("{m}");
                        1
                    }
                });
            }
            // `pleamar lib vendor SCENE --to DIR`: the libraries a scene uses, copied next to it.
            "lib" => {
                let rest: Vec<String> = it.by_ref().collect();
                std::process::exit(lib_command(&rest));
            }
            "--say" => {
                // Several commands after the scene go down one connection, one line each, and
                // the scene runs them in that order: a popup's texts are in place before its emit.
                let (a1, mut rest) = (value(), it.by_ref().collect::<Vec<String>>());
                // But `--say wm watch 0 lay. free.` is one command, unquoted: a `watch`
                // keeps the connection, so nothing could come after it anyway.
                if rest.len() > 1 && rest[0] == "watch" {
                    rest = vec![rest.join(" ")];
                }
                let r = match rest.is_empty() {
                    false => platform::send(Some(&a1), &rest),
                    true => platform::send(None, std::slice::from_ref(&a1)),
                };
                std::process::exit(match r {
                    Ok(()) => 0,
                    Err(e) => {
                        eprintln!("{e}");
                        1
                    }
                });
            }
            "--report" => {
                let rest: Vec<String> = it.by_ref().collect();
                std::process::exit(report(rest, None));
            }
            // `--film-server`: films of a few scenes, each compiled once (film_server.rs).
            "--film-server" => {
                let rest: Vec<String> = it.by_ref().collect();
                std::process::exit(film_server::serve(&rest));
            }
            "--version" => {
                println!("pleamar {} · language {}.{}", env!("CARGO_PKG_VERSION"), language::VERSION.0, language::VERSION.1);
                std::process::exit(0);
            }
            "--approve" => {
                let scene = value();
                let args: Vec<String> = std::env::args().collect();
                let yes_to_all = args.iter().any(|a| a == "--yes");
                let json = args.iter().any(|a| a == "--json");
                let only = args.iter().position(|a| a == "--plugin").map(|k| args.get(k + 1).cloned().unwrap_or_else(|| {
                    eprintln!("--plugin wants the name of one of the scene's plugins");
                    std::process::exit(1)
                }));
                std::process::exit(permissions::ask(&scene, yes_to_all, only.as_deref(), json));
            }
            "--grammar" => {
                print!("{}", language::vocabulary::to_text());
                std::process::exit(0);
            }
            "--autostart" => std::process::exit(autostart()),
            "--docs" => {
                let topic = it.next().unwrap_or_default();
                std::process::exit(skill::docs(&topic));
            }
            "--install-skill" => std::process::exit(skill::install(true)),
            // The editor: mistakes while you type, and the highlighting.
            "--lsp" => {
                lsp::serve();
                std::process::exit(0);
            }
            "--highlight" => std::process::exit(lsp::highlighting(&value())),
            // The logic's editor: what its globals are (`pleamar --luau-types marea.plm > pleamar.d.luau`).
            "--luau-types" => {
                let path = it.next().filter(|p| !p.starts_with("--"));
                let scene = match path.as_deref().map(scenes::from_file::read) {
                    Some(Ok(e)) => Some(e),
                    Some(Err(m)) => {
                        eprintln!("{m}");
                        std::process::exit(1);
                    }
                    None => None,
                };
                print!("{}", luau_types::definitions(scene.as_ref()));
                std::process::exit(0);
            }
            // The page's editor: `pleamar --js-types > pleamar.d.ts`.
            "--js-types" => {
                print!("{}", include_str!("../editor/pleamar.d.ts"));
                std::process::exit(0);
            }
            // A live document made and let run with no window: what its scripts said, what was refused, its size.
            "--check-html" => {
                let file = value();
                #[cfg(feature = "html-js")]
                {
                    let rest: Vec<String> = it.by_ref().collect();
                    std::process::exit(html_js::check_cli(&file, &rest));
                }
                #[cfg(not(feature = "html-js"))]
                {
                    eprintln!("--check-html {file}: this build of pleamar has no scripts for documents (built without the `html-js` feature)");
                    std::process::exit(2);
                }
            }
            "--check" => {
                let path = value();
                units::CHECK_MOUNTS.store(!host_only, std::sync::atomic::Ordering::Relaxed);
                // A library with components is a unit: checked alone (`docs/design-units.md` §5).
                if units::is_unit_file(std::path::Path::new(&path)) {
                    // Through the units' cache: kept, and read back while it does not change.
                    std::process::exit(units::check::check_shared(&path, share.as_deref()));
                }
                if share.is_some() {
                    eprintln!("{path}: --share is for checking a unit (a library with its component), not a scene: a scene says `share \"…\"` itself");
                    std::process::exit(2);
                }
                let read = scenes::from_file::read(&path);
                // A scene just compiled is kept on disk before the process ends (`scene_cache`).
                scene_cache::flush();
                std::process::exit(match read {
                    Ok(e) => {
                        // Its logic and its plugins', read too: their mistakes with their file and line.
                        #[cfg(feature = "luau")]
                        let (errors, warnings) = logic_luau::check_logic(&e, &path);
                        #[cfg(not(feature = "luau"))]
                        let (errors, warnings): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
                        for w in &warnings {
                            eprintln!("{w}");
                        }
                        for m in &errors {
                            eprintln!("{m}");
                        }
                        // The process ends right after: a scene of thousands of
                        // properties is let go with it, not taken apart piece by piece
                        // (a tenth of Atalaya's `--check`).
                        let e = std::mem::ManuallyDrop::new(e);
                        // The installed libraries it uses, and from where: which copy won.
                        for (root, m) in language::libs::libraries_read(&scenes::from_file::files_read(&path)) {
                            println!("lib {} {} ← {}", m.name, m.version, root.display());
                        }
                        // The big lists that make their rows as they grow (`language::rows`).
                        if !e.rows.cut.is_empty() {
                            // A list inside a record once, for every record: `said.*.opts 4 of 12`.
                            let mut said: Vec<String> = Vec::new();
                            for r in &e.rows.cut {
                                let line = format!("{} {} of {}", r.asked, r.made, r.capacity);
                                if !said.contains(&line) {
                                    said.push(line);
                                }
                            }
                            println!("rows   · made at first, more as the list grows (PLEAMAR_ROWS=all makes them all): {}", said.join(", "));
                        }
                        // The pages (`include … while`) left out of the reading until they open, and those
                        // always made (inside another page, or with something of their boundary deeper in).
                        if !e.pages.is_empty() {
                            let mut out: Vec<&str> = e.pages.iter().filter(|p| p.out).map(|p| p.file.as_str()).collect();
                            let mut made: Vec<&str> = e.pages.iter().filter(|p| !p.leavable).map(|p| p.file.as_str()).collect();
                            out.dedup();
                            made.dedup();
                            if !out.is_empty() {
                                println!("pages  · made when they open, let go after their `keep` (PLEAMAR_LET_GO=rows makes them all): {}", out.join(", "));
                            }
                            if !made.is_empty() && language::rows::let_go_pages() {
                                println!("pages  · always made (inside another page, or declaring a fact, model, event or live text below its own level): {}", made.join(", "));
                            }
                        }
                        for note in &e.lazy.row_notes { println!("rows   · read as before: {note}"); }
                        // What each unit it mounts holds, by its name (`cost.rs`).
                        for line in crate::cost::check_lines(&e.lazy) {
                            println!("{line}");
                        }
                        if !e.lazy.is_empty() {
                            let proto_instrs: usize = e.lazy.protos.iter().map(|p| p.instrs.len()).sum();
                            let proto_props: usize = e.lazy.protos.iter().map(|p| p.props.len()).sum();
                            println!("lazy   · {} prototype(s) ({proto_instrs} instructions, {proto_props} properties), {} slots", e.lazy.protos.len(), e.lazy.slots.len());
                            let rows = e.lazy.slots.iter().filter(|s| s.row).count();
                            if rows > 0 {
                                let protos: std::collections::BTreeSet<u32> = e.lazy.slots.iter().filter(|s| s.row).map(|s| s.proto).collect();
                                for &id in &protos {
                                    let p = &e.lazy.protos[id as usize];
                                    let count = e.lazy.slots.iter().filter(|s| s.row && s.proto == id).count();
                                    println!("rows   · {}: {count} slots, rows as instances ({} instructions each)", p.row_model, p.instrs.len());
                                }
                                println!("lazy   · rows as instances (PLEAMAR_LAZY_ROWS): {rows} rows of {} list(s)", protos.len());
                            }
                        }
                        // The rows' branches made only where their record shows them (`language::rows`, §13).
                        let (left, all) = (e.rows.branches.iter().filter(|b| !b.made).count(), e.rows.branches.len());
                        if all > 0 {
                            let mut sites: Vec<&str> = e.rows.branches.iter().filter_map(|b| b.key.splitn(4, ':').nth(3)).collect();
                            sites.sort_unstable();
                            sites.dedup();
                            println!("rows   · {} branches made only in the rows whose record shows them (PLEAMAR_BRANCHES=off makes them all): {left} of {all} left out now", sites.len());
                        }
                        // What is not made at first (a page, a row's branch) is read once here, so that a
                        // mistake in it is said now and not when it opens.
                        let mut errors = errors;
                        if left > 0 || e.pages.iter().any(|p| p.out) {
                            let w = language::rows::everything_once(&path);
                            match language::rows::as_if(&path, w, || language::rows::reading(&path, || language::read_file(&path)).0) {
                                Ok((once, _)) => {
                                    println!("check  · read once more with every page made and each row's branch once: {} properties, {} instructions", once.props.len(), once.instrs.len());
                                    std::mem::forget(once);
                                }
                                Err(m) => {
                                    eprintln!("{m}");
                                    errors.push(m);
                                }
                            }
                        }
                        if errors.is_empty() {
                            println!("{path}: ok · {} properties, {} instructions, {} layers, {} rules, {} zones, {} gestures{}", e.props.len(), e.instrs.len(), e.layers.len(), e.rules.len(), e.zones.len(), e.gestures.len(), if warnings.is_empty() { String::new() } else { format!(" · {} warnings", warnings.len()) });
                            0
                        } else {
                            eprintln!("{}", if errors.len() == 1 { "one error".to_owned() } else { format!("{} errors", errors.len()) });
                            1
                        }
                    }
                    Err(m) => {
                        eprintln!("{m}");
                        1
                    }
                });
            }
            "--screen" => a.screen = Some(value()),
            "--stall" => {
                a.stall = value().parse().expect("--stall wants milliseconds");
                a.stall_said = true;
            }
            "--mouse" => a.mouse = Some(value()),
            "--seconds" => a.seconds = Some(value().parse::<f64>().ok().filter(|s| *s > 0.0).expect("--seconds wants a number of seconds, like 8 or 2.5")),
            "--margin" => a.margin = Some(value().parse().expect("--margin wants pixels")),
            "--naive" => a.naive = true,
            "--demo" => a.demo = true,
            "--no-hud" => a.hud = false,
            "--answer-as" => a.answer_as = Some(value()).filter(|n| !n.is_empty() && n.chars().all(|c| c.is_alphanumeric() || "-_.".contains(c))),
            "--reduced-motion" => a.reduced = true,
            "--no-vsync" => a.no_vsync = true,
            "--film" => a.film = Some(value()),
            "--describe" => crate::agent::describe_to(std::path::PathBuf::from(value())),
            "--layout" => {
                a.scene = value();
                a.layout = true;
            }
            "--no-permissions" => permissions::grant_none(),
            "--fps" => a.fps = value().parse().ok().filter(|f: &u32| (1..=240).contains(f)).expect("--fps wants frames per second, from 1 to 240"),
            "--record" => a.record = value().split(',').map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect(),
            _ => { eprintln!("{HELP}"); std::process::exit(2) }
        }
    }
    if a.scene.is_empty() {
        eprintln!("{HELP}");
        std::process::exit(2);
    }
    a
}

/// Every `--lib DIR` and `--lib=DIR` of the command line, in their order, and what is left. Up to
/// `--say` or `--report`: what follows them is another program's (a command, a report's options).
/// A `--lib` without a folder is an error, never let pass.
fn take_lib_dirs(given: Vec<String>) -> Result<(Vec<String>, Vec<String>), String> {
    let wants = "--lib wants a folder: --lib DIR or --lib=DIR";
    let (mut rest, mut dirs) = (Vec::new(), Vec::new());
    let mut it = given.into_iter();
    while let Some(w) = it.next() {
        if w == "--say" || w == "--report" {
            rest.push(w);
            rest.extend(it.by_ref());
            break;
        }
        let dir = if w == "--lib" {
            it.next().filter(|d| !d.is_empty() && !d.starts_with("--")).ok_or(wants)?
        } else if let Some(d) = w.strip_prefix("--lib=") {
            Some(d.to_owned()).filter(|d| !d.is_empty()).ok_or(wants)?
        } else {
            rest.push(w);
            continue;
        };
        dirs.push(dir);
    }
    Ok((rest, dirs))
}

/// `pleamar lib vendor SCENE --to DIR [--lib DIR…]`: copies each installed library the scene
/// resolves, whole, into `DIR/name/` —an app that carries its interface carries the library it
/// was tried with—. `pleamar lib path [SCENE]`: where libraries are looked for, in order.
fn lib_command(rest: &[String]) -> i32 {
    let usage = "pleamar lib vendor SCENE --to DIR   copies the libraries the scene uses into DIR/name/\npleamar lib path [SCENE]            where libraries are looked for, in order";
    let mut words = Vec::new();
    let mut to = None;
    let mut it = rest.iter();
    while let Some(w) = it.next() {
        match w.as_str() {
            "--to" => to = it.next().cloned(),
            _ => words.push(w.clone()),
        }
    }
    match words.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["path", scene @ ..] if scene.len() <= 1 => {
            let dir = scene.first().map_or_else(|| std::path::PathBuf::from("."), |s| std::path::Path::new(s).parent().unwrap_or(std::path::Path::new(".")).to_owned());
            for (d, from) in language::libs::search_path(&dir) {
                println!("{}{}  ({from})", d.display(), if d.is_dir() { "" } else { "  · does not exist" });
            }
            0
        }
        ["vendor", scene] => {
            let Some(to) = to else { eprintln!("{usage}"); return 2 };
            let files = match language::read_file(scene) {
                Ok((_, files)) => files,
                Err(e) => { eprintln!("{e}"); return 1 }
            };
            match language::libs::vendor(&files, std::path::Path::new(&to)) {
                Ok(done) if done.is_empty() => { println!("{scene} uses no installed library: nothing copied"); 0 }
                Ok(done) => {
                    for (name, v) in done {
                        println!("{name} {v} → {}", std::path::Path::new(&to).join(&name).display());
                    }
                    0
                }
                Err(e) => { eprintln!("{e}"); 1 }
            }
        }
        _ => { eprintln!("{usage}"); 2 }
    }
}

/// `pleamar --report`: see `report.rs`. `extra` is what a program built on
/// pleamar adds about itself (pleamar-wm: its monitors and its configuration).
pub fn report(args: Vec<String>, extra: Option<String>) -> i32 {
    report::run(args, extra)
}

/// Not starting again when the program changes on disk (see `watch_binary`):
/// for a compositor, starting again closes every window it holds. Only this
/// process; the programs it starts still reload as ever.
/// What the programs a scene's logic starts must know about the desktop the
/// scene is (pleamar-wm says where its windows connect, `WAYLAND_DISPLAY`, and
/// its X11 display): the process itself may have been started without them,
/// and a program run from the logic —a screenshot, an app from a launcher—
/// would look for another desktop, or none. `None` removes the variable.
pub fn set_child_env(name: &str, value: Option<&str>) {
    let mut vars = CHILD_ENV.lock().unwrap();
    vars.retain(|(n, _)| n != name);
    vars.push((name.to_owned(), value.map(str::to_owned)));
}

static CHILD_ENV: std::sync::Mutex<Vec<(String, Option<String>)>> = std::sync::Mutex::new(Vec::new());

/// Gives a program what `set_child_env` said (before its own variables, which win).
pub(crate) fn child_env(command: &mut std::process::Command) {
    for (name, value) in CHILD_ENV.lock().unwrap().iter() {
        match value {
            Some(v) => {
                command.env(name, v);
            }
            None => {
                command.env_remove(name);
            }
        }
    }
}

/// MangoHud, the meter people play games with, is a Vulkan layer: with `MANGOHUD=1` in the
/// session's environment it gets into every program that paints with Vulkan, each scene
/// included, and keeps a thread that reads the card even where it draws nothing: 1.9 % of a
/// core per scene at rest, on NVIDIA (#201). So pleamar takes the
/// variable off itself, and gives it back to the programs it starts: a game opened from a
/// launcher has its meter as ever. `PLEAMAR_MANGOHUD=1` leaves it on pleamar too.
///
/// To be called before anything starts a thread. A program built on pleamar that starts
/// others by itself has to give it back there (`set_child_env` only reaches the logic's).
pub fn without_mangohud() {
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("PLEAMAR_MANGOHUD").is_some_and(|v| v == "1") {
            return;
        }
        let Ok(said) = std::env::var("MANGOHUD") else { return };
        // SAFETY: called before any other thread exists.
        unsafe { std::env::remove_var("MANGOHUD") };
        set_child_env("MANGOHUD", Some(&said));
    }
}

/// This same program started again (`watch_binary`) finds `MANGOHUD` as this one did, to give
/// it in turn to what it starts. Only that variable: the rest of `CHILD_ENV` is for programs
/// inside the desktop this one is, not for itself.
#[cfg(unix)]
pub(crate) fn mangohud_back(command: &mut std::process::Command) {
    for (name, value) in CHILD_ENV.lock().unwrap().iter() {
        if let ("MANGOHUD", Some(v)) = (name.as_str(), value) {
            command.env(name, v);
        }
    }
}

pub fn stay_on_update() {
    scenes::STAY_ON_UPDATE.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// The program: reads the command line and runs what it asks for.
pub fn run() {
    // Before anything starts a thread: an arena is made the first time a thread allocates.
    malloc_arenas();
    run_with(std::env::args().skip(1).collect());
}

/// How many arenas glibc's malloc keeps when nobody says (#153): see `malloc_arenas`. 0, as glibc
/// would have it: one arena, measured on Vitreus with a real card, kept the same memory and cost more CPU.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const MALLOC_ARENAS: i32 = 0;

/// glibc's malloc gives each thread that allocates an arena of its own, up to eight per core, and
/// what one frees is kept there for that thread. A small menu that opened 17 pages and was reloaded
/// three times went from 110 to 151 MB, and to 130 with one arena (#153, measured filming on an
/// Intel UHD 620). `PLEAMAR_MALLOC_ARENAS=n` says how many (`0`: as glibc would have it, which is
/// what pleamar does when nobody says: see `MALLOC_ARENAS`); without it, `MALLOC_ARENA_MAX` or
/// `GLIBC_TUNABLES=glibc.malloc.arena_max=…`, if the person set either, are left as they are.
/// Elsewhere (another libc, another system), nothing.
fn malloc_arenas() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        let n = match std::env::var("PLEAMAR_MALLOC_ARENAS") {
            Ok(v) => match v.trim().parse::<i32>() {
                Ok(n) if n >= 0 => n,
                _ => {
                    eprintln!("pleamar · PLEAMAR_MALLOC_ARENAS={v} is not a number of arenas (0 leaves malloc as it is): left as it is");
                    0
                }
            },
            Err(_) => {
                let said = std::env::var_os("MALLOC_ARENA_MAX").is_some_and(|v| !v.is_empty())
                    || std::env::var("GLIBC_TUNABLES").is_ok_and(|t| t.contains("glibc.malloc.arena_max"));
                if said { 0 } else { MALLOC_ARENAS }
            }
        };
        if n > 0 {
            // SAFETY: no other thread exists yet, and `mallopt` only sets one of malloc's parameters.
            unsafe { libc::mallopt(libc::M_ARENA_MAX, n) };
        }
    }
}

/// Whether this Windows is Wine, which says so with a function of its own in `ntdll`.
#[cfg(windows)]
fn under_wine() -> bool {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
    // SAFETY: ntdll is in every process, and both calls only look a name up.
    unsafe {
        let ntdll = GetModuleHandleA(c"ntdll.dll".as_ptr().cast());
        !ntdll.is_null() && GetProcAddress(ntdll, c"wine_get_version".as_ptr().cast()).is_some()
    }
}

/// The same, with the options given instead of the command line's.
/// What the scene's surfaces are drawn with: Vulkan (Metal, DirectX 12) where there
/// is a driver for it; where there is none —a card without a Vulkan driver, a
/// system without its loader— OpenGL, through EGL, rather than nothing at all
/// (issue 119). `PLEAMAR_BACKEND=gl` asks for OpenGL, `PLEAMAR_BACKEND=vulkan` never.
fn graphics_instance(flags: wgpu::InstanceFlags) -> wgpu::Instance {
    let made = |backends: wgpu::Backends| {
        let mut d = wgpu::InstanceDescriptor { backends, flags, ..wgpu::InstanceDescriptor::new_without_display_handle() };
        // OpenGL paints on Wayland surfaces only through a display made from the session's connection.
        if backends == wgpu::Backends::GL {
            if let Some(display) = platform::session_display() {
                d = d.with_display_handle(display);
            }
        }
        wgpu::Instance::new(d)
    };
    let backend = std::env::var("PLEAMAR_BACKEND").unwrap_or_default();
    if backend == "gl" {
        println!("render · OpenGL, as PLEAMAR_BACKEND asks");
        return made(wgpu::Backends::GL);
    }
    // Off Linux wgpu's own `WGPU_BACKEND` (dx12, vulkan, metal, gl) says which, and on Windows
    // DirectX 12 goes first, the system's own: Vulkan only where no card has it, or where
    // `PLEAMAR_BACKEND=vulkan` asks. Under Wine too: its shader compiler for DirectX 12
    // cannot build pleamar's effects (arrays of textures, shader model 5.1), and the
    // render fell on its first frame. (On Linux the choice stays as it was: Vulkan, then OpenGL.)
    #[cfg(not(target_os = "linux"))]
    if let Some(asked) = wgpu::Backends::from_env() {
        println!("render · {asked:?}, as WGPU_BACKEND asks");
        return made(asked);
    }
    #[cfg(windows)]
    if backend != "vulkan" && !under_wine() {
        let dx12 = made(wgpu::Backends::DX12);
        if !pollster::block_on(dx12.enumerate_adapters(wgpu::Backends::DX12)).is_empty() {
            return dx12;
        }
        println!("render · no card answers on DirectX 12: Vulkan");
    }
    #[cfg(windows)]
    if backend == "vulkan" {
        return made(wgpu::Backends::VULKAN);
    }
    let primary = made(wgpu::Backends::PRIMARY);
    if backend == "vulkan" || !pollster::block_on(primary.enumerate_adapters(wgpu::Backends::PRIMARY)).is_empty() {
        return primary;
    }
    let gl = made(wgpu::Backends::GL);
    if pollster::block_on(gl.enumerate_adapters(wgpu::Backends::GL)).is_empty() {
        println!("render · no graphics driver answers, neither Vulkan nor OpenGL: install your card's Vulkan driver and the Vulkan loader (vulkan-icd-loader)");
        return primary;
    }
    println!("render · no Vulkan driver answers: OpenGL, through EGL (your card's Vulkan driver and the Vulkan loader, vulkan-icd-loader, would be faster)");
    gl
}

pub fn run_with(options: Vec<String>) {
    let start_time = std::time::Instant::now();
    let mut a = args(options);
    // `--layout`: a film of a moment, to a folder of its own, and the report at the end.
    if a.layout {
        // A scene nobody approved yet (an agent's draft): painted with no permissions at all.
        permissions::grant_none();
        a.film = Some(layout::start());
        a.fps = 10;
        a.seconds = a.seconds.or(Some(1.0));
        a.mouse = None;
    }
    // No terminal to be stopped on, for the programs it starts.
    platform::leave_terminal();
    // The agents' skill, written again if this pleamar is not the one it speaks of. Not by a
    // film (a rehearsal: an agent filming with its real HOME found its skills rewritten), nor
    // with `PLEAMAR_NO_SKILL_REFRESH=1`. (`--check` and the other one-shot commands never get here.)
    if a.film.is_none() && std::env::var_os("PLEAMAR_NO_SKILL_REFRESH").is_none_or(|v| v.is_empty() || v == "0") {
        skill::refresh_quietly();
    }
    // What tells this program's compiled scenes on disk apart, worked out meanwhile (`scene_cache`).
    scene_cache::warm_up();
    let blocked = Arc::new(AtomicBool::new(false));
    let (to_render, from_render) = channel();
    terminal::set_waker(to_render.clone());
    stream::set_waker(to_render.clone());
    let _ = QUIT_TX.set(std::sync::Mutex::new(to_render.clone()));
    // The thumbnails service's frames on the card, summed by the render.
    #[cfg(target_os = "linux")]
    {
        let tx = std::sync::Mutex::new(to_render.clone());
        platform::thumbnail_on_check(Box::new(move || {
            let _ = tx.lock().unwrap().send(scene::ToRender::Thumbnails);
        }));
    }
    let (to_logic, from_logic) = channel();
    // The card is made from here on, while the scene is read and its first surface asked for
    // (`gpu::Early`). Without wgpu's checks: in a bar that repaints 60 times a second, what is
    // saved per frame shows in the power draw. To debug, `PLEAMAR_VALIDATE=1`.
    let mut flags = wgpu::InstanceFlags::empty();
    if std::env::var_os("PLEAMAR_VALIDATE").is_some() {
        flags = wgpu::InstanceFlags::VALIDATION | wgpu::InstanceFlags::DEBUG;
    }
    let early = gpu::Early::start(start_time, move || graphics_instance(flags));
    let mut script: Box<dyn logic::Script> = match a.scene.as_str() {
        "marea" => Box::<scenes::marea::Marea>::default(),
        "island" => Box::<scenes::island::Island>::default(),
        "face" => Box::<scenes::face::Face>::default(),
        "showcase" => Box::<scenes::showcase::Showcase>::default(),
        "swarm" => Box::<scenes::swarm::Swarm>::default(),
        path if std::path::Path::new(path).is_file() => scenes::from_file::script_for(path, to_render.clone(), to_logic.clone(), blocked.clone()),
        other => {
            eprintln!("I don't know the scene '{other}', and it is not a file\n{HELP}");
            leave(2)
        }
    };
    // The scene says which surface it wants; the command line can overrule
    // it.
    let mut scene = script.scene();
    if let Some(p) = &a.screen {
        let which: Vec<String> = p.split(',').map(str::to_owned).collect();
        let per_monitor = matches!(scene.surface().screens, Screens::Number(_));
        // A surface per monitor (`screens: each`) gets the list handed out: the
        // first copy to the first name, and so on. It is how two monitors are rehearsed.
        for s in &mut scene.surfaces {
            if let Screens::Number(k) = s.screens {
                s.screens = match which.get(k) {
                    _ if p == "all" => Screens::Number(k),
                    Some(name) => Screens::Named(vec![name.clone()]),
                    // More copies than monitors asked for: that one does not appear.
                    None => Screens::Named(Vec::new()),
                };
            }
        }
        // The main one, unless it is already one of the per-monitor copies: that one has already been handed out.
        if !per_monitor || p == "all" {
            scene.surface_mut().screens = if p == "all" { Screens::All } else { Screens::Named(which) };
        }
    }
    if let Some(m) = a.margin {
        scene.surface_mut().margin[0] = m;
    }

    // The text and image workshop. The first thing it does is read the system's
    // fonts, which is the slowest part of the startup: let it get going.
    let letters = text::Texts::open(to_render.clone());
    let instance = early.instance();
    early.wants(gpu::Wants::of(&scene));
    // A copy for a list of monitors (#150) starts on none: the render says where, once it knows
    // which monitor is which, and it never shows a moment where the list does not name it.
    let wanted: Vec<_> = scene.surfaces.iter().map(|s| match s.on_list {
        Some(_) => scene::Surface { screens: scene::Screens::Named(Vec::new()), ..s.clone() },
        None => s.clone(),
    }).collect();
    // Filmed: no screen, the clock virtual, no waiting for anything.
    if let Some(out) = &a.film {
        if let Err(e) = platform::film::start(out, a.fps, a.mouse.as_deref(), a.seconds) {
            eprintln!("film   · {e}");
            leave(2);
        }
        a.no_vsync = true;
        a.hud = false;
        if !a.stall_said {
            a.stall = 0;
        }
        platform::provide_platform(Box::new(platform::film::FilmPlatform));
    }

    println!(
        "pleamar · {} mode · the logic blocks {} ms after every decision",
        if a.naive { "NAIVE (single thread)" } else { "decoupled (independent render)" },
        a.stall
    );
    // The scenes it brings in (G22): each also answers `--say` by its own name.
    let brought = scene.brought.clone();
    // What the render would work out when it arrives (who reads what), worked out here.
    scenes::from_file::prepare(&mut scene);
    scene::SCENES_SENT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let _ = to_render.send(ToRender::Scene(scene));
    crate::platform::watch_cursor(to_render.clone());
    // Reduced motion and the colour scheme, as the system says them, unless
    // `--reduced-motion` already decided the first (PLEAMAR_NO_PORTAL: neither).
    if std::env::var_os("PLEAMAR_NO_PORTAL").is_none() {
        crate::platform::watch_appearance(to_render.clone());
    }
    if std::path::Path::new(&a.scene).is_file() {
        scenes::from_file::watch(a.scene.clone(), to_render.clone(), to_logic.clone());
    }
    let to_logic_for_commands = to_logic.clone();
    let render = {
        let blocked = blocked.clone();
        let op = render::Options { hud: a.hud, naive: a.naive, reduced_motion: a.reduced, no_vsync: a.no_vsync, trace: a.record.clone(), start_time, to_self: to_render.clone(), early: Some(early) };
        let instance = instance.clone();
        std::thread::Builder::new()
            .name("render".into())
            .spawn(move || {
                // A render that panics leaves nothing on screen that moves, while the
                // rest goes on: a lock screen stayed locked over a frozen picture
                // (wgpu panicked when the card stalled on a monitor's wake). Better
                // to end the whole process, so whatever keeps it running starts it
                // again; the panic has already said why.
                let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| render::run(instance, from_render, letters, to_logic, blocked, op)));
                if run.is_err() {
                    eprintln!("render · it panicked: leaving, so that it can be started again");
                    leave(70);
                }
                RENDER_DONE.store(true, std::sync::atomic::Ordering::SeqCst);
            })
            .unwrap()
    };
    {
        let op = logic::Options { block_for: Duration::from_millis(a.stall), demo: a.demo, naive: a.naive, echo: a.mouse.is_some() };
        let tx = to_render.clone();
        std::thread::Builder::new()
            .name("logic".into())
            .spawn(move || logic::run(script, from_logic, tx, blocked, op))
            .unwrap();
    }

    // What is said from outside —`pleamar --say "emit toggle"`, which is what
    // a global compositor shortcut runs— comes in as if the logic had said it.
    {
        let name = a.answer_as.clone().unwrap_or_else(|| std::path::Path::new(&a.scene).file_stem().map_or(a.scene.clone(), |n| n.to_string_lossy().into_owned()));
        // What the scene's live documents reach the system as (`pleamar.sys`): the same owner its logic has.
        #[cfg(feature = "html-js")]
        html_js::shell::set_owner(&name);
        // The same orders, for the scene and for each one it brings in (G22), which answers
        // to its own file's name and hears them said to its names: `--say bar emit rang`.
        let commands = |me: String, prefix: String| -> platform::Commands {
        let tx = Mutex::new((to_render.clone(), to_logic_for_commands.clone()));
        std::sync::Arc::new(move |line: String, out: &mut dyn FnMut(&str) -> bool| {
            let line = under(&prefix, &line);
            // Copies, and the lock let go at once: a `wait` that lasts does not hold up the others.
            let (tx, to_logic) = {
                let guard = tx.lock().unwrap();
                (guard.0.clone(), guard.1.clone())
            };
            let (tx, to_logic) = (&tx, &to_logic);
            let mut p = line.trim().splitn(3, ' ');
            let (what, who, rest) = (p.next().unwrap_or(""), p.next().unwrap_or(""), p.next().unwrap_or(""));
            let after = line.trim().split_once(' ').map_or("", |x| x.1);
            // Who it is: what a window manager asks to know which window is which scene.
            if what == "hello" {
                return Some(format!("pleamar {} · scene {me} · pid {} · language {}.{}", env!("CARGO_PKG_VERSION"), std::process::id(), language::VERSION.0, language::VERSION.1));
            }
            // `wait saving == false 3s`: answered as soon as it holds, or when it is late.
            if what == "wait" {
                let (question, answer) = std::sync::mpsc::channel();
                let _ = tx.send(ToRender::Wait(after.to_owned(), question));
                return Some(answer.recv_timeout(std::time::Duration::from_secs(62)).unwrap_or_else(|_| "? the render does not answer\n".into()));
            }
            // `watch 0 lay. free.`: the facts and texts whose names start so, a line
            // (`fact lay.0 3`) each time one changes, for a program; `0`, until it
            // stops reading. Nothing is written when nothing changes, so every
            // second it is asked whether anyone is still there.
            if let Some(asked) = (what == "watch").then(|| crate::agent::follow_asked(after)).flatten() {
                let (secs, now, starts) = match asked {
                    Ok(a) => a,
                    Err(m) => return Some(format!("? {m}")),
                };
                let (lines, heard) = std::sync::mpsc::sync_channel(crate::agent::FOLLOW_ROOM);
                let reader = std::sync::Arc::new(());
                let until = secs.map(|s| std::time::Instant::now() + s);
                let _ = tx.send(ToRender::Follow(Box::new(crate::agent::Follow::new(starts, until, lines, reader.clone(), now))));
                loop {
                    match heard.recv_timeout(std::time::Duration::from_secs(1)) {
                        Ok(l) if out(&l) => {}
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) if out("") => {}
                        // Whoever read went away, or the render let it go: its time was up.
                        _ => break,
                    }
                }
                drop(reader);
                return None;
            }
            // `watch [10s]`: a line for each thing that happens, for that long (ten seconds if unsaid).
            if what == "watch" {
                let secs = after.trim().trim_end_matches('s').parse::<f32>().ok().filter(|s| *s > 0.0 && *s <= 3600.0).unwrap_or(10.0);
                let (lines, heard) = std::sync::mpsc::channel();
                let until = std::time::Instant::now() + std::time::Duration::from_secs_f32(secs);
                let _ = tx.send(ToRender::Watch(lines, until));
                while let Ok(l) = heard.recv_timeout(until.saturating_duration_since(std::time::Instant::now()) + std::time::Duration::from_millis(200)) {
                    if !out(&l) {
                        break;
                    }
                }
                return None;
            }
            // `pleamar --report`: measuring starts, and later its report is asked for.
            if what == "probe" {
                if who == "report" {
                    let (question, answer) = std::sync::mpsc::channel();
                    let _ = tx.send(ToRender::Probe(Some(question)));
                    return Some(answer.recv_timeout(std::time::Duration::from_secs(3)).unwrap_or_else(|_| "? the render does not answer".into()));
                }
                let _ = tx.send(ToRender::Probe(None));
                return Some("measuring\n".into());
            }
            // `cost [3s] [json] [stop]`: what each unit the scene mounts costs it (`cost.rs`). With a
            // time, measured for that long here and said; without, started, or said since it started.
            if what == "cost" {
                let (json, stop, secs) = match crate::cost::read_command(after) {
                    Ok(c) => c,
                    Err(m) => return Some(format!("? {m}\n")),
                };
                if let Some(d) = secs {
                    let _ = tx.send(ToRender::Cost(crate::cost::Ask::Start));
                    std::thread::sleep(d);
                }
                let (question, answer) = std::sync::mpsc::channel();
                let _ = tx.send(ToRender::Cost(crate::cost::Ask::Say { json, stop: stop || secs.is_some(), to: question }));
                return Some(answer.recv_timeout(std::time::Duration::from_secs(3)).unwrap_or_else(|_| "? the render does not answer\n".into()));
            }
            // `describe`: what there is to read and touch, by name. `describe json`, as data.
            if what == "describe" {
                let (question, answer) = std::sync::mpsc::channel();
                let _ = tx.send(ToRender::Describe(who == "json", question));
                return Some(answer.recv_timeout(std::time::Duration::from_secs(2)).unwrap_or_else(|_| "? the render does not answer".into()));
            }
            // `press save`, `type query words`…: by name, as a hand would. It answers with what happened.
            if let Some(act) = crate::agent::Act::parse(what, after) {
                return Some(match act {
                    Err(m) => format!("? {m}\n"),
                    Ok(act) => {
                        let (question, answer) = std::sync::mpsc::channel();
                        let _ = tx.send(ToRender::Act(act, question));
                        answer.recv_timeout(std::time::Duration::from_secs(8)).unwrap_or_else(|_| "? the render does not answer\n".into())
                    }
                });
            }
            if what == "get" {
                let (question, answer) = std::sync::mpsc::channel();
                let _ = tx.send(ToRender::Query(scene::intern(who), question));
                return Some(answer.recv_timeout(std::time::Duration::from_secs(1)).unwrap_or_else(|_| "? the render does not answer".into()));
            }
            let _ = match what {
                // To the logic at once, in its place among the texts said before and after it, if the
                // logic hears it; the render only runs the scene's rules. Through the render alone it
                // reached the logic after the next texts: each `x` read the text of a later call (#159).
                "emit" => {
                    let (name, payload) = (scene::intern(who), rest.parse().ok());
                    match scene::LOGIC_HEARS.lock().unwrap().contains(&name) {
                        true => {
                            let _ = to_logic.send(Event::Signal(name, payload));
                            tx.send(ToRender::ExternalSignalTold(name, payload))
                        }
                        false => tx.send(ToRender::ExternalSignal(name, payload)),
                    }
                }
                // What is set from outside, the logic has to know: it did not set it itself.
                // What is written is understood according to what that fact is: `true`, `critical`, `3`.
                // To the logic at once as well, as `emit` and `text` go: through the render alone a
                // `fact x 1` followed by `emit go` in one order reached the logic after the `emit`.
                // What it is worth is read here, as the render would; a fact this scene does not have,
                // or words it cannot be, go to the render, which says so.
                "fact" => {
                    let name = scene::intern(who);
                    let worth = scene::SAID_FACTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().find(|(n, _)| *n == name).and_then(|(_, kind)| said_fact(kind.as_ref(), rest));
                    match worth {
                        Some(v) => {
                            let _ = to_logic.send(Event::Fact(name, v));
                            tx.send(ToRender::ExternalFactTold(name, v))
                        }
                        None => tx.send(ToRender::ExternalFact(name, rest.to_owned())),
                    }
                }
                "text" => {
                    let _ = to_logic.send(Event::Text(scene::intern(who), rest.to_owned()));
                    tx.send(ToRender::Text(scene::intern(who), rest.to_owned()))
                }
                "focus" => tx.send(ToRender::FocusField(Some(scene::intern(who)))),
                // As if it had been typed into that field and Enter pressed: the
                // logic hears the text and then the submit, in that order.
                "submit" => {
                    let _ = to_logic.send(Event::Text(scene::intern(who), rest.to_owned()));
                    let _ = to_logic.send(Event::Submit(scene::intern(who), rest.to_owned()));
                    tx.send(ToRender::Text(scene::intern(who), rest.to_owned()))
                }
                // Through the render, as `--seconds` does: leaving while it still
                // works with the card crashed the process on its way out.
                "quit" => quit_after_render(tx),
                _ => {
                    eprintln!("orders · I don't understand '{line}'");
                    return Some(format!("? I don't understand '{}': emit, fact, text, submit, focus, get, describe, press, hold, drag, wheel, type, key, wait, watch, hello, probe, cost, quit", line.trim()));
                }
            };
            None
        })
        };
        platform::listen_for_commands(&name, commands(name.clone(), String::new()));
        for (piece, said) in &brought {
            platform::listen_for_commands(said, commands(said.clone(), format!("{piece}.")));
        }
    }
    if let Some(steps) = a.mouse.clone().filter(|_| a.film.is_none()) {
        // To rehearse the zones without taking the mouse away from anyone.
        let tx = to_render.clone();
        std::thread::spawn(move || {
            let start = std::time::Instant::now();
            for step in steps.split_whitespace() {
                let (what, when) = step.rsplit_once('@').expect("--mouse: @ms is missing");
                let when = Duration::from_millis(when.parse().expect("--mouse: ms"));
                std::thread::sleep(when.saturating_sub(start.elapsed()));
                // Each step is announced, to know what whatever comes after is responding to.
                println!("mouse  · {what}");
                for m in mouse_step(what) {
                    let _ = tx.send(m);
                }
            }
        });
    }
    if let Some(s) = a.seconds.filter(|_| a.film.is_none()) {
        let tx = to_render.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs_f64(s));
            // Quitting goes through the render so that it closes its last measurement cycle.
            quit_after_render(&tx);
        });
    }
    #[cfg(unix)]
    quit_on_signals(to_render.clone());

    // From here on this thread belongs to the platform: it puts up the windows and attends
    // to the system until someone closes.
    let extra_height = if a.hud { gpu::HUD_HEIGHT as u32 } else { 0 };
    match platform::provided_platform() {
        Some(p) => p.run(wanted, extra_height, instance, to_render.clone()),
        None => platform::run_event_loop(wanted, extra_height, instance, to_render.clone()),
    }
    let _ = to_render.send(ToRender::Quit);
    let _ = render.join();
    quit();
}

/// What is said to a scene brought in (G22) is said to its names: `--say bar emit rang`
/// is `emit Bar.rang` for the scene that brought it in as Bar. The orders that name
/// something take the name; the others (`wait`, `watch`, `describe`…) are the scene's as they are.
/// What `--say fact name words` makes the fact worth, as the render reads it (`ToRender::ExternalFact`):
/// by its kind first (`critical`, `true`), else as a number, else `true` / `false`.
fn said_fact(kind: Option<&scene::FactType>, written: &str) -> Option<f32> {
    kind.and_then(|t| t.from_text(written)).or_else(|| written.parse().ok()).or(match written {
        "true" => Some(1.0),
        "false" => Some(0.0),
        _ => None,
    })
}

fn under(prefix: &str, line: &str) -> String {
    let t = line.trim();
    if prefix.is_empty() {
        return t.to_owned();
    }
    let mut p = t.splitn(3, ' ');
    let (what, who, rest) = (p.next().unwrap_or(""), p.next().filter(|w| !w.is_empty()), p.next());
    match (what, who) {
        ("emit" | "fact" | "text" | "submit" | "focus" | "get" | "press" | "hold" | "drag" | "wheel" | "type", Some(w)) => match rest {
            Some(r) => format!("{what} {prefix}{w} {r}"),
            None => format!("{what} {prefix}{w}"),
        },
        _ => t.to_owned(),
    }
}

/// A script's key, as a keyboard sends it: its name, the letters it writes when it writes
/// any (`space`, `at`, or one character), and the modifiers held with it.
fn key_named(spec: &str) -> (String, Option<String>, Mods) {
    let mut m = Mods::default();
    let mut name = spec;
    for (prefix, sets) in [("Ctrl+", 0), ("Alt+", 1), ("Shift+", 2), ("Super+", 3)] {
        if let Some(rest) = name.strip_prefix(prefix) {
            name = rest;
            match sets {
                0 => m.ctrl = true,
                1 => m.alt = true,
                2 => m.shift = true,
                _ => m.logo = true,
            }
        }
    }
    // A key that writes a letter writes it, as a keyboard's does: `key:space`, `key:at`, `key:a`.
    let typed = match name {
        "space" => Some(" ".to_owned()),
        "at" => Some("@".to_owned()),
        one if one.chars().count() == 1 => Some(one.to_owned()),
        _ => None,
    }
    .filter(|_| !m.ctrl && !m.alt && !m.logo);
    (name.to_owned(), typed, m)
}

/// One step of a `--mouse` script (what goes before the `@`): what the render
/// is told for it, in order. Also the film's (`--film`), on its virtual clock.
pub(crate) fn mouse_step(what: &str) -> Vec<ToRender> {
    match what {
        // A whole click: down and up.
        "click" => vec![ToRender::Button(0, true), ToRender::Button(0, false)],
        "down" => vec![ToRender::Button(0, true)],
        "up" => vec![ToRender::Button(0, false)],
        "right" => vec![ToRender::Button(1, true), ToRender::Button(1, false)],
        // `key:Escape`, `key:Ctrl+a`: down and up.
        t if t.starts_with("key:") => {
            let (name, typed, m) = key_named(&t[4..]);
            vec![ToRender::Key(name.clone(), typed, m, 0), ToRender::KeyReleased(name, 0)]
        }
        // `keydown:Left`, `keyup:Left`: a key held, and let go later. A held letter writes
        // what it says, as a keyboard's does: a walking listens to its letters, not to taps.
        t if t.starts_with("keydown:") => {
            let (name, typed, m) = key_named(&t[8..]);
            vec![ToRender::Key(name, typed, m, 0)]
        }
        t if t.starts_with("keyup:") => {
            let (name, _, _) = key_named(&t[6..]);
            vec![ToRender::KeyReleased(name, 0)]
        }
        // `type:hello`: letter by letter, like a keyboard. A `_` is a space; an `@` is
        // itself (the time goes after the last one: `type:@Chief@600`).
        t if t.starts_with("type:") => t[5..]
            .chars()
            .flat_map(|ch| {
                let ch = if ch == '_' { ' ' } else { ch };
                [ToRender::Key(ch.to_string(), Some(ch.to_string()), Mods::default(), 0), ToRender::KeyReleased(ch.to_string(), 0)]
            })
            .collect(),
        // `code:30`: a key by its evdev code, pressed and released, as
        // a real keyboard would —what reaches a window of `windows`—.
        t if t.starts_with("code:") => match t[5..].parse::<u32>() {
            Ok(code) => vec![ToRender::Key(format!("{code:#x}"), None, Mods::default(), code), ToRender::KeyReleased(format!("{code:#x}"), code)],
            Err(_) => Vec::new(),
        },
        // `emit:toggle`, `emit:pick=3`: an event, as `--say … emit` sends it.
        t if t.starts_with("emit:") => {
            let (name, n) = t[5..].split_once('=').map_or((&t[5..], None), |(e, n)| (e, n.parse().ok()));
            vec![ToRender::ExternalSignal(scene::intern(name), n)]
        }
        "focus+" => vec![ToRender::KeyboardFocus(true)],
        "focus-" => vec![ToRender::KeyboardFocus(false)],
        t if t.starts_with("drop:") => vec![ToRender::Dropped("text/plain".into(), t[5..].to_owned())],
        "wheel+" => vec![ToRender::Wheel(1.0)],
        "wheel-" => vec![ToRender::Wheel(-1.0)],
        // Sideways: `wheel<` a notch to the left, `wheel>` to the right.
        "wheel<" => vec![ToRender::WheelX(1.0)],
        "wheel>" => vec![ToRender::WheelX(-1.0)],
        // `pinch:1.1`: two fingers opening a tenth; `pinch:0.9`, closing.
        t if t.starts_with("pinch:") => t[6..].parse::<f32>().map_or_else(|_| Vec::new(), |by| vec![ToRender::Pinch(by)]),
        // `mods:ctrl+shift`: those held from now on; `mods:`, none.
        t if t.starts_with("mods:") => {
            let has = |m: &str| t[5..].split('+').any(|x| x.eq_ignore_ascii_case(m));
            vec![ToRender::Mods(Mods { ctrl: has("ctrl"), alt: has("alt"), shift: has("shift"), logo: has("super") })]
        }
        "out" => vec![ToRender::Pointer(None)],
        xy => {
            let (x, y) = xy.split_once(',').expect("--mouse: x,y");
            vec![ToRender::Pointer(Some((x.parse().unwrap(), y.parse().unwrap())))]
        }
    }
}

static QUIT_TX: std::sync::OnceLock<std::sync::Mutex<std::sync::mpsc::Sender<ToRender>>> = std::sync::OnceLock::new();

/// A scene's `quit`: the program ends, through the render as any other way of ending.
pub(crate) fn quit_from_scene() {
    if let Some(tx) = QUIT_TX.get().map(|t| t.lock().unwrap().clone()) {
        std::thread::spawn(move || quit_after_render(&tx));
    }
}

/// The process goes away whole —the destruction order does not deserve code in a
/// prototype—, but not without first stopping what the logic left running, nor
/// what a platform handed over still has working with the card (`provide_before_quit`).
/// Quitting goes through the render, and waits until it has let the card go (a few
/// seconds at most): leaving while it still works with it brought the driver down with it.
fn quit_after_render(tx: &std::sync::mpsc::Sender<ToRender>) -> ! {
    let _ = tx.send(ToRender::Quit);
    let asked = std::time::Instant::now();
    while !RENDER_DONE.load(std::sync::atomic::Ordering::SeqCst) && asked.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(10));
    }
    quit()
}

fn quit() -> ! {
    // A film that failed (its writer, or given up by its watchdog) says so in how it ends.
    let failed = platform::film::finish();
    layout::finish();
    if let Some(f) = BEFORE_QUIT.lock().unwrap().take() {
        f();
    }
    // A recording going is finished, before its programs are let go.
    microphone::close_all();
    #[cfg(feature = "luau")]
    logic_luau::stop_children();
    leave(if failed { 1 } else { 0 })
}

/// Out of the process once everything of ours is done, with what it said written out,
/// but without the exit handlers of the libraries it loaded. NVIDIA's driver (620)
/// takes its own down in one of them, while threads of ours may still be inside it
/// —the one building the pipelines of particles and blends, the card being let go on
/// another, the card still being made (`gpu::Early`) when the scene turns out not to
/// compile—: the process that had finished its work then died on its way out
/// (a segfault, `free(): invalid pointer`, `corrupted double-linked list`, or hung),
/// a film whose frames were all written ended as a failure. The system takes back
/// the card, the memory and the files of a process that ends; nothing of ours waits for
/// those handlers (the film and the logic's children are finished above).
fn leave(code: i32) -> ! {
    use std::io::Write;
    platform::forget_sockets();
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    #[cfg(unix)]
    // SAFETY: _exit ends the process at once; what had to be done before is done above.
    unsafe {
        libc::_exit(code)
    }
    // Windows' own way out (`ExitProcess`, what `exit` does) stops the other threads where
    // they are and then runs every library's detach handler: one that waits for a lock a
    // stopped thread held never returns. Seen with OpenGL under Wine: a render that
    // panicked with a pipelines thread stuck in the driver left a process that never ended.
    // C's own buffers are written out first (Luau's `print` writes through them), then
    // the process ends as `_exit` ends it on Unix.
    #[cfg(windows)]
    {
        unsafe extern "C" {
            fn fflush(stream: *mut std::ffi::c_void) -> i32;
        }
        // SAFETY: fflush(NULL) flushes every open C stream; TerminateProcess on our own
        // process does not return.
        unsafe {
            fflush(std::ptr::null_mut());
            windows_sys::Win32::System::Threading::TerminateProcess(windows_sys::Win32::System::Threading::GetCurrentProcess(), code as u32);
        }
    }
    #[cfg(not(unix))]
    std::process::exit(code)
}

/// `kill` (SIGTERM), Ctrl+C at its terminal (SIGINT) or that terminal going
/// away (SIGHUP): out the same way as `--say … quit`, through the render and
/// stopping what the logic started, which a plain kill left running. A second
/// one while it is on its way out ends it at once.
#[cfg(unix)]
fn quit_on_signals(tx: std::sync::mpsc::Sender<ToRender>) {
    use std::sync::atomic::{AtomicI32, Ordering};
    static PIPE: AtomicI32 = AtomicI32::new(-1);
    static HEARD: AtomicBool = AtomicBool::new(false);
    // Only what a signal handler may do: a byte into a pipe, or leave.
    extern "C" fn heard(_: libc::c_int) {
        if HEARD.swap(true, Ordering::SeqCst) {
            // SAFETY: _exit is async-signal-safe.
            unsafe { libc::_exit(1) }
        }
        let fd = PIPE.load(Ordering::SeqCst);
        let byte = 1u8;
        // SAFETY: write is async-signal-safe, and the pipe lives as long as the process.
        unsafe { libc::write(fd, (&byte as *const u8).cast(), 1) };
    }
    let mut fds = [0; 2];
    // SAFETY: two descriptors for the call to fill.
    #[cfg(target_os = "linux")]
    let made = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    // macOS has no `pipe2`: the pipe, and then each end marked not to be inherited.
    #[cfg(not(target_os = "linux"))]
    let made = unsafe {
        let made = libc::pipe(fds.as_mut_ptr());
        if made == 0 {
            for fd in fds {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
        }
        made
    };
    if made != 0 {
        return;
    }
    PIPE.store(fds[1], Ordering::SeqCst);
    let _ = std::thread::Builder::new().name("signals".into()).spawn(move || {
        let mut byte = 0u8;
        // SAFETY: reading one byte from our own pipe.
        while unsafe { libc::read(fds[0], (&mut byte as *mut u8).cast(), 1) } < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {}
        quit_after_render(&tx);
    });
    for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: a handler that only does what a handler may.
        unsafe { libc::signal(s, heard as *const () as libc::sighandler_t) };
    }
}

/// Whether the render has finished: nothing of it touches the card any more.
static RENDER_DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static BEFORE_QUIT: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>> = std::sync::Mutex::new(None);

/// What to do right before the process goes away: a platform with threads of
/// its own working with the card stops them there.
pub fn provide_before_quit(f: Box<dyn FnOnce() + Send>) {
    *BEFORE_QUIT.lock().unwrap() = Some(f);
}

type TokenMaker = Box<dyn Fn() -> Option<String> + Send + Sync>;
static ACTIVATION_TOKEN: std::sync::Mutex<Option<TokenMaker>> = std::sync::Mutex::new(None);

/// Who makes the xdg-activation tokens the tray hands a program before a click on its icon or
/// its menu (`ProvideXdgActivationToken`): the compositor the scene is part of (pleamar-wm). With
/// it, the program shown again from the tray comes forward with the keyboard, even put away; a
/// program that asks with no such token only asks for attention.
pub fn provide_activation_token(f: TokenMaker) {
    *ACTIVATION_TOKEN.lock().unwrap() = Some(f);
}

/// A fresh token, if a compositor provides them; none elsewhere.
pub(crate) fn activation_token() -> Option<String> {
    ACTIVATION_TOKEN.lock().unwrap().as_ref().and_then(|f| f())
}

/// The user's pleamar folder, the one for their dotfiles: `PLEAMAR_CONFIG`, or
/// `$XDG_CONFIG_HOME/pleamar` (`~/.config/pleamar`).
pub fn config_dir() -> Option<std::path::PathBuf> {
    if let Some(d) = std::env::var_os("PLEAMAR_CONFIG").filter(|v| !v.is_empty()) {
        return Some(d.into());
    }
    let base = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()).map(std::path::PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config")))?;
    Some(base.join("pleamar"))
}

/// `pleamar --autostart`: what `autostart` says, each on its own and let go
/// —they outlive this—, except what is only for pleamar-wm's session (`wm:`).
fn autostart() -> i32 {
    let Some(file) = config_dir().map(|d| d.join("autostart")) else { return 1 };
    let Ok(text) = std::fs::read_to_string(&file) else {
        eprintln!("autostart · there is no {}", file.display());
        return 1;
    };
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with("wm:")) {
        let mut c = std::process::Command::new("sh");
        child_env(&mut c);
        c.arg("-c").arg(line).stdin(std::process::Stdio::null());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut c, 0);
        match c.spawn() {
            Ok(_) => println!("autostart · {line}"),
            Err(e) => eprintln!("autostart · «{line}» could not start: {e}"),
        }
    }
    0
}

#[cfg(test)]
mod tests {
    /// MangoHud's variable is off pleamar itself, and as it was for what pleamar starts: the
    /// programs of a scene, and pleamar again after an update (#201). One test, as they share
    /// the process's environment.
    #[cfg(target_os = "linux")]
    #[test]
    fn mangohud_is_for_the_games_not_for_pleamar() {
        let seen = |give: fn(&mut std::process::Command)| {
            let mut c = std::process::Command::new("sh");
            c.args(["-c", "echo \"[$MANGOHUD]\""]);
            give(&mut c);
            String::from_utf8(c.output().unwrap().stdout).unwrap().trim().to_owned()
        };
        // SAFETY: no other test reads or writes these two.
        unsafe { std::env::set_var("MANGOHUD", "1") };
        unsafe { std::env::set_var("PLEAMAR_MANGOHUD", "1") };
        crate::without_mangohud();
        assert_eq!(std::env::var("MANGOHUD").as_deref(), Ok("1"), "asked for, it stays");
        unsafe { std::env::remove_var("PLEAMAR_MANGOHUD") };
        crate::without_mangohud();
        assert_eq!(std::env::var_os("MANGOHUD"), None);
        assert_eq!(seen(|_| ()), "[]");
        assert_eq!(seen(crate::child_env), "[1]");
        assert_eq!(seen(crate::mangohud_back), "[1]");
        // Called again with nothing set, what it gave back stays.
        crate::without_mangohud();
        assert_eq!(seen(crate::child_env), "[1]");
        crate::CHILD_ENV.lock().unwrap().retain(|(n, _)| n != "MANGOHUD");
    }

    /// Size locks: what a scene's types take, at most. A million instructions on ola's design:
    /// a byte more in `Instr` is a megabyte more, and a byte more in a boxed payload one more for
    /// each of its hundreds of thousands. A type that grows past its lock is a choice to make
    /// (and to write here), not something that happens; one that shrinks lowers its lock.
    /// Measured 2026-12-13 (`docs/design-scene-parts.md` §8).
    #[test]
    fn the_scenes_types_do_not_grow() {
        use std::mem::size_of;
        let locks: &[(&str, usize, usize)] = &[
            ("Instr", size_of::<super::scene::Instr>(), 64),
            ("Expr", size_of::<super::scene::Expr>(), 32),
            ("Kid", size_of::<super::scene::Kid>(), 8),
            ("Option<Kid>", size_of::<Option<super::scene::Kid>>(), 8),
            ("Transform", size_of::<super::scene::Transform>(), 56),
            ("Content", size_of::<super::scene::Content>(), 64),
            ("Zone", size_of::<super::scene::Zone>(), 168),
            ("Rule", size_of::<super::scene::Rule>(), 112),
            ("Effect", size_of::<super::scene::Effect>(), 64),
            ("Trigger", size_of::<super::scene::Trigger>(), 56),
            ("Behavior", size_of::<super::scene::Behavior>(), 40),
            ("Style", size_of::<super::scene::Style>(), 240),
            ("Shape", size_of::<super::shapes::Shape>(), 48),
            ("Paint", size_of::<super::scene::Paint>(), 32),
            ("Glass", size_of::<super::scene::Glass>(), 480),
            ("Point", size_of::<super::scene::Point>(), 64),
            ("Color", size_of::<super::scene::Color>(), 24),
            ("Light", size_of::<super::scene::Light>(), 40),
            ("Shadow", size_of::<super::scene::Shadow>(), 152),
        ];
        let grown: Vec<String> = locks.iter().filter(|(_, now, lock)| now > lock).map(|(n, now, lock)| format!("{n}: {now} bytes, locked at {lock}")).collect();
        assert!(grown.is_empty(), "a scene's type grew: {}", grown.join(" · "));
    }

    /// `--lib` counts wherever it is said, and as `--lib=DIR`; without a folder, an error.
    #[test]
    fn lib_is_taken_anywhere_and_never_let_pass() {
        use super::take_lib_dirs;
        let v = |s: &str| s.split(' ').map(str::to_owned).collect::<Vec<_>>();
        let (rest, dirs) = take_lib_dirs(v("--check t.plm --lib /a --lib=/b")).unwrap();
        assert_eq!((rest, dirs), (v("--check t.plm"), v("/a /b")));
        let (rest, dirs) = take_lib_dirs(v("--lib=/a --check t.plm")).unwrap();
        assert_eq!((rest, dirs), (v("--check t.plm"), v("/a")));
        let (rest, dirs) = take_lib_dirs(v("lib vendor t.plm --to out --lib /a")).unwrap();
        assert_eq!((rest, dirs), (v("lib vendor t.plm --to out"), v("/a")));
        for bad in ["--check t.plm --lib", "--lib= --check t.plm", "--lib --check t.plm"] {
            assert!(take_lib_dirs(v(bad)).unwrap_err().contains("--lib wants a folder"), "{bad}");
        }
        // What follows --say is a command for a scene, not pleamar's options.
        let (rest, dirs) = take_lib_dirs(v("--say bar --lib x")).unwrap();
        assert_eq!((rest, dirs), (v("--say bar --lib x"), Vec::<String>::new()));
    }

    /// What `--say bar …` says to the scene brought in as Bar is said to its names (G22).
    #[test]
    fn an_order_to_a_scene_brought_in_names_its_own() {
        use super::under;
        assert_eq!(under("Bar.", "emit rang"), "emit Bar.rang");
        assert_eq!(under("Bar.", "fact volume 3"), "fact Bar.volume 3");
        assert_eq!(under("Bar.", "press hit right 2"), "press Bar.hit right 2");
        assert_eq!(under("Bar.", "wait volume == 3"), "wait volume == 3");
        assert_eq!(under("Bar.", "hello"), "hello");
        assert_eq!(under("", "emit rang\n"), "emit rang");
    }
}
