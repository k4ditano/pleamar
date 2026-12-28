//! The part that talks to the GPU: the device, the sheets —one per Wayland
//! surface— and the composition of the draw list into elements.

use crate::scene::*;
use crate::platform::PlatformWindow;
use crate::text::{LayoutKey, AtlasSlot, Texts, ATLAS_MOST, ATLAS_SIZE};

/// The least rows a texture of an atlas has: it grows from there as the workshop fills it.
const ATLAS_MIN_ROWS: u32 = 64;
use std::ops::Range;

const PER_SHAPE: usize = 20;
const PER_ELEMENT: usize = 64;
/// How many groups with opacity or effects can be blending in the same frame.
/// They share a few layers: each one is painted into one right before it is
/// blended (see `paint`), so this is not memory, only a sanity limit.
pub const MAX_LAYERS: usize = 64;
/// How many layers the groups that do not reach each other are shared out
/// among, to be painted together (see `share_layers`).
const LAYER_SLOTS: usize = 4;
/// The most the windows' texture is let take on the card: every layer is as
/// big as the biggest window, so a huge one is that many times its size.
/// `PLEAMAR_WINDOWS_BUDGET_MB` says another (a card with little memory, a test).
fn windows_budget() -> u64 {
    static BUDGET: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *BUDGET.get_or_init(|| std::env::var("PLEAMAR_WINDOWS_BUDGET_MB").ok().and_then(|v| v.parse::<u64>().ok()).filter(|m| *m > 0).map_or(1 << 30, |m| m << 20))
}
/// How long without groups with opacity until their layers are given back. By
/// time and not by frames painted: a scene at rest paints none, and would
/// hold them for ever (#147).
const IDLE_LAYER_FOR: std::time::Duration = std::time::Duration::from_secs(5);
/// How long a surface keeps what it took of its own painting for its
/// glass after the last time that needed it.
const IDLE_OWN_FOR: std::time::Duration = std::time::Duration::from_secs(5);
/// How long a surface keeps its canvas (`Sheet::kept`) after the last time it was used.
const IDLE_KEPT_FOR: std::time::Duration = std::time::Duration::from_secs(5);
/// How long an open surface keeps its frames once nothing is drawn on it (see
/// `rest_when_empty`). As long as its canvas and its layers, for the same reason —something that
/// comes and goes (a notice, a tooltip, a text that blinks) does not have them made again each
/// time— and so that all of it goes in the same wake of a scene at rest.
const IDLE_FRAMES_FOR: std::time::Duration = std::time::Duration::from_secs(5);
/// How long an atlas or a store has to hold little before it is made smaller.
const LOW_FOR: std::time::Duration = std::time::Duration::from_secs(5);
/// The strip added to the surface for the frame graph.
pub const HUD_HEIGHT: f32 = 84.0;
/// How much room to start with. If a scene asks for more, the stores grow to double.
const INITIAL_SHAPES: usize = 1024;
/// Floats (x, y pairs) for the paths. It grows like the others.
const INITIAL_POINTS: usize = 1024;
/// Floats (r, g, b, where) for the gradient stops.
const INITIAL_STOPS: usize = 512;
const INITIAL_ELEMENTS: usize = 1024;
/// Two changed places of a store with fewer floats than this between them are written as one.
const WRITTEN_TOGETHER: usize = 4096;

/// What a region behind the surface is wanted for: glass the compositor
/// blurs, glass that bends it (captured), or a shader that reads it (captured,
/// and never blurred in its place while there is no capture yet: what it draws
/// is its own business).
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Behind {
    Blur,
    Lens,
    Read,
}

/// The draw list turned into what the GPU paints: evaluated shapes and
/// elements with their box. It is recomposed every frame; it is a few hundred
/// numbers.
#[derive(Default)]
pub struct DrawList {
    /// What composing changed and nobody took yet (`take_changes`).
    changes: Changes,
    pub shapes: Vec<f32>,
    /// The box of each shape, in the scene's plane (empty, one that does not
    /// exist): when only some shapes of a body change, that is where it changed.
    pub shape_bounds: Vec<[f32; 4]>,
    /// The points of the paths, in x, y pairs: each path takes a stretch.
    pub points: Vec<f32>,
    /// The gradient stops: r, g, b and where each one falls.
    pub stops: Vec<f32>,
    pub elements: Vec<f32>,
    size: (f32, f32),
    /// What the texts that asked for it have measured: property and value.
    pub measurements: Vec<(PropId, f32)>,
    /// A text whose box depends on it (`measure`) asked the workshop for its first layout
    /// in this composing, and had none to show meanwhile: what it measures is on its way.
    pub measure_waiting: bool,
    /// The text fields, as they ended up: to know where a click falls.
    pub fields: Vec<PlacedField>,
    /// The terminals laid out this frame (see `PlacedTerminal`).
    pub terminals: Vec<PlacedTerminal>,
    /// Where each terminal's cursor is going, where it set off from and when:
    /// typing, it glides to the next cell instead of jumping.
    cursor_glides: std::collections::HashMap<&'static str, ([f32; 2], [f32; 2], f32)>,
    /// The texts that can be selected (`selectable: true`), as they ended up
    /// this frame, in the order they were painted.
    pub selectable: Vec<PlacedText>,
    /// The links of the markdown texts painted this frame —`[words](where)`
    /// and `@name`—: each box they take on the surface, and where they go.
    pub links: Vec<PlacedLink>,
    /// While someone from outside asks what the scene says (`describe`):
    /// every text painted this frame and seen, with its box in the scene's
    /// plane. Only then: it is a copy of every text.
    pub collect_texts: bool,
    pub texts_seen: Vec<SeenText>,
    /// The html documents drawn, for whoever asks what the scene shows (only while the drawing collects texts).
    pub documents_seen: Vec<SeenDocument>,
    /// What is selected of one of them: its instruction and the bytes from and to.
    pub selected: Option<(usize, usize, usize)>,
    /// Groups painted separately: which elements, and on which layer.
    pub offscreen_groups: Vec<(Range<u32>, usize)>,
    /// Where each batch of them starts, by their number: the groups of a
    /// batch are painted on their layers together, one pass a layer.
    pub layer_batches: Vec<usize>,
    /// The pieces of the scene that some open popup is showing.
    pub views: Vec<[f32; 4]>,
    clips_warned: bool,
    effects_warned: bool,
    /// Inside a `pixel:` group, while it is walked: how many clips were open outside it, and
    /// the box of its texels, in its own units (`element`).
    pixel_inside: Option<(usize, [f32; 4])>,
    /// The seconds the render has been running, and when each event last
    /// happened (−1: never): what the particles are worked out from.
    pub clock: f32,
    pub signal_times: Vec<f32>,
    pub reduced_motion: bool,
    /// Each emitter's own state, by its instruction: when it was switched on
    /// and off, and where it was going. It outlives the frame.
    emitters: std::collections::HashMap<usize, Emitter>,
    /// Where the particles go among the elements: after which element, and how many.
    pub particle_marks: Vec<(u32, u32)>,
    /// The elements that blend another way: which one, and how (2 screen, 3 multiply).
    pub blend_marks: Vec<(u32, u8)>,
    /// The images that are pictures of their own, not pieces of the atlas:
    /// which element, and which picture. Each is drawn with its texture bound.
    pub picture_marks: Vec<(u32, u32)>,
    /// Where each glass is among the elements (and each shader that reads
    /// what is behind): where what the scene has painted so far is taken as
    /// what is under it (`lens::Own`), for a glass to bend or to frost.
    pub glass_marks: Vec<u32>,
    /// Some particle is still alive: the scene must not rest.
    pub particles_alive: bool,
    /// When an image that moves changes frame next, in the render's seconds:
    /// the render wakes up then, and not every frame for a GIF at 10 per second.
    pub wake_at: Option<f32>,
    /// A cut shadow and a cut shape, waiting to be reported.
    shadow: Pending,
    clipping: Pending,
    /// The size of the scene's surface, without the instruments strip.
    own_size: (f32, f32),
    /// Every surface painted covers its monitor (`size: full, full`): its edges
    /// are the screen's, and nothing is ever seen past them (`check_shadow`).
    pub screen_edges: bool,
    /// Stretches of instructions that are not looked at this frame: those of a
    /// per-screen copy whose surface is closed.
    pub skip: Vec<std::ops::Range<usize>>,
    /// The order the instructions are painted in, if groups with `z:` changed it.
    pub order: Option<std::sync::Arc<Vec<usize>>>,
    /// By instruction: inside a group that was hidden the last time it was
    /// put together. Its zones catch nothing, and are not even looked at.
    pub hidden: Vec<bool>,
    /// Changes whenever `hidden` does: whoever keeps something worked out from it compares this,
    /// not the whole list (as long as the scene's instructions).
    pub hidden_version: u64,
    /// The hidden groups of this frame, as stretches of the walk (`sequence[a..b]`) in the order
    /// they were met, and the frame before's: `hidden` is changed only where they differ, instead
    /// of being made again, instruction by instruction, every frame (ola: every face an agent could
    /// wear is drawn, hidden, in each of its rows).
    hidden_ranges: Vec<(u32, u32)>,
    last_hidden_ranges: Vec<(u32, u32)>,
    /// What those are positions in (the instructions and their order): another, and `hidden` is made again whole.
    hidden_for: Option<((usize, usize), Option<std::sync::Arc<Vec<usize>>>)>,
    /// And which edges it is attached to: nothing is reported against those.
    attached_edges: [bool; 4],
    /// Where there is glass this frame, in strips of the scene plane: what the
    /// compositor is asked to blur, or what is captured to bend or to read.
    pub glass_regions: Vec<([f32; 4], Behind)>,
    /// The strips of each glass shape, at the origin, keyed by what makes it
    /// what it is except where it is: while it only moves, they are not searched again.
    glass_cache: std::collections::HashMap<([u32; 12], u64), (Vec<[f32; 4]>, bool)>,
    /// The strips of the necks where a glass body's shapes melt, kept by the shapes and how much they melt.
    neck_cache: std::collections::HashMap<u64, (Vec<[f32; 4]>, bool)>,
    /// The windows of the scene's compositor that have an image: for each slot,
    /// where it is in the windows' texture (its layer, and the corners of the
    /// window itself inside it). The render sets it before composing.
    pub window_tex: Vec<Option<WindowTex>>,
    /// Where each window was drawn this frame: its slot, its box and what it
    /// lives under. It is what a click on it is measured against.
    pub windows_drawn: Vec<(usize, [f32; 4], Affine)>,
    /// Of each piece of a program's window in the windows' texture: its layer,
    /// the program's buffer it is (none: pixels it copied), its pixels and
    /// the part of them shown. Only for a platform that shows a window's buffer
    /// itself (`Frames::wants_sole`); apart from `window_tex`, which is compared
    /// to know whether to compose again and must not change with every new buffer.
    pub window_buffers: Vec<WindowBuffer>,
    /// Something is shown that moves without its elements changing —particles,
    /// a shader that reads the time, an image that moves—: comparing elements
    /// cannot say where the frame changed, so it is painted whole.
    pub timed: bool,
    /// Where the bodies' tile tables start in `points` (see `tile_bodies`):
    /// what comes before is the paths' points, what comes after is worked out
    /// again every frame from the shapes and says nothing new about where the
    /// frame changed.
    pub tiles_from: usize,
    /// The stretches of the drawing (see `Stretch`), by where each starts in the
    /// order of painting, and for which instructions and order they were found.
    stretch_list: Vec<Stretch>,
    stretch_at: Vec<u32>,
    stretches_for: Option<((usize, usize), Option<std::sync::Arc<Vec<usize>>>)>,
    /// What each made last time (see `Kept`), and the frame they are copied from.
    /// The stretches first, by their number, and then the loose instructions between them.
    kept: Vec<Option<Box<Kept>>>,
    last: LastFrame,
    /// The pieces of the last walk, in order, by their place in `kept`; and whether one can be
    /// put together again on its own (see `patch`).
    track: Vec<u32>,
    patchable: bool,
    /// Where the walk is making a piece apart, at the end of the lists: the elements there were
    /// before it, and where its own will go.
    apart: Option<(usize, usize)>,
    /// How the piece being made would be put somewhere else.
    placing: Placing,
    /// What `place_again` works with, used again.
    turned: Vec<(Affine, [f32; 8])>,
    stack: Vec<(usize, [f32; 4])>,
    asides: Asides,
    /// Of each body with a tile table: its element, and where in `points` the table is and how long.
    tiles: Vec<(u32, u32, u32)>,
    pilot_was: Option<Pilot>,
    /// The lists that hold only what `pad` put in them: shapes, elements, stops.
    padded: [bool; 3],
    /// The texts named by the piece just made apart (`Kept::names`).
    named: Vec<u32>,
    /// Where `table_of` leaves a table, used again.
    table: Vec<f32>,
    /// Puts the drawing together whole, to compare (see `check_copy`).
    checker: Option<Box<DrawList>>,
    copy_key: Option<CopyKey>,
    /// The texts as the last composing saw them, and, for each stretch, those its
    /// instructions name (`texts_named`), in order: a text that changes puts only those together
    /// again. (A reply streaming in a chat made the whole scene again at every line.)
    copy_texts: Vec<String>,
    /// How many times the texts had been written, as whoever calls `compose` counts them, and when
    /// `copy_texts` was last compared with them: the same, and there is nothing to compare.
    pub texts_said: Option<u64>,
    /// (The cost meter, while it measures: `crate::cost`.) The unit each instruction is of (0 the
    /// host), and how many of each were worked on while composing (not copied from the frame before).
    pub cost_owner: Option<std::sync::Arc<Vec<u16>>>,
    pub cost_made: Vec<u32>,
    copy_said: Option<u64>,
    stretch_names: Vec<Box<[u32]>>,
    /// What the whole drawing read, while each stretch's own reads are told apart.
    reads: Seen,
    one_stretch: Seen,
    /// What the transforms of the piece being made read, told apart from the rest of it.
    turn_seen: Seen,
    /// Put together whole, copying nothing (to compare, see PLEAMAR_CHECK_SHORTCUTS).
    pub no_copy: bool,
    /// The properties written since the stretches were last looked at, as the render hands them
    /// over (`written`, with `track_written` set for the next composing only): a kept stretch none
    /// of whose properties is among them read what it read, and its properties are not compared.
    /// Without it (another caller), all of them are, as before.
    pub written: Vec<u32>,
    /// The same for the facts (`Facts::take_written`): `input.idle`, written every round, makes
    /// only the stretches that read it compare their facts.
    pub written_facts: Vec<u32>,
    pub track_written: bool,
    /// `PLEAMAR_CHECK_DIRTY`: a stretch taken as unchanged by what was written is compared all the same.
    pub check_written: bool,
    /// For each property, the stretches kept that read it (some no longer do: they are only
    /// looked at more than they need), how many entries that is, and which stretches this
    /// composing has to compare.
    by_prop: Vec<Vec<u32>>,
    by_prop_entries: usize,
    suspect: Vec<bool>,
    /// The same, for the facts.
    by_fact: Vec<Vec<u32>>,
    by_fact_entries: usize,
    suspect_facts: Vec<bool>,
    /// The field written in as the stretches kept saw it (see `compose`).
    kept_field: Option<FieldView>,
    /// PLEAMAR_DEBUG_STRETCHES: why stretches were put together, not copied.
    pub why_debug: bool,
    why: [u64; 9],
    why_len: [u64; 9],
    why_facts: std::collections::HashMap<u32, u64>,
    why_props: std::collections::HashMap<u32, u64>,
    why_rounds: u64,
    why_aff: Vec<[f32; 6]>,
    why_moves: Vec<(usize, usize, [f32; 6], [f32; 6])>,
    why_not: std::collections::HashMap<&'static str, u64>,
    why_parts: Vec<[u64; 3]>,
    /// PLEAMAR_DEBUG_CLOCK: the instructions that read the scene's `time` as it is (not in
    /// steps) in the last composing: what keeps the frames coming while it is on screen.
    pub clock_readers: Vec<usize>,
    why_entry: [u64; 3],
    why_time: [std::time::Duration; 3],
    /// (PLEAMAR_DEBUG_STRETCHES) of the stretches copied: facts, properties and texts they read
    /// (each looked at again); and the instructions walked one by one between stretches.
    why_reads: [u64; 4],
    /// (PLEAMAR_DEBUG_STRETCHES) the time of each step of the walk, by the kind of instruction it starts at.
    why_kinds: std::collections::BTreeMap<&'static str, (std::time::Duration, u64)>,
    /// This frame: stretches copied, and stretches put together.
    pub copied: (u32, u32),
    /// Of those copied, the ones put somewhere else.
    pub moved: u32,
    /// (`PLEAMAR_TIMING`) why nothing was copied in the last composing, if it was not.
    pub copy_off: &'static str,
    /// (`PLEAMAR_TIMING`) nanoseconds in compose: before the walk, copying stretches, keeping them, the rest of the walk and after.
    pub inside_ns: [u64; 8],
    plan: Plan,
    /// Each body shape as it came out the last time, by instruction, and for
    /// which instructions (see `ShapeMemo`).
    shape_memo: Vec<Option<Box<ShapeMemo>>>,
    shape_memo_for: (usize, usize),
    /// Each `markdown:` text as it was last read, by instruction: what it said and how it was
    /// asked, and what came out. Read again only when that changes, not on every frame (a long
    /// answer with a table cost its reading on each frame of a scroll).
    md_memo: Vec<Option<Box<MdMemo>>>,
    /// Each text's layout as it was last asked for, by instruction (see `TextMemo`).
    text_memo: std::collections::HashMap<usize, TextMemo>,
    /// What each instruction is to the plan (see `part`), and for which instructions: the walks over
    /// all of them read a byte each, not the instruction. A row coming in changes only its own.
    parts: Vec<u8>,
    parts_for: (usize, usize),
    /// The instructions written or left since the last composing, by a row that came in or went
    /// (`invalidate_range`): the stretches with none of them are still what they were.
    spliced: Vec<std::ops::Range<usize>>,
    /// While the scene captures, the pilot light pleamar draws over it (see `Pilot`).
    pub pilot: Option<Pilot>,
}

/// While a scene captures —a camera, a monitor, a microphone—, pleamar's own pilot light: a
/// small pill in the top right corner of each of the scene's surfaces shown, with a dot for
/// each kind of capture on (red for a camera or a monitor, orange for a microphone). It is
/// drawn after everything the scene draws and outside all its groups, so the scene can neither
/// cover it, nor hide it, nor fade it with an opacity, nor restyle it; and it is no zone, so it
/// takes no input. A scene that captures nothing draws exactly what it drew before.
#[derive(Clone, PartialEq, Debug)]
pub struct Pilot {
    /// Camera, screen, microphone: which are on.
    pub on: [bool; 3],
    /// Where: the box of each surface shown on the scene's plane, and its zoom.
    pub places: Vec<([f32; 4], f32)>,
}

impl Pilot {
    /// A camera or a monitor (`#e5484d`), a microphone (`#f5a524`).
    pub const RED: [f32; 3] = [0.898, 0.282, 0.302];
    pub const ORANGE: [f32; 3] = [0.961, 0.647, 0.141];

    /// On one surface (its box on the plane, its zoom): each rounded box to paint, in order,
    /// as (x, y, width, height), its corner, its colour and its alpha. In the monitor's
    /// logical pixels whatever the zoom: 8 tall, 6 from the top and right edges.
    pub fn marks(&self, bounds: [f32; 4], zoom: f32) -> Vec<([f32; 4], f32, [f32; 3], f32)> {
        let dots: Vec<[f32; 3]> = self.on.iter().zip([Self::RED, Self::RED, Self::ORANGE]).filter(|(on, _)| **on).map(|(_, c)| c).collect();
        if dots.is_empty() {
            return Vec::new();
        }
        let u = 1.0 / zoom.max(0.25);
        let (h, r, gap, pad, margin) = (8.0 * u, 2.25 * u, 2.5 * u, 3.0 * u, 6.0 * u);
        let n = dots.len() as f32;
        let w = 2.0 * pad + n * 2.0 * r + (n - 1.0) * gap;
        let (x, y) = (bounds[2] - margin - w, bounds[1] + margin);
        let edge = 0.75 * u;
        let mut out = vec![
            // A light rim, so it reads on dark as on light; the pill on it.
            ([x, y, w, h], h / 2.0, [1.0, 1.0, 1.0], 0.32),
            ([x + edge, y + edge, w - 2.0 * edge, h - 2.0 * edge], h / 2.0 - edge, [0.07, 0.075, 0.09], 0.9),
        ];
        for (k, c) in dots.into_iter().enumerate() {
            let cx = x + pad + r + k as f32 * (2.0 * r + gap);
            out.push(([cx - r, y + h / 2.0 - r, 2.0 * r, 2.0 * r], r, c, 1.0));
        }
        out
    }
}

/// A body's shape as it came out the last time it was worked out —before what
/// it is under moves it—, its fusion, and the facts and properties it read
/// then, with their values. A stretch is put together again when anything in
/// it changed, or when what it is under moves: a panel sliding in made each of
/// its two thousand shapes again, every frame, to get the same numbers. A shape
/// whose reads hold comes out as it came out then, without evaluating it.
#[derive(Default)]
struct ShapeMemo {
    reads: Vec<u32>,
    values: Vec<(f32, f32)>,
    flat: Option<crate::shapes::FlatShape>,
    points: Vec<f32>,
    fusion: f32,
}

/// A window of the scene's compositor as the card has it: where the window
/// itself is in its main surface (x, y, width, height), and each of its pieces
/// —its layer of the windows' texture, its corners in it, where it goes from
/// the main surface's corner (x, y, width, height), and whether it is opaque—.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WindowTex {
    pub geometry: [f32; 4],
    pub pieces: Vec<(u32, [f32; 4], [f32; 4], bool)>,
    /// The windows' texture's size, in texels: a piece's `uv` times this is
    /// how many pixels of its program's buffer it has (`pixel_snap`).
    pub dims: (f32, f32),
}

/// A program's window drawn at its own size —a pixel of its buffer to a pixel
/// of the screen, give or take 0.2 %, without turning— is put on whole pixels
/// (docs/pixelsnap.md): its corner moved to a whole pixel (to the nearest
/// across, and up rather than down, so it never leaves a hairline under a
/// title bar above it) and its size made exactly its buffer's. A window
/// between two pixels —a position worked out by a spring, a third of a
/// monitor— was read halfway between two rows of its pixels and its letters
/// came out soft. `PLEAMAR_PIXELSNAP=off` leaves it as the scene says.
///
/// `b` is the window's box in the scene's units, `scale` how much each of its
/// buffer's units is drawn (sx, sy), `affine` the scene to the screen and
/// `texels` how many screen pixels its buffer's first piece is drawn over
/// against how many pixels it has (drawn width, buffer width, drawn height,
/// buffer height). The box and scale to draw it with, or None as it was.
pub fn pixel_snap(b: [f32; 4], scale: (f32, f32), affine: Affine, texels: [f32; 4]) -> Option<([f32; 4], (f32, f32))> {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let on = *ON.get_or_init(|| !matches!(std::env::var("PLEAMAR_PIXELSNAP").ok().as_deref().map(str::trim), Some("off" | "0" | "no" | "false")));
    if !on {
        return None;
    }
    pixel_snap_with(b, scale, affine, texels)
}

pub(crate) fn pixel_snap_with(b: [f32; 4], scale: (f32, f32), affine: Affine, texels: [f32; 4]) -> Option<([f32; 4], (f32, f32))> {
    let m = affine.m;
    // Turned, sheared or mirrored: left as it is.
    if m[1].abs() > 1e-4 || m[2].abs() > 1e-4 || m[0] <= 0.0 || m[3] <= 0.0 {
        return None;
    }
    let [dw, bw, dh, bh] = texels;
    if bw < 1.0 || bh < 1.0 {
        return None;
    }
    // Screen pixels per pixel of its buffer, on each axis.
    let (kx, ky) = (dw * m[0] / bw, dh * m[3] / bh);
    if (kx - 1.0).abs() >= 0.002 || (ky - 1.0).abs() >= 0.002 {
        return None;
    }
    let (ox, oy) = affine.apply(b[0], b[1]);
    let (tx, ty) = ((ox + 0.5).floor(), (oy + 1e-3).floor());
    // On whole pixels already, give or take what f32 loses on the way (a scale
    // of 0.9 + 0.1 comes out 0.99999997): left exactly as it was.
    if (tx - ox).abs() < 1e-3 && (ty - oy).abs() < 1e-3 && (kx - 1.0).abs() < 1e-5 && (ky - 1.0).abs() < 1e-5 {
        return None;
    }
    // Unscaled —the usual, a monitor's copy only moved—: exactly there, so a
    // window put on whole pixels by the scene itself and one put by this are
    // the same picture.
    let moved = if (m[0] - 1.0).abs() < 1e-5 && (m[3] - 1.0).abs() < 1e-5 {
        [tx - affine.t[0], ty - affine.t[1], b[2], b[3]]
    } else {
        [b[0] + (tx - ox) / m[0], b[1] + (ty - oy) / m[3], b[2], b[3]]
    };
    Some((moved, (scale.0 / kx, scale.1 / ky)))
}

/// A piece of a program's window, as `DrawList::window_buffers` keeps it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowBuffer {
    pub layer: u32,
    pub buffer: Option<u64>,
    pub px: (u32, u32),
    pub src: [f32; 4],
}

/// A monitor's frame that would be exactly one program's buffer: what
/// `Frames::sole_window` is told, for a platform that can show it as it is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SoleWindow {
    /// The buffer, by the number the platform gave it (`DmabufPiece::buffer`).
    pub buffer: u64,
    /// Its format has no alpha (whether the program says it is opaque the platform knows).
    pub opaque: bool,
}

/// Whether the frame of the view `v` (in the scene's plane), `px` pixels, would be
/// exactly one program's buffer: the last thing painted on it is a piece of a
/// window that covers it all, pixel for pixel, upright, unclipped, at full opacity
/// and painted directly (not in a group of its own); whatever is under it is
/// hidden. Otherwise, what there is instead.
pub fn sole_window(elements: &[f32], groups: &[(Range<u32>, usize)], buffers: &[WindowBuffer], v: [f32; 4], px: (u32, u32)) -> Result<SoleWindow, &'static str> {
    let touches = |e: &[f32]| e[4] < v[2] && e[6] > v[0] && e[5] < v[3] && e[7] > v[1];
    let n = elements.len() / PER_ELEMENT;
    let Some(k) = (0..n).rev().find(|k| touches(&elements[k * PER_ELEMENT..(k + 1) * PER_ELEMENT])) else {
        return Err("nothing is drawn on it");
    };
    let e = &elements[k * PER_ELEMENT..(k + 1) * PER_ELEMENT];
    let window = |e: &[f32]| e[0] == 1.0 && e[2] < 0.0;
    if !window(e) {
        let any = (0..k).any(|j| {
            let e = &elements[j * PER_ELEMENT..(j + 1) * PER_ELEMENT];
            window(e) && touches(e)
        });
        return Err(if any { "the scene draws over the window" } else { "no window covers it" });
    }
    let Some(b) = buffers.iter().find(|b| b.layer as f32 == e[1]) else {
        return Err("the scene draws over the window");
    };
    let near = |a: f32, b: f32| (a - b).abs() < 0.01;
    if !(near(e[36], v[0]) && near(e[37], v[1]) && near(e[36] + e[38], v[2]) && near(e[37] + e[39], v[3])) {
        return Err("the window does not cover the monitor exactly");
    }
    if e[3] < 0.999 {
        return Err("the window is not at full opacity");
    }
    let mut upright = [0f32; 8];
    Affine::IDENTITY.encode(&mut upright);
    if e[44..52].iter().zip(&upright).any(|(a, b)| !near(*a, *b)) {
        return Err("the window is turned or scaled");
    }
    if e[32..36].iter().any(|c| *c >= 0.0) {
        return Err("the window is clipped");
    }
    if groups.iter().any(|(span, _)| span.contains(&(k as u32))) {
        return Err("the window is in a group with opacity or effects");
    }
    let Some(buffer) = b.buffer else {
        return Err("the window's buffer is not on the card (shared memory)");
    };
    if b.px != px || !(near(b.src[0], 0.0) && near(b.src[1], 0.0) && near(b.src[2], px.0 as f32) && near(b.src[3], px.1 as f32)) {
        return Err("the window's buffer is not the monitor's size, pixel for pixel");
    }
    Ok(SoleWindow { buffer, opaque: e[2] == -2.0 })
}

/// Where the draw list may differ from what it was when somebody last took this: places in its lists,
/// counted in floats (whole shapes, whole elements). `DrawList::compose` says it, as it knows what it
/// put together and what it left as it was; the card writes those places and the damage is looked for
/// in them alone. What is in no range is the same bit for bit and at the same place.
#[derive(Default, Clone, Debug)]
pub struct Changes {
    /// Nothing is known: anything may have changed, its length too. Without it the shapes, the
    /// elements and the stops are as many as they were, and so are the paths' points and the groups
    /// on layers; only the tile tables at the end of `points` may be longer or shorter, and then what
    /// there is of them from the first difference on is in a range.
    pub whole: bool,
    pub shapes: Vec<Range<usize>>,
    pub elements: Vec<Range<usize>>,
    pub points: Vec<Range<usize>>,
    pub stops: Vec<Range<usize>>,
    /// Pieces put somewhere else and nothing more (`DrawList::place_again`): what they are has all
    /// changed, and is in no range of `elements` nor `shapes` as the drawing says it (`differences` puts
    /// it there too, for the card); and the box of all they painted before and paint now. A list
    /// scrolled is a few of these, not two boxes for each of its letters.
    pub moved: Vec<Moved>,
    /// Some piece has more elements than it had, or fewer: the pieces made again, where in the list each
    /// was and is, in elements. Everything outside them and `moved` is what it was, further on.
    pub remade: Option<Vec<(Range<usize>, Range<usize>)>>,
}

/// See `Changes::moved`: its elements and its shapes, which no other element uses, in floats.
#[derive(Clone, Debug)]
pub struct Moved {
    pub elements: Range<usize>,
    pub shapes: Range<usize>,
    pub bounds: [f32; 4],
}

/// Where two lists of the same kind differ, in runs of whole `unit`s: looked for in the places `said`
/// alone, or everywhere if nothing is known or one is longer than the other (then, its tail too).
fn differing(old: &[f32], new: &[f32], said: Option<&[Range<usize>]>, unit: usize) -> Vec<Range<usize>> {
    let (old, new): (&[u32], &[u32]) = (bytemuck::cast_slice(old), bytemuck::cast_slice(new));
    let both = old.len().min(new.len()) / unit * unit;
    let mut places = match said {
        Some(said) if old.len() == new.len() => said.to_vec(),
        _ => Vec::from([0..both]),
    };
    places.sort_unstable_by_key(|r| r.start);
    let mut out: Vec<Range<usize>> = Vec::new();
    let mut add = |r: Range<usize>| match out.last_mut() {
        Some(o) if o.end >= r.start => o.end = o.end.max(r.end),
        _ => out.push(r),
    };
    let mut done = 0;
    for r in places {
        let (from, to) = ((r.start / unit * unit).max(done), r.end.next_multiple_of(unit).min(both));
        if to <= from {
            continue;
        }
        done = to;
        if old[from..to] == new[from..to] {
            continue;
        }
        for k in (from..to).step_by(unit) {
            if old[k..k + unit] != new[k..k + unit] {
                add(k..k + unit);
            }
        }
    }
    if new.len() > both {
        add(both..new.len());
    }
    out
}

impl Changes {
    /// A place more in one of the lists, joined to the last one if it goes on from it.
    fn add(list: &mut Vec<Range<usize>>, r: Range<usize>) {
        match list.last_mut() {
            Some(l) if l.start <= r.start && r.start <= l.end => l.end = l.end.max(r.end),
            _ if r.is_empty() => {}
            _ => list.push(r),
        }
    }

    /// Where two lists as long as each other differ, in pieces of `unit` numbers.
    fn between(was: &[f32], now: &[f32], unit: usize, at: usize, list: &mut Vec<Range<usize>>) {
        let (a, b): (&[u32], &[u32]) = (bytemuck::cast_slice(was), bytemuck::cast_slice(now));
        // (Most of it is the same: looked at a lot at a time first.)
        const LOT: usize = 1024;
        for (n, (a, b)) in a.chunks(LOT * unit).zip(b.chunks(LOT * unit)).enumerate() {
            if a == b {
                continue;
            }
            for (k, (a, b)) in a.chunks(unit).zip(b.chunks(unit)).enumerate() {
                if a != b {
                    let from = at + (n * LOT + k) * unit;
                    Changes::add(list, from..from + a.len().max(b.len()));
                }
            }
        }
    }

    /// With what had changed before and nobody had taken yet.
    fn after(mut self, was: Changes) -> Changes {
        // (Pieces made again are told from one list to the next, not over two of them.)
        let nothing = |c: &Changes| !c.whole && c.moved.is_empty() && [&c.shapes, &c.elements, &c.points, &c.stops].iter().all(|r| r.is_empty());
        if nothing(&self) {
            self.remade = was.remade;
        } else if !nothing(&was) {
            self.remade = None;
        }
        self.whole |= was.whole;
        self.moved.extend(was.moved);
        for (mine, theirs) in [(&mut self.shapes, was.shapes), (&mut self.elements, was.elements), (&mut self.points, was.points), (&mut self.stops, was.stops)] {
            if theirs.is_empty() {
                continue;
            }
            mine.extend(theirs);
            mine.sort_unstable_by_key(|r| r.start);
            let mut joined: Vec<Range<usize>> = Vec::with_capacity(mine.len());
            for r in mine.drain(..) {
                Changes::add(&mut joined, r);
            }
            *mine = joined;
        }
        self
    }
}

/// The draw list of the previous frame, to know **where** something has changed.
/// Each surface pays for presenting a frame (~0.5 ms, see P11) even if nothing
/// of its own changes: with one copy per monitor, the little ball breathing on
/// one repainted the other too. Comparing bit by bit is much cheaper than that.
/// It is also what the card holds (`Gpu::upload` is given what `differences` finds),
/// so what is the same in both is not written again.
#[derive(Default)]
pub struct PreviousFrame {
    shapes: Vec<f32>,
    shape_bounds: Vec<[f32; 4]>,
    points: Vec<f32>,
    tiles_from: usize,
    stops: Vec<f32>,
    elements: Vec<f32>,
    offscreen_groups: Vec<(Range<u32>, usize)>,
    /// Of each of the boxes `changed_rects` gave last, the element it is of: what is drawn before a
    /// glass is under it, what is drawn after is not (`still_under`).
    pub changed_of: Vec<u32>,
    /// Which shapes changed, while they are looked at: kept so as not to ask for it every frame.
    shape_changed: Vec<bool>,
    valid: bool,
}

impl PreviousFrame {
    /// What is really different of what the drawing says may be (`DrawList::take_changes`): the
    /// places the card has to be written, and where `changed_rects` looks. Exact, so never `whole`.
    /// With `check`, what differs outside those places is told: the drawing left it out.
    pub fn differences(&self, d: &DrawList, said: &Changes, check: bool) -> Changes {
        // What was only put somewhere else, by a composing after which nothing in it was made again:
        // all of it is written, without comparing it. The rest of what moved is looked at as any other.
        let apart = |a: &Range<usize>, list: &[Range<usize>]| list.iter().all(|r| r.end <= a.start || a.end <= r.start);
        let alike = self.valid && !said.whole && !check && self.shapes.len() == d.shapes.len() && self.elements.len() == d.elements.len();
        let (moved, looked): (Vec<Moved>, Vec<Moved>) = said.moved.iter().cloned().partition(|m| alike && apart(&m.elements, &said.elements) && apart(&m.shapes, &said.shapes));
        let of = |known: bool| {
            let places = |r: &'_ Vec<Range<usize>>| if known && !said.whole { Some(r.clone()) } else { None };
            let with = |r: &Vec<Range<usize>>, of: fn(&Moved) -> &Range<usize>| places(r).map(|r| r.into_iter().chain(looked.iter().map(|m| of(m).clone())).collect::<Vec<_>>());
            let and = |found: Vec<Range<usize>>, of: fn(&Moved) -> &Range<usize>| {
                if moved.is_empty() {
                    return found;
                }
                let mut all: Vec<Range<usize>> = found.into_iter().chain(moved.iter().map(|m| of(m).clone())).collect();
                all.sort_unstable_by_key(|r| r.start);
                let mut joined = Vec::with_capacity(all.len());
                all.into_iter().for_each(|r| Changes::add(&mut joined, r));
                joined
            };
            Changes {
                whole: false,
                moved: if said.remade.is_some() { said.moved.clone() } else { moved.clone() },
                remade: said.remade.clone(),
                shapes: and(differing(&self.shapes, &d.shapes, with(&said.shapes, |m| &m.shapes).as_deref(), PER_SHAPE), |m| &m.shapes),
                elements: and(differing(&self.elements, &d.elements, with(&said.elements, |m| &m.elements).as_deref(), PER_ELEMENT), |m| &m.elements),
                points: differing(&self.points, &d.points, places(&said.points).as_deref(), 1),
                stops: differing(&self.stops, &d.stops, places(&said.stops).as_deref(), 4),
            }
        };
        let found = of(true);
        if check {
            let all = of(false);
            for (what, found, all) in [("shapes", &found.shapes, &all.shapes), ("elements", &found.elements, &all.elements), ("points", &found.points, &all.points), ("stops", &found.stops, &all.stops)] {
                if found != all {
                    eprintln!("check  · the drawing did not say all of what changed: {what} {all:?}, and it found {found:?}");
                }
            }
            return all;
        }
        found
    }

    /// The boxes —in the scene plane— of what has changed since the previous
    /// frame: the one from before and the one from now, because what leaves a
    /// surface also changes it. `false` if it cannot be known element by
    /// element —something has appeared or disappeared and the indices no
    /// longer match—: then everything has changed. `c`, what `differences` found.
    pub fn changed_rects(&mut self, d: &DrawList, c: &Changes, rects: &mut Vec<[f32; 4]>) -> bool {
        rects.clear();
        self.changed_of.clear();
        fn bits(v: &[f32]) -> &[u32] {
            bytemuck::cast_slice(v)
        }
        // The bodies' tile tables at the end of `points` follow from the
        // shapes (`tile_bodies`), and so does where each starts (`a.w` of a
        // body's first shape): neither says anything the shapes do not.
        let tiles_from = d.tiles_from.min(d.points.len());
        let same_points = self.tiles_from == tiles_from && c.points.first().is_none_or(|r| r.start >= tiles_from);
        // (With pieces of another size than before, it goes by the pieces, also when the sum is the
        // same. The same layers, whatever elements are on each now.)
        let layers = |g: &[(Range<u32>, usize)]| g.iter().map(|g| g.1).collect::<Vec<_>>();
        let spliced = self.valid && c.remade.is_some() && layers(&self.offscreen_groups) == layers(&d.offscreen_groups);
        let known = !spliced
            && self.valid
            && self.shapes.len() == d.shapes.len()
            && self.tiles_from == tiles_from
            && self.stops.len() == d.stops.len()
            && self.elements.len() == d.elements.len()
            && self.offscreen_groups == d.offscreen_groups;
        // What a `pixel:` group holds is not where it is drawn: its own units, painted into its
        // picture. Its changes are its element's (whose number is what it holds), never its own boxes.
        let inner = pixel_spans(&d.offscreen_groups, &d.elements);
        if known {
            let same_stops = c.stops.is_empty();
            // A shape changes if its numbers change, or if it is a path and the points have changed.
            let shape_changed = &mut self.shape_changed;
            shape_changed.clear();
            shape_changed.resize(d.shapes.len() / PER_SHAPE, false);
            let mut any = false;
            // What only moved is in the box of its piece, and its shapes are nobody else's.
            let mut moved = vec![false; if c.moved.is_empty() { 0 } else { d.element_count() }];
            for m in &c.moved {
                moved[m.elements.start / PER_ELEMENT..m.elements.end / PER_ELEMENT].fill(true);
                shape_changed[m.shapes.start / PER_SHAPE..m.shapes.end / PER_SHAPE].fill(true);
                if m.bounds[2] > m.bounds[0] && m.bounds[3] > m.bounds[1] && !in_spans(&inner, m.elements.start / PER_ELEMENT) {
                    rects.push(m.bounds);
                    self.changed_of.push((m.elements.start / PER_ELEMENT) as u32);
                }
            }
            let pieces = rects.len();
            for k in c.shapes.iter().flat_map(|r| r.start / PER_SHAPE..r.end / PER_SHAPE) {
                let (a, b) = (&self.shapes[k * PER_SHAPE..(k + 1) * PER_SHAPE], &d.shapes[k * PER_SHAPE..(k + 1) * PER_SHAPE]);
                let differs = !shape_changed[k] && (bits(&a[..3]) != bits(&b[..3]) || bits(&a[4..]) != bits(&b[4..]));
                shape_changed[k] |= differs;
                any |= differs;
            }
            if !same_points {
                for (s, changed) in d.shapes.chunks_exact(PER_SHAPE).zip(shape_changed.iter_mut()) {
                    if s[0] as u32 == 4 {
                        (*changed, any) = (true, true);
                    }
                }
            }
            let changed = |k: f32| k >= 0.0 && shape_changed.get(k as usize).copied().unwrap_or(true);
            let mut look = |k: usize, change: bool| {
                if moved.get(k) == Some(&true) || in_spans(&inner, k) {
                    return;
                }
                let (a, b) = (&self.elements[k * PER_ELEMENT..(k + 1) * PER_ELEMENT], &d.elements[k * PER_ELEMENT..(k + 1) * PER_ELEMENT]);
                // A clip is also a shape.
                let change = change || b[32..36].iter().any(|&r| changed(r)) || (b[0] == 0.0 && !same_stops && b[15] > 0.5);
                // A body is its shapes: if only some of them changed —a drawer
                // that slides out of a bar the size of the screen—, it changed
                // where they are, before and after, and as far as their melting
                // and the body's shadow and border reach around them.
                if !change && b[0] == 0.0 {
                    let mine = b[1] as usize..b[1] as usize + b[2] as usize;
                    if mine.clone().any(|k| changed(k as f32)) {
                        let melt = mine.clone().filter_map(|k| d.shapes.get(k * PER_SHAPE + 1)).fold(0.0f32, |m, k| m.max(*k));
                        let (dx, dy) = (b[28].abs(), b[29].abs());
                        let m = melt + b[30].max(0.0) + b[23].max(0.0) + 4.0;
                        for k in mine.filter(|k| changed(*k as f32)) {
                            for r in [self.shape_bounds.get(k), d.shape_bounds.get(k)].into_iter().flatten() {
                                if r[2] > r[0] && r[3] > r[1] {
                                    rects.push([r[0] - m - dx, r[1] - m - dy, r[2] + m + dx, r[3] + m + dy]);
                                }
                            }
                        }
                    }
                }
                if change {
                    rects.push([a[4], a[5], a[6], a[7]]);
                    rects.push([b[4], b[5], b[6], b[7]]);
                }
                self.changed_of.resize(rects.len(), k as u32);
            };
            let own = c.elements.iter().flat_map(|r| r.start / PER_ELEMENT..r.end / PER_ELEMENT);
            if any || !same_stops {
                // Any element may be made of what changed, so all of them are looked at.
                let mut own = own.peekable();
                for k in 0..d.element_count() {
                    look(k, own.next_if_eq(&k).is_some());
                }
            } else {
                own.for_each(|k| look(k, true));
            }
            join_near(rects, &mut self.changed_of, pieces);
        }
        if spliced {
            self.spliced_rects(d, c, rects, &inner);
        }
        // Only what differs is copied: the rest is the same already.
        fn take(old: &mut Vec<f32>, new: &[f32], runs: &[Range<usize>]) {
            old.resize(new.len(), 0.0);
            for r in runs {
                old[r.clone()].copy_from_slice(&new[r.clone()]);
            }
        }
        take(&mut self.shapes, &d.shapes, &c.shapes);
        take(&mut self.points, &d.points, &c.points);
        take(&mut self.stops, &d.stops, &c.stops);
        take(&mut self.elements, &d.elements, &c.elements);
        // A path's box is its points', which its numbers do not say.
        if same_points && self.shape_bounds.len() == d.shape_bounds.len() {
            for k in c.shapes.iter().flat_map(|r| r.start / PER_SHAPE..r.end / PER_SHAPE) {
                if let (Some(a), Some(b)) = (self.shape_bounds.get_mut(k), d.shape_bounds.get(k)) {
                    *a = *b;
                }
            }
        } else {
            self.shape_bounds.clone_from(&d.shape_bounds);
        }
        self.tiles_from = tiles_from;
        self.offscreen_groups.clone_from(&d.offscreen_groups);
        self.valid = true;
        known || spliced
    }

    /// What `changed_rects` says when there are more elements, or fewer, and the drawing knows which
    /// pieces were made again (`Changes::remade`): where what is not the same in each was and is, and
    /// the boxes of what moved.
    fn spliced_rects(&mut self, d: &DrawList, c: &Changes, rects: &mut Vec<[f32; 4]>, inner: &[Range<u32>]) {
        // Past these, what differs in a piece is one box before and one now.
        const FEW: usize = 8;
        let mut push = |b: [f32; 4]| {
            if b[2] > b[0] && b[3] > b[1] {
                rects.push(b);
            }
        };
        c.moved.iter().filter(|m| !in_spans(inner, m.elements.start / PER_ELEMENT)).for_each(|m| push(m.bounds));
        let (shapes, elements) = (&self.shapes, &self.elements);
        let was = |k: usize| &elements[k * PER_ELEMENT..(k + 1) * PER_ELEMENT];
        let is = |k: usize| &d.elements[k * PER_ELEMENT..(k + 1) * PER_ELEMENT];
        // (What a `pixel:` group holds, before and now, has no box of the scene's: see `changed_rects`.)
        let inner_was = pixel_spans(&self.offscreen_groups, elements);
        let no_box = [0.0f32; 4];
        let was_box = |k: usize| if in_spans(&inner_was, k) { no_box } else { let e = was(k); [e[4], e[5], e[6], e[7]] };
        let is_box = |k: usize| if in_spans(inner, k) { no_box } else { let e = is(k); [e[4], e[5], e[6], e[7]] };
        for (before, now) in c.remade.iter().flatten() {
            let (mut a, mut b) = (before.start..before.end.min(elements.len() / PER_ELEMENT), now.clone());
            while !a.is_empty() && !b.is_empty() && same_element(was(a.start), is(b.start), shapes, &d.shapes) {
                (a.start, b.start) = (a.start + 1, b.start + 1);
            }
            while !a.is_empty() && !b.is_empty() && same_element(was(a.end - 1), is(b.end - 1), shapes, &d.shapes) {
                (a.end, b.end) = (a.end - 1, b.end - 1);
            }
            if a.len() == b.len() {
                let differ: Vec<(usize, usize)> = a.clone().zip(b.clone()).filter(|(i, j)| !same_element(was(*i), is(*j), shapes, &d.shapes)).collect();
                if differ.len() <= FEW {
                    for (i, j) in differ {
                        push(was_box(i));
                        push(is_box(j));
                    }
                    continue;
                }
            }
            let all = |of: &mut dyn Iterator<Item = [f32; 4]>| of.filter(|b| b[2] > b[0] && b[3] > b[1]).fold(None, |r, b| Some(union(r, b)));
            all(&mut a.map(was_box)).into_iter().for_each(&mut push);
            all(&mut b.map(is_box)).into_iter().for_each(&mut push);
        }
        // (Under which glass each is, nobody says: what came before it in the list may be gone.)
        self.changed_of.resize(rects.len(), 0);
    }

    /// The list was not composed again this round, so it is the one compared last
    /// time, element for element: nothing in it changed, and there is nothing to
    /// compare or copy. Unless what was in the atlas stopped being valid (`forget`):
    /// then, as for a list not known, all of it.
    pub fn unchanged(&mut self, rects: &mut Vec<[f32; 4]>) -> bool {
        rects.clear();
        self.changed_of.clear();
        self.valid
    }

    /// That the coming frame is not compared with this one: what was in the atlas is no longer valid.
    /// (And see `DrawList::forget_kept`.)
    pub fn forget(&mut self) {
        self.valid = false;
    }
}

/// Many boxes of what follows one another in the list, a text's letters, as those of its lines: joined
/// while the box of them all is not much more than they are. `of`, the first element of each; those before
/// `from` are left as they are.
fn join_near(rects: &mut Vec<[f32; 4]>, of: &mut Vec<u32>, from: usize) {
    const MANY: usize = 64;
    if rects.len() <= from + MANY || of.len() != rects.len() {
        return;
    }
    let area = |r: &[f32; 4]| (r[2] - r[0]).max(0.0) * (r[3] - r[1]).max(0.0);
    // (Against what they add up to, not against the box so far: that one would let itself grow.)
    let (mut last, mut sum) = (from, area(&rects[from]));
    for k in from + 1..rects.len() {
        let (both, own) = (union(Some(rects[last]), rects[k]), area(&rects[k]));
        if area(&both) <= 1.25 * (sum + own) {
            (rects[last], of[last]) = (both, of[last].min(of[k]));
            sum += own;
        } else {
            last += 1;
            (rects[last], of[last]) = (rects[k], of[k]);
            sum = own;
        }
    }
    rects.truncate(last + 1);
    of.truncate(last + 1);
}

/// Whether an element of one drawing paints what another of the next one does, each with the shapes of
/// its own: the same numbers, but for where in their lists its shapes and its clips are. (One with a
/// gradient or a path is taken as another: what it is made of is in more lists.)
fn same_element(a: &[f32], b: &[f32], shapes_a: &[f32], shapes_b: &[f32]) -> bool {
    let bits = |a: &[f32], b: &[f32]| bytemuck::cast_slice::<f32, u32>(a) == bytemuck::cast_slice::<f32, u32>(b);
    let shape = |a: f32, b: f32| {
        let of = |list: &[f32], k: f32| list.get(k as usize * PER_SHAPE..(k as usize + 1) * PER_SHAPE).map(|s| [&s[..3], &s[4..]].concat());
        matches!((of(shapes_a, a), of(shapes_b, b)), (Some(a), Some(b)) if a[0] != 4.0 && bits(&a, &b))
    };
    let body = a[0] == 0.0;
    a[0] == b[0]
        && a[2].to_bits() == b[2].to_bits()
        && (body || a[1].to_bits() == b[1].to_bits())
        && a[15] < 1.0
        && bits(&a[3..32], &b[3..32])
        && bits(&a[36..], &b[36..])
        && a[32..36].iter().zip(&b[32..36]).all(|(a, b)| (*a < 0.0 && *b < 0.0) || (*a >= 0.0 && *b >= 0.0 && shape(*a, *b)))
        && (!body || (0..a[2] as usize).all(|k| shape(a[1] + k as f32, b[1] + k as f32)))
}

/// The field being typed into, as seen by whoever paints.
#[derive(Clone, PartialEq)]
pub struct FieldView {
    pub text: usize,
    pub cursor: usize,
    pub anchor: usize,
    /// The cursor blinks.
    pub visible: bool,
    /// What an input method is composing, shown at the cursor, underlined, and
    /// not yet written; and its own cursor inside it, in bytes.
    pub preedit: Option<(std::sync::Arc<str>, usize)>,
}

/// A text that can be selected, where it was painted: what it said, how it
/// was laid out, its corner and the transform it was under, and the box that
/// clipped it (what is outside is not seen, and so not pressed).
#[derive(Clone)]
pub struct PlacedText {
    pub at: usize,
    pub text: std::sync::Arc<str>,
    pub layout: std::sync::Arc<crate::text::Layout>,
    pub origin: (f32, f32),
    pub affine: Affine,
    pub limit: Option<[f32; 4]>,
    /// Its pictures among the words: copied, each is its words.
    pub pictures: std::sync::Arc<[crate::markdown::InlinePicture]>,
}

impl PlacedText {
    /// Bytes `a` to `b` of it as they are copied: each picture among them as its words.
    pub fn copied(&self, a: usize, b: usize) -> String {
        crate::markdown::with_alts(&self.text[a..b], a, &self.pictures)
    }

    /// A point of the scene in the text's own place, from its corner.
    pub fn local(&self, x: f32, y: f32) -> (f32, f32) {
        let (x, y) = self.affine.inverse().apply(x, y);
        (x - self.origin.0, y - self.origin.1)
    }

    /// Whether a point of the scene falls on its letters.
    pub fn contains(&self, x: f32, y: f32) -> bool {
        if self.limit.is_some_and(|b| x < b[0] || y < b[1] || x > b[2] || y > b[3]) {
            return false;
        }
        let (lx, ly) = self.local(x, y);
        self.layout.lines.iter().any(|l| {
            let (a, b) = (l.cursors.first().map_or(0.0, |c| c.1), l.cursors.last().map_or(0.0, |c| c.1));
            ly >= l.top && ly < l.bottom && lx >= a.min(b) - 4.0 && lx <= a.max(b) + 4.0
        })
    }
}

/// An html document as it was drawn: where, and how its own pixels map to the scene (`--describe` tells its elements).
pub struct SeenDocument {
    pub at: usize,
    pub name: String,
    pub live_view: Option<u64>,
    pub view: std::sync::Arc<crate::html::View>,
    /// Where its top left corner is on the scene, how many of its pixels make a pixel of the scene, and how the scene
    /// moves what it draws.
    pub origin: (f32, f32),
    pub per_pixel: f32,
    pub affine: Affine,
    /// What shows of it, cut by the clips.
    pub bounds: [f32; 4],
}

/// A text as it was painted, for whoever asks what the scene says.
pub struct SeenText {
    pub at: usize,
    pub text: String,
    pub bounds: [f32; 4],
    /// Where its letters are, within that box: from the start of its widest line to
    /// its end, from its first line's top to its last's bottom. A text given a wide
    /// `width` with a word in it has a wide box and a narrow `ink` (`--layout` reads it).
    pub ink: [f32; 4],
    /// Cut out by a clip: a row scrolled out of its list. Only that row's.
    pub clipped: bool,
    /// Its left edge is where it was put: anchored and aligned to the left. A
    /// centred or right-aligned text starts wherever its words make it start.
    pub left: bool,
    /// Where it may reach with all the lines its `lines:` allows: its `ink` while
    /// it has them all (or says no `lines:`), taller while its words are fewer.
    pub room: [f32; 4],
}

#[derive(Clone)]
pub struct PlacedField {
    pub text: usize,
    pub zone: &'static str,
    pub layout: Option<std::sync::Arc<crate::text::Layout>>,
    /// Where the text starts, and how much it has scrolled so the cursor is visible.
    pub x0: f32,
    pub scroll: f32,
    /// On several lines (`lines:`): where its top is, how far it has gone up
    /// so the cursor is seen, and that it is so.
    pub y0: f32,
    pub scroll_y: f32,
    pub multi: bool,
    /// On several lines, Enter sends (and Shift+Enter writes the break): `send: enter`.
    pub enter_sends: bool,
    /// `mentions:`: each `@name` is one piece for the keys.
    pub mentions: bool,
    /// Whether what is painted are dots: then a byte of the layout is not a
    /// byte of the text, and one has to go from one to the other by letter number.
    pub secret: bool,
    /// Takes no keys: see `passive` in the language.
    pub passive: bool,
    /// `paste: logic`: a paste writes nothing; only the logic hears it.
    pub paste_to_logic: bool,
    /// The field being written in: where its cursor is drawn (x, y, width,
    /// height, on the surface), for an input method to open beside it.
    pub caret: Option<[f32; 4]>,
}

/// What a code block's «Copy» carries before its code, as a link: pressed, the
/// code goes to the clipboard and to the logic (`on("copy", …)`), not to `on("link", …)`.
pub const COPY_LINK: &str = "\u{1}copy:";

/// A link of a markdown text as it was painted: a box it takes on the
/// surface (one per line it goes over) and where it goes.
#[derive(Clone, Debug)]
pub struct PlacedLink {
    pub rect: [f32; 4],
    pub href: std::sync::Arc<str>,
    /// The box before any clip (a live document's pointer maps from it).
    pub whole: [f32; 4],
    /// A live document (`image x = html from y live`): its view and its size in CSS pixels. Not a link: the
    /// pointer, the wheel and the keys over it go to the document.
    pub live: Option<(u64, (f32, f32))>,
    /// Of a live document (which is listed seen or not, with `rect` empty when a clip cuts all of it): how far it is
    /// from being seen through the clips over it, in those clips' own sizes (0: none cuts all of it).
    pub gap: f32,
}

/// Where a live document is this frame, for what sleeps and wakes (`html_js::view`): `gap` is 0 if it is seen, else
/// how many screenfuls (of the window that hides it: a scrolled list's view) it is from being seen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LivePlace {
    pub id: u64,
    pub visible: bool,
    pub gap: f32,
}

/// How far the box `b` is from coming into `window`, in windows (0: they overlap or touch; infinite: the window has no
/// room), whichever side is farthest.
fn windows_away(b: [f32; 4], window: [f32; 4]) -> f32 {
    let (w, h) = (window[2] - window[0], window[3] - window[1]);
    if w <= 0.5 || h <= 0.5 {
        return f32::INFINITY;
    }
    let x = (window[0] - b[2]).max(b[0] - window[2]).max(0.0) / w;
    let y = (window[1] - b[3]).max(b[1] - window[3]).max(0.0) / h;
    x.max(y)
}

/// A terminal as the drawing laid it out: where its cells are, how many and
/// how big, for the render to size its screen, and to know which cell the mouse is on.
#[derive(Clone, Debug)]
pub struct PlacedTerminal {
    pub name: &'static str,
    pub zone: &'static str,
    pub origin: (f32, f32),
    pub cell: (f32, f32),
    pub cols: u16,
    pub rows: u16,
    /// Whether it should be running (`run:`), and where and what it starts.
    pub run: bool,
    pub command: Vec<String>,
    pub folder: Option<String>,
    pub env: Option<String>,
    pub colors: [[u8; 3]; 18],
}

/// The dot each letter of a secret field is painted with. It is three bytes
/// long, whatever the letter it covers: both computations come from that.
pub const MASK_DOT: &str = "•";
/// The byte of the real text that corresponds to one of the dots layout.
pub fn unmasked_byte(value: &str, in_dots: usize) -> usize {
    value.char_indices().nth(in_dots / MASK_DOT.len()).map_or(value.len(), |(i, _)| i)
}

/// How far a group's `blur: r` spreads what it holds: a gaussian of r / 2,
/// to three of those, where what is left of it is too little to see.
fn blur_spill(r: f32) -> f32 {
    r.max(0.0) * 1.5
}

/// A group with opacity, while it is being filled.
#[derive(Clone, Copy, PartialEq)]
enum OpacityGroup {
    /// No layer needed: fully opaque, or there are no layers left. It multiplies and that is it.
    Multiply(f32),
    /// Invisible: nothing inside is emitted.
    Hidden,
    Layer { alpha: f32, index: usize, first_element: usize, fx: Option<Fx> },
}

/// A stretch of the drawing that can be put together on its own: from where
/// something opens (an opacity, a fade, effects, a move, a clip) to where it
/// closes, in the order the instructions are painted. What comes after it
/// depends on how much it made, not on how it made it.
#[derive(Clone, Copy)]
struct Stretch {
    from: usize,
    to: usize,
}

/// What an instruction is to the plan of the drawing (`Plan`, `DrawList::find_stretches`).
mod part {
    use crate::scene::Instr;

    /// Opens something a stretch can go from, or closes it.
    pub const OPENS: u8 = 1;
    pub const CLOSES: u8 = 2;
    /// Opens a group that may be hidden, or closes one.
    pub const HIDES: u8 = 4;
    pub const SHOWS: u8 = 8;
    pub const EMITTER: u8 = 16;
    /// May name a text (`texts_named`).
    pub const NAMES: u8 = 32;

    pub fn of(i: &Instr) -> u8 {
        match i {
            Instr::Opacity(Some(_)) | Instr::Fade(_) | Instr::Effect(_) => OPENS | HIDES,
            Instr::Transform(Some(_)) | Instr::Clip(Some(_)) | Instr::Group { .. } => OPENS,
            Instr::Opacity(None) => CLOSES | SHOWS,
            Instr::Transform(None) | Instr::Clip(None) | Instr::Fill { .. } => CLOSES,
            Instr::Particles(_) => EMITTER,
            Instr::Text { .. } | Instr::Field(_) | Instr::Image { .. } | Instr::Html(_) | Instr::Terminal(_) => NAMES,
            _ => 0,
        }
    }
}

/// How long each of the lists a drawing makes is, at some point of it.
#[derive(Clone, Copy, PartialEq, Default)]
struct Lens {
    shapes: usize,
    shape_bounds: usize,
    points: usize,
    stops: usize,
    elements: usize,
    offscreen_groups: usize,
    particle_marks: usize,
    blend_marks: usize,
    picture_marks: usize,
    glass_marks: usize,
    glass_regions: usize,
    windows_drawn: usize,
    fields: usize,
    selectable: usize,
    links: usize,
    measurements: usize,
}

impl Lens {
    /// Where something as long as from `a` to `b` ends, starting here.
    fn plus(self, b: Lens, a: Lens) -> Lens {
        let f = |s: usize, b: usize, a: usize| s + b - a;
        Lens {
            shapes: f(self.shapes, b.shapes, a.shapes),
            shape_bounds: f(self.shape_bounds, b.shape_bounds, a.shape_bounds),
            points: f(self.points, b.points, a.points),
            stops: f(self.stops, b.stops, a.stops),
            elements: f(self.elements, b.elements, a.elements),
            offscreen_groups: f(self.offscreen_groups, b.offscreen_groups, a.offscreen_groups),
            particle_marks: f(self.particle_marks, b.particle_marks, a.particle_marks),
            blend_marks: f(self.blend_marks, b.blend_marks, a.blend_marks),
            picture_marks: f(self.picture_marks, b.picture_marks, a.picture_marks),
            glass_marks: f(self.glass_marks, b.glass_marks, a.glass_marks),
            glass_regions: f(self.glass_regions, b.glass_regions, a.glass_regions),
            windows_drawn: f(self.windows_drawn, b.windows_drawn, a.windows_drawn),
            fields: f(self.fields, b.fields, a.fields),
            selectable: f(self.selectable, b.selectable, a.selectable),
            links: f(self.links, b.links, a.links),
            measurements: f(self.measurements, b.measurements, a.measurements),
        }
    }
}

/// A body of fewer shapes than these needs no table of which reach each tile (`DrawList::table_of`).
const LEAST_SHAPES: usize = 6;

/// What a piece of the drawing is under: what is open when it starts. Each transform is already
/// the product of all those above it; each clip, the place of its shape in `shapes` and its box.
#[derive(Clone, Default)]
struct Under {
    transforms: Vec<Affine>,
    clips: Vec<(usize, [f32; 4])>,
    groups: Vec<OpacityGroup>,
}

impl Under {
    fn become_like(&mut self, o: &Under) {
        self.transforms.clone_from(&o.transforms);
        self.clips.clone_from(&o.clips);
        self.groups.clone_from(&o.groups);
    }

    fn depth(&self) -> (usize, usize, usize) {
        (self.transforms.len(), self.clips.len(), self.groups.len())
    }

    /// Whether something put together under `o` comes out the same under this; and whether this is
    /// `o` altogether. They differ in what only matters to who closes a layer —its effects, and how
    /// seen it is, unless what is under it has glass to weigh by that—.
    fn against(&self, o: &Under, glass: bool) -> (bool, bool) {
        let same_moves = self.transforms.len() == o.transforms.len()
            && self.transforms.iter().zip(&o.transforms).all(|(a, b)| a.m.map(f32::to_bits) == b.m.map(f32::to_bits) && a.t.map(f32::to_bits) == b.t.map(f32::to_bits));
        let same_clips = self.clips.len() == o.clips.len() && self.clips.iter().zip(&o.clips).all(|(a, b)| a.0 == b.0 && a.1.map(f32::to_bits) == b.1.map(f32::to_bits));
        if !same_moves || !same_clips || self.groups.len() != o.groups.len() {
            return (false, false);
        }
        let (mut alike, mut equal) = (true, true);
        for (a, b) in self.groups.iter().zip(&o.groups) {
            if a == b {
                continue;
            }
            equal = false;
            alike &= match (a, b) {
                (OpacityGroup::Layer { alpha: a, index: i, first_element: f, .. }, OpacityGroup::Layer { alpha: b, index: j, first_element: g, .. }) => i == j && f == g && (!glass || a == b),
                _ => false,
            };
        }
        (alike, equal)
    }

    /// Whether something put together under `o` is the same here but for its place: the same groups
    /// as seen, and as many clips. (A piece that closes all it opens reads only the innermost transform.)
    fn moved_from(&self, o: &Under) -> bool {
        self.clips.len() == o.clips.len()
            && self.groups.len() == o.groups.len()
            && self.groups.iter().zip(&o.groups).all(|(a, b)| match (a, b) {
                (OpacityGroup::Layer { alpha: a, .. }, OpacityGroup::Layer { alpha: b, .. }) => a.to_bits() == b.to_bits(),
                _ => a == b,
            })
    }
}

/// Whether what a piece read is what it read then (see `DrawList::holds`).
#[derive(Clone, Copy, PartialEq)]
enum Held {
    Same,
    /// Only its own groups are somewhere else.
    Moved,
    No,
}

/// What a piece of the drawing made the last time it was put together, from what and under what: a
/// stretch (`Stretch`), or the loose instructions between two. If nothing it read changed and it
/// comes in as it came in then, what it makes is what it made, number for number, only further
/// along the lists if what came before it made more or less (its own indices are moved along with
/// it, see `moved_along`): it stays where it is, or it is copied from the frame before, instead of
/// being put together again: a window's frame with an agent's light breathing in its title made all
/// of a window manager's thirty thousand instructions again, every frame, for those few.
#[derive(Default)]
struct Kept {
    /// Where it is in the walk.
    from: usize,
    to: usize,
    entry: u64,
    under: Under,
    starts: Lens,
    ends: Lens,
    facts: Vec<u32>,
    props: Vec<u32>,
    fact_values: Vec<f32>,
    prop_values: Vec<(f32, f32)>,
    keys: Vec<crate::text::WorkingKey>,
    /// Of loose instructions, the texts they name (a stretch's are in `stretch_names`).
    names: Vec<u32>,
    /// Its hidden groups (see `DrawList::hidden_ranges`).
    hidden_ranges: Vec<(u32, u32)>,
    /// Something it showed is no longer what it was (a text written, a layout that arrived).
    stale: bool,
    /// Nothing in it changes by itself: no particles, no shader that reads the time, no terminal.
    still: bool,
    /// Every body and text it starts it ends, and (`level`) it closes what it opens.
    closed: bool,
    level: bool,
    timed: bool,
    particles: bool,
    /// When an image of its own changes frame next: until then it is still.
    wake: Option<f32>,
    /// How it read the scene's clock (`Seen::clock_reads`).
    clock: (bool, f32),
    /// Its shadow, or itself, was seen cut (`Pending`).
    cut: (bool, bool),
    /// It asked how seen the layer it is on is, for its glass.
    glass: bool,
    /// It closes a layer that was open when it started: what is inside decides what it makes.
    blends: bool,
    /// How it is put somewhere else (see `Placing`).
    placing: Placing,
}

/// Where a piece's element comes from: what of it is a place in the scene's plane, and from what it
/// is worked out again when all that changed is where the piece is (`DrawList::place_again`). Of an
/// element's numbers these are places: its box (4..8), the clips that still cut it (32..36), what
/// takes the plane to its group (44..52), the width of its bevel and the taps of its picture (41 and
/// 13, out of its box), a letter's corner (36, 37: whole pixels of the card are whole ones where the
/// group is now) and a shader group's box (36..40). The rest —colours, gradients, masks, the corner
/// of a picture, a shadow's offset— is in the group's own measure, or is no place.
#[derive(Clone, Copy)]
enum Source {
    /// Its destination (36..40), grown by that much; and whether its taps go by its box.
    Dest(f32, bool),
    /// A letter of that text, and where in it.
    Glyph(u32, f32, f32),
    /// Its one shape, grown across and down; and whether it has a bevel.
    Flat(f32, f32, bool),
    /// Its shapes, and whether it has a shadow.
    Body(bool),
    /// A layer: all from that element of the piece on, grown; whether it says its group, and its box.
    Layer(u32, f32, bool, bool),
}

/// An element, a text to select or a link of a piece: from what, in which of its groups
/// (`Placing::turns`) and under which of its clips (`Placing::cuts`); 0, what the piece came in under.
#[derive(Clone, Copy)]
struct Place {
    source: Source,
    turn: u32,
    cut: u32,
}

/// A text of a piece: where its corner was to be, where it ended up on whole pixels, and whether its
/// letters are all that depends on it.
#[derive(Clone, Copy)]
struct TextPlace {
    asked: (f32, f32),
    at: (f32, f32),
    turn: u32,
    plain: bool,
}

/// What a piece left out because it was not seen, of a group and under a clip of it: the edges nearest
/// to what cut it out, in the scene's plane. While those stay outside, it is still not seen. `links`:
/// cut out by its clips alone, not by the surface. `nowhere`: there was nothing to be seen in.
#[derive(Clone, Copy)]
struct Lost {
    turn: u32,
    cut: u32,
    links: bool,
    above: f32,
    below: f32,
    left: f32,
    right: f32,
    nowhere: bool,
}

impl Lost {
    /// Closer than this to an edge, it is not told from touching it.
    const NEAR: f32 = 1.0 / 32.0;

    /// Whether all of it, moved by `d`, stays out of `o`.
    fn still(&self, d: [f32; 2], o: [f32; 4]) -> bool {
        if o[2] <= o[0] || o[3] <= o[1] {
            return true;
        }
        !self.nowhere && self.above + d[1] <= o[1] - Lost::NEAR && self.below + d[1] >= o[3] + Lost::NEAR && self.left + d[0] <= o[0] - Lost::NEAR && self.right + d[0] >= o[2] + Lost::NEAR
    }
}

/// A group a piece opens: inside which, by which instruction, its own transform and where that left it.
#[derive(Clone, Copy)]
struct Turn {
    inside: u32,
    at: u32,
    own: Affine,
    was: Affine,
}

/// A clip a piece opens: inside which, in which group, its shape (from the piece's first), and how
/// far its box goes past it.
#[derive(Clone, Copy)]
struct Cut {
    inside: u32,
    turn: u32,
    shape: u32,
    past: f32,
}

/// How to put a piece of the drawing somewhere else without working out again what it is: from what
/// each thing it made takes its place. It is worked out anew, with the same sums as the first time,
/// and not moved by adding to it: the result is the same number to the last bit, whatever the offset.
#[derive(Default)]
struct Placing {
    /// Something in it depends on where it is in a way not told here: it is put together again.
    fixed: bool,
    /// Where the lists were when it started (shapes and elements), and how many clips were open.
    base: (usize, usize),
    outer: usize,
    /// What it was under, and the surfaces there were, all of them together.
    was: Affine,
    surfaces: [f32; 4],
    /// A whole pixel of the card, in the scene's units.
    pixel: f32,
    turns: Vec<Turn>,
    cuts: Vec<Cut>,
    /// What its groups read to be where they are, and what of it nothing else of the piece reads:
    /// that written, the piece only goes somewhere else. (`stepped`: the clock among it, in steps.)
    turn_facts: Vec<u32>,
    turn_props: Vec<u32>,
    only_facts: Vec<u32>,
    only_props: Vec<u32>,
    stepped: bool,
    /// Of each shape, its group and, if its stroke was put on whole pixels, what it was before (`raws`).
    shapes: Vec<(u32, u32)>,
    raws: Vec<crate::shapes::FlatShape>,
    elements: Vec<Place>,
    texts: Vec<TextPlace>,
    selectable: Vec<Place>,
    links: Vec<(Place, [f32; 4])>,
    lost: Vec<Lost>,
    /// Something was cut out by a clip of its own group, and a picture was asked for at the size it
    /// is drawn: it can be moved, but not turned nor scaled.
    cut_out: bool,
    sized: bool,
    /// While it is made: the group and the clip that are open, and what the next element and the next shape come from.
    turn: u32,
    cut: u32,
    /// Of the clips that are open, the group each is in.
    open_cuts: Vec<u32>,
    next: Option<Source>,
    raw: Option<crate::shapes::FlatShape>,
}

impl Placing {
    fn start(&mut self, base: (usize, usize), under: &Under, size: (f32, f32), views: &[[f32; 4]], scale: f32) {
        self.pixel = 1.0 / scale.max(0.01);
        (self.fixed, self.stepped, self.cut_out, self.sized) = (false, false, false, false);
        self.turns.clear();
        self.cuts.clear();
        self.shapes.clear();
        self.raws.clear();
        self.elements.clear();
        self.texts.clear();
        self.selectable.clear();
        self.links.clear();
        self.lost.clear();
        self.open_cuts.clear();
        (self.turn, self.cut, self.next, self.raw) = (0, 0, None, None);
        (self.base, self.outer) = (base, under.clips.len());
        self.was = under.transforms.last().copied().unwrap_or(Affine::IDENTITY);
        self.surfaces = Placing::all_surfaces(size, views);
    }

    fn all_surfaces(size: (f32, f32), views: &[[f32; 4]]) -> [f32; 4] {
        views.iter().fold([0.0, 0.0, size.0, size.1], |o, v| union(Some(o), *v))
    }

    fn open_turn(&mut self, at: usize, own: Affine, was: Affine) {
        self.turns.push(Turn { inside: self.turn, at: at as u32, own, was });
        self.turn = self.turns.len() as u32;
    }

    fn close_turn(&mut self) {
        match self.turn.checked_sub(1).and_then(|k| self.turns.get(k as usize)) {
            Some(t) => self.turn = t.inside,
            None => self.fixed = true,
        }
    }

    /// The clip of that shape of the drawing, whose box goes `past` it.
    fn open_cut(&mut self, shape: usize, past: f32) {
        self.cuts.push(Cut { inside: self.cut, turn: self.turn, shape: shape.saturating_sub(self.base.0) as u32, past });
        self.open_cuts.push(self.turn);
        self.cut = self.cuts.len() as u32;
    }

    fn close_cut(&mut self) {
        self.open_cuts.pop();
        match self.cut.checked_sub(1).and_then(|k| self.cuts.get(k as usize)) {
            Some(t) => self.cut = t.inside,
            None => self.fixed = true,
        }
    }

    fn here(&self, source: Source) -> Place {
        Place { source, turn: self.turn, cut: self.cut }
    }

    /// The same for what is put on whole pixels (letters, strokes): a move of a hair may take it one further.
    fn lose_on_pixels(&mut self, b: [f32; 4], clips: &[(usize, [f32; 4])]) {
        let p = self.pixel;
        self.lose([b[0] - p, b[1] - p, b[2] + p, b[3] + p], clips, false);
    }

    /// Something left out for not being seen, in that box of the plane (`links`: for its clips alone).
    fn lose(&mut self, b: [f32; 4], clips: &[(usize, [f32; 4])], links: bool) {
        if self.fixed || b[2] <= b[0] || b[3] <= b[1] {
            return;
        }
        // What a clip of its own group cuts out goes wherever the group does; the rest is what it was cut to.
        let (mut i, mut o) = (b, if links { [f32::MIN, f32::MIN, f32::MAX, f32::MAX] } else { self.surfaces });
        for (k, (_, r)) in clips.iter().enumerate() {
            let c = if k >= self.outer && self.open_cuts.get(k - self.outer) == Some(&self.turn) { &mut i } else { &mut o };
            *c = [c[0].max(r[0]), c[1].max(r[1]), c[2].min(r[2]), c[3].min(r[3])];
        }
        if i[2] <= i[0] - Lost::NEAR || i[3] <= i[1] - Lost::NEAR {
            self.cut_out = true;
            return;
        }
        let (turn, cut) = (self.turn, self.cut);
        if self.lost.last().is_none_or(|l| (l.turn, l.cut, l.links) != (turn, cut, links)) {
            self.lost.push(Lost { turn, cut, links, above: f32::MIN, below: f32::MAX, left: f32::MIN, right: f32::MAX, nowhere: false });
        }
        let Some(l) = self.lost.last_mut() else { return };
        if o[2] <= o[0] || o[3] <= o[1] {
            l.nowhere = true;
        } else if i[3] <= o[1] {
            l.above = l.above.max(i[3]);
        } else if i[1] >= o[3] {
            l.below = l.below.min(i[1]);
        } else if i[2] <= o[0] {
            l.left = l.left.max(i[2]);
        } else if i[0] >= o[2] {
            l.right = l.right.min(i[0]);
        } else {
            self.fixed = true;
        }
    }
}

/// A text's corner on whole pixels of the card where it ends up, not only where it is written: a
/// layout's slot, a `move:` or a centring (`cx - w / 2` with an odd width) put it at half a pixel, and
/// it came out blurred and heavier (M22). Only when nothing turns or skews it: a turned text has no
/// pixel grid to sit on.
fn on_pixels((x0, y0): (f32, f32), affine: Affine, s: f32) -> (f32, f32) {
    if affine.m[1] == 0.0 && affine.m[2] == 0.0 && affine.m[0] > 0.0 && affine.m[3] > 0.0 {
        let (ax, ay) = affine.apply(x0, y0);
        let (sx, sy) = ((ax * s).round() / s, (ay * s).round() / s);
        (x0 + (sx - ax) / affine.m[0], y0 + (sy - ay) / affine.m[3])
    } else {
        (x0, y0)
    }
}

/// The lists of the frame before, to copy kept stretches from.
#[derive(Default)]
struct LastFrame {
    shapes: Vec<f32>,
    shape_bounds: Vec<[f32; 4]>,
    points: Vec<f32>,
    stops: Vec<f32>,
    elements: Vec<f32>,
    offscreen_groups: Vec<(Range<u32>, usize)>,
    particle_marks: Vec<(u32, u32)>,
    blend_marks: Vec<(u32, u8)>,
    picture_marks: Vec<(u32, u32)>,
    glass_marks: Vec<u32>,
    glass_regions: Vec<([f32; 4], Behind)>,
    windows_drawn: Vec<(usize, [f32; 4], Affine)>,
    fields: Vec<PlacedField>,
    selectable: Vec<PlacedText>,
    links: Vec<PlacedLink>,
    measurements: Vec<(PropId, f32)>,
    hidden: Vec<bool>,
}

/// What the whole drawing depends on besides facts and properties: if any of
/// it changed, no stretch is copied this frame.
#[derive(Clone, PartialEq)]
struct CopyKey {
    instrs: (usize, usize),
    size: (f32, f32),
    hud: bool,
    scale: f32,
    reduced_motion: bool,
    selected: Option<(usize, usize, usize)>,
    skip: Vec<std::ops::Range<usize>>,
    order: Option<std::sync::Arc<Vec<usize>>>,
    views: Vec<[f32; 4]>,
    window_tex: Vec<Option<WindowTex>>,
}

/// The order a drawing is painted in and what goes with it —what is not looked
/// at, where each group closes, how many emitters come before each place—,
/// worked out again only when the instructions, their order or what is asleep
/// change: making them every frame was half of putting a window manager's
/// drawing together.
#[derive(Default)]
struct Plan {
    made_for: Option<((usize, usize), Option<std::sync::Arc<Vec<usize>>>, Vec<std::ops::Range<usize>>)>,
    // `u32`: one for every instruction, in the order they are painted.
    sequence: Vec<u32>,
    asleep: Vec<bool>,
    // `u32`, not `usize`: one for every instruction (an opening's close, or none).
    closes: Vec<u32>,
    // Empty when the scene has no emitter (most): every place then has none before it.
    emitters_before: Vec<u32>,
}

/// A piece being put together, to be kept when it closes.
struct Open {
    which: usize,
    from: usize,
    to: usize,
    entry: u64,
    starts: Lens,
    under: Under,
    /// What the frame had of these before it: the piece's own are told apart.
    before: (Asides, usize, usize),
    /// Where its hidden groups start in `hidden_ranges`.
    hidden_from: usize,
}

/// What a text's layout was asked with the last time, and what came out: while all of it is the same
/// its key is the same one. A text put together again because it moved —each row of a list
/// scrolled, every frame— made its key again, with a copy of all its words, and looked its layout up
/// by them, twice.
struct TextMemo {
    /// What it said (of a `markdown:` text, the reading it comes from says it).
    text: Box<str>,
    read: Option<std::rc::Rc<crate::markdown::Read>>,
    asked: TextAsked,
    marks: Vec<TextMark>,
    /// Not held: a text nobody draws any more is let go (`text::InUse`).
    key: std::sync::Weak<LayoutKey>,
    layout: std::sync::Arc<crate::text::Layout>,
    /// `Texts::layouts_made` then.
    made: u32,
}

/// The numbers a text's layout depends on, by their bits, and the family a text of the scene says:
/// all that `text_layout_key` works out besides the words and their marks.
#[derive(PartialEq)]
struct TextAsked {
    numbers: [Option<u32>; 4],
    family: Option<Box<str>>,
}

impl TextAsked {
    fn now(style: &Style, width: &Option<Kid>, c: Ctx, texts: &[String]) -> TextAsked {
        let number = |e: &Option<Expr>| e.as_ref().map(|e| e.eval(c).to_bits());
        TextAsked {
            numbers: [width.as_ref().map(|w| w.eval(c).to_bits()), number(&style.size), number(&style.weight_of), number(&style.lines_of)],
            family: style.family_from.and_then(|t| texts.get(t.0 as usize)).map(|f| f.trim().into()),
        }
    }
}

/// What putting a piece together leaves noted besides its lists.
#[derive(Clone, Copy, Default)]
struct Asides {
    timed: bool,
    particles: bool,
    wake: Option<f32>,
    cut: (bool, bool),
    emitter: bool,
    glass: bool,
    blends: bool,
    /// (`PLEAMAR_DEBUG_CLOCK`) the clock read as it is, already noted apart.
    steady: bool,
}

/// What the walk over the instructions goes by, the same for all of it.
struct Walk<'a> {
    instrs: &'a [Instr],
    c: Ctx<'a>,
    texts: &'a [String],
    field: Option<&'a FieldView>,
    plan: &'a Plan,
    copying: bool,
}

/// A hash of numbers, by their bits: each one mixed in whole.
struct Fnv(u64);
impl Fnv {
    fn u(&mut self, v: u64) {
        self.0 = (self.0 ^ v).wrapping_mul(0x9E3779B97F4A7C15).rotate_left(29);
    }
    fn f(&mut self, v: f32) {
        self.u(v.to_bits() as u64);
    }
}

/// Where a group painted on a layer reaches (see `share_layers`).
enum Reach {
    /// It is not blended: nothing reads it.
    Nothing,
    /// Where it paints and where it is read from, in the scene's plane.
    Within([f32; 4], [f32; 4]),
    /// It cannot share its layer with anyone.
    Anywhere,
}

/// What an emitter remembers between frames.
#[derive(Clone, Copy)]
struct Emitter {
    on: bool,
    start: f32,
    stop: f32,
    at: (f32, f32),
    velocity: (f32, f32),
    seen: f32,
}

/// How `mode: screen` and `mode: multiply` blend, with premultiplied colour.
/// Screen: what is under it plus what it brings, minus their product —it only
/// lightens—; over nothing it is simply itself. Multiply: what is under it
/// times what it brings, where it covers —it only darkens—; the alpha of what
/// is under it stays, so over nothing (the desktop behind the surface, which
/// pleamar cannot see) it paints nothing instead of black.
const BLENDS: [wgpu::BlendState; 2] = [
    wgpu::BlendState {
        color: wgpu::BlendComponent { src_factor: wgpu::BlendFactor::OneMinusDst, dst_factor: wgpu::BlendFactor::One, operation: wgpu::BlendOperation::Add },
        alpha: wgpu::BlendComponent { src_factor: wgpu::BlendFactor::One, dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha, operation: wgpu::BlendOperation::Add },
    },
    wgpu::BlendState {
        color: wgpu::BlendComponent { src_factor: wgpu::BlendFactor::Dst, dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha, operation: wgpu::BlendOperation::Add },
        alpha: wgpu::BlendComponent { src_factor: wgpu::BlendFactor::Zero, dst_factor: wgpu::BlendFactor::One, operation: wgpu::BlendOperation::Add },
    },
];

/// The veil's two draws (see `fs_veil_cut` in shape.wgsl): the first keeps
/// 1 − coverage of what is there, colour and alpha alike; the second adds.
const VEIL: [wgpu::BlendState; 2] = [
    wgpu::BlendState {
        color: wgpu::BlendComponent { src_factor: wgpu::BlendFactor::Zero, dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha, operation: wgpu::BlendOperation::Add },
        alpha: wgpu::BlendComponent { src_factor: wgpu::BlendFactor::Zero, dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha, operation: wgpu::BlendOperation::Add },
    },
    wgpu::BlendState {
        color: wgpu::BlendComponent { src_factor: wgpu::BlendFactor::One, dst_factor: wgpu::BlendFactor::One, operation: wgpu::BlendOperation::Add },
        alpha: wgpu::BlendComponent { src_factor: wgpu::BlendFactor::One, dst_factor: wgpu::BlendFactor::One, operation: wgpu::BlendOperation::Add },
    },
];

/// How many instances an emitter can have: the instance number carries the
/// emitter's element as well, `element * PARTICLE_SLOTS + particle`.
pub const PARTICLE_SLOTS: u32 = 4096;

/// A group's effects, already evaluated for this frame: what goes into the
/// element that blends its layer. See `Instr::Effect` and `shape.wgsl`.
#[derive(Clone, Copy, PartialEq)]
struct Fx {
    blur: f32,
    glow: (f32, f32, Option<[f32; 3]>),
    tone: [f32; 4],
    mask: (f32, [f32; 4]),
    mode: u8,
    affine: Affine,
    /// A shader of the scene's over what it holds: its number, its eight numbers, the time.
    shader: Option<(u32, [f32; 8], f32)>,
    /// `pixel:`: what it holds is painted apart, in its own coordinates (see `PixelFx`).
    pixel: Option<PixelFx>,
}

/// A group drawn as pixel art (`pixel:`), as this frame says. What it holds is made with no
/// transform but its own children's —in the group's own units— and painted, on the card, into
/// a picture of `texels`, one texel every `cell` units (`Gpu::pixel_prepare`); the group is that
/// picture, drawn with the group's whole transform (`affine` of its `Fx`), each texel a sharp
/// square, one more all round for the outline.
#[derive(Clone, Copy, PartialEq)]
struct PixelFx {
    cell: f32,
    texels: (u32, u32),
    outline: Option<[f32; 3]>,
    /// Levels per channel, 0 none.
    levels: f32,
    /// How many clips were open outside it: what is inside is cut only by its own.
    clip_floor: usize,
}

/// The most texels a side of a `pixel:` group has: more is not pixel art.
const PIXEL_MOST: f32 = 1024.0;
/// The picture number of a `pixel:` group's element (`picture_marks`): below the workshop's
/// own and the documents' and live sources' (`html::PAGE_BASE`, `stream::PAGE_BASE`); which
/// picture it is, the element says (`pixel_key_of`).
pub const PIXEL_PAGE: u32 = 0x00C0_0000;
/// In `glass3.w` of a `pixel:` group's element, which no picture uses: it is one.
const PIXEL_MARK: f32 = 7.0;

/// Whether an element is the one that draws a `pixel:` group.
fn is_pixel_art(e: &[f32]) -> bool {
    e[0] == 1.0 && e[59] == PIXEL_MARK
}

/// Which picture of the `pixel:` cache an element draws: what its group held, in a number
/// (`DrawList::pixel_key`), kept in four slots of sixteen bits.
fn pixel_key_of(e: &[f32]) -> u64 {
    (0..4).fold(0u64, |k, i| k | ((e[52 + i] as u64 & 0xffff) << (16 * i)))
}

/// The spans of the `pixel:` groups of a list: what each holds, never painted where it is but
/// into its picture. Sorted, as the groups are.
fn pixel_spans(groups: &[(Range<u32>, usize)], elements: &[f32]) -> Vec<Range<u32>> {
    groups
        .iter()
        .filter(|(span, _)| elements.get(span.end as usize * PER_ELEMENT..(span.end as usize + 1) * PER_ELEMENT).is_some_and(is_pixel_art))
        .map(|(span, _)| span.clone())
        .collect()
}

/// The box of a `pixel:` group's texels, in its own units: what is made outside it is not seen.
fn pixel_frame(p: &PixelFx) -> [f32; 4] {
    [0.0, 0.0, p.texels.0 as f32 * p.cell, p.texels.1 as f32 * p.cell]
}

/// Whether element `k` is inside one of these spans.
fn in_spans(spans: &[Range<u32>], k: usize) -> bool {
    let k = k as u32;
    let at = spans.partition_point(|r| r.end <= k);
    spans.get(at).is_some_and(|r| r.contains(&k))
}

struct OpenBody {
    first: usize,
    n: usize,
    bounds: Option<[f32; 4]>,
    slack: f32,
    shadow: Option<Shadow>,
    /// Its shapes as they are, to know on the CPU where its edge goes: the
    /// glass needs it, since it asks the compositor to blur exactly there.
    flats: Vec<crate::shapes::FlatShape>,
    /// How much each of them melts into the ones before it (`blend:`), as the shader reads it.
    blends: Vec<f32>,
}

/// What a text says right now. Without copying anything when it does not have to: a
/// literal or a live text are borrowed; only what has to be assembled is.
/// The texts an instruction names (`TextId`s), wherever in it: what it draws can change
/// when one of them does. A picture drawn from a text (`image x { source: t }`) names it
/// too, through the workshop, which knows where each image comes from.
fn texts_named(i: &Instr, tip: &Texts, out: &mut Vec<u32>) {
    fn content(c: &Content, out: &mut Vec<u32>) {
        match c {
            Content::Literal(_) | Content::Number(..) => {}
            Content::Live(t) => out.push(t.0),
            Content::Template(pieces) => pieces_named(pieces, out),
            Content::Translated { versions, .. } => versions.iter().for_each(|v| content(v, out)),
            Content::Pick(_, options) => options.iter().for_each(|o| content(o, out)),
        }
    }
    fn pieces_named(pieces: &[Piece], out: &mut Vec<u32>) {
        for p in pieces {
            match p {
                Piece::Live(t, _) => out.push(t.0),
                Piece::Pick(_, ts, _) => out.extend(ts.iter().map(|t| t.0)),
                Piece::Optional(inner) | Piece::Span(inner) => pieces_named(inner, out),
                Piece::Same(a, b) => {
                    pieces_named(a, out);
                    pieces_named(b, out);
                }
                Piece::Literal(_) | Piece::Number(..) | Piece::TimeSpan(_) | Piece::Name(..) | Piece::Empty => {}
            }
        }
    }
    match i {
        Instr::Text { content: c, style, .. } => {
            content(c, out);
            out.extend(style.family_from.map(|t| t.0));
        }
        Instr::Field(f) => {
            let FieldInstr { text, placeholder, style, .. } = &**f;
            out.push(text.0);
            content(placeholder, out);
            out.extend(style.family_from.map(|t| t.0));
        }
        Instr::Image { image, .. } => out.extend(tip.image_text(image.0 as usize)),
        Instr::Html(h) => {
            out.extend(tip.image_text(h.image.0 as usize));
            if let Some(k) = &h.style {
                content(k, out);
            }
        }
        Instr::Terminal(t) => {
            for c in [&t.folder, &t.env].into_iter().flatten() {
                content(c, out);
            }
        }
        _ => {}
    }
}

fn markdown_options(style: &Style) -> crate::markdown::Options {
    let picture_lines = style.images.map_or(0, |h| (h / (style.px * style.line_height)).ceil().max(1.0) as u32);
    crate::markdown::Options { picture_lines, boxed: style.code_block.is_some(), paragraph: style.paragraph.is_some(), list_indent: style.list_indent }
}

type TextMark = (u32, u32, Option<[f32; 3]>, u8);

fn text_marks(text: &str, style: &Style, c: Ctx) -> Vec<TextMark> {
    let color = |col: &Color| [col[0].eval(c), col[1].eval(c), col[2].eval(c)];
    // `mark from..to, …`: its bytes as they are now, on whole letters.
    let marks: Vec<(u32, u32, Option<[f32; 3]>, u8)> = style
        .marks
        .iter()
        .filter_map(|m| {
            let edge = |e: &crate::scene::Expr| {
                let mut k = (e.eval(c).max(0.0) as usize).min(text.len());
                while !text.is_char_boundary(k) {
                    k -= 1;
                }
                k as u32
            };
            let (a, b) = (edge(&m.from), edge(&m.to));
            (a < b).then(|| (a, b, m.color.as_ref().map(color), m.look))
        })
        .collect();
    marks
}

/// Drawing and a detached row ask the workshop for precisely the same layout.
fn text_layout_key(text: &str, style: &Style, width: &Option<Kid>, c: Ctx, texts: &[String], marks: &[TextMark],
                   md_marks: &[(u32, u32, u8)], md_blocks: &[crate::markdown::Block], md_inline: &[crate::markdown::InlinePicture]) -> LayoutKey {
    // The marks that change how it is laid out: the markdown's and the scene's.
    let looks: Vec<(u32, u32, u8)> = marks.iter().filter(|m| m.3 != 0).map(|m| (m.0, m.1, m.3)).collect();
    let laid: Vec<(u32, u32, u8)> = md_marks.iter().filter(|m| m.2 & crate::markdown::LOOKS != 0).map(|m| (m.0, m.1, m.2 & crate::markdown::LOOKS)).collect();
    let laid = crate::markdown::merged(text.len(), &laid, &looks);
    let key = if laid.is_empty() {
        LayoutKey::new(text, style, width.as_ref().map(|w| w.eval(c)))
    } else {
        LayoutKey::marked(text.to_string(), laid, style, width.as_ref().map(|w| w.eval(c)))
    };
    let key = key.paragraphed(style.paragraph.filter(|_| style.markdown)).blocked(md_blocks.to_vec()).pictured(md_inline);
    // A size that changes, at the value it has now (whole quarter
    // pixels while it glides: a size that glides does not shape a new layout each frame).
    let key = match &style.size {
        // (Only numbers written, with `live values`: exactly, as a constant size is.)
        Some(e) if style.size_exact => key.sized(e.eval(c)),
        // Still (facts, or properties at rest: a token, a size shared with a unit): exactly, as the
        // same number written would be.
        Some(e) if at_rest(e, c) => key.sized(e.eval(c)),
        Some(e) => key.sized((e.eval(c) * 4.0).round().max(4.0) / 4.0),
        None => key,
    };
    // A family from a text (`family: face`), as it says now.
    let key = match style.family_from {
        Some(t) => key.familied(texts.get(t.0 as usize).map(|f| f.trim()).filter(|f| !f.is_empty()).map(crate::scene::intern)),
        None => key,
    };
    let key = match &style.weight_of {
        Some(e) if style.weight_exact => key.weighted(e.eval(c) as u16),
        Some(e) => key.weighted((e.eval(c) / 100.0).round().clamp(1.0, 9.0) as u16 * 100),
        None => key,
    };
    // How many lines, if it changes (`lines: if(open, 12, 2)`): whole ones, and
    // none or fewer is as many as it has.
    let key = match &style.lines_of {
        Some(e) => key.lined(Some(e.eval(c).round()).filter(|n| *n >= 1.0).map(|n| n.min(10_000.0) as usize)),
        None => key,
    };
    key
}

/// Whether every property `e` reads is where it is going, and still.
fn at_rest(e: &Expr, c: Ctx) -> bool {
    let (mut props, mut facts) = (Vec::new(), Vec::new());
    e.inputs(&mut props, &mut facts);
    props.iter().all(|&p| c.props.get(p as usize).is_none_or(|a| a.v == 0.0 && a.x == a.target))
}

pub(crate) fn measured_key(instr: &Instr, c: Ctx, texts: &[String]) -> LayoutKey {
    let Instr::Text { content, style, width, .. } = instr else { unreachable!() };
    let source = content_text(content, c, texts);
    let key = |text: &str, marks: &[_], blocks: &[_], inline: &[_]| {
        text_layout_key(text, style, width, c, texts, &text_marks(text, style, c), marks, blocks, inline)
    };
    if style.markdown {
        let md = crate::markdown::read(&source, markdown_options(style));
        key(&md.text, &md.marks, &md.blocks, &md.inline)
    } else if let Some((text, pics)) = crate::markdown::plain_pictures(&source) {
        key(&text, &[], &[], &pics)
    } else {
        key(&source, &[], &[], &[])
    }
}

pub fn content_text<'t>(content: &'t Content, c: Ctx, texts: &'t [String]) -> std::borrow::Cow<'t, str> {
    use std::borrow::Cow;
    match content {
        Content::Literal(t) => Cow::Borrowed(t.as_str()),
        Content::Live(id) => Cow::Borrowed(texts.get(id.0 as usize).map_or("", String::as_str)),
        Content::Number(e, decimals, after) => Cow::Owned(format!("{:.*}{after}", *decimals as usize, e.eval_written(c, *decimals))),
        Content::Template(pieces) => {
            let mut assembled = String::new();
            Piece::write_into(pieces, c, texts, &mut assembled);
            Cow::Owned(assembled)
        }
        // The version of the language the `locale` fact says.
        Content::Translated { locale, versions } => {
            if let Some(s) = c.seen {
                s.fact(locale.0 as usize);
            }
            let k = (c.facts[locale.0 as usize].round().max(0.0) as usize).min(versions.len().saturating_sub(1));
            content_text(&versions[k], c, texts)
        }
        Content::Pick(i, options) => match options.get(crate::scene::pick_index(i.eval(c), options.len())) {
            Some(o) => content_text(o, c, texts),
            None => Cow::Borrowed(""),
        },
    }
}

/// What a glass says besides being glass, in its slots: how thick it is
/// (`uv.w`), towards its light and its dome (`glass2`), its dispersion and
/// its ripple (`glass3`), and its frost, smoke and milk. The light goes as a direction from
/// the centre of the shape, which is what the shader wants: one per shape.
fn glass_options(e: &mut [f32], g: Option<&crate::scene::Glass>, b: [f32; 4], c: Ctx) {
    let Some(g) = g else { return };
    let centre = ((b[0] + b[2]) * 0.5, (b[1] + b[3]) * 0.5);
    e[43] = g.refraction.eval(c);
    if let Some((x, y)) = &g.shine {
        let (dx, dy) = (x.eval(c) - centre.0, y.eval(c) - centre.1);
        // In steps of 2°: a light that follows the pointer changes the glass
        // every few pixels it moves, not on every one —each change is the
        // whole body painted again, and a bar round the screen is the
        // screen—. Its edges brighten or dim by a hair at each step.
        const STEP: f32 = std::f32::consts::TAU / 180.0;
        let (dx, dy) = if dx * dx + dy * dy > 1.0 {
            let a = (dy.atan2(dx) / STEP).round() * STEP;
            (a.cos(), a.sin())
        } else {
            (0.0, -1.0)
        };
        e[52..55].copy_from_slice(&[dx, dy, 1.0]);
    }
    e[55] = g.dome.eval(c);
    e[56..58].copy_from_slice(&[g.dispersion.eval(c), g.ripple.eval(c)]);
    // In the slots a body and a loose shape leave free: its frost (`border.w`,
    // −1 auto), its smoke and its milk (`dest.zw`, which only a texture and
    // a gradient's first two use).
    e[27] = g.frost.eval(c);
    e[38] = g.smoke.eval(c);
    e[39] = g.milk.eval(c);
    // Its own slot (`glass4`): tint, saturation, mirror, highlight.
    e[60..64].copy_from_slice(&[g.tint.eval(c), g.vivid.eval(c), g.mirror.eval(c), g.highlight.eval(c)]);
}

/// The box, in the scene's plane, outside which a shape (as `FlatShape::encode`
/// wrote it) measures more than `reach` in the shader: its own box grown by
/// that much in its own units, which an ellipse squashed by its scale and a
/// group that stretches more one way than the other need more of. `None`: a
/// shape that does not exist.
fn shape_reach(s: &[f32], reach: f32) -> Option<[f32; 4]> {
    let (kind, stroke, cx, cy, mx, my, radius, rotation, ex, ey) = (s[0] as u32, s[2], s[4], s[5], s[6], s[7], s[8], s[9], s[10], s[11]);
    let factor = s[18];
    if factor <= 1e-4 {
        return Some([f32::MIN, f32::MIN, f32::MAX, f32::MAX]);
    }
    let mut m = reach / factor;
    let (hx, hy) = match kind {
        0 => {
            m *= ex.abs().max(ey.abs()) / ex.abs().min(ey.abs()).max(1e-4);
            (radius * ex.abs(), radius * ey.abs())
        }
        1 => {
            if mx < 0.5 || my < 0.5 {
                return None;
            }
            (mx, my)
        }
        2 => (radius, radius),
        3 => {
            let l = mx.hypot(my);
            (l, l)
        }
        _ => (mx.abs(), my.abs()),
    };
    let (mut hx, mut hy) = (hx + stroke.max(0.0) * 0.5 + m, hy + stroke.max(0.0) * 0.5 + m);
    if rotation != 0.0 {
        let r = hx.hypot(hy);
        (hx, hy) = (r, r);
    }
    if !(hx.is_finite() && hy.is_finite()) || hx > 1e7 || hy > 1e7 {
        return Some([f32::MIN, f32::MIN, f32::MAX, f32::MAX]);
    }
    let inverse = crate::shapes::Affine { m: [s[12], s[13], s[14], s[15]], t: [s[16], s[17]] };
    Some(inverse.inverse().bounds([cx - hx, cy - hy, cx + hx, cy + hy]))
}

/// Whether a clip (its shape's floats) covers this box of the scene whole, with every pixel of it
/// well past the clip's soft edge: a filled box, neither it nor what it is in turned. The distance to
/// a rounded box grows outwards from its middle, so the corner farthest from it says it for all.
fn holds(s: &[f32], b: [f32; 4]) -> bool {
    // Half a real pixel, at a quarter of a pixel to a unit: more than any surface needs.
    const PAST: f32 = 2.0;
    let (kind, stroke, cx, cy, mx, my, radius, turn) = (s[0], s[2], s[4], s[5], s[6], s[7], s[8], s[9]);
    let (t0, t1) = (&s[12..16], &s[16..20]);
    // (A stepped box, `s[10]`, is left to the shader: its steps go out past the rounding.)
    if kind != 1.0 || stroke > 0.0 || mx < 0.5 || my < 0.5 || turn != 0.0 || t0[1] != 0.0 || t0[2] != 0.0 || s[10] > 0.0 {
        return false;
    }
    let far = |from: f32, to: f32, k: f32, t: f32, c: f32| (from * k + t - c).abs().max((to * k + t - c).abs());
    let (x, y) = (far(b[0], b[2], t0[0], t1[0], cx) - mx + radius, far(b[1], b[3], t0[3], t1[1], cy) - my + radius);
    let d = x.max(0.0).hypot(y.max(0.0)) + x.max(y).min(0.0) - radius;
    d * t1[2] <= -PAST
}

/// Whether all of that rectangle of the scene's plane is so deep inside the
/// hole of an outline round a box or an ellipse that the outline measures more
/// than `reach` everywhere in it. What is that deep in is convex (in the
/// shape's own units, and so in the plane's), so its four corners say it.
fn deep_in_hole(s: &[f32], r: [f32; 4], reach: f32) -> bool {
    let (kind, stroke, cx, cy, mx, my, radius, rotation, ex, ey, factor) = (s[0] as u32, s[2], s[4], s[5], s[6], s[7], s[8], s[9], s[10], s[11], s[18]);
    // A stepped box (its steps in `ex`) is measured otherwise: said nothing about.
    if factor <= 1e-4 || (kind == 1 && ex > 0.0) {
        return false;
    }
    let need = -(stroke * 0.5 + reach / factor);
    let (sn, cs) = rotation.sin_cos();
    [(r[0], r[1]), (r[2], r[1]), (r[0], r[3]), (r[2], r[3])].iter().all(|&(x, y)| {
        let (x, y) = (s[12] * x + s[13] * y + s[16], s[14] * x + s[15] * y + s[17]);
        let (qx, qy) = (x - cx, y - cy);
        let (px, py) = if rotation == 0.0 { (qx, qy) } else { (cs * qx + sn * qy, -sn * qx + cs * qy) };
        let d = match kind {
            0 => ((px / ex).hypot(py / ey) - radius) * ex.abs().min(ey.abs()),
            _ => {
                let (qx, qy) = (px.abs() - mx + radius, py.abs() - my + radius);
                qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - radius
            }
        };
        d < need
    })
}

/// The width of a glass's bevel: a third of its short side, not going over 30 px.
fn bevel_for(bounds: [f32; 4]) -> f32 {
    ((bounds[2] - bounds[0]).min(bounds[3] - bounds[1]) * 0.33).clamp(4.0, 30.0)
}

/// Below this, a glass can barely be seen and no blur is requested.
const GLASS_VISIBLE: f32 = 0.3;
/// The height of each strip of the blur region, in logical pixels.
const STRIP: f32 = 2.0;

/// The silhouette of a shape as rectangles, **centred at the origin**: strips
/// of 2 px, and in each one the spans that fall inside. The region requested
/// from the compositor is made of rectangles; with the whole box, around a
/// round little ball one could see the corners of a blurred square. Identical
/// consecutive rows —the straight sides of a card— are merged into one.
///
/// At the origin because what almost always changes about a shape is where it
/// is: that way, a little ball that travels is not measured again, only shifted.
/// What the shader's `smooth_min` says: the distance of two shapes that melt by `k`.
fn smooth_min(a: f32, b: f32, k: f32) -> f32 {
    const FAR: f32 = 1e6;
    if k < 0.5 || a > FAR * 0.5 || b > FAR * 0.5 {
        return a.min(b);
    }
    let h = (k - (a - b).abs()).max(0.0) / k;
    a.min(b) - h * h * k * 0.25
}

fn neck_key(flats: &[crate::shapes::FlatShape], blends: &[f32]) -> u64 {
    use std::hash::Hasher;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for (p, k) in flats.iter().zip(blends) {
        h.write_u8(p.kind);
        for v in [p.cx, p.cy, p.mx, p.my, p.radius, p.rotation, p.ex, p.ey, p.stroke, p.steps, p.affine.m[0], p.affine.m[1], p.affine.m[2], p.affine.m[3], p.affine.t[0], p.affine.t[1], *k] {
            h.write_u32(v.to_bits());
        }
    }
    h.finish() | 1
}

/// The strips of the necks of a body: the pixels its shapes cover only once they are melted (the
/// shader folds `smooth_min` over the shapes, each with its own `blend`), which none of the shapes
/// cover by itself. Looked for only where a shape and the ones before it are both within the
/// reach of its `blend`; the rest of the body is the shapes' own strips. Paths are not looked at
/// (their points are somewhere else), and neither is a body where that place is huge.
fn blend_necks(flats: &[crate::shapes::FlatShape], blends: &[f32]) -> Vec<[f32; 4]> {
    // The most it is worth looking at: a body of a few shapes and a join of a few thousand pixels, once (it is kept
    // while the shapes do not change). A bigger one keeps the shapes' own strips, as before.
    const MOST_PIXELS: f32 = 60_000.0;
    const MOST_SHAPES: usize = 16;
    if flats.len() < 2 || flats.len() > MOST_SHAPES || flats.len() != blends.len() || flats.iter().any(|p| p.kind == 4) {
        return Vec::new();
    }
    let bounds: Vec<Option<[f32; 4]>> = flats.iter().map(|p| p.bounds()).collect();
    let grow = |b: [f32; 4], k: f32| [b[0] - k, b[1] - k, b[2] + k, b[3] + k];
    let mut before: Option<[f32; 4]> = None;
    let mut place: Option<[f32; 4]> = None;
    for (i, b) in bounds.iter().enumerate() {
        let Some(b) = *b else { continue };
        if i > 0 && blends[i] >= 0.5 {
            if let Some(prev) = before {
                let (a, c) = (grow(prev, blends[i]), grow(b, blends[i]));
                let r = [a[0].max(c[0]), a[1].max(c[1]), a[2].min(c[2]), a[3].min(c[3])];
                if r[2] > r[0] && r[3] > r[1] {
                    place = Some(place.map_or(r, |q| [q[0].min(r[0]), q[1].min(r[1]), q[2].max(r[2]), q[3].max(r[3])]));
                }
            }
        }
        before = Some(before.map_or(b, |q| [q[0].min(b[0]), q[1].min(b[1]), q[2].max(b[2]), q[3].max(b[3])]));
    }
    let Some(place) = place else { return Vec::new() };
    let (x0, y0, x1, y1) = (place[0].floor(), place[1].floor(), place[2].ceil(), place[3].ceil());
    if (x1 - x0) * (y1 - y0) > MOST_PIXELS {
        return Vec::new();
    }
    // Each shape only counts where it can reach: past its box and the reach of the melt it has no say.
    let reach = blends.iter().fold(0.0f32, |m, k| m.max(*k));
    let near: Vec<Option<[f32; 4]>> = bounds.iter().map(|b| b.map(|b| grow(b, reach + 1.0))).collect();
    let mut strips: Vec<[f32; 4]> = Vec::new();
    let mut y = y0;
    while y < y1 {
        let mut run: Option<f32> = None;
        let mut x = x0;
        while x <= x1 {
            let neck = x < x1 && {
                let (px, py) = (x + 0.5, y + 0.5);
                let (mut folded, mut alone) = (1e6f32, f32::MAX);
                for ((p, k), n) in flats.iter().zip(blends).zip(&near) {
                    if !n.is_some_and(|n| px >= n[0] && px <= n[2] && py >= n[1] && py <= n[3]) {
                        continue;
                    }
                    let d = p.distance(px, py);
                    alone = alone.min(d);
                    folded = smooth_min(folded, d, *k);
                }
                folded < 0.0 && alone >= 0.0 && alone != f32::MAX
            };
            match (neck, run) {
                (true, None) => run = Some(x),
                (false, Some(from)) => {
                    // The same run on the row above is the same strip, taller.
                    match strips.last_mut() {
                        Some(last) if last[0] == from && last[2] == x && last[3] == y => last[3] = y + 1.0,
                        _ => strips.push([from, y, x, y + 1.0]),
                    }
                    run = None;
                }
                _ => {}
            }
            x += 1.0;
        }
        y += 1.0;
    }
    strips
}

fn strips_of(p: &crate::shapes::FlatShape, points: &[f32]) -> Vec<[f32; 4]> {
    let mut strips: Vec<[f32; 4]> = Vec::new();
    let Some(bounds) = p.bounds() else { return strips };
    // A rounded box or an ellipse, filled, not rotated or skewed: the width of
    // each row has a formula, and there is no need to search for it. It is what
    // makes a card that grows as it opens not cost a millisecond per frame.
    let m = p.affine.m;
    // (A stepped box is searched for: its steps are not the rounding's formula.)
    if (p.kind == 0 || p.kind == 1) && p.steps == 0.0 && p.rotation == 0.0 && p.stroke == 0.0 && m[1] == 0.0 && m[2] == 0.0 && m[0] > 0.0 && m[3] > 0.0 {
        let (sx, sy) = (m[0], m[3]);
        // Half height and, for each height from the centre, half width: in local.
        let (half_height, half_width): (f32, Box<dyn Fn(f32) -> f32>) = if p.kind == 1 {
            let r = p.radius.clamp(0.0, p.mx.min(p.my));
            let (mx, my) = (p.mx, p.my);
            (my, Box::new(move |y: f32| {
                let dy = y.abs() - (my - r);
                if dy <= 0.0 { mx } else { mx - r + (r * r - dy * dy).max(0.0).sqrt() }
            }))
        } else {
            let (a, b) = (p.radius * p.ex, p.radius * p.ey);
            (b, Box::new(move |y: f32| a * (1.0 - (y / b).powi(2)).max(0.0).sqrt()))
        };
        let (y0, y1) = (-half_height * sy, half_height * sy);
        let mut y = (y0 / STRIP).floor() * STRIP;
        while y < y1 {
            // The width at mid strip, as when it is searched for.
            let half = half_width(((y + STRIP * 0.5) / sy).clamp(-half_height, half_height)) * sx;
            if half > 0.25 {
                let (a, b) = ((-half).floor(), half.ceil());
                match strips.last_mut() {
                    Some(f) if f[0] == a && f[2] == b && f[3] == y => f[3] = y + STRIP,
                    _ => strips.push([a, y, b, y + STRIP]),
                }
            }
            y += STRIP;
        }
        return strips;
    }
    let inside = |x: f32, y: f32| p.distance_with(x, y, points) < 0.0;
    // Where it changes from outside to inside between a and b: by bisection, to a quarter of a pixel.
    let edge = |mut a: f32, mut b: f32, y: f32, entering: bool| {
        while b - a > 0.25 {
            let m = (a + b) * 0.5;
            if inside(m, y) == entering { b = m } else { a = m }
        }
        if entering { a } else { b }
    };
    let step = 3.0;
    let mut y = (bounds[1] / STRIP).floor() * STRIP;
    let mut row: Vec<(f32, f32)> = Vec::new();
    while y < bounds[3] {
        let yc = y + STRIP * 0.5;
        row.clear();
        let mut x = bounds[0];
        let mut start: Option<f32> = inside(x, yc).then_some(x);
        while x < bounds[2] {
            let next = (x + step).min(bounds[2]);
            let is_in = inside(next, yc);
            match (start, is_in) {
                (None, true) => start = Some(edge(x, next, yc, true)),
                (Some(a), false) => {
                    row.push((a, edge(x, next, yc, false)));
                    start = None;
                }
                _ => {}
            }
            x = next;
        }
        if let Some(a) = start {
            row.push((a, bounds[2]));
        }
        for &(a, b) in &row {
            let (a, b) = (a.floor(), b.ceil());
            // The row above with the same span, touching this one: it gets extended.
            match strips.iter_mut().rev().take(row.len() + 2).find(|f| f[0] == a && f[2] == b && f[3] == y) {
                Some(f) => f[3] = y + STRIP,
                None => strips.push([a, y, b, y + STRIP]),
            }
        }
        y += STRIP;
    }
    strips
}

/// A filled rounded box or ellipse, not rotated or skewed, centred at `(ox, oy)` on the surface, as rows one pixel tall on the surface's own
/// pixels: in each row, the whole pixels that are inside the shape from the top of the row to its bottom. Rounded inwards, so the blur the
/// compositor puts behind it never shows outside the edge (the edge's antialiased pixel, half glass, covers the little it leaves out); a
/// pixel tall, so a small corner is a curve and not a staircase of two-pixel steps. The straight sides merge into one rectangle, as in
/// `strips_of`. Any other shape is `None`, and is searched for by `strips_of`.
fn rows_on_pixels(p: &crate::shapes::FlatShape, ox: f32, oy: f32) -> Option<Vec<[f32; 4]>> {
    let m = p.affine.m;
    if !((p.kind == 0 || p.kind == 1) && p.steps == 0.0 && p.rotation == 0.0 && p.stroke == 0.0 && m[1] == 0.0 && m[2] == 0.0 && m[0] > 0.0 && m[3] > 0.0) {
        return None;
    }
    let (sx, sy) = (m[0], m[3]);
    let (half_height, half_width): (f32, Box<dyn Fn(f32) -> f32>) = if p.kind == 1 {
        let r = p.radius.clamp(0.0, p.mx.min(p.my));
        let (mx, my) = (p.mx, p.my);
        (my, Box::new(move |y: f32| {
            let dy = y.abs() - (my - r);
            if dy <= 0.0 { mx } else { mx - r + (r * r - dy * dy).max(0.0).sqrt() }
        }))
    } else {
        let (a, b) = (p.radius * p.ex, p.radius * p.ey);
        (b, Box::new(move |y: f32| a * (1.0 - (y / b).powi(2)).max(0.0).sqrt()))
    };
    let mut rows: Vec<[f32; 4]> = Vec::new();
    let bottom = oy + half_height * sy;
    let mut y = (oy - half_height * sy).ceil();
    while y + 1.0 <= bottom + 1e-3 {
        // The narrowest of the row is at its end further from the centre.
        let (ya, yb) = ((y - oy) / sy, (y + 1.0 - oy) / sy);
        let far = if ya.abs() > yb.abs() { ya } else { yb };
        let half = half_width(far.clamp(-half_height, half_height)) * sx;
        let (a, b) = ((ox - half).ceil(), (ox + half).floor());
        if b > a {
            match rows.last_mut() {
                Some(f) if f[0] == a && f[2] == b && f[3] == y => f[3] = y + 1.0,
                _ => rows.push([a, y, b, y + 1.0]),
            }
        }
        y += 1.0;
    }
    Some(rows)
}

fn union(a: Option<[f32; 4]>, b: [f32; 4]) -> [f32; 4] {
    a.map_or(b, |a| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])])
}

/// Something that looks cut and has not been reported yet: the worst seen and
/// how to tell it. It is not reported as soon as it is seen —a card that opens
/// sticks out further every frame, and the first pixel is not the one that
/// needs fixing—, but when the count stops growing or the scene goes still.
/// And if it stops being cut, it was just passing through: then it is never
/// reported.
#[derive(Default)]
struct Pending {
    /// The worst of this episode, which is what says whether the thing keeps
    /// growing, and the worst of THIS frame, which is what sets the text when
    /// several things are cut at once.
    worst: f32,
    worst_now: f32,
    message: Option<String>,
    not_growing: u8,
    /// How many frames in a row it has been cut. A live scene —one that
    /// breathes— never goes still, so waiting for rest would mean never
    /// reporting it: after three seconds cut, it was not just passing through.
    seen: u16,
    this_frame: bool,
    told: bool,
}

impl Pending {
    fn note(&mut self, worst: f32, message: impl FnOnce() -> String) {
        self.this_frame = true;
        if worst > self.worst {
            self.worst = worst;
            self.not_growing = 0;
        }
        // The text is the one from NOW, not the one from the peak: a card that
        // opens goes past the top edge and ends up sticking out at the bottom,
        // and what needs fixing is the latter. It is redone four times per
        // second, and it is told by the worst of those cut in that frame.
        if worst >= self.worst_now {
            self.worst_now = worst;
            if self.message.is_none() || self.seen % 15 == 14 {
                self.message = Some(message());
            }
        }
    }
    /// When closing the frame: what is no longer cut is forgotten. And what has
    /// gone a quarter of a second without growing is reported now, if it is of
    /// the kind that can be reported early. **A shape is not**: crossing an
    /// edge on the way is normal —a card that opens rises past the edge and
    /// comes back—, so those are only mentioned when the scene goes still and
    /// what is cut is what stays in view.
    fn end_frame(&mut self, can_report_early: bool) -> Option<String> {
        self.worst_now = 0.0;
        if !std::mem::take(&mut self.this_frame) {
            self.message = None;
            self.worst = 0.0;
            self.not_growing = 0;
            self.seen = 0;
            return None;
        }
        self.seen = self.seen.saturating_add(1);
        self.not_growing = self.not_growing.saturating_add(1);
        if (can_report_early && self.not_growing >= 15) || self.seen >= 180 {
            return self.flush();
        }
        None
    }
    fn flush(&mut self) -> Option<String> {
        let message = self.message.take()?;
        self.told = true;
        Some(message)
    }
}

impl DrawList {
    /// The boxes (in the scene's plane) where these pictures of their own are drawn now: what a
    /// live source's new frame changes, and nothing else.
    /// What of each picture of `pages` (a document's strip) is on the screen, in the picture's own pixels: what the
    /// element is drawn as (its box cut by the surface and the clips) taken back through its transform. Not a
    /// picture drawn inside a `pixel:` group, nor one with a transform that cannot be inverted: all of it.
    pub fn pictures_seen(&self, pages: impl Fn(u32) -> bool) -> Vec<(u32, [u32; 4])> {
        let mut out: Vec<(u32, [u32; 4])> = Vec::new();
        for (at, page) in self.picture_marks.iter().filter(|(_, p)| pages(*p)) {
            let Some(e) = self.elements.get(*at as usize * PER_ELEMENT..*at as usize * PER_ELEMENT + 52) else { continue };
            let (d, uv, c) = ([e[36], e[37], e[38], e[39]], [e[40], e[41], e[42], e[43]], [e[4], e[5], e[6], e[7]]);
            let whole = [uv[0] as u32, uv[1] as u32, (uv[0] + uv[2]).ceil() as u32, (uv[1] + uv[3]).ceil() as u32];
            // The inverse is what the element carries: from the surface back to the box it was made in.
            let inv = Affine { m: [e[44], e[45], e[46], e[47]], t: [e[48], e[49]] };
            let own = inv.bounds(c);
            let (sx, sy) = (uv[2] / d[2].max(0.001), uv[3] / d[3].max(0.001));
            let mut r = [((own[0] - d[0]) * sx + uv[0]).floor(), ((own[1] - d[1]) * sy + uv[1]).floor(), ((own[2] - d[0]) * sx + uv[0]).ceil(), ((own[3] - d[1]) * sy + uv[1]).ceil()];
            r = [r[0].max(whole[0] as f32), r[1].max(whole[1] as f32), r[2].min(whole[2] as f32), r[3].min(whole[3] as f32)];
            let r = if r.iter().all(|v| v.is_finite()) && r[2] > r[0] && r[3] > r[1] { [r[0] as u32, r[1] as u32, r[2] as u32, r[3] as u32] } else { whole };
            // The same strip drawn twice: what is seen of either.
            match out.iter_mut().find(|o| o.0 == *page) {
                Some(o) => o.1 = [o.1[0].min(r[0]), o.1[1].min(r[1]), o.1[2].max(r[2]), o.1[3].max(r[3])],
                None => out.push((*page, r)),
            }
        }
        out
    }

    /// Where every live document of the drawing is, seen or not: what is on the surface or a popup and no clip cuts
    /// entirely is seen; the rest say how far they are from it.
    pub fn live_places(&self) -> Vec<LivePlace> {
        self.links
            .iter()
            .filter_map(|l| {
                let (id, _) = l.live?;
                let frame = element_frame(l.whole, self.size, &self.views);
                let across = l.rect[2].min(frame[2]) - l.rect[0].max(frame[0]);
                let down = l.rect[3].min(frame[3]) - l.rect[1].max(frame[1]);
                let visible = across >= 0.5 && down >= 0.5;
                // In thousandths, so that a hair of a move says nothing; never 0 for one not seen.
                let gap = if visible { 0.0 } else { (l.gap.max(windows_away(l.whole, frame)) * 1000.0).round().max(1.0) / 1000.0 };
                Some(LivePlace { id, visible, gap })
            })
            .collect()
    }

    pub fn picture_boxes(&self, pages: &[u32]) -> Vec<[f32; 4]> {
        // One inside a `pixel:` group changes the group's picture: where that is drawn.
        let inner = pixel_spans(&self.offscreen_groups, &self.elements);
        self.picture_marks
            .iter()
            .filter(|(_, page)| pages.contains(page))
            .map(|(at, _)| match inner.iter().find(|r| r.contains(at)) {
                Some(r) => r.end,
                None => *at,
            })
            .filter_map(|at| self.elements.get(at as usize * PER_ELEMENT + 4..at as usize * PER_ELEMENT + 8))
            .map(|e| [e[0] - 1.0, e[1] - 1.0, e[2] + 1.0, e[3] + 1.0])
            .collect()
    }

    /// Where a press's light (and its ripple, with `ripple`) can be seen: the
    /// boxes of the glass that catches it —`highlight:` above zero, or `ripple:`
    /// for the ripple—. Nothing else draws them (see `shape.wgsl`). Empty, none
    /// would show; None, one is painted on a layer of its own, whose box is
    /// not the scene's: then all of it.
    pub fn lit_by_a_press(&self, ripple: bool) -> Option<Vec<[f32; 4]>> {
        let mut out = Vec::new();
        for (k, e) in self.elements.chunks_exact(PER_ELEMENT).enumerate() {
            let catches = e[40] > 0.0 && (e[63] > 0.0 || (ripple && e[57] > 0.0));
            if !catches {
                continue;
            }
            if self.offscreen_groups.iter().any(|(r, _)| r.contains(&(k as u32))) {
                return None;
            }
            out.push([e[4] - 2.0, e[5] - 2.0, e[6] + 2.0, e[7] + 2.0]);
        }
        Some(out)
    }

    /// That nothing is copied from this frame: what was in the atlas is no
    /// longer valid, and a letter may have moved without changing its number.
    /// What the drawing holds in memory, by part (`PLEAMAR_MEMORY=1`, see `alloc_report`).
    pub fn heap(&self) -> Vec<(&'static str, usize)> {
        use crate::alloc_report::vec;
        use std::mem::size_of;
        let f = |v: &Vec<f32>| vec(v, v.capacity());
        let memo: usize = self.shape_memo.capacity() * size_of::<Option<Box<ShapeMemo>>>()
            + self.shape_memo.iter().flatten().map(|m| size_of::<ShapeMemo>() + vec(&m.reads, m.reads.capacity()) + vec(&m.values, m.values.capacity()) + vec(&m.points, m.points.capacity())).sum::<usize>();
        let kept: usize = self.kept.capacity() * size_of::<Option<Box<Kept>>>()
            + self.kept.iter().flatten().map(|k| size_of::<Kept>() + vec(&k.facts, k.facts.capacity()) + vec(&k.props, k.props.capacity()) + vec(&k.fact_values, k.fact_values.capacity()) + vec(&k.prop_values, k.prop_values.capacity()) + vec(&k.keys, k.keys.capacity())).sum::<usize>();
        let l = &self.last;
        let last = f(&l.shapes) + vec(&l.shape_bounds, l.shape_bounds.capacity()) + f(&l.points) + f(&l.stops) + f(&l.elements) + vec(&l.hidden, l.hidden.capacity()) + vec(&l.fields, l.fields.capacity()) + vec(&l.selectable, l.selectable.capacity());
        vec![
            ("drawing: elements (64 floats each)", f(&self.elements)),
            ("drawing: shapes and their boxes", f(&self.shapes) + vec(&self.shape_bounds, self.shape_bounds.capacity())),
            ("drawing: points and gradient stops", f(&self.points) + f(&self.stops)),
            ("drawing: each shape's memo (shape_memo)", memo),
            ("drawing: stretches kept to copy (kept, stretch lists)", kept + vec(&self.stretch_list, self.stretch_list.capacity()) + vec(&self.stretch_at, self.stretch_at.capacity())),
            ("drawing: each text's layout as last asked (text_memo)", self.text_memo.capacity() * size_of::<TextMemo>() + self.text_memo.values().map(|m| m.text.len() + vec(&m.marks, m.marks.capacity())).sum::<usize>()),
            ("drawing: the frame before (last)", last),
            ("drawing: hidden, plan and glass cache", vec(&self.hidden, self.hidden.capacity()) + vec(&self.plan.sequence, self.plan.sequence.capacity()) + vec(&self.plan.asleep, self.plan.asleep.capacity()) + vec(&self.plan.closes, self.plan.closes.capacity()) + vec(&self.plan.emitters_before, self.plan.emitters_before.capacity()) + self.glass_cache.capacity() * size_of::<(([u32; 12], u64), (Vec<[f32; 4]>, bool))>()),
            ("drawing: texts placed, fields, links", vec(&self.selectable, self.selectable.capacity()) + vec(&self.fields, self.fields.capacity()) + vec(&self.links, self.links.capacity()) + vec(&self.texts_seen, self.texts_seen.capacity())),
        ]
    }

    pub fn forget_kept(&mut self) {
        self.copy_key = None;
    }

    /// What may have changed since this was last asked, over as many composings as there were.
    pub fn take_changes(&mut self) -> Changes {
        std::mem::take(&mut self.changes)
    }

    /// What the workshop has delivered since the last composing: the stretches kept that asked
    /// for one of these layouts or live pictures are put together again (they showed the one before
    /// it, or none); the rest are still what they were, and are copied. Anything else it delivered
    /// (the scene's images, the atlas made again) may be in any of them: none is copied.
    pub fn forget_kept_for(&mut self, arrived: crate::text::Arrived) {
        if arrived.all {
            self.forget_kept();
            return;
        }
        if arrived.is_empty() {
            return;
        }
        for k in self.kept.iter_mut().flatten() {
            k.stale |= k.keys.iter().any(|w| arrived.holds(w));
        }
    }

    /// Another scene: nothing of the one before holds, even if its
    /// instructions happen to be where those were and as many.
    pub fn new_scene(&mut self) {
        self.checker = None;
        self.copy_key = None;
        self.shape_memo.clear();
        self.md_memo.clear();
        self.text_memo.clear();
        self.parts.clear();
        self.spliced.clear();
    }

    /// A `markdown:` text read (see `md_memo`): the last reading of instruction `idx` when it
    /// said the same and was asked the same way, else read now and remembered.
    fn md_read(&mut self, idx: usize, source: &str, o: crate::markdown::Options) -> std::rc::Rc<crate::markdown::Read> {
        let asked = (o.picture_lines, o.boxed, o.paragraph, o.list_indent);
        if let Some(Some(m)) = self.md_memo.get(idx)
            && m.asked == asked
            && m.source == source
        {
            return m.read.clone();
        }
        let read = std::rc::Rc::new(crate::markdown::read(source, o));
        if let Some(slot) = self.md_memo.get_mut(idx) {
            *slot = Some(Box::new(MdMemo { source: source.to_owned(), asked, read: read.clone() }));
        }
        read
    }

    /// A body's shape and its fusion, from `shape_memo` if what it read the last
    /// time still holds; worked out, and remembered, if not.
    fn shape_once(&mut self, idx: usize, shape: &Shape, fusion: &Expr, c: Ctx, seen: &Seen) -> (crate::shapes::FlatShape, f32) {
        let m = &mut self.shape_memo[idx];
        if let Some(m) = m {
            let holds = m.reads.iter().zip(&m.values).all(|(r, v)| {
                if r & SEEN_FACT != 0 {
                    c.facts.get((r & !SEEN_FACT) as usize).is_some_and(|x| x.to_bits() == v.0.to_bits())
                } else {
                    c.props.get(*r as usize).is_some_and(|x| x.x.to_bits() == v.0.to_bits() && x.v.to_bits() == v.1.to_bits())
                }
            });
            if let (true, Some(mut p)) = (holds, m.flat) {
                for r in &m.reads {
                    if r & SEEN_FACT != 0 {
                        seen.fact((r & !SEEN_FACT) as usize);
                    } else {
                        seen.prop(*r as usize);
                    }
                }
                // A path's points go where the list is now.
                if p.kind == 4 {
                    p.radius = (self.points.len() / 2) as f32;
                }
                self.points.extend_from_slice(&m.points);
                return (p, m.fusion);
            }
        }
        let m = m.get_or_insert_with(Box::default);
        let first = self.points.len();
        seen.log_from_here();
        let p = shape.flatten_into(c, &mut self.points);
        let k = fusion.eval(c).max(0.0);
        seen.log_into(&mut m.reads);
        m.values.clear();
        m.values.extend(m.reads.iter().map(|r| {
            if r & SEEN_FACT != 0 {
                (c.facts.get((r & !SEEN_FACT) as usize).copied().unwrap_or(f32::NAN), 0.0)
            } else {
                c.props.get(*r as usize).map_or((f32::NAN, 0.0), |x| (x.x, x.v))
            }
        }));
        m.flat = Some(p);
        m.points.clear();
        m.points.extend_from_slice(&self.points[first..]);
        m.fusion = k;
        (p, k)
    }

    /// What was just put together, copying stretches, against putting it all
    /// together again (`compose`, with nothing copied): the first difference, if any.
    pub fn check_copy(&mut self, compose: impl FnOnce(&mut Self)) -> Option<String> {
        fn bits(v: &[f32]) -> Vec<u32> {
            v.iter().map(|x| x.to_bits()).collect()
        }
        let before = (
            bits(&self.shapes),
            self.shape_bounds.iter().map(|b| bits(b)).collect::<Vec<_>>(),
            bits(&self.points),
            bits(&self.stops),
            bits(&self.elements),
            self.offscreen_groups.clone(),
            self.blend_marks.clone(),
            self.picture_marks.clone(),
            self.glass_marks.clone(),
            self.hidden.clone(),
            self.windows_drawn.iter().map(|(s, b, _)| (*s, bits(b))).collect::<Vec<_>>(),
            self.measurements.iter().map(|(p, v)| (p.0, v.to_bits())).collect::<Vec<_>>(),
            self.fields.len(),
        );
        // Put together apart, with what this one was given: what is in place here goes on being so.
        let mut other = self.checker.take().unwrap_or_default();
        other.skip.clone_from(&self.skip);
        other.order.clone_from(&self.order);
        other.views.clone_from(&self.views);
        other.window_tex.clone_from(&self.window_tex);
        other.signal_times.clone_from(&self.signal_times);
        other.emitters.clone_from(&self.emitters);
        other.cursor_glides.clone_from(&self.cursor_glides);
        other.pilot.clone_from(&self.pilot);
        (other.clock, other.reduced_motion, other.selected, other.screen_edges, other.attached_edges) = (self.clock, self.reduced_motion, self.selected, self.screen_edges, self.attached_edges);
        (other.shadow.told, other.clipping.told, other.clips_warned, other.effects_warned) = (true, true, true, true);
        other.no_copy = true;
        compose(&mut other);
        let reads = |d: &DrawList| (d.reads.facts().collect::<Vec<_>>(), d.reads.props().collect::<Vec<_>>());
        let (read, read_whole) = (reads(self), reads(&other));
        let moves = |d: &DrawList| (d.timed, d.particles_alive, d.wake_at.map(f32::to_bits), d.terminals.len(), d.layer_batches.clone(), d.particle_marks.clone());
        let (moving, moving_whole) = (moves(self), moves(&other));
        let points = |d: &DrawList| {
            let glass: Vec<_> = d.glass_regions.iter().map(|(b, how)| (bits(b), *how)).collect();
            let links: Vec<_> = d.links.iter().map(|l| (bits(&l.rect), l.href.clone())).collect();
            let words: Vec<_> = d.selectable.iter().map(|t| (t.at, t.text.clone(), bits(&[t.origin.0, t.origin.1]), t.limit.map(|l| bits(&l)))).collect();
            let fields: Vec<_> = d.fields.iter().map(|f| (f.text, bits(&[f.x0, f.y0, f.scroll, f.scroll_y]), f.caret.map(|c| bits(&c)))).collect();
            (glass, links, words, fields)
        };
        let (pointed, pointed_whole) = (points(self), points(&other));
        let after = (
            bits(&other.shapes),
            other.shape_bounds.iter().map(|b| bits(b)).collect::<Vec<_>>(),
            bits(&other.points),
            bits(&other.stops),
            bits(&other.elements),
            other.offscreen_groups.clone(),
            other.blend_marks.clone(),
            other.picture_marks.clone(),
            other.glass_marks.clone(),
            other.hidden.clone(),
            other.windows_drawn.iter().map(|(s, b, _)| (*s, bits(b))).collect::<Vec<_>>(),
            other.measurements.iter().map(|(p, v)| (p.0, v.to_bits())).collect::<Vec<_>>(),
            other.fields.len(),
        );
        self.checker = Some(other);
        let first = |a: &[u32], b: &[u32]| (0..a.len().max(b.len())).find(|k| a.get(*k) != b.get(*k));
        if before.4 != after.4 {
            let k = first(&before.4, &after.4).unwrap_or(0);
            let piece = self.kept.iter().flatten().find(|p| (p.starts.elements..p.ends.elements).contains(&k));
            let piece = piece.map_or("none".into(), |p| {
                let keys: Vec<String> = p.keys.iter().map(|w| match w {
                    crate::text::WorkingKey::Layout(l) => l.in_short(),
                    crate::text::WorkingKey::Live(l) => format!("picture {:?}", l.1),
                }).collect();
                format!("instructions {}..{}, elements {}..{}, stale {}, closed {}, lost {}, {keys:?}", p.from, p.to, p.starts.elements / PER_ELEMENT, p.ends.elements / PER_ELEMENT, p.stale, p.closed, p.placing.lost.len())
            });
            let texts = |d: &DrawList| d.selectable.iter().map(|t| (t.at, t.text.chars().count(), t.origin)).collect::<Vec<_>>();
            let (a, b) = (texts(self), self.checker.as_deref().map(texts).unwrap_or_default());
            let only = |a: &[(usize, usize, (f32, f32))], b: &[(usize, usize, (f32, f32))]| a.iter().filter(|t| !b.iter().any(|u| u.0 == t.0)).copied().collect::<Vec<_>>();
            eprintln!("check  · in the piece {piece} · texts only copied {:?}, only whole {:?}", only(&a, &b), only(&b, &a));
            return Some(format!("elements: {} copied vs {} whole, first different number at {} (element {}, field {})", before.4.len() / PER_ELEMENT, after.4.len() / PER_ELEMENT, k, k / PER_ELEMENT, k % PER_ELEMENT));
        }
        let names = ["shapes", "", "points", "stops"];
        if before.0 != after.0 {
            return Some(format!("{}: first different at {:?}", names[0], first(&before.0, &after.0)));
        }
        if before.1 != after.1 {
            return Some("shape bounds".into());
        }
        if before.2 != after.2 {
            return Some(format!("points: first different at {:?}", first(&before.2, &after.2)));
        }
        if before.3 != after.3 {
            return Some(format!("stops: first different at {:?}", first(&before.3, &after.3)));
        }
        if before.5 != after.5 || before.6 != after.6 || before.7 != after.7 || before.8 != after.8 {
            return Some("the marks (layers, blends, pictures, glass)".into());
        }
        if before.9 != after.9 {
            let at = (0..before.9.len().max(after.9.len())).find(|k| before.9.get(*k) != after.9.get(*k)).unwrap_or(0);
            let place = self.plan.sequence.iter().position(|i| *i as usize == at).unwrap_or(usize::MAX) as u32;
            let holding = |r: &[(u32, u32)]| r.iter().filter(|(a, b)| (*a..*b).contains(&place)).copied().collect::<Vec<_>>();
            let piece = self.track.iter().filter_map(|w| self.kept.get(*w as usize)?.as_deref().map(|k| (*w, k))).find(|(_, k)| (k.from..k.to).contains(&(place as usize)));
            let other = self.checker.as_deref();
            return Some(format!(
                "hidden: first different at {at} of {} ({:?} and whole {:?}), {} in all, at {place} of the walk ({}); in the ranges {:?} and whole {:?} ({} and {} of them, the same: {}); in the piece {:?}",
                before.9.len(), before.9.get(at), after.9.get(at), (0..before.9.len()).filter(|k| before.9.get(*k) != after.9.get(*k)).count(), self.copy_off,
                holding(&self.last_hidden_ranges), other.map(|o| holding(&o.last_hidden_ranges)), self.last_hidden_ranges.len(), other.map_or(0, |o| o.last_hidden_ranges.len()), other.is_some_and(|o| o.last_hidden_ranges == self.last_hidden_ranges),
                piece.map(|(w, k)| (w, self.stretch_list.len(), k.from, k.to, holding(&k.hidden_ranges)))
            ));
        }
        if before.10 != after.10 {
            return Some("the windows drawn".into());
        }
        if before.11 != after.11 || before.12 != after.12 {
            return Some("the measurements or the fields".into());
        }
        if pointed != pointed_whole {
            return Some("the glass regions, the links, the texts to select or the fields".into());
        }
        if read != read_whole {
            return Some(format!("what it read: {} facts and {} properties vs {} and {}", read.0.len(), read.1.len(), read_whole.0.len(), read_whole.1.len()));
        }
        if moving != moving_whole {
            return Some(format!("what moves by itself, or its layers: {moving:?} vs {moving_whole:?}"));
        }
        None
    }

    /// A stretch just copied from the frame before to another place in the
    /// lists (it started at `was` then, at `now` in this one): what in it says
    /// where something of its own is goes along with it —a path's points, a
    /// body's shapes, a clip's shape, a gradient's stops, a layer's elements,
    /// the marks on its elements—. What it points to from before it (a clip
    /// opened outside it) stays: the entry it is copied with says it is the
    /// same. Without this a stretch was only copied where it had started, so
    /// one shape more or less early in the drawing —a workspace dot fading in
    /// one monitor's bar— put together everything after it again, every frame
    /// it lasted, on every monitor's copy (#137).
    /// And with `clips` (those it is under as it was kept, and as they are now), its elements that
    /// named one of those clips name it where it is now.
    /// `at`: where in the lists what moves is now, from there to their ends.
    fn moved_along(&mut self, at: Lens, was: Lens, now: Lens, clips: Option<(&[(usize, [f32; 4])], &[(usize, [f32; 4])])>) {
        fn by(from: usize, to: usize, unit: usize) -> (f32, f32) {
            ((from / unit) as f32, (to / unit) as f32 - (from / unit) as f32)
        }
        let shift = |v: f32, (from, d): (f32, f32)| if v >= from { v + d } else { v };
        let shapes = by(was.shapes, now.shapes, PER_SHAPE);
        let points = by(was.points, now.points, 2);
        let stops = by(was.stops, now.stops, 4);
        let elements = (was.elements / PER_ELEMENT) as i64 - (now.elements / PER_ELEMENT) as i64;
        if points.1 != 0.0 {
            for s in self.shapes[at.shapes..].chunks_exact_mut(PER_SHAPE) {
                if s[0] == 4.0 {
                    s[8] = shift(s[8], points);
                }
            }
        }
        for e in self.elements[at.elements..].chunks_exact_mut(PER_ELEMENT) {
            for j in 32..36 {
                if e[j] >= shapes.0 {
                    e[j] += shapes.1;
                } else if e[j] >= 0.0
                    && let Some((was, now)) = clips
                    && let Some(i) = was.iter().position(|k| k.0 as f32 == e[j])
                {
                    e[j] = now[i].0 as f32;
                }
            }
            if e[0] == 0.0 {
                e[1] = shift(e[1], shapes);
                if e[15] >= 1.0 {
                    e[36] = shift(e[36], stops);
                }
            } else if e[0] == 1.0 && e[23] == 1.0 && e[15] >= 1.0 {
                e[20] = shift(e[20], stops);
            }
        }
        if elements != 0 {
            let from = (was.elements / PER_ELEMENT) as u32;
            let to = |v: u32| if v >= from { (v as i64 - elements) as u32 } else { v };
            for (r, _) in &mut self.offscreen_groups[at.offscreen_groups..] {
                *r = to(r.start)..to(r.end);
            }
            for m in &mut self.particle_marks[at.particle_marks..] {
                m.0 = to(m.0);
            }
            for m in &mut self.blend_marks[at.blend_marks..] {
                m.0 = to(m.0);
            }
            for m in &mut self.picture_marks[at.picture_marks..] {
                m.0 = to(m.0);
            }
            for m in &mut self.glass_marks[at.glass_marks..] {
                *m = to(*m);
            }
        }
    }

    fn lens(&self, stops: usize) -> Lens {
        Lens {
            shapes: self.shapes.len(),
            shape_bounds: self.shape_bounds.len(),
            points: self.points.len(),
            stops,
            elements: self.elements.len(),
            offscreen_groups: self.offscreen_groups.len(),
            particle_marks: self.particle_marks.len(),
            blend_marks: self.blend_marks.len(),
            picture_marks: self.picture_marks.len(),
            glass_marks: self.glass_marks.len(),
            glass_regions: self.glass_regions.len(),
            windows_drawn: self.windows_drawn.len(),
            fields: self.fields.len(),
            selectable: self.selectable.len(),
            links: self.links.len(),
            measurements: self.measurements.len(),
        }
    }

    /// The stretches of these instructions in this order: from each opening to
    /// its close, the outermost ones of at most `MOST` instructions, not inside
    /// one another (a group too big is looked into for smaller ones); and then
    /// those side by side —nothing opening or closing between them— joined, up
    /// to `RUN`: a window manager's drawing is a few big groups and, inside,
    /// hundreds of little ones, and a stretch copied costs a little however small. (One left where it
    /// is, `patch`, costs next to nothing, and one thing moving in it makes all of it again: they are
    /// kept small. At 2500 and 400, a light blinking beside a list made a hundred texts again.)
    fn find_stretches(parts: &[u8], sequence: &[u32]) -> Vec<Stretch> {
        const MOST: usize = 600;
        const LEAST: usize = 3;
        let part_at = |p: usize| parts[sequence[p] as usize];
        let mut open: Vec<usize> = Vec::new();
        // Where what opens at each place closes (0: nowhere, or it opens nothing).
        let mut closes = vec![0u32; sequence.len()];
        for p in 0..sequence.len() {
            let part = part_at(p);
            // A body, from its first shape to its fill, is one too: a shell
            // drawn out of loose bodies —a bar's pieces, each workspace
            // dot— had thousands of instructions in none, put together
            // again every frame anything moved (#137).
            if part & part::OPENS != 0 {
                open.push(p);
            } else if part & part::CLOSES != 0
                && let Some(o) = open.pop()
            {
                closes[o] = p as u32 + 1;
            }
        }
        let mut chosen: Vec<Stretch> = Vec::new();
        let mut p = 0;
        while p < closes.len() {
            let to = closes[p] as usize;
            if to > p && (LEAST..=MOST).contains(&(to - p)) {
                chosen.push(Stretch { from: p, to });
                p = to;
            } else {
                p += 1;
            }
        }
        const RUN: usize = 80;
        let opens_or_closes = |p: usize| part_at(p) & (part::OPENS | part::CLOSES) != 0;
        let mut runs: Vec<Stretch> = Vec::new();
        for s in chosen {
            if let Some(r) = runs.last_mut()
                && s.to - r.from <= RUN
                // (Who is joined with whom goes by the instructions they are, not by what comes before:
                // a list's row that comes or goes shifted all the joins after it, and what was kept of
                // them was no longer any of the pieces there were.)
                && sequence[s.from] as usize / RUN == sequence[r.from] as usize / RUN
                && sequence[s.from] as usize == sequence[r.from] as usize + s.from - r.from
                && !(r.to..s.from).any(opens_or_closes)
            {
                r.to = s.to;
                continue;
            }
            runs.push(s);
        }
        runs
    }

    /// A piece just closed, at `to` and at `ends` of the lists: what it made and read is kept, for
    /// the frames where nothing it read has changed. `was`, what there was of it: its lists are used again.
    /// Says whether it read other things than then.
    fn keep(&mut self, o: Open, was: Option<Box<Kept>>, c: Ctx, tip: &mut Texts, ends: Lens, depth: (usize, usize, usize), closed: bool) -> bool {
        let registered = was.is_some();
        let mut k = was.unwrap_or_default();
        k.hidden_ranges.clear();
        k.hidden_ranges.extend_from_slice(self.hidden_ranges.get(o.hidden_from..).unwrap_or(&[]));
        let mut mine = std::mem::replace(&mut self.asides, o.before.0);
        mine.cut = (std::mem::take(&mut self.shadow.this_frame), std::mem::take(&mut self.clipping.this_frame));
        (k.from, k.to, k.entry, k.starts, k.ends) = (o.from, o.to, o.entry, o.starts, ends);
        (k.stale, k.closed, k.level) = (false, closed, depth == o.under.depth());
        k.under = o.under;
        // (A terminal's screen is not something it read, nor what an emitter or an event of it is at.)
        k.still = !mine.timed && !mine.particles && !mine.emitter && self.texts_seen.len() == o.before.1 && self.terminals.len() == o.before.2;
        (k.timed, k.particles, k.wake, k.cut, k.glass, k.blends) = (mine.timed, mine.particles, mine.wake, mine.cut, mine.glass, mine.blends);
        std::mem::swap(&mut k.placing, &mut self.placing);
        // (A glass looks at what is behind it, and who closes a layer at what others put in it.)
        k.placing.fixed |= mine.glass || mine.blends || !k.level;
        let (mut facts, mut props) = (Vec::new(), Vec::new());
        let p = &mut k.placing;
        self.turn_seen.take(&mut p.turn_facts, &mut p.turn_props);
        if let Some(seen) = c.seen {
            k.clock = seen.take_clock();
            k.clock.0 |= mine.steady;
            self.one_stretch.reset(c.facts.len(), c.props.len());
            self.one_stretch.take_from(seen);
            seen.pass_to(&self.reads);
            self.one_stretch.take(&mut facts, &mut props);
            for (all, of_turns, only, reads) in [(&mut facts, &p.turn_facts, &mut p.only_facts, true), (&mut props, &p.turn_props, &mut p.only_props, false)] {
                only.clear();
                only.extend(of_turns.iter().filter(|k| all.binary_search(k).is_err()));
                if !only.is_empty() {
                    only.iter().for_each(|k| if reads { self.reads.fact(*k as usize) } else { self.reads.prop(*k as usize) });
                    all.extend_from_slice(only);
                    all.sort_unstable();
                }
            }
        }
        k.keys = tip.recorded();
        k.fact_values.clear();
        k.fact_values.extend(facts.iter().map(|k| c.facts.get(*k as usize).copied().unwrap_or(f32::NAN)));
        k.prop_values.clear();
        k.prop_values.extend(props.iter().map(|k| c.props.get(*k as usize).map_or((f32::NAN, f32::NAN), |p| (p.x, p.v))));
        let (same_facts, same_props) = (registered && k.facts == facts, registered && k.props == props);
        if !same_props && self.by_prop.len() == c.props.len() {
            for &p in &props {
                self.by_prop[p as usize].push(o.which as u32);
            }
            self.by_prop_entries += props.len();
        }
        if !same_facts && self.by_fact.len() == c.facts.len() {
            for &f in &facts {
                self.by_fact[f as usize].push(o.which as u32);
            }
            self.by_fact_entries += facts.len();
        }
        if !same_facts {
            k.facts = facts;
        }
        if !same_props {
            k.props = props;
        }
        if self.kept.len() <= o.which {
            self.kept.resize_with(o.which + 1, || None);
        }
        self.kept[o.which] = Some(k);
        !same_facts || !same_props
    }

    /// Whether what a piece kept read is what it read then, and nothing of it has moved on by itself.
    /// Only those that read something written since (`suspect`) have it compared.
    fn holds(&self, which: usize, k: &Kept, c: Ctx) -> Held {
        if k.stale || !k.still || !k.closed || k.wake.is_some_and(|t| self.clock >= t) {
            return Held::No;
        }
        // The clock stands between where it was and where something of this may change: what is
        // made from it alone says the same. (`clock_next` is a little past it, so that who wakes
        // for it finds it changed. Whatever else goes into a `let` of it was read too.)
        let clock_holds = c.seen.and_then(Seen::clock).and_then(|p| c.props.get(p as usize)).is_some_and(|t| !k.clock.0 && t.x < k.clock.1 - 2e-4 - k.clock.1.abs() * 2e-6);
        let mut held = Held::Same;
        // What differs is read by its own groups alone, or it does not hold.
        let mut other = |only: &[u32], k: u32| {
            held = if held != Held::No && only.binary_search(&k).is_ok() { Held::Moved } else { Held::No };
            held != Held::No
        };
        let p = &k.placing;
        let mut facts_same = || k.facts.iter().zip(&k.fact_values).all(|(f, v)| c.facts.get(*f as usize).is_some_and(|x| x.to_bits() == v.to_bits()) || other(&p.only_facts, *f));
        if self.suspect_facts.get(which).copied().unwrap_or(true) {
            facts_same();
        } else if self.check_written && (!facts_same() || held != Held::Same) {
            eprintln!("check dirty · a piece none of whose facts was written read something else: {which}");
        }
        if held == Held::No {
            return held;
        }
        let was = held;
        let mut other = |only: &[u32], k: u32| {
            held = if only.binary_search(&k).is_ok() { Held::Moved } else { Held::No };
            held != Held::No
        };
        let mut props_same = || {
            k.props.iter().zip(&k.prop_values).all(|(p, v)| {
                c.props.get(*p as usize).is_some_and(|x| {
                    (x.x.to_bits() == v.0.to_bits() && x.v.to_bits() == v.1.to_bits())
                        || (clock_holds && c.seen.is_some_and(|s| s.clock_made(*p) && (s.clock() != Some(*p) || x.x >= v.0)))
                }) || other(&k.placing.only_props, *p)
            })
        };
        if self.suspect.get(which).copied().unwrap_or(true) {
            props_same();
        } else if self.check_written && (!props_same() || held != was) {
            eprintln!("check dirty · a piece none of whose properties was written read something else: {which}");
        }
        held
    }

    /// The loose instructions being kept end at `to`.
    #[allow(clippy::too_many_arguments)]
    fn keep_loose(&mut self, o: Open, to: usize, named: &mut Vec<u32>, c: Ctx, tip: &mut Texts, stops: usize, depth: (usize, usize, usize), closed: bool) {
        let which = o.which;
        let was = self.kept.get_mut(which).and_then(Option::take);
        let ends = self.lens(stops);
        self.keep(Open { to, ..o }, was, c, tip, ends, depth, closed);
        named.sort_unstable();
        named.dedup();
        if let Some(Some(k)) = self.kept.get_mut(which) {
            k.names.clone_from(named);
        }
        named.clear();
    }

    /// A piece starts to be put together: what it reads, shows and leaves noted is its own from here on.
    fn open(&mut self, which: usize, span: Range<usize>, entry: u64, starts: Lens, under: Under, tip: &mut Texts) -> Open {
        tip.record();
        self.placing.start((self.shapes.len() / PER_SHAPE, self.elements.len() / PER_ELEMENT), &under, self.size, &self.views, tip.scale());
        let before = (std::mem::take(&mut self.asides), self.texts_seen.len(), self.terminals.len());
        Open { which, from: span.start, to: span.end, entry, starts, under, before, hidden_from: self.hidden_ranges.len() }
    }

    /// What a stretch comes in under, in a number: the same, and it makes the same.
    fn entry_of(&self, transforms: &[Affine], clips: &[(usize, [f32; 4])], groups: &[OpacityGroup], clip_prints: &mut Vec<(usize, u64)>) -> u64 {
        let mut h = Fnv(0xcbf29ce484222325);
        let a = transforms.last().copied().unwrap_or(Affine::IDENTITY);
        for v in a.m.iter().chain(&a.t) {
            h.f(*v);
        }
        h.u(clips.len() as u64);
        clip_prints.truncate(clips.len());
        for (i, (k, r)) in clips.iter().enumerate() {
            if clip_prints.get(i).is_none_or(|p| p.0 != *k) {
                clip_prints.truncate(i);
                let mut g = Fnv(0xcbf29ce484222325);
                let shape = self.shapes.get(k * PER_SHAPE..(k + 1) * PER_SHAPE).unwrap_or(&[]);
                // (A path's shape says where its points are, which moves too: such a
                // clip still counts by where it is, as all of them did.)
                if shape.first() == Some(&4.0) {
                    g.u(*k as u64);
                }
                for v in shape {
                    g.f(*v);
                }
                clip_prints.push((*k, g.0));
            }
            h.u(clip_prints[i].1);
            for v in r {
                h.f(*v);
            }
        }
        h.u(groups.len() as u64);
        for g in groups {
            match g {
                OpacityGroup::Multiply(a) => {
                    h.u(1);
                    h.f(*a);
                }
                OpacityGroup::Hidden => h.u(2),
                OpacityGroup::Layer { alpha, .. } => {
                    h.u(3);
                    h.f(*alpha);
                }
            }
        }
        h.0
    }

    /// (`PLEAMAR_DEBUG_CLOCK`) The instruction just walked read the clock as it is.
    fn note_clock(&mut self, c: Ctx, idx: usize) {
        if let Some(s) = c.seen.filter(|s| s.clock_reads().0) {
            self.clock_readers.push(idx);
            self.asides.steady = true;
            s.set_clock_steady(false);
        }
    }

    /// What is hidden now: only where this frame's hidden groups differ from the last one's.
    fn mark_hidden(&mut self, w: &Walk) {
        let key = ((w.instrs.as_ptr() as usize, w.instrs.len()), self.order.clone());
        let mark = |hidden: &mut [bool], ranges: &[(u32, u32)], v: bool| {
            for &(a, b) in ranges {
                for &i in w.plan.sequence.get(a as usize..b as usize).unwrap_or(&[]) {
                    if let Some(h) = hidden.get_mut(i as usize) {
                        *h = v;
                    }
                }
            }
        };
        if self.hidden.len() != w.instrs.len() || self.hidden_for.as_ref() != Some(&key) {
            self.hidden.clear();
            self.hidden.resize(w.instrs.len(), false);
            mark(&mut self.hidden, &self.hidden_ranges, true);
            self.hidden_for = Some(key);
            self.hidden_version += 1;
        } else if self.hidden_ranges != self.last_hidden_ranges {
            mark(&mut self.hidden, &self.last_hidden_ranges, false);
            mark(&mut self.hidden, &self.hidden_ranges, true);
            self.hidden_version += 1;
        }
        std::mem::swap(&mut self.hidden_ranges, &mut self.last_hidden_ranges);
    }

    /// What the frame as a whole is, out of what each piece is: whether it moves by itself, when it
    /// wakes, what of it is cut, and how it reads the clock.
    fn gather(&mut self, c: Ctx) {
        let mut all = self.asides;
        let mut clock = c.seen.map_or((false, f32::INFINITY), Seen::take_clock);
        for &w in &self.track {
            let Some(Some(k)) = self.kept.get(w as usize) else { continue };
            all.timed |= k.timed;
            all.particles |= k.particles;
            all.wake = match (all.wake, k.wake) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            self.shadow.this_frame |= k.cut.0;
            self.clipping.this_frame |= k.cut.1;
            clock = (clock.0 || k.clock.0, clock.1.min(k.clock.1));
        }
        (self.timed, self.particles_alive, self.wake_at) = (all.timed, all.particles, all.wake);
        if let Some(seen) = c.seen {
            seen.put_clock(clock);
        }
    }

    /// The instructions of the pieces that change by themselves —they read the `time`, they have a
    /// shader that does, particles, an image's frames—, as they were last put together; in order.
    pub fn moving(&self) -> Vec<u32> {
        let moves = |k: &Kept| k.timed || k.particles || k.wake.is_some() || k.clock.0 || k.clock.1.is_finite();
        let pieces = self.track.iter().filter_map(|w| self.kept.get(*w as usize)?.as_deref()).filter(|k| moves(k));
        let mut all: Vec<u32> = pieces.filter_map(|k| self.plan.sequence.get(k.from..k.to)).flatten().copied().collect();
        all.sort_unstable();
        all
    }

    /// What every frame ends with, whole or in place.
    fn end_frame(&mut self, tip: &mut Texts) {
        for message in [self.shadow.end_frame(true), self.clipping.end_frame(false)].into_iter().flatten() {
            eprintln!("{message}");
        }
        // The silhouettes nobody has used this frame are forgotten; the others
        // start the count again.
        self.glass_cache.retain(|_, (_, used)| std::mem::take(used));
        self.neck_cache.retain(|_, (_, used)| std::mem::take(used));
        tip.end_frame();
    }

    /// The lists as they are, and only the pieces that changed put together again, each in its
    /// place: one that read something else, one that shows something new, and those that come in
    /// under something else because of them. It costs what those cost, not what the drawing does.
    ///
    /// Each is made at the end of the lists, as it would be made where it goes; its own numbers are
    /// moved along to there, and it is written over what it was. If it makes more or less than it
    /// did, what comes after it moves over (`splice`). `false`: something changed that has to be
    /// walked whole (a hidden group that shows whole stretches, too much at once); the pieces
    /// already put in place are good, and are copied from there.
    fn patch(&mut self, w: &Walk, tip: &mut Texts) -> bool {
        // Moving what comes after a piece costs the whole lists: past these, walking them does too.
        const MOST_SPLICED: usize = 8;
        let c = w.c;
        let Some(seen) = c.seen.filter(|_| self.patchable && self.pilot == self.pilot_was && self.offscreen_groups.len() < MAX_LAYERS) else { return false };
        seen.take_clock();
        self.asides = Asides::default();
        let mut changes = Changes::default();
        let before = std::mem::take(&mut self.changes);
        let groups_were = self.offscreen_groups.clone();
        // What the next piece comes in under, when the one before it was made again.
        let mut carry: Option<Under> = None;
        // Something on the layer that is open changed: who closes it blends another thing.
        let mut layer_changed = false;
        let (mut reads_changed, mut hidden_changed) = (false, false);
        let mut bodies: Vec<usize> = Vec::new();
        let (mut made, mut spliced, mut moved) = (0u32, 0usize, 0u32);
        // The pieces made again, where they were and are, and how many elements more there are by now.
        let (mut remade, mut more) = (Vec::new(), 0isize);
        let mut whole = true;
        for n in 0..self.track.len() {
            let which = self.track[n] as usize;
            let Some(k) = self.kept.get(which).and_then(Option::as_deref) else {
                whole = false;
                break;
            };
            let mut held = if k.blends && layer_changed { Held::No } else { self.holds(which, k, c) };
            let here = carry.take().filter(|u| !u.against(&k.under, k.glass).1);
            if let Some(u) = &here {
                held = match held {
                    Held::Same if !k.level => Held::No,
                    Held::Same if u.against(&k.under, k.glass).0 => Held::Same,
                    _ if !k.level || !u.moved_from(&k.under) => Held::No,
                    h => h,
                };
            }
            // Only somewhere else, by what it is under or by its own groups: what it made is put there.
            let alike = here.as_ref().is_none_or(|u| u.against(&k.under, k.glass).0);
            let mut again = held == Held::No;
            if !again && (held == Held::Moved || !alike) && let Some(mut k) = self.kept[which].take() {
                let at = k.starts;
                let under = here.clone().unwrap_or_else(|| k.under.clone());
                again = !k.level || !self.place_again(w, &mut k, held, at, &under, tip.scale(), Some(&mut bodies));
                if again {
                    // (Half of it may be written.)
                    Changes::add(&mut changes.shapes, at.shapes..k.ends.shapes);
                    Changes::add(&mut changes.elements, at.elements..k.ends.elements);
                } else {
                    moved += 1;
                    layer_changed |= at.elements != k.ends.elements && under.groups.iter().any(|g| matches!(g, OpacityGroup::Layer { .. }));
                }
                self.kept[which] = Some(k);
            }
            if let Some(u) = here {
                let entry = if which < self.stretch_list.len() { self.entry_of(&u.transforms, &u.clips, &u.groups, &mut Vec::new()) } else { 0 };
                if let Some(k) = self.kept[which].as_deref_mut() {
                    k.under.become_like(&u);
                    k.entry = entry;
                }
                carry = Some(u);
            }
            if !again {
                continue;
            }
            let Some(mut k) = self.kept[which].take() else { break };
            // Made apart, at the end (a path says which pair of points it starts at: in pairs).
            let real = self.lens(self.stops.len());
            if self.points.len() % 2 != 0 {
                self.points.push(0.0);
            }
            let base = self.lens(self.stops.len());
            self.apart = Some((base.elements / PER_ELEMENT, k.starts.elements / PER_ELEMENT));
            self.hidden_ranges.clear();
            let mut under = carry.take().unwrap_or_default();
            under.become_like(&k.under);
            let o = self.open(which, k.from..k.to, k.entry, k.starts, std::mem::take(&mut k.under), tip);
            let ended = self.walk(w, tip, &mut under, k.from..k.to, None, false);
            self.apart = None;
            let now = self.lens(self.stops.len());
            let ends = k.starts.plus(now, base);
            let fits = ends == k.ends;
            if ended != Some((k.to, true)) || now.offscreen_groups >= MAX_LAYERS || k.starts.points % 2 != 0 || (now.points - base.points) % 2 != 0 || (!fits && spliced >= MOST_SPLICED) {
                self.cut_to(real);
                (k.under, k.stale) = (o.under, true);
                self.kept[which] = Some(k);
                self.asides = Asides::default();
                tip.recorded();
                seen.pass_to(&self.one_stretch);
                self.turn_seen.pass_to(&self.one_stretch);
                seen.take_clock();
                (self.shadow.this_frame, self.clipping.this_frame) = (false, false);
                whole = false;
                break;
            }
            made += 1;
            let (from, to, to_now) = (k.starts.elements / PER_ELEMENT, k.ends.elements / PER_ELEMENT, ends.elements / PER_ELEMENT);
            remade.push((from.wrapping_add_signed(-more)..to.wrapping_add_signed(-more), from..to_now));
            more += to_now as isize - to as isize;
            self.moved_along(base, base, k.starts, None);
            // And what it leaves open, where it goes.
            let (shape, group) = (base.shapes / PER_SHAPE, base.offscreen_groups);
            for (s, _) in &mut under.clips {
                if *s >= shape {
                    *s = *s - shape + k.starts.shapes / PER_SHAPE;
                }
            }
            let mut left_open = None;
            for g in &mut under.groups {
                if let OpacityGroup::Layer { index, first_element, .. } = g {
                    if *index >= group {
                        *index = *index - group + k.starts.offscreen_groups;
                        *first_element = *first_element - base.elements / PER_ELEMENT + k.starts.elements / PER_ELEMENT;
                    }
                    left_open = Some(*index);
                }
            }
            let changed = if fits {
                self.put_over(real, base, k.starts, left_open, &mut changes, &mut bodies)
            } else {
                spliced += 1;
                changes.whole = true;
                self.splice(real, base, k.starts, k.ends, ends, n + 1);
                true
            };
            if k.blends {
                layer_changed = false;
            }
            let on_layer = |gs: &[OpacityGroup]| gs.iter().any(|g| matches!(g, OpacityGroup::Layer { .. }));
            layer_changed |= changed && (left_open.is_some() || (!k.blends && on_layer(&o.under.groups)));
            let hidden_was = std::mem::take(&mut k.hidden_ranges);
            reads_changed |= self.keep(o, Some(k), c, tip, ends, under.depth(), true);
            if let Some(k) = self.kept[which].as_deref_mut() {
                hidden_changed |= k.hidden_ranges != hidden_was;
                if which >= self.stretch_list.len() {
                    self.named.sort_unstable();
                    self.named.dedup();
                    k.names.clone_from(&self.named);
                }
            }
            carry = Some(under);
        }
        if !whole {
            self.changes = changes.after(std::mem::take(&mut self.changes)).after(before);
            return false;
        }
        if hidden_changed {
            self.hidden_ranges.clear();
            for &w in &self.track {
                if let Some(Some(k)) = self.kept.get(w as usize) {
                    self.hidden_ranges.extend_from_slice(&k.hidden_ranges);
                }
            }
            self.mark_hidden(w);
        }
        if reads_changed {
            self.reads.reset(c.facts.len(), c.props.len());
            for &w in &self.track {
                let Some(Some(k)) = self.kept.get(w as usize) else { continue };
                k.facts.iter().for_each(|f| self.reads.fact(*f as usize));
                k.props.iter().for_each(|p| self.reads.prop(*p as usize));
            }
        }
        seen.take_from(&self.reads);
        self.gather(c);
        if made + moved > 0 {
            self.share_layers();
            changes.whole |= groups_were != self.offscreen_groups;
            if spliced > 0 {
                changes.remade = Some(remade);
                self.tile_bodies(&mut changes);
                self.pad();
            } else if !bodies.is_empty() {
                self.tile_again(&bodies, &mut changes);
            }
        }
        // (What was noted on the way, the pieces that only moved among it, is of this same composing.)
        let remade = changes.remade.take();
        let all = Changes { remade, ..changes.after(std::mem::take(&mut self.changes)) };
        self.changes = all.after(before);
        (self.copied, self.moved) = ((self.track.len() as u32 - made, made), moved);
        true
    }

    /// What a piece made, which is at `at` of the lists, put where it goes under `under`: the same
    /// but for its place (`Under::moved_from`), so only its places are worked out again, from what
    /// `Placing` says. `false`, it cannot be: something of it comes to be seen, or no longer is, or
    /// depends on its place otherwise; then it is put together again (what was written stays half
    /// way). `s`, the scale. The bodies whose tile table is no longer theirs go to `bodies`.
    #[allow(clippy::too_many_arguments)]
    fn place_again(&mut self, w: &Walk, k: &mut Kept, held: Held, at: Lens, under: &Under, s: f32, mut bodies: Option<&mut Vec<usize>>) -> bool {
        let p = &mut k.placing;
        let made = [k.ends.elements - k.starts.elements, k.ends.shapes - k.starts.shapes, k.ends.selectable - k.starts.selectable, k.ends.links - k.starts.links];
        if p.fixed || made != [p.elements.len() * PER_ELEMENT, p.shapes.len() * PER_SHAPE, p.selectable.len(), p.links.len()] {
            return false;
        }
        // Its own groups, where they are now: they must read what they read, or what it reads is not what it says.
        if held == Held::Moved {
            let Some(seen) = w.c.seen.filter(|_| !p.stepped) else { return false };
            for t in &mut p.turns {
                let Some(Instr::Transform(Some(own))) = w.instrs.get(t.at as usize) else { return false };
                t.own = own.affine(Ctx { seen: Some(&self.turn_seen), ..w.c });
            }
            let (mut facts, mut props) = (Vec::new(), Vec::new());
            self.turn_seen.take(&mut facts, &mut props);
            let clock = self.turn_seen.take_clock();
            if facts != p.turn_facts || props != p.turn_props || clock.1.is_finite() || (clock.0 && !k.clock.0) || seen.clock() != self.turn_seen.clock() {
                return false;
            }
            for f in &p.only_facts {
                if let (Ok(j), Some(v)) = (k.facts.binary_search(f), w.c.facts.get(*f as usize)) {
                    k.fact_values[j] = *v;
                }
            }
            for f in &p.only_props {
                if let (Ok(j), Some(v)) = (k.props.binary_search(f), w.c.props.get(*f as usize)) {
                    k.prop_values[j] = (v.x, v.v);
                }
            }
        }
        if k.starts == k.ends && p.lost.is_empty() {
            return true;
        }
        let turned = &mut self.turned;
        turned.clear();
        let written = |a: Affine| {
            let mut e = [0.0; 8];
            a.encode(&mut e);
            (a, e)
        };
        turned.push(written(under.transforms.last().copied().unwrap_or(Affine::IDENTITY)));
        for t in &p.turns {
            turned.push(written(turned[t.inside as usize].0.mul(t.own)));
        }
        // Where each was, and whether it is turned or scaled otherwise now.
        let was = |turn: u32| turn.checked_sub(1).map_or(p.was, |t| p.turns[t as usize].was);
        let otherwise = |turn: u32| turned[turn as usize].0.m.map(f32::to_bits) != was(turn).m.map(f32::to_bits);
        if (p.cut_out || p.sized) && (0..turned.len() as u32).any(otherwise) {
            return false;
        }
        // What was not seen is still not seen: first, where only what is outside the piece cut it.
        let surfaces = Placing::all_surfaces(self.size, &self.views);
        let outer = under.clips.len();
        let stays = |l: &Lost, stack: &[(usize, [f32; 4])]| {
            let (now, was) = (turned[l.turn as usize].0.t, was(l.turn).t);
            let mut o = if l.links { [f32::MIN, f32::MIN, f32::MAX, f32::MAX] } else { surfaces };
            let mut inner = l.cut;
            for (j, (_, r)) in stack.iter().enumerate().rev() {
                if j >= outer && inner != 0 {
                    let cut = p.cuts[inner as usize - 1];
                    inner = cut.inside;
                    if cut.turn == l.turn {
                        continue;
                    }
                }
                o = [o[0].max(r[0]), o[1].max(r[1]), o[2].min(r[2]), o[3].min(r[3])];
            }
            !otherwise(l.turn) && l.still([now[0] - was[0], now[1] - was[1]], o)
        };
        if !p.lost.iter().filter(|l| l.cut == 0).all(|l| stays(l, &under.clips)) {
            return false;
        }
        // Its shapes: only what they are under, and the strokes put on whole pixels.
        for (j, (turn, raw)) in p.shapes.iter().enumerate() {
            let (a, e) = &turned[*turn as usize];
            let n = &mut self.shapes[at.shapes + j * PER_SHAPE..][..PER_SHAPE];
            let shape = match p.raws.get(*raw as usize) {
                Some(raw) => {
                    let f = crisp_stroke(crate::shapes::FlatShape { affine: *a, ..*raw }, s);
                    n[4..9].copy_from_slice(&[f.cx, f.cy, f.mx, f.my, f.radius]);
                    f
                }
                None => crate::shapes::FlatShape::decode(n, *a),
            };
            n[12..20].copy_from_slice(e);
            self.shape_bounds[at.shape_bounds + j] = shape.bounds().unwrap_or([0.0; 4]);
        }
        // Its texts, on whole pixels where they are now.
        for t in &mut p.texts {
            let to = on_pixels(t.asked, turned[t.turn as usize].0, s);
            if !t.plain && (to.0.to_bits(), to.1.to_bits()) != (t.at.0.to_bits(), t.at.1.to_bits()) {
                return false;
            }
            t.at = to;
        }
        // The clips something is under, from the outermost.
        let (stack, shape_bounds) = (&mut self.stack, &self.shape_bounds);
        stack.clear();
        stack.extend_from_slice(&under.clips);
        let mut stack_of = 0u32;
        let mut under_cut = |stack: &mut Vec<(usize, [f32; 4])>, cut: u32| {
            if cut != stack_of {
                stack.truncate(outer);
                let mut next = cut;
                while next != 0 {
                    let Cut { inside, shape, past, .. } = p.cuts[next as usize - 1];
                    let b = shape_bounds[at.shape_bounds + shape as usize];
                    let b = if past == 0.0 { b } else { [b[0] - past, b[1] - past, b[2] + past, b[3] + past] };
                    stack.push((at.shapes / PER_SHAPE + shape as usize, b));
                    next = inside;
                }
                stack[outer..].reverse();
                stack_of = cut;
            }
        };
        for l in p.lost.iter().filter(|l| l.cut != 0) {
            under_cut(stack, l.cut);
            if !stays(l, stack) {
                return false;
            }
        }
        let told = self.clipping.told && (self.shadow.told || self.screen_edges);
        let mut warn: Vec<([f32; 4], f32, Option<(f32, f32, f32)>)> = Vec::new();
        let first = at.elements / PER_ELEMENT;
        let mut painted: Option<[f32; 4]> = None;
        for (j, place) in p.elements.iter().enumerate() {
            let (a, written) = &turned[place.turn as usize];
            let (before, from) = self.elements.split_at_mut(at.elements + j * PER_ELEMENT);
            let e = &mut from[..PER_ELEMENT];
            let mut says_group = true;
            let mut clipped = true;
            let bounds = match place.source {
                Source::Dest(..) | Source::Glyph(..) => {
                    let (mut pad, mut taps) = (0.0, false);
                    match place.source {
                        Source::Glyph(t, dx, dy) => {
                            let (x0, y0) = p.texts[t as usize].at;
                            (e[36], e[37]) = (x0 + dx, y0 + dy);
                        }
                        Source::Dest(grown, by_box) => (pad, taps) = (grown, by_box),
                        _ => {}
                    }
                    let d = &e[36..40];
                    let b = a.bounds(if pad == 0.0 { [d[0], d[1], d[0] + d[2], d[1] + d[3]] } else { [d[0] - pad, d[1] - pad, d[0] + d[2] + pad, d[1] + d[3] + pad] });
                    if taps {
                        e[13] = minify_cap(&b);
                    }
                    [b[0] - 1.0, b[1] - 1.0, b[2] + 1.0, b[3] + 1.0]
                }
                Source::Flat(x, y, bevel) => {
                    let b = self.shape_bounds[e[1] as usize];
                    if bevel {
                        e[41] = bevel_for(b);
                    }
                    if x == 0.0 && y == 0.0 { b } else { [b[0] - x, b[1] - y, b[2] + x, b[3] + y] }
                }
                Source::Body(shadow) => {
                    let mine = e[1] as usize..e[1] as usize + e[2] as usize;
                    let (mut all, mut slack) = (None, 0.0f32);
                    for j in mine {
                        let n = &self.shapes[j * PER_SHAPE..][..PER_SHAPE];
                        slack = slack.max(n[1] * 0.5);
                        // (A box less than a pixel across does not exist.)
                        if n[0] != 1.0 || (n[6] >= 0.5 && n[7] >= 0.5) {
                            all = Some(union(all, self.shape_bounds[j]));
                        }
                    }
                    let Some(b) = all else { return false };
                    e[41] = bevel_for(b);
                    let h = slack + 2.0;
                    let mut grown = [b[0] - h, b[1] - h, b[2] + h, b[3] + h];
                    let (sx, sy, sd, sa) = (e[28], e[29], e[30], e[31]);
                    if shadow {
                        let d = sd + 2.0;
                        grown = union(Some(grown), [grown[0] + sx - d, grown[1] + sy - d, grown[2] + sx + d, grown[3] + sy + d]);
                    }
                    if !told {
                        warn.push((b, e[3], (shadow && sa > 0.01).then_some((sx, sy, sd))));
                    }
                    if let Some(bodies) = bodies.as_mut().filter(|_| e[2] as usize >= LEAST_SHAPES) {
                        bodies.push(first + j);
                    }
                    grown
                }
                Source::Layer(from, spill, fx, shader) => {
                    (says_group, clipped) = (fx, false);
                    let mut all = None;
                    for e in before[(first + from as usize) * PER_ELEMENT..].chunks_exact(PER_ELEMENT) {
                        all = Some(union(all, [e[4], e[5], e[6], e[7]]));
                    }
                    let Some(b) = all else { return false };
                    let b = [b[0] - spill, b[1] - spill, b[2] + spill, b[3] + spill];
                    if shader {
                        e[36..40].copy_from_slice(&[b[0] + spill, b[1] + spill, b[2] - b[0] - 2.0 * spill, b[3] - b[1] - 2.0 * spill]);
                    }
                    b
                }
            };
            let frame = element_frame(bounds, self.size, &self.views);
            let mut c = [bounds[0].max(frame[0]), bounds[1].max(frame[1]), bounds[2].min(frame[2]), bounds[3].min(frame[3])];
            under_cut(stack, place.cut);
            let clips: &[(usize, [f32; 4])] = if clipped { stack } else { &[] };
            for (_, r) in clips {
                c = [c[0].max(r[0]), c[1].max(r[1]), c[2].min(r[2]), c[3].min(r[3])];
            }
            if c[2] <= c[0] || c[3] <= c[1] {
                return false;
            }
            for c in [[e[4], e[5], e[6], e[7]], c] {
                painted = Some(union(painted, c));
            }
            e[4..8].copy_from_slice(&c);
            let asked = &clips[clips.len().saturating_sub(4)..];
            for j in 0..4 {
                e[32 + j] = asked.get(j).filter(|r| !holds(&self.shapes[r.0 * PER_SHAPE..], c)).map_or(-1.0, |r| r.0 as f32);
            }
            if says_group {
                e[44..52].copy_from_slice(written);
            }
        }
        // Its texts to select and its links.
        for (t, place) in self.selectable[at.selectable..].iter_mut().zip(&p.selectable) {
            under_cut(stack, place.cut);
            if let Source::Glyph(text, ..) = place.source {
                t.origin = p.texts[text as usize].at;
            }
            t.affine = turned[place.turn as usize].0;
            t.limit = stack.iter().map(|k| k.1).reduce(|a, b| [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])]);
        }
        for (l, (place, own)) in self.links[at.links..].iter_mut().zip(&p.links) {
            under_cut(stack, place.cut);
            let r = stack.iter().map(|k| k.1).fold(turned[place.turn as usize].0.bounds(*own), |r, l| [r[0].max(l[0]), r[1].max(l[1]), r[2].min(l[2]), r[3].min(l[3])]);
            // (A live document is listed cut to nothing too.)
            if l.live.is_none() && (r[2] <= r[0] || r[3] <= r[1]) {
                return false;
            }
            l.rect = r;
            l.whole = turned[place.turn as usize].0.bounds(*own);
            if l.live.is_some() {
                l.gap = stack.iter().map(|k| windows_away(l.whole, k.1)).fold(0.0, f32::max);
            }
        }
        if made[0] + made[1] > 0 {
            self.changes.moved.push(Moved { elements: at.elements..at.elements + made[0], shapes: at.shapes..at.shapes + made[1], bounds: painted.unwrap_or([0.0; 4]) });
        }
        // What is cut now, as if it had been put together here.
        for (b, a, shadow) in warn {
            if let Some(shadow) = shadow.filter(|_| a > 0.01) {
                self.check_shadow(b, shadow);
            }
            if a > 0.01 {
                self.check_clipping(b);
            }
        }
        k.cut = (std::mem::take(&mut self.shadow.this_frame), std::mem::take(&mut self.clipping.this_frame));
        true
    }

    /// The lists as long as that again.
    fn cut_to(&mut self, l: Lens) {
        self.shapes.truncate(l.shapes);
        self.shape_bounds.truncate(l.shape_bounds);
        self.points.truncate(l.points);
        self.stops.truncate(l.stops);
        self.elements.truncate(l.elements);
        self.offscreen_groups.truncate(l.offscreen_groups);
        self.particle_marks.truncate(l.particle_marks);
        self.blend_marks.truncate(l.blend_marks);
        self.picture_marks.truncate(l.picture_marks);
        self.glass_marks.truncate(l.glass_marks);
        self.glass_regions.truncate(l.glass_regions);
        self.windows_drawn.truncate(l.windows_drawn);
        self.fields.truncate(l.fields);
        self.selectable.truncate(l.selectable);
        self.links.truncate(l.links);
        self.measurements.truncate(l.measurements);
    }

    /// A piece made at the end of the lists (from `base`; they were as long as `real`), over what it
    /// was, as long as it is now (from `at`): only what differs is written, and said in `changes`.
    /// The bodies whose tile table may no longer be theirs go to `bodies`. Not the group
    /// `left_open`, whose elements only who closes it knows. Says whether any of it differed.
    fn put_over(&mut self, real: Lens, base: Lens, at: Lens, left_open: Option<usize>, changes: &mut Changes, bodies: &mut Vec<usize>) -> bool {
        fn over<T>(v: &mut [T], base: usize, at: usize) {
            for k in 0..v.len() - base {
                v.swap(at + k, base + k);
            }
        }
        fn bits(v: &[f32]) -> &[u32] {
            bytemuck::cast_slice(v)
        }
        // Two lists of numbers: where they differ, written and said.
        fn numbers(v: &mut [f32], base: usize, at: usize, unit: usize, list: &mut Vec<Range<usize>>) -> bool {
            let (kept, fresh) = v.split_at_mut(base);
            let kept = &mut kept[at..at + fresh.len()];
            let said = list.len();
            Changes::between(kept, fresh, unit, at, list);
            let differ = list.len() != said || bits(kept) != bits(fresh);
            if differ {
                kept.copy_from_slice(fresh);
            }
            differ
        }
        let points = numbers(&mut self.points, base.points, at.points, 2, &mut changes.points);
        let stops = numbers(&mut self.stops, base.stops, at.stops, 4, &mut changes.stops);
        let mut differ = points || stops;
        // Of a shape, where its body's tiles are (`a.w`) is not its own: it is worked out again below.
        let first = at.shapes / PER_SHAPE;
        let mut shapes: Vec<bool> = Vec::with_capacity((self.shapes.len() - base.shapes) / PER_SHAPE);
        {
            let (kept, fresh) = self.shapes.split_at_mut(base.shapes);
            let (kept_boxes, fresh_boxes) = self.shape_bounds.split_at_mut(base.shape_bounds);
            for (k, new) in fresh.chunks_exact(PER_SHAPE).enumerate() {
                let from = at.shapes + k * PER_SHAPE;
                let old = &mut kept[from..from + PER_SHAPE];
                let (old_box, new_box) = (&mut kept_boxes[at.shape_bounds + k], fresh_boxes[k]);
                let other = bits(&old[..3]) != bits(&new[..3]) || bits(&old[4..]) != bits(&new[4..]) || bits(old_box) != bits(&new_box);
                if other {
                    old.copy_from_slice(new);
                    *old_box = new_box;
                    Changes::add(&mut changes.shapes, from..from + PER_SHAPE);
                }
                differ |= other;
                shapes.push(other || (points && new[0] == 4.0));
            }
        }
        for k in 0..(self.elements.len() - base.elements) / PER_ELEMENT {
            let from = at.elements + k * PER_ELEMENT;
            let (kept, fresh) = self.elements.split_at_mut(base.elements);
            let (old, new) = (&mut kept[from..from + PER_ELEMENT], &mut fresh[k * PER_ELEMENT..(k + 1) * PER_ELEMENT]);
            // (Which layer a group is blended from is given out at the end: `share_layers`.)
            if old[0] == 2.0 && new[0] == 2.0 {
                new[1] = old[1];
            }
            let other = bits(old) != bits(new);
            if other {
                if old[0] == 0.0 && old[2] > 0.0 && (new[0] != 0.0 || old[1] != new[1]) {
                    let tiles = old[1] as usize * PER_SHAPE + 3;
                    if self.shapes[tiles] != 0.0 {
                        self.shapes[tiles] = 0.0;
                        Changes::add(&mut changes.shapes, tiles - 3..tiles - 3 + PER_SHAPE);
                    }
                }
                old.copy_from_slice(new);
                Changes::add(&mut changes.elements, from..from + PER_ELEMENT);
                differ = true;
            }
            if old[0] == 0.0 && (other || (0..old[2] as usize).any(|j| (old[1] as usize + j).checked_sub(first).and_then(|j| shapes.get(j)).is_none_or(|s| *s))) {
                bodies.push(from / PER_ELEMENT);
            }
        }
        for k in 0..self.offscreen_groups.len() - base.offscreen_groups {
            if left_open != Some(at.offscreen_groups + k) {
                self.offscreen_groups[at.offscreen_groups + k].0 = self.offscreen_groups[base.offscreen_groups + k].0.clone();
            }
        }
        over(&mut self.particle_marks, base.particle_marks, at.particle_marks);
        over(&mut self.blend_marks, base.blend_marks, at.blend_marks);
        over(&mut self.picture_marks, base.picture_marks, at.picture_marks);
        over(&mut self.glass_marks, base.glass_marks, at.glass_marks);
        over(&mut self.glass_regions, base.glass_regions, at.glass_regions);
        over(&mut self.windows_drawn, base.windows_drawn, at.windows_drawn);
        over(&mut self.fields, base.fields, at.fields);
        over(&mut self.selectable, base.selectable, at.selectable);
        over(&mut self.links, base.links, at.links);
        over(&mut self.measurements, base.measurements, at.measurements);
        self.cut_to(real);
        differ
    }

    /// A piece made at the end of the lists, in the place of what it was (`starts` to `ends`), when it
    /// makes more or less than it did: it ends at `now`, and what comes after it —the rest of the
    /// lists, and the pieces from the `rest`th on— moves over as much.
    fn splice(&mut self, real: Lens, base: Lens, starts: Lens, ends: Lens, now: Lens, rest: usize) {
        fn place<T>(v: &mut Vec<T>, real: usize, base: usize, gone: Range<usize>) {
            let fresh = v.split_off(base);
            v.truncate(real);
            v.splice(gone, fresh);
        }
        // (What only fills an empty list is no part of it; nor are the tile tables, made again after.)
        let real = Lens {
            shapes: if self.padded[0] { 0 } else { real.shapes },
            shape_bounds: if self.padded[0] { 0 } else { real.shape_bounds },
            elements: if self.padded[1] { 0 } else { real.elements },
            stops: if self.padded[2] { 0 } else { real.stops },
            points: self.tiles_from,
            ..real
        };
        self.padded = [false; 3];
        place(&mut self.shapes, real.shapes, base.shapes, starts.shapes..ends.shapes);
        place(&mut self.shape_bounds, real.shape_bounds, base.shape_bounds, starts.shape_bounds..ends.shape_bounds);
        place(&mut self.points, real.points, base.points, starts.points..ends.points);
        place(&mut self.stops, real.stops, base.stops, starts.stops..ends.stops);
        place(&mut self.elements, real.elements, base.elements, starts.elements..ends.elements);
        place(&mut self.offscreen_groups, real.offscreen_groups, base.offscreen_groups, starts.offscreen_groups..ends.offscreen_groups);
        place(&mut self.particle_marks, real.particle_marks, base.particle_marks, starts.particle_marks..ends.particle_marks);
        place(&mut self.blend_marks, real.blend_marks, base.blend_marks, starts.blend_marks..ends.blend_marks);
        place(&mut self.picture_marks, real.picture_marks, base.picture_marks, starts.picture_marks..ends.picture_marks);
        place(&mut self.glass_marks, real.glass_marks, base.glass_marks, starts.glass_marks..ends.glass_marks);
        place(&mut self.glass_regions, real.glass_regions, base.glass_regions, starts.glass_regions..ends.glass_regions);
        place(&mut self.windows_drawn, real.windows_drawn, base.windows_drawn, starts.windows_drawn..ends.windows_drawn);
        place(&mut self.fields, real.fields, base.fields, starts.fields..ends.fields);
        place(&mut self.selectable, real.selectable, base.selectable, starts.selectable..ends.selectable);
        place(&mut self.links, real.links, base.links, starts.links..ends.links);
        place(&mut self.measurements, real.measurements, base.measurements, starts.measurements..ends.measurements);
        self.tiles_from = self.points.len();
        self.tiles.clear();
        self.moved_along(now, ends, now, None);
        let (shape, shape_now) = (ends.shapes / PER_SHAPE, now.shapes / PER_SHAPE);
        let (element, element_now) = (ends.elements / PER_ELEMENT, now.elements / PER_ELEMENT);
        for &w in &self.track[rest..] {
            let Some(Some(k)) = self.kept.get_mut(w as usize) else { continue };
            k.starts = k.starts.plus(now, ends);
            k.ends = k.ends.plus(now, ends);
            for (s, _) in &mut k.under.clips {
                if *s >= shape {
                    *s = *s - shape + shape_now;
                }
            }
            for g in &mut k.under.groups {
                if let OpacityGroup::Layer { index, first_element, .. } = g
                    && *index >= ends.offscreen_groups
                {
                    *index = *index - ends.offscreen_groups + now.offscreen_groups;
                    *first_element = *first_element - element + element_now;
                }
            }
        }
    }

    pub fn element_count(&self) -> usize {
        self.elements.len() / PER_ELEMENT
    }

    /// Whether some glass, in that piece of the plane,
    /// has something of the scene's painted under it: an element drawn before
    /// it, seen, whose box crosses its own.
    fn glass_over_own(&self, v: [f32; 4]) -> bool {
        let of = |k: usize| &self.elements[k * PER_ELEMENT..k * PER_ELEMENT + 8];
        let count = self.element_count();
        self.glass_marks.iter().map(|m| *m as usize).filter(|m| *m < count).any(|m| {
            let g = &of(m)[4..8];
            g[0] < v[2] && g[2] > v[0] && g[1] < v[3] && g[3] > v[1] && (0..m).any(|k| {
                let e = of(k);
                e[3] > 0.004 && e[4] < e[6] && e[5] < e[7] && e[4] < g[2] && e[6] > g[0] && e[5] < g[3] && e[7] > g[1]
            })
        })
    }

    /// Whether anything may be painted in that piece of the plane. In doubt, yes: what is left out
    /// is only what the shader throws away whole (`shade`: no opacity) and what does not touch it.
    /// Stops at the first one that counts: on a surface that shows something, it costs next to nothing.
    pub fn paints_in(&self, v: [f32; 4]) -> bool {
        // Particles fly out of any box.
        !self.particle_marks.is_empty()
            || self.elements.chunks_exact(PER_ELEMENT).any(|e| {
                // (The instruments are painted whatever their opacity says.)
                let unseen = e[0] <= 3.0 && e[3] <= 0.001;
                let away = e[4] >= v[2] || e[6] <= v[0] || e[5] >= v[3] || e[7] <= v[1];
                !unseen && !away
            })
    }

    /// Whether some element of that span falls in that piece of the plane.
    fn touches_view(&self, span: &Range<u32>, v: [f32; 4]) -> bool {
        span.clone().any(|k| {
            let b = &self.elements[k as usize * PER_ELEMENT + 4..k as usize * PER_ELEMENT + 8];
            b[0] < v[2] && b[2] > v[0] && b[1] < v[3] && b[3] > v[1]
        })
    }

    fn push_shape(&mut self, p: crate::shapes::FlatShape, blend: f32) -> usize {
        let k = self.shapes.len() / PER_SHAPE;
        self.shapes.resize(self.shapes.len() + PER_SHAPE, 0.0);
        p.encode(blend, &mut self.shapes[k * PER_SHAPE..]);
        self.shape_bounds.push(p.bounds().unwrap_or([0.0; 4]));
        let raw = self.placing.raw.take().map_or(u32::MAX, |p| {
            self.placing.raws.push(p);
            self.placing.raws.len() as u32 - 1
        });
        self.placing.shapes.push((self.placing.turn, raw));
        k
    }

    /// A piece of the atlas —a glyph, an image— placed on screen. With
    /// `tint`, its alpha is a mask painted in that colour.
    #[allow(clippy::too_many_arguments)]
    /// A terminal's screen (`crate::terminal`): the backgrounds of its cells
    /// where they are not the paper, what is selected, its letters —each one
    /// from the atlas, in its cell, whatever the font's advance says—, the
    /// underlines and the cursor. Laid out in whole device pixels, so its
    /// letters are as sharp as any text of the scene.
    #[allow(clippy::too_many_arguments)]
    fn draw_terminal(&mut self, idx: usize, t: &crate::scene::TerminalSpec, c: Ctx, texts: &[String], tip: &mut Texts, mult: f32, affine: Affine, clips: &mut Vec<(usize, [f32; 4])>) {
        use alacritty_terminal::grid::Dimensions;
        use alacritty_terminal::term::cell::Flags;
        use alacritty_terminal::vte::ansi::CursorShape;
        let s = tip.scale().max(0.5);
        let snap = |v: f32| (v * s).round() / s;
        let (x0, y0, w, h) = (snap(t.target.0.eval(c)), snap(t.target.1.eval(c)), t.target.2.eval(c), t.target.3.eval(c));
        let px = t.px.eval(c).clamp(4.0, 96.0);
        let mut style = crate::scene::Style::new(px, crate::scene::color(1.0, 1.0, 1.0));
        style.family = t.family;
        style.line_height = t.line_height;
        // The cell: the font's advance (ten letters measured, for the fraction) and its line, in whole device pixels.
        let probe = tip.layout(usize::MAX - 7 - (px.to_bits() as usize & 0xffff), LayoutKey::new("MMMMMMMMMM", &style, None));
        let Some(probe) = probe.filter(|m| m.size.0 > 0.0) else { return };
        let cw = ((probe.size.0 / 10.0) * s).round().max(1.0) / s;
        let ch = ((px * t.line_height) * s).round().max(1.0) / s;
        let cols = ((w / cw).floor() as i32).clamp(2, 1000) as u16;
        let rows = ((h / ch).floor() as i32).clamp(1, 500) as u16;
        let mut colors = crate::terminal::DEFAULT_COLORS;
        for (k, col) in t.colors.iter().enumerate().take(18) {
            colors[k] = [col[0].eval(c), col[1].eval(c), col[2].eval(c)].map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8);
        }
        let folder = t.folder.as_ref().map(|f| content_text(f, c, texts).into_owned());
        let env = t.env.as_ref().map(|f| content_text(f, c, texts).into_owned());
        self.terminals.push(crate::gpu::PlacedTerminal { name: t.name, zone: t.zone, origin: (x0, y0), cell: (cw, ch), cols, rows, run: t.run.eval(c) > 0.5, command: t.command.clone(), folder, env, colors });
        let a = t.alpha.eval_shown(c).clamp(0.0, 1.0) * mult;
        if a <= 0.001 {
            return;
        }
        let rgb = |c: [u8; 3]| [c[0] as f32 / 255.0, c[1] as f32 / 255.0, c[2] as f32 / 255.0];
        let cursor_rgb = t.cursor.as_ref().map(|k| [k[0].eval(c), k[1].eval(c), k[2].eval(c)]);
        let selection_rgb = t.selection.as_ref().map(|k| [k[0].eval(c), k[1].eval(c), k[2].eval(c)]);
        // Clipped to its box: a line wider than it (while it is resized) is not seen past it.
        let rect = crate::shapes::FlatShape { kind: 1, cx: x0 + w * 0.5, cy: y0 + h * 0.5, mx: w * 0.5, my: h * 0.5, radius: 0.0, rotation: 0.0, ex: 1.0, ey: 1.0, stroke: 0.0, steps: 0.0, affine };
        let limit = rect.bounds().unwrap_or([0.0; 4]);
        let kf = self.push_shape(rect, 0.0);
        clips.push((kf, limit));
        let focused = crate::terminal::with(|r| r.focus == Some(t.name) && r.window_keys);
        let session = crate::terminal::with(|r| r.sessions.get(t.name).map(|s| (s.term.clone(), s.shared.clone())));
        if let Some((term, shared)) = session {
            *shared.palette.lock().unwrap() = colors;
            let term = term.lock();
            let content = term.renderable_content();
            let (ink, paper) = (colors[0], colors[1]);
            let offset = content.display_offset as i32;
            let selection = content.selection;
            let cursor = content.cursor;
            let set = content.colors;
            let rows_n = term.screen_lines() as i32;
            // Each distinct letter is laid out once a frame (and once at all, in the atlas).
            let mut glyphs: std::collections::HashMap<(char, u8, Vec<char>), Option<std::sync::Arc<crate::text::Layout>>> = std::collections::HashMap::new();
            let mut letters: Vec<([f32; 2], (char, u8, Vec<char>), [f32; 3], f32)> = Vec::with_capacity(cols as usize * rows as usize);
            let mut lines: Vec<([f32; 4], [f32; 3])> = Vec::new();
            let mut drawn_cells: Vec<([f32; 2], crate::terminal::Drawn, [f32; 3])> = Vec::new();
            let mut seen_text = String::new();
            let mut last_row = i32::MIN;
            // A run of cells of the same background, painted as one rectangle.
            let mut run: Option<(i32, usize, usize, [u8; 3])> = None;
            let mut runs: Vec<(i32, usize, usize, [u8; 3])> = Vec::new();
            for cell in content.display_iter {
                let row = cell.point.line.0 + offset;
                if row < 0 || row >= rows_n {
                    continue;
                }
                if self.collect_texts && row != last_row {
                    if last_row != i32::MIN {
                        seen_text.push('\n');
                    }
                    last_row = row;
                }
                let col = cell.point.column.0;
                let flags = cell.flags;
                if flags.contains(Flags::WIDE_CHAR_SPACER) || flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
                    continue;
                }
                let bold = flags.contains(Flags::BOLD);
                let mut fg = crate::terminal::resolve(cell.fg, &colors, set, bold);
                let mut bg = crate::terminal::resolve(cell.bg, &colors, set, false);
                if flags.contains(Flags::DIM) {
                    fg = crate::terminal::dim(fg);
                }
                if flags.contains(Flags::INVERSE) {
                    std::mem::swap(&mut fg, &mut bg);
                }
                let span = if flags.contains(Flags::WIDE_CHAR) { 2 } else { 1 };
                // The background, joined with the cells beside it of the same one.
                let painted = bg != paper;
                match &mut run {
                    Some((r, _, end, b)) if *r == row && *end == col && *b == bg && painted => *end = col + span,
                    _ => {
                        if let Some(done) = run.take() {
                            runs.push(done);
                        }
                        if painted {
                            run = Some((row, col, col + span, bg));
                        }
                    }
                }
                let ch_ = cell.c;
                if self.collect_texts {
                    seen_text.push(if ch_ == '\0' { ' ' } else { ch_ });
                }
                if flags.contains(Flags::HIDDEN) {
                    continue;
                }
                let (cx, cy) = (x0 + col as f32 * cw, y0 + row as f32 * ch);
                let dim_a = 1.0;
                if let Some(d) = crate::terminal::drawn(ch_) {
                    drawn_cells.push(([cx, cy], d, rgb(fg)));
                } else if ch_ != ' ' && ch_ != '\t' && ch_ != '\0' {
                    let looks = (bold as u8) | ((flags.contains(Flags::ITALIC) as u8) << 1);
                    let extra: Vec<char> = cell.zerowidth().map(|z| z.to_vec()).unwrap_or_default();
                    letters.push(([cx, cy], (ch_, looks, extra), rgb(fg), dim_a));
                }
                let under = flags.intersects(Flags::ALL_UNDERLINES);
                if under {
                    let thick = (1.0 / s).max(px / 14.0).round().max(1.0 / s);
                    lines.push(([cx, cy + ch - thick - (ch - px) * 0.25, cw * span as f32, thick], rgb(fg)));
                }
                if flags.contains(Flags::STRIKEOUT) {
                    let thick = (1.0 / s).max(px / 14.0).round().max(1.0 / s);
                    lines.push(([cx, cy + ch * 0.52, cw * span as f32, thick], rgb(fg)));
                }
            }
            if let Some(done) = run.take() {
                runs.push(done);
            }
            for (row, from, to, bg) in runs {
                self.flat_rect([x0 + from as f32 * cw, y0 + row as f32 * ch, (to - from) as f32 * cw, ch], rgb(bg), a, affine, clips);
            }
            // What is selected, behind the letters.
            if let Some(sel) = selection {
                let tone = selection_rgb.unwrap_or([0.25, 0.42, 0.62]);
                for row in 0..rows_n {
                    let line = alacritty_terminal::index::Line(row - offset);
                    if line < sel.start.line || line > sel.end.line {
                        continue;
                    }
                    let from = if line == sel.start.line || sel.is_block { sel.start.column.0 } else { 0 };
                    let to = if line == sel.end.line || sel.is_block { sel.end.column.0 + 1 } else { cols as usize };
                    if to > from {
                        self.flat_rect([x0 + from as f32 * cw, y0 + row as f32 * ch, (to - from) as f32 * cw, ch], tone, a * 0.85, affine, clips);
                    }
                }
            }
            // The cursor: a block (its letter in the paper's colour on it), a bar or a line, and only an outline
            // while another thing has the keys. Not while the history is scrolled.
            let cur_row = cursor.point.line.0 + offset;
            let cur_rgb = cursor_rgb.unwrap_or(rgb(ink));
            let mut on_cursor: Option<(usize, i32)> = None;
            if cursor.shape != CursorShape::Hidden && (0..rows_n).contains(&cur_row) {
                let target = [x0 + cursor.point.column.0 as f32 * cw, y0 + cur_row as f32 * ch];
                // Typing, it is at its next cell at once —a block sliding there would hide, for a moment,
                // the letter just typed, and typing would feel late— and a faint trail behind it fades
                // along the way it went (a short way along its line, 70 ms easing out). Anything else
                // —a new line, a jump, motion reduced— and there is no trail.
                let clock = self.clock;
                let reduced = self.reduced_motion;
                let g = self.cursor_glides.entry(t.name).or_insert((target, target, clock));
                if g.0 != target {
                    let k = ((clock - g.2) / 0.07).clamp(0.0, 1.0);
                    let e = 1.0 - (1.0 - k).powi(3);
                    let shown = [g.1[0] + (g.0[0] - g.1[0]) * e, g.1[1] + (g.0[1] - g.1[1]) * e];
                    let short = (target[1] - g.0[1]).abs() < 0.5 && (target[0] - g.0[0]).abs() <= cw * 12.0;
                    *g = (target, if short && !reduced { shown } else { target }, clock);
                }
                let k = ((clock - g.2) / 0.07).clamp(0.0, 1.0);
                let e = 1.0 - (1.0 - k).powi(3);
                let (cx, cy) = (snap(g.0[0]), snap(g.0[1]));
                let thin = (1.0 / s).max((px / 8.0 * s).round() / s);
                if k < 1.0 {
                    let next = clock + 0.008;
                    self.wake_at = Some(self.wake_at.map_or(next, |w| w.min(next)));
                    // The trail: from where it was shown going, to its cell, fading.
                    if focused && g.1 != g.0 {
                        let from = g.1[0] + (g.0[0] - g.1[0]) * e;
                        let (l, r) = (from.min(cx), from.max(cx));
                        let h = if cursor.shape == CursorShape::Underline { thin } else { ch };
                        let y = if cursor.shape == CursorShape::Underline { cy + ch - thin } else { cy };
                        self.flat_rect([snap(l), y, (r - l).max(0.0) + if cursor.shape == CursorShape::Beam { thin.max(2.0 / s) } else { cw }, h], cur_rgb, a * 0.28 * (1.0 - e), affine, clips);
                    }
                }
                match (focused, cursor.shape) {
                    (true, CursorShape::Block) => {
                        self.flat_rect([cx, cy, cw, ch], cur_rgb, a, affine, clips);
                        on_cursor = Some((cursor.point.column.0, cur_row));
                    }
                    (true, CursorShape::Beam) => self.flat_rect([cx, cy, thin.max(2.0 / s), ch], cur_rgb, a, affine, clips),
                    (true, CursorShape::Underline) => self.flat_rect([cx, cy + ch - thin, cw, thin], cur_rgb, a, affine, clips),
                    _ => {
                        // Hollow: four thin sides.
                        let e = 1.0 / s;
                        self.flat_rect([cx, cy, cw, e], cur_rgb, a * 0.8, affine, clips);
                        self.flat_rect([cx, cy + ch - e, cw, e], cur_rgb, a * 0.8, affine, clips);
                        self.flat_rect([cx, cy, e, ch], cur_rgb, a * 0.8, affine, clips);
                        self.flat_rect([cx + cw - e, cy, e, ch], cur_rgb, a * 0.8, affine, clips);
                    }
                }
            }
            drop(term);
            for (at, key, fg, la) in letters {
                let layout = glyphs.entry(key.clone()).or_insert_with(|| {
                    let mut text = key.0.to_string();
                    text.extend(key.2.iter());
                    let base = if key.1 & 1 != 0 { LayoutKey::new(&text, &style, None).weighted(700) } else { LayoutKey::new(&text, &style, None) };
                    let lk = if key.1 & 2 != 0 { LayoutKey::marked(text.clone(), vec![(0, text.len() as u32, crate::markdown::ITALIC)], &if key.1 & 1 != 0 { crate::scene::Style { weight: 700, ..style.clone() } } else { style.clone() }, None) } else { base };
                    // (Its own place: the last layout seen at a place is shown while a new one comes,
                    // and two letters must never stand in for each other.)
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    std::hash::Hash::hash(&lk, &mut h);
                    let place = (std::hash::Hasher::finish(&h) as usize) | (1usize << (usize::BITS - 2));
                    tip.layout(place, lk)
                });
                let Some(m) = layout else { continue };
                let col = ((at[0] - x0) / cw).round() as usize;
                let row = ((at[1] - y0) / ch).round() as i32;
                let tint = if on_cursor == Some((col, row)) { rgb(paper) } else { fg };
                // A letter wider than its cell (an emoji, a glyph of another font) keeps its place on the left.
                let (tx, ty) = (snap(at[0]), snap(at[1] + (ch - m.size.1) * 0.5));
                for g in &m.glyphs {
                    let d = [tx + g.rect[0], ty + g.rect[1], g.rect[2], g.rect[3]];
                    self.sprite(d, g.uv, a * la, if g.colored { None } else { Some(tint) }, true, false, affine, clips);
                }
            }
            for (r, col) in lines {
                self.flat_rect(r, col, a, affine, clips);
            }
            // The box-drawing and block characters, by hand: their lines cross each cell whole and
            // meet the next one's, at the font's weight.
            let light = ((px / 13.0 * s).round().max(1.0)) / s;
            for (at, d, col) in drawn_cells {
                let [x, y] = at;
                match d {
                    crate::terminal::Drawn::Block(b, k) => self.flat_rect([x + b[0] * cw, y + b[1] * ch, b[2] * cw, b[3] * ch], col, a * k, affine, clips),
                    crate::terminal::Drawn::Arms(arms) => {
                        let (mx, my) = (snap(x + cw * 0.5), snap(y + ch * 0.5));
                        let width = |w: u8| if w == 2 { light * 2.0 } else { light };
                        let gap = light * 1.5;
                        let hline = |me: &mut Self, from: f32, to: f32, w: u8| {
                            let t = width(w);
                            if w == 3 {
                                me.flat_rect([from, snap(my - gap - t * 0.5), to - from, t], col, a, affine, clips);
                                me.flat_rect([from, snap(my + gap - t * 0.5), to - from, t], col, a, affine, clips);
                            } else {
                                me.flat_rect([from, snap(my - t * 0.5), to - from, t], col, a, affine, clips);
                            }
                        };
                        let half = |w: u8| if w == 0 { 0.0 } else { width(w) * 0.5 + if w == 3 { gap } else { 0.0 } };
                        let reach_v = half(arms[2]).max(half(arms[3]));
                        let reach_h = half(arms[0]).max(half(arms[1]));
                        if arms[0] > 0 {
                            hline(self, x, mx + reach_v, arms[0]);
                        }
                        if arms[1] > 0 {
                            hline(self, mx - reach_v, x + cw, arms[1]);
                        }
                        let vline = |me: &mut Self, from: f32, to: f32, w: u8| {
                            let t = width(w);
                            if w == 3 {
                                me.flat_rect([snap(mx - gap - t * 0.5), from, t, to - from], col, a, affine, clips);
                                me.flat_rect([snap(mx + gap - t * 0.5), from, t, to - from], col, a, affine, clips);
                            } else {
                                me.flat_rect([snap(mx - t * 0.5), from, t, to - from], col, a, affine, clips);
                            }
                        };
                        if arms[2] > 0 {
                            vline(self, y, my + reach_h, arms[2]);
                        }
                        if arms[3] > 0 {
                            vline(self, my - reach_h, y + ch, arms[3]);
                        }
                    }
                    crate::terminal::Drawn::Round { right, down } => {
                        // A quarter of a rounded outline whose corner is this cell's middle, cut to the cell.
                        let (mx, my) = (snap(x + cw * 0.5), snap(y + ch * 0.5));
                        let r = (cw.min(ch) * 0.5).max(light);
                        // (The outline is drawn across its box's edge: that edge goes down the middle of the pixels the straight lines take.)
                        let (lx, ty) = (snap(mx - light * 0.5), snap(my - light * 0.5));
                        let (ex, ey) = (lx + light * 0.5, ty + light * 0.5);
                        let (bx, by) = (if right { ex } else { ex - cw * 2.0 }, if down { ey } else { ey - ch * 2.0 });
                        let shape = crate::shapes::FlatShape { kind: 1, cx: bx + cw, cy: by + ch, mx: cw, my: ch, radius: r, rotation: 0.0, ex: 1.0, ey: 1.0, stroke: light, steps: 0.0, affine };
                        let cell = crate::shapes::FlatShape { kind: 1, cx: x + cw * 0.5, cy: y + ch * 0.5, mx: cw * 0.5, my: ch * 0.5, radius: 0.0, rotation: 0.0, ex: 1.0, ey: 1.0, stroke: 0.0, steps: 0.0, affine };
                        let limit = cell.bounds().unwrap_or([0.0; 4]);
                        let kc = self.push_shape(cell, 0.0);
                        clips.push((kc, limit));
                        let (kf, b) = (self.push_shape(shape, 0.0), shape.bounds().unwrap_or([0.0; 4]));
                        self.element(0.0, b, clips, |e| {
                            affine.encode(&mut e[44..52]);
                            e[1] = kf as f32;
                            e[2] = 1.0;
                            e[3] = a;
                            e[8..11].copy_from_slice(&col);
                        });
                        clips.pop();
                    }
                }
            }
            if self.collect_texts && !seen_text.trim().is_empty() {
                self.texts_seen.push(SeenText { at: idx, text: seen_text.trim_end().to_owned(), bounds: limit, ink: limit, clipped: false, left: true, room: limit });
            }
        }
        clips.pop();
    }

    /// A plain rectangle of a colour (a terminal's cell backgrounds, its cursor, an underline).
    fn flat_rect(&mut self, r: [f32; 4], rgb: [f32; 3], alpha: f32, affine: Affine, clips: &[(usize, [f32; 4])]) {
        let shape = crate::shapes::FlatShape { kind: 1, cx: r[0] + r[2] * 0.5, cy: r[1] + r[3] * 0.5, mx: r[2] * 0.5, my: r[3] * 0.5, radius: 0.0, rotation: 0.0, ex: 1.0, ey: 1.0, stroke: 0.0, steps: 0.0, affine };
        let (kf, b) = (self.push_shape(shape, 0.0), shape.bounds().unwrap_or([0.0; 4]));
        self.element(0.0, b, clips, |e| {
            affine.encode(&mut e[44..52]);
            e[1] = kf as f32;
            e[2] = 1.0;
            e[3] = alpha;
            e[8..11].copy_from_slice(&rgb);
        });
    }

    /// The lines across what is struck through (`~~…~~`): each a box of the
    /// text's line (`Layout::spans`, from the text's corner `at`) and a colour.
    fn strike_through(&mut self, lines: &[([f32; 4], [f32; 3])], at: (f32, f32), alpha: f32, affine: Affine, clips: &[(usize, [f32; 4])]) {
        for (b, col) in lines {
            let tall = b[3] - b[1];
            let thick = (tall * 0.06).clamp(1.0, 3.0);
            let (cx, cy) = (at.0 + (b[0] + b[2]) * 0.5, at.1 + b[1] + tall * 0.55);
            let rect = crate::shapes::FlatShape { kind: 1, cx, cy, mx: (b[2] - b[0]) * 0.5, my: thick * 0.5, radius: 0.0, rotation: 0.0, ex: 1.0, ey: 1.0, stroke: 0.0, steps: 0.0, affine };
            let (k, bounds) = (self.push_shape(rect, 0.0), rect.bounds().unwrap_or([0.0; 4]));
            self.placing.next = Some(Source::Flat(0.0, 0.0, false));
            self.element(0.0, bounds, clips, |e| {
                affine.encode(&mut e[44..52]);
                e[1] = k as f32;
                e[2] = 1.0;
                e[3] = alpha;
                e[8..11].copy_from_slice(col);
            });
        }
    }

    fn sprite(&mut self, d: [f32; 4], uv: [f32; 4], alpha: f32, tint: Option<[f32; 3]>, text: bool, sharp: bool, affine: Affine, clips: &[(usize, [f32; 4])]) {
        let bounds = affine.bounds([d[0], d[1], d[0] + d[2], d[1] + d[3]]);
        // Letters are laid out at the size they are drawn, and pixel art keeps its pixels.
        let taps = if text || sharp { 0.0 } else { minify_cap(&bounds) };
        self.placing.next.get_or_insert(Source::Dest(0.0, !(text || sharp)));
        self.element(1.0, [bounds[0] - 1.0, bounds[1] - 1.0, bounds[2] + 1.0, bounds[3] + 1.0], clips, |e| {
            e[13] = taps;
            affine.encode(&mut e[44..52]);
            e[3] = alpha;
            if let Some(rgb) = tint {
                e[2] = if text { 2.0 } else { 1.0 };
                e[8..11].copy_from_slice(&rgb);
            }
            if sharp {
                e[12] = 1.0;
            }
            e[36..40].copy_from_slice(&d);
            e[40..44].copy_from_slice(&uv);
        });
    }

    /// A letter with its text's effects: its gradient, outline and shadow
    /// (`looks`, see the text's arm in `compose`), in a box grown by `pad` so
    /// the outline and the shadow fit.
    #[allow(clippy::too_many_arguments)]
    fn sprite_with_effects(&mut self, d: [f32; 4], uv: [f32; 4], alpha: f32, tint: [f32; 3], colored: bool, looks: &[f32; 20], pad: f32, affine: Affine, clips: &[(usize, [f32; 4])]) {
        let bounds = affine.bounds([d[0] - pad, d[1] - pad, d[0] + d[2] + pad, d[1] + d[3] + pad]);
        self.placing.next = Some(Source::Dest(pad, false));
        self.element(1.0, [bounds[0] - 1.0, bounds[1] - 1.0, bounds[2] + 1.0, bounds[3] + 1.0], clips, |e| {
            affine.encode(&mut e[44..52]);
            e[2] = if colored { 0.0 } else { 2.0 };
            e[3] = alpha;
            e[8..11].copy_from_slice(&tint);
            e[12..15].copy_from_slice(&looks[15..18]);
            e[15] = looks[0];
            e[16..20].copy_from_slice(&looks[1..5]);
            e[20] = looks[5];
            e[21] = looks[6];
            e[23] = 1.0;
            e[24..27].copy_from_slice(&looks[8..11]);
            e[27] = looks[7];
            e[28..32].copy_from_slice(&looks[11..15]);
            e[36..40].copy_from_slice(&d);
            e[40..44].copy_from_slice(&uv);
        });
    }

    /// A shadow is never cut on purpose. If the shape fits whole in the
    /// surface and its shadow does not, the edge is left straight and whoever
    /// sees it has nowhere to look: the shadow is not declared with a size, it
    /// comes from two numbers. The computation is already done up there;
    /// reporting it costs four subtractions.
    fn check_shadow(&mut self, shape: [f32; 4], (dx, dy, d): (f32, f32, f32)) {
        // Past the screen's edge there is nothing to see it cut: a Dock that floats
        // a few pixels over the bottom of a surface that covers the monitor has its
        // shadow end where the screen ends, as any shadow there would.
        if self.shadow.told || self.screen_edges {
            return;
        }
        let (w, height) = self.own_size;
        // What the shadow asks for is its own numbers: offset and blur. The
        // margins the render keeps do not count, or the warning would mention
        // two pixels nobody wrote.
        let missing = [d - dx - shape[0], d - dy - shape[1], shape[2] + dx + d - w, shape[3] + dy + d - height];
        // Only on the sides where the shape floats inside. A bar attached to
        // the top edge has its shadow cut at the top, of course: there was no
        // room there nor was it wanted. What does not explain itself is a card
        // that fits whole and whose shadow, even so, hits the edge.
        let floats = [shape[0] > 0.5, shape[1] > 0.5, shape[2] < w - 0.5, shape[3] < height - 0.5];
        let sides = ["on the left", "above", "on the right", "below"];
        let told: Vec<String> = (0..4)
            .filter(|&k| floats[k] && missing[k] > 0.5)
            .map(|k| format!("{:.0} px {}", missing[k].ceil(), sides[k]))
            .collect();
        let worst = missing.iter().zip(floats).filter(|(_, f)| *f).map(|(v, _)| *v).fold(0.0f32, f32::max);
        if told.is_empty() {
            return;
        }
        crate::layout::note("shadow_cut", format!("a shadow is cut: it needs {} more than this {:.0} x {:.0} surface has. The shape fits; its shadow does not", told.join(" and "), w, height));
        self.shadow.note(worst, || {
            format!(
                "render · a shadow is cut: it needs {} more than this {:.0} x {:.0} surface has. The shape fits; its shadow does not",
                told.join(" and "),
                w,
                height
            )
        });
    }

    /// And the same for the shape, which is what really looks cut when a
    /// panel grows more than its surface has. Sticking out of an edge on
    /// purpose is legitimate —the neck of a little ball hangs from the top
    /// edge, and there is no room to spare there nor is it wanted—, so it is
    /// only reported for what **almost entirely** fitted: if three quarters of
    /// what is drawn are inside and the rest hits the edge, the one that fell
    /// short is the surface, and nobody will see it in `--check` because where
    /// a card ends is a computation that only exists while it runs.
    fn check_clipping(&mut self, shape: [f32; 4]) {
        if self.clipping.told {
            return;
        }
        let (w, height) = self.own_size;
        let (size_x, size_y) = (shape[2] - shape[0], shape[3] - shape[1]);
        if size_x <= 0.5 || size_y <= 0.5 {
            return;
        }
        let missing = [-shape[0], -shape[1], shape[2] - w, shape[3] - height];
        let inside_x = (shape[2].min(w) - shape[0].max(0.0)).max(0.0) / size_x;
        let inside_y = (shape[3].min(height) - shape[1].max(0.0)).max(0.0) / size_y;
        let almost = [inside_x, inside_y, inside_x, inside_y];
        //  And only what is seen at all: what a scene parks far below its
        //  surface is not cut on the right, however far its side reaches.
        let across = [inside_y, inside_x, inside_y, inside_x];
        let sides = ["on the left", "above", "on the right", "below"];
        let counts = |k: usize| !self.attached_edges[k] && missing[k] > 0.5 && almost[k] >= 0.75 && across[k] > 0.0;
        let told: Vec<String> = (0..4).filter(|&k| counts(k)).map(|k| format!("{:.0} px {}", missing[k].ceil(), sides[k])).collect();
        if told.is_empty() {
            return;
        }
        let worst = (0..4).filter(|&k| counts(k)).map(|k| missing[k]).fold(0.0f32, f32::max);
        crate::layout::note("drawing_cut", format!("a drawing is cut: it needs {} more than this {:.0} x {:.0} surface has. Almost all of it is inside, so it looks like the surface is the one that fell short", told.join(" and "), w, height));
        self.clipping.note(worst, || {
            format!(
                "render · a drawing is cut: it needs {} more than this {:.0} x {:.0} surface has. Almost all of it is inside, so it looks like the surface is the one that fell short",
                told.join(" and "),
                w,
                height
            )
        });
    }

    /// The shadow business, once it is fully known: the scene has gone
    /// still, or the count has gone a quarter of a second without growing.
    pub fn report_pending(&mut self) {
        for message in [self.shadow.flush(), self.clipping.flush()].into_iter().flatten() {
            eprintln!("{message}");
        }
    }

    /// That the compositor blurs what is behind these shapes: their strips,
    /// each one separately —the union of their silhouettes is that of the
    /// body, minus the neck where two blend, which has its own strips below
    /// (`blend_necks`, #170)— and clipped.
    fn request_glass(&mut self, flats: &[crate::shapes::FlatShape], blends: &[f32], clips: &[(usize, [f32; 4])], lens: bool) {
        let mut cut = [f32::MIN, f32::MIN, f32::MAX, f32::MAX];
        for (_, r) in clips {
            cut = [cut[0].max(r[0]), cut[1].max(r[1]), cut[2].min(r[2]), cut[3].min(r[3])];
        }
        for p in flats {
            let (ox, oy) = p.affine.apply(p.cx, p.cy);
            // A rounded box or an ellipse is laid on the surface's pixels where it is, every frame (its formula costs nothing): strips
            // measured at the origin and shifted by a fraction of a pixel, then rounded outwards into the region, let the blur show past
            // the edge by up to two pixels, a stepped halo round the corners as soon as the shape is not on whole pixels.
            if let Some(rows) = rows_on_pixels(p, ox, oy) {
                self.glass_regions.extend(rows.into_iter().map(|f| [f[0].max(cut[0]), f[1].max(cut[1]), f[2].min(cut[2]), f[3].min(cut[3])]).filter(|f| f[2] > f[0] && f[3] > f[1]).map(|f| (f, if lens { Behind::Lens } else { Behind::Blur })));
                continue;
            }
            let mut at_origin = *p;
            (at_origin.cx, at_origin.cy, at_origin.affine.t) = (0.0, 0.0, [0.0, 0.0]);
            // A path is its points: they go in the key by what they say, not by where they are in
            // the list, which moves when anything drawn before it changes. Measured every frame, a
            // path's strips cost most of a millisecond each, and a dozen still glass bodies made
            // of strokes cost ten while another one moved, or while their group did (#148).
            let (points_key, points): (u64, &[f32]) = if p.kind == 4 {
                let (first, n) = (at_origin.radius as usize * 2, at_origin.ex as usize * 2);
                let mine = self.points.get(first..first + n).unwrap_or(&[]);
                let mut h = std::collections::hash_map::DefaultHasher::new();
                // To 1/64 of a pixel (the strips are found to a quarter): the points are kept
                // from the path's centre, and moving it by a fraction of a pixel left them a
                // rounding apart, so a stroke that only moved was never found again.
                for v in mine {
                    std::hash::Hasher::write_i32(&mut h, (v * 64.0).round() as i32);
                }
                (std::hash::Hasher::finish(&h) | 1, &self.points[..])
            } else {
                (0, &[])
            };
            let radius = if p.kind == 4 { 0.0 } else { at_origin.radius };
            let key = [at_origin.kind as f32, at_origin.mx, at_origin.my, radius, at_origin.rotation, if at_origin.kind == 1 { at_origin.steps } else { at_origin.ex }, at_origin.ey, at_origin.stroke, at_origin.affine.m[0], at_origin.affine.m[1], at_origin.affine.m[2], at_origin.affine.m[3]].map(f32::to_bits);
            // Read where it is kept, not copied out of it (the cache and the regions are two fields).
            let cached = self.glass_cache.entry((key, points_key)).or_insert_with(|| (strips_of(&at_origin, points), false));
            cached.1 = true;
            self.glass_regions.extend(cached.0.iter().map(|f| [(f[0] + ox).max(cut[0]), (f[1] + oy).max(cut[1]), (f[2] + ox).min(cut[2]), (f[3] + oy).min(cut[3])]).filter(|f| f[2] > f[0] && f[3] > f[1]).map(|f| (f, if lens { Behind::Lens } else { Behind::Blur })));
        }
        // Where two shapes of the body melt the body is more than the shapes: the neck between them, which
        // the shader draws and the strips above do not reach (the wallpaper stayed sharp in it).
        if blends.len() == flats.len() && flats.len() > 1 && blends[1..].iter().any(|k| *k >= 0.5) {
            let key = neck_key(flats, blends);
            let cached = self.neck_cache.entry(key).or_insert_with(|| (blend_necks(flats, blends), false));
            cached.1 = true;
            self.glass_regions.extend(cached.0.iter().map(|f| [f[0].max(cut[0]), f[1].max(cut[1]), f[2].min(cut[2]), f[3].min(cut[3])]).filter(|f| f[2] > f[0] && f[3] > f[1]).map(|f| (f, if lens { Behind::Lens } else { Behind::Blur })));
        }
    }

    /// An element only exists if its box, clipped, touches the screen.
    /// A big body —a bar round the screen, a frame with an audio visualiser
    /// standing on it— is one quad over all of its box, and every pixel of it
    /// used to go through all of its shapes, twice with a shadow: a frame of
    /// 88 shapes on a 3440×1440 monitor was close to a thousand million
    /// distances a frame, most of them for the empty middle of the screen.
    /// Here its box is cut into tiles of `BODY_TILE` px, and each tile is told
    /// which of the body's shapes can reach it: as near as the body can be seen
    /// (its edge, its shadow), plus as far as any two of its shapes melt
    /// (half again, for the smooth minimum to have let go), plus its dome's
    /// handover. A shape farther than that changes nothing a pixel there shows,
    /// so the shader only measures those, and a tile none reaches is not
    /// painted at all. The table goes at the end of `points`, and the body's
    /// first shape says where (`a.w`, one more than the place; 0: no table).
    /// `changes`: where doing it left `points` and the shapes otherwise than they were.
    fn tile_bodies(&mut self, changes: &mut Changes) {
        self.tiles_from = self.points.len();
        self.tiles.clear();
        for k in 0..self.element_count() {
            let e = &self.elements[k * PER_ELEMENT..(k + 1) * PER_ELEMENT];
            if e[0] != 0.0 {
                continue;
            }
            let (first, n) = (e[1] as usize, e[2] as usize);
            if n == 0 || (first + n) * PER_SHAPE > self.shapes.len() {
                continue;
            }
            let at = self.points.len();
            let mut table = std::mem::take(&mut self.table);
            let tiled = self.table_of(k, at, &mut table);
            if tiled {
                self.points.extend_from_slice(&table);
                self.tiles.push((k as u32, at as u32, table.len() as u32));
            }
            self.table = table;
            self.tiles_at(first, if tiled { at + 1 } else { 0 }, changes);
        }
    }

    /// A body's first shape says where its table is: one more than the place, or 0.
    fn tiles_at(&mut self, first: usize, at: usize, changes: &mut Changes) {
        let slot = first * PER_SHAPE + 3;
        if self.shapes[slot] != at as f32 {
            self.shapes[slot] = at as f32;
            Changes::add(&mut changes.shapes, first * PER_SHAPE..(first + 1) * PER_SHAPE);
        }
    }

    /// The tables of only these bodies, over the ones they had; all of them, if one is no longer as long.
    fn tile_again(&mut self, bodies: &[usize], changes: &mut Changes) {
        for &k in bodies {
            let (first, n) = (self.elements[k * PER_ELEMENT + 1] as usize, self.elements[k * PER_ELEMENT + 2] as usize);
            if n == 0 || (first + n) * PER_SHAPE > self.shapes.len() {
                continue;
            }
            let had = self.tiles.binary_search_by_key(&(k as u32), |t| t.0).ok().map(|i| (self.tiles[i].1 as usize, self.tiles[i].2 as usize));
            let mut table = std::mem::take(&mut self.table);
            let tiled = self.table_of(k, had.map_or(0, |h| h.0), &mut table);
            let same_room = had.map_or(0, |h| h.1) == if tiled { table.len() } else { 0 };
            if same_room && let Some((at, len)) = had {
                Changes::between(&self.points[at..at + len], &table, len, at, &mut changes.points);
                self.points[at..at + len].copy_from_slice(&table);
            }
            self.table = table;
            if !same_room {
                let was = self.points.len();
                self.points.truncate(self.tiles_from);
                let from = self.tiles_from;
                self.tile_bodies(changes);
                Changes::add(&mut changes.points, from..self.points.len().max(from));
                // (None left at all: what fills an empty list again.)
                if self.points.is_empty() {
                    self.points.resize(2, 0.0);
                    Changes::add(&mut changes.points, 0..2.min(was));
                }
                return;
            }
            self.tiles_at(first, had.map_or(0, |h| h.0 + 1), changes);
        }
    }

    /// The tile table of body `k`, to go at `at` of `points`; `false`, it needs none.
    fn table_of(&self, k: usize, at: usize, table: &mut Vec<f32>) -> bool {
        const BODY_TILE: f32 = 64.0;
        const LEAST_TILES: usize = 8;
        const MOST_TILES: usize = 16384;
        table.clear();
        let e = &self.elements[k * PER_ELEMENT..(k + 1) * PER_ELEMENT];
        let (first, n) = (e[1] as usize, e[2] as usize);
        if n < LEAST_SHAPES {
            return false;
        }
        let b = [e[4], e[5], e[6], e[7]];
        let (x0, y0) = ((b[0] / BODY_TILE).floor() * BODY_TILE, (b[1] / BODY_TILE).floor() * BODY_TILE);
        let cols = (((b[2] - x0) / BODY_TILE).ceil().max(1.0)) as usize;
        let rows = (((b[3] - y0) / BODY_TILE).ceil().max(1.0)) as usize;
        if cols * rows < LEAST_TILES || cols * rows > MOST_TILES {
            return false;
        }
        let shadow = (e[31] > 0.0).then_some((e[28], e[29], e[30].max(0.0)));
        let dome = e[40] > 0.0 && e[55].abs() > 0.0005;
        let melt = (first..first + n).map(|j| self.shapes[j * PER_SHAPE + 1].max(0.0)).fold(0.0f32, f32::max);
        let seen = 4.0f32.max(shadow.map_or(0.0, |s| s.2 + 2.0)).max(if dome { 52.0 } else { 0.0 });
        let reach = seen + 1.5 * melt + 4.0;
        let tile_rect = |cx: usize, cy: usize| {
            let (x, y) = (x0 + cx as f32 * BODY_TILE, y0 + cy as f32 * BODY_TILE);
            [x, y, x + BODY_TILE, y + BODY_TILE]
        };
        let mut pairs: Vec<(u32, u32)> = Vec::new();
        for j in 0..n {
            let s = &self.shapes[(first + j) * PER_SHAPE..(first + j + 1) * PER_SHAPE];
            let Some(near) = shape_reach(s, reach) else { continue };
            let near = match shadow {
                Some((sx, sy, _)) => [near[0].min(near[0] + sx), near[1].min(near[1] + sy), near[2].max(near[2] + sx), near[3].max(near[3] + sy)],
                None => near,
            };
            let c0 = (((near[0] - x0) / BODY_TILE).floor().max(0.0) as usize).min(cols);
            let r0 = (((near[1] - y0) / BODY_TILE).floor().max(0.0) as usize).min(rows);
            let c1 = (((near[2] - x0) / BODY_TILE).ceil().max(0.0) as usize).min(cols);
            let r1 = (((near[3] - y0) / BODY_TILE).ceil().max(0.0) as usize).min(rows);
            // An outline round a box or an ellipse (a frame's ring) reaches
            // across the whole screen: its hole does not.
            let hollow = s[2] > 0.0 && (s[0] as u32 == 0 || s[0] as u32 == 1) && (c1 - c0) * (r1 - r0) > 4;
            for cy in r0..r1 {
                for cx in c0..c1 {
                    if hollow {
                        let t = tile_rect(cx, cy);
                        let deep = deep_in_hole(s, t, reach) && shadow.is_none_or(|(sx, sy, _)| deep_in_hole(s, [t[0] - sx, t[1] - sy, t[2] - sx, t[3] - sy], reach));
                        if deep {
                            continue;
                        }
                    }
                    pairs.push(((cy * cols + cx) as u32, j as u32));
                }
            }
        }
        // In the order of the tiles, and within each in the body's own order: the smooth minimum depends on it.
        pairs.sort_by_key(|p| p.0);
        table.extend_from_slice(&[x0, y0, BODY_TILE, cols as f32, rows as f32]);
        let slots = table.len();
        table.resize(slots + cols * rows * 2, 0.0);
        let mut i = 0;
        while i < pairs.len() {
            let tile = pairs[i].0 as usize;
            let start = table.len();
            while i < pairs.len() && pairs[i].0 as usize == tile {
                table.push(pairs[i].1 as f32);
                i += 1;
            }
            table[slots + tile * 2] = (at + start) as f32;
            table[slots + tile * 2 + 1] = (table.len() - start) as f32;
        }
        true
    }

    /// The pilot light (`Pilot`), last of all: outside every group, clip and transform.
    fn draw_pilot(&mut self, c: Ctx) {
        let Some(pilot) = self.pilot.take() else { return };
        for &(bounds, zoom) in &pilot.places {
            for (b, radius, rgb, a) in pilot.marks(bounds, zoom) {
                let shape = crate::shapes::Shape::rect(((b[0] + b[2] * 0.5).into(), (b[1] + b[3] * 0.5).into()), ((b[2] * 0.5).into(), (b[3] * 0.5).into()), radius.into());
                let mut p = shape.flatten_into(c, &mut self.points);
                p.affine = Affine::IDENTITY;
                let Some(sb) = p.bounds() else { continue };
                let k = self.push_shape(p, 0.0);
                self.element(0.0, [sb[0] - 2.0, sb[1] - 2.0, sb[2] + 2.0, sb[3] + 2.0], &[], |e| {
                    Affine::IDENTITY.encode(&mut e[44..52]);
                    e[1] = k as f32;
                    e[2] = 1.0;
                    e[3] = a;
                    e[8..11].copy_from_slice(&rgb);
                    e[41] = bevel_for(sb);
                });
            }
        }
        self.pilot = Some(pilot);
    }

    /// What a `pixel:` group holds, in a number: its elements, the shapes, points and stops they
    /// are made of —not where those are in their lists, which moves with anything before them— and
    /// how it is made into pixels. The same number, the same picture: the card paints it again only
    /// when it changes (`Gpu::pixel_prepare`), and copies of it —a face in every row— share one.
    fn pixel_key(&self, elements: impl Iterator<Item = usize>, stops: &[f32], p: &PixelFx) -> u64 {
        let mut h = Fnv(0xcbf29ce484222325);
        h.f(p.cell);
        h.u(p.texels.0 as u64 | ((p.texels.1 as u64) << 32));
        match p.outline {
            Some(o) => o.iter().for_each(|v| h.f(*v)),
            None => h.u(u64::MAX),
        }
        h.f(p.levels);
        let shape = |h: &mut Fnv, k: usize| {
            let Some(s) = self.shapes.get(k * PER_SHAPE..(k + 1) * PER_SHAPE) else { return h.u(u64::MAX - 1) };
            let path = s[0] == 4.0;
            // (Not its tile table, which follows from the shapes, nor where its points start.)
            for (j, v) in s.iter().enumerate().filter(|(j, _)| *j != 3 && !(path && *j == 8)) {
                h.u(j as u64);
                h.f(*v);
            }
            if path {
                let (from, n) = (s[8].max(0.0) as usize * 2, s[10].max(0.0) as usize * 2);
                if let Some(points) = self.points.get(from..from + n) {
                    points.iter().for_each(|v| h.f(*v));
                }
            }
        };
        for k in elements {
            let Some(e) = self.elements.get(k * PER_ELEMENT..(k + 1) * PER_ELEMENT) else { continue };
            let body = e[0] == 0.0;
            let gradient = body && e[15] > 0.5;
            h.u(0xe1e);
            for (j, v) in e.iter().enumerate() {
                if !((body && j == 1) || (gradient && j == 36) || (32..36).contains(&j)) {
                    h.f(*v);
                }
            }
            if body {
                for s in e[1] as usize..e[1] as usize + e[2].max(0.0) as usize {
                    shape(&mut h, s);
                }
            }
            for (j, r) in e[32..36].iter().enumerate().filter(|(_, r)| **r >= 0.0) {
                h.u(0xc11 + j as u64);
                shape(&mut h, *r as usize);
            }
            if gradient {
                let (from, n) = (e[36].max(0.0) as usize * 4, e[37].max(0.0) as usize * 4);
                if let Some(s) = stops.get(from..from + n) {
                    s.iter().for_each(|v| h.f(*v));
                }
            }
        }
        h.0
    }

    fn element(&mut self, kind: f32, bounds: [f32; 4], clips: &[(usize, [f32; 4])], fill: impl FnOnce(&mut [f32])) {
        // What does not fall on the surface nor on any open popup does not exist. Inside a
        // `pixel:` group, what falls outside its texels; and only its own clips cut it.
        let (frame, clips) = match self.pixel_inside {
            Some((floor, frame)) => (frame, &clips[floor.min(clips.len())..]),
            None => (element_frame(bounds, self.size, &self.views), clips),
        };
        let mut c = [bounds[0].max(frame[0]), bounds[1].max(frame[1]), bounds[2].min(frame[2]), bounds[3].min(frame[3])];
        for (_, r) in clips {
            c = [c[0].max(r[0]), c[1].max(r[1]), c[2].min(r[2]), c[3].min(r[3])];
        }
        let source = self.placing.next.take();
        if c[2] <= c[0] || c[3] <= c[1] {
            // (Lost outside a `pixel:` group's texels, not the surface's: what `Placing` knows of
            // being lost is the surface's, so that piece is made again rather than placed again.)
            self.placing.fixed |= self.pixel_inside.is_some();
            let on_pixels = match source {
                Some(Source::Glyph(..)) => true,
                Some(Source::Flat(..) | Source::Body(_)) => self.placing.shapes.last().is_some_and(|s| s.1 != u32::MAX),
                _ => false,
            };
            if on_pixels { self.placing.lose_on_pixels(bounds, clips) } else { self.placing.lose(bounds, clips, false) }
            return;
        }
        match source {
            Some(s) => self.placing.elements.push(self.placing.here(s)),
            None => self.placing.fixed = true,
        }
        let k = self.elements.len();
        self.elements.resize(k + PER_ELEMENT, 0.0);
        let e = &mut self.elements[k..];
        e[0] = kind;
        e[4..8].copy_from_slice(&c);
        for j in 0..4 {
            // Four fit: if there are more, the innermost ones. The box is indeed that of all of them.
            // One that cuts nothing of it is not asked for: the shader measured its shape for every
            // pixel to get a one. (Particles fly out of the box.)
            e[32 + j] = clips[clips.len().saturating_sub(4)..].get(j).filter(|r| kind == 4.0 || !holds(&self.shapes[r.0 * PER_SHAPE..], c)).map_or(-1.0, |r| r.0 as f32);
        }
        fill(e);
    }

    /// The groups painted on a layer of their own, shared out in batches: in a
    /// batch, those that do not reach each other —neither paints where the
    /// other reads— go on the same layer, on up to `LAYER_SLOTS` of them, and
    /// each layer is painted in one pass. A pass each, 60 cards fading cost
    /// wgpu more than all they draw, and the card stopped between every two
    /// to read the layer just painted (#38).
    fn share_layers(&mut self) {
        self.layer_batches.clear();
        let apart = |a: &[f32; 4], b: &[f32; 4]| a[2] <= b[0] || b[2] <= a[0] || a[3] <= b[1] || b[3] <= a[1];
        // Of each layer of the batch open: where its groups paint, and where they read.
        let mut slots: Vec<Vec<([f32; 4], [f32; 4])>> = Vec::new();
        // The batch open has a group that cannot share it.
        let mut alone = true;
        for g in 0..self.offscreen_groups.len() {
            let span = self.offscreen_groups[g].0.clone();
            let slot = match self.group_reach(&span) {
                // Blended by nothing: it goes in whatever batch is open.
                Reach::Nothing if !self.layer_batches.is_empty() => 0,
                Reach::Within(w, r) if !alone => match slots.iter().position(|s| s.iter().all(|(w2, r2)| apart(&w, r2) && apart(&r, w2))) {
                    Some(k) => {
                        slots[k].push((w, r));
                        k
                    }
                    None if slots.len() < LAYER_SLOTS => {
                        slots.push(vec![(w, r)]);
                        slots.len() - 1
                    }
                    None => {
                        self.layer_batches.push(g);
                        slots = vec![vec![(w, r)]];
                        0
                    }
                },
                reach => {
                    self.layer_batches.push(g);
                    slots.clear();
                    alone = matches!(reach, Reach::Anywhere);
                    if let Reach::Within(w, r) = reach {
                        slots.push(vec![(w, r)]);
                    }
                    0
                }
            };
            self.offscreen_groups[g].1 = slot;
            if self.blends(&span) {
                let at = span.end as usize * PER_ELEMENT;
                if self.elements[at + 1] != slot as f32 {
                    self.elements[at + 1] = slot as f32;
                    Changes::add(&mut self.changes.elements, at..at + PER_ELEMENT);
                }
            }
        }
    }

    /// Whether the element right after a group's is the one that blends it
    /// (a group with nothing inside, or whose box falls off the surface, has none).
    fn blends(&self, span: &Range<u32>) -> bool {
        let k = span.end as usize;
        !span.is_empty() && k < self.element_count() && self.elements[k * PER_ELEMENT] == 2.0
    }

    /// Where a group paints on its layer and where it is read from.
    fn group_reach(&self, span: &Range<u32>) -> Reach {
        if !self.blends(span) {
            return Reach::Nothing;
        }
        let e = &self.elements[span.end as usize * PER_ELEMENT..(span.end as usize + 1) * PER_ELEMENT];
        // A shader of the scene's reads its layer wherever it likes; particles
        // fly out of any box; and a glass inside takes what is behind it in between.
        let particles = self.particle_marks.iter().any(|(at, _)| span.contains(at));
        let glass = self.glass_marks.iter().any(|at| span.contains(at));
        if e[40] > 0.0 || particles || glass {
            return Reach::Anywhere;
        }
        let Some(paints) = self.painted_by(span) else { return Reach::Nothing };
        // The blend reads its box, and a blur or a glow as far as its radius
        // around it; and a pixel more, between two.
        let r = blur_spill(e[20]).max(e[21]).max(0.0) + 2.0;
        Reach::Within(paints, [e[4] - r, e[5] - r, e[6] + r, e[7] + r])
    }

    /// Where the elements of a group paint, all of them together.
    fn painted_by(&self, span: &Range<u32>) -> Option<[f32; 4]> {
        (span.start..span.end)
            .map(|k| {
                let b = &self.elements[k as usize * PER_ELEMENT + 4..k as usize * PER_ELEMENT + 8];
                [b[0], b[1], b[2], b[3]]
            })
            .reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])])
    }

    /// An empty store can be neither bound nor written.
    fn pad(&mut self) {
        self.padded = [self.shapes.is_empty(), self.elements.is_empty(), self.stops.is_empty()];
        if self.stops.is_empty() {
            self.stops.resize(4, 0.0);
        }
        if self.points.is_empty() {
            self.points.resize(2, 0.0);
        }
        if self.shapes.is_empty() {
            self.shapes.resize(PER_SHAPE, 0.0);
            self.shape_bounds.push([0.0; 4]);
        }
        if self.elements.is_empty() {
            self.elements.resize(PER_ELEMENT, 0.0);
        }
    }

    /// Where what was just put together differs from the frame before (`last`, whose tile tables
    /// started at `tiles_were`).
    fn since_last(&self, tiles_were: usize) -> Changes {
        let l = &self.last;
        if l.shapes.len() != self.shapes.len() || l.elements.len() != self.elements.len() || l.stops.len() != self.stops.len() || tiles_were != self.tiles_from || l.offscreen_groups != self.offscreen_groups {
            return Changes { whole: true, ..Changes::default() };
        }
        let mut c = Changes::default();
        Changes::between(&l.shapes, &self.shapes, PER_SHAPE, 0, &mut c.shapes);
        Changes::between(&l.elements, &self.elements, PER_ELEMENT, 0, &mut c.elements);
        // (A path's box is its points', which its shape only names: it counts as that shape.)
        let mut boxes = Changes::default();
        for (k, (a, b)) in l.shape_bounds.iter().zip(&self.shape_bounds).enumerate() {
            if a.map(f32::to_bits) != b.map(f32::to_bits) {
                Changes::add(&mut boxes.shapes, k * PER_SHAPE..(k + 1) * PER_SHAPE);
            }
        }
        c = c.after(boxes);
        Changes::between(&l.stops, &self.stops, 4, 0, &mut c.stops);
        Changes::between(&l.points, &self.points, 2, 0, &mut c.points);
        if l.points.len() != self.points.len() {
            Changes::add(&mut c.points, l.points.len().min(self.points.len()) / 2 * 2..self.points.len());
        }
        c
    }

    /// Invalidates cached shape/markdown memos and stretches for `range` after attaching or
    /// detaching a lazy branch slot, preserving base memos outside `range`.
    pub fn invalidate_range(&mut self, range: std::ops::Range<usize>, instrs: &[Instr]) {
        if let Some(other) = &mut self.checker {
            other.invalidate_range(range.clone(), instrs);
        }
        let (instrs_ptr, new_len) = (instrs.as_ptr() as usize, instrs.len());
        // (Not worked out yet, or not up to here: `compose` does all of them.)
        if !self.parts.is_empty() && self.parts.len() >= range.start && range.end <= new_len {
            self.parts.resize(new_len.max(self.parts.len()), 0);
            for k in range.clone() {
                self.parts[k] = part::of(&instrs[k]);
            }
            self.parts_for = (instrs_ptr, self.parts.len());
        } else {
            self.parts.clear();
        }
        if self.shape_memo.len() < new_len {
            self.shape_memo.resize_with(new_len, || None);
            self.md_memo.resize_with(new_len, || None);
        }
        let end = range.end.min(self.shape_memo.len());
        for i in range.start.min(end)..end {
            self.shape_memo[i] = None;
            self.md_memo[i] = None;
        }
        self.text_memo.retain(|k, _| !range.contains(k));
        self.shape_memo_for = (instrs_ptr, new_len);
        self.plan.made_for = None;
        self.stretches_for = None;
        if !range.is_empty() {
            self.spliced.push(range);
        }
    }

    /// Nothing kept of the stretches that name one of these texts (in order) is good any more.
    fn forget_naming(&mut self, texts: &[u32]) {
        if texts.is_empty() {
            return;
        }
        for (w, k) in self.kept.iter_mut().enumerate() {
            let Some(k) = k else { continue };
            let names = self.stretch_names.get(w).map_or(&k.names[..], |n| &n[..]);
            k.stale |= names.iter().any(|t| texts.binary_search(t).is_ok());
        }
    }

    /// Which kept stretches read each property and each fact, from what is kept.
    fn read_by_kept(&mut self, c: Ctx) {
        for (by, n) in [(&mut self.by_prop, c.props.len()), (&mut self.by_fact, c.facts.len())] {
            by.iter_mut().for_each(Vec::clear);
            by.resize_with(n, Vec::new);
        }
        (self.by_prop_entries, self.by_fact_entries) = (0, 0);
        for (w, k) in self.kept.iter().enumerate() {
            let Some(k) = k else { continue };
            for &p in &k.props {
                self.by_prop[p as usize].push(w as u32);
            }
            for &f in &k.facts {
                self.by_fact[f as usize].push(w as u32);
            }
            self.by_prop_entries += k.props.len();
            self.by_fact_entries += k.facts.len();
        }
    }

    /// Which edges the surface is attached to, which whoever requests it knows.
    pub fn set_attached_edges(&mut self, sides: [bool; 4]) {
        self.attached_edges = sides;
    }

    pub fn compose(&mut self, instrs: &[Instr], c: Ctx, texts: &[String], tip: &mut Texts, field: Option<FieldView>, size: (f32, f32), hud: bool) {
        static CHECK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*CHECK.get_or_init(|| std::env::var_os("PLEAMAR_CHECK_SHORTCUTS").is_some()) || self.no_copy {
            return self.put_together(instrs, c, texts, tip, field, size, hud);
        }
        let was = [self.shapes.clone(), self.elements.clone(), self.points.clone(), self.stops.clone()];
        let before = std::mem::take(&mut self.changes);
        self.put_together(instrs, c, texts, tip, field, size, hud);
        if let Some(what) = self.unsaid(&was) {
            eprintln!("check  · the drawing changed where it says it did not: {what}");
        }
        self.changes = std::mem::take(&mut self.changes).after(before);
    }

    /// The first number that is not what it was and is in no range of `changes` (shapes, elements,
    /// points, stops), if any.
    fn unsaid(&self, was: &[Vec<f32>; 4]) -> Option<String> {
        if self.changes.whole {
            return None;
        }
        let c = &self.changes;
        for (name, was, now, said) in [("shapes", &was[0], &self.shapes, &c.shapes), ("elements", &was[1], &self.elements, &c.elements), ("points", &was[2], &self.points, &c.points), ("stops", &was[3], &self.stops, &c.stops)] {
            if was.len() != now.len() && name != "points" {
                return Some(format!("{name}: they were {} numbers and are {}", was.len(), now.len()));
            }
            let mut next = 0;
            let mut ranges: Vec<Range<usize>> = said.clone();
            match name {
                "shapes" => ranges.extend(c.moved.iter().map(|m| m.shapes.clone())),
                "elements" => ranges.extend(c.moved.iter().map(|m| m.elements.clone())),
                _ => {}
            }
            ranges.sort_unstable_by_key(|r| r.start);
            for r in ranges.into_iter().chain(std::iter::once(now.len()..now.len())) {
                if let Some(k) = (next..r.start.min(now.len())).find(|k| was.get(*k).map(|v| v.to_bits()) != Some(now[*k].to_bits())) {
                    return Some(format!("{name}: number {k} of {}", now.len()));
                }
                next = next.max(r.end);
            }
        }
        None
    }

    fn put_together(&mut self, instrs: &[Instr], c: Ctx, texts: &[String], tip: &mut Texts, field: Option<FieldView>, size: (f32, f32), hud: bool) {
        let inside_t0 = timing_enabled().then(std::time::Instant::now);
        tip.begin_frame();
        static WHY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        self.why_debug = *WHY.get_or_init(|| std::env::var_os("PLEAMAR_DEBUG_STRETCHES").is_some());
        let why_t0 = self.why_debug.then(std::time::Instant::now);
        // Stretches copied from the frame before (see `Kept`): only if nothing the
        // whole drawing depends on besides facts and properties changed, and
        // knowing what is read.
        // (Compared where they are; copied only when they changed.)
        let instrs_id = (instrs.as_ptr() as usize, instrs.len());
        let alike = self.copy_key.as_ref().is_some_and(|k| {
            k.size == size
                && k.hud == hud
                && k.scale == tip.scale()
                && k.reduced_motion == self.reduced_motion
                && k.selected == self.selected
                && k.views == self.views
                && k.window_tex == self.window_tex
        }) && self.copy_texts.len() == texts.len();
        // A row came in or went since: the instructions are the same ones but for its own, in
        // another order, and the stretches with none of its own are found again in it.
        let spliced = std::mem::take(&mut self.spliced);
        let (same_instrs, same_skip) = self.copy_key.as_ref().map_or((false, false), |k| (k.instrs == instrs_id && k.order == self.order, k.skip == self.skip));
        // Others are asleep (a list's row let go, a surface that closes): the stretches with none of
        // them are still what they were. (A row gone put together again all the rest.)
        let respliced = alike && (!spliced.is_empty() || (same_instrs && !same_skip));
        let same_key = alike && spliced.is_empty() && same_instrs && same_skip;
        let copying = !self.no_copy && c.seen.is_some() && !self.collect_texts && (same_key || respliced);
        self.copy_off = if copying { "copying" } else if self.no_copy { "no_copy" } else if c.seen.is_none() { "no seen" } else if self.collect_texts { "collect_texts" } else if let Some(k) = self.copy_key.as_ref() {
            if k.instrs != instrs_id { "instrs" } else if k.size != size { "size" } else if k.hud != hud { "hud" } else if k.scale != tip.scale() { "scale" } else if k.reduced_motion != self.reduced_motion { "reduced" } else if k.selected != self.selected { "selected" } else if k.order != self.order { "order" } else if k.views != self.views { "views" } else if k.window_tex != self.window_tex { "window_tex" } else { "texts len" }
        } else { "no key" };
        if self.why_debug && !copying {
            let k = self.copy_key.as_ref();
            let r: &'static str = if self.no_copy { "no_copy" } else if c.seen.is_none() { "no seen" } else if self.collect_texts { "collect_texts" } else if let Some(k) = k {
                if k.instrs != instrs_id { "instrs" } else if k.size != size { "size" } else if k.hud != hud { "hud" } else if k.scale != tip.scale() { "scale" } else if k.reduced_motion != self.reduced_motion { "reduced" } else if k.selected != self.selected { "selected" } else if k.order != self.order { "order" } else if k.views != self.views { "views" } else if k.window_tex != self.window_tex { "window_tex" } else { "texts len" }
            } else { "no key" };
            *self.why_not.entry(r).or_default() += 1;
        }
        if self.shape_memo_for != instrs_id || self.shape_memo.len() != instrs.len() {
            self.shape_memo_for = instrs_id;
            self.shape_memo.clear();
            self.shape_memo.resize_with(instrs.len(), || None);
            self.md_memo.clear();
            self.md_memo.resize_with(instrs.len(), || None);
            self.text_memo.clear();
        }
        if self.parts_for != instrs_id || self.parts.len() != instrs.len() {
            self.parts_for = instrs_id;
            self.parts.clear();
            self.parts.extend(instrs.iter().map(part::of));
        }
        if !same_key {
            self.copy_key = Some(CopyKey {
                instrs: instrs_id,
                size,
                hud,
                scale: tip.scale(),
                reduced_motion: self.reduced_motion,
                selected: self.selected,
                skip: self.skip.clone(),
                order: self.order.clone(),
                views: self.views.clone(),
                window_tex: self.window_tex.clone(),
            });
            if !respliced {
                self.copy_texts.clear();
                self.copy_texts.extend_from_slice(texts);
            }
        }
        self.size = size;
        self.own_size = (size.0, size.1 - if hud { HUD_HEIGHT } else { 0.0 });
        // What is not looked at this frame, by instruction; and in which order
        // (groups with `z:` drawn over their siblings as it says).
        let mut plan = std::mem::take(&mut self.plan);
        let was_sequence = if copying && respliced { std::mem::take(&mut plan.sequence) } else { Vec::new() };
        let was_asleep = if copying && respliced && !same_skip { std::mem::take(&mut plan.asleep) } else { Vec::new() };
        if plan.made_for.as_ref().is_none_or(|(i, o, s)| *i != instrs_id || *o != self.order || *s != self.skip) {
            plan.asleep = vec![false; instrs.len()];
            for r in &self.skip {
                let end = r.end.min(plan.asleep.len());
                for k in r.start.min(end)..end {
                    plan.asleep[k] = true;
                }
            }
            plan.sequence = match &self.order {
                Some(o) => o.iter().map(|&i| i as u32).collect(),
                None => (0..instrs.len() as u32).collect(),
            };
            // Where each group that opens in the sequence closes, and how many
            // emitters come before each place: a group that is hidden is jumped
            // over whole, instead of being looked at instruction by instruction
            // (a window manager's sixteen slots, most of them empty, are most of
            // its drawing). Not one with an emitter inside: an emitter keeps
            // count of its own while hidden, so it does not burst late on appearing.
            plan.closes = vec![u32::MAX; plan.sequence.len()];
            let emitters = self.parts.iter().any(|p| p & part::EMITTER != 0);
            plan.emitters_before = if emitters { vec![0u32; plan.sequence.len() + 1] } else { Vec::new() };
            let mut open: Vec<usize> = Vec::new();
            for (p, idx) in plan.sequence.iter().enumerate() {
                let what = self.parts[*idx as usize];
                if emitters {
                    plan.emitters_before[p + 1] = plan.emitters_before[p] + (what & part::EMITTER != 0) as u32;
                }
                if what & part::HIDES != 0 {
                    open.push(p);
                } else if what & part::SHOWS != 0
                    && let Some(o) = open.pop()
                {
                    plan.closes[o] = p as u32;
                }
            }
            plan.made_for = Some((instrs_id, self.order.clone(), self.skip.clone()));
        }
        let sequence = &plan.sequence;
        if self.stretches_for.as_ref().is_none_or(|(i, o)| *i != instrs_id || *o != self.order) {
            let was_list = std::mem::replace(&mut self.stretch_list, Self::find_stretches(&self.parts, sequence));
            if std::env::var_os("PLEAMAR_DEBUG_STRETCHES").is_some() {
                let covered: usize = self.stretch_list.iter().map(|s| s.to - s.from).sum();
                let mut sizes: Vec<usize> = self.stretch_list.iter().map(|s| s.to - s.from).collect();
                sizes.sort_unstable();
                let q = |f: f32| sizes.get(((sizes.len() as f32 - 1.0) * f) as usize).copied().unwrap_or(0);
                // Loose: what is between stretches, by kind.
                let mut inside = vec![false; sequence.len()];
                for s in &self.stretch_list {
                    for x in &mut inside[s.from..s.to] {
                        *x = true;
                    }
                }
                let mut kinds: std::collections::BTreeMap<&str, usize> = Default::default();
                for (p, idx) in sequence.iter().enumerate() {
                    if !inside[p] {
                        let kind = match &instrs[*idx as usize] {
                            Instr::Opacity(_) | Instr::Fade(_) | Instr::Effect(_) => "opacity",
                            Instr::Transform(_) => "move",
                            Instr::Clip(_) => "clip",
                            Instr::Group { .. } | Instr::Shape { .. } | Instr::Fill { .. } => "body",
                            Instr::Text { .. } => "text",
                            _ => "other",
                        };
                        *kinds.entry(kind).or_default() += 1;
                    }
                }
                eprintln!("stretches · {} of them over {} of {} instructions · sizes: median {} · 90 % {} · largest {} · left out, by kind: {:?}", self.stretch_list.len(), covered, sequence.len(), q(0.5), q(0.9), sizes.last().copied().unwrap_or(0), kinds);
            }
            self.stretch_at = vec![u32::MAX; sequence.len()];
            for (k, s) in self.stretch_list.iter().enumerate() {
                self.stretch_at[s.from] = k as u32;
            }
            self.patchable = false;
            let mut was_kept = std::mem::replace(&mut self.kept, (0..self.stretch_list.len()).map(|_| None).collect());
            let mut was_names = std::mem::take(&mut self.stretch_names);
            let mut names: Vec<Option<Box<[u32]>>> = vec![None; self.stretch_list.len()];
            if !was_sequence.is_empty() {
                // Each one that was, by the instruction it starts at: the texts it names are the same
                // ones, and what it made is still good if it was kept.
                let mut was_at: std::collections::HashMap<u32, usize, std::hash::BuildHasherDefault<crate::scene::KeyHasher>> = Default::default();
                for (k, w) in was_list.iter().enumerate() {
                    was_at.insert(was_sequence[w.from], k);
                }
                for (k, s) in self.stretch_list.iter().enumerate() {
                    let own = &sequence[s.from..s.to];
                    let Some(&w) = was_at.get(&own[0]) else { continue };
                    let was = was_list[w];
                    if was_sequence[was.from..was.to] != *own || spliced.iter().any(|r| own.iter().any(|i| r.contains(&(*i as usize)))) {
                        continue;
                    }
                    names[k] = was_names.get_mut(w).map(std::mem::take);
                    self.kept[k] = was_kept[w].take().map(|mut kept| {
                        for (a, b) in &mut kept.hidden_ranges {
                            *a = (*a as usize + s.from - was.from) as u32;
                            *b = (*b as usize + s.from - was.from) as u32;
                        }
                        (kept.from, kept.to) = (s.from, s.to);
                        kept
                    });
                }
                self.read_by_kept(c);
            }
            for (k, s) in self.stretch_list.iter().enumerate() {
                if names[k].is_some() {
                    continue;
                }
                let mut named = Vec::new();
                for &idx in &sequence[s.from..s.to] {
                    if self.parts[idx as usize] & part::NAMES != 0 {
                        texts_named(&instrs[idx as usize], tip, &mut named);
                    }
                }
                named.sort_unstable();
                named.dedup();
                names[k] = Some(named.into());
            }
            self.stretch_names = names.into_iter().flatten().collect();
            self.stretches_for = Some((instrs_id, self.order.clone()));
        }
        if !copying {
            for k in &mut self.kept {
                *k = None;
            }
        } else if !same_skip {
            let other = |i: u32| was_asleep.get(i as usize).copied().unwrap_or(false) != plan.asleep[i as usize];
            for (k, s) in self.kept.iter_mut().zip(&self.stretch_list) {
                if k.is_some() && sequence[s.from..s.to].iter().any(|i| other(*i)) {
                    *k = None;
                }
            }
        }
        // The texts that changed since the last composing: the stretches that name them are put
        // together again; every other one is still what it was.
        let said = self.texts_said.take();
        let as_they_were = said.is_some() && said == self.copy_said;
        self.copy_said = said;
        if (same_key || respliced) && !as_they_were {
            let mut changed: Vec<u32> = Vec::new();
            for (t, (was, now)) in self.copy_texts.iter_mut().zip(texts).enumerate() {
                if was != now {
                    was.clone_from(now);
                    changed.push(t as u32);
                }
            }
            self.forget_naming(&changed);
        }
        // The field being written in (its cursor, its selection, what an input method composes):
        // only the stretches that name its text, the one it was and the one it is, show it.
        // (A cursor blinking put the whole scene together again at every blink.)
        if self.kept_field != field {
            let mut named: Vec<u32> = [self.kept_field.as_ref(), field.as_ref()].into_iter().flatten().map(|v| v.text as u32).collect();
            named.sort_unstable();
            self.forget_naming(&named);
            self.kept_field.clone_from(&field);
        }
        // Which kept stretches read a property written since: only those have their properties compared.
        let tracked = std::mem::take(&mut self.track_written);
        if self.by_prop.len() != c.props.len() {
            // A scene with other properties: nothing kept is known by them, and all is put together.
            self.by_prop = vec![Vec::new(); c.props.len()];
            self.by_prop_entries = 0;
            for k in &mut self.kept {
                *k = None;
            }
        } else if self.by_prop_entries > 4 * self.kept.iter().flatten().map(|k| k.props.len()).sum::<usize>() + 100_000 {
            // Too many that no longer read it: made again from what is kept.
            self.read_by_kept(c);
        }
        // And the same for the facts.
        if self.by_fact.len() != c.facts.len() {
            self.by_fact = vec![Vec::new(); c.facts.len()];
            self.by_fact_entries = 0;
            for k in &mut self.kept {
                *k = None;
            }
        } else if self.by_fact_entries > 4 * self.kept.iter().flatten().map(|k| k.facts.len()).sum::<usize>() + 100_000 {
            self.read_by_kept(c);
        }
        self.suspect.clear();
        self.suspect.resize(self.kept.len(), !tracked);
        self.suspect_facts.clear();
        self.suspect_facts.resize(self.kept.len(), !tracked);
        if tracked {
            for &p in &self.written {
                for &w in self.by_prop.get(p as usize).map_or(&[][..], Vec::as_slice) {
                    if let Some(x) = self.suspect.get_mut(w as usize) {
                        *x = true;
                    }
                }
            }
            for &f in &self.written_facts {
                for &w in self.by_fact.get(f as usize).map_or(&[][..], Vec::as_slice) {
                    if let Some(x) = self.suspect_facts.get_mut(w as usize) {
                        *x = true;
                    }
                }
            }
            self.written.clear();
            self.written_facts.clear();
        }
        let why_t1 = self.why_debug.then(std::time::Instant::now);
        self.turn_seen.watch_clock_as(c.seen);
        self.turn_seen.reset(c.facts.len(), c.props.len());
        self.measure_waiting = false;
        self.terminals.clear();
        self.texts_seen.clear();
        self.documents_seen.clear();
        let w = Walk { instrs, c, texts, field: field.as_ref(), plan: &plan, copying };
        // Only what changed put together again, in its place; or else all of it walked.
        if copying && same_key && self.patch(&w, tip) {
            self.copy_off = "in place";
            if let Some(t) = inside_t0 {
                self.inside_ns[7] += t.elapsed().as_nanos() as u64;
            }
            self.plan = plan;
            self.end_frame(tip);
            return;
        }
        // What this frame makes goes into the lists of two frames ago; the last one's are kept to copy from.
        std::mem::swap(&mut self.shapes, &mut self.last.shapes);
        std::mem::swap(&mut self.shape_bounds, &mut self.last.shape_bounds);
        std::mem::swap(&mut self.points, &mut self.last.points);
        std::mem::swap(&mut self.stops, &mut self.last.stops);
        std::mem::swap(&mut self.elements, &mut self.last.elements);
        std::mem::swap(&mut self.offscreen_groups, &mut self.last.offscreen_groups);
        std::mem::swap(&mut self.particle_marks, &mut self.last.particle_marks);
        std::mem::swap(&mut self.blend_marks, &mut self.last.blend_marks);
        std::mem::swap(&mut self.picture_marks, &mut self.last.picture_marks);
        std::mem::swap(&mut self.glass_marks, &mut self.last.glass_marks);
        std::mem::swap(&mut self.glass_regions, &mut self.last.glass_regions);
        std::mem::swap(&mut self.windows_drawn, &mut self.last.windows_drawn);
        std::mem::swap(&mut self.fields, &mut self.last.fields);
        std::mem::swap(&mut self.selectable, &mut self.last.selectable);
        std::mem::swap(&mut self.links, &mut self.last.links);
        std::mem::swap(&mut self.measurements, &mut self.last.measurements);
        let tiles_were = self.tiles_from;
        let changed_before = std::mem::take(&mut self.changes);
        self.measure_waiting = false;
        self.reads.reset(c.facts.len(), c.props.len());
        let mut counts = (0u32, 0u32);
        self.moved = 0;
        self.measurements.clear();
        self.fields.clear();
        self.terminals.clear();
        self.selectable.clear();
        self.links.clear();
        self.texts_seen.clear();
        self.documents_seen.clear();
        self.shapes.clear();
        self.shape_bounds.clear();
        self.points.clear();
        self.stops.clear();
        self.elements.clear();
        self.offscreen_groups.clear();
        self.particle_marks.clear();
        self.blend_marks.clear();
        self.picture_marks.clear();
        self.glass_marks.clear();
        self.glass_regions.clear();
        self.windows_drawn.clear();
        self.asides = Asides::default();
        self.hidden_ranges.clear();
        self.track.clear();
        static CLOCK_DEBUG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let clock_debug = *CLOCK_DEBUG.get_or_init(|| std::env::var_os("PLEAMAR_DEBUG_CLOCK").is_some());
        let walk_t0 = timing_enabled().then(std::time::Instant::now);
        if let Some(t) = walk_t0 {
            self.inside_ns[0] += (t - inside_t0.unwrap()).as_nanos() as u64;
        }
        self.clock_readers.clear();
        if let Some(seen) = c.seen {
            seen.take_clock();
        }
        self.walk(&w, tip, &mut Under::default(), 0..plan.sequence.len(), Some(&mut counts), clock_debug);
        self.mark_hidden(&w);
        // What the whole drawing read: each stretch's, the copied ones', and what is between them.
        if let Some(seen) = c.seen {
            seen.pass_to(&self.reads);
            seen.take_from(&self.reads);
        }
        self.gather(c);
        if clock_debug && let Some(seen) = c.seen {
            seen.set_clock_steady(!self.clock_readers.is_empty());
        }
        let why_t2 = self.why_debug.then(std::time::Instant::now);
        self.copied = counts;
        self.patchable = c.seen.is_some() && !self.collect_texts && !clock_debug;
        if let Some(t) = walk_t0 {
            self.inside_ns[3] += t.elapsed().as_nanos() as u64;
        }
        self.plan = plan;
        self.share_layers();
        self.draw_pilot(c);
        self.pilot_was.clone_from(&self.pilot);
        if hud {
            // The instruments take the bottom strip, which was added for them.
            self.element(9.0, [0.0, size.1 - HUD_HEIGHT, size.0, size.1], &[], |e| Affine::IDENTITY.encode(&mut e[44..52]));
        }
        self.tile_bodies(&mut Changes::default());
        self.pad();
        let changes = self.since_last(tiles_were);
        self.changes = changes.after(changed_before);
        self.end_frame(tip);
        if let (Some(t0), Some(t1), Some(t2)) = (why_t0, why_t1, why_t2) {
            let t3 = std::time::Instant::now();
            self.why_time[0] += t1 - t0;
            self.why_time[1] += t2 - t1;
            self.why_time[2] += t3 - t2;
            self.why_rounds += 1;
            if self.why_rounds % 300 == 0 {
                let n = 300.0;
                let mut f: Vec<_> = self.why_facts.drain().collect();
                f.sort_by_key(|x| std::cmp::Reverse(x.1));
                f.truncate(8);
                let mut p: Vec<_> = self.why_props.drain().collect();
                p.sort_by_key(|x| std::cmp::Reverse(x.1));
                p.truncate(8);
                eprintln!(
                    "why · per round: before {:.3} · loop {:.3} · after {:.3} ms · made because (count/instrs per round): not copying {:.1}/{:.0} · none {:.1}/{:.0} · not copyable {:.1}/{:.0} · entry {:.1}/{:.0} · pairs {:.1}/{:.0} · fits {:.1}/{:.0} · facts {:.1}/{:.0} · props {:.1}/{:.0} · same?! {:.1}/{:.0} · facts {:?} · props {:?} · stretches {}",
                    self.why_time[0].as_secs_f64() * 1e3 / n,
                    self.why_time[1].as_secs_f64() * 1e3 / n,
                    self.why_time[2].as_secs_f64() * 1e3 / n,
                    self.why[0] as f64 / n, self.why_len[0] as f64 / n,
                    self.why[1] as f64 / n, self.why_len[1] as f64 / n,
                    self.why[2] as f64 / n, self.why_len[2] as f64 / n,
                    self.why[3] as f64 / n, self.why_len[3] as f64 / n,
                    self.why[4] as f64 / n, self.why_len[4] as f64 / n,
                    self.why[5] as f64 / n, self.why_len[5] as f64 / n,
                    self.why[6] as f64 / n, self.why_len[6] as f64 / n,
                    self.why[7] as f64 / n, self.why_len[7] as f64 / n,
                    self.why[8] as f64 / n, self.why_len[8] as f64 / n,
                    f, p, self.stretch_list.len(),
                );
                eprintln!("why · copied stretches read, per round: {:.0} facts, {:.0} properties, {:.0} texts · walked one by one {:.0} · lists: {} shapes, {} elements, {} points", self.why_reads[0] as f64 / n, self.why_reads[1] as f64 / n, self.why_reads[2] as f64 / n, self.why_reads[3] as f64 / n, self.shapes.len() / PER_SHAPE, self.elements.len() / PER_ELEMENT, self.points.len() / 2);
                self.why_reads = [0; 4];
                let mut kinds: Vec<_> = std::mem::take(&mut self.why_kinds).into_iter().collect();
                kinds.sort_by(|a, b| b.1.0.cmp(&a.1.0));
                eprintln!("why · the walk by kind, per round: {}", kinds.iter().map(|(k, (t, c))| format!("{k} {:.3} ms/{:.0}", t.as_secs_f64() * 1e3 / n, *c as f64 / n)).collect::<Vec<_>>().join(" · "));
                eprintln!("why · not copying: {:?} · entry parts changed (move, clip, opacity), all stretches looked at: {:?}", self.why_not, self.why_entry);
                for m in self.why_moves.drain(..) {
                    eprintln!("why · moved: stretch {} at instr {} from {:?} to {:?}", m.0, m.1, m.2, m.3);
                }
                self.why_not.clear();
                self.why_entry = [0; 3];
                self.why = [0; 9];
                self.why_len = [0; 9];
                self.why_time = Default::default();
            }
        }
    }

    /// Goes over the instructions `span` of the walk, under `under`, and puts together what they
    /// draw at the end of the lists. With `counts`, the whole drawing: each stretch that is still what
    /// it was is copied from the frame before, and each piece is kept (how many copied, how many
    /// made). Without, one piece on its own. Says where it ended, and whether nothing was left half
    /// done there; nothing, if the piece turned out to lead somewhere else.
    fn walk(&mut self, w: &Walk, tip: &mut Texts, under: &mut Under, span: Range<usize>, mut counts: Option<&mut (u32, u32)>, clock_debug: bool) -> Option<(usize, bool)> {
        let &Walk { instrs, c, texts, field, plan, copying } = w;
        let (asleep, sequence, closes, emitters_before) = (&plan.asleep, &plan.sequence, &plan.closes, &plan.emitters_before);
        let Under { transforms, clips, groups: opacity_groups } = under;
        // Started inside a `pixel:` group (a piece of it made again alone): what it makes is its.
        self.pixel_inside = opacity_groups.iter().rev().find_map(|g| match g {
            OpacityGroup::Layer { fx: Some(Fx { pixel: Some(p), .. }), .. } => Some((p.clip_floor, pixel_frame(p))),
            _ => None,
        });
        let mut placed_stops: Vec<f32> = std::mem::take(&mut self.stops);
        // A text's effects, waiting for the text they belong to.
        let mut text_fx: Option<&TextFx> = None;
        let mut text_select: Option<&Color> = None;
        // Each clip of `clips` by what its shape is (not where it is in `shapes`, which moves when
        // anything drawn before it gives one shape more or fewer), worked out once for each one.
        let mut clip_prints: Vec<(usize, u64)> = Vec::new();
        let mut body: Option<OpenBody> = None;
        let flatten = |f: &Shape, transforms: &[Affine], pts: &mut Vec<f32>| {
            let mut p = f.flatten_into(c, pts);
            p.affine = transforms.last().copied().unwrap_or(Affine::IDENTITY);
            p
        };
        let color = |col: &Color| [col[0].eval(c), col[1].eval(c), col[2].eval(c)];
        let tip_scale = tip.scale();
        let whole = counts.is_some();
        let mut open_stretch: Option<Open> = None;
        // The loose instructions being kept as a piece, the texts they name, and how many pieces of them.
        let mut open_loose: Option<Open> = None;
        let mut named: Vec<u32> = Vec::new();
        let mut loose = 0usize;
        // Jumped over from `p` (an opening that turned out hidden): past its close.
        let jump = |p: usize| -> Option<usize> {
            let close = *closes.get(p)?;
            let close = (close != u32::MAX).then_some(close as usize)?;
            (emitters_before.get(close) == emitters_before.get(p)).then_some(close + 1)
        };
        // A hidden group's instructions, from its opening to its close: they
        // are one stretch of the scene, wherever `z:` puts it.
        // (From just after its opening in walking order: works both for flat and spliced sequences.)
        let mut layers_before = self.offscreen_groups.len();
        let mut next = span.start;
        let mut last_idx = usize::MAX;
        let mut why_step: Option<(std::time::Instant, &'static str)> = None;
        let timing_inside = timing_enabled() && whole;
        let mut open_t: Option<std::time::Instant> = None;
        while next < span.end {
            let here = next;
            if self.why_debug {
                self.why_reads[3] += 1;
                let now = std::time::Instant::now();
                if let Some((t, k)) = why_step.take() {
                    let e = self.why_kinds.entry(k).or_default();
                    e.0 += now - t;
                    e.1 += 1;
                }
                let kind = if self.stretch_at.get(here).is_some_and(|k| *k != u32::MAX) && open_stretch.is_none() {
                    "a stretch starts (copied or made)"
                } else {
                    match &instrs[sequence[here] as usize] {
                        Instr::Group { .. } => "group",
                        Instr::Shape { .. } => "shape",
                        Instr::Fill { .. } => "fill",
                        Instr::Clip(_) => "clip",
                        Instr::Transform(_) => "transform",
                        Instr::Opacity(_) => "opacity",
                        Instr::Text { .. } => "text",
                        Instr::Field(_) => "field",
                        Instr::Image { .. } => "image",
                        _ => "other",
                    }
                };
                why_step = Some((now, kind));
            }
            if clock_debug {
                self.note_clock(c, last_idx);
            }
            // A stretch that has just closed is kept.
            if open_stretch.as_ref().is_some_and(|o| here >= o.to) {
                if let Some(o) = open_stretch.take() {
                    let closed = body.is_none() && text_fx.is_none() && text_select.is_none();
                    if let Some(t) = open_t.take() {
                        self.inside_ns[6] += t.elapsed().as_nanos() as u64;
                    }
                    let t = timing_inside.then(std::time::Instant::now);
                    let was = self.kept.get_mut(o.which).and_then(Option::take);
                    let ends = self.lens(placed_stops.len());
                    self.keep(o, was, c, tip, ends, (transforms.len(), clips.len(), opacity_groups.len()), closed);
                    if let Some(t) = t {
                        self.inside_ns[2] += t.elapsed().as_nanos() as u64;
                    }
                }
            }
            // One that starts here: copied from the frame before if nothing it
            // read has changed, as it came in and where it started then;
            // otherwise put together, and kept.
            if open_stretch.is_none() && body.is_none() && text_fx.is_none() && text_select.is_none() {
                if let Some(which) = self.stretch_at.get(here).copied().filter(|k| *k != u32::MAX && (whole || here != span.start)).map(|k| k as usize) {
                    if !whole {
                        // Loose instructions that now lead into a stretch they jumped over.
                        self.stops = placed_stops;
                        self.pixel_inside = None;
                        return None;
                    }
                    if let Some(o) = open_loose.take() {
                        self.keep_loose(o, here, &mut named, c, tip, placed_stops.len(), (transforms.len(), clips.len(), opacity_groups.len()), true);
                    }
                    self.track.push(which as u32);
                    let to = self.stretch_list[which].to;
                    if self.why_debug {
                        let mut parts = [0u64; 3];
                        let mut h = Fnv(0xcbf29ce484222325);
                        let a = transforms.last().copied().unwrap_or(Affine::IDENTITY);
                        for v in a.m.iter().chain(&a.t) {
                            h.f(*v);
                        }
                        parts[0] = h.0;
                        let mut h = Fnv(0xcbf29ce484222325);
                        for (k, r) in clips.iter() {
                            h.u(*k as u64);
                            for v in r {
                                h.f(*v);
                            }
                        }
                        parts[1] = h.0;
                        let mut h = Fnv(0xcbf29ce484222325);
                        for g in opacity_groups.iter() {
                            match g {
                                OpacityGroup::Multiply(a) => h.f(*a),
                                OpacityGroup::Hidden => h.u(2),
                                OpacityGroup::Layer { alpha, .. } => h.f(*alpha + 7.0),
                            }
                        }
                        parts[2] = h.0;
                        if self.why_parts.len() != self.stretch_list.len() {
                            self.why_parts = vec![[0; 3]; self.stretch_list.len()];
                        }
                        let was = self.why_parts[which];
                        if self.kept.get(which).and_then(Option::as_ref).is_some_and(|k| k.entry != 0) {
                            for x in 0..3 {
                                if was[x] != parts[x] {
                                    self.why_entry[x] += 1;
                                }
                            }
                        }
                        if self.why_aff.len() != self.stretch_list.len() {
                            self.why_aff = vec![[0.0; 6]; self.stretch_list.len()];
                        }
                        let now = [a.m[0], a.m[1], a.m[2], a.m[3], a.t[0], a.t[1]];
                        if was[0] != parts[0] && self.why_moves.len() < 12 && self.why_rounds % 300 > 250 {
                            self.why_moves.push((which, sequence[here] as usize, self.why_aff[which], now));
                        }
                        self.why_aff[which] = now;
                        self.why_parts[which] = parts;
                    }
                    let check_t = timing_inside.then(std::time::Instant::now);
                    let entry = self.entry_of(transforms, clips, opacity_groups, &mut clip_prints);
                    let starts = self.lens(placed_stops.len());
                    let fits = |last: &LastFrame, k: &Kept| {
                        let e = &k.ends;
                        e.shapes <= last.shapes.len()
                            && e.shape_bounds <= last.shape_bounds.len()
                            && e.points <= last.points.len()
                            && e.stops <= last.stops.len()
                            && e.elements <= last.elements.len()
                            && e.offscreen_groups <= last.offscreen_groups.len()
                            && e.blend_marks <= last.blend_marks.len()
                            && e.picture_marks <= last.picture_marks.len()
                            && e.glass_marks <= last.glass_marks.len()
                            && e.glass_regions <= last.glass_regions.len()
                            && e.windows_drawn <= last.windows_drawn.len()
                            && e.fields <= last.fields.len()
                            && e.selectable <= last.selectable.len()
                            && e.links <= last.links.len()
                            && e.measurements <= last.measurements.len()
                    };
                    // Where it starts in the lists need not be where it started:
                    // what it made is moved along (see `moved_along`).
                    // (Points go in pairs: a path says which pair it starts at.)
                    // Under the same but for its place, what it made is put where it goes now.
                    let held = self.kept.get(which).and_then(Option::as_deref).map_or(Held::No, |k| if copying { self.holds(which, k, c) } else { Held::No });
                    let moved = self.kept.get(which).and_then(Option::as_deref).is_some_and(|k| (k.entry != entry || held == Held::Moved) && !k.placing.fixed) && {
                        let here = Under { transforms: transforms.clone(), clips: clips.clone(), groups: opacity_groups.clone() };
                        self.kept[which].as_deref().is_some_and(|k| here.moved_from(&k.under))
                    };
                    let same = |k: &Kept| k.level && (k.entry == entry || moved) && k.starts.particle_marks == k.ends.particle_marks && (k.starts.points + starts.points) % 2 == 0 && fits(&self.last, k) && (held == Held::Same || (held == Held::Moved && moved));
                    let copy_t = timing_inside.then(std::time::Instant::now);
                    if copying && self.kept.get(which).and_then(Option::as_deref).is_some_and(same) {
                        if let (Some(a), Some(b)) = (check_t, timing_inside.then(std::time::Instant::now)) {
                            self.inside_ns[4] += (b - a).as_nanos() as u64;
                        }
                        // Taken out while it is copied: the lists are moved along meanwhile.
                        let mut k = self.kept[which].take().unwrap();
                        if self.why_debug {
                            self.why_reads[0] += k.facts.len() as u64;
                            self.why_reads[1] += k.props.len() as u64;
                            self.why_reads[2] += k.keys.len() as u64;
                        }
                        let (a, b) = (k.starts, k.ends);
                        // Under the same clips at other places in `shapes` (something drawn before them gave
                        // one shape more or fewer): its elements are made to name them where they are now.
                        let clips_moved = k.under.clips.len() == clips.len() && k.under.clips.iter().zip(clips.iter()).any(|(was, now)| was.0 != now.0);
                        // (One that drew nothing —a face hidden in a row— has nothing to copy nor move along.)
                        if a != b {
                            let last = &self.last;
                            self.shapes.extend_from_slice(&last.shapes[a.shapes..b.shapes]);
                            self.shape_bounds.extend_from_slice(&last.shape_bounds[a.shape_bounds..b.shape_bounds]);
                            self.points.extend_from_slice(&last.points[a.points..b.points]);
                            placed_stops.extend_from_slice(&last.stops[a.stops..b.stops]);
                            self.elements.extend_from_slice(&last.elements[a.elements..b.elements]);
                            self.offscreen_groups.extend_from_slice(&last.offscreen_groups[a.offscreen_groups..b.offscreen_groups]);
                            self.blend_marks.extend_from_slice(&last.blend_marks[a.blend_marks..b.blend_marks]);
                            self.picture_marks.extend_from_slice(&last.picture_marks[a.picture_marks..b.picture_marks]);
                            self.glass_marks.extend_from_slice(&last.glass_marks[a.glass_marks..b.glass_marks]);
                            self.glass_regions.extend_from_slice(&last.glass_regions[a.glass_regions..b.glass_regions]);
                            self.windows_drawn.extend_from_slice(&last.windows_drawn[a.windows_drawn..b.windows_drawn]);
                            self.fields.extend_from_slice(&last.fields[a.fields..b.fields]);
                            self.selectable.extend_from_slice(&last.selectable[a.selectable..b.selectable]);
                            self.links.extend_from_slice(&last.links[a.links..b.links]);
                            self.measurements.extend_from_slice(&last.measurements[a.measurements..b.measurements]);
                            if a != starts || clips_moved {
                                let t = timing_inside.then(std::time::Instant::now);
                                self.moved_along(starts, a, starts, clips_moved.then_some((&k.under.clips[..], &clips[..])));
                                if let Some(t) = t {
                                    self.inside_ns[5] += t.elapsed().as_nanos() as u64;
                                }
                            }
                        }
                        let here = moved.then(|| Under { transforms: transforms.clone(), clips: clips.clone(), groups: opacity_groups.clone() });
                        if here.is_some_and(|here| !self.place_again(w, &mut k, held, starts, &here, tip_scale, None)) {
                            // Not as it was: put together again, below.
                            placed_stops.truncate(starts.stops);
                            self.cut_to(Lens { stops: self.stops.len(), ..starts });
                            k.stale = true;
                            self.kept[which] = Some(k);
                        } else {
                            self.moved += moved as u32;
                            self.hidden_ranges.extend_from_slice(&k.hidden_ranges);
                            for f in &k.facts {
                                self.reads.fact(*f as usize);
                            }
                            for p in &k.props {
                                self.reads.prop(*p as usize);
                            }
                            // Next frame copies it from where it is in this one.
                            if a != starts {
                                k.ends = starts.plus(b, a);
                                k.starts = starts;
                            }
                            k.entry = entry;
                            k.under.transforms.clone_from(transforms);
                            k.under.clips.clone_from(clips);
                            k.under.groups.clone_from(opacity_groups);
                            self.kept[which] = Some(k);
                            if let Some(n) = &mut counts {
                                n.0 += 1;
                            }
                            next = to;
                            if let Some(t) = copy_t {
                                self.inside_ns[1] += t.elapsed().as_nanos() as u64;
                            }
                            continue;
                        }
                    }
                    if self.why_debug {
                        let r = match self.kept.get(which).and_then(Option::as_deref).filter(|k| !k.stale) {
                            _ if !copying => 0,
                            None => 1,
                            Some(k) if !k.still || !k.closed || !k.level => 2,
                            Some(k) if k.entry != entry => 3,
                            Some(k) if (k.starts.points + starts.points) % 2 != 0 => 4,
                            Some(k) if !fits(&self.last, k) => 5,
                            Some(k) => {
                                let mut r = 8;
                                for (f, v) in k.facts.iter().zip(&k.fact_values) {
                                    if !c.facts.get(*f as usize).is_some_and(|x| x.to_bits() == v.to_bits()) {
                                        *self.why_facts.entry(*f).or_default() += 1;
                                        r = 6;
                                    }
                                }
                                if r == 8 {
                                    for (p, v) in k.props.iter().zip(&k.prop_values) {
                                        if !c.props.get(*p as usize).is_some_and(|x| x.x.to_bits() == v.0.to_bits() && x.v.to_bits() == v.1.to_bits()) {
                                            *self.why_props.entry(*p).or_default() += 1;
                                            r = 7;
                                        }
                                    }
                                }
                                r
                            }
                        };
                        self.why[r] += 1;
                        self.why_len[r] += (to - here) as u64;
                    }
                    if let Some(seen) = c.seen {
                        seen.pass_to(&self.reads);
                    }
                    let under = Under { transforms: transforms.clone(), clips: clips.clone(), groups: opacity_groups.clone() };
                    open_stretch = Some(self.open(which, here..to, entry, starts, under, tip));
                    open_t = timing_inside.then(std::time::Instant::now);
                    if let Some(n) = &mut counts {
                        n.1 += 1;
                    }
                }
            }
            // And what is in none is kept too, as far as the next one: loose instructions.
            if whole && open_stretch.is_none() && open_loose.is_none() && c.seen.is_some() {
                let which = self.stretch_list.len() + loose;
                loose += 1;
                self.track.push(which as u32);
                let under = Under { transforms: transforms.clone(), clips: clips.clone(), groups: opacity_groups.clone() };
                let starts = self.lens(placed_stops.len());
                layers_before = self.offscreen_groups.len();
                open_loose = Some(self.open(which, here..here, 0, starts, under, tip));
            }
            let idx = sequence[here] as usize;
            next += 1;
            last_idx = idx;
            if asleep[idx] {
                continue;
            }
            if let Some(o) = self.cost_owner.as_deref().and_then(|o| o.get(idx)).filter(|o| **o != 0) {
                if let Some(n) = self.cost_made.get_mut(*o as usize) {
                    *n += 1;
                }
            }
            let i = &instrs[idx];
            if (open_loose.is_some() || !whole) && self.parts[idx] & part::NAMES != 0 {
                texts_named(i, tip, &mut named);
            }
            let hidden = opacity_groups.iter().any(|g| matches!(g, OpacityGroup::Hidden));
            // What multiplies each element: the groups that have no layer of their own. Inside a
            // `pixel:` group, only those inside it: the rest weigh the picture it becomes, not what
            // it holds (a fade outside would empty its texels below half).
            let own_groups = match self.pixel_inside {
                Some(_) => &opacity_groups[opacity_groups.iter().rposition(|g| matches!(g, OpacityGroup::Layer { fx: Some(Fx { pixel: Some(_), .. }), .. })).map_or(0, |k| k + 1)..],
                None => &opacity_groups[..],
            };
            let mult: f32 = own_groups.iter().map(|g| if let OpacityGroup::Multiply(a) = g { *a } else { 1.0 }).product();
            // And what the groups with a layer of their own take away when they
            // blend it: a glass fading inside one is seen that much less (its
            // blur region kept for the whole fade, #39).
            let layered: f32 = opacity_groups.iter().map(|g| if let OpacityGroup::Layer { alpha, .. } = g { *alpha } else { 1.0 }).product::<f32>();
            let affine = transforms.last().copied().unwrap_or(Affine::IDENTITY);
            match i {
                // A group opened inside one that is not shown (walked, not jumped over, only because
                // an emitter is inside it): it is not shown either, whatever its opacity says. Its
                // opacity is not worked out, so what it reads —a `sin(time)` breathing, a blink— is
                // not seen and does not keep the scene going round, nor takes a layer of its own.
                Instr::Opacity(Some(_)) | Instr::Effect(_) | Instr::Fade(_) if hidden => {
                    if let Some(past) = jump(here) {
                        self.hidden_ranges.push((here as u32 + 1, past as u32));
                        next = past;
                        continue;
                    }
                    opacity_groups.push(OpacityGroup::Hidden);
                }
                Instr::Opacity(Some(a)) => {
                    let a = a.eval_shown(c).clamp(0.0, 1.0);
                    if a <= 0.001 {
                        if let Some(past) = jump(here) {
                            self.hidden_ranges.push((here as u32 + 1, past as u32));
                            next = past;
                            continue;
                        }
                    }
                    let inside_layer = opacity_groups.iter().any(|g| matches!(g, OpacityGroup::Layer { .. }));
                    opacity_groups.push(if a <= 0.001 {
                        OpacityGroup::Hidden
                    } else if a >= 0.999 || inside_layer || self.offscreen_groups.len() >= MAX_LAYERS {
                        OpacityGroup::Multiply(a)
                    } else {
                        OpacityGroup::Layer { alpha: a, index: self.offscreen_groups.len(), first_element: self.element_count(), fx: None }
                    });
                    if let Some(OpacityGroup::Layer { first_element, .. }) = opacity_groups.last() {
                        self.offscreen_groups.push((*first_element as u32..*first_element as u32, 0));
                    }
                }
                Instr::Effect(fx) => {
                    let a = fx.alpha.eval_shown(c).clamp(0.0, 1.0);
                    if a <= 0.001 {
                        if let Some(past) = jump(here) {
                            self.hidden_ranges.push((here as u32 + 1, past as u32));
                            next = past;
                            continue;
                        }
                    }
                    // `pixel:`: what it holds is made in its own units —no transform but its
                    // children's, no clip but its own, no opacity from outside— and becomes a
                    // picture of its own (`Gpu::pixel_prepare`), whatever the number of layers.
                    if let Some(px) = fx.pixel.as_deref() {
                        let inside_layer = opacity_groups.iter().any(|g| matches!(g, OpacityGroup::Layer { .. }));
                        let cell = px.cell.eval(c);
                        let cell = if cell.is_finite() { cell.max(0.05) } else { 1.0 };
                        let (w, h) = (px.size.0.eval(c), px.size.1.eval(c));
                        let p = (w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0).then(|| PixelFx {
                            cell,
                            texels: ((w / cell).ceil().clamp(1.0, PIXEL_MOST) as u32, (h / cell).ceil().clamp(1.0, PIXEL_MOST) as u32),
                            outline: px.outline.as_ref().map(&color),
                            levels: px.levels.as_ref().map_or(0.0, |e| e.eval(c).round().clamp(0.0, 256.0)),
                            clip_floor: clips.len(),
                        });
                        let g = match p {
                            _ if a <= 0.001 => OpacityGroup::Hidden,
                            None => OpacityGroup::Hidden,
                            // (Inside a layer —the compiler does not let it— it is drawn as it is.)
                            Some(_) if inside_layer => OpacityGroup::Multiply(a),
                            Some(p) => {
                                let fx = Fx { blur: 0.0, glow: (0.0, 0.0, None), tone: [1.0, 1.0, 1.0, 0.0], mask: (0.0, [0.0; 4]), mode: 0, affine, shader: None, pixel: Some(p) };
                                transforms.push(Affine::IDENTITY);
                                // (What is inside does not move with what is outside: never placed again by it.)
                                self.placing.fixed = true;
                                self.pixel_inside = Some((p.clip_floor, pixel_frame(&p)));
                                OpacityGroup::Layer { alpha: a, index: self.offscreen_groups.len(), first_element: self.element_count(), fx: Some(fx) }
                            }
                        };
                        if let OpacityGroup::Layer { first_element, .. } = g {
                            self.offscreen_groups.push((first_element as u32..first_element as u32, 0));
                        }
                        opacity_groups.push(g);
                        continue;
                    }
                    let inside_layer = opacity_groups.iter().any(|g| matches!(g, OpacityGroup::Layer { .. }));
                    let full = self.offscreen_groups.len() >= MAX_LAYERS;
                    if full && !std::mem::replace(&mut self.effects_warned, true) {
                        eprintln!("render · more than {MAX_LAYERS} groups with effects or opacity at once: the rest are painted without their effects");
                    }
                    opacity_groups.push(if a <= 0.001 {
                        OpacityGroup::Hidden
                    } else if inside_layer || full {
                        OpacityGroup::Multiply(a)
                    } else {
                        let v = |e: &Option<Expr>, default: f32| e.as_ref().map_or(default, |e| e.eval(c));
                        let point = |p: &Point| [p.0.eval(c), p.1.eval(c)];
                        let mask = match &fx.mask {
                            None => (0.0, [0.0; 4]),
                            Some(Mask::Linear(from, to)) => {
                                let (a, b) = (point(from), point(to));
                                (1.0, [a[0], a[1], b[0], b[1]])
                            }
                            Some(Mask::Radial(at, r1, r2)) => {
                                let a = point(at);
                                (2.0, [a[0], a[1], r1.eval(c).max(0.0), r2.eval(c).max(0.0)])
                            }
                        };
                        let glow = fx.glow.as_ref().map_or((0.0, 0.0, None), |(r, k, col)| (r.eval(c).max(0.0), k.eval(c).max(0.0), col.as_ref().map(&color)));
                        let shader = fx.shader.as_ref().filter(|g| g.on.as_ref().is_none_or(|e| e.eval(c) != 0.0)).map(|g| {
                            let mut v = [0f32; 8];
                            for (slot, e) in v.iter_mut().zip(&g.values) {
                                *slot = e.eval(c);
                            }
                            self.asides.timed |= g.time.is_some();
                            (g.shader, v, g.time.as_ref().map_or(0.0, |e| e.eval(c)))
                        });
                        let fx = Fx {
                            blur: v(&fx.blur, 0.0).max(0.0),
                            glow,
                            tone: [v(&fx.saturation, 1.0), v(&fx.brightness, 1.0), v(&fx.contrast, 1.0), v(&fx.hue, 0.0)],
                            mask,
                            mode: fx.mode,
                            affine,
                            shader,
                            pixel: None,
                        };
                        // Effects that, right now, do nothing —a window with the
                        // keyboard at full colour, a glow that has gone out— need
                        // no layer of their own: what is inside is painted as it is.
                        let neutral = fx.blur < 0.01
                            && (fx.glow.0 < 0.01 || fx.glow.1 < 0.001)
                            && (fx.tone[0] - 1.0).abs() < 0.001
                            && (fx.tone[1] - 1.0).abs() < 0.001
                            && (fx.tone[2] - 1.0).abs() < 0.001
                            && fx.tone[3].abs() < 0.001
                            && fx.mask.0 == 0.0
                            && fx.mode == 0
                            && fx.shader.is_none();
                        if neutral && a >= 0.999 {
                            OpacityGroup::Multiply(1.0)
                        } else {
                            OpacityGroup::Layer { alpha: a, index: self.offscreen_groups.len(), first_element: self.element_count(), fx: Some(fx) }
                        }
                    });
                    if let Some(OpacityGroup::Layer { first_element, .. }) = opacity_groups.last() {
                        self.offscreen_groups.push((*first_element as u32..*first_element as u32, 0));
                    }
                }
                Instr::Particles(pp) => {
                    self.asides.emitter = true;
                    // With reduced motion there is nothing that carries itself: no particles.
                    if self.reduced_motion {
                        continue;
                    }
                    let now = self.clock;
                    // Inside a group that is not shown it keeps count (below) with what it reads not
                    // seen: an emitter nobody can see does not keep the scene going round.
                    let c = if hidden { Ctx { seen: None, ..c } } else { c };
                    let at = (pp.at.0.eval(c), pp.at.1.eval(c));
                    let st = self.emitters.entry(idx).or_insert(Emitter { on: false, start: f32::MIN, stop: f32::MIN, at, velocity: (0.0, 0.0), seen: now });
                    // Where the emitter is going, softened: what it leaves behind is
                    // born where it was, not where it is now.
                    let dt = now - st.seen;
                    if dt > 1e-4 {
                        let v = ((at.0 - st.at.0) / dt, (at.1 - st.at.1) / dt);
                        let k = (dt / 0.08).min(1.0);
                        st.velocity = (st.velocity.0 + (v.0 - st.velocity.0) * k, st.velocity.1 + (v.1 - st.velocity.1) * k);
                        (st.at, st.seen) = (at, now);
                    }
                    let emitting = pp.emit.eval(c) > 0.5;
                    if emitting && !st.on {
                        (st.on, st.start) = (true, now);
                    } else if !emitting && st.on {
                        (st.on, st.stop) = (false, now);
                    }
                    let st = *st;
                    let life = (pp.life.0.eval(c).max(0.01), pp.life.1.eval(c).max(0.01));
                    let life_max = life.0.max(life.1);
                    let burst = pp.burst.map_or(-1.0, |s| self.signal_times.get(s.0 as usize).copied().unwrap_or(-1.0));
                    let alive = st.on || now - st.stop < life_max || (burst >= 0.0 && now - burst < life_max + 0.1);
                    let a = pp.alpha.eval_shown(c).clamp(0.0, 1.0) * mult;
                    // Inside a group that is not shown, it is not shown either. Its
                    // emitter kept count above, so it does not burst late on appearing.
                    if !alive || a <= 0.001 || hidden {
                        continue;
                    }
                    self.asides.particles = true;
                    let speed = (pp.speed.0.eval(c), pp.speed.1.eval(c));
                    let gravity = (pp.gravity.0.eval(c), pp.gravity.1.eval(c));
                    let size = (pp.size.0.eval(c).max(0.0), pp.size.1.eval(c).max(0.0));
                    let area = (pp.area.0.eval(c).abs(), pp.area.1.eval(c).abs());
                    // How far one can get: the fastest, all its life, plus what it falls
                    // and what the emitter moved meanwhile.
                    let reach = speed.0.abs().max(speed.1.abs()) * life_max
                        + 0.5 * gravity.0.hypot(gravity.1) * life_max * life_max
                        + st.velocity.0.hypot(st.velocity.1) * life_max
                        + size.0.max(size.1) * 2.0;
                    let b = affine.bounds([at.0 - area.0 * 0.5 - reach, at.1 - area.1 * 0.5 - reach, at.0 + area.0 * 0.5 + reach, at.1 + area.1 * 0.5 + reach]);
                    let (c0, c1) = (color(&pp.colors.0), color(&pp.colors.1));
                    let before = self.element_count();
                    let shape = match pp.shape {
                        ParticleShape::Dot => 0.0,
                        ParticleShape::Square => 1.0,
                        ParticleShape::Spark => 2.0,
                    };
                    let (start, stop) = (if st.start == f32::MIN { 1e9 } else { st.start }, if st.on { 1e9 } else { st.stop });
                    let fields = [
                        idx as f32, pp.count as f32, a,
                        c0[0], c0[1], c0[2], pp.opacity.0.eval(c),
                        c1[0], c1[1], c1[2], pp.opacity.1.eval(c),
                        at.0, at.1, area.0, area.1,
                        life.0, life.1, speed.0, speed.1,
                        pp.direction.eval(c), pp.spread.eval(c), pp.drag.eval(c).max(0.0), shape,
                        gravity.0, gravity.1, size.0, size.1,
                        now, start, stop, burst,
                        st.velocity.0, st.velocity.1, if pp.burst.is_some() { 1.0 } else { 0.0 },
                    ];
                    self.element(4.0, b, clips, |e| {
                        e[1..3].copy_from_slice(&fields[0..2]);
                        e[3] = fields[2];
                        e[8..16].copy_from_slice(&fields[3..11]);
                        e[16..20].copy_from_slice(&fields[11..15]);
                        e[20..24].copy_from_slice(&fields[15..19]);
                        e[24..28].copy_from_slice(&fields[19..23]);
                        e[28..32].copy_from_slice(&fields[23..27]);
                        e[36..40].copy_from_slice(&fields[27..31]);
                        e[40..43].copy_from_slice(&fields[31..34]);
                        affine.encode(&mut e[44..52]);
                    });
                    if self.element_count() > before {
                        self.particle_marks.push((before as u32, pp.count));
                    }
                }
                Instr::Fade(a) => {
                    let a = a.eval_shown(c).clamp(0.0, 1.0);
                    if a <= 0.001 {
                        if let Some(past) = jump(here) {
                            self.hidden_ranges.push((here as u32 + 1, past as u32));
                            next = past;
                            continue;
                        }
                    }
                    opacity_groups.push(if a <= 0.001 { OpacityGroup::Hidden } else { OpacityGroup::Multiply(a) });
                }
                Instr::Opacity(None) => {
                    if let Some(OpacityGroup::Layer { alpha, index, first_element, fx }) = opacity_groups.pop() {
                        let end = self.element_count();
                        // (Of a piece made apart, its own elements are at the end and go where it goes.)
                        let (outside, own, end_there) = match self.apart.filter(|(base, _)| first_element < *base) {
                            Some((base, at)) => (first_element..at, base..end, at + end - base),
                            None => (0..0, first_element..end, end),
                        };
                        self.asides.blends |= index < layers_before;
                        self.offscreen_groups[index].0 = first_element as u32..end_there as u32;
                        // A `pixel:` group: back to the transform and the clips outside it, and the
                        // picture of what it held drawn whole, with the group's transform.
                        if let Some((f, p)) = fx.and_then(|f| Some((f, f.pixel?))) {
                            transforms.pop();
                            self.pixel_inside = None;
                            self.placing.fixed = true;
                            if outside.is_empty() && own.is_empty() {
                                continue;
                            }
                            let key = self.pixel_key(outside.chain(own), &placed_stops, &p);
                            let outer: f32 = opacity_groups.iter().map(|g| if let OpacityGroup::Multiply(a) = g { *a } else { 1.0 }).product();
                            let (tw, th) = (p.texels.0 as f32 + 2.0, p.texels.1 as f32 + 2.0);
                            let at = self.element_count();
                            self.sprite([-p.cell, -p.cell, tw * p.cell, th * p.cell], [0.0, 0.0, tw, th], alpha * outer, None, false, true, f.affine, clips);
                            if self.element_count() > at {
                                let e = &mut self.elements[at * PER_ELEMENT..(at + 1) * PER_ELEMENT];
                                e[1] = 1.0;
                                for i in 0..4 {
                                    e[52 + i] = ((key >> (16 * i)) & 0xffff) as f32;
                                }
                                (e[56], e[57], e[58], e[59]) = (tw, th, p.levels, PIXEL_MARK);
                                // (A picture is tinted only with `header.z`: these say its outline.)
                                if let Some(o) = p.outline {
                                    e[8..12].copy_from_slice(&[o[0], o[1], o[2], 1.0]);
                                }
                                self.picture_marks.push((at as u32, PIXEL_PAGE));
                            }
                            continue;
                        }
                        // The group's box is the union of those inside.
                        let bounds = outside.chain(own).fold(None, |u, k| {
                            let e = &self.elements[k * PER_ELEMENT + 4..k * PER_ELEMENT + 8];
                            Some(union(u, [e[0], e[1], e[2], e[3]]))
                        });
                        if let Some(bounds) = bounds {
                            // A blur and a glow spill out of what is inside: the box grows with them.
                            let spill = fx.map_or(0.0, |f| blur_spill(f.blur).max(f.glow.0 * 1.5) + 2.0);
                            let bounds = [bounds[0] - spill, bounds[1] - spill, bounds[2] + spill, bounds[3] + spill];
                            let before = self.element_count();
                            if let Some(f) = fx.filter(|f| f.mode >= 2) {
                                self.blend_marks.push((before as u32, f.mode));
                            }
                            match fx.is_none_or(|f| f.affine == affine) {
                                true => self.placing.next = Some(Source::Layer((first_element.saturating_sub(self.placing.base.1)) as u32, spill, fx.is_some(), fx.is_some_and(|f| f.shader.is_some()))),
                                false => self.placing.fixed = true,
                            }
                            self.element(2.0, bounds, &[], |e| {
                                e[1] = 0.0;
                                e[3] = alpha * mult;
                                if let Some(f) = fx {
                                    if let Some(k) = f.glow.2 {
                                        e[8..11].copy_from_slice(&k);
                                    }
                                    e[11] = f.glow.1;
                                    e[12..16].copy_from_slice(&f.tone);
                                    e[16..20].copy_from_slice(&f.mask.1);
                                    e[20..24].copy_from_slice(&[f.blur, f.glow.0, f.mask.0, f.mode as f32]);
                                    e[24..28].copy_from_slice(&[f.glow.2.is_some() as u8 as f32, 1.0, 0.0, 0.0]);
                                    f.affine.encode(&mut e[44..52]);
                                    // Its box is what the group holds, without what spills.
                                    if let Some((k, v, t)) = f.shader {
                                        e[36..40].copy_from_slice(&[bounds[0] + spill, bounds[1] + spill, bounds[2] - bounds[0] - 2.0 * spill, bounds[3] - bounds[1] - 2.0 * spill]);
                                        e[40..42].copy_from_slice(&[k as f32 + 1.0, t]);
                                        e[52..60].copy_from_slice(&v);
                                    }
                                }
                            });
                        }
                    }
                }
                _ if hidden => {}
                Instr::Group { shadow } => {
                    body = Some(OpenBody { first: self.shapes.len() / PER_SHAPE, n: 0, bounds: None, slack: 0.0, shadow: shadow.as_deref().cloned(), flats: Vec::new(), blends: Vec::new() })
                }
                Instr::Shape { shape, fusion: blend, show } => {
                    // A shape with `show:` false is not in its body: not painted, not merged
                    // with its neighbours and not in the body's bounds (pleamar#197). What it
                    // reads is noted all the same, so that it comes back when it changes.
                    if show.as_ref().is_some_and(|s| s.eval(c) < 0.5) {
                        continue;
                    }
                    let (mut p, k) = match c.seen {
                        Some(seen) if !self.no_copy => self.shape_once(idx, shape, blend, c, seen),
                        _ => (shape.flatten_into(c, &mut self.points), blend.eval(c).max(0.0)),
                    };
                    p.affine = affine;
                    self.placing.raw = (p.stroke > 0.0 && p.kind != 4).then_some(p);
                    let p = crisp_stroke(p, tip_scale);
                    let bounds = p.bounds();
                    self.push_shape(p, k);
                    if let Some(g) = &mut body {
                        g.flats.push(p);
                        g.blends.push(k);
                        g.n += 1;
                        g.slack = g.slack.max(k * 0.5);
                        if let Some(b) = bounds {
                            g.bounds = Some(union(g.bounds, b));
                        }
                    }
                }
                Instr::Fill { paint, alpha, rim: edge, light, border, glass_spec } => {
                    let Some(g) = body.take() else { continue };
                    let Some(mut bounds) = g.bounds else { continue };
                    let shape_only = bounds;
                    let h = g.slack + 2.0;
                    bounds = [bounds[0] - h, bounds[1] - h, bounds[2] + h, bounds[3] + h];
                    //  Its numbers are read here, which is where it is known how
                    //  the scene is right now: a shadow can keep changing.
                    let shadow = g.shadow.as_ref().map(|s| (s.offset.0.eval(c), s.offset.1.eval(c), s.blur.eval(c).max(0.0), s.alpha.eval(c).clamp(0.0, 1.0)));
                    if let Some((sx, sy, sd, _)) = shadow {
                        let d = sd + 2.0;
                        bounds = union(Some(bounds), [bounds[0] + sx - d, bounds[1] + sy - d, bounds[2] + sx + d, bounds[3] + sy + d]);
                    }
                    let a = alpha.eval_shown(c).clamp(0.0, 1.0) * mult;
                    // What is invisible does not take up even a quad, as a loose
                    // shape does not: everything a body paints —its fill, its
                    // glass, its shadow, its border— is weighed by it, and the
                    // shader threw it away pixel by pixel. A shell with a body
                    // for each of its looks, all but one at opacity 0 and each
                    // the size of the screen, paid for forty screens a frame.
                    if a <= 0.001 {
                        continue;
                    }
                    if let Some((sx, sy, sd, sa)) = shadow.filter(|s| a > 0.01 && s.3 > 0.01) {
                        self.check_shadow(shape_only, (sx, sy, sd));
                        let _ = sa;
                    }
                    if a > 0.01 {
                        self.check_clipping(shape_only);
                    }
                    // A visible glass asks for what is behind to be blurred, following its silhouette.
                    // (Inside a `pixel:` group there is nothing behind to bend: no glass.)
                    let v = glass_spec.as_ref().filter(|_| self.pixel_inside.is_none()).map_or(0.0, |v| v.amount.eval(c));
                    let lens = glass_spec.as_ref().is_some_and(|v| v.lens.is_true(c));
                    self.asides.glass |= v > 0.0;
                    if v * a * layered > GLASS_VISIBLE {
                        self.request_glass(&g.flats, &g.blends, clips, lens);
                        // Any glass: one that bends takes what the scene painted under it as what
                        // is behind, and one that does not frosts it (a veil, see `fs_veil_cut`).
                        self.glass_marks.push(self.element_count() as u32);
                    }
                    // (Glass goes towards its light from the middle of its box.)
                    self.placing.fixed |= glass_spec.as_ref().is_some_and(|g| g.shine.is_some());
                    self.placing.next = Some(Source::Body(shadow.is_some()));
                    self.element(0.0, bounds, clips, |e| {
                        affine.encode(&mut e[44..52]);
                        e[1] = g.first as f32;
                        e[2] = g.n as f32;
                        e[3] = a;
                        match &**paint {
                            Paint::Color(col) => e[8..11].copy_from_slice(&color(col)),
                            Paint::Gradient { radial, from, to, stops } => {
                                e[15] = if *radial { 2.0 } else { 1.0 };
                                e[16..20].copy_from_slice(&[from.0.eval(c), from.1.eval(c), to.0.eval(c), to.1.eval(c)]);
                                // The stops go in their store: where each one falls and what colour.
                                e[36] = (placed_stops.len() / 4) as f32;
                                e[37] = stops.len() as f32;
                                for (at, col) in stops {
                                    let rgb = color(col);
                                    placed_stops.extend_from_slice(&[rgb[0], rgb[1], rgb[2], at.eval(c).clamp(0.0, 1.0)]);
                                }
                            }
                        }
                        e[11] = edge.eval(c);
                        // A body does not use `uv`, which is for textures: the
                        // glass goes there, and the width of its bevel, which
                        // grows with it: something big bends the light more,
                        // like thicker glass.
                        e[40] = v;
                        e[41] = bevel_for(shape_only);
                        e[42] = lens as u8 as f32;
                        glass_options(e, glass_spec.as_deref(), shape_only, c);
                        if let Some(l) = light {
                            e[20..23].copy_from_slice(&[l.amount, l.from_y.eval(c), l.height]);
                        }
                        if let Some((thickness, col, shows)) = border.as_deref() {
                            e[23] = thickness.eval(c).max(0.0);
                            e[24..27].copy_from_slice(&color(col));
                            // In `glass3.z`, which nothing else of a body uses, how much of it does
                            // not show: the 0 every element starts with is an opaque border.
                            e[58] = 1.0 - shows.eval(c).clamp(0.0, 1.0);
                        }
                        if let Some((sx, sy, sd, sa)) = shadow {
                            e[28..32].copy_from_slice(&[sx, sy, sd, sa]);
                            //  Its colour goes in the three slots of `color1`,
                            //  which only used the fourth to say whether there is a gradient.
                            if let Some(col) = g.shadow.as_ref().and_then(|s| s.color.as_ref()) {
                                e[12..15].copy_from_slice(&color(col));
                            }
                        }
                    });
                }
                Instr::Solid { shape, color: col, alpha, glass_spec } => {
                    let a = alpha.eval_shown(c).clamp(0.0, 1.0) * mult;
                    if a <= 0.001 {
                        continue; // what is invisible does not take up even a quad
                    }
                    let p = flatten(shape, transforms, &mut self.points);
                    let raw = (p.stroke > 0.0 && p.kind != 4).then_some(p);
                    let p = crisp_stroke(p, tip_scale);
                    let Some(b) = p.bounds() else { continue };
                    let v = glass_spec.as_ref().filter(|_| self.pixel_inside.is_none()).map_or(0.0, |v| v.amount.eval(c).clamp(0.0, 1.0));
                    let lens = glass_spec.as_ref().is_some_and(|v| v.lens.is_true(c));
                    self.asides.glass |= v > 0.0;
                    if v * a * layered > GLASS_VISIBLE {
                        self.request_glass(&[p], &[], clips, lens);
                        // Any glass: one that bends takes what the scene painted under it as what
                        // is behind, and one that does not frosts it (a veil, see `fs_veil_cut`).
                        self.glass_marks.push(self.element_count() as u32);
                    }
                    self.placing.raw = raw;
                    let k = self.push_shape(p, 0.0);
                    let rgb = color(col);
                    self.placing.fixed |= glass_spec.as_ref().is_some_and(|g| g.shine.is_some());
                    self.placing.next = Some(Source::Flat(2.0, 2.0, true));
                    self.element(0.0, [b[0] - 2.0, b[1] - 2.0, b[2] + 2.0, b[3] + 2.0], clips, |e| {
                        affine.encode(&mut e[44..52]);
                        e[1] = k as f32;
                        e[2] = 1.0;
                        e[3] = a;
                        e[8..11].copy_from_slice(&rgb);
                        e[40] = v;
                        e[41] = bevel_for(b);
                        e[42] = lens as u8 as f32;
                        glass_options(e, glass_spec.as_deref(), b, c);
                    });
                }
                Instr::Image { image, target, alpha, tint, cell, fit } => {
                    let a = alpha.eval_shown(c).clamp(0.0, 1.0) * mult;
                    // What is not seen does not move either: no frame, no waking up.
                    if a <= 0.001 {
                        continue;
                    }
                    let d = [target.0.eval(c), target.1.eval(c), target.2.eval(c), target.3.eval(c)];
                    // One read the size of its box (#161): that box in real pixels, with what a group
                    // scales it by (the atlas's scale is applied where it is asked for).
                    let grown = affine.m[0].hypot(affine.m[1]).max(affine.m[2].hypot(affine.m[3]));
                    self.placing.sized = true;
                    // A sheet made cell by cell (`text::sheet_images`), or one read the size of its box.
                    let made = match tip.sheet_image(image.0 as usize) {
                        Some(slot) => Some(slot),
                        None => tip.boxed_image(image.0 as usize, (d[2].abs() * grown, d[3].abs() * grown)),
                    };
                    let (slot, next) = match made {
                        Some(slot) => (slot, None),
                        None => tip.frame(image.0 as usize, texts, self.clock, self.reduced_motion),
                    };
                    let Some(slot) = slot else { continue };
                    if let Some(t) = next {
                        self.asides.wake = Some(self.asides.wake.map_or(t, |w| w.min(t)));
                    }
                    let rgb = tint.as_deref().map(&color);
                    // One picture of a sheet: its piece of what the image takes in the atlas.
                    let mut uv = slot.uv();
                    if let Some((which, columns, rows)) = cell.as_deref() {
                        let (columns, rows) = (columns.eval(c).round().max(1.0), rows.eval(c).round().max(1.0));
                        let which = which.eval(c).floor().rem_euclid(columns * rows);
                        let (x, y) = (which % columns, (which / columns).floor());
                        let (w, h) = ((uv[2] - uv[0]) / columns, (uv[3] - uv[1]) / rows);
                        uv = [uv[0] + x * w, uv[1] + y * h, uv[0] + (x + 1.0) * w, uv[1] + (y + 1.0) * h];
                    }
                    // Not stretched: the picture's shape kept, whole inside its box
                    // (the box made smaller) or covering it (the picture cut).
                    let mut d = d;
                    let (pw, ph) = (uv[2] - uv[0], uv[3] - uv[1]);
                    if *fit > 0 && pw > 0.0 && ph > 0.0 && d[2] > 0.0 && d[3] > 0.0 {
                        let k = (pw / ph) / (d[2] / d[3]);
                        match (*fit, k > 1.0) {
                            (1, true) => (d[1], d[3]) = (d[1] + (d[3] - d[3] / k) * 0.5, d[3] / k),
                            (1, false) => (d[0], d[2]) = (d[0] + (d[2] - d[2] * k) * 0.5, d[2] * k),
                            (_, true) => (uv[0], uv[2]) = (uv[0] + (pw - pw / k) * 0.5, uv[0] + (pw + pw / k) * 0.5),
                            (_, false) => (uv[1], uv[3]) = (uv[1] + (ph - ph * k) * 0.5, uv[1] + (ph + ph * k) * 0.5),
                        }
                    }
                    // Pixel art stays pixels however a group enlarges it.
                    let sharp = tip.is_pixel_art(image.0 as usize);
                    let at = self.element_count();
                    self.sprite(d, uv, a, rgb, false, sharp, affine, clips);
                    // A cell is read only inside itself: the filter never reaches the next one.
                    if cell.is_some() && self.element_count() > at {
                        self.elements[at * PER_ELEMENT + 14] = 1.0;
                    }
                    // A picture of its own: its number in the second slot, for the
                    // shader and so a new one is a change, and drawn with it bound.
                    if slot.page > 0 && self.element_count() > at {
                        self.elements[at * PER_ELEMENT + 1] = slot.page as f32;
                        self.picture_marks.push((at as u32, slot.page));
                    }
                }
                // A document (`image mail = html from body`): laid out and painted off this thread, at the
                // width it is drawn at and the card's own pixels, in strips (`crate::html`). Until it is
                // ready it measures 0 and shows nothing; while another width is made, the one before stays.
                Instr::Html(h) => {
                    let HtmlInstr { image, target, alpha, measure, style, copy } = &**h;
                    let a = alpha.eval_shown(c).clamp(0.0, 1.0) * mult;
                    let d = [target.0.eval(c), target.1.eval(c), target.2.eval(c), target.3.eval(c)];
                    self.placing.sized = true;
                    let Some((t, dir, opts)) = tip.html_source(image.0 as usize) else { continue };
                    let source = texts.get(t as usize).map_or("", |s| s.as_str());
                    let s = tip_scale;
                    let css = style.as_ref().map(|k| content_text(k, c, texts));
                    let Some(view) = crate::html::view(source, dir, opts, *copy, (d[2].max(1.0) * s).round() as u32, (d[3].max(0.0) * s).round() as u32, s, css.as_deref()) else { continue };
                    let vs = view.scale.max(0.01);
                    if let Some((w, h, cut)) = measure {
                        self.measurements.push((*w, view.width as f32 / vs));
                        self.measurements.push((*h, view.height as f32 / vs));
                        self.measurements.push((*cut, view.cut as u8 as f32));
                    }
                    if a <= 0.001 {
                        continue;
                    }
                    // How much of it is seen: all, or as much as the height says.
                    let seen = if d[3] > 0.0 { ((d[3] * s).round().max(0.0) as u32).min(view.height) } else { view.height };
                    // The corner on a whole pixel of the card, and each strip as many pixels as it has.
                    let (x0, y0) = on_pixels((d[0], d[1]), affine, s);
                    let width = view.width as f32 / vs;
                    for strip in &view.strips {
                        if strip.top >= seen {
                            break;
                        }
                        let rows = strip.height.min(seen - strip.top);
                        let rect = [x0, y0 + strip.top as f32 / vs, width, rows as f32 / vs];
                        let at = self.element_count();
                        self.sprite(rect, [0.0, 0.0, view.width as f32, rows as f32], a, None, false, false, affine, clips);
                        if self.element_count() > at {
                            self.elements[at * PER_ELEMENT + 1] = strip.page as f32;
                            self.picture_marks.push((at as u32, strip.page));
                        }
                    }
                    if self.collect_texts {
                        let own = [x0, y0, x0 + width, y0 + seen as f32 / vs];
                        let limit = clips.iter().map(|k| k.1).reduce(|a, b| [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])]);
                        let whole = affine.bounds(own);
                        let bounds = limit.map_or(whole, |l| [whole[0].max(l[0]), whole[1].max(l[1]), whole[2].min(l[2]), whole[3].min(l[3])]);
                        #[cfg(feature = "html-js")]
                        let live_view = if opts.live { crate::html_js::view::id_of(source, dir, opts, *copy) } else { None };
                        #[cfg(not(feature = "html-js"))]
                        let live_view = None;
                        self.documents_seen.push(SeenDocument { at: idx, name: opts.name.clone(), live_view, view: view.clone(), origin: (x0, y0), per_pixel: vs, affine, bounds });
                    }
                    // A live document: where it is on the scene, for the pointer, the wheel and the keys.
                    #[cfg(feature = "html-js")]
                    if opts.live {
                        if let Some(id) = crate::html_js::view::id_of(source, dir, opts, *copy) {
                            let own = [x0, y0, x0 + width, y0 + seen as f32 / vs];
                            let whole = affine.bounds(own);
                            let limit = clips.iter().map(|k| k.1).reduce(|a, b| [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])]);
                            let r = limit.map_or(whole, |l| [whole[0].max(l[0]), whole[1].max(l[1]), whole[2].min(l[2]), whole[3].min(l[3])]);
                            // Listed even when nothing of it is seen: where it is decides whether it sleeps and wakes.
                            if !(r[2] > r[0] && r[3] > r[1]) {
                                self.placing.lose(whole, clips, true);
                            }
                            let gap = clips.iter().map(|k| windows_away(whole, k.1)).fold(0.0, f32::max);
                            self.links.push(PlacedLink { rect: r, href: "".into(), whole, live: Some((id, (width, view.height as f32 / vs))), gap });
                            self.placing.links.push((self.placing.here(Source::Dest(0.0, false)), own));
                        }
                    }
                    // Its links, where they are, for a press on them: as a markdown text's (`on("link", …)`).
                    if !view.links.is_empty() {
                        let limit = clips.iter().map(|k| k.1).reduce(|a, b| [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])]);
                        let top = y0 + seen as f32 / vs;
                        for link in &view.links {
                            let own = [x0 + link.rect[0], y0 + link.rect[1], x0 + link.rect[2], (y0 + link.rect[3]).min(top)];
                            if own[3] <= own[1] {
                                continue;
                            }
                            let mut r = affine.bounds(own);
                            let whole = r;
                            if let Some(l) = limit {
                                r = [r[0].max(l[0]), r[1].max(l[1]), r[2].min(l[2]), r[3].min(l[3])];
                            }
                            if r[2] > r[0] && r[3] > r[1] {
                                self.links.push(PlacedLink { rect: r, href: link.href.clone(), whole, live: None, gap: 0.0 });
                                self.placing.links.push((self.placing.here(Source::Dest(0.0, false)), own));
                            } else {
                                self.placing.lose(whole, clips, true);
                            }
                        }
                    }
                }
                Instr::Window { slot, target, alpha, ask, .. } => {
                    let a = alpha.eval_shown(c).clamp(0.0, 1.0) * mult;
                    if a <= 0.001 {
                        continue;
                    }
                    let Some(Some(tex)) = self.window_tex.get(*slot).cloned() else { continue };
                    // Scaled as much as its box is from the size it was asked to
                    // have, from its corner: a window that could not be that
                    // small —a minimum of its own— comes out cut, not squashed.
                    let b = [target.0.eval(c), target.1.eval(c), target.2.eval(c).max(1.0), target.3.eval(c).max(1.0)];
                    // Asked for nothing (`ask: 0, 0`, the size it chooses): as it is.
                    // A picture of it (`ask: -1, -1`): the whole of it, into its box.
                    let g = tex.geometry;
                    let (ax, ay) = (ask.0.eval(c), ask.1.eval(c));
                    let picture = ax < 0.0 && ay < 0.0;
                    let fit = |box_: f32, asked: f32, real: f32| if asked < 0.0 { box_ / real.max(1.0) } else if asked < 0.5 { 1.0 } else { box_ / asked };
                    let (mut sx, mut sy) = (fit(b[2], ax, g[2]), fit(b[3], ay, g[3]));
                    // At its own size, on whole pixels (`pixel_snap`): never a picture of it.
                    let mut b = b;
                    if let (false, Some((_, uv, r, _))) = (picture, tex.pieces.iter().max_by(|x, y| (x.2[2] * x.2[3]).total_cmp(&(y.2[2] * y.2[3])))) {
                        let texels = [r[2] * sx, (uv[2] - uv[0]) * tex.dims.0, r[3] * sy, (uv[3] - uv[1]) * tex.dims.1];
                        if let Some((nb, (nx, ny))) = pixel_snap(b, (sx, sy), affine, texels) {
                            (b, sx, sy) = (nb, nx, ny);
                        }
                    }
                    let d = [b[0], b[1], (g[2] * sx).max(1.0), (g[3] * sy).max(1.0)];
                    // (A picture is not where the mouse reaches the window: the copy
                    // that lays it out is.)
                    self.placing.fixed = true;
                    if !picture {
                        self.windows_drawn.push((*slot, d, affine));
                    }
                    // Each piece in its place, and only what falls inside the box is painted.
                    for (layer, uv, r, opaque) in &tex.pieces {
                        let p = [b[0] + (r[0] - g[0]) * sx, b[1] + (r[1] - g[1]) * sy, r[2] * sx, r[3] * sy];
                        let x0 = p[0].max(b[0]);
                        let y0 = p[1].max(b[1]);
                        let x1 = (p[0] + p[2]).min(b[0] + b[2]);
                        let y1 = (p[1] + p[3]).min(b[1] + b[3]);
                        if x1 <= x0 || y1 <= y0 {
                            continue;
                        }
                        let bounds = affine.bounds([x0, y0, x1, y1]);
                        let taps = minify_cap(&bounds);
                        self.element(1.0, bounds, clips, |e| {
                            affine.encode(&mut e[44..52]);
                            e[13] = taps;
                            // −1: from the windows' texture, not the atlas (−2 if its
                            // alpha means nothing); which layer, in the second slot.
                            e[1] = *layer as f32;
                            e[2] = if *opaque { -2.0 } else { -1.0 };
                            e[3] = a;
                            e[36..40].copy_from_slice(&p);
                            e[40..44].copy_from_slice(uv);
                        });
                    }
                }
                Instr::Shader(s) => {
                    let ShaderInstr { shader, target, corner, steps, alpha, values, colors, time, pointer, behind } = &**s;
                    let a = alpha.eval_shown(c).clamp(0.0, 1.0) * mult;
                    if a <= 0.001 {
                        continue;
                    }
                    let d = [target.0.eval(c), target.1.eval(c), target.2.eval(c).max(0.0), target.3.eval(c).max(0.0)];
                    let b = affine.bounds([d[0], d[1], d[0] + d[2], d[1] + d[3]]);
                    // What is behind it is captured like a lens's: its box.
                    if *behind {
                        self.placing.fixed = true;
                        self.glass_regions.push((b, Behind::Read));
                        self.glass_marks.push(self.element_count() as u32);
                    }
                    let mut v = [0f32; 8];
                    for (slot, e) in v.iter_mut().zip(values) {
                        *slot = e.eval(c);
                    }
                    let tones: Vec<[f32; 3]> = colors.iter().map(&color).collect();
                    let t = time.as_ref().map_or(0.0, |e| e.eval(c));
                    let (px, py) = pointer.as_deref().map_or((-1e6, -1e6), |(x, y)| (x.eval(c), y.eval(c)));
                    let over = (px >= d[0] && px <= d[0] + d[2] && py >= d[1] && py <= d[1] + d[3]) as u8 as f32;
                    let corner = corner.eval(c).max(0.0);
                    let steps = steps.eval(c);
                    let steps = if steps.is_finite() { steps.max(0.0) } else { 0.0 };
                    let emitted_before = self.elements.len();
                    self.placing.next = Some(Source::Dest(0.0, false));
                    self.element(3.0, [b[0] - 1.0, b[1] - 1.0, b[2] + 1.0, b[3] + 1.0], clips, |e| {
                        affine.encode(&mut e[44..52]);
                        e[1] = *shader as f32;
                        e[3] = a;
                        if let Some(k) = tones.first() {
                            e[8..11].copy_from_slice(k);
                            e[11] = 1.0;
                        }
                        if let Some(k) = tones.get(1) {
                            e[12..15].copy_from_slice(k);
                            e[15] = 1.0;
                        }
                        e[16..24].copy_from_slice(&v);
                        e[24..28].copy_from_slice(&[t, px, py, over]);
                        e[36..40].copy_from_slice(&d);
                        e[40] = corner;
                        e[41] = steps;
                    });
                    // Its clock goes on only if it is really painted: one that falls on no
                    // surface —in a `screens: each` copy with no monitor, whose `show:`
                    // reads `screen.index`— kept the whole scene awake for nothing.
                    if self.elements.len() > emitted_before {
                        self.asides.timed |= time.is_some();
                    }
                }
                Instr::Field(f) => {
                    let FieldInstr { text, zone, at, width, style, alpha, placeholder, selection, secret, passive, lines, height, send, mentions, paste_to_logic, caret: caret_look } = &**f;
                    // Several lines (`lines:`, `height:`): it wraps at its width and scrolls down.
                    let multi = *lines > 1 || height.is_some();
                    let k = text.0 as usize;
                    let mine = field.as_ref().filter(|v| v.text == k);
                    // What an input method is composing goes in at the cursor, as if
                    // written, only for the eye: the field does not hold it yet.
                    let composing = mine.and_then(|v| v.preedit.as_ref().map(|p| (v.cursor.min(texts.get(k).map_or(0, String::len)), p))).filter(|_| !*secret);
                    let with_preedit;
                    let real = match composing {
                        Some((at, (p, _))) => {
                            let t = texts.get(k).map_or("", String::as_str);
                            with_preedit = format!("{}{}{}", &t[..at], p, &t[at..]);
                            with_preedit.as_str()
                        }
                        None => texts.get(k).map_or("", String::as_str),
                    };
                    let empty = real.is_empty();
                    // A byte of the field, as a byte of what is shown: after the cursor,
                    // what is being composed pushes it along.
                    let shown = |b: usize| match composing {
                        Some((at, (p, _))) if b > at => b + p.len(),
                        _ => b,
                    };
                    // When secret, what gets painted are dots: one per letter.
                    let dots = if *secret { MASK_DOT.repeat(real.chars().count()) } else { String::new() };
                    let value = if *secret { dots.as_str() } else { real };
                    // When empty, it shows what is expected of it, fainter.
                    let placeholder = content_text(placeholder, c, texts);
                    let (x0, y0, w) = (at.0.eval(c), at.1.eval(c), width.eval(c));
                    let key = LayoutKey::new(if empty { &placeholder } else { value }, style, multi.then_some(w));
                    let key = match style.family_from {
                        Some(t) => key.familied(texts.get(t.0 as usize).map(|f| f.trim()).filter(|f| !f.is_empty()).map(crate::scene::intern)),
                        None => key,
                    };
                    let m = tip.layout(idx, key);
                    let h = style.px * style.line_height;
                    // The box: one line, or as many as it says (or `height:`).
                    let box_h = if multi { height.as_ref().map_or(h * *lines as f32, |e| e.eval(c).max(h)) } else { h };
                    // Where the cursor in front of a byte is: x, and its line's top and bottom.
                    let caret_at = |b: usize| -> (f32, f32, f32) {
                        match (&m, multi && !empty) {
                            (Some(m), true) => m.caret_at(b),
                            _ => (0.0, 0.0, h),
                        }
                    };
                    // The cursor counts bytes of the real text; in dots, they are letters times three.
                    let x_at_byte = |b: usize| {
                        let b = if *secret { real[..b.min(real.len())].chars().count() * MASK_DOT.len() } else { b };
                        if empty { 0.0 } else { m.as_ref().map_or(0.0, |m| m.x_at_byte(b)) }
                    };
                    // Where the cursor is drawn: while composing, inside what is composed.
                    let caret_byte = |v: &FieldView| match composing {
                        Some((at, (p, c))) => at + (*c).min(p.len()),
                        None => shown(v.cursor),
                    };
                    // The cursor's place: on one line, its x; on several, its line too.
                    let caret_xy = |v: &FieldView| if multi { caret_at(caret_byte(v)) } else { (x_at_byte(caret_byte(v)), 0.0, h) };
                    // If the cursor goes out on the right, the text scrolls; on several
                    // lines, if it goes out below, the text goes up.
                    let scroll = if multi { 0.0 } else { mine.map_or(0.0, |v| (x_at_byte(caret_byte(v)) - w + 6.0).max(0.0)) };
                    let scroll_y = if multi { mine.map_or(0.0, |v| (caret_xy(v).2 - box_h).max(0.0)) } else { 0.0 };
                    self.placing.fixed |= mine.is_some();
                    let caret = mine.map(|v| {
                        let (cx, top, bottom) = caret_xy(v);
                        let b = affine.bounds([x0 - scroll + cx, y0 - scroll_y + top, x0 - scroll + cx + 1.0, y0 - scroll_y + bottom]);
                        [b[0], b[1], (b[2] - b[0]).max(1.0), b[3] - b[1]]
                    });
                    self.fields.push(PlacedField { text: k, zone, layout: if empty { None } else { m.clone() }, x0, scroll, y0, scroll_y, multi, enter_sends: send.eval(c) != 0.0, mentions: mentions.is_some(), secret: *secret, passive: *passive, paste_to_logic: *paste_to_logic, caret });
                    let a = alpha.eval_shown(c).clamp(0.0, 1.0) * mult;
                    if a <= 0.001 {
                        continue;
                    }
                    // Clipped to its box: what does not fit is not seen.
                    let mut rect = crate::shapes::FlatShape { kind: 1, cx: x0 + w * 0.5, cy: y0 + box_h * 0.5, mx: w * 0.5, my: box_h * 0.5 + 2.0, radius: 0.0, rotation: 0.0, ex: 1.0, ey: 1.0, stroke: 0.0, steps: 0.0, affine };
                    let limit = rect.bounds().unwrap_or([0.0; 4]);
                    let kf = self.push_shape(rect, 0.0);
                    clips.push((kf, limit));
                    self.placing.open_cut(kf, 0.0);
                    let rgb = color(&style.color);
                    if let (Some(v), Some(lm), true) = (mine.filter(|_| composing.is_none()), &m, multi && !empty) {
                        // On several lines, a box for each line it takes.
                        let sel = color(selection);
                        for b in lm.spans(v.cursor.min(v.anchor), v.cursor.max(v.anchor)) {
                            if b[2] - b[0] < 0.5 {
                                continue;
                            }
                            let r = crate::shapes::FlatShape { cx: x0 + (b[0] + b[2]) * 0.5, cy: y0 - scroll_y + (b[1] + b[3]) * 0.5, mx: (b[2] - b[0]) * 0.5, my: (b[3] - b[1]) * 0.5, ..rect };
                            let (kf, bb) = (self.push_shape(r, 0.0), r.bounds().unwrap_or([0.0; 4]));
                            self.element(0.0, bb, clips, |e| {
                                affine.encode(&mut e[44..52]);
                                e[1] = kf as f32;
                                e[2] = 1.0;
                                e[3] = a;
                                e[8..11].copy_from_slice(&sel);
                            });
                        }
                    } else if let Some(v) = mine.filter(|_| composing.is_none()) {
                        let (s0, s1) = (x_at_byte(v.cursor.min(v.anchor)), x_at_byte(v.cursor.max(v.anchor)));
                        if s1 > s0 {
                            rect = crate::shapes::FlatShape { cx: x0 - scroll + (s0 + s1) * 0.5, mx: (s1 - s0) * 0.5, my: h * 0.5, ..rect };
                            let (kf, b) = (self.push_shape(rect, 0.0), rect.bounds().unwrap_or([0.0; 4]));
                            let sel = color(selection);
                            self.element(0.0, b, clips, |e| {
                                affine.encode(&mut e[44..52]);
                                e[1] = kf as f32;
                                e[2] = 1.0;
                                e[3] = a;
                                e[8..11].copy_from_slice(&sel);
                            });
                        }
                    }
                    // `mentions:`: each `@name` on a pill of its colour, and in it.
                    let mut paints: Vec<(u32, u32, [f32; 3])> = Vec::new();
                    if let (Some((names, files)), false) = (mentions.as_deref(), empty) {
                        let (names, files) = (color(names), files.as_ref().map(color));
                        for (ma, mb) in crate::markdown::mentions(value) {
                            // A file's (an extension after a dot) in its own colour, if there is one.
                            let col = match files {
                                Some(f) if value[ma + 1..mb].rsplit_once('.').is_some_and(|(stem, ext)| !stem.is_empty() && !ext.is_empty() && ext.len() <= 5) => f,
                                _ => names,
                            };
                            paints.push((ma as u32, mb as u32, col));
                            let boxes: Vec<[f32; 4]> = match (&m, multi) {
                                (Some(lm), true) => lm.spans(ma, mb),
                                _ => vec![[x_at_byte(ma), 0.0, x_at_byte(mb), h]],
                            };
                            for b in boxes {
                                let r = crate::shapes::FlatShape { cx: x0 - scroll + (b[0] + b[2]) * 0.5, cy: y0 - scroll_y + (b[1] + b[3]) * 0.5, mx: (b[2] - b[0]) * 0.5 + 3.0, my: (b[3] - b[1]) * 0.5 - 1.0, radius: ((b[3] - b[1]) * 0.5 - 1.0).max(0.0), ..rect };
                                let (kf, bb) = (self.push_shape(r, 0.0), r.bounds().unwrap_or([0.0; 4]));
                                self.placing.next = Some(Source::Flat(0.0, 0.0, false));
                                self.element(0.0, bb, clips, |e| {
                                    affine.encode(&mut e[44..52]);
                                    e[1] = kf as f32;
                                    e[2] = 1.0;
                                    e[3] = a * 0.2;
                                    e[8..11].copy_from_slice(&col);
                                });
                            }
                        }
                    }
                    if let Some(m) = &m {
                        let s = tip_scale;
                        // With a block caret in an empty field, what is expected of it starts after the block
                        // (the block sits where the first letter will go, not over the first letter of the hint).
                        let ph_dx = if empty && mine.is_some() && caret_look.as_ref().is_some_and(|k| k.block) { (style.px * 0.55).round() + (style.px * 0.3).round().max(2.0) } else { 0.0 };
                        let (tx, ty) = (((x0 - scroll + ph_dx) * s).round() / s, ((y0 - scroll_y) * s).round() / s);
                        for g in &m.glyphs {
                            let d = [tx + g.rect[0], ty + g.rect[1], g.rect[2], g.rect[3]];
                            self.sprite(d, g.uv, if empty { a * 0.4 } else { a }, if g.colored { None } else { Some(crate::text::colour_of(g, &paints, rgb)) }, true, false, affine, clips);
                        }
                    }
                    // What is being composed, underlined.
                    if let Some((at, (p, _))) = composing {
                        // Under each line of it (on one line, the one).
                        let under: Vec<[f32; 4]> = match (&m, multi) {
                            (Some(lm), true) => lm.spans(at, at + p.len()),
                            _ => vec![[x_at_byte(at), 0.0, x_at_byte(at + p.len()), h]],
                        };
                        for u in under {
                            rect = crate::shapes::FlatShape { cx: x0 - scroll + (u[0] + u[2]) * 0.5, cy: y0 - scroll_y + u[3] - 1.0, mx: (u[2] - u[0]) * 0.5, my: 0.5, ..rect };
                            let (kf, b) = (self.push_shape(rect, 0.0), rect.bounds().unwrap_or([0.0; 4]));
                            self.element(0.0, [b[0], b[1] - 1.0, b[2], b[3] + 1.0], clips, |e| {
                                affine.encode(&mut e[44..52]);
                                e[1] = kf as f32;
                                e[2] = 1.0;
                                e[3] = a;
                                e[8..11].copy_from_slice(&rgb);
                            });
                        }
                    }
                    if let Some(v) = mine.filter(|v| v.visible) {
                        let (cx, top, bottom) = caret_xy(v);
                        let rgb = caret_look.as_ref().and_then(|k| k.color.as_ref()).map_or(rgb, &color);
                        rect = if caret_look.as_ref().is_some_and(|k| k.block) {
                            // `caret: block`: the cell of the letter after it, solid. At the end of
                            // the text (or of a line), as wide as the letter before it was; with
                            // nothing written, a little over half the size.
                            let b = caret_byte(v);
                            let place = |b: usize| if multi { caret_at(b) } else { (x_at_byte(b), 0.0, h) };
                            let next = real.get(b..).and_then(|t| t.chars().next()).filter(|ch| *ch != '\n');
                            let prev = real.get(..b).and_then(|t| t.chars().next_back()).filter(|ch| *ch != '\n');
                            let across = |from: usize, to: usize| {
                                let (a, z) = (place(from), place(to));
                                (a.1 == z.1 && !empty).then(|| (z.0 - a.0).abs()).filter(|w| *w >= 1.0)
                            };
                            let cell = next.and_then(|ch| across(b, b + ch.len_utf8())).or_else(|| prev.and_then(|ch| across(b - ch.len_utf8(), b))).unwrap_or(style.px * 0.55);
                            // On whole pixels of the field's own, so it is a crisp block, none of it half.
                            let (l, t) = ((x0 - scroll + cx).round(), (y0 - scroll_y + top + 1.0).round());
                            let (r, b) = ((x0 - scroll + cx + cell).round().max(l + 1.0), (y0 - scroll_y + bottom - 1.0).round().max(t + 1.0));
                            crate::shapes::FlatShape { cx: (l + r) * 0.5, cy: (t + b) * 0.5, mx: (r - l) * 0.5, my: (b - t) * 0.5, ..rect }
                        } else {
                            crate::shapes::FlatShape { cx: x0 - scroll + cx + 0.5, cy: y0 - scroll_y + (top + bottom) * 0.5, mx: 0.8, my: (bottom - top) * 0.5 - 1.0, ..rect }
                        };
                        let (kf, b) = (self.push_shape(rect, 0.0), rect.bounds().unwrap_or([0.0; 4]));
                        self.element(0.0, [b[0] - 1.0, b[1], b[2] + 1.0, b[3]], clips, |e| {
                            affine.encode(&mut e[44..52]);
                            e[1] = kf as f32;
                            e[2] = 1.0;
                            e[3] = a;
                            e[8..11].copy_from_slice(&rgb);
                        });
                    }
                    clips.pop();
                    self.placing.close_cut();
                }
                Instr::Terminal(t) => self.draw_terminal(idx, t, c, texts, tip, mult, affine, clips),
                Instr::TextFx(fx) => text_fx = Some(fx),
                Instr::Selectable(col) => text_select = Some(col),
                Instr::Text { content, at, anchor, width, style, alpha, measure } => {
                    let fx = text_fx.take();
                    let select = text_select.take();
                    let text = content_text(content, c, texts);
                    // With `markdown:`, its marks go; everything from here on reads it without them.
                    // With `images:`, a picture alone on its line takes as many lines as it is tall.
                    let md_read = style.markdown.then(|| self.md_read(idx, &text, markdown_options(style)));
                    let no_inline: Vec<crate::markdown::InlinePicture>;
                    let (text, md_marks, md_links, md_pictures, md_code, md_blocks, md_inline): (std::borrow::Cow<str>, &[(u32, u32, u8)], &[(u32, u32, String)], &[crate::markdown::Picture], &[crate::markdown::CodeBlock], &[crate::markdown::Block], &[crate::markdown::InlinePicture]) = if let Some(r) = &md_read {
                        (std::borrow::Cow::Borrowed(r.text.as_str()), &r.marks, &r.links, &r.pictures, &r.code, &r.blocks, &r.inline)
                    } else if let Some((plain, inline)) = crate::markdown::plain_pictures(&text) {
                        no_inline = inline;
                        (std::borrow::Cow::Owned(plain), &[], &[], &[], &[], &[], &no_inline)
                    } else {
                        (text, &[], &[], &[], &[], &[], &[])
                    };
                    let marks = text_marks(&text, style, c);
                    // The layout it had, if it is asked for the same one (see `TextMemo`).
                    let asked = TextAsked::now(style, width, c, texts);
                    let made = tip.layouts_made();
                    let known = self
                        .text_memo
                        .get(&idx)
                        .filter(|m| {
                            !self.no_copy
                                && m.made == made
                                && m.asked == asked
                                && m.marks == marks
                                && match (&m.read, &md_read) {
                                    (Some(a), Some(b)) => std::rc::Rc::ptr_eq(a, b),
                                    (None, None) => *m.text == *text && md_inline.is_empty(),
                                    _ => false,
                                }
                        })
                        .and_then(|m| Some((m.key.upgrade()?, m.layout.clone())));
                    // And what is in a colour of its own: what the markdown marks, in the
                    // colours the text gives it, then each mark; where they meet, the last.
                    let mut paints: Vec<(u32, u32, [f32; 3])> = Vec::new();
                    if (0..4).any(|k| style.markdown_color(k).is_some()) {
                        use crate::markdown::{CODE, HEADING, LINK, QUOTE};
                        for &(a, b, l) in md_marks {
                            let pick = [(CODE, 1), (LINK, 0), (HEADING, 3), (QUOTE, 2)].into_iter().find_map(|(bit, k)| (l & bit != 0).then_some(style.markdown_color(k)).flatten());
                            if let Some(col) = pick {
                                paints.push((a, b, color(col)));
                            }
                        }
                    }
                    paints.extend(marks.iter().filter_map(|m| m.2.map(|col| (m.0, m.1, col))));
                    let text: &str = &text;
                    // It is ordered even if not visible: so that when it appears, it is already there.
                    let (m, key) = match known {
                        Some((key, m)) => {
                            tip.layout_again(key.clone());
                            (Some(m), key)
                        }
                        None => {
                            let (m, key, its_own) = tip.layout_and_key(idx, text_layout_key(text, style, width, c, texts, &marks, md_marks, md_blocks, md_inline));
                            match m.as_ref().filter(|_| its_own && (md_read.is_some() || md_inline.is_empty())) {
                                Some(m) => {
                                    let words = if md_read.is_some() { "" } else { text };
                                    self.text_memo.insert(idx, TextMemo { text: words.into(), read: md_read.clone(), asked, marks: marks.clone(), key: std::sync::Arc::downgrade(&key), layout: m.clone(), made });
                                }
                                None => {
                                    self.text_memo.remove(&idx);
                                }
                            }
                            (m, key)
                        }
                    };
                    let (most_lines, left_aligned) = (key.max_lines(), key.left_aligned());
                    let Some(m) = m else {
                        self.measure_waiting |= measure.is_some();
                        continue;
                    };
                    if let Some((w, h)) = measure {
                        self.measurements.push((*w, m.size.0));
                        self.measurements.push((*h, m.size.1));
                    }
                    let a = alpha.eval_shown(c).clamp(0.0, 1.0) * mult;
                    if a <= 0.001 {
                        continue;
                    }
                    let rgb = color(&style.color);
                    // On real pixels: a text at half a pixel comes out soft.
                    let s = tip_scale;
                    let x0 = ((at.0.eval(c) - m.size.0 * anchor.0) * s).round() / s;
                    let y0 = ((at.1.eval(c) - m.size.1 * anchor.1) * s).round() / s;
                    let asked = (x0, y0);
                    let (x0, y0) = on_pixels(asked, affine, s);
                    let mut plain = fx.is_none() && md_pictures.is_empty() && m.tables.is_empty() && m.pictures.is_empty() && (md_code.is_empty() || style.code_block.is_none());
                    if self.collect_texts {
                        let b = affine.bounds([x0, y0, x0 + m.size.0, y0 + m.size.1]);
                        let limit = clips.iter().map(|k| k.1).reduce(|a, b| [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])]);
                        // Cut out by a clip, it is not seen: a row scrolled out of its list.
                        let seen = limit.is_none_or(|l| b[0] < l[2] && b[2] > l[0] && b[1] < l[3] && b[3] > l[1]);
                        if !text.trim().is_empty() {
                            // Its letters: each line from its first cursor to its last.
                            let (mut l, mut r, mut t, mut d) = (f32::MAX, f32::MIN, f32::MAX, f32::MIN);
                            for line in &m.lines {
                                if let (Some(a), Some(z)) = (line.cursors.first(), line.cursors.last()) {
                                    l = l.min(a.1.min(z.1));
                                    r = r.max(a.1.max(z.1));
                                    t = t.min(line.top);
                                    d = d.max(line.bottom);
                                }
                            }
                            let ink = if r > l && d > t { affine.bounds([x0 + l, y0 + t, x0 + r, y0 + d]) } else { b };
                            // With fewer lines than its `lines:` allows, the room the rest would take,
                            // each as tall as those it has and as wide as its box.
                            let room = match most_lines {
                                Some(n) if r > l && d > t && m.lines.len() < n => {
                                    let each = (d - t) / m.lines.len() as f32;
                                    affine.bounds([x0 + l, y0 + t, x0 + m.size.0.max(r), y0 + t + each * n as f32])
                                }
                                _ => ink,
                            };
                            let left = anchor.0 == 0.0 && left_aligned;
                            self.texts_seen.push(SeenText { at: idx, text: crate::markdown::with_alts(text, 0, md_inline), bounds: b, ink, clipped: !seen, left, room });
                        }
                    }
                    // Its pictures (`images:`), each in the room its lines make, as wide as the text
                    // at most, its shape kept; while one arrives, the room is empty.
                    for (from, lines, src) in md_pictures {
                        let (Some(first), Some(last)) = (m.lines.get(m.line_of(*from as usize)), m.lines.get(m.line_of((*from + lines - 1) as usize))) else { continue };
                        let (top, bottom) = (first.top, last.bottom);
                        let room = [x0, y0 + top, m.size.0.max(1.0), (bottom - top).max(1.0)];
                        let Some(slot) = tip.named_image(src, (room[2].round() as u32, room[3].round() as u32)) else { continue };
                        let uv = slot.uv();
                        let (pw, ph) = (uv[2] - uv[0], uv[3] - uv[1]);
                        let mut d = room;
                        if pw > 0.0 && ph > 0.0 {
                            let k = (pw / ph) / (d[2] / d[3]);
                            if k > 1.0 {
                                (d[1], d[3]) = (d[1] + (d[3] - d[3] / k) * 0.5, d[3] / k);
                            } else {
                                d[2] *= k;
                            }
                        }
                        let at = self.element_count();
                        self.sprite(d, uv, a, None, false, false, affine, clips);
                        if slot.page > 0 && self.element_count() > at {
                            self.elements[at * PER_ELEMENT + 1] = slot.page as f32;
                            self.picture_marks.push((at as u32, slot.page));
                        }
                    }
                    // Its fenced blocks as blocks (`code_block:`): a box behind each, a band
                    // behind its head and a line round it; its «Copy» is pressed as a link is.
                    if let Some(fill) = style.code_block.as_deref().map(&color) {
                        let w = m.size.0;
                        for b in md_code {
                            let (Some(head), Some(last)) = (m.lines.get(m.line_of(b.head as usize)), m.lines.get(m.line_of(b.end.saturating_sub(1) as usize))) else { continue };
                            // From its head's top (not above it: the line before is the text's), a little past its last line.
                            let (top, bottom, head_bottom) = (head.top, last.bottom + 4.0, head.bottom + 1.0);
                            let pad = 8.0;
                            let plate = |cy: f32, my: f32, stroke: f32| crate::shapes::FlatShape { kind: 1, cx: x0 + w * 0.5, cy, mx: w * 0.5 + pad, my, radius: 8.0, rotation: 0.0, ex: 1.0, ey: 1.0, stroke, steps: 0.0, affine };
                            for (shape, rgb, alpha) in [
                                (plate((top + bottom) * 0.5 + y0, (bottom - top) * 0.5, 0.0), fill, 1.0),
                                (crate::shapes::FlatShape { radius: 0.0, ..plate((top + head_bottom) * 0.5 + y0, (head_bottom - top) * 0.5, 0.0) }, [1.0, 1.0, 1.0], 0.05),
                                (plate((top + bottom) * 0.5 + y0, (bottom - top) * 0.5, 1.0), [1.0, 1.0, 1.0], 0.12),
                            ] {
                                let (kf, bb) = (self.push_shape(shape, 0.0), shape.bounds().unwrap_or([0.0; 4]));
                                self.placing.next = Some(Source::Flat(0.0, 0.0, false));
                                self.element(0.0, bb, clips, |e| {
                                    affine.encode(&mut e[44..52]);
                                    e[1] = kf as f32;
                                    e[2] = 1.0;
                                    e[3] = a * alpha;
                                    e[8..11].copy_from_slice(&rgb);
                                });
                            }
                        }
                    }
                    // Its tables: a soft plate with a line round it, a line under the head and a
                    // fainter one between rows (a row shown as a card, only those), in `quote:` (or the text's colour).
                    if !m.tables.is_empty() {
                        let ink = style.markdown_color(2).map_or(rgb, &color);
                        for t in &m.tables {
                            let (Some(&l), Some(&r), Some(&top), Some(&bottom)) = (t.cols.first(), t.cols.last(), t.rows.first(), t.rows.last()) else { continue };
                            let plate = |stroke: f32| crate::shapes::FlatShape { kind: 1, cx: x0 + (l + r) * 0.5, cy: y0 + (top + bottom) * 0.5, mx: (r - l) * 0.5, my: (bottom - top) * 0.5, radius: 6.0, rotation: 0.0, ex: 1.0, ey: 1.0, stroke, steps: 0.0, affine };
                            let rule = |at: f32| crate::shapes::FlatShape { kind: 1, cx: x0 + (l + r) * 0.5, cy: y0 + at, mx: (r - l) * 0.5 - 0.5, my: 0.5, radius: 0.0, rotation: 0.0, ex: 1.0, ey: 1.0, stroke: 0.0, steps: 0.0, affine };
                            let mut shapes = vec![(plate(0.0), 0.05), (plate(1.0), 0.32)];
                            for (k, at) in t.rows.iter().enumerate().skip(1).take(t.rows.len().saturating_sub(2)) {
                                shapes.push((rule(*at), if k == 1 && t.head { 0.4 } else { 0.18 }));
                            }
                            for (shape, alpha) in shapes {
                                let (kf, bb) = (self.push_shape(shape, 0.0), shape.bounds().unwrap_or([0.0; 4]));
                                self.placing.next = Some(Source::Flat(0.0, 0.0, false));
                                self.element(0.0, bb, clips, |e| {
                                    affine.encode(&mut e[44..52]);
                                    e[1] = kf as f32;
                                    e[2] = 1.0;
                                    e[3] = a * alpha;
                                    e[8..11].copy_from_slice(&ink);
                                });
                            }
                        }
                    }
                    // Its links, where they are, for a press on them (`on("link", …)`); and the
                    // «Copy» of its code blocks, which carry their code (see `COPY_LINK`).
                    let md_links: Vec<(u32, u32, String)> = md_links.iter().cloned().chain(md_code.iter().map(|b| (b.copy.0, b.copy.1, format!("{COPY_LINK}{}", b.code)))).collect();
                    if !md_links.is_empty() {
                        let limit = clips.iter().map(|k| k.1).reduce(|a, b| [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])]);
                        for (from, to, href) in &md_links {
                            let href: std::sync::Arc<str> = href.as_str().into();
                            for b in m.spans(*from as usize, *to as usize) {
                                let own = [x0 + b[0], y0 + b[1], x0 + b[2], y0 + b[3]];
                                let mut r = affine.bounds(own);
                                let whole = r;
                                plain = false;
                                if let Some(l) = limit {
                                    r = [r[0].max(l[0]), r[1].max(l[1]), r[2].min(l[2]), r[3].min(l[3])];
                                }
                                if r[2] > r[0] && r[3] > r[1] {
                                    self.links.push(PlacedLink { rect: r, href: href.clone(), whole, live: None, gap: 0.0 });
                                    self.placing.links.push((self.placing.here(Source::Dest(0.0, false)), own));
                                } else {
                                    self.placing.lose(whole, clips, true);
                                }
                            }
                        }
                    }
                    if let Some(sel) = select {
                        let limit = clips.iter().map(|k| k.1).reduce(|a, b| [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])]);
                        // What is selected of it, behind its letters.
                        if let Some((_, from, to)) = self.selected.filter(|k| k.0 == idx) {
                            let sel = color(sel);
                            for b in m.spans(from.min(to), to.max(from)) {
                                let rect = crate::shapes::FlatShape { kind: 1, cx: x0 + (b[0] + b[2]) * 0.5, cy: y0 + (b[1] + b[3]) * 0.5, mx: (b[2] - b[0]) * 0.5, my: (b[3] - b[1]) * 0.5, radius: 2.0, rotation: 0.0, ex: 1.0, ey: 1.0, stroke: 0.0, steps: 0.0, affine };
                                let (kf, bounds) = (self.push_shape(rect, 0.0), rect.bounds().unwrap_or([0.0; 4]));
                                plain = false;
                                self.placing.next = Some(Source::Flat(0.0, 0.0, false));
                                self.element(0.0, bounds, clips, |e| {
                                    affine.encode(&mut e[44..52]);
                                    e[1] = kf as f32;
                                    e[2] = 1.0;
                                    e[3] = a * 0.85;
                                    e[8..11].copy_from_slice(&sel);
                                });
                            }
                        }
                        self.placing.selectable.push(self.placing.here(Source::Glyph(self.placing.texts.len() as u32, 0.0, 0.0)));
                        self.selectable.push(PlacedText { at: idx, text: text.into(), layout: m.clone(), origin: (x0, y0), affine, limit, pictures: md_inline.into() });
                    }
                    // Its pictures among the words, each in the box its letter took: the cell of its
                    // sheet the clock is at (the first with less motion), woken for the next one.
                    // One cut out by a clip (a row scrolled away) is neither drawn nor woken for.
                    if !m.pictures.is_empty() {
                        self.placing.sized = true;
                        let limit = clips.iter().map(|k| k.1).reduce(|a, b| [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])]);
                        let grown = affine.m[0].hypot(affine.m[1]).max(affine.m[2].hypot(affine.m[3])).max(0.01);
                        let s = tip_scale;
                        for placed in &m.pictures {
                            let Some(p) = md_inline.iter().find(|p| p.at == placed.at) else { continue };
                            let d = [x0 + placed.rect[0], y0 + placed.rect[1], placed.rect[2], placed.rect[3]];
                            let b = affine.bounds([d[0], d[1], d[0] + d[2], d[1] + d[3]]);
                            if limit.is_some_and(|l| b[0] >= l[2] || b[2] <= l[0] || b[1] >= l[3] || b[3] <= l[1]) {
                                self.placing.lose(b, clips, true);
                                continue;
                            }
                            // The sheet made cell by cell, each cell the size it is drawn at in whole real
                            // pixels (`text::sheet_name`); a still, the size it is drawn at.
                            let cell = ((d[2] * grown).round().max(1.0) as u32, (d[3] * grown).round().max(1.0) as u32);
                            let sheet = p.columns * p.rows > 1;
                            let slot = if sheet { tip.named_image(&crate::text::sheet_name(&p.src, p.columns, p.rows, false), cell) } else { tip.named_image(&p.src, cell) };
                            let Some(slot) = slot else { continue };
                            let (which, next) = p.cell(self.clock, self.reduced_motion);
                            if let Some(t) = next {
                                self.asides.wake = Some(self.asides.wake.map_or(t, |w| w.min(t)));
                            }
                            let mut uv = slot.uv();
                            let (cx, cy) = ((which % p.columns) as f32, (which / p.columns) as f32);
                            let (w, h) = ((uv[2] - uv[0]) / p.columns as f32, (uv[3] - uv[1]) / p.rows as f32);
                            uv = [uv[0] + cx * w, uv[1] + cy * h, uv[0] + (cx + 1.0) * w, uv[1] + (cy + 1.0) * h];
                            // Drawn as many real pixels as its cell has, centred on its box and on whole
                            // pixels: one texel a pixel, the same at every frame and at any scale.
                            let k = (s * grown).max(0.01);
                            let (dw, dh) = (if slot.page > 0 || w < 1.0 { d[2] } else { w / k }, if slot.page > 0 || h < 1.0 { d[3] } else { h / k });
                            let d = [((d[0] + (d[2] - dw) * 0.5) * s).round() / s, ((d[1] + (d[3] - dh) * 0.5) * s).round() / s, dw, dh];
                            let at = self.element_count();
                            self.sprite(d, uv, a, None, false, false, affine, clips);
                            if self.element_count() > at {
                                // Read only inside its cell: never a sliver of the next frame.
                                self.elements[at * PER_ELEMENT + 14] = 1.0;
                            }
                            if slot.page > 0 && self.element_count() > at {
                                self.elements[at * PER_ELEMENT + 1] = slot.page as f32;
                                self.picture_marks.push((at as u32, slot.page));
                            }
                        }
                    }
                    // A letter's colour: the last stretch it falls in, or the text's.
                    let tint = |g: &crate::text::PlacedGlyph| crate::text::colour_of(g, &paints, rgb);
                    // `~~struck~~`: a line across it, a line of the text at a time, in
                    // `strike:` or the colour of its first letter; drawn over the letters.
                    let struck: Vec<([f32; 4], [f32; 3])> = md_marks
                        .iter()
                        .filter(|k| k.2 & crate::markdown::STRIKE != 0)
                        .flat_map(|&(from, to, _)| {
                            let col = style.markdown_color(4).map_or_else(|| m.glyphs.iter().find(|g| g.at >= from).map_or(rgb, &tint), color);
                            m.spans(from as usize, to as usize).into_iter().map(move |b| (b, col))
                        })
                        .collect();
                    // (How it is placed again: whatever of it is not letters goes with its corner.)
                    let which = self.placing.texts.len() as u32;
                    self.placing.texts.push(TextPlace { asked, at: (x0, y0), turn: self.placing.turn, plain: plain && struck.is_empty() });
                    let Some(fx) = fx else {
                        // Only the lines its clips let be seen (a long answer in a list scrolled, a
                        // row far from the screen): the letters cut out would make no element, and
                        // working each out cost as much as drawing them, on every frame.
                        let (top, bottom) = match clips.iter().map(|k| k.1).reduce(|a, b| [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])]) {
                            Some(l) if affine.m[1] == 0.0 && affine.m[2] == 0.0 && affine.m[3] > 0.0 => ((l[1] - 2.0 - affine.t[1]) / affine.m[3] - y0, (l[3] + 2.0 - affine.t[1]) / affine.m[3] - y0),
                            _ => (f32::MIN, f32::MAX),
                        };
                        // Where the letters left out end above and start below.
                        let (mut over, mut beneath) = (f32::MIN, f32::MAX);
                        for g in &m.glyphs {
                            if g.rect[1] > bottom {
                                beneath = beneath.min(g.rect[1]);
                                continue;
                            }
                            if g.rect[1] + g.rect[3] < top {
                                over = over.max(g.rect[1] + g.rect[3]);
                                continue;
                            }
                            self.placing.next = Some(Source::Glyph(which, g.rect[0], g.rect[1]));
                            let d = [x0 + g.rect[0], y0 + g.rect[1], g.rect[2], g.rect[3]];
                            self.sprite(d, g.uv, a, if g.colored { None } else { Some(tint(g)) }, true, false, affine, clips);
                        }
                        self.strike_through(&struck, (x0, y0), a, affine, clips);
                        let (w, h) = (m.size.0.max(1.0), m.size.1.max(1.0));
                        if over > f32::MIN {
                            self.placing.lose_on_pixels(affine.bounds([x0, y0 + over - h, x0 + w, y0 + over + 1.0]), clips);
                        }
                        if beneath < f32::MAX {
                            self.placing.lose_on_pixels(affine.bounds([x0, y0 + beneath - 1.0, x0 + w, y0 + beneath + h]), clips);
                        }
                        continue;
                    };
                    // With effects: what is the same for every letter, worked out once.
                    let mut looks = [0f32; 20];
                    if let Some(Paint::Gradient { radial, from, to, stops }) = &fx.gradient {
                        looks[0] = if *radial { 2.0 } else { 1.0 };
                        looks[1..5].copy_from_slice(&[from.0.eval(c), from.1.eval(c), to.0.eval(c), to.1.eval(c)]);
                        looks[5] = (placed_stops.len() / 4) as f32;
                        looks[6] = stops.len() as f32;
                        for (at, col) in stops {
                            let k = color(col);
                            placed_stops.extend_from_slice(&[k[0], k[1], k[2], at.eval(c).clamp(0.0, 1.0)]);
                        }
                    }
                    if let Some((w, col)) = &fx.outline {
                        looks[7] = w.eval(c).max(0.0);
                        looks[8..11].copy_from_slice(&color(col));
                    }
                    if let Some(sh) = &fx.shadow {
                        looks[11..15].copy_from_slice(&[sh.offset.0.eval(c), sh.offset.1.eval(c), sh.blur.eval(c).max(0.0), sh.alpha.eval(c).clamp(0.0, 1.0)]);
                        if let Some(col) = &sh.color {
                            looks[15..18].copy_from_slice(&color(col));
                        }
                    }
                    let pad = looks[7].max(looks[11].abs().max(looks[12].abs()) + looks[13]) + 1.0;
                    let count = m.glyphs.len() as f32;
                    for (k, g) in m.glyphs.iter().enumerate() {
                        // Each letter on its own: `letter` and `letters` are these two while it is worked out.
                        LETTER.with(|l| l.set((k as f32, count)));
                        let (dx, dy) = fx.letter_move.as_ref().map_or((0.0, 0.0), |(x, y)| (x.eval(c), y.eval(c)));
                        let opacity = fx.letter_opacity.as_ref().map_or(1.0, |e| e.eval(c).clamp(0.0, 1.0));
                        let scale = fx.letter_scale.as_ref().map_or(1.0, |e| e.eval(c).max(0.0));
                        let (w, h) = (g.rect[2] * scale, g.rect[3] * scale);
                        let (cxg, cyg) = (x0 + g.rect[0] + g.rect[2] * 0.5 + dx, y0 + g.rect[1] + g.rect[3] * 0.5 + dy);
                        let d = [cxg - w * 0.5, cyg - h * 0.5, w, h];
                        if a * opacity > 0.001 {
                            self.sprite_with_effects(d, g.uv, a * opacity, tint(g), g.colored, &looks, pad, affine, clips);
                        }
                    }
                    LETTER.with(|l| l.set((0.0, 0.0)));
                    self.strike_through(&struck, (x0, y0), a, affine, clips);
                }
                Instr::Clip(Some(clip)) => {
                    let (shape, margin) = (&clip.0, &clip.1);
                    let p = flatten(shape, transforms, &mut self.points).shrink(*margin);
                    let bounds = p.bounds().unwrap_or([0.0; 4]);
                    let k = self.push_shape(p, 0.0);
                    clips.push((k, [bounds[0] - 1.0, bounds[1] - 1.0, bounds[2] + 1.0, bounds[3] + 1.0]));
                    self.placing.open_cut(k, 1.0);
                    if clips.len() == 5 && !std::mem::replace(&mut self.clips_warned, true) {
                        eprintln!("render · more than four nested clips: the outer ones clip by their box only, not by their shape");
                    }
                }
                Instr::Clip(None) => {
                    clips.pop();
                    self.placing.close_cut();
                }
                Instr::Transform(Some(t)) => {
                    // (What it reads says where the piece is, not what: apart, see `Placing`.)
                    let own = match c.seen {
                        Some(seen) => {
                            let own = t.affine(Ctx { seen: Some(&self.turn_seen), ..c });
                            let (mine, all) = (self.turn_seen.take_clock(), seen.clock_reads());
                            self.placing.stepped |= mine.1.is_finite();
                            seen.put_clock((mine.0 || all.0, mine.1.min(all.1)));
                            own
                        }
                        None => t.affine(c),
                    };
                    let now = affine.mul(own);
                    self.placing.open_turn(idx, own, now);
                    transforms.push(now);
                }
                Instr::Transform(None) => {
                    transforms.pop();
                    self.placing.close_turn();
                }
            }
        }
        if clock_debug {
            self.note_clock(c, last_idx);
        }
        let closed = body.is_none() && text_fx.is_none() && text_select.is_none();
        let depth = (transforms.len(), clips.len(), opacity_groups.len());
        if let Some(o) = open_stretch.take() {
            let was = self.kept.get_mut(o.which).and_then(Option::take);
            let ends = self.lens(placed_stops.len());
            self.keep(o, was, c, tip, ends, depth, closed);
        }
        if let Some(o) = open_loose.take() {
            self.keep_loose(o, next, &mut named, c, tip, placed_stops.len(), depth, closed);
        }
        if whole {
            self.kept.truncate(self.stretch_list.len() + loose);
            // A stretch jumped over, inside a hidden group, is in no list to be copied from.
            let mut visited = self.track.iter().filter(|w| (**w as usize) < self.stretch_list.len()).peekable();
            for (w, k) in self.kept.iter_mut().enumerate().take(self.stretch_list.len()) {
                if visited.next_if(|v| **v as usize == w).is_none() {
                    *k = None;
                }
            }
        }
        if !whole {
            self.named = named;
        }
        self.stops = placed_stops;
        self.pixel_inside = None;
        Some((next, closed))
    }
}

// ── the device and the sheets ───────────────────────────────────

/// Where a sheet's frames go.
pub enum Target {
    /// A window of the system's compositor: wgpu's own swapchain.
    Surface(wgpu::Surface<'static>),
    /// A monitor driven by the platform itself (pleamar-wm's own session): it
    /// lends a texture to paint each frame in, and shows it once painted.
    Frames(Box<dyn Frames>),
}

/// Frames the platform shows itself. The textures are made on the render's
/// card, so they are asked for with it at hand.
pub trait Frames: Send {
    /// A texture to paint the next frame in, BGRA and the monitor's size, and
    /// which one it is; none if they are all still on screen or on their way.
    /// `modifiers`: the layouts of the card's memory it can paint in.
    fn acquire(&mut self, device: &wgpu::Device, modifiers: &[u64]) -> Option<(usize, wgpu::Texture)>;
    /// That one is painted, in that work: to the monitor once it is done.
    /// `changed`: the piece of it that may differ from the frame presented
    /// before, in its pixels (x, y, w, h); none if all of it may.
    fn present(&mut self, which: usize, done: wgpu::SubmissionIndex, device: &wgpu::Device, queue: &wgpu::Queue, changed: Option<[u32; 4]>);
    /// The same, told each piece that may differ instead of one box round
    /// them all: a bar lit at one end and at the other is not the whole screen.
    fn present_pieces(&mut self, which: usize, done: wgpu::SubmissionIndex, device: &wgpu::Device, queue: &wgpu::Queue, pieces: Option<&[[u32; 4]]>) {
        let round = pieces.map(|c| {
            c.iter().fold(None, |u: Option<[u32; 4]>, b| {
                Some(u.map_or(*b, |u| {
                    let (x0, y0) = (u[0].min(b[0]), u[1].min(b[1]));
                    [x0, y0, (u[0] + u[2]).max(b[0] + b[2]) - x0, (u[1] + u[3]).max(b[1] + b[3]) - y0]
                }))
            }).unwrap_or([0, 0, 0, 0])
        });
        self.present(which, done, device, queue, round);
    }
    /// Whether these frames are a whole monitor of the platform's own
    /// (pleamar-wm): nothing is behind them but what was painted before. A
    /// surface handed to another compositor has its desktop behind.
    fn whole_screen(&self) -> bool {
        true
    }
    /// The surface measures that many pixels now: frames of that size from here on.
    fn resize(&mut self, _px: (u32, u32)) {}
    /// Until the frame presented last has reached the platform: what is
    /// asked of it after —a capture of the screen with that frame on it—
    /// comes after it.
    fn settle(&mut self) {}
    /// They cannot be made (the card or the compositor refused them): the
    /// surface goes back to the system's swapchain.
    fn gave_up(&self) -> bool {
        false
    }
    /// Whether, closed or with nothing drawn on it, the surface can show nothing without
    /// frames of its own (`rest`). If not, it is painted empty in its frames as before.
    fn can_rest(&self) -> bool {
        false
    }
    /// The surface is closed or empty: show nothing, holding as little as possible —its
    /// frames let go, made again when it next paints—.
    fn rest(&mut self, _device: &wgpu::Device) {}
    /// Whether it would show a program's buffer itself when a frame is exactly
    /// that (direct scanout): only then is `sole_window` asked, before each frame.
    fn wants_sole(&self) -> bool {
        false
    }
    /// Before painting a frame: whether it would be exactly one program's buffer
    /// (`Err`: what else there is). `true`: the platform shows that buffer
    /// itself, and this frame is neither painted nor presented; the next one
    /// painted is painted whole.
    fn sole_window(&mut self, _sole: Result<SoleWindow, &'static str>) -> bool {
        false
    }
}

/// What the platform hands the render thread for each surface.
pub struct NewSheet {
    pub id: u32,
    pub target: Target,
    pub window: Box<dyn PlatformWindow>,
    pub scale: f32,
    /// The logical size the compositor has given it.
    pub size: (u32, u32),
    /// Millihertz of the monitor; 0 if unknown.
    pub mhz: i32,
    pub name: String,
    pub view: View,
}

/// Which piece of the scene plane a sheet shows, and whose it is. Each surface
/// —and each popup— looks at a different place of the same plane.
#[derive(Clone, Copy, Debug)]
pub struct View {
    /// Which surface of the scene it is.
    pub surface: usize,
    /// And if it is a popup, which one.
    pub popup: Option<usize>,
    pub origin: (f32, f32),
    pub size: (f32, f32),
}

impl View {
    pub fn bounds(&self) -> [f32; 4] {
        [self.origin.0, self.origin.1, self.origin.0 + self.size.0, self.origin.1 + self.size.1]
    }
}

/// The capture of what is behind that a sheet with a lens has on the way. To
/// unmix the background one has to know **exactly** what we had painted
/// when it was taken: with the wrong canvas the error gets multiplied by
/// α / (1 − α) on each round —×6 with the glass at 86 %— and the lens fills
/// with colours that do not exist. So after presenting the capture is
/// requested, and until it arrives no other frame is presented: it comes the
/// next time the compositor paints, which already carries our frame. And with
/// nothing to paint it watches: the capture arrives when something changes
/// behind, and if something has to be painted before that, it is forgotten.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BackdropCapture {
    Idle,
    AfterPresent,
    Watching,
}

/// What to do with the frames of an open surface (see `rest_when_empty`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Rest {
    /// Something is drawn on it: they stay.
    No,
    /// Nothing is, but not for long enough: looked at again then.
    At(std::time::Instant),
    /// Nothing has been drawn on it for a while: it lets them go.
    Now,
}

/// An open surface with nothing drawn on it since `empty_since` (`None`: something is): a full-screen
/// catcher of clicks, a corner for notices with none in it. It holds three frames of its size for
/// nothing to be seen in them (#207), so after a while it rests like a closed one, open in all else:
/// its zones, its keyboard and what it asks of the compositor do not go through its frames.
pub fn rest_when_empty(empty_since: Option<std::time::Instant>, now: std::time::Instant) -> Rest {
    match empty_since.map(|t| t + IDLE_FRAMES_FOR) {
        None => Rest::No,
        Some(at) if at > now => Rest::At(at),
        Some(_) => Rest::Now,
    }
}

/// A Wayland surface as seen from the GPU: its chain of images, at its scale,
/// with its layers and its uniforms.
pub struct Sheet {
    pub id: u32,
    /// For a canvas whose contents are known —lent frames, the lens's two,
    /// the one kept—: a count of the frames painted, which one each canvas
    /// last got, and what changed in the last ones (their boxes, in pixels; `None`, all).
    /// `known_as`: which kind of canvas that is about, and at what size.
    frame_no: u64,
    painted_as: Vec<Option<u64>>,
    damage_log: std::collections::VecDeque<(u64, Option<Vec<[f32; 4]>>)>,
    known_as: (u8, (u32, u32)),
    /// On a surface without a lens: the canvas it is painted on, which stays
    /// from frame to frame and is copied to the screen, so only what changed
    /// is painted again. And when it last used it.
    kept: Option<(wgpu::Texture, wgpu::TextureView)>,
    kept_used: std::time::Instant,
    pub name: String,
    pub mhz: i32,
    /// Real pixels per logical one it is painted at: the monitor's scale (`own_scale`) times its
    /// surface's `zoom:`.
    pub scale: f32,
    /// What the system says it is: its scale, and its size in its logical pixels. With a zoom
    /// the scene measures it `zoom` times smaller (`view.size`), and paints it that much finer.
    pub own_scale: f32,
    pub own_size: (f32, f32),
    pub zoom: f32,
    /// The one that waits for the screen and sets the pace; the others do not block.
    pub drives_pace: bool,
    /// Whether its surface is open now. A closed one does not set the pace
    /// and is not painted more than once, to clear it: the compositor gives no
    /// frames to what is not visible, and waiting for them with vsync stopped
    /// the whole render.
    pub open: bool,
    /// Open, but the compositor stopped answering its frames (covered by
    /// another surface, a lock's blank): it does not set the pace while so.
    pub unseen: bool,
    /// Rounds in a row its last frame went unanswered, waiting for the
    /// screen (`blocks_on_screen`): at three, it is `unseen`.
    pub missed: u32,
    pub cleared: bool,
    /// Open, since when nothing has been drawn on it (`rest_when_empty`); and whether it rests for it.
    pub empty_since: Option<std::time::Instant>,
    pub resting: bool,
    pub view: View,
    target: Target,
    /// A surface painted in frames of our own keeps the system's swapchain
    /// unused, to go back to if those cannot be made.
    spare: Option<wgpu::Surface<'static>>,
    window: Box<dyn PlatformWindow>,
    px: (u32, u32),
    uniforms: wgpu::Buffer,
    uniform_group: wgpu::BindGroup,
    layer_views: Vec<wgpu::TextureView>,
    /// Where its blurred groups are blurred (see `soften`).
    soft: crate::soften::Levels,
    layer_group: wgpu::BindGroup,
    /// How many layers it has (0: only the dummy one),
    /// and when it last used any.
    layers: u32,
    layers_used: std::time::Instant,
    /// How big they are, and where they start on the surface this frame (real pixels): they hold
    /// what the groups paint, not the whole surface. The uniforms their passes are painted with
    /// are the surface's, but for that.
    layer_px: (u32, u32),
    layer_at: (u32, u32),
    layer_uniforms: (wgpu::Buffer, wgpu::BindGroup),
    /// The last thing the compositor was asked to blur, in its coordinates.
    pub blur_rects: Vec<[i32; 4]>,
    /// If it shows glass and what is behind can be seen: its canvas and its background.
    pub lens: Option<crate::lens::Lens>,
    /// What it painted itself under the glass: all there is behind it on a
    /// monitor of pleamar-wm's own, and on a surface what a glass with
    /// something of the scene's under it sees before the background.
    pub own: Option<crate::lens::Own>,
    /// When it last had a glass over anything of its own.
    own_used: std::time::Instant,
    /// Whether this frame has glass in its piece of the plane.
    pub wants_lens: bool,
    /// Which capture of what is behind is on the way, and since when.
    pub capture: BackdropCapture,
    /// Where there is glass in its piece, with a margin for frosting —in its
    /// own logical pixels—, and the box of the capture that is on the way.
    pub glass_box: Option<[i32; 4]>,
    /// The parts of that box worth capturing on their own (`lens::capture_parts`): none, the box whole.
    pub glass_rects: Vec<[i32; 4]>,
    /// What those were made from, so they are made again only when the glass moves.
    pub glass_src: Vec<[i32; 4]>,
    pub asked_box: [i32; 4],
    pub capture_asked: std::time::Instant,
    /// When it was last painted, for its own `rate:` (it skips the rounds in between).
    pub rate_last: Option<std::time::Instant>,
    /// The last capture: when one was asked after presenting, or when one
    /// that was watching arrived. It sets the pace of both kinds (`lens::Pace`).
    pub capture_taken: std::time::Instant,
    /// It painted —or was held— while it could not capture: what is behind may
    /// have changed unseen, so once the interval is over it captures without
    /// waiting for a change.
    pub capture_owed: bool,
    /// The capture on the way is one of those, asked without presenting: if the
    /// compositor does not answer it, the sheet presents again (see `nudge`).
    pub capture_forced: bool,
    /// How many captures in a row were lost (asked after presenting and never answered, see
    /// `lens::CAPTURE_LOST`): each one waits twice as long as the one before before it is asked again.
    pub captures_lost: u32,
    /// Glass showed up outside what the last capture took (a panel dropping): what is behind it
    /// was never seen, so it is captured at the default pace, not the scene's slower `lens every`.
    pub glass_grew: bool,
    /// The capture on the way stands in for a watch the compositor never answered (`lens::WATCH_PATIENCE`):
    /// if it brings something new, the compositor does not say when what is behind changes.
    pub watch_replaced: bool,
    /// What changed in its piece of the plane since it was last painted that
    /// the round painting it will not say: rounds it skipped —waiting for a
    /// capture, or for the compositor to let go of a buffer— and what is
    /// behind its glass, when a capture comes in. Boxes in the scene's plane.
    pub owed_damage: Vec<[f32; 4]>,
    /// Whether it has been painted in this round of the render.
    pub painted_now: bool,
    /// Which piece of the plane and at which scale it has painted, if what it
    /// shows is up to date. With another place, another scale or nothing (just
    /// made, reconfigured), it is painted even if the scene has not changed.
    pub painted: Option<([f32; 4], f32)>,
    /// The input region last given to the compositor, in its coordinates.
    pub input_region: Vec<[i32; 4]>,
    /// Whether it has presented a frame yet. Before that its region is not
    /// sent: sending it is a commit, and a commit with no buffer yet is a
    /// protocol error for a lock screen (ext-session-lock: `null_buffer`).
    pub presented: bool,
    /// The keyboard this surface last asked the compositor for.
    pub keyboard_mode: Option<Keyboard>,
}

/// A moment far enough back that «the last capture» never counts against the
/// first one. Starting at «now», a sheet that painted once and then stayed still
/// —a glass or a shader that does not move— skipped its first capture for being
/// too soon after the last, and never saw what was behind it.
fn long_ago() -> std::time::Instant {
    let now = std::time::Instant::now();
    now.checked_sub(std::time::Duration::from_secs(10)).unwrap_or(now)
}

pub struct Gpu {
    /// The OpenGL instance, when the card runs on it (see `new`): it has to
    /// outlive the device.
    _gl_instance: Option<wgpu::Instance>,
    /// What unmixes and frosts what is behind the glass.
    lens: crate::lens::Pipelines,
    /// The card refused the effects (`Gpu::new`): groups are painted unblurred, and glass as a tint.
    effects_off: bool,
    /// The scene's blur (`blur.rs`), built, and the numbers it is given this frame.
    blur: crate::blur::Built,
    pub blur_sampler: wgpu::Sampler,
    pub blur_values: [f32; 8],
    /// For a sheet without a lens: a one-pixel background nobody reads.
    no_backdrop_group: wgpu::BindGroup,
    /// Whether the screen accepts having a canvas copied to it: without that, there is no lens.
    can_copy: bool,
    /// Some surface is painted in frames of our own: presenting never waits,
    /// so the render sets the pace as with mailbox.
    own_frames: std::cell::Cell<bool>,
    adapter: wgpu::Adapter,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    format: wgpu::TextureFormat,
    alpha: wgpu::CompositeAlphaMode,
    non_blocking: Option<wgpu::PresentMode>,
    pipeline: wgpu::RenderPipeline,
    /// The particles (the same shader and layout, other entry points, one
    /// instance per particle), and the elements pipeline with another blend: a
    /// group with `mode: screen` or `mode: multiply` is drawn with one of these
    /// (see `BLENDS`). Few scenes draw them on their first frame: built after (`Late`).
    late: Late,
    /// A glass's veil over what the scene painted under it: what takes it
    /// away as far as the glass covers, and what adds it frosted. See `VEIL`.
    veil: [wgpu::RenderPipeline; 2],
    /// Transparent over whatever is there, blending nothing: what empties the
    /// piece painted again before painting it (a clear ignores the scissor).
    erase: wgpu::RenderPipeline,
    /// What blurs a group's layer in place (`blur:`).
    soften: crate::soften::Soften,
    pipeline_layout: wgpu::PipelineLayout,
    /// The scene's own shaders, as they went into `pipeline`.
    user_code: String,
    /// The picture the lenses bend instead of a capture (`lens = image "file"`), and whether `pipeline` was built for it.
    lens_image: std::cell::RefCell<Option<crate::lens::FixedSource>>,
    built_for_image: bool,
    /// Whether `pipeline` was built with the glass's code (`Wants`).
    built_for_glass: bool,
    /// Where the versions of the pictures start: a new file must not repeat the numbers of the one before.
    lens_epoch: u64,
    shapes_buffer: wgpu::Buffer,
    points_buffer: wgpu::Buffer,
    stops_buffer: wgpu::Buffer,
    elements_buffer: wgpu::Buffer,
    atlas: wgpu::Texture,
    atlas_view: wgpu::TextureView,
    /// The letters' atlas: one byte a pixel, how much of it each letter covers (`text.rs`, `masks`).
    glyphs: wgpu::Texture,
    glyphs_view: wgpu::TextureView,
    /// The windows of the scene's compositor, one per layer: width, height and layers.
    windows: wgpu::Texture,
    windows_view: wgpu::TextureView,
    windows_dims: (u32, u32, u32),
    /// The programs' buffers already read from their memory on the card, by
    /// buffer: a program cycles through two or three, and each is imported once.
    #[cfg(target_os = "linux")]
    dmabufs: std::collections::HashMap<u64, wgpu::Texture>,
    /// Copies of programs' frames waiting for the next painting: which
    /// buffer, to which layer, how much.
    #[cfg(target_os = "linux")]
    /// Each copy: which buffer, into which layer, how big, and whether it is
    /// video (painted as RGB instead of copied).
    copies: std::cell::RefCell<Vec<(u64, u32, wgpu::Extent3d, bool)>>,
    #[cfg(target_os = "linux")]
    yuv: Option<crate::dmabuf::YuvToRgb>,
    /// The buffers live windows are copied into on the card (`thumbnails.live`),
    /// by the ticket the thumbnails service knows each by: made here, or
    /// another render's read from its fd.
    #[cfg(target_os = "linux")]
    thumbs: std::collections::HashMap<u64, wgpu::Texture>,
    #[cfg(target_os = "linux")]
    fit: Option<crate::dmabuf::FitFrame>,
    #[cfg(target_os = "linux")]
    hash: Option<crate::dmabuf::HashFrame>,
    /// Where the sums go to be waited for: a thread of their own, so the
    /// render never waits for the card to add a frame up.
    #[cfg(target_os = "linux")]
    summer: Option<std::sync::mpsc::Sender<Summing>>,
    last_submission: std::cell::RefCell<Option<Sent>>,
    /// The layouts of the card's memory it can paint BGRA in, for a platform
    /// that lends its own textures (a monitor driven directly).
    render_modifiers: Vec<u64>,
    sampler: wgpu::Sampler,
    /// What a glass reads its background with: mirrored past the edges. A bend near the edge of the screen reads a
    /// little beyond it, where nothing was captured; clamped, the last row was stretched there, and a wallpaper's
    /// lines along the top of a bar became dark streaks (#118). Mirrored, the glass reflects what is at its edge.
    backdrop_sampler: wgpu::Sampler,
    /// How many floats fit now in each store, and how many at most on this card.
    capacity: (usize, usize, usize, usize),
    limit: usize,
    limit_warned: bool,
    /// Which stores (shapes, elements, points, stops) were just made, with nothing in them yet.
    store_new: [bool; 4],
    /// Whether the two atlases and the four stores have been far bigger than what they hold, and since when.
    low: [Low; 6],
    scene_group: wgpu::BindGroup,
    no_layers_group: wgpu::BindGroup,
    no_picture_view: wgpu::TextureView,
    /// Pictures too big for the atlas, each a texture of its own, by number:
    /// it, its view, and the scene's group with it as binding 7.
    pictures: std::collections::HashMap<u32, (wgpu::Texture, wgpu::TextureView, wgpu::BindGroup)>,
    /// The planes of the live sources fed YUV, by their picture's number, and the pass that
    /// paints them as colour into it (`crate::stream`).
    stream_planes: std::collections::HashMap<u32, crate::stream::Planes>,
    stream_yuv: Option<crate::stream::YuvPass>,
    /// The pictures of the `pixel:` groups, by what each holds (`DrawList::pixel_key`).
    pixel: std::cell::RefCell<PixelCache>,
    /// Counted each time the scene's groups are made again (`rebind`): a `pixel:` picture's is remade with them.
    scene_epoch: u64,
    /// How many times each picture of its own was written: a `pixel:` group holding one is painted again.
    picture_versions: std::collections::HashMap<u32, u64>,
}

/// The `pixel:` groups' pictures (`Gpu::pixel_prepare`): each painted once for what its group
/// holds and kept while it is drawn, so a group whose insides do not change costs one textured
/// quad a frame, however its outside moves; and the same insides in many places, one picture.
#[derive(Default)]
struct PixelCache {
    entries: std::collections::HashMap<u64, PixelPicture>,
    /// What each `pixel:` element of the list being painted shows (by element), worked out before painting.
    drawn: std::collections::HashMap<u32, u64>,
    /// Counted at each painting: when each picture was last drawn.
    paints: u64,
    /// What turns what the group holds, painted at `PIXEL_SAMPLES` the texels, into texels.
    resolve: Option<wgpu::RenderPipeline>,
    /// Where what the group holds is painted first, as big as the biggest asked for.
    raw: Option<(wgpu::Texture, wgpu::TextureView)>,
    /// How many pictures were painted, for `PLEAMAR_PIXEL_LOG`.
    painted: u64,
}

struct PixelPicture {
    view: wgpu::TextureView,
    group: wgpu::BindGroup,
    epoch: u64,
    used: u64,
    bytes: usize,
}

/// Samples a side for each texel when what a `pixel:` group holds is painted: whether a texel is
/// filled is how much of it the group covers (half or more), and its colour is the one most of its
/// samples agree on, so two colours meeting inside one texel never make a third (`PIXEL_RESOLVE`).
const PIXEL_SAMPLES: u32 = 4;
/// What the kept pictures may take before the ones drawn longest ago go.
const PIXEL_KEPT_BYTES: usize = 48 << 20;
/// A picture not drawn for this many paintings goes.
const PIXEL_KEPT_PAINTS: u64 = 600;

const PIXEL_RESOLVE: &str = "
struct P { a: vec4<f32>, o: vec4<f32> };   // samples, texels x, texels y, levels · outline rgb, on
@group(0) @binding(0) var raw: texture_2d<f32>;
@group(0) @binding(1) var<uniform> p: P;
@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let q = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(q * 2.0 - 1.0, 0.0, 1.0);
}
// How much of texel t the group covers (outside its texels, nothing).
fn covered(t: vec2<i32>) -> f32 {
    let n = i32(p.a.x);
    if (t.x < 0 || t.y < 0 || t.x >= i32(p.a.y) || t.y >= i32(p.a.z)) { return 0.0; }
    var sum = 0.0;
    for (var y = 0; y < n; y++) {
        for (var x = 0; x < n; x++) { sum += textureLoad(raw, t * n + vec2<i32>(x, y), 0).a; }
    }
    return sum / f32(n * n);
}
@fragment fn fs(@builtin(position) at: vec4<f32>) -> @location(0) vec4<f32> {
    // One texel more all round, for the outline.
    let t = vec2<i32>(floor(at.xy)) - vec2<i32>(1, 1);
    let n = i32(p.a.x);
    if (covered(t) >= 0.5) {
        // Its colour: the one most of its samples agree on (a flat colour's are all the same;
        // where an edge crosses it, the samples cut by the edge are mixes no other agrees with),
        // nearest its centre on a tie. Only the solid samples vote, if there are any.
        var solid = 0.5;
        for (var i = 0; i < n * n; i++) {
            if (textureLoad(raw, t * n + vec2<i32>(i % n, i / n), 0).a >= 0.95) { solid = 0.95; }
        }
        let mid = (f32(n) - 1.0) * 0.5;
        var best = -1.0;
        var rgb = vec3<f32>(0.0);
        for (var i = 0; i < n * n; i++) {
            let si = textureLoad(raw, t * n + vec2<i32>(i % n, i / n), 0);
            if (si.a < solid) { continue; }
            let ci = si.rgb / si.a;
            var agree = 0.0;
            for (var j = 0; j < n * n; j++) {
                let sj = textureLoad(raw, t * n + vec2<i32>(j % n, j / n), 0);
                if (sj.a >= solid) {
                    let d = abs(ci - sj.rgb / sj.a);
                    if (max(d.x, max(d.y, d.z)) <= 0.06) { agree += 1.0; }
                }
            }
            let score = agree * 64.0 - length(vec2<f32>(f32(i % n), f32(i / n)) - vec2<f32>(mid));
            if (score > best) { best = score; rgb = ci; }
        }
        if (p.a.w >= 2.0) {
            let k = p.a.w - 1.0;
            rgb = floor(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)) * k + 0.5) / k;
        }
        return vec4<f32>(rgb, 1.0);
    }
    if (p.o.w > 0.5) {
        let side = max(max(covered(t + vec2<i32>(1, 0)), covered(t - vec2<i32>(1, 0))), max(covered(t + vec2<i32>(0, 1)), covered(t - vec2<i32>(0, 1))));
        if (side >= 0.5) { return vec4<f32>(p.o.rgb, 1.0); }
    }
    return vec4<f32>(0.0);
}
";

/// The card the compositor paints with, by its PCI address (`0000:01:00.0`), if
/// it has said (see `compositor_card`).
static INTEL_SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

static CARD_FULL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// What the render does with an error of the card nobody asked about (see where it is set).
fn card_error(e: wgpu::Error) {
    match e {
        wgpu::Error::OutOfMemory { .. } => {
            CARD_FULL.store(true, std::sync::atomic::Ordering::Relaxed);
            eprintln!("render · the card is out of memory: {e}")
        }
        other if CARD_FULL.load(std::sync::atomic::Ordering::Relaxed) && left_invalid(&other) => {
            eprintln!("render · what the card had no memory for is not used: {other}")
        }
        // In a browser, a panic ends the module and the page stays frozen for good: a frame the
        // card refused is said (the page's log hears it) and the next one is tried, as it may draw.
        #[cfg(target_arch = "wasm32")]
        other => {
            static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 5 {
                // (as an error: the page keeps those in its log)
                web_sys::console::error_1(&format!("render · the card refused what it was given (the frame is lost, the next one is tried): {other}").into());
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        other => panic!("wgpu error: {other}"),
    }
}

/// A wgpu error about using something that is not there: what the card had
/// no memory to make (wgpu says «… is invalid» for it).
fn left_invalid(e: &wgpu::Error) -> bool {
    let mut text = e.to_string();
    let mut source = std::error::Error::source(e);
    while let Some(s) = source {
        text.push_str(&s.to_string());
        source = s.source();
    }
    matches!(e, wgpu::Error::Validation { .. }) && text.contains("is invalid")
}

static COMPOSITOR_CARD: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// The compositor says which card it paints with (`linux-dmabuf`'s main
/// device, a `dev_t`): ours has to be that one. Our frames are handed to it as
/// memory on our card, and on a laptop with two, painted on the frugal one
/// (an AMD inside the processor) for a compositor running on the NVIDIA, it
/// could not read them: Marea was a black rectangle (marea-plm issue 4).
#[cfg(target_os = "linux")]
pub fn compositor_card(dev: u64) {
    let dev = dev as libc::dev_t;
    let path = format!("/sys/dev/char/{}:{}/device", libc::major(dev), libc::minor(dev));
    if let Some(bus) = std::fs::canonicalize(path).ok().and_then(|p| Some(p.file_name()?.to_str()?.to_owned())) {
        println!("render · the compositor paints on the card at {bus}");
        let _ = COMPOSITOR_CARD.set(bus);
    }
}

/// The limits asked of a card: wgpu's usual ones, with the card's own sizes and alignments;
/// and if the card does not reach them (an old one, OpenGL ES, a software one), the ones every
/// card has (`downlevel`), rather than no device at all. What pleamar paints fits in those:
/// four stores per shader, as `shape.wgsl` binds.
fn limits_for(adapter: &wgpu::Adapter) -> wgpu::Limits {
    let has = adapter.limits();
    // (A card that cannot do even that —stores read by the vertex shader— is not tried:
    // see `can_paint`.)
    let usual = wgpu::Limits::default().using_resolution(has.clone()).using_alignment(has.clone());
    if usual.check_limits(&has) {
        return usual;
    }
    println!("render · {} does not reach the usual limits: the ones every card has", adapter.get_info().name);
    wgpu::Limits::downlevel_defaults().using_resolution(has.clone()).using_alignment(has)
}

/// Whether a card can paint what pleamar paints at all: its shapes are read from stores by
/// the vertex shader (four of them). An old OpenGL (NVIDIA's, when there is no Vulkan) has
/// none there: a device made on it failed on its first pipeline and took the render down;
/// now the card is said and the next one tried.
fn can_paint(adapter: &wgpu::Adapter) -> Result<(), String> {
    let flags = adapter.get_downlevel_capabilities().flags;
    if !flags.contains(wgpu::DownlevelFlags::VERTEX_STORAGE) {
        return Err("its vertex shaders cannot read stores".into());
    }
    if adapter.limits().max_storage_buffers_per_shader_stage < 4 {
        return Err(format!("it binds {} stores per shader, and pleamar needs 4", adapter.limits().max_storage_buffers_per_shader_stage));
    }
    Ok(())
}

/// Something on the card that has grown for a peak: since when it has been holding a quarter of what
/// fits in it, or less. It is made smaller once that lasts: a panel that opens and closes does not make it
/// again each time.
#[derive(Default)]
struct Low(Option<std::time::Instant>);

impl Low {
    /// Whether it has lasted: `needs` is what would do, `has` what there is, `least` what it is never under.
    /// (Once it has, it starts again.)
    fn lasts(&mut self, needs: usize, has: usize, least: usize) -> bool {
        if has <= least || needs.max(least) * 4 > has {
            self.0 = None;
            return false;
        }
        let since = *self.0.get_or_insert_with(crate::clock::now);
        let lasts = crate::clock::since(since) >= LOW_FOR;
        if lasts {
            self.0 = None;
        }
        lasts
    }
}

/// Pipelines few scenes draw with on their first frame —the particles, the screen and
/// multiply blends—, built on a thread of their own while it is painted, and waited for only
/// by the first frame that draws with them. On a cold start (no driver cache) each is the
/// driver compiling the whole shader, a couple of hundred milliseconds.
pub struct Late {
    ready: std::sync::OnceLock<Option<[wgpu::RenderPipeline; 3]>>,
    coming: std::sync::Mutex<Option<std::thread::JoinHandle<Result<[wgpu::RenderPipeline; 3], String>>>>,
    /// With glass in the scene, the elements' pipeline as a scene without any has it (`ANY_GLASS`):
    /// what is not glass is painted with it, without working out a glass's light for every pixel.
    /// Nothing waits for it: until it is built —if it is—, all is painted with the other.
    plain: std::sync::Arc<std::sync::OnceLock<wgpu::RenderPipeline>>,
}

impl Late {
    /// Particles, screen and multiply, built on a thread with the module and layout given.
    /// And, given its source, the elements' without glass, on another.
    fn build(d: &wgpu::Device, layout: &wgpu::PipelineLayout, module: &wgpu::ShaderModule, format: wgpu::TextureFormat, plain: Option<String>) -> Late {
        let over = wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING;
        let late = Late { ready: std::sync::OnceLock::new(), coming: std::sync::Mutex::new(None), plain: Default::default() };
        if let Some(source) = plain {
            let (d, layout, ready) = (d.clone(), layout.clone(), late.plain.clone());
            let work = move || {
                let made = shape_module(&d, source).and_then(|m| shape_pipeline(&d, &layout, &m, format, "elements, no glass", "vs", "fs", over));
                match made {
                    Ok(p) => _ = ready.set(p),
                    Err(e) => println!("render · the pipeline without glass could not be built ({}): all is painted with the glass's", last_line(&e)),
                }
            };
            _ = std::thread::Builder::new().name("pleamar pipelines".into()).stack_size(16 << 20).spawn(work);
        }
        let (d, layout, module) = (d.clone(), layout.clone(), module.clone());
        let work = move || -> Result<[wgpu::RenderPipeline; 3], String> {
            Ok([
                shape_pipeline(&d, &layout, &module, format, "particles", "vs_particle", "fs_particle", over)?,
                shape_pipeline(&d, &layout, &module, format, "screen", "vs", "fs", BLENDS[0])?,
                shape_pipeline(&d, &layout, &module, format, "multiply", "vs", "fs", BLENDS[1])?,
            ])
        };
        match std::thread::Builder::new().name("pleamar pipelines".into()).stack_size(16 << 20).spawn(work) {
            Ok(h) => *late.coming.lock().unwrap() = Some(h),
            // No thread to be had: built when first drawn with, on the render's.
            Err(e) => {
                println!("render · no thread for the particles' and blends' pipelines ({e}): built when they are drawn");
            }
        }
        late
    }

    /// Particles, screen and multiply; `None` if the card could not build them (said once).
    fn get(&self) -> Option<&[wgpu::RenderPipeline; 3]> {
        self.ready
            .get_or_init(|| {
                let made = match self.coming.lock().unwrap().take() {
                    Some(h) => h.join().unwrap_or_else(|_| Err("building them panicked".into())),
                    None => Err("they were not built".into()),
                };
                made.map_err(|e| println!("render · the particles' and blends' pipelines could not be built ({}): they are not drawn", last_line(&e))).ok()
            })
            .as_ref()
    }
}

/// Pleamar's shader, in error scopes, the internal errors too (a driver's translation that fails
/// is one): a card that cannot build it is said and the next one tried (`Made`).
fn shape_module(d: &wgpu::Device, source: String) -> Result<wgpu::ShaderModule, String> {
    in_scopes(d, || d.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("shape"), source: wgpu::ShaderSource::Wgsl(source.into()) }))
}

/// One pipeline of pleamar's shader: with that stage's entry points and that blend.
#[allow(clippy::too_many_arguments)]
fn shape_pipeline(d: &wgpu::Device, layout: &wgpu::PipelineLayout, module: &wgpu::ShaderModule, format: wgpu::TextureFormat, label: &'static str, vs: &'static str, fs: &'static str, blend: wgpu::BlendState) -> Result<wgpu::RenderPipeline, String> {
    in_scopes(d, || {
        d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(label),
            layout: Some(layout),
            vertex: wgpu::VertexState { module, entry_point: Some(vs), compilation_options: Default::default(), buffers: &[] },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module,
                entry_point: Some(fs),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState { format, blend: Some(blend), write_mask: wgpu::ColorWrites::ALL })],
            }),
            multiview_mask: None,
            cache: None,
        })
    })
}

/// What a card is given before it paints: its device, and every pipeline of pleamar's own,
/// built on it. Building them is how a card is tried: what a card says it can do is not
/// always what its driver translates (NVIDIA's OpenGL claims stores in vertex shaders and
/// then refuses the GLSL for them), so a card whose driver refuses pleamar's shader is only
/// said, and the next one tried. It used to be tried with a pipeline of its own, thrown
/// away, before the real ones: on a cold start (no driver cache) that was a third of the
/// time to the first frame (a RTX 2060: 565 ms of 2.1 s).
struct Made {
    device: wgpu::Device,
    queue: wgpu::Queue,
    format: wgpu::TextureFormat,
    alpha: wgpu::CompositeAlphaMode,
    non_blocking: Option<wgpu::PresentMode>,
    layout: wgpu::PipelineLayout,
    shapes: ([wgpu::RenderPipeline; 3], Late),
    soften: crate::soften::Soften,
    lens: crate::lens::Pipelines,
    blur: crate::blur::Built,
    /// Why the effects cannot be had here, if the card refused them.
    effects_refused: Option<String>,
    /// Why the scene's own shaders are not in `shapes`, if the card refused them: pleamar's alone are.
    shaders_refused: Option<String>,
    /// What they were built for.
    wants: Wants,
    /// For `PLEAMAR_TIMING`: the device, the shapes' pipelines and the effects' (side by side), and both.
    ms: (f32, f32, f32, f32),
}

/// What a scene asks of pleamar's pipelines: its own shaders (as `shaders::generate` writes
/// them), whether its lenses bend a picture (`lens = image`), whether it has glass at all
/// (`ANY_GLASS` in `shape.wgsl`), and its blur. The card's first pipelines are built for them.
/// Built for pleamar's shader alone, as they were, a scene with a shader of its own had the
/// whole shader compiled again before its first frame (`set_shaders`): on a cold start (no
/// driver cache) that was ola's 0.64 s of 1.8 on a RTX 2060, and 0.94 s of 2.8 on an Iris Xe
/// with DirectX 12.
#[derive(Clone)]
pub struct Wants {
    code: String,
    picture: bool,
    glass: bool,
    blur: Option<crate::blur::Plan>,
}

impl Wants {
    pub fn of(scene: &Scene) -> Wants {
        // A body is glass only if the scene says so where it paints it (`glass_spec`): without
        // one anywhere, every body's glass is 0 and nothing reaches the lens's code.
        let glass = scene
            .instrs
            .iter()
            .chain(scene.lazy.protos.iter().flat_map(|p| p.instrs.iter()))
            .any(|i| matches!(i, Instr::Fill { glass_spec: Some(_), .. } | Instr::Solid { glass_spec: Some(_), .. }));
        Wants { code: crate::shaders::generate(&scene.shaders), picture: scene.lens_image.is_some(), glass, blur: scene.blur.clone() }
    }

    /// pleamar's shader alone, with all it can paint, and the default blur.
    pub fn nothing() -> Wants {
        Wants { code: crate::shaders::generate(&[]), picture: false, glass: true, blur: None }
    }
}

/// Whether someone asked for a card (`PLEAMAR_GPU`), and the preference it gives: `high` asks
/// for the fast card (a laptop's discrete one) instead of the frugal one.
fn asked_card() -> (Option<String>, wgpu::PowerPreference) {
    let asked = std::env::var("PLEAMAR_GPU").ok();
    let preference = match asked.as_deref() {
        Some("high") => wgpu::PowerPreference::HighPerformance,
        _ => wgpu::PowerPreference::LowPower,
    };
    (asked, preference)
}

/// The card the compositor paints with, if it has said which and it can show on the surface.
fn compositors_card(instance: &wgpu::Instance, surface: &wgpu::Surface<'static>) -> Option<wgpu::Adapter> {
    let bus = COMPOSITOR_CARD.get()?;
    pollster::block_on(instance.enumerate_adapters(wgpu::Backends::PRIMARY)).into_iter().find(|a| a.get_info().device_pci_bus_id == *bus && a.is_surface_supported(surface))
}

/// Whether a render with no surface paints on OpenGL instead of that card (see `Gpu::for_scene`).
/// Elsewhere than on Linux there are no other programs' buffers to read (no dmabuf, no
/// compositor of ours): a film there took OpenGL for nothing, and wgpu's OpenGL on Windows stalled.
fn wants_gl(backend: &str, card: Option<&wgpu::Adapter>) -> bool {
    let lacks = cfg!(target_os = "linux") && card.is_none_or(|a| a.get_info().backend == wgpu::Backend::Vulkan && !a.features().contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF));
    backend != "vulkan" && (backend == "gl" || lacks)
}

/// The card made while the program starts, before any surface has arrived. Until the first
/// surface a start had nothing for the card to do: the scene was compiled (ola's, 0.12 s), the
/// compositor answered its first questions (0.09 s more on Linux; on Windows the window was made:
/// 0.48 s from the start to its surface on an Iris Xe), and only then were the device and every
/// pipeline made, one after the other. Now a thread of its own makes the graphics instance, the
/// device, and the pipelines once the compiled scene says what it wants (`Early::wants`), all
/// meanwhile; the first surface takes them if they fit it (`EarlyCard::fits`), and if not a card
/// is made for it as before. Ola's first frame came 0.12 s sooner on a RTX 2060, warm or cold.
/// (There NVIDIA's driver holds the surface back while the device is being made, so a scene
/// with little to compile gains nothing; nor is it slower.)
pub struct Early {
    instance: std::sync::mpsc::Receiver<wgpu::Instance>,
    wants: std::sync::mpsc::Sender<Wants>,
    card: std::thread::JoinHandle<Option<EarlyCard>>,
}

/// A `markdown:` text's last reading (see `DrawList::md_memo`).
struct MdMemo {
    source: String,
    asked: (u32, bool, bool, usize),
    read: std::rc::Rc<crate::markdown::Read>,
}

/// What `Early` made, and for `PLEAMAR_TIMING` how long choosing the card took and when it was ready.
struct EarlyCard {
    adapter: wgpu::Adapter,
    made: Made,
    chosen_ms: f32,
    ready_ms: f32,
}

impl Early {
    /// Starts it with what makes the graphics instance; `start` is when the program started.
    pub fn start(start: std::time::Instant, instance: impl FnOnce() -> wgpu::Instance + Send + 'static) -> Early {
        let (give, given) = std::sync::mpsc::channel();
        let (wants, wanted) = std::sync::mpsc::channel::<Wants>();
        let work = move || -> Option<EarlyCard> {
            let instance = instance();
            let _ = give.send(instance.clone());
            let t = std::time::Instant::now();
            // The card a surface would be given (see `for_scene`): without one, the best of all
            // by the preference is the best of those that can show on it, when it can.
            let (_, power_preference) = asked_card();
            let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions { compatible_surface: None, power_preference, ..Default::default() })).ok()?;
            // OpenGL's card goes with its display, and it is made as always when a surface is there.
            if adapter.get_info().backend == wgpu::Backend::Gl {
                return None;
            }
            let chosen_ms = t.elapsed().as_secs_f32() * 1000.0;
            let (device, queue, device_ms) = Gpu::device_on(&adapter).ok()?;
            let wants = wanted.recv().ok()?;
            // Painted in the format a surface is first asked for, and checked against it.
            let made = Gpu::made_on(device, queue, device_ms, surface_format(&adapter, None), &wants).ok()?;
            Some(EarlyCard { adapter, made, chosen_ms, ready_ms: start.elapsed().as_secs_f32() * 1000.0 })
        };
        let card = std::thread::Builder::new().name("pleamar card".into()).stack_size(16 << 20).spawn(work).expect("a thread to make the card on");
        Early { instance: given, wants, card }
    }

    /// The graphics instance, once made (a few tens of milliseconds into the start).
    pub fn instance(&self) -> wgpu::Instance {
        self.instance.recv().expect("the graphics instance, made on the card's thread")
    }

    /// What the scene wants of the pipelines: they are built once this is said.
    pub fn wants(&self, wants: Wants) {
        let _ = self.wants.send(wants);
    }

    /// The card, waited for if it is still being made; none if it could not be.
    fn take(self) -> Option<EarlyCard> {
        drop(self.wants);
        self.card.join().ok().flatten()
    }
}

impl EarlyCard {
    /// Whether it is the card `for_scene` would choose for the first surface (none: a film, a monitor
    /// driven directly), and the format, alpha and present mode it would paint there; why not, if not.
    fn fits(&self, instance: &wgpu::Instance, first: Option<&wgpu::Surface<'static>>) -> Result<(wgpu::TextureFormat, wgpu::CompositeAlphaMode, Option<wgpu::PresentMode>), String> {
        let Some(surface) = first else {
            if wants_gl(&std::env::var("PLEAMAR_BACKEND").unwrap_or_default(), Some(&self.adapter)) {
                return Err("without a surface, this card paints on OpenGL".into());
            }
            return Ok(surface_format(&self.adapter, None));
        };
        if !self.adapter.is_surface_supported(surface) {
            return Err("it cannot show on it".into());
        }
        if asked_card().0.is_none() {
            if let Some(theirs) = compositors_card(instance, surface).filter(|c| c.get_info().device_pci_bus_id != self.adapter.get_info().device_pci_bus_id) {
                return Err(format!("the compositor paints on {}", theirs.get_info().name));
            }
        }
        let painted = surface_format(&self.adapter, first);
        if painted.0 != self.made.format {
            return Err(format!("it is painted in {:?}", painted.0));
        }
        Ok(painted)
    }
}

/// The format a surface is painted in, how its alpha goes, and a present mode that does not wait.
fn surface_format(adapter: &wgpu::Adapter, first: Option<&wgpu::Surface<'static>>) -> (wgpu::TextureFormat, wgpu::CompositeAlphaMode, Option<wgpu::PresentMode>) {
    match first {
        Some(first) => {
            let caps = first.get_capabilities(adapter);
            // No sRGB: the compositor blends the bytes as they are, and premultiplied
            // alpha only works out if nobody re-encodes them along the way.
            // And eight bits a channel before anything else: a float format
            // (`Rgba16Float`, first on some AMD cards under Hyprland) is read as
            // linear light, so the sRGB values painted into it came out far too
            // light —a pale pink, #ffadfa, as white (#37)—.
            let eight = [wgpu::TextureFormat::Bgra8Unorm, wgpu::TextureFormat::Rgba8Unorm];
            let format = eight
                .iter()
                .copied()
                .find(|f| caps.formats.contains(f))
                .or_else(|| caps.formats.iter().copied().find(|f| !f.is_srgb() && !matches!(f, wgpu::TextureFormat::Rgba16Float | wgpu::TextureFormat::Rgba32Float)))
                .or_else(|| caps.formats.iter().copied().find(|f| !f.is_srgb()))
                .unwrap_or(caps.formats[0]);
            let alpha = if caps.alpha_modes.contains(&wgpu::CompositeAlphaMode::PreMultiplied) {
                wgpu::CompositeAlphaMode::PreMultiplied
            } else {
                eprintln!("warning: no premultiplied alpha ({:?}); the background will come out opaque", caps.alpha_modes);
                wgpu::CompositeAlphaMode::Auto
            };
            let non_blocking = [wgpu::PresentMode::Mailbox, wgpu::PresentMode::Immediate].into_iter().find(|m| caps.present_modes.contains(m));
            (format, alpha, non_blocking)
        }
        // A monitor driven directly: BGRA as the monitor takes it (XRGB8888),
        // and the pace set like with mailbox —the platform says when a frame
        // has been shown—.
        None => (wgpu::TextureFormat::Bgra8Unorm, wgpu::CompositeAlphaMode::Opaque, Some(wgpu::PresentMode::Mailbox)),
    }
}

/// On a thread of its own, with room for the shader translators' recursion (a thread's
/// default stack can be short of it; see `wgpu::Device`). In `scope`, so it can borrow.
fn on_a_thread<'s, 'e, T: Send + 's>(scope: &'s std::thread::Scope<'s, 'e>, f: impl FnOnce() -> T + Send + 's) -> std::thread::ScopedJoinHandle<'s, T> {
    std::thread::Builder::new().name("pleamar pipelines".into()).stack_size(16 << 20).spawn_scoped(scope, f).expect("a thread to build the card's pipelines on")
}

/// What `f` makes on the card, or the error the card gave making it: validation and internal
/// ones (a driver's translation that fails). The scopes are this thread's.
fn in_scopes<T>(d: &wgpu::Device, f: impl FnOnce() -> T) -> Result<T, String> {
    let internal = d.push_error_scope(wgpu::ErrorFilter::Internal);
    let validation = d.push_error_scope(wgpu::ErrorFilter::Validation);
    let made = f();
    let v = pollster::block_on(validation.pop());
    let i = pollster::block_on(internal.pop());
    match v.or(i) {
        None => Ok(made),
        Some(e) => Err(e.to_string()),
    }
}

/// The last line of an error from the card, which is what says what went wrong.
fn last_line(e: &str) -> &str {
    e.lines().filter(|l| !l.trim().is_empty()).last().unwrap_or("").trim()
}

/// No card could be had for the first surface, yet: the render asks again in a while (`Gpu::new`).
#[derive(Debug)]
pub struct NotYet(pub String);

/// What to do when no card made a device that can paint for us.
#[derive(Clone, Copy, PartialEq, Debug)]
enum NoCard {
    /// Wait for the compositor and ask again: with a surface, nothing else can show on it.
    Wait,
    /// OpenGL, through EGL: only with no surface (a monitor of pleamar-wm's own).
    OpenGl,
    /// Nothing more to try (`PLEAMAR_BACKEND=vulkan` with no surface).
    GiveUp,
}

/// See `NoCard`. With a surface, OpenGL is never tried: its instance is another, and the
/// surface is not its own (R6: wgpu panicked looking it up).
fn when_no_card(surface: bool, _any_card: bool, vulkan_only: bool) -> NoCard {
    match (surface, vulkan_only) {
        (true, _) => NoCard::Wait,
        (false, false) => NoCard::OpenGl,
        (false, true) => NoCard::GiveUp,
    }
}

/// The order cards are tried in after the one chosen: the frugal first, software last.
fn card_rank(t: wgpu::DeviceType) -> u8 {
    match t {
        wgpu::DeviceType::IntegratedGpu => 0,
        wgpu::DeviceType::DiscreteGpu => 1,
        wgpu::DeviceType::VirtualGpu => 2,
        wgpu::DeviceType::Other => 3,
        wgpu::DeviceType::Cpu => 4,
    }
}

impl Gpu {
    /// Whether the compositor paints on another card than ours: `None` while
    /// it has not said which it paints on (a compositor without linux-dmabuf 4).
    #[cfg(target_os = "linux")]
    pub fn compositor_on_another_card(&self) -> Option<bool> {
        COMPOSITOR_CARD.get().map(|bus| self.adapter.get_info().device_pci_bus_id != *bus)
    }

    /// It is created with the first surface that arrives: one is needed to know
    /// which adapter and which format are valid.
    /// With the first sheet's surface, if it has one: the card chosen has to be
    /// able to show on it. Without —a monitor driven by the platform itself—,
    /// the card is whatever there is.
    pub fn new(instance: &wgpu::Instance, first: Option<&wgpu::Surface<'static>>) -> Result<Gpu, NotYet> {
        Self::for_scene(instance, first, &Wants::nothing(), None)
    }

    /// The same, with the pipelines built for what the scene asks (`Wants`); and the card made
    /// while the program started (`Early`), if there is one and it fits the first surface.
    pub fn for_scene(instance: &wgpu::Instance, first: Option<&wgpu::Surface<'static>>, wants: &Wants, early: Option<Early>) -> Result<Gpu, NotYet> {
        let t_start = std::time::Instant::now();
        if let Some(card) = early.and_then(Early::take) {
            let waited = t_start.elapsed();
            match card.fits(instance, first) {
                Ok((_, alpha, non_blocking)) => {
                    let EarlyCard { adapter, made, chosen_ms, ready_ms } = card;
                    if timing_enabled() {
                        let (device_ms, shapes_ms, effects_ms, both_ms) = made.ms;
                        println!(
                            "timing · the card made while starting, ready {ready_ms:.0} ms after starting ({:.0} ms waited for here): card chosen {chosen_ms:.0} · device {device_ms:.0} · pipelines {both_ms:.0} (shapes' {shapes_ms:.0} and effects' {effects_ms:.0}, side by side)",
                            waited.as_secs_f32() * 1000.0,
                        );
                    }
                    return Ok(Self::finish(adapter, Made { alpha, non_blocking, ..made }, None, first));
                }
                Err(why) => println!("render · the card made while starting does not fit the first surface ({why}): one is made for it"),
            }
        }
        let (asked, power_preference) = asked_card();
        // Without anyone asking, the compositor's own card, if it has said which.
        let compositors = first.filter(|_| asked.is_none()).and_then(|surface| compositors_card(instance, surface));
        let primary = match compositors {
            Some(a) => Some(a),
            None => pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions { compatible_surface: first, power_preference, ..Default::default() })).ok(),
        };
        // A compositor (with no surface of its own: it hands its frames to the
        // monitors itself) has to read other programs' buffers on the card and
        // paint into its monitors' own; Vulkan does that only with
        // VK_EXT_image_drm_format_modifier, which AMD's GFX6 to GFX8 cards (an
        // RX 580) lack until Linux 7.3 and Mesa 26.3. Their OpenGL driver does
        // it through EGL, so then the compositor runs on OpenGL. Programs keep
        // Vulkan: they do not need it. `PLEAMAR_BACKEND=gl` forces it,
        // `PLEAMAR_BACKEND=vulkan` never. (prehonor's idea, pleamar-wm issue 2.)
        let backend = std::env::var("PLEAMAR_BACKEND").unwrap_or_default();
        let gl = first.is_none() && wants_gl(&backend, primary.as_ref());
        // (Its instance is kept with the device: dropped, its context went
        // with it, and the device was lost before it was made.)
        let gl_instance = gl.then(|| wgpu::Instance::new(wgpu::InstanceDescriptor { backends: wgpu::Backends::GL, ..wgpu::InstanceDescriptor::new_without_display_handle() }));
        let gl_adapter = gl_instance.as_ref().and_then(|i| pollster::block_on(i.request_adapter(&wgpu::RequestAdapterOptions { compatible_surface: None, power_preference, ..Default::default() })).ok());
        if gl && gl_adapter.is_none() {
            println!("render · OpenGL was asked for, and there is none: Vulkan");
        }
        // OpenGL first, if it is wanted; and if its device cannot be made (a
        // driver that gives an OpenGL without compute shaders, as NVIDIA's
        // does here), the card as it is, rather than nothing at all.
        let device_of = |adapter: &wgpu::Adapter| -> Result<Made, String> {
            let (device, queue, device_ms) = Self::device_on(adapter)?;
            Self::made_on(device, queue, device_ms, surface_format(adapter, first), wants)
        };
        let t_adapter = t_start.elapsed();
        let on_gl = gl_adapter.and_then(|a| match device_of(&a) {
            Ok(dq) => {
                println!("render · {}: on OpenGL, through EGL (its Vulkan driver cannot take buffers by their layout)", a.get_info().name);
                Some((a, dq))
            }
            Err(e) => {
                println!("render · {}: OpenGL could not be used ({e}): Vulkan", a.get_info().name);
                None
            }
        });
        // The card chosen first; if its driver makes no device (a broken integrated card on
        // a laptop with two), the others that can show on the surface, the frugal ones first
        // and software last; and, if no Vulkan card makes one, OpenGL.
        let mut gl_instance = gl_instance;
        let (adapter, made) = match on_gl {
            Some(x) => x,
            None => {
                let first_info = primary.as_ref().map(|a| a.get_info());
                let mut others: Vec<wgpu::Adapter> = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::PRIMARY))
                    .into_iter()
                    .filter(|a| {
                        let i = a.get_info();
                        first_info.as_ref().is_none_or(|f| f.name != i.name || f.backend != i.backend || f.device_pci_bus_id != i.device_pci_bus_id)
                            && first.is_none_or(|s| a.is_surface_supported(s))
                    })
                    .collect();
                others.sort_by_key(|a| card_rank(a.get_info().device_type));
                let mut made = None;
                for adapter in primary.into_iter().chain(others) {
                    match device_of(&adapter) {
                        Ok(dq) => {
                            made = Some((adapter, dq));
                            break;
                        }
                        Err(e) => println!("render · {} ({:?}) made no device ({e}): trying the next card", adapter.get_info().name, adapter.get_info().backend),
                    }
                }
                // No card can show on the surface: the compositor may not be ready yet (pleamar-wm
                // offers programs its card's buffers —linux-dmabuf, which NVIDIA's Vulkan needs to
                // show anything— once its own card is up, a few seconds after its socket is there).
                // OpenGL is no way out with a surface: it is another instance, and the surface is not
                // its own (wgpu panicked, «non-existent resource SurfaceId»: R6). Asked again later.
                if made.is_none() {
                    let any_card = !pollster::block_on(instance.enumerate_adapters(wgpu::Backends::PRIMARY)).is_empty();
                    match when_no_card(first.is_some(), any_card, backend == "vulkan") {
                        NoCard::Wait => return Err(NotYet(if any_card { "no card can show on this surface yet: the compositor has not offered it the card's buffers (linux-dmabuf)" } else { "no Vulkan card here to show on this surface" }.to_owned())),
                        NoCard::OpenGl | NoCard::GiveUp => {}
                    }
                }
                if made.is_none() && when_no_card(first.is_some(), true, backend == "vulkan") == NoCard::OpenGl {
                    let i = gl_instance.get_or_insert_with(|| wgpu::Instance::new(wgpu::InstanceDescriptor { backends: wgpu::Backends::GL, ..wgpu::InstanceDescriptor::new_without_display_handle() }));
                    if let Some(a) = pollster::block_on(i.request_adapter(&wgpu::RequestAdapterOptions { compatible_surface: first, power_preference, ..Default::default() })).ok() {
                        match device_of(&a) {
                            Ok(dq) => {
                                println!("render · {}: no Vulkan card made a device; on OpenGL", a.get_info().name);
                                made = Some((a, dq));
                            }
                            Err(e) => println!("render · {}: OpenGL made no device either ({e})", a.get_info().name),
                        }
                    }
                }
                made.expect("no graphics card made a device here, neither on Vulkan nor on OpenGL: install your card's Vulkan driver and the Vulkan loader (vulkan-icd-loader); `vulkaninfo --summary` says what there is")
            }
        };
        // `PLEAMAR_TIMING=1`: where the start goes —a cold one (no driver cache) is mostly shaders—.
        if timing_enabled() {
            let ms = |d: std::time::Duration| d.as_secs_f32() * 1000.0;
            let (device_ms, shapes_ms, effects_ms, both_ms) = made.ms;
            println!(
                "timing · the card ready in {:.0} ms: card chosen {:.0} · device {:.0} · pipelines {:.0} (shapes' {:.0} and effects' {:.0}, side by side)",
                ms(t_start.elapsed()),
                ms(t_adapter),
                device_ms,
                both_ms,
                shapes_ms,
                effects_ms,
            );
        }
        Ok(Self::finish(adapter, made, gl_instance, first))
    }

    /// The card, its device and pipelines made (`Made`): everything else it paints with.
    fn finish(adapter: wgpu::Adapter, made: Made, gl_instance: Option<wgpu::Instance>, first: Option<&wgpu::Surface<'static>>) -> Gpu {
        let Made { device, queue, format, alpha, non_blocking, layout: pipeline_layout, shapes, soften, lens, blur, effects_refused, shaders_refused, wants, ms: _ } = made;
        let ([pipeline, veil_cut, veil_add], late) = shapes;
        if let Some(e) = shaders_refused {
            eprintln!("shader · the scene's own shaders could not be built, and they are not painted: {e}");
        }
        if wants.blur.as_ref() == Some(&blur.plan) {
            crate::blur::set_reach(blur.plan.reach);
        }
        // The card out of memory —a texture too big for what it has free— is
        // said and lived through: what asked for it is not drawn. wgpu's own
        // answer is to panic, and a window manager's whole session went down
        // with it. Every other error still stops the program, as it did.
        //
        // And what the card could not make is left invalid: using it later —a
        // view of it, a copy into it— is a validation error of its own, and
        // that one took the session down after the card had been full (05-11:
        // `Texture with 'windows' label is invalid`). Once the card has been
        // out of memory, an error about something invalid is said too, not
        // panicked over: it is what the lack of memory left behind.
        device.on_uncaptured_error(std::sync::Arc::new(card_error));
        // The card lost (a driver that hung and was reset, a card taken out, a laptop's GPU
        // switched off): nothing made on it is any good, and the next frame would wait or
        // panic without saying why. It is said, and the process leaves the way a render that
        // panicked does (70), so whatever keeps it running (Calima's supervisor, a session)
        // starts it again on a card that works. Not when the device is only dropped at the end.
        device.set_device_lost_callback(|reason, message| {
            if reason != wgpu::DeviceLostReason::Destroyed {
                eprintln!("render · the graphics card was lost ({message}): leaving, so that it can be started again");
                crate::leave(70);
            }
        });
        let info = adapter.get_info();
        println!("render · {} ({:?}) · {:?} · {:?}", info.name, info.backend, format, alpha);

        let store = |label, floats: usize| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: (floats * 4) as u64,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        };
        let shapes_buffer = store("shapes", INITIAL_SHAPES * PER_SHAPE);
        let points_buffer = store("points", INITIAL_POINTS);
        let stops_buffer = store("stops", INITIAL_STOPS);
        let elements_buffer = store("elements", INITIAL_ELEMENTS * PER_ELEMENT);
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let backdrop_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            address_mode_u: wgpu::AddressMode::MirrorRepeat,
            address_mode_v: wgpu::AddressMode::MirrorRepeat,
            ..Default::default()
        });
        // Two atlases, as wide as ATLAS_SIZE: one in RGBA for the images and the emoji, one of a
        // byte a pixel for the letters. 2048² in RGBA is 16 MB and one byte a pixel is 4: but the
        // textures are as tall as what they hold (`fit_atlas`, `fit_glyphs`: they grow as it does,
        // never past what the workshop may give out), not as tall as it may be.
        let (atlas, atlas_view) = Self::atlas_texture(&device, ATLAS_MIN_ROWS);
        let (glyphs, glyphs_view) = Self::glyph_texture(&device, ATLAS_MIN_ROWS);
        let (windows, windows_view) = Self::windows_texture(&device, (1, 1, 1));
        // What binding 7 holds while no picture of its own is drawn.
        let (_, no_picture_view) = Self::picture_texture(&device, (1, 1));
        let scene_group = Self::build_scene_group(&device, &pipeline, &shapes_buffer, &elements_buffer, &points_buffer, &stops_buffer, &atlas_view, &glyphs_view, &sampler, &windows_view, &no_picture_view);
        let limit = device.limits().max_storage_buffer_binding_size as usize / 4;
        let no_layers_group = Self::make_layers(&device, &pipeline, format, 1, 1, 1).1;
        let erase = Self::erase_pipeline(&device, format);
        // (`PLEAMAR_NO_EFFECTS=1` does as a card that refuses the effects would: to see a scene as it paints there.)
        let effects_off = match effects_refused {
            None if std::env::var_os("PLEAMAR_NO_EFFECTS").is_some() => {
                println!("render · no blur and no glass, as PLEAMAR_NO_EFFECTS asks");
                true
            }
            None => false,
            Some(e) => {
                println!("render · {}: no blur and no glass here (the card refused them: {}); everything else is painted", adapter.get_info().name, e.lines().next().unwrap_or(""));
                true
            }
        };
        let blur_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            ..Default::default()
        });
        let can_copy = first.is_none_or(|f| f.get_capabilities(&adapter).usages.contains(wgpu::TextureUsages::COPY_DST));
        let nothing = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("no backdrop"),
            size: wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        }).create_view(&Default::default());
        let no_backdrop_group = Self::build_backdrop_group(&device, &pipeline, &nothing, &nothing, &sampler);
        #[allow(unused_mut)]
        let mut g = Gpu { _gl_instance: gl_instance, effects_off, lens, blur, blur_sampler, blur_values: crate::blur::DEFAULT_VALUES, no_backdrop_group, can_copy, own_frames: Default::default(), adapter, device, queue, format, alpha, non_blocking, pipeline, late, veil: [veil_cut, veil_add], erase, soften, pipeline_layout, user_code: wants.code.clone(), lens_image: Default::default(), built_for_image: wants.picture, built_for_glass: wants.glass, lens_epoch: 0, shapes_buffer, elements_buffer, points_buffer, stops_buffer, atlas, atlas_view, glyphs, glyphs_view, windows, windows_view, windows_dims: (1, 1, 1), #[cfg(target_os = "linux")] dmabufs: Default::default(), #[cfg(target_os = "linux")] copies: Default::default(), #[cfg(target_os = "linux")] yuv: None, #[cfg(target_os = "linux")] thumbs: Default::default(), #[cfg(target_os = "linux")] fit: None, #[cfg(target_os = "linux")] hash: None, #[cfg(target_os = "linux")] summer: None, last_submission: Default::default(), render_modifiers: Vec::new(), sampler, backdrop_sampler, capacity: (INITIAL_SHAPES * PER_SHAPE, INITIAL_ELEMENTS * PER_ELEMENT, INITIAL_POINTS, INITIAL_STOPS), limit, limit_warned: false, store_new: [true; 4], low: Default::default(), scene_group, no_layers_group, no_picture_view, pictures: Default::default(), stream_planes: Default::default(), stream_yuv: None, pixel: Default::default(), scene_epoch: 0, picture_versions: Default::default() };
        #[cfg(target_os = "linux")]
        if first.is_none() {
            g.render_modifiers = g.bgra_modifiers(ash::vk::FormatFeatureFlags::COLOR_ATTACHMENT);
        }
        g
    }

    /// A card's device, if it can paint what pleamar paints, and how long it took to make (ms).
    fn device_on(adapter: &wgpu::Adapter) -> Result<(wgpu::Device, wgpu::Queue, f32), String> {
        can_paint(adapter)?;
        let required_limits = limits_for(adapter);
        let t_device = std::time::Instant::now();
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            // By default, wgpu reserves blocks of 128 MB on the card and 64 in
            // system memory, thinking of a game. A whole scene fits in less
            // than 20: with blocks of 8, what is reserved is what is used.
            // Asking for memory is rare here —growing a store, a layer—, so
            // what is lost in speed is not noticed.
            // Blocks of 4 (the least there is), all the same: `MemoryUsage`'s
            // grow from 8 to 64, and a block is given back to the driver only
            // when nothing is left in it, so a layer freed (#147) stayed in the
            // process's memory, and a texture of 4 or more has a block of its own.
            memory_hints: wgpu::MemoryHints::Manual { suballocated_device_memory_block_size: (4 << 20)..(4 << 20) },
            // To read a program's frames straight from its memory on the
            // card (the scene's `windows`), where the card can.
            // Video frames as decoders hand them over (NV12), if the card reads them.
            required_features: adapter.features() & (wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF | wgpu::Features::TEXTURE_FORMAT_NV12),
            required_limits,
            ..Default::default()
        }))
        .map_err(|e| e.to_string())?;
        Ok((device, queue, t_device.elapsed().as_secs_f32() * 1000.0))
    }

    /// Every pipeline of pleamar's own on a device, painting in that format, for what the scene wants (`Made`).
    fn made_on(device: wgpu::Device, queue: wgpu::Queue, device_ms: f32, (format, alpha, non_blocking): (wgpu::TextureFormat, wgpu::CompositeAlphaMode, Option<wgpu::PresentMode>), wants: &Wants) -> Result<Made, String> {
        // (The layout is written out, not taken from the shader: that way a
        // scene that brings its own shaders gets a new pipeline with the same
        // layout, and every bind group already made keeps being valid for it.)
        let layout = Self::pipeline_layout(&device);
        // The shapes' pipelines and the effects' are built side by side: each is
        // the driver compiling a shader, a few hundred milliseconds when it has
        // not seen it before, and one does not wait for the other.
        let t_both = std::time::Instant::now();
        let (shapes, (soften, lens, blur, effects_refused, effects_ms), shapes_ms) = std::thread::scope(|s| {
            let effects = on_a_thread(s, || {
                let t = std::time::Instant::now();
                // The effects —a group's blur, the glass and its frosting— are made inside a scope of
                // their own: a card that refuses one (an old OpenGL, a format it cannot paint into) gets
                // the scene without them, said once, instead of a render that falls on its first frame.
                let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
                let soften = crate::soften::Soften::new(&device, format);
                let lens = crate::lens::Pipelines::new(&device);
                // The scene's blur, if it has one; one the card refuses leaves the default, which
                // `set_blur` tries again and says, as when it was built after.
                let scenes = wants.blur.clone().and_then(|plan| crate::blur::Built::new(&device, plan, 2).ok());
                let (blur, blur_refused) = match scenes {
                    Some(b) => (b, None),
                    None => crate::blur::Built::made(&device, crate::blur::default_plan(), 1),
                };
                let refused = pollster::block_on(scope.pop()).map(|e| e.to_string()).or(blur_refused);
                (soften, lens, blur, refused, t.elapsed().as_secs_f32() * 1000.0)
            });
            let t = std::time::Instant::now();
            // With the scene's own shaders; if the driver refuses those, pleamar's alone, as
            // `set_shaders` does: only a card that refuses pleamar's own is no good.
            let base = crate::shaders::generate(&[]);
            let shapes = match Self::build_pipeline(&device, &layout, format, &wants.code, wants.picture, wants.glass) {
                Err(e) if wants.code != base => (Self::build_pipeline(&device, &layout, format, &base, wants.picture, wants.glass), Some(e)),
                built => (built, None),
            };
            let shapes_ms = t.elapsed().as_secs_f32() * 1000.0;
            (shapes, effects.join().expect("building the effects' pipelines"), shapes_ms)
        });
        let (shapes, shaders_refused) = shapes;
        let shapes = shapes.map_err(|e| format!("it cannot build pleamar's shader: {}", last_line(&e)))?;
        let both_ms = t_both.elapsed().as_secs_f32() * 1000.0;
        Ok(Made { device, queue, format, alpha, non_blocking, layout, shapes, soften, lens, blur, effects_refused, shaders_refused, wants: wants.clone(), ms: (device_ms, shapes_ms, effects_ms, both_ms) })
    }

    /// The four groups the shapes shader reads, written out. See `shape.wgsl`.
    fn pipeline_layout(d: &wgpu::Device) -> wgpu::PipelineLayout {
        let both = wgpu::ShaderStages::VERTEX_FRAGMENT;
        let storage = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: both,
            ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Storage { read_only: true }, has_dynamic_offset: false, min_binding_size: None },
            count: None,
        };
        let texture = |binding, view_dimension| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: both,
            ty: wgpu::BindingType::Texture { sample_type: wgpu::TextureSampleType::Float { filterable: true }, view_dimension, multisampled: false },
            count: None,
        };
        let sampler = |binding| wgpu::BindGroupLayoutEntry { binding, visibility: both, ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering), count: None };
        let group = |label, entries: &[wgpu::BindGroupLayoutEntry]| d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor { label: Some(label), entries });
        let scene = group("scene", &[storage(0), storage(1), texture(2, wgpu::TextureViewDimension::D2), sampler(3), storage(4), storage(5), texture(6, wgpu::TextureViewDimension::D2Array), texture(7, wgpu::TextureViewDimension::D2), texture(8, wgpu::TextureViewDimension::D2)]);
        let layers = group("layers", &[texture(0, wgpu::TextureViewDimension::D2Array)]);
        let uniforms = group("surface", &[wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: both,
            ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
            count: None,
        }]);
        let backdrop = group("backdrop", &[texture(0, wgpu::TextureViewDimension::D2), texture(1, wgpu::TextureViewDimension::D2), sampler(2)]);
        d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: Some("elements"), bind_group_layouts: &[Some(&scene), Some(&layers), Some(&uniforms), Some(&backdrop)], immediate_size: 0 })
    }

    fn erase_pipeline(d: &wgpu::Device, format: wgpu::TextureFormat) -> wgpu::RenderPipeline {
        const SOURCE: &str = "
@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0);
}
@fragment fn fs() -> @location(0) vec4<f32> { return vec4<f32>(0.0); }
";
        let module = d.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("erase"), source: wgpu::ShaderSource::Wgsl(SOURCE.into()) });
        d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("erase"),
            layout: None,
            vertex: wgpu::VertexState { module: &module, entry_point: Some("vs"), compilation_options: Default::default(), buffers: &[] },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState { format, blend: None, write_mask: wgpu::ColorWrites::ALL })],
            }),
            multiview_mask: None,
            cache: None,
        })
    }

    /// pleamar's shader with the scene's own ones added. An error comes back as
    /// text instead of bringing the program down: they were checked when the
    /// scene was read, but a driver can still say no.
    fn build_pipeline(d: &wgpu::Device, layout: &wgpu::PipelineLayout, format: wgpu::TextureFormat, extra: &str, picture: bool, glass: bool) -> Result<([wgpu::RenderPipeline; 3], Late), String> {
        // With a picture for a backdrop (`lens = image`) the glass is all bent picture: the
        // 12 % that lets what is really behind through is cancelled by subtracting the backdrop, which is
        // only right when the backdrop is what is behind.
        let mut shape = include_str!("shape.wgsl").to_string();
        if picture {
            shape = shape.replace("const LENS_ALPHA: f32 = 0.88;", "const LENS_ALPHA: f32 = 1.0;");
        }
        let without = shape.replace("const ANY_GLASS: bool = true;", "const ANY_GLASS: bool = false;");
        let plain = glass.then(|| format!("{without}{extra}"));
        let module = shape_module(d, format!("{}{extra}", if glass { shape } else { without }))?;
        // Each pipeline is the driver compiling the whole shader again for that stage and
        // blend: a couple of hundred milliseconds each when it has not seen it before (a cold
        // start, or a new pleamar); six one after the other were most of a cold start's 2 s.
        // What the first frame draws with —the elements and a glass's veil— is compiled side
        // by side, the first on this thread; the rest on its own while that frame is painted.
        let over = wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING;
        let module = &module;
        let (elements, cut, add) = std::thread::scope(|s| {
            let cut = on_a_thread(s, move || shape_pipeline(d, layout, module, format, "veil: cut", "vs", "fs_veil_cut", VEIL[0]));
            let add = on_a_thread(s, move || shape_pipeline(d, layout, module, format, "veil: add", "vs", "fs_veil_add", VEIL[1]));
            let elements = shape_pipeline(d, layout, module, format, "elements", "vs", "fs", over);
            let joined = |h: std::thread::ScopedJoinHandle<'_, Result<wgpu::RenderPipeline, String>>| h.join().unwrap_or_else(|_| Err("building a pipeline panicked".into()));
            (elements, joined(cut), joined(add))
        });
        let eager = [elements?, cut?, add?];
        Ok((eager, Late::build(d, layout, module, format, plain)))
    }

    /// The blur in use.
    pub fn blur(&self) -> &crate::blur::Built {
        &self.blur
    }

    /// The scene's blur, or the default without one: rebuilt only if it changed.
    /// If the driver refuses it, the one in use stays, which is said once.
    pub fn set_blur(&mut self, plan: Option<&crate::blur::Plan>) {
        let plan = plan.cloned().unwrap_or_else(crate::blur::default_plan);
        if plan == self.blur.plan {
            return;
        }
        match crate::blur::Built::new(&self.device, plan, self.blur.generation + 1) {
            Ok(b) => {
                crate::blur::set_reach(b.plan.reach);
                self.blur = b;
            }
            Err(e) => eprintln!("blur · the scene's blur could not be built, and the one in use stays: {e}"),
        }
    }

    /// The scene's own shaders, and whether it has glass (`Wants`): the pipeline is only remade
    /// if they changed, or the picture its lenses bend (`set_lens_image`).
    /// If the driver refuses them, pleamar's own goes on and the scene's shaders
    /// paint nothing, which is said once.
    pub fn set_shaders(&mut self, wants: &Wants) {
        let picture = self.lens_image.borrow().is_some();
        if wants.code == self.user_code && picture == self.built_for_image && wants.glass == self.built_for_glass {
            return;
        }
        self.built_for_image = picture;
        self.built_for_glass = wants.glass;
        match Self::build_pipeline(&self.device, &self.pipeline_layout, self.format, &wants.code, picture, wants.glass) {
            Ok(([p, vc, va], late)) => (self.pipeline, self.late, self.veil) = (p, late, [vc, va]),
            Err(e) => {
                eprintln!("shader · the scene's own shaders could not be built, and they are not painted: {e}");
                if let Ok(([p, vc, va], late)) = Self::build_pipeline(&self.device, &self.pipeline_layout, self.format, &crate::shaders::generate(&[]), picture, wants.glass) {
                    (self.pipeline, self.late, self.veil) = (p, late, [vc, va]);
                }
            }
        }
        self.user_code = wants.code.clone();
    }

    /// The picture the scene's lenses bend (`lens = image "file"`), or none: they capture.
    /// Call it before `set_shaders`, which remakes the pipeline if this changed.
    pub fn set_lens_image(&mut self, path: Option<&std::path::Path>) {
        let image = self.lens_image.get_mut();
        if image.as_ref().map(|s| s.path()) == path {
            return;
        }
        self.lens_epoch = image.as_ref().map_or(self.lens_epoch, |s| s.version());
        *image = path.map(|p| crate::lens::FixedSource::new(p.to_path_buf(), self.lens_epoch));
    }

    fn build_backdrop_group(d: &wgpu::Device, pipeline: &wgpu::RenderPipeline, sharp: &wgpu::TextureView, blurred: &wgpu::TextureView, sampler: &wgpu::Sampler) -> wgpu::BindGroup {
        d.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("backdrop"),
            layout: &pipeline.get_bind_group_layout(3),
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(sharp) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(blurred) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(sampler) },
            ],
        })
    }

    /// What the shapes shader of a sheet with a lens reads.
    pub fn backdrop_group(&self, sharp: &wgpu::TextureView, blurred: &wgpu::TextureView) -> wgpu::BindGroup {
        Self::build_backdrop_group(&self.device, &self.pipeline, sharp, blurred, &self.backdrop_sampler)
    }

    /// A capture of what is behind a sheet arrives. `true` if it has to be painted again.
    pub fn receive_backdrop(&self, l: &mut Sheet, d: crate::platform::Backdrop) -> bool {
        let (scale, bounds) = (l.scale, l.asked_box);
        match &mut l.lens {
            Some(lens) => lens.receive(self, d, scale, bounds),
            None => false,
        }
    }

    /// Uploads to the atlas whatever the workshop has painted since last time.
    /// Whether it presents via mailbox and the render sets the pace with its clock.
    ///
    /// With queue vsync (`Fifo`) asking for the next image waits for the
    /// compositor to release one, and here —Hyprland with NVIDIA— sometimes it
    /// does not release it: four frames after waking up from a long rest, 300
    /// ms stuck in `vkAcquireNextImage` in the middle of an animation. With
    /// mailbox nobody is ever waited for; what is lost is being locked to the
    /// refresh, and that is recovered by setting the pace with absolute
    /// deadlines at the monitor's period.
    /// `PLEAMAR_FIFO=1` goes back to the old way, to compare.
    /// Which card, with which driver, and how frames reach the screen: for a report.
    /// What it keeps of the programs' windows, for the timing lines: a number
    /// that only grows over a long session is a leak.
    pub fn kept(&self) -> String {
        let (w, h, n) = self.windows_dims;
        #[cfg(target_os = "linux")]
        let buffers = self.dmabufs.len();
        #[cfg(not(target_os = "linux"))]
        let buffers = 0;
        format!("{buffers} programs' buffers on the card · windows' texture {w}×{h}×{n}")
    }

    /// What the card holds for this process, as wgpu's allocator counts it (`PLEAMAR_MEMORY`):
    /// in use and reserved, and the names that take most. Vulkan and DirectX 12 have it;
    /// the driver's own (the swapchain, the pipelines) is not in it.
    pub fn card_memory(&self) -> Option<String> {
        let r = self.device.generate_allocator_report()?;
        let mb = |b: u64| b as f64 / (1024.0 * 1024.0);
        let mut by: std::collections::BTreeMap<&str, (usize, u64)> = Default::default();
        for a in &r.allocations {
            let e = by.entry(a.name.as_str()).or_default();
            e.0 += 1;
            e.1 += a.size;
        }
        let mut top: Vec<_> = by.into_iter().collect();
        top.sort_by_key(|(_, (_, bytes))| std::cmp::Reverse(*bytes));
        let top: Vec<String> = top.iter().take(6).map(|(name, (n, bytes))| format!("{n} × {} {:.1} MB", if name.is_empty() { "unnamed" } else { name }, mb(*bytes))).collect();
        Some(format!("card {:.1} MB in use ({:.1} MB reserved): {}", mb(r.total_allocated_bytes), mb(r.total_reserved_bytes), top.join(" · ")))
    }

    pub fn describe(&self) -> String {
        let i = self.adapter.get_info();
        let kind = match i.device_type {
            wgpu::DeviceType::DiscreteGpu => "discrete",
            wgpu::DeviceType::IntegratedGpu => "integrated",
            wgpu::DeviceType::VirtualGpu => "virtual",
            // llvmpipe, lavapipe: no card at all, the CPU paints.
            wgpu::DeviceType::Cpu => "SOFTWARE (the CPU paints: no GPU driver in use)",
            wgpu::DeviceType::Other => "other",
        };
        let present = if self.uses_mailbox() { "mailbox" } else { "fifo" };
        format!("{} · {:?} · {kind} · driver {} {} · {present}", i.name, i.backend, i.driver, i.driver_info)
    }

    /// Whether handing it a frame waits for the compositor to have shown the
    /// last one: a swapchain presented with vsync (FIFO), which the driver
    /// holds until then —for good, if the compositor never answers—.
    pub fn blocks_on_screen(&self, l: &Sheet) -> bool {
        matches!(l.target, Target::Surface(_)) && ((l.drives_pace && !self.uses_mailbox()) || self.non_blocking.is_none())
    }

    pub fn uses_mailbox(&self) -> bool {
        (self.non_blocking == Some(wgpu::PresentMode::Mailbox) || self.own_frames.get()) && std::env::var_os("PLEAMAR_FIFO").is_none()
    }

    /// What was written and then not painted, to the card all the same: a write
    /// is kept in memory until something is submitted, and this submits nothing else.
    pub fn flush(&self) {
        self.queue.submit(None::<wgpu::CommandBuffer>);
    }

    fn atlas_texture(device: &wgpu::Device, height: u32) -> (wgpu::Texture, wgpu::TextureView) {
        let atlas = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("atlas"),
            size: wgpu::Extent3d { width: ATLAS_SIZE, height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            // Painted in too: a live window copied on the card is made small into it.
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let view = atlas.create_view(&Default::default());
        (atlas, view)
    }

    /// The letters' atlas: one byte a pixel.
    fn glyph_texture(device: &wgpu::Device, height: u32) -> (wgpu::Texture, wgpu::TextureView) {
        let atlas = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("letters"),
            size: wgpu::Extent3d { width: ATLAS_SIZE, height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = atlas.create_view(&Default::default());
        (atlas, view)
    }

    /// The tallest atlas this card allows.
    pub fn atlas_most(&self) -> u32 {
        self.device.limits().max_texture_dimension_2d.min(ATLAS_MOST)
    }

    /// The atlas as tall as the workshop paints it, with what it already had:
    /// the pieces keep their place, and their `uv` is in pixels.
    pub fn fit_atlas(&mut self, rows: u32) {
        let have = self.atlas.height();
        let Some(height) = Self::refit(have, rows, self.atlas_most(), &mut self.low[0]) else { return };
        let (atlas, view) = Self::atlas_texture(&self.device, height);
        let mut enc = self.device.create_command_encoder(&Default::default());
        enc.copy_texture_to_texture(self.atlas.as_image_copy(), atlas.as_image_copy(), wgpu::Extent3d { width: ATLAS_SIZE, height: have.min(height), depth_or_array_layers: 1 });
        self.queue.submit([enc.finish()]);
        self.atlas = atlas;
        self.atlas_view = view;
        self.rebind();
        println!("render · the atlas is now {ATLAS_SIZE}×{height}");
    }

    /// How tall an atlas of `have` rows is to be made, if it is: taller as soon as it does not hold
    /// what is used; shorter —twice what is used, so that it does not come and go— once made again
    /// with far less in it (`Low`).
    fn refit(have: u32, rows: u32, most: u32, low: &mut Low) -> Option<u32> {
        let height = Self::atlas_rows(rows, most);
        if height > have {
            *low = Low::default();
            return Some(height);
        }
        low.lasts(height as usize, have as usize, ATLAS_MIN_ROWS as usize).then_some(height * 2)
    }

    /// How tall a texture of the atlases is to be to hold that many rows: a power of two, so it
    /// is made again only a few times in all, and no taller than the card allows.
    fn atlas_rows(rows: u32, most: u32) -> u32 {
        rows.max(ATLAS_MIN_ROWS).next_power_of_two().min(most.max(ATLAS_MIN_ROWS))
    }

    /// The letters' atlas as tall as the workshop has filled it, with what it already had.
    pub fn fit_glyphs(&mut self, rows: u32) {
        let have = self.glyphs.height();
        let Some(height) = Self::refit(have, rows, self.atlas_most(), &mut self.low[1]) else { return };
        let (glyphs, view) = Self::glyph_texture(&self.device, height);
        let mut enc = self.device.create_command_encoder(&Default::default());
        enc.copy_texture_to_texture(self.glyphs.as_image_copy(), glyphs.as_image_copy(), wgpu::Extent3d { width: ATLAS_SIZE, height: have.min(height), depth_or_array_layers: 1 });
        self.queue.submit([enc.finish()]);
        self.glyphs = glyphs;
        self.glyphs_view = view;
        self.rebind();
        println!("render · the letters' atlas is now {ATLAS_SIZE}×{height}");
    }

    /// The letters painted since last time, a byte a pixel.
    pub fn upload_glyphs(&self, pending: &mut Vec<(AtlasSlot, Vec<u8>)>) {
        for (h, coverage) in pending.drain(..) {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo { texture: &self.glyphs, mip_level: 0, origin: wgpu::Origin3d { x: h.x, y: h.y, z: 0 }, aspect: wgpu::TextureAspect::All },
                &coverage,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(h.width), rows_per_image: None },
                wgpu::Extent3d { width: h.width, height: h.height, depth_or_array_layers: 1 },
            );
        }
    }

    pub fn upload_atlas(&self, pending_upload: &mut Vec<(AtlasSlot, Vec<u8>)>) {
        for (h, rgba) in pending_upload.drain(..) {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo { texture: &self.atlas, mip_level: 0, origin: wgpu::Origin3d { x: h.x, y: h.y, z: 0 }, aspect: wgpu::TextureAspect::All },
                &rgba,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(4 * h.width), rows_per_image: None },
                wgpu::Extent3d { width: h.width, height: h.height, depth_or_array_layers: 1 },
            );
        }
    }

    /// The layers where groups with opacity are painted separately. While
    /// painting ON one, they cannot be read from, and meanwhile a dummy one is
    /// bound. Each layer is as big as the whole surface: only those needed are requested.
    fn make_layers(device: &wgpu::Device, pipeline: &wgpu::RenderPipeline, format: wgpu::TextureFormat, width: u32, height: u32, n: u32) -> (Vec<wgpu::TextureView>, wgpu::BindGroup) {
        let t = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("layers"),
            size: wgpu::Extent3d { width: width.max(1), height: height.max(1), depth_or_array_layers: n.max(1) },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let all = t.create_view(&wgpu::TextureViewDescriptor { dimension: Some(wgpu::TextureViewDimension::D2Array), ..Default::default() });
        let each = (0..n.max(1))
            .map(|k| {
                t.create_view(&wgpu::TextureViewDescriptor {
                    dimension: Some(wgpu::TextureViewDimension::D2),
                    base_array_layer: k,
                    array_layer_count: Some(1),
                    ..Default::default()
                })
            })
            .collect();
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &pipeline.get_bind_group_layout(1),
            entries: &[wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&all) }],
        });
        (each, group)
    }

    pub fn sheet(&self, n: NewSheet, size: (f32, f32)) -> Sheet {
        let uniforms_for = |label| {
            let uniforms = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: (N_UNIFORMS * 4) as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &self.pipeline.get_bind_group_layout(2),
                entries: &[wgpu::BindGroupEntry { binding: 0, resource: uniforms.as_entire_binding() }],
            });
            (uniforms, group)
        };
        let (uniforms, uniform_group) = uniforms_for("uniforms");
        let (layer_views, layer_group) = Self::make_layers(&self.device, &self.pipeline, self.format, 1, 1, 1);
        let mut l = Sheet {
            id: n.id, frame_no: 0, painted_as: Vec::new(), damage_log: Default::default(), known_as: (0, (0, 0)), kept: None, kept_used: crate::clock::now(), name: n.name, mhz: n.mhz, scale: n.scale, own_scale: n.scale, own_size: n.view.size, zoom: 1.0, drives_pace: true, open: true, unseen: false, missed: 0, cleared: false, empty_since: None, resting: false, view: n.view,
            target: n.target, spare: None, window: n.window, px: (0, 0), uniforms, uniform_group, layer_views, layer_group, soft: Default::default(), layers: 0, layers_used: crate::clock::now(), layer_px: (1, 1), layer_at: (0, 0), layer_uniforms: uniforms_for("uniforms of the layers"), blur_rects: Vec::new(), lens: None, own: None, own_used: crate::clock::now(), wants_lens: false, capture: BackdropCapture::Idle, glass_box: None, glass_rects: Vec::new(), glass_src: Vec::new(), asked_box: [0; 4], capture_asked: std::time::Instant::now(), rate_last: None, capture_taken: long_ago(), capture_owed: false, capture_forced: false, captures_lost: 0, glass_grew: false, watch_replaced: false, owed_damage: Vec::new(), painted_now: false, painted: None, input_region: vec![[-1, -1, -1, -1]], presented: false, keyboard_mode: None,
        };
        // Frames of our own where the platform makes them, so the compositor
        // is told which piece of each changed: a swapchain's are handed over
        // whole, and a bar the size of the screen made it compose and blur all
        // of it for one button lit (#46). They are painted as the scene's
        // pipelines paint, BGRA with premultiplied alpha; `PLEAMAR_SWAPCHAIN=1`
        // keeps the swapchain, to compare.
        //
        // On Intel cards they are not used unless `PLEAMAR_OWN_FRAMES=1`: there
        // what pleamar painted came out under a grid of dots (a Kaby Lake HD 620
        // and a UHD 600, #132) while the swapchain shows it right, and nobody
        // with one of those cards has yet found which layout the compositor
        // misreads. The log says which one was chosen, for whoever looks into it.
        let intel = self.adapter.get_info().vendor == 0x8086;
        let ours = self.format == wgpu::TextureFormat::Bgra8Unorm
            && self.alpha == wgpu::CompositeAlphaMode::PreMultiplied
            && std::env::var_os("PLEAMAR_SWAPCHAIN").is_none()
            && (!intel || std::env::var_os("PLEAMAR_OWN_FRAMES").is_some());
        if intel && !ours && std::env::var_os("PLEAMAR_SWAPCHAIN").is_none() && !INTEL_SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
            println!("render · an Intel card: the system's swapchain, not frames of our own (they came out dotted there, #132); PLEAMAR_OWN_FRAMES=1 tries them, and PLEAMAR_OWN_FRAMES_LINEAR=1 with them in the plain layout");
        }
        if ours
            && matches!(l.target, Target::Surface(_))
            && let Some(frames) = l.window.own_frames()
        {
            if let Target::Surface(s) = std::mem::replace(&mut l.target, Target::Frames(frames)) {
                l.spare = Some(s);
            }
            self.own_frames.set(true);
        }
        self.reconfigure(&mut l, size);
        l
    }

    /// When the scale, the size or the role in the pacing changes.
    pub fn reconfigure(&self, l: &mut Sheet, _size: (f32, f32)) {
        let size = l.view.size;
        let px = ((size.0 * l.scale).round().max(1.0) as u32, (size.1 * l.scale).round().max(1.0) as u32);
        self.configure_surface(l, px);
        l.painted = None;
        if px != l.px {
            l.px = px;
            // A canvas of another size is no longer valid: another is made when needed.
            l.lens = None;
            l.kept = None;
            // Whatever there were no longer match the surface: they are requested again when needed.
            self.release_layers(l);
        }
    }

    fn release_layers(&self, l: &mut Sheet) {
        (l.layer_views, l.layer_group) = Self::make_layers(&self.device, &self.pipeline, self.format, 1, 1, 1);
        l.layers = 0;
        l.layer_px = (1, 1);
        l.layers_used = crate::clock::now();
    }

    /// Gives back what a sheet holds for a while and has gone unused for long
    /// enough, without painting: a scene at rest paints nothing, and counting
    /// painted frames it would keep them for ever (#147).
    pub fn release_idle(&self, l: &mut Sheet) -> bool {
        let now = crate::clock::now();
        let mut gave = false;
        if l.layers > 0 && now.saturating_duration_since(l.layers_used) >= IDLE_LAYER_FOR {
            self.release_layers(l);
            gave = true;
        }
        if l.own.is_some() && now.saturating_duration_since(l.own_used) >= IDLE_OWN_FOR {
            l.own = None;
            gave = true;
        }
        if l.kept.is_some() && now.saturating_duration_since(l.kept_used) >= IDLE_KEPT_FOR {
            l.kept = None;
            gave = true;
        }
        gave |= crate::soften::Soften::release_idle(&l.soft);
        // The card only frees what was dropped when the device is polled, and a
        // scene at rest submits nothing that would do it.
        if gave {
            let _ = self.device.poll(wgpu::PollType::Poll);
        }
        gave
    }

    /// The card frees what was dropped when it is polled, and a scene at rest submits nothing that would.
    pub fn free_dropped(&self) {
        let _ = self.device.poll(wgpu::PollType::Poll);
    }

    /// When `release_idle` will have something to give back, if the sheet holds anything for a while.
    pub fn idle_deadline(l: &Sheet) -> Option<std::time::Instant> {
        [
            (l.layers > 0).then(|| l.layers_used + IDLE_LAYER_FOR),
            l.own.is_some().then(|| l.own_used + IDLE_OWN_FOR),
            l.kept.is_some().then(|| l.kept_used + IDLE_KEPT_FOR),
            crate::soften::Soften::idle_deadline(&l.soft),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// That there are at least `n` layers where `need` fits —the box of the surface, in real pixels,
    /// that the groups paint and are read from (`layers_box`)—; and if it has
    /// gone a while without needing any, give them back. A group that fades
    /// when a panel opens asks for them for a moment, not forever.
    fn ensure_layers(&self, l: &mut Sheet, n: u32, need: [u32; 4]) {
        if n > 0 {
            // In steps, so one that grows or moves a little makes nothing again. It starts at a
            // multiple of the biggest halving of a blur (`soften`), which then halves the same pixels.
            const STEP: u32 = 64;
            l.layer_at = (need[0] / STEP * STEP, need[1] / STEP * STEP);
            let need = (need[2].saturating_sub(l.layer_at.0), need[3].saturating_sub(l.layer_at.1));
            let want = crate::lens::own_size(need, l.px);
            let area = |px: (u32, u32)| px.0 as u64 * px.1 as u64;
            let wasteful = area(l.layer_px) > 4 * area(want);
            let short = l.layer_px.0 < want.0 || l.layer_px.1 < want.1;
            if n > l.layers || short || wasteful {
                // Grown once, it may be on its way to more: a quarter more than asked.
                let more = if short && l.layers > 0 { crate::lens::own_size((need.0 + need.0 / 4, need.1 + need.1 / 4), l.px) } else { want };
                let n = n.max(l.layers);
                let px = if wasteful { more } else { (more.0.max(l.layer_px.0), more.1.max(l.layer_px.1)) };
                (l.layer_views, l.layer_group) = Self::make_layers(&self.device, &self.pipeline, self.format, px.0, px.1, n);
                (l.layers, l.layer_px) = (n, px);
            }
        }
        if n == 0 && l.layers > 0 {
            if crate::clock::since(l.layers_used) > IDLE_LAYER_FOR {
                self.release_layers(l);
            }
        } else {
            l.layers_used = crate::clock::now();
        }
    }

    fn configure_surface(&self, l: &mut Sheet, px: (u32, u32)) {
        let _ = &self.adapter;
        let surface = match &mut l.target {
            Target::Surface(s) => s,
            Target::Frames(frames) => return frames.resize(px),
        };
        surface.configure(
            &self.device,
            &wgpu::SurfaceConfiguration {
                // With COPY_DST the lens canvas can be copied onto it.
                usage: if self.can_copy { wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_DST } else { wgpu::TextureUsages::RENDER_ATTACHMENT },
                format: self.format,
                view_formats: vec![],
                alpha_mode: self.alpha,
                width: px.0,
                height: px.1,
                desired_maximum_frame_latency: 1,
                // Only one sheet waits for its screen. If they all waited, two
                // monitors at different rates would hold each other back.
                // With mailbox, none waits for the screen: the render sets the
                // pace (see `uses_mailbox`). Without it, the one that sets the pace waits with vsync.
                present_mode: if l.drives_pace && !self.uses_mailbox() { wgpu::PresentMode::Fifo } else { self.non_blocking.unwrap_or(wgpu::PresentMode::Fifo) },
                color_space: wgpu::SurfaceColorSpace::Auto,
            },
        );
    }

    fn windows_texture(device: &wgpu::Device, dims: (u32, u32, u32)) -> (wgpu::Texture, wgpu::TextureView) {
        let t = Self::windows_texture_only(device, dims);
        let v = Self::windows_view_of(&t);
        (t, v)
    }

    fn windows_view_of(t: &wgpu::Texture) -> wgpu::TextureView {
        t.create_view(&wgpu::TextureViewDescriptor { dimension: Some(wgpu::TextureViewDimension::D2Array), ..Default::default() })
    }

    fn windows_texture_only(device: &wgpu::Device, (w, h, n): (u32, u32, u32)) -> wgpu::Texture {
        // (Its size is checked by whoever grows it: `window_room`.)
        device.create_texture(&wgpu::TextureDescriptor {
            label: Some("windows"),
            size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: n },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            // As the programs hand them over: BGRA, premultiplied.
            format: wgpu::TextureFormat::Bgra8Unorm,
            // Painted into as well: video, made RGB there. And read back: a window shared.
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        })
    }

    /// Room in the windows' texture for a piece of that size in that layer. If
    /// it does not fit —a bigger window, more of them— the texture grows, and
    /// what the others had is lost: returns true, and the render uploads them again.
    fn window_room(&mut self, layer: u32, (w, h): (u32, u32)) -> bool {
        let max = self.device.limits().max_texture_dimension_2d;
        let (w, h) = (w.min(max), h.min(max));
        let (dw, dh, dn) = self.windows_dims;
        if w <= dw && h <= dh && layer < dn {
            return false;
        }
        // Grown with room to spare, so that a window being stretched does not remake it every frame.
        let grow = |have: u32, want: u32| if want > have { want.div_ceil(256) * 256 } else { have }.min(max);
        let mut dims = (grow(dw.max(1), w), grow(dh.max(1), h), (layer + 1).max(dn));
        // Every layer is as big as the biggest window, so one huge buffer is
        // that, times every layer: a window sent from a phone's monitor to a
        // desk's, its first frame still at the phone's scale of 2.65, asked
        // for gigabytes, the card said no, and the session went down. Past
        // the budget the layers grow less: that window is cut for a frame or
        // two, until it draws at its new size, and nothing else happens.
        let bytes = |d: (u32, u32, u32)| d.0 as u64 * d.1 as u64 * d.2 as u64 * 4;
        if bytes(dims) > windows_budget() {
            let k = (windows_budget() as f64 / bytes(dims) as f64).sqrt();
            let fit = |side: u32, had: u32| ((side as f64 * k) as u32 / 256 * 256).max(had).max(256).min(side);
            dims = (fit(dims.0, dw), fit(dims.1, dh), dims.2);
            // Already as big as it may be: it stays, and the picture is cut.
            if dims == self.windows_dims {
                return false;
            }
        }
        // And if the card cannot make it all the same, the texture there was stays.
        // Its view is made only once the texture is there: a view of one the
        // card said no to is a validation error, and that one is not caught here.
        let scope = self.device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let t = Self::windows_texture_only(&self.device, dims);
        if let Some(e) = pollster::block_on(scope.pop()) {
            eprintln!("render · the windows' texture cannot grow to {}×{}×{} ({} MB): {e}; it stays {dw}×{dh}×{dn}", dims.0, dims.1, dims.2, bytes(dims) >> 20);
            return false;
        }
        let v = Self::windows_view_of(&t);
        eprintln!("render · the windows' texture grows to {}×{}×{} ({} MB) for a picture of {w}×{h}", dims.0, dims.1, dims.2, bytes(dims) >> 20);
        self.windows = t;
        self.windows_view = v;
        self.windows_dims = dims;
        self.rebind();
        true
    }

    /// A window's picture, back from the card: its pieces (layer, where in the
    /// picture, in pixels, the part of its layer it shows (x, y, w, h), the
    /// pixels it takes in the picture, and whether it is opaque —XRGB, whose
    /// fourth byte means nothing—), put together over transparent in a
    /// picture of that size. A piece drawn at another density than the
    /// picture's (a browser's page at the monitor's fractional scale under a
    /// window drawn at 2) is stretched to its place, as the screen shows it.
    /// BGRA, premultiplied.
    pub fn read_window(&self, pieces: &[(u32, (i32, i32), [u32; 4], (u32, u32), bool)], size: (u32, u32)) -> Option<Vec<u8>> {
        let (w, h) = size;
        if w == 0 || h == 0 {
            return None;
        }
        let (dw, dh, dn) = self.windows_dims;
        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("a window, read") });
        let mut reads = Vec::new();
        for (layer, at, [sx, sy, sw, sh], to, opaque) in pieces {
            let (sx, sy) = ((*sx).min(dw), (*sy).min(dh));
            let (pw, ph) = ((*sw).min(dw - sx), (*sh).min(dh - sy));
            if pw == 0 || ph == 0 || to.0 == 0 || to.1 == 0 || *layer >= dn {
                continue;
            }
            let row = (pw * 4).div_ceil(256) * 256;
            let out = self.device.create_buffer(&wgpu::BufferDescriptor { label: None, size: (row * ph) as u64, usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ, mapped_at_creation: false });
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo { texture: &self.windows, mip_level: 0, origin: wgpu::Origin3d { x: sx, y: sy, z: *layer }, aspect: wgpu::TextureAspect::All },
                wgpu::TexelCopyBufferInfo { buffer: &out, layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(row), rows_per_image: None } },
                wgpu::Extent3d { width: pw, height: ph, depth_or_array_layers: 1 },
            );
            reads.push((out, row, *at, (pw, ph), *to, *opaque));
        }
        if reads.is_empty() {
            return None;
        }
        self.queue.submit(Some(encoder.finish()));
        let left = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(reads.len()));
        for (out, ..) in &reads {
            let left = left.clone();
            out.slice(..).map_async(wgpu::MapMode::Read, move |_| {
                left.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            });
        }
        let start = std::time::Instant::now();
        while left.load(std::sync::atomic::Ordering::Acquire) > 0 && start.elapsed() < std::time::Duration::from_secs(1) {
            let _ = self.device.poll(wgpu::PollType::Poll);
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
        if left.load(std::sync::atomic::Ordering::Acquire) > 0 {
            return None;
        }
        // Over transparent, each piece over what is under it (premultiplied).
        let mut picture = vec![0u8; (w * h * 4) as usize];
        for (out, row, (ax, ay), (pw, ph), (tw, th), opaque) in &reads {
            let Ok(data) = out.slice(..).get_mapped_range() else { continue };
            let texel = |x: u32, y: u32| {
                let s = (y * row + x * 4) as usize;
                [data[s], data[s + 1], data[s + 2], if *opaque { 255 } else { data[s + 3] }]
            };
            // Its pixel for a pixel of its place: as it is when the sizes
            // agree, else between the four around it.
            let same = (*tw, *th) == (*pw, *ph);
            let at = |x: u32, y: u32| -> [u8; 4] {
                if same {
                    return texel(x, y);
                }
                let fx = ((x as f32 + 0.5) * *pw as f32 / *tw as f32 - 0.5).clamp(0.0, (*pw - 1) as f32);
                let fy = ((y as f32 + 0.5) * *ph as f32 / *th as f32 - 0.5).clamp(0.0, (*ph - 1) as f32);
                let (x0, y0) = (fx as u32, fy as u32);
                let (x1, y1) = ((x0 + 1).min(*pw - 1), (y0 + 1).min(*ph - 1));
                let (u, v) = (fx - x0 as f32, fy - y0 as f32);
                let (a, b, c, d) = (texel(x0, y0), texel(x1, y0), texel(x0, y1), texel(x1, y1));
                std::array::from_fn(|k| {
                    let top = a[k] as f32 * (1.0 - u) + b[k] as f32 * u;
                    let bottom = c[k] as f32 * (1.0 - u) + d[k] as f32 * u;
                    (top * (1.0 - v) + bottom * v).round() as u8
                })
            };
            for y in 0..*th as i32 {
                let ty = ay + y;
                if ty < 0 || ty >= h as i32 {
                    continue;
                }
                for x in 0..*tw as i32 {
                    let tx = ax + x;
                    if tx < 0 || tx >= w as i32 {
                        continue;
                    }
                    let p = at(x as u32, y as u32);
                    let d = ((ty as u32 * w + tx as u32) * 4) as usize;
                    let a = p[3] as u32;
                    if a == 255 {
                        picture[d..d + 4].copy_from_slice(&p);
                    } else if a > 0 {
                        for k in 0..4 {
                            picture[d + k] = (p[k] as u32 + picture[d + k] as u32 * (255 - a) / 255).min(255) as u8;
                        }
                    }
                }
            }
        }
        Some(picture)
    }

    /// What a window of the scene's compositor drew, to its layer. Returns true
    /// if the texture had to grow and the other layers were lost.
    pub fn upload_window(&mut self, layer: u32, size: (u32, u32), pixels: &[u8]) -> bool {
        let remade = self.window_room(layer, size);
        // What the texture holds of it: all of it, unless it could not grow enough.
        let (dw, dh, dn) = self.windows_dims;
        let (w, h) = (size.0.min(dw), size.1.min(dh));
        if layer < dn && w > 0 && h > 0 && pixels.len() >= (size.0 * size.1 * 4) as usize {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo { texture: &self.windows, mip_level: 0, origin: wgpu::Origin3d { x: 0, y: 0, z: layer }, aspect: wgpu::TextureAspect::All },
                pixels,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(size.0 * 4), rows_per_image: Some(size.1) },
                wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            );
        }
        remade
    }

    /// A program's frame that is already on the card, copied to its layer
    /// there without passing through here. Returns whether the texture grew
    /// (as `upload_window`), and the submission the copy went in, for whoever
    /// has to wait for it before handing the buffer back.
    #[cfg(target_os = "linux")]
    /// `buffer` is which of the program's buffers; `fresh`, if it has come
    /// now, what it takes to read it (a buffer already read is not read again).
    pub fn copy_dmabuf(&mut self, layer: u32, size: (u32, u32), buffer: u64, fresh: Option<crate::scene::DmabufPiece>) -> Result<bool, String> {
        if let Some(d) = fresh.filter(|_| !self.dmabufs.contains_key(&buffer)) {
            // ARGB8888 and XRGB8888 are BGRA in memory, like the windows'
            // texture: copied. Video is read as it is, and painted as RGB.
            let (uses, usage) = if crate::dmabuf::copied(d.fourcc) { (wgpu::TextureUses::COPY_SRC, wgpu::TextureUsages::COPY_SRC) } else { (wgpu::TextureUses::RESOURCE, wgpu::TextureUsages::TEXTURE_BINDING) };
            // Its content is the program's, already there: nothing to clear.
            let texture = crate::dmabuf::import(&self.device, d, size, uses, usage, uses)?;
            if texture.format() != wgpu::TextureFormat::Bgra8Unorm && self.yuv.is_none() {
                self.yuv = Some(crate::dmabuf::YuvToRgb::new(&self.device, wgpu::TextureFormat::Bgra8Unorm));
            }
            self.dmabufs.insert(buffer, texture);
        }
        let remade = self.window_room(layer, size);
        if !self.dmabufs.contains_key(&buffer) {
            return Err("that buffer was never read".into());
        }
        let (dw, dh, dn) = self.windows_dims;
        if layer >= dn {
            return Ok(remade);
        }
        let copy = wgpu::Extent3d { width: size.0.min(dw).max(1), height: size.1.min(dh).max(1), depth_or_array_layers: 1 };
        // Not now: it goes in the same work as the next painting, which is
        // what reads it. A submission of its own cost as much as the painting's.
        // Video and RGBA are painted into it; BGRA is copied.
        let video = self.dmabufs.get(&buffer).is_some_and(|t| t.format() != wgpu::TextureFormat::Bgra8Unorm);
        self.copies.borrow_mut().push((buffer, layer, copy, video));
        Ok(remade)
    }

    /// The copies still waiting for a painting, in this encoder.
    #[cfg(target_os = "linux")]
    fn record_copies(&self, encoder: &mut wgpu::CommandEncoder) {
        for (buffer, layer, copy, video) in self.copies.borrow_mut().drain(..) {
            let Some(source) = self.dmabufs.get(&buffer) else { continue };
            if video {
                if let Some(yuv) = &self.yuv {
                    let target = self.windows.create_view(&wgpu::TextureViewDescriptor { dimension: Some(wgpu::TextureViewDimension::D2), base_array_layer: layer, array_layer_count: Some(1), ..Default::default() });
                    yuv.convert(&self.device, encoder, source, &target, (copy.width, copy.height));
                }
                continue;
            }
            encoder.copy_texture_to_texture(
                wgpu::TexelCopyTextureInfo { texture: source, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
                wgpu::TexelCopyTextureInfo { texture: &self.windows, mip_level: 0, origin: wgpu::Origin3d { x: 0, y: 0, z: layer }, aspect: wgpu::TextureAspect::All },
                copy,
            );
        }
    }

    /// If no painting took the copies this round, they go on their own.
    pub fn flush_copies(&self) {
        #[cfg(target_os = "linux")]
        if !self.copies.borrow().is_empty() {
            let mut encoder = self.device.create_command_encoder(&Default::default());
            self.record_copies(&mut encoder);
            self.queue.submit(Some(encoder.finish()));
            self.last_submission.replace(Some(Sent::after(&self.queue)));
        }
    }

    /// The last work sent to the card: what has to be waited for before
    /// handing a program's buffer back.
    pub fn last_submission(&self) -> Option<Sent> {
        self.last_submission.borrow().clone()
    }

    /// The card as wgpu has it, for a platform that makes its own textures on it.
    pub fn device(&self) -> &wgpu::Device {
        &self.device
    }

    pub fn queue(&self) -> &wgpu::Queue {
        &self.queue
    }

    /// The layouts it can paint BGRA in, when it was made without a surface.
    pub fn render_modifiers(&self) -> &[u64] {
        &self.render_modifiers
    }

    /// Whether the card has finished that work, without waiting for it.
    pub fn is_done(&self, sent: &Sent) -> bool {
        sent.done(&self.device)
    }

    /// Buffers of programs that no longer exist: what was kept of them goes.
    #[cfg(target_os = "linux")]
    pub fn forget_dmabufs(&mut self, buffers: &[u64]) {
        for b in buffers {
            self.dmabufs.remove(b);
        }
    }

    /// The card's render node and the (fourcc, modifier) pairs of BGRA it can
    /// read from a program's memory: what the scene's compositor offers the
    /// programs, so that they hand over their frames on the card.
    #[cfg(target_os = "linux")]
    pub fn dmabuf_formats(&self) -> Option<(u64, Vec<(u32, u64)>)> {
        use ash::vk;
        use wgpu::hal::api::Vulkan;
        if !self.device.features().contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF) {
            return None;
        }
        // SAFETY: only reading properties of the physical device wgpu uses.
        unsafe {
            let hal = self.adapter.as_hal::<Vulkan>()?;
            let instance = hal.shared_instance().raw_instance();
            let pd = hal.raw_physical_device();
            let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
            let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
            instance.get_physical_device_properties2(pd, &mut props);
            if drm.has_render == 0 {
                return None;
            }
            let device = libc::makedev(drm.render_major as u32, drm.render_minor as u32);
            let mut formats = Vec::new();
            // BGRA copied from, in as many planes as its layout has; and video.
            for m in crate::dmabuf::modifiers(&self.adapter, vk::Format::B8G8R8A8_UNORM, vk::FormatFeatureFlags::TRANSFER_SRC) {
                for fourcc in [crate::dmabuf::ARGB, crate::dmabuf::XRGB] {
                    formats.push((fourcc, m));
                }
            }
            for m in crate::dmabuf::modifiers(&self.adapter, vk::Format::R8G8B8A8_UNORM, vk::FormatFeatureFlags::SAMPLED_IMAGE) {
                for fourcc in [crate::dmabuf::ABGR, crate::dmabuf::XBGR] {
                    formats.push((fourcc, m));
                }
            }
            if self.device.features().contains(wgpu::Features::TEXTURE_FORMAT_NV12) {
                for m in crate::dmabuf::modifiers(&self.adapter, vk::Format::G8_B8R8_2PLANE_420_UNORM, vk::FormatFeatureFlags::SAMPLED_IMAGE) {
                    formats.push((crate::dmabuf::NV12, m));
                }
            }
            (!formats.is_empty()).then_some((device, formats))
        }
    }

    /// The card's nodes, primary and render, as `dev_t`s: either is how a
    /// compositor names the card it copies on.
    #[cfg(target_os = "linux")]
    fn drm_nodes(&self) -> Vec<u64> {
        use ash::vk;
        use wgpu::hal::api::Vulkan;
        // SAFETY: only reading properties of the physical device wgpu uses.
        unsafe {
            let Some(hal) = self.adapter.as_hal::<Vulkan>() else { return Vec::new() };
            let instance = hal.shared_instance().raw_instance();
            let pd = hal.raw_physical_device();
            let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
            let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
            instance.get_physical_device_properties2(pd, &mut props);
            let mut nodes = Vec::new();
            if drm.has_primary != 0 {
                nodes.push(libc::makedev(drm.primary_major as u32, drm.primary_minor as u32));
            }
            if drm.has_render != 0 {
                nodes.push(libc::makedev(drm.render_major as u32, drm.render_minor as u32));
            }
            nodes
        }
    }

    /// Makes the buffers the thumbnails service asks for, a live window to be
    /// copied into on the card, and hands it their fds; the reason when it
    /// cannot, and the window goes on being copied in memory. Lets go of
    /// those the service no longer has.
    #[cfg(target_os = "linux")]
    pub fn answer_thumbnail_wants(&mut self) {
        use crate::platform::{thumbnail_cards, thumbnail_offer, thumbnail_wants, ThumbnailOffer};
        for want in thumbnail_wants() {
            let answer = (|| {
                if !self.device.features().contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF) {
                    return Err("the card does not share its memory with the compositor".to_string());
                }
                if !self.drm_nodes().contains(&want.device) {
                    return Err("the compositor copies on another card".to_string());
                }
                // With alpha if it can; a window without it is drawn opaque.
                let mut last = "the compositor copies into no format the card reads".to_string();
                for fourcc in [crate::dmabuf::ARGB, crate::dmabuf::XRGB] {
                    let Some((_, mods)) = want.formats.iter().find(|(f, _)| *f == fourcc) else { continue };
                    match crate::dmabuf::export_to_read(&self.device, want.size, mods) {
                        Ok(e) => {
                            self.thumbs.insert(want.ticket, e.texture);
                            return Ok(ThumbnailOffer { fd: e.fd, fourcc, modifier: e.modifier, planes: e.planes });
                        }
                        Err(e) => last = e,
                    }
                }
                Err(last)
            })();
            thumbnail_offer(want.ticket, answer);
        }
        if !self.thumbs.is_empty() {
            let cards = thumbnail_cards();
            self.thumbs.retain(|t, _| cards.contains(t));
        }
    }

    /// Tells the thumbnails service, for each window it has just had copied
    /// into a buffer made here, what that frame's pixels add up to: the same as
    /// last time, and it is not a new picture. 8 bytes each, read back by a
    /// thread of their own (`Summing`): the render submits and goes on.
    #[cfg(target_os = "linux")]
    pub fn check_thumbnails(&mut self) {
        use crate::platform::{thumbnail_checked, thumbnail_checks};
        let mut checks = thumbnail_checks(|t| self.thumbs.contains_key(&t));
        // Being filled again already: nothing to sum, and no answer it would be.
        checks.retain(|t| {
            let claimed = t.on.claim();
            if !claimed {
                thumbnail_checked(t.on.ticket, t.n, None);
            }
            claimed
        });
        if checks.is_empty() {
            return;
        }
        let hash = self.hash.get_or_insert_with(|| crate::dmabuf::HashFrame::new(&self.device));
        let step = (self.device.limits().min_storage_buffer_offset_alignment as u64).max(8);
        let n = checks.len() as u64;
        let sums = self.device.create_buffer(&wgpu::BufferDescriptor { label: None, size: step * n, usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false });
        let out = self.device.create_buffer(&wgpu::BufferDescriptor { label: None, size: 8 * n, usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ, mapped_at_creation: false });
        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("live windows told apart") });
        encoder.clear_buffer(&sums, 0, None);
        for (i, t) in checks.iter().enumerate() {
            hash.hash(&self.device, &mut encoder, &self.thumbs[&t.on.ticket], t.opaque, (&sums, step * i as u64));
        }
        for i in 0..n {
            encoder.copy_buffer_to_buffer(&sums, step * i, &out, 8 * i, 8);
        }
        let index = self.queue.submit(Some(encoder.finish()));
        // Released once the card has read them, not when the sums are read.
        let read: Vec<_> = checks.iter().map(|t| t.on.clone()).collect();
        self.queue.on_submitted_work_done(move || read.iter().for_each(|on| on.release()));
        let mapped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = mapped.clone();
        out.slice(..).map_async(wgpu::MapMode::Read, move |r| flag.store(r.is_ok(), std::sync::atomic::Ordering::Release));
        let job = Summing { index, out, mapped, checks: checks.into_iter().map(|t| (t.on.ticket, t.n)).collect() };
        // Waited for elsewhere: a still window costs the render a submit, not a wait.
        if self.summer.is_none() {
            let (tx, rx) = std::sync::mpsc::channel::<Summing>();
            let device = self.device.clone();
            let _ = std::thread::Builder::new().name("sums".into()).spawn(move || {
                for job in rx {
                    job.read(&device);
                }
            });
            self.summer = Some(tx);
        }
        if let Some(Err(std::sync::mpsc::SendError(job))) = self.summer.as_ref().map(|s| s.send(job)) {
            // (The thread is gone: no sums, so each copy is new, as without them.)
            job.unanswered();
        }
    }

    /// Paints each live window copied on the card into its place in the atlas,
    /// made small, and tells the service once the card has read it.
    #[cfg(target_os = "linux")]
    pub fn fit_thumbnails(&mut self, fits: &mut Vec<crate::text::Fit>) {
        if fits.is_empty() {
            return;
        }
        let fit = self.fit.get_or_insert_with(|| crate::dmabuf::FitFrame::new(&self.device, wgpu::TextureFormat::Rgba8Unorm));
        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("live windows made small") });
        let mut read = Vec::new();
        for f in fits.drain(..) {
            let Some(on) = f.frame.card.clone() else { continue };
            // Being filled again: the service sends this window again once filled.
            if !on.claim() {
                on.skipped(f.frame.version);
                continue;
            }
            if !self.thumbs.contains_key(&on.ticket) {
                // Another render's: read from its fd.
                let [(offset, stride)] = on.planes[..] else { continue };
                let Ok(fd) = on.fd.try_clone() else { continue };
                match Self::import_dmabuf(&self.device, fd, on.size, on.modifier, stride, offset, wgpu::TextureUses::RESOURCE, wgpu::TextureUsages::TEXTURE_BINDING, wgpu::TextureUses::RESOURCE) {
                    Ok(t) => {
                        self.thumbs.insert(on.ticket, t);
                    }
                    Err(_) => {
                        on.release();
                        continue;
                    }
                }
            }
            let source = &self.thumbs[&on.ticket];
            let r = |s: &AtlasSlot| [s.x, s.y, s.width, s.height];
            fit.fit(&self.device, &mut encoder, source, &self.atlas_view, (r(&f.padded), r(&f.inner)), f.frame.opaque);
            read.push((on, f.frame.version));
        }
        self.queue.submit(Some(encoder.finish()));
        // Only then may the compositor copy into it again.
        self.queue.on_submitted_work_done(move || {
            for (on, version) in read {
                on.release();
                on.read(version);
            }
        });
    }

    /// The single-plane layouts (modifiers) of BGRA the card can do that with.
    #[cfg(target_os = "linux")]
    fn bgra_modifiers(&self, need: ash::vk::FormatFeatureFlags) -> Vec<u64> {
        use ash::vk;
        use wgpu::hal::api::Vulkan;
        // SAFETY: only reading properties of the physical device wgpu uses.
        unsafe {
            let Some(hal) = self.adapter.as_hal::<Vulkan>() else { return Vec::new() };
            let instance = hal.shared_instance().raw_instance();
            let pd = hal.raw_physical_device();
            let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
            let mut fp = vk::FormatProperties2::default().push_next(&mut list);
            instance.get_physical_device_format_properties2(pd, vk::Format::B8G8R8A8_UNORM, &mut fp);
            let n = list.drm_format_modifier_count as usize;
            let mut mods = vec![vk::DrmFormatModifierPropertiesEXT::default(); n];
            let mut list = vk::DrmFormatModifierPropertiesListEXT::default().drm_format_modifier_properties(&mut mods);
            let mut fp = vk::FormatProperties2::default().push_next(&mut list);
            instance.get_physical_device_format_properties2(pd, vk::Format::B8G8R8A8_UNORM, &mut fp);
            mods.iter().filter(|m| m.drm_format_modifier_plane_count == 1 && m.drm_format_modifier_tiling_features.contains(need)).map(|m| m.drm_format_modifier).collect()
        }
    }

    /// A program's —or the monitor's— buffer on the card as a texture of this
    /// device, for the uses asked. Single plane.
    #[cfg(target_os = "linux")]
    /// `initial`: what its content is taken to be ready for (`UNINITIALIZED` if nothing of it matters).
    #[allow(clippy::too_many_arguments)]
    pub fn import_dmabuf(device: &wgpu::Device, fd: std::os::fd::OwnedFd, size: (u32, u32), modifier: u64, stride: u32, offset: u32, uses: wgpu::TextureUses, usage: wgpu::TextureUsages, initial: wgpu::TextureUses) -> Result<wgpu::Texture, String> {
        use wgpu::hal::api::Vulkan;
        // On OpenGL (see `Gpu::new`), a monitor's buffer, through EGL.
        // SAFETY: only asking which side the device runs on.
        if unsafe { device.as_hal::<wgpu::hal::api::Gles>() }.is_some() {
            return crate::dmabuf::import_gl(device, fd, size, crate::dmabuf::XRGB, modifier, stride, offset);
        }
        let extent = wgpu::Extent3d { width: size.0.max(1), height: size.1.max(1), depth_or_array_layers: 1 };
        let hal_desc = wgpu::hal::TextureDescriptor {
            label: Some("a buffer on the card"),
            size: extent,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bgra8Unorm,
            usage: uses,
            memory_flags: wgpu::hal::MemoryFlags::empty(),
            view_formats: Vec::new(),
        };
        // SAFETY: the fd is a dmabuf of that size, BGRA, and that layout, as
        // whoever made it says; Vulkan takes it.
        let hal_texture = unsafe {
            let hal = device.as_hal::<Vulkan>().ok_or("the card is not driven with Vulkan")?;
            hal.texture_from_dmabuf_fd(fd, &hal_desc, modifier, stride as u64, offset as u64).map_err(|e| format!("{e:?}"))?
        };
        let desc = wgpu::TextureDescriptor {
            label: Some("a buffer on the card"),
            size: extent,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bgra8Unorm,
            usage,
            view_formats: &[],
        };
        // SAFETY: made on this device, as `desc` says.
        Ok(unsafe { device.create_texture_from_hal::<Vulkan>(hal_texture, &desc, initial) })
    }

    /// How big the windows' texture is: what a window's corners are measured against.
    pub fn windows_dims(&self) -> (u32, u32) {
        (self.windows_dims.0, self.windows_dims.1)
    }

    #[allow(clippy::too_many_arguments)]
    fn build_scene_group(device: &wgpu::Device, pipeline: &wgpu::RenderPipeline, shapes: &wgpu::Buffer, elements: &wgpu::Buffer, points: &wgpu::Buffer, stops: &wgpu::Buffer, atlas: &wgpu::TextureView, glyphs: &wgpu::TextureView, sampler: &wgpu::Sampler, windows: &wgpu::TextureView, picture: &wgpu::TextureView) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: shapes.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: elements.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(atlas) },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::Sampler(sampler) },
                wgpu::BindGroupEntry { binding: 4, resource: points.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 5, resource: stops.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 6, resource: wgpu::BindingResource::TextureView(windows) },
                wgpu::BindGroupEntry { binding: 7, resource: wgpu::BindingResource::TextureView(picture) },
                wgpu::BindGroupEntry { binding: 8, resource: wgpu::BindingResource::TextureView(glyphs) },
            ],
        })
    }

    /// The scene's group, and one for each picture of its own: remade
    /// whenever something they bind is.
    fn rebind(&mut self) {
        self.scene_epoch += 1;
        let group = |picture: &wgpu::TextureView| Self::build_scene_group(&self.device, &self.pipeline, &self.shapes_buffer, &self.elements_buffer, &self.points_buffer, &self.stops_buffer, &self.atlas_view, &self.glyphs_view, &self.sampler, &self.windows_view, picture);
        self.scene_group = group(&self.no_picture_view);
        let groups: Vec<(u32, wgpu::BindGroup)> = self.pictures.iter().map(|(page, (_, view, _))| (*page, group(view))).collect();
        for (page, g) in groups {
            if let Some(p) = self.pictures.get_mut(&page) {
                p.2 = g;
            }
        }
    }

    fn picture_texture(device: &wgpu::Device, (w, h): (u32, u32)) -> (wgpu::Texture, wgpu::TextureView) {
        let t = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("picture"),
            size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let v = t.create_view(&Default::default());
        (t, v)
    }

    /// The pictures of their own the workshop has let go, and those it has
    /// painted: each to its texture, made anew only if it changed size.
    pub fn upload_pictures(&mut self, pending: &mut Vec<(u32, (u32, u32), Vec<u8>)>, dropped: &mut Vec<u32>) {
        for page in dropped.drain(..) {
            self.pictures.remove(&page);
        }
        for (page, (w, h), rgba) in pending.drain(..) {
            *self.picture_versions.entry(page).or_default() += 1;
            if self.pictures.get(&page).is_none_or(|(t, ..)| (t.width(), t.height()) != (w, h)) {
                let (t, v) = Self::picture_texture(&self.device, (w, h));
                let g = Self::build_scene_group(&self.device, &self.pipeline, &self.shapes_buffer, &self.elements_buffer, &self.points_buffer, &self.stops_buffer, &self.atlas_view, &self.glyphs_view, &self.sampler, &self.windows_view, &v);
                self.pictures.insert(page, (t, v, g));
            }
            let (t, ..) = &self.pictures[&page];
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo { texture: t, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
                &rgba,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(4 * w), rows_per_image: None },
                wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            );
        }
    }

    /// Parts of the pictures the card has already, painted again: each written where it goes. A picture the card does
    /// not have (it was let go, or the device is new) is made blank, and the part written in it.
    pub fn upload_patches(&mut self, patches: &mut Vec<(u32, (u32, u32), [u32; 4], Vec<u8>)>) {
        for (page, (w, h), rect, rgba) in patches.drain(..) {
            *self.picture_versions.entry(page).or_default() += 1;
            if self.pictures.get(&page).is_none_or(|(t, ..)| (t.width(), t.height()) != (w, h)) {
                let (t, v) = Self::picture_texture(&self.device, (w, h));
                let g = Self::build_scene_group(&self.device, &self.pipeline, &self.shapes_buffer, &self.elements_buffer, &self.points_buffer, &self.stops_buffer, &self.atlas_view, &self.glyphs_view, &self.sampler, &self.windows_view, &v);
                self.pictures.insert(page, (t, v, g));
            }
            let (t, ..) = &self.pictures[&page];
            let (pw, ph) = (rect[2] - rect[0], rect[3] - rect[1]);
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo { texture: t, mip_level: 0, origin: wgpu::Origin3d { x: rect[0], y: rect[1], z: 0 }, aspect: wgpu::TextureAspect::All },
                &rgba,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(4 * pw), rows_per_image: None },
                wgpu::Extent3d { width: pw, height: ph, depth_or_array_layers: 1 },
            );
        }
    }

    /// The live sources' new frames, each into its own texture (`crate::stream`): made again only
    /// when its size or its kind changes, written as it is (RGBA, BGRA), or its YUV planes painted
    /// into it as colour. And those closed, let go. What each frame was, with its buffer back, for
    /// its source to be told it was painted and to decode the next one into.
    pub fn upload_streams(&mut self, taken: crate::stream::Taken) -> Vec<(u32, u64, Option<Vec<u8>>)> {
        use crate::stream::Pixels;
        for page in &taken.gone {
            self.pictures.remove(page);
            self.stream_planes.remove(page);
        }
        let most = self.device.limits().max_texture_dimension_2d;
        let mut done = Vec::new();
        for (page, f) in taken.frames {
            let (w, h) = (f.width, f.height);
            if w == 0 || h == 0 || w > most || h > most {
                eprintln!("stream · a frame of {w}×{h} does not fit on this card (at most {most} a side)");
                continue;
            }
            let format = match f.pixels {
                Pixels::Bgra(_) => wgpu::TextureFormat::Bgra8Unorm,
                _ => wgpu::TextureFormat::Rgba8Unorm,
            };
            if self.pictures.get(&page).is_none_or(|(t, ..)| (t.width(), t.height(), t.format()) != (w, h, format)) {
                let t = self.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("live picture"),
                    size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::RENDER_ATTACHMENT,
                    view_formats: &[],
                });
                let v = t.create_view(&Default::default());
                let g = Self::build_scene_group(&self.device, &self.pipeline, &self.shapes_buffer, &self.elements_buffer, &self.points_buffer, &self.stops_buffer, &self.atlas_view, &self.glyphs_view, &self.sampler, &self.windows_view, &v);
                self.pictures.insert(page, (t, v, g));
            }
            *self.picture_versions.entry(page).or_default() += 1;
            match &f.pixels {
                Pixels::Rgba(px) | Pixels::Bgra(px) => {
                    self.stream_planes.remove(&page);
                    let (t, ..) = &self.pictures[&page];
                    self.queue.write_texture(
                        wgpu::TexelCopyTextureInfo { texture: t, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
                        px,
                        wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(4 * w), rows_per_image: None },
                        wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                    );
                }
                Pixels::I420(px, colour) | Pixels::Nv12(px, colour) => {
                    let nv12 = matches!(f.pixels, Pixels::Nv12(..));
                    let yuv = self.stream_yuv.get_or_insert_with(|| crate::stream::YuvPass::new(&self.device));
                    if self.stream_planes.get(&page).is_none_or(|p| (p.size, p.nv12) != ((w, h), nv12)) {
                        self.stream_planes.insert(page, yuv.planes(&self.device, (w, h), nv12));
                    }
                    yuv.paint(&self.device, &self.queue, &self.stream_planes[&page], px, *colour, &self.pictures[&page].1);
                }
            }
            let seq = f.seq;
            let buffer = match f.pixels {
                Pixels::Rgba(b) => Some(b),
                _ => None,
            };
            done.push((page, seq, buffer));
        }
        done
    }

    /// What is going to be painted, to the card. If it does not fit, the
    /// stores grow to double —as many times as needed—, and come back after a peak (`Low`).
    /// Only what `c` (`PreviousFrame::differences`) says is not what the card has is
    /// written, and a store just made whole. Whether anything was.
    pub fn upload(&mut self, d: &DrawList, c: &Changes) -> bool {
        let wants = (d.shapes.len(), d.elements.len(), d.points.len(), d.stops.len());
        let grow = |fits: usize, wants: usize| if wants > fits { wants.next_power_of_two() } else { fits }.min(self.limit);
        // One that has held far less for a while goes down to twice what it holds.
        let lows = &mut self.low;
        let mut fitted = |k: usize, fits: usize, wants: usize, least: usize| {
            let low = lows[2 + k].lasts(wants.next_power_of_two(), fits, least);
            if low { (wants.next_power_of_two() * 2).max(least) } else { grow(fits, wants) }
        };
        let new = (
            fitted(0, self.capacity.0, wants.0, INITIAL_SHAPES * PER_SHAPE) / PER_SHAPE * PER_SHAPE,
            fitted(1, self.capacity.1, wants.1, INITIAL_ELEMENTS * PER_ELEMENT) / PER_ELEMENT * PER_ELEMENT,
            fitted(2, self.capacity.2, wants.2, INITIAL_POINTS) / 2 * 2,
            fitted(3, self.capacity.3, wants.3, INITIAL_STOPS) / 4 * 4,
        );
        if new != self.capacity || wants.0 > self.capacity.0 || wants.1 > self.capacity.1 {
            if new != self.capacity {
                let grown = new.0 > self.capacity.0 || new.1 > self.capacity.1 || new.2 > self.capacity.2 || new.3 > self.capacity.3;
                let store = |label, floats: usize| self.device.create_buffer(&wgpu::BufferDescriptor { label: Some(label), size: (floats * 4) as u64, usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false });
                if new.0 != self.capacity.0 { (self.shapes_buffer, self.store_new[0]) = (store("shapes", new.0), true) }
                if new.1 != self.capacity.1 { (self.elements_buffer, self.store_new[1]) = (store("elements", new.1), true) }
                if new.2 != self.capacity.2 { (self.points_buffer, self.store_new[2]) = (store("points", new.2), true) }
                if new.3 != self.capacity.3 { (self.stops_buffer, self.store_new[3]) = (store("stops", new.3), true) }
                self.rebind();
                self.capacity = new;
                println!("render · the scene has {}: now {} shapes and {} elements fit", if grown { "grown" } else { "shrunk" }, new.0 / PER_SHAPE, new.1 / PER_ELEMENT);
            }
            if (wants.0 > self.capacity.0 || wants.1 > self.capacity.1) && !std::mem::replace(&mut self.limit_warned, true) {
                eprintln!("render · this card cannot take more than {} shapes and {} elements: the rest is not painted", self.capacity.0 / PER_SHAPE, self.capacity.1 / PER_ELEMENT);
            }
        }
        let mut wrote = false;
        for (buffer, all, runs, fits, new) in [
            (&self.shapes_buffer, &d.shapes, &c.shapes, self.capacity.0, 0),
            (&self.elements_buffer, &d.elements, &c.elements, self.capacity.1, 1),
            (&self.points_buffer, &d.points, &c.points, self.capacity.2, 2),
            (&self.stops_buffer, &d.stops, &c.stops, self.capacity.3, 3),
        ] {
            let all = &all[..all.len().min(fits)];
            let mut write = |r: Range<usize>| {
                if let Some(v) = all.get(r.start..r.end.min(all.len())).filter(|v| !v.is_empty()) {
                    self.queue.write_buffer(buffer, (r.start * 4) as u64, bytemuck::cast_slice(v));
                    wrote = true;
                }
            };
            if std::mem::take(&mut self.store_new[new]) {
                write(0..all.len());
                continue;
            }
            // Each write asks for memory of its own: what lies a little apart goes in the same one.
            let mut run: Option<Range<usize>> = None;
            for r in runs {
                match &mut run {
                    Some(o) if r.start <= o.end + WRITTEN_TOGETHER => o.end = r.end,
                    _ => {
                        if let Some(o) = run.replace(r.clone()) {
                            write(o);
                        }
                    }
                }
            }
            if let Some(o) = run {
                write(o);
            }
        }
        wrote
    }

    /// Paints the draw list on a sheet. Returns whether it got to be presented.
    /// `damage`: what has changed since the last frame, in the scene's plane
    /// (`None`, everything). A sheet whose frames are lent by the platform
    /// knows what each of them holds, and only what changed since that one was
    /// last painted is painted again; a swapchain's are unknown, and are painted whole.
    /// `of`: the element each of those boxes is of, for as many as are known (`PreviousFrame::changed_of`).
    /// The pictures of the `pixel:` groups this list draws in `view` that are not painted yet:
    /// what each group holds, painted in its own units at `PIXEL_SAMPLES` × `PIXEL_SAMPLES` samples
    /// a texel with the elements' own pipeline, then made into texels (filled or empty, the colour
    /// most of it has, the outline, the levels: `PIXEL_RESOLVE`). One already painted for the same
    /// insides is drawn again as it is: a group that only moves, turns or fades paints nothing here.
    fn pixel_prepare(&self, encoder: &mut wgpu::CommandEncoder, d: &DrawList, marks: &[(u32, Draw)], base: &[f32], view: [f32; 4]) {
        let mut cache = self.pixel.borrow_mut();
        cache.drawn.clear();
        if !d.picture_marks.iter().any(|m| m.1 == PIXEL_PAGE) {
            return;
        }
        cache.paints += 1;
        let paints = cache.paints;
        let uploaded = (self.capacity.1 / PER_ELEMENT) as u32;
        let log = std::env::var_os("PLEAMAR_PIXEL_LOG").is_some();
        for (span, _) in &d.offscreen_groups {
            let k = span.end as usize;
            let Some(e) = d.elements.get(k * PER_ELEMENT..(k + 1) * PER_ELEMENT).filter(|e| is_pixel_art(e)) else { continue };
            if !(e[4] < view[2] && e[6] > view[0] && e[5] < view[3] && e[7] > view[1]) || span.end > uploaded {
                continue;
            }
            // What it holds, and the pictures of their own among it as they are written now.
            let mut key = pixel_key_of(e);
            for (_, page) in d.picture_marks.iter().filter(|(at, page)| span.contains(at) && *page != PIXEL_PAGE) {
                let v = self.picture_versions.get(page).copied().unwrap_or(0);
                key = (key ^ (*page as u64).wrapping_mul(0x9E3779B97F4A7C15) ^ v.rotate_left(17)).wrapping_mul(0xff51afd7ed558ccd);
            }
            cache.drawn.insert(span.end, key);
            let epoch = self.scene_epoch;
            if let Some(p) = cache.entries.get_mut(&key) {
                p.used = paints;
                if p.epoch != epoch {
                    p.group = Self::build_scene_group(&self.device, &self.pipeline, &self.shapes_buffer, &self.elements_buffer, &self.points_buffer, &self.stops_buffer, &self.atlas_view, &self.glyphs_view, &self.sampler, &self.windows_view, &p.view);
                    p.epoch = epoch;
                }
                continue;
            }
            let (w, h) = (e[56] as u32, e[57] as u32);
            let (tw, th) = (w.saturating_sub(2).max(1), h.saturating_sub(2).max(1));
            // (A card's textures go up to 8192 a side at least, but the samples need not.)
            let n = (4096 / tw.max(th)).clamp(1, PIXEL_SAMPLES);
            let (rw, rh) = (tw * n, th * n);
            if cache.raw.as_ref().is_none_or(|(t, _)| t.width() < rw || t.height() < rh) {
                let (ow, oh) = cache.raw.as_ref().map_or((0, 0), |(t, _)| (t.width(), t.height()));
                let t = self.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("pixel art, sampled"),
                    size: wgpu::Extent3d { width: rw.max(ow), height: rh.max(oh), depth_or_array_layers: 1 },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: self.format,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                });
                let v = t.create_view(&Default::default());
                cache.raw = Some((t, v));
            }
            // A surface as big as its texels, in its units, from its 0, 0, at `n` real pixels a texel.
            let cell = (e[38] / w as f32).max(1e-4);
            let mut u = base.to_vec();
            (u[0], u[1], u[3], u[4], u[7]) = (tw as f32 * cell, th as f32 * cell, n as f32 / cell, 0.0, 0.0);
            u[128] = 0.0;
            u[136..140].copy_from_slice(&[0.0, 0.0, 1.0, 1.0]);
            u[140..144].copy_from_slice(&[0.0; 4]);
            u[144..148].copy_from_slice(&[1.0, 1.0, 0.0, 0.0]);
            let uniforms = self.device.create_buffer(&wgpu::BufferDescriptor { label: Some("pixel art, its surface"), size: (u.len() * 4) as u64, usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false });
            self.queue.write_buffer(&uniforms, 0, bytemuck::cast_slice(&u));
            let surface = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &self.pipeline.get_bind_group_layout(2),
                entries: &[wgpu::BindGroupEntry { binding: 0, resource: uniforms.as_entire_binding() }],
            });
            {
                let raw = &cache.raw.as_ref().expect("made above").1;
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("pixel art"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: raw,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_viewport(0.0, 0.0, rw as f32, rh as f32, 0.0, 1.0);
                pass.set_scissor_rect(0, 0, rw, rh);
                pass.set_bind_group(0, &self.scene_group, &[]);
                pass.set_bind_group(1, &self.no_layers_group, &[]);
                pass.set_bind_group(2, &surface, &[]);
                pass.set_bind_group(3, &self.no_backdrop_group, &[]);
                pass.set_pipeline(&self.pipeline);
                // Which picture's group is bound in place of the scene's (as in the frame's own pass).
                let mut picture: Option<u32> = None;
                for (range, how) in draws_of(d, std::slice::from_ref(span), uploaded, marks, None, false) {
                    if !matches!(how, Draw::Picture(_)) && picture.take().is_some() {
                        pass.set_bind_group(0, &self.scene_group, &[]);
                    }
                    match how {
                        Draw::Glass | Draw::Plain | Draw::Veiled => pass.draw(0..6, range),
                        Draw::Picture(page) => {
                            if let Some((.., group)) = self.pictures.get(&page) {
                                if picture != Some(page) {
                                    pass.set_bind_group(0, group, &[]);
                                    picture = Some(page);
                                }
                                pass.draw(0..6, range);
                            }
                        }
                        Draw::Particles(count) => {
                            if let Some([particles, ..]) = self.late.get() {
                                pass.set_pipeline(particles);
                                pass.draw(0..6, range.start * PARTICLE_SLOTS..range.start * PARTICLE_SLOTS + count);
                                pass.set_pipeline(&self.pipeline);
                            }
                        }
                        // (Nothing inside blends another way: the compiler lets no effect in.)
                        Draw::Blend(_) => {}
                    }
                }
            }
            // Into texels.
            if cache.resolve.is_none() {
                let module = self.device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("pixel art"), source: wgpu::ShaderSource::Wgsl(PIXEL_RESOLVE.into()) });
                cache.resolve = Some(self.device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("pixel art"),
                    layout: None,
                    vertex: wgpu::VertexState { module: &module, entry_point: Some("vs"), compilation_options: Default::default(), buffers: &[] },
                    primitive: wgpu::PrimitiveState::default(),
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState::default(),
                    fragment: Some(wgpu::FragmentState {
                        module: &module,
                        entry_point: Some("fs"),
                        compilation_options: Default::default(),
                        targets: &[Some(wgpu::ColorTargetState { format: wgpu::TextureFormat::Rgba8Unorm, blend: None, write_mask: wgpu::ColorWrites::ALL })],
                    }),
                    multiview_mask: None,
                    cache: None,
                }));
            }
            let outline = [e[8], e[9], e[10], e[11]];
            let params: [f32; 8] = [n as f32, tw as f32, th as f32, e[58], outline[0], outline[1], outline[2], outline[3]];
            let params_buffer = self.device.create_buffer(&wgpu::BufferDescriptor { label: Some("pixel art, how"), size: 32, usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false });
            self.queue.write_buffer(&params_buffer, 0, bytemuck::cast_slice(&params));
            let texture = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("pixel art"),
                size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            let view = texture.create_view(&Default::default());
            {
                let resolve = cache.resolve.as_ref().expect("made above");
                let raw = &cache.raw.as_ref().expect("made above").1;
                let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: None,
                    layout: &resolve.get_bind_group_layout(0),
                    entries: &[wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(raw) }, wgpu::BindGroupEntry { binding: 1, resource: params_buffer.as_entire_binding() }],
                });
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("pixel art, texels"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_pipeline(resolve);
                pass.set_bind_group(0, &group, &[]);
                pass.draw(0..3, 0..1);
            }
            let group = Self::build_scene_group(&self.device, &self.pipeline, &self.shapes_buffer, &self.elements_buffer, &self.points_buffer, &self.stops_buffer, &self.atlas_view, &self.glyphs_view, &self.sampler, &self.windows_view, &view);
            cache.painted += 1;
            if log {
                println!("pixel · painted {tw}×{th} texels ({} in all)", cache.painted);
            }
            cache.entries.insert(key, PixelPicture { view, group, epoch, used: paints, bytes: (w * h * 4) as usize });
        }
        // Those not drawn for a while go; and past what they may take, those drawn longest ago.
        cache.entries.retain(|_, p| p.used + PIXEL_KEPT_PAINTS > paints);
        let mut bytes: usize = cache.entries.values().map(|p| p.bytes).sum();
        while bytes > PIXEL_KEPT_BYTES {
            let Some((&key, p)) = cache.entries.iter().filter(|(_, p)| p.used < paints).min_by_key(|(_, p)| p.used) else { break };
            bytes -= p.bytes;
            cache.entries.remove(&key);
        }
    }

    pub fn paint(&self, l: &mut Sheet, d: &DrawList, uniforms: &[f32], request_frame: bool, damage: Option<&[[f32; 4]]>, of: &[u32]) -> bool {
        // Closed (`open:` false), it shows nothing, and keeps nothing for when it
        // opens: its canvas, its glass's, its layers. Where the platform can, it
        // shows nothing without frames of its own either (`Frames::rest`): kept,
        // they were some 30 MB of the card per 1080p monitor for a surface
        // nobody sees (#147). Opening, all of it is made again and painted whole.
        // And so an open one with nothing drawn on it for a while (`rest_when_empty`, #207).
        if !l.open || l.resting {
            l.kept = None;
            l.own = None;
            // (Its lens went when it closed, with its capture: `render`. And an open one lost it
            // the first time it was painted with no glass.)
            if l.layers > 0 {
                self.release_layers(l);
            }
            l.painted_as.clear();
            l.damage_log.clear();
            if let Target::Frames(frames) = &mut l.target
                && frames.can_rest()
            {
                // Asked before the commit that carries the empty buffer, as with a frame.
                if request_frame {
                    l.window.request_frame();
                }
                frames.rest(&self.device);
                return true;
            }
        }
        // Only the layers of the groups that fall on this surface: the one
        // fading on another monitor costs this one neither memory nor a pass.
        // What blends the layer takes up the union of what is inside, so if
        // that does not touch the view, the layer is not read.
        let v = l.view.bounds();
        // (A `pixel:` group needs none: it has a picture of its own, and nothing blends it.)
        let needed = d.offscreen_groups.iter().filter(|(t, _)| d.blends(t) && d.touches_view(t, v)).map(|(_, c)| *c as u32 + 1).max().unwrap_or(0);
        let full_repaint = std::env::var_os("PLEAMAR_FULL_REPAINT").is_some();
        // (`PLEAMAR_FULL_REPAINT=1`: as big as the surface, to compare.)
        let box_of_layers = if full_repaint { [0, 0, l.px.0, l.px.1] } else { layers_box(d, v, l.scale, l.px) };
        self.ensure_layers(l, needed, box_of_layers);
        self.soften.new_frame();
        crate::soften::Soften::fit(&mut l.soft, l.layer_px);
        // The lens, if it shows glass and the screen lets a canvas be copied onto it.
        // A monitor of pleamar-wm's own has nothing behind it to capture: what
        // is behind its glass is what it painted itself before it.
        // The picture was taken away (`lens = image ... while`): a lens made for it captures nothing, so it is made again.
        if self.lens_image.borrow().is_none() && l.lens.as_ref().is_some_and(|x| x.fixed.is_some()) {
            l.lens = None;
            l.painted_as.clear();
            l.damage_log.clear();
        }
        let whole_screen = matches!(&l.target, Target::Frames(f) if f.whole_screen());
        // A lock surface has nothing behind it either, and nothing to capture: its glass bends
        // what the scene painted under it. With a lens it waited for a capture that never came,
        // and frosted in place instead of bending (a lock's glass looked unlike a panel's).
        let nothing_behind = l.window.nothing_behind();
        if !l.wants_lens || !self.can_copy || whole_screen || nothing_behind || self.effects_off {
            l.lens = None;
        } else if l.lens.as_ref().is_none_or(|x| x.blur_generation() != self.blur.generation) {
            l.lens = Some(crate::lens::Lens::new(&self.device, self.format, l.px, &self.blur));
            // New canvases: nothing is known of what they hold.
            l.painted_as.clear();
            l.damage_log.clear();
        }
        // `lens = image "file"`: the lens bends a picture and never captures.
        let fixed = self.lens_image.borrow_mut().as_mut().and_then(|s| s.poll());
        if let (Some(lens), Some((version, picture))) = (&mut l.lens, fixed) {
            if lens.fixed != Some(version) {
                lens.set_fixed(self, version, &picture);
                l.painted_as.clear();
                l.damage_log.clear();
            }
        }
        // A surface has what is behind it, but a glass of its with something
        // of the scene's own under it —a picture, a text, another shape— has
        // that in front of what is behind: it is taken the same way, over the
        // unmixed background. It needs the canvas, so only with a lens; and
        // only while some glass is over something, so a glass with nothing of
        // ours under it costs what it did.
        // What it keeps of that is only the box round the glass, as far as
        // its frosting reads: not the whole surface (a 1080p one was some
        // 20 MB more for a glass a few hundred pixels wide).
        let glass = !d.glass_marks.is_empty() && !self.effects_off;
        let own_box = if glass { glass_reach_box(d, l.view.bounds(), l.scale, l.px) } else { None };
        // Only where what it paints into can be read back: the lens's canvas, or the canvas a
        // window keeps (`kept`). Painted straight onto the system's frame, the copy read a
        // texture that cannot be read, and wgpu took the render down: a window's glass over
        // its own text (Atalaya's search palette).
        // Which canvas that is is settled first, for this frame, and the same way in whole
        // frames and in partial ones: a glass with no lens over something of its own paints
        // on the kept canvas even when it is painted whole (`PLEAMAR_FULL_REPAINT=1`, or
        // what changed not known). It was decided after, by whether the kept canvas
        // happened to be there already —it is only made for partial repaints—, so the
        // same glass was frosted over its own in some frames and not in others (issue 152).
        let glass_over_own = glass && own_box.is_some() && !whole_screen && d.glass_over_own(v);
        let keeps_canvas = (matches!(l.target, Target::Surface(_)) || !whole_screen) && l.lens.is_none();
        let mut kept_fresh = false;
        if keeps_canvas && self.can_copy && l.open && ((damage.is_some() && !full_repaint) || glass_over_own) {
            l.kept_used = crate::clock::now();
            if l.kept.is_none() {
                // Readable too: a window's glass takes what it painted under it from here (`lens::Own`).
                l.kept = Some(crate::lens::texture(&self.device, "kept", l.px, self.format, wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::TEXTURE_BINDING));
                l.painted_as.clear();
                l.damage_log.clear();
                kept_fresh = true;
            }
        } else if l.kept.is_some() {
            if !keeps_canvas || crate::clock::since(l.kept_used) > IDLE_KEPT_FOR {
                l.kept = None;
            }
        }
        let readable = l.lens.is_some() || (keeps_canvas && l.kept.as_ref().is_some_and(|k| k.0.usage().contains(wgpu::TextureUsages::TEXTURE_BINDING)));
        let over_own = glass_over_own && readable;
        if let Some(b) = own_box.filter(|_| whole_screen || over_own) {
            l.own_used = crate::clock::now();
            let need = (b[2] - b[0], b[3] - b[1]);
            if l.own.as_ref().is_none_or(|o| !o.fits(need, l.px) || o.blur_generation() != self.blur.generation) {
                l.own = Some(crate::lens::Own::new(self, crate::lens::own_size(need, l.px)));
            }
            if let Some(own) = &l.own {
                own.place(self, (b[0].min(l.px.0.saturating_sub(own.px.0)), b[1].min(l.px.1.saturating_sub(own.px.1))));
            }
        } else if glass && l.own.is_some() && crate::clock::since(l.own_used) < IDLE_OWN_FOR {
            // Kept a while: something passing under a glass now and then
            // would otherwise remake it each time.
        } else {
            l.own = None;
        }
        let with_own = own_box.is_some() && (whole_screen || over_own);
        // The glasses nothing changed under since it was taken for them: it is not taken again, nor
        // frosted, and what changed on one —a letter typed, a light on a button— is all that is painted.
        // Only with nothing of the desktop's behind: a capture may have brought something else.
        let reaches = if with_own { glass_reaches(d, l.view.bounds(), l.scale, l.px) } else { Vec::new() };
        let still = match (damage, l.own.as_ref().filter(|_| with_own)) {
            (Some(damage), Some(own)) if l.lens.is_none() && !full_repaint && own.frosted_with.get() == self.blur_values => still_under(d, &reaches, &own.held.borrow(), damage, of, l.view.bounds(), l.scale),
            _ => Vec::new(),
        };
        if let Some(own) = &l.own {
            // The others are noted as they are taken.
            own.held.borrow_mut().clone_from(&still);
            own.frosted_with.set(self.blur_values);
        }
        let mut u = uniforms.to_vec();
        u[3] = l.scale;
        // Where what is behind the glass is held: round the glass, what the
        // scene painted under it; a capture, the whole surface.
        u[136..140].copy_from_slice(&match l.own.as_ref().filter(|_| with_own) {
            Some(own) => [own.at.get().0 as f32, own.at.get().1 as f32, own.px.0 as f32, own.px.1 as f32],
            None => [0.0, 0.0, l.px.0.max(1) as f32, l.px.1.max(1) as f32],
        });
        // A glass bends what is behind it when that is known: captured, or all
        // the scene's own on a monitor of pleamar-wm's. Otherwise what the scene
        // painted under it is veiled (frosted in place), and the rest is the compositor's.
        let behind_known = l.lens.as_ref().is_some_and(|x| x.ready) || ((whole_screen || nothing_behind) && l.own.is_some());
        u[128] = behind_known as u8 as f32;
        let veils: Vec<u32> = if with_own && l.own.is_some() {
            d.glass_marks
                .iter()
                .copied()
                // A mark can be one past the last element: its glass was not drawn after all.
                .filter(|&k| (k as usize) < d.element_count())
                .filter(|&k| {
                    let e = &d.elements[k as usize * PER_ELEMENT..(k as usize + 1) * PER_ELEMENT];
                    e[0] == 0.0 && e[40] > 0.0 && (e[42] < 0.5 || !behind_known)
                })
                .collect()
        } else {
            Vec::new()
        };
        let (v, o) = (l.view.size, l.view.origin);
        (u[0], u[1], u[4], u[7]) = (v.0, v.1, o.0, o.1);
        // Where the layers start on the surface.
        let layer_at = [l.layer_at.0 as f32, l.layer_at.1 as f32];
        u[140..142].copy_from_slice(&layer_at);
        u[144..148].copy_from_slice(&[1.0, 1.0, 0.0, 0.0]);
        self.queue.write_buffer(&l.uniforms, 0, bytemuck::cast_slice(&u));
        if l.layers > 0 {
            // Painting on one of them, that is where what is painted starts.
            u[142..144].copy_from_slice(&layer_at);
            // ... and the surface's clip space placed on it: its piece, at the layer's own size.
            let (sw, sh) = (l.px.0.max(1) as f32, l.px.1.max(1) as f32);
            let (lw, lh) = (l.layer_px.0.max(1) as f32, l.layer_px.1.max(1) as f32);
            let (kx, ky) = (sw / lw, sh / lh);
            u[144..148].copy_from_slice(&[kx, ky, kx - 1.0 - 2.0 * layer_at[0] / lw, 1.0 - ky + 2.0 * layer_at[1] / lh]);
            self.queue.write_buffer(&l.layer_uniforms.0, 0, bytemuck::cast_slice(&u));
        }
        // With `PLEAMAR_TIMING=1`, how much goes into asking for the screen's
        // slot and how much into sending the work to the card. It is the
        // figure that says whether a frame costs because of what it draws or
        // because of waiting for the monitor.
        let timing = timing_enabled();
        let t0 = timing.then(std::time::Instant::now);
        // A platform that shows a program's buffer itself when the frame is just
        // that (direct scanout): told before painting; if it shows it, nothing is
        // painted, and what its frames held is forgotten, so that the next one
        // painted —leaving it— is painted whole.
        if let Target::Frames(frames) = &mut l.target {
            if frames.wants_sole() {
                let sole = sole_window(&d.elements, &d.offscreen_groups, &d.window_buffers, l.view.bounds(), l.px);
                if frames.sole_window(sole) {
                    l.painted_as.clear();
                    l.damage_log.clear();
                    return true;
                }
            }
        }
        let frame = match &mut l.target {
            Target::Surface(surface) => match surface.get_current_texture() {
                wgpu::CurrentSurfaceTexture::Success(t) | wgpu::CurrentSurfaceTexture::Suboptimal(t) => Frame::Surface(t),
                wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                    self.configure_surface(l, l.px);
                    return false;
                }
                _ => return false,
            },
            Target::Frames(frames) => match frames.acquire(&self.device, &self.render_modifiers) {
                Some((which, texture)) => Frame::Lent(which, texture),
                // Our own frames could not be made: back to the swapchain, from the next round.
                None if frames.gave_up() => {
                    if let Some(s) = l.spare.take() {
                        l.target = Target::Surface(s);
                        self.configure_surface(l, l.px);
                    }
                    return false;
                }
                None => return false,
            },
        };
        let frame_texture = match &frame {
            Frame::Surface(f) => &f.texture,
            Frame::Lent(_, t) => t,
        };
        // A surface without a lens paints on a canvas of its own that stays,
        // while what changed is known: then only that is painted again, and
        // the canvas is copied whole to the screen —a copy costs the card far
        // less than painting a glass the size of the monitor—. Given back
        // after a while of everything changing at once.
        // Frames of our own handed to a compositor are three: painting in
        // each what changed since it was last painted repainted what changed
        // in the last three frames. They are brought up to date from the kept
        // canvas instead, by copies of those pieces.
        // (Whether it keeps a canvas, and whether it was just made, is settled above,
        // before the glass decides whether it frosts what the scene painted under it.)
        // Which canvas this frame goes on, if what it holds is known: one
        // the platform lends, one of the lens's two, or the kept one.
        let known: Option<(u8, usize)> = match (&frame, &l.lens, &l.kept) {
            (_, Some(lens), _) => Some((2, lens.next())),
            (Frame::Lent(which, _), None, _) => Some((1, *which)),
            (Frame::Surface(_), None, Some(_)) => Some((3, 0)),
            (Frame::Surface(_), None, None) => None,
        };
        if known.map(|k| (k.0, l.px)) != Some(l.known_as) {
            l.painted_as.clear();
            l.damage_log.clear();
            l.known_as = known.map_or((0, (0, 0)), |k| (k.0, l.px));
        }
        // Which pieces of it have to be painted again —what changed now, and
        // since that canvas was last painted— in pixels: a few boxes, not
        // one around them all, which for a bar round the edge of the screen
        // that lights up at one end and at the other is the whole screen.
        // And what changed in this frame alone, the same way (`None`, all of it).
        let mut this_frame: Option<Vec<[u32; 4]>> = None;
        let cuts: Option<Vec<[u32; 4]>> = match known {
            None => None,
            // `PLEAMAR_FULL_REPAINT=1`: every frame whole, to compare.
            Some(_) if full_repaint => None,
            // Closed, it is cleared whole: a piece left of what it showed stayed
            // in one of its frames, and the monitor alternated it with the empty one.
            Some(_) if !l.open => {
                l.painted_as.clear();
                l.damage_log.clear();
                None
            }
            Some((_, which)) => {
                let v = l.view.bounds();
                let (pw, ph) = (l.px.0 as f32, l.px.1 as f32);
                let now: Option<Vec<[f32; 4]>> = damage.map(|rects| {
                    merge_cuts(rects.iter().filter(|b| b[0] < v[2] && b[2] > v[0] && b[1] < v[3] && b[3] > v[1]).map(|b| {
                        [((b[0] - v[0]) * l.scale).floor().max(0.0), ((b[1] - v[1]) * l.scale).floor().max(0.0), ((b[2] - v[0]) * l.scale).ceil().min(pw), ((b[3] - v[1]) * l.scale).ceil().min(ph)]
                    }))
                });
                // What a glass that reads what the scene painted under it makes
                // changes as far as its frosting reaches (see below, issue 48): that
                // is what changed in this frame, and what is noted for the frames
                // after. Noted as it came, a frame of our own brought up from the
                // kept canvas got only the piece that changed, and kept an older
                // glass round it: the two frames that take turns on the monitor
                // showed it each its own way, flickering (issue 152).
                let now = match now {
                    Some(c) if with_own && l.own.is_some() => {
                        let px: Vec<[u32; 4]> = c.iter().map(|b| [b[0] as u32, b[1] as u32, (b[2] - b[0]) as u32, (b[3] - b[1]) as u32]).collect();
                        grown_for_glass(px, d, v, l.scale, l.px, &still).map(|g| g.iter().map(|b| [b[0] as f32, b[1] as f32, (b[0] + b[2]) as f32, (b[1] + b[3]) as f32]).collect())
                    }
                    c => c,
                };
                let as_px = |r: &Vec<[f32; 4]>| (r.iter().map(|b| (b[2] - b[0]) * (b[3] - b[1])).sum::<f32>() < 0.7 * pw * ph).then(|| r.iter().map(|b| [b[0] as u32, b[1] as u32, (b[2] - b[0]) as u32, (b[3] - b[1]) as u32]).collect());
                this_frame = now.as_ref().and_then(as_px);
                let frame_no = l.frame_no;
                l.frame_no += 1;
                if l.painted_as.len() <= which {
                    l.painted_as.resize(which + 1, None);
                }
                let since = l.painted_as[which];
                l.painted_as[which] = Some(frame_no);
                l.damage_log.push_back((frame_no, now));
                while l.damage_log.len() > 8 {
                    l.damage_log.pop_front();
                }
                // Everything, unless every frame since that canvas was painted is known.
                let region = since.and_then(|p| {
                    let complete = l.damage_log.front().is_some_and(|(n, _)| *n <= p + 1);
                    let mut all = Vec::new();
                    for (_, b) in l.damage_log.iter().filter(|(n, _)| *n > p) {
                        all.extend_from_slice(b.as_ref()?);
                    }
                    complete.then(|| merge_cuts(all.into_iter()))
                });
                // Most of it changed: it is painted whole, in one go.
                region.as_ref().and_then(as_px)
            }
        };
        // Our own frame brought up to date from the kept canvas: on that one,
        // only what changed now (all of it if it was just made).
        let from_kept = matches!(frame, Frame::Lent(..)) && keeps_canvas && l.kept.is_some();
        let (cuts, copies) = if from_kept { (if kept_fresh { None } else { this_frame }, cuts) } else { (cuts, None) };
        // A glass that reads what the scene painted under it (`own`) reads it
        // past its box, as far as its frosting reaches: the piece painted again
        // grows to all of that, so what it reads is this frame's. Cut to the
        // piece, `own` kept what an earlier frame had taken there, and the
        // edges of a glass over glass came out one way in whole frames and
        // another in partial ones, flickering (issue 48).
        let cuts = match cuts {
            Some(c) if with_own && l.own.is_some() => grown_for_glass(c, d, l.view.bounds(), l.scale, l.px, &still),
            c => c,
        };
        let view = frame_texture.create_view(&Default::default());
        let mut encoder = self.device.create_command_encoder(&Default::default());
        #[cfg(target_os = "linux")]
        self.record_copies(&mut encoder);
        // What the last capture of what is behind left, before painting with it.
        let scale = l.scale;
        if let Some(lens) = &mut l.lens {
            let holes = fill_box(d, l.view.bounds(), scale, l.px);
            lens.prepare(self, &self.lens, &mut encoder, scale, holes);
        }
        let backdrop_group = match l.own.as_ref().filter(|_| with_own) {
            Some(own) => &own.group,
            None => l.lens.as_ref().and_then(|x| x.group.as_ref()).unwrap_or(&self.no_backdrop_group),
        };
        // The elements that are not drawn with the rest, in order: the particles go where their
        // emitter is among the elements, with their own pipeline, and so do the groups that blend
        // another way; a picture of its own, with its texture bound; a glass that veils, after it.
        let mut marks: Vec<(u32, Draw)> = d.particle_marks.iter().map(|&(at, n)| (at, Draw::Particles(n))).collect();
        marks.extend(d.blend_marks.iter().map(|&(at, m)| (at, Draw::Blend(m))));
        marks.extend(d.picture_marks.iter().map(|&(at, page)| (at, Draw::Picture(page))));
        marks.extend(veils.iter().map(|&at| (at, Draw::Veiled)));
        marks.sort_by_key(|m| m.0);
        // The `pixel:` groups' pictures that are not painted yet, painted first.
        self.pixel_prepare(&mut encoder, d, &marks, &u, l.view.bounds());
        // (`PLEAMAR_FULL_REPAINT=1`: all with the glass's pipeline, and all of the list, to compare.)
        let plain = self.late.plain.get().filter(|_| !full_repaint);
        let in_view = l.view.bounds();
        let pass_to = |encoder: &mut wgpu::CommandEncoder, target: &wgpu::TextureView, on_layer: bool, spans: &[Range<u32>], keep: bool, scissor: Option<[u32; 4]>, erase: bool| {
            // Never beyond what was uploaded (only happens if the card could not take it all).
            let uploaded = (self.capacity.1 / PER_ELEMENT) as u32;
            let region = match scissor {
                Some([x, y, w, h]) => [in_view[0] + x as f32 / l.scale, in_view[1] + y as f32 / l.scale, in_view[0] + (x + w.max(1)) as f32 / l.scale, in_view[1] + (y + h.max(1)) as f32 / l.scale],
                None => in_view,
            };
            let draws = if full_repaint { draws_of(d, spans, uploaded, &marks, None, false) } else { draws_of(d, spans, uploaded, &marks, Some((region, l.scale)), plain.is_some()) };
            if draws.is_empty() && keep && !erase {
                return;
            }
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: if keep { wgpu::LoadOp::Load } else { wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT) }, store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if on_layer {
                // As it would be painted on the surface, to the same pixels: the layer holds a piece of it.
                // (its piece placed by the uniforms' `fit`: a viewport may not reach outside its target)
                let (at, px) = (l.layer_at, l.layer_px);
                if let Some([x, y, w, h]) = scissor {
                    let (x0, y0) = (x.saturating_sub(at.0).min(px.0 - 1), y.saturating_sub(at.1).min(px.1 - 1));
                    let (x1, y1) = ((x + w).saturating_sub(at.0).min(px.0), (y + h).saturating_sub(at.1).min(px.1));
                    pass.set_scissor_rect(x0, y0, x1.saturating_sub(x0).max(1), y1.saturating_sub(y0).max(1));
                }
            } else if let Some([x, y, w, h]) = scissor {
                pass.set_scissor_rect(x, y, w.max(1), h.max(1));
            }
            // The piece painted again starts empty, as a whole frame does:
            // drawing its translucent parts on top of what was there adds them
            // up frame after frame (the edge of Marea, flickering).
            if erase {
                pass.set_pipeline(&self.erase);
                pass.draw(0..3, 0..1);
            }
            pass.set_bind_group(0, &self.scene_group, &[]);
            pass.set_bind_group(1, if on_layer { &self.no_layers_group } else { &l.layer_group }, &[]);
            pass.set_bind_group(2, if on_layer { &l.layer_uniforms.1 } else { &l.uniform_group }, &[]);
            pass.set_bind_group(3, backdrop_group, &[]);
            // Which of the two that paint elements is set, not to set it again; and which
            // picture's group is bound in place of the scene's (`None`: the scene's).
            let mut set = None;
            let mut picture: Option<u32> = None;
            for (range, how) in draws {
                // A picture's group is only for its own element: anything else reads the scene's.
                if !matches!(how, Draw::Picture(_)) && picture.take().is_some() {
                    pass.set_bind_group(0, &self.scene_group, &[]);
                }
                let elements = match how {
                    Draw::Plain => plain.unwrap_or(&self.pipeline),
                    _ => &self.pipeline,
                };
                if matches!(how, Draw::Glass | Draw::Plain | Draw::Picture(_)) && set != Some(elements) {
                    pass.set_pipeline(elements);
                    set = Some(elements);
                }
                match how {
                    Draw::Glass | Draw::Plain => pass.draw(0..6, range),
                    Draw::Particles(count) => {
                        if let Some([particles, ..]) = self.late.get() {
                            pass.set_pipeline(particles);
                            pass.draw(0..6, range.start * PARTICLE_SLOTS..range.start * PARTICLE_SLOTS + count);
                            set = None;
                        }
                    }
                    // A glass over what the scene painted: that, frosted in its place, then the glass.
                    Draw::Veiled => {
                        for pipeline in self.veil.iter().chain([&self.pipeline]) {
                            pass.set_pipeline(pipeline);
                            pass.draw(0..6, range.clone());
                        }
                        set = Some(&self.pipeline);
                    }
                    // A `pixel:` group's, the one of what it holds now (`pixel_prepare`): each its own texture,
                    // bound every time; the scene's comes back only before something that reads it.
                    Draw::Picture(PIXEL_PAGE) => {
                        let group = self.pixel.borrow().drawn.get(&range.start).and_then(|key| self.pixel.borrow().entries.get(key).map(|p| p.group.clone()));
                        if let Some(group) = group {
                            pass.set_bind_group(0, &group, &[]);
                            picture = Some(PIXEL_PAGE);
                            pass.draw(0..6, range);
                        }
                    }
                    // A picture of its own, with its texture bound: the next of the same page,
                    // right after it, finds it bound.
                    Draw::Picture(page) => {
                        if let Some((.., group)) = self.pictures.get(&page) {
                            if picture != Some(page) {
                                pass.set_bind_group(0, group, &[]);
                                picture = Some(page);
                            }
                            pass.draw(0..6, range);
                        }
                    }
                    Draw::Blend(m) => {
                        if let Some([_, screen, multiply]) = self.late.get() {
                            pass.set_pipeline(if m == 2 { screen } else { multiply });
                            pass.draw(0..6, range);
                            set = None;
                        }
                    }
                }
            }
        };
        // Everything in order, and each group with opacity or effects painted
        // into its layer right before the stretch that blends it: they share
        // a few, so there can be as many as the scene wants and they cost the
        // memory of at most `LAYER_SLOTS`. The target is cleared once, at the
        // start; the following stretches paint on top of it.
        let target = match (&l.lens, &l.kept) {
            // With a lens, on its canvas, which is then copied to the screen: one
            // has to know exactly what was painted to unmix what is behind.
            (Some(lens), _) => lens.canvas(),
            (None, Some(kept)) if keeps_canvas => &kept.1,
            _ => &view,
        };
        // Closed, it is cleared: transparent and nothing on top. Painting what
        // is in the draw list will not do, because it closes in the middle of
        // a frame —the draw list was composed while it was still open— and
        // that frame stayed forever: in Marea, a piece of the little ball about
        // to come out through the edge.
        // Each piece painted again on its own, cut to its box; or all of it, once.
        let pieces: Vec<Option<[u32; 4]>> = match &cuts {
            Some(c) if !c.is_empty() => c.iter().copied().map(Some).collect(),
            Some(_) => vec![Some([0, 0, 0, 0])],
            None => vec![None],
        };
        for scissor in pieces {
            let total = if l.open { d.element_count() as u32 } else { 0 };
            let groups: &[(Range<u32>, usize)] = if l.open { &d.offscreen_groups } else { &[] };
            let mut from = 0u32;
            // Painting a piece of it, the rest of what it held stays.
            let mut keep = scissor.is_some();
            // The first pass onto the target empties the piece it paints (if there is one: with
            // nothing to paint, the corner pixel was emptied for it).
            let mut erase = keep && scissor != Some([0, 0, 0, 0]);
            // Nothing to paint again: what that buffer holds is already this frame.
            let (total, groups): (u32, &[(Range<u32>, usize)]) = if scissor == Some([0, 0, 0, 0]) { (0, &[]) } else { (total, groups) };
            // Where it is painted, in the scene's plane: the piece that changed if
            // only that is painted again, else all of the view. A group that does
            // not touch it needs no layer: whatever of it could show is cut away.
            let v = l.view.bounds();
            let region = match scissor {
                Some([x, y, w, h]) => [v[0] + x as f32 / l.scale, v[1] + y as f32 / l.scale, v[0] + (x + w) as f32 / l.scale, v[1] + (y + h) as f32 / l.scale],
                None => v,
            };
            // What goes straight onto the target is gathered into as few passes as
            // there are layers painted in between: a pass costs wgpu more than its draws.
            let mut onto: Vec<Range<u32>> = Vec::new();
            // On a monitor of pleamar-wm's own, right before each glass, what has
            // been painted so far is taken as what is behind it: only where there
            // is glass, and only in the piece painted again. A few times a frame at
            // most; past that, a glass bends what the one before it saw.
            // On a surface whose glass is over something of its own, the same,
            // over what the capture says is behind the surface.
            // Where a glass is, in real pixels of the sheet, with the margin its
            // frosting reads: only that is taken for it.
            let own = l.own.as_ref().filter(|_| with_own);
            let behind = l.lens.as_ref().and_then(|x| x.background());
            let (view_origin, sc) = (l.view.bounds(), l.scale);
            let own_region = |at: &mut dyn Iterator<Item = u32>| -> Option<(u32, u32, u32, u32)> {
                let own = own?;
                let (pw, ph) = (own.at.get().0 + own.px.0, own.at.get().1 + own.px.1);
                let m = crate::lens::margin();
                let b = at.filter(|k| (*k as usize) < d.element_count()).map(|k| {
                    let e = &d.elements[k as usize * PER_ELEMENT + 4..k as usize * PER_ELEMENT + 8];
                    [e[0] - view_origin[0] - m, e[1] - view_origin[1] - m, e[2] - view_origin[0] + m, e[3] - view_origin[1] + m]
                }).reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])])?;
                let mut r = [((b[0] * sc).floor().max(0.0) as u32).min(pw), ((b[1] * sc).floor().max(0.0) as u32).min(ph), ((b[2] * sc).ceil().max(0.0) as u32).min(pw), ((b[3] * sc).ceil().max(0.0) as u32).min(ph)];
                if let Some([x, y, w, h]) = scissor {
                    r = [r[0].max(x), r[1].max(y), r[2].min(x + w), r[3].min(y + h)];
                }
                (r[2] > r[0] && r[3] > r[1]).then(|| (r[0], r[1], r[2] - r[0], r[3] - r[1]))
            };
            let mut marks: Vec<u32> = if own.is_some() { d.glass_marks.iter().copied().filter(|k| !still.iter().any(|s| s.0 == *k)).collect() } else { Vec::new() };
            marks.sort_unstable();
            marks.dedup();
            // Whether something was painted on the target since it was last taken, and how many times it was.
            let (mut dirty, mut taken) = (true, 0u32);
            // `then_take`: and after it, take it (a group with glass inside comes next).
            // What is taken, noted: each glass that reads only there has what is under it, and one
            // that reads there something taken before has it no more.
            let note = |own: &crate::lens::Own, (x, y, w, h): (u32, u32, u32, u32), these: &mut dyn Iterator<Item = u32>| {
                let these: Vec<u32> = these.collect();
                let mut held = own.held.borrow_mut();
                held.retain(|(_, g)| g[0] >= x + w || g[2] <= x || g[1] >= y + h || g[3] <= y);
                held.extend(reaches.iter().filter(|(k, g)| these.contains(k) && g[0] >= x && g[1] >= y && g[2] <= x + w && g[3] <= y + h));
            };
            let mut flush = |encoder: &mut wgpu::CommandEncoder, ranges: &[Range<u32>], keep: &mut bool, erase: &mut bool, then_take: Option<&Range<u32>>| {
                let mut batch: Vec<Range<u32>> = Vec::new();
                let paint = |encoder: &mut wgpu::CommandEncoder, batch: &mut Vec<Range<u32>>, keep: &mut bool, erase: &mut bool, dirty: &mut bool| {
                    // The piece painted again is emptied before anything is taken from it,
                    // even with nothing to draw before: a glass whose first take came before
                    // any draw in the piece (what is under it, in a group's layer) took
                    // the last frame's —the glass already on it— and frosted that into a
                    // flat grey card (issue 152). A whole frame was cleared by its first pass.
                    if !batch.is_empty() || !*keep || *erase {
                        pass_to(encoder, target, false, batch, *keep, scissor, *erase);
                        *dirty |= !batch.is_empty();
                        (*keep, *erase) = (true, false);
                        batch.clear();
                    }
                };
                for r in ranges {
                    let mut start = r.start;
                    for &m in marks.iter().filter(|m| **m >= r.start && **m < r.end) {
                        if m > start {
                            batch.push(start..m);
                            start = m;
                        }
                        // The last time it can, it takes what every glass still to come is on.
                        let last = taken + 1 == MOST_TAKEN;
                        let mut these = marks.iter().copied().filter(|k| *k == m || (last && *k > m));
                        if let (Some(own), Some(region)) = (own.filter(|_| taken < MOST_TAKEN), own_region(&mut these)) {
                            paint(encoder, &mut batch, keep, erase, &mut dirty);
                            own.take(self, &self.lens, encoder, target, behind, region, l.scale);
                            note(own, region, &mut std::iter::once(m));
                            (dirty, taken) = (false, taken + 1);
                        }
                    }
                    if r.end > start {
                        batch.push(start..r.end);
                    }
                }
                paint(encoder, &mut batch, keep, erase, &mut dirty);
                if let Some(span) = then_take.filter(|_| taken < MOST_TAKEN) {
                    let last = taken + 1 == MOST_TAKEN;
                    if let (Some(own), Some(region)) = (own, own_region(&mut marks.iter().copied().filter(|m| span.contains(m) || (last && *m >= span.start)))) {
                        own.take(self, &self.lens, encoder, target, behind, region, l.scale);
                        note(own, region, &mut marks.iter().copied().filter(|m| span.contains(m)));
                        (dirty, taken) = (false, taken + 1);
                    }
                }
            };
            // A batch at a time (see `DrawList::share_layers`): what comes before
            // it onto the target, then its groups onto their layers, one pass a
            // layer; what is between them and their blends go onto the target
            // with whatever comes next.
            let batches: &[usize] = if groups.is_empty() { &[] } else { &d.layer_batches };
            for (b, &first) in batches.iter().enumerate() {
                let members = &groups[first..batches.get(b + 1).copied().unwrap_or(groups.len())];
                // The element that blends each comes right after its span: if that one
                // falls in the region, the layer is needed, even if what is inside does not.
                let painted: Vec<&(Range<u32>, usize)> = members.iter().filter(|(span, layer)| l.layers as usize > *layer && d.blends(span) && d.touches_view(&(span.start..(span.end + 1).min(total)), region)).collect();
                onto.push(from..members[0].0.start);
                if !painted.is_empty() {
                    onto.retain(|r| !r.is_empty());
                    // A glass inside one (alone in its batch) bends what is on the target under the group.
                    let glass_inside = painted.iter().find(|(span, _)| marks.iter().any(|m| span.contains(m))).map(|(span, _)| span);
                    if !onto.is_empty() || !keep || glass_inside.is_some() {
                        flush(&mut encoder, &onto, &mut keep, &mut erase, glass_inside);
                        onto.clear();
                    }
                    for (k, view) in l.layer_views.iter().enumerate().take(l.layers as usize) {
                        let spans: Vec<Range<u32>> = painted.iter().filter(|(_, layer)| *layer == k).map(|(span, _)| span.clone()).collect();
                        if !spans.is_empty() {
                            // Painting a piece of the target, the layer is needed only
                            // there, and as far as a blur or a glow reaches around it.
                            // A shader of the scene's may read the group anywhere: whole.
                            let cut = scissor.and_then(|[x, y, w, h]| {
                                let mut reach = 0.0f32;
                                for span in &spans {
                                    let at = span.end as usize * PER_ELEMENT;
                                    let e = d.elements.get(at..at + PER_ELEMENT)?;
                                    if e[40] > 0.5 {
                                        return None;
                                    }
                                    reach = reach.max(blur_spill(e[20]).max(e[21]));
                                }
                                let m = (reach * l.scale).ceil() as u32 + 2;
                                let (x0, y0) = (x.saturating_sub(m), y.saturating_sub(m));
                                let (x1, y1) = ((x + w + m).min(l.px.0), (y + h + m).min(l.px.1));
                                Some([x0, y0, x1.saturating_sub(x0), y1.saturating_sub(y0)])
                            });
                            pass_to(&mut encoder, view, true, &spans, false, cut, false);
                            // Those blurred, blurred in place before they are blended.
                            for span in &spans {
                                let at = span.end as usize * PER_ELEMENT;
                                let Some(e) = d.elements.get(at..at + PER_ELEMENT) else { continue };
                                if e[20] * l.scale < 0.5 {
                                    continue;
                                }
                                let Some(b) = d.painted_by(span) else { continue };
                                let spill = blur_spill(e[20]);
                                let o = l.view.bounds();
                                let px = |x: f32, origin: f32, up: bool| (if up { ((x - origin) * l.scale).ceil() } else { ((x - origin) * l.scale).floor() }) as i32;
                                let mut area = [px(b[0] - spill, o[0], false), px(b[1] - spill, o[1], false), px(b[2] + spill, o[0], true), px(b[3] + spill, o[1], true)];
                                // Only where the layer was painted this frame.
                                if let Some([x, y, w, h]) = cut {
                                    area = [area[0].max(x as i32), area[1].max(y as i32), area[2].min((x + w) as i32), area[3].min((y + h) as i32)];
                                }
                                // In the layer's pixels, and never past the surface's edge.
                                let (ax, ay) = (l.layer_at.0 as i32, l.layer_at.1 as i32);
                                area = [area[0].max(0) - ax, area[1].max(0) - ay, area[2].min(l.px.0 as i32) - ax, area[3].min(l.px.1 as i32) - ay];
                                if !self.effects_off {
                                    self.soften.run(&self.device, &self.queue, &mut encoder, &l.soft, view, area, e[20] * l.scale * 0.5);
                                }
                            }
                        }
                    }
                }
                for pair in members.windows(2) {
                    onto.push(pair[0].0.end..pair[1].0.start);
                }
                from = members[members.len() - 1].0.end;
            }
            onto.push(from..total);
            onto.retain(|r| !r.is_empty());
            flush(&mut encoder, &onto, &mut keep, &mut erase, None);
        }
        if let Some(lens) = &mut l.lens {
            lens.copy_to(&mut encoder, frame_texture);
        } else if let Some(kept) = l.kept.as_ref().filter(|_| keeps_canvas) {
            let (w, h) = (l.px.0.min(frame_texture.width()), l.px.1.min(frame_texture.height()));
            match copies.as_ref().filter(|_| from_kept) {
                // Our own frame: only what it lacks.
                Some(pieces) => {
                    for &[x, y, pw, ph] in pieces {
                        let (pw, ph) = (pw.min(w.saturating_sub(x)), ph.min(h.saturating_sub(y)));
                        if pw > 0 && ph > 0 {
                            let at = wgpu::Origin3d { x, y, z: 0 };
                            encoder.copy_texture_to_texture(
                                wgpu::TexelCopyTextureInfo { origin: at, ..kept.0.as_image_copy() },
                                wgpu::TexelCopyTextureInfo { origin: at, ..frame_texture.as_image_copy() },
                                wgpu::Extent3d { width: pw, height: ph, depth_or_array_layers: 1 },
                            );
                        }
                    }
                }
                None => encoder.copy_texture_to_texture(kept.0.as_image_copy(), frame_texture.as_image_copy(), wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 }),
            }
        }
        let t1 = timing.then(std::time::Instant::now);
        let commands = encoder.finish();
        let t2 = timing.then(std::time::Instant::now);
        let index = self.queue.submit(Some(commands));
        let sent = Sent::after(&self.queue);
        self.last_submission.replace(Some(sent.clone()));
        let t3 = timing.then(std::time::Instant::now);
        // `PLEAMAR_GPU_TIME=1`: how long the card takes to paint it, waiting for it
        // (only to measure: it holds the render meanwhile).
        if gpu_time_enabled() {
            sent.wait(&self.device, std::time::Duration::from_secs(1));
            let ms = t3.map_or(0.0, |t| t.elapsed().as_secs_f32() * 1000.0);
            GPU_TIME.with(|c| {
                let (sum, n) = c.get();
                let (sum, n) = (sum + ms, n + 1);
                if n >= 120 {
                    println!("timing · the card takes {:.2} ms to paint a frame of {}×{}", sum / n as f32, l.px.0, l.px.1);
                    c.set((0.0, 0));
                } else {
                    c.set((sum, n));
                }
            });
        }
        match frame {
            Frame::Surface(frame) => {
                if request_frame {
                    l.window.request_frame();
                }
                if l.lens.is_some() {
                    l.window.before_swapchain_frame();
                }
                self.queue.present(frame);
            }
            Frame::Lent(which, _) => {
                if request_frame {
                    l.window.request_frame();
                }
                // What the compositor is told changed: those pieces, none if
                // nothing did, all of it if they are not known.
                if let Target::Frames(frames) = &mut l.target {
                    frames.present_pieces(which, index, &self.device, &self.queue, cuts.as_deref());
                }
            }
        }
        if let (Some(t0), Some(t1), Some(t2), Some(t3)) = (t0, t1, t2, t3) {
            let ms = |a: std::time::Instant, b: std::time::Instant| b.duration_since(a).as_secs_f32() * 1000.0;
            TIMING.with(|c| {
                let mut v = c.get();
                v.0 += ms(t0, t1);
                v.1 += ms(t1, t2);
                v.2 += ms(t2, t3);
                v.3 += t3.elapsed().as_secs_f32() * 1000.0;
                v.4 += 1.0;
                // How much of the surface was painted again: a piece, or all of it.
                v.5 += cuts.as_ref().map_or(1.0, |c| c.iter().map(|[_, _, w, h]| *w as f32 * *h as f32).sum::<f32>() / (l.px.0 as f32 * l.px.1 as f32).max(1.0));
                if v.4 >= 300.0 {
                    println!("timing · acquire {:.2} · record {:.2} · finish {:.2} · submit+present {:.2} ms · painted again {:.0} % of the pixels", v.0 / v.4, v.1 / v.4, v.2 / v.4, v.3 / v.4, 100.0 * v.5 / v.4);
                    // What it takes up on the card: what is really requested, not the blocks the allocator reserves.
                    if let Some(r) = self.device.generate_allocator_report() {
                        println!("timing · card memory: {:.1} MB in use ({:.1} MB reserved)", r.total_allocated_bytes as f64 / 1e6, r.total_reserved_bytes as f64 / 1e6);
                    }
                    v = (0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
                }
                c.set(v);
            });
        }
        true
    }
}

/// How a stretch of elements is drawn (`draws_of`).
#[derive(Clone, Copy, PartialEq, Debug)]
enum Draw {
    /// With the elements' pipeline, the one that knows of glass.
    Glass,
    /// With the one that does not (`Late::plain`).
    Plain,
    /// An emitter's, how many.
    Particles(u32),
    /// Blended another way: 2 screen, 3 multiply.
    Blend(u8),
    /// A picture of its own, which.
    Picture(u32),
    /// A glass, after what the scene painted under it is frosted in place.
    Veiled,
}

/// With fewer elements than this between two that are drawn the same way, those go too: they paint
/// nothing —they are out of the region—, and cost the card less than another draw.
const DRAWN_TOGETHER: u32 = 16;
/// From how many real pixels painted an element that is not glass is worth changing to the pipeline
/// without it, in the middle of a stretch of glass.
const WORTH_PLAIN: f32 = 128.0 * 128.0;

/// What has to be drawn of these spans of elements, in order: each stretch of them that touches the
/// region (in the scene's plane, and the real pixels to a unit of it; `None`, all of them), with
/// the `marks` —those that are drawn in their own way— where they are. An element paints nothing
/// out of its box, whatever its shadow, its border or its blur: the box holds them. Only an
/// emitter's particles fly out of it, so they are always drawn. With `plain`, what is not glass is
/// told apart.
fn draws_of(d: &DrawList, spans: &[Range<u32>], uploaded: u32, marks: &[(u32, Draw)], region: Option<([f32; 4], f32)>, plain: bool) -> Vec<(Range<u32>, Draw)> {
    let mut out: Vec<(Range<u32>, Draw)> = Vec::new();
    for t in spans.iter().map(|t| t.start.min(uploaded)..t.end.min(uploaded)).filter(|t| !t.is_empty()) {
        let first = out.len();
        let mut marks = marks[marks.partition_point(|m| m.0 < t.start)..].iter().take_while(|m| m.0 < t.end).peekable();
        for (k, e) in t.clone().zip(d.elements[t.start as usize * PER_ELEMENT..].chunks_exact(PER_ELEMENT)) {
            let painted = match region {
                // Half a unit more on each side: what a box loses to rounding is not missed.
                Some((r, scale)) => {
                    if e[4] - 0.5 < r[2] && e[6] + 0.5 > r[0] && e[5] - 0.5 < r[3] && e[7] + 0.5 > r[1] {
                        (e[6].min(r[2]) - e[4].max(r[0])).max(0.0) * (e[7].min(r[3]) - e[5].max(r[1])).max(0.0) * scale * scale
                    } else {
                        -1.0
                    }
                }
                None => f32::MAX,
            };
            let mut marked = false;
            while let Some((_, how)) = marks.next_if(|m| m.0 == k) {
                marked = true;
                if painted >= 0.0 || matches!(how, Draw::Particles(_)) {
                    out.push((k..k + 1, *how));
                }
            }
            if marked || painted < 0.0 {
                continue;
            }
            let glass = e[0] == 0.0 && e[40] > 0.0;
            let before = out.len() > first;
            match out.last_mut() {
                // With the stretch before, if it is near and what paints it paints this: the glass's
                // pipeline paints anything, so a little that is not glass does not change it.
                Some((r, how)) if before && k - r.end < DRAWN_TOGETHER && (*how == Draw::Glass && (glass || !plain || painted < WORTH_PLAIN) || *how == Draw::Plain && !glass) => r.end = k + 1,
                _ => out.push((k..k + 1, if glass || !plain { Draw::Glass } else { Draw::Plain })),
            }
        }
    }
    out
}

/// At most this many pieces are painted again in a frame: each one is a
/// pass over the draw list.
const MOST_CUTS: usize = 4;

/// The boxes that changed (x0, y0, x1, y1), as a few: those that overlap or
/// almost —less than a 64 × 64 square is painted for nothing by joining
/// them— become one, and while there are more than `MOST_CUTS`, the two that
/// cost least to join are joined.
/// The pieces painted again (`[x, y, w, h]`, real pixels of the sheet), each
/// grown to the whole of every glass it touches and as far as that glass reads
/// around it (`lens::MARGIN`), until none grows more; and merged where they
/// meet. `None`: most of the sheet, painted whole.
///
/// Before each glass, what has been painted so far is taken (`own`), in the
/// piece painted again, and the glass reads it (sharp and frosted) past the
/// piece too, where `own` holds what an earlier frame took, at another point
/// of the frame. A glass painted again whole, with all it reads, reads only
/// this frame's. (Growing a piece only by the glasses drawn over the first one
/// around it was tried, and still flickered.)
/// The box (real pixels of a surface of `px`: x0, y0, x1, y1) the layers of its groups have to hold:
/// what each paints, as far as its blur spills, and where its layer is blended from, with a couple of
/// pixels round it. All of the surface with one that is read between its pixels —a glow, a shader of the
/// scene's: where they fall is a fraction of the layer's size, and another size rounds it a hair away—,
/// and with particles inside, which fly out of any box.
fn layers_box(d: &DrawList, view: [f32; 4], scale: f32, px: (u32, u32)) -> [u32; 4] {
    let mut all: Option<[f32; 4]> = None;
    for (span, _) in d.offscreen_groups.iter().filter(|(span, _)| d.blends(span) && d.touches_view(&(span.start..span.end + 1), view)) {
        let e = &d.elements[span.end as usize * PER_ELEMENT..(span.end as usize + 1) * PER_ELEMENT];
        if e[21] > 0.0 || e[40] > 0.0 || d.particle_marks.iter().any(|(at, _)| span.contains(at)) {
            return [0, 0, px.0, px.1];
        }
        all = Some(union(all, [e[4], e[5], e[6], e[7]]));
        if let Some(b) = d.painted_by(span) {
            let spill = blur_spill(e[20]);
            all = Some(union(all, [b[0] - spill, b[1] - spill, b[2] + spill, b[3] + spill]));
        }
    }
    let Some(b) = all else { return [0; 4] };
    let down = |v: f32, o: f32| (((v - o) * scale).floor() - 2.0).max(0.0) as u32;
    let up = |v: f32, o: f32| (((v - o) * scale).ceil() + 2.0).max(0.0) as u32;
    [down(b[0], view[0]).min(px.0), down(b[1], view[1]).min(px.1), up(b[2], view[0]).min(px.0), up(b[3], view[1]).min(px.1)]
}

/// The box (real pixels: x0, y0, x1, y1) that holds every glass of the
/// drawing with the margin its frosting reads, on a surface of `px`.
fn glass_reach_box(d: &DrawList, view: [f32; 4], scale: f32, px: (u32, u32)) -> Option<[u32; 4]> {
    let m = crate::lens::margin();
    let b = d.glass_marks.iter().map(|k| *k as usize).filter(|k| *k < d.element_count()).map(|k| {
        let e = &d.elements[k * PER_ELEMENT + 4..k * PER_ELEMENT + 8];
        [e[0] - view[0] - m, e[1] - view[1] - m, e[2] - view[0] + m, e[3] - view[1] + m]
    }).reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])])?;
    let r = [((b[0] * scale).floor().max(0.0) as u32).min(px.0), ((b[1] * scale).floor().max(0.0) as u32).min(px.1), ((b[2] * scale).ceil().max(0.0) as u32).min(px.0), ((b[3] * scale).ceil().max(0.0) as u32).min(px.1)];
    (r[2] > r[0] && r[3] > r[1]).then_some(r)
}

/// Each glass on a surface of `px` (by its mark), in the order they are drawn, and the box of it
/// (real pixels: x0, y0, x1, y1) it reads what is under it in: its own, with the margin its frosting reads.
fn glass_reaches(d: &DrawList, view: [f32; 4], scale: f32, px: (u32, u32)) -> Vec<(u32, [u32; 4])> {
    let m = crate::lens::margin();
    let (pw, ph) = (px.0 as f32, px.1 as f32);
    let mut marks: Vec<u32> = d.glass_marks.iter().copied().filter(|k| (*k as usize) < d.element_count()).collect();
    marks.sort_unstable();
    marks.dedup();
    marks
        .into_iter()
        .map(|k| {
            let e = &d.elements[k as usize * PER_ELEMENT + 4..k as usize * PER_ELEMENT + 8];
            (k, [((e[0] - view[0] - m) * scale).floor().max(0.0), ((e[1] - view[1] - m) * scale).floor().max(0.0), ((e[2] - view[0] + m) * scale).ceil().min(pw), ((e[3] - view[1] + m) * scale).ceil().min(ph)])
        })
        .filter(|(_, g)| g[2] > g[0] && g[3] > g[1])
        .map(|(k, g)| (k, [g[0] as u32, g[1] as u32, g[2] as u32, g[3] as u32]))
        .collect()
}

/// The glasses whose taken background (`held`: for which of them, and where) is still what is under
/// them: they are where they were, nothing drawn before them changed where they read it, and no other
/// glass reads there (what is kept is one picture, and the last to take it has it).
fn still_under(d: &DrawList, all: &[(u32, [u32; 4])], held: &[(u32, [u32; 4])], damage: &[[f32; 4]], of: &[u32], view: [f32; 4], scale: f32) -> Vec<(u32, [u32; 4])> {
    // With more glasses than times it is taken, some see what another took.
    if all.len() > MOST_TAKEN as usize {
        return Vec::new();
    }
    let meet = |a: &[u32; 4], b: &[u32; 4]| a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3];
    // Those inside a group on a layer are taken at once: the box round them all.
    let taken_with = |k: u32, g: [u32; 4]| {
        let Some((span, _)) = d.offscreen_groups.iter().find(|(span, _)| span.contains(&k)) else { return g };
        all.iter().filter(|(k, _)| span.contains(k)).fold(g, |a, (_, b)| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])])
    };
    all.iter()
        .filter(|(k, g)| {
            held.contains(&(*k, *g))
                && all.iter().all(|(other, o)| other == k || !meet(g, &taken_with(*other, *o)))
                && damage.iter().enumerate().all(|(i, b)| {
                    // (One of no element that is known, a window's new image, may be under any.)
                    of.get(i).is_some_and(|of| of >= k) || {
                        let b = [(b[0] - view[0]) * scale - 1.0, (b[1] - view[1]) * scale - 1.0, (b[2] - view[0]) * scale + 1.0, (b[3] - view[1]) * scale + 1.0];
                        b[0] >= g[2] as f32 || b[2] <= g[0] as f32 || b[1] >= g[3] as f32 || b[3] <= g[1] as f32
                    }
                })
        })
        .copied()
        .collect()
}

/// How many times a frame what is under the glass is taken, at most: the last one, for all those still to come.
const MOST_TAKEN: u32 = 6;

/// From what size (logical pixels, each way) something on a glass leaves a hole in what is known behind that
/// the frosting does not fill by itself. A letter's strokes never do.
const BIG_ON_GLASS: f32 = 24.0;

/// The box, in real pixels of the surface, round the glasses that this frame needs what is unknown behind them
/// filled for before it is frosted (`lens::Fill`), with the margin the frosting reads: those with `dome:` (#158),
/// which look towards the middle of their shape, inside their box; and those with something big drawn on them,
/// a picture, a card. `None`: there is none.
fn fill_box(d: &DrawList, view: [f32; 4], scale: f32, px: (u32, u32)) -> Option<(u32, u32, u32, u32)> {
    let m = crate::lens::margin();
    let b = d
        .glass_marks
        .iter()
        .map(|k| *k as usize)
        .filter(|k| *k < d.element_count())
        .map(|k| (k, &d.elements[k * PER_ELEMENT..(k + 1) * PER_ELEMENT]))
        // A shape (`e[0]` 0) with a dome (`glass2.w`, see `glass_options`): as the shader, `want_dome`.
        .filter(|(k, e)| e[0] == 0.0 && e[55].abs() > 0.0005 || big_on(d, *k, e))
        .map(|(_, e)| [e[4] - view[0] - m, e[5] - view[1] - m, e[6] - view[0] + m, e[7] - view[1] + m])
        .reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])])?;
    let r = [
        ((b[0] * scale).floor().max(0.0) as u32).min(px.0),
        ((b[1] * scale).floor().max(0.0) as u32).min(px.1),
        ((b[2] * scale).ceil().max(0.0) as u32).min(px.0),
        ((b[3] * scale).ceil().max(0.0) as u32).min(px.1),
    ];
    (r[2] > r[0] && r[3] > r[1]).then(|| (r[0], r[1], r[2] - r[0], r[3] - r[1]))
}

/// Whether something big is drawn on glass `k` (its element, `glass`), opaque enough to hide what is behind: over
/// the little a glass lets through, a quarter is. (Another glass on it is not: it lets through as much.)
fn big_on(d: &DrawList, k: usize, glass: &[f32]) -> bool {
    d.elements.chunks_exact(PER_ELEMENT).enumerate().skip(k + 1).any(|(j, e)| {
        e[3] > 0.2
            && e[6].min(glass[6]) - e[4].max(glass[4]) >= BIG_ON_GLASS
            && e[7].min(glass[7]) - e[5].max(glass[5]) >= BIG_ON_GLASS
            && !d.glass_marks.contains(&(j as u32))
    })
}

/// (Those `still` have what they read from before, and no piece grows for them.)
fn grown_for_glass(cuts: Vec<[u32; 4]>, d: &DrawList, view: [f32; 4], scale: f32, px: (u32, u32), still: &[(u32, [u32; 4])]) -> Option<Vec<[u32; 4]>> {
    let (pw, ph) = (px.0 as f32, px.1 as f32);
    let reach: Vec<[f32; 4]> = glass_reaches(d, view, scale, px).into_iter().filter(|g| !still.iter().any(|s| s.0 == g.0)).map(|(_, g)| [g[0] as f32, g[1] as f32, g[2] as f32, g[3] as f32]).collect();

    let meet = |a: &[f32; 4], b: &[f32; 4]| a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3];
    let union = |a: [f32; 4], b: &[f32; 4]| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])];
    let mut boxes: Vec<[f32; 4]> = cuts.iter().map(|c| [c[0] as f32, c[1] as f32, (c[0] + c[2]) as f32, (c[1] + c[3]) as f32]).collect();
    // A box that grows may reach another glass, or another box: again, a
    // few times at most (each time something joins, there is one less).
    for _ in 0..16 {
        let mut grew = false;
        for b in boxes.iter_mut() {
            for g in &reach {
                if meet(b, g) && !(g[0] >= b[0] && g[1] >= b[1] && g[2] <= b[2] && g[3] <= b[3]) {
                    *b = union(*b, g);
                    grew = true;
                }
            }
        }
        let mut merged: Vec<[f32; 4]> = Vec::with_capacity(boxes.len());
        for b in boxes {
            match merged.iter_mut().find(|o| meet(o, &b)) {
                Some(o) => {
                    *o = union(*o, &b);
                    grew = true;
                }
                None => merged.push(b),
            }
        }
        boxes = merged;
        if !grew {
            break;
        }
    }
    let area: f32 = boxes.iter().map(|b| (b[2] - b[0]) * (b[3] - b[1])).sum();
    (area < 0.7 * pw * ph).then(|| boxes.iter().map(|b| [b[0] as u32, b[1] as u32, (b[2] - b[0]) as u32, (b[3] - b[1]) as u32]).collect())
}

fn merge_cuts(rects: impl Iterator<Item = [f32; 4]>) -> Vec<[f32; 4]> {
    let area = |b: &[f32; 4]| (b[2] - b[0]).max(0.0) * (b[3] - b[1]).max(0.0);
    let join = |a: &[f32; 4], b: &[f32; 4]| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])];
    let mut out: Vec<[f32; 4]> = Vec::new();
    for r in rects.filter(|b| b[2] > b[0] && b[3] > b[1]) {
        out.push(r);
        loop {
            let mut best: Option<(f32, usize, usize)> = None;
            for i in 0..out.len() {
                for j in i + 1..out.len() {
                    let cost = area(&join(&out[i], &out[j])) - area(&out[i]) - area(&out[j]);
                    if best.is_none_or(|b| cost < b.0) {
                        best = Some((cost, i, j));
                    }
                }
            }
            match best {
                Some((cost, i, j)) if cost < 4096.0 || out.len() > MOST_CUTS => {
                    out[i] = join(&out[i], &out[j]);
                    out.swap_remove(j);
                }
                _ => break,
            }
        }
    }
    out
}

/// The texture a frame is painted in: the swapchain's, or one lent by the platform.
enum Frame {
    Surface(wgpu::SurfaceTexture),
    Lent(usize, wgpu::Texture),
}

fn gpu_time_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("PLEAMAR_GPU_TIME").is_some() && timing_enabled())
}

thread_local! {
    static GPU_TIME: std::cell::Cell<(f32, u32)> = const { std::cell::Cell::new((0.0, 0)) };
}

/// `PLEAMAR_TIMING=1`: read once, not on every frame of every sheet.
pub fn timing_enabled() -> bool {
    static TIMING: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *TIMING.get_or_init(|| std::env::var_os("PLEAMAR_TIMING").is_some())
}

thread_local! {
    static TIMING: std::cell::Cell<(f32, f32, f32, f32, f32, f32)> = const { std::cell::Cell::new((0.0, 0.0, 0.0, 0.0, 0.0, 0.0)) };
}

impl Sheet {
    /// What the time a capture takes to come back counts from: when it was asked, or, where the
    /// platform sends it only once the frame has reached the compositor, when it went (now, while it waits).
    pub fn capture_since(&self) -> std::time::Instant {
        match self.window.capture_sent() {
            None => self.capture_asked,
            Some(None) => std::time::Instant::now(),
            Some(Some(t)) => t.max(self.capture_asked),
        }
    }

    /// Its monitor's refresh in mHz, for pacing: 60 Hz where the compositor
    /// does not tell it (a headless output says 0, and a period of 1 mHz put
    /// the render to sleep for a thousand seconds after its first frame).
    pub fn pace_mhz(&self) -> i32 {
        if self.mhz > 0 { self.mhz } else { 60_000 }
    }

    /// Its size in pixels.
    pub fn px(&self) -> (u32, u32) {
        self.px
    }

    /// Where the mouse gets in. The rest of the surface, even if it is its
    /// own, lets the click through to what is underneath.
    pub fn update_input_region(&self, rects: &[[i32; 4]]) {
        self.window.update_input_region(&self.zoomed(rects));
    }

    /// Whether it can show nothing without frames of its own (`Frames::rest`).
    pub fn can_rest(&self) -> bool {
        matches!(&self.target, Target::Frames(f) if f.can_rest())
    }

    /// Of those, where what is below gets the press first (`yields:`).
    pub fn update_yielding_region(&self, rects: &[[i32; 4]]) {
        self.window.update_yielding_region(&self.zoomed(rects));
    }

    /// Boxes in the scene's units on this sheet, from its corner, as the system measures
    /// them: with a zoom, that many times bigger (rounded outwards).
    pub fn zoomed(&self, rects: &[[i32; 4]]) -> Vec<[i32; 4]> {
        let z = self.zoom;
        if (z - 1.0).abs() < 1e-4 {
            return rects.to_vec();
        }
        rects.iter().map(|r| [(r[0] as f32 * z).floor() as i32, (r[1] as f32 * z).floor() as i32, (r[2] as f32 * z).ceil() as i32, (r[3] as f32 * z).ceil() as i32]).collect()
    }

    /// The smallest its window may be made, in the system's logical pixels (`min_size:` with a zoom).
    pub fn set_min_size(&self, size: (u32, u32)) {
        self.window.set_min_size(size);
    }

    pub fn cursor(&self, c: Cursor) {
        self.window.cursor(c);
    }

    /// Whether its platform would show a program's buffer itself (`Frames::wants_sole`).
    pub fn wants_sole(&self) -> bool {
        matches!(&self.target, Target::Frames(f) if f.wants_sole())
    }

    /// Request the capture of what is behind: after presenting, the one from
    /// the next time the compositor paints; otherwise, the one from when
    /// something changes behind.
    /// On which monitor it is and where on it, if the system says.
    pub fn desktop_place(&self) -> Option<(String, (i32, i32))> {
        self.window.desktop_place()
    }

    pub fn request_backdrop(&mut self, on_change: bool) {
        // A lens that bends a picture (`lens = image`) has nothing to capture.
        if self.lens.as_ref().is_some_and(|x| x.fixed.is_some()) {
            return;
        }
        let Some(bounds) = self.glass_box else { return };
        if let Target::Frames(frames) = &mut self.target {
            frames.settle();
        }
        if self.window.capture_backdrop(bounds, &self.glass_rects, on_change) {
            if let Some(lens) = &mut self.lens {
                lens.asked();
            }
            crate::lens::log_asked(on_change);
            self.asked_box = bounds;
            self.capture_forced = false;
            self.capture = if on_change { BackdropCapture::Watching } else { BackdropCapture::AfterPresent };
            self.capture_asked = std::time::Instant::now();
            if !on_change {
                self.capture_taken = self.capture_asked;
            }
        }
    }

    pub fn cancel_backdrop(&mut self) {
        self.window.cancel_backdrop();
        self.capture = BackdropCapture::Idle;
        self.capture_forced = false;
        self.watch_replaced = false;
    }

    pub fn update_blur_region(&self, rects: &[[i32; 4]]) {
        self.window.update_blur_region(&self.zoomed(rects));
    }

    /// The compositor carries or stretches its window (`handle: self`).
    pub fn own_window(&self, what: crate::scene::OwnWindow, maximized: bool, fullscreen: bool) -> bool {
        self.window.own_window(what, maximized, fullscreen)
    }
    pub fn begin_move(&self, edges: u32) {
        self.window.begin_move(edges);
    }

    pub fn keyboard(&self, t: Keyboard) {
        self.window.keyboard(t);
    }
}

/// Header, frame history and, at the end, the lens: whether there is a background to show.
pub const N_UNIFORMS: usize = 8 + 120 + 4 + 4 + 4 + 4 + 4;

/// The rect each instruction is clipped to —the intersection of the clips open
/// where it starts— or `None` where nothing clips. What falls outside is not drawn, so a
/// zone whose middle is out is out of sight, however alive it is.
pub fn clip_rects(scene: &crate::scene::Scene, c: Ctx) -> Vec<Option<[f32; 4]>> {
    let mut out = vec![None; scene.instrs.len()];
    let mut transforms: Vec<Affine> = Vec::new();
    let mut clips: Vec<[f32; 4]> = Vec::new();
    let mut points: Vec<f32> = Vec::new();
    for (i, instr) in scene.instrs.iter().enumerate() {
        //  What is in force where the instruction starts: a zone that paints nothing is placed at
        //  the instruction after it, which may be the very one that closes its clip.
        out[i] = clips.last().copied();
        match instr {
            Instr::Transform(Some(t)) => {
                let above = transforms.last().copied().unwrap_or(Affine::IDENTITY);
                transforms.push(above.mul(t.affine(c)));
            }
            Instr::Transform(None) => {
                transforms.pop();
            }
            Instr::Clip(Some(clip)) => {
                let (shape, margin) = (&clip.0, &clip.1);
                let mut p = shape.flatten_into(c, &mut points);
                p.affine = transforms.last().copied().unwrap_or(Affine::IDENTITY);
                //  A clip whose shape says nothing clips nothing: it counts as the whole plane.
                let b = p.shrink(*margin).bounds().unwrap_or([f32::NEG_INFINITY, f32::NEG_INFINITY, f32::INFINITY, f32::INFINITY]);
                clips.push(match clips.last() {
                    Some(a) => [b[0].max(a[0]), b[1].max(a[1]), b[2].min(a[2]), b[3].min(a[3])],
                    None => b,
                });
            }
            Instr::Clip(None) => {
                clips.pop();
            }
            _ => {}
        }
    }
    out
}

/// How many samples a side an image or a window drawn smaller may take
/// (`docs/minify.md`; `shape.wgsl`'s `minify_taps` decides how many it needs):
/// 4, or 2 on an area larger than `PLEAMAR_MINIFY_AREA` screen pixels (a
/// million by default: a wallpaper twice the screen's size costs 4 samples a
/// pixel, not 16), or 0 —the one sample of always— with `PLEAMAR_MINIFY=off`.
fn minify_cap(bounds: &[f32; 4]) -> f32 {
    static CAP: std::sync::OnceLock<(bool, f32)> = std::sync::OnceLock::new();
    let (on, area) = *CAP.get_or_init(|| {
        let on = !matches!(std::env::var("PLEAMAR_MINIFY").ok().as_deref().map(str::trim), Some("off" | "0" | "no" | "false"));
        let area = std::env::var("PLEAMAR_MINIFY_AREA").ok().and_then(|v| v.trim().parse::<f32>().ok()).filter(|a| *a >= 0.0).unwrap_or(1_000_000.0);
        (on, area)
    });
    if !on {
        return 0.0;
    }
    let covered = (bounds[2] - bounds[0]).max(0.0) * (bounds[3] - bounds[1]).max(0.0);
    if covered > area { 2.0 } else { 4.0 }
}

#[cfg(test)]
mod sole_window_tests {
    use super::{sole_window, Range, WindowBuffer, PER_ELEMENT};
    use crate::shapes::Affine;

    const V: [f32; 4] = [0.0, 0.0, 1920.0, 1080.0];
    const PX: (u32, u32) = (1920, 1080);

    /// A box of the scene (kind 0) or a window's piece (kind 1, from layer 3).
    fn element(kind: f32, rect: [f32; 4], alpha: f32) -> Vec<f32> {
        let mut e = vec![0f32; PER_ELEMENT];
        e[0] = kind;
        e[4..8].copy_from_slice(&[rect[0], rect[1], rect[0] + rect[2], rect[1] + rect[3]]);
        e[32..36].copy_from_slice(&[-1.0; 4]);
        Affine::IDENTITY.encode(&mut e[44..52]);
        if kind == 1.0 {
            e[1] = 3.0;
            e[2] = -2.0;
            e[3] = alpha;
            e[36..40].copy_from_slice(&rect);
        }
        e
    }
    fn buffers(px: (u32, u32)) -> Vec<WindowBuffer> {
        vec![WindowBuffer { layer: 3, buffer: Some(42), px, src: [0.0, 0.0, px.0 as f32, px.1 as f32] }]
    }
    fn ask(list: &[Vec<f32>], groups: &[(Range<u32>, usize)], px: (u32, u32)) -> Result<u64, &'static str> {
        sole_window(&list.concat(), groups, &buffers(px), V, PX).map(|s| s.buffer)
    }

    #[test]
    fn a_window_covering_the_monitor_is_its_frame_whatever_is_under_it() {
        let under = element(0.0, V_RECT, 1.0);
        let w = element(1.0, V_RECT, 1.0);
        assert_eq!(ask(&[w.clone()], &[], PX), Ok(42));
        assert_eq!(ask(&[under, w], &[], PX), Ok(42));
    }

    const V_RECT: [f32; 4] = [0.0, 0.0, 1920.0, 1080.0];

    #[test]
    fn anything_over_it_smaller_faded_clipped_or_in_a_group_is_not() {
        let w = element(1.0, V_RECT, 1.0);
        assert!(ask(&[w.clone(), element(0.0, [10.0, 10.0, 50.0, 20.0], 1.0)], &[], PX).is_err());
        assert!(ask(&[element(1.0, [0.0, 0.0, 1900.0, 1080.0], 1.0)], &[], PX).is_err());
        assert!(ask(&[element(1.0, V_RECT, 0.5)], &[], PX).is_err());
        let mut clipped = w.clone();
        clipped[32] = 0.0;
        assert!(ask(&[clipped], &[], PX).is_err());
        assert!(ask(&[element(0.0, V_RECT, 1.0), w.clone()], &[(1..2, 0)], PX).is_err());
        let mut turned = w.clone();
        Affine { m: [0.0, -1.0, 1.0, 0.0], t: [0.0, 0.0] }.encode(&mut turned[44..52]);
        assert!(ask(&[turned], &[], PX).is_err());
    }

    #[test]
    fn its_buffer_has_to_be_the_monitors_pixels_and_on_the_card() {
        let w = element(1.0, V_RECT, 1.0);
        assert!(ask(&[w.clone()], &[], (960, 540)).is_err());
        let shm = vec![WindowBuffer { layer: 3, buffer: None, px: PX, src: [0.0, 0.0, 1920.0, 1080.0] }];
        assert!(sole_window(&w, &[], &shm, V, PX).is_err());
        // Something on another monitor (outside this view) does not count.
        let elsewhere = element(0.0, [2000.0, 0.0, 100.0, 100.0], 1.0);
        assert_eq!(ask(&[w, elsewhere], &[], PX), Ok(42));
        assert_eq!(sole_window(&[], &[], &[], V, PX), Err("nothing is drawn on it"));
    }
}

#[cfg(test)]
mod empty_surface_tests {
    use super::*;
    use std::time::{Duration, Instant};

    const V: [f32; 4] = [0.0, 0.0, 1920.0, 1080.0];

    /// One thing of that kind drawn there, with that opacity.
    fn drawn(kind: f32, b: [f32; 4], alpha: f32) -> DrawList {
        let mut d = DrawList::default();
        d.elements.resize(PER_ELEMENT, 0.0);
        (d.elements[0], d.elements[3]) = (kind, alpha);
        d.elements[4..8].copy_from_slice(&b);
        d
    }

    /// What the render does each time it looks: whether it paints, and the frames that leaves it with.
    struct Surface {
        empty_since: Option<Instant>,
        frames: bool,
        made: u32,
    }

    impl Surface {
        fn look(&mut self, draws: bool, now: Instant) -> Rest {
            self.empty_since = if draws { None } else { self.empty_since.or(Some(now)) };
            let rest = rest_when_empty(self.empty_since, now);
            let frames = rest != Rest::Now;
            self.made += (frames && !self.frames) as u32;
            self.frames = frames;
            rest
        }
    }

    #[test]
    fn empty_for_a_while_it_rests_and_is_woken_for_it_once() {
        let t = Instant::now();
        let mut s = Surface { empty_since: None, frames: false, made: 0 };
        // The wake is for one moment, however many rounds go by before it.
        assert_eq!(s.look(false, t), Rest::At(t + IDLE_FRAMES_FOR));
        assert_eq!(s.look(false, t + IDLE_FRAMES_FOR / 2), Rest::At(t + IDLE_FRAMES_FOR));
        // Woken then, it rests, and nothing else is asked for.
        assert_eq!(s.look(false, t + IDLE_FRAMES_FOR), Rest::Now);
        assert_eq!(s.look(false, t + IDLE_FRAMES_FOR * 100), Rest::Now);
        assert_eq!((s.frames, s.made), (false, 1));
        // Something drawn: its frames again, at once.
        assert_eq!(s.look(true, t + IDLE_FRAMES_FOR * 101), Rest::No);
        assert_eq!((s.frames, s.made), (true, 2));
    }

    #[test]
    fn with_something_drawn_it_never_rests() {
        let t = Instant::now();
        assert_eq!(rest_when_empty(None, t), Rest::No);
        assert_eq!(rest_when_empty(None, t + IDLE_FRAMES_FOR * 100), Rest::No);
    }

    #[test]
    fn what_comes_and_goes_keeps_its_frames() {
        let t = Instant::now();
        let mut s = Surface { empty_since: None, frames: false, made: 0 };
        // Empty four seconds, drawn for one, for ten minutes.
        for k in 0..600 {
            assert_ne!(s.look(k % 5 == 0, t + Duration::from_secs(k)), Rest::Now, "second {k}");
        }
        assert_eq!(s.made, 1);
    }

    #[test]
    fn only_what_is_surely_not_painted_leaves_it_empty() {
        assert!(!DrawList::default().paints_in(V));
        // What fills a store with nothing in it is nothing.
        let mut d = DrawList::default();
        d.pad();
        assert!(!d.paints_in(V));
        // A body, a texture (picture, text, window), a group's layer, a shader of the scene's.
        for kind in [0.0, 1.0, 2.0, 3.0] {
            assert!(drawn(kind, [10.0, 10.0, 50.0, 50.0], 1.0).paints_in(V), "kind {kind}");
            assert!(drawn(kind, [10.0, 10.0, 50.0, 50.0], 0.01).paints_in(V), "kind {kind}, faint");
            assert!(!drawn(kind, [10.0, 10.0, 50.0, 50.0], 0.0).paints_in(V), "kind {kind}, with no opacity");
            assert!(!drawn(kind, [1920.0, 0.0, 2000.0, 50.0], 1.0).paints_in(V), "kind {kind}, on the next monitor");
            assert!(drawn(kind, [1919.5, 0.0, 2000.0, 50.0], 1.0).paints_in(V), "kind {kind}, only its edge");
            assert!(drawn(kind, [f32::NAN; 4], f32::NAN).paints_in(V), "kind {kind}, not known");
        }
        // The instruments, and particles, which leave their box.
        assert!(drawn(9.0, [0.0, 0.0, 100.0, 84.0], 0.0).paints_in(V));
        let mut d = drawn(4.0, [3000.0, 0.0, 3010.0, 10.0], 1.0);
        d.particle_marks.push((0, 10));
        assert!(d.paints_in(V));
    }
}

#[cfg(test)]
mod shadow_edge_tests {
    use super::*;

    #[test]
    fn a_shadow_past_the_screens_edge_is_not_cut_one_past_its_own_surface_is() {
        // A Dock 5 px over the bottom of a 1280 × 720 surface, its shadow 4 down and 18 soft: 17 px past.
        let dock = [440.0, 650.0, 840.0, 715.0];
        let mut d = DrawList::default();
        d.own_size = (1280.0, 720.0);
        d.screen_edges = true;
        d.check_shadow(dock, (0.0, 4.0, 18.0));
        assert!(d.shadow.message.is_none(), "the screen's edge cuts nothing anyone sees");
        // The same on a surface with a size of its own: said.
        let mut d = DrawList::default();
        d.own_size = (1280.0, 720.0);
        d.check_shadow(dock, (0.0, 4.0, 18.0));
        assert!(d.shadow.message.as_deref().is_some_and(|m| m.contains("17 px below")), "{:?}", d.shadow.message);
        // A small card whose shadow leaves its own 344 × 164 surface: said.
        let mut d = DrawList::default();
        d.own_size = (344.0, 164.0);
        d.check_shadow([16.0, 16.0, 328.0, 150.0], (0.0, 20.0, 50.0));
        assert!(d.shadow.message.is_some());
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_press_lights_only_the_glass_that_catches_it() {
        // Issue 109: a press made every open sheet paint whole, glass or not.
        let el = |b: [f32; 4], glass: f32, ripple: f32, highlight: f32| {
            let mut e = vec![0.0f32; PER_ELEMENT];
            e[4..8].copy_from_slice(&b);
            (e[40], e[57], e[63]) = (glass, ripple, highlight);
            e
        };
        let mut d = DrawList::default();
        d.elements.extend(el([0.0, 0.0, 1920.0, 40.0], 0.0, 0.0, 0.0));
        assert_eq!(d.lit_by_a_press(true), Some(vec![]), "no glass: nothing to light, nothing to paint");
        d.elements.extend(el([10.0, 5.0, 110.0, 35.0], 1.0, 0.0, 0.0));
        assert_eq!(d.lit_by_a_press(true), Some(vec![]), "glass without highlight or ripple catches nothing");
        d.elements.extend(el([200.0, 5.0, 300.0, 35.0], 1.0, 0.0, 1.0));
        d.elements.extend(el([400.0, 5.0, 500.0, 35.0], 1.0, 1.0, 0.0));
        assert_eq!(d.lit_by_a_press(false), Some(vec![[198.0, 3.0, 302.0, 37.0]]), "the light: the glass with highlight");
        assert_eq!(d.lit_by_a_press(true), Some(vec![[198.0, 3.0, 302.0, 37.0], [398.0, 3.0, 502.0, 37.0]]), "and the ripple: the one that ripples too");
        d.offscreen_groups.push((2..3, 0));
        assert_eq!(d.lit_by_a_press(true), None, "on a layer of its own: all of it");
    }

    use super::*;
    use crate::shapes::{Affine, FlatShape};

    #[test]
    fn a_bodys_border_shows_as_much_as_it_is_told() {
        // `border: 6, #ffffff00` on a body drew a white line: its alpha never reached the shader.
        use crate::scene::{Ctx, Instr, Shape};
        let white = crate::scene::color(1.0, 1.0, 1.0);
        let body = |x: f32, border: Option<(Expr, Color, Expr)>| {
            let shape = Shape::rect(((x + 30.0).into(), 40.0.into()), (30.0.into(), 30.0.into()), 12.0.into());
            [
                Instr::Group { shadow: None },
                Instr::Shape { shape: Box::new(shape), fusion: 0.0.into(), show: None },
                Instr::Fill { paint: crate::scene::color(0.125, 0.125, 0.125).into(), alpha: 1.0.into(), rim: 0.0.into(), light: None, border: border.map(Box::new), glass_spec: None },
            ]
        };
        let instrs: Vec<Instr> = [
            body(10.0, Some((6.0.into(), white.clone(), 1.0.into()))),
            body(80.0, Some((6.0.into(), white.clone(), (20.0 / 255.0).into()))),
            body(150.0, Some((6.0.into(), white.clone(), 0.0.into()))),
            body(220.0, None),
        ]
        .into_iter()
        .flatten()
        .collect();
        let (to_render, _) = std::sync::mpsc::channel();
        let mut tip = crate::text::Texts::open(to_render);
        let mut d = DrawList::default();
        d.compose(&instrs, Ctx { props: &[], facts: &[], seen: None }, &[], &mut tip, None, (400.0, 200.0), false);
        let bodies: Vec<&[f32]> = d.elements.chunks(PER_ELEMENT).filter(|e| e[0] == 0.0).collect();
        assert_eq!(bodies.len(), 4);
        // What the shader multiplies the border by: `1 − glass3.z`. An opaque border, and a body
        // without one, keep the 0 every element starts with.
        let shows: Vec<f32> = bodies.iter().map(|e| ((1.0 - e[58]) * 255.0).round()).collect();
        assert_eq!(shows, vec![255.0, 20.0, 0.0, 255.0]);
        assert_eq!((bodies[0][58], bodies[3][58], bodies[3][23]), (0.0, 0.0, 0.0));
    }

    /// A bar round the screen lit at its left end and at its right end is
    /// two pieces, not the screen; what overlaps is one; and never more than four.
    #[test]
    fn cuts_stay_few_and_apart() {
        let left = [0.0, 0.0, 64.0, 1080.0];
        let right = [1910.0, 0.0, 1920.0, 1080.0];
        assert_eq!(merge_cuts([left, right].into_iter()), vec![left, right]);
        assert_eq!(merge_cuts([[0.0, 0.0, 100.0, 100.0], [50.0, 50.0, 150.0, 150.0]].into_iter()), vec![[0.0, 0.0, 150.0, 150.0]]);
        let many: Vec<[f32; 4]> = (0..9).map(|k| [k as f32 * 200.0, 0.0, k as f32 * 200.0 + 20.0, 20.0]).collect();
        let cuts = merge_cuts(many.iter().copied());
        assert!(cuts.len() <= MOST_CUTS);
        for b in &many {
            assert!(cuts.iter().any(|c| c[0] <= b[0] && c[1] <= b[1] && c[2] >= b[2] && c[3] >= b[3]), "{b:?} is left out");
        }
        assert!(merge_cuts([[5.0, 5.0, 5.0, 9.0]].into_iter()).is_empty());
    }

    /// pleamar#170: where a panel melts into a strip, the body is more than its two shapes, and the
    /// compositor has to blur that too, and no more than that.
    #[test]
    fn the_neck_where_two_shapes_melt_is_asked_to_be_blurred() {
        // The scene of the issue, on a 1000 × 600 surface: a strip along the bottom edge, a panel of
        // 360 × 236 with corners of 20 that melts into it by 26.
        let boxed = |cx: f32, cy: f32, hx: f32, hy: f32, r: f32| FlatShape { kind: 1, cx, cy, mx: hx, my: hy, radius: r, rotation: 0.0, ex: 1.0, ey: 1.0, stroke: 0.0, steps: 0.0, affine: Affine::IDENTITY };
        let flats = [boxed(500.0, 600.0, 500.0, 8.0, 0.0), boxed(500.0, 510.0, 180.0, 118.0, 20.0)];
        let necks = blend_necks(&flats, &[0.0, 26.0]);
        assert!(!necks.is_empty(), "the join has strips");
        let melted = |x: f32, y: f32| flats.iter().zip([0.0f32, 26.0]).fold(1e6f32, |d, (p, k)| smooth_min(d, p.distance(x, y), k));
        let mut pixels = 0;
        for s in &necks {
            let mut y = s[1];
            while y < s[3] {
                let mut x = s[0];
                while x < s[2] {
                    pixels += 1;
                    assert!(melted(x + 0.5, y + 0.5) < 0.0, "({x}, {y}) is inside the melted body");
                    assert!(flats.iter().all(|p| p.distance(x + 0.5, y + 0.5) >= 0.0), "({x}, {y}) is in none of the shapes alone");
                    x += 1.0;
                }
                y += 1.0;
            }
        }
        assert!(pixels > 20, "the neck is some pixels, {pixels}");
        // Not melted, no neck; and nothing for a single shape or for the other way round to ask.
        assert!(blend_necks(&flats, &[0.0, 0.0]).is_empty());
        assert!(blend_necks(&flats[..1], &[0.0]).is_empty());
        // And a glass asks for them next to the shapes' own strips.
        let mut d = DrawList::default();
        d.request_glass(&flats, &[0.0, 26.0], &[], false);
        let alone = { let mut e = DrawList::default(); e.request_glass(&flats, &[0.0, 0.0], &[], false); e.glass_regions.len() };
        assert!(d.glass_regions.len() > alone, "{} regions against {alone} without the melt", d.glass_regions.len());
    }

    /// A glass path's strips are kept by its points, not by where they sit in the
    /// list: the same stroke written after other points, or moved, is taken from
    /// the cache, shifted, and not measured again (#148).
    #[test]
    fn a_glass_paths_strips_are_kept_by_its_points() {
        let mut d = DrawList::default();
        let stroke = [0.0f32, 0.0, 60.0, 40.0, 20.0, 110.0, 50.0, 120.0];
        let path = |first: usize, cx: f32| FlatShape { kind: 4, cx, cy: 80.0, mx: 0.0, my: 0.0, radius: (first / 2) as f32, rotation: 0.0, ex: 4.0, ey: 0.0, stroke: 14.0, steps: 0.0, affine: Affine::IDENTITY };
        d.points.extend_from_slice(&stroke);
        d.request_glass(&[path(0, 40.0)], &[], &[], false);
        let first: Vec<[f32; 4]> = d.glass_regions.iter().map(|r| r.0).collect();
        assert!(!first.is_empty(), "a stroke has strips");
        assert_eq!(d.glass_cache.len(), 1);
        // The same stroke after six other numbers, 25 px further right.
        d.glass_regions.clear();
        d.points.clear();
        d.points.extend_from_slice(&[9.0; 6]);
        d.points.extend_from_slice(&stroke);
        d.request_glass(&[path(6, 65.0)], &[], &[], false);
        assert_eq!(d.glass_cache.len(), 1, "taken from the cache, not measured again");
        let moved: Vec<[f32; 4]> = d.glass_regions.iter().map(|r| r.0).collect();
        assert_eq!(moved, first.iter().map(|r| [r[0] + 25.0, r[1], r[2] + 25.0, r[3]]).collect::<Vec<_>>());
        // The same stroke a rounding away (what moving a path's `at:` leaves): the same entry.
        d.points.clear();
        d.points.extend(stroke.iter().map(|v| v + 1e-5));
        d.request_glass(&[path(0, 40.3)], &[], &[], false);
        assert_eq!(d.glass_cache.len(), 1, "a rounding apart is the same stroke");
        // Another stroke is another entry.
        d.points.clear();
        d.points.extend_from_slice(&[0.0, 0.0, 30.0, 10.0, 20.0, 50.0, 0.0, 70.0]);
        d.request_glass(&[path(0, 40.0)], &[], &[], false);
        assert_eq!(d.glass_cache.len(), 2);
    }

    fn area(f: &[[f32; 4]]) -> f32 {
        f.iter().map(|r| (r[2] - r[0]) * (r[3] - r[1])).sum()
    }

    fn flat(kind: u8, mx: f32, my: f32, radius: f32, ex: f32, ey: f32, scale: f32) -> FlatShape {
        FlatShape { kind, cx: 0.0, cy: 0.0, mx, my, radius, rotation: 0.0, ex, ey, stroke: 0.0, steps: 0.0, affine: Affine { m: [scale, 0.0, 0.0, scale], t: [0.0, 0.0] } }
    }

    /// The blur's rows never reach outside the shape, wherever it sits between pixels, and they leave
    /// nothing out more than a pixel and a half inside its edge. Vitreus's Island at 70 % (a 425 × 38 box
    /// with 13 px corners, its top at y = 8 and its middle at a fraction of a pixel) showed the blur up to
    /// a pixel and a half past its corners, with the strips measured at the origin and rounded outwards.
    #[test]
    fn rows_stay_inside_and_cover() {
        let shapes = [flat(1, 212.6, 18.9, 13.2, 1.0, 1.0, 1.0), flat(1, 303.75, 27.0, 18.9, 1.0, 1.0, 1.0), flat(0, 0.0, 0.0, 30.0, 1.0, 0.4, 1.5), flat(1, 60.0, 20.0, 20.0, 1.0, 1.0, 2.0)];
        for p in shapes {
            for (ox, oy) in [(960.0, 26.9), (960.37, 35.0), (100.5, 100.5), (33.25, 71.8)] {
                let rows = rows_on_pixels(&p, ox, oy).expect("a rounded box or an ellipse has a formula");
                let d = |x: f32, y: f32| p.distance_with(x - ox, y - oy, &[]);
                let covered = |x: f32, y: f32| rows.iter().any(|r| x >= r[0] && x < r[2] && y >= r[1] && y < r[3]);
                for r in &rows {
                    assert!(r.iter().all(|v| v.fract() == 0.0), "{r:?} is not on whole pixels");
                    let mut y = r[1];
                    while y < r[3] {
                        let mut x = r[0];
                        while x < r[2] {
                            for (cx, cy) in [(x, y), (x + 1.0, y), (x, y + 1.0), (x + 1.0, y + 1.0)] {
                                assert!(d(cx, cy) < 1e-3, "pixel {x},{y} of {r:?} reaches outside (kind {}, at {ox},{oy})", p.kind);
                            }
                            x += 1.0;
                        }
                        y += 1.0;
                    }
                }
                let (w, h) = (p.mx.max(p.radius * p.ex) * p.affine.m[0], p.my.max(p.radius * p.ey) * p.affine.m[3]);
                let mut y = (oy - h).floor();
                while y < oy + h {
                    let mut x = (ox - w).floor();
                    while x < ox + w {
                        if d(x + 0.5, y + 0.5) < -1.5 {
                            assert!(covered(x, y), "pixel {x},{y} is well inside and not blurred (kind {}, at {ox},{oy})", p.kind);
                        }
                        x += 1.0;
                    }
                    y += 1.0;
                }
            }
        }
    }

    #[test]
    fn strip_formula_matches_search() {
        for p in [flat(1, 210.0, 110.0, 36.0, 1.0, 1.0, 1.0), flat(0, 0.0, 0.0, 46.0, 1.0, 1.0, 1.0), flat(0, 0.0, 0.0, 30.0, 1.0, 0.4, 1.5), flat(1, 60.0, 20.0, 20.0, 1.0, 1.0, 2.0)] {
            let exact = strips_of(&p, &[]);
            // A rotation that does not rotate: forces searching for the edge by bisection.
            let mut rotated = p;
            rotated.rotation = 1e-7;
            let searched = strips_of(&rotated, &[]);
            // Against the real area: the formula falls a hair inside (the
            // narrowest of each strip) and the search a hair outside.
            let s = p.affine.m[0] * p.affine.m[3];
            let real = s * if p.kind == 1 {
                4.0 * p.mx * p.my - (4.0 - std::f32::consts::PI) * p.radius * p.radius
            } else {
                std::f32::consts::PI * p.radius * p.radius * p.ex * p.ey
            };
            for (which, a) in [("formula", area(&exact)), ("search", area(&searched))] {
                assert!((a - real).abs() / real < 0.04, "kind {}, {which}: {a} versus {real}", p.kind);
            }
            // And the straight sides merge: a box is not a hundred strips.
            if p.kind == 1 {
                assert!(exact.len() < searched.len() + 4, "{} versus {}", exact.len(), searched.len());
            }
        }
    }
}

/// Work sent to the card, and whether it has finished. Asked with a plain
/// poll, never by waiting for a submission's number: wgpu checks that number
/// against its fence in a way that breaks when two threads poll at once (the
/// render, and each monitor of pleamar-wm), and the render went down with it.
#[derive(Clone, Debug)]
pub struct Sent(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Sent {
    /// Everything sent to that queue until now.
    pub fn after(queue: &wgpu::Queue) -> Sent {
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let set = flag.clone();
        queue.on_submitted_work_done(move || set.store(true, std::sync::atomic::Ordering::Release));
        Sent(flag)
    }

    pub fn done(&self, device: &wgpu::Device) -> bool {
        if !self.finished() {
            let _ = device.poll(wgpu::PollType::Poll);
        }
        self.finished()
    }

    /// Whether it is known to have finished, without asking the card: the
    /// notice is set by whichever thread asks next (each monitor does, every frame).
    pub fn finished(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Until it has finished, or that long. Asking costs (some 20 µs each
    /// time), so first it sleeps most of what the waits of this thread
    /// usually take, and only then asks, every quarter of a millisecond: with
    /// the card slow, asking every 0.2 ms from the start was the monitor's
    /// thread's biggest cost.
    pub fn wait(&self, device: &wgpu::Device, most: std::time::Duration) {
        let start = std::time::Instant::now();
        let usual = WAIT_USUALLY.with(|u| u.get());
        let first = (usual * 0.8 - 0.3).clamp(0.0, most.as_secs_f64() * 1000.0);
        if first > 0.0 && !self.finished() {
            std::thread::sleep(std::time::Duration::from_secs_f64(first / 1000.0));
        }
        while !self.done(device) && start.elapsed() < most {
            std::thread::sleep(std::time::Duration::from_micros(250));
        }
        let took = start.elapsed().as_secs_f64() * 1000.0;
        WAIT_USUALLY.with(|u| u.set(u.get() * 0.9 + took * 0.1));
    }
}

thread_local! {
    /// How long this thread's waits for the card usually take, in ms.
    static WAIT_USUALLY: std::cell::Cell<f64> = const { std::cell::Cell::new(0.0) };
}

/// Sums of live windows' frames on the card, submitted, for the thread that
/// waits for them (`Gpu::check_thumbnails`): the submission, where they are
/// read back, whether that mapping came, and which copy of which buffer each is.
#[cfg(target_os = "linux")]
pub struct Summing {
    index: wgpu::SubmissionIndex,
    out: wgpu::Buffer,
    mapped: std::sync::Arc<std::sync::atomic::AtomicBool>,
    checks: Vec<(u64, u64)>,
}

#[cfg(target_os = "linux")]
impl Summing {
    /// Waits for the card, at most 50 ms, and tells the thumbnails service
    /// each sum; one not read in time is a new picture, as without the sum.
    fn read(self, device: &wgpu::Device) {
        use std::sync::atomic::Ordering;
        let done = device.poll(wgpu::PollType::Wait { submission_index: Some(self.index.clone()), timeout: Some(std::time::Duration::from_millis(50)) }).is_ok();
        // (The mapping is finished by a poll after the work it waited for.)
        if done && !self.mapped.load(Ordering::Acquire) {
            let _ = device.poll(wgpu::PollType::Poll);
        }
        if !done || !self.mapped.load(Ordering::Acquire) {
            return self.unanswered();
        }
        let sums: Vec<u64> = match self.out.slice(..).get_mapped_range() {
            Ok(d) => d.chunks_exact(8).map(|b| u64::from_ne_bytes(b.try_into().unwrap())).collect(),
            Err(_) => return self.unanswered(),
        };
        self.out.unmap();
        for ((ticket, n), sum) in self.checks.iter().zip(sums) {
            crate::platform::thumbnail_checked(*ticket, *n, Some(sum));
        }
    }

    fn unanswered(self) {
        for (ticket, n) in self.checks {
            crate::platform::thumbnail_checked(ticket, n, None);
        }
    }
}

/// The card out of memory, and then the texture it could not make used (05-11:
/// a view of the windows' one took the session down). Needs a real card: a
/// request of 64 GB, which any card says no to without keeping anything.
#[cfg(test)]
mod no_card {
    use super::{when_no_card, NoCard};

    /// R6: a surface whose compositor is not ready (no card can show on it yet) waits; it is
    /// never handed to OpenGL, whose instance does not know it (wgpu panicked there).
    #[test]
    fn a_surface_no_card_can_show_on_yet_is_waited_for() {
        for any in [true, false] {
            for vulkan_only in [true, false] {
                assert_eq!(when_no_card(true, any, vulkan_only), NoCard::Wait);
            }
        }
        // Without a surface (pleamar-wm's own monitors), OpenGL is still the way out.
        assert_eq!(when_no_card(false, true, false), NoCard::OpenGl);
        assert_eq!(when_no_card(false, true, true), NoCard::GiveUp);
    }
}

#[cfg(test)]
mod card_full {
    #[test]
    #[ignore = "asks a real graphics card; run with --ignored"]
    fn what_was_not_made_is_not_panicked_over() {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default())).expect("a card");
        let (device, _queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).expect("a device");
        device.on_uncaptured_error(std::sync::Arc::new(super::card_error));
        let side = device.limits().max_texture_dimension_2d.min(32768);
        let layers = ((64u64 << 30) / (side as u64 * side as u64 * 4)).clamp(1, device.limits().max_texture_array_layers as u64) as u32;
        let t = super::Gpu::windows_texture_only(&device, (side, side, layers));
        // As before the fix: the view of what was not made. Its error is not a panic any more.
        let _v = super::Gpu::windows_view_of(&t);
        assert!(super::CARD_FULL.load(std::sync::atomic::Ordering::Relaxed), "the card said it had no memory for {side}×{side}×{layers}");
        // Any other mistake still stops the program.
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            device.create_buffer(&wgpu::BufferDescriptor { label: None, size: 4, usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::MAP_WRITE, mapped_at_creation: false });
        }));
        assert!(r.is_err(), "a real mistake still panics");
    }
}

/// A stroke a whole number of pixels wide, drawn on whole pixels. A stroke is
/// centred on its shape's edge, so a box at `from: 10` with `stroke: 1` spread
/// its border over two pixels at half strength, and a `line` at x = 30 too: on
/// a light theme, every 1 px border and rule came out blurred. A box's edges go
/// inwards to where its stroke covers whole pixels (inside the box, as a CSS
/// border); a line across or down, to the nearest such place. Only when nothing
/// turns or skews it and the stroke is whole pixels at this scale; at most half
/// a pixel moves.
fn crisp_stroke(mut p: crate::shapes::FlatShape, s: f32) -> crate::shapes::FlatShape {
    let a = p.affine;
    if p.stroke <= 0.0 || p.rotation != 0.0 || a.m[1] != 0.0 || a.m[2] != 0.0 || a.m[0] <= 0.0 || a.m[3] <= 0.0 || (a.m[0] - a.m[3]).abs() > 1e-4 || s <= 0.0 {
        return p;
    }
    let w = p.stroke * a.m[0] * s;
    if w < 0.5 || (w - w.round()).abs() > 0.02 {
        return p;
    }
    // Where the stroke's middle has to be: at half a pixel for an odd width, on one for an even.
    let half = (w.round() * 0.5).fract();
    let dev_x = |x: f32| (a.m[0] * x + a.t[0]) * s;
    let dev_y = |y: f32| (a.m[3] * y + a.t[1]) * s;
    let local_x = |d: f32| (d / s - a.t[0]) / a.m[0];
    let local_y = |d: f32| (d / s - a.t[1]) / a.m[3];
    // The nearest such place; halfway between two, the one towards `inward`.
    let snap = |v: f32, inward: f32| {
        let lo = (v - half).floor() + half;
        let hi = lo + 1.0;
        let (dl, dh) = (v - lo, hi - v);
        if (dl - dh).abs() < 1e-3 {
            if inward < 0.0 { lo } else { hi }
        } else if dl < dh {
            lo
        } else {
            hi
        }
    };
    match p.kind {
        // A box: each edge inwards.
        1 => {
            let (l, r) = (snap(dev_x(p.cx - p.mx), 1.0), snap(dev_x(p.cx + p.mx), -1.0));
            let (t, b) = (snap(dev_y(p.cy - p.my), 1.0), snap(dev_y(p.cy + p.my), -1.0));
            if r <= l || b <= t {
                return p;
            }
            let (l, r, t, b) = (local_x(l), local_x(r), local_y(t), local_y(b));
            (p.cx, p.mx, p.cy, p.my) = ((l + r) * 0.5, (r - l) * 0.5, (t + b) * 0.5, (b - t) * 0.5);
            p.radius = p.radius.min(p.mx).min(p.my);
        }
        // A line straight down or across: `cx, cy` is where it starts, `mx, my` how far it goes.
        3 if p.mx == 0.0 => p.cx = local_x(snap(dev_x(p.cx), 1.0)),
        3 if p.my == 0.0 => p.cy = local_y(snap(dev_y(p.cy), 1.0)),
        _ => {}
    }
    p
}

#[cfg(test)]
mod crisp_tests {
    use super::crisp_stroke;
    use crate::shapes::{Affine, FlatShape};

    fn shape(kind: u8, cx: f32, cy: f32, mx: f32, my: f32, stroke: f32) -> FlatShape {
        FlatShape { kind, cx, cy, mx, my, radius: 0.0, rotation: 0.0, ex: 1.0, ey: 1.0, stroke, steps: 0.0, affine: Affine::IDENTITY }
    }

    /// A 1 px border of a box at whole pixels goes half a pixel in, onto one
    /// column of pixels; a 1 px line at x = 30 onto the pixel at 30.
    #[test]
    fn a_whole_pixel_stroke_lands_on_whole_pixels() {
        // A box from 10, 10 to 90, 50.
        let p = crisp_stroke(shape(1, 50.0, 30.0, 40.0, 20.0, 1.0), 1.0);
        assert_eq!((p.cx - p.mx, p.cx + p.mx, p.cy - p.my, p.cy + p.my), (10.5, 89.5, 10.5, 49.5));
        // Already on half pixels: as it was.
        let p = crisp_stroke(shape(1, 150.5, 30.5, 40.0, 20.0, 1.0), 1.0);
        assert_eq!((p.cx - p.mx, p.cx + p.mx), (110.5, 190.5));
        // A line straight down.
        assert_eq!(crisp_stroke(shape(3, 30.0, 60.0, 0.0, 50.0, 1.0), 1.0).cx, 30.5);
        // Two pixels wide: on whole pixels already.
        assert_eq!(crisp_stroke(shape(3, 50.0, 60.0, 0.0, 50.0, 2.0), 1.0).cx, 50.0);
        // At scale 2, a stroke of 1 is two pixels: nothing to move.
        assert_eq!(crisp_stroke(shape(3, 30.0, 60.0, 0.0, 50.0, 1.0), 2.0).cx, 30.0);
        // A stroke of 1.5 or a turned shape is left alone.
        assert_eq!(crisp_stroke(shape(3, 30.0, 60.0, 0.0, 50.0, 1.5), 1.0).cx, 30.0);
        let mut turned = shape(1, 50.0, 30.0, 40.0, 20.0, 1.0);
        turned.rotation = 0.3;
        assert_eq!(crisp_stroke(turned, 1.0).cx - crisp_stroke(turned, 1.0).mx, 10.0);
    }
}

/// What an element is cut to: the box of everything it falls on —the surface, and every view of
/// the plane a sheet or a popup shows— that it touches, all of them together. One surface shown
/// by several sheets of different shapes (a lock on a landscape monitor and a turned one) has a
/// view each: cut to the first of them alone, a backdrop painted large reached the turned
/// monitor only where it overlapped the landscape one (reported on Discord, 0.7.26).
fn element_frame(bounds: [f32; 4], size: (f32, f32), views: &[[f32; 4]]) -> [f32; 4] {
    let touches = |v: &[f32; 4]| bounds[0] < v[2] && bounds[2] > v[0] && bounds[1] < v[3] && bounds[3] > v[1];
    let main = [0.0, 0.0, size.0, size.1];
    let mut frame: Option<[f32; 4]> = None;
    for v in std::iter::once(&main).chain(views.iter()) {
        if touches(v) {
            frame = Some(match frame {
                None => *v,
                Some(f) => [f[0].min(v[0]), f[1].min(v[1]), f[2].max(v[2]), f[3].max(v[3])],
            });
        }
    }
    frame.unwrap_or(main)
}

#[cfg(test)]
mod element_frame_tests {
    #[test]
    fn a_lock_backdrop_covers_a_turned_monitor_beside_a_landscape_one() {
        // The lock's box centred on each monitor: a landscape view and a turned one, the
        // backdrop drawn 8000 × 8000 around it. It has to reach all of both.
        let landscape = [-660.0, -390.0, 1260.0, 690.0];
        let turned = [-240.0, -810.0, 840.0, 1110.0];
        let backdrop = [-4000.0, -4000.0, 4000.0, 4000.0];
        let f = super::element_frame(backdrop, (40.0, 20.0), &[landscape, turned]);
        for v in [landscape, turned] {
            assert!(f[0] <= v[0] && f[1] <= v[1] && f[2] >= v[2] && f[3] >= v[3], "{f:?} does not cover {v:?}");
        }
        // What touches only one view is cut to it, as before.
        let small = [0.0, 1000.0, 10.0, 1010.0];
        assert_eq!(super::element_frame(small, (40.0, 20.0), &[landscape, turned]), turned);
        // And on the surface alone, to the surface.
        assert_eq!(super::element_frame([5.0, 5.0, 10.0, 10.0], (40.0, 20.0), &[]), [0.0, 0.0, 40.0, 20.0]);
    }
}

#[cfg(test)]
mod pixel_snap_tests {
    use super::pixel_snap_with as snap;
    use crate::shapes::Affine;

    #[test]
    fn a_window_between_two_rows_goes_up_to_a_whole_one_at_its_buffers_size() {
        // A spring left it at y 129.47 and 730.06 tall; its buffer has 730 rows.
        let (b, (sx, sy)) = snap([305.0, 129.47, 1180.0, 730.06], (1.0, 730.06 / 730.0), Affine::IDENTITY, [1180.0, 1180.0, 730.06, 730.0]).unwrap();
        assert_eq!((b[0], b[1]), (305.0, 129.0), "up, not down: no hairline under what is above it");
        assert!((730.0 * sy - 730.0).abs() < 1e-3 && (1180.0 * sx - 1180.0).abs() < 1e-3);
        // Across, to the nearest.
        let (b, _) = snap([10.6, 20.0, 100.0, 50.0], (1.0, 1.0), Affine::IDENTITY, [100.0, 100.0, 50.0, 50.0]).unwrap();
        assert_eq!((b[0], b[1]), (11.0, 20.0));
    }

    #[test]
    fn on_whole_pixels_already_or_not_at_its_size_it_is_left_alone() {
        assert!(snap([305.0, 129.0, 1180.0, 730.0], (1.0, 1.0), Affine::IDENTITY, [1180.0, 1180.0, 730.0, 730.0]).is_none());
        // (A scale that f32 leaves a hair under 1: the same.)
        let hair = Affine::new((0.0, 0.0), 0.0, (0.9 + 0.1, 0.9 + 0.1), (0.0, 0.0));
        assert!(snap([305.0, 129.0, 1180.0, 730.0], (1.0, 1.0), hair, [1180.0, 1180.0, 730.0, 730.0]).is_none());
        // Shrunk (an overview), grown, turned: as the scene says.
        assert!(snap([0.5, 0.5, 590.0, 365.0], (0.5, 0.5), Affine::IDENTITY, [590.0, 1180.0, 365.0, 730.0]).is_none());
        let turned = Affine::new((0.0, 0.0), 0.3, (1.0, 1.0), (0.0, 0.0));
        assert!(snap([0.5, 0.5, 100.0, 100.0], (1.0, 1.0), turned, [100.0, 100.0, 100.0, 100.0]).is_none());
        // A group that halves it, of a buffer twice as big (a scale-2 program): its own size on the screen.
        let half = Affine::new((0.0, 0.0), 0.0, (0.5, 0.5), (0.0, 0.0));
        let (b, _) = snap([3.0, 3.0, 200.0, 100.0], (1.0, 1.0), half, [400.0, 200.0, 200.0, 100.0]).unwrap();
        let (x, y) = half.apply(b[0], b[1]);
        assert!((x - 2.0).abs() < 1e-4 && (y - 1.0).abs() < 1e-4, "{x} {y}");
    }
}

#[cfg(test)]
mod wants_tests {
    use super::Wants;

    /// Glass anywhere in a scene keeps the lens's code in pleamar's shader; with none, it is left out.
    #[test]
    fn only_a_scene_with_glass_gets_the_lens() {
        let read = |p: &str| crate::language::read_file(&format!("{}/{p}", env!("CARGO_MANIFEST_DIR"))).expect("the scene reads").0;
        assert!(Wants::of(&read("tests/blur.plm")).glass);
        assert!(Wants::of(&read("examples/glass.plm")).glass);
        assert!(!Wants::of(&read("examples/window.plm")).glass);
    }

    /// The shader without glass is still a valid one: the line `build_pipeline` turns off is there.
    #[test]
    fn the_shader_without_glass_is_valid() {
        let shape = include_str!("shape.wgsl");
        let line = "const ANY_GLASS: bool = true;";
        assert_eq!(shape.matches(line).count(), 1);
        let source = format!("{}{}", shape.replace(line, "const ANY_GLASS: bool = false;"), crate::shaders::generate(&[]));
        let module = naga::front::wgsl::parse_str(&source).expect("it parses");
        naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::all()).validate(&module).expect("it validates");
    }
}

#[cfg(test)]
mod pilot_tests {
    use super::Pilot;

    #[test]
    fn the_pilot_is_a_pill_in_the_top_right_corner_with_a_dot_for_each_capture() {
        let surface = [100.0, 50.0, 500.0, 350.0];
        // Nothing on: nothing drawn.
        assert!(Pilot { on: [false; 3], places: Vec::new() }.marks(surface, 1.0).is_empty());
        // The camera and the microphone: the rim, the pill, a red dot and an orange one.
        let p = Pilot { on: [true, false, true], places: Vec::new() };
        let m = p.marks(surface, 1.0);
        assert_eq!(m.len(), 4);
        let (rim, _, _, _) = m[0];
        assert_eq!(rim[3], 8.0, "8 tall");
        assert!((rim[0] + rim[2] - (500.0 - 6.0)).abs() < 1e-4 && (rim[1] - 56.0).abs() < 1e-4, "{rim:?}: 6 from the top and right");
        assert_eq!((m[2].2, m[3].2), (Pilot::RED, Pilot::ORANGE));
        assert!(m[2].0[0] < m[3].0[0], "in order, left to right");
        for (b, _, _, _) in &m[2..] {
            assert!(b[0] >= rim[0] && b[0] + b[2] <= rim[0] + rim[2] && b[1] >= rim[1] && b[1] + b[3] <= rim[1] + rim[3], "a dot inside its pill");
        }
        // The screen too: three dots, wider. On a surface zoomed to 2, the same size on the monitor.
        let three = Pilot { on: [true; 3], places: Vec::new() }.marks(surface, 1.0);
        assert_eq!(three.len(), 5);
        assert!(three[0].0[2] > rim[2]);
        let zoomed = p.marks(surface, 2.0);
        assert_eq!(zoomed[0].0[3], 4.0);
    }
}

#[cfg(test)]
mod changes_tests {
    use super::*;

    /// Eight bodies of two shapes each (the last one a path), the third with a gradient and the fourth clipped.
    fn list() -> DrawList {
        let mut d = DrawList::default();
        for k in 0..16usize {
            let mut s = vec![0.0f32; PER_SHAPE];
            s[0] = if k == 15 { 4.0 } else { 1.0 };
            s[4] = k as f32 * 10.0;
            d.shapes.extend(s);
            d.shape_bounds.push([k as f32 * 10.0, 0.0, k as f32 * 10.0 + 8.0, 8.0]);
        }
        for k in 0..8usize {
            let mut e = vec![0.0f32; PER_ELEMENT];
            (e[1], e[2], e[3]) = (2.0 * k as f32, 2.0, 1.0);
            e[4..8].copy_from_slice(&[k as f32 * 20.0, 0.0, k as f32 * 20.0 + 18.0, 8.0]);
            e[32..36].copy_from_slice(&[if k == 3 { 0.0 } else { -1.0 }, -1.0, -1.0, -1.0]);
            e[15] = (k == 2) as u8 as f32;
            d.elements.extend(e);
        }
        d.points = vec![1.0; 10];
        d.tiles_from = 6;
        d.stops = vec![0.5; 8];
        d
    }

    #[test]
    fn only_what_is_said_is_looked_at_and_it_gives_the_same_boxes() {
        let whole = Changes { whole: true, ..Default::default() };
        let one = |r: Range<usize>| vec![r];
        // What changes, what the drawing says may have (more than that), and how many boxes it is.
        type Case = (fn(&mut DrawList), Changes, usize);
        let cases: [Case; 6] = [
            (|_| (), Changes { elements: one(0..PER_ELEMENT * 3), ..Default::default() }, 0),
            (|d| d.elements[5 * PER_ELEMENT + 3] = 0.5, Changes { elements: vec![6 * PER_ELEMENT..7 * PER_ELEMENT, 4 * PER_ELEMENT..6 * PER_ELEMENT], ..Default::default() }, 2),
            // The first body's shape, which the fourth is clipped to as well: two boxes of it, and the fourth's two.
            (|d| d.shapes[4] = 3.0, Changes { shapes: one(0..PER_SHAPE), ..Default::default() }, 4),
            (|d| d.stops[4] = 0.1, Changes { stops: one(4..8), ..Default::default() }, 2),
            (|d| d.points[2] = 7.0, Changes { points: one(2..4), ..Default::default() }, 2),
            // A tile table says nothing of its own.
            (|d| d.points[8] = 7.0, Changes { points: one(6..10), ..Default::default() }, 0),
        ];
        for (n, (change, said, boxes)) in cases.into_iter().enumerate() {
            let (mut a, mut b) = (PreviousFrame::default(), PreviousFrame::default());
            let mut d = list();
            let mut rects = Vec::new();
            for p in [&mut a, &mut b] {
                let c = p.differences(&d, &whole, false);
                assert!(!p.changed_rects(&d, &c, &mut rects), "with nothing before, nothing is known");
            }
            change(&mut d);
            let (said, all) = (a.differences(&d, &said, false), b.differences(&d, &whole, false));
            let same = |a: &Changes, b: &Changes| (&a.shapes, &a.elements, &a.points, &a.stops) == (&b.shapes, &b.elements, &b.points, &b.stops);
            assert!(same(&said, &all), "case {n}: {said:?} said, {all:?} in all");
            let mut other = Vec::new();
            assert!(a.changed_rects(&d, &said, &mut rects) && b.changed_rects(&d, &all, &mut other));
            assert_eq!((&rects, rects.len()), (&other, boxes), "case {n}");
            assert!(a.elements == d.elements && a.shapes == d.shapes && a.points == d.points && a.stops == d.stops, "case {n}: what was compared is kept");
        }
    }

    #[test]
    fn what_only_moved_is_one_box_and_is_written_without_looking() {
        let (mut p, mut d, mut rects) = (PreviousFrame::default(), list(), Vec::new());
        let c = p.differences(&d, &Changes { whole: true, ..Default::default() }, false);
        p.changed_rects(&d, &c, &mut rects);
        // The fifth and the sixth bodies go down by three, with their shapes; the eighth fades.
        for k in 4..6 {
            d.elements[k * PER_ELEMENT + 5] += 3.0;
            d.elements[k * PER_ELEMENT + 7] += 3.0;
        }
        (8..12).for_each(|k| d.shapes[k * PER_SHAPE + 5] += 3.0);
        d.elements[7 * PER_ELEMENT + 3] = 0.5;
        let (elements, shapes) = (4 * PER_ELEMENT..6 * PER_ELEMENT, 8 * PER_SHAPE..12 * PER_SHAPE);
        let moved = Moved { elements: elements.clone(), shapes: shapes.clone(), bounds: [80.0, 0.0, 118.0, 11.0] };
        let said = Changes { elements: vec![7 * PER_ELEMENT..8 * PER_ELEMENT], moved: vec![moved], ..Default::default() };
        let c = p.differences(&d, &said, false);
        assert_eq!((&c.elements, &c.shapes), (&vec![elements, 7 * PER_ELEMENT..8 * PER_ELEMENT], &vec![shapes]));
        assert!(p.changed_rects(&d, &c, &mut rects));
        assert_eq!(rects, vec![[80.0, 0.0, 118.0, 11.0], [140.0, 0.0, 158.0, 8.0], [140.0, 0.0, 158.0, 8.0]]);
        assert_eq!(p.changed_of, vec![4, 7, 7]);
        assert!(p.elements == d.elements && p.shapes == d.shapes);
        // Made again after it moved and before anybody took it: looked at as anything else.
        let again = said.after(Changes { elements: vec![5 * PER_ELEMENT..6 * PER_ELEMENT], ..Default::default() });
        assert!(p.differences(&d, &again, false).elements.is_empty());
    }

    #[test]
    fn with_a_piece_more_only_what_was_made_again_is_painted() {
        let (mut p, mut d, mut rects) = (PreviousFrame::default(), list(), Vec::new());
        let whole = || Changes { whole: true, ..Default::default() };
        let c = p.differences(&d, &whole(), false);
        p.changed_rects(&d, &c, &mut rects);
        // The second and third from the end are made again and are three: the first of them is the same, the next is elsewhere and there is one more.
        let k = 5 * PER_ELEMENT;
        let mut new = d.elements[k + PER_ELEMENT..k + 2 * PER_ELEMENT].to_vec();
        (new[5], new[7]) = (20.0, 28.0);
        d.elements[k + PER_ELEMENT + 7] = 9.0;
        d.elements.splice(k + 2 * PER_ELEMENT..k + 2 * PER_ELEMENT, new);
        let said = || Changes { remade: Some(vec![(5..7, 5..8)]), ..whole() };
        let c = p.differences(&d, &said(), false);
        assert!(p.changed_rects(&d, &c, &mut rects));
        assert_eq!(rects, vec![[120.0, 0.0, 138.0, 8.0], [120.0, 0.0, 138.0, 28.0]]);
        assert_eq!(p.changed_of, vec![0, 0]);
        assert!(p.elements == d.elements);
        // Not said, or over two composings, it is not known.
        d.elements.truncate(8 * PER_ELEMENT);
        assert!(said().after(said()).remade.is_none() && said().after(Changes::default()).remade.is_some() && Changes::default().after(said()).remade.is_some());
        let c = p.differences(&d, &whole(), false);
        assert!(!p.changed_rects(&d, &c, &mut rects));
    }

    #[test]
    fn the_letters_of_a_text_are_a_few_boxes_and_what_is_apart_stays_apart() {
        let letter = |k: usize| [(k % 50) as f32 * 8.0, (k / 50) as f32 * 12.0, (k % 50) as f32 * 8.0 + 7.0, (k / 50) as f32 * 12.0 + 12.0];
        let mut rects: Vec<[f32; 4]> = (0..200).map(letter).chain([[4000.0, 4000.0, 4010.0, 4010.0]]).collect();
        let mut of: Vec<u32> = (10..211).collect();
        join_near(&mut rects, &mut of, 1);
        let line = |k: usize| [0.0, k as f32 * 12.0, 399.0, k as f32 * 12.0 + 12.0];
        // (The first was to be left as it is.)
        let expected = vec![[0.0, 0.0, 7.0, 12.0], [8.0, 0.0, 399.0, 12.0], line(1), line(2), line(3), [4000.0, 4000.0, 4010.0, 4010.0]];
        assert_eq!((rects, of), (expected, vec![10, 11, 60, 110, 160, 210]));
    }

    #[test]
    fn a_longer_list_is_written_where_it_differs_and_past_its_end() {
        let runs = differing(&[1.0, 2.0, 3.0, 4.0], &[1.0, 2.0, 9.0, 4.0, 5.0, 6.0], Some(&[0..1]), 2);
        assert_eq!(runs, vec![2..6]);
        assert_eq!(differing(&[1.0, 2.0, 3.0], &[1.0], Some(&[]), 1), Vec::<Range<usize>>::new());
    }

    #[test]
    fn only_what_touches_the_region_is_drawn_and_glass_on_its_own() {
        let mut d = DrawList::default();
        // Forty in a row, a hundred units apart; the 20th and 22nd are glass, and the 30th an emitter's.
        for k in 0..40usize {
            let mut e = vec![0.0f32; PER_ELEMENT];
            e[4..8].copy_from_slice(&[k as f32 * 100.0, 0.0, k as f32 * 100.0 + 90.0, 400.0]);
            e[40] = (k == 20 || k == 22) as u8 as f32;
            d.elements.extend(e);
        }
        let marks = [(5, Draw::Blend(2)), (21, Draw::Picture(7)), (30, Draw::Particles(9))];
        let at = |x0: f32, x1: f32| Some(([x0, 0.0, x1, 400.0], 1.0));
        let all = [0..40];
        assert_eq!(draws_of(&d, &all, 40, &marks, at(210.0, 320.0), true), vec![(2..4, Draw::Plain), (30..31, Draw::Particles(9))], "two of them, and the particles, which fly");
        assert_eq!(
            draws_of(&d, &all, 40, &marks, at(1900.0, 2350.0), true),
            vec![(19..20, Draw::Plain), (20..21, Draw::Glass), (21..22, Draw::Picture(7)), (22..23, Draw::Glass), (23..24, Draw::Plain), (30..31, Draw::Particles(9))]
        );
        // Little of it painted, it goes with the glass; and near enough, what is in between too.
        assert_eq!(draws_of(&d, &[0..21, 23..40], 40, &marks, at(2010.0, 2350.0), true)[..2], [(20..21, Draw::Glass), (23..24, Draw::Plain)]);
        assert_eq!(draws_of(&d, &[22..40], 25, &[], at(2280.0, 2330.0), true), vec![(22..24, Draw::Glass)]);
        assert_eq!(draws_of(&d, &all, 40, &marks, None, false), vec![(0..5, Draw::Glass), (5..6, Draw::Blend(2)), (6..21, Draw::Glass), (21..22, Draw::Picture(7)), (22..30, Draw::Glass), (30..31, Draw::Particles(9)), (31..40, Draw::Glass)], "all of them, as ever");
    }

    #[test]
    fn a_clip_is_dropped_only_where_it_cuts_nothing() {
        let clip = |radius: f32, scale: f32, turn: f32| {
            let mut d = DrawList::default();
            let p = crate::shapes::FlatShape { kind: 1, cx: 100.0, cy: 100.0, mx: 50.0, my: 40.0, radius, rotation: turn, ex: 1.0, ey: 1.0, stroke: 0.0, steps: 0.0, affine: Affine { m: [scale, 0.0, 0.0, scale], t: [0.0, 0.0] } };
            d.push_shape(p, 0.0);
            d.shapes
        };
        assert!(holds(&clip(0.0, 1.0, 0.0), [52.0, 62.0, 148.0, 138.0]));
        assert!(!holds(&clip(0.0, 1.0, 0.0), [51.0, 62.0, 148.0, 138.0]), "its soft edge is a pixel");
        assert!(!holds(&clip(20.0, 1.0, 0.0), [52.0, 62.0, 148.0, 138.0]), "its corner cuts it");
        assert!(holds(&clip(20.0, 1.0, 0.0), [60.0, 70.0, 140.0, 130.0]));
        assert!(holds(&clip(0.0, 2.0, 0.0), [102.0, 122.0, 298.0, 278.0]) && !holds(&clip(0.0, 2.0, 0.0), [101.0, 122.0, 298.0, 278.0]), "twice as big with its group");
        assert!(!holds(&clip(0.0, 1.0, 0.1), [90.0, 90.0, 110.0, 110.0]), "turned, the shader says");
    }

    #[test]
    fn the_layers_hold_what_their_groups_paint_and_no_more() {
        let mut d = DrawList::default();
        let mut e = |kind: f32, b: [f32; 4], blur: f32| {
            let mut e = vec![0.0f32; PER_ELEMENT];
            (e[0], e[20]) = (kind, blur);
            e[4..8].copy_from_slice(&b);
            d.elements.extend(e);
        };
        // A group of two, blended in less than what they paint; one blurred; and one off this surface.
        e(0.0, [100.0, 100.0, 200.0, 150.0], 0.0);
        e(0.0, [150.0, 100.0, 300.0, 180.0], 0.0);
        e(2.0, [100.0, 100.0, 250.0, 180.0], 0.0);
        e(0.0, [400.0, 120.0, 420.0, 140.0], 0.0);
        e(2.0, [400.0, 120.0, 420.0, 140.0], 20.0);
        e(0.0, [2000.0, 0.0, 2100.0, 900.0], 0.0);
        e(2.0, [2000.0, 0.0, 2100.0, 900.0], 0.0);
        d.offscreen_groups = vec![(0..2, 0), (3..4, 0), (5..6, 0)];
        let view = [0.0, 0.0, 1000.0, 500.0];
        assert_eq!(layers_box(&d, view, 2.0, (2000, 1000)), [198, 178, 902, 362], "as far as the blur spills, and two pixels round it");
        d.particle_marks = vec![(3, 10)];
        assert_eq!(layers_box(&d, view, 2.0, (2000, 1000)), [0, 0, 2000, 1000], "particles fly anywhere");
    }

    #[test]
    fn what_holds_little_is_made_smaller_only_if_it_lasts() {
        let mut low = Low::default();
        assert!(!low.lasts(64, 512, 64) && low.0.is_some(), "it has only just begun");
        assert!(!low.lasts(256, 512, 64) && low.0.is_none(), "full enough");
        assert!(!low.lasts(64, 128, 128) && low.0.is_none(), "as small as it gets");
        low.0 = Some(crate::clock::now() - LOW_FOR);
        assert!(low.lasts(64, 512, 64) && low.0.is_none());
        let mut low = Low(Some(crate::clock::now() - LOW_FOR));
        assert_eq!(Gpu::refit(2048, 100, 8192, &mut low), Some(256), "twice what is used");
        assert_eq!(Gpu::refit(256, 300, 8192, &mut low), Some(512));
    }

    #[test]
    fn what_is_behind_is_filled_only_round_a_glass_with_something_big_on_it() {
        let m = crate::lens::margin();
        // The wallpaper, a glass, what is on it, and another glass far away.
        let with = |b: [f32; 4], alpha: f32| {
            let mut d = DrawList::default();
            for (b, alpha) in [([0.0, 0.0, 4000.0, 1000.0], 1.0), ([1000.0, 400.0, 1200.0, 500.0], 1.0), (b, alpha), ([3000.0, 400.0, 3200.0, 500.0], 1.0)] {
                let mut e = vec![0.0f32; PER_ELEMENT];
                e[3] = alpha;
                e[4..8].copy_from_slice(&b);
                d.elements.extend(e);
            }
            d.glass_marks = vec![1, 3];
            d
        };
        let of = |d: &DrawList| fill_box(d, [0.0, 0.0, 4000.0, 1000.0], 1.0, (4000, 1000));
        let glass = ((1000.0 - m) as u32, (400.0 - m) as u32, (200.0 + 2.0 * m) as u32, (100.0 + 2.0 * m) as u32);
        assert_eq!(of(&with([1010.0, 410.0, 1090.0, 490.0], 1.0)), Some(glass), "a picture");
        assert_eq!(of(&with([1010.0, 410.0, 1090.0, 422.0], 1.0)), None, "a line of text");
        assert_eq!(of(&with([1010.0, 410.0, 1090.0, 490.0], 0.0)), None, "one that is not seen");
        assert_eq!(of(&with([1190.0, 410.0, 1290.0, 490.0], 1.0)), None, "barely on it");
        let mut dome = with([1010.0, 410.0, 1090.0, 422.0], 1.0);
        dome.elements[PER_ELEMENT + 55] = 0.2;
        assert_eq!(of(&dome), Some(glass), "a dome, with nothing big");
    }

    #[test]
    fn what_is_under_a_glass_is_kept_while_nothing_changes_there() {
        let m = crate::lens::margin();
        let mut d = DrawList::default();
        // The wallpaper, a glass, a letter on it, and another glass far away.
        for b in [[0.0, 0.0, 4000.0, 1000.0], [1000.0, 400.0, 1200.0, 500.0], [1050.0, 420.0, 1060.0, 440.0], [3000.0, 400.0, 3200.0, 500.0]] {
            let mut e = vec![0.0f32; PER_ELEMENT];
            e[4..8].copy_from_slice(&b);
            d.elements.extend(e);
        }
        d.glass_marks = vec![1, 3];
        let (view, px) = ([0.0, 0.0, 4000.0, 1000.0], (4000, 1000));
        let all = glass_reaches(&d, view, 1.0, px);
        let still = |d: &DrawList, all: &[(u32, [u32; 4])], b: [f32; 4], of: &[u32]| still_under(d, all, &all[..], &[b], of, view, 1.0).iter().map(|s| s.0).collect::<Vec<_>>();
        assert_eq!(still(&d, &all, [1050.0, 420.0, 1060.0, 440.0], &[2]), [1, 3], "the letter is on it");
        assert_eq!(still(&d, &all, [1050.0, 420.0, 1060.0, 440.0], &[0]), [3], "something under it");
        assert_eq!(still(&d, &all, [1050.0, 420.0, 1060.0, 440.0], &[]), [3], "nobody knows what");
        assert_eq!(still(&d, &all, [1200.0 + m - 4.0, 450.0, 1300.0 + m, 460.0], &[0]), [3], "beside it, where its frosting reads");
        assert!(still_under(&d, &all, &[], &[], &[], view, 1.0).is_empty(), "never taken");
        // The other comes near: what is taken for one is taken where the other reads.
        let (from, to) = (3 * PER_ELEMENT + 4, 3 * PER_ELEMENT + 8);
        d.elements[from..to].copy_from_slice(&[1210.0, 400.0, 1300.0, 500.0]);
        let all = glass_reaches(&d, view, 1.0, px);
        assert!(still(&d, &all, [0.0, 0.0, 1.0, 1.0], &[2]).is_empty());
    }
}
